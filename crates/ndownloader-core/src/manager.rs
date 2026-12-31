//! Persistent download queue manager sharing one HTTP client, connection
//! limiter, global speed cap, and SQLite database across all downloads.

use crate::client::{
    ClientOptions, DEFAULT_HEADER_TIMEOUT, DEFAULT_RETRY_WAITS, DEFAULT_STALL_TIMEOUT,
    DEFAULT_THREADS, Limiter, SpeedLimiter, build_client,
};
use crate::file::{SpaceReservations, remove_file_checked, reserve_part_file_with};
use crate::store::{NewDownloadRecord, Store};
use crate::transfer::{Download, DownloadConfig, RestoredState};
use crate::{
    Category, CoreError, DownloadId, DownloadSnapshot, DownloadState, PackageId, RequestSpec,
};
use reqwest::Client;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_MAX_ACTIVE: usize = 4;

/// Configuration for [`Manager`].
pub struct ManagerOptions {
    pub max_active: usize,
    pub max_conns: usize,
    pub per_host: usize,
    pub global_speed_limit_bps: u64,
    pub default_threads: usize,
    pub max_retries: usize,
    pub header_timeout: Duration,
    pub stall_timeout: Duration,
    pub retry_waits: Vec<Duration>,
    pub client: Option<Client>,
    pub space: Option<SpaceReservations>,
    pub store: Store,
}

impl ManagerOptions {
    pub fn with_store(store: Store) -> Self {
        Self {
            max_active: DEFAULT_MAX_ACTIVE,
            max_conns: 0,
            per_host: 0,
            global_speed_limit_bps: 0,
            default_threads: DEFAULT_THREADS,
            max_retries: 3,
            header_timeout: DEFAULT_HEADER_TIMEOUT,
            stall_timeout: DEFAULT_STALL_TIMEOUT,
            retry_waits: DEFAULT_RETRY_WAITS.to_vec(),
            client: None,
            space: None,
            store,
        }
    }
}

/// Options for adding one download to a [`Manager`].
#[derive(Clone, Debug)]
pub struct AddOptions {
    pub request: RequestSpec,
    pub dir: PathBuf,
    pub package_id: Option<PackageId>,
    pub category: Option<Category>,
    pub threads: Option<usize>,
    pub chunk_size_override: Option<u64>,
    pub speed_limit_bps: u64,
    pub start_paused: bool,
}

impl AddOptions {
    pub fn new(request: RequestSpec, dir: PathBuf) -> Self {
        Self {
            request,
            dir,
            package_id: None,
            category: None,
            threads: None,
            chunk_size_override: None,
            speed_limit_bps: 0,
            start_paused: false,
        }
    }
}

struct QueueItem {
    id: DownloadId,
    package_id: Option<PackageId>,
    request: RequestSpec,
    download: Arc<Download>,
    state: DownloadState,
    active_ms: u64,
    run_started: Option<Instant>,
    run_cancel: Option<CancellationToken>,
    user_canceled: Option<Arc<AtomicBool>>,
    delete_after_run: Option<Arc<AtomicBool>>,
}

#[derive(Default)]
struct QueueState {
    items: HashMap<DownloadId, QueueItem>,
    order: Vec<DownloadId>,
    scheduler_cancel: Option<CancellationToken>,
    scheduler_gen: u64,
    stopped: bool,
    active_tasks: usize,
    cleanup_errors: Vec<String>,
}

impl QueueState {
    fn part_owned_by_other(&self, exclude: DownloadId, part: &Path) -> bool {
        self.items.iter().any(|(&other_id, other)| {
            other_id != exclude && other.download.part_path().as_deref() == Some(part)
        })
    }

    fn final_owned_by_other(&self, exclude: DownloadId, final_path: &Path) -> bool {
        self.items.iter().any(|(&other_id, other)| {
            other_id != exclude && other.download.info().1.as_deref() == Some(final_path)
        })
    }
}

struct ManagerInner {
    client: Client,
    limiter: Limiter,
    global_speed: SpeedLimiter,
    space: SpaceReservations,
    store: Store,
    max_active: usize,
    default_threads: usize,
    max_retries: usize,
    header_timeout: Duration,
    stall_timeout: Duration,
    retry_waits: Vec<Duration>,
    state: Mutex<QueueState>,
    wakeup: Notify,
}

/// Owns the download queue, shared concurrency/bandwidth limits, and SQLite state.
#[derive(Clone)]
pub struct Manager {
    inner: Arc<ManagerInner>,
}

impl Manager {
    /// Creates a `Manager` and restores any persisted rows from `opts.store`.
    pub fn new(opts: ManagerOptions) -> Result<Self, CoreError> {
        let client = match opts.client {
            Some(c) => c,
            None => build_client(&ClientOptions::default())?,
        };
        let max_active = opts.max_active.max(1);
        let default_threads = opts.default_threads.max(1);
        let limiter = Limiter::new(opts.max_conns, opts.per_host);
        let global_speed = SpeedLimiter::new(opts.global_speed_limit_bps);

        let inner = Arc::new(ManagerInner {
            client,
            limiter,
            global_speed,
            space: opts.space.unwrap_or_default(),
            store: opts.store,
            max_active,
            default_threads,
            max_retries: opts.max_retries,
            header_timeout: opts.header_timeout,
            stall_timeout: opts.stall_timeout,
            retry_waits: opts.retry_waits,
            state: Mutex::new(QueueState::default()),
            wakeup: Notify::new(),
        });

        inner.restore_from_store()?;
        Ok(Self { inner })
    }

    /// Enqueues a new download, persists it to SQLite, and returns its ID.
    pub fn add(&self, opts: AddOptions) -> Result<DownloadId, CoreError> {
        let threads = opts.threads.unwrap_or(self.inner.default_threads).max(1);
        let category = opts.category.unwrap_or(Category::General);

        let id = self.inner.store.insert_download(&NewDownloadRecord {
            package_id: opts.package_id,
            category,
            request: opts.request.clone(),
            dir: opts.dir.clone(),
            threads,
            chunk_size_override: opts.chunk_size_override,
            speed_limit_bps: opts.speed_limit_bps,
        })?;

        let initial_state = if opts.start_paused {
            self.inner.store.update_state(id, &DownloadState::Paused)?;
            DownloadState::Paused
        } else {
            DownloadState::Queued
        };

        let download = Arc::new(Download::new(self.inner.build_download_config(
            id,
            opts.request.clone(),
            opts.dir,
            category,
            opts.category.is_none(),
            threads,
            opts.chunk_size_override,
            opts.speed_limit_bps,
        )));

        {
            let mut st = self.inner.state.lock().expect("queue mutex poisoned");
            st.items.insert(
                id,
                QueueItem {
                    id,
                    package_id: opts.package_id,
                    request: opts.request,
                    download,
                    state: initial_state,
                    active_ms: 0,
                    run_started: None,
                    run_cancel: None,
                    user_canceled: None,
                    delete_after_run: None,
                },
            );
            st.order.push(id);
        }
        self.inner.wakeup.notify_waiters();
        Ok(id)
    }

    /// Starts (or restarts after cancellation) the queue scheduler in the
    /// background until `cancel` fires.
    pub fn start(&self, cancel: CancellationToken) {
        let generation = {
            let mut st = self.inner.state.lock().expect("queue mutex poisoned");
            if st
                .scheduler_cancel
                .as_ref()
                .is_some_and(|active| !active.is_cancelled())
            {
                return;
            }
            st.scheduler_gen = st.scheduler_gen.wrapping_add(1);
            st.scheduler_cancel = Some(cancel.clone());
            st.stopped = false;
            st.scheduler_gen
        };

        let inner_cancel = Arc::clone(&self.inner);
        let cancel_watch = cancel.clone();
        tokio::spawn(async move {
            cancel_watch.cancelled().await;
            inner_cancel.wakeup.notify_waiters();
        });

        let inner_loop = Arc::clone(&self.inner);
        tokio::spawn(async move {
            inner_loop.scheduler_loop(cancel, generation).await;
        });
    }

    /// Pauses a running or queued download without failing it.
    pub fn pause(&self, id: DownloadId) -> Result<(), CoreError> {
        let running_download = {
            let mut st = self.inner.state.lock().expect("queue mutex poisoned");
            let item = st.items.get_mut(&id).ok_or(CoreError::NoSuchDownload(id))?;
            match &item.state {
                DownloadState::Running => Some(Arc::clone(&item.download)),
                DownloadState::Queued => {
                    item.state = DownloadState::Paused;
                    self.inner.store.update_state(id, &DownloadState::Paused)?;
                    None
                }
                _ => return Err(CoreError::NotRunning),
            }
        };

        if let Some(d) = running_download {
            // The item task records Paused and persists it once `run` unwinds.
            return d.pause();
        }

        self.inner.wakeup.notify_waiters();
        Ok(())
    }

    /// Returns a paused download to the queue.
    pub fn resume(&self, id: DownloadId) -> Result<(), CoreError> {
        {
            let mut st = self.inner.state.lock().expect("queue mutex poisoned");
            let item = st.items.get_mut(&id).ok_or(CoreError::NoSuchDownload(id))?;
            if item.state != DownloadState::Paused {
                return Err(CoreError::InvalidState(id, item.state.label()));
            }
            item.state = DownloadState::Queued;
            self.inner.store.update_state(id, &DownloadState::Queued)?;
        }
        self.inner.wakeup.notify_waiters();
        Ok(())
    }

    /// Returns a settled (`Done`, `Failed`, or `Canceled`) download to the queue.
    ///
    /// Retrying a `Done` download clears its saved path and chunks so it forks
    /// into `name (1).ext` instead of overwriting the completed file.
    pub fn retry(&self, id: DownloadId) -> Result<(), CoreError> {
        {
            let mut st = self.inner.state.lock().expect("queue mutex poisoned");
            let item = st.items.get_mut(&id).ok_or(CoreError::NoSuchDownload(id))?;
            if !item.state.is_terminal() {
                return Err(CoreError::InvalidState(id, item.state.label()));
            }
            if item.state == DownloadState::Done {
                self.inner.store.reset_for_fresh_download(id)?;
                item.download.reset_for_fresh_download();
            } else {
                self.inner.store.update_state(id, &DownloadState::Queued)?;
            }
            item.state = DownloadState::Queued;
        }
        self.inner.wakeup.notify_waiters();
        Ok(())
    }

    /// Stops a download terminally and deletes its unfinished file, so a later
    /// `retry` starts from the beginning. `pause` keeps the file.
    pub fn cancel(&self, id: DownloadId) -> Result<(), CoreError> {
        let action = {
            let mut st = self.inner.state.lock().expect("queue mutex poisoned");
            let is_running = {
                let item = st.items.get(&id).ok_or(CoreError::NoSuchDownload(id))?;
                if item.state.is_terminal() {
                    return Ok(());
                }
                item.state == DownloadState::Running
            };

            if is_running {
                let item = st.items.get_mut(&id).expect("checked above");
                if let Some(flag) = &item.user_canceled {
                    flag.store(true, Ordering::SeqCst);
                }
                (item.run_cancel.clone(), None)
            } else {
                let part = st.items[&id].download.part_path();
                let delete_disk = part
                    .as_deref()
                    .is_some_and(|p| !st.part_owned_by_other(id, p));
                let item = st.items.get_mut(&id).expect("checked above");
                item.state = DownloadState::Canceled;
                self.inner
                    .store
                    .update_state(id, &DownloadState::Canceled)?;
                (None, Some((Arc::clone(&item.download), delete_disk)))
            }
        };

        if let Some(tok) = action.0 {
            tok.cancel();
            return Ok(());
        }

        let delete_res = if let Some((download, delete_disk)) = action.1 {
            download.clear_unfinished_file(delete_disk)
        } else {
            Ok(())
        };

        self.inner.wakeup.notify_waiters();
        delete_res
    }

    /// Removes a download from the queue and SQLite. An unfinished file is always
    /// deleted, since nothing can resume it any more. `delete_files` also deletes
    /// the finished file.
    ///
    /// Safe to call from any thread, including outside a Tokio runtime.
    pub fn remove(&self, id: DownloadId, delete_files: bool) -> Result<(), CoreError> {
        let (was_running, was_done, cancel_token, part, final_path, final_shared) = {
            let mut st = self.inner.state.lock().expect("queue mutex poisoned");
            let Some(item) = st.items.remove(&id) else {
                return Err(CoreError::NoSuchDownload(id));
            };
            st.order.retain(|&x| x != id);
            let was_running = item.state == DownloadState::Running;
            let was_done = item.state == DownloadState::Done;
            if was_running
                && delete_files
                && let Some(flag) = &item.delete_after_run
            {
                flag.store(true, Ordering::SeqCst);
            }
            let cancel_token = item.run_cancel;
            // Never delete a `.ndpart` file for a completed download (even for
            // legacy rows loaded from older DBs that still stored `part_path`).
            // Nor one that another row now owns, if this one's was deleted by hand.
            let part = item
                .download
                .part_path()
                .filter(|part| !was_done && !st.part_owned_by_other(id, part));
            let (_, final_path, _) = item.download.info();
            let final_shared = final_path
                .as_deref()
                .is_some_and(|fp| st.final_owned_by_other(id, fp));
            (
                was_running,
                was_done,
                cancel_token,
                part,
                final_path,
                final_shared,
            )
        };

        self.inner.store.delete_download(id)?;

        if let Some(tok) = cancel_token {
            tok.cancel();
        }

        let delete_res = if !was_running {
            let completed_path = (delete_files && was_done && !final_shared)
                .then_some(final_path)
                .flatten();
            remove_files(part.as_deref(), completed_path.as_deref())
        } else {
            Ok(())
        };

        self.inner.wakeup.notify_waiters();
        delete_res
    }

    pub fn set_global_speed_limit_bps(&self, limit_bps: u64) {
        self.inner.global_speed.set_limit_bps(limit_bps);
    }

    pub fn global_speed_limit_bps(&self) -> u64 {
        self.inner.global_speed.limit_bps()
    }

    pub fn client(&self) -> Client {
        self.inner.client.clone()
    }

    pub fn limiter(&self) -> Limiter {
        self.inner.limiter.clone()
    }

    pub fn global_speed(&self) -> SpeedLimiter {
        self.inner.global_speed.clone()
    }

    pub fn space(&self) -> SpaceReservations {
        self.inner.space.clone()
    }

    pub fn header_timeout(&self) -> Duration {
        self.inner.header_timeout
    }

    /// Returns and clears any file-cleanup errors reported after a running
    /// download was canceled or removed.
    pub fn take_cleanup_errors(&self) -> Vec<String> {
        std::mem::take(
            &mut self
                .inner
                .state
                .lock()
                .expect("queue mutex poisoned")
                .cleanup_errors,
        )
    }

    pub fn set_download_speed_limit_bps(
        &self,
        id: DownloadId,
        limit_bps: u64,
    ) -> Result<(), CoreError> {
        let download = {
            let st = self.inner.state.lock().expect("queue mutex poisoned");
            let item = st.items.get(&id).ok_or(CoreError::NoSuchDownload(id))?;
            Arc::clone(&item.download)
        };
        download.set_speed_limit_bps(limit_bps);
        self.inner.store.update_speed_limit(id, limit_bps)?;
        Ok(())
    }

    /// Returns a snapshot of the queue in insertion order without holding the
    /// queue lock while reading per-download progress atomics.
    pub fn snapshot(&self) -> Vec<DownloadSnapshot> {
        struct PendingSnap {
            id: DownloadId,
            package_id: Option<PackageId>,
            request: RequestSpec,
            state: DownloadState,
            active_ms: u64,
            run_started: Option<Instant>,
            download: Arc<Download>,
        }

        let pending: Vec<PendingSnap> = {
            let st = self.inner.state.lock().expect("queue mutex poisoned");
            st.order
                .iter()
                .filter_map(|id| st.items.get(id))
                .map(|it| PendingSnap {
                    id: it.id,
                    package_id: it.package_id,
                    request: it.request.clone(),
                    state: it.state.clone(),
                    active_ms: it.active_ms,
                    run_started: it.run_started,
                    download: Arc::clone(&it.download),
                })
                .collect()
        };

        pending
            .into_iter()
            .map(|p| {
                let (target, output_path, category) = p.download.info();
                DownloadSnapshot {
                    id: p.id,
                    package_id: p.package_id,
                    category,
                    request: p.request,
                    target,
                    output_path,
                    state: p.state,
                    progress: p.download.progress_snapshot(),
                    active_ms: p.active_ms.saturating_add(
                        p.run_started
                            .map_or(0, |start| start.elapsed().as_millis() as u64),
                    ),
                    speed_limit_bps: p.download.speed_limit_bps(),
                }
            })
            .collect()
    }

    /// Blocks until every download is terminal (or the scheduler stopped) AND
    /// every active download task has unwound and flushed state to SQLite.
    ///
    /// A paused download holds `wait` open until resumed, cancelled, or the
    /// scheduler's `CancellationToken` is cancelled.
    pub async fn wait(&self) -> Result<(), CoreError> {
        loop {
            let notified = self.inner.wakeup.notified();
            tokio::pin!(notified);
            {
                let st = self.inner.state.lock().expect("queue mutex poisoned");
                let idle = st.items.values().all(|it| it.state.is_terminal());
                if (idle || st.stopped) && st.active_tasks == 0 {
                    return summarize_queue(&st);
                }
                notified.as_mut().enable();
            }
            notified.await;
        }
    }
}

impl ManagerInner {
    #[allow(clippy::too_many_arguments)]
    fn build_download_config(
        self: &Arc<Self>,
        id: DownloadId,
        request: RequestSpec,
        dir: PathBuf,
        category: Category,
        infer_category: bool,
        threads: usize,
        chunk_size_override: Option<u64>,
        speed_limit_bps: u64,
    ) -> DownloadConfig {
        let weak: Weak<Self> = Arc::downgrade(self);
        DownloadConfig {
            id,
            request,
            dir,
            category,
            infer_category,
            threads,
            chunk_size_override,
            max_retries: self.max_retries,
            header_timeout: self.header_timeout,
            stall_timeout: self.stall_timeout,
            retry_waits: self.retry_waits.clone(),
            client: self.client.clone(),
            limiter: Some(self.limiter.clone()),
            global_speed: Some(self.global_speed.clone()),
            download_speed: SpeedLimiter::new(speed_limit_bps),
            store: Some(self.store.clone()),
            space: Some(self.space.clone()),
            reserve_part: Some(Arc::new(move |owner, dir, name| match weak.upgrade() {
                Some(inner) => inner.reserve_part_for(owner, dir, name),
                None => reserve_part_file_with(dir, name, |_| false),
            })),
        }
    }

    /// Under a single hold of the queue-state lock: skips any `.ndpart` name
    /// claimed by another `Running` download (including probing or waiting to
    /// retry), atomically creates the new `.ndpart`, and clears stale claims
    /// from any non-running rows still pointing at that path.
    fn reserve_part_for(
        &self,
        owner: DownloadId,
        dir: &Path,
        name: &str,
    ) -> std::io::Result<(PathBuf, PathBuf, std::fs::File)> {
        let st = self.state.lock().expect("queue mutex poisoned");
        let (final_path, part, file) = reserve_part_file_with(dir, name, |candidate_part| {
            st.items.iter().any(|(&other_id, other)| {
                other_id != owner
                    && other.state == DownloadState::Running
                    && other.download.part_path().as_deref() == Some(candidate_part)
            })
        })?;
        for (&other_id, other) in &st.items {
            if other_id != owner
                && other.state != DownloadState::Running
                && other.state != DownloadState::Done
                && other.download.part_path().as_deref() == Some(part.as_path())
            {
                let _ = other.download.clear_unfinished_file(false);
            }
        }
        Ok((final_path, part, file))
    }

    fn restore_from_store(self: &Arc<Self>) -> Result<(), CoreError> {
        let mut records = self.store.load_all()?;

        // Legacy databases (e.g. from v0.5.1) may contain multiple non-Done rows
        // claiming the same `.ndpart` path. Since we cannot know which row wrote
        // the bytes on disk, clear saved chunks on all of them and let only the
        // first row keep `part_path` (with `final_path` cleared so resume starts
        // fresh while cancel/remove can still delete the leftover file).
        let mut by_part: HashMap<PathBuf, Vec<usize>> = HashMap::new();
        for (idx, rec) in records.iter().enumerate() {
            if rec.state != DownloadState::Done
                && let Some(part) = &rec.part_path
            {
                by_part.entry(part.clone()).or_default().push(idx);
            }
        }
        let mut cleared_chunks_ids = std::collections::HashSet::new();
        for indices in by_part.values().filter(|v| v.len() > 1) {
            for (pos, &idx) in indices.iter().enumerate() {
                let rec = &mut records[idx];
                cleared_chunks_ids.insert(rec.id);
                if pos == 0 {
                    rec.final_path = None;
                    self.store.reset_ambiguous_part_owner(rec.id)?;
                } else {
                    rec.part_path = None;
                    rec.final_path = None;
                    self.store.clear_unfinished_file(rec.id)?;
                }
            }
        }

        let mut st = self.state.lock().expect("queue mutex poisoned");
        for rec in records {
            let completed_chunks = if cleared_chunks_ids.contains(&rec.id) {
                std::collections::HashSet::new()
            } else {
                self.store.load_completed_chunks(rec.id)?
            };
            let cfg = self.build_download_config(
                rec.id,
                rec.request.clone(),
                rec.dir,
                rec.category,
                rec.category == Category::General,
                rec.threads,
                rec.chunk_size_override,
                rec.speed_limit_bps,
            );
            let restored = RestoredState {
                target: rec.target,
                final_path: rec.final_path,
                part_path: (rec.state != DownloadState::Done)
                    .then_some(rec.part_path)
                    .flatten(),
                chunk_size: rec.chunk_size,
                completed_chunks,
                is_done: rec.state == DownloadState::Done,
            };
            let download = Arc::new(Download::with_restored(cfg, Some(restored)));
            st.order.push(rec.id);
            st.items.insert(
                rec.id,
                QueueItem {
                    id: rec.id,
                    package_id: rec.package_id,
                    request: rec.request,
                    download,
                    state: rec.state,
                    active_ms: rec.active_ms,
                    run_started: None,
                    run_cancel: None,
                    user_canceled: None,
                    delete_after_run: None,
                },
            );
        }
        Ok(())
    }

    async fn scheduler_loop(self: Arc<Self>, cancel: CancellationToken, generation: u64) {
        loop {
            let notified = self.wakeup.notified();
            tokio::pin!(notified);
            {
                let mut st = self.state.lock().expect("queue mutex poisoned");
                if cancel.is_cancelled() || st.scheduler_gen != generation {
                    if st.scheduler_gen == generation {
                        st.stopped = true;
                    }
                    break;
                }
                self.schedule_locked(&mut st, &cancel);
                notified.as_mut().enable();
            }
            notified.await;
        }
        self.wakeup.notify_waiters();
    }

    fn schedule_locked(self: &Arc<Self>, st: &mut QueueState, cancel: &CancellationToken) {
        let mut active = st
            .items
            .values()
            .filter(|it| it.state == DownloadState::Running)
            .count();

        let order = st.order.clone();
        for id in order {
            if active >= self.max_active {
                return;
            }
            let Some(item) = st.items.get_mut(&id) else {
                continue;
            };
            if item.state != DownloadState::Queued {
                continue;
            }
            item.state = DownloadState::Running;
            item.run_started = Some(Instant::now());
            let item_cancel = cancel.child_token();
            let user_canceled = Arc::new(AtomicBool::new(false));
            let delete_after_run = Arc::new(AtomicBool::new(false));
            item.run_cancel = Some(item_cancel.clone());
            item.user_canceled = Some(Arc::clone(&user_canceled));
            item.delete_after_run = Some(Arc::clone(&delete_after_run));
            let download = Arc::clone(&item.download);
            st.active_tasks += 1;
            active += 1;

            let _ = self.store.update_state(id, &DownloadState::Running);

            let inner = Arc::clone(self);
            let queue_cancel = cancel.clone();
            tokio::spawn(async move {
                let outcome = download.run(item_cancel).await;
                let completed = outcome.is_ok();
                let next_state = match outcome {
                    Ok(()) => DownloadState::Done,
                    Err(CoreError::Paused) => DownloadState::Paused,
                    Err(CoreError::Canceled) => {
                        // On app quit (queue cancel without user cancel), save resumable
                        // or still-probing downloads as Paused so Resume All picks them up.
                        if queue_cancel.is_cancelled()
                            && !user_canceled.load(Ordering::SeqCst)
                            && download.is_resumable_or_probing()
                        {
                            DownloadState::Paused
                        } else {
                            DownloadState::Canceled
                        }
                    }
                    Err(err) => DownloadState::Failed {
                        message: err.to_string(),
                    },
                };

                // `download.run` has unwound, so its file handles are closed.
                // If a still-present row ended as `Canceled`, keep it `Running`
                // until its `.ndpart` is deleted below so `remove()`, `retry()`,
                // and other downloads cannot race with the delete.
                let (defer_canceled, clear_part, delete_part, final_to_delete) = {
                    let mut st = inner.state.lock().expect("queue mutex poisoned");
                    let part_shared = download
                        .part_path()
                        .as_deref()
                        .is_some_and(|p| st.part_owned_by_other(id, p));
                    if let Some(it) = st.items.get_mut(&id) {
                        if let Some(started) = it.run_started.take() {
                            it.active_ms = it
                                .active_ms
                                .saturating_add(started.elapsed().as_millis() as u64);
                            let _ = inner.store.update_active_ms(id, it.active_ms);
                        }
                        if next_state == DownloadState::Canceled {
                            (true, true, !part_shared, None)
                        } else {
                            it.run_cancel = None;
                            it.user_canceled = None;
                            it.delete_after_run = None;
                            it.state = next_state.clone();
                            if next_state == DownloadState::Done {
                                it.request.cookies = None;
                                download.clear_cookies();
                            }
                            let _ = inner.store.update_state(id, &next_state);
                            (false, false, false, None)
                        }
                    } else {
                        let delete_finished = delete_after_run.load(Ordering::SeqCst);
                        let final_path = (delete_finished && completed)
                            .then(|| download.info().1)
                            .flatten()
                            .filter(|fp| !st.final_owned_by_other(id, fp));
                        (false, !completed, !completed && !part_shared, final_path)
                    }
                };

                let part_for_msg = download.part_path();
                let mut cleanup_err = None;
                if clear_part && let Err(err) = download.clear_unfinished_file(delete_part) {
                    let name = part_for_msg
                        .as_deref()
                        .and_then(|p| p.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "unfinished file".into());
                    eprintln!("ndownloader: failed to remove {name}: {err}");
                    cleanup_err = Some(format!("Could not delete {name}: {err}"));
                }
                if let Some(final_path) = final_to_delete
                    && let Err(err) = remove_files(None, Some(&final_path))
                {
                    let name = final_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "finished file".into());
                    eprintln!("ndownloader: failed to remove {name}: {err}");
                    cleanup_err.get_or_insert_with(|| format!("Could not delete {name}: {err}"));
                }

                {
                    let mut st = inner.state.lock().expect("queue mutex poisoned");
                    if defer_canceled && let Some(it) = st.items.get_mut(&id) {
                        it.run_cancel = None;
                        it.user_canceled = None;
                        it.delete_after_run = None;
                        it.state = DownloadState::Canceled;
                        let _ = inner.store.update_state(id, &DownloadState::Canceled);
                    }
                    if let Some(msg) = cleanup_err {
                        st.cleanup_errors.push(msg);
                    }
                    st.active_tasks = st.active_tasks.saturating_sub(1);
                }
                inner.wakeup.notify_waiters();
            });
        }
    }
}

fn summarize_queue(st: &QueueState) -> Result<(), CoreError> {
    let mut failed = 0usize;
    let mut canceled = 0usize;
    for item in st.items.values() {
        match item.state {
            DownloadState::Failed { .. } => failed += 1,
            DownloadState::Canceled => canceled += 1,
            _ => {}
        }
    }
    match (failed, canceled) {
        (0, 0) => Ok(()),
        (f, 0) => Err(CoreError::Transfer(format!("{f} download(s) failed"))),
        (0, c) => Err(CoreError::Transfer(format!("{c} download(s) canceled"))),
        (f, c) => Err(CoreError::Transfer(format!(
            "{f} download(s) failed, {c} canceled"
        ))),
    }
}

fn remove_files(part: Option<&Path>, final_path: Option<&Path>) -> Result<(), CoreError> {
    let mut first_err: Option<std::io::Error> = None;
    for path in [part, final_path].into_iter().flatten() {
        if let Err(err) = remove_file_checked(path)
            && first_err.is_none()
        {
            first_err = Some(err);
        }
    }
    match first_err {
        Some(err) => Err(CoreError::Io(err)),
        None => Ok(()),
    }
}
