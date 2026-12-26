//! Initial 1-byte ranged GET probe to learn size, filename, validator, and final URL.

use crate::client::{Limiter, host_of};
use crate::filename::{percent_decode, resolve_filename};
use crate::{CoreError, DownloadTarget, RequestSpec};
use reqwest::header::{
    ACCEPT_ENCODING, AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_RANGE, COOKIE, ETAG, HeaderName,
    HeaderValue, IF_RANGE, LAST_MODIFIED, PROXY_AUTHORIZATION, RANGE, REFERER, RETRY_AFTER,
    USER_AGENT,
};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use url::Url;

/// Probes `spec.url` with a 1-byte ranged GET (`Range: bytes=0-0`).
///
/// `HEAD` is avoided because many servers misreport length or range support on it.
/// On `416 Range Not Satisfiable` (typically a 0-byte resource), retries once
/// without `Range`.
pub async fn probe(
    client: &Client,
    limiter: Option<&Limiter>,
    spec: &RequestSpec,
    header_timeout: Duration,
    cancel: &CancellationToken,
) -> Result<DownloadTarget, CoreError> {
    Url::parse(&spec.url).map_err(|e| CoreError::InvalidUrl(spec.url.clone(), e.to_string()))?;

    let probe_host = host_of(&spec.url);
    let _permit = match limiter {
        Some(l) => Some(l.acquire(&probe_host, cancel).await?),
        None => None,
    };

    let mut res = send_probe(client, spec, true, header_timeout, cancel).await?;
    if res.status() == StatusCode::RANGE_NOT_SATISFIABLE {
        drop(res);
        res = send_probe(client, spec, false, header_timeout, cancel).await?;
    }

    if !res.status().is_success() {
        return Err(status_error(res, cancel).await);
    }

    let resolved_url = strip_url_userinfo(res.url().as_str());
    let validator = validator_of(&res);
    // Decode raw header bytes lossily so servers sending raw UTF-8 in
    // Content-Disposition are not silently rejected by ASCII-only `to_str()`.
    let disposition = res
        .headers()
        .get(CONTENT_DISPOSITION)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    let filename = resolve_filename(
        disposition.as_deref(),
        &resolved_url,
        spec.suggested_filename.as_deref(),
    );

    let (size, resumable) = if res.status() == StatusCode::PARTIAL_CONTENT {
        let content_range = res
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        match parse_content_range_total(content_range) {
            Some(total) => (Some(total), true),
            None => (None, false),
        }
    } else {
        (res.content_length(), false)
    };

    Ok(DownloadTarget {
        resolved_url,
        filename,
        size,
        resumable,
        validator,
    })
}

async fn send_probe(
    client: &Client,
    spec: &RequestSpec,
    ranged: bool,
    header_timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Response, CoreError> {
    // Strip embedded URL userinfo before handing to reqwest so `apply_request_headers`
    // is the single source of truth for Basic auth (percent-decoded, origin-scoped,
    // and never overriding an explicit `Authorization` header).
    let clean_url = strip_url_userinfo(&spec.url);
    let mut req = apply_request_headers(client.get(&clean_url), spec, &clean_url);
    if ranged {
        req = req.header(RANGE, "bytes=0-0");
    }

    let send_fut = req.send();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(CoreError::Canceled),
        res = tokio::time::timeout(header_timeout, send_fut) => {
            match res {
                Ok(Ok(response)) => Ok(response),
                Ok(Err(err)) => Err(CoreError::Http(err)),
                Err(_) => Err(CoreError::HeaderTimeout(header_timeout)),
            }
        }
    }
}

/// Returns `true` only when `a` and `b` share scheme, host, and effective port.
pub fn same_origin(a: &str, b: &str) -> bool {
    let (Ok(ua), Ok(ub)) = (Url::parse(a), Url::parse(b)) else {
        return false;
    };
    ua.scheme().eq_ignore_ascii_case(ub.scheme())
        && ua.host_str().map(str::to_ascii_lowercase) == ub.host_str().map(str::to_ascii_lowercase)
        && ua.port_or_known_default() == ub.port_or_known_default()
}

fn is_sensitive_header(name: &HeaderName) -> bool {
    *name == AUTHORIZATION
        || *name == PROXY_AUTHORIZATION
        || *name == COOKIE
        || matches!(
            name.as_str(),
            "cookie2" | "x-api-key" | "x-auth-token" | "x-csrf-token" | "x-xsrf-token"
        )
}

fn strip_url_userinfo(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw) else {
        return raw.to_string();
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
    }
    parsed.into()
}

/// Applies browser/user headers from `spec` while always enforcing
/// `Accept-Encoding: identity` so byte ranges are never transparently decoded.
///
/// Cookies, `Authorization`, URL-embedded Basic logins, and other sensitive
/// custom headers are attached only when `target_url` has the same origin
/// (scheme, host, and port) as `spec.url`, preventing credential leaks after
/// cross-origin redirects.
pub(crate) fn apply_request_headers(
    mut req: RequestBuilder,
    spec: &RequestSpec,
    target_url: &str,
) -> RequestBuilder {
    let allow_credentials = same_origin(&spec.url, target_url);
    let mut has_explicit_auth = false;
    for (k, v) in &spec.headers {
        let Ok(name) = HeaderName::from_bytes(k.as_bytes()) else {
            continue;
        };
        if name == ACCEPT_ENCODING || name == RANGE || name == IF_RANGE {
            continue;
        }
        if name == AUTHORIZATION {
            has_explicit_auth = true;
        }
        if !allow_credentials && is_sensitive_header(&name) {
            continue;
        }
        if let Ok(value) = HeaderValue::from_str(v) {
            req = req.header(name, value);
        }
    }
    if allow_credentials
        && !has_explicit_auth
        && let Ok(parsed) = Url::parse(&spec.url)
        && (!parsed.username().is_empty() || parsed.password().is_some())
    {
        let user = percent_decode(parsed.username());
        let pass = parsed.password().map(percent_decode);
        req = req.basic_auth(user, pass);
    }
    if let Some(referer) = &spec.referer
        && let Ok(val) = HeaderValue::from_str(referer)
    {
        req = req.header(REFERER, val);
    }
    if let Some(ua) = &spec.user_agent
        && let Ok(val) = HeaderValue::from_str(ua)
    {
        req = req.header(USER_AGENT, val);
    }
    if allow_credentials
        && let Some(cookies) = &spec.cookies
        && let Ok(val) = HeaderValue::from_str(cookies)
    {
        req = req.header(COOKIE, val);
    }
    req.header(ACCEPT_ENCODING, "identity")
}

const ERROR_SNIPPET_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) async fn status_error(res: Response, cancel: &CancellationToken) -> CoreError {
    let retry_after = res
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok()?.trim().parse().ok())
        .map(Duration::from_secs);
    CoreError::HttpStatus {
        status: res.status().as_u16(),
        detail: read_error_snippet(res, cancel).await,
        retry_after,
    }
}

async fn read_error_snippet(mut res: Response, cancel: &CancellationToken) -> String {
    let mut buf = Vec::with_capacity(512);
    let read_fut = async {
        while let Ok(Some(chunk)) = res.chunk().await {
            let take = (512 - buf.len()).min(chunk.len());
            buf.extend_from_slice(&chunk[..take]);
            if buf.len() >= 512 {
                break;
            }
        }
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {}
        _ = tokio::time::timeout(ERROR_SNIPPET_TIMEOUT, read_fut) => {}
    }
    String::from_utf8_lossy(&buf).trim().to_string()
}

fn validator_of(res: &Response) -> Option<String> {
    // RFC 9110 §13.1.5 forbids weak ETags (W/"...") in `If-Range`; strict
    // servers respond 200 OK to them. Fall back to Last-Modified or none.
    if let Some(etag) = res
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("W/") && !s.starts_with("w/"))
    {
        return Some(etag.to_string());
    }
    res.headers()
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Parses `bytes <start>-<end>/<total_or_star>` into `(start, end, total)`.
pub fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let trimmed = value.trim();
    let rest = trimmed
        .strip_prefix("bytes ")
        .or_else(|| trimmed.strip_prefix("BYTES "))
        .or_else(|| {
            let (unit, after) = trimmed.split_once(char::is_whitespace)?;
            unit.eq_ignore_ascii_case("bytes").then_some(after.trim())
        })?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.trim().split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end = end_s.trim().parse::<u64>().ok()?;
    if start > end {
        return None;
    }
    let total_s = total_part.trim();
    let total = if total_s == "*" {
        None
    } else {
        let t = total_s.parse::<u64>().ok()?;
        if end >= t {
            return None;
        }
        Some(t)
    };
    Some((start, end, total))
}

/// Parses `N` out of `bytes 0-0/N`. Rejects `*` because an unknown total cannot
/// be planned into chunks.
pub fn parse_content_range_total(value: &str) -> Option<u64> {
    parse_content_range(value).and_then(|(_, _, total)| total)
}

#[cfg(test)]
mod tests {
    use super::{parse_content_range, parse_content_range_total};

    #[test]
    fn parse_content_range_handles_valid_star_and_invalid() {
        assert_eq!(
            parse_content_range("bytes 0-0/1234"),
            Some((0, 0, Some(1234)))
        );
        assert_eq!(
            parse_content_range("BYTES 10-99/100"),
            Some((10, 99, Some(100)))
        );
        assert_eq!(parse_content_range("bytes 0-0/*"), Some((0, 0, None)));
        assert_eq!(parse_content_range("bytes 50-10/100"), None);
        assert_eq!(parse_content_range("bytes 0-100/100"), None);
        assert_eq!(parse_content_range("items 0-0/10"), None);

        assert_eq!(parse_content_range_total("bytes 0-0/1234"), Some(1234));
        assert_eq!(parse_content_range_total("bytes 0-0/*"), None);
        assert_eq!(parse_content_range_total(""), None);
        assert_eq!(parse_content_range_total("garbage"), None);
    }
}
