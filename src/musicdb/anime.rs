//! Which anime a song opens, ends or plays in, and the other rows an AnisongDB
//! match adds (`providers::backends::anisongdb`).
//!
//! A match adds one `anisongdb` pair to the song's entry, linked to the
//! library pair it was recognised by, so it goes wherever that pair goes when
//! entries merge or split. The pair holds the composer and arranger as text
//! credits: it names nobody, so it adds no artist entry and no alias, and
//! nothing can be joined through it.

use std::collections::BTreeSet;

use sea_orm::{ConnectionTrait, Statement, Value};
use serde::{Deserialize, Serialize};

use super::{Error, LINK_VIA_FETCH, MusicDb, begin_write};
use crate::providers::types::TextCredit;

/// The source key of the pairs.
pub const ANISONGDB_SOURCE: &str = "anisongdb";

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pair_anime (
    source TEXT NOT NULL,
    identifier TEXT NOT NULL,
    ann_song_id INTEGER NOT NULL,
    data TEXT NOT NULL,
    PRIMARY KEY (source, identifier, ann_song_id)
);";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnimeSongKind {
    #[default]
    Opening,
    Ending,
    Insert,
}

/// An anime's ids on the sites AnisongDB links it to.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnimeIds {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mal: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anilist: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ann: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anidb: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kitsu: Option<i64>,
}

/// One use of a song in an anime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnimeSong {
    /// ANN's id of the song in this anime.
    pub ann_song_id: i64,
    pub kind: AnimeSongKind,
    /// `Opening 2` is 2; 0 for an insert song.
    pub number: i64,
    /// Title and byline as AnisongDB writes them.
    pub song_name: String,
    pub song_artist: String,
    pub anime_en: Option<String>,
    pub anime_ja: Option<String>,
    /// `Fall 2007`.
    pub vintage: Option<String>,
    pub anime_type: Option<String>,
    pub ids: AnimeIds,
}

/// One `anisongdb` pair to have in the library.
#[derive(Clone, Debug)]
pub struct AnisongPair {
    pub identifier: String,
    /// The library pair it was recognised by.
    pub anchor: (String, String),
    pub credits: Vec<TextCredit>,
    pub anime: Vec<AnimeSong>,
}

/// What `apply_anisong` did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AnisongApplied {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
}

impl MusicDb {
    fn sql(&self, sql: &str, values: Vec<Value>) -> Statement {
        Statement::from_sql_and_values(self.db.get_database_backend(), sql, values)
    }

    /// The anime uses recorded on any of `pairs`, openings first. None from a
    /// library without the table (an older edge snapshot).
    pub async fn anime_of_pairs(
        &self,
        pairs: &[(String, String)],
    ) -> Result<Vec<AnimeSong>, Error> {
        let has_table = self
            .db
            .query_one_raw(self.sql(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'pair_anime'",
                Vec::new(),
            ))
            .await?
            .is_some();
        if pairs.is_empty() || !has_table {
            return Ok(Vec::new());
        }
        let rows = self
            .db
            .query_all_raw(self.sql(
                "SELECT data FROM pair_anime WHERE (source, identifier) IN \
                 (SELECT value ->> 0, value ->> 1 FROM json_each(?))",
                vec![
                    serde_json::to_string(pairs)
                        .expect("pairs serialize")
                        .into(),
                ],
            ))
            .await?;
        let mut out: Vec<AnimeSong> = Vec::new();
        for row in rows {
            let data: String = row.try_get("", "data")?;
            let song: AnimeSong = serde_json::from_str(&data)
                .map_err(|e| Error::InvalidInput(format!("pair_anime: {e}")))?;
            if !out.iter().any(|s| s.ann_song_id == song.ann_song_id) {
                out.push(song);
            }
        }
        out.sort_by_key(|s| (s.ids.ann, s.kind, s.number, s.ann_song_id));
        Ok(out)
    }

    /// Makes the library's `anisongdb` pairs exactly `pairs`, in one
    /// transaction. Adds a pair to its anchor's entry, updates it in place,
    /// and removes the ones not listed; no pair ever changes entry, so this
    /// joins and splits nothing.
    ///
    /// The entries touched are not queued for soft-dedup again: the pairs add
    /// nothing it compares.
    pub async fn apply_anisong(&self, pairs: &[AnisongPair]) -> Result<AnisongApplied, Error> {
        let _guard = self.write_lock.lock().await;
        let txn = begin_write(&self.db).await?;
        let mut done = AnisongApplied::default();

        // Where each anchor and each existing pair is.
        let mut entry_of_anchor = Vec::with_capacity(pairs.len());
        for pair in pairs {
            let entry = txn
                .query_one_raw(self.sql(
                    "SELECT entry_id FROM entry_source WHERE source = ? AND identifier = ?",
                    vec![pair.anchor.0.clone().into(), pair.anchor.1.clone().into()],
                ))
                .await?
                .map(|r| r.try_get::<i64>("", "entry_id"))
                .transpose()?;
            entry_of_anchor.push(entry);
        }
        let mut existing = std::collections::HashMap::new();
        for row in txn
            .query_all_raw(self.sql(
                "SELECT identifier, entry_id FROM entry_source WHERE source = ?",
                vec![ANISONGDB_SOURCE.into()],
            ))
            .await?
        {
            existing.insert(
                row.try_get::<String>("", "identifier")?,
                row.try_get::<i64>("", "entry_id")?,
            );
        }

        let touched: BTreeSet<i64> = entry_of_anchor
            .iter()
            .flatten()
            .chain(existing.values())
            .copied()
            .collect();
        let touched = serde_json::to_string(&touched).expect("ids serialize");
        let clean: Vec<i64> = txn
            .query_all_raw(self.sql(
                "SELECT id FROM entry WHERE id IN (SELECT value FROM json_each(?)) \
                 AND (changed_at IS NULL OR changed_at < softmatch_checked_at)",
                vec![touched.into()],
            ))
            .await?
            .iter()
            .map(|r| r.try_get::<i64>("", "id"))
            .collect::<Result<_, _>>()?;

        // Gone from the list, or listed for another entry than it is on.
        let stale: Vec<&String> = existing
            .iter()
            .filter(|(identifier, entry)| {
                !pairs
                    .iter()
                    .zip(&entry_of_anchor)
                    .any(|(p, at)| &p.identifier == *identifier && *at == Some(**entry))
            })
            .map(|(identifier, _)| identifier)
            .collect();
        for identifier in &stale {
            for sql in [
                "DELETE FROM pair_link WHERE (source_a = ?1 AND identifier_a = ?2) \
                 OR (source_b = ?1 AND identifier_b = ?2)",
                "DELETE FROM pair_anime WHERE source = ?1 AND identifier = ?2",
                "DELETE FROM entry_source WHERE source = ?1 AND identifier = ?2",
            ] {
                txn.execute_raw(self.sql(
                    sql,
                    vec![ANISONGDB_SOURCE.into(), (*identifier).clone().into()],
                ))
                .await?;
            }
            done.removed += 1;
        }

        for (pair, entry) in pairs.iter().zip(&entry_of_anchor) {
            let Some(entry) = *entry else {
                continue;
            };
            let extra = (!pair.credits.is_empty())
                .then(|| serde_json::json!({ "credits": pair.credits }).to_string());
            // Unfetched: it gives the song no name, length or artists, so
            // it must not count as the song's full data (`promote`).
            txn.execute_raw(self.sql(
                "INSERT INTO entry_source (source, identifier, entry_id, track_extra) \
                 VALUES (?, ?, ?, ?) ON CONFLICT (source, identifier) \
                 DO UPDATE SET track_extra = excluded.track_extra",
                vec![
                    ANISONGDB_SOURCE.into(),
                    pair.identifier.clone().into(),
                    entry.into(),
                    extra.into(),
                ],
            ))
            .await?;
            if existing.contains_key(&pair.identifier) && !stale.contains(&&pair.identifier) {
                done.updated += 1;
            } else {
                done.added += 1;
            }

            // The pair states the link itself, so only a fetch of it could
            // take it back.
            let me = (ANISONGDB_SOURCE.to_owned(), pair.identifier.clone());
            let (a, b) = super::link_key(&me, &pair.anchor);
            txn.execute_raw(self.sql(
                "DELETE FROM pair_link WHERE asserted_source = ? AND asserted_identifier = ?",
                vec![me.0.clone().into(), me.1.clone().into()],
            ))
            .await?;
            txn.execute_raw(self.sql(
                "INSERT OR IGNORE INTO pair_link (source_a, identifier_a, source_b, identifier_b, \
                 asserted_source, asserted_identifier, via) VALUES (?, ?, ?, ?, ?, ?, ?)",
                vec![
                    a.0.into(),
                    a.1.into(),
                    b.0.into(),
                    b.1.into(),
                    me.0.into(),
                    me.1.into(),
                    LINK_VIA_FETCH.into(),
                ],
            ))
            .await?;

            txn.execute_raw(self.sql(
                "DELETE FROM pair_anime WHERE source = ? AND identifier = ?",
                vec![ANISONGDB_SOURCE.into(), pair.identifier.clone().into()],
            ))
            .await?;
            for song in &pair.anime {
                txn.execute_raw(self.sql(
                    "INSERT OR REPLACE INTO pair_anime VALUES (?, ?, ?, ?)",
                    vec![
                        ANISONGDB_SOURCE.into(),
                        pair.identifier.clone().into(),
                        song.ann_song_id.into(),
                        serde_json::to_string(song).expect("plain data").into(),
                    ],
                ))
                .await?;
            }
        }

        txn.execute_raw(self.sql(
            "UPDATE entry SET softmatch_checked_at = changed_at + 1 \
             WHERE id IN (SELECT value FROM json_each(?)) AND changed_at IS NOT NULL",
            vec![serde_json::to_string(&clean).expect("ids serialize").into()],
        ))
        .await?;
        txn.commit().await?;
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::types::{EntrySpecificData, EntryType};

    async fn song(db: &MusicDb, pair: (&str, &str)) -> i64 {
        let id = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        db.upsert_pair(
            pair.0,
            pair.1,
            id,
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
        id
    }

    fn pair(identifier: &str, anchor: (&str, &str)) -> AnisongPair {
        AnisongPair {
            identifier: identifier.into(),
            anchor: (anchor.0.into(), anchor.1.into()),
            credits: vec![TextCredit {
                role: "Composer".into(),
                name: "Jun Maeda".into(),
            }],
            anime: vec![AnimeSong {
                ann_song_id: 1,
                kind: AnimeSongKind::Ending,
                number: 1,
                song_name: "Dango Daikazoku".into(),
                song_artist: "Chata".into(),
                anime_en: Some("Clannad".into()),
                anime_ja: None,
                vintage: None,
                anime_type: None,
                ids: AnimeIds {
                    mal: Some(2167),
                    ..Default::default()
                },
            }],
        }
    }

    #[tokio::test]
    async fn pairs_are_added_updated_and_removed_without_moving_anything() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let a = song(&db, ("youtube", "a")).await;
        let b = song(&db, ("youtube", "b")).await;
        let entry =
            async |p: &(String, String)| db.find_entry_id_by_pair(&p.0, &p.1).await.unwrap();
        let ours = (ANISONGDB_SOURCE.to_owned(), "x".to_owned());

        let done = db
            .apply_anisong(&[pair("x", ("youtube", "a"))])
            .await
            .unwrap();
        assert_eq!(done.added, 1);
        assert_eq!(entry(&ours).await, Some(a));
        assert_eq!(
            db.anime_of_pairs(std::slice::from_ref(&ours))
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.links_among(&[ours.clone(), ("youtube".into(), "a".into())])
                .await
                .unwrap()
                .len(),
            1
        );

        let done = db
            .apply_anisong(&[pair("x", ("youtube", "a"))])
            .await
            .unwrap();
        assert_eq!((done.added, done.updated, done.removed), (0, 1, 0));

        // Now said of the other song: the old row goes, the new one is added.
        let done = db
            .apply_anisong(&[pair("x", ("youtube", "b"))])
            .await
            .unwrap();
        assert_eq!((done.added, done.removed), (1, 1));
        assert_eq!(entry(&ours).await, Some(b));

        assert_eq!(db.apply_anisong(&[]).await.unwrap().removed, 1);
        assert_eq!(entry(&ours).await, None);
        assert!(db.anime_of_pairs(&[ours]).await.unwrap().is_empty());
        assert_eq!(entry(&("youtube".into(), "a".into())).await, Some(a));
    }
}
