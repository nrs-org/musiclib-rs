//! The player, shared by both server binaries: `bin/server` (the full
//! library server on the PC) and `bin/edge` (the always-on copy that serves
//! a snapshot of it, docs/plan-edge-server.md). Everything here works on a
//! `Core`: the library DB, the playback session and the user's settings.
//! Edits go through `ops`, so the edge can record them for the PC to apply.

// Handlers return a ready `HyperResponse` as their error type; see
// `respond::HyperResponse`.
#![allow(clippy::result_large_err)]

pub mod cover;
pub mod discography;
pub mod entries;
pub mod inherited;
pub mod lastfm;
mod lastfm_metadata;
pub mod library;
pub mod maybe_same;
pub mod ops;
pub mod outbox;
pub mod playback;
pub mod playlists;
pub mod plays;
pub mod pool;
pub mod preferences;
pub mod presence;
pub mod privacy;
pub mod radio;
pub mod recommend_profiles;
pub mod respond;
pub mod roles;
pub mod spotify_auth;
pub mod spotify_radio;
pub mod youtube;
pub mod youtube_radio;

use std::{
    collections::HashSet,
    sync::{Arc, RwLock},
};

pub use library::{Playability, embed_for};

use crate::musicdb::MusicDb;

/// What the shared handlers work on. The PC server keeps one for its
/// lifetime; the edge builds a new one (sharing everything but `db`) each
/// time it swaps in a new snapshot.
pub struct Core {
    pub db: MusicDb,
    /// The player's one playback session (queue, devices, position).
    pub playback: Arc<playback::PlaybackHub>,
    /// The player's recommendation profiles.
    pub recommend_profiles: Arc<recommend_profiles::Store>,
    /// The NRS pool's familiar tracks, for the shuffle's exclusions: built
    /// from NRS on the PC, frozen with the snapshot on the edge.
    pub familiar: Arc<RwLock<Option<Arc<pool::Familiar>>>>,
    /// Where edits go: straight into `db`, or also into the edge's outbox.
    pub writer: ops::Writer,
}

impl Core {
    pub fn new(
        db: MusicDb,
        playback: Arc<playback::PlaybackHub>,
        recommend_profiles: Arc<recommend_profiles::Store>,
        writer: ops::Writer,
    ) -> Self {
        Self {
            db,
            playback,
            recommend_profiles,
            familiar: Arc::default(),
            writer,
        }
    }

    /// Replaces the familiar pool the shuffle excludes from.
    pub fn set_familiar(&self, familiar: Option<pool::Familiar>) {
        *self.familiar.write().expect("familiar lock") = familiar.map(Arc::new);
    }

    /// The shuffle's `exclude=track,album,artist` (any subset): familiar
    /// entry ids reached any of those ways. No pool yet means nothing.
    pub fn familiar_excluded(&self, exclude: Option<&str>) -> HashSet<i64> {
        let familiar = self.familiar.read().expect("familiar lock").clone();
        match familiar {
            Some(f) => f.excluded(exclude.unwrap_or("")),
            None => HashSet::new(),
        }
    }
}
