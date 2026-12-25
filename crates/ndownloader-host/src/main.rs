//! Browser Native Messaging bridge for `ndownloader`.
//!
//! Reads length-prefixed JSON messages from stdin and responds on stdout.
//! Local socket / Windows named pipe forwarding into `ndownloader-gui` lands
//! in M4 (Browser Integration).

use ndownloader_ipc::{IpcRequest, IpcResponse, read_native_message, write_native_message};
use std::io;
use std::process::ExitCode;

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("ndownloader-host {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();

    loop {
        match read_native_message(&mut reader) {
            Ok(Some(request)) => {
                let response = handle_request(&request);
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

fn handle_request(request: &IpcRequest) -> IpcResponse {
    match request {
        IpcRequest::Ping => IpcResponse::Pong {
            version: env!("CARGO_PKG_VERSION").to_string(),
        },
        IpcRequest::ShowWindow | IpcRequest::CaptureDownload(_) | IpcRequest::GrabLinks { .. } => {
            IpcResponse::Error {
                message: "GUI IPC bridge is not wired yet (planned for M4)".to_string(),
            }
        }
    }
}
