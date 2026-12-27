//! Puts the ndownloader extension into a browser, as far as browsers let us:
//! none of them installs an extension without the user confirming it there.

use ndownloader_core::store::default_data_dir;
use ndownloader_ipc::install::{install_manifests, sibling_host_binary};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Signed by Mozilla, since Firefox drops unsigned extensions when it closes.
const FIREFOX_EXTENSION: &[u8] = include_bytes!("../../../extensions/ndownloader-firefox.xpi");
const CHROMIUM_FILES: [(&str, &str); 4] = [
    (
        "manifest.json",
        include_str!("../../../extensions/browser/manifest.json"),
    ),
    (
        "background.js",
        include_str!("../../../extensions/browser/background.js"),
    ),
    (
        "popup.html",
        include_str!("../../../extensions/browser/popup.html"),
    ),
    (
        "popup.js",
        include_str!("../../../extensions/browser/popup.js"),
    ),
];

const FIREFOX_FILE: &str = "ndownloader-firefox.xpi";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Browser {
    Firefox,
    /// Chrome, Brave, Edge, and Chromium.
    Chromium,
}

/// Something the user still has to do in the browser.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Step {
    pub text: &'static str,
    /// Text to paste into the browser.
    pub copy: Option<String>,
}

fn step(text: &'static str, copy: Option<String>) -> Step {
    Step { text, copy }
}

/// Registers the app with the browser, readies the extension, and returns the
/// steps that are left for the user.
pub fn set_up(browser: Browser) -> Result<Vec<Step>, String> {
    let extension = register_and_unpack()?;
    if browser == Browser::Firefox {
        open_in_firefox(&extension.join(FIREFOX_FILE))?;
        Ok(vec![step("Click Add when Firefox asks", None)])
    } else {
        // These browsers refuse to open this page for another program.
        Ok(vec![
            step(
                "Open this address in the browser",
                Some("chrome://extensions".into()),
            ),
            step("Turn on Developer mode", None),
            step(
                "Click Load unpacked and pick this folder",
                Some(extension.join("chromium").display().to_string()),
            ),
        ])
    }
}

/// Points the browsers at this copy of the app and writes out its extensions.
/// Returns the folder that holds them.
pub fn register_and_unpack() -> Result<PathBuf, String> {
    let host = sibling_host_binary().map_err(|err| err.to_string())?;
    if !host.is_file() {
        return Err(format!("Browser helper not found at {}", host.display()));
    }
    install_manifests(&host).map_err(|err| format!("Browser setup failed: {err}"))?;
    let dir = default_data_dir().join("extension");
    unpack(&dir).map_err(|err| format!("The extension was not saved: {err}"))?;
    Ok(dir)
}

fn unpack(dir: &Path) -> io::Result<()> {
    let chromium = dir.join("chromium");
    fs::create_dir_all(&chromium)?;
    for (file, text) in CHROMIUM_FILES {
        fs::write(chromium.join(file), text)?;
    }
    fs::write(dir.join(FIREFOX_FILE), FIREFOX_EXTENSION)
}

fn open_in_firefox(file: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        let exe = find_firefox_windows()
            .ok_or_else(|| "Firefox was not found on this computer".to_string())?;
        Command::new(exe)
            .arg(file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("Firefox did not start: {err}"))
    }
    #[cfg(target_os = "macos")]
    {
        // `open` exits immediately once LaunchServices hands the file to Firefox,
        // and exits non-zero when Firefox is not installed.
        let status = Command::new("open")
            .args(["-a", "Firefox"])
            .arg(file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|err| format!("Firefox did not start: {err}"))?;
        if !status.success() {
            return Err("Firefox was not found on this Mac".into());
        }
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("firefox")
            .arg(file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    "Firefox was not found on this computer".to_string()
                } else {
                    format!("Firefox did not start: {err}")
                }
            })
    }
}

#[cfg(windows)]
fn find_firefox_windows() -> Option<PathBuf> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    const SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\firefox.exe";
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        if let Some(path) = reg_app_path(root, SUBKEY)
            && path.is_file()
        {
            return Some(path);
        }
    }

    for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(var) {
            let candidate = PathBuf::from(base)
                .join("Mozilla Firefox")
                .join("firefox.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    std::env::var_os("PATH").and_then(|path_env| find_in_path_env("firefox.exe", &path_env))
}

#[cfg(windows)]
fn reg_app_path(root: windows_sys::Win32::System::Registry::HKEY, subkey: &str) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{RRF_RT_REG_SZ, RegGetValueW};

    let wide_subkey: Vec<u16> = subkey.encode_utf16().chain(Some(0)).collect();
    let mut bytes: u32 = 0;
    // SAFETY: `root` is a predefined HKEY, `wide_subkey` is NUL-terminated UTF-16,
    // and passing NULL `pvdata` queries the required buffer length.
    // `RRF_RT_REG_SZ` accepts both `REG_SZ` and auto-expanded `REG_EXPAND_SZ`.
    let status = unsafe {
        RegGetValueW(
            root,
            wide_subkey.as_ptr(),
            std::ptr::null(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut bytes,
        )
    };
    if status != ERROR_SUCCESS || bytes < 2 {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    // SAFETY: `buf` holds at least `bytes` writable bytes and `RegGetValueW` NUL-terminates.
    let status = unsafe {
        RegGetValueW(
            root,
            wide_subkey.as_ptr(),
            std::ptr::null(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let len = (bytes as usize / 2).min(buf.len());
    let slice = &buf[..len];
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    let raw = OsString::from_wide(&slice[..end]);
    clean_exe_path(&raw.to_string_lossy())
}

#[cfg(any(windows, test))]
fn clean_exe_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_matches('"').trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

#[cfg(any(windows, test))]
fn find_in_path_env(name: &str, path_env: &std::ffi::OsStr) -> Option<PathBuf> {
    std::env::split_paths(path_env)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::{CHROMIUM_FILES, FIREFOX_FILE, clean_exe_path, find_in_path_env, unpack};
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn unpack_writes_both_extensions() {
        let dir = tempfile::tempdir().unwrap();
        unpack(dir.path()).unwrap();

        let signed = fs::read(dir.path().join(FIREFOX_FILE)).unwrap();
        let signature = b"META-INF/mozilla.rsa";
        assert!(
            signed
                .windows(signature.len())
                .any(|part| part == signature)
        );
        for (file, text) in CHROMIUM_FILES {
            let path = dir.path().join("chromium").join(file);
            assert_eq!(fs::read_to_string(path).unwrap(), text);
        }
    }

    #[test]
    fn clean_exe_path_and_path_lookup_handle_quotes_and_missing_files() {
        assert_eq!(
            clean_exe_path("  \"C:\\Program Files\\Mozilla Firefox\\firefox.exe\"  "),
            Some(PathBuf::from(
                "C:\\Program Files\\Mozilla Firefox\\firefox.exe"
            ))
        );
        assert_eq!(clean_exe_path("   \"\"  "), None);

        let empty = tempfile::tempdir().unwrap();
        let full = tempfile::tempdir().unwrap();
        let fake_exe = full.path().join("firefox.exe");
        fs::write(&fake_exe, b"").unwrap();
        let joined = std::env::join_paths([empty.path(), full.path()]).unwrap();
        assert_eq!(find_in_path_env("firefox.exe", &joined), Some(fake_exe));
        assert_eq!(find_in_path_env("missing.exe", &joined), None);
    }
}
