//! The local copy of the three sites: a SQLite file holding their songs and
//! artists in one shape, whether they came from a dump or the API.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Mutex,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};

use super::{Site, links, links::VideoService};

/// A video shorter than its song by more than this is a preview or an
/// advertisement, not the recording.
const SHORTER_LIMIT_S: i64 = 30;
/// One longer by more than this holds more than the song.
const LONGER_LIMIT_S: i64 = 60;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Song {
    pub id: i64,
    /// The default name first.
    pub names: Vec<Name>,
    /// The sites' `songType`: `Original`, `Cover`, `Remix`, ...
    pub song_type: String,
    pub original: Option<i64>,
    /// Seconds, 0 when unknown.
    pub length: i64,
    pub artists: Vec<SongArtist>,
    #[serde(default)]
    pub pvs: Vec<Pv>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Name {
    pub name: String,
    /// `ja`, `ja-Latn`, `en`, or none when the site doesn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SongArtist {
    /// `None` for a name with no artist page.
    pub id: Option<i64>,
    /// As credited on this song.
    pub name: String,
    /// The roles as the site states them: `Composer, Lyricist`, or `Default`
    /// for the artist type's usual job.
    pub roles: String,
    pub support: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Pv {
    pub service: String,
    pub id: String,
    /// `Original`, `Reprint` or `Other`.
    pub pv_type: String,
    pub disabled: bool,
    /// Seconds, 0 when unknown.
    pub length: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Artist {
    pub id: i64,
    pub names: Vec<Name>,
    /// The sites' `artistType`: `Producer`, `Vocaloid`, `Circle`, ...
    pub artist_type: String,
    /// Web links that aren't marked disabled.
    pub links: Vec<String>,
    /// The voicebank this one is a version of (`初音ミク V4X` of one of
    /// `初音ミク`'s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<i64>,
}

impl Song {
    /// Whether a video this long can be this song.
    fn fits(&self, pv: &Pv) -> bool {
        self.length <= 0
            || pv.length <= 0
            || (pv.length >= self.length - SHORTER_LIMIT_S
                && pv.length <= self.length + LONGER_LIMIT_S)
    }

    /// Whether `pv` is an upload of this recording: the official one or a
    /// reprint of it, not another version, and of about the song's length.
    pub fn is_recording(&self, pv: &Pv) -> bool {
        matches!(pv.pv_type.as_str(), "Original" | "Reprint") && self.fits(pv)
    }
}

fn is_synthesizer(artist_type: &str) -> bool {
    !matches!(artist_type, "Utaite" | "OtherVocalist" | "Vocalist")
        && super::roles::is_singer_type(artist_type)
        || artist_type == "OtherVoiceSynthesizer"
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (
  site TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
  PRIMARY KEY (site, key));
CREATE TABLE IF NOT EXISTS song (
  site TEXT NOT NULL, id INTEGER NOT NULL, from_api INTEGER NOT NULL, data TEXT NOT NULL,
  PRIMARY KEY (site, id));
CREATE TABLE IF NOT EXISTS artist (
  site TEXT NOT NULL, id INTEGER NOT NULL, from_api INTEGER NOT NULL, data TEXT NOT NULL,
  PRIMARY KEY (site, id));
-- Videos that are uploads of a song's recording (`Song::is_recording`).
CREATE TABLE IF NOT EXISTS pv (
  site TEXT NOT NULL, service TEXT NOT NULL, video_id TEXT NOT NULL, song_id INTEGER NOT NULL,
  PRIMARY KEY (site, service, video_id, song_id));
CREATE INDEX IF NOT EXISTS pv_song ON pv (site, song_id);
CREATE TABLE IF NOT EXISTS link (
  site TEXT NOT NULL, artist_id INTEGER NOT NULL, key TEXT NOT NULL,
  PRIMARY KEY (site, artist_id, key));
CREATE INDEX IF NOT EXISTS link_key ON link (key);
-- Artists whose links would join several library artists: their links are
-- not used (`update::exclude_ambiguous_artists`).
CREATE TABLE IF NOT EXISTS unlinked_artist (
  site TEXT NOT NULL, id INTEGER NOT NULL, PRIMARY KEY (site, id));
-- API requests sent, for the daily limit.
CREATE TABLE IF NOT EXISTS request (site TEXT NOT NULL, at INTEGER NOT NULL);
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
        conn.prepare("SELECT 1 FROM song, artist, pv, link, unlinked_artist LIMIT 0")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Opens or creates the copy for writing.
    pub fn create(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(60))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn in_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub(super) fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn song(&self, site: Site, id: i64) -> rusqlite::Result<Option<Song>> {
        get(&self.conn(), "song", site, id)
    }

    pub fn artist(&self, site: Site, id: i64) -> rusqlite::Result<Option<Artist>> {
        get(&self.conn(), "artist", site, id)
    }

    /// The artist a credit of `id` counts for: a version of a voice
    /// synthesizer's voicebank is that voice, not another artist.
    pub fn voice(&self, site: Site, id: i64) -> rusqlite::Result<Option<Artist>> {
        let Some(mut artist) = self.artist(site, id)? else {
            return Ok(None);
        };
        let mut seen = HashSet::from([id]);
        while let Some(base) = artist.base
            && is_synthesizer(&artist.artist_type)
            && seen.insert(base)
            && let Some(found) = self.artist(site, base)?
        {
            artist = found;
        }
        Ok(Some(artist))
    }

    /// Stores songs and artists in one transaction. A dump's row never
    /// replaces one from the API, which is newer.
    pub fn store(
        &self,
        site: Site,
        songs: &[Song],
        artists: &[Artist],
        from_api: bool,
    ) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for song in songs {
            if !put(&tx, "song", site, song.id, song, from_api)? {
                continue;
            }
            tx.prepare_cached("DELETE FROM pv WHERE site = ?1 AND song_id = ?2")?
                .execute(params![site.source(), song.id])?;
            for pv in song.pvs.iter().filter(|pv| song.is_recording(pv)) {
                let Some(service) = VideoService::from_site_name(&pv.service) else {
                    continue;
                };
                tx.prepare_cached("INSERT OR IGNORE INTO pv VALUES (?1, ?2, ?3, ?4)")?
                    .execute(params![site.source(), service.source(), pv.id, song.id])?;
            }
        }
        for artist in artists {
            if !put(&tx, "artist", site, artist.id, artist, from_api)? {
                continue;
            }
            tx.prepare_cached("DELETE FROM link WHERE site = ?1 AND artist_id = ?2")?
                .execute(params![site.source(), artist.id])?;
            for link in &artist.links {
                if let Some(profile) = links::profile(link) {
                    tx.prepare_cached("INSERT OR IGNORE INTO link VALUES (?1, ?2, ?3)")?
                        .execute(params![site.source(), artist.id, profile.key])?;
                }
            }
        }
        tx.commit()
    }

    /// The one song of `site` this video is an upload of. A video listed on
    /// several (an album upload, a medley) names none of them.
    pub fn song_of_video(
        &self,
        site: Site,
        service: VideoService,
        video_id: &str,
    ) -> rusqlite::Result<Option<i64>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT song_id FROM pv WHERE site = ?1 AND service = ?2 AND video_id = ?3 LIMIT 2",
        )?;
        let ids = stmt
            .query_map(params![site.source(), service.source(), video_id], |r| {
                r.get::<_, i64>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((ids.len() == 1).then(|| ids[0]))
    }

    /// The song pages naming this video as their recording.
    pub fn songs_of_video(&self, url: &str) -> rusqlite::Result<Vec<(Site, String)>> {
        let Some((service, id)) = VideoService::parse(url) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for site in Site::ALL {
            if let Some(song) = self.song_of_video(site, service, id)? {
                out.push((site, site.song_url(song)));
            }
        }
        Ok(out)
    }

    /// The one artist of `site` whose page links `key`. A link two pages
    /// share (a circle's account on each member) names neither.
    fn artist_of_key(&self, site: Site, key: &str) -> rusqlite::Result<Option<i64>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare_cached("SELECT artist_id FROM link WHERE site = ?1 AND key = ?2 LIMIT 2")?;
        let ids = stmt
            .query_map(params![site.source(), key], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((ids.len() == 1).then(|| ids[0]))
    }

    fn is_unlinked(&self, site: Site, id: i64) -> rusqlite::Result<bool> {
        self.conn()
            .prepare_cached("SELECT 1 FROM unlinked_artist WHERE site = ?1 AND id = ?2")?
            .query_row(params![site.source(), id], |_| Ok(()))
            .optional()
            .map(|found| found.is_some())
    }

    /// The artist pages linking this profile.
    pub fn artists_of_link(&self, url: &str) -> rusqlite::Result<Vec<(Site, String)>> {
        let Some(profile) = links::profile(url) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for site in Site::ALL {
            if let Some(id) = self.artist_of_key(site, &profile.key)?
                && !self.is_unlinked(site, id)?
            {
                out.push((site, site.artist_url(id)));
            }
        }
        Ok(out)
    }

    /// The profiles that state `artist`'s identity, by source.
    pub fn profiles(
        &self,
        site: Site,
        artist: &Artist,
    ) -> rusqlite::Result<HashMap<&'static str, HashSet<String>>> {
        let mut out: HashMap<&'static str, HashSet<String>> = HashMap::new();
        if self.is_unlinked(site, artist.id)? {
            return Ok(out);
        }
        for profile in artist.links.iter().filter_map(|l| links::profile(l)) {
            if self.artist_of_key(site, &profile.key)? == Some(artist.id) {
                out.entry(profile.source).or_default().insert(profile.url);
            }
        }
        Ok(out)
    }

    pub fn meta(&self, site: Site, key: &str) -> rusqlite::Result<Option<String>> {
        self.conn()
            .query_row(
                "SELECT value FROM meta WHERE site = ?1 AND key = ?2",
                params![site.source(), key],
                |r| r.get(0),
            )
            .optional()
    }

    pub fn set_meta(&self, site: Site, key: &str, value: &str) -> rusqlite::Result<()> {
        self.conn().execute(
            "INSERT INTO meta VALUES (?1, ?2, ?3) \
             ON CONFLICT (site, key) DO UPDATE SET value = excluded.value",
            params![site.source(), key, value],
        )?;
        Ok(())
    }
}

fn get<T: serde::de::DeserializeOwned>(
    conn: &Connection,
    table: &str,
    site: Site,
    id: i64,
) -> rusqlite::Result<Option<T>> {
    conn.prepare_cached(&format!(
        "SELECT data FROM {table} WHERE site = ?1 AND id = ?2"
    ))?
    .query_row(params![site.source(), id], |r| r.get::<_, String>(0))
    .optional()?
    .map(|data| {
        serde_json::from_str(&data).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })
    })
    .transpose()
}

/// Whether the row was written.
fn put<T: Serialize>(
    conn: &Connection,
    table: &str,
    site: Site,
    id: i64,
    value: &T,
    from_api: bool,
) -> rusqlite::Result<bool> {
    let data = serde_json::to_string(value).expect("plain data serializes");
    let changed = conn
        .prepare_cached(&format!(
            "INSERT INTO {table} VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (site, id) DO UPDATE SET from_api = excluded.from_api, data = excluded.data \
             WHERE excluded.from_api >= {table}.from_api"
        ))?
        .execute(params![site.source(), id, from_api, data])?;
    Ok(changed > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: i64, length: i64, pvs: &[(&str, &str, i64)]) -> Song {
        Song {
            id,
            length,
            pvs: pvs
                .iter()
                .map(|(video, pv_type, length)| Pv {
                    service: "Youtube".into(),
                    id: (*video).into(),
                    pv_type: (*pv_type).into(),
                    disabled: false,
                    length: *length,
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn only_uploads_of_the_recording_name_a_song() {
        let mirror = Mirror::in_memory().unwrap();
        let songs = [
            song(
                1,
                240,
                &[
                    ("official", "Original", 240),
                    ("reprint", "Reprint", 241),
                    ("other", "Other", 240),
                    ("preview", "Original", 60),
                    ("album", "Original", 1800),
                    ("medley", "Original", 240),
                ],
            ),
            song(2, 240, &[("medley", "Original", 240)]),
        ];
        mirror.store(Site::VocaDb, &songs, &[], false).unwrap();
        let of = |video: &str| {
            mirror
                .song_of_video(Site::VocaDb, VideoService::Youtube, video)
                .unwrap()
        };
        assert_eq!(of("official"), Some(1));
        assert_eq!(of("reprint"), Some(1));
        for video in ["other", "preview", "album", "medley", "unknown"] {
            assert_eq!(of(video), None, "{video}");
        }
    }

    #[test]
    fn a_dump_does_not_replace_the_api() {
        let mirror = Mirror::in_memory().unwrap();
        let newer = song(1, 240, &[("new", "Original", 240)]);
        mirror.store(Site::VocaDb, &[newer], &[], true).unwrap();
        let dumped = song(1, 200, &[("old", "Original", 200)]);
        mirror.store(Site::VocaDb, &[dumped], &[], false).unwrap();
        assert_eq!(mirror.song(Site::VocaDb, 1).unwrap().unwrap().length, 240);
    }

    #[test]
    fn a_shared_link_names_neither_artist() {
        let mirror = Mirror::in_memory().unwrap();
        let artist = |id, links: &[&str]| Artist {
            id,
            links: links.iter().map(|l| (*l).into()).collect(),
            ..Default::default()
        };
        let artists = [
            artist(
                1,
                &["https://twitter.com/circle", "https://twitter.com/one"],
            ),
            artist(2, &["https://twitter.com/circle"]),
        ];
        mirror.store(Site::VocaDb, &[], &artists, false).unwrap();
        assert!(
            mirror
                .artists_of_link("https://twitter.com/circle")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            mirror.artists_of_link("https://x.com/one").unwrap(),
            [(Site::VocaDb, "https://vocadb.net/Ar/1".into())]
        );
        let profiles = mirror.profiles(Site::VocaDb, &artists[0]).unwrap();
        assert_eq!(profiles["unknown_url"].len(), 1);
    }
}
