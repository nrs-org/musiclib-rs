//! Gives memory back once the server has gone quiet.
//!
//! Imports and updates leave behind memory nothing will use again until the
//! next one: up to 20,000 response bodies in the in-memory HTTP cache, and
//! glibc's free lists. After `QUIET` with no job and no request through the
//! HTTP stack, one pass empties the memory caches and trims the heap. Pooled
//! SQLite connections close on their own pool idle timeout
//! (`musicdb::POOL_IDLE_TIMEOUT`).
//!
//! Player requests that only read the library don't count as activity:
//! they're small, and a player left open would otherwise keep the server from
//! ever releasing anything. Those that fetch from providers (radio,
//! discographies) go through the HTTP stack and do count.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use musiclib_rs::{http::activity::Activity, httpcache};
use tracing::info;

use crate::{allocator, state::AppState};

/// How long without jobs or HTTP-stack activity before memory is released.
const QUIET: Duration = Duration::from_secs(120);
/// How often to check.
const CHECK_EVERY: Duration = Duration::from_secs(15);

pub async fn run(state: Arc<AppState>) {
    let activity = Activity::global();
    let mut interval = tokio::time::interval(CHECK_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut epoch = activity.idle_epoch();
    let mut quiet_since = Instant::now();
    let mut released = false;
    loop {
        interval.tick().await;
        let now_epoch = activity.idle_epoch();
        if now_epoch != epoch || !activity.is_idle() || state.jobs.any_running() {
            epoch = now_epoch;
            quiet_since = Instant::now();
            released = false;
            continue;
        }
        if !released && quiet_since.elapsed() >= QUIET {
            released = true;
            release().await;
        }
    }
}

async fn release() {
    let before = allocator::resident_mib();
    httpcache::release_memory_caches();
    let _ = tokio::task::spawn_blocking(allocator::trim).await;
    if let (Some(before), Some(after)) = (before, allocator::resident_mib()) {
        info!("idle: released memory, resident {before} MiB -> {after} MiB");
    }
}
