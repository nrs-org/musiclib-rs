//! Edge Spotify audio streaming: plays a Spotify track on the local Soloist
//! daemon into a headless PulseAudio null sink, captures its monitor PCM with
//! `parec`, encodes real-time Ogg/Opus with `ffmpeg`, and serves it as a
//! chunked HTTP audio stream to ExoPlayer on the phone.
//!
//! This lets the Android app play Spotify through ExoPlayer like YouTube and
//! Niconico instead of juggling Spotify App Remote, while keeping Spotify
//! traffic on the home box's residential IP.
//!
//! Routes (enabled when both `SOLOIST_WS` and `SPOTIFY_STREAM_PULSE` are set):
//!
//! - `GET /api/spotify/stream?track=<id>&pos_ms=<ms>`: plays the track on
//!   Soloist, waits for playback confirmation, and streams `audio/ogg` (Opus).
//!   Response headers carry `X-Spotify-Track-Id`, `X-Spotify-Duration-Ms`, and
//!   `X-Spotify-Start-Ms`. The HTTP body reaches clean EOF (Ogg EOS) when the
//!   track finishes; disconnecting mid-stream pauses Soloist.
//! - `POST /api/spotify/stream/pause`: stops any active stream and pauses
//!   Soloist immediately.

use std::{
    convert::Infallible,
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
    process::Command,
    sync::{mpsc, oneshot, watch},
};
use tracing::{debug, info, warn};

pub const STREAM: &str = "/api/spotify/stream";
pub const PAUSE: &str = "/api/spotify/stream/pause";

/// 48 kHz, 16-bit signed LE, stereo = 192,000 bytes/sec.
const BYTES_PER_SEC: usize = 48_000 * 2 * 2;
/// 20 ms PCM frame chunk (matches Opus 20 ms frames).
const PCM_CHUNK_BYTES: usize = BYTES_PER_SEC / 50;
/// Trim at most this much leading digital silence before first audio arrives.
const MAX_LEAD_SILENCE_BYTES: usize = BYTES_PER_SEC * 3;
/// Wait this long after Soloist reports track end so PulseAudio + ffmpeg flush the tail.
const END_DRAIN_DELAY: Duration = Duration::from_millis(450);
/// How long startup waits for Soloist to confirm the requested track is playing.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How long startup waits for a seek to settle before capturing PCM.
const SEEK_TIMEOUT: Duration = Duration::from_secs(3);
/// How long fast-resume waits before falling back to a full track reload.
const FAST_RESUME_TIMEOUT: Duration = Duration::from_millis(1200);
/// Poll interval while watching a playing track for completion.
const WATCH_POLL: Duration = Duration::from_millis(1500);
/// Bounded channel of encoded Ogg/Opus chunks (~2-3 s cushion at 160 kbps).
const AUDIO_CHANNEL_CHUNKS: usize = 96;

pub fn handles(path: &str) -> bool {
    matches!(path, STREAM | PAUSE)
}

#[derive(Clone, Debug)]
pub struct Config {
    pub pulse: String,
    pub source: String,
    pub parec: String,
    pub ffmpeg: String,
    pub bitrate: String,
    pub soloist_ws: Option<String>,
}

impl Config {
    pub fn from_env() -> Option<Self> {
        if !spotify_radio::configured() {
            return None;
        }
        let pulse = std::env::var("SPOTIFY_STREAM_PULSE").ok()?;
        if pulse.trim().is_empty() {
            return None;
        }
        Some(Self {
            pulse,
            source: env_or("SPOTIFY_STREAM_SOURCE", "spotify.monitor"),
            parec: env_or("SPOTIFY_STREAM_PAREC", "parec"),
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
    /// Approximate track position last seen on Soloist (for skipping redundant seeks on resume).
    last_pos_ms: u64,
    /// True while Soloist was last confirmed as the active Spotify Connect device.
    active: bool,
    /// True once volume=100 & repeat=off have been configured on Soloist.
    configured: bool,
}

pub struct Streamer {
    config: Option<Config>,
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

    pub fn with_config(config: Option<Config>) -> Self {
        Self {
            config,
            next_id: AtomicU64::new(1),
            active: Mutex::new(None),
            last: Mutex::new(LastLoaded::default()),
            start_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn available(&self) -> bool {
        self.config.is_some()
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
                "Spotify edge streaming is not configured (set SOLOIST_WS and SPOTIFY_STREAM_PULSE)",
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
        // Immediately stop any prior stream so its parec/ffmpeg exit before we start.
        self.install_active(stream_id, cancel_tx);

        match self
            .start_stream(cfg, stream_id, track_id, pos_ms, encoding, cancel_rx)
            .await
        {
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
        // and streaming silence from our null sink).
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
        let mut eos_tx_opt: Option<oneshot::Sender<()>> = None;
        let mut audio_rx_opt: Option<mpsc::Receiver<Bytes>> = None;

        // Fast path: seeking or resuming the track that Soloist already has loaded.
        // Avoids `play(uri)` (which reloads from Spotify CDN from 0:00).
        let fast_confirmed = if same_track {
            let target = if last.duration_ms > 2000 {
                pos_ms.min(last.duration_ms - 1500)
            } else {
                pos_ms
            };
            let need_seek = target.abs_diff(last.last_pos_ms) > 1000;
            if need_seek {
                ws.send(json!({ "command": "seek", "position_ms": target }))
                    .await?;
            }
            // Start parec + ffmpeg in parallel with resume/seek so process startup overlaps.
            let (eos_tx, audio_rx) = spawn_pipeline(&cfg, encoding, !need_seek, cancel_rx.clone())?;
            eos_tx_opt = Some(eos_tx);
            audio_rx_opt = Some(audio_rx);
            ws.send(json!({ "command": "play" })).await?;

            if need_seek {
                wait_for_seek_timeout(
                    &mut ws,
                    &requested_id,
                    target,
                    FAST_RESUME_TIMEOUT,
                    &mut cancel_rx,
                )
                .await
            } else {
                wait_for_playing_timeout(
                    &mut ws,
                    &requested_id,
                    None,
                    FAST_RESUME_TIMEOUT,
                    &mut cancel_rx,
                )
                .await
                .ok()
            }
        } else {
            None
        };

        let used_fast = fast_confirmed.is_some();
        let (actual_id, duration_ms, start_ms) = if let Some(st) = fast_confirmed {
            let actual_id = st.track_id.unwrap_or_else(|| requested_id.clone());
            let duration_ms = if st.duration_ms > 0 {
                st.duration_ms
            } else {
                last.duration_ms
            };
            (actual_id, duration_ms, st.position_ms)
        } else {
            // Full track load (new track, or fast-resume fell back because another device took over).
            // Drop any fast-path pipeline if we're starting mid-track so we don't capture 0:00.
            if pos_ms > 1500 {
                eos_tx_opt = None;
                audio_rx_opt = None;
            } else if eos_tx_opt.is_none() {
                let (eos_tx, audio_rx) = spawn_pipeline(&cfg, encoding, true, cancel_rx.clone())?;
                eos_tx_opt = Some(eos_tx);
                audio_rx_opt = Some(audio_rx);
            }

            ws.send(json!({ "command": "play", "uri": uri })).await?;

            let confirmed = wait_for_playing_timeout(
                &mut ws,
                &requested_id,
                prev_id.as_deref(),
                START_TIMEOUT,
                &mut cancel_rx,
            )
            .await?;

            let actual_id = confirmed.track_id.clone().unwrap_or(requested_id.clone());
            let duration_ms = confirmed.duration_ms;
            let mut start_ms = confirmed.position_ms;

            if pos_ms > 1500 {
                let target = if duration_ms > 2000 {
                    pos_ms.min(duration_ms - 1500)
                } else {
                    pos_ms
                };
                ws.send(json!({ "command": "seek", "position_ms": target }))
                    .await?;
                // Spawn pipeline in parallel with waiting for seek to settle.
                let (eos_tx, audio_rx) = spawn_pipeline(&cfg, encoding, false, cancel_rx.clone())?;
                eos_tx_opt = Some(eos_tx);
                audio_rx_opt = Some(audio_rx);
                let after_seek = wait_for_seek_timeout(
                    &mut ws,
                    &actual_id,
                    target,
                    SEEK_TIMEOUT,
                    &mut cancel_rx,
                )
                .await;
                start_ms = after_seek.map_or(target, |s| s.position_ms);
            }
            (actual_id, duration_ms, start_ms)
        };

        {
            let mut l = self.last.lock().unwrap();
            l.track_id = Some(actual_id.clone());
            l.duration_ms = duration_ms;
            l.last_pos_ms = start_ms;
            l.active = true;
        }

        let eos_tx = eos_tx_opt.expect("pipeline started");
        let audio_rx = audio_rx_opt.expect("pipeline started");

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

/// Yields encoded Ogg/Opus frames; dropping early (client disconnect) pauses Soloist.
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
            self.streamer
                .cancel_if_current(self.stream_id, CancelReason::Stopped);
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
                let Some(st) = parse_state(&ev) else { continue };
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

async fn wait_for_seek_timeout(
    ws: &mut Soloist,
    track_id: &str,
    target_ms: u64,
    limit: Duration,
    cancel_rx: &mut watch::Receiver<Option<CancelReason>>,
) -> Option<PlaybackState> {
    let deadline = Instant::now() + limit;
    let mut poll_at = Instant::now() + Duration::from_millis(60);
    while Instant::now() < deadline {
        if cancel_rx.borrow().is_some() {
            return None;
        }
        let now = Instant::now();
        if now >= poll_at {
            let _ = ws.send(json!({ "command": "get_state" })).await;
            poll_at = now + Duration::from_millis(60);
        }
        let wait = poll_at
            .min(deadline)
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(15));
        tokio::select! {
            _ = cancel_rx.changed() => {
                if cancel_rx.borrow().is_some() {
                    return None;
                }
            }
            ev = ws.event_timeout(wait) => {
                let Ok(Some(ev)) = ev else { continue };
                let Some(st) = parse_state(&ev) else { continue };
                if st.is_active
                    && st.track_id.as_deref() == Some(track_id)
                    && st.playing
                    && st.position_ms.abs_diff(target_ms) <= 3500
                {
                    return Some(st);
                }
            }
        }
    }
    None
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
        if now >= poll_at {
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

                if autoplay_advanced || stopped_at_end || stuck_at_end {
                    debug!(
                        stream_id,
                        track = track_id,
                        autoplay_advanced,
                        stopped_at_end,
                        stuck_at_end,
                        "spotify track finished; flushing stream EOS"
                    );
                    if autoplay_advanced || stuck_at_end {
                        let _ = ws.send(json!({ "command": "pause" })).await;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(END_DRAIN_DELAY) => {}
                        _ = cancel_rx.changed() => return,
                    }
                    let _ = eos_tx.send(());
                    return;
                }

                if ours {
                    if st.playing {
                        seen_playing = true;
                    }
                    last_pos_ms = st.position_ms;
                    let mut l = streamer.last.lock().unwrap();
                    if l.track_id.as_deref() == Some(track_id.as_str()) {
                        l.last_pos_ms = st.position_ms;
                        if duration_ms > 0 {
                            l.duration_ms = duration_ms;
                        }
                    }
                }
            }
        }
    }
}

/// Spawns `parec` -> PCM bridge (leading silence trim + harvest mute) -> `ffmpeg` (Ogg/Opus or FLAC).
fn spawn_pipeline(
    cfg: &Config,
    encoding: Encoding,
    trim_leading_silence: bool,
    mut cancel_rx: watch::Receiver<Option<CancelReason>>,
) -> anyhow::Result<(oneshot::Sender<()>, mpsc::Receiver<Bytes>)> {
    let mut parec = Command::new(&cfg.parec)
        .args([
            "--server",
            &cfg.pulse,
            "--device",
            &cfg.source,
            "--raw",
            "--format=s16le",
            "--rate=48000",
            "--channels=2",
            "--latency-msec=80",
            "--process-time-msec=25",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawning {}", cfg.parec))?;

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
            "100000",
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

    let mut ffmpeg = Command::new(&cfg.ffmpeg)
        .args(&ffmpeg_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawning {}", cfg.ffmpeg))?;

    let mut parec_out = parec.stdout.take().context("parec stdout")?;
    let mut ffmpeg_in = ffmpeg.stdin.take().context("ffmpeg stdin")?;
    let mut ffmpeg_out = ffmpeg.stdout.take().context("ffmpeg stdout")?;

    let (eos_tx, mut eos_rx) = oneshot::channel::<()>();
    let (audio_tx, audio_rx) = mpsc::channel::<Bytes>(AUDIO_CHANNEL_CHUNKS);

    // Task 1: read PCM from parec, optionally trim leading zeros & mute during harvests, feed ffmpeg.
    let mut cancel_pcm = cancel_rx.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; PCM_CHUNK_BYTES];
        let mut heard_audio = !trim_leading_silence;
        let mut skipped = 0usize;
        let mut graceful_eos = false;

        loop {
            tokio::select! {
                biased;
                _ = cancel_pcm.changed() => {
                    if cancel_pcm.borrow().is_some() {
                        break;
                    }
                }
                _ = &mut eos_rx => {
                    graceful_eos = true;
                    break;
                }
                res = parec_out.read(&mut buf) => {
                    let n = match res {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    let slice = &mut buf[..n];
                    let send_slice = if !heard_audio {
                        if let Some(offset) = first_nonzero_frame(slice) {
                            heard_audio = true;
                            &mut slice[offset..]
                        } else {
                            skipped += slice.len();
                            if skipped >= MAX_LEAD_SILENCE_BYTES {
                                heard_audio = true;
                                slice
                            } else {
                                continue;
                            }
                        }
                    } else {
                        slice
                    };
                    if spotify_radio::is_harvesting() {
                        send_slice.fill(0);
                    }
                    if ffmpeg_in.write_all(send_slice).await.is_err() {
                        break;
                    }
                }
            }
        }

        let _ = parec.kill().await;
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

/// Byte offset of the first non-zero 4-byte stereo s16le frame in `pcm`.
fn first_nonzero_frame(pcm: &[u8]) -> Option<usize> {
    pcm.chunks_exact(4)
        .position(|frame| frame != [0, 0, 0, 0])
        .map(|idx| idx * 4)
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

    #[test]
    fn first_nonzero_frame_aligns_to_stereo_s16_frames() {
        assert_eq!(first_nonzero_frame(&[0; 16]), None);
        assert_eq!(first_nonzero_frame(&[0, 0, 0, 0, 0, 1, 0, 0]), Some(4));
        assert_eq!(first_nonzero_frame(&[1, 0, 0, 0, 0, 0, 0, 0]), Some(0));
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
    /// verifies startup confirmation, response headers, PCM silence trimming,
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

        // Tiny temporary scripts standing in for `parec` (emits leading zeros
        // followed by repeating non-zero PCM) and `ffmpeg` (passes stdin -> stdout).
        let dir = tempfile::tempdir().unwrap();
        let parec = dir.path().join("parec");
        let ffmpeg = dir.path().join("ffmpeg");
        std::fs::write(
            &parec,
            "#!/bin/sh\nprintf '\\0\\0\\0\\0\\0\\0\\0\\0'\nwhile true; do printf 'ABCDABCDABCDABCD'; sleep 0.02; done\n",
        )
        .unwrap();
        std::fs::write(&ffmpeg, "#!/bin/sh\nexec cat\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&parec, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let streamer = Arc::new(Streamer::with_config(Some(Config {
            pulse: "unix:/tmp/unused".into(),
            source: "spotify.monitor".into(),
            parec: parec.display().to_string(),
            ffmpeg: ffmpeg.display().to_string(),
            bitrate: "160k".into(),
            soloist_ws: Some(ws_addr),
        })));

        // 1. Stream until natural track completion -> clean EOF, headers set, zeros trimmed.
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
            "leading digital silence should be trimmed, got {:?}",
            &collected[..collected.len().min(16)]
        );

        // 2. Client disconnects early -> Soloist receives pause.
        commands.lock().unwrap().clear();
        let resp2 = streamer
            .route(&Method::GET, STREAM, &format!("track={track_id}&pos_ms=0"))
            .await;
        assert_eq!(resp2.status(), StatusCode::OK);
        drop(resp2);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            commands.lock().unwrap().iter().any(|c| c == "pause"),
            "dropping client early should pause Soloist; cmds={:?}",
            *commands.lock().unwrap()
        );

        server_task.abort();
    }
}
