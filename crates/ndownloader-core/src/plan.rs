//! Adaptive byte-range chunk planning.

pub const MIN_ADAPTIVE_CHUNK_SIZE: u64 = 256 * 1024; // 256 KiB
pub const MAX_ADAPTIVE_CHUNK_SIZE: u64 = 4 * 1024 * 1024; // 4 MiB
const CHUNK_ALIGN: u64 = 64 * 1024; // 64 KiB

/// Inclusive byte range matching HTTP `Range: bytes=start-end`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Chunk {
    pub index: u32,
    pub start: u64,
    pub end: u64,
}

impl Chunk {
    pub fn len(self) -> u64 {
        self.end - self.start + 1
    }

    pub fn is_empty(self) -> bool {
        false
    }
}

/// Picks a chunk width scaled to file size so medium files still fan out across
/// workers while huge files keep request overhead bounded.
///
/// Targets ~4 chunks per worker, rounded up to 64 KiB and clamped to
/// `[256 KiB, 4 MiB]`.
pub fn adaptive_chunk_size(size: u64, threads: usize) -> u64 {
    let target_chunks = (threads.max(1) as u64).saturating_mul(4);
    let raw = size.div_ceil(target_chunks);
    let aligned = raw.div_ceil(CHUNK_ALIGN).saturating_mul(CHUNK_ALIGN);
    aligned.clamp(MIN_ADAPTIVE_CHUNK_SIZE, MAX_ADAPTIVE_CHUNK_SIZE)
}

/// Splits `size` bytes into fixed-width inclusive chunks.
pub fn plan_chunks(size: u64, chunk_size: u64) -> Vec<Chunk> {
    if size == 0 || chunk_size == 0 {
        return Vec::new();
    }
    let count = size.div_ceil(chunk_size);
    let mut chunks = Vec::with_capacity(count as usize);
    for i in 0..count {
        let start = i * chunk_size;
        let end = (start + chunk_size - 1).min(size - 1);
        chunks.push(Chunk {
            index: i as u32,
            start,
            end,
        });
    }
    chunks
}

/// Unfinished chunks `next..end`, which one connection fetches with one request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Run {
    pub next: u32,
    pub end: u32,
}

impl Run {
    fn count(self) -> u32 {
        self.end - self.next
    }
}

/// Shares the unfinished chunks of a file out between its workers.
///
/// Long runs keep the number of requests low, since servers that limit
/// connections often count requests too.
#[derive(Default)]
pub struct WorkPlan {
    free: Vec<Run>,
    /// What each worker still has to fetch, starting with the chunk arriving now.
    taken: Vec<Option<Run>>,
    active: usize,
    /// When true (filesystems without sparse support, e.g. FAT32/exFAT), hand out
    /// chunks from the front so writes never jump far ahead and trigger zero-fills.
    sequential: bool,
}

impl WorkPlan {
    /// `pending` holds the unfinished chunk indices in order.
    pub fn new(pending: impl IntoIterator<Item = u32>, workers: usize) -> Self {
        Self::with_mode(pending, workers, false)
    }

    /// Like [`WorkPlan::new`], but keeps workers at the front of the file.
    pub fn new_sequential(pending: impl IntoIterator<Item = u32>, workers: usize) -> Self {
        Self::with_mode(pending, workers, true)
    }

    fn with_mode(pending: impl IntoIterator<Item = u32>, workers: usize, sequential: bool) -> Self {
        let mut free: Vec<Run> = Vec::new();
        for index in pending {
            match free.last_mut() {
                Some(run) if run.end == index => run.end += 1,
                _ => free.push(Run {
                    next: index,
                    end: index + 1,
                }),
            }
        }
        Self {
            free,
            taken: vec![None; workers],
            active: workers,
            sequential,
        }
    }

    /// Returns what the worker is on, or gives it the longest run nobody has, or
    /// else half of the longest run another worker is on. `None` ends the worker.
    pub fn take(&mut self, worker: usize) -> Option<Run> {
        if self.taken[worker].is_none() {
            self.taken[worker] = self.take_free().or_else(|| self.split_longest());
            if self.taken[worker].is_none() {
                self.active -= 1;
            }
        }
        self.taken[worker]
    }

    fn take_free(&mut self) -> Option<Run> {
        if self.sequential {
            let earliest = (0..self.free.len()).min_by_key(|&i| self.free[i].next)?;
            let next = self.free[earliest].next;
            self.free[earliest].next += 1;
            if self.free[earliest].next == self.free[earliest].end {
                self.free.swap_remove(earliest);
            }
            return Some(Run {
                next,
                end: next + 1,
            });
        }
        let longest = (0..self.free.len()).max_by_key(|&i| self.free[i].count())?;
        Some(self.free.swap_remove(longest))
    }

    fn split_longest(&mut self) -> Option<Run> {
        if self.sequential {
            return None;
        }
        let run = self.taken.iter_mut().flatten().max_by_key(|r| r.count())?;
        let half = run.count() / 2;
        if half == 0 {
            return None;
        }
        let end = run.end;
        run.end -= half;
        Some(Run { next: run.end, end })
    }

    /// Moves the worker on to its next chunk. `false` when its run is finished.
    pub fn finish_chunk(&mut self, worker: usize) -> bool {
        let Some(run) = &mut self.taken[worker] else {
            return false;
        };
        run.next += 1;
        if run.next == run.end {
            self.taken[worker] = None;
        }
        self.taken[worker].is_some()
    }

    /// Hands the worker's run to the others and ends the worker. `false` when it
    /// is the last one, which has to stay.
    ///
    /// A run that was split off goes back to where it came from, so a connection
    /// that works is not cut short for one the server refused.
    pub fn leave(&mut self, worker: usize) -> bool {
        if self.active <= 1 {
            return false;
        }
        self.active -= 1;
        self.free.extend(self.taken[worker].take());
        if !self.sequential {
            for run in self.taken.iter_mut().flatten() {
                while let Some(i) = self.free.iter().position(|free| free.next == run.end) {
                    run.end = self.free.swap_remove(i).end;
                }
            }
        }
        true
    }

    /// The chunk each worker is on, `None` for workers that have ended.
    pub fn arriving(&self) -> Vec<Option<u32>> {
        self.taken.iter().map(|r| r.map(|r| r.next)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_chunks_covers_non_multiple_size_inclusively() {
        let chunks = plan_chunks(250, 100);
        assert_eq!(chunks.len(), 3);
        assert_eq!(
            chunks[2],
            Chunk {
                index: 2,
                start: 200,
                end: 249
            }
        );
        let covered: u64 = chunks.iter().map(|c| c.len()).sum();
        assert_eq!(covered, 250);
        assert!(plan_chunks(0, 100).is_empty());
    }

    #[test]
    fn work_plan_splits_long_runs_and_passes_on_work_of_leaving_workers() {
        // Chunk 3 is already saved.
        let mut plan = WorkPlan::new([0, 1, 2, 4, 5, 6, 7, 8, 9, 10, 11], 3);
        assert_eq!(plan.take(0), Some(Run { next: 4, end: 12 }));
        assert_eq!(plan.take(1), Some(Run { next: 0, end: 3 }));
        assert_eq!(plan.take(2), Some(Run { next: 8, end: 12 }));
        assert_eq!(plan.arriving(), [Some(4), Some(0), Some(8)]);

        assert!(plan.leave(2));
        assert_eq!(plan.take(0), Some(Run { next: 4, end: 12 }));
        assert!(plan.leave(1));
        assert!(!plan.leave(0), "the last worker has to stay");

        let mut fetched = Vec::new();
        while let Some(run) = plan.take(0) {
            fetched.push(run.next);
            plan.finish_chunk(0);
        }
        fetched.sort_unstable();
        assert_eq!(fetched, [0, 1, 2, 4, 5, 6, 7, 8, 9, 10, 11]);
    }

    #[test]
    fn sequential_work_plan_stays_at_front_without_far_splits() {
        let mut plan = WorkPlan::new_sequential(0..20, 3);
        assert_eq!(plan.take(0), Some(Run { next: 0, end: 1 }));
        assert_eq!(plan.take(1), Some(Run { next: 1, end: 2 }));
        assert_eq!(plan.take(2), Some(Run { next: 2, end: 3 }));

        // If worker 1 leaves without finishing chunk 1, the next worker picks up 1 first.
        assert!(plan.leave(1));
        assert!(!plan.finish_chunk(0));
        assert_eq!(plan.take(0), Some(Run { next: 1, end: 2 }));
        assert!(!plan.finish_chunk(2));
        assert_eq!(plan.take(2), Some(Run { next: 3, end: 4 }));
    }

    #[test]
    fn adaptive_chunk_size_scales_and_clamps() {
        // Tiny file clamps at 256 KiB.
        assert_eq!(adaptive_chunk_size(1024 * 1024, 8), MIN_ADAPTIVE_CHUNK_SIZE);
        // 20 MiB across 8 threads (target ~32 chunks -> ~640 KiB) avoids the
        // Go engine's 5-chunk-for-8-workers problem.
        let mid = adaptive_chunk_size(20 * 1024 * 1024, 8);
        assert!(mid > MIN_ADAPTIVE_CHUNK_SIZE && mid < MAX_ADAPTIVE_CHUNK_SIZE);
        assert_eq!(mid % CHUNK_ALIGN, 0);
        // Huge file clamps at 4 MiB.
        assert_eq!(
            adaptive_chunk_size(2 * 1024 * 1024 * 1024, 8),
            MAX_ADAPTIVE_CHUNK_SIZE
        );
    }
}
