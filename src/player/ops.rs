//! The user's basic edits as data: what a playlist, play, preference or
//! profiles change does, in one place (`apply`), whichever server it
//! happens on (docs/plan-edge-server.md).
//!
//! On the PC an edit is applied and that's it (`Mode::Direct`). On the edge
//! it's applied to the edge's copy of the library and kept in its outbox
//! (`Mode::EdgeLive`); the PC later applies the same op to the real library
//! (`Mode::FromEdge`), and the edge applies the ones the PC hasn't yet to
//! each new snapshot it swaps in (`Mode::EdgeRebuild`).
//!
//! Rows the edge creates carry ids from `EDGE_ID_BASE` up, assigned before
//! the op is applied or recorded, so later ops can name them. The PC gives
//! them ids of its own and records the mapping (`MusicDb::map_edge_id`);
//! `resolve_id` follows it everywhere an op names a row.

use std::sync::{Arc, RwLock, Weak};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    musicdb::{EDGE_ID_BASE, Error as DbError, NewPlaylistItem, PlayRow},
    player::{
        Core,
        entries::component_members,
        lastfm::{EdgeUpdate, LastFm},
        outbox::Outbox,
        preferences::MAX_WEIGHT,
    },
    providers::types::Privacy,
};

/// An entry, by id and by a pair it holds: if the id is gone by the time
/// the op is applied (a merge, a re-import split), the pair finds where it
/// went.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EntryRef {
    pub id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<(String, String)>,
}

/// A playlist item to add: its anchor pair and title, and the id the edge
/// gave it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NewItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<i64>,
    pub source: String,
    pub identifier: String,
    pub title: Option<String>,
}

/// One edit. Times are unix seconds, as the edit happened.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    PlayStart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        play_id: Option<i64>,
        entry: EntryRef,
        started_at: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_key: Option<String>,
    },
    /// Paired with a new play before any progress can be recorded. A
    /// separate variant makes older PCs reject the batch instead of silently
    /// ignoring a field and double-scrobbling.
    LastfmClaim {
        play_id: i64,
        account: String,
    },
    PlayProgress {
        play_id: i64,
        listened_seconds: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reporter: Option<String>,
    },
    PlaylistCreate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        playlist_id: Option<i64>,
        name: String,
        at: i64,
    },
    PlaylistRename {
        playlist_id: i64,
        name: String,
        at: i64,
    },
    PlaylistDelete {
        playlist_id: i64,
    },
    PlaylistAdd {
        playlist_id: i64,
        items: Vec<NewItem>,
        at: i64,
    },
    PlaylistRemove {
        playlist_id: i64,
        item_id: i64,
        at: i64,
    },
    PlaylistReorder {
        playlist_id: i64,
        item_ids: Vec<i64>,
        at: i64,
    },
    PreferEdition {
        entry: EntryRef,
        weight: u32,
    },
    PreferSource {
        source: String,
        identifier: String,
        weight: u32,
    },
    SourcePrivacy {
        source: String,
        identifier: String,
        privacy: Option<Privacy>,
    },
    /// The whole profiles document, its `revision` the one it was edited
    /// from.
    RecommendProfiles {
        doc: Value,
    },
    /// A score from the NRS drawer (`POST /api/nrs/score`'s body), for the
    /// PC to send to NRS. Nothing in the library changes.
    NrsScore {
        request: Value,
    },
}

/// How an op is being applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The PC, for its own user.
    Direct,
    /// The edge, for its user: new rows take the ids the op carries.
    EdgeLive,
    /// The edge, again, onto a newer snapshot.
    EdgeRebuild,
    /// The PC, for an op from the edge: new rows get ids of the PC's own,
    /// and the edge's ids are mapped to them.
    FromEdge,
}

impl Mode {
    /// Whether a new row takes the id the op carries.
    fn explicit_ids(self) -> bool {
        matches!(self, Self::EdgeLive | Self::EdgeRebuild)
    }

    /// Whether the op is being applied to a library that may have moved on
    /// since it was made, so it should make the best of what it finds
    /// rather than insist on what the user saw.
    fn lenient(self) -> bool {
        matches!(self, Self::EdgeRebuild | Self::FromEdge)
    }
}

/// What applying an op did.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// A play, new or (for a session key seen before) existing.
    Play {
        row: PlayRow,
        created: bool,
    },
    /// A new playlist.
    Created(i64),
    /// New playlist items.
    Items(Vec<i64>),
    Done,
    /// The row the op names doesn't exist. Nothing changed.
    NotFound,
    /// The profiles as saved.
    Profiles(Value),
    /// The profiles were changed since the edit's revision: the current
    /// ones. Nothing changed.
    Conflict(Value),
    /// Kept for the PC (an NRS score on the edge). Nothing changed here.
    Queued,
}

impl Outcome {
    /// Whether the op changed anything, i.e. is worth recording.
    fn changed(&self) -> bool {
        match self {
            Self::Play { created, .. } => *created,
            Self::NotFound | Self::Conflict(_) => false,
            Self::Created(_) | Self::Items(_) | Self::Done | Self::Profiles(_) | Self::Queued => {
                true
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum OpError {
    /// The op can't be applied: bad input, or (from the edge) something it
    /// names is gone. Applying it again won't help.
    #[error("{0}")]
    Invalid(String),
    /// Something failed that may not next time.
    #[error("{0}")]
    Internal(String),
}

impl From<DbError> for OpError {
    fn from(e: DbError) -> Self {
        match e {
            DbError::InvalidInput(m) | DbError::Blocked(m) => Self::Invalid(m),
            DbError::Database(_) => Self::Internal(e.to_string()),
        }
    }
}

impl From<anyhow::Error> for OpError {
    fn from(e: anyhow::Error) -> Self {
        Self::Internal(format!("{e:#}"))
    }
}

/// Where a `Core`'s edits go.
#[derive(Clone)]
pub enum Writer {
    /// Into the library and nowhere else (the PC).
    Direct,
    /// Into the edge's copy, and its outbox for the PC.
    Edge(Arc<EdgeWriter>),
}

/// The edge's outbox, and the library copy edits go to now: an edit that
/// waited out a snapshot swap goes to the new copy, not the one its
/// request started on.
pub struct EdgeWriter {
    pub outbox: Arc<Outbox>,
    pub lastfm: LastFm,
    current: RwLock<Weak<Core>>,
}

impl EdgeWriter {
    pub(super) fn current_db(&self) -> Option<crate::musicdb::MusicDb> {
        self.current
            .read()
            .expect("edge writer lock")
            .upgrade()
            .map(|core| core.db.clone())
    }

    pub fn new(outbox: Arc<Outbox>, lastfm: LastFm) -> Self {
        Self {
            outbox,
            lastfm,
            current: RwLock::new(Weak::new()),
        }
    }

    /// Points edits at `core`. Call with the outbox's write lock held.
    pub fn set_current(&self, core: &Arc<Core>) {
        *self.current.write().expect("edge writer lock") = Arc::downgrade(core);
    }
}

impl Core {
    /// Applies the user's `op` here, and records it when this is the edge.
    pub async fn submit(&self, mut op: Op) -> Result<Outcome, OpError> {
        match &self.writer {
            Writer::Direct => apply(self, &op, Mode::Direct).await,
            Writer::Edge(writer) => {
                let outbox = &writer.outbox;
                // Held across assign-apply-record so a snapshot swap never
                // lands between the apply and the record.
                let _held = outbox.write_lock().await;
                let current = writer.current.read().expect("edge writer lock").upgrade();
                let target = current.as_deref().unwrap_or(self);
                outbox
                    .assign_ids(&mut op)
                    .map_err(|e| OpError::Internal(format!("{e:#}")))?;
                let outcome = apply(target, &op, Mode::EdgeLive).await?;
                if outcome.changed() {
                    let update = match (&op, &outcome) {
                        (Op::PlayStart { .. }, Outcome::Play { row, .. }) => {
                            // Keep ordinary listening and PC fallback available
                            // even when catalogue metadata is unreadable.
                            writer
                                .lastfm
                                .edge_start(&target.db, row)
                                .await
                                .unwrap_or_else(|e| {
                                    tracing::warn!("Last.fm metadata lookup failed: {e:#}");
                                    None
                                })
                        }
                        (Op::PlayProgress { play_id, .. }, Outcome::Done) => {
                            let id = resolve_id(target, "play", *play_id, Mode::EdgeLive).await?;
                            target
                                .db
                                .edge_play_progress(id)
                                .await?
                                .map(|(play_id, seconds)| EdgeUpdate::Progress { play_id, seconds })
                        }
                        _ => None,
                    };
                    outbox.append_with_lastfm(&op, update)?;
                }
                Ok(outcome)
            }
        }
    }
}

impl Op {
    /// Gives every row this op creates the next id from `next`, where it
    /// has none yet.
    pub fn assign_ids(&mut self, mut next: impl FnMut() -> i64) {
        match self {
            Self::PlayStart { play_id, .. } => {
                play_id.get_or_insert_with(&mut next);
            }
            Self::PlaylistCreate { playlist_id, .. } => {
                playlist_id.get_or_insert_with(&mut next);
            }
            Self::PlaylistAdd { items, .. } => {
                for item in items {
                    item.item_id.get_or_insert_with(&mut next);
                }
            }
            _ => {}
        }
    }

    /// For the edge's outbox: an op a later one makes pointless, so only the
    /// later needs keeping. A play's progress only ever grows.
    pub fn supersedes(&self, earlier: &Op) -> bool {
        match (self, earlier) {
            (
                Self::PlayProgress {
                    play_id: a,
                    reporter: ra,
                    listened_seconds: sa,
                },
                Self::PlayProgress {
                    play_id: b,
                    reporter: rb,
                    listened_seconds: sb,
                },
            ) => a == b && ra == rb && sa >= sb,
            _ => false,
        }
    }
}

/// The row an op's `id` names here: the PC's own row for an id the edge
/// created, once the PC has applied the op that created it.
async fn resolve_id(core: &Core, kind: &str, id: i64, mode: Mode) -> Result<i64, OpError> {
    if id < EDGE_ID_BASE {
        return Ok(id);
    }
    match core.db.edge_mapped_id(kind, id).await? {
        Some(local) => Ok(local),
        None if mode == Mode::FromEdge => Err(OpError::Invalid(format!(
            "{kind} {id} was never created here"
        ))),
        None => Ok(id),
    }
}

/// The row `id` names now, for reading it: an edge-created row the PC has
/// since given an id of its own (the page still has the edge's id) reads as
/// that row.
pub async fn current_id(core: &Core, kind: &str, id: i64) -> i64 {
    resolve_id(core, kind, id, Mode::EdgeLive)
        .await
        .unwrap_or(id)
}

/// The entry `entry` names here: the id if it still exists, else wherever
/// its pair is now (when the library may have moved on).
async fn resolve_entry(core: &Core, entry: &EntryRef, mode: Mode) -> Result<i64, OpError> {
    if !mode.lenient() {
        return Ok(entry.id);
    }
    if !core.db.entry_rows_by_ids(&[entry.id]).await?.is_empty() {
        return Ok(entry.id);
    }
    if let Some((source, identifier)) = &entry.pair
        && let Some(id) = core.db.entry_for_pair(source, identifier).await?
    {
        return Ok(id);
    }
    Err(OpError::Invalid(format!("entry {} is gone", entry.id)))
}

/// Records which row an edge-created id became, when applying from the edge.
async fn created(
    core: &Core,
    kind: &str,
    edge_id: Option<i64>,
    local_id: i64,
    mode: Mode,
) -> Result<(), OpError> {
    if mode == Mode::FromEdge
        && let Some(edge_id) = edge_id.filter(|id| *id >= EDGE_ID_BASE)
    {
        core.db.map_edge_id(kind, edge_id, local_id).await?;
    }
    Ok(())
}

fn done(found: bool) -> Outcome {
    if found {
        Outcome::Done
    } else {
        Outcome::NotFound
    }
}

/// Applies `op` to `core`'s library (and profiles).
pub async fn apply(core: &Core, op: &Op, mode: Mode) -> Result<Outcome, OpError> {
    let db = &core.db;
    let id_for = |id: Option<i64>| id.filter(|_| mode.explicit_ids());
    match op {
        Op::PlayStart {
            play_id,
            entry,
            started_at,
            session_key,
        } => {
            let entry_id = resolve_entry(core, entry, mode).await?;
            if db.entry_rows_by_ids(&[entry_id]).await?.is_empty() {
                return Ok(Outcome::NotFound);
            }
            let row = match session_key {
                Some(key) => {
                    db.start_play_session_as(id_for(*play_id), entry_id, *started_at, key)
                        .await?
                }
                None => {
                    let id = db
                        .start_play_as(id_for(*play_id), entry_id, *started_at)
                        .await?;
                    PlayRow {
                        id,
                        entry_id,
                        started_at: *started_at,
                        listened_seconds: 0.0,
                    }
                }
            };
            // A session key seen before answers with its existing play.
            let created_now = match (mode.explicit_ids(), play_id) {
                (true, Some(id)) => row.id == *id,
                _ => true,
            };
            created(core, "play", *play_id, row.id, mode).await?;
            Ok(Outcome::Play {
                row,
                created: created_now,
            })
        }
        Op::LastfmClaim { play_id, account } => {
            if mode == Mode::FromEdge {
                if *play_id < EDGE_ID_BASE || account.is_empty() {
                    return Err(OpError::Invalid("invalid edge Last.fm claim".into()));
                }
                let id = resolve_id(core, "play", *play_id, mode).await?;
                db.mark_edge_scrobble(account, id).await?;
            }
            Ok(Outcome::Done)
        }
        Op::PlayProgress {
            play_id,
            listened_seconds,
            reporter,
        } => {
            let play_id = resolve_id(core, "play", *play_id, mode).await?;
            let found = match reporter {
                Some(r) => {
                    db.report_play_listened(play_id, r, *listened_seconds)
                        .await?
                }
                None => db.set_play_listened(play_id, *listened_seconds).await?,
            };
            Ok(done(found))
        }
        Op::PlaylistCreate {
            playlist_id,
            name,
            at,
        } => {
            let id = db
                .create_playlist_as(id_for(*playlist_id), name, *at)
                .await?;
            created(core, "playlist", *playlist_id, id, mode).await?;
            Ok(Outcome::Created(id))
        }
        Op::PlaylistRename {
            playlist_id,
            name,
            at,
        } => {
            let id = resolve_id(core, "playlist", *playlist_id, mode).await?;
            Ok(done(db.rename_playlist(id, name, *at).await?))
        }
        Op::PlaylistDelete { playlist_id } => {
            let id = resolve_id(core, "playlist", *playlist_id, mode).await?;
            Ok(done(db.delete_playlist(id).await?))
        }
        Op::PlaylistAdd {
            playlist_id,
            items,
            at,
        } => {
            let id = resolve_id(core, "playlist", *playlist_id, mode).await?;
            let new: Vec<NewPlaylistItem> = items
                .iter()
                .map(|item| NewPlaylistItem {
                    source: item.source.clone(),
                    identifier: item.identifier.clone(),
                    title: item.title.clone(),
                })
                .collect();
            let explicit: Option<Vec<i64>> = if mode.explicit_ids() {
                items.iter().map(|item| item.item_id).collect()
            } else {
                None
            };
            let Some(ids) = db
                .add_playlist_items_as(id, &new, explicit.as_deref(), *at)
                .await?
            else {
                return Ok(Outcome::NotFound);
            };
            for (item, local) in items.iter().zip(&ids) {
                created(core, "playlist_item", item.item_id, *local, mode).await?;
            }
            Ok(Outcome::Items(ids))
        }
        Op::PlaylistRemove {
            playlist_id,
            item_id,
            at,
        } => {
            let id = resolve_id(core, "playlist", *playlist_id, mode).await?;
            let item = resolve_id(core, "playlist_item", *item_id, mode).await?;
            let found = db.remove_playlist_item(id, item, *at).await?;
            // Removed here already (by hand, or by an earlier delivery of
            // this op): what the user wanted holds.
            Ok(done(found || mode.lenient()))
        }
        Op::PlaylistReorder {
            playlist_id,
            item_ids,
            at,
        } => {
            let id = resolve_id(core, "playlist", *playlist_id, mode).await?;
            let mut order = Vec::with_capacity(item_ids.len());
            for item in item_ids {
                order.push(resolve_id(core, "playlist_item", *item, mode).await?);
            }
            if mode.lenient() {
                // The playlist may have gained or lost items since: keep the
                // given order for the ones still there, then the rest as
                // they were.
                let Some(_) = db.playlist(id).await? else {
                    return Ok(Outcome::NotFound);
                };
                let current: Vec<i64> = db.playlist_items(id).await?.iter().map(|i| i.id).collect();
                order.retain(|item| current.contains(item));
                order.dedup();
                for item in current {
                    if !order.contains(&item) {
                        order.push(item);
                    }
                }
            }
            Ok(done(db.reorder_playlist(id, &order, *at).await?))
        }
        Op::PreferEdition { entry, weight } => {
            let entry_id = resolve_entry(core, entry, mode).await?;
            let members = component_members(db, entry_id).await?;
            db.set_preferred_edition(entry_id, &members, (*weight).min(MAX_WEIGHT))
                .await?;
            Ok(Outcome::Done)
        }
        Op::PreferSource {
            source,
            identifier,
            weight,
        } => {
            db.set_preferred_source(source, identifier, (*weight).min(MAX_WEIGHT))
                .await?;
            Ok(Outcome::Done)
        }
        Op::SourcePrivacy {
            source,
            identifier,
            privacy,
        } => {
            db.set_manual_privacy(source, identifier, *privacy).await?;
            Ok(Outcome::Done)
        }
        Op::RecommendProfiles { doc } => {
            match core.recommend_profiles.save(doc.clone()).await? {
                Ok(saved) => Ok(Outcome::Profiles(saved)),
                // From the edge, an edit of profiles the PC changed since
                // loses: the PC is the ground truth.
                Err(current) if mode == Mode::FromEdge => Err(OpError::Invalid(format!(
                    "profiles changed here since (now revision {})",
                    current.get("revision").unwrap_or(&json!(0))
                ))),
                Err(current) => Ok(Outcome::Conflict(current)),
            }
        }
        Op::NrsScore { .. } => match mode {
            Mode::FromEdge | Mode::Direct => Err(OpError::Invalid(
                "NRS scores are sent to NRS by the server, not applied here".into(),
            )),
            Mode::EdgeLive | Mode::EdgeRebuild => Ok(Outcome::Queued),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        musicdb::MusicDb,
        player::{playback::PlaybackHub, recommend_profiles::Store},
        providers::types::EntrySpecificData,
    };

    async fn core(dir: &std::path::Path, name: &str) -> Core {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        Core::new(
            db,
            PlaybackHub::load(dir.join(format!("{name}-playback.json"))),
            Arc::new(Store::new(dir.join(format!("{name}-profiles.json")))),
            Writer::Direct,
        )
    }

    async fn track(db: &MusicDb, video: &str) -> i64 {
        let entry_id = db.insert_entry(None).await.unwrap();
        db.upsert_pair(
            "youtube",
            &format!("https://youtu.be/{video}"),
            entry_id,
            None,
            &EntrySpecificData::Track {
                duration_ms: vec![],
                positions: Default::default(),
                songs: vec![],
                credits: vec![],
            },
            None,
        )
        .await
        .unwrap();
        entry_id
    }

    fn item(video: &str) -> NewItem {
        NewItem {
            item_id: None,
            source: "youtube".into(),
            identifier: format!("https://youtu.be/{video}"),
            title: Some(video.into()),
        }
    }

    #[tokio::test]
    async fn live_plays_keep_youtube_details_after_submit() {
        use crate::player::{library, plays::Event};
        use hyper::{Method, StatusCode};

        let dir = tempfile::tempdir().unwrap();
        let pc = core(dir.path(), "pc").await;
        let entry = track(&pc.db, "a").await;
        let start = serde_json::json!({
            "entry_id": entry, "session_key": "session",
            "youtube_list": {"id": "mix", "history": "music"},
        });
        let mut event = None;
        let response = library::route(
            &pc,
            &Method::POST,
            "/api/plays",
            "",
            start.to_string().into(),
            |e| event = Some(e),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let Some(Event::Started {
            play_id,
            entry_id,
            list: Some(list),
        }) = event
        else {
            panic!("expected a play from a playlist");
        };
        assert_eq!(entry_id, entry);
        assert_eq!(list.id, "mix");
        assert_eq!(list.history, "music");

        let mut event = None;
        let response = library::route(&pc, &Method::POST, &format!("/api/plays/{play_id}"), "",
            r#"{"listened_seconds":5,"reporter":"tab","segments":[[2,7]],"position":7,"final":true}"#.into(),
            |e| event = Some(e)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let Some(Event::Progressed { play_id: id, watch }) = event else {
            panic!("expected a progress report");
        };
        assert_eq!(id, play_id);
        assert_eq!(watch.segments, Some(vec![[2.0, 7.0]]));
        assert!(watch.is_final);
        assert_eq!(pc.db.play_listened(id).await.unwrap(), Some(5.0));
    }

    /// The edge's edits, applied there with its own ids and then on the PC,
    /// end up as the same rows on the PC, and later ops find the PC's rows
    /// through the edge's ids.
    #[tokio::test]
    async fn edge_ops_replay_onto_the_pc() {
        let dir = tempfile::tempdir().unwrap();
        let edge = core(dir.path(), "edge").await;
        let pc = core(dir.path(), "pc").await;
        for c in [&edge, &pc] {
            track(&c.db, "a").await;
            track(&c.db, "b").await;
        }
        // The PC has a playlist of its own, so ids differ.
        pc.db.create_playlist("pc only", 1).await.unwrap();
        let entry = EntryRef {
            id: 1,
            pair: Some(("youtube".into(), "https://youtu.be/a".into())),
        };

        let mut next = EDGE_ID_BASE;
        let mut ops = vec![
            Op::PlaylistCreate {
                playlist_id: None,
                name: "road".into(),
                at: 10,
            },
            Op::PlayStart {
                play_id: None,
                entry: entry.clone(),
                started_at: 100,
                session_key: Some("s1".into()),
            },
        ];
        for op in &mut ops {
            op.assign_ids(|| {
                next += 1;
                next - 1
            });
        }
        let playlist = EDGE_ID_BASE;
        let play = EDGE_ID_BASE + 1;
        let mut add = Op::PlaylistAdd {
            playlist_id: playlist,
            items: vec![item("a"), item("b")],
            at: 11,
        };
        add.assign_ids(|| {
            next += 1;
            next - 1
        });
        ops.push(add);
        ops.push(Op::PlaylistReorder {
            playlist_id: playlist,
            item_ids: vec![EDGE_ID_BASE + 3, EDGE_ID_BASE + 2],
            at: 12,
        });
        ops.push(Op::PlayProgress {
            play_id: play,
            listened_seconds: 42.0,
            reporter: Some("tab".into()),
        });
        ops.push(Op::PlaylistRename {
            playlist_id: playlist,
            name: "road trip".into(),
            at: 13,
        });

        // On the edge, rows take the edge's ids.
        for op in &ops {
            apply(&edge, op, Mode::EdgeLive).await.unwrap();
        }
        let edge_lists = edge.db.playlists().await.unwrap();
        assert_eq!(edge_lists[0].id, playlist);
        assert_eq!(edge_lists[0].name, "road trip");

        // On the PC, they get ids of the PC's own, mapped.
        for op in &ops {
            apply(&pc, op, Mode::FromEdge).await.unwrap();
        }
        let pc_playlist = pc
            .db
            .edge_mapped_id("playlist", playlist)
            .await
            .unwrap()
            .unwrap();
        assert!(pc_playlist < EDGE_ID_BASE);
        let row = pc.db.playlist(pc_playlist).await.unwrap().unwrap();
        assert_eq!((row.name.as_str(), row.item_count), ("road trip", 2));
        let titles: Vec<_> = pc
            .db
            .playlist_items(pc_playlist)
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.title.unwrap())
            .collect();
        assert_eq!(titles, ["b", "a"]);
        let pc_play = pc.db.edge_mapped_id("play", play).await.unwrap().unwrap();
        assert_eq!(pc.db.last_counted_plays(0).await.unwrap(), vec![(1, 100)]);
        assert!(pc_play < EDGE_ID_BASE);

        // Applying the play again (a resend) finds the same session's play.
        let again = apply(&pc, &ops[1], Mode::FromEdge).await.unwrap();
        assert!(matches!(again, Outcome::Play { row, .. } if row.id == pc_play));

        // An op naming an edge row the PC never saw is rejected.
        let stray = Op::PlaylistDelete {
            playlist_id: EDGE_ID_BASE + 99,
        };
        assert!(matches!(
            apply(&pc, &stray, Mode::FromEdge).await,
            Err(OpError::Invalid(_))
        ));
    }

    /// From the edge, an entry gone since (merged away) is found by its pair.
    #[tokio::test]
    async fn entries_resolve_by_pair_when_their_id_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let pc = core(dir.path(), "pc").await;
        let b = track(&pc.db, "b").await;
        let op = Op::PreferEdition {
            entry: EntryRef {
                id: 999,
                pair: Some(("youtube".into(), "https://youtu.be/b".into())),
            },
            weight: 3,
        };
        apply(&pc, &op, Mode::FromEdge).await.unwrap();
        assert_eq!(
            pc.db.preferred_edition_weights(&[b]).await.unwrap().get(&b),
            Some(&3)
        );
        let lost = Op::PreferEdition {
            entry: EntryRef {
                id: 999,
                pair: None,
            },
            weight: 3,
        };
        assert!(apply(&pc, &lost, Mode::FromEdge).await.is_err());
    }

    /// Profiles edited on the edge lose to a change made on the PC since.
    #[tokio::test]
    async fn profiles_follow_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let pc = core(dir.path(), "pc").await;
        let doc = |rev: u64, id: &str| json!({ "revision": rev, "profiles": [{ "id": id }] });
        let saved = apply(
            &pc,
            &Op::RecommendProfiles { doc: doc(0, "a") },
            Mode::FromEdge,
        )
        .await
        .unwrap();
        assert_eq!(saved, Outcome::Profiles(doc(1, "a")));
        let stale = Op::RecommendProfiles { doc: doc(0, "b") };
        assert!(matches!(
            apply(&pc, &stale, Mode::Direct).await,
            Ok(Outcome::Conflict(_))
        ));
        assert!(matches!(
            apply(&pc, &stale, Mode::FromEdge).await,
            Err(OpError::Invalid(_))
        ));
    }

    #[test]
    fn ops_round_trip_as_json() {
        let op = Op::PlayStart {
            play_id: Some(EDGE_ID_BASE),
            entry: EntryRef { id: 3, pair: None },
            started_at: 5,
            session_key: None,
        };
        let text = serde_json::to_string(&op).unwrap();
        assert!(text.starts_with("{\"op\":\"play_start\""), "{text}");
        assert_eq!(serde_json::from_str::<Op>(&text).unwrap(), op);
    }
}
