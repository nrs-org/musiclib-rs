//! Shared HTTP response helpers, in the same minimal-hyper style as
//! `src/bin/ytdlp_server.rs` (no framework — see that file for the
//! request-handling loop this binary's `main.rs` mirrors).

use std::collections::HashMap;

use std::convert::Infallible;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, combinators::UnsyncBoxBody};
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
