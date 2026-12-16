//! The relay broker: lets the ytmusicapi helper on the VPS make its YouTube
//! requests from a phone (docs/plan-yt-relay.md).
//!
//! ```text
//! helper --POST /api/relay/fetch--> broker --SSE /api/relay/events--> phone
//! helper <------- answer ---------- broker <-- POST /api/relay/result -- phone
//! ```
//!
//! The broker only passes requests and answers along; the phone decides
//! what it will fetch (YouTube hosts only). One job runs at a time per phone,
//! and the newest connected phone takes the job. With no phone connected a
//! fetch fails at once (`503 no_relay`), so the radio fails fast and the
//! client falls back to the shuffle mix.

use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use http_body_util::{BodyExt as _, StreamBody};
use hyper::{Method, Response, StatusCode, body::Frame, http::HeaderMap};
use musiclib_rs::player::respond::{self, HyperResponse, PING};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, timeout_at},
};
use tracing::{debug, info};

pub const EVENTS: &str = "/api/relay/events";
pub const RESULT: &str = "/api/relay/result";
pub const FETCH: &str = "/api/relay/fetch";

/// How long a fetch waits for a phone's answer.
const JOB_TIMEOUT: Duration = Duration::from_secs(25);

pub fn handles(path: &str) -> bool {
    matches!(path, EVENTS | RESULT | FETCH)
}

/// A request for a phone to make.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FetchRequest {
    pub method: String,
    pub url: String,
    /// Name and value pairs; a name can repeat.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body_b64: String,
}

/// What the phone got back.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Answer {
    pub status: u16,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body_b64: String,
}

/// A phone's report: an answer, or why it has none.
#[derive(Debug, Deserialize)]
struct Report {
    id: String,
    error: Option<String>,
    #[serde(flatten)]
    answer: Option<Answer>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// No phone is connected.
    NoRelay,
    /// The phone didn't answer in time.
    Timeout,
    /// The phone disconnected with the job.
    Lost,
    /// The phone couldn't make the request.
    Phone(String),
}

impl Failure {
    fn response(&self) -> HyperResponse {
        match self {
            Self::NoRelay => respond::error(
                StatusCode::SERVICE_UNAVAILABLE,
                "no_relay",
                "no phone is connected to relay requests",
            ),
            Self::Timeout => respond::error(
                StatusCode::GATEWAY_TIMEOUT,
                "relay_timeout",
                "the phone didn't answer in time",
            ),
            Self::Lost => respond::error(
                StatusCode::BAD_GATEWAY,
                "relay_lost",
                "the phone disconnected before it answered",
            ),
            Self::Phone(e) => respond::error(StatusCode::BAD_GATEWAY, "relay_error", e),
        }
    }
}

struct Phone {
    conn: u64,
    /// One job at a time.
    turn: Arc<tokio::sync::Mutex<()>>,
    jobs: mpsc::UnboundedSender<String>,
}

struct Waiting {
    conn: u64,
    answer: oneshot::Sender<Result<Answer, String>>,
}

#[derive(Default)]
struct State {
    next_conn: u64,
    next_job: u64,
    /// In connection order: the last is the newest.
    phones: Vec<Phone>,
    waiting: HashMap<String, Waiting>,
}

pub struct Broker {
    state: Mutex<State>,
    timeout: Duration,
}

impl Default for Broker {
    fn default() -> Self {
        Self::with_timeout(JOB_TIMEOUT)
    }
}

/// A phone's connection: dropping it disconnects the phone.
pub struct Connection {
    broker: Arc<Broker>,
    conn: u64,
}

impl Drop for Connection {
    fn drop(&mut self) {
        let mut state = self.broker.state.lock().unwrap();
        state.phones.retain(|p| p.conn != self.conn);
        // Their senders drop, so those fetches fail at once.
        state.waiting.retain(|_, w| w.conn != self.conn);
        debug!(conn = self.conn, "relay phone left");
    }
}

impl Broker {
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            state: Mutex::default(),
            timeout,
        }
    }

    /// A phone connects. Its jobs arrive on the receiver, as JSON.
    pub fn connect(
        self: &Arc<Self>,
        device_id: &str,
    ) -> (Connection, mpsc::UnboundedReceiver<String>) {
        let (jobs, rx) = mpsc::unbounded_channel();
        let mut state = self.state.lock().unwrap();
        let conn = state.next_conn;
        state.next_conn += 1;
        state.phones.push(Phone {
            conn,
            turn: Arc::default(),
            jobs,
        });
        info!(conn, device_id, "relay phone connected");
        (
            Connection {
                broker: Arc::clone(self),
                conn,
            },
            rx,
        )
    }

    /// Has the newest phone make `request`.
    pub async fn fetch(&self, request: &FetchRequest) -> Result<Answer, Failure> {
        let deadline = Instant::now() + self.timeout;
        let (turn, conn) = {
            let state = self.state.lock().unwrap();
            let phone = state.phones.last().ok_or(Failure::NoRelay)?;
            (Arc::clone(&phone.turn), phone.conn)
        };
        let _turn = timeout_at(deadline, turn.lock_owned())
            .await
            .map_err(|_| Failure::Timeout)?;
        let (answer, answered) = oneshot::channel();
        let id = {
            let mut state = self.state.lock().unwrap();
            let id = state.next_job.to_string();
            state.next_job += 1;
            // The phone may have left while this waited for its turn.
            let Some(phone) = state.phones.iter().find(|p| p.conn == conn) else {
                return Err(Failure::Lost);
            };
            let job = json!({
                "id": id, "method": request.method, "url": request.url,
                "headers": request.headers, "body_b64": request.body_b64,
            });
            phone
                .jobs
                .send(job.to_string())
                .map_err(|_| Failure::Lost)?;
            state.waiting.insert(id.clone(), Waiting { conn, answer });
            id
        };
        let result = timeout_at(deadline, answered).await;
        self.state.lock().unwrap().waiting.remove(&id);
        match result {
            Ok(Ok(Ok(answer))) => Ok(answer),
            Ok(Ok(Err(e))) => Err(Failure::Phone(e)),
            Ok(Err(_)) => Err(Failure::Lost),
            Err(_) => Err(Failure::Timeout),
        }
    }

    /// A phone's report for job `id`; false when nothing waits for it any
    /// more (it timed out).
    fn complete(&self, report: Report) -> bool {
        let waiting = self.state.lock().unwrap().waiting.remove(&report.id);
        let Some(waiting) = waiting else {
            return false;
        };
        let result = match (report.answer, report.error) {
            (_, Some(error)) => Err(error),
            (Some(answer), None) => Ok(answer),
            (None, None) => Err("the phone's report has neither an answer nor an error".into()),
        };
        waiting.answer.send(result).is_ok()
    }
}

/// Whether the request came straight from this machine: not through the
/// reverse proxy (`tailscale serve`) that puts the tailnet on the loopback
/// address, which marks what it forwards.
pub fn is_local(peer: Option<std::net::SocketAddr>, headers: &HeaderMap) -> bool {
    peer.is_some_and(|p| p.ip().is_loopback())
        && !headers.contains_key("x-forwarded-for")
        && !headers.contains_key("tailscale-user-login")
}

/// The relay's routes (`handles` says which paths).
pub async fn route(
    broker: &Arc<Broker>,
    method: &Method,
    path: &str,
    query: &str,
    local: bool,
    body: &Bytes,
) -> HyperResponse {
    match (path, method) {
        (EVENTS, &Method::GET) => events(broker, &device_id(query)),
        (RESULT, &Method::POST) => match serde_json::from_slice::<Report>(body) {
            Ok(report) => {
                if broker.complete(report) {
                    respond::json(StatusCode::OK, json!({ "ok": true }))
                } else {
                    respond::error(StatusCode::NOT_FOUND, "gone", "no job waits for this")
                }
            }
            Err(e) => respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string()),
        },
        (FETCH, &Method::POST) => {
            if !local {
                return respond::error(
                    StatusCode::FORBIDDEN,
                    "local_only",
                    "only the helper on this machine can ask for a fetch",
                );
            }
            let request: FetchRequest = match serde_json::from_slice(body) {
                Ok(r) => r,
                Err(e) => {
                    return respond::error(
                        StatusCode::BAD_REQUEST,
                        "invalid_input",
                        &e.to_string(),
                    );
                }
            };
            match broker.fetch(&request).await {
                Ok(answer) => respond::json(StatusCode::OK, json!(answer)),
                Err(failure) => failure.response(),
            }
        }
        _ => respond::method_not_allowed(),
    }
}

fn device_id(query: &str) -> String {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == "device_id")
        .and_then(|(_, v)| urlencoding::decode(v).ok())
        .map(|v| v.into_owned())
        .unwrap_or_default()
}

/// The phone's job feed: SSE, one job per event, pinged while idle.
fn events(broker: &Arc<Broker>, device_id: &str) -> HyperResponse {
    let (connection, jobs) = broker.connect(device_id);
    let first = Bytes::from_static(b"retry: 2000\n: connected\n\n");
    let stream = futures::stream::unfold(
        (Some(first), jobs, connection),
        |(first, mut jobs, connection)| async move {
            if let Some(chunk) = first {
                return Some((chunk, (None, jobs, connection)));
            }
            let chunk = tokio::select! {
                job = jobs.recv() => Bytes::from(format!("data: {}\n\n", job?)),
                () = tokio::time::sleep(Duration::from_secs(15)) => Bytes::from_static(PING),
            };
            Some((chunk, (None, jobs, connection)))
        },
    );
    let body = StreamBody::new(futures::StreamExt::map(stream, |b| {
        Ok::<_, Infallible>(Frame::data(b))
    }));
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/event-stream")
        .header("Cache-Control", "no-cache")
        .header("X-Accel-Buffering", "no")
        .body(body.boxed_unsync())
        .expect("response builder")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(url: &str) -> FetchRequest {
        FetchRequest {
            method: "GET".into(),
            url: url.into(),
            headers: vec![("X-A".into(), "1".into())],
            body_b64: String::new(),
        }
    }

    fn report(job: &str, status: u16) -> Report {
        let id = serde_json::from_str::<serde_json::Value>(job).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        Report {
            id,
            error: None,
            answer: Some(Answer {
                status,
                headers: vec![
                    ("Set-Cookie".into(), "a=1".into()),
                    ("Set-Cookie".into(), "b=2".into()),
                ],
                body_b64: "e30=".into(),
            }),
        }
    }

    #[tokio::test]
    async fn no_phone_fails_at_once() {
        let broker = Broker::default();
        assert_eq!(
            broker.fetch(&request("https://www.youtube.com/")).await,
            Err(Failure::NoRelay)
        );
    }

    #[tokio::test]
    async fn a_job_goes_to_the_phone_and_its_answer_comes_back() {
        let broker = Arc::new(Broker::default());
        let (_phone, mut jobs) = broker.connect("pixel");
        let fetching = {
            let broker = Arc::clone(&broker);
            tokio::spawn(async move { broker.fetch(&request("https://www.youtube.com/")).await })
        };
        let job = jobs.recv().await.unwrap();
        let value: serde_json::Value = serde_json::from_str(&job).unwrap();
        assert_eq!(value["url"], "https://www.youtube.com/");
        assert_eq!(value["headers"], json!([["X-A", "1"]]));
        assert!(broker.complete(report(&job, 200)));
        let answer = fetching.await.unwrap().unwrap();
        assert_eq!(answer.status, 200);
        assert_eq!(answer.headers.len(), 2, "a repeated header stays repeated");
        assert!(!broker.complete(report(&job, 200)), "answered once");
    }

    #[tokio::test]
    async fn the_newest_phone_serves() {
        let broker = Arc::new(Broker::default());
        let (_old, mut old_jobs) = broker.connect("old");
        let (_new, mut new_jobs) = broker.connect("new");
        let b = Arc::clone(&broker);
        let fetching =
            tokio::spawn(async move { b.fetch(&request("https://www.youtube.com/")).await });
        let job = new_jobs.recv().await.unwrap();
        assert!(old_jobs.try_recv().is_err());
        broker.complete(report(&job, 200));
        fetching.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_silent_phone_times_out() {
        let broker = Arc::new(Broker::with_timeout(Duration::from_millis(50)));
        let (_phone, _jobs) = broker.connect("pixel");
        assert_eq!(
            broker.fetch(&request("https://www.youtube.com/")).await,
            Err(Failure::Timeout)
        );
        assert!(broker.state.lock().unwrap().waiting.is_empty());
    }

    #[tokio::test]
    async fn a_phone_that_leaves_fails_its_job_at_once() {
        let broker = Arc::new(Broker::default());
        let (phone, mut jobs) = broker.connect("pixel");
        let b = Arc::clone(&broker);
        let fetching =
            tokio::spawn(async move { b.fetch(&request("https://www.youtube.com/")).await });
        jobs.recv().await.unwrap();
        drop(phone);
        assert_eq!(fetching.await.unwrap(), Err(Failure::Lost));
        assert_eq!(
            broker.fetch(&request("https://www.youtube.com/")).await,
            Err(Failure::NoRelay)
        );
    }

    #[tokio::test]
    async fn the_phone_can_report_an_error() {
        let broker = Arc::new(Broker::default());
        let (_phone, mut jobs) = broker.connect("pixel");
        let b = Arc::clone(&broker);
        let fetching =
            tokio::spawn(async move { b.fetch(&request("https://www.youtube.com/")).await });
        let job = jobs.recv().await.unwrap();
        let mut r = report(&job, 0);
        r.answer = None;
        r.error = Some("timeout".into());
        broker.complete(r);
        assert_eq!(
            fetching.await.unwrap(),
            Err(Failure::Phone("timeout".into()))
        );
    }

    #[test]
    fn reports_parse_both_shapes() {
        let ok: Report =
            serde_json::from_str(r#"{"id":"1","status":200,"headers":[["a","b"]],"body_b64":""}"#)
                .unwrap();
        assert_eq!(ok.answer.unwrap().status, 200);
        let err: Report = serde_json::from_str(r#"{"id":"1","error":"nope"}"#).unwrap();
        assert!(err.answer.is_none() && err.error.as_deref() == Some("nope"));
    }

    #[test]
    fn proxied_requests_are_not_local() {
        let peer = Some("127.0.0.1:5000".parse().unwrap());
        let mut headers = HeaderMap::new();
        assert!(is_local(peer, &headers));
        headers.insert("tailscale-user-login", "a@b".parse().unwrap());
        assert!(!is_local(peer, &headers));
        assert!(!is_local(
            Some("100.64.0.1:1".parse().unwrap()),
            &HeaderMap::new()
        ));
        assert!(!is_local(None, &HeaderMap::new()));
    }
}
