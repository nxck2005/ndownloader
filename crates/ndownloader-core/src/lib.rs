//! UI-agnostic download engine core for `ndownloader`.
//!
//! This crate owns domain models, HTTP transfer logic, SQLite persistence, and
//! LinkGrabber probing. It must never depend on GPUI or any other UI crate.

pub mod client;
pub mod file;
pub mod filename;
pub mod grabber;
pub mod manager;
pub mod plan;
pub mod probe;
pub mod progress;
pub mod store;
pub mod transfer;
pub mod update;

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Monotonic identifier for a download managed by the engine. Never reused.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct DownloadId(pub i64);

/// Monotonic identifier for a LinkGrabber or download package. Never reused.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct PackageId(pub i64);

/// Built-in IDM-style file categories used for filtering and default folders.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum Category {
    #[default]
    General,
    Video,
    Audio,
    Archives,
    Programs,
    Documents,
}

impl Category {
    pub const ALL: [Self; 6] = [
        Self::General,
        Self::Video,
        Self::Audio,
        Self::Archives,
        Self::Programs,
        Self::Documents,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Archives => "Archives",
            Self::Programs => "Programs",
            Self::Documents => "Documents",
        }
    }

    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Archives => "archives",
            Self::Programs => "programs",
            Self::Documents => "documents",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "video" => Self::Video,
            "audio" => Self::Audio,
            "archives" => Self::Archives,
            "programs" => Self::Programs,
            "documents" => Self::Documents,
            _ => Self::General,
        }
    }

    /// Infers a category from a filename's extension (case-insensitive).
    pub fn from_filename(name: &str) -> Self {
        let ext = Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());

        match ext.as_deref() {
            Some("mp4" | "mkv" | "webm" | "mov" | "avi" | "flv" | "m4v" | "ts") => Self::Video,
            Some("mp3" | "flac" | "ogg" | "opus" | "wav" | "aac" | "m4a") => Self::Audio,
            Some("zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "zst" | "bz2" | "iso") => {
                Self::Archives
            }
            Some("exe" | "msi" | "appimage" | "deb" | "rpm" | "dmg" | "pkg" | "apk") => {
                Self::Programs
            }
            Some(
                "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "epub",
            ) => Self::Documents,
            _ => Self::General,
        }
    }
}

/// Lifecycle state of a download item.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DownloadState {
    Queued,
    Probing,
    Running,
    Paused,
    Done,
    Failed { message: String },
    Canceled,
}

impl DownloadState {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Done | Self::Failed { .. } | Self::Canceled)
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Probing => "Connecting",
            Self::Running => "Downloading",
            Self::Paused => "Paused",
            Self::Done => "Completed",
            Self::Failed { .. } => "Failed",
            Self::Canceled => "Canceled",
        }
    }
}

/// Input specification for fetching a remote resource, carrying browser
/// handoff metadata so authenticated and referrer-gated URLs work cleanly.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RequestSpec {
    pub url: String,
    pub suggested_filename: Option<String>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    pub cookies: Option<String>,
    pub headers: Vec<(String, String)>,
}

impl RequestSpec {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            suggested_filename: None,
            referer: None,
            user_agent: None,
            cookies: None,
            headers: Vec::new(),
        }
    }
}

/// Remote metadata resolved during the initial ranged probe.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DownloadTarget {
    /// Final post-redirect URL; all chunk workers must fetch from this URL.
    pub resolved_url: String,
    pub filename: String,
    /// `None` when the server does not report a known entity length.
    pub size: Option<u64>,
    pub resumable: bool,
    /// `ETag` (preferred) or `Last-Modified`, sent as `If-Range` on chunk requests.
    pub validator: Option<String>,
}

/// Point-in-time transfer counters polled by UI frontends.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DownloadProgress {
    pub total: Option<u64>,
    pub done: u64,
    pub worker_bytes: Vec<u64>,
    pub elapsed_ms: u64,
    /// Total planned chunks for ranged downloads (`0` for single-stream or before probe).
    pub chunk_count: u32,
    /// Indices of verified completed chunks (for resume and segment-map display).
    pub completed_chunks: Vec<u32>,
    /// The chunk each worker is fetching, `None` for workers that have stopped.
    pub arriving_chunks: Vec<Option<u32>>,
    /// Set while the download waits to try again after a temporary problem.
    pub retry: Option<RetryWait>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RetryWait {
    /// The server turned the download away, as opposed to a lost connection.
    pub server_busy: bool,
    pub seconds: u64,
}

/// Consistent-enough snapshot of a queue row for rendering.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DownloadSnapshot {
    pub id: DownloadId,
    pub package_id: Option<PackageId>,
    pub category: Category,
    pub request: RequestSpec,
    pub target: Option<DownloadTarget>,
    pub output_path: Option<PathBuf>,
    pub state: DownloadState,
    pub progress: DownloadProgress,
    pub active_ms: u64,
    pub speed_limit_bps: u64,
}

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("download paused")]
    Paused,
    #[error("download canceled")]
    Canceled,
    #[error("stalled: no bytes received for {0:?}")]
    Stalled(std::time::Duration),
    #[error("download cannot be paused: server does not support byte ranges")]
    NotResumable,
    #[error("download is not running")]
    NotRunning,
    #[error("download {0:?} is in state {1}, cannot perform action")]
    InvalidState(DownloadId, &'static str),
    #[error("no such download: {0:?}")]
    NoSuchDownload(DownloadId),
    #[error("remote content changed (partial file kept; remove and re-add the link to start over)")]
    ContentChanged,
    #[error("not enough disk space (need {needed} bytes, {available} bytes available)")]
    NotEnoughSpace { needed: u64, available: u64 },
    #[error("HTTP {status}{}{detail}", if detail.is_empty() { "" } else { ": " })]
    HttpStatus {
        status: u16,
        detail: String,
        /// How long the server asked to wait.
        retry_after: Option<std::time::Duration>,
    },
    #[error("response header timed out after {0:?}")]
    HeaderTimeout(std::time::Duration),
    #[error("invalid URL {0:?}: {1}")]
    InvalidUrl(String, String),
    #[error("HTTP client error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("transfer error: {0}")]
    Transfer(String),
}

#[cfg(test)]
mod tests {
    use super::Category;

    #[test]
    fn category_maps_common_extensions_case_insensitively() {
        assert_eq!(Category::from_filename("movie.MKV"), Category::Video);
        assert_eq!(Category::from_filename("track.flac"), Category::Audio);
        assert_eq!(Category::from_filename("ubuntu.iso"), Category::Archives);
        assert_eq!(Category::from_filename("setup.EXE"), Category::Programs);
        assert_eq!(Category::from_filename("manual.pdf"), Category::Documents);
        assert_eq!(Category::from_filename("README"), Category::General);
    }
}
