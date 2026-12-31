//! Shared local HTTP/1.1 and TLS HTTP/2 test server for `ndownloader-core` tests.
#![allow(dead_code)]

use flate2::Compression;
use flate2::write::GzEncoder;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_ENCODING,
    CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, LOCATION, RANGE, RETRY_AFTER,
};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode, Version};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoBuilder;
use std::collections::HashMap;
use std::convert::Infallible;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

type BoxBody = http_body_util::combinators::BoxBody<Bytes, Infallible>;

/// Deterministic, non-repeating payload that catches spliced or misaligned writes.
pub fn payload(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(7)).wrapping_add(i / 251)) as u8)
        .collect()
}

#[derive(Default)]
pub struct InflightCounter {
    inner: Mutex<(usize, usize)>,
}

impl InflightCounter {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn enter(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.0 += 1;
        if guard.0 > guard.1 {
            guard.1 = guard.0;
        }
    }

    fn leave(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.0 = guard.0.saturating_sub(1);
    }

    pub fn peak(&self) -> usize {
        self.inner.lock().unwrap().1
    }
}

pub struct ServerKnob {
    pub data: Vec<u8>,
    /// Paths that answer with something other than `data`.
    pub files: HashMap<String, Vec<u8>>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub accept_ranges: bool,
    pub gzip_if_offered: bool,
    /// Wait before every 64 KiB of a response.
    pub delay: Duration,
    pub probe_delay: Duration,
    pub fail_from: usize,
    pub hang_error_body: bool,
    pub change_etag_after: usize,
    pub corrupt_content_range_after: usize,
    pub truncate_single_stream_get_to: Option<usize>,
    pub hang_after: Option<usize>,
    /// If set, only request number `n` hangs (using `hang_after`).
    pub hang_only_request: Option<usize>,
    /// Caps any 206 range response to at most this many bytes.
    pub max_range_bytes: Option<u64>,
    /// Abruptly ends every 206 body after this many bytes while keeping full Content-Length.
    pub cut_range_after: Option<usize>,
    pub content_disposition: Option<String>,
    pub raw_content_disposition: Option<Vec<u8>>,
    pub redirect_from: Option<String>,
    pub redirect_to: Option<String>,
    pub rotating_redirect: bool,
    pub redirect_seq: usize,
    pub required_auth: Option<String>,
    pub shared_inflight: Option<Arc<InflightCounter>>,
    /// Answers 429 while this many range responses are open (`0` for no limit).
    pub max_open: usize,
    /// Answers 429 to this many requests first.
    pub busy_requests: usize,

    pub open: Arc<AtomicUsize>,
    pub refused: usize,
    pub served: usize,
    pub inflight: usize,
    pub max_inflight: usize,
    pub accept_encodings: Vec<String>,
    pub http_versions: Vec<Version>,
    pub last_headers: Vec<(String, String)>,
    pub all_headers: Vec<Vec<(String, String)>>,
}

impl ServerKnob {
    pub fn ranged(data: Vec<u8>) -> Self {
        Self {
            data,
            files: HashMap::new(),
            etag: Some("\"v1\"".to_string()),
            last_modified: None,
            accept_ranges: true,
            gzip_if_offered: false,
            delay: Duration::ZERO,
            probe_delay: Duration::ZERO,
            fail_from: 0,
            hang_error_body: false,
            change_etag_after: 0,
            corrupt_content_range_after: 0,
            truncate_single_stream_get_to: None,
            hang_after: None,
            hang_only_request: None,
            max_range_bytes: None,
            cut_range_after: None,
            content_disposition: None,
            raw_content_disposition: None,
            redirect_from: None,
            redirect_to: None,
            rotating_redirect: false,
            redirect_seq: 0,
            required_auth: None,
            shared_inflight: None,
            max_open: 0,
            busy_requests: 0,
            open: Arc::default(),
            refused: 0,
            served: 0,
            inflight: 0,
            max_inflight: 0,
            accept_encodings: Vec::new(),
            http_versions: Vec::new(),
            last_headers: Vec::new(),
            all_headers: Vec::new(),
        }
    }

    pub fn single_stream(data: Vec<u8>) -> Self {
        let mut s = Self::ranged(data);
        s.etag = None;
        s.accept_ranges = false;
        s
    }
}

pub struct FakeServer {
    pub addr: SocketAddr,
    pub scheme: &'static str,
    pub state: Arc<Mutex<ServerKnob>>,
    pub cert_der: Option<Vec<u8>>,
    shutdown: CancellationToken,
}

impl FakeServer {
    pub fn url(&self, path: &str) -> String {
        format!("{}://127.0.0.1:{}{}", self.scheme, self.addr.port(), path)
    }

    pub async fn start_http(knob: ServerKnob) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(knob));
        let shutdown = CancellationToken::new();

        let state_bg = Arc::clone(&state);
        let shutdown_bg = shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_bg.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let st = Arc::clone(&state_bg);
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req| handle(req, Arc::clone(&st)));
                            let _ = AutoBuilder::new(TokioExecutor::new())
                                .serve_connection(io, svc)
                                .await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            scheme: "http",
            state,
            cert_der: None,
            shutdown,
        }
    }

    /// Starts a local TLS server advertising both `h2` and `http/1.1` over ALPN.
    pub async fn start_tls_h2(knob: ServerKnob) -> Self {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let certified = rcgen::generate_simple_self_signed(vec![
            "127.0.0.1".to_string(),
            "localhost".to_string(),
        ])
        .unwrap();
        let cert_der = certified.cert.der().to_vec();
        let key_der = certified.signing_key.serialize_der();

        let mut tls_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(cert_der.clone())],
                rustls::pki_types::PrivateKeyDer::Pkcs8(
                    rustls::pki_types::PrivatePkcs8KeyDer::from(key_der),
                ),
            )
            .unwrap();
        tls_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(knob));
        let shutdown = CancellationToken::new();

        let state_bg = Arc::clone(&state);
        let shutdown_bg = shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_bg.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let acceptor = acceptor.clone();
                        let st = Arc::clone(&state_bg);
                        tokio::spawn(async move {
                            let Ok(tls_stream) = acceptor.accept(stream).await else { return };
                            let io = TokioIo::new(tls_stream);
                            let svc = service_fn(move |req| handle(req, Arc::clone(&st)));
                            let _ = AutoBuilder::new(TokioExecutor::new())
                                .serve_connection(io, svc)
                                .await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            scheme: "https",
            state,
            cert_der: Some(cert_der),
            shutdown,
        }
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

struct InflightGuard {
    state: Arc<Mutex<ServerKnob>>,
    shared: Option<Arc<InflightCounter>>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            shared.leave();
        }
        let mut st = self.state.lock().unwrap();
        st.inflight = st.inflight.saturating_sub(1);
    }
}

async fn handle(
    req: Request<Incoming>,
    state: Arc<Mutex<ServerKnob>>,
) -> Result<Response<BoxBody>, Infallible> {
    let path = req.uri().path().to_string();
    let version = req.version();
    let ae = req
        .headers()
        .get(ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let range_hdr = req
        .headers()
        .get(RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let if_range_hdr = req
        .headers()
        .get(IF_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let auth_hdr = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let headers_vec: Vec<(String, String)> = req
        .headers()
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
        .collect();

    let (
        n,
        data,
        etag,
        last_modified,
        accept_ranges,
        gzip_if_offered,
        delay,
        probe_delay,
        fail_from,
        hang_error_body,
        corrupt_content_range_after,
        truncate_single_stream_get_to,
        mut hang_after,
        hang_only_request,
        max_range_bytes,
        cut_range_after,
        disposition,
        raw_disposition,
        redirect,
        required_auth,
        shared,
        open,
        busy,
    ) = {
        let mut st = state.lock().unwrap();
        st.served += 1;
        let n = st.served;
        st.inflight += 1;
        if st.inflight > st.max_inflight {
            st.max_inflight = st.inflight;
        }
        st.accept_encodings.push(ae.clone());
        st.http_versions.push(version);
        st.last_headers = headers_vec.clone();
        st.all_headers.push(headers_vec);

        let busy = n <= st.busy_requests
            || (st.max_open > 0 && st.open.load(Ordering::SeqCst) >= st.max_open);
        if busy {
            st.refused += 1;
            st.inflight -= 1;
        } else {
            st.open.fetch_add(1, Ordering::SeqCst);
        }

        let mut etag = st.etag.clone();
        if st.change_etag_after > 0 && n > st.change_etag_after {
            etag = Some("\"rotated\"".to_string());
        }
        let redirect = match (&st.redirect_from, &st.redirect_to) {
            (Some(from), Some(to)) if from == &path => Some(to.clone()),
            _ => None,
        }
        .map(|to| {
            if st.rotating_redirect {
                st.redirect_seq += 1;
                format!("{to}?sig={}", st.redirect_seq)
            } else {
                to
            }
        });
        (
            n,
            st.files.get(&path).unwrap_or(&st.data).clone(),
            etag,
            st.last_modified.clone(),
            st.accept_ranges,
            st.gzip_if_offered,
            st.delay,
            st.probe_delay,
            st.fail_from,
            st.hang_error_body,
            st.corrupt_content_range_after,
            st.truncate_single_stream_get_to,
            st.hang_after,
            st.hang_only_request,
            st.max_range_bytes,
            st.cut_range_after,
            st.content_disposition.clone(),
            st.raw_content_disposition.clone(),
            redirect,
            st.required_auth.clone(),
            st.shared_inflight.clone(),
            Arc::clone(&st.open),
            busy,
        )
    };
    if busy {
        return Ok(Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header(RETRY_AFTER, "1")
            .body(full_body(Bytes::from_static(b"concurrency limit reached")))
            .unwrap());
    }

    if let Some(shared_ref) = &shared {
        shared_ref.enter();
    }
    let _guard = InflightGuard { state, shared };
    let open_guard = OpenGuard(open);

    if let Some(expected_auth) = required_auth
        && auth_hdr.as_deref() != Some(expected_auth.as_str())
    {
        return Ok(Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(full_body(Bytes::from_static(b"unauthorized")))
            .unwrap());
    }

    if let Some(target) = redirect {
        let res = Response::builder()
            .status(StatusCode::FOUND)
            .header(LOCATION, target)
            .body(full_body(Bytes::new()))
            .unwrap();
        return Ok(res);
    }

    if !probe_delay.is_zero() && n == 1 {
        tokio::time::sleep(probe_delay).await;
    }
    if !delay.is_zero() && n > 1 {
        tokio::time::sleep(delay).await;
    }
    if fail_from > 0 && n > fail_from {
        let body = if hang_error_body {
            hanging_body(b"partial err".to_vec(), 7)
        } else {
            full_body(Bytes::from_static(b"injected 500"))
        };
        return Ok(Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(body)
            .unwrap());
    }
    if n <= 1 || hang_only_request.is_some_and(|only| only != n) {
        hang_after = None;
    }

    if !accept_ranges {
        if n > 1
            && let Some(trunc) = truncate_single_stream_get_to
        {
            // Serve shorter body without Content-Length (chunked) so hyper does
            // not treat it as an EOF error and the engine's size check must catch it.
            let body = OneChunkStream {
                bytes: Some(Bytes::copy_from_slice(&data[..trunc.min(data.len())])),
            }
            .boxed();
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .body(body)
                .unwrap());
        }
        return Ok(serve_whole(
            &data,
            &ae,
            gzip_if_offered,
            hang_after,
            disposition,
        ));
    }

    let Some(range_str) = range_hdr else {
        return Ok(serve_whole(
            &data,
            &ae,
            gzip_if_offered,
            hang_after,
            disposition,
        ));
    };

    if let Some(ir) = &if_range_hdr {
        // Strict RFC 9110 §13.1.5 behavior: weak ETags never match If-Range.
        let weak = ir.starts_with("W/") || ir.starts_with("w/");
        let matches_etag = etag.as_deref() == Some(ir.as_str());
        let matches_lm = last_modified.as_deref() == Some(ir.as_str());
        if weak || (!matches_etag && !matches_lm) {
            return Ok(serve_whole(
                &data,
                &ae,
                gzip_if_offered,
                hang_after,
                disposition,
            ));
        }
    }

    let Some((start, mut end)) = parse_range(&range_str, data.len() as u64) else {
        return Ok(Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .body(full_body(Bytes::new()))
            .unwrap());
    };
    if let Some(cap) = max_range_bytes
        && cap > 0
    {
        end = end.min(start.saturating_add(cap - 1));
    }

    let slice = data[start as usize..=end as usize].to_vec();
    let cr_header = if corrupt_content_range_after > 0 && n > corrupt_content_range_after {
        format!("bytes 0-{}/{}", end.saturating_sub(start), data.len())
    } else {
        format!("bytes {start}-{end}/{}", data.len())
    };
    let mut builder = Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(ACCEPT_RANGES, "bytes")
        .header(CONTENT_RANGE, cr_header)
        .header(CONTENT_LENGTH, slice.len().to_string());
    if let Some(et) = etag {
        builder = builder.header(ETAG, et);
    }
    if let Some(lm) = last_modified {
        builder = builder.header(LAST_MODIFIED, lm);
    }
    if let Some(raw_cd) = raw_disposition {
        builder = builder.header(
            CONTENT_DISPOSITION,
            hyper::header::HeaderValue::from_bytes(&raw_cd).unwrap(),
        );
    } else if let Some(cd) = disposition {
        builder = builder.header(CONTENT_DISPOSITION, cd);
    }

    let body = match hang_after {
        Some(prefix) => hanging_body(slice, prefix),
        None => {
            let send = match cut_range_after {
                Some(cut) if cut < slice.len() => Bytes::from(slice[..cut].to_vec()),
                _ => Bytes::from(slice),
            };
            PacedBody {
                left: send,
                delay,
                sleep: None,
                open: Some(open_guard),
            }
            .boxed()
        }
    };
    Ok(builder.body(body).unwrap())
}

fn serve_whole(
    data: &[u8],
    accept_encoding: &str,
    gzip_if_offered: bool,
    hang_after: Option<usize>,
    disposition: Option<String>,
) -> Response<BoxBody> {
    let mut builder = Response::builder().status(StatusCode::OK);
    if let Some(cd) = disposition {
        builder = builder.header(CONTENT_DISPOSITION, cd);
    }

    if gzip_if_offered && accept_encoding.contains("gzip") {
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(data).unwrap();
        let compressed = enc.finish().unwrap();
        return builder
            .header(CONTENT_ENCODING, "gzip")
            .body(full_body(Bytes::from(compressed)))
            .unwrap();
    }

    builder = builder.header(CONTENT_LENGTH, data.len().to_string());
    let body = match hang_after {
        Some(prefix) => hanging_body(data.to_vec(), prefix),
        None => full_body(Bytes::copy_from_slice(data)),
    };
    builder.body(body).unwrap()
}

fn full_body(bytes: Bytes) -> BoxBody {
    Full::new(bytes).boxed()
}

fn hanging_body(data: Vec<u8>, prefix: usize) -> BoxBody {
    let send = Bytes::from(data[..prefix.min(data.len())].to_vec());
    PendingAfter { first: Some(send) }.boxed()
}

struct OpenGuard(Arc<AtomicUsize>);

impl Drop for OpenGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Sends 64 KiB at a time with a delay in between, like a slow connection.
struct PacedBody {
    left: Bytes,
    delay: Duration,
    sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
    open: Option<OpenGuard>,
}

impl hyper::body::Body for PacedBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        use std::future::Future;
        if let Some(sleep) = &mut self.sleep {
            std::task::ready!(sleep.as_mut().poll(cx));
            self.sleep = None;
        }
        if self.left.is_empty() {
            return std::task::Poll::Ready(None);
        }
        let len = self.left.len().min(64 * 1024);
        let part = self.left.split_to(len);
        if self.left.is_empty() {
            // Counted as closed before the client can see the last byte.
            self.open = None;
        } else if !self.delay.is_zero() {
            self.sleep = Some(Box::pin(tokio::time::sleep(self.delay)));
        }
        std::task::Poll::Ready(Some(Ok(Frame::data(part))))
    }
}

struct PendingAfter {
    first: Option<Bytes>,
}

impl hyper::body::Body for PendingAfter {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if let Some(bytes) = self.first.take() {
            std::task::Poll::Ready(Some(Ok(Frame::data(bytes))))
        } else {
            std::task::Poll::Pending
        }
    }
}

struct OneChunkStream {
    bytes: Option<Bytes>,
}

impl hyper::body::Body for OneChunkStream {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.bytes.take() {
            Some(b) => std::task::Poll::Ready(Some(Ok(Frame::data(b)))),
            None => std::task::Poll::Ready(None),
        }
    }
}

fn parse_range(header: &str, size: u64) -> Option<(u64, u64)> {
    let spec = header.strip_prefix("bytes=")?;
    let (lo, hi) = spec.split_once('-')?;
    let start: u64 = lo.parse().ok()?;
    if start >= size {
        return None;
    }
    let end = if hi.is_empty() {
        size - 1
    } else {
        hi.parse::<u64>().ok()?.min(size - 1)
    };
    (start <= end).then_some((start, end))
}
