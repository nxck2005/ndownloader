//! Lock-free pollable progress counters for active downloads.

use crate::DownloadProgress;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const UNKNOWN_TOTAL: u64 = u64::MAX;

/// Sampled by the UI on a timer; workers only bump atomics so rendering cannot
/// add lock contention to the transfer hot path.
pub struct Progress {
    total: AtomicU64,
    done: AtomicU64,
    workers: Vec<AtomicU64>,
    started_ms: AtomicU64,
    finished_ms: AtomicU64,
}

impl Progress {
    pub fn new(worker_count: usize) -> Self {
        let workers = (0..worker_count).map(|_| AtomicU64::new(0)).collect();
        Self {
            total: AtomicU64::new(UNKNOWN_TOTAL),
            done: AtomicU64::new(0),
            workers,
            started_ms: AtomicU64::new(now_ms()),
            finished_ms: AtomicU64::new(0),
        }
    }

    pub fn set_total(&self, total: Option<u64>) {
        self.total
            .store(total.unwrap_or(UNKNOWN_TOTAL), Ordering::Relaxed);
    }

    /// Resets per-attempt counters and restamps `started_ms`.
    ///
    /// Called at the start of every transfer attempt so resumed bytes loaded
    /// from SQLite are not double-counted on top of the previous attempt.
    pub fn reset(&self) {
        self.done.store(0, Ordering::Relaxed);
        for w in &self.workers {
            w.store(0, Ordering::Relaxed);
        }
        self.started_ms.store(now_ms(), Ordering::Relaxed);
        self.finished_ms.store(0, Ordering::Relaxed);
    }

    /// Freezes `elapsed_ms` when an attempt finishes so average rate does not
    /// decay toward zero while the app remains open.
    pub fn stop(&self) {
        let _ =
            self.finished_ms
                .compare_exchange(0, now_ms(), Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Adds or rolls back bytes (`delta < 0` on chunk retry).
    ///
    /// Pass `worker = None` when crediting already-completed resumed bytes so
    /// they are not attributed to a worker from the current attempt.
    pub fn add(&self, worker: Option<usize>, delta: i64) {
        apply_delta(&self.done, delta);
        if let Some(idx) = worker
            && let Some(counter) = self.workers.get(idx)
        {
            apply_delta(counter, delta);
        }
    }

    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    pub fn snapshot(&self) -> DownloadProgress {
        let raw_total = self.total.load(Ordering::Relaxed);
        let total = (raw_total != UNKNOWN_TOTAL).then_some(raw_total);
        let started = self.started_ms.load(Ordering::Relaxed);
        let finished = self.finished_ms.load(Ordering::Relaxed);
        let end = if finished != 0 { finished } else { now_ms() };

        DownloadProgress {
            total,
            done: self.done.load(Ordering::Relaxed),
            worker_bytes: self
                .workers
                .iter()
                .map(|w| w.load(Ordering::Relaxed))
                .collect(),
            elapsed_ms: end.saturating_sub(started),
            chunk_count: 0,
            completed_chunks: Vec::new(),
            arriving_chunks: Vec::new(),
            retry: None,
        }
    }
}

fn apply_delta(counter: &AtomicU64, delta: i64) {
    if delta >= 0 {
        counter.fetch_add(delta as u64, Ordering::Relaxed);
    } else {
        let sub = delta.unsigned_abs();
        let mut cur = counter.load(Ordering::Relaxed);
        while let Err(next) = counter.compare_exchange_weak(
            cur,
            cur.saturating_sub(sub),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            cur = next;
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::Progress;
    use std::time::Duration;

    #[test]
    fn rollback_never_underflows_and_stop_freezes_elapsed() {
        let prog = Progress::new(2);
        prog.set_total(Some(1000));
        prog.add(None, 200);
        prog.add(Some(0), 150);
        prog.add(Some(0), -200); // saturates worker 0 at 0 instead of wrapping

        let snap = prog.snapshot();
        assert_eq!(snap.done, 150);
        assert_eq!(snap.worker_bytes, vec![0, 0]);

        std::thread::sleep(Duration::from_millis(15));
        prog.stop();
        let frozen = prog.snapshot().elapsed_ms;
        assert!(frozen >= 10);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(prog.snapshot().elapsed_ms, frozen);

        prog.reset();
        assert_eq!(prog.snapshot().done, 0);
    }
}
