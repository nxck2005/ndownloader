//! NaN-safe bar fractions, human-readable units, and EWMA transfer rate smoothing.

use ndownloader_core::filename::resolve_filename;
use ndownloader_core::store::home_dir;
use ndownloader_core::{DownloadId, DownloadSnapshot, DownloadState};
use std::collections::{HashMap, HashSet};
use std::path::{MAIN_SEPARATOR, Path};
use std::time::Instant;

/// Single guard for every rendered fraction. Collapses `NaN`, negative values,
/// and zero safely to `0.0`.
pub fn clamp_fraction(f: f64) -> f64 {
    if f.is_nan() || f <= 0.0 {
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
    if bps.is_nan() || bps <= 0.0 {
        return "0 B/s".to_string();
    }
    // Rates keep the `.0` so the text does not jump as they change.
    format!("{}/s", scaled_bytes(bps as u64))
}

pub fn human_eta(remaining: u64, bps: f64) -> Option<String> {
    if remaining == 0 || bps.is_nan() || bps <= 0.0 {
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

/// Exponentially smoothed bytes/sec tracker per download and per worker.
#[derive(Default)]
pub struct RateTracker {
    downloads: HashMap<DownloadId, Ewma>,
    workers: HashMap<(DownloadId, usize), Ewma>,
    speeds: HashMap<DownloadId, f64>,
    worker_speeds: HashMap<DownloadId, Vec<f64>>,
}

#[derive(Default)]
struct Ewma {
    last_done: u64,
    last_at: Option<Instant>,
    speed: f64,
}

impl Ewma {
    fn sample(&mut self, done: u64, now: Instant) -> f64 {
        // Resuming or retrying resets progress counters to zero; sampling across
        // a backwards jump would poison the smoother with a negative rate.
        if done < self.last_done {
            self.speed = 0.0;
            self.last_done = done;
            self.last_at = Some(now);
            return 0.0;
        }
        if let Some(prev) = self.last_at {
            let dt = now.saturating_duration_since(prev).as_secs_f64();
            if dt > 0.0 {
                let instant = (done - self.last_done) as f64 / dt;
                self.speed = if self.speed == 0.0 {
                    instant
                } else {
                    0.7 * self.speed + 0.3 * instant
                };
            }
        }
        self.last_done = done;
        self.last_at = Some(now);
        self.speed
    }
}

impl RateTracker {
    pub fn update(&mut self, rows: &[DownloadSnapshot], now: Instant) {
        let mut live = HashSet::with_capacity(rows.len());
        for row in rows {
            live.insert(row.id);

            let rate = self.downloads.entry(row.id).or_default();
            rate.sample(row.progress.done, now);
            if row.progress.retry.is_some() {
                rate.speed = 0.0;
            }
            self.speeds.insert(row.id, rate.speed);

            let mut ws = Vec::with_capacity(row.progress.worker_bytes.len());
            for (idx, &bytes) in row.progress.worker_bytes.iter().enumerate() {
                let sp = self
                    .workers
                    .entry((row.id, idx))
                    .or_default()
                    .sample(bytes, now);
                ws.push(sp);
            }
            self.worker_speeds.insert(row.id, ws);
        }

        // Prune bookkeeping for removed downloads so memory never leaks.
        self.downloads.retain(|id, _| live.contains(id));
        self.speeds.retain(|id, _| live.contains(id));
        self.worker_speeds.retain(|id, _| live.contains(id));
        self.workers.retain(|(id, _), _| live.contains(id));
    }

    pub fn speed_of(&self, id: DownloadId) -> f64 {
        self.speeds.get(&id).copied().unwrap_or(0.0)
    }

    pub fn worker_speeds_of(&self, id: DownloadId) -> &[f64] {
        self.worker_speeds.get(&id).map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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
    fn ewma_resets_cleanly_when_counter_goes_backwards() {
        let mut r = Ewma::default();
        let t0 = Instant::now();
        for i in 1..=4u64 {
            r.sample(i * 100_000, t0 + Duration::from_millis(i * 100));
        }
        assert!(r.speed > 0.0);

        // Simulated resume/retry counter reset.
        let reset_at = t0 + Duration::from_millis(500);
        assert_eq!(r.sample(0, reset_at), 0.0);
        assert!(r.sample(50_000, reset_at + Duration::from_millis(100)) > 0.0);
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
}
