//! What `pipeline::artist_links` reads and writes: the artist accounts, the
//! relations between them, the joins made from MusicBrainz page listings and
//! the store of suggested ones.

use sea_orm::{ConnectionTrait, Statement, Value};

use super::{Error, MusicDb, SAME_IDENTITY, begin_write};

/// `entry_relation.origin` of a join made because MusicBrainz lists an
/// account as the artist's (docs/artist-page-links.md).
pub const PAGE_LINK_ORIGIN: &str = "mb_page_link";

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS artist_suggestion (
    source_a TEXT NOT NULL,
    identifier_a TEXT NOT NULL,
    source_b TEXT NOT NULL,
    identifier_b TEXT NOT NULL,
    kind TEXT NOT NULL,
    score REAL NOT NULL,
    evidence TEXT NOT NULL,
    skipped_at INTEGER,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (source_a, identifier_a, source_b, identifier_b)
);";

type Pair = (String, String);

/// One account of an artist entry.
#[derive(Clone, Debug)]
pub struct ArtistPair {
    pub source: String,
    pub identifier: String,
    pub entry_id: i64,
}

/// A relation between two artist entries, enabled or not.
#[derive(Clone, Debug)]
pub struct ArtistRelationRow {
    pub entry_a: i64,
    pub entry_b: i64,
    pub kind: String,
    pub origin: String,
    pub enabled: bool,
    pub extra: Option<String>,
}

/// One credit of an artist account on a track account.
#[derive(Clone, Debug)]
pub struct ArtistCredit {
    pub track: Pair,
    pub track_entry: i64,
    pub duration_ms: Option<i64>,
    pub artist_entry: i64,
}

/// A suggested join, as stored: each side by one of its accounts, which
/// finds it again after entries merge or split.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredSuggestion {
    pub a: Pair,
    pub b: Pair,
    pub kind: String,
    pub score: f64,
    pub evidence: String,
    pub skipped_at: Option<i64>,
}

impl MusicDb {
    fn link_sql(&self, sql: &str, values: Vec<Value>) -> Statement {
        Statement::from_sql_and_values(self.db.get_database_backend(), sql, values)
    }

    pub async fn artist_pairs(&self) -> Result<Vec<ArtistPair>, Error> {
        self.db
            .query_all_raw(self.link_sql(
                "SELECT s.source, s.identifier, s.entry_id FROM entry_source s \
                 JOIN entry e ON e.id = s.entry_id WHERE e.entry_type = 'artist' \
                 ORDER BY s.entry_id, s.source, s.identifier",
                Vec::new(),
            ))
            .await?
            .iter()
            .map(|r| {
                Ok(ArtistPair {
                    source: r.try_get("", "source")?,
                    identifier: r.try_get("", "identifier")?,
                    entry_id: r.try_get("", "entry_id")?,
                })
            })
            .collect()
    }

    /// Stored links whose ends are in two different artist entries.
    pub async fn links_across_artists(&self) -> Result<Vec<(Pair, Pair)>, Error> {
        self.db
            .query_all_raw(self.link_sql(
                "SELECT DISTINCT l.source_a, l.identifier_a, l.source_b, l.identifier_b \
                 FROM pair_link l \
                 JOIN entry_source a ON a.source = l.source_a AND a.identifier = l.identifier_a \
                 JOIN entry x ON x.id = a.entry_id AND x.entry_type = 'artist' \
                 JOIN entry_source b ON b.source = l.source_b AND b.identifier = l.identifier_b \
                 JOIN entry y ON y.id = b.entry_id AND y.entry_type = 'artist' \
                 WHERE a.entry_id <> b.entry_id \
                 ORDER BY 1, 2, 3, 4",
                Vec::new(),
            ))
            .await?
            .iter()
            .map(|r| {
                Ok((
                    (r.try_get("", "source_a")?, r.try_get("", "identifier_a")?),
                    (r.try_get("", "source_b")?, r.try_get("", "identifier_b")?),
                ))
            })
            .collect()
    }

    /// The MusicBrainz artist pairs of these entries.
    pub async fn mb_artist_pairs_by_entry_ids(
        &self,
        entry_ids: &[i64],
    ) -> Result<Vec<(i64, Pair)>, Error> {
        if entry_ids.is_empty() {
            return Ok(Vec::new());
        }
        let wanted: Value = serde_json::to_string(entry_ids)
            .expect("ids serialize")
            .into();
        self.db
            .query_all_raw(self.link_sql(
                "SELECT entry_id, source, identifier FROM entry_source \
                 WHERE entry_id IN (SELECT value FROM json_each(?)) \
                 AND source = 'musicbrainz' AND identifier LIKE '%/artist/%'",
                vec![wanted],
            ))
            .await?
            .iter()
            .map(|r| {
                Ok((
                    r.try_get("", "entry_id")?,
                    (r.try_get("", "source")?, r.try_get("", "identifier")?),
                ))
            })
            .collect()
    }

    pub async fn artist_relation_rows(&self) -> Result<Vec<ArtistRelationRow>, Error> {
        self.db
            .query_all_raw(self.link_sql(
                "SELECT r.entry_a, r.entry_b, r.kind, r.origin, r.enabled, r.extra \
                 FROM entry_relation r JOIN entry e ON e.id = r.entry_a \
                 WHERE e.entry_type = 'artist' \
                 AND r.kind IN ('same_identity', 'different_identity', 'variant') \
                 ORDER BY r.entry_a, r.entry_b, r.kind",
                Vec::new(),
            ))
            .await?
            .iter()
            .map(|r| {
                Ok(ArtistRelationRow {
                    entry_a: r.try_get("", "entry_a")?,
                    entry_b: r.try_get("", "entry_b")?,
                    kind: r.try_get("", "kind")?,
                    origin: r.try_get("", "origin")?,
                    enabled: r.try_get("", "enabled")?,
                    extra: r.try_get("", "extra")?,
                })
            })
            .collect()
    }

    /// `(entry_a, entry_b, judgment)` of every judgment a person made, oldest
    /// first (the ledger holds far more of the matcher's).
    pub async fn manual_judgments(&self) -> Result<Vec<(i64, i64, String)>, Error> {
        self.db
            .query_all_raw(self.link_sql(
                "SELECT entry_a, entry_b, judgment FROM dedup_feedback \
                 WHERE origin IN ('manual', 'user') ORDER BY id",
                Vec::new(),
            ))
            .await?
            .iter()
            .map(|r| {
                Ok((
                    r.try_get("", "entry_a")?,
                    r.try_get("", "entry_b")?,
                    r.try_get("", "judgment")?,
                ))
            })
            .collect()
    }

    pub async fn artist_credits(&self) -> Result<Vec<ArtistCredit>, Error> {
        self.db
            .query_all_raw(self.link_sql(
                "SELECT DISTINCT c.source, c.identifier, t.entry_id AS track_entry, \
                 t.duration_ms, a.entry_id AS artist_entry \
                 FROM contribution c \
                 JOIN entry_source t ON t.source = c.source AND t.identifier = c.identifier \
                 JOIN entry te ON te.id = t.entry_id AND te.entry_type = 'track' \
                 JOIN entry_source a ON a.source = c.artist_source \
                 AND a.identifier = c.artist_identifier",
                Vec::new(),
            ))
            .await?
            .iter()
            .map(|r| {
                Ok(ArtistCredit {
                    track: (r.try_get("", "source")?, r.try_get("", "identifier")?),
                    track_entry: r.try_get("", "track_entry")?,
                    duration_ms: r.try_get("", "duration_ms")?,
                    artist_entry: r.try_get("", "artist_entry")?,
                })
            })
            .collect()
    }

    /// `(source, identifier, name)` of every name of an artist account, but
    /// those a cleanup rule replaced.
    pub async fn artist_account_names(&self) -> Result<Vec<(Pair, String)>, Error> {
        self.db
            .query_all_raw(self.link_sql(
                "SELECT n.source, n.identifier, n.name FROM entry_alias n \
                 JOIN entry_source s ON s.source = n.source AND s.identifier = n.identifier \
                 JOIN entry e ON e.id = s.entry_id AND e.entry_type = 'artist' \
                 WHERE NOT n.demoted",
                Vec::new(),
            ))
            .await?
            .iter()
            .map(|r| {
                Ok((
                    (r.try_get("", "source")?, r.try_get("", "identifier")?),
                    r.try_get("", "name")?,
                ))
            })
            .collect()
    }

    /// `(source, identifier, name)` of the names of the given accounts.
    pub async fn names_of_pairs(&self, pairs: &[Pair]) -> Result<Vec<(Pair, String)>, Error> {
        self.db
            .query_all_raw(self.link_sql(
                "SELECT source, identifier, name FROM entry_alias WHERE NOT demoted AND \
                 (source, identifier) IN (SELECT value ->> 0, value ->> 1 FROM json_each(?)) \
                 ORDER BY \"primary\" DESC, id",
                vec![
                    serde_json::to_string(pairs)
                        .expect("pairs serialize")
                        .into(),
                ],
            ))
            .await?
            .iter()
            .map(|r| {
                Ok((
                    (r.try_get("", "source")?, r.try_get("", "identifier")?),
                    r.try_get("", "name")?,
                ))
            })
            .collect()
    }

    /// `(artist account, track entry, track account)` of every track the
    /// given artist accounts are credited on.
    pub async fn tracks_of_artists(
        &self,
        artists: &[Pair],
    ) -> Result<Vec<(Pair, i64, Pair)>, Error> {
        self.db
            .query_all_raw(self.link_sql(
                "WITH wanted(source, identifier) AS \
                 (SELECT value ->> 0, value ->> 1 FROM json_each(?)) \
                 SELECT w.source AS artist_source, w.identifier AS artist_identifier, \
                 t.entry_id AS track_entry, t.source AS source, t.identifier AS identifier \
                 FROM wanted w \
                 JOIN contribution c ON c.artist_source = w.source \
                 AND c.artist_identifier = w.identifier \
                 JOIN entry_source t ON t.source = c.source AND t.identifier = c.identifier \
                 JOIN entry e ON e.id = t.entry_id AND e.entry_type = 'track' \
                 ORDER BY t.entry_id DESC",
                vec![
                    serde_json::to_string(artists)
                        .expect("pairs serialize")
                        .into(),
                ],
            ))
            .await?
            .iter()
            .map(|r| {
                Ok((
                    (
                        r.try_get("", "artist_source")?,
                        r.try_get("", "artist_identifier")?,
                    ),
                    r.try_get("", "track_entry")?,
                    (r.try_get("", "source")?, r.try_get("", "identifier")?),
                ))
            })
            .collect()
    }

    /// The other ends of the stored links of `pairs`, as `(pair, other)`.
    pub async fn linked_pairs(&self, pairs: &[Pair]) -> Result<Vec<(Pair, Pair)>, Error> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let wanted: Value = serde_json::to_string(pairs)
            .expect("pairs serialize")
            .into();
        let rows = self
            .db
            .query_all_raw(self.link_sql(
                "WITH wanted(source, identifier) AS \
                 (SELECT value ->> 0, value ->> 1 FROM json_each(?)) \
                 SELECT w.source AS source, w.identifier AS identifier, \
                 l.source_b AS other_source, l.identifier_b AS other_identifier \
                 FROM wanted w JOIN pair_link l \
                 ON l.source_a = w.source AND l.identifier_a = w.identifier \
                 UNION \
                 SELECT w.source, w.identifier, l.source_a, l.identifier_a \
                 FROM wanted w JOIN pair_link l \
                 ON l.source_b = w.source AND l.identifier_b = w.identifier",
                vec![wanted],
            ))
            .await?;
        rows.iter()
            .map(|r| {
                Ok((
                    (r.try_get("", "source")?, r.try_get("", "identifier")?),
                    (
                        r.try_get("", "other_source")?,
                        r.try_get("", "other_identifier")?,
                    ),
                ))
            })
            .collect()
    }

    /// Writes a page join between `a` and `b`, unless the pair already has a
    /// `same_identity` row other than a page join turned off because
    /// MusicBrainz stopped listing the page. Says whether it wrote.
    pub async fn add_page_link(&self, a: i64, b: i64, extra: &str) -> Result<bool, Error> {
        let (a, b) = (a.min(b), a.max(b));
        let _guard = self.write_lock.lock().await;
        let txn = begin_write(&self.db).await?;
        let done = txn
            .execute_raw(self.link_sql(
                "INSERT INTO entry_relation (entry_a, entry_b, kind, confidence, origin, enabled, extra) \
                 VALUES (?, ?, ?, 1.0, ?, 1, ?) \
                 ON CONFLICT (entry_a, entry_b, kind) DO UPDATE SET enabled = 1, extra = excluded.extra \
                 WHERE entry_relation.origin = excluded.origin AND NOT entry_relation.enabled \
                 AND json_extract(entry_relation.extra, '$.retracted') = 'musicbrainz'",
                vec![
                    a.into(),
                    b.into(),
                    SAME_IDENTITY.into(),
                    PAGE_LINK_ORIGIN.into(),
                    extra.into(),
                ],
            ))
            .await?;
        txn.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Turns a page join on or off and stores its new record. Only rows that
    /// are still page joins: a person's Link takes a row over.
    pub async fn set_page_link(
        &self,
        a: i64,
        b: i64,
        enabled: bool,
        extra: &str,
    ) -> Result<bool, Error> {
        let (a, b) = (a.min(b), a.max(b));
        let _guard = self.write_lock.lock().await;
        let txn = begin_write(&self.db).await?;
        let done = txn
            .execute_raw(self.link_sql(
                "UPDATE entry_relation SET enabled = ?, extra = ? \
                 WHERE entry_a = ? AND entry_b = ? AND kind = ? AND origin = ?",
                vec![
                    enabled.into(),
                    extra.into(),
                    a.into(),
                    b.into(),
                    SAME_IDENTITY.into(),
                    PAGE_LINK_ORIGIN.into(),
                ],
            ))
            .await?;
        txn.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Makes the stored suggestions exactly `suggestions`; one already there
    /// keeps when it was first seen and skipped.
    pub async fn replace_artist_suggestions(
        &self,
        suggestions: &[StoredSuggestion],
        now: i64,
    ) -> Result<(), Error> {
        let _guard = self.write_lock.lock().await;
        let txn = begin_write(&self.db).await?;
        let keys = |s: &StoredSuggestion| (s.a.clone(), s.b.clone());
        let mut old = std::collections::HashMap::new();
        for s in self.artist_suggestions_on(&txn).await? {
            old.insert(keys(&s), s);
        }
        for s in suggestions {
            old.remove(&keys(s));
            txn.execute_raw(self.link_sql(
                "INSERT INTO artist_suggestion (source_a, identifier_a, source_b, identifier_b, \
                 kind, score, evidence, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT DO UPDATE SET kind = excluded.kind, score = excluded.score, \
                 evidence = excluded.evidence",
                vec![
                    s.a.0.clone().into(),
                    s.a.1.clone().into(),
                    s.b.0.clone().into(),
                    s.b.1.clone().into(),
                    s.kind.clone().into(),
                    s.score.into(),
                    s.evidence.clone().into(),
                    now.into(),
                ],
            ))
            .await?;
        }
        for (a, b) in old.into_keys() {
            txn.execute_raw(self.link_sql(
                "DELETE FROM artist_suggestion WHERE source_a = ? AND identifier_a = ? \
                 AND source_b = ? AND identifier_b = ?",
                vec![a.0.into(), a.1.into(), b.0.into(), b.1.into()],
            ))
            .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    pub async fn artist_suggestions(&self) -> Result<Vec<StoredSuggestion>, Error> {
        self.artist_suggestions_on(&self.db).await
    }

    async fn artist_suggestions_on<C: ConnectionTrait>(
        &self,
        db: &C,
    ) -> Result<Vec<StoredSuggestion>, Error> {
        db.query_all_raw(self.link_sql(
            "SELECT source_a, identifier_a, source_b, identifier_b, kind, score, evidence, \
             skipped_at FROM artist_suggestion",
            Vec::new(),
        ))
        .await?
        .iter()
        .map(|r| {
            Ok(StoredSuggestion {
                a: (r.try_get("", "source_a")?, r.try_get("", "identifier_a")?),
                b: (r.try_get("", "source_b")?, r.try_get("", "identifier_b")?),
                kind: r.try_get("", "kind")?,
                score: r.try_get("", "score")?,
                evidence: r.try_get("", "evidence")?,
                skipped_at: r.try_get("", "skipped_at")?,
            })
        })
        .collect()
    }

    pub async fn set_suggestion_skipped(
        &self,
        a: &Pair,
        b: &Pair,
        skipped_at: Option<i64>,
    ) -> Result<(), Error> {
        let _guard = self.write_lock.lock().await;
        self.db
            .execute_raw(self.link_sql(
                "UPDATE artist_suggestion SET skipped_at = ? WHERE source_a = ? \
                 AND identifier_a = ? AND source_b = ? AND identifier_b = ?",
                vec![
                    skipped_at.into(),
                    a.0.clone().into(),
                    a.1.clone().into(),
                    b.0.clone().into(),
                    b.1.clone().into(),
                ],
            ))
            .await?;
        Ok(())
    }
}
