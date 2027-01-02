//! NaN-safe bar fractions, human-readable units, and averaged transfer rates.

use ndownloader_core::filename::resolve_filename;
use ndownloader_core::store::home_dir;
use ndownloader_core::{DownloadId, DownloadSnapshot, DownloadState};
use ndownloader_torrent::manager::{TorrentSnapshot, TorrentState};
use ndownloader_torrent::store::TorrentId;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{MAIN_SEPARATOR, Path};
use std::time::{Duration, Instant};

/// Single guard for every rendered fraction. Collapses `NaN`, negative values,
/// and zero safely to `0.0`.
pub fn clamp_fraction(f: f64) -> f64 {
    if !f.is_finite() || f <= 0.0 {
        0.0
    } else if f > 1.0 {
        1.0
    } else {
        f
    }
}

/// Returns completion fraction in `[0.0, 1.0]`, or `None` when total size is
/// unknown or zero (avoiding divide-by-zero on single-stream or empty files).
pub fn progress_fraction(done: u64, total: Option<u64>) -> Option<f64> {
    let total = total.filter(|&t| t > 0)?;
    Some(clamp_fraction(done as f64 / total as f64))
}

/// Scales one worker's bytes against the busiest worker (`0/0` safely yields `0.0`).
pub fn share_fraction(worker_bytes: u64, busiest: u64) -> f64 {
    clamp_fraction(worker_bytes as f64 / busiest as f64)
}

/// `1 link`, `2 links`.
pub fn count_of(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// Size without a pointless `.0`: `24 MiB`, `1.3 GiB`.
pub fn human_bytes(n: u64) -> String {
    scaled_bytes(n).replace(".0 ", " ")
}

fn scaled_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut val = n as f64 / 1024.0;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    let decimals = usize::from(val < 100.0);
    format!("{val:.decimals$} {}", UNITS[idx])
}

pub fn human_rate(bps: f64) -> String {
    if !bps.is_finite() || bps <= 0.0 {
        return "0 B/s".to_string();
    }
    // Rates keep the `.0` so the text does not jump as they change.
    format!("{}/s", scaled_bytes(bps as u64))
}

pub fn human_eta(remaining: u64, bps: f64) -> Option<String> {
    if remaining == 0 || !bps.is_finite() || bps <= 0.0 {
        return None;
    }
    let secs = (remaining as f64 / bps).ceil() as u64;
    // A download that has nearly stopped would show an absurd number of hours.
    (secs < 30 * 24 * 3600).then(|| human_duration_secs(secs))
}

pub fn human_duration_secs(total_secs: u64) -> String {
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if h > 0 {
        format!("{h} h {m} min")
    } else if m > 0 {
        format!("{m} min")
    } else {
        format!("{s} s")
    }
}

/// Persistent share ratio formatted safely (`0.00` for NaN/negative/zero).
pub fn human_ratio(ratio: f64) -> String {
    if !ratio.is_finite() || ratio <= 0.0 {
        "0.00".to_string()
    } else {
        format!("{ratio:.2}")
    }
}

/// Whole percentage in `0..=100` from a `[0.0, 1.0]` fraction, avoiding `f32`
/// truncation (`0.64_f32` -> `64`, not `63`) while never rounding `< 1.0` up to `100`.
pub fn format_percent(frac: f64) -> u32 {
    let f = clamp_fraction(frac);
    if f >= 1.0 {
        100
    } else {
        ((f * 100.0).round() as u32).min(99)
    }
}

/// Host part of a URL, without login details or port.
pub fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    }
}

/// File name at the end of a link, or `None` when the link does not end in one.
pub fn name_from_url(url: &str) -> Option<String> {
    let path = url.split_once("://")?.1.split(['?', '#']).next()?;
    let (_, last) = path.rsplit_once('/')?;
    (!last.is_empty()).then(|| resolve_filename(None, url, None))
}

/// Folder with the home directory written as `~`.
pub fn short_dir(dir: &Path) -> String {
    match home_dir().and_then(|home| dir.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~{MAIN_SEPARATOR}{}", rest.display()),
        None => dir.display().to_string(),
    }
}

/// The engine reports `Running` while it still waits for the first answer.
pub fn is_connecting(row: &DownloadSnapshot) -> bool {
    match row.state {
        DownloadState::Probing => true,
        DownloadState::Running => row.target.is_none(),
        _ => false,
    }
}

/// Says why a download is waiting and when it tries again by itself.
pub fn retry_text(row: &DownloadSnapshot) -> Option<String> {
    let retry = row.progress.retry?;
    let reason = if retry.server_busy {
        "Server is busy"
    } else {
        "Connection lost"
    };
    let wait = human_duration_secs(retry.seconds);
    Some(format!("{reason}, trying again in {wait}"))
}

/// One line that says where a download stands.
pub fn status_text(row: &DownloadSnapshot) -> String {
    if let Some(text) = retry_text(row) {
        return text;
    }
    let host = url_host(&row.request.url);
    if is_connecting(row) {
        return format!("Connecting to {host}");
    }
    let done = human_bytes(row.progress.done);
    let total = row.progress.total.filter(|&t| t > 0).map(human_bytes);
    match (&row.state, total) {
        (DownloadState::Queued, Some(total)) => format!("Queued, {total}"),
        (DownloadState::Paused, Some(total)) => format!("Paused, {done} of {total}"),
        (DownloadState::Running, Some(total)) => format!("{done} of {total}"),
        (DownloadState::Running, None) => format!("{done} so far, size unknown"),
        (DownloadState::Done, Some(total)) => format!("{total} from {host}"),
        (DownloadState::Done, None) => format!("{done} from {host}"),
        (DownloadState::Failed { message }, _) => message.clone(),
        (state, _) => state.label().to_string(),
    }
}

pub fn display_name(row: &DownloadSnapshot) -> String {
    if let Some(path) = &row.output_path
        && let Some(name) = path.file_name().and_then(|s| s.to_str())
        && !name.is_empty()
    {
        return name.to_string();
    }
    if let Some(target) = &row.target
        && !target.filename.is_empty()
    {
        return target.filename.clone();
    }
    if let Some(suggested) = &row.request.suggested_filename
        && !suggested.is_empty()
    {
        return suggested.clone();
    }
    row.request.url.clone()
}

/// The speed shown is the average over this long, as in curl.
const SPEED_WINDOW: Duration = Duration::from_secs(5);
/// Time left uses a longer average, so it does not swing with every dip.
const ETA_WINDOW: Duration = Duration::from_secs(30);
/// Shown numbers change at most this often, as wget's time left does.
const RATE_REFRESH: Duration = Duration::from_secs(1);

/// Averaged bytes/sec per download and per worker.
#[derive(Default)]
pub struct RateTracker {
    downloads: HashMap<DownloadId, Rate>,
    workers: HashMap<(DownloadId, usize), Rate>,
    worker_speeds: HashMap<DownloadId, Vec<f64>>,
}

#[derive(Default)]
struct Rate {
    /// `(when, bytes done)`, oldest first, going back about `ETA_WINDOW`.
    samples: VecDeque<(Instant, u64)>,
    shown_at: Option<Instant>,
    speed: f64,
    eta_speed: f64,
}

impl Rate {
    fn sample(&mut self, done: u64, now: Instant) {
        // No new bytes in the whole window (connecting, stalled) or a counter
        // that went back (a retry) starts the average again from here.
        if self
            .samples
            .front()
            .is_some_and(|&(_, first)| done <= first)
        {
            self.samples.clear();
        }
        self.samples.push_back((now, done));
        while self.samples.len() > 2
            && now.saturating_duration_since(self.samples[1].0) >= ETA_WINDOW
        {
            self.samples.pop_front();
        }

        let shown_at = *self.shown_at.get_or_insert(now);
        if now.saturating_duration_since(shown_at) < RATE_REFRESH {
            return;
        }
        self.shown_at = Some(now);
        let average_over = |window: Duration| {
            let older = self
                .samples
                .partition_point(|&(at, _)| now.saturating_duration_since(at) >= window);
            let (at, from) = self.samples[older.saturating_sub(1)];
            let secs = now.saturating_duration_since(at).as_secs_f64();
            if secs > 0.0 {
                done.saturating_sub(from) as f64 / secs
            } else {
                0.0
            }
        };
        self.speed = average_over(SPEED_WINDOW);
        // A download that has stopped shows no time left, not an old guess.
        self.eta_speed = if self.speed > 0.0 {
            average_over(ETA_WINDOW)
        } else {
            0.0
        };
    }
}

impl RateTracker {
    pub fn update(&mut self, rows: &[DownloadSnapshot], now: Instant) {
        let mut live = HashSet::with_capacity(rows.len());
        for row in rows {
            // Forgetting a download that is not moving makes its average start
            // afresh, so time spent paused or waiting to retry doesn't count.
            if row.state != DownloadState::Running || row.progress.retry.is_some() {
                continue;
            }
            live.insert(row.id);

            self.downloads
                .entry(row.id)
                .or_default()
                .sample(row.progress.done, now);

            let mut ws = Vec::with_capacity(row.progress.worker_bytes.len());
            for (idx, &bytes) in row.progress.worker_bytes.iter().enumerate() {
                let rate = self.workers.entry((row.id, idx)).or_default();
                rate.sample(bytes, now);
                ws.push(rate.speed);
            }
            self.worker_speeds.insert(row.id, ws);
        }

        self.downloads.retain(|id, _| live.contains(id));
        self.worker_speeds.retain(|id, _| live.contains(id));
        self.workers.retain(|(id, _), _| live.contains(id));
    }

    pub fn speed_of(&self, id: DownloadId) -> f64 {
        self.downloads.get(&id).map_or(0.0, |r| r.speed)
    }

    /// The speed to work out time left from.
    pub fn eta_speed_of(&self, id: DownloadId) -> f64 {
        self.downloads.get(&id).map_or(0.0, |r| r.eta_speed)
    }

    pub fn worker_speeds_of(&self, id: DownloadId) -> &[f64] {
        self.worker_speeds.get(&id).map_or(&[], Vec::as_slice)
    }
}

/// Steady 5 s down/up speeds and 30 s ETA per torrent, reusing [`Rate`].
#[derive(Default)]
pub struct TorrentRateTracker {
    down: HashMap<TorrentId, Rate>,
    up: HashMap<TorrentId, Rate>,
    fallback_down: HashMap<TorrentId, f64>,
    fallback_up: HashMap<TorrentId, f64>,
}

impl TorrentRateTracker {
    pub fn update(&mut self, rows: &[TorrentSnapshot], now: Instant) {
        let mut live_down = HashSet::with_capacity(rows.len());
        let mut live_up = HashSet::with_capacity(rows.len());
        for row in rows {
            if row.state == TorrentState::Downloading {
                live_down.insert(row.id);
                self.down
                    .entry(row.id)
                    .or_default()
                    .sample(row.all_time_download, now);
                self.fallback_down
                    .insert(row.id, row.download_rate_bps as f64);
            }
            if matches!(
                row.state,
                TorrentState::Downloading | TorrentState::Stalled | TorrentState::Seeding
            ) {
                live_up.insert(row.id);
                self.up
                    .entry(row.id)
                    .or_default()
                    .sample(row.all_time_upload, now);
                self.fallback_up.insert(row.id, row.upload_rate_bps as f64);
            }
        }
        self.down.retain(|id, _| live_down.contains(id));
        self.fallback_down.retain(|id, _| live_down.contains(id));
        self.up.retain(|id, _| live_up.contains(id));
        self.fallback_up.retain(|id, _| live_up.contains(id));
    }

    pub fn down_speed_of(&self, id: TorrentId) -> f64 {
        let smoothed = self.down.get(&id).map_or(0.0, |r| r.speed);
        if smoothed > 0.0 {
            smoothed
        } else {
            self.fallback_down.get(&id).copied().unwrap_or(0.0)
        }
    }

    pub fn eta_speed_of(&self, id: TorrentId) -> f64 {
        let smoothed = self.down.get(&id).map_or(0.0, |r| r.eta_speed);
        if smoothed > 0.0 {
            smoothed
        } else {
            self.fallback_down.get(&id).copied().unwrap_or(0.0)
        }
    }

    pub fn up_speed_of(&self, id: TorrentId) -> f64 {
        let smoothed = self.up.get(&id).map_or(0.0, |r| r.speed);
        if smoothed > 0.0 {
            smoothed
        } else {
            self.fallback_up.get(&id).copied().unwrap_or(0.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fraction_guards_handle_nan_zero_total_and_overflow() {
        assert_eq!(clamp_fraction(f64::NAN), 0.0);
        assert_eq!(clamp_fraction(-0.5), 0.0);
        assert_eq!(clamp_fraction(1.8), 1.0);
        assert_eq!(share_fraction(0, 0), 0.0);
        assert_eq!(progress_fraction(500, None), None);
        assert_eq!(progress_fraction(500, Some(0)), None);
        assert_eq!(progress_fraction(150, Some(100)), Some(1.0));
    }

    #[test]
    fn time_left_is_hidden_when_a_download_has_nearly_stopped() {
        assert_eq!(human_eta(7200, 1.0).as_deref(), Some("2 h 0 min"));
        assert_eq!(human_eta(31_680_889_030, 1e-12), None);
        assert_eq!(human_eta(31_680_889_030, 100.0), None);
    }

    #[test]
    fn url_host_and_name_handle_logins_ports_and_bare_hosts() {
        assert_eq!(
            url_host("https://me:pw@dl.example:8443/a/b.iso?x=1"),
            "dl.example"
        );
        assert_eq!(url_host("http://[::1]/x"), "[::1]");
        assert_eq!(
            name_from_url("https://dl.example/a/My%20File.iso?token=1").as_deref(),
            Some("My File.iso")
        );
        assert_eq!(name_from_url("https://dl.example"), None);
        assert_eq!(name_from_url("https://dl.example/a/"), None);
    }

    #[test]
    fn rate_averages_bursts_changes_once_a_second_and_restarts_after_a_reset() {
        let mut r = Rate::default();
        let t0 = Instant::now();
        let at = |poll: u64| t0 + Duration::from_millis(poll * 100);
        let near = |speed: f64, want: f64| (speed - want).abs() <= want * 0.1;

        // 300 KB in one burst every 300 ms is 1 MB/s, polled every 100 ms.
        let mut shown = Vec::new();
        for poll in 0..=100 {
            r.sample(poll / 3 * 300_000, at(poll));
            shown.push(r.speed);
            if poll >= 20 {
                assert!(near(r.speed, 1e6), "poll {poll}: {}", r.speed);
                assert!(near(r.eta_speed, 1e6), "poll {poll}: {}", r.eta_speed);
            }
        }
        assert!(shown.windows(2).filter(|w| w[0] != w[1]).count() <= 10);

        // A retry resets the counter; the old bytes must not drag the average.
        r.sample(0, at(101));
        for poll in 102..=121 {
            r.sample((poll - 101) * 200_000, at(poll));
        }
        assert!(near(r.speed, 2e6), "{}", r.speed);
    }

    #[test]
    fn display_name_prefers_output_path_before_target_suggested_and_url() {
        use ndownloader_core::{
            Category, DownloadProgress, DownloadState, DownloadTarget, RequestSpec,
        };
        use std::path::PathBuf;

        let mut snap = DownloadSnapshot {
            id: DownloadId(1),
            package_id: None,
            category: Category::Archives,
            request: RequestSpec::new("https://example.com/setup.zip"),
            target: Some(DownloadTarget {
                resolved_url: "https://example.com/setup.zip".into(),
                filename: "setup.zip".into(),
                size: Some(100),
                resumable: true,
                validator: None,
            }),
            output_path: Some(PathBuf::from("/tmp/setup (1).zip")),
            state: DownloadState::Done,
            progress: DownloadProgress::default(),
            active_ms: 0,
            speed_limit_bps: 0,
        };
        snap.request.suggested_filename = Some("suggested.zip".into());
        assert_eq!(display_name(&snap), "setup (1).zip");

        snap.output_path = None;
        assert_eq!(display_name(&snap), "setup.zip");

        snap.target = None;
        assert_eq!(display_name(&snap), "suggested.zip");

        snap.request.suggested_filename = None;
        assert_eq!(display_name(&snap), "https://example.com/setup.zip");
    }

    #[test]
    fn human_ratio_and_torrent_rate_tracker_guard_edge_cases() {
        assert_eq!(human_ratio(f64::NAN), "0.00");
        assert_eq!(human_ratio(f64::INFINITY), "0.00");
        assert_eq!(human_ratio(-0.5), "0.00");
        assert_eq!(human_ratio(0.0), "0.00");
        assert_eq!(human_ratio(1.256), "1.26");
        assert_eq!(format_percent(f64::NAN), 0);
        assert_eq!(format_percent(0.64_f32 as f64), 64);
        assert_eq!(format_percent(0.999), 99);
        assert_eq!(format_percent(1.0), 100);

        let mut tracker = TorrentRateTracker::default();
        let t0 = Instant::now();
        let mut row = TorrentSnapshot {
            id: TorrentId(1),
            name: "test".into(),
            infohash_v1: None,
            infohash_v2: None,
            save_dir: std::path::PathBuf::from("/tmp"),
            state: TorrentState::Downloading,
            stop_reason: ndownloader_torrent::store::StopReason::None,
            ignore_seeding_limits: false,
            progress: 0.2,
            total_done: 0,
            total_wanted_done: 0,
            total_wanted: 10_000_000,
            all_time_upload: 0,
            all_time_download: 0,
            share_ratio: 0.0,
            download_rate_bps: 500_000,
            upload_rate_bps: 100_000,
            download_limit_bps: 0,
            upload_limit_bps: 0,
            active_duration_secs: 0,
            finished_duration_secs: 0,
            seeding_duration_secs: 0,
            num_seeds: 1,
            num_peers: 1,
            list_seeds: 1,
            list_peers: 1,
            num_pieces: 0,
            total_pieces: 10,
            is_private: false,
            pex_disabled: false,
            dht_disabled: false,
            lsd_disabled: false,
            has_metadata: true,
            ready_to_open: false,
            deleting_in_flight: false,
            max_ratio: None,
            max_seed_minutes: None,
            added_at_ms: 0,
            error: None,
        };
        tracker.update(std::slice::from_ref(&row), t0);
        assert_eq!(tracker.down_speed_of(TorrentId(1)), 500_000.0);
        assert_eq!(tracker.up_speed_of(TorrentId(1)), 100_000.0);

        row.state = TorrentState::Paused;
        row.download_rate_bps = 0;
        row.upload_rate_bps = 0;
        tracker.update(&[row], t0 + Duration::from_secs(2));
        assert_eq!(tracker.down_speed_of(TorrentId(1)), 0.0);
        assert_eq!(tracker.up_speed_of(TorrentId(1)), 0.0);
    }
}
