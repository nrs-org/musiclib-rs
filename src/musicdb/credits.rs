//! The user's edits to an entry's credits, and the credits that result.
//!
//! `contribution` holds what providers state and is replaced by every
//! re-import of a pair, so edits live beside it in `credit_edit`, keyed by
//! the same source pairs: they outlast re-imports, and follow their pair
//! when entries merge or split. A `hide` row suppresses one provider credit
//! (artist and role on one pair) for as long as the provider states it; an
//! `add` row is a credit of the user's own.
//!
//! What the user sees reads `effective_credit` (provider rows minus hidden
//! plus added); importing and matching read `contribution`, so an edit never
//! changes what gets merged.

use sea_orm::{ActiveValue::Set, ConnectionTrait, EntityTrait, Statement};

use super::{ContribRow, Error, MusicDb, batch, begin_write};

mod credit_edit {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "credit_edit")]
    pub struct Model {
        /// The credited entry's pair.
        #[sea_orm(primary_key, auto_increment = false)]
        pub source: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub identifier: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub artist_source: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub artist_identifier: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub role: String,
        /// `hide` or `add`.
        #[sea_orm(primary_key, auto_increment = false)]
        pub action: String,
        /// Only meaningful for `add`.
        pub main_artist: bool,
        /// Unix seconds.
        pub created_at: i64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

const HIDE: &str = "hide";
const ADD: &str = "add";

/// Added credits get ids above every provider row's, so they sort last.
///
/// Query it on its own with `(source, identifier) IN (…)` or the artist
/// columns: SQLite pushes that into both halves and uses their indexes. As a
/// term of a join it would build the whole view first (over a second).
pub(super) const SCHEMA: &str = "
    CREATE INDEX IF NOT EXISTS idx_credit_edit_artist_pair
        ON credit_edit(artist_source, artist_identifier);
    CREATE VIEW IF NOT EXISTS effective_credit AS
        SELECT c.id, c.source, c.identifier, c.artist_source, c.artist_identifier,
               c.role, c.main_artist, c.extra, 0 AS manual
        FROM contribution c
        WHERE NOT EXISTS (
            SELECT 1 FROM credit_edit h
            WHERE h.source = c.source AND h.identifier = c.identifier
              AND h.artist_source = c.artist_source
              AND h.artist_identifier = c.artist_identifier
              AND h.role = c.role AND h.action = 'hide')
        UNION ALL
        SELECT 4611686018427387904 + a.rowid, a.source, a.identifier, a.artist_source,
               a.artist_identifier, a.role, a.main_artist, NULL, 1
        FROM credit_edit a WHERE a.action = 'add';";

/// What an edge snapshot from before credit edits lacks. Newer ones bring
/// both: their `contribution` has the edits applied already.
const EDGE_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS credit_edit (
        source TEXT, identifier TEXT, artist_source TEXT, artist_identifier TEXT,
        role TEXT, action TEXT, main_artist INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL DEFAULT 0);
    CREATE VIEW IF NOT EXISTS effective_credit AS
        SELECT id, source, identifier, artist_source, artist_identifier, role,
               main_artist, extra, 0 AS manual
        FROM contribution;";

/// One credit as a provider or the user states it: who, as what, on which
/// source.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct CreditKey {
    pub source: String,
    pub identifier: String,
    pub artist_source: String,
    pub artist_identifier: String,
    pub role: String,
}

impl CreditKey {
    pub fn of(row: &ContribRow) -> Self {
        Self {
            source: row.source.clone(),
            identifier: row.identifier.clone(),
            artist_source: row.artist_source.clone(),
            artist_identifier: row.artist_identifier.clone(),
            role: row.role.clone(),
        }
    }

    fn id(&self, action: &str) -> (String, String, String, String, String, String) {
        (
            self.source.clone(),
            self.identifier.clone(),
            self.artist_source.clone(),
            self.artist_identifier.clone(),
            self.role.clone(),
            action.to_owned(),
        )
    }

    fn row(&self, action: &str, main_artist: bool) -> credit_edit::ActiveModel {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        credit_edit::ActiveModel {
            source: Set(self.source.clone()),
            identifier: Set(self.identifier.clone()),
            artist_source: Set(self.artist_source.clone()),
            artist_identifier: Set(self.artist_identifier.clone()),
            role: Set(self.role.clone()),
            action: Set(action.to_owned()),
            main_artist: Set(main_artist),
            created_at: Set(now),
        }
    }
}

impl MusicDb {
    /// Give an edge snapshot made before credit edits an empty set of them.
    pub async fn ensure_edge_credits(&self) -> Result<(), Error> {
        self.db.execute_unprepared(EDGE_SCHEMA).await?;
        self.db
            .execute_unprepared(super::description_credits::SCHEMA)
            .await?;
        Ok(())
    }

    /// The credits to show whose *credited* pair is one of `pairs`: the
    /// provider's minus hidden ones, plus the user's own.
    pub async fn credit_rows_for_track_pairs(
        &self,
        pairs: &[(String, String)],
    ) -> Result<Vec<ContribRow>, Error> {
        self.credit_rows("source, identifier", pairs).await
    }

    /// The credits to show whose *artist* pair is one of `pairs`.
    pub async fn credit_rows_for_artist_pairs(
        &self,
        pairs: &[(String, String)],
    ) -> Result<Vec<ContribRow>, Error> {
        self.credit_rows("artist_source, artist_identifier", pairs)
            .await
    }

    async fn credit_rows(
        &self,
        columns: &str,
        pairs: &[(String, String)],
    ) -> Result<Vec<ContribRow>, Error> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        self.db
            .query_all_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                format!(
                    "SELECT * FROM effective_credit WHERE ({columns}) IN \
                     (SELECT value ->> 0, value ->> 1 FROM json_each(?)) ORDER BY id"
                ),
                [serde_json::to_string(pairs)
                    .expect("pairs serialize")
                    .into()],
            ))
            .await?
            .iter()
            .map(|r| {
                Ok(ContribRow {
                    id: r.try_get("", "id")?,
                    source: r.try_get("", "source")?,
                    identifier: r.try_get("", "identifier")?,
                    artist_source: r.try_get("", "artist_source")?,
                    artist_identifier: r.try_get("", "artist_identifier")?,
                    role: r.try_get("", "role")?,
                    main_artist: r.try_get("", "main_artist")?,
                    extra: r.try_get("", "extra")?,
                    manual: r.try_get::<i64>("", "manual")? != 0,
                })
            })
            .collect()
    }

    /// The hidden credits on `pairs`, whether or not a provider still
    /// states them.
    pub async fn hidden_credits(
        &self,
        pairs: &[(String, String)],
    ) -> Result<Vec<CreditKey>, Error> {
        Ok(batch::find_by_pairs::<credit_edit::Entity, _>(
            &self.db,
            pairs,
            credit_edit::Column::Source,
            credit_edit::Column::Identifier,
        )
        .await?
        .into_iter()
        .filter(|m| m.action == HIDE)
        .map(|m| CreditKey {
            source: m.source,
            identifier: m.identifier,
            artist_source: m.artist_source,
            artist_identifier: m.artist_identifier,
            role: m.role,
        })
        .collect())
    }

    /// Hide these provider credits, or show them again.
    pub async fn set_credits_hidden(&self, keys: &[CreditKey], hidden: bool) -> Result<(), Error> {
        let txn = begin_write(&self.db).await?;
        for key in keys {
            credit_edit::Entity::delete_by_id(key.id(HIDE))
                .exec(&txn)
                .await?;
            if hidden {
                credit_edit::Entity::insert(key.row(HIDE, false))
                    .exec(&txn)
                    .await?;
            }
        }
        txn.commit().await?;
        Ok(())
    }

    /// Add a credit of the user's own.
    pub async fn add_credit(&self, key: &CreditKey, main_artist: bool) -> Result<(), Error> {
        let txn = begin_write(&self.db).await?;
        credit_edit::Entity::delete_by_id(key.id(ADD))
            .exec(&txn)
            .await?;
        credit_edit::Entity::insert(key.row(ADD, main_artist))
            .exec(&txn)
            .await?;
        txn.commit().await?;
        Ok(())
    }

    /// Remove credits the user added. Provider credits are never touched.
    pub async fn remove_added_credits(&self, keys: &[CreditKey]) -> Result<(), Error> {
        let txn = begin_write(&self.db).await?;
        for key in keys {
            credit_edit::Entity::delete_by_id(key.id(ADD))
                .exec(&txn)
                .await?;
        }
        txn.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::{
        musicdb::{ParentEdges, Replacements},
        providers::types::{Contribution, EntryType},
    };

    const VIDEO: &str = "https://youtu.be/video";

    fn pairs(ids: &[&str]) -> Vec<(String, String)> {
        ids.iter()
            .map(|id| ("youtube".to_owned(), id.to_string()))
            .collect()
    }

    fn key(video: &str, artist: &str, role: &str) -> CreditKey {
        CreditKey {
            source: "youtube".into(),
            identifier: video.into(),
            artist_source: "youtube".into(),
            artist_identifier: artist.into(),
            role: role.into(),
        }
    }

    async fn entry(db: &MusicDb, kind: EntryType, ids: &[&str]) -> i64 {
        let id = db.insert_entry(Some(kind)).await.unwrap();
        for pair in ids {
            db.upsert_stub_pair("youtube", pair, id, None, None)
                .await
                .unwrap();
        }
        id
    }

    async fn upload(db: &MusicDb, video: &str, run: Option<i64>) {
        db.insert_contribution(
            "youtube",
            video,
            "youtube",
            "channel",
            &Contribution {
                role: "uploader".into(),
                main_artist: true,
                source: "youtube".into(),
                extra: serde_json::Value::Null,
            },
            run,
        )
        .await
        .unwrap();
    }

    /// The edge's tables must have what the queries read.
    #[tokio::test]
    async fn edge_snapshots_can_be_queried() {
        for schema in [EDGE_SCHEMA, include_str!("../../scripts/edge-snapshot.sql")] {
            let db = MusicDb::new("sqlite::memory:").await.unwrap();
            let start = schema.find("CREATE TABLE").unwrap();
            let table = schema[start..]
                .split_inclusive(';')
                .find(|s| s.contains("credit_edit ("))
                .unwrap();
            db.db
                .execute_unprepared(&format!(
                    "DROP VIEW effective_credit; DROP TABLE credit_edit; {table}
                     INSERT INTO credit_edit(source, identifier, artist_source,
                         artist_identifier, role, action)
                     VALUES ('youtube', '{VIDEO}', 'youtube', 'channel', 'uploader', 'hide');"
                ))
                .await
                .unwrap();
            assert_eq!(
                db.hidden_credits(&pairs(&[VIDEO])).await.unwrap(),
                [key(VIDEO, "channel", "uploader")]
            );
        }
    }

    /// `(artist pair, role, manual)` of the credits shown on `ids`.
    async fn shown(db: &MusicDb, ids: &[&str]) -> Vec<(String, String, bool)> {
        db.credit_rows_for_track_pairs(&pairs(ids))
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.artist_identifier, r.role, r.manual))
            .collect()
    }

    fn credit(artist: &str, role: &str, manual: bool) -> (String, String, bool) {
        (artist.into(), role.into(), manual)
    }

    /// Imports `VIDEO` afresh, its upload credit stated or not.
    async fn reimport(db: &MusicDb, stated: bool) {
        let run = db.start_import_run().await.unwrap();
        let mut edges = ParentEdges::default();
        if stated {
            upload(db, VIDEO, Some(run)).await;
            edges.contributions.insert((
                ("youtube".into(), "channel".into()),
                "uploader".into(),
                true,
                "null".into(),
            ));
        }
        let mut replaced = Replacements::default();
        replaced
            .parents
            .insert(("youtube".into(), VIDEO.into()), edges);
        db.commit_import_run(run, &replaced).await.unwrap();
    }

    #[tokio::test]
    async fn edits_survive_reimports_and_undo_restores_the_original() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        entry(&db, EntryType::Track, &[VIDEO]).await;
        entry(&db, EntryType::Artist, &["channel"]).await;
        entry(&db, EntryType::Artist, &["singer"]).await;
        upload(&db, VIDEO, None).await;
        let original = shown(&db, &[VIDEO]).await;
        assert_eq!(original, [credit("channel", "uploader", false)]);

        let hide = [key(VIDEO, "channel", "uploader")];
        let add = key(VIDEO, "singer", "listed_artist");
        db.set_credits_hidden(&hide, true).await.unwrap();
        db.add_credit(&add, true).await.unwrap();
        let edited = [credit("singer", "listed_artist", true)];
        assert_eq!(shown(&db, &[VIDEO]).await, edited);
        // What importing and matching read is untouched.
        let raw = db
            .contrib_rows_for_track_pairs(&pairs(&[VIDEO]))
            .await
            .unwrap();
        assert_eq!(raw.len(), 1);
        assert_eq!(CreditKey::of(&raw[0]), hide[0]);
        assert_eq!(db.all_contrib_rows().await.unwrap().len(), 1);

        // Stated again, dropped, and stated once more.
        for stated in [true, false, true] {
            reimport(&db, stated).await;
            assert_eq!(shown(&db, &[VIDEO]).await, edited);
        }
        assert_eq!(db.hidden_credits(&pairs(&[VIDEO])).await.unwrap(), hide);

        db.set_credits_hidden(&hide, false).await.unwrap();
        db.remove_added_credits(&[add]).await.unwrap();
        assert_eq!(shown(&db, &[VIDEO]).await, original);
    }

    #[tokio::test]
    async fn edits_follow_their_pair_through_a_merge_and_a_split() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let a = entry(&db, EntryType::Track, &[VIDEO]).await;
        let b = entry(&db, EntryType::Track, &["other"]).await;
        let channel = entry(&db, EntryType::Artist, &["channel"]).await;
        let singer = entry(&db, EntryType::Artist, &["singer"]).await;
        let singer_too = entry(&db, EntryType::Artist, &["singer-topic"]).await;
        upload(&db, VIDEO, None).await;
        upload(&db, "other", None).await;
        db.set_credits_hidden(&[key(VIDEO, "channel", "uploader")], true)
            .await
            .unwrap();
        db.add_credit(&key(VIDEO, "singer", "listed_artist"), true)
            .await
            .unwrap();
        let main_artists = async |entry: i64| {
            let credits = db.main_artist_credits(&[entry]).await.unwrap();
            credits
                .into_iter()
                .map(|(_, c)| (c.artist_entry_id, c.manual))
                .collect::<HashSet<_>>()
        };
        assert_eq!(main_artists(a).await, HashSet::from([(singer, true)]));

        db.merge_entries(a, b).await.unwrap();
        db.merge_entries(singer, singer_too).await.unwrap();
        // The other upload still states its uploader.
        assert_eq!(
            main_artists(b).await,
            HashSet::from([(singer_too, true), (channel, false)])
        );

        let split = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        db.set_pair_entry("youtube", VIDEO, split).await.unwrap();
        assert_eq!(
            main_artists(split).await,
            HashSet::from([(singer_too, true)])
        );
        assert_eq!(main_artists(b).await, HashSet::from([(channel, false)]));
    }

    #[tokio::test]
    async fn an_artist_only_an_edit_names_is_not_an_orphan() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        entry(&db, EntryType::Track, &[VIDEO]).await;
        let singer = entry(&db, EntryType::Artist, &["singer"]).await;
        db.add_credit(&key(VIDEO, "singer", "vocal"), false)
            .await
            .unwrap();
        db.delete_orphan_entries().await.unwrap();
        // Rolling back an import cleans up orphans too.
        let run = db.start_import_run().await.unwrap();
        db.rollback_import_run(run).await.unwrap();
        assert_eq!(db.entry_rows_by_ids(&[singer]).await.unwrap().len(), 1);
        assert_eq!(
            shown(&db, &[VIDEO]).await,
            [credit("singer", "vocal", true)]
        );
    }

    /// Opening a library again, as an older or newer server would, keeps
    /// the edits and the view.
    #[tokio::test]
    async fn edits_survive_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("m.db").display());
        let db = MusicDb::new(&url).await.unwrap();
        entry(&db, EntryType::Track, &[VIDEO]).await;
        db.add_credit(&key(VIDEO, "singer", "vocal"), false)
            .await
            .unwrap();
        drop(db);
        let db = MusicDb::new(&url).await.unwrap();
        assert_eq!(
            shown(&db, &[VIDEO]).await,
            [credit("singer", "vocal", true)]
        );
    }

    /// An edge snapshot from before credit edits shows its credits as they
    /// are.
    #[tokio::test]
    async fn an_old_edge_snapshot_gets_an_empty_set_of_edits() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        entry(&db, EntryType::Track, &[VIDEO]).await;
        let channel = entry(&db, EntryType::Artist, &["channel"]).await;
        upload(&db, VIDEO, None).await;
        db.db
            .execute_unprepared("DROP VIEW effective_credit; DROP TABLE credit_edit")
            .await
            .unwrap();
        db.ensure_edge_credits().await.unwrap();
        assert_eq!(
            shown(&db, &[VIDEO]).await,
            [credit("channel", "uploader", false)]
        );
        assert_eq!(db.artist_linked_entries(&[channel]).await.unwrap().len(), 1);
    }
}
