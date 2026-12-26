//! The queries behind the player's artist pages and "Appears on" lists
//! (docs/plan-read-model.md, Part 2): each one joins through the pair
//! indexes in SQL and returns narrow per-entry facts, so a page reads about
//! as many rows as it has entries, not every source, credit and tracklist
//! edge around them.

use std::collections::HashMap;

use sea_orm::{ConnectionTrait, Statement, Value};

use super::{Error, MIN_COUNTED_PLAY_SECONDS, MusicDb};

/// One source of an entry, with what a release or track row shows of it.
#[derive(Debug, Clone)]
pub struct SourceFact {
    pub entry_id: i64,
    pub source: String,
    pub identifier: String,
    pub release_date: Option<String>,
    pub primary_type: Option<String>,
    pub release_type: Option<String>,
}

/// One credit on one of an entry's sources, from an artist's point of view.
#[derive(Debug, Clone)]
pub struct CreditFact {
    pub entry_id: i64,
    pub role: String,
    pub main_artist: bool,
    /// Whether the credited artist is one of the artist entries asked about.
    pub is_artist: bool,
}

/// A release or release group listing one of a track's sources.
#[derive(Debug, Clone)]
pub struct ListingFact {
    pub parent_id: i64,
    pub parent_type: String,
    pub disc_no: Option<i32>,
    pub track_no: Option<i32>,
}

fn ids_json(ids: &[i64]) -> Value {
    serde_json::to_string(ids).expect("ids serialize").into()
}

impl MusicDb {
    async fn rows(
        &self,
        sql: &str,
        values: Vec<Value>,
    ) -> Result<Vec<sea_orm::QueryResult>, Error> {
        Ok(self
            .db
            .query_all_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                sql,
                values,
            ))
            .await?)
    }

    /// `(entry id, entry type)` of everything the pairs of `artist_entries`
    /// list as children or are credited on, the artist entries excluded. A
    /// child the user hid the artist's credit on needs another credit to
    /// stay: a channel lists its uploads whoever they're by.
    pub async fn artist_linked_entries(
        &self,
        artist_entries: &[i64],
    ) -> Result<Vec<(i64, String)>, Error> {
        let rows = self
            .rows(
                "WITH ap AS (
                   SELECT source, identifier FROM entry_source
                   WHERE entry_id IN (SELECT value FROM json_each(?1))
                 ),
                 linked(source, identifier) AS (
                   SELECT c.child_source, c.child_identifier FROM ap
                   JOIN entry_child c
                     ON c.parent_source = ap.source AND c.parent_identifier = ap.identifier
                   WHERE NOT EXISTS (
                     SELECT 1 FROM credit_edit h
                     JOIN ap a ON a.source = h.artist_source
                              AND a.identifier = h.artist_identifier
                     WHERE h.source = c.child_source AND h.identifier = c.child_identifier
                       AND h.action = 'hide')
                   UNION
                   SELECT source, identifier FROM effective_credit
                   WHERE (artist_source, artist_identifier) IN
                         (SELECT source, identifier FROM ap)
                 )
                 SELECT DISTINCT s.entry_id, e.entry_type FROM linked l
                 JOIN entry_source s ON s.source = l.source AND s.identifier = l.identifier
                 JOIN entry e ON e.id = s.entry_id
                 WHERE s.entry_id NOT IN (SELECT value FROM json_each(?1))",
                vec![ids_json(artist_entries)],
            )
            .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("", "entry_id")?, r.try_get("", "entry_type")?)))
            .collect()
    }

    /// `(release, release group)` for each of `releases` that a release
    /// group in the library lists; the lowest one when several do.
    pub async fn release_group_parents(&self, releases: &[i64]) -> Result<Vec<(i64, i64)>, Error> {
        let rows = self
            .rows(
                "SELECT rs.entry_id AS release_id, MIN(ps.entry_id) AS group_id
                 FROM entry_source rs
                 JOIN entry_child c
                   ON c.child_source = rs.source AND c.child_identifier = rs.identifier
                 JOIN entry_source ps
                   ON ps.source = c.parent_source AND ps.identifier = c.parent_identifier
                 JOIN entry pe ON pe.id = ps.entry_id AND pe.entry_type = 'release_group'
                 WHERE rs.entry_id IN (SELECT value FROM json_each(?1))
                 GROUP BY rs.entry_id",
                vec![ids_json(releases)],
            )
            .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("", "release_id")?, r.try_get("", "group_id")?)))
            .collect()
    }

    /// Every source of `entries`, ordered by entry and pair.
    pub async fn source_facts(&self, entries: &[i64]) -> Result<Vec<SourceFact>, Error> {
        let rows = self
            .rows(
                "SELECT entry_id, source, identifier, release_date, primary_type, release_type
                 FROM entry_source WHERE entry_id IN (SELECT value FROM json_each(?1))
                 ORDER BY entry_id, source, identifier",
                vec![ids_json(entries)],
            )
            .await?;
        rows.iter()
            .map(|r| {
                Ok(SourceFact {
                    entry_id: r.try_get("", "entry_id")?,
                    source: r.try_get("", "source")?,
                    identifier: r.try_get("", "identifier")?,
                    release_date: r.try_get("", "release_date")?,
                    primary_type: r.try_get("", "primary_type")?,
                    release_type: r.try_get("", "release_type")?,
                })
            })
            .collect()
    }

    /// Per entry of `entries`: the longest tracklist any one of its pairs
    /// lists, counted in distinct track entries. Entries none of whose
    /// pairs list a track are left out.
    pub async fn tracklist_counts(&self, entries: &[i64]) -> Result<HashMap<i64, usize>, Error> {
        let rows = self
            .rows(
                "SELECT entry_id, MAX(n) AS n FROM (
                   SELECT s.entry_id, COUNT(DISTINCT cs.entry_id) AS n
                   FROM entry_source s
                   JOIN entry_child c
                     ON c.parent_source = s.source AND c.parent_identifier = s.identifier
                   JOIN entry_source cs
                     ON cs.source = c.child_source AND cs.identifier = c.child_identifier
                   JOIN entry ce ON ce.id = cs.entry_id AND ce.entry_type = 'track'
                   WHERE s.entry_id IN (SELECT value FROM json_each(?1))
                   GROUP BY s.source, s.identifier
                 ) GROUP BY entry_id",
                vec![ids_json(entries)],
            )
            .await?;
        rows.iter()
            .map(|r| {
                Ok((
                    r.try_get("", "entry_id")?,
                    r.try_get::<i64>("", "n")? as usize,
                ))
            })
            .collect()
    }

    /// Every credit on the sources of `entries`; `is_artist` marks credits
    /// naming a pair of `artist_entries`.
    pub async fn credit_facts(
        &self,
        entries: &[i64],
        artist_entries: &[i64],
    ) -> Result<Vec<CreditFact>, Error> {
        let rows = self
            .rows(
                "WITH artist AS (
                   SELECT source, identifier FROM entry_source
                   WHERE entry_id IN (SELECT value FROM json_each(?2))
                 ),
                 s AS (
                   SELECT source, identifier, entry_id FROM entry_source
                   WHERE entry_id IN (SELECT value FROM json_each(?1))
                 ),
                 k AS (
                   SELECT * FROM effective_credit
                   WHERE (source, identifier) IN (SELECT source, identifier FROM s)
                 )
                 SELECT s.entry_id, k.role, k.main_artist,
                        EXISTS (SELECT 1 FROM artist a
                                WHERE a.source = k.artist_source
                                  AND a.identifier = k.artist_identifier) AS is_artist
                 FROM s JOIN k ON k.source = s.source AND k.identifier = s.identifier",
                vec![ids_json(entries), ids_json(artist_entries)],
            )
            .await?;
        rows.iter()
            .map(|r| {
                Ok(CreditFact {
                    entry_id: r.try_get("", "entry_id")?,
                    role: r.try_get("", "role")?,
                    main_artist: r.try_get("", "main_artist")?,
                    is_artist: r.try_get::<i64>("", "is_artist")? != 0,
                })
            })
            .collect()
    }

    /// Counted plays (`MIN_COUNTED_PLAY_SECONDS`) per entry of `entries`
    /// that has any.
    pub async fn counted_plays_of(&self, entries: &[i64]) -> Result<HashMap<i64, i64>, Error> {
        let rows = self
            .rows(
                "SELECT entry_id, COUNT(*) AS plays FROM play_event
                 WHERE listened_seconds >= ?2
                   AND entry_id IN (SELECT value FROM json_each(?1))
                 GROUP BY entry_id",
                vec![ids_json(entries), MIN_COUNTED_PLAY_SECONDS.into()],
            )
            .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("", "entry_id")?, r.try_get("", "plays")?)))
            .collect()
    }

    /// Every entry listing one of the sources of `entries` as a child, with
    /// the position it lists it at.
    pub async fn listing_facts(&self, entries: &[i64]) -> Result<Vec<ListingFact>, Error> {
        let rows = self
            .rows(
                "SELECT ps.entry_id AS parent_id, pe.entry_type, c.disc_no, c.track_no
                 FROM entry_source s
                 JOIN entry_child c
                   ON c.child_source = s.source AND c.child_identifier = s.identifier
                 JOIN entry_source ps
                   ON ps.source = c.parent_source AND ps.identifier = c.parent_identifier
                 JOIN entry pe ON pe.id = ps.entry_id
                 WHERE s.entry_id IN (SELECT value FROM json_each(?1))",
                vec![ids_json(entries)],
            )
            .await?;
        rows.iter()
            .map(|r| {
                Ok(ListingFact {
                    parent_id: r.try_get("", "parent_id")?,
                    parent_type: r.try_get("", "entry_type")?,
                    disc_no: r.try_get("", "disc_no")?,
                    track_no: r.try_get("", "track_no")?,
                })
            })
            .collect()
    }

    /// The entries of the artists credited as main artists on the sources
    /// of `entries`.
    pub async fn main_artist_entries(&self, entries: &[i64]) -> Result<Vec<i64>, Error> {
        let rows = self
            .rows(
                "WITH k AS (
                   SELECT * FROM effective_credit WHERE (source, identifier) IN
                     (SELECT source, identifier FROM entry_source
                      WHERE entry_id IN (SELECT value FROM json_each(?1)))
                 )
                 SELECT DISTINCT a.entry_id FROM k
                 JOIN entry_source a
                   ON a.source = k.artist_source AND a.identifier = k.artist_identifier
                 WHERE k.main_artist",
                vec![ids_json(entries)],
            )
            .await?;
        rows.iter()
            .map(|r| Ok(r.try_get("", "entry_id")?))
            .collect()
    }
}
