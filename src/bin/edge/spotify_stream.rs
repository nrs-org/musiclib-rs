//! Edge Spotify audio streaming: plays a Spotify track on the local Soloist
//! daemon into a headless PulseAudio pipe sink, reads the PCM from its FIFO
//! ([`Capture`]), encodes Ogg/Opus with `ffmpeg`, and serves it as a chunked
//! HTTP audio stream to ExoPlayer on the phone.
//!
//! This lets the Android app play Spotify through ExoPlayer like YouTube and
//! Niconico instead of juggling Spotify App Remote, while keeping Spotify
//! traffic on the home box's residential IP.
//!
//! Routes (enabled when both `SOLOIST_WS` and `SPOTIFY_STREAM_FIFO` are set):
//!
//! - `GET /api/spotify/stream?track=<id>&pos_ms=<ms>`: plays the track on
//!   Soloist, waits for playback confirmation, and streams `audio/ogg` (Opus).
//!   Response headers carry `X-Spotify-Track-Id`, `X-Spotify-Duration-Ms`, and
//!   `X-Spotify-Start-Ms`. The HTTP body reaches clean EOF (Ogg EOS) when the
//!   track finishes; disconnecting mid-stream pauses Soloist, unless another
//!   request follows within [`DISCONNECT_GRACE`] (a seek reconnects).
//! - `POST /api/spotify/stream/pause`: stops any active stream and pauses
//!   Soloist immediately.

use std::{
    convert::Infallible,
    path::PathBuf,
    pin::Pin,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use anyhow::{Context as _, bail};
use bytes::Bytes;
use futures::Stream;
use http_body_util::{BodyExt as _, StreamBody};
use hyper::{Method, Response, StatusCode, body::Frame};
use musiclib_rs::player::{
    respond::{self, HyperResponse},
    spotify_radio::{self, Soloist},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::unix::pipe,
    process::{Child, Command},
    sync::{mpsc, oneshot, watch},
};
use tracing::{debug, info, warn};

pub const STREAM: &str = "/api/spotify/stream";
pub const PAUSE: &str = "/api/spotify/stream/pause";

/// 48 kHz, 16-bit signed LE, stereo = 192,000 bytes/sec.
const BYTES_PER_SEC: usize = 48_000 * 2 * 2;
/// Most PCM read from the FIFO at once (20 ms).
const PCM_CHUNK_BYTES: usize = BYTES_PER_SEC / 50;
/// How far the capture may run ahead of real time. Soloist keeps 1-2 s of
/// decoded audio queued in PulseAudio; taking part of it at once after a seek
/// fills the player's start buffer without waiting for it in real time.
const BURST_BYTES: usize = BYTES_PER_SEC * 7 / 10;
/// The same after a load, when Soloist has less queued. Still more than the
/// 400 ms the app starts on.
const LOAD_BURST_BYTES: usize = BYTES_PER_SEC / 2;
/// How far a stream may run ahead of real time once it plays. This is what the
/// player has in reserve when the network drops out. Soloist can run about 10 s
/// ahead of real time after a seek; past that it falls behind, and PulseAudio
/// fills the holes with silence.
const LEAD: Duration = Duration::from_secs(8);
/// How much faster than real time a stream is read until it is that far ahead.
const FILL_SPEED: u64 = 2;
/// Size of the sink's FIFO (85 ms). It is always full while Soloist plays, so it
/// holds back the first sound after a seek by as much.
const PIPE_BYTES: usize = 16 * 1024;
/// The pipe sink writes nothing while Soloist's stream is stopped or flushed.
/// That gap on the FIFO separates the audio before a seek or a track change
/// from the audio after it. Reads of the same audio are at most 29 ms apart on
/// the TV box. A quick seek can hide its gap: see [`Capture::cut`].
const SEGMENT_GAP: Duration = Duration::from_millis(40);
/// Audio before such a gap is a leftover of the previous track only if it is
/// shorter than this. Soloist first writes 660 ms of a new one at once, and what
/// follows can come late enough to look like a gap.
const LEFTOVER_BYTES: usize = BYTES_PER_SEC / 2;
/// The FIFO of a paused Soloist is empty after this long without a read.
const EMPTY_AFTER: Duration = Duration::from_millis(15);
/// How long to wait for a pause, and then for the FIFO to be empty.
const PAUSE_TIMEOUT: Duration = Duration::from_millis(400);
/// How long Soloist is read in real time after a load, and after it had nothing
/// queued. It needs that time to get ahead itself.
const FILL_DELAY: Duration = Duration::from_secs(3);
/// Go live without a gap if none shows up this long after Soloist confirmed.
const GAP_TIMEOUT: Duration = Duration::from_millis(600);
/// How long a dropped stream keeps Soloist playing. A seek drops the stream and
/// opens the next one, and seeking is faster while Soloist still plays.
const DISCONNECT_GRACE: Duration = Duration::from_millis(1500);
/// Soloist reports a track's end while up to 2 s of it are still queued in
/// PulseAudio. The queue has run dry after a silence this long on the FIFO.
const END_GAP: Duration = Duration::from_millis(120);
/// Longest wait for that queue.
const END_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
/// How long autoplay is watched for after a track. Soloist ignores a pause
/// while it still loads the next track.
const AUTOPLAY_WATCH: Duration = Duration::from_secs(6);
/// How long startup waits for Soloist to confirm the requested track is playing.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How long startup waits for a seek to settle before capturing PCM.
const SEEK_TIMEOUT: Duration = Duration::from_secs(3);
/// How long fast-resume waits before falling back to a full track reload.
const FAST_RESUME_TIMEOUT: Duration = Duration::from_millis(1200);
/// Poll interval while watching a playing track for completion.
const WATCH_POLL: Duration = Duration::from_millis(1500);
/// When to start the spare encoder: once the stream before it is running.
const SPARE_DELAY: Duration = Duration::from_secs(1);
/// Bounded channel of encoded Ogg/Opus chunks (~2 s of 20 ms pages).
const AUDIO_CHANNEL_CHUNKS: usize = 96;
/// Bounded channel of PCM chunks between the capture and ffmpeg.
const PCM_CHANNEL_CHUNKS: usize = 16;

pub fn handles(path: &str) -> bool {
    matches!(path, STREAM | PAUSE)
}

#[derive(Clone, Debug)]
pub struct Config {
    pub fifo: PathBuf,
    pub ffmpeg: String,
    pub bitrate: String,
    pub soloist_ws: Option<String>,
}

impl Config {
    pub fn from_env() -> Option<Self> {
        if !spotify_radio::configured() {
            return None;
        }
        let fifo = std::env::var("SPOTIFY_STREAM_FIFO").ok()?;
        if fifo.trim().is_empty() {
            return None;
        }
        Some(Self {
            fifo: fifo.into(),
            ffmpeg: env_or("SPOTIFY_STREAM_FFMPEG", "ffmpeg"),
            bitrate: env_or("SPOTIFY_STREAM_BITRATE", "160k"),
            soloist_ws: None,
        })
    }

    async fn connect_soloist(&self) -> anyhow::Result<Soloist> {
        match &self.soloist_ws {
            Some(addr) => Soloist::connect_addr(addr.clone()).await,
            None => Soloist::connect().await,
        }
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    Opus(&'static str),
    Flac,
}

impl Encoding {
    fn parse(raw: Option<&str>, default: &str) -> Self {
        let pick = |s: &str| match s.trim().to_ascii_lowercase().as_str() {
            "96k" | "96" => Some(Self::Opus("96k")),
            "128k" | "128" => Some(Self::Opus("128k")),
            "160k" | "160" => Some(Self::Opus("160k")),
            "256k" | "256" => Some(Self::Opus("256k")),
            "flac" | "lossless" => Some(Self::Flac),
            _ => None,
        };
        raw.and_then(pick)
            .or_else(|| pick(default))
            .unwrap_or(Self::Opus("160k"))
    }

    fn content_type(self) -> &'static str {
        match self {
            Self::Opus(_) => "audio/ogg",
            Self::Flac => "audio/flac",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Opus(b) => b,
            Self::Flac => "flac",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CancelReason {
    /// A newer stream request replaced this one (do NOT pause Soloist).
    Replaced,
    /// Client disconnected or explicitly paused (DO pause Soloist).
    Stopped,
}

struct ActiveStream {
    id: u64,
    cancel: watch::Sender<Option<CancelReason>>,
}

#[derive(Clone, Debug, Default)]
struct LastLoaded {
    track_id: Option<String>,
    duration_ms: u64,
    /// True while Soloist was last confirmed as the active Spotify Connect device.
    active: bool,
    /// True once volume=100 & repeat=off have been configured on Soloist.
    configured: bool,
    /// When Soloist loaded the track.
    loaded_at: Option<Instant>,
    /// Where the last stream started, and when.
    started: Option<(u64, Instant)>,
}

impl LastLoaded {
    /// Whether a position is around what the last stream has played.
    fn is_near(&self, position_ms: u64) -> bool {
        self.started.is_none_or(|(start_ms, at)| {
            let margin = 15_000;
            let end_ms = start_ms + at.elapsed().as_millis() as u64 + LEAD.as_millis() as u64;
            (start_ms.saturating_sub(margin)..=end_ms + margin).contains(&position_ms)
        })
    }
}

pub struct Streamer {
    config: Option<Config>,
    capture: Arc<Capture>,
    /// An idle encoder for the next stream. Starting one costs the edge box
    /// 100 ms of CPU, which Soloist needs for the seek at that moment.
    spare: Mutex<Option<(Encoding, Child)>>,
    next_id: AtomicU64,
    active: Mutex<Option<ActiveStream>>,
    last: Mutex<LastLoaded>,
    /// Serializes Soloist startup commands across rapid skips/seeks.
    start_lock: tokio::sync::Mutex<()>,
}

impl Streamer {
    pub fn from_env() -> Self {
        Self::with_config(Config::from_env())
    }

    /// Needs a Tokio runtime when `config` is set: it starts the FIFO reader.
    pub fn with_config(config: Option<Config>) -> Self {
        let capture = Arc::new(Capture::default());
        if let Some(cfg) = &config {
            tokio::spawn(Arc::clone(&capture).run(cfg.fifo.clone()));
        }
        Self {
            config,
            capture,
            spare: Mutex::new(None),
            next_id: AtomicU64::new(1),
            active: Mutex::new(None),
            last: Mutex::new(LastLoaded::default()),
            start_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn available(&self) -> bool {
        self.config.is_some()
    }

    /// The spare encoder if it is alive and of the right kind, else a new one.
    /// Prepares the next spare once this stream has had time to start.
    fn take_encoder(self: &Arc<Self>, cfg: &Config, encoding: Encoding) -> anyhow::Result<Child> {
        let spare = self.spare.lock().unwrap().take();
        let spare = spare
            .filter(|(e, _)| *e == encoding)
            .and_then(|(_, mut child)| matches!(child.try_wait(), Ok(None)).then_some(child));
        let ffmpeg = match spare {
            Some(child) => child,
            None => spawn_ffmpeg(cfg, encoding)?,
        };
        if !clock_held_up() {
            return Ok(ffmpeg);
        }
        let (streamer, cfg) = (Arc::clone(self), cfg.clone());
        tokio::spawn(async move {
            tokio::time::sleep(SPARE_DELAY).await;
            let mut spare = streamer.spare.lock().unwrap();
            if spare.is_none() {
                match spawn_ffmpeg(&cfg, encoding) {
                    Ok(child) => *spare = Some((encoding, child)),
                    Err(e) => warn!("no spare encoder: {e:#}"),
                }
            }
        });
        Ok(ffmpeg)
    }

    fn cancel_active(&self, reason: CancelReason) {
        if let Some(prev) = self.active.lock().unwrap().take() {
            let _ = prev.cancel.send(Some(reason));
        }
    }

    fn cancel_if_current(&self, stream_id: u64, reason: CancelReason) {
        let mut guard = self.active.lock().unwrap();
        if guard.as_ref().is_some_and(|a| a.id == stream_id) {
            if let Some(active) = guard.take() {
                let _ = active.cancel.send(Some(reason));
            }
        }
    }

    fn install_active(&self, stream_id: u64, cancel: watch::Sender<Option<CancelReason>>) {
        let mut guard = self.active.lock().unwrap();
        if let Some(prev) = guard.replace(ActiveStream {
            id: stream_id,
            cancel,
        }) {
            let _ = prev.cancel.send(Some(CancelReason::Replaced));
        }
    }

    /// Whether no other stream was requested after this one.
    fn is_latest(&self, stream_id: u64) -> bool {
        self.next_id.load(Ordering::Acquire) == stream_id + 1
    }

    /// The track ended: Soloist moves on, so playing it again needs a load.
    fn forget_loaded(&self, stream_id: u64) {
        let mut last = self.last.lock().unwrap();
        if self.is_latest(stream_id) {
            last.active = false;
        }
    }

    fn is_current(&self, stream_id: u64) -> bool {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|a| a.id == stream_id)
    }

    pub async fn route(
        self: &Arc<Self>,
        method: &Method,
        path: &str,
        query: &str,
    ) -> HyperResponse {
        let Some(cfg) = self.config.clone() else {
            return respond::error(
                StatusCode::SERVICE_UNAVAILABLE,
                "spotify_stream_unconfigured",
                "Spotify edge streaming is not configured (set SOLOIST_WS and SPOTIFY_STREAM_FIFO)",
            );
        };
        match (method, path) {
            (&Method::GET, STREAM) => self.handle_stream(cfg, query).await,
            (&Method::POST, PAUSE) => self.handle_pause(cfg).await,
            _ => respond::method_not_allowed(),
        }
    }

    async fn handle_pause(self: &Arc<Self>, cfg: Config) -> HyperResponse {
        self.cancel_active(CancelReason::Stopped);
        let _guard = self.start_lock.lock().await;
        if let Ok(mut ws) = cfg.connect_soloist().await {
            let _ = ws.send(json!({ "command": "pause" })).await;
        }
        respond::json(StatusCode::OK, json!({ "paused": true }))
    }

    async fn handle_stream(self: &Arc<Self>, cfg: Config, query: &str) -> HyperResponse {
        let params = respond::parse_query(query);
        let Some(track_id) = params.get("track").and_then(|t| parse_track_id(t)) else {
            return respond::error(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                "missing or invalid Spotify track id",
            );
        };
        let pos_ms: u64 = params
            .get("pos_ms")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let encoding = Encoding::parse(params.get("quality").map(String::as_str), &cfg.bitrate);

        let stream_id = self.next_id.fetch_add(1, Ordering::AcqRel);
        let (cancel_tx, cancel_rx) = watch::channel(None);
        // Immediately stop any prior stream so its ffmpeg exits before we start.
        self.install_active(stream_id, cancel_tx);

        let mut starting = Starting(Some((Arc::clone(self), cfg.clone(), stream_id)));
        let started = self
            .start_stream(cfg, stream_id, track_id, pos_ms, encoding, cancel_rx)
            .await;
        starting.0 = None;
        match started {
            Ok(resp) => resp,
            Err(e) => {
                self.cancel_if_current(stream_id, CancelReason::Stopped);
                warn!(stream_id, "spotify stream failed: {e:#}");
                respond::error(
                    StatusCode::BAD_GATEWAY,
                    "spotify_stream_failed",
                    &format!("{e:#}"),
                )
            }
        }
    }

    async fn start_stream(
        self: &Arc<Self>,
        cfg: Config,
        stream_id: u64,
        requested_id: String,
        pos_ms: u64,
        encoding: Encoding,
        mut cancel_rx: watch::Receiver<Option<CancelReason>>,
    ) -> anyhow::Result<HyperResponse> {
        let _start_guard = self.start_lock.lock().await;
        if !self.is_current(stream_id) || cancel_rx.borrow().is_some() {
            bail!("superseded before start");
        }

        // Wait for any in-flight Spotify radio harvest to release Soloist.
        spotify_radio::wait_for_harvest().await;
        if !self.is_current(stream_id) || cancel_rx.borrow().is_some() {
            bail!("superseded while waiting for radio harvest");
        }

        let mut ws = cfg.connect_soloist().await?;
        let last = self.last.lock().unwrap().clone();
        let prev_id = last.track_id.clone();

        // Always claim Spotify Connect playback before play/seek (idempotent when
        // already active; prevents play from forwarding to another Spotify device
        // and leaving our sink silent).
        ws.send(json!({ "command": "activate" })).await?;

        // Only configure volume and repeat once (avoids 3 extra commands on every track/seek).
        if !last.configured {
            ws.send(json!({ "command": "set_volume", "volume": 100 }))
                .await?;
            ws.send(json!({ "command": "set_repeat_context", "enabled": false }))
                .await?;
            ws.send(json!({ "command": "set_repeat_track", "enabled": false }))
                .await?;
            self.last.lock().unwrap().configured = true;
        }

        let uri = format!("spotify:track:{requested_id}");
        let same_track = last.active && prev_id.as_deref() == Some(requested_id.as_str());

        let ffmpeg = self.take_encoder(&cfg, encoding)?;
        let (eos_tx, audio_rx) =
            spawn_pipeline(ffmpeg, self.capture.tap(stream_id), cancel_rx.clone())?;

        // Fast path: seeking or resuming the track that Soloist already has loaded.
        // Avoids `play(uri)` (which reloads from Spotify CDN from 0:00). It always
        // seeks: Soloist runs ahead of what the listener has heard.
        let fast = if same_track {
            let target = clamp_position(pos_ms, last.duration_ms);
            // Soloist still has the audio around there, so the seek may be too
            // quick to leave a gap. Making one costs 80 ms.
            if last.is_near(target) {
                pause(&mut ws).await;
                self.capture.cut(stream_id).await;
            }
            let seeked = seek_and_play(
                &mut ws,
                &requested_id,
                target,
                FAST_RESUME_TIMEOUT,
                &mut cancel_rx,
            )
            .await;
            match seeked {
                Ok(st) => st.map(|st| (st, target)),
                // Soloist refuses while it changes tracks. Loading works then.
                Err(e) => {
                    warn!(stream_id, "loading the track again: {e:#}");
                    None
                }
            }
        } else {
            None
        };

        // The next seek is already waiting: do not load the track for this one.
        if cancel_rx.borrow().is_some() {
            bail!("cancelled while seeking");
        }

        let used_fast = fast.is_some();
        let loaded_at = last
            .loaded_at
            .filter(|_| used_fast)
            .unwrap_or_else(Instant::now);
        let (actual_id, duration_ms, start_ms) = if let Some((st, target)) = fast {
            let duration_ms = if st.duration_ms > 0 {
                st.duration_ms
            } else {
                last.duration_ms
            };
            (requested_id, duration_ms, target)
        } else {
            // Full track load (new track, or fast-resume fell back because another device took over).
            pause(&mut ws).await;
            self.capture.cut(stream_id).await;
            self.capture
                .with_tap(stream_id, |tap| tap.burst = LOAD_BURST_BYTES);
            ws.send(json!({ "command": "play", "uri": uri })).await?;

            let confirmed = wait_for_playing_timeout(
                &mut ws,
                &requested_id,
                prev_id.as_deref(),
                START_TIMEOUT,
                &mut cancel_rx,
            )
            .await?;

            let actual_id = confirmed.track_id.clone().unwrap_or(requested_id);
            let duration_ms = confirmed.duration_ms;
            let mut start_ms = 0;
            if pos_ms > 1500 {
                start_ms = clamp_position(pos_ms, duration_ms);
                pause(&mut ws).await;
                self.capture.cut(stream_id).await;
                let seeked =
                    seek_and_play(&mut ws, &actual_id, start_ms, SEEK_TIMEOUT, &mut cancel_rx);
                if seeked.await?.is_none() {
                    bail!("Soloist did not seek to {start_ms} ms in {SEEK_TIMEOUT:?}");
                }
            }
            (actual_id, duration_ms, start_ms)
        };
        self.capture
            .commit(stream_id, duration_ms.saturating_sub(start_ms), loaded_at);

        {
            let mut l = self.last.lock().unwrap();
            l.track_id = Some(actual_id.clone());
            l.duration_ms = duration_ms;
            l.active = true;
            l.loaded_at = Some(loaded_at);
            l.started = Some((start_ms, Instant::now()));
        }

        info!(
            stream_id,
            track = actual_id,
            start_ms,
            duration_ms,
            quality = encoding.label(),
            fast = used_fast,
            "spotify edge stream started"
        );

        tokio::spawn(watch_playback(
            ws,
            Arc::clone(self),
            stream_id,
            actual_id.clone(),
            start_ms,
            duration_ms,
            cancel_rx,
            eos_tx,
        ));

        let body_stream = GuardedAudioStream {
            rx: audio_rx,
            streamer: Arc::clone(self),
            stream_id,
            finished: false,
        };
        let body = StreamBody::new(body_stream).boxed_unsync();

        let resp = Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", encoding.content_type())
            .header("Cache-Control", "no-store")
            .header("X-Accel-Buffering", "no")
            .header("X-Spotify-Track-Id", actual_id)
            .header("X-Spotify-Duration-Ms", duration_ms.to_string())
            .header("X-Spotify-Start-Ms", start_ms.to_string())
            .body(body)
            .expect("response builder");
        Ok(resp)
    }
}

/// Pauses Soloist if the client disconnects while its stream still starts: the
/// request is dropped then, and nothing else would stop what it started.
struct Starting(Option<(Arc<Streamer>, Config, u64)>);

impl Drop for Starting {
    fn drop(&mut self) {
        let Some((streamer, cfg, stream_id)) = self.0.take() else {
            return;
        };
        tokio::spawn(async move {
            tokio::time::sleep(DISCONNECT_GRACE).await;
            if streamer.is_current(stream_id) {
                streamer.handle_pause(cfg).await;
            }
        });
    }
}

/// Yields encoded Ogg/Opus frames; dropping early (client disconnect)
/// pauses Soloist after [`DISCONNECT_GRACE`].
struct GuardedAudioStream {
    rx: mpsc::Receiver<Bytes>,
    streamer: Arc<Streamer>,
    stream_id: u64,
    finished: bool,
}

impl Stream for GuardedAudioStream {
    type Item = Result<Frame<Bytes>, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(chunk)) => Poll::Ready(Some(Ok(Frame::data(chunk)))),
            Poll::Ready(None) => {
                self.finished = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for GuardedAudioStream {
    fn drop(&mut self) {
        if !self.finished {
            debug!(
                stream_id = self.stream_id,
                "spotify stream client disconnected"
            );
            let (streamer, stream_id) = (Arc::clone(&self.streamer), self.stream_id);
            tokio::spawn(async move {
                tokio::time::sleep(DISCONNECT_GRACE).await;
                streamer.cancel_if_current(stream_id, CancelReason::Stopped);
            });
        } else {
            // Natural EOS: clear active slot if it is still ours without sending pause.
            let mut guard = self.streamer.active.lock().unwrap();
            if guard.as_ref().is_some_and(|a| a.id == self.stream_id) {
                guard.take();
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
struct PlaybackState {
    playing: bool,
    is_active: bool,
    track_id: Option<String>,
    duration_ms: u64,
    position_ms: u64,
}

fn parse_state(v: &Value) -> Option<PlaybackState> {
    if v.get("type").and_then(Value::as_str) != Some("playback_state") {
        return None;
    }
    let playing = v.get("status").and_then(Value::as_str) == Some("playing");
    let is_active = v.get("is_active").and_then(Value::as_bool).unwrap_or(false);
    let item = v.get("item");
    let track_id = item
        .filter(|i| i.get("entity_type").and_then(Value::as_str) == Some("track"))
        .and_then(|i| i.get("uri"))
        .and_then(Value::as_str)
        .and_then(|u| u.strip_prefix("spotify:track:"))
        .map(str::to_owned);
    let duration_ms = item
        .and_then(|i| i.pointer("/decorations/playback/duration_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let position_ms = v
        .pointer("/position/position_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(PlaybackState {
        playing,
        is_active,
        track_id,
        duration_ms,
        position_ms,
    })
}

async fn wait_for_playing_timeout(
    ws: &mut Soloist,
    requested_id: &str,
    prev_id: Option<&str>,
    limit: Duration,
    cancel_rx: &mut watch::Receiver<Option<CancelReason>>,
) -> anyhow::Result<PlaybackState> {
    let deadline = Instant::now() + limit;
    let mut poll_at = Instant::now() + Duration::from_millis(80);
    let mut activated_retry = false;
    // Accept a regional-equivalent track id if Soloist plays a different track than prev_id.
    let mut alt_seen: Option<(Instant, PlaybackState)> = None;
    // Until Soloist answers `play`, it reports what it played before, which can
    // be an autoplayed track.
    let mut answered = false;
    loop {
        if cancel_rx.borrow().is_some() {
            bail!("cancelled while waiting for track start");
        }
        let now = Instant::now();
        if now >= deadline {
            if let Some((_, st)) = alt_seen {
                return Ok(st);
            }
            bail!("Soloist did not start spotify:track:{requested_id} in {limit:?}");
        }
        if let Some((since, ref st)) = alt_seen {
            if since.elapsed() >= Duration::from_millis(250) {
                return Ok(st.clone());
            }
        }
        if now >= poll_at {
            ws.send(json!({ "command": "get_state" })).await?;
            poll_at = now + Duration::from_millis(80);
        }
        let wait = poll_at
            .min(deadline)
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(15));
        tokio::select! {
            _ = cancel_rx.changed() => {
                if cancel_rx.borrow().is_some() {
                    bail!("cancelled while waiting for track start");
                }
            }
            ev = ws.event_timeout(wait) => {
                let Some(ev) = ev? else { continue };
                answered |= ev.get("type").and_then(Value::as_str) == Some("command_result")
                    && ev.get("command").and_then(Value::as_str) == Some("play");
                let Some(st) = parse_state(&ev).filter(|_| answered) else { continue };
                if !st.is_active {
                    if !activated_retry {
                        activated_retry = true;
                        let _ = ws.send(json!({ "command": "activate" })).await;
                    }
                    continue;
                }
                if !st.playing {
                    continue;
                }
                let Some(ref id) = st.track_id else { continue };
                if id == requested_id {
                    return Ok(st);
                }
                // Regional equivalent: Soloist is playing a new track id that isn't the old one.
                if prev_id != Some(id.as_str()) {
                    alt_seen = Some((Instant::now(), st));
                }
            }
        }
    }
}

/// Pauses and waits until Soloist has done so. Failing is no error: the start of
/// the next audio is only harder to tell then.
async fn pause(ws: &mut Soloist) {
    if ws.send(json!({ "command": "pause" })).await.is_err() {
        return;
    }
    let deadline = Instant::now() + PAUSE_TIMEOUT;
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        let Ok(Some(ev)) = ws.event_timeout(wait).await else {
            return;
        };
        if ev.get("type").and_then(Value::as_str) == Some("command_result")
            && ev.get("command").and_then(Value::as_str) == Some("pause")
        {
            return;
        }
    }
}

/// Seeks in the loaded track and plays, and waits until Soloist has done the
/// seek. It answers commands in order, so the state asked for first tells which
/// track the seek applied to. `None` if that is not `track_id` on this device,
/// or on a timeout.
async fn seek_and_play(
    ws: &mut Soloist,
    track_id: &str,
    position_ms: u64,
    limit: Duration,
    cancel_rx: &mut watch::Receiver<Option<CancelReason>>,
) -> anyhow::Result<Option<PlaybackState>> {
    ws.send(json!({ "command": "get_state" })).await?;
    ws.send(json!({ "command": "seek", "position_ms": position_ms }))
        .await?;
    ws.send(json!({ "command": "play" })).await?;
    let deadline = Instant::now() + limit;
    let mut state = None;
    while Instant::now() < deadline && cancel_rx.borrow().is_none() {
        let wait = deadline.saturating_duration_since(Instant::now());
        tokio::select! {
            _ = cancel_rx.changed() => {}
            ev = ws.event_timeout(wait) => {
                let Some(ev) = ev? else { break };
                if ev.get("type").and_then(Value::as_str) == Some("command_result")
                    && ev.get("command").and_then(Value::as_str) == Some("seek")
                {
                    return Ok(state.filter(|st: &PlaybackState| {
                        st.is_active && st.track_id.as_deref() == Some(track_id)
                    }));
                }
                state = parse_state(&ev).or(state);
            }
        }
    }
    Ok(None)
}

/// Keeps a requested position clear of the track's end.
fn clamp_position(pos_ms: u64, duration_ms: u64) -> u64 {
    if duration_ms > 2000 {
        pos_ms.min(duration_ms - 1500)
    } else {
        pos_ms
    }
}

/// Watches Soloist while a track streams: resumes after radio harvests,
/// detects track end (flushing Ogg EOS cleanly), and pauses Soloist on cancel.
#[allow(clippy::too_many_arguments)]
async fn watch_playback(
    mut ws: Soloist,
    streamer: Arc<Streamer>,
    stream_id: u64,
    track_id: String,
    start_ms: u64,
    mut duration_ms: u64,
    mut cancel_rx: watch::Receiver<Option<CancelReason>>,
    eos_tx: oneshot::Sender<()>,
) {
    let track_uri = format!("spotify:track:{track_id}");
    let mut last_pos_ms = start_ms;
    let mut seen_playing = true;
    let mut at_end_since: Option<Instant> = None;
    let mut was_harvesting = false;
    let mut harvested = false;
    let mut poll_at = Instant::now() + WATCH_POLL;

    loop {
        let cancel_reason = *cancel_rx.borrow();
        if let Some(reason) = cancel_reason {
            if reason == CancelReason::Stopped {
                let _ = ws.send(json!({ "command": "pause" })).await;
            }
            return;
        }

        let harvesting = spotify_radio::is_harvesting();
        if harvesting {
            was_harvesting = true;
        } else if was_harvesting {
            was_harvesting = false;
            harvested = true;
            streamer.capture.unlimit(stream_id);
            info!(
                stream_id,
                track = track_id,
                pos_ms = last_pos_ms,
                "resuming spotify stream after radio harvest"
            );
            let _ = ws
                .send(json!({ "command": "play", "uri": track_uri }))
                .await;
            if last_pos_ms > 1500 {
                tokio::time::sleep(Duration::from_millis(350)).await;
                let _ = ws
                    .send(json!({ "command": "seek", "position_ms": last_pos_ms }))
                    .await;
            }
            at_end_since = None;
            poll_at = Instant::now() + WATCH_POLL;
            continue;
        }

        let now = Instant::now();
        // The stream runs ahead, so near the end this can come before Soloist
        // has reported any progress.
        let all_sent = streamer.capture.all_sent(stream_id);
        if now >= poll_at || all_sent {
            if ws.send(json!({ "command": "get_state" })).await.is_err() {
                warn!(stream_id, "soloist ws disconnected during stream");
                return;
            }
            poll_at = now + WATCH_POLL;
        }

        let wait = poll_at
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(500))
            .max(Duration::from_millis(50));

        tokio::select! {
            _ = cancel_rx.changed() => {
                let cancel_reason = *cancel_rx.borrow();
                if let Some(reason) = cancel_reason {
                    if reason == CancelReason::Stopped {
                        let _ = ws.send(json!({ "command": "pause" })).await;
                    }
                    return;
                }
            }
            ev = ws.event_timeout(wait) => {
                let ev = match ev {
                    Ok(Some(ev)) => ev,
                    Ok(None) => continue,
                    Err(e) => {
                        warn!(stream_id, "soloist ws error during stream: {e:#}");
                        return;
                    }
                };
                if spotify_radio::is_harvesting() {
                    was_harvesting = true;
                    continue;
                }
                let Some(st) = parse_state(&ev) else { continue };
                streamer.last.lock().unwrap().active = st.is_active;
                let ours = st.track_id.as_deref() == Some(track_id.as_str());
                if ours && st.duration_ms > 0 {
                    duration_ms = st.duration_ms;
                }
                let played = seen_playing
                    && (last_pos_ms.saturating_sub(start_ms) >= 3000
                        || (duration_ms > 0 && duration_ms < 5000)
                        || (duration_ms > 0 && last_pos_ms >= duration_ms.saturating_sub(4000)));
                let at_end = ours
                    && duration_ms > 0
                    && st.position_ms >= duration_ms.saturating_sub(1500);
                if at_end {
                    at_end_since.get_or_insert_with(Instant::now);
                } else {
                    at_end_since = None;
                }
                let stuck_at_end =
                    at_end_since.is_some_and(|t| t.elapsed() >= Duration::from_millis(1500));

                let autoplay_advanced = !ours && st.track_id.is_some() && played;
                let stopped_at_end = ours
                    && !st.playing
                    && played
                    && (st.position_ms < 1500
                        || (duration_ms > 0 && st.position_ms >= duration_ms.saturating_sub(2500)));

                if autoplay_advanced || stopped_at_end || stuck_at_end || all_sent {
                    debug!(
                        stream_id,
                        track = track_id,
                        autoplay_advanced,
                        stopped_at_end,
                        stuck_at_end,
                        all_sent,
                        "spotify track finished; flushing stream EOS"
                    );
                    // Pausing also stops what is still queued, so that comes last.
                    // After a radio harvest the stream holds more than the track.
                    let whole = if harvested || duration_ms == 0 {
                        u64::MAX
                    } else {
                        duration_ms.saturating_sub(start_ms)
                    };
                    let cancelled = tokio::select! {
                        _ = streamer.capture.drain(stream_id, whole) => false,
                        _ = cancel_rx.changed() => true,
                    };
                    let replaced = *cancel_rx.borrow() == Some(CancelReason::Replaced);
                    if !stopped_at_end && !replaced {
                        let _ = ws.send(json!({ "command": "pause" })).await;
                    }
                    if cancelled {
                        return;
                    }
                    streamer.forget_loaded(stream_id);
                    let _ = eos_tx.send(());
                    hold_autoplay(ws, &streamer, stream_id).await;
                    return;
                }

                if ours {
                    if st.playing {
                        seen_playing = true;
                    }
                    last_pos_ms = st.position_ms;
                    let mut l = streamer.last.lock().unwrap();
                    if l.track_id.as_deref() == Some(track_id.as_str()) {
                        if duration_ms > 0 {
                            l.duration_ms = duration_ms;
                        }
                    }
                }
            }
        }
    }
}

/// Pauses what Soloist plays by itself after a track, until another stream
/// takes over.
async fn hold_autoplay(mut ws: Soloist, streamer: &Streamer, stream_id: u64) {
    let deadline = Instant::now() + AUTOPLAY_WATCH;
    while Instant::now() < deadline {
        if ws.send(json!({ "command": "get_state" })).await.is_err() {
            return;
        }
        let event = ws.event_timeout(Duration::from_millis(250)).await;
        if !streamer.is_latest(stream_id) || spotify_radio::is_harvesting() {
            return;
        }
        let playing = event
            .ok()
            .flatten()
            .and_then(|ev| parse_state(&ev))
            .is_some_and(|st| st.playing);
        if playing && ws.send(json!({ "command": "pause" })).await.is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The one reader of the pipe sink's FIFO. It reads all the time, because the
/// reader is the sink's clock: unread, Soloist would stand still. The PCM goes
/// to the current [`Tap`], or nowhere.
#[derive(Default)]
struct Capture {
    tap: Mutex<Option<Tap>>,
}

/// Where a stream's PCM goes, from the first sample after its seek or load.
struct Tap {
    stream_id: u64,
    tx: mpsc::Sender<Vec<u8>>,
    /// PCM since the last gap, held until Soloist confirms what it is.
    held: Vec<u8>,
    /// The next audio follows a [`Capture::cut`]: read a burst of it.
    fresh: bool,
    /// How large a burst.
    burst: usize,
    /// Not to be read faster than real time before this.
    fill_at: Instant,
    /// A gap was seen since the tap was armed.
    gap_seen: bool,
    /// When Soloist confirmed the seek or load.
    committed: Option<Instant>,
    /// Past the start: everything is passed on.
    live: bool,
    /// The reader has made room for draining the FIFO.
    drained: bool,
    /// When the last PCM came in, wanted or not.
    heard_at: Instant,
    /// Bytes passed on so far, and when the last of them were.
    sent: u64,
    sent_at: Instant,
    /// Bytes from the start to the end of the track. What follows is autoplay.
    whole: u64,
    /// Since when `sent` counts towards the lead. Moves up when the client was
    /// too slow for so long that no lead is left.
    lead_from: Option<Instant>,
}

impl Tap {
    fn new(stream_id: u64, tx: mpsc::Sender<Vec<u8>>) -> Self {
        Self {
            stream_id,
            tx,
            held: Vec::new(),
            fresh: false,
            burst: BURST_BYTES,
            fill_at: Instant::now(),
            gap_seen: false,
            committed: None,
            live: false,
            drained: false,
            heard_at: Instant::now(),
            sent: 0,
            sent_at: Instant::now(),
            whole: u64::MAX,
            lead_from: None,
        }
    }

    /// Whether to read faster than real time: the stream is not [`LEAD`] ahead.
    fn filling(&mut self, now: Instant) -> bool {
        if !self.live || self.sent >= self.whole {
            return false;
        }
        let sent = Duration::from_micros(self.sent * 1_000_000 / BYTES_PER_SEC as u64);
        let from = self.lead_from.get_or_insert(now);
        // No lead left: start over, or the refill would outrun Soloist.
        *from = (*from).max(now.checked_sub(sent).unwrap_or(*from));
        now >= self.fill_at && sent.saturating_sub(now.duration_since(*from)) < LEAD
    }

    /// Counts `pcm` as passed on, without what is past the track's end.
    fn pass(&mut self, mut pcm: Vec<u8>, now: Instant) -> Option<Vec<u8>> {
        let left = self.whole.saturating_sub(self.sent);
        pcm.truncate(usize::try_from(left).unwrap_or(usize::MAX));
        if pcm.is_empty() {
            return None;
        }
        self.sent += pcm.len() as u64;
        self.sent_at = now;
        Some(pcm)
    }

    /// Takes the next PCM (`after_gap`: it follows a [`SEGMENT_GAP`]); returns
    /// what to send on.
    fn accept(&mut self, pcm: &[u8], after_gap: bool, now: Instant) -> Option<Vec<u8>> {
        self.heard_at = now;
        if self.live {
            return Some(pcm.to_vec());
        }
        if after_gap {
            self.gap_seen = true;
            if self.held.len() < LEFTOVER_BYTES {
                self.held.clear();
            }
        }
        if self.gap_seen {
            self.held.extend_from_slice(pcm);
        }
        let committed = self.committed?;
        if self.gap_seen {
            self.live = true;
            return Some(std::mem::take(&mut self.held));
        }
        if now.duration_since(committed) >= GAP_TIMEOUT {
            self.live = true;
            return Some(pcm.to_vec());
        }
        None
    }
}

impl Capture {
    /// Points the capture at a new stream, armed for its first seek or load.
    fn tap(&self, stream_id: u64) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel(PCM_CHANNEL_CHUNKS);
        *self.tap.lock().unwrap() = Some(Tap::new(stream_id, tx));
        rx
    }

    /// Waits until the stream got `whole_ms` of audio or the FIFO ran dry.
    async fn drain(&self, stream_id: u64, whole_ms: u64) {
        let whole = whole_ms.saturating_mul(BYTES_PER_SEC as u64 / 1000);
        let mut deadline = Instant::now() + END_DRAIN_TIMEOUT;
        loop {
            let mut done = true;
            self.with_tap(stream_id, |tap| {
                // A full channel is a slow client, not the end.
                let blocked = tap.tx.capacity() == 0;
                if blocked {
                    deadline = Instant::now() + END_DRAIN_TIMEOUT;
                }
                let dry = tap.sent > 0 && !blocked && tap.sent_at.elapsed() >= END_GAP;
                done = tap.sent >= whole || dry;
            });
            if done || Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Empties the FIFO of a paused Soloist. What comes after that belongs to
    /// the seek or load sent next. Without the pause, a quick seek leaves no gap:
    /// its audio follows the 85 ms of old audio in the FIFO.
    async fn cut(&self, stream_id: u64) {
        let start = Instant::now();
        self.with_tap(stream_id, |tap| tap.drained = false);
        let mut empty = false;
        while !empty && start.elapsed() < PAUSE_TIMEOUT {
            tokio::time::sleep(Duration::from_millis(3)).await;
            empty = true;
            self.with_tap(stream_id, |tap| {
                empty = tap.heard_at.max(start).elapsed() >= EMPTY_AFTER;
            });
        }
        self.with_tap(stream_id, |tap| {
            tap.held.clear();
            tap.gap_seen = empty;
            tap.fresh = empty;
        });
    }

    fn with_tap(&self, stream_id: u64, f: impl FnOnce(&mut Tap)) {
        let mut tap = self.tap.lock().unwrap();
        if let Some(tap) = tap.as_mut().filter(|t| t.stream_id == stream_id) {
            f(tap);
        }
    }

    /// Soloist confirmed: the audio since the last gap is the wanted one.
    /// `left_ms` of the track are left (0: unknown).
    fn commit(&self, stream_id: u64, left_ms: u64, loaded_at: Instant) {
        self.with_tap(stream_id, |tap| {
            tap.fill_at = loaded_at + FILL_DELAY;
            tap.committed = Some(Instant::now());
            if left_ms > 0 {
                tap.whole = left_ms * BYTES_PER_SEC as u64 / 1000;
            }
        });
    }

    /// Whether the stream got its track to the end.
    fn all_sent(&self, stream_id: u64) -> bool {
        let mut all = false;
        self.with_tap(stream_id, |tap| all = tap.sent >= tap.whole);
        all
    }

    /// The stream gets more than the rest of its track.
    fn unlimit(&self, stream_id: u64) {
        self.with_tap(stream_id, |tap| tap.whole = u64::MAX);
    }

    async fn run(self: Arc<Self>, fifo: PathBuf) {
        let mut warned = false;
        loop {
            match pipe::OpenOptions::new().open_receiver(&fifo) {
                Ok(rx) => {
                    warned = false;
                    if let Err(e) = self.read_fifo(rx).await {
                        warn!("reading {}: {e}", fifo.display());
                    }
                }
                Err(e) if !warned => {
                    warned = true;
                    warn!("cannot open {}: {e}", fifo.display());
                }
                Err(_) => {}
            }
            // No writer: PulseAudio is not running (yet).
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Reads until the FIFO has no writer any more.
    async fn read_fifo(&self, mut rx: pipe::Receiver) -> std::io::Result<()> {
        if let Err(e) = rustix::pipe::fcntl_setpipe_size(&rx, PIPE_BYTES) {
            warn!("cannot shrink the PCM FIFO: {e}");
        }
        let mut buf = vec![0u8; PCM_CHUNK_BYTES];
        // Bytes of an incomplete stereo frame at the start of `buf`.
        let mut carry = 0;
        // How many bytes may be read now, up to the burst. Grows in real time,
        // and faster until the stream is far enough ahead.
        let mut credit = BURST_BYTES;
        let mut credit_at = Instant::now();
        let mut last_data = Instant::now();
        loop {
            let now = Instant::now();
            let filling = {
                let mut tap = self.tap.lock().unwrap();
                tap.as_mut().is_some_and(|t| t.filling(now))
            };
            let speed = if filling { FILL_SPEED } else { 1 };
            let earned =
                now.duration_since(credit_at).as_micros() as u64 * BYTES_PER_SEC as u64 * speed;
            credit = (credit + (earned / 1_000_000) as usize).min(BURST_BYTES);
            credit_at = now;
            // A new stream throws away what the FIFO still holds: read that at
            // once. No more than that: Soloist would refill its buffer with old
            // audio, on the CPU time the seek needs.
            if let Some(tap) = self.tap.lock().unwrap().as_mut().filter(|t| !t.drained) {
                tap.drained = true;
                credit = credit.max(PIPE_BYTES);
            }
            if credit < PCM_CHUNK_BYTES {
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            }
            let n = rx.read(&mut buf[carry..]).await?;
            if n == 0 {
                return Ok(());
            }
            let now = Instant::now();
            let after_gap = now.duration_since(last_data) >= SEGMENT_GAP;
            let have = carry + n;
            let whole = have - have % 4;
            let out = {
                let mut tap = self.tap.lock().unwrap();
                tap.as_mut().and_then(|t| {
                    if !t.live && (after_gap || std::mem::take(&mut t.fresh)) {
                        credit = t.burst;
                    }
                    let pcm = t.accept(&buf[..whole], after_gap, now)?;
                    let pcm = t.pass(pcm, now)?;
                    Some((t.tx.clone(), pcm))
                })
            };
            credit = credit.saturating_sub(n);
            // PulseAudio plays silence when Soloist has nothing queued, and drops
            // as much of what Soloist writes next. So silence is never read
            // faster than real time: Soloist could not catch up.
            if buf[carry..carry + n].iter().all(|&b| b == 0) {
                credit = credit.min(PCM_CHUNK_BYTES);
                if let Some(tap) = self.tap.lock().unwrap().as_mut() {
                    tap.fill_at = tap.fill_at.max(now + FILL_DELAY);
                }
            }
            buf.copy_within(whole..have, 0);
            carry = have - whole;
            if let Some((tx, mut pcm)) = out {
                if spotify_radio::is_harvesting() {
                    pcm.fill(0);
                }
                // A slow client holds the reader back, and with it Soloist, so
                // nothing is lost. Closed: the stream ended.
                if tx.send(pcm).await.is_err() {
                    self.tap.lock().unwrap().take_if(|t| t.tx.is_closed());
                }
            }
            last_data = Instant::now();
        }
    }
}

/// Whether the CPU always runs at full clock. If not, a spare encoder makes
/// seeks slower: starting one is what raises the clock for Soloist's seek
/// (measured on the TV box: 330 ms without a spare, 460 ms with one; at full
/// clock 340 ms and 250 ms).
fn clock_held_up() -> bool {
    std::fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
        .is_ok_and(|governor| governor.trim() == "performance")
}

/// Starts an encoder: PCM on stdin -> Ogg/Opus or FLAC on stdout.
fn spawn_ffmpeg(cfg: &Config, encoding: Encoding) -> anyhow::Result<Child> {
    let mut ffmpeg_args: Vec<&str> = vec![
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "s16le",
        "-ar",
        "48000",
        "-ac",
        "2",
        // Raw PCM: nothing to probe for.
        "-probesize",
        "32",
        "-analyzeduration",
        "0",
        "-i",
        "pipe:0",
    ];
    match encoding {
        Encoding::Opus(bitrate) => ffmpeg_args.extend([
            "-c:a",
            "libopus",
            "-b:a",
            bitrate,
            "-vbr",
            "on",
            "-compression_level",
            "3",
            "-application",
            "audio",
            "-frame_duration",
            "20",
            "-page_duration",
            "20000",
            "-flush_packets",
            "1",
            "-f",
            "ogg",
            "pipe:1",
        ]),
        Encoding::Flac => ffmpeg_args.extend([
            "-c:a",
            "flac",
            "-compression_level",
            "3",
            "-flush_packets",
            "1",
            "-f",
            "flac",
            "pipe:1",
        ]),
    }

    Command::new(&cfg.ffmpeg)
        .args(&ffmpeg_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawning {}", cfg.ffmpeg))
}

/// Runs a stream through `ffmpeg`: tapped PCM -> body chunks.
fn spawn_pipeline(
    mut ffmpeg: Child,
    mut pcm_rx: mpsc::Receiver<Vec<u8>>,
    mut cancel_rx: watch::Receiver<Option<CancelReason>>,
) -> anyhow::Result<(oneshot::Sender<()>, mpsc::Receiver<Bytes>)> {
    let mut ffmpeg_in = ffmpeg.stdin.take().context("ffmpeg stdin")?;
    let mut ffmpeg_out = ffmpeg.stdout.take().context("ffmpeg stdout")?;

    let (eos_tx, mut eos_rx) = oneshot::channel::<()>();
    let (audio_tx, audio_rx) = mpsc::channel::<Bytes>(AUDIO_CHANNEL_CHUNKS);

    // Task 1: feed the tapped PCM to ffmpeg.
    let mut cancel_pcm = cancel_rx.clone();
    tokio::spawn(async move {
        let mut graceful_eos = false;
        loop {
            tokio::select! {
                biased;
                _ = cancel_pcm.changed() => {
                    if cancel_pcm.borrow().is_some() {
                        break;
                    }
                }
                pcm = pcm_rx.recv() => {
                    let Some(pcm) = pcm else { break };
                    if ffmpeg_in.write_all(&pcm).await.is_err() {
                        break;
                    }
                }
                _ = &mut eos_rx => {
                    graceful_eos = true;
                    break;
                }
            }
        }
        drop(pcm_rx);

        if graceful_eos {
            // Closing stdin lets ffmpeg flush its remaining Opus packets and Ogg EOS page.
            let _ = ffmpeg_in.shutdown().await;
            drop(ffmpeg_in);
            let _ = tokio::time::timeout(Duration::from_secs(3), ffmpeg.wait()).await;
        } else {
            drop(ffmpeg_in);
            let _ = ffmpeg.kill().await;
        }
    });

    // Task 2: forward encoded Ogg/Opus pages from ffmpeg stdout to the HTTP response channel.
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            tokio::select! {
                biased;
                _ = cancel_rx.changed() => {
                    if cancel_rx.borrow().is_some() {
                        break;
                    }
                }
                res = ffmpeg_out.read(&mut buf) => {
                    let n = match res {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    if audio_tx.send(Bytes::copy_from_slice(&buf[..n])).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    Ok((eos_tx, audio_rx))
}

/// Accepts a bare 22-char track ID, `spotify:track:<id>`, or a Spotify track URL.
pub fn parse_track_id(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if let Some(id) = trimmed.strip_prefix("spotify:track:") {
        return is_track_id(id).then(|| id.to_owned());
    }
    if is_track_id(trimmed) {
        return Some(trimmed.to_owned());
    }
    spotify_radio::seed_id(trimmed).filter(|id| is_track_id(id))
}

fn is_track_id(s: &str) -> bool {
    s.len() == 22 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_track_id_accepts_id_uri_and_url() {
        let id = "3zTtxetvDIMMREHrj4MhKm";
        assert_eq!(parse_track_id(id).as_deref(), Some(id));
        assert_eq!(
            parse_track_id(&format!("spotify:track:{id}")).as_deref(),
            Some(id)
        );
        assert_eq!(
            parse_track_id(&format!("https://open.spotify.com/track/{id}?si=abc")).as_deref(),
            Some(id)
        );
        assert_eq!(parse_track_id(""), None);
        assert_eq!(parse_track_id("not-a-track"), None);
        assert_eq!(parse_track_id("spotify:album:3zTtxetvDIMMREHrj4MhKm"), None);
    }

    #[test]
    fn parse_encoding_maps_valid_qualities_and_falls_back() {
        assert_eq!(Encoding::parse(Some("96k"), "160k"), Encoding::Opus("96k"));
        assert_eq!(
            Encoding::parse(Some("128k"), "160k"),
            Encoding::Opus("128k")
        );
        assert_eq!(
            Encoding::parse(Some("256k"), "160k"),
            Encoding::Opus("256k")
        );
        assert_eq!(Encoding::parse(Some("flac"), "160k"), Encoding::Flac);
        assert_eq!(Encoding::Flac.content_type(), "audio/flac");
        assert_eq!(
            Encoding::parse(Some("bogus"), "128k"),
            Encoding::Opus("128k")
        );
        assert_eq!(Encoding::parse(None, "160k"), Encoding::Opus("160k"));
    }

    fn armed_tap() -> Tap {
        Tap::new(1, mpsc::channel(1).0)
    }

    #[test]
    fn tap_fills_up_to_the_lead_and_refills_after_a_stall() {
        let pcm = |ms: u64| vec![0; ms as usize * BYTES_PER_SEC / 1000];
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut tap = armed_tap();
        tap.fill_at = t0;
        assert!(!tap.filling(t0), "not live yet");
        tap.live = true;
        assert!(tap.filling(t0));
        tap.pass(pcm(8000), t0);
        assert!(!tap.filling(t0), "8 s ahead");
        assert!(tap.filling(at(100)), "7.9 s ahead");
        // The client took nothing for a minute. The new lead starts from there.
        assert!(tap.filling(at(60_000)));
        tap.pass(pcm(7900), at(60_000));
        assert!(tap.filling(at(60_000)));
        tap.pass(pcm(100), at(60_000));
        assert!(!tap.filling(at(60_000)), "8 s ahead again");
    }

    #[test]
    fn tap_stops_at_the_end_of_the_track() {
        let now = Instant::now();
        let mut tap = armed_tap();
        tap.fill_at = now;
        tap.live = true;
        tap.whole = 6;
        assert_eq!(tap.pass(b"1234".to_vec(), now), Some(b"1234".to_vec()));
        assert!(tap.filling(now));
        assert_eq!(tap.pass(b"56++".to_vec(), now), Some(b"56".to_vec()));
        assert_eq!(tap.pass(b"++++".to_vec(), now), None);
        assert!(!tap.filling(now));
    }

    #[tokio::test]
    async fn drain_ends_at_the_whole_track_or_when_the_fifo_runs_dry() {
        let capture = Capture::default();
        let _rx = capture.tap(1);
        let sent = |ms: u64| {
            capture.with_tap(1, |t| {
                t.sent = ms * BYTES_PER_SEC as u64 / 1000;
                t.sent_at = Instant::now();
            });
        };
        let wait = |ms| tokio::time::timeout(Duration::from_millis(60), capture.drain(1, ms));

        sent(900);
        assert!(wait(1000).await.is_err(), "100 ms are still queued");
        sent(1000);
        assert!(wait(1000).await.is_ok(), "all of it was sent");
        sent(900);
        tokio::time::sleep(END_GAP).await;
        assert!(wait(1000).await.is_ok(), "nothing more comes");
        capture.with_tap(1, |t| while t.tx.try_send(Vec::new()).is_ok() {});
        assert!(wait(1000).await.is_err(), "the client is slow");
    }

    #[test]
    fn tap_starts_at_the_last_gap_before_soloist_confirmed() {
        let now = Instant::now();
        let mut tap = armed_tap();
        assert_eq!(tap.accept(b"old.", false, now), None);
        // A blip of the previous track, then the wanted audio.
        assert_eq!(tap.accept(b"blip", true, now), None);
        assert_eq!(tap.accept(b"new1", true, now), None);
        assert_eq!(tap.accept(b"new2", false, now), None);
        tap.committed = Some(now);
        assert_eq!(
            tap.accept(b"new3", false, now),
            Some(b"new1new2new3".to_vec())
        );
        assert_eq!(tap.accept(b"new4", true, now), Some(b"new4".to_vec()));
    }

    #[test]
    fn tap_keeps_the_first_chunk_when_the_next_one_is_late() {
        let now = Instant::now();
        let mut tap = armed_tap();
        let chunk = vec![1; LEFTOVER_BYTES];
        assert_eq!(tap.accept(&chunk, true, now), None);
        assert_eq!(tap.accept(b"next", true, now), None);
        tap.committed = Some(now);
        let sent = tap.accept(b"more", false, now).unwrap();
        assert_eq!(sent.len(), chunk.len() + 8);
    }

    #[test]
    fn tap_goes_live_without_a_gap_after_a_timeout() {
        let now = Instant::now();
        let mut tap = armed_tap();
        tap.committed = Some(now);
        assert_eq!(tap.accept(b"old.", false, now), None);
        assert_eq!(
            tap.accept(b"new1", false, now + GAP_TIMEOUT),
            Some(b"new1".to_vec())
        );
    }

    #[test]
    fn parse_state_reads_soloist_playback_json() {
        let v = json!({
            "type": "playback_state",
            "status": "playing",
            "is_active": true,
            "item": {
                "uri": "spotify:track:3zTtxetvDIMMREHrj4MhKm",
                "entity_type": "track",
                "decorations": { "playback": { "duration_ms": 255373 } }
            },
            "position": { "position_ms": 89056 }
        });
        let st = parse_state(&v).unwrap();
        assert!(st.playing);
        assert_eq!(st.track_id.as_deref(), Some("3zTtxetvDIMMREHrj4MhKm"));
        assert_eq!(st.duration_ms, 255373);
        assert_eq!(st.position_ms, 89056);
    }

    /// End-to-end test with a fake Soloist WS server and shell stub processes:
    /// verifies startup confirmation, response headers, the start after a gap,
    /// clean EOF on track end, and pause-on-disconnect.
    #[tokio::test]
    async fn streams_track_to_clean_eof_and_pauses_on_disconnect() {
        use futures::{SinkExt as _, StreamExt as _};
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::Message;

        let track_id = "3zTtxetvDIMMREHrj4MhKm";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = listener.local_addr().unwrap().to_string();
        let commands = Arc::new(Mutex::new(Vec::<String>::new()));
        let cmds_srv = Arc::clone(&commands);

        // Fake Soloist server: accepts WS connections, records commands, emits
        // playback_state on play/get_state, and ends the first track after 2 polls.
        let server_task = tokio::spawn(async move {
            let mut conn_num = 0u32;
            while let Ok((stream, _)) = listener.accept().await {
                conn_num += 1;
                let cmds = Arc::clone(&cmds_srv);
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    let mut playing = false;
                    let mut pos_ms = 0u64;
                    let mut polls = 0u32;
                    while let Some(Ok(Message::Text(txt))) = ws.next().await {
                        let v: Value = serde_json::from_str(&txt).unwrap();
                        let cmd = v
                            .get("command")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        cmds.lock().unwrap().push(cmd.clone());
                        match cmd.as_str() {
                            "play" => {
                                playing = true;
                                pos_ms = 0;
                                polls = 0;
                                // Still about an autoplayed track: not to be taken
                                // for the requested one.
                                let old = json!({
                                    "type": "playback_state",
                                    "status": "playing",
                                    "is_active": true,
                                    "item": {
                                        "uri": "spotify:track:0000000000000000000000",
                                        "entity_type": "track",
                                        "decorations": { "playback": { "duration_ms": 9000 } }
                                    },
                                    "position": { "position_ms": 0 }
                                });
                                let _ = ws.send(Message::text(old.to_string())).await;
                                tokio::time::sleep(Duration::from_millis(300)).await;
                                let done = json!({ "type": "command_result", "command": "play" });
                                let _ = ws.send(Message::text(done.to_string())).await;
                                let st = json!({
                                    "type": "playback_state",
                                    "status": "playing",
                                    "is_active": true,
                                    "item": {
                                        "uri": format!("spotify:track:{track_id}"),
                                        "entity_type": "track",
                                        "decorations": { "playback": { "duration_ms": 4000 } }
                                    },
                                    "position": { "position_ms": pos_ms }
                                });
                                let _ = ws.send(Message::text(st.to_string())).await;
                            }
                            "pause" => {
                                playing = false;
                                let done = json!({ "type": "command_result", "command": "pause" });
                                let _ = ws.send(Message::text(done.to_string())).await;
                            }
                            "seek" => {
                                let done = json!({ "type": "command_result", "command": "seek" });
                                let _ = ws.send(Message::text(done.to_string())).await;
                            }
                            "get_state" => {
                                polls += 1;
                                if conn_num == 1 && playing && polls >= 1 {
                                    // Simulate natural track completion on first stream.
                                    playing = false;
                                    pos_ms = 0;
                                }
                                let st = json!({
                                    "type": "playback_state",
                                    "status": if playing { "playing" } else { "paused" },
                                    "is_active": true,
                                    "item": {
                                        "uri": format!("spotify:track:{track_id}"),
                                        "entity_type": "track",
                                        "decorations": { "playback": { "duration_ms": 4000 } }
                                    },
                                    "position": { "position_ms": pos_ms }
                                });
                                let _ = ws.send(Message::text(st.to_string())).await;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        // A FIFO fed like the pipe sink does, with a gap now and then, and a
        // script standing in for `ffmpeg` (passes stdin -> stdout).
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pcm");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());
        let mut sink = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo)
            .unwrap();
        std::thread::spawn(move || {
            use std::io::Write as _;
            loop {
                for _ in 0..10 {
                    if sink.write_all(b"ABCDABCDABCDABCD").is_err() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::sleep(SEGMENT_GAP * 2);
            }
        });
        let ffmpeg = dir.path().join("ffmpeg");
        std::fs::write(&ffmpeg, "#!/bin/sh\nexec cat\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let streamer = Arc::new(Streamer::with_config(Some(Config {
            fifo,
            ffmpeg: ffmpeg.display().to_string(),
            bitrate: "160k".into(),
            soloist_ws: Some(ws_addr),
        })));

        // 1. Stream until natural track completion -> clean EOF, headers set.
        let resp = streamer
            .route(&Method::GET, STREAM, &format!("track={track_id}&pos_ms=0"))
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap(),
            "audio/ogg"
        );
        assert_eq!(
            resp.headers()
                .get("x-spotify-track-id")
                .unwrap()
                .to_str()
                .unwrap(),
            track_id
        );
        assert_eq!(
            resp.headers()
                .get("x-spotify-duration-ms")
                .unwrap()
                .to_str()
                .unwrap(),
            "4000"
        );
        let collected = tokio::time::timeout(Duration::from_secs(6), resp.into_body().collect())
            .await
            .expect("stream should reach clean EOF")
            .unwrap()
            .to_bytes();
        assert!(!collected.is_empty());
        assert!(
            collected.starts_with(b"ABCD"),
            "should start on a frame, got {:?}",
            &collected[..collected.len().min(16)]
        );

        // 2. Client disconnects early -> Soloist receives pause, but only after
        //    the grace period in which a seek would reconnect.
        commands.lock().unwrap().clear();
        let resp2 = streamer
            .route(&Method::GET, STREAM, &format!("track={track_id}&pos_ms=0"))
            .await;
        assert_eq!(resp2.status(), StatusCode::OK);
        commands.lock().unwrap().clear();
        drop(resp2);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!commands.lock().unwrap().iter().any(|c| c == "pause"));
        tokio::time::sleep(DISCONNECT_GRACE).await;
        assert!(
            commands.lock().unwrap().iter().any(|c| c == "pause"),
            "dropping client early should pause Soloist; cmds={:?}",
            *commands.lock().unwrap()
        );

        // 3. The client disconnects while its stream still starts.
        commands.lock().unwrap().clear();
        streamer.last.lock().unwrap().active = false; // needs a load: 300 ms
        let query = format!("track={track_id}&pos_ms=0");
        let start = streamer.route(&Method::GET, STREAM, &query);
        let start = tokio::time::timeout(Duration::from_millis(100), start).await;
        assert!(start.is_err(), "still starting");
        commands.lock().unwrap().clear();
        tokio::time::sleep(DISCONNECT_GRACE + Duration::from_secs(1)).await;
        assert!(commands.lock().unwrap().iter().any(|c| c == "pause"));

        server_task.abort();
    }
}
