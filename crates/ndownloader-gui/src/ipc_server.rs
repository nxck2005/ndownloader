//! Local IPC server listening for messages from `ndownloader-host` and
//! secondary `ndownloader-gui` launches.

use ndownloader_ipc::{
    IpcError, IpcRequest, IpcResponse, MAX_NATIVE_MESSAGE_BYTES, read_native_message,
    write_native_message,
};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::mpsc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

/// Non-blocking inbox drained by `AppShell` on its UI poll tick.
pub struct IpcInbox {
    rx: mpsc::Receiver<IpcRequest>,
}

impl IpcInbox {
    pub fn drain(&self) -> Vec<IpcRequest> {
        let mut items = Vec::new();
        while let Ok(req) = self.rx.try_recv() {
            items.push(req);
        }
        items
    }
}

/// Guard keeping the Unix socket cleanup tied to application shutdown.
pub struct IpcServerGuard {
    #[cfg(unix)]
    socket_path: PathBuf,
}

impl Drop for IpcServerGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Starts the background local IPC listener on the current Tokio runtime.
pub fn start_ipc_server(
    endpoint: PathBuf,
    cancel: CancellationToken,
) -> Result<(IpcInbox, IpcServerGuard), std::io::Error> {
    let (tx, rx) = mpsc::channel();

    #[cfg(unix)]
    {
        if let Some(parent) = endpoint.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let _ = std::fs::remove_file(&endpoint);
        let listener = tokio::net::UnixListener::bind(&endpoint)?;
        let tx_bg = tx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else {
                            continue;
                        };
                        let tx_conn = tx_bg.clone();
                        tokio::spawn(async move {
                            let _ = handle_connection(stream, &tx_conn).await;
                        });
                    }
                }
            }
        });
        Ok((
            IpcInbox { rx },
            IpcServerGuard {
                socket_path: endpoint,
            },
        ))
    }

    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ServerOptions;

        let pipe_name = endpoint.to_string_lossy().into_owned();
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)?;
        let tx_bg = tx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    res = server.connect() => {
                        if res.is_err() {
                            break;
                        }
                        let connected = server;
                        let tx_conn = tx_bg.clone();
                        tokio::spawn(async move {
                            let _ = handle_connection(connected, &tx_conn).await;
                        });
                        match ServerOptions::new().create(&pipe_name) {
                            Ok(next) => server = next,
                            Err(_) => break,
                        }
                    }
                }
            }
        });
        Ok((IpcInbox { rx }, IpcServerGuard {}))
    }
}

async fn handle_connection<S>(mut stream: S, tx: &mpsc::Sender<IpcRequest>) -> Result<(), IpcError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Some(req) = read_async_request(&mut stream).await? else {
        return Ok(());
    };

    let response = match req {
        IpcRequest::Ping { .. } => {
            let _ = tx.send(req);
            IpcResponse::Pong {
                version: env!("CARGO_PKG_VERSION").to_string(),
            }
        }
        other => match tx.send(other) {
            Ok(()) => IpcResponse::Accepted,
            Err(_) => IpcResponse::Error {
                message: "ndownloader is shutting down".to_string(),
            },
        },
    };

    write_async_response(&mut stream, &response).await
}

async fn read_async_request<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<IpcRequest>, IpcError> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(IpcError::Io(err)),
    }

    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 {
        return Err(IpcError::UnexpectedEof);
    }
    if len > MAX_NATIVE_MESSAGE_BYTES {
        return Err(IpcError::MessageTooLarge(len));
    }

    let mut frame = vec![0u8; 4 + len];
    frame[..4].copy_from_slice(&len_buf);
    reader.read_exact(&mut frame[4..]).await?;
    read_native_message(Cursor::new(frame))
}

async fn write_async_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: &IpcResponse,
) -> Result<(), IpcError> {
    let mut frame = Vec::new();
    write_native_message(&mut frame, response)?;
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ndownloader_ipc::BrowserCapture;
    use ndownloader_ipc::transport::send_local_request;

    #[test]
    fn ipc_server_handles_ping_and_queues_capture_requests() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("gui-ipc.sock");
        let cancel = CancellationToken::new();

        let (inbox, guard) = {
            let _g = rt.enter();
            start_ipc_server(sock.clone(), cancel.clone()).unwrap()
        };

        let ping = IpcRequest::Ping {
            browser: Some("firefox".into()),
        };
        let pong = send_local_request(&sock, &ping).unwrap();
        assert!(matches!(pong, IpcResponse::Pong { .. }));

        let capture = BrowserCapture {
            url: "https://example.com/setup.exe".into(),
            suggested_filename: Some("setup.exe".into()),
            referer: Some("https://example.com/".into()),
            user_agent: Some("Browser/1.0".into()),
            cookies: Some("auth=xyz".into()),
            mime_type: None,
            browser: Some("chrome".into()),
        };
        let resp =
            send_local_request(&sock, &IpcRequest::CaptureDownload(capture.clone())).unwrap();
        assert_eq!(resp, IpcResponse::Accepted);

        let drained = inbox.drain();
        assert_eq!(drained, vec![ping, IpcRequest::CaptureDownload(capture)]);

        cancel.cancel();
        drop(guard);
        assert!(!sock.exists());
    }
}
