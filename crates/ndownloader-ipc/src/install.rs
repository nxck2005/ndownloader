//! Native Messaging host manifest generation and per-user browser registration.

use crate::IpcError;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Registered Native Messaging host identifier used by both Chromium and Firefox extensions.
pub const HOST_NAME: &str = "com.ndownloader.host";

/// Fixed Gecko extension ID declared in `extensions/browser/manifest.firefox.json`.
pub const FIREFOX_EXTENSION_ID: &str = "ndownloader@nxck2005.github.io";

/// Summary of Native Messaging manifest installation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InstallReport {
    pub installed: Vec<PathBuf>,
    pub skipped_chromium_missing_id: bool,
}

/// Builds the Chromium-family Native Messaging host manifest JSON.
pub fn chromium_manifest_json(host_binary: &Path, extension_ids: &[String]) -> Value {
    let origins: Vec<String> = extension_ids
        .iter()
        .map(|id| format!("chrome-extension://{id}/"))
        .collect();
    json!({
        "name": HOST_NAME,
        "description": "ndownloader browser integration host",
        "path": host_binary.to_string_lossy(),
        "type": "stdio",
        "allowed_origins": origins,
    })
}

/// Builds the Firefox Native Messaging host manifest JSON.
pub fn firefox_manifest_json(host_binary: &Path) -> Value {
    json!({
        "name": HOST_NAME,
        "description": "ndownloader browser integration host",
        "path": host_binary.to_string_lossy(),
        "type": "stdio",
        "allowed_extensions": [FIREFOX_EXTENSION_ID],
    })
}

/// Normalizes and validates an optional Chromium extension ID (or `chrome-extension://<id>/` origin).
pub fn normalize_chromium_extension_id(raw: &str) -> Result<Option<String>, IpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let stripped = trimmed
        .strip_prefix("chrome-extension://")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if stripped.is_empty() || !stripped.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(IpcError::InvalidConfig(
            "Chromium extension ID must contain only ASCII letters and digits".into(),
        ));
    }
    Ok(Some(stripped.to_ascii_lowercase()))
}

/// Locates the `ndownloader-host` binary alongside the currently running executable.
pub fn sibling_host_binary() -> Result<PathBuf, IpcError> {
    let exe = std::env::current_exe()?;
    let bin_name = if cfg!(windows) {
        "ndownloader-host.exe"
    } else {
        "ndownloader-host"
    };
    Ok(exe.with_file_name(bin_name))
}

/// Locates the `ndownloader-gui` binary alongside the currently running executable.
pub fn sibling_gui_binary() -> Result<PathBuf, IpcError> {
    let exe = std::env::current_exe()?;
    let bin_name = if cfg!(windows) {
        "ndownloader-gui.exe"
    } else {
        "ndownloader-gui"
    };
    Ok(exe.with_file_name(bin_name))
}

/// Installs Native Messaging manifests for the current user's browsers.
///
/// Firefox works immediately using [`FIREFOX_EXTENSION_ID`]. Chromium-family
/// browsers require the unpacked/store extension ID in `allowed_origins`; if
/// omitted, Firefox is still installed and `skipped_chromium_missing_id` is set.
pub fn install_manifests(
    host_binary: &Path,
    chromium_extension_id: Option<&str>,
) -> Result<InstallReport, IpcError> {
    let abs_host = if host_binary.is_absolute() {
        host_binary.to_path_buf()
    } else {
        std::env::current_dir()?.join(host_binary)
    };

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| {
            IpcError::InvalidConfig("HOME environment variable is not set".into())
        })?;
        install_macos_manifests_into(&home, &abs_host, chromium_extension_id)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| {
            IpcError::InvalidConfig("HOME environment variable is not set".into())
        })?;
        install_unix_manifests_into(&home, &abs_host, chromium_extension_id)
    }

    #[cfg(windows)]
    {
        let local_appdata = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .ok_or_else(|| {
                IpcError::InvalidConfig("LOCALAPPDATA environment variable is not set".into())
            })?;
        install_windows_manifests(&local_appdata, &abs_host, chromium_extension_id)
    }
}

/// Writes Linux/Unix Native Messaging manifests under `home_dir` (also used by tests).
pub fn install_unix_manifests_into(
    home_dir: &Path,
    host_binary: &Path,
    chromium_extension_id: Option<&str>,
) -> Result<InstallReport, IpcError> {
    install_posix_manifests_into(
        home_dir,
        host_binary,
        chromium_extension_id,
        ".mozilla/native-messaging-hosts",
        &[
            ".config/google-chrome/NativeMessagingHosts",
            ".config/chromium/NativeMessagingHosts",
            ".config/BraveSoftware/Brave-Browser/NativeMessagingHosts",
            ".config/microsoft-edge/NativeMessagingHosts",
        ],
    )
}

/// Writes macOS Native Messaging manifests under `home_dir` (also used by tests).
pub fn install_macos_manifests_into(
    home_dir: &Path,
    host_binary: &Path,
    chromium_extension_id: Option<&str>,
) -> Result<InstallReport, IpcError> {
    install_posix_manifests_into(
        home_dir,
        host_binary,
        chromium_extension_id,
        "Library/Application Support/Mozilla/NativeMessagingHosts",
        &[
            "Library/Application Support/Google/Chrome/NativeMessagingHosts",
            "Library/Application Support/Chromium/NativeMessagingHosts",
            "Library/Application Support/BraveSoftware/Brave-Browser/NativeMessagingHosts",
            "Library/Application Support/Microsoft Edge/NativeMessagingHosts",
        ],
    )
}

fn install_posix_manifests_into(
    home_dir: &Path,
    host_binary: &Path,
    chromium_extension_id: Option<&str>,
    firefox_rel: &str,
    chromium_rels: &[&str],
) -> Result<InstallReport, IpcError> {
    let chromium_id = match chromium_extension_id {
        Some(raw) => normalize_chromium_extension_id(raw)?,
        None => None,
    };

    let mut report = InstallReport::default();
    let filename = format!("{HOST_NAME}.json");

    let ff_path = home_dir.join(firefox_rel).join(&filename);
    write_json_file(&ff_path, &firefox_manifest_json(host_binary))?;
    report.installed.push(ff_path);

    if let Some(id) = chromium_id {
        let manifest = chromium_manifest_json(host_binary, &[id]);
        for rel in chromium_rels {
            let path = home_dir.join(rel).join(&filename);
            write_json_file(&path, &manifest)?;
            report.installed.push(path);
        }
    } else {
        report.skipped_chromium_missing_id = true;
    }

    Ok(report)
}

#[cfg(windows)]
fn install_windows_manifests(
    local_appdata: &Path,
    host_binary: &Path,
    chromium_extension_id: Option<&str>,
) -> Result<InstallReport, IpcError> {
    use std::process::Command;

    let chromium_id = match chromium_extension_id {
        Some(raw) => normalize_chromium_extension_id(raw)?,
        None => None,
    };

    let mut report = InstallReport::default();
    let manifest_dir = local_appdata.join("ndownloader").join("manifests");

    let ff_path = manifest_dir.join(format!("{HOST_NAME}.firefox.json"));
    write_json_file(&ff_path, &firefox_manifest_json(host_binary))?;
    register_windows_hkcu(
        &format!(r"HKCU\Software\Mozilla\NativeMessagingHosts\{HOST_NAME}"),
        &ff_path,
    )?;
    report.installed.push(ff_path);

    if let Some(id) = chromium_id {
        let cr_path = manifest_dir.join(format!("{HOST_NAME}.chromium.json"));
        write_json_file(&cr_path, &chromium_manifest_json(host_binary, &[id]))?;
        for reg_root in [
            r"HKCU\Software\Google\Chrome\NativeMessagingHosts",
            r"HKCU\Software\Chromium\NativeMessagingHosts",
            r"HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts",
            r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts",
        ] {
            register_windows_hkcu(&format!(r"{reg_root}\{HOST_NAME}"), &cr_path)?;
        }
        report.installed.push(cr_path);
    } else {
        report.skipped_chromium_missing_id = true;
    }

    fn register_windows_hkcu(key: &str, manifest_path: &Path) -> Result<(), IpcError> {
        let status = Command::new("reg.exe")
            .args([
                "add",
                key,
                "/ve",
                "/t",
                "REG_SZ",
                "/d",
                &manifest_path.to_string_lossy(),
                "/f",
            ])
            .status()?;
        if !status.success() {
            return Err(IpcError::InvalidConfig(format!(
                "reg.exe failed for {key} (exit {status})"
            )));
        }
        Ok(())
    }

    Ok(report)
}

fn write_json_file(path: &Path, value: &Value) -> Result<(), IpcError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(value)?;
    fs::write(path, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_extension_id_strips_origin_wrapper_and_rejects_bad_chars() {
        assert_eq!(
            normalize_chromium_extension_id("  chrome-extension://AbCdEf1234/ ").unwrap(),
            Some("abcdef1234".into())
        );
        assert_eq!(normalize_chromium_extension_id("   ").unwrap(), None);
        assert!(normalize_chromium_extension_id("bad/id!").is_err());
    }

    #[test]
    fn install_unix_manifests_writes_firefox_and_chromium_manifests() {
        let root =
            std::env::temp_dir().join(format!("ndownloader-manifest-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let host = PathBuf::from("/usr/local/bin/ndownloader-host");

        // Without Chromium ID -> installs Firefox only and flags skipped_chromium_missing_id.
        let r1 = install_unix_manifests_into(&root, &host, None).unwrap();
        assert_eq!(r1.installed.len(), 1);
        assert!(r1.skipped_chromium_missing_id);
        let ff_json: Value = serde_json::from_slice(&fs::read(&r1.installed[0]).unwrap()).unwrap();
        assert_eq!(ff_json["name"], HOST_NAME);
        assert_eq!(ff_json["path"], "/usr/local/bin/ndownloader-host");
        assert_eq!(ff_json["allowed_extensions"][0], FIREFOX_EXTENSION_ID);

        // With Chromium ID -> installs Firefox + 4 Chromium-family manifests.
        let r2 = install_unix_manifests_into(&root, &host, Some("abcdefghijklmnop")).unwrap();
        assert_eq!(r2.installed.len(), 5);
        assert!(!r2.skipped_chromium_missing_id);
        let cr_json: Value = serde_json::from_slice(&fs::read(&r2.installed[1]).unwrap()).unwrap();
        assert_eq!(
            cr_json["allowed_origins"][0],
            "chrome-extension://abcdefghijklmnop/"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn install_macos_manifests_writes_library_application_support_paths() {
        let root = std::env::temp_dir().join(format!(
            "ndownloader-macos-manifest-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let host = PathBuf::from("/Applications/ndownloader/ndownloader-host");

        let report = install_macos_manifests_into(&root, &host, Some("abcdefghijklmnop")).unwrap();
        assert_eq!(report.installed.len(), 5);
        assert!(!report.skipped_chromium_missing_id);
        assert_eq!(
            report.installed[0],
            root.join("Library/Application Support/Mozilla/NativeMessagingHosts")
                .join(format!("{HOST_NAME}.json"))
        );
        assert_eq!(
            report.installed[1],
            root.join("Library/Application Support/Google/Chrome/NativeMessagingHosts")
                .join(format!("{HOST_NAME}.json"))
        );
        assert_eq!(
            report.installed[4],
            root.join("Library/Application Support/Microsoft Edge/NativeMessagingHosts")
                .join(format!("{HOST_NAME}.json"))
        );

        let _ = fs::remove_dir_all(&root);
    }
}
