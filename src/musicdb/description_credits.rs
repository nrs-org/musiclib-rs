//! Credits an LLM read from video descriptions (`pipeline::description_credits`).
//!
//! They stay out of `contribution`, so no import prunes them and matching
//! never sees them. Rows are keyed by the video's pair, never by an entry id:
//! they go wherever the video goes when entries merge or split. Which of them
//! show is decided when credits are read (`player::entries`): only for roles
//! nothing else states.

use sea_orm::{ConnectionTrait, Statement, Value};

use super::{Error, MusicDb, begin_write};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS description_credit (
    source TEXT NOT NULL,
    identifier TEXT NOT NULL,
    role TEXT NOT NULL,
    name TEXT NOT NULL,
    artist_source TEXT,
    artist_identifier TEXT,
    label TEXT NOT NULL,
    line TEXT NOT NULL,
    weak INTEGER NOT NULL,
    batch TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (source, identifier, role, name)
);
CREATE TABLE IF NOT EXISTS description_read (
    source TEXT NOT NULL,
    identifier TEXT NOT NULL,
    batch TEXT NOT NULL,
    cost REAL NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (source, identifier)
);";

#[derive(Debug, Clone, PartialEq)]
pub struct DescriptionCredit {
    pub source: String,
    pub identifier: String,
    /// `composer`, `lyricist`, `arranger` or `vocal`.
    pub role: String,
    /// As the description writes it.
    pub name: String,
    /// The library artist only they are known by this name, if any.
    pub artist: Option<(String, String)>,
    /// The label and the line it was read from.
    pub label: String,
    pub line: String,
    /// From a bare "Music:", which often names the band, not the writer.
    pub weak: bool,
}

/// One artist pair's alias, with the identity its entry belongs to.
pub struct ArtistName {
    pub source: String,
    pub identifier: String,
    pub name: String,
    pub identity: i64,
}

impl MusicDb {
    fn statement(&self, sql: &str, values: Vec<Value>) -> Statement {
        Statement::from_sql_and_values(self.db.get_database_backend(), sql, values)
    }

    /// The library's file; `None` for one in memory.
    pub async fn file_path(&self) -> Result<Option<String>, Error> {
        let row = self
            .db
            .query_one_raw(self.statement(
                "SELECT file FROM pragma_database_list WHERE name = 'main'",
                Vec::new(),
            ))
            .await?;
        Ok(row
            .map(|r| r.try_get::<String>("", "file"))
            .transpose()?
            .filter(|f| !f.is_empty()))
    }

    async fn has_table(&self, name: &str) -> Result<bool, Error> {
        Ok(self
            .db
            .query_one_raw(self.statement(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?",
                vec![name.into()],
            ))
            .await?
            .is_some())
    }

    /// The credits read for any of these pairs. None from a library that
    /// predates them (a dry run opens one without migrating it).
    pub async fn description_credits(
        &self,
        pairs: &[(String, String)],
    ) -> Result<Vec<DescriptionCredit>, Error> {
        if pairs.is_empty() || !self.has_table("description_credit").await? {
            return Ok(Vec::new());
        }
        self.db
            .query_all_raw(self.statement(
                "SELECT * FROM description_credit WHERE (source, identifier) IN \
                 (SELECT value ->> 0, value ->> 1 FROM json_each(?)) \
                 ORDER BY source, identifier, rowid",
                vec![
                    serde_json::to_string(pairs)
                        .expect("pairs serialize")
                        .into(),
                ],
            ))
            .await?
            .iter()
            .map(|r| {
                let artist_source: Option<String> = r.try_get("", "artist_source")?;
                let artist_identifier: Option<String> = r.try_get("", "artist_identifier")?;
                Ok(DescriptionCredit {
                    source: r.try_get("", "source")?,
                    identifier: r.try_get("", "identifier")?,
                    role: r.try_get("", "role")?,
                    name: r.try_get("", "name")?,
                    artist: artist_source.zip(artist_identifier),
                    label: r.try_get("", "label")?,
                    line: r.try_get("", "line")?,
                    weak: r.try_get::<i64>("", "weak")? != 0,
                })
            })
            .collect()
    }

    /// Adds what isn't there yet and returns how many rows that was. `reads`
    /// are the videos asked about, with what asking cost.
    pub async fn add_description_credits(
        &self,
        credits: &[DescriptionCredit],
        reads: &[((String, String), f64)],
        batch: &str,
        now: i64,
    ) -> Result<u64, Error> {
        let _guard = self.write_lock.lock().await;
        let txn = begin_write(&self.db).await?;
        let mut added = 0;
        for c in credits {
            let (artist_source, artist_identifier) = c.artist.clone().unzip();
            added += txn
                .execute_raw(self.statement(
                    "INSERT OR IGNORE INTO description_credit \
                     (source, identifier, role, name, artist_source, artist_identifier, \
                      label, line, weak, batch, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    vec![
                        c.source.clone().into(),
                        c.identifier.clone().into(),
                        c.role.clone().into(),
                        c.name.clone().into(),
                        artist_source.into(),
                        artist_identifier.into(),
                        c.label.clone().into(),
                        c.line.clone().into(),
                        (c.weak as i64).into(),
                        batch.into(),
                        now.into(),
                    ],
                ))
                .await?
                .rows_affected();
        }
        for ((source, identifier), cost) in reads {
            txn.execute_raw(self.statement(
                "INSERT OR IGNORE INTO description_read \
                 (source, identifier, batch, cost, created_at) VALUES (?, ?, ?, ?, ?)",
                vec![
                    source.clone().into(),
                    identifier.clone().into(),
                    batch.into(),
                    (*cost).into(),
                    now.into(),
                ],
            ))
            .await?;
        }
        txn.commit().await?;
        Ok(added)
    }

    /// Removes the batches whose name is `like` (SQL `LIKE`): how many
    /// credits and read marks went.
    pub async fn remove_description_batches(&self, like: &str) -> Result<(u64, u64), Error> {
        let _guard = self.write_lock.lock().await;
        let txn = begin_write(&self.db).await?;
        let mut removed = [0, 0];
        for (i, table) in ["description_credit", "description_read"]
            .into_iter()
            .enumerate()
        {
            removed[i] = txn
                .execute_raw(self.statement(
                    &format!("DELETE FROM {table} WHERE batch LIKE ?"),
                    vec![like.into()],
                ))
                .await?
                .rows_affected();
        }
        txn.commit().await?;
        Ok((removed[0], removed[1]))
    }

    /// The nightly step's read marks that cost nothing: the model wasn't
    /// asked about those videos.
    pub async fn unpaid_reads(&self) -> Result<u64, Error> {
        let count: i64 = self
            .db
            .query_one_raw(self.statement(
                "SELECT COUNT(*) AS n FROM description_read \
                 WHERE batch LIKE 'nightly:%' AND cost = 0",
                Vec::new(),
            ))
            .await?
            .expect("an aggregate has one row")
            .try_get("", "n")?;
        Ok(count as u64)
    }

    /// Drops [`Self::unpaid_reads`], and returns how many there were.
    pub async fn forget_unpaid_reads(&self) -> Result<u64, Error> {
        let _guard = self.write_lock.lock().await;
        let txn = begin_write(&self.db).await?;
        let removed = txn
            .execute_raw(self.statement(
                "DELETE FROM description_read WHERE batch LIKE 'nightly:%' AND cost = 0",
                Vec::new(),
            ))
            .await?
            .rows_affected();
        txn.commit().await?;
        Ok(removed)
    }

    /// What asking the model has cost since `since` (Unix seconds), catch-up
    /// runs aside: they have budgets of their own.
    pub async fn description_spend_since(&self, since: i64) -> Result<f64, Error> {
        Ok(self
            .db
            .query_one_raw(self.statement(
                "SELECT COALESCE(SUM(cost), 0.0) AS cost FROM description_read \
                 WHERE created_at >= ? AND batch NOT LIKE 'catchup:%'",
                vec![since.into()],
            ))
            .await?
            .expect("an aggregate has one row")
            .try_get("", "cost")?)
    }

    /// Track videos fetched since `since` that weren't asked about, newest
    /// first. Topic channels' are left out: the YouTube provider reads those.
    /// `unpaid_too` counts [`Self::unpaid_reads`] as not asked about.
    pub async fn unread_videos_since(
        &self,
        since: i64,
        unpaid_too: bool,
    ) -> Result<Vec<(String, i64)>, Error> {
        self.db
            .query_all_raw(self.statement(
                "SELECT s.identifier, s.entry_id FROM entry_source s \
                 JOIN entry e ON e.id = s.entry_id AND e.entry_type = 'track' \
                 WHERE s.source = 'youtube' AND s.identifier LIKE 'https://youtu.be/%' \
                   AND s.fetched_at >= ? AND s.gone_at IS NULL \
                   AND NOT EXISTS (SELECT 1 FROM description_read r \
                       WHERE r.source = s.source AND r.identifier = s.identifier \
                           AND NOT (? AND r.cost = 0 AND r.batch LIKE 'nightly:%')) \
                   AND NOT EXISTS (SELECT 1 FROM contribution c \
                       JOIN entry_alias a ON a.source = c.artist_source \
                           AND a.identifier = c.artist_identifier \
                       WHERE c.source = s.source AND c.identifier = s.identifier \
                           AND c.role = 'uploader' AND a.name LIKE '% - Topic') \
                 ORDER BY s.fetched_at DESC, s.identifier",
                vec![since.into(), i64::from(unpaid_too).into()],
            ))
            .await?
            .iter()
            .map(|r| Ok((r.try_get("", "identifier")?, r.try_get("", "entry_id")?)))
            .collect()
    }

    /// Every name of every artist, for telling whether a name is one
    /// artist's only.
    pub async fn artist_names(&self) -> Result<Vec<ArtistName>, Error> {
        self.db
            .query_all_raw(self.statement(
                "SELECT a.source, a.identifier, a.name, \
                        COALESCE(g.identity_canonical, s.entry_id) AS identity \
                 FROM entry_alias a \
                 JOIN entry_source s ON s.source = a.source AND s.identifier = a.identifier \
                 JOIN entry e ON e.id = s.entry_id AND e.entry_type = 'artist' \
                 LEFT JOIN display_group g ON g.entry_id = s.entry_id \
                 WHERE NOT a.demoted \
                 ORDER BY a.source, a.identifier",
                Vec::new(),
            ))
            .await?
            .iter()
            .map(|r| {
                Ok(ArtistName {
                    source: r.try_get("", "source")?,
                    identifier: r.try_get("", "identifier")?,
                    name: r.try_get("", "name")?,
                    identity: r.try_get("", "identity")?,
                })
            })
            .collect()
    }
}
