//! Feeds a running `ingest` job's `JobProgress.detail` from the import
//! pipeline's live per-pair fetch events (`pipeline::state::ImportProgress`)
//! plus the process-wide HTTP activity snapshot (`pipeline::progress::
//! HttpActivityClient`) — together, close to what the `import` CLI shows via
//! its per-domain progress bars and `debug!` fetch logs, but polled instead
//! of drawn to a terminal. See `player.rs`/`store_protocol.rs`'s `ingest` for
//! how this is wired to a job.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use musiclib_rs::pipeline::{
    progress::{DomainActivity, HttpActivityClient},
    state::{ImportPhase, ImportProgress},
};
use serde_json::json;

use crate::jobs::JobHandle;

type Pair = (String, String);

/// Recent fetch-event lines kept for display — enough to show what's
/// currently happening without the payload growing over a long-running
/// import (matches `MAX_SHOWN` order-of-magnitude on the frontend side).
const RECENT_LINES: usize = 12;

/// Failures get their own, much larger buffer than `recent`: on a big
/// channel import, hundreds of successful fetches can push every failure out
/// of a 12-line rolling window long before anyone looks at it (this is
/// exactly what happened investigating a stuck `@ShirakamiFubuki` import —
/// the job's live view only ever showed the last dozen lines, mostly
/// successes, so the specific failures were unrecoverable once the job
/// finished). Capped rather than unbounded so a pathological run (a channel
/// that's mostly dead links) can't grow the polled JSON payload without
/// bound; `entries_failed` in the report stays an exact, uncapped count even
/// once this list is full.
const MAX_FAILURES: usize = 100;

pub struct JobProgressSink {
    handle: JobHandle,
    /// Process-wide like `youtube_quota`: the job reports each host's `done`
    /// past `http_done_start`.
    activity: Arc<HttpActivityClient>,
    http_done_start: HashMap<String, usize>,
    /// Shared with every other job (and the CLI's own counter is per-run) —
    /// a process-wide running total, same scope as `activity`. See
    /// `AppState::youtube_quota`. The job reports what it adds past
    /// `youtube_quota_start`; jobs that overlap count each other's units.
    youtube_quota: Arc<AtomicU64>,
    youtube_quota_start: u64,
    fetched: AtomicU64,
    failed: AtomicU64,
    recent: Mutex<VecDeque<String>>,
    failures: Mutex<Vec<String>>,
    /// The job's stage (`fetching` unless a job sets its own) and any extra
    /// detail fields it adds (the update's `update` progress).
    stage: Mutex<String>,
    extra: Mutex<serde_json::Map<String, serde_json::Value>>,
}

impl JobProgressSink {
    pub fn new(
        handle: JobHandle,
        activity: Arc<HttpActivityClient>,
        youtube_quota: Arc<AtomicU64>,
    ) -> Arc<Self> {
        let http_done_start = activity
            .snapshot()
            .into_iter()
            .map(|d| (d.host, d.done))
            .collect();
        let youtube_quota_start = youtube_quota.load(Ordering::Relaxed);
        Arc::new(Self {
            handle,
            activity,
            http_done_start,
            youtube_quota,
            youtube_quota_start,
            fetched: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            recent: Mutex::new(VecDeque::with_capacity(RECENT_LINES)),
            failures: Mutex::new(Vec::new()),
            stage: Mutex::new("fetching".to_string()),
            extra: Mutex::new(serde_json::Map::new()),
        })
    }

    pub fn current_stage(&self) -> String {
        self.stage.lock().unwrap().clone()
    }

    /// Set the stage, and the extra detail field `key`, and report.
    pub fn step(&self, stage: String, key: &str, value: serde_json::Value, message: String) {
        *self.stage.lock().unwrap() = stage;
        self.extra.lock().unwrap().insert(key.to_string(), value);
        self.report(message);
    }

    fn push_line(&self, line: String) {
        let mut recent = self.recent.lock().unwrap();
        if recent.len() == RECENT_LINES {
            recent.pop_front();
        }
        recent.push_back(line);
    }

    /// The activity snapshot with each host's `done` counted from the job's
    /// start, leaving out hosts the job hasn't touched.
    fn http_snapshot(&self) -> Vec<DomainActivity> {
        let mut http = self.activity.snapshot();
        for d in &mut http {
            d.done -= self.http_done_start.get(&d.host).copied().unwrap_or(0);
        }
        http.retain(|d| d.in_flight > 0 || d.done > 0);
        http
    }

    fn report(&self, message: String) {
        let recent: Vec<String> = self.recent.lock().unwrap().iter().cloned().collect();
        let failures = self.failures.lock().unwrap().clone();
        let mut detail = json!({
            "entries_fetched": self.fetched.load(Ordering::Relaxed),
            "entries_failed": self.failed.load(Ordering::Relaxed),
            "recent": recent,
            "failures": failures,
            "http": self.http_snapshot(),
            "youtube_quota_units":
                self.youtube_quota.load(Ordering::Relaxed) - self.youtube_quota_start,
        });
        if let serde_json::Value::Object(detail) = &mut detail {
            for (k, v) in self.extra.lock().unwrap().iter() {
                detail.insert(k.clone(), v.clone());
            }
        }
        let stage = self.stage.lock().unwrap().clone();
        self.handle.progress_detail(&stage, message, Some(detail));
    }
}

impl ImportProgress for JobProgressSink {
    fn fetching(&self, pair: &Pair) {
        // The next import of an update is walking again.
        self.extra.lock().unwrap().remove("phase");
        let line = format!("fetching {}:{}", pair.0, pair.1);
        self.push_line(line.clone());
        self.report(line);
    }

    fn fetched(&self, pair: &Pair) {
        let n = self.fetched.fetch_add(1, Ordering::Relaxed) + 1;
        self.push_line(format!("✓ {}:{}", pair.0, pair.1));
        self.report(format!(
            "{n} entr{} fetched",
            if n == 1 { "y" } else { "ies" }
        ));
    }

    fn fetch_failed(&self, pair: &Pair, error: &str) {
        self.failed.fetch_add(1, Ordering::Relaxed);
        let line = format!("{}:{}: {}", pair.0, pair.1, error);
        {
            let mut failures = self.failures.lock().unwrap();
            if failures.len() < MAX_FAILURES {
                failures.push(line.clone());
            }
        }
        self.push_line(format!("✕ {line}"));
        self.report(format!("✕ {line}"));
    }

    /// The step becomes the job's message, and `detail.phase`.
    fn phase(&self, phase: &ImportPhase) {
        self.extra
            .lock()
            .unwrap()
            .insert("phase".to_string(), json!(phase));
        self.report(phase_message(phase));
    }
}

fn phase_message(phase: &ImportPhase) -> String {
    let of = |done: usize, total: usize| format!("{done} of {total}");
    match *phase {
        ImportPhase::Saving => "saving to the library".to_string(),
        ImportPhase::Committing => "committing the import".to_string(),
        ImportPhase::Embedding => "soft-dedup: embedding titles".to_string(),
        ImportPhase::Candidates => "soft-dedup: finding candidate pairs".to_string(),
        ImportPhase::Preparing { done, total } => {
            format!("soft-dedup: preparing entries, {}", of(done, total))
        }
        ImportPhase::Scoring { total } => {
            format!("soft-dedup: scoring {total} candidate pair(s)")
        }
        ImportPhase::Refining { done, total } => {
            format!(
                "soft-dedup: refining verdicts (Jev), {} pairs",
                of(done, total)
            )
        }
        ImportPhase::Applying { done, total } => {
            format!("soft-dedup: writing verdicts, {}", of(done, total))
        }
    }
}
