mod common;

use common::{FakeServer, ServerKnob, payload};
use hyper::Version;
use ndownloader_core::RequestSpec;
use ndownloader_core::client::{ClientOptions, DEFAULT_HEADER_TIMEOUT, Limiter, build_client};
use ndownloader_core::probe::probe;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn force_http1_narrows_alpn_against_tls_http2_server() {
    let srv = FakeServer::start_tls_h2(ServerKnob::ranged(payload(64 * 1024))).await;
    let cert = srv.cert_der.clone().unwrap();

    // Force HTTP/1.1 -> server MUST observe HTTP/1.1, not h2.
    let client_h1 = build_client(&ClientOptions {
        force_http1: true,
        extra_root_certs_der: vec![cert.clone()],
        ..ClientOptions::default()
    })
    .unwrap();
    let target = probe(
        &client_h1,
        None,
        &RequestSpec::new(srv.url("/over-h1.bin")),
        DEFAULT_HEADER_TIMEOUT,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(target.size, Some(64 * 1024));
    assert!(target.resumable);
    {
        let st = srv.state.lock().unwrap();
        assert_eq!(st.http_versions.last().copied(), Some(Version::HTTP_11));
    }

    // Allowing HTTP/2 -> server negotiates h2 cleanly.
    let client_h2 = build_client(&ClientOptions {
        force_http1: false,
        extra_root_certs_der: vec![cert],
        ..ClientOptions::default()
    })
    .unwrap();
    let target2 = probe(
        &client_h2,
        None,
        &RequestSpec::new(srv.url("/over-h2.bin")),
        DEFAULT_HEADER_TIMEOUT,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(target2.size, Some(64 * 1024));
    {
        let st = srv.state.lock().unwrap();
        assert_eq!(st.http_versions.last().copied(), Some(Version::HTTP_2));
    }
}

#[tokio::test]
async fn probe_follows_redirect_forwards_headers_and_handles_empty_416() {
    let mut knob = ServerKnob::ranged(payload(4096));
    knob.redirect_from = Some("/start".to_string());
    knob.redirect_to = Some("/final/archive.tar.gz".to_string());
    knob.content_disposition = Some(r#"attachment; filename="real-name.bin""#.to_string());
    let srv = FakeServer::start_http(knob).await;

    let client = build_client(&ClientOptions::default()).unwrap();
    let limiter = Limiter::new(4, 2);
    let mut spec = RequestSpec::new(srv.url("/start"));
    spec.referer = Some("https://origin.example/page".into());
    spec.user_agent = Some("ndownloader-test/1.0".into());
    spec.cookies = Some("sid=xyz".into());
    // Caller-supplied Accept-Encoding must be overridden to identity.
    spec.headers.push(("Accept-Encoding".into(), "gzip".into()));
    spec.headers.push(("X-Custom".into(), "42".into()));

    let target = probe(
        &client,
        Some(&limiter),
        &spec,
        DEFAULT_HEADER_TIMEOUT,
        &CancellationToken::new(),
    )
    .await
    .unwrap();

    assert_eq!(target.resolved_url, srv.url("/final/archive.tar.gz"));
    assert_eq!(target.filename, "real-name.bin");
    assert_eq!(target.size, Some(4096));
    assert!(target.resumable);
    assert_eq!(target.validator.as_deref(), Some("\"v1\""));

    {
        let st = srv.state.lock().unwrap();
        assert!(st.accept_encodings.iter().all(|ae| ae == "identity"));
        assert!(
            st.last_headers
                .iter()
                .any(|(k, v)| k == "referer" && v == "https://origin.example/page")
        );
        assert!(
            st.last_headers
                .iter()
                .any(|(k, v)| k == "user-agent" && v == "ndownloader-test/1.0")
        );
        assert!(
            st.last_headers
                .iter()
                .any(|(k, v)| k == "cookie" && v == "sid=xyz")
        );
        assert!(
            st.last_headers
                .iter()
                .any(|(k, v)| k == "x-custom" && v == "42")
        );
    }

    // Empty file returns 416 to bytes=0-0; probe retries without Range.
    let empty_srv = FakeServer::start_http(ServerKnob::ranged(Vec::new())).await;
    let empty_target = probe(
        &client,
        None,
        &RequestSpec::new(empty_srv.url("/empty.txt")),
        DEFAULT_HEADER_TIMEOUT,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(empty_target.size, Some(0));
    assert!(!empty_target.resumable);
}

#[tokio::test]
async fn weak_etag_is_not_used_as_validator_and_falls_back_to_last_modified() {
    let mut knob = ServerKnob::ranged(payload(4096));
    knob.etag = Some("W/\"weak-1\"".into());
    knob.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
    let srv = FakeServer::start_http(knob).await;
    let client = build_client(&ClientOptions::default()).unwrap();

    let target = probe(
        &client,
        None,
        &RequestSpec::new(srv.url("/weak-with-lm.bin")),
        DEFAULT_HEADER_TIMEOUT,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        target.validator.as_deref(),
        Some("Wed, 21 Oct 2015 07:28:00 GMT")
    );

    // Without Last-Modified, a weak ETag yields no validator at all.
    srv.state.lock().unwrap().last_modified = None;
    let target_none = probe(
        &client,
        None,
        &RequestSpec::new(srv.url("/weak-only.bin")),
        DEFAULT_HEADER_TIMEOUT,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(target_none.validator, None);
}

#[tokio::test]
async fn hanging_error_body_respects_cancel() {
    let mut knob = ServerKnob::ranged(payload(4096));
    // Redirect on req 1, then return 500 with a hanging body on req 2.
    knob.redirect_from = Some("/err".into());
    knob.redirect_to = Some("/boom".into());
    knob.fail_from = 1;
    knob.hang_error_body = true;
    let srv = FakeServer::start_http(knob).await;
    let client = build_client(&ClientOptions::default()).unwrap();

    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel_bg.cancel();
    });

    let started = std::time::Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(1),
        probe(
            &client,
            None,
            &RequestSpec::new(srv.url("/err")),
            DEFAULT_HEADER_TIMEOUT,
            &cancel,
        ),
    )
    .await
    .expect("read_error_snippet hung instead of stopping on cancel")
    .unwrap_err();
    assert!(matches!(
        err,
        ndownloader_core::CoreError::HttpStatus { status: 500, .. }
    ));
    assert!(started.elapsed() < Duration::from_millis(800));
}

#[tokio::test]
async fn probe_decodes_raw_utf8_content_disposition_bytes() {
    let mut knob = ServerKnob::ranged(payload(4096));
    knob.raw_content_disposition =
        Some("attachment; filename=\"café;2026.pdf\"".as_bytes().to_vec());
    let srv = FakeServer::start_http(knob).await;
    let client = build_client(&ClientOptions::default()).unwrap();

    let target = probe(
        &client,
        None,
        &RequestSpec::new(srv.url("/fallback.bin")),
        DEFAULT_HEADER_TIMEOUT,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(target.filename, "café;2026.pdf");
}
