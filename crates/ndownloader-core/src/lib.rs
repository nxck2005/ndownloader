//! UI-agnostic download engine core for `ndownloader`.
//!
//! This crate owns domain models, HTTP transfer logic, persistence, and
//! LinkGrabber probing. It must never depend on GPUI or any other UI crate.

use std::path::Path;

/// Built-in IDM-style file categories used for filtering and default folders.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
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
