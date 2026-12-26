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
    let mut command = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = Command::new("cmd");
        // `start` finds Firefox wherever it is installed.
        command
            .raw_arg(format!("/C start \"\" firefox \"{}\"", file.display()))
            .creation_flags(CREATE_NO_WINDOW);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("open");
        command.args(["-a", "Firefox"]).arg(file);
        command
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut command = Command::new("firefox");
        command.arg(file);
        command
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("Firefox did not start: {err}"))
}

#[cfg(test)]
mod tests {
    use super::{CHROMIUM_FILES, FIREFOX_FILE, unpack};
    use std::fs;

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
}
