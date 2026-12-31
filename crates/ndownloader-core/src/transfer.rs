//! Single-file download transfer engine (parallel ranged + single-stream fallback).

use crate::client::{
    DEFAULT_HEADER_TIMEOUT, DEFAULT_RETRY_WAITS, DEFAULT_STALL_TIMEOUT, DEFAULT_THREADS, Limiter,
    SpeedLimiter, host_of,
};
use crate::file::{
    SpaceGuard, SpaceReservations, atomic_finish_unique, open_existing_part_file,
    remove_file_checked, reserve_part_file, set_sparse, write_all_at,
};
use crate::plan::{Chunk, Run, WorkPlan, adaptive_chunk_size, plan_chunks};
use crate::probe::{apply_request_headers, parse_content_range, probe, status_error};
use crate::progress::Progress;
use crate::store::Store;
use crate::{
    Category, CoreError, DownloadId, DownloadProgress, DownloadTarget, RequestSpec, RetryWait,
};
use reqwest::header::{CONTENT_RANGE, IF_RANGE, RANGE};
use reqwest::{Client, StatusCode};
use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Atomically reserves a unique `<filename>.ndpart` file for `id` in `dir`,
/// skipping paths claimed by other running downloads and clearing stale claims
/// from non-running downloads under one queue-state lock.
pub type PartReserveHook =
    Arc<dyn Fn(DownloadId, &Path, &str) -> std::io::Result<(PathBuf, PathBuf, File)> + Send + Sync>;

/// Configuration for a single `Download` transfer.
#[derive(Clone)]
pub struct DownloadConfig {
    pub id: DownloadId,
    pub request: RequestSpec,
    pub dir: PathBuf,
    pub category: Category,
    /// Pick the category from the resolved filename. Off when the user chose one.
    pub infer_category: bool,
    pub threads: usize,
    pub chunk_size_override: Option<u64>,
    pub max_retries: usize,
    pub header_timeout: Duration,
    pub stall_timeout: Duration,
    /// Waits before each new try after a temporary problem. They start over once
    /// a try has saved something.
    pub retry_waits: Vec<Duration>,
    pub client: Client,
    pub limiter: Option<Limiter>,
    pub global_speed: Option<SpeedLimiter>,
    pub download_speed: SpeedLimiter,
    pub store: Option<Store>,
    pub space: Option<SpaceReservations>,
    pub reserve_part: Option<PartReserveHook>,
}

impl DownloadConfig {
    pub fn new(id: DownloadId, request: RequestSpec, dir: PathBuf, client: Client) -> Self {
        Self {
            id,
            request,
            dir,
            category: Category::General,
            infer_category: true,
            threads: DEFAULT_THREADS,
            chunk_size_override: None,
            max_retries: 3,
            header_timeout: DEFAULT_HEADER_TIMEOUT,
            stall_timeout: DEFAULT_STALL_TIMEOUT,
            retry_waits: DEFAULT_RETRY_WAITS.to_vec(),
            client,
            limiter: None,
            global_speed: None,
            download_speed: SpeedLimiter::new(0),
            store: None,
            space: None,
            reserve_part: None,
        }
    }
}

/// Seeded resume metadata loaded from SQLite when restoring a download after restart.
#[derive(Clone, Debug)]
pub struct RestoredState {
    pub target: Option<DownloadTarget>,
    pub final_path: Option<PathBuf>,
    pub part_path: Option<PathBuf>,
    pub chunk_size: Option<u64>,
    pub completed_chunks: HashSet<u32>,
    pub is_done: bool,
}

#[derive(Default)]
struct TransferMeta {
    target: Option<DownloadTarget>,
    final_path: Option<PathBuf>,
    part_path: Option<PathBuf>,
    chunk_size: Option<u64>,
    category: Category,
    completed_chunks: HashSet<u32>,
    /// Finished chunks not yet synced to disk and recorded in SQLite.
    /// Shown in live progress snapshots only; never used for resume or SQLite.
    unsaved_chunks: HashSet<u32>,
    active_cancel: Option<CancellationToken>,
    probing: bool,
    /// How many connections the server accepts, once it has turned some away.
    max_workers: Option<usize>,
    /// Whether the server is busy, and when the next try starts.
    retry: Option<(bool, Instant)>,
}

/// Re-runnable single-file transfer controller.
pub struct Download {
    cfg: DownloadConfig,
    prog: Arc<Progress>,
    paused: Arc<AtomicBool>,
    stalled: Arc<AtomicBool>,
    cookies_cleared: Arc<AtomicBool>,
    meta: Arc<Mutex<TransferMeta>>,
    work: Arc<Mutex<WorkPlan>>,
}

struct PreparedPart {
    final_path: PathBuf,
    part: PathBuf,
    chunk_size: Option<u64>,
    file: File,
    newly_reserved: bool,
    sparse: bool,
    _space_guard: Option<SpaceGuard>,
}

struct AttemptGuard {
    prog: Arc<Progress>,
    meta: Arc<Mutex<TransferMeta>>,
}

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        self.prog.stop();
        let mut m = self.meta.lock().expect("meta mutex poisoned");
        m.active_cancel = None;
        m.unsaved_chunks.clear();
    }
}

struct ActiveIoGuard {
    counter: Arc<AtomicUsize>,
}

impl ActiveIoGuard {
    fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self {
            counter: Arc::clone(counter),
        }
    }
}

impl Drop for ActiveIoGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Download {
    pub fn new(cfg: DownloadConfig) -> Self {
        Self::with_restored(cfg, None)
    }

    pub fn with_restored(mut cfg: DownloadConfig, restored: Option<RestoredState>) -> Self {
        cfg.threads = cfg.threads.max(1);
        let prog = Arc::new(Progress::new(cfg.threads));
        let mut meta = TransferMeta {
            category: cfg.category,
            ..TransferMeta::default()
        };
        if let Some(r) = restored {
            if let Some(t) = &r.target {
                prog.set_total(t.size);
                if r.is_done {
                    if let Some(size) = t.size {
                        prog.add(None, size as i64);
                    }
                    prog.stop();
                } else if let (Some(size), Some(cs)) = (t.size, r.chunk_size) {
                    let chunks = plan_chunks(size, cs);
                    let already: u64 = chunks
                        .iter()
                        .filter(|c| r.completed_chunks.contains(&c.index))
                        .map(|c| c.len())
                        .sum();
                    prog.add(None, already as i64);
                }
            }
            meta.target = r.target;
            meta.final_path = r.final_path;
            meta.part_path = r.part_path;
            meta.chunk_size = r.chunk_size;
            meta.completed_chunks = r.completed_chunks;
        }

        Self {
            cfg,
            prog,
            paused: Arc::new(AtomicBool::new(false)),
            stalled: Arc::new(AtomicBool::new(false)),
            cookies_cleared: Arc::new(AtomicBool::new(false)),
            meta: Arc::new(Mutex::new(meta)),
            work: Arc::default(),
        }
    }

    fn effective_request(&self) -> RequestSpec {
        let mut req = self.cfg.request.clone();
        if self.cookies_cleared.load(Ordering::SeqCst) {
            req.cookies = None;
        }
        req
    }

    /// Drops cached cookies from memory once the download is finished.
    pub fn clear_cookies(&self) {
        self.cookies_cleared.store(true, Ordering::SeqCst);
    }

    pub fn progress_snapshot(&self) -> DownloadProgress {
        let mut snap = self.prog.snapshot();
        let m = self.meta.lock().expect("meta mutex poisoned");
        if let (Some(target), Some(cs)) = (&m.target, m.chunk_size)
            && target.resumable
            && let Some(size) = target.size
            && cs > 0
        {
            snap.chunk_count = size.div_ceil(cs) as u32;
            let mut completed: Vec<u32> = m
                .completed_chunks
                .iter()
                .chain(m.unsaved_chunks.iter())
                .copied()
                .collect();
            completed.sort_unstable();
            completed.dedup();
            snap.completed_chunks = completed;
        }
        snap.retry = m.retry.map(|(server_busy, at)| RetryWait {
            server_busy,
            seconds: at.saturating_duration_since(Instant::now()).as_secs() + 1,
        });
        drop(m);
        let work = self.work.lock().expect("work mutex poisoned");
        snap.arriving_chunks = work.arriving();
        snap
    }

    pub fn info(&self) -> (Option<DownloadTarget>, Option<PathBuf>, Category) {
        let m = self.meta.lock().expect("meta mutex poisoned");
        (m.target.clone(), m.final_path.clone(), m.category)
    }

    pub fn part_path(&self) -> Option<PathBuf> {
        self.meta
            .lock()
            .expect("meta mutex poisoned")
            .part_path
            .clone()
    }

    /// Returns `true` if this download was still probing or is known to be resumable.
    pub fn is_resumable_or_probing(&self) -> bool {
        let m = self.meta.lock().expect("meta mutex poisoned");
        if m.probing {
            return true;
        }
        match &m.target {
            None => true,
            Some(t) => t.resumable && t.size.is_some(),
        }
    }

    pub fn set_speed_limit_bps(&self, limit_bps: u64) {
        self.cfg.download_speed.set_limit_bps(limit_bps);
    }

    pub fn speed_limit_bps(&self) -> u64 {
        self.cfg.download_speed.limit_bps()
    }

    /// Clears resolved paths and completed chunks so retrying an already-finished
    /// download probes fresh and forks its output filename instead of overwriting.
    pub fn reset_for_fresh_download(&self) {
        let mut m = self.meta.lock().expect("meta mutex poisoned");
        m.target = None;
        m.final_path = None;
        m.part_path = None;
        m.chunk_size = None;
        m.completed_chunks.clear();
        m.unsaved_chunks.clear();
        m.max_workers = None;
        self.prog.reset();
        self.prog.set_total(None);
    }

    /// Clears saved progress and optionally deletes the unfinished `.ndpart` file
    /// from disk. The name and size stay for the list. Only call this while the
    /// download is not running.
    ///
    /// If deleting from disk fails, saved chunks are still cleared (so a retry
    /// never resumes stale progress), but `part_path` is kept in memory and
    /// SQLite so a later Remove can try deleting the file again.
    pub fn clear_unfinished_file(&self, delete_from_disk: bool) -> Result<(), CoreError> {
        let part = {
            let mut m = self.meta.lock().expect("meta mutex poisoned");
            m.final_path = None;
            m.completed_chunks.clear();
            m.unsaved_chunks.clear();
            self.prog.reset();
            self.prog.stop();
            if !delete_from_disk {
                m.part_path = None;
                if let Some(store) = &self.cfg.store {
                    let _ = store.clear_unfinished_file(self.cfg.id);
                }
                None
            } else {
                if let Some(store) = &self.cfg.store {
                    let _ = store.clear_completed_chunks(self.cfg.id);
                }
                m.part_path.clone()
            }
        };
        if let Some(part) = part {
            remove_file_checked(&part)?;
            let mut m = self.meta.lock().expect("meta mutex poisoned");
            if m.part_path.as_deref() == Some(part.as_path()) {
                m.part_path = None;
                if let Some(store) = &self.cfg.store {
                    let _ = store.clear_unfinished_file(self.cfg.id);
                }
            }
        }
        Ok(())
    }

    /// Stops an active resumable or probing download cleanly: workers unwind,
    /// limiter tokens are released, progress is persisted, and `run` returns `CoreError::Paused`.
    pub fn pause(&self) -> Result<(), CoreError> {
        let (cancel, probing, target) = {
            let m = self.meta.lock().expect("meta mutex poisoned");
            (m.active_cancel.clone(), m.probing, m.target.clone())
        };

        let Some(cancel) = cancel else {
            return Err(CoreError::NotRunning);
        };
        if !probing {
            let Some(target) = target else {
                return Err(CoreError::NotRunning);
            };
            if !target.resumable || target.size.is_none() {
                return Err(CoreError::NotResumable);
            }
        }

        // Set before cancelling so `classify` always observes the pause reason.
        self.paused.store(true, Ordering::SeqCst);
        cancel.cancel();
        Ok(())
    }

    fn restore_saved_progress(&self) {
        let (total, already) = {
            let m = self.meta.lock().expect("meta mutex poisoned");
            let total = m.target.as_ref().and_then(|t| t.size);
            let already = match (&m.target, m.chunk_size) {
                (Some(t), Some(cs)) if t.resumable && cs > 0 => t.size.map(|size| {
                    plan_chunks(size, cs)
                        .into_iter()
                        .filter(|c| m.completed_chunks.contains(&c.index))
                        .map(|c| c.len())
                        .sum::<u64>()
                }),
                _ => None,
            }
            .unwrap_or(0);
            (total, already)
        };
        self.prog.reset();
        self.prog.set_total(total);
        if already > 0 {
            self.prog.add(None, already as i64);
        }
    }

    /// Runs (or resumes) the transfer. Safe to invoke multiple times on the same
    /// `Download` after a pause, stall, failure, or cancellation.
    pub async fn run(&self, outer_cancel: CancellationToken) -> Result<(), CoreError> {
        self.restore_saved_progress();
        self.paused.store(false, Ordering::SeqCst);
        self.stalled.store(false, Ordering::SeqCst);

        let inner_cancel = outer_cancel.child_token();
        {
            let mut m = self.meta.lock().expect("meta mutex poisoned");
            m.active_cancel = Some(inner_cancel.clone());
            m.probing = true;
        }

        let _attempt_guard = AttemptGuard {
            prog: Arc::clone(&self.prog),
            meta: Arc::clone(&self.meta),
        };

        let req_spec = self.effective_request();
        let mut waits = self.cfg.retry_waits.iter();
        let target = loop {
            let answer = probe(
                &self.cfg.client,
                self.cfg.limiter.as_ref(),
                &req_spec,
                self.cfg.header_timeout,
                &inner_cancel,
            )
            .await;
            let err = match answer {
                Ok(target) => break target,
                Err(err) => err,
            };
            if !is_busy(&err) || !self.wait_to_retry(&err, waits.next(), &inner_cancel).await {
                return self.classify(Err(err), &inner_cancel);
            }
        };

        self.meta.lock().expect("meta mutex poisoned").probing = false;

        let mut prepared = self.prepare_paths(&target)?;

        // Persist target metadata to SQLite *before* writing bytes into `.ndpart`,
        // so an early crash is always recoverable.
        if let Err(err) = self.persist_resolved_target(&target, &prepared) {
            drop(prepared.file);
            if prepared.newly_reserved {
                let _ = std::fs::remove_file(&prepared.part);
            }
            return Err(err);
        }

        let mut waits = self.cfg.retry_waits.iter();
        loop {
            let saved = self.saved_chunks().len();
            let result = self
                .transfer(
                    prepared.file,
                    &target,
                    prepared.chunk_size,
                    prepared.sparse,
                    &prepared.part,
                    &prepared.final_path,
                    &inner_cancel,
                )
                .await;
            let Err(err) = self.classify(result, &inner_cancel) else {
                return Ok(());
            };
            // Clear the previous try's stall flag before waiting so a user Cancel
            // or app Quit during `wait_to_retry` is classified as Canceled, not Stalled.
            self.stalled.store(false, Ordering::SeqCst);
            if self.saved_chunks().len() > saved {
                waits = self.cfg.retry_waits.iter();
            }
            // Without ranges a new try would throw away everything received so far.
            if prepared.chunk_size.is_none()
                || !is_temporary(&err)
                || !self.wait_to_retry(&err, waits.next(), &inner_cancel).await
            {
                return self.classify(Err(err), &inner_cancel);
            }
            match open_existing_part_file(&prepared.part) {
                Ok(file) => {
                    prepared.sparse = set_sparse(&file, true);
                    prepared.file = file;
                }
                Err(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {
                    // The `.ndpart` was deleted during the retry wait: release the
                    // old space guard first so dropping it cannot undo the new one,
                    // then start fresh from chunk 0 through the normal reserve path.
                    drop(prepared._space_guard.take());
                    prepared = self.start_fresh_part(&target)?;
                    if let Err(err) = self.persist_resolved_target(&target, &prepared) {
                        drop(prepared.file);
                        let _ = std::fs::remove_file(&prepared.part);
                        return Err(err);
                    }
                    waits = self.cfg.retry_waits.iter();
                }
                Err(io_err) => return Err(CoreError::Io(io_err)),
            }
        }
    }

    fn persist_resolved_target(
        &self,
        target: &DownloadTarget,
        prepared: &PreparedPart,
    ) -> Result<(), CoreError> {
        let Some(store) = &self.cfg.store else {
            return Ok(());
        };
        let category = self.meta.lock().expect("meta mutex poisoned").category;
        store.save_resolved_target(
            self.cfg.id,
            target,
            &prepared.final_path,
            &prepared.part,
            prepared.chunk_size,
            category,
        )
    }

    fn saved_chunks(&self) -> HashSet<u32> {
        let m = self.meta.lock().expect("meta mutex poisoned");
        m.completed_chunks.clone()
    }

    /// Waits before the next try. `false` when there should be none.
    async fn wait_to_retry(
        &self,
        err: &CoreError,
        planned: Option<&Duration>,
        cancel: &CancellationToken,
    ) -> bool {
        let Some(&planned) = planned else {
            return false;
        };
        let wait = match err {
            CoreError::HttpStatus {
                retry_after: Some(asked),
                ..
            } => (*asked).max(Duration::from_secs(1)),
            _ => planned,
        };
        if wait > MAX_RETRY_WAIT {
            return false;
        }

        let server_busy = matches!(err, CoreError::HttpStatus { .. });
        let set_retry = |retry| self.meta.lock().expect("meta mutex poisoned").retry = retry;
        set_retry(Some((server_busy, Instant::now() + wait)));
        let _ = tokio::time::timeout(wait, cancel.cancelled()).await;
        set_retry(None);
        !cancel.is_cancelled()
    }

    /// Fetches what is still missing and finishes the file.
    #[allow(clippy::too_many_arguments)]
    async fn transfer(
        &self,
        file: File,
        target: &DownloadTarget,
        chunk_size: Option<u64>,
        sparse: bool,
        part: &Path,
        final_path: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), CoreError> {
        // Reset right before transfer starts so `run_parallel` adds `resumed_bytes`
        // once without double-counting the pre-probe seed.
        self.prog.reset();
        self.prog.set_total(target.size);
        self.stalled.store(false, Ordering::SeqCst);

        // The stall watchdog stops this try without stopping the whole download.
        let try_cancel = cancel.child_token();
        let file = Arc::new(file);
        let active_io = Arc::new(AtomicUsize::new(0));

        let watchdog_done = CancellationToken::new();
        let watchdog = spawn_stall_watchdog(
            Arc::clone(&self.prog),
            Arc::clone(&active_io),
            Arc::clone(&self.stalled),
            try_cancel.clone(),
            watchdog_done.clone(),
            self.cfg.stall_timeout,
        );

        let result = match (target.resumable, target.size, chunk_size) {
            (true, Some(size), Some(cs)) => {
                self.run_parallel(
                    file,
                    target,
                    size,
                    cs,
                    sparse,
                    part,
                    final_path,
                    &active_io,
                    &try_cancel,
                )
                .await
            }
            _ => {
                self.run_single_stream(file, target, part, final_path, &active_io, &try_cancel)
                    .await
            }
        };

        watchdog_done.cancel();
        let _ = watchdog.await;
        result
    }

    fn reserve_space(
        &self,
        part: &Path,
        size: Option<u64>,
    ) -> Result<Option<SpaceGuard>, CoreError> {
        let Some(size) = size else {
            return Ok(None);
        };
        let guard = match &self.cfg.space {
            Some(space) => space.check_and_reserve(self.cfg.id, &self.cfg.dir, part, size)?,
            None => SpaceReservations::new().check_and_reserve(
                self.cfg.id,
                &self.cfg.dir,
                part,
                size,
            )?,
        };
        Ok(Some(guard))
    }

    fn prepare_paths(&self, target: &DownloadTarget) -> Result<PreparedPart, CoreError> {
        enum ReuseAction {
            Reuse {
                final_path: PathBuf,
                part: PathBuf,
                chunk_size: Option<u64>,
            },
            Fresh {
                old_part: Option<PathBuf>,
            },
        }

        let action = {
            let m = self.meta.lock().expect("meta mutex poisoned");

            let same_entity = m.target.as_ref().is_some_and(|prev| {
                if prev.size != target.size {
                    return false;
                }
                match (&prev.validator, &target.validator) {
                    (Some(a), Some(b)) => a == b,
                    (None, None) => prev.resolved_url == target.resolved_url,
                    _ => false,
                }
            });

            let can_reuse = target.resumable
                && target.size.is_some()
                && same_entity
                && m.part_path.as_ref().is_some_and(|p| p.exists())
                && m.final_path.is_some()
                && m.chunk_size.is_some();

            if can_reuse {
                ReuseAction::Reuse {
                    final_path: m.final_path.clone().unwrap(),
                    part: m.part_path.clone().unwrap(),
                    chunk_size: m.chunk_size,
                }
            } else {
                // Protect an existing resumable partial with saved progress: if the server
                // now answers differently (e.g. captive portal HTML or changed file), fail
                // loudly without wiping `.ndpart`, chunks, or stored target metadata.
                //
                // The sole exception is an unvalidated server (no ETag/Last-Modified on
                // either probe) whose signed redirect URL rotated while staying resumable
                // with the exact same known size: there is no validator to prove the old
                // chunks match, so we restart cleanly from chunk 0 under the original name.
                let restart_unvalidated_rotation = target.resumable
                    && target.size.is_some()
                    && m.target.as_ref().is_some_and(|prev| {
                        prev.validator.is_none()
                            && target.validator.is_none()
                            && prev.size == target.size
                    });

                let has_resumable_part = m
                    .target
                    .as_ref()
                    .is_some_and(|prev| prev.resumable && prev.size.is_some())
                    && m.part_path.as_ref().is_some_and(|p| p.exists());
                if has_resumable_part && !restart_unvalidated_rotation {
                    let has_saved_chunks = match &self.cfg.store {
                        Some(store) => !store.load_completed_chunks(self.cfg.id)?.is_empty(),
                        None => !m.completed_chunks.is_empty(),
                    };
                    if has_saved_chunks {
                        return Err(CoreError::ContentChanged);
                    }
                }
                ReuseAction::Fresh {
                    old_part: m.part_path.clone(),
                }
            }
        };

        if let ReuseAction::Reuse {
            final_path,
            part,
            chunk_size,
        } = action
        {
            match open_existing_part_file(&part) {
                Ok(file) => {
                    let space_guard = self.reserve_space(&part, target.size)?;
                    let completed = match &self.cfg.store {
                        Some(store) => store.load_completed_chunks(self.cfg.id)?,
                        None => self
                            .meta
                            .lock()
                            .expect("meta mutex poisoned")
                            .completed_chunks
                            .clone(),
                    };
                    let sparse = set_sparse(&file, true);
                    let mut m = self.meta.lock().expect("meta mutex poisoned");
                    m.completed_chunks = completed;
                    m.target = Some(target.clone());
                    return Ok(PreparedPart {
                        final_path,
                        part,
                        chunk_size,
                        file,
                        newly_reserved: false,
                        sparse,
                        _space_guard: space_guard,
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    // The `.ndpart` vanished between `.exists()` and `open`: fall
                    // through to start fresh from chunk 0.
                }
                Err(err) => return Err(CoreError::Io(err)),
            }
        } else if let ReuseAction::Fresh {
            old_part: Some(old_part),
        } = action
        {
            // Fresh download, 0-chunk retry, or non-resumable retry: clean up this
            // download's own old `.ndpart` first so it does not clash with itself.
            let _ = std::fs::remove_file(&old_part);
        }

        self.start_fresh_part(target)
    }

    /// Clears saved progress in memory and SQLite, atomically reserves a unique
    /// `.ndpart` without holding `self.meta` across the manager's queue-state
    /// lock, reserves disk space, and records the new paths.
    fn start_fresh_part(&self, target: &DownloadTarget) -> Result<PreparedPart, CoreError> {
        {
            let mut m = self.meta.lock().expect("meta mutex poisoned");
            m.completed_chunks.clear();
            m.unsaved_chunks.clear();
            self.prog.reset();
            self.prog.set_total(target.size);
        }
        if let Some(store) = &self.cfg.store {
            store.clear_completed_chunks(self.cfg.id)?;
        }

        // `self.meta` is NOT held here, preserving the global lock order
        // (`ManagerInner::state` -> `Download::meta` -> `Store::conn`).
        let reserve_res = match &self.cfg.reserve_part {
            Some(hook) => hook(self.cfg.id, &self.cfg.dir, &target.filename),
            None => reserve_part_file(&self.cfg.dir, &target.filename),
        };
        let (final_path, part, file) = match reserve_res {
            Ok(parts) => parts,
            Err(err) => {
                let mut m = self.meta.lock().expect("meta mutex poisoned");
                m.part_path = None;
                m.final_path = None;
                if let Some(store) = &self.cfg.store {
                    let _ = store.clear_unfinished_file(self.cfg.id);
                }
                return Err(CoreError::Io(err));
            }
        };
        let space_guard = match self.reserve_space(&part, target.size) {
            Ok(guard) => guard,
            Err(err) => {
                drop(file);
                let _ = std::fs::remove_file(&part);
                let mut m = self.meta.lock().expect("meta mutex poisoned");
                m.part_path = None;
                m.final_path = None;
                if let Some(store) = &self.cfg.store {
                    let _ = store.clear_unfinished_file(self.cfg.id);
                }
                return Err(err);
            }
        };
        let sparse = set_sparse(&file, true);
        let cs = if target.resumable {
            target.size.map(|size| {
                self.cfg
                    .chunk_size_override
                    .filter(|&v| v > 0)
                    .unwrap_or_else(|| adaptive_chunk_size(size, self.cfg.threads))
            })
        } else {
            None
        };

        {
            let mut m = self.meta.lock().expect("meta mutex poisoned");
            if self.cfg.infer_category && m.category == Category::General {
                m.category = Category::from_filename(&target.filename);
            }
            m.target = Some(target.clone());
            m.final_path = Some(final_path.clone());
            m.part_path = Some(part.clone());
            m.chunk_size = cs;
        }

        Ok(PreparedPart {
            final_path,
            part,
            chunk_size: cs,
            file,
            newly_reserved: true,
            sparse,
            _space_guard: space_guard,
        })
    }

    fn finish_file(&self, part: &Path, desired_final: &Path) -> Result<(), CoreError> {
        let actual_final = atomic_finish_unique(part, desired_final)?;
        {
            let mut m = self.meta.lock().expect("meta mutex poisoned");
            // Once moved to the final path, this download no longer owns a `.ndpart`.
            m.part_path = None;
            if actual_final != desired_final {
                m.final_path = Some(actual_final.clone());
            }
        }
        if actual_final != desired_final
            && let Some(store) = &self.cfg.store
        {
            store.update_final_path(self.cfg.id, &actual_final)?;
        }
        Ok(())
    }

    fn classify(
        &self,
        res: Result<(), CoreError>,
        inner_cancel: &CancellationToken,
    ) -> Result<(), CoreError> {
        let Err(err) = res else {
            return Ok(());
        };
        let is_cancel = matches!(err, CoreError::Canceled) || inner_cancel.is_cancelled();
        if !is_cancel {
            return Err(err);
        }
        if self.paused.load(Ordering::SeqCst) {
            return Err(CoreError::Paused);
        }
        if self.stalled.load(Ordering::SeqCst) {
            return Err(CoreError::Stalled(self.cfg.stall_timeout));
        }
        Err(CoreError::Canceled)
    }

    async fn run_single_stream(
        &self,
        file: Arc<File>,
        target: &DownloadTarget,
        part: &Path,
        final_path: &Path,
        active_io: &Arc<AtomicUsize>,
        cancel: &CancellationToken,
    ) -> Result<(), CoreError> {
        let host = host_of(&target.resolved_url);
        let _permit = match &self.cfg.limiter {
            Some(l) => Some(l.acquire(&host, cancel).await?),
            None => None,
        };
        let _io_guard = ActiveIoGuard::enter(active_io);

        let req_spec = self.effective_request();
        let req = apply_request_headers(
            self.cfg.client.get(&target.resolved_url),
            &req_spec,
            &target.resolved_url,
        );
        let mut res = send_with_header_timeout(req, self.cfg.header_timeout, cancel).await?;
        if !res.status().is_success() {
            return Err(status_error(res, cancel).await);
        }

        let mut offset = 0u64;
        let mut write_buf = Vec::new();
        let mut buf_start = 0u64;
        while let Some(bytes) = next_chunk_cancellable(&mut res, None, cancel).await? {
            let n = bytes.len() as u64;
            throttle(
                self.cfg.global_speed.as_ref(),
                &self.cfg.download_speed,
                n,
                cancel,
            )
            .await?;
            self.prog.add(Some(0), n as i64);

            let mut slice = bytes.as_ref();
            while !slice.is_empty() {
                if write_buf.is_empty() {
                    buf_start = offset;
                }
                let space = WRITE_BUFFER_BYTES.saturating_sub(write_buf.len());
                let take = slice.len().min(space);
                write_buf.extend_from_slice(&slice[..take]);
                slice = &slice[take..];
                offset += take as u64;
                if write_buf.len() >= WRITE_BUFFER_BYTES {
                    flush_write_buf(&file, &mut write_buf, buf_start).await?;
                }
            }
        }
        flush_write_buf(&file, &mut write_buf, buf_start).await?;

        if let Some(expected) = target.size
            && offset != expected
        {
            return Err(CoreError::Transfer(format!(
                "size mismatch: wrote {offset} bytes, expected {expected}"
            )));
        }

        // Truncate in case a pre-existing partial was longer, flush, verify size,
        // clear NTFS sparse attribute, close, then rename.
        let f_sync = Arc::clone(&file);
        let on_disk = tokio::task::spawn_blocking(move || -> Result<u64, std::io::Error> {
            f_sync.set_len(offset)?;
            f_sync.sync_all()?;
            let len = f_sync.metadata()?.len();
            if len == offset {
                let _ = set_sparse(&f_sync, false);
            }
            Ok(len)
        })
        .await
        .map_err(|e| CoreError::Transfer(format!("file sync task failed: {e}")))??;
        if on_disk != offset {
            return Err(CoreError::Transfer(format!(
                "file length mismatch on disk: {on_disk} bytes, expected {offset}"
            )));
        }

        drop(file);
        self.finish_file(part, final_path)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_parallel(
        &self,
        file: Arc<File>,
        target: &DownloadTarget,
        size: u64,
        chunk_size: u64,
        sparse: bool,
        part: &Path,
        final_path: &Path,
        active_io: &Arc<AtomicUsize>,
        cancel: &CancellationToken,
    ) -> Result<(), CoreError> {
        let chunks = plan_chunks(size, chunk_size);
        let completed_chunks = self.saved_chunks();

        let resumed_bytes: u64 = chunks
            .iter()
            .filter(|c| completed_chunks.contains(&c.index))
            .map(|c| c.len())
            .sum();
        if resumed_bytes > 0 {
            self.prog.add(None, resumed_bytes as i64);
        }

        let pending: Vec<u32> = (0..chunks.len() as u32)
            .filter(|index| !completed_chunks.contains(index))
            .collect();

        if !pending.is_empty() {
            let result = self
                .run_workers(
                    Arc::clone(&file),
                    target,
                    chunks,
                    pending,
                    sparse,
                    active_io,
                    cancel,
                )
                .await;
            *self.work.lock().expect("work mutex poisoned") = WorkPlan::default();
            result?;
        }

        let got = self.prog.done();
        if got != size {
            return Err(CoreError::Transfer(format!(
                "size mismatch: wrote {got} bytes, expected {size}"
            )));
        }

        let f_sync = Arc::clone(&file);
        let on_disk = tokio::task::spawn_blocking(move || -> Result<u64, std::io::Error> {
            f_sync.sync_all()?;
            let len = f_sync.metadata()?.len();
            if len == size {
                let _ = set_sparse(&f_sync, false);
            }
            Ok(len)
        })
        .await
        .map_err(|e| CoreError::Transfer(format!("sync task failed: {e}")))??;
        if on_disk != size {
            return Err(CoreError::Transfer(format!(
                "file length mismatch on disk: {on_disk} bytes, expected {size}"
            )));
        }

        drop(file);
        self.finish_file(part, final_path)?;

        if let Some(store) = &self.cfg.store {
            store.clear_completed_chunks(self.cfg.id)?;
        }
        let mut m = self.meta.lock().expect("meta mutex poisoned");
        m.completed_chunks.clear();
        m.unsaved_chunks.clear();
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_workers(
        &self,
        file: Arc<File>,
        target: &DownloadTarget,
        chunks: Vec<Chunk>,
        pending: Vec<u32>,
        sparse: bool,
        active_io: &Arc<AtomicUsize>,
        cancel: &CancellationToken,
    ) -> Result<(), CoreError> {
        let accepted = self.meta.lock().expect("meta mutex poisoned").max_workers;
        // More workers than slots would only take turns.
        let slots = self.cfg.limiter.as_ref().map(Limiter::per_host);
        let worker_count = [accepted, slots.filter(|&n| n > 0)]
            .into_iter()
            .flatten()
            .fold(self.cfg.threads.min(pending.len()), usize::min);
        *self.work.lock().expect("work mutex poisoned") = if sparse {
            WorkPlan::new(pending, worker_count)
        } else {
            WorkPlan::new_sequential(pending, worker_count)
        };
        let chunks: Arc<[Chunk]> = chunks.into();
        let worker_cancel = cancel.child_token();
        let target_host = host_of(&target.resolved_url);
        // When multiple workers share a download, give each connection its own
        // idle timeout shorter than `stall_timeout` so one dead socket retries
        // without waiting for every other worker to finish first.
        let idle_timeout =
            (worker_count > 1).then(|| (self.cfg.stall_timeout / 2).max(Duration::from_millis(50)));
        let flusher = Arc::new(ChunkFlusher::new(
            self.cfg.id,
            Arc::clone(&file),
            Arc::clone(&self.meta),
            self.cfg.store.clone(),
        ));

        let req_spec = self.effective_request();
        let mut join_set = JoinSet::new();
        for worker_id in 0..worker_count {
            let ctx = WorkerCtx {
                worker_id,
                file: Arc::clone(&file),
                target: target.clone(),
                target_host: target_host.clone(),
                request: req_spec.clone(),
                client: self.cfg.client.clone(),
                limiter: self.cfg.limiter.clone(),
                global_speed: self.cfg.global_speed.clone(),
                download_speed: self.cfg.download_speed.clone(),
                prog: Arc::clone(&self.prog),
                active_io: Arc::clone(active_io),
                flusher: Arc::clone(&flusher),
                max_retries: self.cfg.max_retries,
                header_timeout: self.cfg.header_timeout,
                idle_timeout,
                chunks: Arc::clone(&chunks),
                work: Arc::clone(&self.work),
                cancel: worker_cancel.clone(),
            };
            join_set.spawn(run_one_worker(ctx));
        }

        // Wait for every worker to unwind so all limiter permits and file Arcs drop.
        let mut first_err: Option<CoreError> = None;
        let mut turned_away = 0;
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(Ok(WorkerEnd::TurnedAway)) => turned_away += 1,
                Ok(Ok(WorkerEnd::Done)) => {}
                Ok(Err(err)) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    worker_cancel.cancel();
                }
                Err(join_err) => {
                    if first_err.is_none() {
                        first_err =
                            Some(CoreError::Transfer(format!("worker panicked: {join_err}")));
                    }
                    worker_cancel.cancel();
                }
            }
        }

        if turned_away > 0 {
            let mut m = self.meta.lock().expect("meta mutex poisoned");
            m.max_workers = Some(worker_count - turned_away);
        }

        // Always sync `.ndpart` and save finished chunks to SQLite on exit,
        // including on pause, cancel, or failure.
        let flush_res = flusher.flush_all().await;

        if let Some(err) = first_err {
            return Err(err);
        }
        flush_res?;
        if cancel.is_cancelled() {
            return Err(CoreError::Canceled);
        }
        Ok(())
    }
}

/// A server that asks for a longer wait gets no automatic retry.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(15 * 60);

const CHUNK_SYNC_BYTES: u64 = 128 * 1024 * 1024;
const CHUNK_SYNC_INTERVAL: Duration = Duration::from_secs(15);
const WRITE_BUFFER_BYTES: usize = 1024 * 1024;

struct PendingFlush {
    chunks: Vec<u32>,
    bytes: u64,
    last_flush: Instant,
}

/// Batches completed chunk indices, syncing `.ndpart` data to disk *before*
/// recording those chunks as complete in SQLite.
struct ChunkFlusher {
    id: DownloadId,
    file: Arc<File>,
    meta: Arc<Mutex<TransferMeta>>,
    store: Option<Store>,
    pending: Mutex<PendingFlush>,
    flush_lock: tokio::sync::Mutex<()>,
}

impl ChunkFlusher {
    fn new(
        id: DownloadId,
        file: Arc<File>,
        meta: Arc<Mutex<TransferMeta>>,
        store: Option<Store>,
    ) -> Self {
        Self {
            id,
            file,
            meta,
            store,
            pending: Mutex::new(PendingFlush {
                chunks: Vec::new(),
                bytes: 0,
                last_flush: Instant::now(),
            }),
            flush_lock: tokio::sync::Mutex::new(()),
        }
    }

    async fn record(&self, chunk_index: u32, chunk_bytes: u64) -> Result<(), CoreError> {
        self.meta
            .lock()
            .expect("meta mutex poisoned")
            .unsaved_chunks
            .insert(chunk_index);
        let should_flush = {
            let mut p = self.pending.lock().expect("chunk flush mutex poisoned");
            p.chunks.push(chunk_index);
            p.bytes = p.bytes.saturating_add(chunk_bytes);
            p.bytes >= CHUNK_SYNC_BYTES || p.last_flush.elapsed() >= CHUNK_SYNC_INTERVAL
        };
        if should_flush {
            self.flush_all().await?;
        }
        Ok(())
    }

    async fn flush_all(&self) -> Result<(), CoreError> {
        let _guard = self.flush_lock.lock().await;
        let (batch, batch_bytes) = {
            let mut p = self.pending.lock().expect("chunk flush mutex poisoned");
            if p.chunks.is_empty() {
                return Ok(());
            }
            p.last_flush = Instant::now();
            let bytes = std::mem::replace(&mut p.bytes, 0);
            (std::mem::take(&mut p.chunks), bytes)
        };

        let f = Arc::clone(&self.file);
        if let Err(err) = tokio::task::spawn_blocking(move || f.sync_data())
            .await
            .map_err(|e| CoreError::Transfer(format!("chunk sync task failed: {e}")))?
        {
            // Keep unsynced indices queued so a retry/final flush can try again.
            let mut p = self.pending.lock().expect("chunk flush mutex poisoned");
            p.chunks.extend(batch);
            p.bytes = p.bytes.saturating_add(batch_bytes);
            return Err(CoreError::Io(err));
        }

        if let Some(store) = &self.store {
            store.mark_chunks_complete(self.id, &batch)?;
        }
        let mut m = self.meta.lock().expect("meta mutex poisoned");
        for &idx in &batch {
            m.unsaved_chunks.remove(&idx);
        }
        m.completed_chunks.extend(batch);
        Ok(())
    }
}

struct WorkerCtx {
    worker_id: usize,
    file: Arc<File>,
    target: DownloadTarget,
    target_host: String,
    request: RequestSpec,
    client: Client,
    limiter: Option<Limiter>,
    global_speed: Option<SpeedLimiter>,
    download_speed: SpeedLimiter,
    prog: Arc<Progress>,
    active_io: Arc<AtomicUsize>,
    flusher: Arc<ChunkFlusher>,
    max_retries: usize,
    header_timeout: Duration,
    idle_timeout: Option<Duration>,
    chunks: Arc<[Chunk]>,
    work: Arc<Mutex<WorkPlan>>,
    cancel: CancellationToken,
}

enum WorkerEnd {
    Done,
    /// The server takes fewer connections than this download has workers.
    TurnedAway,
}

async fn run_one_worker(ctx: WorkerCtx) -> Result<WorkerEnd, CoreError> {
    let work = || ctx.work.lock().expect("work mutex poisoned");
    let mut failures = 0;
    let mut done_at_last_failure = 0;
    loop {
        if ctx.cancel.is_cancelled() {
            return Err(CoreError::Canceled);
        }
        let Some(run) = work().take(ctx.worker_id) else {
            return Ok(WorkerEnd::Done);
        };
        let Err(err) = fetch_run(&ctx, run).await else {
            failures = 0;
            continue;
        };
        if ctx.cancel.is_cancelled() {
            return Err(CoreError::Canceled);
        }

        let saved_some = work().arriving()[ctx.worker_id] != Some(run.next);
        if saved_some {
            failures = 0;
        }
        failures += 1;
        let refused = is_refused(&err);
        let out_of_tries = failures > ctx.max_retries || !is_retryable(&err);

        // When the others got data since the last try, the network is fine and
        // only this connection is unwanted.
        let done = ctx.prog.done();
        let only_this_one = failures > 1 && is_retryable(&err) && done > done_at_last_failure;
        done_at_last_failure = done;
        if (refused || (out_of_tries && only_this_one)) && work().leave(ctx.worker_id) {
            return Ok(if is_busy(&err) {
                WorkerEnd::TurnedAway
            } else {
                WorkerEnd::Done
            });
        }
        if refused || out_of_tries {
            return Err(err);
        }
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(CoreError::Canceled),
            _ = tokio::time::sleep(backoff(failures)) => {}
        }
    }
}

/// Fetches a run of chunks with one request. Stops early, without an error, when
/// another worker took over the rest of the run or a request waits for the slot.
async fn fetch_run(ctx: &WorkerCtx, run: Run) -> Result<(), CoreError> {
    let _permit = match &ctx.limiter {
        Some(l) => Some(l.acquire(&ctx.target_host, &ctx.cancel).await?),
        None => None,
    };
    let _io_guard = ActiveIoGuard::enter(&ctx.active_io);

    let start = ctx.chunks[run.next as usize].start;
    let end = ctx.chunks[run.end as usize - 1].end;
    let mut req = apply_request_headers(
        ctx.client.get(&ctx.target.resolved_url),
        &ctx.request,
        &ctx.target.resolved_url,
    )
    .header(RANGE, format!("bytes={start}-{end}"));
    if let Some(validator) = &ctx.target.validator {
        // If-Range turns a changed remote entity into 200 OK instead of silently
        // splicing bytes from two versions of the file.
        req = req.header(IF_RANGE, validator);
    }

    let res = send_with_header_timeout(req, ctx.header_timeout, &ctx.cancel).await?;
    match res.status() {
        StatusCode::PARTIAL_CONTENT => {}
        StatusCode::OK => return Err(CoreError::ContentChanged),
        _ => return Err(status_error(res, &ctx.cancel).await),
    }
    let hdr = res
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some((got_start, got_end, total)) = parse_content_range(hdr) else {
        return Err(CoreError::Transfer(format!(
            "invalid Content-Range on 206 response: {hdr:?}"
        )));
    };
    if total != ctx.target.size {
        return Err(CoreError::ContentChanged);
    }
    if got_start != start {
        return Err(CoreError::Transfer(format!(
            "unexpected Content-Range start {got_start}, expected {start}"
        )));
    }
    // Accept servers that legitimately cap a single 206 response to fewer bytes
    // than requested, stopping cleanly after the last complete chunk covered.
    let mut served_run = run;
    while served_run.end > served_run.next && ctx.chunks[served_run.end as usize - 1].end > got_end
    {
        served_run.end -= 1;
    }
    if served_run.end == served_run.next {
        return Err(CoreError::Transfer(format!(
            "206 Content-Range ended at {got_end}, shorter than chunk {} (end {})",
            run.next, ctx.chunks[run.next as usize].end
        )));
    }

    let mut unsaved = 0;
    let result = save_chunks(ctx, served_run, res, &mut unsaved).await;
    if unsaved > 0 {
        ctx.prog.add(Some(ctx.worker_id), -(unsaved as i64));
    }
    result
}

async fn flush_write_buf(
    file: &Arc<File>,
    buf: &mut Vec<u8>,
    offset: u64,
) -> Result<(), CoreError> {
    if buf.is_empty() {
        return Ok(());
    }
    let f = Arc::clone(file);
    let mut data = std::mem::take(buf);
    let returned = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        write_all_at(&f, &data, offset)?;
        data.clear();
        Ok(data)
    })
    .await
    .map_err(|e| CoreError::Transfer(format!("write task failed: {e}")))??;
    *buf = returned;
    Ok(())
}

/// Writes the body, which holds the chunks of `run`, to the file. `written` counts
/// the bytes of the chunk that is still incomplete.
async fn save_chunks(
    ctx: &WorkerCtx,
    run: Run,
    mut res: reqwest::Response,
    written: &mut u64,
) -> Result<(), CoreError> {
    let mut index = run.next;
    let mut write_buf = Vec::new();
    let mut buf_start = 0u64;
    loop {
        let Some(mut bytes) =
            next_chunk_cancellable(&mut res, ctx.idle_timeout, &ctx.cancel).await?
        else {
            return Err(CoreError::Transfer(format!(
                "connection closed early in chunk {index}"
            )));
        };
        while !bytes.is_empty() {
            let chunk = ctx.chunks[index as usize];
            let left = (chunk.len() - *written) as usize;
            let part = bytes.split_to(bytes.len().min(left));
            let n = part.len() as u64;
            throttle(
                ctx.global_speed.as_ref(),
                &ctx.download_speed,
                n,
                &ctx.cancel,
            )
            .await?;

            let mut slice = part.as_ref();
            while !slice.is_empty() {
                if write_buf.is_empty() {
                    buf_start = chunk.start + *written;
                }
                let space = WRITE_BUFFER_BYTES.saturating_sub(write_buf.len());
                let take = slice.len().min(space);
                write_buf.extend_from_slice(&slice[..take]);
                slice = &slice[take..];
                *written += take as u64;
                ctx.prog.add(Some(ctx.worker_id), take as i64);
                if write_buf.len() >= WRITE_BUFFER_BYTES {
                    flush_write_buf(&ctx.file, &mut write_buf, buf_start).await?;
                }
            }
            if *written < chunk.len() {
                continue;
            }

            flush_write_buf(&ctx.file, &mut write_buf, buf_start).await?;
            *written = 0;
            let has_more = {
                let mut work = ctx.work.lock().expect("work mutex poisoned");
                work.finish_chunk(ctx.worker_id)
            };
            ctx.flusher.record(index, chunk.len()).await?;
            let slot_wanted = ctx
                .limiter
                .as_ref()
                .is_some_and(|l| l.others_waiting(&ctx.target_host));
            index += 1;
            if !has_more || slot_wanted || index == run.end {
                return Ok(());
            }
        }
    }
}

async fn send_with_header_timeout(
    req: reqwest::RequestBuilder,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, CoreError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(CoreError::Canceled),
        res = tokio::time::timeout(timeout, req.send()) => match res {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(err)) => Err(CoreError::Http(err)),
            Err(_) => Err(CoreError::HeaderTimeout(timeout)),
        },
    }
}

async fn next_chunk_cancellable(
    res: &mut reqwest::Response,
    idle_timeout: Option<Duration>,
    cancel: &CancellationToken,
) -> Result<Option<bytes::Bytes>, CoreError> {
    match idle_timeout {
        Some(limit) => tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(CoreError::Canceled),
            chunk = tokio::time::timeout(limit, res.chunk()) => match chunk {
                Ok(res) => res.map_err(CoreError::Http),
                Err(_) => Err(CoreError::Stalled(limit)),
            },
        },
        None => tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(CoreError::Canceled),
            chunk = res.chunk() => chunk.map_err(CoreError::Http),
        },
    }
}

async fn throttle(
    global: Option<&SpeedLimiter>,
    per_download: &SpeedLimiter,
    bytes: u64,
    cancel: &CancellationToken,
) -> Result<(), CoreError> {
    if let Some(g) = global {
        g.consume(bytes, cancel).await?;
    }
    per_download.consume(bytes, cancel).await
}

fn is_retryable(err: &CoreError) -> bool {
    match err {
        CoreError::ContentChanged
        | CoreError::NotEnoughSpace { .. }
        | CoreError::Canceled
        | CoreError::Paused => false,
        CoreError::HttpStatus { status, .. } => *status >= 500 || *status == 429,
        _ => true,
    }
}

/// The server has too many connections or requests to take this one.
fn is_busy(err: &CoreError) -> bool {
    matches!(
        err,
        CoreError::HttpStatus {
            status: 429 | 503,
            ..
        }
    )
}

/// Asking again right away would get the same answer. Servers also use codes
/// like 403 for one connection too many.
fn is_refused(err: &CoreError) -> bool {
    is_busy(err) || matches!(err, CoreError::HttpStatus { status, .. } if *status < 500)
}

/// Problems that go away by themselves, like a busy server or a lost connection.
fn is_temporary(err: &CoreError) -> bool {
    match err {
        CoreError::HttpStatus { status, .. } => *status >= 500 || is_busy(err),
        CoreError::Stalled(_) | CoreError::Http(_) | CoreError::HeaderTimeout(_) => true,
        _ => false,
    }
}

fn backoff(attempt: usize) -> Duration {
    let shift = (attempt.saturating_sub(1)).min(4) as u32;
    let ms = 500u64.saturating_mul(1u64 << shift);
    Duration::from_millis(ms).min(Duration::from_secs(8))
}

fn spawn_stall_watchdog(
    prog: Arc<Progress>,
    active_io: Arc<AtomicUsize>,
    stalled: Arc<AtomicBool>,
    cancel: CancellationToken,
    done: CancellationToken,
    stall_timeout: Duration,
) -> tokio::task::JoinHandle<()> {
    let tick_dur = (stall_timeout / 4)
        .max(Duration::from_millis(50))
        .min(Duration::from_secs(1));

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tick_dur);
        interval.tick().await; // consume immediate first tick
        let mut last_done = prog.done();
        let mut last_change = Instant::now();

        loop {
            tokio::select! {
                biased;
                _ = done.cancelled() => return,
                _ = interval.tick() => {
                    // Time spent waiting for a connection limiter slot is not a stalled socket.
                    if active_io.load(Ordering::SeqCst) == 0 {
                        last_change = Instant::now();
                        continue;
                    }
                    let now_done = prog.done();
                    if now_done != last_done {
                        last_done = now_done;
                        last_change = Instant::now();
                        continue;
                    }
                    if last_change.elapsed() >= stall_timeout {
                        stalled.store(true, Ordering::SeqCst);
                        cancel.cancel();
                        return;
                    }
                }
            }
        }
    })
}
