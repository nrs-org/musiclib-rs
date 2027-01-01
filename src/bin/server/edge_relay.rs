//! Relays the edge server's Spotify stream (`src/bin/edge/spotify_stream.rs`)
//! to this server's player, so that the page plays it from its own origin.
//! On when `NRS_EDGE_URL` names the edge; only these two routes are relayed,
//! with the query rebuilt from checked values.
//!
//! The edge pauses Spotify when its stream's connection closes, so the body
//! passed on holds the upstream response: dropping it (the browser left)
//! closes the connection to the edge. There is one request in flight per
//! body and no read-ahead.

use std::{convert::Infallible, sync::LazyLock, time::Duration};

use http_body_util::{BodyExt as _, StreamBody};
use hyper::{Method, Response, StatusCode, body::Frame, header};
use musiclib_rs::player::respond::{self, HyperResponse};
use tracing::warn;

const STREAM: &str = "/api/spotify/stream";
const PAUSE: &str = "/api/spotify/stream/pause";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// For the pause only: a stream lasts as long as its track.
const PAUSE_TIMEOUT: Duration = Duration::from_secs(15);

/// What is passed on of the edge's response headers.
const HEADERS: [&str; 7] = [
    "content-type",
    "content-length",
    "cache-control",
    "x-accel-buffering",
    "x-spotify-track-id",
    "x-spotify-duration-ms",
    "x-spotify-start-ms",
];

pub static RELAY: LazyLock<EdgeRelay> =
    LazyLock::new(|| EdgeRelay::new(std::env::var("NRS_EDGE_URL").ok()));

pub fn handles(path: &str) -> bool {
    matches!(path, STREAM | PAUSE)
}

pub struct EdgeRelay {
    base: Option<String>,
    client: reqwest::Client,
}

impl EdgeRelay {
    pub fn new(url: Option<String>) -> Self {
        let base = url
            .map(|u| u.trim().trim_end_matches('/').to_owned())
            .filter(|u| !u.is_empty());
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            // Only ever the configured server.
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .expect("reqwest client");
        Self { base, client }
    }

    pub fn configured(&self) -> bool {
        self.base.is_some()
    }

    pub async fn route(&self, method: &Method, path: &str, query: &str) -> HyperResponse {
        let Some(base) = &self.base else {
            return respond::not_found();
        };
        let request = match (method, path) {
            (&Method::GET, STREAM) => match stream_query(query) {
                Ok(query) => self.client.get(format!("{base}{STREAM}?{query}")),
                Err(message) => {
                    return respond::error(StatusCode::BAD_REQUEST, "invalid_input", message);
                }
            },
            (&Method::POST, PAUSE) => self
                .client
                .post(format!("{base}{PAUSE}"))
                .timeout(PAUSE_TIMEOUT),
            _ => return respond::method_not_allowed(),
        };
        match request.send().await {
            Ok(upstream) => pass_on(upstream),
            Err(e) => {
                // The error names the URL; the log is the place for that.
                warn!("edge relay: {e}");
                respond::error(
                    StatusCode::BAD_GATEWAY,
                    "edge_unreachable",
                    "the edge server can't be reached",
                )
            }
        }
    }
}

/// The edge's query, from the parameters it knows.
fn stream_query(query: &str) -> Result<String, &'static str> {
    let params = respond::parse_query(query);
    let track = params
        .get("track")
        .filter(|t| t.len() == 22 && t.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or("missing or invalid Spotify track id")?;
    let mut out = format!("track={track}");
    for name in ["pos_ms", "sid"] {
        if let Some(value) = params.get(name) {
            let number: u64 = value.parse().map_err(|_| "pos_ms and sid are numbers")?;
            out.push_str(&format!("&{name}={number}"));
        }
    }
    if let Some(quality) = params.get("quality") {
        if !["96k", "128k", "160k", "256k", "flac"].contains(&quality.as_str()) {
            return Err("unknown quality");
        }
        out.push_str(&format!("&quality={quality}"));
    }
    Ok(out)
}

/// The edge's answer, its body streamed through as it comes.
fn pass_on(upstream: reqwest::Response) -> HyperResponse {
    let mut builder = Response::builder().status(upstream.status().as_u16());
    for name in HEADERS {
        if let Some(value) = upstream.headers().get(name) {
            builder = builder.header(name, value.as_bytes());
        }
    }
    if !upstream.headers().contains_key(header::CACHE_CONTROL) {
        builder = builder.header(header::CACHE_CONTROL, "no-store");
    }
    let chunks = futures::stream::unfold(upstream, |mut upstream| async move {
        match upstream.chunk().await {
            Ok(Some(chunk)) => Some((Ok::<_, Infallible>(Frame::data(chunk)), upstream)),
            Ok(None) => None,
            // The body can't carry an error: it ends here, and the player
            // sees a stream that stopped short of its track.
            Err(e) => {
                warn!("edge relay: the stream broke off: {e}");
                None
            }
        }
    });
    builder
        .body(StreamBody::new(chunks).boxed_unsync())
        .unwrap_or_else(|_| {
            respond::error(
                StatusCode::BAD_GATEWAY,
                "edge_bad_response",
                "the edge server sent an unusable answer",
            )
        })
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, sync::Arc};

    use hyper::{server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::{TcpListener, TcpStream},
        sync::oneshot,
        time::timeout,
    };

    use super::*;

    const TRACK: &str = "3zTtxetvDIMMREHrj4MhKm";
    const WAIT: Duration = Duration::from_secs(5);

    /// A relay to `edge` behind a real hyper server, as `main` runs it.
    async fn serve(edge: Option<String>) -> SocketAddr {
        let relay = Arc::new(EdgeRelay::new(edge));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let relay = Arc::clone(&relay);
                tokio::spawn(async move {
                    let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                        let relay = Arc::clone(&relay);
                        async move {
                            let uri = req.uri();
                            Ok::<_, Infallible>(
                                relay
                                    .route(req.method(), uri.path(), uri.query().unwrap_or(""))
                                    .await,
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        addr
    }

    /// Reads until `marker` has arrived, and returns all of it.
    async fn read_to(stream: &mut TcpStream, marker: &str) -> String {
        let mut got = Vec::new();
        let mut buf = [0u8; 1024];
        timeout(WAIT, async {
            while !String::from_utf8_lossy(&got).contains(marker) {
                let n = stream.read(&mut buf).await.unwrap();
                assert!(n > 0, "closed before {marker:?}");
                got.extend_from_slice(&buf[..n]);
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {marker:?} in {:?}", String::from_utf8_lossy(&got)));
        String::from_utf8(got).unwrap()
    }

    async fn get(addr: SocketAddr, path: &str) -> TcpStream {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nhost: pc\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        stream
    }

    /// A fake edge for one request: answers with `head` and one chunk, then
    /// sends nothing more. Reports the request line, and when the relay
    /// closes the connection.
    async fn idle_edge(
        head: &'static str,
    ) -> (String, oneshot::Receiver<String>, oneshot::Receiver<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (asked_tx, asked) = oneshot::channel();
        let (closed_tx, closed) = oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_to(&mut stream, "\r\n\r\n").await;
            let _ = asked_tx.send(request.lines().next().unwrap().to_owned());
            if !head.is_empty() {
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(b"5\r\nOggS1\r\n").await.unwrap();
            }
            let mut buf = [0u8; 64];
            while stream.read(&mut buf).await.is_ok_and(|n| n > 0) {}
            let _ = closed_tx.send(());
        });
        (url, asked, closed)
    }

    const HEAD: &str = "HTTP/1.1 200 OK\r\ncontent-type: audio/ogg\r\n\
        x-spotify-duration-ms: 4000\r\nx-other: no\r\ntransfer-encoding: chunked\r\n\r\n";

    #[tokio::test]
    async fn streams_as_it_comes_and_drops_the_edge_with_the_browser() {
        let (edge, asked, closed) = idle_edge(HEAD).await;
        let addr = serve(Some(format!("{edge}/"))).await;
        let query = format!("track={TRACK}&pos_ms=1600&quality=flac&sid=7&evil=1");
        let mut browser = get(addr, &format!("{STREAM}?{query}")).await;
        // The first chunk arrives although the edge's body has not ended.
        let got = read_to(&mut browser, "OggS1").await;
        assert!(got.starts_with("HTTP/1.1 200"), "{got}");
        assert!(got.contains("content-type: audio/ogg"), "{got}");
        assert!(got.contains("x-spotify-duration-ms: 4000"), "{got}");
        assert!(!got.contains("x-other"), "{got}");
        assert_eq!(
            asked.await.unwrap(),
            format!("GET {STREAM}?track={TRACK}&pos_ms=1600&sid=7&quality=flac HTTP/1.1")
        );
        drop(browser);
        timeout(WAIT, closed)
            .await
            .expect("edge left open")
            .unwrap();
    }

    #[tokio::test]
    async fn drops_the_edge_while_it_still_starts() {
        let (edge, asked, closed) = idle_edge("").await;
        let addr = serve(Some(edge)).await;
        let browser = get(addr, &format!("{STREAM}?track={TRACK}")).await;
        timeout(WAIT, asked).await.unwrap().unwrap();
        drop(browser);
        timeout(WAIT, closed)
            .await
            .expect("edge left open")
            .unwrap();
    }

    #[tokio::test]
    async fn passes_on_the_edges_errors_and_the_pause() {
        let (edge, asked, _closed) = idle_edge(
            "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\n\
             transfer-encoding: chunked\r\n\r\n",
        )
        .await;
        let addr = serve(Some(edge)).await;
        let mut browser = TcpStream::connect(addr).await.unwrap();
        let request = format!("POST {PAUSE} HTTP/1.1\r\nhost: pc\r\ncontent-length: 0\r\n\r\n");
        browser.write_all(request.as_bytes()).await.unwrap();
        let got = read_to(&mut browser, "OggS1").await;
        assert!(got.starts_with("HTTP/1.1 503"), "{got}");
        assert!(got.contains("content-type: application/json"), "{got}");
        assert_eq!(asked.await.unwrap(), format!("POST {PAUSE} HTTP/1.1"));
    }

    #[tokio::test]
    async fn refuses_what_it_does_not_relay() {
        // Nothing listens there: a request sent on would be a 502.
        let relay = EdgeRelay::new(Some("http://127.0.0.1:1".into()));
        let status = async |method: Method, path: &str, query: &str| {
            relay.route(&method, path, query).await.status()
        };
        for query in [
            "",
            "track=short",
            "track=3zTtxetvDIMMREHrj4Mh%2F%2E",
            "track=spotify:track:3zTtxetvDIMMREHrj4MhKm",
            &format!("track={TRACK}&pos_ms=-1"),
            &format!("track={TRACK}&sid=1%26a"),
            &format!("track={TRACK}&quality=320k"),
        ] {
            let got = status(Method::GET, STREAM, query).await;
            assert_eq!(got, StatusCode::BAD_REQUEST, "{query}");
        }
        let got = status(Method::POST, STREAM, "").await;
        assert_eq!(got, StatusCode::METHOD_NOT_ALLOWED);
        let got = status(Method::GET, PAUSE, "").await;
        assert_eq!(got, StatusCode::METHOD_NOT_ALLOWED);
        let got = status(Method::GET, STREAM, &format!("track={TRACK}")).await;
        assert_eq!(got, StatusCode::BAD_GATEWAY);
        assert!(!handles("/api/spotify/token"));
        assert!(!handles("/api/spotify/stream/other"));
    }

    #[tokio::test]
    async fn is_absent_without_an_edge() {
        for url in [None, Some(String::new()), Some(" / ".into())] {
            let relay = EdgeRelay::new(url);
            assert!(!relay.configured());
            let query = format!("track={TRACK}");
            let got = relay.route(&Method::GET, STREAM, &query).await;
            assert_eq!(got.status(), StatusCode::NOT_FOUND);
        }
    }
}
