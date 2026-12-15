//! Shared HTTP response helpers, in the same minimal-hyper style as
//! `src/bin/ytdlp_server.rs` (no framework — see that file for the
//! request-handling loop this binary's `main.rs` mirrors).

use std::collections::HashMap;

use std::convert::Infallible;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, combinators::UnsyncBoxBody};
use hyper::body::Body;
use hyper::{Response, StatusCode};
use serde::Serialize;
use serde_json::Value;

/// An SSE keepalive event, for streams that would otherwise stay silent
/// long enough for a proxy to drop them.
pub const PING: &[u8] = b"event: ping\ndata: 0\n\n";

/// Boxed so a handler can stream (the player's SSE feed, see `playback`)
/// as well as return a plain buffered body (`full`).
pub type HyperResponse = Response<UnsyncBoxBody<Bytes, Infallible>>;

/// Cross-origin access for the hosted PWA (a static copy of the player on
/// another origin, such as Cloudflare Pages, that talks to this server). Off
/// unless `MUSICLIB_CORS_ORIGINS` lists exact origins, comma-separated:
/// `https://musiclib.example.pages.dev`. The server has no login of its own
/// (the tailnet is the gate), so only those origins may call it from a
/// browser; the sensitive routes also still need their custom header, which
/// makes every such call a preflighted one.
pub mod cors {
    use std::sync::OnceLock;

    use hyper::header::{HeaderMap, HeaderValue, ORIGIN};
    use hyper::{Response, StatusCode};

    use super::{HyperResponse, full};

    fn allowed() -> &'static [String] {
        static ORIGINS: OnceLock<Vec<String>> = OnceLock::new();
        ORIGINS.get_or_init(|| {
            std::env::var("MUSICLIB_CORS_ORIGINS")
                .unwrap_or_default()
                .split(',')
                .map(|o| o.trim().trim_end_matches('/').to_owned())
                .filter(|o| !o.is_empty())
                .collect()
        })
    }

    /// The request's `Origin`, if it is one of the allowed ones.
    pub fn origin_if_allowed(headers: &HeaderMap) -> Option<HeaderValue> {
        let origin = headers.get(ORIGIN)?;
        let text = origin.to_str().ok()?;
        allowed().iter().any(|o| o == text).then(|| origin.clone())
    }

    /// The answer to an `OPTIONS` preflight from an allowed origin.
    pub fn preflight(request: &HeaderMap, origin: HeaderValue) -> HyperResponse {
        let mut builder = Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header("Access-Control-Allow-Origin", origin)
            .header(
                "Access-Control-Allow-Methods",
                "GET, POST, PUT, PATCH, DELETE, OPTIONS",
            )
            .header("Access-Control-Max-Age", "600")
            .header("Vary", "Origin, Access-Control-Request-Headers");
        if let Some(h) = request.get("access-control-request-headers") {
            builder = builder.header("Access-Control-Allow-Headers", h);
        }
        // Chrome asks before a public page may reach a private address.
        if request.contains_key("access-control-request-private-network") {
            builder = builder.header("Access-Control-Allow-Private-Network", "true");
        }
        builder.body(full(Vec::new())).expect("response builder")
    }

    /// Marks a normal response as readable by `origin`.
    pub fn apply(response: &mut HyperResponse, origin: HeaderValue) {
        let headers = response.headers_mut();
        headers.insert("Access-Control-Allow-Origin", origin);
        headers.append("Vary", HeaderValue::from_static("Origin"));
    }
}

pub fn full(body: impl Into<Bytes>) -> UnsyncBoxBody<Bytes, Infallible> {
    Full::new(body.into()).boxed_unsync()
}

pub fn json(status: StatusCode, body: Value) -> HyperResponse {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(full(body.to_string()))
        .expect("response builder")
}

pub fn json_typed<T: Serialize>(status: StatusCode, body: &T) -> HyperResponse {
    match serde_json::to_value(body) {
        Ok(v) => json(status, v),
        Err(e) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &e.to_string(),
        ),
    }
}

/// Error body per store-protocol/specification.md §9: `{"code", "message"}`.
pub fn error(status: StatusCode, code: &str, message: &str) -> HyperResponse {
    json(
        status,
        serde_json::json!({ "code": code, "message": message }),
    )
}

pub fn not_found() -> HyperResponse {
    error(StatusCode::NOT_FOUND, "not_found", "no such resource")
}

/// Percent-decoded `key=value` pairs of a query string (later keys win).
pub fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            let mut it = p.splitn(2, '=');
            let k = it.next()?;
            let v = it.next().unwrap_or("");
            Some((
                urlencoding::decode(k).ok()?.into_owned(),
                urlencoding::decode(v).ok()?.into_owned(),
            ))
        })
        .collect()
}

pub fn method_not_allowed() -> HyperResponse {
    error(
        StatusCode::METHOD_NOT_ALLOWED,
        "invalid_input",
        "method not allowed for this resource",
    )
}

/// The response for an edit that failed (see `ops`).
pub fn op_error(e: crate::player::ops::OpError) -> HyperResponse {
    use crate::player::ops::OpError;
    match e {
        OpError::Invalid(m) => error(StatusCode::BAD_REQUEST, "invalid_input", &m),
        OpError::Internal(m) => error(StatusCode::INTERNAL_SERVER_ERROR, "internal", &m),
    }
}

/// An edit answered with an outcome its handler doesn't expect: a bug.
pub fn op_unexpected(outcome: &crate::player::ops::Outcome) -> HyperResponse {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        &format!("unexpected outcome {outcome:?}"),
    )
}

/// What the wire step needs to know about a request, taken before the
/// handler consumes it.
pub struct WireRequest {
    get: bool,
    path: String,
    gzip: bool,
    if_none_match: Option<String>,
}

impl WireRequest {
    pub fn of<B>(req: &hyper::Request<B>) -> Self {
        let header = |name| req.headers().get(name).and_then(|v| v.to_str().ok());
        Self {
            get: req.method() == hyper::Method::GET,
            path: req.uri().path().to_owned(),
            gzip: header("accept-encoding").is_some_and(|v| {
                v.split(',')
                    .any(|c| c.trim().split(';').next() == Some("gzip"))
            }),
            if_none_match: header("if-none-match").map(str::to_owned),
        }
    }
}

/// How long a browser may reuse a library answer without asking, and how long
/// past that it may still show it while fetching a fresh one in the
/// background (`stale-while-revalidate`). On a server an ocean away a request
/// costs 150 ms and more, so a page seen before opens at once and corrects
/// itself a moment later. The client skips the cache for a while after one of
/// its own edits (`api.js`).
const LIBRARY_CACHE: &str = "private, max-age=30, stale-while-revalidate=86400";

/// Library reads that change rarely: an entry, where it plays, an artist's
/// discography, a release's tracks, the playlists, a search. Not the
/// playback session, logins, jobs or anything else live.
fn cacheable(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/") else {
        return false;
    };
    let mut parts = rest.split('/');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("entries"), Some(id), None, None) => id.bytes().all(|b| b.is_ascii_digit()),
        (Some("entries"), Some(id), Some("playable-sources" | "discography"), None) => {
            id.bytes().all(|b| b.is_ascii_digit())
        }
        (Some("releases"), Some(id), Some("tracks"), None) => {
            id.bytes().all(|b| b.is_ascii_digit())
        }
        (Some("playlists"), None, ..) | (Some("playlists"), Some(_), None, None) => true,
        (Some("library"), Some("search"), None, None) => true,
        _ => false,
    }
}

/// Last step before a response leaves: for a buffered JSON answer to a GET it
/// adds an `ETag` (and answers `If-None-Match` with a body-less 304), cache
/// headers for the library reads above, and gzip at its fastest level when
/// the client takes it. That level keeps the weak edge CPU out of it (about a
/// millisecond for the larger answers) and still cuts JSON to a fifth.
/// Streams (the session's SSE feed), other types and errors pass untouched.
pub async fn on_the_wire(req: &WireRequest, response: HyperResponse) -> HyperResponse {
    use hyper::header::{
        CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, ETAG, VARY,
    };
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::io::Write;

    let json = response
        .headers()
        .get(CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"application/json"));
    if !req.get
        || response.status() != StatusCode::OK
        || !json
        || response.headers().contains_key(CONTENT_ENCODING)
        || response.body().size_hint().exact().is_none()
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = body
        .collect()
        .await
        .map(|c| c.to_bytes())
        .unwrap_or_default();

    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    let etag = format!("W/\"{:x}-{:x}\"", hasher.finish(), bytes.len());
    parts
        .headers
        .insert(ETAG, etag.parse().expect("etag is ascii"));
    if cacheable(&req.path) {
        parts.headers.insert(
            CACHE_CONTROL,
            hyper::header::HeaderValue::from_static(LIBRARY_CACHE),
        );
    }
    parts.headers.append(
        VARY,
        hyper::header::HeaderValue::from_static("Accept-Encoding"),
    );

    let unchanged = req
        .if_none_match
        .as_deref()
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag || t.trim() == "*"));
    if unchanged {
        parts.status = StatusCode::NOT_MODIFIED;
        parts.headers.remove(CONTENT_TYPE);
        parts.headers.remove(CONTENT_LENGTH);
        return Response::from_parts(parts, full(Vec::new()));
    }

    let mut out = bytes.to_vec();
    if req.gzip && out.len() >= 1024 {
        let mut enc = flate2::write::GzEncoder::new(
            Vec::with_capacity(out.len() / 4),
            flate2::Compression::fast(),
        );
        if enc.write_all(&out).is_ok() {
            if let Ok(packed) = enc.finish() {
                if packed.len() < out.len() {
                    out = packed;
                    parts.headers.insert(
                        CONTENT_ENCODING,
                        hyper::header::HeaderValue::from_static("gzip"),
                    );
                }
            }
        }
    }
    parts.headers.insert(CONTENT_LENGTH, out.len().into());
    Response::from_parts(parts, full(out))
}

#[cfg(test)]
mod wire_tests {
    use std::io::Read;

    use super::*;

    fn request(path: &str, gzip: bool, inm: Option<&str>) -> WireRequest {
        WireRequest {
            get: true,
            path: path.to_owned(),
            gzip,
            if_none_match: inm.map(str::to_owned),
        }
    }

    fn big() -> Value {
        serde_json::json!({ "rows": (0..400).map(|i| format!("track number {i}")).collect::<Vec<_>>() })
    }

    async fn body(r: HyperResponse) -> Vec<u8> {
        r.into_body().collect().await.unwrap().to_bytes().to_vec()
    }

    #[tokio::test]
    async fn gzips_big_json_and_it_round_trips() {
        let plain = big().to_string();
        let r = on_the_wire(
            &request("/api/entries/5", true, None),
            json(StatusCode::OK, big()),
        )
        .await;
        assert_eq!(r.headers()["content-encoding"], "gzip");
        assert!(
            r.headers()["cache-control"]
                .to_str()
                .unwrap()
                .contains("stale-while-revalidate")
        );
        let packed = body(r).await;
        assert!(packed.len() < plain.len() / 3);
        let mut text = String::new();
        flate2::read::GzDecoder::new(&packed[..])
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, plain);
    }

    #[tokio::test]
    async fn small_or_unaccepted_stays_plain() {
        let small = json(StatusCode::OK, serde_json::json!({ "ok": true }));
        let r = on_the_wire(&request("/api/playlists", true, None), small).await;
        assert!(!r.headers().contains_key("content-encoding"));
        let r = on_the_wire(
            &request("/api/entries/5", false, None),
            json(StatusCode::OK, big()),
        )
        .await;
        assert!(!r.headers().contains_key("content-encoding"));
    }

    #[tokio::test]
    async fn matching_etag_gets_a_304() {
        let first = on_the_wire(
            &request("/api/entries/5", false, None),
            json(StatusCode::OK, big()),
        )
        .await;
        let etag = first.headers()["etag"].to_str().unwrap().to_owned();
        let again = on_the_wire(
            &request("/api/entries/5", true, Some(&etag)),
            json(StatusCode::OK, big()),
        )
        .await;
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
        assert!(body(again).await.is_empty());
    }

    #[tokio::test]
    async fn live_routes_are_never_cached() {
        for path in [
            "/api/playback/state",
            "/api/spotify/status",
            "/api/jobs",
            "/api/entries/5/edit",
            "/api/entries/x",
        ] {
            let r = on_the_wire(&request(path, true, None), json(StatusCode::OK, big())).await;
            assert!(!r.headers().contains_key("cache-control"), "{path}");
        }
    }

    #[tokio::test]
    async fn errors_and_non_gets_pass_through() {
        let r = on_the_wire(&request("/api/entries/5", true, None), not_found()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert!(!r.headers().contains_key("etag"));
        let mut post = request("/api/entries/5", true, None);
        post.get = false;
        let r = on_the_wire(&post, json(StatusCode::OK, big())).await;
        assert!(!r.headers().contains_key("etag"));
    }
}
