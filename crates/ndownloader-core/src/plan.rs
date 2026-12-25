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
