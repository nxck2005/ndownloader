//! LinkGrabber: URL extraction, concurrent probing, duplicate checks, and package grouping.

use crate::client::{Limiter, host_of};
use crate::filename::{part_path, resolve_filename};
use crate::manager::{AddOptions, Manager};
use crate::probe::probe;
use crate::{Category, CoreError, PackageId, RequestSpec};
use reqwest::Client;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_CONCURRENT_PROBES: usize = 4;

/// Monotonic identifier for a grabbed link item. Never reused.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct GrabItemId(pub i64);

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GrabStatus {
    Probing,
    Online,
    Offline { message: String },
}

impl GrabStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Probing => "Probing...",
            Self::Online => "Online",
            Self::Offline { .. } => "Offline",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DuplicateStatus {
    None,
    InQueue,
    OnDisk,
}

impl DuplicateStatus {
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::InQueue => Some("In queue"),
            Self::OnDisk => Some("On disk"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct GrabItem {
    pub id: GrabItemId,
    pub package_id: PackageId,
    pub request: RequestSpec,
    pub filename: String,
    pub category: Category,
    pub size: Option<u64>,
    pub resumable: bool,
    pub status: GrabStatus,
    pub duplicate: DuplicateStatus,
    pub selected: bool,
}

#[derive(Clone, Debug)]
pub struct GrabPackage {
    pub id: PackageId,
    pub group_key: String,
    pub name: String,
    pub dir: PathBuf,
    pub collapsed: bool,
    pub items: Vec<GrabItem>,
}

impl GrabPackage {
    pub fn total_known_size(&self) -> u64 {
        self.items.iter().filter_map(|it| it.size).sum()
    }

    pub fn selected_count(&self) -> usize {
        self.items.iter().filter(|it| it.selected).count()
    }
}

/// Extracts deduplicated `http://` and `https://` URLs from arbitrary text
/// (clipboard dumps, markdown, HTML snippets, or plain newline lists).
pub fn extract_urls(raw: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for token in raw.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`'))
    {
        let Some(pos) = find_http_scheme(token) else {
            continue;
        };
        let candidate = trim_trailing_url_punct(&token[pos..]);
        let Ok(parsed) = Url::parse(candidate) else {
            continue;
        };
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            continue;
        }
        let clean: String = parsed.into();
        if seen.insert(clean) {
            out.push(candidate.to_string());
        }
    }
    out
}

fn find_http_scheme(s: &str) -> Option<usize> {
    let lower = s.to_ascii_lowercase();
    match (lower.find("https://"), lower.find("http://")) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn trim_trailing_url_punct(mut s: &str) -> &str {
    loop {
        let next = s.trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if next.len() != s.len() {
            s = next;
            continue;
        }
        if let Some(stripped) = s.strip_suffix(')')
            && count_char(stripped, '(') < count_char(s, ')')
        {
            s = stripped;
            continue;
        }
        if let Some(stripped) = s.strip_suffix(']')
            && count_char(stripped, '[') < count_char(s, ']')
        {
            s = stripped;
            continue;
        }
        return s;
    }
}

fn count_char(s: &str, ch: char) -> usize {
    s.chars().filter(|&c| c == ch).count()
}

struct GrabberState {
    next_pkg_id: i64,
    next_item_id: i64,
    packages: Vec<GrabPackage>,
}

struct GrabberInner {
    client: Client,
    limiter: Limiter,
    header_timeout: Duration,
    manager: Manager,
    probe_slots: Arc<Semaphore>,
    cancel: CancellationToken,
    state: Mutex<GrabberState>,
}

/// UI-agnostic LinkGrabber controller sharing the Manager's HTTP client and limiter.
#[derive(Clone)]
pub struct LinkGrabber {
    inner: Arc<GrabberInner>,
}

impl LinkGrabber {
    pub fn new(manager: Manager) -> Self {
        Self {
            inner: Arc::new(GrabberInner {
                client: manager.client(),
                limiter: manager.limiter(),
                header_timeout: manager.header_timeout(),
                manager,
                probe_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_PROBES)),
                cancel: CancellationToken::new(),
                state: Mutex::new(GrabberState {
                    next_pkg_id: 1,
                    next_item_id: 1,
                    packages: Vec::new(),
                }),
            }),
        }
    }

    /// Submits raw URLs into LinkGrabber, groups them into packages, marks
    /// queue/disk duplicates, and probes them concurrently when a Tokio runtime
    /// is available. Returns how many new URLs were added.
    pub fn submit_urls(&self, urls: Vec<String>, default_dir: PathBuf) -> usize {
        let specs: Vec<RequestSpec> = urls.into_iter().map(RequestSpec::new).collect();
        self.submit_requests(specs, default_dir)
    }

    pub fn submit_requests(&self, requests: Vec<RequestSpec>, default_dir: PathBuf) -> usize {
        if requests.is_empty() {
            return 0;
        }

        let queue_snaps = self.inner.manager.snapshot();
        let queue_urls: HashSet<String> = queue_snaps
            .iter()
            .flat_map(|s| {
                let mut v = vec![s.request.url.clone()];
                if let Some(t) = &s.target {
                    v.push(t.resolved_url.clone());
                }
                v
            })
            .collect();

        let mut to_probe: Vec<(GrabItemId, RequestSpec, PathBuf)> = Vec::new();
        {
            let mut st = self.inner.state.lock().expect("grabber mutex poisoned");
            let existing: HashSet<String> = st
                .packages
                .iter()
                .flat_map(|p| p.items.iter().map(|i| i.request.url.clone()))
                .collect();

            for req in requests {
                if existing.contains(&req.url) || to_probe.iter().any(|(_, r, _)| r.url == req.url)
                {
                    continue;
                }

                let (group_key, pkg_name) = package_key_and_name(&req.url);
                let pkg_idx = match st.packages.iter().position(|p| p.group_key == group_key) {
                    Some(idx) => idx,
                    None => {
                        let id = PackageId(st.next_pkg_id);
                        st.next_pkg_id += 1;
                        st.packages.push(GrabPackage {
                            id,
                            group_key,
                            name: pkg_name,
                            dir: default_dir.clone(),
                            collapsed: false,
                            items: Vec::new(),
                        });
                        st.packages.len() - 1
                    }
                };

                let item_id = GrabItemId(st.next_item_id);
                st.next_item_id += 1;

                let pkg_id = st.packages[pkg_idx].id;
                let pkg_dir = st.packages[pkg_idx].dir.clone();
                let filename = resolve_filename(None, &req.url, req.suggested_filename.as_deref());
                let category = Category::from_filename(&filename);
                let duplicate = detect_duplicate(&req.url, &filename, &pkg_dir, &queue_urls);

                st.packages[pkg_idx].items.push(GrabItem {
                    id: item_id,
                    package_id: pkg_id,
                    request: req.clone(),
                    filename,
                    category,
                    size: None,
                    resumable: false,
                    status: GrabStatus::Probing,
                    duplicate,
                    selected: duplicate == DuplicateStatus::None,
                });
                to_probe.push((item_id, req, pkg_dir));
            }
        }

        let added = to_probe.len();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            for (item_id, req, dir) in to_probe {
                let inner = Arc::clone(&self.inner);
                handle.spawn(async move {
                    inner.probe_one(item_id, req, dir).await;
                });
            }
        }
        added
    }

    pub fn snapshot(&self) -> Vec<GrabPackage> {
        self.inner
            .state
            .lock()
            .expect("grabber mutex poisoned")
            .packages
            .clone()
    }

    pub fn total_count(&self) -> usize {
        self.inner
            .state
            .lock()
            .expect("grabber mutex poisoned")
            .packages
            .iter()
            .map(|p| p.items.len())
            .sum()
    }

    pub fn selected_count(&self) -> usize {
        self.inner
            .state
            .lock()
            .expect("grabber mutex poisoned")
            .packages
            .iter()
            .map(GrabPackage::selected_count)
            .sum()
    }

    pub fn rename_package(&self, pkg_id: PackageId, name: String) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut st = self.inner.state.lock().expect("grabber mutex poisoned");
        if let Some(pkg) = st.packages.iter_mut().find(|p| p.id == pkg_id) {
            pkg.name = trimmed.to_string();
        }
    }

    pub fn set_package_dir(&self, pkg_id: PackageId, dir: PathBuf) {
        let mut st = self.inner.state.lock().expect("grabber mutex poisoned");
        if let Some(pkg) = st.packages.iter_mut().find(|p| p.id == pkg_id) {
            pkg.dir = dir.clone();
            for item in &mut pkg.items {
                if item.duplicate != DuplicateStatus::InQueue {
                    item.duplicate = if disk_exists(&dir, &item.filename) {
                        DuplicateStatus::OnDisk
                    } else {
                        DuplicateStatus::None
                    };
                }
            }
        }
    }

    pub fn toggle_package_collapsed(&self, pkg_id: PackageId) {
        let mut st = self.inner.state.lock().expect("grabber mutex poisoned");
        if let Some(pkg) = st.packages.iter_mut().find(|p| p.id == pkg_id) {
            pkg.collapsed = !pkg.collapsed;
        }
    }

    pub fn set_package_selected(&self, pkg_id: PackageId, selected: bool) {
        let mut st = self.inner.state.lock().expect("grabber mutex poisoned");
        if let Some(pkg) = st.packages.iter_mut().find(|p| p.id == pkg_id) {
            for item in &mut pkg.items {
                item.selected = selected;
            }
        }
    }

    pub fn toggle_item_selected(&self, item_id: GrabItemId) {
        let mut st = self.inner.state.lock().expect("grabber mutex poisoned");
        for pkg in &mut st.packages {
            if let Some(item) = pkg.items.iter_mut().find(|i| i.id == item_id) {
                item.selected = !item.selected;
                return;
            }
        }
    }

    pub fn remove_item(&self, item_id: GrabItemId) {
        let mut st = self.inner.state.lock().expect("grabber mutex poisoned");
        for pkg in &mut st.packages {
            pkg.items.retain(|i| i.id != item_id);
        }
        st.packages.retain(|p| !p.items.is_empty());
    }

    pub fn remove_package(&self, pkg_id: PackageId) {
        let mut st = self.inner.state.lock().expect("grabber mutex poisoned");
        st.packages.retain(|p| p.id != pkg_id);
    }

    /// Drops items that failed probing (`Offline`) or duplicate an existing file/queue item.
    pub fn remove_offline_and_duplicates(&self) -> usize {
        let mut st = self.inner.state.lock().expect("grabber mutex poisoned");
        let before: usize = st.packages.iter().map(|p| p.items.len()).sum();
        for pkg in &mut st.packages {
            pkg.items.retain(|item| {
                !matches!(item.status, GrabStatus::Offline { .. })
                    && item.duplicate == DuplicateStatus::None
            });
        }
        st.packages.retain(|p| !p.items.is_empty());
        let after: usize = st.packages.iter().map(|p| p.items.len()).sum();
        before - after
    }

    pub fn clear(&self) {
        self.inner
            .state
            .lock()
            .expect("grabber mutex poisoned")
            .packages
            .clear();
    }

    /// Moves all selected non-offline items into `Manager` and removes each
    /// item from LinkGrabber only after it is successfully queued. If an insert
    /// fails partway, remaining items stay in LinkGrabber with their package
    /// name and folder intact.
    pub fn start_selected(&self, start_paused: bool) -> Result<usize, CoreError> {
        self.start_selected_where(start_paused, |_| true)
    }

    /// Like [`Self::start_selected`], but starts only selected non-offline
    /// items for which `predicate` returns `true`, leaving non-matching items
    /// untouched in LinkGrabber with their selection preserved.
    pub fn start_selected_where(
        &self,
        start_paused: bool,
        mut predicate: impl FnMut(&GrabItem) -> bool,
    ) -> Result<usize, CoreError> {
        let candidates: Vec<(PackageId, GrabItemId, PathBuf, RequestSpec, Category)> = {
            let st = self.inner.state.lock().expect("grabber mutex poisoned");
            let mut picked = Vec::new();
            for pkg in &st.packages {
                for item in &pkg.items {
                    if item.selected
                        && !matches!(item.status, GrabStatus::Offline { .. })
                        && predicate(item)
                    {
                        picked.push((
                            pkg.id,
                            item.id,
                            pkg.dir.clone(),
                            item.request.clone(),
                            item.category,
                        ));
                    }
                }
            }
            picked
        };

        let mut added = 0usize;
        for (pkg_id, item_id, dir, request, category) in candidates {
            let mut opts = AddOptions::new(request, dir);
            opts.package_id = Some(pkg_id);
            opts.category = Some(category);
            opts.start_paused = start_paused;
            self.inner.manager.add(opts)?;
            self.remove_item(item_id);
            added += 1;
        }
        Ok(added)
    }

    pub fn cancel_probes(&self) {
        self.inner.cancel.cancel();
    }
}

impl GrabberInner {
    async fn probe_one(&self, item_id: GrabItemId, req: RequestSpec, dir: PathBuf) {
        let Ok(_slot) = self.probe_slots.acquire().await else {
            return;
        };
        let res = probe(
            &self.client,
            Some(&self.limiter),
            &req,
            self.header_timeout,
            &self.cancel,
        )
        .await;

        let queue_snaps = self.manager.snapshot();
        let queue_urls: HashSet<String> = queue_snaps
            .iter()
            .flat_map(|s| {
                let mut v = vec![s.request.url.clone()];
                if let Some(t) = &s.target {
                    v.push(t.resolved_url.clone());
                }
                v
            })
            .collect();

        let mut st = self.state.lock().expect("grabber mutex poisoned");
        for pkg in &mut st.packages {
            if let Some(item) = pkg.items.iter_mut().find(|i| i.id == item_id) {
                match res {
                    Ok(target) => {
                        item.filename = target.filename;
                        item.category = Category::from_filename(&item.filename);
                        item.size = target.size;
                        item.resumable = target.resumable;
                        item.status = GrabStatus::Online;
                        let dup = detect_duplicate(
                            &target.resolved_url,
                            &item.filename,
                            &pkg.dir,
                            &queue_urls,
                        );
                        if dup != DuplicateStatus::None {
                            item.duplicate = dup;
                            item.selected = false;
                        } else if disk_exists(&dir, &item.filename) {
                            item.duplicate = DuplicateStatus::OnDisk;
                            item.selected = false;
                        }
                    }
                    Err(err) => {
                        item.status = GrabStatus::Offline {
                            message: err.to_string(),
                        };
                        item.selected = false;
                    }
                }
                return;
            }
        }
    }
}

fn detect_duplicate(
    url: &str,
    filename: &str,
    dir: &Path,
    queue_urls: &HashSet<String>,
) -> DuplicateStatus {
    if queue_urls.contains(url) {
        return DuplicateStatus::InQueue;
    }
    if disk_exists(dir, filename) {
        return DuplicateStatus::OnDisk;
    }
    DuplicateStatus::None
}

fn disk_exists(dir: &Path, filename: &str) -> bool {
    let target = dir.join(filename);
    target.exists() || part_path(&target).exists()
}

fn package_key_and_name(raw_url: &str) -> (String, String) {
    let host = host_of(raw_url);
    let parent = Url::parse(raw_url)
        .ok()
        .and_then(|u| {
            let segs: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
            if segs.len() >= 2 {
                Some(segs[..segs.len() - 1].join("/"))
            } else {
                None
            }
        })
        .unwrap_or_default();

    let key = format!("{host}/{parent}");
    let name = if host.is_empty() {
        "Grabbed Links".to_string()
    } else if parent.is_empty() {
        host
    } else {
        let leaf = parent.rsplit('/').next().unwrap_or(&parent);
        format!("{host} — {leaf}")
    };
    (key, name)
}

#[cfg(test)]
mod tests {
    use super::extract_urls;

    #[test]
    fn extract_urls_parses_mixed_text_strips_punctuation_and_deduplicates() {
        let raw = r#"
            Check out (https://example.com/files/a.iso), and [mirror](http://cdn.test/b.zip).
            Duplicate: https://example.com/files/a.iso; ignored: ftp://old.example/x.bin
            With parens: https://en.wikipedia.org/wiki/Rust_(programming_language)
        "#;
        let urls = extract_urls(raw);
        assert_eq!(
            urls,
            vec![
                "https://example.com/files/a.iso",
                "http://cdn.test/b.zip",
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
            ]
        );
    }
}
