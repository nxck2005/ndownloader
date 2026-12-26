//! Local IPC client transport (Unix domain socket on Unix, Named Pipe on Windows).

use crate::{IpcError, IpcRequest, IpcResponse, read_frame, write_frame};
use std::io;
use std::path::{Path, PathBuf};

/// Optional environment variable overriding the local IPC endpoint path (useful in tests).
pub const IPC_PATH_ENV: &str = "NDOWNLOADER_IPC_PATH";

/// Windows Named Pipe path shared between `ndownloader-gui` and `ndownloader-host`.
pub const WINDOWS_PIPE_PATH: &str = r"\\.\pipe\ndownloader-ipc";

/// Returns the default local IPC endpoint, respecting `NDOWNLOADER_IPC_PATH`.
pub fn default_local_endpoint() -> PathBuf {
    if let Some(override_path) = std::env::var_os(IPC_PATH_ENV)
        && !override_path.is_empty()
    {
        return PathBuf::from(override_path);
    }
    local_endpoint(&default_data_dir())
}

/// Computes the local IPC endpoint for a given application data directory.
pub fn local_endpoint(data_dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let _ = data_dir;
        PathBuf::from(WINDOWS_PIPE_PATH)
    }
    #[cfg(not(windows))]
    {
        data_dir.join("ndownloader.sock")
    }
}

/// Mirrors `ndownloader_core::store::default_data_dir` without pulling in `dirs`.
pub fn default_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("ndownloader");
        }
        PathBuf::from(".").join("ndownloader")
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("ndownloader");
        }
        PathBuf::from(".").join("ndownloader")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("ndownloader");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("ndownloader");
        }
        PathBuf::from(".").join("ndownloader")
    }
}

/// Sends one framed `IpcRequest` to the local `ndownloader-gui` server and waits
/// for one framed `IpcResponse`.
pub fn send_local_request(endpoint: &Path, request: &IpcRequest) -> Result<IpcResponse, IpcError> {
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let mut stream = UnixStream::connect(endpoint)?;
        let timeout = Some(Duration::from_secs(5));
        let _ = stream.set_read_timeout(timeout);
        let _ = stream.set_write_timeout(timeout);
        write_frame(&mut stream, request)?;
        read_frame(&mut stream)?.ok_or(IpcError::UnexpectedEof)
    }
    #[cfg(windows)]
    {
        use std::fs::OpenOptions;

        let mut pipe = OpenOptions::new().read(true).write(true).open(endpoint)?;
        write_frame(&mut pipe, request)?;
        read_frame(&mut pipe)?.ok_or(IpcError::UnexpectedEof)
    }
}

/// Returns `true` when the IPC error indicates `ndownloader-gui` is not currently listening.
pub fn is_not_running(err: &IpcError) -> bool {
    match err {
        IpcError::Io(io_err) => matches!(
            io_err.kind(),
            io::ErrorKind::NotFound
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::ConnectionReset
        ),
        _ => false,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;

    #[test]
    fn unix_socket_round_trip_delivers_request_and_response() {
        let dir = std::env::temp_dir().join(format!("ndownloader-ipc-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = local_endpoint(&dir);
        let _ = std::fs::remove_file(&sock);

        let listener = UnixListener::bind(&sock).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let req: IpcRequest = read_frame(&mut stream).unwrap().unwrap();
            assert_eq!(req, IpcRequest::ShowWindow);
            write_frame(&mut stream, &IpcResponse::Accepted).unwrap();
        });

        let resp = send_local_request(&sock, &IpcRequest::ShowWindow).unwrap();
        assert_eq!(resp, IpcResponse::Accepted);

        server.join().unwrap();
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn missing_socket_reports_not_running() {
        let missing = PathBuf::from("/tmp/ndownloader-definitely-missing-ipc.sock");
        let err = send_local_request(&missing, &IpcRequest::Ping { browser: None }).unwrap_err();
        assert!(is_not_running(&err), "unexpected error: {err:?}");
    }
}
