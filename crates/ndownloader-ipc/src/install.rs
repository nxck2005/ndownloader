//! Native Messaging host manifest generation and per-user browser registration.

use crate::IpcError;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Registered Native Messaging host identifier used by both Chromium and Firefox extensions.
pub const HOST_NAME: &str = "com.ndownloader.host";

/// Fixed Gecko extension ID declared in `extensions/browser/manifest.firefox.json`.
pub const FIREFOX_EXTENSION_ID: &str = "ndownloader@nxck2005.github.io";

/// Chromium extension ID that follows from `key` in `extensions/browser/manifest.json`.
pub const CHROMIUM_EXTENSION_ID: &str = "boniejbkeipdkiaplafhnpoefgbnolcn";

/// Builds the Chromium-family Native Messaging host manifest JSON.
pub fn chromium_manifest_json(host_binary: &Path) -> Value {
    json!({
        "name": HOST_NAME,
        "description": "ndownloader browser integration host",
        "path": host_binary.to_string_lossy(),
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{CHROMIUM_EXTENSION_ID}/")],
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

/// Registers the host with the current user's browsers and returns the files written.
pub fn install_manifests(host_binary: &Path) -> Result<Vec<PathBuf>, IpcError> {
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
        install_macos_manifests_into(&home, &abs_host)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| {
            IpcError::InvalidConfig("HOME environment variable is not set".into())
        })?;
        install_unix_manifests_into(&home, &abs_host)
    }

    #[cfg(windows)]
    {
        let local_appdata = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .ok_or_else(|| {
                IpcError::InvalidConfig("LOCALAPPDATA environment variable is not set".into())
            })?;
        install_windows_manifests(&local_appdata, &abs_host)
    }
}

/// Writes Linux/Unix Native Messaging manifests under `home_dir` (also used by tests).
pub fn install_unix_manifests_into(
    home_dir: &Path,
    host_binary: &Path,
) -> Result<Vec<PathBuf>, IpcError> {
    install_posix_manifests_into(
        home_dir,
        host_binary,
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
) -> Result<Vec<PathBuf>, IpcError> {
    install_posix_manifests_into(
        home_dir,
        host_binary,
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
    firefox_rel: &str,
    chromium_rels: &[&str],
) -> Result<Vec<PathBuf>, IpcError> {
    let filename = format!("{HOST_NAME}.json");

    let ff_path = home_dir.join(firefox_rel).join(&filename);
    write_json_file(&ff_path, &firefox_manifest_json(host_binary))?;
    let mut installed = vec![ff_path];

    let manifest = chromium_manifest_json(host_binary);
    for rel in chromium_rels {
        let path = home_dir.join(rel).join(&filename);
        write_json_file(&path, &manifest)?;
        installed.push(path);
    }
    Ok(installed)
}

#[cfg(windows)]
fn install_windows_manifests(
    local_appdata: &Path,
    host_binary: &Path,
) -> Result<Vec<PathBuf>, IpcError> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    // Keeps a console window from flashing up for every key.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let manifest_dir = local_appdata.join("ndownloader").join("manifests");

    let ff_path = manifest_dir.join(format!("{HOST_NAME}.firefox.json"));
    write_json_file(&ff_path, &firefox_manifest_json(host_binary))?;
    register_windows_hkcu(
        &format!(r"HKCU\Software\Mozilla\NativeMessagingHosts\{HOST_NAME}"),
        &ff_path,
    )?;

    let cr_path = manifest_dir.join(format!("{HOST_NAME}.chromium.json"));
    write_json_file(&cr_path, &chromium_manifest_json(host_binary))?;
    for reg_root in [
        r"HKCU\Software\Google\Chrome\NativeMessagingHosts",
        r"HKCU\Software\Chromium\NativeMessagingHosts",
        r"HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts",
        r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts",
    ] {
        register_windows_hkcu(&format!(r"{reg_root}\{HOST_NAME}"), &cr_path)?;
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
            .creation_flags(CREATE_NO_WINDOW)
            .status()?;
        if !status.success() {
            return Err(IpcError::InvalidConfig(format!(
                "reg.exe failed for {key} (exit {status})"
            )));
        }
        Ok(())
    }

    Ok(vec![ff_path, cr_path])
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
    fn install_unix_manifests_writes_firefox_and_chromium_manifests() {
        let root =
            std::env::temp_dir().join(format!("ndownloader-manifest-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let host = PathBuf::from("/usr/local/bin/ndownloader-host");

        let installed = install_unix_manifests_into(&root, &host).unwrap();
        assert_eq!(installed.len(), 5);
        let ff_json: Value = serde_json::from_slice(&fs::read(&installed[0]).unwrap()).unwrap();
        assert_eq!(ff_json["name"], HOST_NAME);
        assert_eq!(ff_json["path"], "/usr/local/bin/ndownloader-host");
        assert_eq!(ff_json["allowed_extensions"][0], FIREFOX_EXTENSION_ID);

        let cr_json: Value = serde_json::from_slice(&fs::read(&installed[1]).unwrap()).unwrap();
        assert_eq!(
            cr_json["allowed_origins"][0],
            "chrome-extension://boniejbkeipdkiaplafhnpoefgbnolcn/"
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

        let installed = install_macos_manifests_into(&root, &host).unwrap();
        assert_eq!(installed.len(), 5);
        assert_eq!(
            installed[0],
            root.join("Library/Application Support/Mozilla/NativeMessagingHosts")
                .join(format!("{HOST_NAME}.json"))
        );
        assert_eq!(
            installed[1],
            root.join("Library/Application Support/Google/Chrome/NativeMessagingHosts")
                .join(format!("{HOST_NAME}.json"))
        );
        assert_eq!(
            installed[4],
            root.join("Library/Application Support/Microsoft Edge/NativeMessagingHosts")
                .join(format!("{HOST_NAME}.json"))
        );

        let _ = fs::remove_dir_all(&root);
    }
}
