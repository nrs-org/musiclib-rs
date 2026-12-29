use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use sea_orm::{
    ActiveValue::Set, ColumnTrait, Condition, ConnectOptions, ConnectionTrait, Database,
    DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Statement,
    TransactionTrait, sea_query,
};
use tracing::warn;

use crate::providers::types::{
    Alias, Contribution, EntrySpecificData, EntryType, GroupMember, Privacy, TextCredit,
};

pub mod bridges;
pub use bridges::{HELD_ORIGIN, Held, RecordingRow};
pub mod edge;
pub mod listening;

pub use edge::{EDGE_ID_BASE, EdgeOpRecord, RejectedEdgeOp};
pub use unlinks::{UNLINK_ORIGIN, UnlinkMigration, UnlinkSides};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Database error: {0}")]
    Database(#[from] DbErr),
    #[error("Invalid input: {0}")]
    InvalidInput(String),
    /// A `different_song` row keeps the two songs an edit would join apart.
    #[error("Blocked: {0}")]
    Blocked(String),
}

// Pair-centric schema. Metadata lives on `entry_source` (keyed by the
// (source, identifier) pair); `entry` is a grouping primitive whose id is
// referenced from `entry_source.entry_id` only. Aliases, child edges, and
// contributions are pair-keyed, so a DB-level entry merge only needs to
// re-point `entry_source` rows.

mod entry {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "entry")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub entry_type: String,
        /// Unix ms when the entry's set of pairs last changed: a pair was
        /// added, moved in or out, or deleted. Kept by the `entry_changed_*`
        /// triggers; NULL means no change since the column was added.
        pub changed_at: Option<i64>,
        /// Unix ms when online soft-dedup last started checking the entry.
        /// It needs checking while `changed_at >= softmatch_checked_at`.
        pub softmatch_checked_at: Option<i64>,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// One `ingest_entry` run. Rows written during the run (`entry_source`,
/// `entry_alias`, `entry_child`, `contribution` -- see their `run_id`
/// columns) are tagged with this id so a run abandoned by a crash (OOM kill,
/// power loss) can be found and purged on the next startup, instead of
/// leaving a half-imported artist sitting in the library. A still-`pending`
/// run only ever creates brand-new rows before it commits -- periodic
/// flushes during the run defer any equivalence class that would touch a
/// pre-existing entry to the run's single final flush (see
/// `pipeline::flush`'s `final_flush` handling) -- so purging by tag on
/// recovery never needs to unwind a merge or restore data that predates the
/// run. See `MusicDb::recover_pending_import_runs`.
mod import_run {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "import_run")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub started_at: i64,
        /// "pending" | "committed" | "rolled_back"
        pub status: String,
        /// PID of the process that started this run. Lets
        /// `MusicDb::recover_pending_import_runs`, called once at each
        /// binary's startup, tell "abandoned by a crash" (pid no longer
        /// alive) apart from "another process is still legitimately running
        /// this import right now" (pid alive) -- the latter must never be
        /// purged out from under it.
        pub pid: i64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

mod entry_source {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "entry_source")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub source: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub identifier: String,
        pub entry_id: i64,
        pub release_date: Option<String>,
        /// When this pair's own record was last fetched (unix seconds). NULL
        /// marks a *stub*: a pair known only because something referenced it
        /// (a tracklist entry, a credit, a cross-link), whose own record was
        /// never fetched.
        pub fetched_at: Option<i64>,
        /// When a fetch of this pair last found it deleted upstream (unix
        /// seconds), e.g. a 404 for a merged MusicBrainz ID or a removed
        /// video. Its stored data is kept; the next successful fetch clears
        /// this.
        pub gone_at: Option<i64>,
        // Track-specific
        pub duration_ms: Option<i64>,
        /// JSON array of all known durations in milliseconds, sorted and deduped.
        /// Supersedes `duration_ms` when present; `duration_ms` holds only the
        /// first element for backward compatibility.
        pub duration_ms_all: Option<String>,
        /// JSON object of track facts that have no column of their own:
        /// `{"songs": [[<MusicBrainz work MBID>, ...], ...]}` for a recording
        /// that performs at least one work (see
        /// `EntrySpecificData::Track::songs`), and `{"credits": [{"role",
        /// "name"}, ...]}` for credits stated as text. NULL when there are
        /// none.
        pub track_extra: Option<String>,
        // Release-specific
        pub release_type: Option<String>,
        pub num_discs: Option<i32>,
        /// For a release, its track count. For a track, the number of songs it
        /// performs, when known: 2+ marks a multi-song recording such as a
        /// karaoke stream (see `track_extra`).
        pub num_tracks: Option<i32>,
        // ReleaseGroup-specific
        pub primary_type: Option<String>,
        /// The `import_run` that created this row, if any (rows written
        /// outside a tracked run, e.g. by the standalone `dedup` binary, are
        /// NULL). Set only on insert, never touched by `upsert_pair`'s
        /// on-conflict update -- see `import_run`'s module doc for why that
        /// matters for crash recovery.
        pub run_id: Option<i64>,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

mod entry_alias {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "entry_alias")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub source: String,
        pub identifier: String,
        pub name: String,
        pub locale: Option<String>,
        pub extra: Option<String>,
        pub primary: bool,
        /// See `providers::types::Alias::demoted`. Readers skip these rows.
        #[sea_orm(default_value = false)]
        pub demoted: bool,
        /// See `entry_source::Model::run_id`.
        pub run_id: Option<i64>,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// A display name the user chose for an entry, shown instead of the name
/// its sources' aliases give it. Keyed by entry rather than by source pair,
/// so re-imports, which rewrite aliases, leave it alone.
mod entry_display_name {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "entry_display_name")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub entry_id: i64,
        pub name: String,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// How the user wants an artist credited on one entry (a track, release or
/// release group), in place of the artist's own display name there — a
/// character credit like "成海萌奈（CV：夏川椎菜）" on one song only.
mod credit_display_name {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "credit_display_name")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub entry_id: i64,
        #[sea_orm(primary_key, auto_increment = false)]
        pub artist_entry_id: i64,
        pub name: String,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// An edition the user wants played when its edition group is queued as
/// the group's default edition, with a relative weight: when several
/// editions of one group are preferred, the player draws one per enqueue,
/// in proportion to their weights. Keyed by entry, like
/// `entry_display_name`; `set_preferred_edition` keeps at most one row per
/// soft-identity component.
mod preferred_edition {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "preferred_edition")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub entry_id: i64,
        pub weight: i64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// A source the user wants an entry played from, with a relative weight
/// (see `preferred_edition`). Keyed by pair, so it follows the source
/// through entry merges and splits.
mod preferred_source {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "preferred_source")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub source: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub identifier: String,
        pub weight: i64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

mod entry_child {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "entry_child")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub parent_source: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub parent_identifier: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub child_source: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub child_identifier: String,
        pub disc_no: Option<i32>,
        pub track_no: Option<i32>,
        /// See `entry_source::Model::run_id`.
        pub run_id: Option<i64>,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// One stated identity link: the fetch (`via = "fetch"`) or listing
/// (`via = "listing"`) of the asserted pair said pairs `a` and `b` are one
/// entity. `a` sorts before `b`. See docs/plan-identity-retraction.md.
mod pair_link {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "pair_link")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub source_a: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub identifier_a: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub source_b: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub identifier_b: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub asserted_source: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub asserted_identifier: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub via: String,
        /// See `entry_source::Model::run_id`.
        pub run_id: Option<i64>,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// A dedup barrier: pairs under different `anchor`s of one group never share
/// an entry, and an anchor's pairs are merged into one. Made by an unmerge in
/// the player, or imported from the old YAML files (`origin`).
mod barrier_group {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "barrier_group")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        /// Human label, for logs and the player.
        pub name: String,
        /// `"ui"`, or `"yaml:<file name>"` for one imported from a file.
        pub origin: String,
        pub created_at: i64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

mod barrier_member {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "barrier_member")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub group_id: i64,
        #[sea_orm(primary_key, auto_increment = false)]
        pub source: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub identifier: String,
        pub anchor: String,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// Named DB-wide switches (`LINKS_COMPLETE`).
mod setting {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "setting")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub key: String,
        pub value: String,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// A pair's picture, one URL per pair (docs/plan-images.md). `origin` is
/// `fetch` (the pair's own response) or `listing` (a parent's listing, for a
/// pair not fetched itself); a `fetch` image replaces a `listing` one, never
/// the reverse.
mod pair_image {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "pair_image")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub source: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub identifier: String,
        pub url: String,
        pub width: Option<i32>,
        pub height: Option<i32>,
        pub origin: String,
        /// See `entry_source::Model::run_id`.
        pub run_id: Option<i64>,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// Who can see a pair on its provider (`Privacy`, stored by name): what the
/// provider last said, filled on fetch, and the user's own call, which wins
/// and which no fetch touches. A pair with neither is unknown.
mod pair_privacy {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "pair_privacy")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub source: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub identifier: String,
        pub provider: Option<String>,
        pub manual: Option<String>,
        /// When `provider` was last set (unix seconds).
        pub checked_at: Option<i64>,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// A pair's `pair_privacy` row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PairPrivacy {
    pub provider: Option<Privacy>,
    pub manual: Option<Privacy>,
}

impl PairPrivacy {
    /// The user's call, else the provider's.
    pub fn effective(&self) -> Option<Privacy> {
        self.manual.or(self.provider)
    }
}

/// Where a `pair_image` row came from. See `pair_image`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageOrigin {
    Fetch,
    Listing,
}

impl ImageOrigin {
    fn as_str(self) -> &'static str {
        match self {
            ImageOrigin::Fetch => "fetch",
            ImageOrigin::Listing => "listing",
        }
    }
}

/// The `entry_source` columns a fetch's `EntrySpecificData` fills.
#[derive(PartialEq)]
pub(crate) struct PairColumns {
    pub duration_ms: Option<i64>,
    pub duration_ms_all: Option<String>,
    pub track_extra: Option<String>,
    pub release_type: Option<String>,
    pub num_discs: Option<i32>,
    pub num_tracks: Option<i32>,
    pub primary_type: Option<String>,
}

impl PairColumns {
    pub fn of(specific_data: &EntrySpecificData) -> Self {
        let (durations, release_type, num_discs, num_tracks, primary_type) = match specific_data {
            EntrySpecificData::Track {
                duration_ms, songs, ..
            } => {
                let num_songs = (!songs.is_empty()).then_some(songs.len() as i32);
                (duration_ms.as_slice(), None, None, num_songs, None)
            }
            EntrySpecificData::Release {
                release_type,
                num_discs,
                num_tracks,
            } => (&[][..], release_type.clone(), *num_discs, *num_tracks, None),
            EntrySpecificData::ReleaseGroup { primary_type } => {
                (&[][..], None, None, None, primary_type.clone())
            }
            EntrySpecificData::Artist { .. } => (&[][..], None, None, None, None),
        };
        let track_extra = match specific_data {
            EntrySpecificData::Track { songs, credits, .. } => {
                let mut extra = serde_json::Map::new();
                if !songs.is_empty() {
                    extra.insert("songs".into(), serde_json::json!(songs));
                }
                if !credits.is_empty() {
                    extra.insert("credits".into(), serde_json::json!(credits));
                }
                (!extra.is_empty()).then(|| serde_json::Value::Object(extra).to_string())
            }
            EntrySpecificData::Artist { members } if !members.is_empty() => {
                Some(serde_json::json!({ "members": members }).to_string())
            }
            _ => None,
        };
        let duration_ms = durations.first().copied();
        let duration_ms_all = if durations.len() > 1 {
            Some(serde_json::to_string(durations).unwrap_or_default())
        } else {
            None
        };
        Self {
            duration_ms,
            duration_ms_all,
            track_extra,
            release_type,
            num_discs,
            num_tracks,
            primary_type,
        }
    }
}

/// One `pair_image` row.
pub struct PairImageRow {
    pub source: String,
    pub identifier: String,
    pub url: String,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub fetched: bool,
}

mod contribution {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "contribution")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub source: String,
        pub identifier: String,
        pub artist_source: String,
        pub artist_identifier: String,
        pub role: String,
        pub main_artist: bool,
        pub extra: Option<String>,
        /// See `entry_source::Model::run_id`.
        pub run_id: Option<i64>,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

// Persisted candidate-retrieval blocking index. One row per (entry, block key)
// the entry participates in — `block_key` already encodes the channel and
// entry-type discriminant (e.g. "exact|track|foo", "dur|482|96"), so a single
// indexed column lookup answers "who else shares this key" without scanning
// the rest of the library. Maintained incrementally: `reindex_block_keys`
// deletes and re-inserts the rows for a given entry_id set, so it stays
// correct as aliases/credits/tracklists change. See `block_keys_for_entry` in
// `pipeline::softmatch` for key derivation.
mod dedup_block_key {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "dedup_block_key")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub entry_id: i64,
        // Looked up through `idx_dedup_block_key_members` (see `MusicDb::new`).
        #[sea_orm(primary_key, auto_increment = false)]
        pub block_key: String,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

// Soft-dedup relation edges. Each row is a heuristic (or manual) assertion
// that two entries are related in some way. `entry_a < entry_b` is enforced
// at insertion time so there is at most one row per (entry_a, entry_b, kind)
// triple regardless of which side was passed first. Disabling a row (enabled=0)
// tombstones the decision without losing history.
mod anime;
mod artist_links;
mod batch;
mod credits;
mod description_credits;
mod discography;
mod display_groups;
mod jobs;
mod playlists;
mod promote;
mod roots;
mod songs;
mod unlinks;
pub use anime::{
    ANISONGDB_SOURCE, AnimeIds, AnimeSong, AnimeSongKind, AnisongApplied, AnisongPair,
};
pub use artist_links::{
    ArtistCredit, ArtistPair, ArtistRelationRow, PAGE_LINK_ORIGIN, StoredSuggestion,
};
pub use batch::{FetchedPair, NewChildEdge, StubPair};
pub use credits::CreditKey;
pub use description_credits::{ArtistName, DescriptionCredit};
pub use discography::{CreditFact, ListingFact, SourceFact};
pub use display_groups::DisplayGroups;
pub use jobs::JobRunRow;
pub use playlists::{NewPlaylistItem, PlaylistItemRow, PlaylistRow};
pub use roots::{NewUpdateRoot, UpdateRootEdit, UpdateRootRow, implied_tags};
pub use songs::{RowImage, RowState, SongEdit};

mod entry_relation {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "entry_relation")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub entry_a: i64,
        #[sea_orm(primary_key, auto_increment = false)]
        pub entry_b: i64,
        #[sea_orm(primary_key, auto_increment = false)]
        pub kind: String,
        pub confidence: f64,
        pub origin: String,
        pub enabled: bool,
        pub extra: Option<String>,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// Immutable human/model judgments used to reconstruct corrections and export
/// training data. A correction appends a row pointing at `supersedes_id`.
mod dedup_feedback {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "dedup_feedback")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub entry_a: i64,
        pub entry_b: i64,
        pub judgment: String,
        pub origin: String,
        pub model_version: Option<String>,
        pub probability: Option<f64>,
        pub candidate_channels: Option<String>,
        pub features: Option<String>,
        pub evidence: Option<String>,
        pub note: Option<String>,
        pub supersedes_id: Option<i64>,
        pub created_at: i64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// The player's listening history: one row per time a track started
/// playing, with how much of it was actually heard (`listened_seconds`
/// counts audible playback only — seeks and pauses add nothing). The
/// player reports a play as it goes, so an in-progress play's row grows.
/// `entry_id` is the edition that played, not its edition group's default.
mod play_event {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "play_event")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        #[sea_orm(indexed)]
        pub entry_id: i64,
        /// Unix seconds.
        #[sea_orm(indexed)]
        pub started_at: i64,
        pub listened_seconds: f64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// How much of each play has been handed to an external consumer of the
/// play log (`target`, e.g. `"nrs"` for the server's NRS bridge), so an
/// exporter that runs repeatedly only ever sends the growth since its last
/// run. The play log itself knows nothing about its consumers.
mod play_export {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "play_export")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub play_id: i64,
        #[sea_orm(primary_key, auto_increment = false)]
        pub target: String,
        pub exported_seconds: f64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// Plays shorter than this are skips: kept in the log, but neither counted
/// as a play nor exported.
pub const MIN_COUNTED_PLAY_SECONDS: f64 = 10.0;

/// One `play_event` row.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayRow {
    pub id: i64,
    pub entry_id: i64,
    pub started_at: i64,
    pub listened_seconds: f64,
}

/// A counted play with listening time not yet exported to some target.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingExport {
    pub play_id: i64,
    pub entry_id: i64,
    pub listened_seconds: f64,
    pub exported_seconds: f64,
}

/// A main artist credited on one of an entry's sources.
#[derive(Debug, Clone, PartialEq)]
pub struct MainCredit {
    pub source: String,
    pub identifier: String,
    /// `listed_artist`, `uploader`, …
    pub role: String,
    /// The credited artist's own entry.
    pub artist_entry_id: i64,
    /// This source's name for the artist on this entry.
    pub credited_name: Option<String>,
    /// Literal text after the name, including any closing punctuation.
    pub join_phrase: Option<String>,
    /// The user added this credit; no provider states it.
    pub manual: bool,
}

#[derive(Clone)]
pub struct MusicDb {
    db: DatabaseConnection,
    /// Serializes every write transaction issued through this handle (all
    /// clones share the same lock, since it's an `Arc`). SQLite only ever
    /// allows one writer regardless of pool size, so racing several
    /// concurrent write-transactions against it buys nothing but
    /// `SQLITE_BUSY`/`SQLITE_BUSY_SNAPSHOT` contention: proven insufficient
    /// even with `retry_on_busy`'s 10-attempt backoff under sustained load.
    /// Taking this lock for the duration of a write instead queues them
    /// in-process, which costs nothing (they couldn't run in parallel at the
    /// SQLite level anyway) and removes the race instead of retrying around it.
    write_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
}

pub const SAME_IDENTITY: &str = "same_identity";
/// `entry_relation.origin` of relations a provider asserted at import time
/// (see `pipeline::flush`).
pub const PROVIDER_ORIGIN: &str = "provider";
pub const DIFFERENT_IDENTITY: &str = "different_identity";
/// A person's judgment that two entries are versions of different songs:
/// a cannot-link for edition groups, the way `different_identity` is for
/// identity. `build_edition_projection` refuses any edition edge that would
/// put both ends into one group, so a detached entry can't drift back in
/// through some other path.
pub const DIFFERENT_SONG: &str = "different_song";

// Primitive relation predicates from the dedup-v2 ontology (see
// docs/dedup-v2.md, docs/dedup-label-schema-v2.json). These are additive:
// existing `variant`-kind rows are legacy provenance-bearing review
// candidates and must not be blindly migrated onto these predicates — only
// new writes that have been deliberately validated (e.g. the instrumental
// `derived_from` case in `decide_track`) should use them.
pub const MEMBER_OF: &str = "member_of";
pub const DERIVED_FROM: &str = "derived_from";
pub const PARTICIPATES_IN: &str = "participates_in";
pub const FACET_OF: &str = "facet_of";

/// Relation kinds that group distinct-identity entries into switchable
/// "editions" of one library item — a track and its instrumental keep
/// separate identities (`docs/dedup-v2.md`'s type-specific granularity
/// table), but the player presents them as one row with a picker, the same
/// way it already treats multiple provider links to one identity as
/// alternate playback sources. Deliberately does not include
/// `release_variant` / `in_release_group` / `same_artist` — those relate
/// different entities (releases, artists), not alternate takes of one
/// track — nor `medley`: an edition means "the same song", and a medley is
/// several songs, so grouping through it would merge them all into one row
/// (`docs/plan-multi-work-recordings.md`). See `build_edition_projection`.
pub const EDITION_KINDS: &[&str] = &[
    DERIVED_FROM,
    "alt_version",
    "live",
    "remix",
    "instrumental",
    "cover",
    "arrangement",
];

/// `extra.transformation` tokens (see `version_tokens` in
/// `match.example.rhai`) that strip content from the original recording
/// (vocals removed, length cut) rather than offer a full alternate
/// performance (live/remix/cover/acoustic/medley/named variant). Used to
/// rank a `derived_from` edge's transformed side last among a group's
/// editions — both for display order (`entries::edition_sort_rank`) and,
/// until per-user playback preference exists, for `default_member_of`'s
/// pick of which edition plays by default.
pub const DEGENERATE_MARKERS: &[&str] = &["instrumental", "short_ver", "tv_size", "game_ver"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityJudgment {
    Same,
    Different,
    Unsure,
}

impl IdentityJudgment {
    fn as_str(self) -> &'static str {
        match self {
            Self::Same => SAME_IDENTITY,
            Self::Different => DIFFERENT_IDENTITY,
            Self::Unsure => "unsure",
        }
    }
}

#[derive(Debug, Clone)]
pub struct NewDedupFeedback {
    pub entry_a: i64,
    pub entry_b: i64,
    pub judgment: IdentityJudgment,
    pub origin: String,
    pub model_version: Option<String>,
    pub probability: Option<f64>,
    pub candidate_channels: Option<String>,
    pub features: Option<String>,
    pub evidence: Option<String>,
    pub note: Option<String>,
    pub supersedes_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DedupFeedbackRow {
    pub id: i64,
    pub entry_a: i64,
    pub entry_b: i64,
    pub judgment: String,
    pub origin: String,
    pub model_version: Option<String>,
    pub probability: Option<f64>,
    pub candidate_channels: Option<String>,
    pub features: Option<String>,
    pub evidence: Option<String>,
    pub note: Option<String>,
    pub supersedes_id: Option<i64>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftIdentityConflict {
    pub same_edge: (i64, i64),
    pub different_edge: (i64, i64),
}

#[derive(Debug, Clone, Default)]
pub struct SoftIdentityProjection {
    pub component_by_entry: HashMap<i64, i64>,
    pub members_by_component: BTreeMap<i64, Vec<i64>>,
    pub conflicts: Vec<SoftIdentityConflict>,
    cannot_components: HashSet<(i64, i64)>,
}

impl SoftIdentityProjection {
    pub fn component_of(&self, entry_id: i64) -> Option<i64> {
        self.component_by_entry.get(&entry_id).copied()
    }

    pub fn are_same(&self, a: i64, b: i64) -> bool {
        a == b
            || matches!((self.component_of(a), self.component_of(b)), (Some(x), Some(y)) if x == y)
    }

    /// Component pairs a cannot-link row keeps apart.
    pub(crate) fn cannot_pairs(&self) -> &HashSet<(i64, i64)> {
        &self.cannot_components
    }

    pub fn are_different(&self, a: i64, b: i64) -> bool {
        let Some(a) = self.component_of(a) else {
            return false;
        };
        let Some(b) = self.component_of(b) else {
            return false;
        };
        self.cannot_components.contains(&ordered_pair(a, b))
    }
}

fn ordered_pair(a: i64, b: i64) -> (i64, i64) {
    (a.min(b), a.max(b))
}

/// True for SQLite's whole "busy" error family (`SQLITE_BUSY` = 5,
/// `SQLITE_BUSY_SNAPSHOT` = 517, `SQLITE_BUSY_RECOVERY` = 261, ...) --
/// primary result code 5, regardless of the extended code's upper bits.
/// `PRAGMA busy_timeout` (set in `MusicDb::new`) already makes SQLite wait
/// out ordinary lock contention, but it can't help `SQLITE_BUSY_SNAPSHOT`:
/// that fires when a transaction's own read snapshot goes stale because
/// another connection committed in between, and no amount of waiting fixes
/// a snapshot that's already stale -- the transaction has to be retried
/// from scratch. See `retry_on_busy`.
fn is_sqlite_busy(err: &Error) -> bool {
    let Error::Database(db_err) = err else {
        return false;
    };
    let (DbErr::Exec(runtime_err) | DbErr::Query(runtime_err)) = db_err else {
        return false;
    };
    let sea_orm::RuntimeErr::SqlxError(sqlx_err) = runtime_err else {
        return false;
    };
    let sea_orm::sqlx::Error::Database(db_specific) = sqlx_err.as_ref() else {
        return false;
    };
    db_specific
        .code()
        .and_then(|code| code.parse::<i32>().ok())
        .is_some_and(|code| code & 0xff == 5)
}

/// Retries `f` when it fails with a SQLite "busy" error, with exponential
/// backoff. Needed for any multi-statement (read-then-write) transaction
/// that can run concurrently with others of its own kind: several
/// `record_identity_feedback` calls (e.g. from two handles on one DB file)
/// can have their transactions genuinely interleaved (SQLite connections are
/// only ever polled while awaiting I/O, and a real DB file's queries do
/// await real I/O) -- if one's read snapshot goes stale because another
/// committed first, SQLite refuses to let it write (`SQLITE_BUSY_SNAPSHOT`)
/// rather than silently reading through a change it already missed. `f` must
/// re-run its entire operation from scratch each attempt (a fresh `begin()`
/// with a fresh snapshot), not resume a previous attempt's transaction.
async fn retry_on_busy<T, F, Fut>(mut f: F) -> Result<T, Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Error>>,
{
    const MAX_ATTEMPTS: u32 = 10;
    let mut delay = std::time::Duration::from_millis(20);
    for attempt in 1..=MAX_ATTEMPTS {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e) if attempt < MAX_ATTEMPTS && is_sqlite_busy(&e) => {
                warn!(attempt, ?delay, "SQLite busy, retrying: {e}");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(std::time::Duration::from_secs(2));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("the loop above always returns on its final attempt")
}

/// Starts a write transaction. `BEGIN IMMEDIATE` takes SQLite's write lock
/// up front, waiting out other writers through `busy_timeout`. A plain
/// (deferred) `begin()` starts on a read snapshot instead, so a transaction
/// that reads before it writes fails with `SQLITE_BUSY_SNAPSHOT` whenever
/// any other connection commits in between -- the server's job writer, NRS
/// exports, another process -- and no timeout can wait that out.
async fn begin_write<C: TransactionTrait>(db: &C) -> Result<C::Transaction, DbErr> {
    db.begin_with_options(sea_orm::TransactionOptions {
        sqlite_transaction_mode: Some(sea_orm::SqliteTransactionMode::Immediate),
        ..Default::default()
    })
    .await
}

/// Groups identity-canonical ids (i.e. `SoftIdentityProjection::component_of`
/// outputs) that are linked by an `EDITION_KINDS` relation into one
/// switchable "edition group" — distinct from identity itself, which
/// `SoftIdentityProjection` already owns. Built fresh from `entry_relation`
/// on every read, same as `SoftIdentityProjection`.
#[derive(Debug, Clone, Default)]
pub struct EditionProjection {
    group_by_canonical: HashMap<i64, i64>,
    pub members_by_group: BTreeMap<i64, Vec<i64>>,
    default_by_group: HashMap<i64, i64>,
    /// `(unordered identity-canonical pair) -> (kind, transformation)` for
    /// the edition edge directly connecting them, when one exists — used to
    /// label a non-default edition relative to the default member (e.g.
    /// "instrumental"). Absent for pairs related only transitively through a
    /// third member.
    edge_labels: HashMap<(i64, i64), (String, Option<String>)>,
    /// Degenerate edition (see `DEGENERATE_MARKERS`) -> the edition it
    /// derives from. See `rank_target`.
    fold_to: HashMap<i64, i64>,
    /// Group -> its original, for groups that have one (see
    /// `original_of`).
    original_by_group: HashMap<i64, i64>,
    /// Edition -> the edition it was made from, for chains (see
    /// `parent_of`).
    parent: HashMap<i64, i64>,
    /// Edition edges left out because a `different_song` row keeps their
    /// two groups apart, as `(edition edge, different_song edge)`.
    pub conflicts: Vec<((i64, i64), (i64, i64))>,
    /// `different_song` pairs, identity-canonical.
    different: Vec<(i64, i64)>,
}

impl EditionProjection {
    /// The edition-group root for `identity_canonical` — itself if it has no
    /// edition edges (a solo group of one).
    pub fn group_of(&self, identity_canonical: i64) -> i64 {
        self.group_by_canonical
            .get(&identity_canonical)
            .copied()
            .unwrap_or(identity_canonical)
    }

    /// Every identity-canonical id in `identity_canonical`'s edition group,
    /// itself included.
    pub fn members_of(&self, identity_canonical: i64) -> Vec<i64> {
        let group = self.group_of(identity_canonical);
        self.members_by_group
            .get(&group)
            .cloned()
            .unwrap_or_else(|| vec![identity_canonical])
    }

    /// The edition a bare library-list row should show: the recorded
    /// non-derived side of a `derived_from` edge when known, else the
    /// group's lowest id.
    pub fn default_member_of(&self, identity_canonical: i64) -> i64 {
        let group = self.group_of(identity_canonical);
        self.default_by_group.get(&group).copied().unwrap_or(group)
    }

    /// Identity-canonical pairs a `different_song` row keeps apart.
    #[cfg(test)]
    pub(crate) fn different_pairs(&self) -> &[(i64, i64)] {
        &self.different
    }

    pub fn edge_label(&self, a: i64, b: i64) -> Option<(&str, Option<&str>)> {
        self.edge_labels
            .get(&ordered_pair(a, b))
            .map(|(kind, transformation)| (kind.as_str(), transformation.as_deref()))
    }

    /// Builds the projection over `identity` from `EDITION_KINDS` and
    /// `DIFFERENT_SONG` rows; disabled rows are ignored. See
    /// `build_edition_projection`.
    pub fn build(
        identity: &SoftIdentityProjection,
        relations: impl IntoIterator<Item = RelationRow>,
    ) -> Self {
        build_edition_projection(identity, relations)
    }

    /// These songs as a union-find to grow (see `SongGroups`).
    pub fn song_groups(&self) -> SongGroups {
        let mut dsu = IdentityDsu::new(self.group_by_canonical.keys().copied());
        for (&member, &group) in &self.group_by_canonical {
            dsu.union(member, group);
        }
        SongGroups {
            dsu: ConstrainedDsu::new(dsu, &self.different),
        }
    }

    /// The original of `identity_canonical`'s song: the member every other
    /// version derives from, directly or through a chain. `None` when the
    /// library doesn't hold it (a group of covers only), or the relations
    /// don't say which member it is.
    pub fn original_of(&self, identity_canonical: i64) -> Option<i64> {
        let group = self.group_of(identity_canonical);
        self.original_by_group.get(&group).copied()
    }

    /// The version `identity_canonical` was made from inside its song, when
    /// that isn't simply the original: a remix of a cover has the cover as
    /// parent. `None` for the original itself and for versions that hang
    /// straight off the original (or off the unknown original).
    pub fn parent_of(&self, identity_canonical: i64) -> Option<i64> {
        self.parent.get(&identity_canonical).copied()
    }

    /// The edition that is ranked as its own work when `identity_canonical`
    /// plays. Degenerate editions (instrumental, TV size, ... — see
    /// `DEGENERATE_MARKERS`) aren't works of their own, so they fold into the
    /// edition they derive from, repeatedly. Every other edition (a cover, a
    /// remix, an arrangement, a live or alternate version) is its own work
    /// and is its own target; so is a degenerate edition whose original is
    /// unknown (an edge without a recorded direction).
    pub fn rank_target(&self, identity_canonical: i64) -> i64 {
        let mut current = identity_canonical;
        let mut seen = HashSet::new();
        while let Some(&next) = self.fold_to.get(&current) {
            if !seen.insert(current) {
                break;
            }
            current = next;
        }
        current
    }
}

/// The objects in a relation's `extra`: normally one, but [`combine_extra`]
/// keeps both payloads as a list when a merge collapses two rows.
pub fn extra_objects(
    extra: &serde_json::Value,
) -> Vec<&serde_json::Map<String, serde_json::Value>> {
    match extra {
        serde_json::Value::Array(items) => items.iter().filter_map(|v| v.as_object()).collect(),
        serde_json::Value::Object(object) => vec![object],
        _ => Vec::new(),
    }
}

/// `(derived_entry, source_entry)` for each object in a relation's `extra`
/// (see [`extra_objects`]) that names both — none when the objects disagree
/// on the derived side (see [`extra_derived_entry`]).
pub fn extra_derivations(extra: &serde_json::Value) -> Vec<(i64, i64)> {
    if extra_derived_entry(extra).is_none() {
        return Vec::new();
    }
    let mut derivations: Vec<(i64, i64)> = extra_objects(extra)
        .into_iter()
        .filter_map(|object| {
            Some((
                object.get("derived_entry")?.as_i64()?,
                object.get("source_entry")?.as_i64()?,
            ))
        })
        .collect();
    derivations.dedup();
    derivations
}

/// The `derived_entry` that every object in a relation's `extra` naming one
/// agrees on. A list whose objects name different derived sides (two merged
/// rows that recorded opposite directions) leaves the direction unknown.
pub fn extra_derived_entry(extra: &serde_json::Value) -> Option<i64> {
    let mut derived = extra_objects(extra)
        .into_iter()
        .filter_map(|object| object.get("derived_entry")?.as_i64());
    let first = derived.next()?;
    derived.all(|other| other == first).then_some(first)
}

/// An `extra` object's `transformation` as one label. `version_token_symdiff`
/// in the match script emits an array -- a track can carry more than one
/// marker at once (e.g. both "instrumental" and "named:long") -- space-joined
/// to match that script's own `version_tokens()` convention.
pub(crate) fn transformation_of(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    match object.get("transformation")? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(items) => {
            let joined = items
                .iter()
                .filter_map(|item| item.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    }
}

/// Builds an `EditionProjection` over `identity`'s canonical ids from raw
/// `EDITION_KINDS` and `DIFFERENT_SONG` relation rows.
///
/// Rows apply strongest first (manual, then provider, then the matcher; by
/// confidence within each), and a row that would join two groups a
/// `different_song` row keeps apart is left out (`conflicts`). Each pair of
/// identities takes its direction from its strongest row that names one
/// (`extra.derived_entry`, see `pipeline::softmatch::resolve_derived_side`
/// and `pipeline::flush`), so a person's `derive` outranks a provider's or
/// the matcher's opinion of the same pair.
///
/// Inside a group the versions form a tree under the original:
/// - a version's parent is its strongest directed row from a manual or
///   provider source, or from the matcher when the change is degenerate
///   (`DEGENERATE_MARKERS`: an instrumental's direction is reliable). The
///   matcher's direction between two full versions (two covers) is
///   arbitrary, so those never form a chain;
/// - the original is a member that is the source of some directed row and
///   derived in none, preferring one with a trusted row, then the lowest id.
///   With no such member the original is unknown (`original_of` is `None`).
fn build_edition_projection(
    identity: &SoftIdentityProjection,
    relations: impl IntoIterator<Item = RelationRow>,
) -> EditionProjection {
    let canonical_ids: HashSet<i64> = identity.component_by_entry.values().copied().collect();
    let canon = |id: i64| identity.component_of(id).unwrap_or(id);

    let mut edition_rows = Vec::new();
    let mut different = Vec::new();
    for relation in relations.into_iter().filter(|r| r.enabled) {
        if relation.kind == DIFFERENT_SONG {
            let pair = ordered_pair(canon(relation.entry_a), canon(relation.entry_b));
            if pair.0 != pair.1 {
                different.push(pair);
            }
        } else if EDITION_KINDS.contains(&relation.kind.as_str()) {
            edition_rows.push(relation);
        }
    }
    different.sort_unstable();
    different.dedup();
    edition_rows.sort_by(|a, b| {
        origin_priority(&a.origin)
            .cmp(&origin_priority(&b.origin))
            .then_with(|| b.confidence.total_cmp(&a.confidence))
            .then_with(|| {
                ordered_pair(a.entry_a, a.entry_b).cmp(&ordered_pair(b.entry_a, b.entry_b))
            })
            .then_with(|| a.kind.cmp(&b.kind))
    });

    let mut dsu = ConstrainedDsu::new(IdentityDsu::new(canonical_ids.iter().copied()), &different);
    let mut conflicts = Vec::new();
    let mut edge_labels: HashMap<(i64, i64), (String, Option<String>)> = HashMap::new();
    /// A pair's direction, from its strongest row that names one.
    struct Direction {
        derived: i64,
        source: i64,
        priority: u8,
        confidence: f64,
        degenerate: bool,
    }
    let mut directions: HashMap<(i64, i64), Direction> = HashMap::new();
    for relation in edition_rows {
        let (a, b) = (canon(relation.entry_a), canon(relation.entry_b));
        if a == b {
            continue;
        }
        let pair = ordered_pair(a, b);
        if let Err(blocker) = dsu.try_union(a, b) {
            conflicts.push((ordered_pair(relation.entry_a, relation.entry_b), blocker));
            continue;
        }
        let extra: Option<serde_json::Value> = relation
            .extra
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok());
        let objects = extra.as_ref().map(extra_objects).unwrap_or_default();
        let transformation = objects.iter().find_map(|object| transformation_of(object));
        edge_labels
            .entry(pair)
            .or_insert((relation.kind.clone(), transformation.clone()));
        if directions.contains_key(&pair) {
            continue;
        }
        // `derived_entry` names one of the row's own endpoints; a stale id
        // (say, one a merge didn't re-point) would otherwise mark some
        // unrelated entry as derived.
        let Some(derived) = extra.as_ref().and_then(extra_derived_entry).map(canon) else {
            continue;
        };
        if derived != a && derived != b {
            continue;
        }
        let degenerate = relation.kind == "instrumental"
            || transformation.as_deref().is_some_and(|t| {
                t.split_whitespace()
                    .any(|tok| DEGENERATE_MARKERS.contains(&tok))
            });
        directions.insert(
            pair,
            Direction {
                derived,
                source: if derived == a { b } else { a },
                priority: origin_priority(&relation.origin),
                confidence: relation.confidence,
                degenerate,
            },
        );
    }

    let mut is_derived_side: HashSet<i64> = HashSet::new();
    let mut is_degenerate_side: HashSet<i64> = HashSet::new();
    let mut is_source: HashMap<i64, u8> = HashMap::new();
    let mut fold_to: HashMap<i64, i64> = HashMap::new();
    // Each version's strongest trusted parent, as (priority, -confidence,
    // parent) so `min` picks it.
    let mut trusted_parent: HashMap<i64, (u8, i64, i64)> = HashMap::new();
    let mut sorted_pairs: Vec<_> = directions.iter().collect();
    sorted_pairs.sort_by_key(|(pair, _)| **pair);
    for (_, d) in sorted_pairs {
        is_derived_side.insert(d.derived);
        let level = is_source.entry(d.source).or_insert(d.priority);
        *level = (*level).min(d.priority);
        if d.degenerate {
            is_degenerate_side.insert(d.derived);
            // Lowest original wins, so the fold doesn't depend on row order.
            fold_to
                .entry(d.derived)
                .and_modify(|o| *o = (*o).min(d.source))
                .or_insert(d.source);
        }
        if d.priority < 2 || d.degenerate {
            let key = (d.priority, -(d.confidence * 1e6) as i64, d.source);
            trusted_parent
                .entry(d.derived)
                .and_modify(|best| *best = (*best).min(key))
                .or_insert(key);
        }
    }
    let mut parent: HashMap<i64, i64> = trusted_parent
        .into_iter()
        .map(|(child, (_, _, source))| (child, source))
        .collect();
    // Two trusted rows can contradict each other (A from B, B from A).
    // Follow each chain and cut it where it loops back.
    let mut children: Vec<i64> = parent.keys().copied().collect();
    children.sort_unstable();
    for start in children {
        let mut seen = vec![start];
        let mut current = start;
        while let Some(&next) = parent.get(&current) {
            if seen.contains(&next) {
                parent.remove(&current);
                break;
            }
            seen.push(next);
            current = next;
        }
    }

    let ids: Vec<i64> = dsu.dsu.parent.keys().copied().collect();
    let mut raw_groups: HashMap<i64, Vec<i64>> = HashMap::new();
    for id in ids {
        let root = dsu.find(id);
        raw_groups.entry(root).or_default().push(id);
    }
    let mut group_by_canonical = HashMap::new();
    let mut members_by_group = BTreeMap::new();
    let mut default_by_group = HashMap::new();
    let mut original_by_group = HashMap::new();
    for mut members in raw_groups.into_values() {
        members.sort_unstable();
        let canonical = members[0];
        let original = members
            .iter()
            .filter(|m| !is_derived_side.contains(m) && !parent.contains_key(m))
            .filter_map(|m| is_source.get(m).map(|&level| (level, *m)))
            .min()
            .map(|(_, m)| m);
        // Playback default until per-user preference exists (see
        // `DEGENERATE_MARKERS`): the original, else a full alternate
        // version, then a degenerate one; ties broken by lowest id via the
        // stable sort above.
        let default = original.unwrap_or_else(|| {
            members
                .iter()
                .min_by_key(|m| {
                    match (is_derived_side.contains(m), is_degenerate_side.contains(m)) {
                        (false, _) => 0,
                        (true, false) => 1,
                        (true, true) => 2,
                    }
                })
                .copied()
                .unwrap_or(members[0])
        });
        for &member in &members {
            group_by_canonical.insert(member, canonical);
        }
        if let Some(original) = original {
            original_by_group.insert(canonical, original);
            // A chain that ends at the original needs no parent entry: a
            // version without one hangs off the original.
            parent.retain(|_, p| *p != original || !members.contains(p));
        }
        members_by_group.insert(canonical, members);
        default_by_group.insert(canonical, default);
    }

    EditionProjection {
        group_by_canonical,
        members_by_group,
        default_by_group,
        edge_labels,
        fold_to,
        original_by_group,
        parent,
        conflicts,
        different,
    }
}

/// What the display projections treat as one identity: a confirmed
/// `same_identity` or softmatch's `variant` (see
/// `soft_identity_projection_for_display`).
const DISPLAY_SAME_KINDS: &[&str] = &[SAME_IDENTITY, "variant"];

/// Every relation kind either display projection reads, as a SQL list.
/// Compile-time constants, so safe to inline as SQL literals.
fn display_kinds_sql() -> String {
    DISPLAY_SAME_KINDS
        .iter()
        .chain(EDITION_KINDS)
        .chain([&DIFFERENT_IDENTITY, &DIFFERENT_SONG])
        .map(|kind| format!("'{kind}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The enabled display-kind relations in the region reachable from `seeds`
/// through them (see `display_projections_region`).
async fn region_relations_on<C: ConnectionTrait>(
    db: &C,
    seeds: &[i64],
) -> Result<Vec<RelationRow>, Error> {
    let kinds = display_kinds_sql();
    let stmt = Statement::from_sql_and_values(
        db.get_database_backend(),
        format!(
            "WITH RECURSIVE region(id) AS (
               SELECT value FROM json_each(?)
               UNION
               SELECT r.entry_b FROM entry_relation r JOIN region ON r.entry_a = region.id
               WHERE r.enabled AND r.kind IN ({kinds})
               UNION
               SELECT r.entry_a FROM entry_relation r JOIN region ON r.entry_b = region.id
               WHERE r.enabled AND r.kind IN ({kinds})
             )
             SELECT r.* FROM entry_relation r
             WHERE r.enabled AND r.kind IN ({kinds}) AND r.entry_a IN region"
        ),
        [serde_json::to_string(seeds).expect("ids serialize").into()],
    );
    Ok(entry_relation::Entity::find()
        .from_raw_sql(stmt)
        .all(db)
        .await?
        .into_iter()
        .map(RelationRow::from)
        .collect())
}

/// Both display projections over `seeds` and the endpoints of `relations`,
/// which must hold every display-kind relation among them.
fn build_display_projections(
    seeds: impl IntoIterator<Item = i64>,
    relations: Vec<RelationRow>,
) -> (SoftIdentityProjection, EditionProjection) {
    let nodes: BTreeSet<i64> = seeds
        .into_iter()
        .chain(relations.iter().flat_map(|r| [r.entry_a, r.entry_b]))
        .collect();
    let identity =
        build_soft_identity_projection(nodes, relations.iter().cloned(), DISPLAY_SAME_KINDS);
    let editions = build_edition_projection(&identity, relations);
    (identity, editions)
}

/// Max pairs per `pair_condition` query. Each pair becomes one OR branch;
/// SQLite caps expression tree depth at 1000, so callers with more pairs than
/// this (e.g. a large backfill batch) must chunk — see `pair_rows_chunked`.
const PAIR_QUERY_CHUNK: usize = 400;

/// `WHERE (source_col, id_col) IN (pairs)`, expressed as an OR-of-ANDs since
/// sea-orm's query builder has no composite-tuple `IN`. Cheap for the small,
/// bounded pair sets the focused/online dedup path deals with; each branch
/// hits the composite index created on these column pairs in `MusicDb::new`.
fn pair_condition<C: ColumnTrait>(
    pairs: &[(String, String)],
    source_col: C,
    id_col: C,
) -> Condition {
    let mut cond = Condition::any();
    for (source, identifier) in pairs {
        cond = cond.add(
            Condition::all()
                .add(source_col.eq(source.clone()))
                .add(id_col.eq(identifier.clone())),
        );
    }
    cond
}

/// Runs `query` once per `PAIR_QUERY_CHUNK`-sized slice of `pairs`, concatenating
/// results. `pair_condition` builds one OR branch per pair, so any caller whose
/// pair count isn't already bounded small (i.e. anything besides the focused
/// online-dedup path — batched backfills in particular) must go through this
/// instead of calling `pair_condition` directly.
async fn chunked_pair_query<T, F, Fut>(
    pairs: &[(String, String)],
    query: F,
) -> Result<Vec<T>, Error>
where
    F: Fn(&[(String, String)]) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<T>, DbErr>>,
{
    concat_chunks(pairs.chunks(PAIR_QUERY_CHUNK).map(query)).await
}

/// Chunks of one bulk read in flight at once. Each chunk is a burst of
/// random index and row reads; on a cold page cache they wait on the disk,
/// and an SSD serves several such waits in parallel.
const CHUNK_QUERY_CONCURRENCY: usize = 4;

/// Results of `queries`, run `CHUNK_QUERY_CONCURRENCY` at a time and
/// concatenated in order.
async fn concat_chunks<T, Fut>(queries: impl Iterator<Item = Fut>) -> Result<Vec<T>, Error>
where
    Fut: std::future::Future<Output = Result<Vec<T>, DbErr>>,
{
    use futures::{StreamExt as _, TryStreamExt as _};
    let chunks: Vec<Vec<T>> = futures::stream::iter(queries)
        .buffered(CHUNK_QUERY_CONCURRENCY)
        .try_collect()
        .await?;
    Ok(chunks.into_iter().flatten().collect())
}

/// SQLite's bound-parameter limit (`SQLITE_MAX_VARIABLE_NUMBER`) is as low as
/// 999 on some builds; a caller-supplied `is_in(ids)` list isn't bounded like
/// the focused/online dedup path's pair sets are, so anything driven off a
/// large import (candidate ids from a heavily cross-linked entry, a big
/// barrier backfill) must chunk. One variable per id, so this can run larger
/// than `PAIR_QUERY_CHUNK` (two variables per pair) and still stay well clear
/// of the limit.
const ID_QUERY_CHUNK: usize = 500;

/// Runs `query` once per `ID_QUERY_CHUNK`-sized slice of `ids`, concatenating
/// results. See `ID_QUERY_CHUNK` for why this exists.
async fn chunked_id_query<T, F, Fut>(ids: &[i64], query: F) -> Result<Vec<T>, Error>
where
    F: Fn(&[i64]) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<T>, DbErr>>,
{
    concat_chunks(ids.chunks(ID_QUERY_CHUNK).map(query)).await
}

fn source_row_from_model(m: entry_source::Model) -> SourceRow {
    let duration_ms = if let Some(all) = &m.duration_ms_all {
        serde_json::from_str::<Vec<i64>>(all).unwrap_or_default()
    } else {
        m.duration_ms.into_iter().collect()
    };
    SourceRow {
        source: m.source,
        identifier: m.identifier,
        entry_id: m.entry_id,
        duration_ms,
        release_type: m.release_type,
        primary_type: m.primary_type,
        release_date: m.release_date,
        songs: songs_from_track_extra(m.track_extra.as_deref()),
        text_credits: text_credits_from_track_extra(m.track_extra.as_deref()),
        members: members_from_track_extra(m.track_extra.as_deref()),
        fetched_at: m.fetched_at,
        gone_at: m.gone_at,
    }
}

/// The `songs` array of an `entry_source.track_extra` value.
pub fn songs_from_track_extra(track_extra: Option<&str>) -> Vec<Vec<String>> {
    track_extra
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .and_then(|v| serde_json::from_value(v.get("songs")?.clone()).ok())
        .unwrap_or_default()
}

/// The `credits` array of an `entry_source.track_extra` value.
pub fn text_credits_from_track_extra(track_extra: Option<&str>) -> Vec<TextCredit> {
    track_extra
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .and_then(|v| serde_json::from_value(v.get("credits")?.clone()).ok())
        .unwrap_or_default()
}

/// The `members` array of an `entry_source.track_extra` value.
pub fn members_from_track_extra(track_extra: Option<&str>) -> Vec<GroupMember> {
    track_extra
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .and_then(|v| serde_json::from_value(v.get("members")?.clone()).ok())
        .unwrap_or_default()
}

/// Merges per-pair song groups into the distinct songs of one entry: groups
/// sharing a work are the same song. Canonical (sorted) so callers can
/// compare results.
pub fn merge_songs(groups: impl IntoIterator<Item = Vec<String>>) -> Vec<Vec<String>> {
    let mut merged: Vec<BTreeSet<String>> = Vec::new();
    for group in groups {
        let mut song: BTreeSet<String> = group.into_iter().collect();
        merged.retain(|other| {
            if other.is_disjoint(&song) {
                true
            } else {
                song.extend(other.iter().cloned());
                false
            }
        });
        merged.push(song);
    }
    let mut songs: Vec<Vec<String>> = merged
        .into_iter()
        .map(|s| s.into_iter().collect())
        .collect();
    songs.sort_unstable();
    songs
}

fn contrib_row_from_model(m: contribution::Model) -> ContribRow {
    ContribRow {
        id: m.id,
        source: m.source,
        identifier: m.identifier,
        artist_source: m.artist_source,
        artist_identifier: m.artist_identifier,
        role: m.role,
        main_artist: m.main_artist,
        extra: m.extra,
        manual: false,
    }
}

fn child_row_from_model(m: entry_child::Model) -> ChildRow {
    ChildRow {
        parent_source: m.parent_source,
        parent_identifier: m.parent_identifier,
        child_source: m.child_source,
        child_identifier: m.child_identifier,
        disc_no: m.disc_no,
        track_no: m.track_no,
    }
}

struct IdentityDsu {
    parent: HashMap<i64, i64>,
}

impl IdentityDsu {
    fn new(entries: impl IntoIterator<Item = i64>) -> Self {
        Self {
            parent: entries.into_iter().map(|id| (id, id)).collect(),
        }
    }

    fn find(&mut self, id: i64) -> i64 {
        let parent = self.parent.get(&id).copied().unwrap_or(id);
        if parent == id {
            self.parent.entry(id).or_insert(id);
            id
        } else {
            let root = self.find(parent);
            self.parent.insert(id, root);
            root
        }
    }

    fn union(&mut self, a: i64, b: i64) {
        let a = self.find(a);
        let b = self.find(b);
        if a != b {
            let (root, child) = ordered_pair(a, b);
            self.parent.insert(child, root);
        }
    }
}

/// A union-find that refuses any union that would put both ends of a
/// cannot-link pair into one set. Cannot-link pairs are indexed by the root
/// of each endpoint and merged small-into-large on every union, so a union
/// only scans its smaller side's blockers instead of every pair
/// (O(unions × pairs) was minutes on a real library).
struct ConstrainedDsu {
    dsu: IdentityDsu,
    blockers: HashMap<i64, Vec<(i64, Edge)>>,
}

impl ConstrainedDsu {
    /// `cannot` must be sorted: a refused union reports its first blocker
    /// in that order.
    fn new(mut dsu: IdentityDsu, cannot: &[Edge]) -> Self {
        let mut blockers: HashMap<i64, Vec<(i64, Edge)>> = HashMap::new();
        for &(a, b) in cannot {
            blockers.entry(dsu.find(a)).or_default().push((b, (a, b)));
            blockers.entry(dsu.find(b)).or_default().push((a, (a, b)));
        }
        Self { dsu, blockers }
    }

    fn find(&mut self, id: i64) -> i64 {
        self.dsu.find(id)
    }

    /// Joins `a`'s and `b`'s sets, or returns the cannot-link pair that
    /// keeps them apart.
    fn try_union(&mut self, a: i64, b: i64) -> Result<(), Edge> {
        if let Some(edge) = self.blocker(a, b) {
            return Err(edge);
        }
        let left_root = self.dsu.find(a);
        let right_root = self.dsu.find(b);
        if left_root == right_root {
            return Ok(());
        }
        self.dsu.union(left_root, right_root);
        let root = self.dsu.find(left_root);
        let child = if root == left_root {
            right_root
        } else {
            left_root
        };
        if let Some(mut moved) = self.blockers.remove(&child) {
            let kept = self.blockers.entry(root).or_default();
            if kept.len() < moved.len() {
                std::mem::swap(kept, &mut moved);
            }
            kept.extend(moved);
        }
        Ok(())
    }

    /// The cannot-link pair that keeps `a`'s and `b`'s sets apart, if any.
    fn blocker(&mut self, a: i64, b: i64) -> Option<Edge> {
        let left_root = self.dsu.find(a);
        let right_root = self.dsu.find(b);
        if left_root == right_root {
            return None;
        }
        let Self { dsu, blockers } = self;
        let side_len = |root| blockers.get(&root).map_or(0, Vec::len);
        let (scan_root, target_root) = if side_len(left_root) <= side_len(right_root) {
            (left_root, right_root)
        } else {
            (right_root, left_root)
        };
        // Every blocking pair appears on both sides, so `min` over either
        // side is the first blocker in sorted order.
        blockers
            .get(&scan_root)
            .into_iter()
            .flatten()
            .filter(|(other, _)| dsu.find(*other) == target_root)
            .map(|&(_, edge)| edge)
            .min()
    }
}

/// An `EditionProjection`'s songs as a union-find that grows: softmatch
/// joins songs here as it writes edition edges during one run, so it can
/// tell when a new edge would only repeat a connection the song already
/// has, or cross a `different_song` block. Ids are identity-canonical.
pub struct SongGroups {
    dsu: ConstrainedDsu,
}

impl SongGroups {
    pub fn same(&mut self, a: i64, b: i64) -> bool {
        self.dsu.find(a) == self.dsu.find(b)
    }

    /// The `different_song` pair that keeps `a`'s and `b`'s songs apart.
    pub fn blocker(&mut self, a: i64, b: i64) -> Option<(i64, i64)> {
        self.dsu.blocker(a, b)
    }

    /// Joins the two songs unless a `different_song` pair keeps them apart.
    pub fn join(&mut self, a: i64, b: i64) -> Result<(), (i64, i64)> {
        self.dsu.try_union(a, b)
    }
}

fn origin_priority(origin: &str) -> u8 {
    match origin {
        "user" | "manual" => 0,
        "imported" | "provider" => 1,
        _ => 2,
    }
}

/// Rows that keep two entries apart in the identity projection: an explicit
/// `different_identity`, or a provider-asserted edition relation (cover /
/// remix / arrangement from MusicBrainz) — a cover is by definition a
/// different recording, so no soft `same_identity` may join its two sides.
fn is_cannot_link(relation: &RelationRow) -> bool {
    relation.kind == DIFFERENT_IDENTITY
        || (relation.origin == PROVIDER_ORIGIN && EDITION_KINDS.contains(&relation.kind.as_str()))
}

/// An `ordered_pair` relation edge.
type Edge = (i64, i64);

/// A connected part of the relation graph (see
/// [`MusicDb::relation_neighborhood`]).
#[derive(Default)]
pub struct RelationNeighborhood {
    /// The seeds and every entry reached from them.
    pub reached: HashSet<i64>,
    /// Every identity, `different_song` and edition row touching a reached
    /// entry, enabled or not, in rowid order.
    pub rows: Vec<RelationRow>,
}

impl RelationNeighborhood {
    /// [`MusicDb::soft_identity_projection`] over this part of the graph.
    pub fn soft_identity_projection(&self) -> SoftIdentityProjection {
        let same_kinds = [SAME_IDENTITY];
        let relations = self.rows.iter().filter(|r| {
            r.enabled
                && (same_kinds.contains(&r.kind.as_str())
                    || r.kind == DIFFERENT_IDENTITY
                    || (r.origin == PROVIDER_ORIGIN && EDITION_KINDS.contains(&r.kind.as_str())))
        });
        build_soft_identity_projection(
            self.reached.iter().copied(),
            relations.cloned(),
            &same_kinds,
        )
    }

    /// [`MusicDb::song_relations`] over this part of the graph.
    pub fn song_relations(&self) -> Vec<RelationRow> {
        self.rows
            .iter()
            .filter(|r| r.kind == DIFFERENT_SONG || EDITION_KINDS.contains(&r.kind.as_str()))
            .cloned()
            .collect()
    }
}

fn build_soft_identity_projection(
    entry_ids: impl IntoIterator<Item = i64>,
    relations: impl IntoIterator<Item = RelationRow>,
    same_kinds: &[&str],
) -> SoftIdentityProjection {
    let dsu = IdentityDsu::new(entry_ids);
    let mut same = Vec::new();
    let mut different = Vec::new();
    for relation in relations.into_iter().filter(|relation| relation.enabled) {
        if same_kinds.contains(&relation.kind.as_str()) {
            same.push(relation);
        } else if is_cannot_link(&relation) {
            different.push(ordered_pair(relation.entry_a, relation.entry_b));
        }
    }
    different.sort_unstable();
    different.dedup();
    same.sort_by(|a, b| {
        origin_priority(&a.origin)
            .cmp(&origin_priority(&b.origin))
            .then_with(|| b.confidence.total_cmp(&a.confidence))
            .then_with(|| {
                ordered_pair(a.entry_a, a.entry_b).cmp(&ordered_pair(b.entry_a, b.entry_b))
            })
    });

    let mut dsu = ConstrainedDsu::new(dsu, &different);
    let mut conflicts = Vec::new();
    for relation in same {
        let edge = ordered_pair(relation.entry_a, relation.entry_b);
        if let Err(different_edge) = dsu.try_union(edge.0, edge.1) {
            conflicts.push(SoftIdentityConflict {
                same_edge: edge,
                different_edge,
            });
        }
    }
    let mut dsu = dsu.dsu;

    let ids: Vec<i64> = dsu.parent.keys().copied().collect();
    let mut raw_components: HashMap<i64, Vec<i64>> = HashMap::new();
    for id in ids {
        let root = dsu.find(id);
        raw_components.entry(root).or_default().push(id);
    }
    let mut component_by_entry = HashMap::new();
    let mut members_by_component = BTreeMap::new();
    for mut members in raw_components.into_values() {
        members.sort_unstable();
        let canonical = members[0];
        for &member in &members {
            component_by_entry.insert(member, canonical);
        }
        members_by_component.insert(canonical, members);
    }
    let cannot_components = different
        .into_iter()
        .filter_map(|(a, b)| {
            let pair = ordered_pair(
                component_by_entry.get(&a).copied()?,
                component_by_entry.get(&b).copied()?,
            );
            (pair.0 != pair.1).then_some(pair)
        })
        .collect();
    SoftIdentityProjection {
        component_by_entry,
        members_by_component,
        conflicts,
        cannot_components,
    }
}

/// Combine the `extra` payloads of two relations being merged into one. Both are
/// preserved when present and different: JSON values are unioned into a flat,
/// deduplicated, sorted array (so repeated merges converge), and a lone present
/// payload is kept verbatim. Returns `None` only when both are absent.
///
/// This is the focal point for handling `extra` on a merge and is deliberately
/// kept small so it can later be replaced by richer, possibly user-defined
/// (e.g. Rhai) logic.
fn combine_extra(a: &Option<String>, b: &Option<String>) -> Option<String> {
    match (a, b) {
        (None, None) => None,
        (Some(x), None) | (None, Some(x)) => Some(x.clone()),
        (Some(x), Some(y)) if x == y => Some(x.clone()),
        (Some(x), Some(y)) => {
            let mut items: Vec<serde_json::Value> = Vec::new();
            for raw in [x, y] {
                match serde_json::from_str::<serde_json::Value>(raw) {
                    Ok(serde_json::Value::Array(arr)) => items.extend(arr),
                    Ok(v) => items.push(v),
                    Err(_) => items.push(serde_json::Value::String(raw.clone())),
                }
            }
            items.sort_by_key(|v| v.to_string());
            items.dedup_by_key(|v| v.to_string());
            // Payloads that only differed in formatting (or in an id
            // `remap_extra_ids` just re-pointed) are one payload, not a list.
            if items.len() == 1 {
                return Some(items[0].to_string());
            }
            Some(serde_json::Value::Array(items).to_string())
        }
    }
}

/// Combine two relations that share the same `(entry_a, entry_b, kind)` into one.
///
/// This is the single seam where duplicate relations are reconciled when entries
/// merge. The current policy is intentionally simple — keep the higher-confidence
/// relation's scalar fields (deterministic tie-break on origin/enabled) and union
/// the two `extra` payloads via [`combine_extra`]. It is **lossy** on the scalar
/// fields of the discarded relation; callers log when they invoke it. Replace
/// this with richer logic (e.g. a user-provided Rhai hook) when needed.
fn combine_relations(
    a: &entry_relation::Model,
    b: &entry_relation::Model,
) -> entry_relation::Model {
    let a_wins = match a.confidence.partial_cmp(&b.confidence) {
        Some(std::cmp::Ordering::Greater) => true,
        Some(std::cmp::Ordering::Less) => false,
        _ => (&a.origin, a.enabled) >= (&b.origin, b.enabled),
    };
    let primary = if a_wins { a } else { b };
    entry_relation::Model {
        entry_a: primary.entry_a,
        entry_b: primary.entry_b,
        kind: primary.kind.clone(),
        confidence: primary.confidence,
        origin: primary.origin.clone(),
        enabled: primary.enabled,
        extra: combine_extra(&a.extra, &b.extra),
    }
}

/// `extra` with its `source_entry`/`derived_entry` ids re-pointed from
/// `loser` to `winner`, so it keeps naming the relation's own endpoints
/// once [`remap_relations`] re-points them. Anything else is left as is.
fn remap_extra_ids(extra: &str, loser: i64, winner: i64) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(extra) else {
        return extra.to_string();
    };
    let objects: Vec<&mut serde_json::Map<String, serde_json::Value>> = match &mut value {
        serde_json::Value::Array(items) => {
            items.iter_mut().filter_map(|v| v.as_object_mut()).collect()
        }
        serde_json::Value::Object(object) => vec![object],
        _ => Vec::new(),
    };
    let mut changed = false;
    for object in objects {
        for key in ["source_entry", "derived_entry"] {
            if object.get(key).and_then(|v| v.as_i64()) == Some(loser) {
                object.insert(key.to_string(), serde_json::json!(winner));
                changed = true;
            }
        }
    }
    if changed {
        value.to_string()
    } else {
        extra.to_string()
    }
}

/// The write half of `MusicDb::set_edition_derivation`, inside `txn`:
/// tombstones every non-provider edition row between the two identities
/// (`originals`/`deriveds` are their members) and upserts the manual
/// `derived_from` row recording the direction.
async fn write_derivation<C: ConnectionTrait>(
    txn: &C,
    (original, originals): (i64, &[i64]),
    (derived, deriveds): (i64, &[i64]),
    transformation: Option<&str>,
) -> Result<(), Error> {
    let mut extra = serde_json::json!({
        "derived_entry": derived,
        "source_entry": original,
    });
    if let Some(t) = transformation.filter(|t| !t.trim().is_empty()) {
        extra["transformation"] = t.trim().into();
    }
    let (a, b) = ordered_pair(original, derived);
    let between = Condition::any()
        .add(
            Condition::all()
                .add(entry_relation::Column::EntryA.is_in(originals.iter().copied()))
                .add(entry_relation::Column::EntryB.is_in(deriveds.iter().copied())),
        )
        .add(
            Condition::all()
                .add(entry_relation::Column::EntryA.is_in(deriveds.iter().copied()))
                .add(entry_relation::Column::EntryB.is_in(originals.iter().copied())),
        );
    entry_relation::Entity::update_many()
        .col_expr(entry_relation::Column::Enabled, false.into())
        .filter(between)
        .filter(entry_relation::Column::Kind.is_in(EDITION_KINDS.iter().copied()))
        .filter(entry_relation::Column::Origin.ne(PROVIDER_ORIGIN))
        .exec(txn)
        .await?;
    entry_relation::Entity::insert(entry_relation::ActiveModel {
        entry_a: Set(a),
        entry_b: Set(b),
        kind: Set(DERIVED_FROM.to_string()),
        confidence: Set(1.0),
        origin: Set("manual".to_string()),
        enabled: Set(true),
        extra: Set(Some(extra.to_string())),
    })
    .on_conflict(
        sea_query::OnConflict::columns([
            entry_relation::Column::EntryA,
            entry_relation::Column::EntryB,
            entry_relation::Column::Kind,
        ])
        .update_columns([
            entry_relation::Column::Confidence,
            entry_relation::Column::Origin,
            entry_relation::Column::Enabled,
            entry_relation::Column::Extra,
        ])
        .to_owned(),
    )
    .exec(txn)
    .await?;
    Ok(())
}

/// Re-point every `entry_relation` row referencing `loser` onto `winner` and keep
/// the table referentially consistent. Endpoint order is normalized
/// (`entry_a < entry_b`). The two lossy steps are made explicit with `warn!`: a
/// relation that becomes `winner ↔ winner` (both endpoints merged into one entry)
/// is **dropped**, and rows that collide on `(entry_a, entry_b, kind)` are
/// **merged** into one via [`combine_relations`]. Winner rows are included so a
/// remapped loser relation merges against any pre-existing winner relation.
async fn remap_relations<C: ConnectionTrait>(
    txn: &C,
    loser: i64,
    winner: i64,
) -> Result<(), Error> {
    use entry_relation::Column as Col;

    let touching = Condition::any()
        .add(Col::EntryA.eq(loser))
        .add(Col::EntryB.eq(loser))
        .add(Col::EntryA.eq(winner))
        .add(Col::EntryB.eq(winner));

    let rows = entry_relation::Entity::find()
        .filter(touching.clone())
        .all(txn)
        .await?;
    if rows.is_empty() {
        return Ok(());
    }

    // Delete the affected rows; the canonicalized survivors are re-inserted.
    entry_relation::Entity::delete_many()
        .filter(touching)
        .exec(txn)
        .await?;

    let mut merged: HashMap<(i64, i64, String), entry_relation::Model> = HashMap::new();
    for mut r in rows {
        if r.entry_a == loser {
            r.entry_a = winner;
        }
        if r.entry_b == loser {
            r.entry_b = winner;
        }
        r.extra = r.extra.map(|extra| remap_extra_ids(&extra, loser, winner));
        if r.entry_a == r.entry_b {
            // Lossy: a relationship that is now internal to a single entry is
            // dropped. Surface it so the loss is never silent.
            warn!(
                entry = r.entry_a,
                kind = %r.kind,
                confidence = r.confidence,
                origin = %r.origin,
                "merge dropped self-relation (both endpoints merged into one entry)"
            );
            continue;
        }
        if r.entry_a > r.entry_b {
            std::mem::swap(&mut r.entry_a, &mut r.entry_b);
        }
        let key = (r.entry_a, r.entry_b, r.kind.clone());
        match merged.remove(&key) {
            Some(existing) => {
                // Lossy: two relations collapse into one. Surface it.
                warn!(
                    entry_a = key.0,
                    entry_b = key.1,
                    kind = %key.2,
                    "merge combined duplicate relations into one (see combine_relations)"
                );
                merged.insert(key, combine_relations(&existing, &r));
            }
            None => {
                merged.insert(key, r);
            }
        }
    }

    for (_, r) in merged {
        entry_relation::Entity::insert(entry_relation::ActiveModel {
            entry_a: Set(r.entry_a),
            entry_b: Set(r.entry_b),
            kind: Set(r.kind),
            confidence: Set(r.confidence),
            origin: Set(r.origin),
            enabled: Set(r.enabled),
            extra: Set(r.extra),
        })
        .exec(txn)
        .await?;
    }

    Ok(())
}

async fn upsert_relation_on<C: ConnectionTrait>(
    db: &C,
    entry_a: i64,
    entry_b: i64,
    kind: &str,
    confidence: f64,
    origin: &str,
    extra: Option<&str>,
) -> Result<(), Error> {
    let (a, b) = ordered_pair(entry_a, entry_b);
    entry_relation::Entity::insert(entry_relation::ActiveModel {
        entry_a: Set(a),
        entry_b: Set(b),
        kind: Set(kind.to_string()),
        confidence: Set(confidence),
        origin: Set(origin.to_string()),
        enabled: Set(true),
        extra: Set(extra.map(str::to_owned)),
    })
    .on_conflict(
        sea_query::OnConflict::columns([
            entry_relation::Column::EntryA,
            entry_relation::Column::EntryB,
            entry_relation::Column::Kind,
        ])
        .update_columns([
            entry_relation::Column::Confidence,
            entry_relation::Column::Origin,
            entry_relation::Column::Enabled,
        ])
        .to_owned(),
    )
    .exec(db)
    .await?;
    Ok(())
}

async fn set_relation_enabled_on<C: ConnectionTrait>(
    db: &C,
    entry_a: i64,
    entry_b: i64,
    kind: &str,
    enabled: bool,
) -> Result<bool, Error> {
    let (a, b) = ordered_pair(entry_a, entry_b);
    let result = entry_relation::Entity::update_many()
        .col_expr(
            entry_relation::Column::Enabled,
            sea_query::Expr::value(enabled),
        )
        .filter(entry_relation::Column::EntryA.eq(a))
        .filter(entry_relation::Column::EntryB.eq(b))
        .filter(entry_relation::Column::Kind.eq(kind))
        .exec(db)
        .await?;
    Ok(result.rows_affected > 0)
}

/// How long a pooled file-database connection may sit unused before it is
/// closed. A connection opens in about a millisecond.
pub const POOL_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

impl MusicDb {
    async fn connect(db_url: &str, max_connections: u32) -> Result<DatabaseConnection, Error> {
        // A `:memory:` database is private per connection, so it must use a
        // single pooled connection or every cursor sees an empty DB.
        let is_memory = db_url.contains(":memory:") || db_url.contains("mode=memory");
        let mut opts = ConnectOptions::new(db_url);
        if is_memory {
            opts.max_connections(1);
        } else {
            // sqlx's bare default (10 connections, 30s acquire timeout) is
            // too small once online soft-dedup is running: its worker thread
            // (see `pipeline::softmatch::match_changed_entries_offloaded`) issues
            // its own bursts of DB reads/writes concurrently with the
            // importer's `buffer_unordered`-driven fan-out, and both compete
            // for the same pool. `httpcache/db.rs` already learned this
            // lesson for its own SQLite pool (`max_connections(32)`, same
            // comment there); apply the same sizing here so a large ingest's
            // dedup pass doesn't starve other pool waiters into a timeout.
            opts.max_connections(max_connections)
                .acquire_timeout(std::time::Duration::from_secs(60))
                // Each pooled connection keeps a worker thread, a page cache
                // and prepared statements. An import opens all 32; close
                // them once unused instead of keeping them for the process.
                .idle_timeout(POOL_IDLE_TIMEOUT);
        }
        // `busy_timeout` tells SQLite how long to wait for the write lock
        // before returning `SQLITE_BUSY` ("database is locked") instead of
        // blocking. Without it, a wider connection pool (above) makes things
        // *worse* under write contention: SQLite only ever allows one
        // writer, so more pooled connections just means more writers racing
        // for that one lock.
        //
        // This MUST go through `map_sqlx_sqlite_opts`, not a `PRAGMA ...`
        // statement run once against the pooled `DatabaseConnection` after
        // connecting: `busy_timeout` (like `journal_mode`/`synchronous`) is a
        // per-*connection* setting, and a statement run against the pool only
        // ever lands on whichever single connection happens to service it.
        // The other 31 connections the pool goes on to open would keep
        // sqlx-sqlite's bare default (`sqlite3_busy_timeout`, 5s) — plausibly
        // *the* cause of the `(code: 5) database is locked` failures this
        // was meant to fix, since it silently didn't apply pool-wide.
        // `map_sqlx_sqlite_opts` instead customizes the template
        // `SqliteConnectOptions` the pool uses to establish every connection.
        opts.map_sqlx_sqlite_opts(|o| {
            use sea_orm::sqlx::sqlite::{SqliteJournalMode, SqliteSynchronous};
            o.journal_mode(SqliteJournalMode::Wal)
                .synchronous(SqliteSynchronous::Normal)
                .busy_timeout(std::time::Duration::from_secs(60))
        });
        Ok(Database::connect(opts).await?)
    }

    /// Open a published player database. Its catalogue is projected on the PC.
    /// Schema sync and ingest migrations would try to turn views into tables.
    pub async fn open_edge(db_url: &str) -> Result<Self, Error> {
        Ok(Self {
            db: Self::connect(db_url, 4).await?,
            write_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    pub async fn new(db_url: &str) -> Result<Self, Error> {
        let db = Self::connect(db_url, 32).await?;
        roots::migrate_folders_to_tags(&db).await?;
        db.get_schema_registry("musiclib_rs::musicdb::*")
            .sync(&db)
            .await?;
        // Pair-keyed tables (entry_alias/contribution/entry_child) have no natural
        // single-column index the entity-model attribute macro can express for a
        // composite lookup, and entry_source.entry_id is looked up far more often
        // than it's written. These indexes let the focused/online dedup path (see
        // pipeline::softmatch::entry_infos_by_ids) fetch exactly the rows it needs
        // instead of scanning full tables into memory.
        sea_orm::ConnectionTrait::execute_unprepared(
            &db,
            "CREATE INDEX IF NOT EXISTS idx_entry_source_entry_id ON entry_source(entry_id);
             CREATE INDEX IF NOT EXISTS idx_entry_alias_pair ON entry_alias(source, identifier);
             CREATE INDEX IF NOT EXISTS idx_contribution_track_pair ON contribution(source, identifier);
             CREATE INDEX IF NOT EXISTS idx_contribution_artist_pair ON contribution(artist_source, artist_identifier);
             CREATE INDEX IF NOT EXISTS idx_entry_child_parent_pair ON entry_child(parent_source, parent_identifier);
             CREATE INDEX IF NOT EXISTS idx_entry_child_child_pair ON entry_child(child_source, child_identifier);
             CREATE INDEX IF NOT EXISTS idx_entry_source_run_id ON entry_source(run_id);
             CREATE INDEX IF NOT EXISTS idx_entry_alias_run_id ON entry_alias(run_id);
             CREATE INDEX IF NOT EXISTS idx_entry_child_run_id ON entry_child(run_id);
             CREATE INDEX IF NOT EXISTS idx_contribution_run_id ON contribution(run_id);
             CREATE INDEX IF NOT EXISTS idx_pair_link_a ON pair_link(source_a, identifier_a);
             CREATE INDEX IF NOT EXISTS idx_pair_link_b ON pair_link(source_b, identifier_b);
             CREATE INDEX IF NOT EXISTS idx_pair_link_asserted ON pair_link(asserted_source, asserted_identifier, via);
             CREATE INDEX IF NOT EXISTS idx_pair_link_run_id ON pair_link(run_id);
             CREATE INDEX IF NOT EXISTS idx_import_run_status ON import_run(status);
             CREATE INDEX IF NOT EXISTS idx_entry_relation_entry_b ON entry_relation(entry_b);
             CREATE UNIQUE INDEX IF NOT EXISTS idx_update_root_pair ON update_root(source, identifier);",
        )
        .await?;
        // Candidate retrieval reads a few thousand block keys per import.
        // A covering (block_key, entry_id) index answers each from index
        // pages alone; the plain block_key index it replaces also read the
        // table row for every member, which on a cold page cache cost a
        // random read each (0.9 s -> 0.14 s for a 44-track import).
        sea_orm::ConnectionTrait::execute_unprepared(
            &db,
            "CREATE INDEX IF NOT EXISTS idx_dedup_block_key_members
                 ON dedup_block_key(block_key, entry_id);
             DROP INDEX IF EXISTS \"idx-dedup_block_key-block_key\";",
        )
        .await?;
        // Full-text index over alias names backing the player's library
        // search. `tokenize='trigram'` indexes overlapping 3-character
        // sequences rather than whitespace-delimited words, so it matches
        // substrings anywhere in a name (like the old `LIKE '%q%'` scan) and
        // works uniformly on CJK aliases that have no word boundaries. It's
        // an external-content table over `entry_alias` (no data duplicated);
        // the triggers keep it in sync as rows are inserted and deleted
        // (entry_alias rows are never updated).
        sea_orm::ConnectionTrait::execute_unprepared(
            &db,
            "CREATE VIRTUAL TABLE IF NOT EXISTS entry_alias_fts USING fts5(
                 name, content='entry_alias', content_rowid='id', tokenize='trigram'
             );
             CREATE TRIGGER IF NOT EXISTS entry_alias_ai AFTER INSERT ON entry_alias BEGIN
                 INSERT INTO entry_alias_fts(rowid, name) VALUES (new.id, new.name);
             END;
             CREATE TRIGGER IF NOT EXISTS entry_alias_ad AFTER DELETE ON entry_alias BEGIN
                 INSERT INTO entry_alias_fts(entry_alias_fts, rowid, name)
                 VALUES ('delete', old.id, old.name);
             END;",
        )
        .await?;
        // Backfill: the trigger above only covers inserts from here on, so on
        // an existing DB (or the first run after this index was added) any
        // pre-existing alias rows still need to be indexed explicitly via a
        // full 'rebuild'. Gated on `PRAGMA user_version` rather than
        // comparing row counts: `entry_alias_fts` is an external-content
        // table, so `COUNT(*)` on it just reflects `entry_alias`'s rowid
        // range regardless of whether those rows were ever actually indexed
        // — it can't tell us whether a rebuild is needed.
        let user_version: i64 = db
            .query_one_raw(Statement::from_string(
                db.get_database_backend(),
                "PRAGMA user_version".to_string(),
            ))
            .await?
            .expect("PRAGMA user_version always returns one row")
            .try_get("", "user_version")?;
        if user_version < 1 {
            sea_orm::ConnectionTrait::execute_unprepared(
                &db,
                "INSERT INTO entry_alias_fts(entry_alias_fts) VALUES('rebuild'); \
                 PRAGMA user_version = 1;",
            )
            .await?;
        }
        if user_version < 2 {
            sea_orm::ConnectionTrait::execute_unprepared(&db, CONTRIBUTION_DEDUP_MIGRATION).await?;
        }
        if user_version < 3 {
            sea_orm::ConnectionTrait::execute_unprepared(&db, ALIAS_DEDUP_MIGRATION).await?;
        }
        if user_version < 4 {
            migrate_stub_fetched_at(&db).await?;
        }
        if user_version < 5 {
            // Jev's verdict cache moved out of the music DB, into the
            // inference cdylib's own TypeSafe response cache (keyed by
            // request, not by entry pair, so its rows don't carry over).
            sea_orm::ConnectionTrait::execute_unprepared(
                &db,
                "DROP TABLE IF EXISTS jev_verdict_cache; PRAGMA user_version = 5;",
            )
            .await?;
        }
        if user_version < 6 {
            // The legacy logistic dedup model's review queue; nothing reads it.
            sea_orm::ConnectionTrait::execute_unprepared(
                &db,
                "DROP TABLE IF EXISTS dedup_suggestion; PRAGMA user_version = 6;",
            )
            .await?;
        }
        if user_version < 7 {
            // Aliases deleted before `entry_alias_ad` existed (rolled-back
            // runs) left stale rows in the index.
            sea_orm::ConnectionTrait::execute_unprepared(
                &db,
                "INSERT INTO entry_alias_fts(entry_alias_fts) VALUES('rebuild'); \
                 PRAGMA user_version = 7;",
            )
            .await?;
        }
        if user_version < 8 {
            // Provider relations left behind by re-fetches that replaced the
            // edges they rested on, before commits removed them too.
            sea_orm::ConnectionTrait::execute_unprepared(
                &db,
                &format!(
                    "DELETE FROM entry_relation WHERE origin = '{PROVIDER_ORIGIN}' \
                     AND {UNSUPPORTED_PROVIDER_RELATIONS}; PRAGMA user_version = 8;"
                ),
            )
            .await?;
        }
        if user_version < 9 {
            // `pair_link` starts empty: complete for a DB with no pairs yet,
            // not for one whose links were never recorded.
            sea_orm::ConnectionTrait::execute_unprepared(
                &db,
                &format!(
                    "INSERT OR IGNORE INTO setting (key, value) VALUES ('{LINKS_COMPLETE}', \
                     CASE WHEN EXISTS (SELECT 1 FROM entry_source) THEN '0' ELSE '1' END); \
                     PRAGMA user_version = 9;"
                ),
            )
            .await?;
        }
        if user_version < 10 {
            // Barriers moved from YAML files into `barrier_group`; these
            // tracked which entries each file touched and its mtime.
            sea_orm::ConnectionTrait::execute_unprepared(
                &db,
                "DROP TABLE IF EXISTS entry_dedup; DROP TABLE IF EXISTS dedup_state; \
                 PRAGMA user_version = 10;",
            )
            .await?;
        }
        if user_version < 11 {
            let txn = begin_write(&db).await?;
            txn.execute_unprepared(NON_ARTIST_CONTRIBUTION_MIGRATION)
                .await?;
            txn.commit().await?;
        }
        if user_version < 12 {
            // Soft-dedup's per-entry fingerprints, replaced by
            // `entry.changed_at`/`softmatch_checked_at`.
            sea_orm::ConnectionTrait::execute_unprepared(
                &db,
                "DROP TABLE IF EXISTS softmatch_check; PRAGMA user_version = 12;",
            )
            .await?;
        }
        // After the migrations: rebuilding `entry_source` (user_version 4)
        // drops its triggers.
        sea_orm::ConnectionTrait::execute_unprepared(&db, ENTRY_CHANGED_TRIGGERS).await?;
        sea_orm::ConnectionTrait::execute_unprepared(&db, &display_groups::schema_sql()).await?;
        sea_orm::ConnectionTrait::execute_unprepared(&db, credits::SCHEMA).await?;
        sea_orm::ConnectionTrait::execute_unprepared(&db, promote::SCHEMA).await?;
        sea_orm::ConnectionTrait::execute_unprepared(&db, description_credits::SCHEMA).await?;
        sea_orm::ConnectionTrait::execute_unprepared(&db, anime::SCHEMA).await?;
        sea_orm::ConnectionTrait::execute_unprepared(&db, artist_links::SCHEMA).await?;
        let mdb = Self {
            db,
            write_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        };
        if user_version < 13 {
            // `display_group` starts empty; fill it once.
            mdb.rebuild_display_groups().await?;
            sea_orm::ConnectionTrait::execute_unprepared(&mdb.db, "PRAGMA user_version = 13;")
                .await?;
        }
        Ok(mdb)
    }

    /// Path of the main database file, or `None` for an in-memory database.
    pub async fn sqlite_path(&self) -> Option<std::path::PathBuf> {
        let rows = self
            .db
            .query_all_raw(Statement::from_string(
                self.db.get_database_backend(),
                "PRAGMA database_list".to_string(),
            ))
            .await
            .ok()?;
        rows.iter()
            .find(|r| r.try_get::<String>("", "name").is_ok_and(|n| n == "main"))
            .and_then(|r| r.try_get::<String>("", "file").ok())
            .filter(|f| !f.is_empty())
            .map(std::path::PathBuf::from)
    }

    /// Look up the entry_id grouping a given (source, identifier) pair, if any.
    pub async fn find_entry_id_by_pair(
        &self,
        source: &str,
        identifier: &str,
    ) -> Result<Option<i64>, Error> {
        Ok(
            entry_source::Entity::find_by_id((source.to_string(), identifier.to_string()))
                .one(&self.db)
                .await?
                .map(|m| m.entry_id),
        )
    }

    /// Every `(source, identifier)` pair belonging to one of `entry_ids`. Used
    /// by the lazy dedup pass to re-import only the entries that contain a
    /// declared barrier anchor.
    pub async fn pairs_by_entry_ids(
        &self,
        entry_ids: &[i64],
    ) -> Result<Vec<(String, String)>, Error> {
        if entry_ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(chunked_id_query(entry_ids, |chunk| {
            entry_source::Entity::find()
                .filter(entry_source::Column::EntryId.is_in(chunk.iter().copied()))
                .all(&self.db)
        })
        .await?
        .into_iter()
        .map(|m| (m.source, m.identifier))
        .collect())
    }

    /// Those of `entry_ids` whose pairs together perform more than one song
    /// (see `merge_songs`): karaoke streams and medleys, including a stream
    /// video merged with per-song MusicBrainz recordings that each link to
    /// it. Such an entry is a container of songs, never an edition of one.
    pub async fn multi_song_entries(&self, entry_ids: &[i64]) -> Result<HashSet<i64>, Error> {
        let rows = chunked_id_query(entry_ids, |chunk| {
            entry_source::Entity::find()
                .filter(entry_source::Column::EntryId.is_in(chunk.iter().copied()))
                .filter(entry_source::Column::TrackExtra.is_not_null())
                .all(&self.db)
        })
        .await?;
        let mut songs_by_entry: HashMap<i64, Vec<Vec<String>>> = HashMap::new();
        for row in rows {
            songs_by_entry
                .entry(row.entry_id)
                .or_default()
                .extend(songs_from_track_extra(row.track_extra.as_deref()));
        }
        Ok(songs_by_entry
            .into_iter()
            .filter(|(_, groups)| merge_songs(groups.clone()).len() > 1)
            .map(|(id, _)| id)
            .collect())
    }

    /// Entry ids with at least one alias containing `query` (case-insensitive
    /// substring match), ranked by `entry_alias_fts`'s bm25 score (best match
    /// first). Backed by the trigram-tokenized FTS index (see `new`), so a
    /// multi-alias entry ranks by its single best-matching alias. Used by the
    /// player's library search endpoint.
    pub async fn search_entry_ids_by_alias(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<i64>, Error> {
        self.search_entry_ids_by_alias_of_type(query, None, limit)
            .await
    }

    /// `search_entry_ids_by_alias`, keeping only entries whose `entry_type`
    /// is `entry_type` when one is given.
    pub async fn search_entry_ids_by_alias_of_type(
        &self,
        query: &str,
        entry_type: Option<&str>,
        limit: usize,
    ) -> Result<Vec<i64>, Error> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        // The trigram tokenizer indexes 3-character sequences, so it can't
        // match anything shorter — fall back to an unranked substring scan
        // rather than silently dropping short queries.
        if trimmed.chars().count() < 3 {
            return self
                .search_entry_ids_by_alias_substring(trimmed, entry_type, limit)
                .await;
        }
        let phrase = format!("\"{}\"", trimmed.replace('"', "\"\""));
        let stmt = Statement::from_sql_and_values(
            self.db.get_database_backend(),
            "SELECT es.entry_id AS entry_id \
             FROM entry_alias_fts \
             JOIN entry_alias ea ON ea.id = entry_alias_fts.rowid \
             JOIN entry_source es ON es.source = ea.source AND es.identifier = ea.identifier \
             JOIN entry e ON e.id = es.entry_id \
             WHERE entry_alias_fts MATCH ? AND NOT ea.demoted \
               AND (?2 IS NULL OR e.entry_type = ?2) \
             GROUP BY es.entry_id \
             ORDER BY MIN(entry_alias_fts.rank) \
             LIMIT ?3",
            [phrase.into(), entry_type.into(), (limit as i64).into()],
        );
        self.db
            .query_all_raw(stmt)
            .await?
            .iter()
            .map(|row| row.try_get::<i64>("", "entry_id").map_err(Error::from))
            .collect()
    }

    /// Plain `LIKE '%query%'` fallback for queries too short for the trigram
    /// FTS index (see `search_entry_ids_by_alias`). Unranked, matching the
    /// original pre-FTS search behavior.
    async fn search_entry_ids_by_alias_substring(
        &self,
        query: &str,
        entry_type: Option<&str>,
        limit: usize,
    ) -> Result<Vec<i64>, Error> {
        let pattern = format!(
            "%{}%",
            query
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let stmt = Statement::from_sql_and_values(
            self.db.get_database_backend(),
            "SELECT DISTINCT es.entry_id AS entry_id \
             FROM entry_alias ea \
             JOIN entry_source es ON es.source = ea.source AND es.identifier = ea.identifier \
             JOIN entry e ON e.id = es.entry_id \
             WHERE ea.name LIKE ? ESCAPE '\\' AND NOT ea.demoted \
               AND (?2 IS NULL OR e.entry_type = ?2) \
             LIMIT ?3",
            [pattern.into(), entry_type.into(), (limit as i64).into()],
        );
        self.db
            .query_all_raw(stmt)
            .await?
            .iter()
            .map(|row| row.try_get::<i64>("", "entry_id").map_err(Error::from))
            .collect()
    }

    /// The main-artist credits to show (`credits.rs`) on each source of each
    /// of `entry_ids`, with the entry they're on, in credit order per source.
    /// Every source
    /// credits the artists separately (MusicBrainz, Spotify and a YouTube
    /// uploader for one track), so callers pick one source's list rather
    /// than merging them. Ignore historical rows that incorrectly target a
    /// track or release instead of an artist.
    pub async fn main_artist_credits(
        &self,
        entry_ids: &[i64],
    ) -> Result<Vec<(i64, MainCredit)>, Error> {
        let stmt = Statement::from_sql_and_values(
            self.db.get_database_backend(),
            "WITH es AS ( \
               SELECT source, identifier, entry_id FROM entry_source \
               WHERE entry_id IN (SELECT value FROM json_each(?)) \
             ), \
             c AS ( \
               SELECT * FROM effective_credit \
               WHERE (source, identifier) IN (SELECT source, identifier FROM es) \
             ) \
             SELECT es.entry_id AS entry_id, \
                    c.source AS source, c.identifier AS identifier, c.role AS role, \
                    artist.entry_id AS artist_entry_id, \
                    json_extract(c.extra, '$.credited_name') AS credited_name, \
                    json_extract(c.extra, '$.joinphrase') AS join_phrase, \
                    c.manual AS manual \
             FROM es JOIN c ON c.source = es.source AND c.identifier = es.identifier \
             JOIN entry_source artist \
               ON artist.source = c.artist_source AND artist.identifier = c.artist_identifier \
             JOIN entry artist_entry ON artist_entry.id = artist.entry_id \
               AND artist_entry.entry_type = 'artist' \
             WHERE c.main_artist \
             ORDER BY c.source, c.identifier, json_extract(c.extra, '$.index'), c.id",
            [serde_json::to_string(entry_ids)
                .expect("ids serialize")
                .into()],
        );
        self.db
            .query_all_raw(stmt)
            .await?
            .iter()
            .map(|row| {
                Ok((
                    row.try_get("", "entry_id")?,
                    MainCredit {
                        source: row.try_get("", "source")?,
                        identifier: row.try_get("", "identifier")?,
                        role: row.try_get("", "role")?,
                        artist_entry_id: row.try_get("", "artist_entry_id")?,
                        credited_name: row.try_get("", "credited_name")?,
                        join_phrase: row.try_get("", "join_phrase")?,
                        manual: row.try_get::<i64>("", "manual")? != 0,
                    },
                ))
            })
            .collect()
    }

    /// `draws` ids drawn uniformly from `[min(entry.id), max(entry.id)]`,
    /// keeping the ones that are tracks, in draw order. Gaps and non-track
    /// ids are simply rejected, so this returns fewer than `draws` (possibly
    /// with repeats) but never scans the `entry` table — the player's
    /// "shuffle the whole library" sampler. No playability filter here:
    /// that needs each entry's (and its soft-linked siblings') sources, a
    /// separate batched lookup the caller already does via `entry_summaries`.
    pub async fn sample_track_entry_ids(&self, draws: usize) -> Result<Vec<i64>, Error> {
        let backend = self.db.get_database_backend();
        let bounds = self
            .db
            .query_one_raw(Statement::from_string(
                backend,
                "SELECT min(id) AS lo, max(id) AS hi FROM entry",
            ))
            .await?;
        let (Some(lo), Some(hi)) = bounds.map_or((None, None), |row| {
            (
                row.try_get::<Option<i64>>("", "lo").ok().flatten(),
                row.try_get::<Option<i64>>("", "hi").ok().flatten(),
            )
        }) else {
            return Ok(Vec::new());
        };
        let drawn: Vec<i64> = (0..draws).map(|_| fastrand::i64(lo..=hi)).collect();
        let tracks: HashSet<i64> = self
            .db
            .query_all_raw(Statement::from_sql_and_values(
                backend,
                "SELECT id FROM entry WHERE entry_type = 'track' AND id IN (SELECT value FROM json_each(?))",
                [serde_json::to_string(&drawn).expect("ids serialize").into()],
            ))
            .await?
            .iter()
            .map(|row| row.try_get::<i64>("", "id"))
            .collect::<Result<_, _>>()?;
        Ok(drawn.into_iter().filter(|id| tracks.contains(id)).collect())
    }

    /// Allocate a fresh `entry` row and return its auto-assigned id.
    pub async fn insert_entry(&self, entry_type: Option<EntryType>) -> Result<i64, Error> {
        let result = entry::Entity::insert(entry::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            entry_type: Set(entry_type_str(entry_type).to_string()),
            ..Default::default()
        })
        .exec(&self.db)
        .await?;
        Ok(result.last_insert_id)
    }

    /// Update the `entry_type` column for an existing entry.
    pub async fn set_entry_type(&self, entry_id: i64, entry_type: EntryType) -> Result<(), Error> {
        entry::Entity::update_many()
            .col_expr(
                entry::Column::EntryType,
                sea_query::Expr::value(entry_type_str(Some(entry_type))),
            )
            .filter(entry::Column::Id.eq(entry_id))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// Re-point every `entry_source` row from `loser` to `winner` and delete the
    /// loser `entry` row. Relations and chosen display names move over too
    /// (the winner's own names, where it has them, stay).
    pub async fn merge_entries(&self, loser: i64, winner: i64) -> Result<(), Error> {
        if loser == winner {
            return Ok(());
        }
        let txn = begin_write(&self.db).await?;

        // Re-point all of the loser's source rows to the winner.
        entry_source::Entity::update_many()
            .col_expr(
                entry_source::Column::EntryId,
                sea_query::Expr::value(winner),
            )
            .filter(entry_source::Column::EntryId.eq(loser))
            .exec(&txn)
            .await?;

        // History must follow newly imported catalog metadata too. Submission
        // payloads already queued for Last.fm remain frozen independently.
        play_event::Entity::update_many()
            .col_expr(play_event::Column::EntryId, sea_query::Expr::value(winner))
            .filter(play_event::Column::EntryId.eq(loser))
            .exec(&txn)
            .await?;

        // Keep entry_relation referentially consistent: the loser entry is about
        // to be deleted, so re-point every relation that referenced it onto the
        // winner, drop the resulting self-relations, and collapse duplicates.
        remap_relations(&txn, loser, winner).await?;

        if let Some(name) = entry_display_name::Entity::find_by_id(loser)
            .one(&txn)
            .await?
        {
            entry_display_name::Entity::delete_by_id(loser)
                .exec(&txn)
                .await?;
            if entry_display_name::Entity::find_by_id(winner)
                .one(&txn)
                .await?
                .is_none()
            {
                entry_display_name::Entity::insert(entry_display_name::ActiveModel {
                    entry_id: Set(winner),
                    name: Set(name.name),
                })
                .exec(&txn)
                .await?;
            }
        }
        let credits = credit_display_name::Entity::find()
            .filter(
                Condition::any()
                    .add(credit_display_name::Column::EntryId.eq(loser))
                    .add(credit_display_name::Column::ArtistEntryId.eq(loser)),
            )
            .all(&txn)
            .await?;
        for c in credits {
            credit_display_name::Entity::delete_by_id((c.entry_id, c.artist_entry_id))
                .exec(&txn)
                .await?;
            let remap = |id: i64| if id == loser { winner } else { id };
            let key = (remap(c.entry_id), remap(c.artist_entry_id));
            if credit_display_name::Entity::find_by_id(key)
                .one(&txn)
                .await?
                .is_none()
            {
                credit_display_name::Entity::insert(credit_display_name::ActiveModel {
                    entry_id: Set(key.0),
                    artist_entry_id: Set(key.1),
                    name: Set(c.name),
                })
                .exec(&txn)
                .await?;
            }
        }
        if let Some(pref) = preferred_edition::Entity::find_by_id(loser)
            .one(&txn)
            .await?
        {
            preferred_edition::Entity::delete_by_id(loser)
                .exec(&txn)
                .await?;
            if preferred_edition::Entity::find_by_id(winner)
                .one(&txn)
                .await?
                .is_none()
            {
                preferred_edition::Entity::insert(preferred_edition::ActiveModel {
                    entry_id: Set(winner),
                    weight: Set(pref.weight),
                })
                .exec(&txn)
                .await?;
            }
        }

        // The winner is reindexed by the next match pass over it.
        dedup_block_key::Entity::delete_many()
            .filter(dedup_block_key::Column::EntryId.eq(loser))
            .exec(&txn)
            .await?;
        entry::Entity::delete_by_id(loser).exec(&txn).await?;

        txn.commit().await?;
        Ok(())
    }

    /// Store identity links, skipping ones already stored. `run_id` tags
    /// new rows, like `upsert_pair`.
    pub async fn insert_links(&self, links: &[LinkRow], run_id: Option<i64>) -> Result<(), Error> {
        const LINK_INSERT_CHUNK: usize = 100;
        for chunk in links.chunks(LINK_INSERT_CHUNK) {
            let models = chunk.iter().map(|row| {
                let ((a, b), by) = (&row.link, &row.asserted_by);
                pair_link::ActiveModel {
                    source_a: Set(a.0.clone()),
                    identifier_a: Set(a.1.clone()),
                    source_b: Set(b.0.clone()),
                    identifier_b: Set(b.1.clone()),
                    asserted_source: Set(by.0.clone()),
                    asserted_identifier: Set(by.1.clone()),
                    via: Set(row.via.to_string()),
                    run_id: Set(run_id),
                }
            });
            pair_link::Entity::insert_many(models)
                .on_conflict_do_nothing()
                .exec(&self.db)
                .await?;
        }
        Ok(())
    }

    /// The stored links of `replaced`'s asserters that it no longer states:
    /// what `commit_import_run` will delete.
    pub async fn stale_links(&self, replaced: &Replacements) -> Result<Vec<LinkRow>, Error> {
        stale_links_on(&self.db, replaced).await
    }

    /// Delete these stored link rows.
    pub async fn delete_links(&self, rows: &[LinkRow]) -> Result<(), Error> {
        delete_links_on(&self.db, rows).await
    }

    /// Every stored link row with both ends among `pairs`.
    pub async fn links_among(&self, pairs: &[(String, String)]) -> Result<Vec<LinkRow>, Error> {
        let wanted: HashSet<&(String, String)> = pairs.iter().collect();
        let rows = chunked_pair_query(pairs, |chunk| {
            pair_link::Entity::find()
                .filter(pair_condition(
                    chunk,
                    pair_link::Column::SourceA,
                    pair_link::Column::IdentifierA,
                ))
                .all(&self.db)
        })
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let b = (r.source_b, r.identifier_b);
                wanted.contains(&b).then(|| LinkRow {
                    link: ((r.source_a, r.identifier_a), b),
                    asserted_by: (r.asserted_source, r.asserted_identifier),
                    via: via_str(&r.via),
                })
            })
            .collect())
    }

    /// Every fetched pair not found deleted upstream, or only those last
    /// fetched before `before` (unix seconds): what `import
    /// --backfill-links` re-imports, and what it failed to.
    pub async fn live_fetched_pairs(
        &self,
        before: Option<i64>,
    ) -> Result<Vec<(String, String)>, Error> {
        // Only the two key columns: this reads every source row, and whole
        // rows carry `track_extra` and ten other columns.
        let mut query = entry_source::Entity::find()
            .select_only()
            .column(entry_source::Column::Source)
            .column(entry_source::Column::Identifier)
            .filter(entry_source::Column::FetchedAt.is_not_null())
            .filter(entry_source::Column::GoneAt.is_null());
        if let Some(before) = before {
            query = query.filter(entry_source::Column::FetchedAt.lt(before));
        }
        Ok(query
            .order_by_asc(entry_source::Column::Source)
            .order_by_asc(entry_source::Column::Identifier)
            .into_tuple::<(String, String)>()
            .all(&self.db)
            .await?)
    }

    /// Every stored barrier, oldest first.
    pub async fn barrier_groups(&self) -> Result<Vec<BarrierGroupRow>, Error> {
        let groups = barrier_group::Entity::find()
            .order_by_asc(barrier_group::Column::Id)
            .all(&self.db)
            .await?;
        let mut members: HashMap<i64, BTreeMap<String, Vec<(String, String)>>> = HashMap::new();
        for m in barrier_member::Entity::find()
            .order_by_asc(barrier_member::Column::Source)
            .order_by_asc(barrier_member::Column::Identifier)
            .all(&self.db)
            .await?
        {
            members
                .entry(m.group_id)
                .or_default()
                .entry(m.anchor)
                .or_default()
                .push((m.source, m.identifier));
        }
        Ok(groups
            .into_iter()
            .map(|g| BarrierGroupRow {
                anchors: members.remove(&g.id).unwrap_or_default(),
                id: g.id,
                name: g.name,
                origin: g.origin,
                created_at: g.created_at,
            })
            .collect())
    }

    /// Store a barrier and return its id. A pair listed under two anchors
    /// keeps the last.
    pub async fn insert_barrier_group(
        &self,
        name: &str,
        origin: &str,
        anchors: &BTreeMap<String, Vec<(String, String)>>,
    ) -> Result<i64, Error> {
        let txn = begin_write(&self.db).await?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let id = barrier_group::Entity::insert(barrier_group::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            name: Set(name.to_string()),
            origin: Set(origin.to_string()),
            created_at: Set(now),
        })
        .exec(&txn)
        .await?
        .last_insert_id;
        let mut seen: HashMap<&(String, String), &str> = HashMap::new();
        for (anchor, pairs) in anchors {
            for pair in pairs {
                seen.insert(pair, anchor);
            }
        }
        let rows: Vec<barrier_member::ActiveModel> = seen
            .into_iter()
            .map(
                |((source, identifier), anchor)| barrier_member::ActiveModel {
                    group_id: Set(id),
                    source: Set(source.clone()),
                    identifier: Set(identifier.clone()),
                    anchor: Set(anchor.to_string()),
                },
            )
            .collect();
        for chunk in rows.chunks(200) {
            barrier_member::Entity::insert_many(chunk.to_vec())
                .exec(&txn)
                .await?;
        }
        txn.commit().await?;
        Ok(id)
    }

    /// Delete a barrier, returning what it was.
    pub async fn delete_barrier_group(&self, id: i64) -> Result<Option<BarrierGroupRow>, Error> {
        let Some(row) = self
            .barrier_groups()
            .await?
            .into_iter()
            .find(|g| g.id == id)
        else {
            return Ok(None);
        };
        let txn = begin_write(&self.db).await?;
        barrier_member::Entity::delete_many()
            .filter(barrier_member::Column::GroupId.eq(id))
            .exec(&txn)
            .await?;
        barrier_group::Entity::delete_by_id(id).exec(&txn).await?;
        txn.commit().await?;
        Ok(Some(row))
    }

    /// A `setting` value, if set.
    pub async fn setting(&self, key: &str) -> Result<Option<String>, Error> {
        Ok(setting::Entity::find_by_id(key.to_string())
            .one(&self.db)
            .await?
            .map(|m| m.value))
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> Result<(), Error> {
        setting::Entity::insert(setting::ActiveModel {
            key: Set(key.to_string()),
            value: Set(value.to_string()),
        })
        .on_conflict(
            sea_query::OnConflict::column(setting::Column::Key)
                .update_column(setting::Column::Value)
                .to_owned(),
        )
        .exec(&self.db)
        .await?;
        Ok(())
    }

    /// Give `to` the entry type `from` has.
    pub async fn copy_entry_type(&self, from: i64, to: i64) -> Result<(), Error> {
        self.db
            .execute_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "UPDATE entry SET entry_type = (SELECT entry_type FROM entry WHERE id = ?) \
                 WHERE id = ?",
                [from.into(), to.into()],
            ))
            .await?;
        Ok(())
    }

    /// Re-point a single existing pair to a different entry. Used by the
    /// importer's split path to move a stub pair (no fresh metadata) off a
    /// contaminated entry; `upsert_pair` already re-points pairs that do carry
    /// fresh metadata. No-op if the pair row doesn't exist.
    pub async fn set_pair_entry(
        &self,
        source: &str,
        identifier: &str,
        entry_id: i64,
    ) -> Result<(), Error> {
        entry_source::Entity::update_many()
            .col_expr(
                entry_source::Column::EntryId,
                sea_query::Expr::value(entry_id),
            )
            .filter(entry_source::Column::Source.eq(source))
            .filter(entry_source::Column::Identifier.eq(identifier))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// Delete `entry` rows no longer referenced by any `entry_source` row — e.g.
    /// an entry emptied when a split moved all its pairs elsewhere. Idempotent.
    pub async fn delete_orphan_entries(&self) -> Result<(), Error> {
        let referenced = sea_query::Query::select()
            .distinct()
            .column(entry_source::Column::EntryId)
            .from(entry_source::Entity)
            .to_owned();
        let orphans: Vec<i64> = entry::Entity::find()
            .select_only()
            .column(entry::Column::Id)
            .filter(entry::Column::Id.not_in_subquery(referenced.clone()))
            .into_tuple()
            .all(&self.db)
            .await?;
        for ids in orphans.chunks(500) {
            dedup_block_key::Entity::delete_many()
                .filter(dedup_block_key::Column::EntryId.is_in(ids.iter().copied()))
                .exec(&self.db)
                .await?;
        }
        entry::Entity::delete_many()
            .filter(entry::Column::Id.not_in_subquery(referenced.clone()))
            .exec(&self.db)
            .await?;
        entry_display_name::Entity::delete_many()
            .filter(entry_display_name::Column::EntryId.not_in_subquery(referenced.clone()))
            .exec(&self.db)
            .await?;
        preferred_edition::Entity::delete_many()
            .filter(preferred_edition::Column::EntryId.not_in_subquery(referenced.clone()))
            .exec(&self.db)
            .await?;
        credit_display_name::Entity::delete_many()
            .filter(
                Condition::any()
                    .add(credit_display_name::Column::EntryId.not_in_subquery(referenced.clone()))
                    .add(credit_display_name::Column::ArtistEntryId.not_in_subquery(referenced)),
            )
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// Start a new import run and return its id. `pipeline::ingest::ingest_entry`
    /// calls this once per ingest, threads the id through every write
    /// `pipeline::flush::flush` makes during the run, and calls
    /// `commit_import_run` once the run finishes successfully. See
    /// `import_run`'s module doc for why this makes periodic flushing safe to
    /// interrupt.
    pub async fn start_import_run(&self) -> Result<i64, Error> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let result = import_run::Entity::insert(import_run::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            started_at: Set(now),
            status: Set("pending".to_string()),
            pid: Set(std::process::id() as i64),
        })
        .exec(&self.db)
        .await?;
        Ok(result.last_insert_id)
    }

    /// Mark a run as finished successfully. Its tagged rows are left as-is
    /// (`run_id` doubles as provenance of which run brought in which data)
    /// but the run is no longer eligible for `recover_pending_import_runs`.
    ///
    /// `replaced.parents` lists parents this run fetched completely, with the
    /// edges each one has now. Any older `entry_child`/`contribution` row
    /// under such a parent that isn't in its current set (a track dropped
    /// from an album, a removed credit) is deleted in the same transaction as
    /// the status update. `replaced.aliases` does the same for the aliases of
    /// every fetched pair (a renamed or deleted alias), and provider
    /// cover/remix/arrangement relations go once no child edge between
    /// their two entries is left (see `UNSUPPORTED_PROVIDER_RELATIONS`).
    /// Pairs in
    /// `replaced.gone` get `gone_at` set unless the run also fetched them.
    /// Identity links in `pair_link` are replaced per asserting pair (see
    /// `Replacements::links`). Doing it here rather than at flush time keeps rollback
    /// correct: a run that fails or crashes never got to delete anything.
    pub async fn commit_import_run(
        &self,
        run_id: i64,
        replaced: &Replacements,
    ) -> Result<(), Error> {
        let txn = begin_write(&self.db).await?;
        let (mut stale_children, mut stale_contributions) = (0usize, 0usize);
        let mut lost_children: Vec<i64> = Vec::new();
        let parents: Vec<(String, String)> = replaced.parents.keys().cloned().collect();
        let mut children_of: HashMap<(String, String), Vec<entry_child::Model>> = HashMap::new();
        for row in batch::find_by_pairs::<entry_child::Entity, _>(
            &txn,
            &parents,
            entry_child::Column::ParentSource,
            entry_child::Column::ParentIdentifier,
        )
        .await?
        {
            children_of
                .entry((row.parent_source.clone(), row.parent_identifier.clone()))
                .or_default()
                .push(row);
        }
        let mut credits_of: HashMap<(String, String), Vec<contribution::Model>> = HashMap::new();
        for row in batch::find_by_pairs::<contribution::Entity, _>(
            &txn,
            &parents,
            contribution::Column::Source,
            contribution::Column::Identifier,
        )
        .await?
        {
            credits_of
                .entry((row.source.clone(), row.identifier.clone()))
                .or_default()
                .push(row);
        }
        let mut stale_credit_ids: Vec<i64> = Vec::new();
        for ((source, identifier), current) in &replaced.parents {
            let key = (source.clone(), identifier.clone());
            for row in children_of.remove(&key).unwrap_or_default() {
                if current
                    .children
                    .contains(&(row.child_source.clone(), row.child_identifier.clone()))
                {
                    continue;
                }
                entry_child::Entity::delete_many()
                    .filter(entry_child::Column::ParentSource.eq(source.as_str()))
                    .filter(entry_child::Column::ParentIdentifier.eq(identifier.as_str()))
                    .filter(entry_child::Column::ChildSource.eq(row.child_source))
                    .filter(entry_child::Column::ChildIdentifier.eq(row.child_identifier))
                    .exec(&txn)
                    .await?;
                stale_children += 1;
                if let Some(parent) =
                    entry_source::Entity::find_by_id((source.clone(), identifier.clone()))
                        .one(&txn)
                        .await?
                {
                    lost_children.push(parent.entry_id);
                }
            }

            stale_credit_ids.extend(
                credits_of
                    .remove(&key)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|c| {
                        let key: ContributionKey = (
                            (c.artist_source.clone(), c.artist_identifier.clone()),
                            c.role.clone(),
                            c.main_artist,
                            c.extra.clone().unwrap_or_else(|| "null".to_string()),
                        );
                        !current.contributions.contains(&key)
                    })
                    .map(|c| c.id),
            );
        }
        stale_contributions += stale_credit_ids.len();
        for chunk in stale_credit_ids.chunks(ID_QUERY_CHUNK) {
            contribution::Entity::delete_many()
                .filter(contribution::Column::Id.is_in(chunk.iter().copied()))
                .exec(&txn)
                .await?;
        }

        // A provider cover/remix/arrangement relation rests on a child edge
        // from a derived pair to its original (`pipeline::flush` step 10b).
        // Drop the ones whose last such edge between the two entries just
        // went with a re-fetch.
        lost_children.sort_unstable();
        lost_children.dedup();
        let mut stale_relations = 0u64;
        for chunk in lost_children.chunks(ID_QUERY_CHUNK) {
            let ids = chunk
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            stale_relations += txn
                .execute_raw(Statement::from_sql_and_values(
                    txn.get_database_backend(),
                    format!(
                        "DELETE FROM entry_relation \
                         WHERE origin = ? AND (entry_a IN ({ids}) OR entry_b IN ({ids})) \
                           AND {UNSUPPORTED_PROVIDER_RELATIONS}"
                    ),
                    [PROVIDER_ORIGIN.into()],
                ))
                .await?
                .rows_affected();
        }

        let stale_links = stale_links_on(&txn, replaced).await?;
        delete_links_on(&txn, &stale_links).await?;

        // A fetch that reported no aliases says nothing about them.
        let renamed: Vec<(String, String)> = replaced
            .aliases
            .iter()
            .filter(|(_, current)| !current.is_empty())
            .map(|(pair, _)| pair.clone())
            .collect();
        let stale_alias_ids: Vec<i64> = batch::find_by_pairs::<entry_alias::Entity, _>(
            &txn,
            &renamed,
            entry_alias::Column::Source,
            entry_alias::Column::Identifier,
        )
        .await?
        .into_iter()
        .filter(|a| {
            !replaced.aliases[&(a.source.clone(), a.identifier.clone())].contains(&alias_key(
                &a.name,
                a.locale.as_deref(),
                a.extra.as_deref().unwrap_or("null"),
                a.primary,
                a.demoted,
            ))
        })
        .map(|a| a.id)
        .collect();
        let stale_aliases = stale_alias_ids.len();
        for chunk in stale_alias_ids.chunks(ID_QUERY_CHUNK) {
            entry_alias::Entity::delete_many()
                .filter(entry_alias::Column::Id.is_in(chunk.iter().copied()))
                .exec(&txn)
                .await?;
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let mut gone = 0u64;
        for (source, identifier) in &replaced.gone {
            if replaced
                .aliases
                .contains_key(&(source.clone(), identifier.clone()))
            {
                continue;
            }
            gone += entry_source::Entity::update_many()
                .col_expr(entry_source::Column::GoneAt, sea_query::Expr::value(now))
                .filter(entry_source::Column::Source.eq(source.as_str()))
                .filter(entry_source::Column::Identifier.eq(identifier.as_str()))
                .filter(entry_source::Column::GoneAt.is_null())
                .exec(&txn)
                .await?
                .rows_affected;
        }
        import_run::Entity::update_many()
            .col_expr(
                import_run::Column::Status,
                sea_query::Expr::value("committed"),
            )
            .filter(import_run::Column::Id.eq(run_id))
            .exec(&txn)
            .await?;
        txn.commit().await?;
        if stale_children + stale_contributions + stale_aliases > 0 {
            tracing::info!(
                "run {run_id}: removed {stale_children} stale child edge(s), \
                 {stale_contributions} stale contribution(s) and {stale_aliases} stale \
                 alias(es) under {} re-fetched pair(s)",
                replaced.parents.len().max(replaced.aliases.len())
            );
        }
        if !stale_links.is_empty() {
            tracing::info!(
                "run {run_id}: removed {} identity link(s) no longer stated",
                stale_links.len()
            );
        }
        if stale_relations > 0 {
            tracing::info!(
                "run {run_id}: removed {stale_relations} provider relation(s) no longer listed"
            );
        }
        if gone > 0 {
            tracing::info!("run {run_id}: marked {gone} pair(s) deleted upstream");
        }
        Ok(())
    }

    /// Explicitly abandon a run: purge everything it wrote and mark it
    /// "rolled_back". Called by `pipeline::ingest::ingest_entry` from its own
    /// error path, so an ordinary (non-crash) failure -- a fetch erroring
    /// out, a flush failing -- is cleaned up immediately rather than waiting
    /// for a future process restart to notice a still-"pending" row.
    pub async fn rollback_import_run(&self, run_id: i64) -> Result<(), Error> {
        self.purge_run_rows(run_id).await
    }

    /// Find every run still marked "pending" whose recorded pid is no longer
    /// alive, and purge everything it wrote: every
    /// `entry_source`/`entry_alias`/`entry_child`/`contribution` row tagged
    /// with its id, then any `entry` row left with no remaining source. A
    /// completed run is always marked "committed" before its process exits,
    /// and a failed-but-not-crashed run is cleaned up immediately by
    /// `rollback_import_run`, so a "pending" row with a dead pid at startup
    /// can only mean the process that owned it was killed (OOM, power loss)
    /// before either of those could run. The pid check is what keeps this
    /// safe to call when another process is legitimately still importing
    /// against the same DB file right now -- its still-alive pid means its
    /// run is left untouched. Call once at each binary's startup, before any
    /// new ingest work. Returns the ids that were purged, for logging.
    pub async fn recover_pending_import_runs(&self) -> Result<Vec<i64>, Error> {
        let pending: Vec<(i64, i64)> = import_run::Entity::find()
            .filter(import_run::Column::Status.eq("pending"))
            .all(&self.db)
            .await?
            .into_iter()
            .map(|m| (m.id, m.pid))
            .collect();
        let mut purged = Vec::new();
        for (run_id, pid) in pending {
            if pid_is_alive(pid) {
                continue;
            }
            self.purge_run_rows(run_id).await?;
            purged.push(run_id);
        }
        Ok(purged)
    }

    /// Shared by `rollback_import_run` and `recover_pending_import_runs`:
    /// delete every row tagged with `run_id` across the four pair-keyed
    /// tables, GC any `entry` row left empty, and mark the run
    /// "rolled_back". Safe unconditionally because a still-pending run only
    /// ever creates brand-new rows -- see the `import_run` module doc.
    async fn purge_run_rows(&self, run_id: i64) -> Result<(), Error> {
        entry_source::Entity::delete_many()
            .filter(entry_source::Column::RunId.eq(run_id))
            .exec(&self.db)
            .await?;
        entry_alias::Entity::delete_many()
            .filter(entry_alias::Column::RunId.eq(run_id))
            .exec(&self.db)
            .await?;
        entry_child::Entity::delete_many()
            .filter(entry_child::Column::RunId.eq(run_id))
            .exec(&self.db)
            .await?;
        contribution::Entity::delete_many()
            .filter(contribution::Column::RunId.eq(run_id))
            .exec(&self.db)
            .await?;
        pair_image::Entity::delete_many()
            .filter(pair_image::Column::RunId.eq(run_id))
            .exec(&self.db)
            .await?;
        pair_link::Entity::delete_many()
            .filter(pair_link::Column::RunId.eq(run_id))
            .exec(&self.db)
            .await?;
        self.delete_orphan_entries().await?;
        import_run::Entity::update_many()
            .col_expr(
                import_run::Column::Status,
                sea_query::Expr::value("rolled_back"),
            )
            .filter(import_run::Column::Id.eq(run_id))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// Insert or update the metadata row for a pair. Updates every metadata
    /// column on conflict — the importer is the only writer and its final
    /// observation wins.
    /// `run_id` tags the row if this call performs an INSERT; on a conflict
    /// (the row already exists) it is deliberately left out of the update, so
    /// re-touching a pair from a different run never reassigns its
    /// provenance or makes it eligible for that other run's crash-recovery
    /// purge (`recover_pending_import_runs`).
    pub async fn upsert_pair(
        &self,
        source: &str,
        identifier: &str,
        entry_id: i64,
        release_date: Option<&str>,
        specific_data: &EntrySpecificData,
        run_id: Option<i64>,
    ) -> Result<(), Error> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let PairColumns {
            duration_ms,
            duration_ms_all,
            track_extra,
            release_type,
            num_discs,
            num_tracks,
            primary_type,
        } = PairColumns::of(specific_data);

        entry_source::Entity::insert(entry_source::ActiveModel {
            source: Set(source.to_string()),
            identifier: Set(identifier.to_string()),
            entry_id: Set(entry_id),
            release_date: Set(release_date.map(|s| s.to_string())),
            fetched_at: Set(Some(now)),
            gone_at: Set(None),
            duration_ms: Set(duration_ms),
            duration_ms_all: Set(duration_ms_all),
            track_extra: Set(track_extra),
            release_type: Set(release_type),
            num_discs: Set(num_discs),
            num_tracks: Set(num_tracks),
            primary_type: Set(primary_type),
            run_id: Set(run_id),
        })
        .on_conflict(
            sea_query::OnConflict::columns([
                entry_source::Column::Source,
                entry_source::Column::Identifier,
            ])
            .update_columns([
                entry_source::Column::EntryId,
                entry_source::Column::ReleaseDate,
                entry_source::Column::FetchedAt,
                entry_source::Column::GoneAt,
                entry_source::Column::DurationMs,
                entry_source::Column::DurationMsAll,
                entry_source::Column::TrackExtra,
                entry_source::Column::ReleaseType,
                entry_source::Column::NumDiscs,
                entry_source::Column::NumTracks,
                entry_source::Column::PrimaryType,
                // RunId intentionally omitted -- see the doc comment above.
            ])
            .to_owned(),
        )
        .exec(&self.db)
        .await?;
        Ok(())
    }

    /// Insert a stub row for a pair we never fetched but which is referenced by
    /// an is_rel / has_rel / contribution, binding it to its assigned
    /// `entry_id` so equivalence-class queries see it. `fetched_at` is NULL
    /// (that's what marks a stub); `duration_ms` comes from the parent's
    /// listing when it had one.
    ///
    /// On conflict the existing row is kept, so a stub never overwrites a
    /// fetched row or moves a pair to another entry (`set_pair_entry` does
    /// that). The one exception: an existing *stub* row with no duration yet
    /// takes this one, so stubs written before listings carried durations
    /// fill in as they're seen again.
    pub async fn upsert_stub_pair(
        &self,
        source: &str,
        identifier: &str,
        entry_id: i64,
        duration_ms: Option<i64>,
        run_id: Option<i64>,
    ) -> Result<(), Error> {
        let stmt = Statement::from_sql_and_values(
            self.db.get_database_backend(),
            "INSERT INTO entry_source (source, identifier, entry_id, fetched_at, duration_ms, run_id) \
             VALUES (?, ?, ?, NULL, ?, ?) \
             ON CONFLICT (source, identifier) DO UPDATE \
             SET duration_ms = excluded.duration_ms \
             WHERE entry_source.fetched_at IS NULL \
               AND entry_source.duration_ms IS NULL \
               AND excluded.duration_ms IS NOT NULL",
            [
                source.into(),
                identifier.into(),
                entry_id.into(),
                duration_ms.into(),
                run_id.into(),
            ],
        );
        self.db.execute_raw(stmt).await?;
        Ok(())
    }

    /// Store `image` as the pair's picture, unless the pair already has one
    /// from a higher `origin` (a `listing` image never replaces a `fetch`
    /// one). `run_id` tags the row on INSERT only, like `upsert_pair`.
    pub async fn set_pair_image(
        &self,
        source: &str,
        identifier: &str,
        image: &crate::providers::types::Image,
        origin: ImageOrigin,
        run_id: Option<i64>,
    ) -> Result<(), Error> {
        let stmt = Statement::from_sql_and_values(
            self.db.get_database_backend(),
            "INSERT INTO pair_image (source, identifier, url, width, height, origin, run_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (source, identifier) DO UPDATE \
             SET url = excluded.url, width = excluded.width, height = excluded.height, \
                 origin = excluded.origin \
             WHERE excluded.origin = 'fetch' OR pair_image.origin = 'listing'",
            [
                source.into(),
                identifier.into(),
                image.url.as_str().into(),
                image.width.map(|w| w as i32).into(),
                image.height.map(|h| h as i32).into(),
                origin.as_str().into(),
                run_id.into(),
            ],
        );
        self.db.execute_raw(stmt).await?;
        Ok(())
    }

    /// Records what the provider says about who can see the pair, leaving
    /// the user's own call (`set_manual_privacy`) as it is.
    pub async fn set_provider_privacy(
        &self,
        source: &str,
        identifier: &str,
        privacy: Privacy,
    ) -> Result<(), Error> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        pair_privacy::Entity::insert(pair_privacy::ActiveModel {
            source: Set(source.to_owned()),
            identifier: Set(identifier.to_owned()),
            provider: Set(Some(privacy.as_str().to_owned())),
            manual: Set(None),
            checked_at: Set(Some(now)),
        })
        .on_conflict(
            sea_query::OnConflict::columns([
                pair_privacy::Column::Source,
                pair_privacy::Column::Identifier,
            ])
            .update_columns([
                pair_privacy::Column::Provider,
                pair_privacy::Column::CheckedAt,
            ])
            .to_owned(),
        )
        .exec(&self.db)
        .await?;
        Ok(())
    }

    /// Sets the user's own call on who can see the pair, overriding the
    /// provider's; `None` goes back to the provider's.
    pub async fn set_manual_privacy(
        &self,
        source: &str,
        identifier: &str,
        privacy: Option<Privacy>,
    ) -> Result<(), Error> {
        pair_privacy::Entity::insert(pair_privacy::ActiveModel {
            source: Set(source.to_owned()),
            identifier: Set(identifier.to_owned()),
            provider: Set(None),
            manual: Set(privacy.map(|p| p.as_str().to_owned())),
            checked_at: Set(None),
        })
        .on_conflict(
            sea_query::OnConflict::columns([
                pair_privacy::Column::Source,
                pair_privacy::Column::Identifier,
            ])
            .update_column(pair_privacy::Column::Manual)
            .to_owned(),
        )
        .exec(&self.db)
        .await?;
        Ok(())
    }

    /// The `pair_privacy` rows of `pairs`; pairs without one are absent.
    pub async fn pair_privacies(
        &self,
        pairs: &[(String, String)],
    ) -> Result<HashMap<(String, String), PairPrivacy>, Error> {
        if pairs.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = chunked_pair_query(pairs, |chunk| {
            pair_privacy::Entity::find()
                .filter(pair_condition(
                    chunk,
                    pair_privacy::Column::Source,
                    pair_privacy::Column::Identifier,
                ))
                .all(&self.db)
        })
        .await?;
        Ok(rows
            .into_iter()
            .map(|m| {
                let privacy = PairPrivacy {
                    provider: m.provider.as_deref().and_then(Privacy::parse),
                    manual: m.manual.as_deref().and_then(Privacy::parse),
                };
                ((m.source, m.identifier), privacy)
            })
            .collect())
    }

    /// The `pair_image` rows of `pairs`.
    pub async fn pair_image_rows(
        &self,
        pairs: &[(String, String)],
    ) -> Result<Vec<PairImageRow>, Error> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        Ok(chunked_pair_query(pairs, |chunk| {
            pair_image::Entity::find()
                .filter(pair_condition(
                    chunk,
                    pair_image::Column::Source,
                    pair_image::Column::Identifier,
                ))
                .all(&self.db)
        })
        .await?
        .into_iter()
        .map(|m| PairImageRow {
            fetched: m.origin == ImageOrigin::Fetch.as_str(),
            source: m.source,
            identifier: m.identifier,
            url: m.url,
            width: m.width,
            height: m.height,
        })
        .collect())
    }

    /// Record the name a parent's listing gave a stub pair, as a non-primary
    /// alias (so a later fetch's own primary alias still wins the title).
    /// Only applies while the pair is still a stub: a fetched pair's names
    /// come from its own record, not from how some listing labelled it.
    pub async fn insert_stub_alias(
        &self,
        source: &str,
        identifier: &str,
        name: &str,
        run_id: Option<i64>,
    ) -> Result<(), Error> {
        let stmt = Statement::from_sql_and_values(
            self.db.get_database_backend(),
            "INSERT INTO entry_alias (source, identifier, name, locale, extra, \"primary\", run_id) \
             SELECT ?, ?, ?, NULL, 'null', 0, ? \
             WHERE EXISTS (SELECT 1 FROM entry_source \
                           WHERE source = ? AND identifier = ? AND fetched_at IS NULL) \
               AND NOT EXISTS (SELECT 1 FROM entry_alias \
                           WHERE source = ? AND identifier = ? AND name = ?)",
            [
                source.into(),
                identifier.into(),
                name.into(),
                run_id.into(),
                source.into(),
                identifier.into(),
                source.into(),
                identifier.into(),
                name.into(),
            ],
        );
        self.db.execute_raw(stmt).await?;
        Ok(())
    }

    /// Insert aliases for a pair, skipping ones it already has.
    /// Chunked: an entity referenced by many children (e.g. an artist credited
    /// on hundreds of tracks) can accumulate an alias list large enough that
    /// one `insert_many` (6 bound variables/row) would exceed SQLite's
    /// bound-parameter limit — see `ID_QUERY_CHUNK`'s doc for the same concern
    /// on the read side.
    pub async fn insert_aliases_for_pair(
        &self,
        source: &str,
        identifier: &str,
        aliases: &[Alias],
        run_id: Option<i64>,
    ) -> Result<(), Error> {
        if aliases.is_empty() {
            return Ok(());
        }
        // Skip aliases the pair already has (a re-import, or a stub's listing
        // name seen once per reference), and repeats within `aliases`. A
        // lookup rather than a UNIQUE index: see `CONTRIBUTION_DEDUP_MIGRATION`.
        let key = alias_key;
        let mut seen: HashSet<AliasKey> = entry_alias::Entity::find()
            .filter(entry_alias::Column::Source.eq(source))
            .filter(entry_alias::Column::Identifier.eq(identifier))
            .all(&self.db)
            .await?
            .into_iter()
            .map(|a| {
                key(
                    &a.name,
                    a.locale.as_deref(),
                    a.extra.as_deref().unwrap_or("null"),
                    a.primary,
                    a.demoted,
                )
            })
            .collect();
        let aliases: Vec<&Alias> = aliases
            .iter()
            .filter(|a| {
                seen.insert(key(
                    &a.name,
                    a.locale.as_deref(),
                    &a.extra.to_string(),
                    a.primary,
                    a.demoted,
                ))
            })
            .collect();
        const ALIAS_INSERT_CHUNK: usize = 150;
        for chunk in aliases.chunks(ALIAS_INSERT_CHUNK) {
            let models: Vec<entry_alias::ActiveModel> = chunk
                .iter()
                .map(|alias| entry_alias::ActiveModel {
                    id: sea_orm::ActiveValue::NotSet,
                    source: Set(source.to_string()),
                    identifier: Set(identifier.to_string()),
                    name: Set(alias.name.clone()),
                    locale: Set(alias.locale.clone()),
                    extra: Set(Some(alias.extra.to_string())),
                    primary: Set(alias.primary),
                    demoted: Set(alias.demoted),
                    run_id: Set(run_id),
                })
                .collect();
            entry_alias::Entity::insert_many(models)
                .exec(&self.db)
                .await?;
        }
        Ok(())
    }

    /// Insert a parent→child edge between two pairs. Idempotent on the
    /// composite PK (parent_pair, child_pair).
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_child_edge(
        &self,
        parent_source: &str,
        parent_identifier: &str,
        child_source: &str,
        child_identifier: &str,
        disc_no: Option<i32>,
        track_no: Option<i32>,
        run_id: Option<i64>,
    ) -> Result<(), Error> {
        ignore_not_inserted(
            entry_child::Entity::insert(entry_child::ActiveModel {
                parent_source: Set(parent_source.to_string()),
                parent_identifier: Set(parent_identifier.to_string()),
                child_source: Set(child_source.to_string()),
                child_identifier: Set(child_identifier.to_string()),
                disc_no: Set(disc_no),
                track_no: Set(track_no),
                run_id: Set(run_id),
            })
            .on_conflict(
                sea_query::OnConflict::columns([
                    entry_child::Column::ParentSource,
                    entry_child::Column::ParentIdentifier,
                    entry_child::Column::ChildSource,
                    entry_child::Column::ChildIdentifier,
                ])
                .do_nothing()
                .to_owned(),
            )
            .exec(&self.db)
            .await,
        )
    }

    /// Insert a contribution attached to a (parent_pair, artist_pair) edge.
    pub async fn insert_contribution(
        &self,
        source: &str,
        identifier: &str,
        artist_source: &str,
        artist_identifier: &str,
        contrib: &Contribution,
        run_id: Option<i64>,
    ) -> Result<(), Error> {
        // Skips an identical existing row (a re-import, or the same edge pushed
        // twice in one run), which keeps its original `run_id`, like
        // `insert_child_edge`. A NOT EXISTS check rather than a UNIQUE index:
        // see `CONTRIBUTION_DEDUP_MIGRATION` for why. Served by
        // `idx_contribution_track_pair`.
        let extra = contrib.extra.to_string();
        let stmt = Statement::from_sql_and_values(
            self.db.get_database_backend(),
            "INSERT INTO contribution \
                 (source, identifier, artist_source, artist_identifier, role, main_artist, extra, run_id) \
             SELECT ?, ?, ?, ?, ?, ?, ?, ? \
             WHERE NOT EXISTS (SELECT 1 FROM contribution \
                 WHERE source = ? AND identifier = ? AND artist_source = ? \
                   AND artist_identifier = ? AND role = ? AND main_artist = ? AND extra = ?)",
            [
                source.into(),
                identifier.into(),
                artist_source.into(),
                artist_identifier.into(),
                contrib.role.clone().into(),
                contrib.main_artist.into(),
                extra.clone().into(),
                run_id.into(),
                source.into(),
                identifier.into(),
                artist_source.into(),
                artist_identifier.into(),
                contrib.role.clone().into(),
                contrib.main_artist.into(),
                extra.into(),
            ],
        );
        self.db.execute_raw(stmt).await?;
        Ok(())
    }

    /// Every entry row (id, entry_type). Used to seed the match candidate set.
    pub async fn all_entry_rows(&self) -> Result<Vec<EntryRow>, Error> {
        Ok(entry::Entity::find()
            .all(&self.db)
            .await?
            .into_iter()
            .map(|m| EntryRow {
                id: m.id,
                entry_type: m.entry_type,
            })
            .collect())
    }

    /// Every entry_source row. Used to build alias / metadata views per entry.
    pub async fn all_source_rows(&self) -> Result<Vec<SourceRow>, Error> {
        Ok(entry_source::Entity::find()
            .all(&self.db)
            .await?
            .into_iter()
            .map(source_row_from_model)
            .collect())
    }

    /// Imported identifiers owned by a provider, excluding unfetched stubs.
    /// Used by the server to watch local files without scanning other providers.
    pub async fn fetched_identifiers_for_source(&self, source: &str) -> Result<Vec<String>, Error> {
        Ok(entry_source::Entity::find()
            .select_only()
            .column(entry_source::Column::Identifier)
            .filter(entry_source::Column::Source.eq(source))
            .filter(entry_source::Column::FetchedAt.is_not_null())
            .order_by_asc(entry_source::Column::Identifier)
            .into_tuple::<String>()
            .all(&self.db)
            .await?)
    }

    /// Every alias row. Used to build the alias list per pair.
    pub async fn all_alias_rows(&self) -> Result<Vec<AliasRow>, Error> {
        Ok(entry_alias::Entity::find()
            .filter(entry_alias::Column::Demoted.eq(false))
            .all(&self.db)
            .await?
            .into_iter()
            .map(|m| AliasRow {
                source: m.source,
                identifier: m.identifier,
                name: m.name,
                locale: m.locale,
                primary_alias: m.primary,
            })
            .collect())
    }

    /// Every contribution row. Used to build credited-artist sets per entry.
    pub async fn all_contrib_rows(&self) -> Result<Vec<ContribRow>, Error> {
        Ok(contribution::Entity::find()
            .all(&self.db)
            .await?
            .into_iter()
            .map(contrib_row_from_model)
            .collect())
    }

    // ── entry_relation ────────────────────────────────────────────────────────

    /// Insert or update a relation between two entries. Enforces `entry_a <
    /// entry_b` so there is exactly one row per unordered pair + kind.
    pub async fn upsert_relation(
        &self,
        entry_a: i64,
        entry_b: i64,
        kind: &str,
        confidence: f64,
        origin: &str,
        extra: Option<&str>,
    ) -> Result<(), Error> {
        // See `write_lock` and `retry_on_busy`: serialize against every other
        // write through this `MusicDb`, with a retry as a defensive fallback.
        let _guard = self.write_lock.lock().await;
        retry_on_busy(|| {
            upsert_relation_on(&self.db, entry_a, entry_b, kind, confidence, origin, extra)
        })
        .await
    }

    /// The highest entry id given out, 0 in an empty library.
    pub async fn max_entry_id(&self) -> Result<i64, Error> {
        Ok(entry::Entity::find()
            .select_only()
            .column(entry::Column::Id)
            .order_by_desc(entry::Column::Id)
            .into_tuple()
            .one(&self.db)
            .await?
            .unwrap_or(0))
    }

    /// Removes one relation row, as though it was never made: for a run that
    /// takes back its own link (`pipeline::topic_import`).
    pub async fn delete_relation(
        &self,
        entry_a: i64,
        entry_b: i64,
        kind: &str,
    ) -> Result<(), Error> {
        let (a, b) = ordered_pair(entry_a, entry_b);
        let _guard = self.write_lock.lock().await;
        retry_on_busy(|| async {
            entry_relation::Entity::delete_by_id((a, b, kind.to_string()))
                .exec(&self.db)
                .await
                .map_err(Error::from)
        })
        .await?;
        Ok(())
    }

    /// Enable or tombstone one exact relation without deleting its provenance.
    /// Returns false when the row did not exist.
    pub async fn set_relation_enabled(
        &self,
        entry_a: i64,
        entry_b: i64,
        kind: &str,
        enabled: bool,
    ) -> Result<bool, Error> {
        set_relation_enabled_on(&self.db, entry_a, entry_b, kind, enabled).await
    }

    /// Project enabled soft-identity assertions into deterministic virtual
    /// components. Cannot-link assertions (`different_identity` and provider
    /// edition relations, see `is_cannot_link`) win; conflicting same-identity
    /// edges are reported rather than silently joining the components.
    pub async fn soft_identity_projection(&self) -> Result<SoftIdentityProjection, Error> {
        self.soft_identity_projection_with_kinds(&[SAME_IDENTITY])
            .await
    }

    /// Every `EDITION_KINDS` relation row, enabled or tombstoned.
    /// Every `EDITION_KINDS` and `DIFFERENT_SONG` relation row, enabled or
    /// tombstoned: what `EditionProjection::build` reads.
    /// In rowid order, which `KnownRelations` depends on (the last learned
    /// parent read wins) and `relation_neighborhood` reproduces.
    pub async fn song_relations(&self) -> Result<Vec<RelationRow>, Error> {
        Ok(entry_relation::Entity::find()
            .filter(
                entry_relation::Column::Kind
                    .is_in(EDITION_KINDS.iter().copied().chain([DIFFERENT_SONG])),
            )
            .order_by(sea_orm::sea_query::Expr::cust("rowid"), sea_orm::Order::Asc)
            .all(&self.db)
            .await?
            .into_iter()
            .map(RelationRow::from)
            .collect())
    }

    /// The relation rows [`soft_identity_projection`] and [`song_relations`]
    /// read, restricted to the part of the relation graph connected to
    /// `seeds`: every entry reachable from a seed through an enabled
    /// identity, `different_song` or edition row (or an entry such a row's
    /// `extra` names), and every row touching one. Identity components and
    /// songs never span two connected parts, and their union order only
    /// compares rows inside one part, so projections built from this agree
    /// with the full ones on every reached entry. Cost scales with the
    /// neighbourhood, not the library.
    ///
    /// [`soft_identity_projection`]: Self::soft_identity_projection
    /// [`song_relations`]: Self::song_relations
    pub async fn relation_neighborhood(
        &self,
        seeds: impl IntoIterator<Item = i64>,
    ) -> Result<RelationNeighborhood, Error> {
        /// Ids per lookup: two `IN` lists of this many, well under SQLite's
        /// parameter limit.
        const BATCH: usize = 500;
        let kinds: Vec<&str> = [SAME_IDENTITY, DIFFERENT_IDENTITY, DIFFERENT_SONG]
            .into_iter()
            .chain(EDITION_KINDS.iter().copied())
            .collect();
        let mut reached: HashSet<i64> = HashSet::new();
        let mut frontier: Vec<i64> = seeds.into_iter().filter(|&id| reached.insert(id)).collect();
        // By rowid: the order a full scan reads them in, which the
        // projections' order-dependent steps (the last learned parent read
        // wins; ties in union order) follow.
        let mut rows: BTreeMap<i64, RelationRow> = BTreeMap::new();
        while !frontier.is_empty() {
            let mut next = Vec::new();
            for batch in frontier.chunks(BATCH) {
                /// rowid, entry_a, entry_b, kind, confidence, origin, enabled, extra.
                type Row = (i64, i64, i64, String, f64, String, bool, Option<String>);
                let found: Vec<Row> = entry_relation::Entity::find()
                    .select_only()
                    .column_as(sea_orm::sea_query::Expr::cust("rowid"), "rowid")
                    .columns([
                        entry_relation::Column::EntryA,
                        entry_relation::Column::EntryB,
                        entry_relation::Column::Kind,
                        entry_relation::Column::Confidence,
                        entry_relation::Column::Origin,
                        entry_relation::Column::Enabled,
                        entry_relation::Column::Extra,
                    ])
                    .filter(entry_relation::Column::Kind.is_in(kinds.iter().copied()))
                    .filter(
                        Condition::any()
                            .add(entry_relation::Column::EntryA.is_in(batch.iter().copied()))
                            .add(entry_relation::Column::EntryB.is_in(batch.iter().copied())),
                    )
                    .into_tuple()
                    .all(&self.db)
                    .await?;
                for (rowid, entry_a, entry_b, kind, confidence, origin, enabled, extra) in found {
                    let row = RelationRow {
                        entry_a,
                        entry_b,
                        kind,
                        confidence,
                        origin,
                        enabled,
                        extra,
                    };
                    if row.enabled {
                        let mut linked = vec![row.entry_a, row.entry_b];
                        if let Some(extra) = row
                            .extra
                            .as_deref()
                            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                        {
                            for object in extra_objects(&extra) {
                                for key in ["derived_entry", "source_entry", "slot_child"] {
                                    linked.extend(object.get(key).and_then(|v| v.as_i64()));
                                }
                            }
                        }
                        next.extend(linked.into_iter().filter(|&id| reached.insert(id)));
                    }
                    rows.insert(rowid, row);
                }
            }
            frontier = next;
        }
        Ok(RelationNeighborhood {
            reached,
            rows: rows.into_values().collect(),
        })
    }

    /// Enabled version relations with one of `entry_ids` at either end.
    pub async fn edition_rows_touching(
        &self,
        entry_ids: &[i64],
    ) -> Result<Vec<RelationRow>, Error> {
        let mut out = Vec::new();
        for batch in entry_ids.chunks(500) {
            let rows = entry_relation::Entity::find()
                .filter(entry_relation::Column::Kind.is_in(EDITION_KINDS.iter().copied()))
                .filter(entry_relation::Column::Enabled.eq(true))
                .filter(
                    Condition::any()
                        .add(entry_relation::Column::EntryA.is_in(batch.iter().copied()))
                        .add(entry_relation::Column::EntryB.is_in(batch.iter().copied())),
                )
                .all(&self.db)
                .await?;
            out.extend(rows.into_iter().map(RelationRow::from));
        }
        Ok(out)
    }

    pub async fn edition_relations(&self) -> Result<Vec<RelationRow>, Error> {
        Ok(entry_relation::Entity::find()
            .filter(entry_relation::Column::Kind.is_in(EDITION_KINDS.iter().copied()))
            .all(&self.db)
            .await?
            .into_iter()
            .map(RelationRow::from)
            .collect())
    }

    /// Like `soft_identity_projection`, but also treats softmatch's own
    /// RELATE output (`entry_relation` rows with kind `"variant"`, written
    /// by `pipeline::softmatch` — see `default_soft_match_config`) as a
    /// same-identity signal, not just a human-confirmed `same_identity` row.
    ///
    /// Deliberately a separate method rather than widening
    /// `soft_identity_projection` itself: that one is also read inside the
    /// scoring pipeline to skip re-scoring pairs it already considers
    /// settled (`are_same` in `score_candidates`), where treating every
    /// heuristic RELATE as permanently confirmed would be the wrong
    /// default. This method is for presentation only — the player unifying
    /// browsing/playback across entries softmatch has already flagged as
    /// likely the same recording, RELATE-tier confidence and all.
    pub async fn soft_identity_projection_for_display(
        &self,
    ) -> Result<SoftIdentityProjection, Error> {
        self.soft_identity_projection_with_kinds(&[SAME_IDENTITY, "variant"])
            .await
    }

    async fn soft_identity_projection_with_kinds(
        &self,
        same_kinds: &[&str],
    ) -> Result<SoftIdentityProjection, Error> {
        // Only the columns the projection reads: whole models (with every
        // `extra` payload) cost most of the load on a large library.
        let entry_ids: Vec<i64> = entry::Entity::find()
            .select_only()
            .column(entry::Column::Id)
            .into_tuple()
            .all(&self.db)
            .await?;
        let mut kind_filter = Condition::any()
            .add(entry_relation::Column::Kind.eq(DIFFERENT_IDENTITY))
            .add(
                Condition::all()
                    .add(entry_relation::Column::Origin.eq(PROVIDER_ORIGIN))
                    .add(entry_relation::Column::Kind.is_in(EDITION_KINDS.iter().copied())),
            );
        for kind in same_kinds {
            kind_filter = kind_filter.add(entry_relation::Column::Kind.eq(*kind));
        }
        let relations = entry_relation::Entity::find()
            .select_only()
            .columns([
                entry_relation::Column::EntryA,
                entry_relation::Column::EntryB,
                entry_relation::Column::Kind,
                entry_relation::Column::Confidence,
                entry_relation::Column::Origin,
            ])
            .filter(entry_relation::Column::Enabled.eq(true))
            .filter(kind_filter)
            .into_tuple::<(i64, i64, String, f64, String)>()
            .all(&self.db)
            .await?
            .into_iter()
            .map(|(entry_a, entry_b, kind, confidence, origin)| RelationRow {
                entry_a,
                entry_b,
                kind,
                confidence,
                origin,
                enabled: true,
                extra: None,
            })
            .collect::<Vec<_>>();
        Ok(build_soft_identity_projection(
            entry_ids, relations, same_kinds,
        ))
    }

    /// Project enabled `EDITION_KINDS` assertions (over the display
    /// soft-identity projection's canonical ids) into edition groups — see
    /// `EditionProjection`. Read-only display data, same "presentation
    /// only" caveat as `soft_identity_projection_for_display`.
    pub async fn edition_projection_for_display(&self) -> Result<EditionProjection, Error> {
        let identity = self.soft_identity_projection_for_display().await?;
        let mut kind_filter = Condition::any();
        for kind in EDITION_KINDS.iter().chain([&DIFFERENT_SONG]) {
            kind_filter = kind_filter.add(entry_relation::Column::Kind.eq(*kind));
        }
        let relations = entry_relation::Entity::find()
            .filter(entry_relation::Column::Enabled.eq(true))
            .filter(kind_filter)
            .all(&self.db)
            .await?
            .into_iter()
            .map(RelationRow::from)
            .collect::<Vec<_>>();
        Ok(build_edition_projection(&identity, relations))
    }

    /// `soft_identity_projection_for_display` + `edition_projection_for_display`
    /// restricted to the relation region reachable from `seeds` — exact for
    /// every entry in that region, since components never interact across
    /// it: the region is closed under every kind either projection reads,
    /// so it holds each seed's whole identity component, edition group and
    /// any cannot-link that could block a union inside them. One recursive
    /// query instead of loading every entry and relation.
    ///
    /// Reads go through `display_projections_around`, which uses the stored
    /// `display_group` rows instead; this walk is its fallback while they
    /// are stale, and what edits use (`edit_song`, `set_edition_derivation`), since
    /// they run right after other writes.
    pub async fn display_projections_region(
        &self,
        seeds: &[i64],
    ) -> Result<(SoftIdentityProjection, EditionProjection), Error> {
        if seeds.is_empty() {
            return Ok(Default::default());
        }
        let relations = region_relations_on(&self.db, seeds).await?;
        Ok(build_display_projections(seeds.iter().copied(), relations))
    }

    /// Append a user/model judgment and atomically update the active soft
    /// identity relation. `Unsure` acts as a retraction and disables both
    /// identity assertions while retaining all feedback rows.
    pub async fn record_identity_feedback(&self, feedback: NewDedupFeedback) -> Result<i64, Error> {
        // See `write_lock` and `retry_on_busy`: serialize against every other
        // write through this `MusicDb`, with a retry as a defensive fallback.
        let _guard = self.write_lock.lock().await;
        retry_on_busy(|| self.record_identity_feedback_once(feedback.clone())).await
    }

    /// The actual read-then-write transaction behind `record_identity_feedback`,
    /// factored out so `retry_on_busy` can re-run it from scratch (fresh
    /// `begin()`, fresh read snapshot) on `SQLITE_BUSY_SNAPSHOT`.
    async fn record_identity_feedback_once(
        &self,
        feedback: NewDedupFeedback,
    ) -> Result<i64, Error> {
        if feedback.entry_a == feedback.entry_b {
            return Err(Error::InvalidInput(
                "identity feedback endpoints must differ".into(),
            ));
        }
        if feedback
            .probability
            .is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            return Err(Error::InvalidInput(
                "identity feedback probability must be in [0, 1]".into(),
            ));
        }
        let (entry_a, entry_b) = ordered_pair(feedback.entry_a, feedback.entry_b);
        let manual = unlinks::is_manual(&feedback.origin);
        // What a person's Link joins: the two sides as they show now.
        let sides = if manual && feedback.judgment == IdentityJudgment::Same {
            let (shown, _) = self.display_projections_region(&[entry_a, entry_b]).await?;
            Some([entry_a, entry_b].map(|id| {
                let members = shown
                    .component_of(id)
                    .and_then(|c| shown.members_by_component.get(&c));
                members
                    .into_iter()
                    .flatten()
                    .copied()
                    .chain([id])
                    .collect::<HashSet<i64>>()
            }))
        } else {
            None
        };
        let txn = begin_write(&self.db).await?;
        let left = entry::Entity::find_by_id(entry_a).one(&txn).await?;
        let right = entry::Entity::find_by_id(entry_b).one(&txn).await?;
        let (Some(left), Some(right)) = (left, right) else {
            return Err(Error::InvalidInput(
                "identity feedback references a missing entry".into(),
            ));
        };
        if left.entry_type != right.entry_type {
            return Err(Error::InvalidInput(format!(
                "identity feedback types differ: {:?} and {:?}",
                left.entry_type, right.entry_type
            )));
        }
        if let Some(previous_id) = feedback.supersedes_id {
            let previous = dedup_feedback::Entity::find_by_id(previous_id)
                .one(&txn)
                .await?
                .ok_or_else(|| Error::InvalidInput("superseded feedback does not exist".into()))?;
            if ordered_pair(previous.entry_a, previous.entry_b) != (entry_a, entry_b) {
                return Err(Error::InvalidInput(
                    "superseded feedback belongs to another pair".into(),
                ));
            }
        }
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let relation_origin = feedback.origin.clone();
        let inserted = dedup_feedback::Entity::insert(dedup_feedback::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            entry_a: Set(entry_a),
            entry_b: Set(entry_b),
            judgment: Set(feedback.judgment.as_str().to_owned()),
            origin: Set(feedback.origin),
            model_version: Set(feedback.model_version),
            probability: Set(feedback.probability),
            candidate_channels: Set(feedback.candidate_channels),
            features: Set(feedback.features),
            evidence: Set(feedback.evidence),
            note: Set(feedback.note),
            supersedes_id: Set(feedback.supersedes_id),
            created_at: Set(now),
        })
        .exec(&txn)
        .await?;
        match feedback.judgment {
            IdentityJudgment::Same => {
                if let Some([a, b]) = &sides {
                    unlinks::lift_blocks_on(&txn, a, b).await?;
                }
                // The matcher never lifts a block; only a person's Link does.
                let blocked = !manual
                    && entry_relation::Entity::find()
                        .filter(entry_relation::Column::EntryA.eq(entry_a))
                        .filter(entry_relation::Column::EntryB.eq(entry_b))
                        .filter(entry_relation::Column::Kind.eq(DIFFERENT_IDENTITY))
                        .filter(entry_relation::Column::Enabled.eq(true))
                        .one(&txn)
                        .await?
                        .is_some();
                if !blocked {
                    upsert_relation_on(
                        &txn,
                        entry_a,
                        entry_b,
                        SAME_IDENTITY,
                        1.0,
                        &relation_origin,
                        None,
                    )
                    .await?;
                    set_relation_enabled_on(&txn, entry_a, entry_b, DIFFERENT_IDENTITY, false)
                        .await?;
                }
            }
            IdentityJudgment::Different => {
                upsert_relation_on(
                    &txn,
                    entry_a,
                    entry_b,
                    DIFFERENT_IDENTITY,
                    1.0,
                    &relation_origin,
                    None,
                )
                .await?;
                set_relation_enabled_on(&txn, entry_a, entry_b, SAME_IDENTITY, false).await?;
                set_relation_enabled_on(&txn, entry_a, entry_b, "variant", false).await?;
                if manual {
                    unlinks::record_unlink_on(&txn, entry_a, entry_b).await?;
                }
            }
            IdentityJudgment::Unsure => {
                // A full retraction: clear every kind of active confirmation
                // between this pair, not just `same_identity`/
                // `different_identity`. Without also clearing `"variant"`
                // (the automatic dedup pipeline's own RELATE output —
                // see `soft_identity_projection_for_display`), a pair linked
                // that way would come back enabled the moment this
                // transaction commits: `Unsure` would have touched two rows
                // that were never enabled to begin with and left the one
                // actually holding the pair together untouched.
                set_relation_enabled_on(&txn, entry_a, entry_b, SAME_IDENTITY, false).await?;
                set_relation_enabled_on(&txn, entry_a, entry_b, DIFFERENT_IDENTITY, false).await?;
                set_relation_enabled_on(&txn, entry_a, entry_b, "variant", false).await?;
            }
        }
        txn.commit().await?;
        Ok(inserted.last_insert_id)
    }

    /// Complete append-only feedback ledger, in insertion order, for history
    /// views and deterministic offline dataset export.
    pub async fn all_dedup_feedback(&self) -> Result<Vec<DedupFeedbackRow>, Error> {
        Ok(dedup_feedback::Entity::find()
            .order_by_asc(dedup_feedback::Column::Id)
            .all(&self.db)
            .await?
            .into_iter()
            .map(DedupFeedbackRow::from)
            .collect())
    }

    /// Every entry_child row. Used by soft-match to compute release-position features.
    pub async fn all_child_rows(&self) -> Result<Vec<ChildRow>, Error> {
        Ok(entry_child::Entity::find()
            .all(&self.db)
            .await?
            .into_iter()
            .map(child_row_from_model)
            .collect())
    }

    // ── Scoped bulk-fetch helpers (focused/online soft-match path) ────────────
    //
    // Counterparts to the `all_*_rows` full-table helpers above, filtered to a
    // caller-supplied id/pair set instead of loading the whole library. Used by
    // `pipeline::softmatch::entry_infos_by_ids` to assemble `EntryInfo` for
    // just the entries a candidate search actually touches.

    /// Entry rows for exactly `ids`. Missing ids are silently omitted (e.g. a
    /// stale embedding-cache row pointing at an entry merged away since).
    pub async fn entry_rows_by_ids(&self, ids: &[i64]) -> Result<Vec<EntryRow>, Error> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(chunked_id_query(ids, |chunk| {
            entry::Entity::find()
                .filter(entry::Column::Id.is_in(chunk.iter().copied()))
                .all(&self.db)
        })
        .await?
        .into_iter()
        .map(|m| EntryRow {
            id: m.id,
            entry_type: m.entry_type,
        })
        .collect())
    }

    /// entry_source rows for exactly `ids` (indexed on entry_id).
    pub async fn source_rows_by_entry_ids(&self, ids: &[i64]) -> Result<Vec<SourceRow>, Error> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(chunked_id_query(ids, |chunk| {
            entry_source::Entity::find()
                .filter(entry_source::Column::EntryId.is_in(chunk.iter().copied()))
                .all(&self.db)
        })
        .await?
        .into_iter()
        .map(source_row_from_model)
        .collect())
    }

    /// `(entry_id, run_id)` of every pair held by `ids`, keyed by pair.
    /// `run_id` is `None` for rows written before import runs were tracked.
    pub async fn pair_run_ids_by_entry_ids(
        &self,
        ids: &[i64],
    ) -> Result<HashMap<(String, String), (i64, Option<i64>)>, Error> {
        Ok(chunked_id_query(ids, |chunk| {
            entry_source::Entity::find()
                .filter(entry_source::Column::EntryId.is_in(chunk.iter().copied()))
                .all(&self.db)
        })
        .await?
        .into_iter()
        .map(|m| ((m.source, m.identifier), (m.entry_id, m.run_id)))
        .collect())
    }

    /// entry_source rows for exactly `pairs` (primary-key lookup).
    pub async fn source_rows_for_pairs(
        &self,
        pairs: &[(String, String)],
    ) -> Result<Vec<SourceRow>, Error> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        Ok(chunked_pair_query(pairs, |chunk| {
            entry_source::Entity::find()
                .filter(pair_condition(
                    chunk,
                    entry_source::Column::Source,
                    entry_source::Column::Identifier,
                ))
                .all(&self.db)
        })
        .await?
        .into_iter()
        .map(source_row_from_model)
        .collect())
    }

    /// entry_alias rows for exactly `pairs` (indexed on (source, identifier)).
    pub async fn alias_rows_for_pairs(
        &self,
        pairs: &[(String, String)],
    ) -> Result<Vec<AliasRow>, Error> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        Ok(chunked_pair_query(pairs, |chunk| {
            entry_alias::Entity::find()
                .filter(pair_condition(
                    chunk,
                    entry_alias::Column::Source,
                    entry_alias::Column::Identifier,
                ))
                .filter(entry_alias::Column::Demoted.eq(false))
                .all(&self.db)
        })
        .await?
        .into_iter()
        .map(|m| AliasRow {
            source: m.source,
            identifier: m.identifier,
            name: m.name,
            locale: m.locale,
            primary_alias: m.primary,
        })
        .collect())
    }

    /// Which of `ids` are still entries (a merge deletes the losing one).
    pub async fn existing_entry_ids(&self, ids: &[i64]) -> Result<HashSet<i64>, Error> {
        let mut found = HashSet::with_capacity(ids.len());
        for chunk in ids.chunks(ID_QUERY_CHUNK) {
            found.extend(
                entry::Entity::find()
                    .filter(entry::Column::Id.is_in(chunk.iter().copied()))
                    .all(&self.db)
                    .await?
                    .into_iter()
                    .map(|m| m.id),
            );
        }
        Ok(found)
    }

    /// The entry holding a pair whose identifier is exactly `identifier`,
    /// under any source (the first source by name when several share it),
    /// returned with that pair's source.
    pub async fn find_entry_by_identifier(
        &self,
        identifier: &str,
    ) -> Result<Option<(String, i64)>, Error> {
        Ok(entry_source::Entity::find()
            .filter(entry_source::Column::Identifier.eq(identifier))
            .order_by_asc(entry_source::Column::Source)
            .one(&self.db)
            .await?
            .map(|m| (m.source, m.entry_id)))
    }

    /// Every pair of `entry_id` (by source, then identifier) with its own
    /// first duration and its aliases in insertion order. The store
    /// protocol's `resolve` exposes these so a client can prefer the pair it
    /// bound over the entry as a whole.
    pub async fn entry_pair_facts(&self, entry_id: i64) -> Result<Vec<PairFacts>, Error> {
        let sources = entry_source::Entity::find()
            .filter(entry_source::Column::EntryId.eq(entry_id))
            .order_by_asc(entry_source::Column::Source)
            .order_by_asc(entry_source::Column::Identifier)
            .all(&self.db)
            .await?;
        let pairs: Vec<(String, String)> = sources
            .iter()
            .map(|s| (s.source.clone(), s.identifier.clone()))
            .collect();
        let mut aliases = chunked_pair_query(&pairs, |chunk| {
            entry_alias::Entity::find()
                .filter(pair_condition(
                    chunk,
                    entry_alias::Column::Source,
                    entry_alias::Column::Identifier,
                ))
                .filter(entry_alias::Column::Demoted.eq(false))
                .all(&self.db)
        })
        .await?;
        aliases.sort_by_key(|a| a.id);
        let mut by_pair: HashMap<(String, String), Vec<PairAlias>> = HashMap::new();
        for a in aliases {
            by_pair
                .entry((a.source, a.identifier))
                .or_default()
                .push(PairAlias {
                    id: a.id,
                    name: a.name,
                    primary: a.primary,
                });
        }
        Ok(sources
            .into_iter()
            .map(|s| PairFacts {
                aliases: by_pair
                    .remove(&(s.source.clone(), s.identifier.clone()))
                    .unwrap_or_default(),
                source: s.source,
                identifier: s.identifier,
                duration_ms: s.duration_ms,
                gone_at: s.gone_at,
            })
            .collect())
    }

    /// Each of `pairs`' own best alias: primary first, then the oldest.
    /// Pairs without any alias are absent.
    /// The display names chosen for any of `entry_ids` (`entry_display_name`).
    pub async fn display_names(&self, entry_ids: &[i64]) -> Result<HashMap<i64, String>, Error> {
        let mut out = HashMap::new();
        for chunk in entry_ids.chunks(500) {
            for m in entry_display_name::Entity::find()
                .filter(entry_display_name::Column::EntryId.is_in(chunk.iter().copied()))
                .all(&self.db)
                .await?
            {
                out.insert(m.entry_id, m.name);
            }
        }
        Ok(out)
    }

    /// Names `entry_id` `name` in place of its aliases, or with `None` goes
    /// back to them. `members` are the other entries sharing its display
    /// title (its soft-identity component); their names are cleared so the
    /// new one is the only one.
    pub async fn set_display_name(
        &self,
        entry_id: i64,
        members: &[i64],
        name: Option<&str>,
    ) -> Result<(), Error> {
        let txn = begin_write(&self.db).await?;
        entry_display_name::Entity::delete_many()
            .filter(
                entry_display_name::Column::EntryId
                    .is_in(members.iter().copied().chain([entry_id])),
            )
            .exec(&txn)
            .await?;
        if let Some(name) = name {
            entry_display_name::Entity::insert(entry_display_name::ActiveModel {
                entry_id: Set(entry_id),
                name: Set(name.to_owned()),
            })
            .exec(&txn)
            .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    /// How artists are credited on any of `entry_ids`
    /// (`credit_display_name`): `(entry_id, artist_entry_id, name)`.
    pub async fn credit_display_names(
        &self,
        entry_ids: &[i64],
    ) -> Result<Vec<(i64, i64, String)>, Error> {
        let mut out = Vec::new();
        for chunk in entry_ids.chunks(500) {
            for m in credit_display_name::Entity::find()
                .filter(credit_display_name::Column::EntryId.is_in(chunk.iter().copied()))
                .all(&self.db)
                .await?
            {
                out.push((m.entry_id, m.artist_entry_id, m.name));
            }
        }
        Ok(out)
    }

    /// Credits `artist_id` as `name` on `entry_id`, or with `None` goes back
    /// to the artist's own name. `entry_members` and `artist_members` are
    /// the soft-identity components of each; any other name for the same
    /// pair of components is cleared.
    pub async fn set_credit_display_name(
        &self,
        entry_id: i64,
        entry_members: &[i64],
        artist_id: i64,
        artist_members: &[i64],
        name: Option<&str>,
    ) -> Result<(), Error> {
        let txn = begin_write(&self.db).await?;
        credit_display_name::Entity::delete_many()
            .filter(
                credit_display_name::Column::EntryId
                    .is_in(entry_members.iter().copied().chain([entry_id])),
            )
            .filter(
                credit_display_name::Column::ArtistEntryId
                    .is_in(artist_members.iter().copied().chain([artist_id])),
            )
            .exec(&txn)
            .await?;
        if let Some(name) = name {
            credit_display_name::Entity::insert(credit_display_name::ActiveModel {
                entry_id: Set(entry_id),
                artist_entry_id: Set(artist_id),
                name: Set(name.to_owned()),
            })
            .exec(&txn)
            .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    /// The preference weights set on any of `entry_ids`
    /// (`preferred_edition`). Entries without a preference are absent.
    pub async fn preferred_edition_weights(
        &self,
        entry_ids: &[i64],
    ) -> Result<HashMap<i64, u32>, Error> {
        let mut out = HashMap::new();
        for chunk in entry_ids.chunks(500) {
            for m in preferred_edition::Entity::find()
                .filter(preferred_edition::Column::EntryId.is_in(chunk.iter().copied()))
                .all(&self.db)
                .await?
            {
                out.insert(m.entry_id, m.weight.clamp(0, u32::MAX as i64) as u32);
            }
        }
        Ok(out)
    }

    /// Prefers edition `entry_id` with `weight`, or with 0 stops preferring
    /// it. `members` are the other entries of its soft-identity component;
    /// their rows are cleared so the new one is the only one.
    pub async fn set_preferred_edition(
        &self,
        entry_id: i64,
        members: &[i64],
        weight: u32,
    ) -> Result<(), Error> {
        let txn = begin_write(&self.db).await?;
        preferred_edition::Entity::delete_many()
            .filter(
                preferred_edition::Column::EntryId.is_in(members.iter().copied().chain([entry_id])),
            )
            .exec(&txn)
            .await?;
        if weight > 0 {
            preferred_edition::Entity::insert(preferred_edition::ActiveModel {
                entry_id: Set(entry_id),
                weight: Set(weight.into()),
            })
            .exec(&txn)
            .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    /// The preference weights set on any of `pairs` (`preferred_source`).
    /// Pairs without a preference are absent.
    pub async fn preferred_source_weights(
        &self,
        pairs: &[(String, String)],
    ) -> Result<HashMap<(String, String), u32>, Error> {
        let wanted: HashSet<&(String, String)> = pairs.iter().collect();
        let mut out = HashMap::new();
        for chunk in pairs.chunks(500) {
            for m in preferred_source::Entity::find()
                .filter(
                    preferred_source::Column::Identifier
                        .is_in(chunk.iter().map(|(_, identifier)| identifier.clone())),
                )
                .all(&self.db)
                .await?
            {
                let pair = (m.source, m.identifier);
                if wanted.contains(&pair) {
                    out.insert(pair, m.weight.clamp(0, u32::MAX as i64) as u32);
                }
            }
        }
        Ok(out)
    }

    /// Prefers playing from `(source, identifier)` with `weight`, or with 0
    /// stops preferring it.
    pub async fn set_preferred_source(
        &self,
        source: &str,
        identifier: &str,
        weight: u32,
    ) -> Result<(), Error> {
        let txn = begin_write(&self.db).await?;
        preferred_source::Entity::delete_by_id((source.to_owned(), identifier.to_owned()))
            .exec(&txn)
            .await?;
        if weight > 0 {
            preferred_source::Entity::insert(preferred_source::ActiveModel {
                source: Set(source.to_owned()),
                identifier: Set(identifier.to_owned()),
                weight: Set(weight.into()),
            })
            .exec(&txn)
            .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    pub async fn pair_titles(
        &self,
        pairs: &[(String, String)],
    ) -> Result<HashMap<(String, String), String>, Error> {
        let mut aliases = chunked_pair_query(pairs, |chunk| {
            entry_alias::Entity::find()
                .filter(pair_condition(
                    chunk,
                    entry_alias::Column::Source,
                    entry_alias::Column::Identifier,
                ))
                .filter(entry_alias::Column::Demoted.eq(false))
                .all(&self.db)
        })
        .await?;
        aliases.sort_by_key(|a| (!a.primary, a.id));
        let mut out = HashMap::new();
        for a in aliases {
            out.entry((a.source, a.identifier)).or_insert(a.name);
        }
        Ok(out)
    }

    /// Provider rows whose *track* pair is one of `pairs` (indexed), without
    /// the user's edits: what the user sees is `credit_rows_for_track_pairs`.
    pub async fn contrib_rows_for_track_pairs(
        &self,
        pairs: &[(String, String)],
    ) -> Result<Vec<ContribRow>, Error> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        Ok(chunked_pair_query(pairs, |chunk| {
            contribution::Entity::find()
                .filter(pair_condition(
                    chunk,
                    contribution::Column::Source,
                    contribution::Column::Identifier,
                ))
                .all(&self.db)
        })
        .await?
        .into_iter()
        .map(contrib_row_from_model)
        .collect())
    }

    /// Provider rows whose *artist* pair is one of `pairs` (indexed), without
    /// the user's edits: what the user sees is `credit_rows_for_artist_pairs`.
    pub async fn contrib_rows_for_artist_pairs(
        &self,
        pairs: &[(String, String)],
    ) -> Result<Vec<ContribRow>, Error> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        Ok(chunked_pair_query(pairs, |chunk| {
            contribution::Entity::find()
                .filter(pair_condition(
                    chunk,
                    contribution::Column::ArtistSource,
                    contribution::Column::ArtistIdentifier,
                ))
                .all(&self.db)
        })
        .await?
        .into_iter()
        .map(contrib_row_from_model)
        .collect())
    }

    /// entry_child rows whose *parent* pair is one of `pairs` (indexed).
    pub async fn child_rows_for_parent_pairs(
        &self,
        pairs: &[(String, String)],
    ) -> Result<Vec<ChildRow>, Error> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        Ok(chunked_pair_query(pairs, |chunk| {
            entry_child::Entity::find()
                .filter(pair_condition(
                    chunk,
                    entry_child::Column::ParentSource,
                    entry_child::Column::ParentIdentifier,
                ))
                .all(&self.db)
        })
        .await?
        .into_iter()
        .map(child_row_from_model)
        .collect())
    }

    /// entry_child rows whose *child* pair is one of `pairs` (indexed).
    pub async fn child_rows_for_child_pairs(
        &self,
        pairs: &[(String, String)],
    ) -> Result<Vec<ChildRow>, Error> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        Ok(chunked_pair_query(pairs, |chunk| {
            entry_child::Entity::find()
                .filter(pair_condition(
                    chunk,
                    entry_child::Column::ChildSource,
                    entry_child::Column::ChildIdentifier,
                ))
                .all(&self.db)
        })
        .await?
        .into_iter()
        .map(child_row_from_model)
        .collect())
    }

    // ── dedup_block_key: persisted candidate-retrieval index ──────────────────

    /// Replace every block-key row for `entry_id` with `keys`. Idempotent and
    /// safe to call again after an entry's aliases/credits/tracklist change —
    /// re-derive the keys and call this again to keep the index current.
    pub async fn replace_block_keys(&self, entry_id: i64, keys: &[String]) -> Result<(), Error> {
        let txn = begin_write(&self.db).await?;
        dedup_block_key::Entity::delete_many()
            .filter(dedup_block_key::Column::EntryId.eq(entry_id))
            .exec(&txn)
            .await?;
        let mut keys = keys.to_vec();
        keys.sort_unstable();
        keys.dedup();
        if !keys.is_empty() {
            dedup_block_key::Entity::insert_many(keys.into_iter().map(|key| {
                dedup_block_key::ActiveModel {
                    entry_id: Set(entry_id),
                    block_key: Set(key),
                }
            }))
            .exec(&txn)
            .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    // ── entry.changed_at / softmatch_checked_at ───────────────────────────────

    /// Entries whose pairs changed since online soft-dedup last started
    /// checking them (or that it never checked).
    pub async fn entries_changed_since_softmatch(&self) -> Result<Vec<i64>, Error> {
        Ok(entry::Entity::find()
            .select_only()
            .column(entry::Column::Id)
            .filter(entry::Column::ChangedAt.is_not_null())
            .filter(
                Condition::any()
                    .add(entry::Column::SoftmatchCheckedAt.is_null())
                    .add(sea_query::Expr::cust("changed_at >= softmatch_checked_at")),
            )
            .into_tuple()
            .all(&self.db)
            .await?)
    }

    /// Records that soft-dedup started checking `ids` at `at` (unix ms).
    pub async fn mark_softmatch_checked(&self, ids: &[i64], at: i64) -> Result<(), Error> {
        let txn = begin_write(&self.db).await?;
        for chunk in ids.chunks(ID_QUERY_CHUNK) {
            entry::Entity::update_many()
                .col_expr(
                    entry::Column::SoftmatchCheckedAt,
                    sea_query::Expr::value(at),
                )
                .filter(entry::Column::Id.is_in(chunk.iter().copied()))
                .exec(&txn)
                .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    /// Entry ids sharing `key`, capped at `limit + 1` rows. The extra row over
    /// `limit` is a signal, not data: the caller (mirroring the in-memory
    /// blocker's `max_block` hub cutoff) treats a block this large as too
    /// generic to be useful and skips it entirely rather than truncating it.
    pub async fn block_key_members(&self, key: &str, limit: usize) -> Result<Vec<i64>, Error> {
        Ok(dedup_block_key::Entity::find()
            .filter(dedup_block_key::Column::BlockKey.eq(key))
            .limit(limit as u64 + 1)
            .all(&self.db)
            .await?
            .into_iter()
            .map(|m| m.entry_id)
            .collect())
    }

    /// Up to `limit` entry ids above `after`, in order, with no
    /// `dedup_block_key` row at all — entries
    /// the focused/online dedup path has never indexed (new library, or one
    /// upgraded from before this index existed). Used by the `dedup` binary's
    /// backfill step to catch the index up in bounded batches; the steady-state
    /// online path never calls this, since it reindexes exactly what it touches.
    pub async fn unindexed_entry_ids(&self, after: i64, limit: usize) -> Result<Vec<i64>, Error> {
        let indexed = sea_query::Query::select()
            .distinct()
            .column(dedup_block_key::Column::EntryId)
            .from(dedup_block_key::Entity)
            .to_owned();
        Ok(entry::Entity::find()
            .filter(entry::Column::Id.not_in_subquery(indexed))
            .filter(entry::Column::Id.gt(after))
            .order_by_asc(entry::Column::Id)
            .limit(limit as u64)
            .all(&self.db)
            .await?
            .into_iter()
            .map(|m| m.id)
            .collect())
    }

    /// Every relation row — enabled *or not* — touching `entry_id` or any
    /// live member of its soft-identity component: the graph view the
    /// player renders and lets a human edit directly, including a link a
    /// plain "Unlink" just downgraded to disabled (still shown, dashed, one
    /// click from being restored) and a `different_identity` hard block
    /// (still shown, distinctly, one click from being softened back). Using
    /// only *enabled* edges among *live* members — the obvious-looking
    /// query — would make a downgraded link disappear outright the moment
    /// it's disabled, since disabling it is exactly what drops the far
    /// endpoint out of the live component in the first place; anchoring on
    /// `entry_id` and querying "touches a live member" rather than "both
    /// endpoints are live members" keeps that endpoint's edge (and the node
    /// itself) visible so it stays undoable.
    pub async fn relations_around(&self, entry_id: i64) -> Result<Vec<RelationRow>, Error> {
        let (projection, _) = self.display_projections_around(&[entry_id]).await?;
        let mut anchors: HashSet<i64> = match projection.component_of(entry_id) {
            Some(component) => projection
                .members_by_component
                .get(&component)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect(),
            None => HashSet::new(),
        };
        anchors.insert(entry_id);

        Ok(entry_relation::Entity::find()
            .filter(
                Condition::any()
                    .add(entry_relation::Column::EntryA.is_in(anchors.iter().copied()))
                    .add(entry_relation::Column::EntryB.is_in(anchors.iter().copied())),
            )
            .all(&self.db)
            .await?
            .into_iter()
            .map(RelationRow::from)
            .collect())
    }

    /// The relations graph the player draws around `entry_id`: every row,
    /// enabled or not, touching any member of its edition group (each
    /// edition's whole soft-identity component, so `relations_around`'s
    /// anchors and more), plus every row between two entries those rows
    /// reach. The second pass is what shows how the neighbors relate to
    /// each other, e.g. that two suggested editions are already an
    /// instrumental and its original.
    pub async fn relation_graph_around(&self, entry_id: i64) -> Result<Vec<RelationRow>, Error> {
        let (identity, editions) = self.display_projections_around(&[entry_id]).await?;
        let canonical = identity.component_of(entry_id).unwrap_or(entry_id);
        let mut anchors: HashSet<i64> = editions
            .members_of(canonical)
            .into_iter()
            .flat_map(|edition| {
                identity
                    .members_by_component
                    .get(&edition)
                    .cloned()
                    .unwrap_or_else(|| vec![edition])
            })
            .collect();
        anchors.insert(entry_id);

        let mut rows: Vec<RelationRow> = entry_relation::Entity::find()
            .filter(
                Condition::any()
                    .add(entry_relation::Column::EntryA.is_in(anchors.iter().copied()))
                    .add(entry_relation::Column::EntryB.is_in(anchors.iter().copied())),
            )
            .all(&self.db)
            .await?
            .into_iter()
            .map(RelationRow::from)
            .collect();
        let nodes: BTreeSet<i64> = anchors
            .iter()
            .copied()
            .chain(rows.iter().flat_map(|r| [r.entry_a, r.entry_b]))
            .collect();
        let mut seen: HashSet<(i64, i64, String)> = rows
            .iter()
            .map(|r| (r.entry_a, r.entry_b, r.kind.clone()))
            .collect();
        let between = entry_relation::Entity::find()
            .filter(entry_relation::Column::EntryA.is_in(nodes.iter().copied()))
            .filter(entry_relation::Column::EntryB.is_in(nodes.iter().copied()))
            .all(&self.db)
            .await?;
        for row in between.into_iter().map(RelationRow::from) {
            if seen.insert((row.entry_a, row.entry_b, row.kind.clone())) {
                rows.push(row);
            }
        }
        Ok(rows)
    }

    /// All enabled relation rows, for reporting.
    pub async fn all_relations(&self) -> Result<Vec<RelationRow>, Error> {
        Ok(entry_relation::Entity::find()
            .all(&self.db)
            .await?
            .into_iter()
            .map(RelationRow::from)
            .collect())
    }

    /// Records, as a manual judgment, that `derived` is an edition of
    /// `original` made by `transformation` (a `version_tokens` marker such as
    /// `"instrumental"` or `"live"`; `None` for an unspecified alternate
    /// version). Upserts the pair's `derived_from` row with that direction,
    /// replacing its `extra`. Every other non-provider edition-kind row
    /// between the two entries' soft-identity components (any member of one
    /// to any member of the other) is tombstoned, since this supersedes them;
    /// provider rows (cover, remix, arrangement) stay, as they never mark a
    /// degenerate edition.
    pub async fn set_edition_derivation(
        &self,
        original: i64,
        derived: i64,
        transformation: Option<&str>,
    ) -> Result<(), Error> {
        if original == derived {
            return Err(Error::InvalidInput(
                "an entry can't be an edition of itself".into(),
            ));
        }
        let (identity, _) = self
            .display_projections_region(&[original, derived])
            .await?;
        let members = |id: i64| {
            let canonical = identity.component_of(id).unwrap_or(id);
            identity
                .members_by_component
                .get(&canonical)
                .cloned()
                .unwrap_or_else(|| vec![id])
        };
        let (originals, deriveds) = (members(original), members(derived));
        if originals.iter().any(|m| deriveds.contains(m)) {
            return Err(Error::InvalidInput(
                "both entries are the same identity, not two editions".into(),
            ));
        }
        let _guard = self.write_lock.lock().await;
        let txn = begin_write(&self.db).await?;
        write_derivation(
            &txn,
            (original, &originals),
            (derived, &deriveds),
            transformation,
        )
        .await?;
        txn.commit().await?;
        Ok(())
    }

    /// Starts a play of `entry_id` at `started_at` (unix seconds), with
    /// nothing heard yet. Returns the play's id.
    pub async fn start_play(&self, entry_id: i64, started_at: i64) -> Result<i64, Error> {
        self.start_play_as(None, entry_id, started_at).await
    }

    /// `start_play`, as row `id` when given (an edge-created play, see
    /// `edge`) rather than the next free one.
    pub async fn start_play_as(
        &self,
        id: Option<i64>,
        entry_id: i64,
        started_at: i64,
    ) -> Result<i64, Error> {
        let _guard = self.write_lock.lock().await;
        let result = play_event::Entity::insert(play_event::ActiveModel {
            id: id.map_or(sea_orm::ActiveValue::NotSet, Set),
            entry_id: Set(entry_id),
            started_at: Set(started_at),
            listened_seconds: Set(0.0),
        })
        .exec(&self.db)
        .await?;
        Ok(result.last_insert_id)
    }

    /// Raises a play's listened time to `listened_seconds`. Never lowers
    /// it, so a late or reordered report can't undo a newer one. Returns
    /// false for an unknown play.
    pub async fn set_play_listened(
        &self,
        play_id: i64,
        listened_seconds: f64,
    ) -> Result<bool, Error> {
        // A play reported for longer than a day is a client bug, not a song.
        if !(0.0..=86_400.0).contains(&listened_seconds) {
            return Err(Error::InvalidInput(format!(
                "listened_seconds out of range: {listened_seconds}"
            )));
        }
        let _guard = self.write_lock.lock().await;
        let result = self
            .db
            .execute_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "UPDATE play_event SET listened_seconds = MAX(listened_seconds, ?) WHERE id = ?",
                [listened_seconds.into(), play_id.into()],
            ))
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Each entry's latest counted play (`MIN_COUNTED_PLAY_SECONDS`) started
    /// at or after `since`: `(entry_id, started_at)`, unix seconds.
    pub async fn last_counted_plays(&self, since: i64) -> Result<Vec<(i64, i64)>, Error> {
        let rows = self
            .db
            .query_all_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "SELECT entry_id, MAX(started_at) AS last FROM play_event
                 WHERE started_at >= ? AND listened_seconds >= ?
                 GROUP BY entry_id",
                [since.into(), MIN_COUNTED_PLAY_SECONDS.into()],
            ))
            .await?;
        rows.iter()
            .map(|row| Ok((row.try_get("", "entry_id")?, row.try_get("", "last")?)))
            .collect()
    }

    /// Every entry's counted plays (`MIN_COUNTED_PLAY_SECONDS`), all time:
    /// `(entry_id, plays)`. Keyed by the entry id each play was recorded on,
    /// which may be any member of its soft-identity component.
    pub async fn counted_plays_by_entry(&self) -> Result<Vec<(i64, i64)>, Error> {
        let rows = self
            .db
            .query_all_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "SELECT entry_id, COUNT(*) AS plays FROM play_event
                 WHERE listened_seconds >= ?
                 GROUP BY entry_id",
                [MIN_COUNTED_PLAY_SECONDS.into()],
            ))
            .await?;
        rows.iter()
            .map(|row| Ok((row.try_get("", "entry_id")?, row.try_get("", "plays")?)))
            .collect()
    }

    /// Counted plays whose listened time has grown past what was last
    /// exported to `target` (see `play_export`), oldest first.
    pub async fn plays_pending_export(&self, target: &str) -> Result<Vec<PendingExport>, Error> {
        let rows = self
            .db
            .query_all_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "SELECT p.id, p.entry_id, p.listened_seconds,
                        COALESCE(x.exported_seconds, 0.0) AS exported_seconds
                 FROM play_event p
                 LEFT JOIN play_export x ON x.play_id = p.id AND x.target = ?
                 WHERE p.listened_seconds >= ?
                   AND p.listened_seconds > COALESCE(x.exported_seconds, 0.0)
                 ORDER BY p.id",
                [target.into(), MIN_COUNTED_PLAY_SECONDS.into()],
            ))
            .await?;
        rows.iter()
            .map(|row| {
                Ok(PendingExport {
                    play_id: row.try_get("", "id")?,
                    entry_id: row.try_get("", "entry_id")?,
                    listened_seconds: row.try_get("", "listened_seconds")?,
                    exported_seconds: row.try_get("", "exported_seconds")?,
                })
            })
            .collect()
    }

    /// Marks `(play_id, exported_seconds)` as exported to `target`. Like
    /// `set_play_listened`, an export mark only ever grows.
    pub async fn record_play_exports(
        &self,
        target: &str,
        exports: &[(i64, f64)],
    ) -> Result<(), Error> {
        if exports.is_empty() {
            return Ok(());
        }
        let _guard = self.write_lock.lock().await;
        let txn = begin_write(&self.db).await?;
        for &(play_id, seconds) in exports {
            txn.execute_raw(Statement::from_sql_and_values(
                txn.get_database_backend(),
                "INSERT INTO play_export (play_id, target, exported_seconds) VALUES (?, ?, ?)
                 ON CONFLICT (play_id, target) DO UPDATE
                 SET exported_seconds = MAX(exported_seconds, excluded.exported_seconds)",
                [play_id.into(), target.into(), seconds.into()],
            ))
            .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    /// Counted plays of any of `entry_ids`, with their listened time and
    /// how much of it was exported to `target`.
    pub async fn play_totals(&self, entry_ids: &[i64], target: &str) -> Result<PlayTotals, Error> {
        if entry_ids.is_empty() {
            return Ok(PlayTotals::default());
        }
        let row = self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "SELECT COUNT(*) AS plays,
                        COALESCE(SUM(p.listened_seconds), 0.0) AS listened,
                        COALESCE(SUM(MIN(COALESCE(x.exported_seconds, 0.0), p.listened_seconds)), 0.0)
                          AS exported
                 FROM play_event p
                 LEFT JOIN play_export x ON x.play_id = p.id AND x.target = ?
                 WHERE p.entry_id IN (SELECT value FROM json_each(?))
                   AND p.listened_seconds >= ?",
                [
                    target.into(),
                    serde_json::to_string(entry_ids)
                        .expect("ids serialize")
                        .into(),
                    MIN_COUNTED_PLAY_SECONDS.into(),
                ],
            ))
            .await?;
        let Some(row) = row else {
            return Ok(PlayTotals::default());
        };
        Ok(PlayTotals {
            plays: row.try_get("", "plays")?,
            listened_seconds: row.try_get("", "listened")?,
            exported_seconds: row.try_get("", "exported")?,
        })
    }
}

/// See `MusicDb::play_totals`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct PlayTotals {
    pub plays: i64,
    pub listened_seconds: f64,
    pub exported_seconds: f64,
}

// ── Public data structs for bulk queries ──────────────────────────────────────

pub struct EntryRow {
    pub id: i64,
    pub entry_type: String,
}

pub struct SourceRow {
    pub source: String,
    pub identifier: String,
    pub entry_id: i64,
    /// All known durations for this source, sorted and deduped.
    pub duration_ms: Vec<i64>,
    pub release_type: Option<String>,
    pub primary_type: Option<String>,
    pub release_date: Option<String>,
    /// The songs a track performs, from `track_extra` (see
    /// `EntrySpecificData::Track::songs`); empty when unknown.
    pub songs: Vec<Vec<String>>,
    /// Credits the source states as text, from `track_extra`.
    pub text_credits: Vec<TextCredit>,
    /// Who a group's source says is in it, from `track_extra`.
    pub members: Vec<GroupMember>,
    /// NULL for a stub: a pair only ever seen in some listing, never fetched.
    pub fetched_at: Option<i64>,
    /// Set when the provider last reported this pair deleted (see
    /// `entry_source::Model::gone_at`).
    pub gone_at: Option<i64>,
}

/// One pair of an entry, as `MusicDb::entry_pair_facts` returns it.
pub struct PairFacts {
    pub source: String,
    pub identifier: String,
    /// The pair's first known duration (`entry_source.duration_ms`).
    pub duration_ms: Option<i64>,
    /// See `SourceRow::gone_at`.
    pub gone_at: Option<i64>,
    /// Ascending `id`, i.e. insertion order.
    pub aliases: Vec<PairAlias>,
}

pub struct PairAlias {
    pub id: i64,
    pub name: String,
    pub primary: bool,
}

pub struct AliasRow {
    pub source: String,
    pub identifier: String,
    pub name: String,
    pub locale: Option<String>,
    pub primary_alias: bool,
}

pub struct ContribRow {
    pub id: i64,
    pub source: String,
    pub identifier: String,
    pub artist_source: String,
    pub artist_identifier: String,
    pub role: String,
    pub main_artist: bool,
    /// Provider-specific credit facts, including order, credited name and
    /// performance attributes. Older rows may have no extra metadata.
    pub extra: Option<String>,
    /// The user added this credit (`credits.rs`); no provider states it.
    pub manual: bool,
}

/// A contribution's identity under its parent pair: (artist pair, role,
/// main_artist, extra as stored).
pub type ContributionKey = ((String, String), String, bool, String);

/// `setting` key: "1" once every stored identity link is recorded in
/// `pair_link` (set for a DB created empty, and by `import
/// --backfill-links`). Only then does a final flush group entries by their
/// links and split one whose pairs a re-fetch disconnected
/// (docs/plan-identity-retraction.md): with links missing, entries that are
/// fine would look disconnected and split.
pub const LINKS_COMPLETE: &str = "links_complete";

/// `pair_link.via` of a link from the asserting pair's own fetch result.
pub const LINK_VIA_FETCH: &str = "fetch";
/// `pair_link.via` of a link between one child's sibling pairs in the
/// asserting pair's listing.
pub const LINK_VIA_LISTING: &str = "listing";

/// The two pairs of a link, smaller first.
pub type LinkKey = ((String, String), (String, String));

pub fn link_key(a: &(String, String), b: &(String, String)) -> LinkKey {
    if a <= b {
        (a.clone(), b.clone())
    } else {
        (b.clone(), a.clone())
    }
}

/// A stored link and what stated it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LinkRow {
    pub link: LinkKey,
    pub asserted_by: (String, String),
    pub via: &'static str,
}

/// A stored dedup barrier (see `barrier_group`), anchors by name.
#[derive(Clone, Debug, PartialEq)]
pub struct BarrierGroupRow {
    pub id: i64,
    pub name: String,
    pub origin: String,
    pub created_at: i64,
    pub anchors: BTreeMap<String, Vec<(String, String)>>,
}

/// An alias's identity under its pair: (name, locale, extra as stored,
/// primary, demoted).
pub type AliasKey = (String, Option<String>, String, bool, bool);

pub fn alias_key(
    name: &str,
    locale: Option<&str>,
    extra: &str,
    primary: bool,
    demoted: bool,
) -> AliasKey {
    (
        name.to_string(),
        locale.map(str::to_string),
        extra.to_string(),
        primary,
        demoted,
    )
}

/// What a committed run replaces under the pairs it fetched. See
/// `MusicDb::commit_import_run`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Replacements {
    /// Non-artist parents fetched completely, with their current edges.
    pub parents: HashMap<(String, String), ParentEdges>,
    /// Every fetched pair, with the aliases its fetch reported.
    pub aliases: HashMap<(String, String), HashSet<AliasKey>>,
    /// Pairs whose fetch found them deleted upstream.
    pub gone: HashSet<(String, String)>,
    /// The links each pair's fetch or listing stated in this run, by
    /// (asserting pair, via). Every fetched pair's `fetch` links and every
    /// parent's `listing` links replace its older ones, so an asserter
    /// missing here stated none.
    pub links: HashMap<((String, String), &'static str), HashSet<LinkKey>>,
    /// (parent, child) pairs whose listed ISRC links the parent's listing
    /// could not state this run: stored ones are not stale.
    pub unstated: HashSet<((String, String), (String, String))>,
}

/// An asserting pair and `pair_link.via`.
type LinkAsserter<'a> = (&'a (String, String), &'static str);

impl Replacements {
    /// Every (asserting pair, via) whose stored links this run replaces,
    /// with the links it states now.
    fn link_asserters(
        &self,
    ) -> impl Iterator<Item = (LinkAsserter<'_>, Option<&HashSet<LinkKey>>)> {
        let fetch = self.aliases.keys().map(|p| (p, LINK_VIA_FETCH));
        let listing = self.parents.keys().map(|p| (p, LINK_VIA_LISTING));
        fetch
            .chain(listing)
            .map(|(p, via)| ((p, via), self.links.get(&(p.clone(), via))))
    }
}

async fn delete_links_on<C: ConnectionTrait>(db: &C, rows: &[LinkRow]) -> Result<(), Error> {
    for row in rows {
        let ((a, b), by) = (&row.link, &row.asserted_by);
        pair_link::Entity::delete_many()
            .filter(pair_link::Column::SourceA.eq(a.0.as_str()))
            .filter(pair_link::Column::IdentifierA.eq(a.1.as_str()))
            .filter(pair_link::Column::SourceB.eq(b.0.as_str()))
            .filter(pair_link::Column::IdentifierB.eq(b.1.as_str()))
            .filter(pair_link::Column::AssertedSource.eq(by.0.as_str()))
            .filter(pair_link::Column::AssertedIdentifier.eq(by.1.as_str()))
            .filter(pair_link::Column::Via.eq(row.via))
            .exec(db)
            .await?;
    }
    Ok(())
}

/// A stored `pair_link.via` as its constant; anything unknown reads as
/// `listing`, the kind fewer re-fetches replace.
fn via_str(via: &str) -> &'static str {
    if via == LINK_VIA_FETCH {
        LINK_VIA_FETCH
    } else {
        LINK_VIA_LISTING
    }
}

/// The stored links of `replaced`'s asserters that this run no longer
/// states.
async fn stale_links_on<C: ConnectionTrait>(
    db: &C,
    replaced: &Replacements,
) -> Result<Vec<LinkRow>, Error> {
    let asserted: Vec<(String, String)> = replaced
        .link_asserters()
        .map(|((pair, _), _)| pair.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut stored: HashMap<((String, String), &'static str), Vec<LinkKey>> = HashMap::new();
    for row in batch::find_by_pairs::<pair_link::Entity, _>(
        db,
        &asserted,
        pair_link::Column::AssertedSource,
        pair_link::Column::AssertedIdentifier,
    )
    .await?
    {
        let via = match row.via.as_str() {
            LINK_VIA_FETCH => LINK_VIA_FETCH,
            LINK_VIA_LISTING => LINK_VIA_LISTING,
            _ => continue,
        };
        stored
            .entry(((row.asserted_source, row.asserted_identifier), via))
            .or_default()
            .push((
                (row.source_a, row.identifier_a),
                (row.source_b, row.identifier_b),
            ));
    }
    let mut out = Vec::new();
    for ((asserted, via), current) in replaced.link_asserters() {
        for link in stored.remove(&(asserted.clone(), via)).unwrap_or_default() {
            let unstated = |end: &(String, String), other: &(String, String)| {
                other.0 == "isrc" && replaced.unstated.contains(&(asserted.clone(), end.clone()))
            };
            let kept = via == LINK_VIA_LISTING
                && (unstated(&link.0, &link.1) || unstated(&link.1, &link.0));
            if !kept && current.is_none_or(|c| !c.contains(&link)) {
                out.push(LinkRow {
                    link,
                    asserted_by: asserted.clone(),
                    via,
                });
            }
        }
    }
    Ok(out)
}

/// The edges a fully fetched non-artist parent has as of the current run.
/// See `MusicDb::commit_import_run`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ParentEdges {
    pub children: HashSet<(String, String)>,
    pub contributions: HashSet<ContributionKey>,
}

pub struct ChildRow {
    pub parent_source: String,
    pub parent_identifier: String,
    pub child_source: String,
    pub child_identifier: String,
    pub disc_no: Option<i32>,
    pub track_no: Option<i32>,
}

#[derive(Clone)]
pub struct RelationRow {
    pub entry_a: i64,
    pub entry_b: i64,
    pub kind: String,
    pub confidence: f64,
    pub origin: String,
    pub enabled: bool,
    /// Raw JSON payload (`entry_relation.extra`) — reason text and, for
    /// dedup-v2 primitive-relation kinds (`derived_from`/`member_of`/…),
    /// the `relate(...)` script's metadata map (e.g. `transformation`,
    /// `derived_side`). Opaque here; callers that need it parse it.
    pub extra: Option<String>,
}

impl From<entry_relation::Model> for RelationRow {
    fn from(value: entry_relation::Model) -> Self {
        Self {
            entry_a: value.entry_a,
            entry_b: value.entry_b,
            kind: value.kind,
            confidence: value.confidence,
            origin: value.origin,
            enabled: value.enabled,
            extra: value.extra,
        }
    }
}

impl From<dedup_feedback::Model> for DedupFeedbackRow {
    fn from(value: dedup_feedback::Model) -> Self {
        Self {
            id: value.id,
            entry_a: value.entry_a,
            entry_b: value.entry_b,
            judgment: value.judgment,
            origin: value.origin,
            model_version: value.model_version,
            probability: value.probability,
            candidate_channels: value.candidate_channels,
            features: value.features,
            evidence: value.evidence,
            note: value.note,
            supersedes_id: value.supersedes_id,
            created_at: value.created_at,
        }
    }
}

fn entry_type_str(entry_type: Option<EntryType>) -> &'static str {
    match entry_type {
        Some(EntryType::Artist) => "artist",
        Some(EntryType::ReleaseGroup) => "release_group",
        Some(EntryType::Release) => "release",
        Some(EntryType::Track) => "track",
        None => "unknown",
    }
}

/// Linux-only liveness check for `recover_pending_import_runs`: `/proc/<pid>`
/// exists iff that pid is currently running. Defaults to "alive" (don't
/// purge) when the check itself can't be done, since wrongly leaving a
/// genuinely dead run's rows in place for one more startup is far cheaper
/// than wrongly deleting a live process's in-progress import.
fn pid_is_alive(pid: i64) -> bool {
    if cfg!(not(target_os = "linux")) || pid <= 0 {
        return true;
    }
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// Contributions had no uniqueness check, so every re-import of a pair
/// appended another copy of each of its contributions (~5× on a real DB).
/// Collapse exact duplicates onto the oldest row; `insert_contribution` now
/// skips existing rows. `extra` NULLs are normalized to the `'null'` the
/// importer writes, so they compare equal.
///
/// Deliberately no UNIQUE index: SeaORM's schema sync (run on every
/// `MusicDb::new`) drops unique indexes the entity models don't declare, and
/// these can't be declared there (aliases need `COALESCE` over NULL locales;
/// a declared key would also be created before this cleanup could run).
/// The `DROP INDEX` lines remove the indexes an earlier build of these
/// migrations created, in case a DB still has them.
const CONTRIBUTION_DEDUP_MIGRATION: &str = "
    DROP INDEX IF EXISTS idx_contribution_unique;
    UPDATE contribution SET extra = 'null' WHERE extra IS NULL;
    DELETE FROM contribution WHERE id NOT IN (
        SELECT MIN(id) FROM contribution
        GROUP BY source, identifier, artist_source, artist_identifier, role, main_artist, extra
    );
    PRAGMA user_version = 2;";

/// Keep `entry.changed_at`: every write that adds, moves or deletes an
/// `entry_source` row marks the entries it touches. Upserts that keep a
/// pair's entry leave it alone.
const ENTRY_CHANGED_TRIGGERS: &str = "
    CREATE TRIGGER IF NOT EXISTS entry_changed_ai AFTER INSERT ON entry_source BEGIN
        UPDATE entry SET changed_at = CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
        WHERE id = new.entry_id;
    END;
    CREATE TRIGGER IF NOT EXISTS entry_changed_au AFTER UPDATE OF entry_id ON entry_source
    WHEN old.entry_id IS NOT new.entry_id BEGIN
        UPDATE entry SET changed_at = CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
        WHERE id IN (old.entry_id, new.entry_id);
    END;
    CREATE TRIGGER IF NOT EXISTS entry_changed_ad AFTER DELETE ON entry_source BEGIN
        UPDATE entry SET changed_at = CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
        WHERE id = old.entry_id;
    END;";

/// Release tracklists once copied their tracks' credits onto the
/// release-to-track edge, making recordings appear to be artists. Remove
/// contributions whose target is a known musical object, across all roles
/// and providers. Keep unresolved pairs and unknown entry types: those can
/// still turn out to be artists when fetched. Containment edges, artist
/// credits, and manual display names are independent and remain intact.
const NON_ARTIST_CONTRIBUTION_MIGRATION: &str = "
    DELETE FROM contribution WHERE EXISTS (
        SELECT 1 FROM entry_source artist
        JOIN entry e ON e.id = artist.entry_id
        WHERE artist.source = contribution.artist_source
          AND artist.identifier = contribution.artist_identifier
          AND e.entry_type IN ('track', 'release', 'release_group')
    );
    PRAGMA user_version = 11;";

/// Matches an `entry_relation` row with no `entry_child` edge between its
/// two entries, in either direction: for a provider cover/remix/arrangement
/// relation, nothing lists it any more.
const UNSUPPORTED_PROVIDER_RELATIONS: &str = "NOT EXISTS (
    SELECT 1 FROM entry_child c
    JOIN entry_source p ON p.source = c.parent_source AND p.identifier = c.parent_identifier
    JOIN entry_source ch ON ch.source = c.child_source AND ch.identifier = c.child_identifier
    WHERE (p.entry_id = entry_relation.entry_a AND ch.entry_id = entry_relation.entry_b)
       OR (p.entry_id = entry_relation.entry_b AND ch.entry_id = entry_relation.entry_a))";

/// Same problem as `CONTRIBUTION_DEDUP_MIGRATION`, for aliases (~6× on a real
/// DB); `insert_aliases_for_pair` now skips existing rows. The FTS index is
/// external-content, so deleting rows under it requires a rebuild.
const ALIAS_DEDUP_MIGRATION: &str = "
    DROP INDEX IF EXISTS idx_entry_alias_unique;
    DELETE FROM entry_alias WHERE id NOT IN (
        SELECT MIN(id) FROM entry_alias
        GROUP BY source, identifier, name, locale, extra, \"primary\"
    );
    INSERT INTO entry_alias_fts(entry_alias_fts) VALUES('rebuild');
    PRAGMA user_version = 3;";

/// `entry_source.fetched_at` becomes nullable, NULL marking a stub (see the
/// model). SQLite can't drop a NOT NULL constraint in place, so the table is
/// rebuilt from its own DDL with that one column changed, and its indexes are
/// recreated from `sqlite_master`. A DB created after the model change
/// already has the nullable column and skips the rebuild.
///
/// Existing stub rows (written with `fetched_at = now` like a real fetch) are
/// then identified as rows with no metadata, no aliases and no outgoing
/// edges, and set to NULL. A fetched pair always has at least an alias, so
/// this only misses stubs that a fetch never reached anyway; they're corrected
/// the next time they're fetched.
async fn migrate_stub_fetched_at(db: &DatabaseConnection) -> Result<(), Error> {
    const OLD_COLUMN: &str = "\"fetched_at\" integer NOT NULL";
    let backend = db.get_database_backend();
    let ddl_of = |kind: &str| {
        Statement::from_sql_and_values(
            backend,
            "SELECT sql FROM sqlite_master \
             WHERE type = ? AND tbl_name = 'entry_source' AND sql IS NOT NULL",
            [kind.into()],
        )
    };
    let table_sql: String = db
        .query_one_raw(ddl_of("table"))
        .await?
        .expect("entry_source exists after schema sync")
        .try_get("", "sql")?;

    let txn = begin_write(db).await?;
    if table_sql.contains(OLD_COLUMN) {
        // Through `txn`, not `db`: a `:memory:` pool has one connection,
        // which the open transaction already holds.
        let index_sqls: Vec<String> = txn
            .query_all_raw(ddl_of("index"))
            .await?
            .iter()
            .map(|row| row.try_get::<String>("", "sql"))
            .collect::<Result<_, _>>()?;
        let new_table_sql = table_sql
            .replacen(OLD_COLUMN, "\"fetched_at\" integer", 1)
            .replacen("\"entry_source\"", "\"entry_source_v4\"", 1);
        txn.execute_unprepared(&new_table_sql).await?;
        txn.execute_unprepared(
            "INSERT INTO entry_source_v4 SELECT * FROM entry_source; \
             DROP TABLE entry_source; \
             ALTER TABLE entry_source_v4 RENAME TO entry_source;",
        )
        .await?;
        for sql in index_sqls {
            txn.execute_unprepared(&sql).await?;
        }
    }
    txn.execute_unprepared(
        "UPDATE entry_source SET fetched_at = NULL
         WHERE release_date IS NULL AND duration_ms IS NULL AND duration_ms_all IS NULL
           AND release_type IS NULL AND num_discs IS NULL AND num_tracks IS NULL
           AND primary_type IS NULL
           AND NOT EXISTS (SELECT 1 FROM entry_alias a
                           WHERE a.source = entry_source.source
                             AND a.identifier = entry_source.identifier)
           AND NOT EXISTS (SELECT 1 FROM entry_child c
                           WHERE c.parent_source = entry_source.source
                             AND c.parent_identifier = entry_source.identifier)
           AND NOT EXISTS (SELECT 1 FROM contribution c
                           WHERE c.source = entry_source.source
                             AND c.identifier = entry_source.identifier);
         PRAGMA user_version = 4;",
    )
    .await?;
    txn.commit().await?;
    Ok(())
}

fn ignore_not_inserted<T: sea_orm::ActiveModelTrait>(
    result: Result<sea_orm::InsertResult<T>, DbErr>,
) -> Result<(), Error> {
    match result {
        Ok(_) | Err(DbErr::RecordNotInserted) => Ok(()),
        Err(e) => Err(Error::Database(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn mem_db() -> MusicDb {
        MusicDb::new("sqlite::memory:").await.unwrap()
    }

    /// A transaction that reads before it writes survives another
    /// connection committing in between (it used to fail with
    /// `SQLITE_BUSY_SNAPSHOT`, as `commit_import_run` did beside the job
    /// writer's progress saves).
    #[tokio::test]
    async fn write_transaction_outlasts_a_concurrent_commit() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = format!("sqlite://{}?mode=rwc", dir.path().join("w.db").display());
        let a = MusicDb::new(&db_url).await.unwrap();
        let b = MusicDb::new(&db_url).await.unwrap();

        let txn = begin_write(&a.db).await.unwrap();
        entry::Entity::find().all(&txn).await.unwrap();
        let other = tokio::spawn(async move { b.insert_entry(Some(EntryType::Track)).await });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        entry::Entity::insert(entry::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            entry_type: Set("track".to_string()),
            ..Default::default()
        })
        .exec(&txn)
        .await
        .unwrap();
        txn.commit().await.unwrap();
        other.await.unwrap().unwrap();
        assert_eq!(entry::Entity::find().all(&a.db).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn the_users_privacy_call_outlasts_a_refetch() {
        let mdb = mem_db().await;
        let pair = ("youtube".to_owned(), "https://youtu.be/x".to_owned());
        let other = ("youtube".to_owned(), "https://youtu.be/y".to_owned());
        let get = |mdb: &MusicDb| {
            let pairs = vec![pair.clone(), other.clone()];
            let mdb = mdb.clone();
            async move { mdb.pair_privacies(&pairs).await.unwrap() }
        };
        mdb.set_provider_privacy(&pair.0, &pair.1, Privacy::Unlisted)
            .await
            .unwrap();
        mdb.set_manual_privacy(&pair.0, &pair.1, Some(Privacy::Public))
            .await
            .unwrap();
        // A refetch updates what the provider says, not the user's call.
        mdb.set_provider_privacy(&pair.0, &pair.1, Privacy::Private)
            .await
            .unwrap();
        let rows = get(&mdb).await;
        assert_eq!(
            rows[&pair],
            PairPrivacy {
                provider: Some(Privacy::Private),
                manual: Some(Privacy::Public),
            }
        );
        assert_eq!(rows[&pair].effective(), Some(Privacy::Public));
        assert!(!rows.contains_key(&other));

        mdb.set_manual_privacy(&pair.0, &pair.1, None)
            .await
            .unwrap();
        assert_eq!(get(&mdb).await[&pair].effective(), Some(Privacy::Private));
        // A call made before any fetch stands on its own.
        mdb.set_manual_privacy(&other.0, &other.1, Some(Privacy::Private))
            .await
            .unwrap();
        assert_eq!(get(&mdb).await[&other].effective(), Some(Privacy::Private));
    }

    #[tokio::test]
    async fn listing_image_never_replaces_fetched_one() {
        use crate::providers::types::Image;
        let db = mem_db().await;
        let pair = [("spotify".to_owned(), "a".to_owned())];
        let url = |db: &MusicDb| {
            let db = db.clone();
            let pair = pair.clone();
            async move {
                let rows = db.pair_image_rows(&pair).await.unwrap();
                rows.into_iter().map(|r| (r.url, r.fetched)).next()
            }
        };
        let img = |u: &str| Image::new(u, Some(300), Some(300));

        db.set_pair_image("spotify", "a", &img("listed"), ImageOrigin::Listing, None)
            .await
            .unwrap();
        assert_eq!(url(&db).await, Some(("listed".into(), false)));
        db.set_pair_image("spotify", "a", &img("fetched"), ImageOrigin::Fetch, None)
            .await
            .unwrap();
        assert_eq!(url(&db).await, Some(("fetched".into(), true)));
        db.set_pair_image(
            "spotify",
            "a",
            &img("listed again"),
            ImageOrigin::Listing,
            None,
        )
        .await
        .unwrap();
        assert_eq!(url(&db).await, Some(("fetched".into(), true)));
        db.set_pair_image("spotify", "a", &img("refetched"), ImageOrigin::Fetch, None)
            .await
            .unwrap();
        assert_eq!(url(&db).await, Some(("refetched".into(), true)));
    }

    /// `recover_pending_import_runs` purges a "pending" run whose recorded
    /// pid is no longer alive, but leaves one whose pid is (this test
    /// process's own) still alive untouched -- the pid check is what makes
    /// it safe to call even while another process is legitimately still
    /// importing against the same DB file.
    #[tokio::test]
    async fn recover_pending_import_runs_purges_dead_pid_but_not_alive_pid() {
        let mdb = mem_db().await;

        async fn pending_run(mdb: &MusicDb, pid: i64) -> i64 {
            import_run::Entity::insert(import_run::ActiveModel {
                id: sea_orm::ActiveValue::NotSet,
                started_at: Set(0),
                status: Set("pending".to_string()),
                pid: Set(pid),
            })
            .exec(&mdb.db)
            .await
            .unwrap()
            .last_insert_id
        }

        async fn tag_pair(mdb: &MusicDb, identifier: &str, run_id: i64) {
            let entry_id = mdb.insert_entry(None).await.unwrap();
            mdb.upsert_pair(
                "youtube",
                identifier,
                entry_id,
                None,
                &EntrySpecificData::Track {
                    duration_ms: vec![],
                    positions: Default::default(),
                    songs: vec![],
                    credits: vec![],
                },
                Some(run_id),
            )
            .await
            .unwrap();
        }

        // A run "owned" by a pid that can't possibly be running.
        let dead = pending_run(&mdb, i64::MAX).await;
        tag_pair(&mdb, "dead-run", dead).await;

        // A run "owned" by this test process's own (definitely alive) pid.
        let alive = pending_run(&mdb, std::process::id() as i64).await;
        tag_pair(&mdb, "alive-run", alive).await;

        let purged = mdb.recover_pending_import_runs().await.unwrap();
        assert_eq!(purged, vec![dead]);

        assert!(
            mdb.find_entry_id_by_pair("youtube", "dead-run")
                .await
                .unwrap()
                .is_none(),
            "dead pid's abandoned run should be purged"
        );
        assert!(
            mdb.find_entry_id_by_pair("youtube", "alive-run")
                .await
                .unwrap()
                .is_some(),
            "alive pid's still-pending run must not be touched"
        );
    }

    async fn insert_entry(db: &DatabaseConnection, id: i64) {
        entry::Entity::insert(entry::ActiveModel {
            id: Set(id),
            entry_type: Set("track".to_string()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
    }

    async fn insert_rel(db: &DatabaseConnection, a: i64, b: i64, kind: &str, conf: f64) {
        entry_relation::Entity::insert(entry_relation::ActiveModel {
            entry_a: Set(a),
            entry_b: Set(b),
            kind: Set(kind.to_string()),
            confidence: Set(conf),
            origin: Set("heuristic".to_string()),
            enabled: Set(true),
            extra: Set(None),
        })
        .exec(db)
        .await
        .unwrap();
    }

    /// merge_entries must leave entry_relation referentially consistent: no row
    /// may reference the merged-away loser; a relation that becomes winner↔winner
    /// is dropped; colliding rows are merged into one (higher confidence wins).
    /// Unrelated relations are untouched.
    #[tokio::test]
    async fn merge_entries_keeps_relations_consistent() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in [1i64, 2, 3, 4] {
            insert_entry(db, id).await;
        }
        // (1,3) and (2,3) both "alt" → after 1→2 both become (2,3) → merged.
        insert_rel(db, 1, 3, "alt", 0.9).await;
        insert_rel(db, 2, 3, "alt", 0.5).await;
        // (1,2) → becomes a self-relation after merge → dropped.
        insert_rel(db, 1, 2, "same", 0.8).await;
        // Unrelated relation, must survive verbatim.
        insert_rel(db, 3, 4, "alt", 0.7).await;

        mdb.merge_entries(1, 2).await.unwrap();

        let rows = entry_relation::Entity::find().all(db).await.unwrap();
        assert!(
            rows.iter().all(|r| r.entry_a != 1 && r.entry_b != 1),
            "no relation may reference the merged-away entry 1"
        );
        assert!(
            !rows.iter().any(|r| r.entry_a == r.entry_b),
            "self-relations dropped"
        );
        // Colliding (2,3,alt) merged into one, higher confidence wins.
        let r23: Vec<_> = rows
            .iter()
            .filter(|r| r.entry_a == 2 && r.entry_b == 3 && r.kind == "alt")
            .collect();
        assert_eq!(r23.len(), 1, "duplicate collapsed to one row");
        assert_eq!(r23[0].confidence, 0.9, "higher confidence wins");
        assert!(
            rows.iter()
                .any(|r| r.entry_a == 3 && r.entry_b == 4 && r.kind == "alt"),
            "unrelated relation intact"
        );
        assert!(
            entry::Entity::find_by_id(1)
                .one(db)
                .await
                .unwrap()
                .is_none(),
            "loser entry deleted"
        );
    }

    /// Merging re-points the ids inside `extra` along with the endpoints, so
    /// a cover row keeps naming its own original and derived side, and two
    /// payloads that only differed in the merged-away id collapse into one.
    #[tokio::test]
    async fn merge_entries_remaps_extra_ids() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in [1i64, 2, 3] {
            insert_entry(db, id).await;
        }
        insert_edition_rel(db, 1, 3, "cover", r#"{"derived_entry":3,"source_entry":1}"#).await;
        insert_edition_rel(db, 2, 3, "cover", r#"{"derived_entry":3,"source_entry":2}"#).await;

        mdb.merge_entries(1, 2).await.unwrap();

        let row = entry_relation::Entity::find_by_id((2, 3, "cover".to_string()))
            .one(db)
            .await
            .unwrap()
            .expect("cover row re-pointed onto the winner");
        let extra: serde_json::Value = serde_json::from_str(row.extra.as_deref().unwrap()).unwrap();
        assert_eq!(
            extra,
            serde_json::json!({"derived_entry": 3, "source_entry": 2})
        );
    }

    /// combine_relations is order-independent: the higher-confidence row's scalar
    /// fields win regardless of argument order.
    #[test]
    fn combine_relations_is_order_independent() {
        let mk = |conf: f64, origin: &str| entry_relation::Model {
            entry_a: 2,
            entry_b: 3,
            kind: "alt".to_string(),
            confidence: conf,
            origin: origin.to_string(),
            enabled: true,
            extra: None,
        };
        let a = mk(0.5, "heuristic");
        let b = mk(0.9, "manual");

        let r1 = combine_relations(&a, &b);
        let r2 = combine_relations(&b, &a);
        assert_eq!(r1, r2, "combine is order-independent");
        assert_eq!(r1.confidence, 0.9);
        assert_eq!(r1.origin, "manual", "higher-confidence scalar fields win");
    }

    /// combine_extra preserves both payloads when they differ, keeps a lone one
    /// verbatim, and converges (no growth) when re-combined.
    #[test]
    fn combine_extra_preserves_both_payloads() {
        assert_eq!(combine_extra(&None, &None), None);
        assert_eq!(
            combine_extra(&Some("{\"x\":1}".into()), &None),
            Some("{\"x\":1}".into()),
            "lone payload kept verbatim"
        );

        let a = Some("{\"src\":\"a\"}".to_string());
        let b = Some("{\"src\":\"b\"}".to_string());
        let combined = combine_extra(&a, &b).unwrap();
        let arr: serde_json::Value = serde_json::from_str(&combined).unwrap();
        assert_eq!(arr.as_array().unwrap().len(), 2, "both payloads kept");

        // Re-combining with one of the originals must not grow the array.
        let again = combine_extra(&Some(combined.clone()), &a).unwrap();
        let arr2: serde_json::Value = serde_json::from_str(&again).unwrap();
        assert_eq!(arr2.as_array().unwrap().len(), 2, "converges, no growth");
    }

    /// A `derived_from` edge groups its two entries into one edition group
    /// and picks the `source_entry` side (the original, not the
    /// instrumental) as the default, while an unrelated entry stays its own
    /// solo group.
    #[tokio::test]
    async fn edition_projection_groups_derived_from_and_picks_source_as_default() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in [1i64, 2, 3] {
            insert_entry(db, id).await;
        }
        entry_relation::Entity::insert(entry_relation::ActiveModel {
            entry_a: Set(1),
            entry_b: Set(2),
            kind: Set(DERIVED_FROM.to_string()),
            confidence: Set(0.75),
            origin: Set("heuristic".to_string()),
            enabled: Set(true),
            extra: Set(Some(
                r#"{"derived_entry":2,"source_entry":1,"transformation":"instrumental"}"#
                    .to_string(),
            )),
        })
        .exec(db)
        .await
        .unwrap();

        let projection = mdb.edition_projection_for_display().await.unwrap();
        assert_eq!(projection.group_of(1), projection.group_of(2));
        assert_ne!(projection.group_of(1), projection.group_of(3));
        assert_eq!(
            projection.default_member_of(2),
            1,
            "original is the default, not the instrumental"
        );
        let mut members = projection.members_of(1);
        members.sort_unstable();
        assert_eq!(members, vec![1, 2]);
        let (kind, transformation) = projection.edge_label(1, 2).unwrap();
        assert_eq!(kind, DERIVED_FROM);
        assert_eq!(transformation, Some("instrumental"));
    }

    #[tokio::test]
    async fn relation_graph_around_spans_edition_group_and_neighbor_edges() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in 1i64..=6 {
            insert_entry(db, id).await;
        }
        for (a, b, enabled) in [
            // 4 is an edition of the anchor 1; 4–5 is a rejected suggestion.
            (1i64, 4i64, true),
            (4, 5, false),
            // Rejected suggestions from the anchor to 2 and 3, which are an
            // edition pair of their own.
            (1, 2, false),
            (1, 3, false),
            (2, 3, true),
            // Two hops out from the anchor's group: not part of the graph.
            (3, 6, true),
        ] {
            entry_relation::Entity::insert(entry_relation::ActiveModel {
                entry_a: Set(a),
                entry_b: Set(b),
                kind: Set(DERIVED_FROM.to_string()),
                confidence: Set(0.8),
                origin: Set("heuristic".to_string()),
                enabled: Set(enabled),
                extra: Set(None),
            })
            .exec(db)
            .await
            .unwrap();
        }

        let mut pairs: Vec<(i64, i64)> = mdb
            .relation_graph_around(1)
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.entry_a, r.entry_b))
            .collect();
        pairs.sort_unstable();
        assert_eq!(pairs, vec![(1, 2), (1, 3), (1, 4), (2, 3), (4, 5)]);
    }

    /// Regression test for the pre-existing gate bug this feature exposed:
    /// `build_edition_projection` used to only honor `extra.derived_entry`
    /// when `relation.kind == DERIVED_FROM`, even though the enclosing loop
    /// already filters to `EDITION_KINDS` — so a `"cover"` row (written by
    /// `pipeline::flush`'s provider-asserted original->derived path) never
    /// marked its derived side, and `default_member_of` silently fell back
    /// to "lowest id" instead of "the original".
    #[tokio::test]
    async fn edition_projection_honors_derived_entry_on_non_derived_from_kinds() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in [1i64, 2] {
            insert_entry(db, id).await;
        }
        // Entry 1 is the *cover* (lower id) and entry 2 is the *original*
        // (higher id) — deliberately the opposite of id order, so the buggy
        // "falls back to lowest id" behavior would pick the cover as
        // default and this test would fail without the gate fix.
        entry_relation::Entity::insert(entry_relation::ActiveModel {
            entry_a: Set(1),
            entry_b: Set(2),
            kind: Set("cover".to_string()),
            confidence: Set(0.85),
            origin: Set("provider".to_string()),
            enabled: Set(true),
            extra: Set(Some(r#"{"derived_entry":1,"source_entry":2}"#.to_string())),
        })
        .exec(db)
        .await
        .unwrap();

        let projection = mdb.edition_projection_for_display().await.unwrap();
        assert_eq!(projection.group_of(1), projection.group_of(2));
        assert_eq!(
            projection.default_member_of(1),
            2,
            "original (higher id) is the default, not the cover"
        );
    }

    /// A merge that collapses two rows with different payloads stores
    /// `extra` as a list (`combine_extra`); its `derived_entry` still marks
    /// the derived side.
    #[tokio::test]
    async fn edition_projection_reads_list_extra() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in [1i64, 2] {
            insert_entry(db, id).await;
        }
        insert_edition_rel(
            db,
            1,
            2,
            "cover",
            r#"[{"derived_entry":1,"source_entry":2},{"reason":"provider"}]"#,
        )
        .await;

        let projection = mdb.edition_projection_for_display().await.unwrap();
        assert_eq!(
            projection.default_member_of(1),
            2,
            "the original, not the cover"
        );
    }

    /// A `derived_entry` that isn't one of the row's endpoints is stale and
    /// marks nothing — not the unrelated entry that happens to have that id.
    #[tokio::test]
    async fn edition_projection_ignores_derived_entry_off_the_row() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in 1..=4 {
            insert_entry(db, id).await;
        }
        insert_edition_rel(db, 1, 2, "cover", r#"{"derived_entry":3,"source_entry":1}"#).await;
        insert_edition_rel(db, 3, 4, "cover", r#"{"derived_entry":4,"source_entry":3}"#).await;

        let projection = mdb.edition_projection_for_display().await.unwrap();
        assert_eq!(
            projection.default_member_of(3),
            3,
            "3 is still 4's original"
        );
    }

    /// A list `extra` whose objects name opposite derived sides leaves the
    /// direction unknown instead of marking (and folding) both sides.
    #[tokio::test]
    async fn edition_projection_ignores_conflicting_list_directions() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in [1i64, 2] {
            insert_entry(db, id).await;
        }
        insert_edition_rel(
            db,
            1,
            2,
            DERIVED_FROM,
            r#"[{"derived_entry":2,"source_entry":1,"transformation":"instrumental"},
                {"derived_entry":1,"source_entry":2,"transformation":"instrumental"}]"#,
        )
        .await;

        let projection = mdb.edition_projection_for_display().await.unwrap();
        assert_eq!(projection.rank_target(1), 1);
        assert_eq!(projection.rank_target(2), 2);
        let extra = serde_json::from_str(
            r#"[{"derived_entry":2,"source_entry":1},{"derived_entry":1,"source_entry":2}]"#,
        )
        .unwrap();
        assert!(extra_derivations(&extra).is_empty());
    }

    /// `match.example.rhai`'s `version_token_symdiff` emits `transformation`
    /// as a JSON array (a track can carry more than one marker at once);
    /// `edge_label` must space-join it rather than silently dropping it.
    #[tokio::test]
    async fn edition_projection_reads_array_transformation() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in [1i64, 2] {
            insert_entry(db, id).await;
        }
        entry_relation::Entity::insert(entry_relation::ActiveModel {
            entry_a: Set(1),
            entry_b: Set(2),
            kind: Set(DERIVED_FROM.to_string()),
            confidence: Set(0.75),
            origin: Set("heuristic".to_string()),
            enabled: Set(true),
            extra: Set(Some(
                r#"{"derived_entry":2,"source_entry":1,"transformation":["instrumental","named:long"]}"#
                    .to_string(),
            )),
        })
        .exec(db)
        .await
        .unwrap();

        let projection = mdb.edition_projection_for_display().await.unwrap();
        let (kind, transformation) = projection.edge_label(1, 2).unwrap();
        assert_eq!(kind, DERIVED_FROM);
        assert_eq!(transformation, Some("instrumental named:long"));
    }

    async fn insert_rel_from(
        db: &DatabaseConnection,
        (a, b): (i64, i64),
        kind: &str,
        origin: &str,
        extra: Option<&str>,
    ) {
        entry_relation::Entity::insert(entry_relation::ActiveModel {
            entry_a: Set(a.min(b)),
            entry_b: Set(a.max(b)),
            kind: Set(kind.to_string()),
            confidence: Set(0.9),
            origin: Set(origin.to_string()),
            enabled: Set(true),
            extra: Set(extra.map(str::to_string)),
        })
        .exec(db)
        .await
        .unwrap();
    }

    fn derived(derived: i64, source: i64) -> String {
        format!(r#"{{"derived_entry":{derived},"source_entry":{source}}}"#)
    }

    /// A `different_song` row keeps two songs apart: the edition edge that
    /// would join them is left out (and reported), even through a third
    /// entry related to both.
    #[tokio::test]
    async fn different_song_keeps_songs_apart() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in 1..=4 {
            insert_entry(db, id).await;
        }
        // 2 is a cover of 1; 3 was detached from 1's song; 4 covers 3 and
        // the matcher also relates it to 2.
        insert_rel_from(db, (1, 2), "cover", "provider", Some(&derived(2, 1))).await;
        insert_rel_from(db, (1, 3), DIFFERENT_SONG, "manual", None).await;
        insert_rel_from(db, (3, 4), DERIVED_FROM, "heuristic", Some(&derived(4, 3))).await;
        insert_rel_from(db, (2, 4), DERIVED_FROM, "heuristic", Some(&derived(4, 2))).await;

        let projection = mdb.edition_projection_for_display().await.unwrap();
        assert_eq!(
            projection.members_of(1),
            vec![1, 2, 4],
            "4 joins first through 2"
        );
        assert_eq!(
            projection.members_of(3),
            vec![3],
            "and so can't bring 3 along"
        );
        assert_eq!(projection.conflicts, vec![((3, 4), (1, 3))]);
    }

    /// A pair takes its direction from its strongest row: a person's
    /// `derive` outranks a provider row about the same pair.
    #[tokio::test]
    async fn manual_direction_outranks_provider() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in [1i64, 2] {
            insert_entry(db, id).await;
        }
        insert_rel_from(db, (1, 2), "cover", "provider", Some(&derived(2, 1))).await;
        insert_rel_from(db, (1, 2), DERIVED_FROM, "manual", Some(&derived(1, 2))).await;

        let projection = mdb.edition_projection_for_display().await.unwrap();
        assert_eq!(projection.original_of(1), Some(2));
        assert_eq!(projection.default_member_of(1), 2);
    }

    /// Versions form a tree under the original: provider and manual rows
    /// chain (a remix of a cover), as does a matcher instrumental, while the
    /// matcher's direction between two covers never does.
    #[tokio::test]
    async fn song_tree_chains_trusted_rows_only() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in 1..=6 {
            insert_entry(db, id).await;
        }
        // 1 original; 2, 3 covers of it; 4 remix of cover 2 (manual);
        // 5 instrumental of cover 3 (matcher); the matcher also says
        // cover 3 was made from cover 2, and 6 from cover 3.
        insert_rel_from(db, (1, 2), "cover", "provider", Some(&derived(2, 1))).await;
        insert_rel_from(db, (1, 3), "cover", "provider", Some(&derived(3, 1))).await;
        insert_rel_from(db, (2, 4), DERIVED_FROM, "manual", Some(&derived(4, 2))).await;
        let instrumental =
            r#"{"derived_entry":5,"source_entry":3,"transformation":"instrumental"}"#;
        insert_rel_from(db, (3, 5), DERIVED_FROM, "heuristic", Some(instrumental)).await;
        insert_rel_from(db, (2, 3), DERIVED_FROM, "heuristic", Some(&derived(3, 2))).await;
        insert_rel_from(db, (3, 6), DERIVED_FROM, "heuristic", Some(&derived(6, 3))).await;

        let projection = mdb.edition_projection_for_display().await.unwrap();
        assert_eq!(projection.original_of(4), Some(1));
        assert_eq!(projection.parent_of(1), None, "the original is the root");
        assert_eq!(projection.parent_of(2), None, "hangs off the original");
        assert_eq!(
            projection.parent_of(3),
            None,
            "no chain from a matcher cover"
        );
        assert_eq!(projection.parent_of(4), Some(2), "manual remix of a cover");
        assert_eq!(projection.parent_of(5), Some(3), "matcher instrumental");
        assert_eq!(projection.parent_of(6), None);
        assert_eq!(
            projection.rank_target(5),
            3,
            "the instrumental scores its cover"
        );
    }

    /// A group of covers whose relations name no original leaves it unknown.
    #[tokio::test]
    async fn song_without_original_has_unknown_original() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in 1..=3 {
            insert_entry(db, id).await;
        }
        let cover = r#"{"reason":"learned v19 (cover)","transformation":"cover"}"#;
        insert_rel_from(db, (1, 2), DERIVED_FROM, "heuristic", Some(cover)).await;
        insert_rel_from(db, (2, 3), DERIVED_FROM, "heuristic", Some(cover)).await;

        let projection = mdb.edition_projection_for_display().await.unwrap();
        assert_eq!(projection.members_of(1), vec![1, 2, 3]);
        assert_eq!(projection.original_of(1), None);
        assert_eq!(
            projection.default_member_of(1),
            1,
            "playback still has a default"
        );
    }

    async fn insert_edition_rel(db: &DatabaseConnection, a: i64, b: i64, kind: &str, extra: &str) {
        entry_relation::Entity::insert(entry_relation::ActiveModel {
            entry_a: Set(a.min(b)),
            entry_b: Set(a.max(b)),
            kind: Set(kind.to_string()),
            confidence: Set(0.9),
            origin: Set("heuristic".to_string()),
            enabled: Set(true),
            extra: Set(Some(extra.to_string())),
        })
        .exec(db)
        .await
        .unwrap();
    }

    /// Instrumentals (and other degenerate editions) fold into their
    /// original, through a chain of them; a cover is its own target, and so
    /// is anything derived from it only by a non-degenerate change.
    #[tokio::test]
    async fn rank_target_folds_degenerate_editions_only() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in 1..=6 {
            insert_entry(db, id).await;
        }
        // 2 = instrumental of 1; 3 = TV size of 2 (folds through to 1).
        insert_edition_rel(
            db,
            1,
            2,
            DERIVED_FROM,
            r#"{"derived_entry":2,"source_entry":1,"transformation":"instrumental"}"#,
        )
        .await;
        insert_edition_rel(
            db,
            2,
            3,
            DERIVED_FROM,
            r#"{"derived_entry":3,"source_entry":2,"transformation":["tv_size","named:x"]}"#,
        )
        .await;
        // 4 = cover of 1; 5 = live of 1: both their own works.
        insert_edition_rel(db, 1, 4, "cover", r#"{"derived_entry":4,"source_entry":1}"#).await;
        insert_edition_rel(
            db,
            1,
            5,
            DERIVED_FROM,
            r#"{"derived_entry":5,"source_entry":1,"transformation":"live"}"#,
        )
        .await;
        // 6 = instrumental of the cover: folds into the cover, not into 1.
        insert_edition_rel(
            db,
            4,
            6,
            "instrumental",
            r#"{"derived_entry":6,"source_entry":4}"#,
        )
        .await;

        let projection = mdb.edition_projection_for_display().await.unwrap();
        assert_eq!(projection.rank_target(1), 1);
        assert_eq!(projection.rank_target(2), 1);
        assert_eq!(projection.rank_target(3), 1);
        assert_eq!(projection.rank_target(4), 4, "a cover is its own work");
        assert_eq!(
            projection.rank_target(5),
            5,
            "a live version is its own work"
        );
        assert_eq!(projection.rank_target(6), 4);
    }

    /// A degenerate-marked edge with no recorded direction can't fold, and
    /// a direction cycle stops instead of looping.
    #[tokio::test]
    async fn rank_target_without_direction_or_with_cycle() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in 1..=4 {
            insert_entry(db, id).await;
        }
        insert_rel(db, 1, 2, "instrumental", 1.0).await;
        insert_edition_rel(
            db,
            3,
            4,
            DERIVED_FROM,
            r#"{"derived_entry":4,"source_entry":3,"transformation":"instrumental"}"#,
        )
        .await;
        insert_edition_rel(
            db,
            3,
            4,
            "instrumental",
            r#"{"derived_entry":3,"source_entry":4}"#,
        )
        .await;

        let projection = mdb.edition_projection_for_display().await.unwrap();
        assert_eq!(projection.rank_target(2), 2);
        let t = projection.rank_target(4);
        assert!(t == 3 || t == 4);
    }

    /// The manual setter replaces a wrong heuristic transformation (here
    /// unfolding a mislabelled instrumental), adds a direction to a manual
    /// edge that had none, and tombstones the superseded manual row.
    #[tokio::test]
    async fn set_edition_derivation_overrides_heuristic_and_manual_rows() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in 1..=5 {
            insert_entry(db, id).await;
        }
        insert_edition_rel(
            db,
            1,
            2,
            DERIVED_FROM,
            r#"{"derived_entry":2,"source_entry":1,"transformation":"instrumental"}"#,
        )
        .await;
        // 5 is the same identity as 1, with its own instrumental edge to 2.
        insert_rel(db, 1, 5, SAME_IDENTITY, 1.0).await;
        insert_edition_rel(
            db,
            2,
            5,
            DERIVED_FROM,
            r#"{"derived_entry":2,"source_entry":5,"transformation":"instrumental"}"#,
        )
        .await;
        entry_relation::Entity::insert(entry_relation::ActiveModel {
            entry_a: Set(3),
            entry_b: Set(4),
            kind: Set("instrumental".to_string()),
            confidence: Set(1.0),
            origin: Set("manual".to_string()),
            enabled: Set(true),
            extra: Set(None),
        })
        .exec(db)
        .await
        .unwrap();
        assert_eq!(
            mdb.edition_projection_for_display()
                .await
                .unwrap()
                .rank_target(2),
            1
        );

        mdb.set_edition_derivation(1, 2, Some("live"))
            .await
            .unwrap();
        mdb.set_edition_derivation(4, 3, Some("instrumental"))
            .await
            .unwrap();

        let projection = mdb.edition_projection_for_display().await.unwrap();
        assert_eq!(projection.rank_target(2), 2, "no longer an instrumental");
        assert_eq!(projection.rank_target(3), 4);
        assert_eq!(
            projection.edge_label(1, 2),
            Some((DERIVED_FROM, Some("live")))
        );
        let manual = entry_relation::Entity::find_by_id((3, 4, "instrumental".to_string()))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert!(!manual.enabled, "superseded by the derivation");
        assert!(mdb.set_edition_derivation(1, 1, None).await.is_err());
        assert!(
            mdb.set_edition_derivation(1, 5, None).await.is_err(),
            "same identity"
        );
    }

    /// Listened time only grows; skips (under `MIN_COUNTED_PLAY_SECONDS`)
    /// are neither counted nor exported; an export only sends growth.
    #[tokio::test]
    async fn play_log_counts_and_exports_growth() {
        let mdb = mem_db().await;
        let skip = mdb.start_play(7, 100).await.unwrap();
        let play = mdb.start_play(7, 200).await.unwrap();
        let other = mdb.start_play(8, 300).await.unwrap();
        assert!(mdb.set_play_listened(skip, 4.0).await.unwrap());
        assert!(mdb.set_play_listened(play, 60.0).await.unwrap());
        assert!(
            mdb.set_play_listened(play, 30.0).await.unwrap(),
            "stale report"
        );
        assert!(mdb.set_play_listened(other, 15.0).await.unwrap());
        assert!(!mdb.set_play_listened(999, 15.0).await.unwrap());
        assert!(mdb.set_play_listened(play, -1.0).await.is_err());

        let mut last = mdb.last_counted_plays(0).await.unwrap();
        last.sort_unstable();
        assert_eq!(last, vec![(7, 200), (8, 300)]);
        assert_eq!(mdb.last_counted_plays(250).await.unwrap(), vec![(8, 300)]);

        let pending = mdb.plays_pending_export("nrs").await.unwrap();
        assert_eq!(
            pending
                .iter()
                .map(|p| (p.play_id, p.listened_seconds))
                .collect::<Vec<_>>(),
            vec![(play, 60.0), (other, 15.0)]
        );
        mdb.record_play_exports("nrs", &[(play, 60.0)])
            .await
            .unwrap();
        mdb.record_play_exports("nrs", &[(play, 20.0)])
            .await
            .unwrap();
        mdb.set_play_listened(play, 90.0).await.unwrap();
        let pending = mdb.plays_pending_export("nrs").await.unwrap();
        assert_eq!(
            pending
                .iter()
                .map(|p| (p.play_id, p.exported_seconds))
                .collect::<Vec<_>>(),
            vec![(play, 60.0), (other, 0.0)]
        );
        assert_eq!(mdb.plays_pending_export("other").await.unwrap().len(), 2);

        let totals = mdb.play_totals(&[7], "nrs").await.unwrap();
        assert_eq!(
            totals,
            PlayTotals {
                plays: 1,
                listened_seconds: 90.0,
                exported_seconds: 60.0,
            }
        );
    }

    /// Endpoint order is normalized: a relation stored as (loser, x) with
    /// loser > x must come back as (x, winner) or (winner, x) with entry_a < entry_b.
    #[tokio::test]
    async fn merge_entries_normalizes_endpoint_order() {
        let mdb = mem_db().await;
        let db = &mdb.db;
        for id in [5i64, 10, 20] {
            insert_entry(db, id).await;
        }
        // (5, 20) where 5 will merge into 10 → becomes (10, 20).
        insert_rel(db, 5, 20, "alt", 0.6).await;
        mdb.merge_entries(5, 10).await.unwrap();

        let rows = entry_relation::Entity::find().all(db).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].entry_a, rows[0].entry_b), (10, 20));
        assert!(rows[0].entry_a < rows[0].entry_b, "endpoints normalized");
    }

    #[tokio::test]
    async fn a_chosen_display_name_is_one_per_component_and_survives_merges() {
        let mdb = mem_db().await;
        for id in [1i64, 2, 3] {
            insert_entry(&mdb.db, id).await;
        }
        mdb.set_display_name(1, &[1, 2], Some("Ado")).await.unwrap();
        // Naming another member of the component replaces it.
        mdb.set_display_name(2, &[1, 2], Some("ado")).await.unwrap();
        let names = mdb.display_names(&[1, 2, 3]).await.unwrap();
        assert_eq!(names, HashMap::from([(2, "ado".to_string())]));

        mdb.merge_entries(2, 3).await.unwrap();
        let names = mdb.display_names(&[1, 2, 3]).await.unwrap();
        assert_eq!(names, HashMap::from([(3, "ado".to_string())]));

        mdb.set_display_name(3, &[3], None).await.unwrap();
        assert!(mdb.display_names(&[3]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_credit_name_is_per_entry_and_artist_and_survives_merges() {
        let mdb = mem_db().await;
        for id in [1i64, 2, 10, 11] {
            insert_entry(&mdb.db, id).await;
        }
        // Track 1 credits artist 10 as a character; track 2 doesn't.
        mdb.set_credit_display_name(1, &[1], 10, &[10], Some("Moena (CV)"))
            .await
            .unwrap();
        assert_eq!(
            mdb.credit_display_names(&[1, 2]).await.unwrap(),
            [(1, 10, "Moena (CV)".to_string())]
        );
        // The artist merging into 11 carries the credit along.
        mdb.merge_entries(10, 11).await.unwrap();
        assert_eq!(
            mdb.credit_display_names(&[1]).await.unwrap(),
            [(1, 11, "Moena (CV)".to_string())]
        );
        mdb.set_credit_display_name(1, &[1], 11, &[11], None)
            .await
            .unwrap();
        assert!(mdb.credit_display_names(&[1]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn soft_identity_edges_are_reversible_and_cannot_link_wins() {
        let mdb = mem_db().await;
        for id in [1i64, 2, 3] {
            insert_entry(&mdb.db, id).await;
        }
        mdb.upsert_relation(1, 2, SAME_IDENTITY, 1.0, "user", None)
            .await
            .unwrap();
        mdb.upsert_relation(2, 3, SAME_IDENTITY, 0.9, "model", None)
            .await
            .unwrap();
        let projection = mdb.soft_identity_projection().await.unwrap();
        assert!(projection.are_same(1, 3));

        assert!(
            mdb.set_relation_enabled(2, 3, SAME_IDENTITY, false)
                .await
                .unwrap()
        );
        let projection = mdb.soft_identity_projection().await.unwrap();
        assert!(projection.are_same(1, 2));
        assert!(!projection.are_same(1, 3));

        mdb.upsert_relation(1, 3, DIFFERENT_IDENTITY, 1.0, "user", None)
            .await
            .unwrap();
        mdb.upsert_relation(2, 3, SAME_IDENTITY, 0.9, "model", None)
            .await
            .unwrap();
        let projection = mdb.soft_identity_projection().await.unwrap();
        assert!(projection.are_same(1, 2));
        assert!(projection.are_different(2, 3));
        assert!(!projection.are_same(1, 3));
        assert_eq!(projection.conflicts.len(), 1);
        assert_eq!(projection.conflicts[0].same_edge, (2, 3));
        assert_eq!(projection.conflicts[0].different_edge, (1, 3));
    }

    #[tokio::test]
    async fn provider_edition_relation_is_cannot_link() {
        let mdb = mem_db().await;
        for id in [1i64, 2, 3] {
            insert_entry(&mdb.db, id).await;
        }
        mdb.upsert_relation(1, 2, "cover", 1.0, PROVIDER_ORIGIN, None)
            .await
            .unwrap();
        // A heuristic edition relation is a candidate, not a cannot-link.
        mdb.upsert_relation(2, 3, DERIVED_FROM, 0.9, "heuristic", None)
            .await
            .unwrap();
        // Joining the cover's two sides through 3 must lose to the cover.
        mdb.upsert_relation(1, 3, SAME_IDENTITY, 0.9, "model", None)
            .await
            .unwrap();
        mdb.upsert_relation(2, 3, SAME_IDENTITY, 0.9, "model", None)
            .await
            .unwrap();
        let projection = mdb.soft_identity_projection().await.unwrap();
        assert!(projection.are_different(1, 2));
        assert!(!projection.are_same(1, 2));
        assert_eq!(projection.conflicts.len(), 1);
        assert_eq!(projection.conflicts[0].different_edge, (1, 2));
    }

    #[tokio::test]
    async fn feedback_is_append_only_and_toggles_soft_identity() {
        let mdb = mem_db().await;
        for id in [1i64, 2] {
            insert_entry(&mdb.db, id).await;
        }
        let same_id = mdb
            .record_identity_feedback(NewDedupFeedback {
                entry_a: 2,
                entry_b: 1,
                judgment: IdentityJudgment::Same,
                origin: "user".into(),
                model_version: Some("model-1".into()),
                probability: Some(0.9),
                candidate_channels: Some("exact_name".into()),
                features: Some("{\"name_exact\":1.0}".into()),
                evidence: Some("{\"left\":{},\"right\":{}}".into()),
                note: None,
                supersedes_id: None,
            })
            .await
            .unwrap();
        assert!(mdb.soft_identity_projection().await.unwrap().are_same(1, 2));

        let different_id = mdb
            .record_identity_feedback(NewDedupFeedback {
                entry_a: 1,
                entry_b: 2,
                judgment: IdentityJudgment::Different,
                origin: "user".into(),
                model_version: Some("model-1".into()),
                probability: Some(0.9),
                candidate_channels: None,
                features: None,
                evidence: None,
                note: Some("wrong artist".into()),
                supersedes_id: Some(same_id),
            })
            .await
            .unwrap();
        let projection = mdb.soft_identity_projection().await.unwrap();
        assert!(!projection.are_same(1, 2));
        assert!(projection.are_different(1, 2));

        mdb.record_identity_feedback(NewDedupFeedback {
            entry_a: 1,
            entry_b: 2,
            judgment: IdentityJudgment::Unsure,
            origin: "user".into(),
            model_version: None,
            probability: None,
            candidate_channels: None,
            features: None,
            evidence: None,
            note: Some("retracted".into()),
            supersedes_id: Some(different_id),
        })
        .await
        .unwrap();
        let projection = mdb.soft_identity_projection().await.unwrap();
        assert!(!projection.are_same(1, 2));
        assert!(!projection.are_different(1, 2));
        let feedback = dedup_feedback::Entity::find().all(&mdb.db).await.unwrap();
        assert_eq!(feedback.len(), 3, "corrections append instead of overwrite");
    }

    fn alias(name: &str) -> crate::providers::types::Alias {
        crate::providers::types::Alias {
            name: name.to_string(),
            source: "youtube".to_string(),
            locale: None,
            extra: serde_json::Value::Null,
            primary: true,
            demoted: false,
        }
    }

    /// A track's songs (as MusicBrainz works) land in `track_extra`, and
    /// their count in `num_tracks`; a track with no works leaves both NULL.
    #[tokio::test]
    async fn upsert_pair_stores_track_works_and_song_count() {
        let mdb = mem_db().await;
        let entry = mdb.insert_entry(None).await.unwrap();
        let track = |songs: Vec<Vec<String>>| EntrySpecificData::Track {
            duration_ms: vec![],
            positions: Default::default(),
            songs,
            credits: vec![],
        };
        mdb.upsert_pair(
            "musicbrainz",
            "stream",
            entry,
            None,
            &track(vec![
                vec!["w1".to_string(), "w1-ja".to_string()],
                vec!["w2".to_string()],
            ]),
            None,
        )
        .await
        .unwrap();
        mdb.upsert_pair("youtube", "plain", entry, None, &track(vec![]), None)
            .await
            .unwrap();

        let row = |id: &'static str| {
            let db = &mdb.db;
            async move {
                entry_source::Entity::find()
                    .filter(entry_source::Column::Identifier.eq(id))
                    .one(db)
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let stream = row("stream").await;
        assert_eq!(stream.num_tracks, Some(2));
        assert_eq!(
            stream.track_extra.as_deref(),
            Some(r#"{"songs":[["w1","w1-ja"],["w2"]]}"#)
        );
        let plain = row("plain").await;
        assert_eq!((plain.num_tracks, plain.track_extra), (None, None));

        let credits = vec![TextCredit {
            role: "Composer, Lyricist".into(),
            name: "ゆう。".into(),
        }];
        let topic = EntrySpecificData::Track {
            duration_ms: vec![],
            positions: Default::default(),
            songs: vec![],
            credits: credits.clone(),
        };
        mdb.upsert_pair("youtube", "topic", entry, None, &topic, None)
            .await
            .unwrap();
        let topic = row("topic").await;
        assert_eq!(topic.num_tracks, None);
        let extra = topic.track_extra.as_deref();
        assert_eq!(text_credits_from_track_extra(extra), credits);
        assert!(songs_from_track_extra(extra).is_empty());

        let members = vec![GroupMember {
            identifier: "https://musicbrainz.org/artist/m".into(),
            name: "Member".into(),
        }];
        let group = PairColumns::of(&EntrySpecificData::Artist {
            members: members.clone(),
        });
        assert_eq!(
            members_from_track_extra(group.track_extra.as_deref()),
            members
        );
    }

    /// A demoted alias (a raw name a cleanup rule replaced) is stored, and
    /// kept apart from a same-named live one, but no reader sees it.
    #[tokio::test]
    async fn demoted_aliases_are_stored_but_never_read() {
        let mdb = mem_db().await;
        let entry = mdb.insert_entry(None).await.unwrap();
        mdb.upsert_pair(
            "youtube",
            "p1",
            entry,
            None,
            &EntrySpecificData::Release {
                release_type: None,
                num_discs: None,
                num_tracks: None,
            },
            None,
        )
        .await
        .unwrap();
        let aliases = crate::providers::types::Alias::cleaned(
            "youtube",
            "Album - Going My Way",
            &["Going My Way"],
            true,
        );
        for _ in 0..2 {
            mdb.insert_aliases_for_pair("youtube", "p1", &aliases, None)
                .await
                .unwrap();
        }
        assert_eq!(alias_count(&mdb).await, 2);

        let pair = ("youtube".to_string(), "p1".to_string());
        let rows = mdb
            .alias_rows_for_pairs(std::slice::from_ref(&pair))
            .await
            .unwrap();
        let names: Vec<_> = rows.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Going My Way"]);
        assert_eq!(mdb.all_alias_rows().await.unwrap().len(), 1);
        assert_eq!(
            mdb.pair_titles(std::slice::from_ref(&pair)).await.unwrap()[&pair],
            "Going My Way"
        );
        assert_eq!(
            mdb.search_entry_ids_by_alias("going", 10).await.unwrap(),
            vec![entry]
        );
        assert!(
            mdb.search_entry_ids_by_alias("album", 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            mdb.search_entry_ids_by_alias("- ", 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn search_entry_ids_by_alias_matches_substring_case_insensitively() {
        let mdb = mem_db().await;
        let matching = mdb.insert_entry(None).await.unwrap();
        mdb.upsert_pair(
            "youtube",
            "v1",
            matching,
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
        mdb.insert_aliases_for_pair("youtube", "v1", &[alias("Ridiculous Fervor")], None)
            .await
            .unwrap();

        let other = mdb.insert_entry(None).await.unwrap();
        mdb.upsert_pair(
            "youtube",
            "v2",
            other,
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
        mdb.insert_aliases_for_pair("youtube", "v2", &[alias("Totally Different")], None)
            .await
            .unwrap();

        let ids = mdb
            .search_entry_ids_by_alias("ridiculous", 10)
            .await
            .unwrap();
        assert_eq!(ids, vec![matching]);

        assert!(
            mdb.search_entry_ids_by_alias("", 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            mdb.search_entry_ids_by_alias("no such song", 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn search_entry_ids_by_alias_of_type_keeps_that_type() {
        let mdb = mem_db().await;
        let track = mdb.insert_entry(Some(EntryType::Track)).await.unwrap();
        mdb.upsert_pair(
            "youtube",
            "v1",
            track,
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
        mdb.insert_aliases_for_pair("youtube", "v1", &[alias("Fervor")], None)
            .await
            .unwrap();
        let release = mdb.insert_entry(Some(EntryType::Release)).await.unwrap();
        mdb.upsert_pair(
            "spotify",
            "a1",
            release,
            None,
            &EntrySpecificData::Release {
                release_type: None,
                num_discs: None,
                num_tracks: None,
            },
            None,
        )
        .await
        .unwrap();
        mdb.insert_aliases_for_pair("spotify", "a1", &[alias("Fervor")], None)
            .await
            .unwrap();

        // The FTS path and the short-query LIKE fallback.
        for query in ["fervor", "fe"] {
            let mut all = mdb
                .search_entry_ids_by_alias_of_type(query, None, 10)
                .await
                .unwrap();
            all.sort();
            assert_eq!(all, vec![track, release], "{query}");
            assert_eq!(
                mdb.search_entry_ids_by_alias_of_type(query, Some("release"), 10)
                    .await
                    .unwrap(),
                vec![release],
                "{query}"
            );
        }
    }

    #[tokio::test]
    async fn search_entry_ids_by_alias_falls_back_for_short_queries() {
        let mdb = mem_db().await;
        let matching = mdb.insert_entry(None).await.unwrap();
        mdb.upsert_pair(
            "youtube",
            "v1",
            matching,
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
        mdb.insert_aliases_for_pair("youtube", "v1", &[alias("Ab Ordinary Name")], None)
            .await
            .unwrap();

        // Below the trigram tokenizer's 3-character minimum, so this exercises
        // the plain LIKE fallback rather than the FTS index.
        let ids = mdb.search_entry_ids_by_alias("ab", 10).await.unwrap();
        assert_eq!(ids, vec![matching]);
    }

    #[tokio::test]
    async fn search_entry_ids_by_alias_ranks_denser_match_first() {
        let mdb = mem_db().await;
        let exact = mdb.insert_entry(None).await.unwrap();
        mdb.upsert_pair(
            "youtube",
            "exact",
            exact,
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
        mdb.insert_aliases_for_pair("youtube", "exact", &[alias("Foo")], None)
            .await
            .unwrap();

        let padded = mdb.insert_entry(None).await.unwrap();
        mdb.upsert_pair(
            "youtube",
            "padded",
            padded,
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
        mdb.insert_aliases_for_pair(
            "youtube",
            "padded",
            &[alias("Foo Bar Baz Quux Something Else Entirely")],
            None,
        )
        .await
        .unwrap();

        let ids = mdb.search_entry_ids_by_alias("foo", 10).await.unwrap();
        assert_eq!(
            ids,
            vec![exact, padded],
            "bm25 should rank the shorter, denser match first"
        );
    }

    /// Simulates opening a pre-FTS database: writes an `entry_alias` row
    /// directly against a fresh connection (bypassing `MusicDb::new`, so
    /// there's no trigger yet to index it), then opens it through
    /// `MusicDb::new` and checks the backfill picks the row up.
    #[tokio::test]
    async fn search_entry_ids_by_alias_backfills_preexisting_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("preexisting.db");
        let db_url = format!("sqlite://{}?mode=rwc", db_path.display());

        {
            let db = Database::connect(&db_url).await.unwrap();
            db.get_schema_registry("musiclib_rs::musicdb::*")
                .sync(&db)
                .await
                .unwrap();
            entry::Entity::insert(entry::ActiveModel {
                id: Set(1),
                entry_type: Set("track".to_string()),
                ..Default::default()
            })
            .exec(&db)
            .await
            .unwrap();
            entry_source::Entity::insert(entry_source::ActiveModel {
                source: Set("youtube".to_string()),
                identifier: Set("v1".to_string()),
                entry_id: Set(1),
                release_date: Set(None),
                fetched_at: Set(Some(0)),
                gone_at: Set(None),
                duration_ms: Set(None),
                duration_ms_all: Set(None),
                track_extra: Set(None),
                release_type: Set(None),
                num_discs: Set(None),
                num_tracks: Set(None),
                primary_type: Set(None),
                run_id: Set(None),
            })
            .exec(&db)
            .await
            .unwrap();
            entry_alias::Entity::insert(entry_alias::ActiveModel {
                id: sea_orm::ActiveValue::NotSet,
                source: Set("youtube".to_string()),
                identifier: Set("v1".to_string()),
                name: Set("Preexisting Alias".to_string()),
                locale: Set(None),
                extra: Set(None),
                primary: Set(true),
                demoted: Set(false),
                run_id: Set(None),
            })
            .exec(&db)
            .await
            .unwrap();
        }

        let mdb = MusicDb::new(&db_url).await.unwrap();
        let ids = mdb
            .search_entry_ids_by_alias("preexisting", 10)
            .await
            .unwrap();
        assert_eq!(ids, vec![1]);
    }

    #[tokio::test]
    async fn main_artist_credits_exclude_non_artist_targets() {
        let mdb = mem_db().await;
        let release = mdb.insert_entry(Some(EntryType::Release)).await.unwrap();
        mdb.upsert_stub_pair("musicbrainz", "release", release, None, None)
            .await
            .unwrap();

        let mut artist_id = 0;
        for (identifier, kind) in [
            ("track", Some(EntryType::Track)),
            ("artist", Some(EntryType::Artist)),
            ("other-release", Some(EntryType::Release)),
            ("release-group", Some(EntryType::ReleaseGroup)),
            ("unknown", None),
        ] {
            let id = mdb.insert_entry(kind).await.unwrap();
            mdb.upsert_stub_pair("musicbrainz", identifier, id, None, None)
                .await
                .unwrap();
            if identifier == "artist" {
                artist_id = id;
            }
            mdb.insert_contribution(
                "musicbrainz",
                "release",
                "musicbrainz",
                identifier,
                &Contribution {
                    role: "listed_artist".into(),
                    main_artist: true,
                    source: "musicbrainz".into(),
                    extra: serde_json::json!({"credited_name": "Singer", "index": 0}),
                },
                None,
            )
            .await
            .unwrap();
        }

        // Keep repeated, differently credited appearances of a real artist.
        mdb.insert_contribution(
            "musicbrainz",
            "release",
            "musicbrainz",
            "artist",
            &Contribution {
                role: "listed_artist".into(),
                main_artist: true,
                source: "musicbrainz".into(),
                extra: serde_json::json!({"credited_name": "Alias", "index": 1}),
            },
            None,
        )
        .await
        .unwrap();

        let credits: Vec<_> = mdb
            .main_artist_credits(&[release])
            .await
            .unwrap()
            .into_iter()
            .map(|(_, c)| c)
            .collect();
        assert_eq!(credits.len(), 2);
        assert!(credits.iter().all(|c| c.artist_entry_id == artist_id));
        assert_eq!(credits[0].credited_name.as_deref(), Some("Singer"));
        assert_eq!(credits[1].credited_name.as_deref(), Some("Alias"));
    }

    fn contribution_row(role: &str, extra: Option<&str>) -> contribution::ActiveModel {
        contribution::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            source: Set("spotify".to_string()),
            identifier: Set("track1".to_string()),
            artist_source: Set("spotify".to_string()),
            artist_identifier: Set("artist1".to_string()),
            role: Set(role.to_string()),
            main_artist: Set(true),
            extra: Set(extra.map(str::to_owned)),
            run_id: Set(None),
        }
    }

    async fn contribution_count(mdb: &MusicDb) -> u64 {
        use sea_orm::PaginatorTrait;
        contribution::Entity::find().count(&mdb.db).await.unwrap()
    }

    /// Re-inserting an identical contribution (a re-import, or the same edge
    /// pushed twice in one run) keeps a single row.
    #[tokio::test]
    async fn insert_contribution_is_idempotent() {
        let mdb = mem_db().await;
        let contrib = Contribution {
            role: "performer".to_string(),
            main_artist: true,
            extra: serde_json::Value::Null,
            source: "spotify".into(),
        };
        for run_id in [None, Some(7)] {
            mdb.insert_contribution("spotify", "track1", "spotify", "artist1", &contrib, run_id)
                .await
                .unwrap();
        }
        assert_eq!(contribution_count(&mdb).await, 1);

        let other_role = Contribution {
            role: "composer".to_string(),
            ..contrib
        };
        mdb.insert_contribution("spotify", "track1", "spotify", "artist1", &other_role, None)
            .await
            .unwrap();
        assert_eq!(contribution_count(&mdb).await, 2);
    }

    /// Opening a pre-v2 database collapses duplicate contributions (treating
    /// a NULL `extra` like the `'null'` the importer writes) and enforces
    /// uniqueness from then on.
    #[tokio::test]
    async fn contribution_migration_collapses_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("dup_contributions.db");
        let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
        {
            let db = Database::connect(&db_url).await.unwrap();
            db.get_schema_registry("musiclib_rs::musicdb::*")
                .sync(&db)
                .await
                .unwrap();
            for row in [
                contribution_row("performer", Some("null")),
                contribution_row("performer", Some("null")),
                contribution_row("performer", None),
                contribution_row("composer", Some("null")),
            ] {
                contribution::Entity::insert(row).exec(&db).await.unwrap();
            }
        }

        let mdb = MusicDb::new(&db_url).await.unwrap();
        assert_eq!(contribution_count(&mdb).await, 2);

        let kept = contribution::Entity::find()
            .order_by_asc(contribution::Column::Id)
            .all(&mdb.db)
            .await
            .unwrap();
        assert_eq!(kept[0].id, 1, "the oldest duplicate survives");

        // Re-inserting through the importer's path is a no-op, and stays one
        // after the DB is opened again (schema sync on open must not undo it).
        drop(mdb);
        let mdb = MusicDb::new(&db_url).await.unwrap();
        let contrib = Contribution {
            role: "performer".to_string(),
            main_artist: true,
            extra: serde_json::Value::Null,
            source: "spotify".into(),
        };
        mdb.insert_contribution("spotify", "track1", "spotify", "artist1", &contrib, None)
            .await
            .unwrap();
        assert_eq!(contribution_count(&mdb).await, 2);
    }

    #[tokio::test]
    async fn contribution_migration_removes_non_artists_and_preserves_real_credits() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = format!("sqlite://{}?mode=rwc", dir.path().join("v10.db").display());
        let (parent, expected, sources, children, names) = {
            let mdb = MusicDb::new(&db_url).await.unwrap();
            let parent = mdb.insert_entry(Some(EntryType::Release)).await.unwrap();
            mdb.upsert_stub_pair("musicbrainz", "parent", parent, None, None)
                .await
                .unwrap();
            for (identifier, kind) in [
                ("track", Some(EntryType::Track)),
                ("release", Some(EntryType::Release)),
                ("group", Some(EntryType::ReleaseGroup)),
                ("artist", Some(EntryType::Artist)),
                ("unknown", None),
            ] {
                let id = mdb.insert_entry(kind).await.unwrap();
                mdb.upsert_stub_pair("musicbrainz", identifier, id, None, None)
                    .await
                    .unwrap();
                if identifier == "artist" {
                    mdb.set_credit_display_name(parent, &[parent], id, &[id], Some("Chosen name"))
                        .await
                        .unwrap();
                }
            }
            mdb.insert_child_edge(
                "musicbrainz",
                "parent",
                "musicbrainz",
                "track",
                None,
                Some(1),
                None,
            )
            .await
            .unwrap();
            for identifier in [
                "track",
                "release",
                "group",
                "artist",
                "unknown",
                "unresolved",
            ] {
                for source in ["musicbrainz", "discogs"] {
                    for (role, main_artist) in [("listed_artist", true), ("composer", false)] {
                        mdb.insert_contribution(
                            source,
                            "parent",
                            "musicbrainz",
                            identifier,
                            &Contribution {
                                source: source.into(),
                                role: role.into(),
                                main_artist,
                                extra: serde_json::json!({"credited_name": "Singer", "index": 0}),
                            },
                            None,
                        )
                        .await
                        .unwrap();
                    }
                }
            }
            let expected: Vec<_> = contribution::Entity::find()
                .order_by_asc(contribution::Column::Id)
                .all(&mdb.db)
                .await
                .unwrap()
                .into_iter()
                .filter(|c| {
                    matches!(
                        c.artist_identifier.as_str(),
                        "artist" | "unknown" | "unresolved"
                    )
                })
                .collect();
            let sources = entry_source::Entity::find().all(&mdb.db).await.unwrap();
            let children = entry_child::Entity::find().all(&mdb.db).await.unwrap();
            let names = mdb.credit_display_names(&[parent]).await.unwrap();
            mdb.db
                .execute_unprepared("PRAGMA user_version = 10;")
                .await
                .unwrap();
            (parent, expected, sources, children, names)
        };

        // Reopening runs the real upgrade; a second open must be a no-op.
        for _ in 0..2 {
            let mdb = MusicDb::new(&db_url).await.unwrap();
            assert_eq!(
                contribution::Entity::find()
                    .order_by_asc(contribution::Column::Id)
                    .all(&mdb.db)
                    .await
                    .unwrap(),
                expected
            );
            assert_eq!(
                entry_source::Entity::find().all(&mdb.db).await.unwrap(),
                sources
            );
            assert_eq!(
                entry_child::Entity::find().all(&mdb.db).await.unwrap(),
                children
            );
            assert_eq!(mdb.credit_display_names(&[parent]).await.unwrap(), names);
            let version: i64 = mdb
                .db
                .query_one_raw(Statement::from_string(
                    mdb.db.get_database_backend(),
                    "PRAGMA user_version",
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get("", "user_version")
                .unwrap();
            assert_eq!(version, 13);
        }
    }

    async fn alias_count(mdb: &MusicDb) -> u64 {
        use sea_orm::PaginatorTrait;
        entry_alias::Entity::find().count(&mdb.db).await.unwrap()
    }

    /// Re-inserting the same aliases (a re-import, or a stub's listing name
    /// seen once per reference) keeps one row each, NULL locale included,
    /// and search still finds the entry.
    #[tokio::test]
    async fn insert_aliases_for_pair_is_idempotent() {
        let mdb = mem_db().await;
        let entry_id = mdb.insert_entry(None).await.unwrap();
        mdb.upsert_pair(
            "youtube",
            "v1",
            entry_id,
            None,
            &EntrySpecificData::Artist { members: vec![] },
            None,
        )
        .await
        .unwrap();
        for _ in 0..3 {
            mdb.insert_aliases_for_pair(
                "youtube",
                "v1",
                &[alias("Watame"), alias("角巻わため")],
                None,
            )
            .await
            .unwrap();
        }
        assert_eq!(alias_count(&mdb).await, 2);
        assert_eq!(
            mdb.search_entry_ids_by_alias("watame", 10).await.unwrap(),
            vec![entry_id]
        );
    }

    /// Opening a pre-v3 database collapses duplicate aliases (NULL locales
    /// compare equal) and rebuilds the FTS index over what's left.
    #[tokio::test]
    async fn alias_migration_collapses_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("dup_aliases.db");
        let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
        {
            let mdb = MusicDb::new(&db_url).await.unwrap();
            let entry_id = mdb.insert_entry(None).await.unwrap();
            mdb.upsert_pair(
                "youtube",
                "v1",
                entry_id,
                None,
                &EntrySpecificData::Artist { members: vec![] },
                None,
            )
            .await
            .unwrap();
            // Simulate the pre-v3 state: duplicate rows written by the old,
            // unchecked insert.
            sea_orm::ConnectionTrait::execute_unprepared(&mdb.db, "PRAGMA user_version = 2;")
                .await
                .unwrap();
            for _ in 0..3 {
                entry_alias::Entity::insert(entry_alias::ActiveModel {
                    id: sea_orm::ActiveValue::NotSet,
                    source: Set("youtube".to_string()),
                    identifier: Set("v1".to_string()),
                    name: Set("Watame".to_string()),
                    locale: Set(None),
                    extra: Set(Some("null".to_string())),
                    primary: Set(true),
                    demoted: Set(false),
                    run_id: Set(None),
                })
                .exec(&mdb.db)
                .await
                .unwrap();
            }
            assert_eq!(alias_count(&mdb).await, 3);
        }

        let mdb = MusicDb::new(&db_url).await.unwrap();
        assert_eq!(alias_count(&mdb).await, 1);
        assert_eq!(
            mdb.search_entry_ids_by_alias("watame", 10)
                .await
                .unwrap()
                .len(),
            1
        );
        mdb.insert_aliases_for_pair("youtube", "v1", &[alias("Watame")], None)
            .await
            .unwrap();
        assert_eq!(alias_count(&mdb).await, 1);
    }

    /// Opening a pre-v4 database rebuilds `entry_source` with a nullable
    /// `fetched_at` (keeping rows and indexes), and marks rows that were never
    /// fetched (no metadata, aliases or outgoing edges) as stubs.
    /// A DB created empty records every link from the start, so its links
    /// are complete; one that already had pairs when links started being
    /// recorded is not, until a backfill says so.
    #[tokio::test]
    async fn links_complete_only_for_a_db_created_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = format!("sqlite://{}?mode=rwc", dir.path().join("old.db").display());
        {
            let mdb = MusicDb::new(&db_url).await.unwrap();
            assert_eq!(
                mdb.setting(LINKS_COMPLETE).await.unwrap().as_deref(),
                Some("1")
            );
            // Pretend it predates `pair_link`: pairs, no setting, version 8.
            let id = mdb.insert_entry(Some(EntryType::Track)).await.unwrap();
            mdb.upsert_stub_pair("isrc", "JPX000000001", id, None, None)
                .await
                .unwrap();
            sea_orm::ConnectionTrait::execute_unprepared(
                &mdb.db,
                "DELETE FROM setting; PRAGMA user_version = 8;",
            )
            .await
            .unwrap();
        }
        let mdb = MusicDb::new(&db_url).await.unwrap();
        assert_eq!(
            mdb.setting(LINKS_COMPLETE).await.unwrap().as_deref(),
            Some("0")
        );
    }

    #[tokio::test]
    async fn stub_migration_nulls_fetched_at_for_unfetched_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pre_stub.db");
        let db_url = format!("sqlite://{}?mode=rwc", db_path.display());
        {
            let db = Database::connect(&db_url).await.unwrap();
            // The pre-v4 DDL, as created by the old model.
            sea_orm::ConnectionTrait::execute_unprepared(
                &db,
                "CREATE TABLE \"entry_source\" ( \"source\" varchar NOT NULL, \"identifier\" varchar NOT NULL, \
                 \"entry_id\" integer NOT NULL, \"release_date\" varchar, \"fetched_at\" integer NOT NULL, \
                 \"duration_ms\" integer, \"duration_ms_all\" varchar, \"release_type\" varchar, \
                 \"num_discs\" integer, \"num_tracks\" integer, \"primary_type\" varchar, \"run_id\" integer, \
                 CONSTRAINT \"pk-entry_source\" PRIMARY KEY (\"source\", \"identifier\") );
                 INSERT INTO entry_source (source, identifier, entry_id, fetched_at, duration_ms)
                     VALUES ('spotify', 'fetched', 1, 5, 180000);
                 INSERT INTO entry_source (source, identifier, entry_id, fetched_at)
                     VALUES ('isrc', 'JPX000000001', 1, 5);",
            )
            .await
            .unwrap();
        }

        let mdb = MusicDb::new(&db_url).await.unwrap();
        let rows = mdb.all_source_rows().await.unwrap();
        let fetched_at = |id: &str| rows.iter().find(|r| r.identifier == id).unwrap().fetched_at;
        assert_eq!(fetched_at("fetched"), Some(5));
        assert_eq!(fetched_at("JPX000000001"), None);

        let backend = mdb.db.get_database_backend();
        let table_sql: String = mdb
            .db
            .query_one_raw(Statement::from_string(
                backend,
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'entry_source'"
                    .to_string(),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "sql")
            .unwrap();
        assert!(
            !table_sql.contains("NOT NULL, \"duration_ms\""),
            "{table_sql}"
        );
        assert!(table_sql.contains("\"entry_source\""), "{table_sql}");
        let index_count: i64 = mdb
            .db
            .query_one_raw(Statement::from_string(
                backend,
                "SELECT count(*) AS n FROM sqlite_master \
                 WHERE type = 'index' AND name = 'idx_entry_source_entry_id'"
                    .to_string(),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "n")
            .unwrap();
        assert_eq!(index_count, 1, "indexes survive the rebuild");

        // New stubs can now be written with a NULL fetched_at.
        mdb.upsert_stub_pair("spotify", "new_stub", 1, Some(1000), None)
            .await
            .unwrap();
    }

    /// Dedup must survive reopening the DB: `MusicDb::new` runs SeaORM schema
    /// sync, which drops undeclared unique indexes, so nothing may depend on
    /// one. (An earlier build did, and the second open of a fresh DB broke
    /// every insert with "ON CONFLICT clause does not match".)
    #[tokio::test]
    async fn dedup_survives_reopening_the_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("reopen.db").display()
        );
        let contrib = Contribution {
            role: "performer".to_string(),
            main_artist: true,
            extra: serde_json::Value::Null,
            source: "spotify".into(),
        };
        for _ in 0..3 {
            let mdb = MusicDb::new(&db_url).await.unwrap();
            mdb.upsert_pair(
                "youtube",
                "v1",
                1,
                None,
                &EntrySpecificData::Artist { members: vec![] },
                None,
            )
            .await
            .unwrap();
            mdb.insert_contribution("spotify", "track1", "spotify", "artist1", &contrib, None)
                .await
                .unwrap();
            mdb.insert_aliases_for_pair("youtube", "v1", &[alias("Watame")], None)
                .await
                .unwrap();
            mdb.upsert_stub_pair("spotify", "stub", 1, Some(1000), None)
                .await
                .unwrap();
            mdb.insert_stub_alias("spotify", "stub", "Stub Name", None)
                .await
                .unwrap();
            assert_eq!(contribution_count(&mdb).await, 1);
            assert_eq!(alias_count(&mdb).await, 2);
        }
    }

    /// An entry needs soft-dedup once its pairs change: a pair added, moved
    /// in or out, or merged in. Rewriting a pair's metadata in place doesn't
    /// count, and neither does a change from before the check started.
    #[tokio::test]
    async fn pair_changes_mark_entries_for_softmatch() {
        let mdb = &mem_db().await;
        let track = || EntrySpecificData::Track {
            duration_ms: vec![1000],
            positions: Default::default(),
            songs: vec![],
            credits: vec![],
        };
        let changed = || async { mdb.entries_changed_since_softmatch().await.unwrap() };
        // Checked now; the next change lands a few ms later.
        let check = |ids: Vec<i64>| async move {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64;
            mdb.mark_softmatch_checked(&ids, now + 1).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        };
        let a = mdb.insert_entry(Some(EntryType::Track)).await.unwrap();
        let b = mdb.insert_entry(Some(EntryType::Track)).await.unwrap();
        assert!(changed().await.is_empty(), "no pairs yet");

        mdb.upsert_pair("youtube", "a", a, None, &track(), None)
            .await
            .unwrap();
        mdb.upsert_stub_pair("spotify", "b", b, None, None)
            .await
            .unwrap();
        let mut ids = changed().await;
        ids.sort();
        assert_eq!(ids, [a, b]);
        check(ids).await;
        assert!(changed().await.is_empty());

        // Fetching a stub, or a pair again, keeps its entry.
        mdb.upsert_pair("spotify", "b", b, Some("2020"), &track(), None)
            .await
            .unwrap();
        mdb.upsert_pair("youtube", "a", a, None, &track(), None)
            .await
            .unwrap();
        assert!(changed().await.is_empty());

        // A check started after the change covers it; one started before
        // doesn't.
        mdb.upsert_stub_pair("musicbrainz", "a", a, None, None)
            .await
            .unwrap();
        assert_eq!(changed().await, [a]);
        mdb.mark_softmatch_checked(&[a], 0).await.unwrap();
        assert_eq!(changed().await, [a]);
        check(vec![a]).await;

        mdb.set_pair_entry("musicbrainz", "a", b).await.unwrap();
        let mut ids = changed().await;
        ids.sort();
        assert_eq!(ids, [a, b]);
        check(ids).await;

        mdb.merge_entries(a, b).await.unwrap();
        assert_eq!(changed().await, [b]);
    }

    /// `display_projections_around` must agree with the global display
    /// projections on every entry it covers — including a same-edge the
    /// global pass rejects because a provider cover cannot-links its sides.
    #[tokio::test]
    async fn local_display_projections_match_global() {
        let mdb = mem_db().await;
        for id in 1..=9i64 {
            insert_entry(&mdb.db, id).await;
        }
        let rels: &[(i64, i64, &str, &str, Option<&str>)] = &[
            (1, 2, SAME_IDENTITY, "user", None),
            (2, 3, "variant", "heuristic", None),
            (
                3,
                4,
                DERIVED_FROM,
                "heuristic",
                Some(r#"{"derived_entry":4,"transformation":"instrumental"}"#),
            ),
            (
                5,
                6,
                "cover",
                PROVIDER_ORIGIN,
                Some(r#"{"derived_entry":6}"#),
            ),
            (5, 7, SAME_IDENTITY, "heuristic", None),
            (6, 7, SAME_IDENTITY, "heuristic", None),
            (8, 9, SAME_IDENTITY, "heuristic", None),
        ];
        for &(a, b, kind, origin, extra) in rels {
            mdb.upsert_relation(a, b, kind, 0.9, origin, extra)
                .await
                .unwrap();
        }
        let global_identity = mdb.soft_identity_projection_for_display().await.unwrap();
        let global_editions = mdb.edition_projection_for_display().await.unwrap();
        assert_eq!(global_identity.conflicts.len(), 1, "5-6 cover blocks 5-7-6");

        for seed in 1..=9i64 {
            let (identity, editions) = mdb.display_projections_around(&[seed]).await.unwrap();
            for id in 1..=9i64 {
                let Some(canonical) = identity.component_of(id) else {
                    continue;
                };
                assert_eq!(
                    Some(canonical),
                    global_identity.component_of(id),
                    "seed {seed} id {id}"
                );
                assert_eq!(
                    identity.members_by_component.get(&canonical),
                    global_identity.members_by_component.get(&canonical),
                );
                assert_eq!(
                    editions.members_of(canonical),
                    global_editions.members_of(canonical)
                );
                assert_eq!(
                    editions.default_member_of(canonical),
                    global_editions.default_member_of(canonical),
                );
            }
        }
    }
}
