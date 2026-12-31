//! P2-M0 risk-first benchmark for `libtorrent-rasterbar` 2.1.3+.
//!
//! Measures and enforces the locked P2-M0 gates from `plans/PHASE2_TORRENTS.md`:
//! 1. OS physical/logical disk write multiplier (`<= 1.25x` payload bytes on Windows
//!    via PDH `\LogicalDisk(<drive>:)\Disk Write Bytes/sec`, never process counters).
//! 2. Sparse allocation on a paused partial transfer (allocated bytes track
//!    downloaded bytes rather than full torrent length).
//! 3. Private memory ceiling (`< 300 MB` steady state: Windows `PrivateUsage`,
//!    Linux `RssAnon`, never total RSS).
//! 4. Fast-resume latency (`< 2.0 s`) with `0` verified bytes lost on restart.
//! 5. Large hybrid (v1+v2) torrent `resume_data` blob size, save latency, and
//!    load latency.

use ndownloader_core::file::allocated_size;
use ndownloader_torrent::{
    AddTorrentOptions, AlertKind, DiskIoMode, SessionConfig, TorrentFormat, TorrentSession,
    create_torrent_bytes, resume_flags,
};
use std::env;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

// Locked P2-M0 pass/fail thresholds (never loosen).
const MAX_DISK_WRITE_RATIO: f64 = 1.25;
const MAX_PRIVATE_MEM_MIB: f64 = 300.0;
const MAX_FAST_RESUME_MS: f64 = 2000.0;
const SPARSE_SLACK_BYTES: u64 = 64 * MIB;

struct Args {
    size_mb: u64,
    hybrid_mb: u64,
    disk_mode: DiskIoMode,
    dir: Option<PathBuf>,
}

fn parse_args() -> Args {
    let mut size_mb = 2048u64;
    let mut hybrid_mb = 512u64;
    let mut disk_mode = DiskIoMode::Pread;
    let mut dir = None;

    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--size-mb" => {
                size_mb = it
                    .next()
                    .expect("--size-mb needs a number")
                    .parse()
                    .expect("invalid --size-mb");
            }
            "--hybrid-mb" => {
                hybrid_mb = it
                    .next()
                    .expect("--hybrid-mb needs a number")
                    .parse()
                    .expect("invalid --hybrid-mb");
            }
            "--disk-mode" => {
                disk_mode = match it
                    .next()
                    .expect("--disk-mode needs pread|mmap|posix")
                    .as_str()
                {
                    "pread" => DiskIoMode::Pread,
                    "mmap" => DiskIoMode::Mmap,
                    "posix" => DiskIoMode::Posix,
                    other => panic!("unknown --disk-mode: {other}"),
                };
            }
            "--dir" => {
                dir = Some(PathBuf::from(it.next().expect("--dir needs a path")));
            }
            other => panic!("unknown argument: {other}"),
        }
    }
    Args {
        size_mb,
        hybrid_mb,
        disk_mode,
        dir,
    }
}

fn disk_mode_name(mode: DiskIoMode) -> &'static str {
    match mode {
        DiskIoMode::Pread => "pread",
        DiskIoMode::Mmap => "mmap",
        DiskIoMode::Posix => "posix",
        _ => "unknown",
    }
}

/// Deterministic non-zero fill so sparse zero-detection can never falsely collapse
/// written blocks and byte verification needs no second copy in RAM.
fn fill_pattern_block(buf: &mut [u8], file_offset: u64) {
    let mut state = file_offset ^ 0x9e37_79b9_7f4a_7c15;
    for chunk in buf.as_chunks_mut::<8>().0 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mut bytes = state.to_le_bytes();
        // Keep every byte non-zero so sparse blocks are unambiguously allocated.
        for b in &mut bytes {
            if *b == 0 {
                *b = 0xa5;
            }
        }
        *chunk = bytes;
    }
}

fn write_deterministic_file(path: &Path, total_bytes: u64) {
    let mut file = File::create(path).expect("create payload file");
    let mut buf = vec![0u8; MIB as usize];
    let mut offset = 0u64;
    while offset < total_bytes {
        let len = (total_bytes - offset).min(buf.len() as u64) as usize;
        fill_pattern_block(&mut buf[..len], offset);
        file.write_all(&buf[..len]).expect("write payload");
        offset += len as u64;
    }
    file.sync_all().expect("sync payload");
}

fn verify_deterministic_samples(path: &Path, total_bytes: u64) {
    let meta = fs::metadata(path).expect("stat finished file");
    assert_eq!(
        meta.len(),
        total_bytes,
        "finished file length mismatch: got {}, expected {}",
        meta.len(),
        total_bytes
    );

    let mut file = File::open(path).expect("open finished file");
    let sample_len = MIB.min(total_bytes) as usize;
    let mut actual = vec![0u8; sample_len];
    let mut expected = vec![0u8; sample_len];

    // Align sample offsets to 1 MiB blocks so `fill_pattern_block` matches generation.
    let offsets = [
        0u64,
        ((total_bytes / 4) / MIB) * MIB,
        ((total_bytes / 2) / MIB) * MIB,
        ((total_bytes * 3 / 4) / MIB) * MIB,
        ((total_bytes.saturating_sub(sample_len as u64)) / MIB) * MIB,
    ];
    for off in offsets {
        let len = (total_bytes - off).min(sample_len as u64) as usize;
        if len == 0 {
            continue;
        }
        file.seek(SeekFrom::Start(off)).expect("seek");
        file.read_exact(&mut actual[..len]).expect("read sample");
        fill_pattern_block(&mut expected[..len], off);
        assert_eq!(
            actual[..len],
            expected[..len],
            "payload mismatch at offset {off}"
        );
    }
}

fn wait_for_resume_data(session: &mut TorrentSession, id: i64, timeout: Duration) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        for alert in session.pop_alerts() {
            if alert.torrent_id == id && alert.kind == AlertKind::SaveResumeData {
                return alert.payload;
            }
            if alert.torrent_id == id && alert.kind == AlertKind::SaveResumeDataFailed {
                panic!("save_resume_data failed: {}", alert.message);
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for SaveResumeData alert");
}

// ---------------------------------------------------------------------------
// OS private memory measurement (Windows PrivateUsage, Linux RssAnon)
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn private_memory_bytes() -> Option<u64> {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { zeroed() };
    counters.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    };
    (ok != 0).then_some(counters.PrivateUsage as u64)
}

#[cfg(target_os = "linux")]
fn private_memory_bytes() -> Option<u64> {
    let text = fs::read_to_string("/proc/self/status").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("RssAnon:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb.saturating_mul(1024));
        }
    }
    None
}

#[cfg(not(any(windows, target_os = "linux")))]
fn private_memory_bytes() -> Option<u64> {
    None
}

// ---------------------------------------------------------------------------
// OS physical / logical disk write byte counters (NOT process/libtorrent stats)
// ---------------------------------------------------------------------------

struct DiskWriteMeter {
    label: String,
    #[cfg(windows)]
    query: windows_sys::Win32::System::Performance::PDH_HQUERY,
    #[cfg(windows)]
    counter: windows_sys::Win32::System::Performance::PDH_HCOUNTER,
    #[cfg(target_os = "linux")]
    stat_path: Option<PathBuf>,
}

impl DiskWriteMeter {
    #[cfg(windows)]
    fn open(dir: &Path) -> Result<Self, String> {
        use std::os::windows::ffi::OsStrExt;
        use std::ptr::null_mut;
        use windows_sys::Win32::Foundation::ERROR_SUCCESS;
        use windows_sys::Win32::System::Performance::{
            PDH_HCOUNTER, PDH_HQUERY, PdhAddEnglishCounterW, PdhCloseQuery, PdhOpenQueryW,
        };

        let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let s = canon.to_string_lossy();
        let trimmed = s.strip_prefix(r"\\?\").unwrap_or(&s);
        let drive = trimmed
            .chars()
            .next()
            .filter(|c| c.is_ascii_alphabetic())
            .ok_or_else(|| format!("could not extract drive letter from {s}"))?
            .to_ascii_uppercase();
        let counter_path = format!(r"\LogicalDisk({drive}:)\Disk Write Bytes/sec");
        let wide: Vec<u16> = std::ffi::OsStr::new(&counter_path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let mut query: PDH_HQUERY = null_mut();
        let status = unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut query) };
        if status != ERROR_SUCCESS {
            return Err(format!("PdhOpenQueryW failed: 0x{status:08x}"));
        }

        let mut counter: PDH_HCOUNTER = null_mut();
        let status = unsafe { PdhAddEnglishCounterW(query, wide.as_ptr(), 0, &mut counter) };
        if status != ERROR_SUCCESS {
            unsafe { PdhCloseQuery(query) };
            return Err(format!(
                "PdhAddEnglishCounterW({counter_path}) failed: 0x{status:08x}"
            ));
        }

        Ok(Self {
            label: format!("Windows PDH {counter_path}"),
            query,
            counter,
        })
    }

    #[cfg(windows)]
    fn read_total_bytes(&self) -> Result<u64, String> {
        use std::mem::zeroed;
        use windows_sys::Win32::Foundation::ERROR_SUCCESS;
        use windows_sys::Win32::System::Performance::{
            PDH_RAW_COUNTER, PdhCollectQueryData, PdhGetRawCounterValue,
        };

        let status = unsafe { PdhCollectQueryData(self.query) };
        if status != ERROR_SUCCESS {
            return Err(format!("PdhCollectQueryData failed: 0x{status:08x}"));
        }
        let mut raw: PDH_RAW_COUNTER = unsafe { zeroed() };
        let status = unsafe { PdhGetRawCounterValue(self.counter, std::ptr::null_mut(), &mut raw) };
        if status != ERROR_SUCCESS {
            return Err(format!("PdhGetRawCounterValue failed: 0x{status:08x}"));
        }
        Ok(raw.FirstValue.max(0) as u64)
    }

    #[cfg(target_os = "linux")]
    fn open(dir: &Path) -> Result<Self, String> {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(dir).map_err(|e| e.to_string())?;
        let dev = meta.dev();
        let major = (dev >> 8) & 0xfff;
        let minor = (dev & 0xff) | ((dev >> 12) & 0xfff00);
        let stat = PathBuf::from(format!("/sys/dev/block/{major}:{minor}/stat"));
        if stat.is_file() {
            Ok(Self {
                label: format!("Linux {}", stat.display()),
                stat_path: Some(stat),
            })
        } else {
            Ok(Self {
                label: format!(
                    "unavailable (no /sys/dev/block/{major}:{minor}/stat — virtual/tmpfs)"
                ),
                stat_path: None,
            })
        }
    }

    #[cfg(target_os = "linux")]
    fn read_total_bytes(&self) -> Result<u64, String> {
        let Some(path) = &self.stat_path else {
            return Err("no block device stat".into());
        };
        let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
        // Field 7 (0-indexed 6) is sectors written (512 bytes each).
        let sectors: u64 = text
            .split_whitespace()
            .nth(6)
            .ok_or_else(|| "unexpected /sys/dev/block/*/stat format".to_string())?
            .parse()
            .map_err(|e: std::num::ParseIntError| e.to_string())?;
        Ok(sectors.saturating_mul(512))
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    fn open(_dir: &Path) -> Result<Self, String> {
        Ok(Self {
            label: "unavailable on this OS".into(),
        })
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    fn read_total_bytes(&self) -> Result<u64, String> {
        Err("unavailable".into())
    }
}

#[cfg(windows)]
impl Drop for DiskWriteMeter {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::Performance::PdhCloseQuery(self.query);
        }
    }
}

fn run_benchmark(args: &Args) {
    let _temp_guard;
    let work_dir = if let Some(explicit) = &args.dir {
        fs::create_dir_all(explicit).expect("create --dir");
        _temp_guard = None;
        explicit.clone()
    } else {
        let td = tempfile::tempdir().expect("create tempdir");
        let p = td.path().to_path_buf();
        _temp_guard = Some(td);
        p
    };

    let seed_dir = work_dir.join("seed");
    let leech_dir = work_dir.join("leech");
    let hybrid_dir = work_dir.join("hybrid");
    for d in [&seed_dir, &leech_dir, &hybrid_dir] {
        let _ = fs::remove_dir_all(d);
        fs::create_dir_all(d).expect("create subdir");
    }

    let total_bytes = args.size_mb * MIB;
    let piece_size = if args.size_mb >= 512 {
        (2 * MIB) as i32
    } else {
        MIB as i32
    };

    println!(
        "=== P2-M0 Benchmark: disk_mode={}, payload={} MiB, hybrid={} MiB ===",
        disk_mode_name(args.disk_mode),
        args.size_mb,
        args.hybrid_mb
    );
    println!("work_dir: {}", work_dir.display());

    // -----------------------------------------------------------------------
    // Phase 1: Multi-GB loopback transfer + sparse + disk writes + RAM + resume
    // -----------------------------------------------------------------------
    let seed_file = seed_dir.join("payload.bin");
    let t_gen = Instant::now();
    write_deterministic_file(&seed_file, total_bytes);
    let torrent_bytes = create_torrent_bytes(&seed_file, piece_size, TorrentFormat::V1Only, false)
        .expect("create v1 torrent");
    println!(
        "setup: wrote & hashed {} MiB seed file in {:.2} s (torrent={} B)",
        args.size_mb,
        t_gen.elapsed().as_secs_f64(),
        torrent_bytes.len()
    );

    // Let OS dirty-page writeback from seed creation settle before snapshotting disk counters.
    thread::sleep(Duration::from_millis(1500));

    let disk_meter = DiskWriteMeter::open(&leech_dir).expect("open OS disk write meter");
    println!("disk_counter: {}", disk_meter.label);
    let disk_before = disk_meter.read_total_bytes().ok();
    let baseline_priv = private_memory_bytes();
    let mut peak_priv = baseline_priv.unwrap_or(0);

    let mut seeder =
        TorrentSession::new(&SessionConfig::loopback(args.disk_mode)).expect("start seeder");
    let seed_port = seeder.listen_port();
    let seed_id = seeder
        .add_torrent(&AddTorrentOptions::from_torrent_bytes(
            torrent_bytes.clone(),
            &seed_dir,
        ))
        .expect("add seeder torrent");

    // Wait for seeder to finish checking its local payload.
    let check_deadline = Instant::now() + Duration::from_secs(60);
    while !seeder.status(seed_id).expect("seeder status").is_seeding {
        assert!(Instant::now() < check_deadline, "seeder check timed out");
        let _ = seeder.pop_alerts();
        thread::sleep(Duration::from_millis(50));
    }
    let after_seed_priv = private_memory_bytes();
    if let Some(mem) = after_seed_priv {
        peak_priv = peak_priv.max(mem);
    }

    let mut leecher =
        TorrentSession::new(&SessionConfig::loopback(args.disk_mode)).expect("start leecher");
    let leech_id = leecher
        .add_torrent(&AddTorrentOptions::from_torrent_bytes(
            torrent_bytes.clone(),
            &leech_dir,
        ))
        .expect("add leecher torrent");
    leecher
        .connect_peer(leech_id, "127.0.0.1", seed_port)
        .expect("connect peer");

    let pause_target = (total_bytes as f64 * 0.30) as i64;
    let mark_25 = (total_bytes / 4) as i64;
    let mark_50 = (total_bytes / 2) as i64;
    let mark_75 = (total_bytes * 3 / 4) as i64;
    let mut mem_at_25 = None;
    let mut mem_at_50 = None;
    let mut mem_at_75 = None;
    let xfer_start = Instant::now();
    let mut last_reconnect = Instant::now();
    loop {
        let _ = seeder.pop_alerts();
        let _ = leecher.pop_alerts();
        let st = leecher.status(leech_id).expect("leech status");
        if let Some(mem) = private_memory_bytes() {
            peak_priv = peak_priv.max(mem);
            if mem_at_25.is_none() && st.total_done >= mark_25 {
                mem_at_25 = Some(mem);
            }
        }
        if st.total_done >= pause_target || st.is_finished {
            break;
        }
        if last_reconnect.elapsed() >= Duration::from_secs(2) {
            let _ = leecher.connect_peer(leech_id, "127.0.0.1", seed_port);
            last_reconnect = Instant::now();
        }
        assert!(
            xfer_start.elapsed() < Duration::from_secs(300),
            "phase 1 transfer timed out at {}/{} bytes",
            st.total_done,
            total_bytes
        );
        thread::sleep(Duration::from_millis(10));
    }

    // Pause cleanly and wait for `torrent_paused_alert`, which libtorrent posts
    // only after all in-flight disk I/O and piece hashes finish and files close.
    leecher.pause_torrent(leech_id).expect("pause leecher");
    let pause_deadline = Instant::now() + Duration::from_secs(30);
    let mut paused_alert = false;
    while !paused_alert {
        for alert in leecher.pop_alerts() {
            if alert.torrent_id == leech_id && alert.kind == AlertKind::TorrentPaused {
                paused_alert = true;
            }
        }
        assert!(
            Instant::now() < pause_deadline,
            "timed out waiting for torrent_paused_alert"
        );
        thread::sleep(Duration::from_millis(2));
    }
    leecher
        .save_resume_data(leech_id, resume_flags::FLUSH_DISK_CACHE)
        .expect("save partial resume data");
    let resume_data = wait_for_resume_data(&mut leecher, leech_id, Duration::from_secs(30));
    let saved_status = leecher.status(leech_id).expect("saved status");
    let saved_done = saved_status.total_done.max(0) as u64;
    let saved_verified_pieces = saved_status.num_pieces.max(0) as u64;
    let saved_piece_len = saved_status.piece_length.max(0) as u64;
    let saved_verified_bytes = saved_verified_pieces.saturating_mul(saved_piece_len);
    drop(leecher);

    let leech_file = leech_dir.join("payload.bin");
    let partial_allocated = allocated_size(&leech_file);
    let partial_logical = fs::metadata(&leech_file).map(|m| m.len()).unwrap_or(0);

    // Measure fast-resume in a fresh TorrentSession using `stop_when_ready`.
    let t_resume = Instant::now();
    let mut leecher2 =
        TorrentSession::new(&SessionConfig::loopback(args.disk_mode)).expect("start leecher2");
    let mut resume_opts = AddTorrentOptions::from_torrent_bytes(torrent_bytes.clone(), &leech_dir);
    resume_opts.resume_data = resume_data;
    resume_opts.stop_when_ready = true;
    let leech_id2 = leecher2
        .add_torrent(&resume_opts)
        .expect("add resumed torrent");

    let mut checked = false;
    let resumed_status;
    loop {
        for alert in leecher2.pop_alerts() {
            if alert.torrent_id == leech_id2 && alert.kind == AlertKind::FastresumeRejected {
                panic!("fastresume rejected unexpectedly: {}", alert.message);
            }
            if alert.torrent_id == leech_id2 && alert.kind == AlertKind::TorrentChecked {
                checked = true;
            }
        }
        let st = leecher2.status(leech_id2).expect("resumed status");
        if checked && st.is_paused {
            resumed_status = st;
            break;
        }
        assert!(
            t_resume.elapsed() < Duration::from_secs(60),
            "fast-resume timed out (checked={}, paused={}, pieces={}/{}, done={}/{})",
            checked,
            st.is_paused,
            st.num_pieces,
            saved_verified_pieces,
            st.total_done,
            saved_done
        );
        thread::sleep(Duration::from_millis(2));
    }
    let fast_resume_ms = t_resume.elapsed().as_secs_f64() * 1000.0;
    let resumed_verified_pieces = resumed_status.num_pieces.max(0) as u64;
    let resumed_verified_bytes = resumed_verified_pieces.saturating_mul(saved_piece_len);
    let lost_verified_bytes = saved_verified_bytes.saturating_sub(resumed_verified_bytes);
    let resumed_all_time_download = resumed_status.all_time_download.max(0) as u64;
    let remaining_after_pause = total_bytes.saturating_sub(saved_done);

    // Resume to 100% and finish.
    leecher2.resume_torrent(leech_id2).expect("resume leecher2");
    leecher2
        .connect_peer(leech_id2, "127.0.0.1", seed_port)
        .expect("reconnect peer");
    let mut last_reconnect2 = Instant::now();
    loop {
        let _ = seeder.pop_alerts();
        let _ = leecher2.pop_alerts();
        let st = leecher2.status(leech_id2).expect("leech2 status");
        if let Some(mem) = private_memory_bytes() {
            peak_priv = peak_priv.max(mem);
            if mem_at_50.is_none() && st.total_done >= mark_50 {
                mem_at_50 = Some(mem);
            }
            if mem_at_75.is_none() && st.total_done >= mark_75 {
                mem_at_75 = Some(mem);
            }
        }
        if st.is_finished {
            break;
        }
        if last_reconnect2.elapsed() >= Duration::from_secs(2) {
            let _ = leecher2.connect_peer(leech_id2, "127.0.0.1", seed_port);
            last_reconnect2 = Instant::now();
        }
        assert!(
            xfer_start.elapsed() < Duration::from_secs(600),
            "phase 1 finish timed out at {}/{} bytes",
            st.total_done,
            total_bytes
        );
        thread::sleep(Duration::from_millis(100));
    }
    let mem_at_100 = private_memory_bytes();
    if let Some(mem) = mem_at_100 {
        peak_priv = peak_priv.max(mem);
    }

    // Let `second_tick()` flush `all_time_download` for the post-resume transfer.
    let expected_min_all_time = resumed_all_time_download.saturating_add(remaining_after_pause);
    let tick_deadline = Instant::now() + Duration::from_secs(2);
    let mut final_all_time_download = 0u64;
    while Instant::now() < tick_deadline {
        let _ = leecher2.pop_alerts();
        let st = leecher2.status(leech_id2).expect("final status");
        final_all_time_download = st.all_time_download.max(0) as u64;
        if final_all_time_download >= expected_min_all_time {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    drop(leecher2);
    drop(seeder);
    let after_drop_priv = private_memory_bytes();

    // Flush OS dirty cache for the finished file so the OS disk counter captures
    // 100% of the real bytes written (never under-counting cached pages).
    fs::OpenOptions::new()
        .write(true)
        .open(&leech_file)
        .expect("open finished file for sync")
        .sync_all()
        .expect("sync finished file");
    thread::sleep(Duration::from_millis(1000));
    let disk_after = disk_meter.read_total_bytes().ok();
    let total_elapsed_s = xfer_start.elapsed().as_secs_f64();

    verify_deterministic_samples(&leech_file, total_bytes);
    let _ = fs::remove_dir_all(&seed_dir);
    let _ = fs::remove_dir_all(&leech_dir);

    // -----------------------------------------------------------------------
    // Phase 2: Large hybrid (v1+v2) torrent resume_data size, save & load
    // -----------------------------------------------------------------------
    let hybrid_bytes = args.hybrid_mb * MIB;
    let hybrid_file = hybrid_dir.join("hybrid_payload.bin");
    write_deterministic_file(&hybrid_file, hybrid_bytes);
    let hybrid_meta = create_torrent_bytes(&hybrid_file, MIB as i32, TorrentFormat::Hybrid, false)
        .expect("create hybrid torrent");

    let mut h_ses =
        TorrentSession::new(&SessionConfig::loopback(args.disk_mode)).expect("start hybrid ses");
    let h_id = h_ses
        .add_torrent(&AddTorrentOptions::from_torrent_bytes(
            hybrid_meta.clone(),
            &hybrid_dir,
        ))
        .expect("add hybrid torrent");
    let h_check_deadline = Instant::now() + Duration::from_secs(120);
    while !h_ses.status(h_id).expect("hybrid status").is_seeding {
        assert!(Instant::now() < h_check_deadline, "hybrid check timed out");
        let _ = h_ses.pop_alerts();
        thread::sleep(Duration::from_millis(25));
    }

    let t_h_save = Instant::now();
    h_ses
        .save_resume_data(h_id, resume_flags::FLUSH_DISK_CACHE)
        .expect("save hybrid resume");
    let hybrid_resume = wait_for_resume_data(&mut h_ses, h_id, Duration::from_secs(30));
    let hybrid_save_ms = t_h_save.elapsed().as_secs_f64() * 1000.0;
    drop(h_ses);

    let t_h_load = Instant::now();
    let mut h_ses2 =
        TorrentSession::new(&SessionConfig::loopback(args.disk_mode)).expect("start hybrid ses2");
    let mut h_opts = AddTorrentOptions::from_torrent_bytes(hybrid_meta.clone(), &hybrid_dir);
    h_opts.resume_data = hybrid_resume.clone();
    h_opts.stop_when_ready = true;
    let h_id2 = h_ses2.add_torrent(&h_opts).expect("reload hybrid");
    loop {
        let _ = h_ses2.pop_alerts();
        let st = h_ses2.status(h_id2).expect("hybrid reload status");
        if st.is_paused && st.total_done as u64 == hybrid_bytes {
            break;
        }
        assert!(
            t_h_load.elapsed() < Duration::from_secs(30),
            "hybrid fast-resume timed out"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let hybrid_load_ms = t_h_load.elapsed().as_secs_f64() * 1000.0;
    drop(h_ses2);
    let _ = fs::remove_dir_all(&hybrid_dir);

    // -----------------------------------------------------------------------
    // Print measured numbers and enforce strict P2-M0 pass/fail gates
    // -----------------------------------------------------------------------
    let disk_delta = match (disk_before, disk_after) {
        (Some(b), Some(a)) if a >= b => Some(a - b),
        _ => None,
    };
    let disk_ratio = disk_delta.map(|d| d as f64 / total_bytes as f64);
    let baseline_priv_mb = baseline_priv.map(|b| b as f64 / MIB as f64);
    let peak_priv_mb = (peak_priv > 0).then_some(peak_priv as f64 / MIB as f64);
    let hybrid_mib_per_gib =
        (hybrid_resume.len() as f64 / MIB as f64) / (hybrid_bytes as f64 / GIB);
    let post_resume_downloaded = final_all_time_download.saturating_sub(resumed_all_time_download);
    let post_resume_redownloaded = post_resume_downloaded.saturating_sub(remaining_after_pause);

    println!();
    println!("=== P2-M0 MEASURED RESULTS ===");
    println!(
        "disk_mode                : {}",
        disk_mode_name(args.disk_mode)
    );
    println!(
        "payload_bytes            : {} ({:.1} MiB)",
        total_bytes,
        total_bytes as f64 / MIB as f64
    );
    println!("transfer_elapsed_s       : {:.2} s", total_elapsed_s);
    println!(
        "partial_verified_pieces  : {}/{} ({:.1} MiB verified; total_done={:.1} MiB)",
        resumed_verified_pieces,
        saved_verified_pieces,
        saved_verified_bytes as f64 / MIB as f64,
        saved_done as f64 / MIB as f64
    );
    println!(
        "partial_logical_size     : {} ({:.1} MiB)",
        partial_logical,
        partial_logical as f64 / MIB as f64
    );
    println!(
        "partial_allocated_size   : {} ({:.1} MiB)",
        partial_allocated,
        partial_allocated as f64 / MIB as f64
    );
    match (disk_delta, disk_ratio) {
        (Some(delta), Some(ratio)) => {
            println!(
                "os_disk_bytes_written    : {} ({:.1} MiB)",
                delta,
                delta as f64 / MIB as f64
            );
            println!(
                "os_disk_write_ratio      : {:.3}x (gate <= {:.2}x)",
                ratio, MAX_DISK_WRITE_RATIO
            );
        }
        _ => println!(
            "os_disk_write_ratio      : unavailable ({})",
            disk_meter.label
        ),
    }
    match (baseline_priv_mb, peak_priv_mb) {
        (Some(base), Some(peak)) => {
            let fmt_mb = |v: Option<u64>| match v {
                Some(b) => format!("{:.2}", b as f64 / MIB as f64),
                None => "-".into(),
            };
            println!(
                "private_memory_mb        : baseline={:.2} MiB, peak={:.2} MiB (gate < {:.0} MiB)",
                base, peak, MAX_PRIVATE_MEM_MIB
            );
            println!(
                "private_memory_curve_mb  : seed={} 25%={} 50%={} 75%={} 100%={} after_drop={}",
                fmt_mb(after_seed_priv),
                fmt_mb(mem_at_25),
                fmt_mb(mem_at_50),
                fmt_mb(mem_at_75),
                fmt_mb(mem_at_100),
                fmt_mb(after_drop_priv)
            );
        }
        _ => println!("private_memory_mb        : unavailable on this OS"),
    }
    println!(
        "fast_resume_ms           : {:.1} ms (gate < {:.0} ms)",
        fast_resume_ms, MAX_FAST_RESUME_MS
    );
    println!(
        "lost_verified_bytes      : {} (gate == 0)",
        lost_verified_bytes
    );
    println!(
        "post_resume_downloaded   : {} / {} remaining (redownloaded={} B)",
        post_resume_downloaded, remaining_after_pause, post_resume_redownloaded
    );
    println!(
        "hybrid_v1v2 ({} MiB)     : torrent_meta={} B, resume_data={} B ({:.2} MiB/GiB), save={:.1} ms, load={:.1} ms",
        args.hybrid_mb,
        hybrid_meta.len(),
        hybrid_resume.len(),
        hybrid_mib_per_gib,
        hybrid_save_ms,
        hybrid_load_ms
    );

    let mut failures = Vec::new();
    #[cfg(windows)]
    if disk_ratio.is_none() {
        failures.push(format!(
            "Windows OS disk write counter unavailable: {}",
            disk_meter.label
        ));
    }
    if let Some(ratio) = disk_ratio
        && ratio > MAX_DISK_WRITE_RATIO
    {
        failures.push(format!(
            "os_disk_write_ratio {:.3}x exceeded gate <= {:.2}x",
            ratio, MAX_DISK_WRITE_RATIO
        ));
    }
    let sparse_limit = saved_done.saturating_add(SPARSE_SLACK_BYTES);
    let max_non_full = total_bytes * 90 / 100;
    if saved_done >= max_non_full {
        failures.push(format!(
            "paused too late to verify sparse partial file (saved_done={} MiB / {} MiB)",
            saved_done / MIB,
            total_bytes / MIB
        ));
    } else if partial_allocated > sparse_limit || partial_allocated >= max_non_full {
        failures.push(format!(
            "sparse partial check failed: allocated={} MiB for saved_done={} MiB (total={} MiB)",
            partial_allocated / MIB,
            saved_done / MIB,
            total_bytes / MIB
        ));
    }
    if let Some(peak) = peak_priv_mb
        && peak >= MAX_PRIVATE_MEM_MIB
    {
        failures.push(format!(
            "peak private memory {:.2} MiB exceeded gate < {:.0} MiB",
            peak, MAX_PRIVATE_MEM_MIB
        ));
    }
    if fast_resume_ms >= MAX_FAST_RESUME_MS {
        failures.push(format!(
            "fast_resume_ms {:.1} ms exceeded gate < {:.0} ms",
            fast_resume_ms, MAX_FAST_RESUME_MS
        ));
    }
    if lost_verified_bytes != 0 {
        failures.push(format!(
            "fast-resume lost {lost_verified_bytes} verified bytes"
        ));
    }

    if !failures.is_empty() {
        eprintln!("\nP2-M0 BENCHMARK FAILED:");
        for f in &failures {
            eprintln!("  - {f}");
        }
        std::process::exit(1);
    }
    println!("\nP2-M0 BENCHMARK PASSED ALL GATES.");
}

fn main() {
    let args = parse_args();
    run_benchmark(&args);
}
