//! Browser Native Messaging bridge for `ndownloader`.
//!
//! Reads length-prefixed JSON messages from stdin, forwards them to the local
//! `ndownloader-gui` IPC server (launching the GUI detached if needed), and
//! writes length-prefixed JSON responses to stdout.

use ndownloader_ipc::install::{install_manifests, sibling_gui_binary};
use ndownloader_ipc::transport::{default_local_endpoint, is_not_running, send_local_request};
use ndownloader_ipc::{IpcRequest, IpcResponse, read_native_message, write_native_message};
use std::io;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const LAUNCH_WAIT_TIMEOUT: Duration = Duration::from_secs(3);
const LAUNCH_POLL_STEP: Duration = Duration::from_millis(150);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--version") {
        println!("ndownloader-host {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args.get(1).map(String::as_str) == Some("--install-manifests") {
        return run_install_cli(&args[2..]);
    }

    let endpoint = default_local_endpoint();
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();

    loop {
        match read_native_message(&mut reader) {
            Ok(Some(request)) => {
                let response = forward_request(&endpoint, &request, spawn_sibling_gui);
                if let Err(err) = write_native_message(&mut writer, &response) {
                    eprintln!("ndownloader-host: failed to write response: {err}");
                    return ExitCode::FAILURE;
                }
            }
            Ok(None) => return ExitCode::SUCCESS,
            Err(err) => {
                let _ = write_native_message(
                    &mut writer,
                    &IpcResponse::Error {
                        message: err.to_string(),
                    },
                );
                return ExitCode::FAILURE;
            }
        }
    }
}

fn run_install_cli(rest: &[String]) -> ExitCode {
    let chromium_id = if rest.first().map(String::as_str) == Some("--chromium-id") {
        rest.get(1).map(String::as_str)
    } else {
        None
    };

    let Ok(self_exe) = std::env::current_exe() else {
        eprintln!("ndownloader-host: could not resolve current executable path");
        return ExitCode::FAILURE;
    };

    match install_manifests(&self_exe, chromium_id) {
        Ok(report) => {
            for path in &report.installed {
                println!("Installed: {}", path.display());
            }
            if report.skipped_chromium_missing_id {
                println!(
                    "Note: pass --chromium-id <EXTENSION_ID> to also register Chrome/Brave/Edge."
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("ndownloader-host: manifest install failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn forward_request<F>(endpoint: &Path, request: &IpcRequest, spawn_gui: F) -> IpcResponse
where
    F: Fn() -> Result<(), String>,
{
    match send_local_request(endpoint, request) {
        Ok(resp) => return resp,
        Err(err) if matches!(request, IpcRequest::Ping) && is_not_running(&err) => {
            // Let the browser extension know the native host is installed even
            // when the desktop app is currently closed.
            return IpcResponse::Pong {
                version: env!("CARGO_PKG_VERSION").to_string(),
            };
        }
        Err(err) if !is_not_running(&err) => {
            return IpcResponse::Error {
                message: format!("IPC error: {err}"),
            };
        }
        Err(_) => {}
    }

    // GUI is not listening yet: spawn it detached and retry briefly.
    if let Err(err) = spawn_gui() {
        return IpcResponse::Error {
            message: format!("ndownloader-gui is not running and could not be started: {err}"),
        };
    }

    let deadline = Instant::now() + LAUNCH_WAIT_TIMEOUT;
    while Instant::now() < deadline {
        thread::sleep(LAUNCH_POLL_STEP);
        match send_local_request(endpoint, request) {
            Ok(resp) => return resp,
            Err(err) if is_not_running(&err) => continue,
            Err(err) => {
                return IpcResponse::Error {
                    message: format!("IPC error after launching GUI: {err}"),
                };
            }
        }
    }

    IpcResponse::Error {
        message: "Timed out waiting for ndownloader-gui to start".to_string(),
    }
}

fn spawn_sibling_gui() -> Result<(), String> {
    let gui_bin = sibling_gui_binary().map_err(|e| e.to_string())?;
    if !gui_bin.exists() {
        return Err(format!("binary not found at {}", gui_bin.display()));
    }
    // Critical: detach stdio to null so the child GUI never inherits the
    // browser's Native Messaging stdout pipe.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        // Firefox on Windows runs Native Messaging hosts in a Job Object that
        // terminates child processes when the host exits unless they break away.
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;

        let breakaway = Command::new(&gui_bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS)
            .spawn();
        if breakaway.is_ok() {
            return Ok(());
        }
        // Fallback if the current Job Object disallows breakaway.
        Command::new(&gui_bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Command::new(&gui_bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ndownloader_ipc::{BrowserCapture, read_frame, write_frame};
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn ping_succeeds_even_when_gui_is_offline() {
        let missing = Path::new("/tmp/ndownloader-host-offline-test.sock");
        let resp = forward_request(missing, &IpcRequest::Ping, || {
            panic!("Ping should not launch GUI")
        });
        assert!(matches!(resp, IpcResponse::Pong { .. }));
    }

    #[test]
    fn capture_spawns_gui_and_delivers_payload_once_listening() {
        let dir =
            std::env::temp_dir().join(format!("ndownloader-host-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("ipc.sock");
        let _ = std::fs::remove_file(&sock);

        let spawned = Arc::new(AtomicBool::new(false));
        let spawned_cb = Arc::clone(&spawned);
        let sock_cb = sock.clone();

        let capture = IpcRequest::CaptureDownload(BrowserCapture {
            url: "https://example.com/archive.zip".into(),
            suggested_filename: Some("archive.zip".into()),
            referer: Some("https://example.com/downloads".into()),
            user_agent: Some("TestUA/1.0".into()),
            cookies: Some("session=abc".into()),
            mime_type: Some("application/zip".into()),
            browser: Some("firefox".into()),
        });
        let expected = capture.clone();

        let resp = forward_request(&sock, &capture, move || {
            spawned_cb.store(true, Ordering::SeqCst);
            let sock_bg = sock_cb.clone();
            let expected_bg = expected.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(80));
                let listener = UnixListener::bind(&sock_bg).unwrap();
                let (mut stream, _) = listener.accept().unwrap();
                let got: IpcRequest = read_frame(&mut stream).unwrap().unwrap();
                assert_eq!(got, expected_bg);
                write_frame(&mut stream, &IpcResponse::Accepted).unwrap();
            });
            Ok(())
        });

        assert!(spawned.load(Ordering::SeqCst));
        assert_eq!(resp, IpcResponse::Accepted);

        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_dir(&dir);
    }
}
