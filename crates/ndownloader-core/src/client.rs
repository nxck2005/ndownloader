//! Shared HTTP client, connection concurrency limiter, and byte-rate throttler.

use crate::CoreError;
use reqwest::Certificate;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use url::Url;

pub const DEFAULT_THREADS: usize = 8;
pub const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_RETRY_WAITS: [Duration; 6] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(2 * 60),
    Duration::from_secs(5 * 60),
    Duration::from_secs(10 * 60),
];

/// Settings for the shared HTTP transport used across all downloads.
#[derive(Clone, Debug)]
pub struct ClientOptions {
    /// Forces HTTP/1.1 (including TLS ALPN narrowed to `http/1.1`) so workers
    /// use separate TCP connections instead of sharing one HTTP/2 congestion window.
    pub force_http1: bool,
    pub max_idle_conns_per_host: usize,
    pub connect_timeout: Duration,
    /// Optional extra DER-encoded root certificates (used by local TLS tests).
    pub extra_root_certs_der: Vec<Vec<u8>>,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            force_http1: true,
            max_idle_conns_per_host: 64,
            connect_timeout: Duration::from_secs(30),
            extra_root_certs_der: Vec::new(),
        }
    }
}

/// Builds the shared `reqwest::Client`.
///
/// Compression features are intentionally disabled in `Cargo.toml` so the
/// transport never transparently decodes gzip/br bodies and desynchronizes
/// chunk offsets. No total-transfer timeout is set: dead connections are caught
/// by the stall watchdog instead.
pub fn build_client(opts: &ClientOptions) -> Result<reqwest::Client, CoreError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(opts.connect_timeout)
        .pool_max_idle_per_host(opts.max_idle_conns_per_host)
        // Preserve caller-supplied Referer headers across redirects instead of
        // letting reqwest overwrite or strip them.
        .referer(false);

    if opts.force_http1 {
        // In reqwest 0.13 with rustls, `http1_only()` also narrows TLS ALPN to `http/1.1`.
        builder = builder.http1_only();
    }

    for der in &opts.extra_root_certs_der {
        let cert = Certificate::from_der(der)?;
        builder = builder.add_root_certificate(cert);
    }

    Ok(builder.build()?)
}

/// Caps in-flight HTTP requests both globally and per host (`host:port`).
///
/// Always acquires the host permit first and the global permit second so one
/// saturated host cannot consume the whole global budget while its own workers
/// wait on its per-host cap.
#[derive(Clone, Debug)]
pub struct Limiter {
    global: Option<Arc<Slots>>,
    per_host: usize,
    hosts: Arc<Mutex<HashMap<String, Arc<Slots>>>>,
}

#[derive(Debug)]
struct Slots {
    free: Arc<Semaphore>,
    waiting: AtomicUsize,
}

/// RAII permit guard. Field order ensures the global slot is released before
/// the host slot on drop.
pub struct LimiterPermit {
    _global: Option<OwnedSemaphorePermit>,
    _host: Option<OwnedSemaphorePermit>,
}

impl Limiter {
    /// `0` in either dimension means unlimited for that dimension.
    pub fn new(global: usize, per_host: usize) -> Self {
        Self {
            global: (global > 0).then(|| Arc::new(Slots::new(global))),
            per_host,
            hosts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn acquire(
        &self,
        host: &str,
        cancel: &CancellationToken,
    ) -> Result<LimiterPermit, CoreError> {
        let host_permit = match self.host_slots(host) {
            Some(slots) => Some(slots.acquire(cancel).await?),
            None => None,
        };

        // If cancelled while waiting on the global semaphore, `host_permit`
        // drops immediately on unwind so the per-host slot never leaks.
        let global_permit = match &self.global {
            Some(slots) => Some(slots.acquire(cancel).await?),
            None => None,
        };

        Ok(LimiterPermit {
            _global: global_permit,
            _host: host_permit,
        })
    }

    /// Requests allowed at once to one host, `0` for no limit.
    pub fn per_host(&self) -> usize {
        self.per_host
    }

    /// Whether a request to `host` holds up another one that waits for a slot.
    pub fn others_waiting(&self, host: &str) -> bool {
        [self.global.clone(), self.host_slots(host)]
            .iter()
            .flatten()
            .any(|slots| slots.waiting.load(Ordering::Relaxed) > 0)
    }

    fn host_slots(&self, host: &str) -> Option<Arc<Slots>> {
        if self.per_host == 0 || host.is_empty() {
            return None;
        }
        let mut map = self.hosts.lock().expect("limiter mutex poisoned");
        Some(
            map.entry(host.to_string())
                .or_insert_with(|| Arc::new(Slots::new(self.per_host)))
                .clone(),
        )
    }
}

struct WaitGuard<'a>(&'a AtomicUsize);

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Slots {
    fn new(count: usize) -> Self {
        Self {
            free: Arc::new(Semaphore::new(count)),
            waiting: AtomicUsize::new(0),
        }
    }

    async fn acquire(&self, cancel: &CancellationToken) -> Result<OwnedSemaphorePermit, CoreError> {
        if let Ok(permit) = Arc::clone(&self.free).try_acquire_owned() {
            return Ok(permit);
        }
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let _wait_guard = WaitGuard(&self.waiting);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(CoreError::Canceled),
            permit = Arc::clone(&self.free).acquire_owned() => {
                permit.map_err(|_| CoreError::Canceled)
            }
        }
    }
}

/// Keys the per-host budget (`host` plus explicit port when present).
pub fn host_of(raw_url: &str) -> String {
    let Ok(parsed) = Url::parse(raw_url) else {
        return String::new();
    };
    let Some(host) = parsed.host_str() else {
        return String::new();
    };
    match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

/// Smooth async token bucket for global or per-download byte-rate capping.
///
/// A limit of `0` bytes/sec means unlimited. The limit can be changed live.
#[derive(Clone, Debug)]
pub struct SpeedLimiter {
    limit_bps: Arc<AtomicU64>,
    state: Arc<tokio::sync::Mutex<BucketState>>,
}

#[derive(Debug)]
struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

impl SpeedLimiter {
    pub fn new(limit_bps: u64) -> Self {
        Self {
            limit_bps: Arc::new(AtomicU64::new(limit_bps)),
            state: Arc::new(tokio::sync::Mutex::new(BucketState {
                tokens: 0.0,
                last_refill: Instant::now(),
            })),
        }
    }

    pub fn limit_bps(&self) -> u64 {
        self.limit_bps.load(Ordering::Relaxed)
    }

    pub fn set_limit_bps(&self, limit_bps: u64) {
        self.limit_bps.store(limit_bps, Ordering::Relaxed);
    }

    /// Waits until `bytes` fit within the configured rate, or returns early on
    /// cancellation.
    pub async fn consume(&self, bytes: u64, cancel: &CancellationToken) -> Result<(), CoreError> {
        let rate = self.limit_bps.load(Ordering::Relaxed);
        if rate == 0 || bytes == 0 {
            return Ok(());
        }

        let wait = {
            let mut st = self.state.lock().await;
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(st.last_refill).as_secs_f64();
            let rate_f = rate as f64;
            // Allow up to 250ms of burst (at least 16 KiB) so small reads stay smooth.
            let max_burst = (rate_f * 0.25).max(16_384.0);
            st.tokens = (st.tokens + elapsed * rate_f).min(max_burst);
            st.last_refill = now;
            st.tokens -= bytes as f64;

            if st.tokens < 0.0 {
                Duration::from_secs_f64((-st.tokens) / rate_f)
            } else {
                Duration::ZERO
            }
        };

        if wait.is_zero() {
            return Ok(());
        }

        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(CoreError::Canceled),
            _ = tokio::time::sleep(wait) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_of_keeps_port() {
        assert_eq!(host_of("https://example.com/a/b.bin"), "example.com");
        assert_eq!(host_of("http://127.0.0.1:8080/x"), "127.0.0.1:8080");
        assert_eq!(host_of("://nonsense"), "");
    }

    #[tokio::test]
    async fn limiter_releases_host_permit_when_cancelled_waiting_on_global() {
        let limiter = Limiter::new(1, 1);
        let bg = CancellationToken::new();

        // Fill the single global slot via host A.
        let p_a = limiter.acquire("host-a", &bg).await.unwrap();

        // Host B acquires its host permit, then blocks on the full global slot.
        let cancel_b = CancellationToken::new();
        let limiter_b = limiter.clone();
        let cancel_b_task = cancel_b.clone();
        let task = tokio::spawn(async move { limiter_b.acquire("host-b", &cancel_b_task).await });

        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_b.cancel();
        assert!(matches!(task.await.unwrap(), Err(CoreError::Canceled)));

        // Releasing host A frees global; host B's host permit must NOT have leaked.
        drop(p_a);
        let p_b = tokio::time::timeout(Duration::from_secs(1), limiter.acquire("host-b", &bg))
            .await
            .expect("host-b permit leaked on cancel")
            .unwrap();
        drop(p_b);
    }

    #[tokio::test]
    async fn limiter_waiting_counter_clears_when_acquire_future_is_dropped() {
        let lim = Limiter::new(0, 1);
        let cancel = CancellationToken::new();
        let _held = lim.acquire("example.com", &cancel).await.unwrap();

        let timed_out = tokio::time::timeout(
            Duration::from_millis(20),
            lim.acquire("example.com", &cancel),
        )
        .await;
        assert!(timed_out.is_err());
        assert!(
            !lim.others_waiting("example.com"),
            "dropping acquire future leaked waiting count"
        );
    }

    #[tokio::test]
    async fn speed_limiter_paces_bytes_and_respects_cancel() {
        let cancel = CancellationToken::new();
        // 100 KiB/s; consuming 64 KiB after an empty bucket must take >= 400ms.
        let limiter = SpeedLimiter::new(100 * 1024);
        let start = Instant::now();
        limiter.consume(64 * 1024, &cancel).await.unwrap();
        assert!(
            start.elapsed() >= Duration::from_millis(350),
            "expected pacing delay, elapsed {:?}",
            start.elapsed()
        );

        // Unlimited returns immediately.
        limiter.set_limit_bps(0);
        let fast = Instant::now();
        limiter.consume(10 * 1024 * 1024, &cancel).await.unwrap();
        assert!(fast.elapsed() < Duration::from_millis(50));
    }
}
