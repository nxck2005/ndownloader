//! Shared IPC protocol types, browser Native Messaging framing, local IPC
//! transport, and Native Messaging manifest installation.
//!
//! Kept intentionally dependency-light so `ndownloader-host` compiles quickly
//! and stays a tiny standalone bridge binary.

pub mod install;
pub mod transport;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};
use thiserror::Error;

/// Maximum native messaging payload size (1 MiB, matching Chrome/Firefox limits).
pub const MAX_NATIVE_MESSAGE_BYTES: usize = 1024 * 1024;

/// Payload forwarded from the browser extension when intercepting a download.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BrowserCapture {
    pub url: String,
    pub suggested_filename: Option<String>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    pub cookies: Option<String>,
    pub mime_type: Option<String>,
    pub browser: Option<String>,
}

/// Request sent from `ndownloader-host` (or a secondary instance) to `ndownloader-gui`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    /// `browser` is set when the browser extension asks, so the app knows it works.
    Ping {
        browser: Option<String>,
    },
    ShowWindow,
    CaptureDownload(BrowserCapture),
    GrabLinks {
        urls: Vec<String>,
    },
}

/// Reply returned by `ndownloader-gui` (or `ndownloader-host`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IpcResponse {
    Pong { version: String },
    Accepted,
    Error { message: String },
}

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("native message size {0} exceeds maximum {MAX_NATIVE_MESSAGE_BYTES} bytes")]
    MessageTooLarge(usize),
    #[error("unexpected end of stream while reading native message")]
    UnexpectedEof,
    #[error("invalid manifest configuration: {0}")]
    InvalidConfig(String),
}

/// Reads one length-prefixed (u32 little-endian) JSON frame.
///
/// Returns `Ok(None)` on a clean EOF before any header bytes are read.
pub fn read_frame<R: Read, T: DeserializeOwned>(mut reader: R) -> Result<Option<T>, IpcError> {
    let mut len_buf = [0u8; 4];
    match read_exact_or_clean_eof(&mut reader, &mut len_buf)? {
        ReadOutcome::CleanEof => return Ok(None),
        ReadOutcome::Complete => {}
    }

    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 {
        return Err(IpcError::UnexpectedEof);
    }
    if len > MAX_NATIVE_MESSAGE_BYTES {
        return Err(IpcError::MessageTooLarge(len));
    }

    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            IpcError::UnexpectedEof
        } else {
            IpcError::Io(e)
        }
    })?;

    Ok(Some(serde_json::from_slice(&payload)?))
}

/// Writes one length-prefixed (u32 little-endian) JSON frame and flushes.
pub fn write_frame<W: Write, T: Serialize>(mut writer: W, value: &T) -> Result<(), IpcError> {
    let payload = serde_json::to_vec(value)?;
    if payload.len() > MAX_NATIVE_MESSAGE_BYTES {
        return Err(IpcError::MessageTooLarge(payload.len()));
    }

    let len = u32::try_from(payload.len()).expect("checked <= MAX_NATIVE_MESSAGE_BYTES");
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(&payload)?;
    writer.flush()?;
    Ok(())
}

/// Reads one browser Native Messaging request from `reader`.
pub fn read_native_message<R: Read>(reader: R) -> Result<Option<IpcRequest>, IpcError> {
    read_frame(reader)
}

/// Writes one browser Native Messaging response to `writer` and flushes.
pub fn write_native_message<W: Write>(writer: W, response: &IpcResponse) -> Result<(), IpcError> {
    write_frame(writer, response)
}

enum ReadOutcome {
    CleanEof,
    Complete,
}

fn read_exact_or_clean_eof<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
) -> Result<ReadOutcome, IpcError> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..])? {
            0 if filled == 0 => return Ok(ReadOutcome::CleanEof),
            0 => return Err(IpcError::UnexpectedEof),
            n => filled += n,
        }
    }
    Ok(ReadOutcome::Complete)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frame(bytes: &[u8]) -> Vec<u8> {
        let mut out = (bytes.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(bytes);
        out
    }

    #[test]
    fn round_trip_native_request_and_response() {
        let req = IpcRequest::CaptureDownload(BrowserCapture {
            url: "https://example.com/file.bin".into(),
            suggested_filename: Some("file.bin".into()),
            referer: Some("https://example.com/".into()),
            user_agent: Some("TestBrowser/1.0".into()),
            cookies: Some("a=1".into()),
            mime_type: Some("application/octet-stream".into()),
            browser: Some("firefox".into()),
        });

        let wire = frame(&serde_json::to_vec(&req).unwrap());
        let decoded = read_native_message(Cursor::new(wire))
            .unwrap()
            .expect("expected request");
        assert_eq!(decoded, req);

        let mut out = Vec::new();
        let resp = IpcResponse::Pong {
            version: "0.3.0-dev".into(),
        };
        write_native_message(&mut out, &resp).unwrap();
        let len = u32::from_le_bytes(out[..4].try_into().unwrap()) as usize;
        assert_eq!(len, out.len() - 4);
        let parsed: IpcResponse = serde_json::from_slice(&out[4..]).unwrap();
        assert_eq!(parsed, resp);
    }

    #[test]
    fn clean_eof_returns_none() {
        let got = read_native_message(Cursor::new(Vec::<u8>::new())).unwrap();
        assert!(got.is_none());
    }

    #[test]
    fn truncated_header_or_body_errors() {
        assert!(matches!(
            read_native_message(Cursor::new(vec![1, 2])),
            Err(IpcError::UnexpectedEof)
        ));

        let mut truncated = 10u32.to_le_bytes().to_vec();
        truncated.extend_from_slice(b"short");
        assert!(matches!(
            read_native_message(Cursor::new(truncated)),
            Err(IpcError::UnexpectedEof)
        ));
    }

    #[test]
    fn oversized_message_is_rejected() {
        let too_big = ((MAX_NATIVE_MESSAGE_BYTES + 1) as u32)
            .to_le_bytes()
            .to_vec();
        assert!(matches!(
            read_native_message(Cursor::new(too_big)),
            Err(IpcError::MessageTooLarge(_))
        ));
    }
}
