//! NaN-safe bar fractions, human-readable units, and EWMA transfer rate smoothing.

use ndownloader_core::{DownloadId, DownloadSnapshot};
use std::collections::{HashMap, HashSet};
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

pub fn busiest_worker(workers: &[u64]) -> u64 {
    workers.iter().copied().max().unwrap_or(0)
}

pub fn human_bytes(n: u64) -> String {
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
    format!("{val:.1} {}", UNITS[idx])
}

pub fn human_rate(bps: f64) -> String {
    if bps.is_nan() || bps <= 0.0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", human_bytes(bps as u64))
}

pub fn human_eta(remaining: u64, bps: f64) -> Option<String> {
    if remaining == 0 || bps.is_nan() || bps <= 0.0 {
        return None;
    }
    let secs = (remaining as f64 / bps).ceil() as u64;
    Some(human_duration_secs(secs))
}

pub fn human_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms}ms");
    }
    if ms < 60_000 {
        return format!("{:.1}s", ms as f64 / 1000.0);
    }
    human_duration_secs(ms / 1000)
}

fn human_duration_secs(total_secs: u64) -> String {
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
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

            let speed = self
                .downloads
                .entry(row.id)
                .or_default()
                .sample(row.progress.done, now);
            self.speeds.insert(row.id, speed);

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
