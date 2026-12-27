//! The local copy of AnisongDB: a SQLite file of its rows, one per song of an
//! anime, and which library source each matched row was attached to.

use std::{
    path::Path,
    sync::{Mutex, MutexGuard},
};

use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};

use crate::musicdb::{AnimeIds, AnimeSongKind};

/// One song as one anime used it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Song {
    /// AnimeNewsNetwork's id of the song in its anime.
    pub ann_song_id: i64,
    pub ann_id: i64,
    pub anime_en: Option<String>,
    pub anime_ja: Option<String>,
    pub vintage: Option<String>,
    /// `TV`, `movie`, `OVA`, ...
    pub anime_type: Option<String>,
    /// MyAnimeList, AniList, AniDB and Kitsu ids; ANN's is `ann_id`.
    pub ids: AnimeIds,
    pub kind: AnimeSongKind,
    /// `Opening 2` is 2; 0 for an insert song.
    pub number: i64,
    pub name: String,
    /// The byline as written.
    pub artist: String,
    pub vocalists: Vec<Person>,
    pub composers: Vec<Person>,
    pub arrangers: Vec<Person>,
    /// Seconds of the audio AnisongDB holds, often the TV size. The 2023
    /// copy has none.
    pub length: Option<f64>,
    /// `Standard`, `Character`, `Chanting`, `Instrumental`, ...
    pub category: Option<String>,
    pub dub: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Person {
    /// The first is the main one.
    pub names: Vec<String>,
}

/// The library source a row was attached through, and the pair it went to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Matched {
    /// The `ann_song_id` naming the library pair; several rows share it.
    pub pair: i64,
    pub ann_song_id: i64,
    pub source: String,
    pub identifier: String,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
-- `as_of`: when the data was read off AnisongDB; an older copy never
-- replaces a newer row.
CREATE TABLE IF NOT EXISTS song (
  ann_song_id INTEGER PRIMARY KEY, as_of TEXT NOT NULL, data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS matched (
  pair INTEGER NOT NULL, ann_song_id INTEGER NOT NULL,
  source TEXT NOT NULL, identifier TEXT NOT NULL,
  PRIMARY KEY (pair, ann_song_id));
";

pub struct Mirror {
    conn: Mutex<Connection>,
}

impl Mirror {
    /// Opens the copy for reading, as the provider does.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(60))?;
        conn.prepare("SELECT 1 FROM song, matched LIMIT 0")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Opens or creates the copy for writing.
    pub fn create(path: &Path) -> rusqlite::Result<Self> {
        Self::prepare(Connection::open(path)?)
    }

    pub fn in_memory() -> rusqlite::Result<Self> {
        Self::prepare(Connection::open_in_memory()?)
    }

    fn prepare(conn: Connection) -> rusqlite::Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(60))?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stores rows read on `as_of` (`YYYY-MM-DD`), keeping any newer ones.
    /// Returns how many were written.
    pub fn store(&self, songs: &[Song], as_of: &str) -> rusqlite::Result<usize> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let mut written = 0;
        {
            let mut put = tx.prepare(
                "INSERT INTO song VALUES (?1, ?2, ?3) \
                 ON CONFLICT (ann_song_id) DO UPDATE SET as_of = excluded.as_of, data = excluded.data \
                 WHERE excluded.as_of >= song.as_of",
            )?;
            for song in songs {
                let data = serde_json::to_string(song).expect("plain data serializes");
                written += put.execute(params![song.ann_song_id, as_of, data])?;
            }
        }
        tx.commit()?;
        Ok(written)
    }

    pub fn song(&self, ann_song_id: i64) -> rusqlite::Result<Option<Song>> {
        self.conn()
            .query_row(
                "SELECT data FROM song WHERE ann_song_id = ?1",
                [ann_song_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(|data| parse(&data))
            .transpose()
    }

    /// Every row, in id order.
    pub fn songs(&self) -> rusqlite::Result<Vec<Song>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT data FROM song ORDER BY ann_song_id")?;
        stmt.query_map([], |r| r.get::<_, String>(0))?
            .map(|data| parse(&data?))
            .collect()
    }

    /// Replaces the record of what is attached where.
    pub fn set_matched(&self, matched: &[Matched]) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM matched", [])?;
        for m in matched {
            tx.execute(
                "INSERT OR IGNORE INTO matched VALUES (?1, ?2, ?3, ?4)",
                params![m.pair, m.ann_song_id, m.source, m.identifier],
            )?;
        }
        tx.commit()
    }

    /// What is attached through the pair named `pair`.
    pub fn matched(&self, pair: i64) -> rusqlite::Result<Vec<Matched>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT pair, ann_song_id, source, identifier FROM matched WHERE pair = ?1 \
             ORDER BY ann_song_id",
        )?;
        stmt.query_map([pair], |r| {
            Ok(Matched {
                pair: r.get(0)?,
                ann_song_id: r.get(1)?,
                source: r.get(2)?,
                identifier: r.get(3)?,
            })
        })?
        .collect()
    }

    pub fn set_meta(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        self.conn().execute(
            "INSERT INTO meta VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// How many rows there are, by the date they were read.
    pub fn ages(&self) -> rusqlite::Result<Vec<(String, i64)>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT as_of, COUNT(*) FROM song GROUP BY as_of ORDER BY as_of")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }
}

fn parse(data: &str) -> rusqlite::Result<Song> {
    serde_json::from_str(data).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}
