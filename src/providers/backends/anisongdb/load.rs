//! Reading a copy of AnisongDB somebody already has: the SQLite file its
//! repository publishes (`app/data/`), or JSON arrays of the site's API
//! answers. Nothing here asks the site anything.

use std::{collections::HashMap, path::Path};

use anyhow::{Context as _, bail};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::Value;

use super::mirror::{Person, Song};
use crate::musicdb::{AnimeIds, AnimeSongKind};

/// The rows of `path`, whichever of the two it is.
pub fn read(path: &Path) -> anyhow::Result<Vec<Song>> {
    let mut magic = [0u8; 16];
    let is_sqlite = std::io::Read::read_exact(
        &mut std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?,
        &mut magic,
    )
    .is_ok()
        && &magic == b"SQLite format 3\0";
    if is_sqlite {
        read_sqlite(path)
    } else {
        read_json(&std::fs::read(path)?)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiSong {
    ann_id: Option<i64>,
    ann_song_id: Option<i64>,
    #[serde(rename = "animeENName")]
    anime_en_name: Option<String>,
    #[serde(rename = "animeJPName")]
    anime_jp_name: Option<String>,
    anime_vintage: Option<String>,
    anime_type: Option<String>,
    #[serde(default, rename = "linked_ids")]
    linked_ids: Option<LinkedIds>,
    song_type: String,
    song_name: String,
    song_artist: Option<String>,
    song_category: Option<String>,
    song_length: Option<f64>,
    #[serde(default)]
    is_dub: Option<bool>,
    #[serde(default)]
    artists: Vec<ApiArtist>,
    #[serde(default)]
    composers: Vec<ApiArtist>,
    #[serde(default)]
    arrangers: Vec<ApiArtist>,
}

#[derive(Default, Deserialize)]
struct LinkedIds {
    myanimelist: Option<i64>,
    anilist: Option<i64>,
    anidb: Option<i64>,
    kitsu: Option<i64>,
}

#[derive(Deserialize)]
struct ApiArtist {
    #[serde(default)]
    names: Vec<String>,
}

/// `Opening 2`, `Ending 1`, `Insert Song`.
fn song_type(raw: &str) -> Option<(AnimeSongKind, i64)> {
    let mut words = raw.split_whitespace();
    let kind = match words.next()? {
        "Opening" => AnimeSongKind::Opening,
        "Ending" => AnimeSongKind::Ending,
        "Insert" => return Some((AnimeSongKind::Insert, 0)),
        _ => return None,
    };
    Some((kind, words.next().and_then(|n| n.parse().ok()).unwrap_or(0)))
}

fn non_empty(text: Option<String>) -> Option<String> {
    text.filter(|t| !t.trim().is_empty())
}

fn people(artists: Vec<ApiArtist>) -> Vec<Person> {
    artists
        .into_iter()
        .filter(|a| !a.names.is_empty())
        .map(|a| Person { names: a.names })
        .collect()
}

/// An array of API rows, bare or as `{"response": [...]}`.
pub fn read_json(bytes: &[u8]) -> anyhow::Result<Vec<Song>> {
    let value: Value = serde_json::from_slice(bytes).context("not JSON")?;
    let rows = match value {
        Value::Array(rows) => rows,
        Value::Object(mut o) => match o.remove("response") {
            Some(Value::Array(rows)) => rows,
            _ => bail!("no array of songs"),
        },
        _ => bail!("no array of songs"),
    };
    let mut out = Vec::new();
    for row in rows {
        let row: ApiSong = serde_json::from_value(row).context("unexpected row shape")?;
        let (Some(ann_song_id @ 1..), Some(ann_id), Some((kind, number))) =
            (row.ann_song_id, row.ann_id, song_type(&row.song_type))
        else {
            continue;
        };
        let ids = row.linked_ids.unwrap_or_default();
        out.push(Song {
            ann_song_id,
            ann_id,
            anime_en: non_empty(row.anime_en_name),
            anime_ja: non_empty(row.anime_jp_name),
            vintage: non_empty(row.anime_vintage),
            anime_type: non_empty(row.anime_type),
            ids: AnimeIds {
                ann: Some(ann_id),
                mal: ids.myanimelist,
                anilist: ids.anilist,
                anidb: ids.anidb,
                kitsu: ids.kitsu,
            },
            kind,
            number,
            name: row.song_name,
            artist: row.song_artist.unwrap_or_default(),
            vocalists: people(row.artists),
            composers: people(row.composers),
            arrangers: people(row.arrangers),
            length: row.song_length.filter(|l| *l > 0.0),
            category: non_empty(row.song_category),
            dub: row.is_dub.unwrap_or(false),
        });
    }
    Ok(out)
}

/// The published database file (`songs`, `animes`, `link_song_artist`,
/// `link_artist_name`). It knows ANN's anime ids only.
pub fn read_sqlite(path: &Path) -> anyhow::Result<Vec<Song>> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut names: HashMap<i64, Vec<String>> = HashMap::new();
    let mut stmt =
        db.prepare("SELECT artist_id, name FROM link_artist_name ORDER BY inserted_order")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        names.entry(r.get(0)?).or_default().push(r.get(1)?);
    }

    let mut people: HashMap<(i64, String), Vec<Person>> = HashMap::new();
    let mut stmt =
        db.prepare("SELECT song_id, role_type, artist_id FROM link_song_artist ORDER BY rowid")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        if let Some(names) = names.get(&r.get(2)?) {
            people
                .entry((r.get(0)?, r.get(1)?))
                .or_default()
                .push(Person {
                    names: names.clone(),
                });
        }
    }

    let mut stmt = db.prepare(
        "SELECT s.id, s.ann_song_id, s.ann_id, s.song_type, s.song_number, s.song_name, \
                s.song_artist, s.song_category, a.anime_en_name, a.anime_jp_name, \
                a.anime_season, a.anime_type \
         FROM songs s JOIN animes a ON a.ann_id = s.ann_id WHERE s.ann_song_id > 0",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let kind = match r.get::<_, i64>(3)? {
            1 => AnimeSongKind::Opening,
            2 => AnimeSongKind::Ending,
            3 => AnimeSongKind::Insert,
            _ => continue,
        };
        let mut role = |role: &str| people.remove(&(id, role.to_owned())).unwrap_or_default();
        out.push(Song {
            ann_song_id: r.get(1)?,
            ann_id: r.get(2)?,
            anime_en: non_empty(r.get(8)?),
            anime_ja: non_empty(r.get(9)?),
            vintage: non_empty(r.get(10)?),
            anime_type: non_empty(r.get(11)?),
            ids: AnimeIds {
                ann: Some(r.get(2)?),
                ..Default::default()
            },
            kind,
            number: r.get(4)?,
            name: r.get(5)?,
            artist: r.get(6)?,
            vocalists: role("vocalist"),
            composers: role("composer"),
            arrangers: role("arranger"),
            length: None,
            category: non_empty(r.get(7)?),
            dub: false,
        });
    }
    Ok(out)
}
