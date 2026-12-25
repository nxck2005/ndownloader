//! Untrusted filename extraction, sanitization, and collision avoidance.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

pub const PART_SUFFIX: &str = ".ndpart";

/// Maximum byte length of a sanitized filename so `stem + " (n)" + ".ndpart"`
/// stays within the 255-byte filesystem component limit.
pub const MAX_FILENAME_BYTES: usize = 232;

/// Appends `.ndpart` to a final file path without dropping its existing extension.
pub fn part_path(final_path: &Path) -> PathBuf {
    let mut os = final_path.as_os_str().to_os_string();
    os.push(PART_SUFFIX);
    PathBuf::from(os)
}

/// Chooses a safe single-element filename.
///
/// Priority: explicit caller suggestion (e.g. from the Add-URL dialog) ->
/// server `Content-Disposition` -> URL path basename -> timestamped fallback.
pub fn resolve_filename(
    content_disposition: Option<&str>,
    raw_url: &str,
    suggested: Option<&str>,
) -> String {
    if let Some(name) = suggested.map(sanitize).filter(|s| !s.is_empty()) {
        return name;
    }
    if let Some(name) = content_disposition
        .and_then(from_disposition)
        .filter(|s| !s.is_empty())
    {
        return name;
    }
    if let Some(name) = from_url(raw_url).filter(|s| !s.is_empty()) {
        return name;
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("download-{secs}")
}

/// Parses `filename*` (RFC 5987 / RFC 2231) and `filename` parameters from a
/// `Content-Disposition` header, preferring `filename*` when both appear.
fn from_disposition(header: &str) -> Option<String> {
    let mut plain: Option<String> = None;
    let mut extended: Option<String> = None;

    for part in split_disposition_params(header).into_iter().skip(1) {
        let Some((raw_key, raw_val)) = part.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = raw_val.trim();
        if val.is_empty() {
            continue;
        }
        if key == "filename*" {
            if let Some(decoded) = decode_rfc5987(val) {
                extended = Some(decoded);
            }
        } else if key == "filename" {
            plain = Some(unquote_disposition_value(val));
        }
    }

    let raw = extended.or(plain)?;
    let clean = sanitize(&raw);
    if clean.is_empty() { None } else { Some(clean) }
}

/// Splits a header on `;` while ignoring semicolons inside double-quoted strings.
fn split_disposition_params(header: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;

    for (idx, ch) in header.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                parts.push(&header[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&header[start..]);
    parts
}

fn unquote_disposition_value(val: &str) -> String {
    let trimmed = val.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }
    trimmed.to_string()
}

/// Decodes `charset'lang'percent-encoded` values (RFC 5987).
fn decode_rfc5987(val: &str) -> Option<String> {
    let val = val.trim().trim_matches('"');
    let (_, rest) = val.split_once('\'')?;
    let (_, encoded) = rest.split_once('\'')?;
    Some(percent_decode(encoded))
}

pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn from_url(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;
    let last = parsed.path_segments()?.rfind(|s| !s.is_empty())?;
    let decoded = percent_decode(last);
    let clean = sanitize(&decoded);
    if clean.is_empty() { None } else { Some(clean) }
}

/// Reduces an untrusted name to a single safe cross-platform filename component.
///
/// Directory portions are stripped *before* removing control characters so a
/// traversal payload like `../../../.bashrc` becomes `.bashrc`, never `...bashrc`.
pub fn sanitize(name: &str) -> String {
    let normalized = name.replace('\\', "/");
    let base = match normalized.rfind('/') {
        Some(idx) => &normalized[idx + 1..],
        None => &normalized,
    };

    let filtered: String = base
        .chars()
        .filter_map(|c| {
            let code = c as u32;
            if code < 0x20 || code == 0x7f {
                return None;
            }
            // Replace characters forbidden on Windows filesystems.
            if matches!(c, ':' | '?' | '*' | '"' | '<' | '>' | '|') {
                return Some('_');
            }
            Some(c)
        })
        .collect();

    // Strip leading whitespace and trailing dots/spaces (invalid on Windows).
    let trimmed = filtered.trim_start().trim_end_matches(['.', ' ']);

    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return String::new();
    }

    let mut safe = if is_windows_reserved_name(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    };

    safe = clamp_filename_bytes(&safe, MAX_FILENAME_BYTES);
    let safe = safe.trim_end_matches(['.', ' ']);
    if safe.is_empty() || safe == "." || safe == ".." {
        return String::new();
    }

    Path::new(safe)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .unwrap_or_default()
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn clamp_filename_bytes(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }

    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() + 1 < max_bytes && e.len() <= 32);

    if let Some(ext) = ext {
        let dot_ext = format!(".{ext}");
        let stem = name.strip_suffix(&dot_ext).unwrap_or(name);
        if !stem.is_empty() {
            let max_stem = max_bytes - dot_ext.len();
            let cut = truncate_utf8(stem, max_stem).trim_end_matches(['.', ' ']);
            if !cut.is_empty() {
                return format!("{cut}{dot_ext}");
            }
        }
    }

    truncate_utf8(name, max_bytes).to_string()
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Builds `dir/name` when `index == 0`, or `dir/stem (index).ext` when `index > 0`.
pub(crate) fn numbered_path(dir: &Path, name: &str, index: u64) -> PathBuf {
    if index == 0 {
        return dir.join(name);
    }
    let path = Path::new(name);
    let ext = path.extension().and_then(|e| e.to_str());
    let stem = match ext {
        Some(e) => name.strip_suffix(&format!(".{e}")).unwrap_or(name),
        None => name,
    };
    let numbered = match ext {
        Some(e) => format!("{stem} ({index}).{e}"),
        None => format!("{stem} ({index})"),
    };
    dir.join(numbered)
}

/// Returns a path in `dir` that collides with neither an existing final file
/// nor an active `.ndpart` file.
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    for i in 0u64.. {
        let next = numbered_path(dir, name, i);
        if !path_taken(&next) {
            return next;
        }
    }
    unreachable!("u64 counter exhausted")
}

fn path_taken(final_path: &Path) -> bool {
    final_path.exists() || part_path(final_path).exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn resolve_filename_handles_disposition_traversal_and_fallbacks() {
        assert_eq!(
            resolve_filename(
                Some(r#"attachment; filename="report.pdf""#),
                "http://x/y",
                None
            ),
            "report.pdf"
        );
        assert_eq!(
            resolve_filename(
                Some("attachment; filename*=UTF-8''na%C3%AFve%20file.txt"),
                "http://x/y",
                None
            ),
            "naïve file.txt"
        );
        assert_eq!(
            resolve_filename(
                Some(r#"attachment; filename="../../../.bashrc""#),
                "http://x/y",
                None
            ),
            ".bashrc"
        );
        assert_eq!(
            resolve_filename(
                Some(r#"attachment; filename="/etc/passwd""#),
                "http://x/y",
                None
            ),
            "passwd"
        );
        assert_eq!(
            resolve_filename(
                Some(r#"attachment; filename="..\\..\\evil.exe""#),
                "http://x/y",
                None
            ),
            "evil.exe"
        );
        assert_eq!(
            resolve_filename(
                Some("attachment; filename=\"a\x01b.txt\""),
                "http://x/y",
                None
            ),
            "ab.txt"
        );
        assert_eq!(
            resolve_filename(
                Some(r#"attachment; filename="..""#),
                "http://x/file.zip",
                None
            ),
            "file.zip"
        );
        assert_eq!(
            resolve_filename(None, "http://x/dir/song.mp3?token=abc", None),
            "song.mp3"
        );
        assert_eq!(
            resolve_filename(
                Some(r#"attachment; filename="server.bin""#),
                "http://x/y",
                Some("custom.bin")
            ),
            "custom.bin"
        );
        assert!(resolve_filename(None, "http://x/", None).starts_with("download-"));
    }

    #[test]
    fn traversal_never_escapes_directory() {
        let evil = [
            r#"attachment; filename="../../../../tmp/pwned""#,
            r#"attachment; filename="/../../pwned""#,
            "attachment; filename*=UTF-8''..%2F..%2Fpwned",
        ];
        for header in evil {
            let got = resolve_filename(Some(header), "http://x/y", None);
            assert!(
                !got.contains('/') && !got.contains('\\') && got != ".." && got != ".",
                "unsafe filename {got:?} from {header:?}"
            );
        }
    }

    #[test]
    fn unique_path_avoids_both_final_and_ndpart_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("file.txt");
        fs::write(&first, b"done").unwrap();

        let p1 = unique_path(dir.path(), "file.txt");
        assert_eq!(p1, dir.path().join("file (1).txt"));

        // An active .ndpart reserves its final name too.
        fs::write(part_path(&p1), b"partial").unwrap();
        let p2 = unique_path(dir.path(), "file.txt");
        assert_eq!(p2, dir.path().join("file (2).txt"));
    }

    #[test]
    fn disposition_quoted_semicolon_windows_names_and_length_clamp() {
        // Semicolon inside quoted Content-Disposition filename must not split the name.
        assert_eq!(
            resolve_filename(
                Some(r#"attachment; filename="a;b;c.txt"; size=100"#),
                "http://x/y",
                None
            ),
            "a;b;c.txt"
        );

        // Windows-forbidden characters, reserved device names, and trailing dots/spaces.
        assert_eq!(
            sanitize(r#"my:file*name?"<>|.pdf"#),
            "my_file_name_____.pdf"
        );
        assert_eq!(sanitize("CON.txt"), "_CON.txt");
        assert_eq!(sanitize("nul"), "_nul");
        assert_eq!(sanitize("com1.tar.gz"), "_com1.tar.gz");
        assert_eq!(sanitize("report.pdf. ."), "report.pdf");

        // Long multi-byte UTF-8 filename is clamped on a char boundary keeping its extension,
        // so numbered copy + `.ndpart` fits within 255 bytes.
        let long_utf8 = format!("{}.tar.gz", "é".repeat(200));
        let clamped = sanitize(&long_utf8);
        assert!(clamped.len() <= MAX_FILENAME_BYTES);
        assert!(clamped.ends_with(".gz"));
        let part_len = part_path(&numbered_path(Path::new("/tmp"), &clamped, 999))
            .file_name()
            .unwrap()
            .len();
        assert!(part_len <= 255, "part filename too long: {part_len} bytes");
    }
}
