//! Filling the local copy (`vocadb_update`): the sites' dumps, then the
//! newest-first listings of their API for what the dumps lack.
//!
//! The dumps are uneven: VocaDB's stops at songs added around 2020, and all
//! three list only `Original` videos, so reprints are known only for songs
//! read from the API. A song already copied is not asked for again, so edits
//! to it wait for a newer dump.

use std::{
    collections::{HashMap, HashSet},
    io::Read as _,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Context as _;
use rusqlite::{Connection, OpenFlags, params};
use serde::Deserialize;

use super::{
    Site, links,
    mirror::{Artist, Mirror, Name, Pv, Song, SongArtist},
};

/// Said to the sites instead of naming the user or project.
const USER_AGENT: &str = "generic-music-client/1.0";
/// Requests per site in any 24 hours, whatever a run asks for. Their rules
/// call "thousands per day" without permission an attack.
pub const DAILY_LIMIT: u32 = 700;
/// Between two requests.
const GAP: Duration = Duration::from_millis(1500);
const PAGE: usize = 100;
/// Listing pages re-read when resuming, in case entries were deleted since.
const OVERLAP: usize = 10;

pub fn dump_url(site: Site) -> String {
    format!("https://vocaloid.eu/{}/dump.zip", site.source())
}

/// The bits of a dump's `roles`, lowest first.
const ROLE_BITS: &[&str] = &[
    "Animator",
    "Arranger",
    "Composer",
    "Distributor",
    "Illustrator",
    "Instrumentalist",
    "Lyricist",
    "Mastering",
    "Publisher",
    "Vocalist",
    "VoiceManipulator",
    "Other",
    "Mixer",
    "Chorus",
    "Encoder",
    "VocalDataProvider",
    "RecordingEngineer",
];

fn role_names(bits: u32) -> String {
    let names: Vec<&str> = ROLE_BITS
        .iter()
        .enumerate()
        .filter(|(i, _)| bits >> i & 1 == 1)
        .map(|(_, name)| *name)
        .collect();
    if names.is_empty() {
        "Default".into()
    } else {
        names.join(", ")
    }
}

#[derive(Deserialize)]
struct RawName {
    language: String,
    value: String,
}

fn locale(language: &str) -> Option<String> {
    match language {
        "Japanese" => Some("ja".into()),
        "Romaji" => Some("ja-Latn".into()),
        "English" => Some("en".into()),
        _ => None,
    }
}

/// The default name first, then the others once each.
fn names(default: Option<&str>, raw: Vec<RawName>) -> Vec<Name> {
    let mut out: Vec<Name> = Vec::new();
    if let Some(default) = default.filter(|d| !d.is_empty()) {
        out.push(Name {
            name: default.to_owned(),
            locale: raw
                .iter()
                .find(|n| n.value == default)
                .and_then(|n| locale(&n.language)),
        });
    }
    for n in raw {
        if !n.value.is_empty() && out.iter().all(|seen| seen.name != n.value) {
            out.push(Name {
                locale: locale(&n.language),
                name: n.value,
            });
        }
    }
    out
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPv {
    service: String,
    pv_id: String,
    pv_type: String,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    length: i64,
}

impl From<RawPv> for Pv {
    fn from(p: RawPv) -> Self {
        Pv {
            service: p.service,
            id: p.pv_id,
            pv_type: p.pv_type,
            disabled: p.disabled,
            length: p.length,
        }
    }
}

#[derive(Deserialize)]
struct RawWebLink {
    url: String,
    #[serde(default)]
    disabled: bool,
}

fn links_of(raw: Vec<RawWebLink>) -> Vec<String> {
    raw.into_iter()
        .filter(|l| !l.disabled)
        .map(|l| l.url)
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DumpTranslated {
    default: Option<String>,
}

#[derive(Deserialize)]
struct DumpRef {
    id: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DumpSongArtist {
    id: Option<i64>,
    #[serde(default)]
    name_hint: String,
    #[serde(default)]
    roles: u32,
    #[serde(default)]
    is_support: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DumpSong {
    id: i64,
    #[serde(default)]
    names: Vec<RawName>,
    translated_name: Option<DumpTranslated>,
    song_type: String,
    original_version: Option<DumpRef>,
    #[serde(default)]
    length_seconds: i64,
    #[serde(default)]
    artists: Vec<DumpSongArtist>,
    pvs: Option<Vec<RawPv>>,
}

impl From<DumpSong> for Song {
    fn from(s: DumpSong) -> Self {
        Song {
            id: s.id,
            names: names(
                s.translated_name.and_then(|t| t.default).as_deref(),
                s.names,
            ),
            song_type: s.song_type,
            original: s.original_version.and_then(|o| o.id).filter(|id| *id > 0),
            length: s.length_seconds,
            artists: s
                .artists
                .into_iter()
                .map(|a| SongArtist {
                    id: a.id.filter(|id| *id > 0),
                    name: a.name_hint,
                    roles: role_names(a.roles),
                    support: a.is_support,
                })
                .collect(),
            pvs: s
                .pvs
                .unwrap_or_default()
                .into_iter()
                .map(Pv::from)
                .collect(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DumpArtist {
    id: i64,
    #[serde(default)]
    names: Vec<RawName>,
    translated_name: Option<DumpTranslated>,
    artist_type: String,
    #[serde(default)]
    web_links: Vec<RawWebLink>,
    base_voicebank: Option<ArtistId>,
}

#[derive(Deserialize)]
struct ArtistId {
    id: i64,
}

impl From<DumpArtist> for Artist {
    fn from(a: DumpArtist) -> Self {
        Artist {
            id: a.id,
            names: names(
                a.translated_name.and_then(|t| t.default).as_deref(),
                a.names,
            ),
            artist_type: a.artist_type,
            links: links_of(a.web_links),
            base: a.base_voicebank.map(|b| b.id),
        }
    }
}

/// Replaces the site's dumped rows with `zip`'s. Rows from the API stay.
pub fn load_dump(mirror: &Mirror, site: Site, zip: &Path) -> anyhow::Result<(usize, usize)> {
    let file = std::fs::File::open(zip).with_context(|| format!("opening {}", zip.display()))?;
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file))?;
    {
        let conn = mirror.conn();
        conn.execute_batch("BEGIN")?;
        for table in ["song", "artist"] {
            conn.execute(
                &format!("DELETE FROM {table} WHERE site = ?1 AND from_api = 0"),
                [site.source()],
            )?;
        }
        conn.execute(
            "DELETE FROM pv WHERE site = ?1 AND song_id NOT IN (SELECT id FROM song WHERE site = ?1)",
            [site.source()],
        )?;
        conn.execute(
            "DELETE FROM link WHERE site = ?1 AND artist_id NOT IN (SELECT id FROM artist WHERE site = ?1)",
            [site.source()],
        )?;
        conn.execute_batch("COMMIT")?;
    }
    let (mut songs, mut artists) = (0, 0);
    let (mut max_song, mut max_artist) = (0, 0);
    let entries: Vec<String> = archive.file_names().map(str::to_owned).collect();
    let mut text = String::new();
    for entry in entries {
        let kind = match entry.split_once('/') {
            Some((kind @ ("Songs" | "Artists"), file)) if file.ends_with(".json") => kind,
            _ => continue,
        };
        text.clear();
        archive.by_name(&entry)?.read_to_string(&mut text)?;
        let json = text.trim_start_matches('\u{feff}');
        let context = || format!("reading {entry}");
        if kind == "Songs" {
            let batch: Vec<Song> = serde_json::from_str::<Vec<DumpSong>>(json)
                .with_context(context)?
                .into_iter()
                .map(Song::from)
                .collect();
            songs += batch.len();
            max_song = batch.iter().map(|s| s.id).fold(max_song, i64::max);
            mirror.store(site, &batch, &[], false)?;
        } else {
            let batch: Vec<Artist> = serde_json::from_str::<Vec<DumpArtist>>(json)
                .with_context(context)?
                .into_iter()
                .map(Artist::from)
                .collect();
            artists += batch.len();
            max_artist = batch.iter().map(|a| a.id).fold(max_artist, i64::max);
            mirror.store(site, &[], &batch, false)?;
        }
    }
    anyhow::ensure!(
        songs > 0 && artists > 0,
        "{} holds no songs or artists",
        zip.display()
    );
    mirror.set_meta(site, Kind::Songs.key("dump_max"), &max_song.to_string())?;
    mirror.set_meta(site, Kind::Artists.key("dump_max"), &max_artist.to_string())?;
    mirror.set_meta(site, "dump_loaded_at", &now().to_string())?;
    Ok((songs, artists))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiArtistRef {
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    artist_type: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiSongArtist {
    artist: Option<ApiArtistRef>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    roles: String,
    #[serde(default)]
    is_support: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiSong {
    id: i64,
    #[serde(default)]
    default_name: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    names: Vec<RawName>,
    song_type: String,
    original_version_id: Option<i64>,
    #[serde(default)]
    length_seconds: i64,
    #[serde(default)]
    artists: Vec<ApiSongArtist>,
    #[serde(default)]
    pvs: Vec<RawPv>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiArtist {
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    names: Vec<RawName>,
    artist_type: String,
    #[serde(default)]
    web_links: Vec<RawWebLink>,
    base_voicebank: Option<ArtistId>,
}

/// Stores a listing's songs, and a row for each artist not known yet (an
/// artist listing fills in their links).
fn store_api_songs(mirror: &Mirror, site: Site, items: Vec<ApiSong>) -> anyhow::Result<()> {
    let mut songs = Vec::new();
    let mut artists = Vec::new();
    let mut seen = HashSet::new();
    for s in items {
        let default = [&s.default_name, &s.name]
            .into_iter()
            .find(|n| !n.is_empty())
            .cloned();
        let mut credits = Vec::new();
        for a in s.artists {
            let id = a.artist.as_ref().map(|r| r.id).filter(|id| *id > 0);
            if let Some(r) = a.artist
                && seen.insert(r.id)
                && mirror.artist(site, r.id)?.is_none()
            {
                artists.push(Artist {
                    id: r.id,
                    names: names(Some(&r.name), Vec::new()),
                    artist_type: r.artist_type,
                    links: Vec::new(),
                    base: None,
                });
            }
            credits.push(SongArtist {
                id,
                name: a.name,
                roles: if a.roles.is_empty() {
                    "Default".into()
                } else {
                    a.roles
                },
                support: a.is_support,
            });
        }
        songs.push(Song {
            id: s.id,
            names: names(default.as_deref(), s.names),
            song_type: s.song_type,
            original: s.original_version_id.filter(|id| *id > 0),
            length: s.length_seconds,
            artists: credits,
            pvs: s.pvs.into_iter().map(Pv::from).collect(),
        });
    }
    // Before the songs, so a reader never sees a credit without its type.
    mirror.store(site, &[], &artists, false)?;
    mirror.store(site, &songs, &[], true)?;
    Ok(())
}

fn store_api_artists(mirror: &Mirror, site: Site, items: Vec<ApiArtist>) -> anyhow::Result<()> {
    let artists: Vec<Artist> = items
        .into_iter()
        .map(|a| Artist {
            id: a.id,
            names: names(Some(&a.name), a.names),
            artist_type: a.artist_type,
            links: links_of(a.web_links),
            base: a.base_voicebank.map(|b| b.id),
        })
        .collect();
    mirror.store(site, &[], &artists, true)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Songs,
    Artists,
}

impl Kind {
    fn path(self) -> &'static str {
        match self {
            Kind::Songs => "songs",
            Kind::Artists => "artists",
        }
    }

    fn fields(self) -> &'static str {
        match self {
            Kind::Songs => "Artists,PVs,Names",
            Kind::Artists => "WebLinks,Names,BaseVoicebank",
        }
    }

    fn key(self, name: &str) -> &'static str {
        match (self, name) {
            (Kind::Songs, "dump_max") => "songs_dump_max",
            (Kind::Songs, "high") => "songs_high",
            (Kind::Songs, "low") => "songs_low",
            (Kind::Songs, "cursor") => "songs_cursor",
            (Kind::Artists, "dump_max") => "artists_dump_max",
            (Kind::Artists, "high") => "artists_high",
            (Kind::Artists, "low") => "artists_low",
            (Kind::Artists, "cursor") => "artists_cursor",
            _ => unreachable!("unknown state key"),
        }
    }
}

/// One listing page, newest first, from `start`.
pub trait Listing {
    fn page(
        &mut self,
        site: Site,
        kind: Kind,
        start: usize,
    ) -> anyhow::Result<Vec<serde_json::Value>>;
}

/// The sites' API, at one request per `GAP` and no more than `budget` for
/// each site in this run.
pub struct Api<'a> {
    client: reqwest::blocking::Client,
    mirror: &'a Mirror,
    budget: u32,
    used: HashMap<Site, u32>,
    last: Option<std::time::Instant>,
}

/// The run's budget or the daily limit is used up.
#[derive(Debug, thiserror::Error)]
#[error("request limit reached")]
pub struct OutOfRequests;

impl<'a> Api<'a> {
    pub fn new(mirror: &'a Mirror, budget: u32) -> anyhow::Result<Self> {
        Ok(Self {
            client: reqwest::blocking::Client::builder()
                .user_agent(USER_AGENT)
                .timeout(Duration::from_secs(120))
                .build()?,
            mirror,
            budget,
            used: HashMap::new(),
            last: None,
        })
    }

    pub fn used(&self, site: Site) -> u32 {
        self.used.get(&site).copied().unwrap_or(0)
    }

    /// Counts a request before it is sent, so a crash can't lose it.
    fn take(&mut self, site: Site) -> anyhow::Result<()> {
        if self.used(site) >= self.budget {
            return Err(OutOfRequests.into());
        }
        let conn = self.mirror.conn();
        let day = now() - 86_400;
        conn.execute("DELETE FROM request WHERE at < ?1", [day])?;
        let today: u32 = conn.query_row(
            "SELECT count(*) FROM request WHERE site = ?1",
            [site.source()],
            |r| r.get(0),
        )?;
        if today >= DAILY_LIMIT {
            return Err(OutOfRequests.into());
        }
        conn.execute(
            "INSERT INTO request VALUES (?1, ?2)",
            params![site.source(), now()],
        )?;
        *self.used.entry(site).or_default() += 1;
        Ok(())
    }
}

impl Listing for Api<'_> {
    fn page(
        &mut self,
        site: Site,
        kind: Kind,
        start: usize,
    ) -> anyhow::Result<Vec<serde_json::Value>> {
        #[derive(Deserialize)]
        struct Page {
            items: Vec<serde_json::Value>,
        }
        let url = format!(
            "https://{}/api/{}?sort=AdditionDate&start={start}&maxResults={PAGE}&fields={}",
            site.host(),
            kind.path(),
            kind.fields(),
        );
        for attempt in 1.. {
            self.take(site)?;
            if let Some(last) = self.last {
                std::thread::sleep(GAP.saturating_sub(last.elapsed()));
            }
            self.last = Some(std::time::Instant::now());
            let response = self.client.get(&url).send();
            let retry = match response {
                Ok(r) if r.status().is_success() => return Ok(r.json::<Page>()?.items),
                Ok(r) if r.status().is_server_error() || r.status().as_u16() == 429 => r
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()?.parse().ok())
                    .map_or(Duration::from_secs(60), Duration::from_secs),
                // A refusal is an answer; don't ask again.
                Ok(r) => anyhow::bail!("{} answered {}", site.host(), r.status()),
                Err(e) if attempt < 3 => {
                    tracing::warn!("{url}: {e}");
                    Duration::from_secs(30)
                }
                Err(e) => return Err(e.into()),
            };
            anyhow::ensure!(attempt < 3, "{} keeps failing", site.host());
            anyhow::ensure!(
                retry <= Duration::from_secs(600),
                "{} asks to wait {retry:?}",
                site.host()
            );
            std::thread::sleep(retry);
        }
        unreachable!("the loop returns")
    }
}

struct Page {
    ids: Vec<i64>,
    len: usize,
}

fn fetch_page(
    mirror: &Mirror,
    listing: &mut dyn Listing,
    site: Site,
    kind: Kind,
    start: usize,
) -> anyhow::Result<Page> {
    let items = listing.page(site, kind, start)?;
    let len = items.len();
    let ids = items.iter().filter_map(|i| i["id"].as_i64()).collect();
    let items = serde_json::Value::Array(items);
    match kind {
        Kind::Songs => store_api_songs(mirror, site, serde_json::from_value(items)?)?,
        Kind::Artists => store_api_artists(mirror, site, serde_json::from_value(items)?)?,
    }
    Ok(Page { ids, len })
}

/// How far a top-up got.
#[derive(Debug, PartialEq, Eq)]
pub struct Progress {
    pub pages: usize,
    /// Everything back to the dump has been read.
    pub complete: bool,
    /// The lowest id read so far.
    pub low: i64,
    /// The dump's highest id, where the gap ends.
    pub floor: i64,
}

/// Reads the listing's new entries, then goes on filling the gap between the
/// dump and the oldest entry already read, until the requests run out.
pub fn top_up(
    mirror: &Mirror,
    listing: &mut dyn Listing,
    site: Site,
    kind: Kind,
) -> anyhow::Result<Progress> {
    let number = |name: &str| -> anyhow::Result<Option<i64>> {
        Ok(mirror
            .meta(site, kind.key(name))?
            .and_then(|v| v.parse().ok()))
    };
    let save = |high: i64, low: i64, cursor: usize| -> anyhow::Result<()> {
        mirror.set_meta(site, kind.key("high"), &high.to_string())?;
        mirror.set_meta(site, kind.key("low"), &low.to_string())?;
        mirror.set_meta(site, kind.key("cursor"), &cursor.to_string())?;
        Ok(())
    };
    let floor = number("dump_max")?.context("load the dump first")?;
    let mut high = number("high")?;
    let mut low = number("low")?.unwrap_or(i64::MAX);
    let mut cursor = number("cursor")?.unwrap_or(0).max(0) as usize;
    let mut pages = 0;

    let mut run = || -> anyhow::Result<()> {
        if let Some(known) = high {
            let (mut start, mut newest, mut added) = (0, known, 0);
            let mut oldest_seen = i64::MAX;
            loop {
                let page = match fetch_page(mirror, listing, site, kind, start) {
                    Ok(page) => page,
                    Err(e) => {
                        // What was known is no longer joined to the newest:
                        // the next run reads on from here.
                        if start > 0 {
                            (high, low, cursor) = (Some(newest), oldest_seen, start);
                            save(newest, oldest_seen, start)?;
                        }
                        return Err(e);
                    }
                };
                pages += 1;
                newest = page.ids.iter().copied().fold(newest, i64::max);
                oldest_seen = page.ids.iter().copied().fold(oldest_seen, i64::min);
                added += page.ids.iter().filter(|id| **id > known).count();
                if page.len < PAGE || page.ids.iter().any(|id| *id <= known) {
                    break;
                }
                start += page.len;
            }
            high = Some(newest);
            cursor += added;
            save(newest, low, cursor)?;
        }
        while low > floor + 1 {
            let start = cursor.saturating_sub(OVERLAP);
            let page = fetch_page(mirror, listing, site, kind, start)?;
            pages += 1;
            let newest = page.ids.iter().copied().max();
            let oldest = page.ids.iter().copied().min();
            high = high.or(newest);
            match oldest {
                Some(oldest) if page.len == PAGE && oldest > floor => low = low.min(oldest),
                _ => low = floor,
            }
            cursor = start + page.len;
            save(high.unwrap_or(floor), low, cursor)?;
        }
        Ok(())
    };
    let result = run();
    match result {
        Err(e) if !e.is::<OutOfRequests>() => Err(e),
        _ => Ok(Progress {
            pages,
            complete: low <= floor + 1,
            low: low.min(high.unwrap_or(floor)),
            floor,
        }),
    }
}

/// Stores API answers saved as `{"url": ..., "response": ...}` files, so
/// pages read once are not asked for again. Returns how many songs they held.
pub fn load_saved_answers(mirror: &Mirror, dir: &Path) -> anyhow::Result<usize> {
    #[derive(Deserialize)]
    struct Saved {
        url: String,
        response: serde_json::Value,
    }
    let mut total = 0;
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| dir.display().to_string())? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Ok(saved) = serde_json::from_slice::<Saved>(&std::fs::read(&path)?) else {
                continue;
            };
            let Some(site) = Site::ALL
                .into_iter()
                .find(|s| saved.url.starts_with(&format!("https://{}/api/", s.host())))
            else {
                continue;
            };
            let items = match saved.response {
                serde_json::Value::Object(mut o) if o.contains_key("items") => {
                    o.remove("items").unwrap_or_default()
                }
                serde_json::Value::Null => continue,
                one => serde_json::Value::Array(vec![one]),
            };
            let serde_json::Value::Array(items) = items else {
                continue;
            };
            let songs: Vec<ApiSong> = items
                .into_iter()
                .filter(|i| i.get("songType").is_some() && i.get("artists").is_some())
                .filter_map(|i| serde_json::from_value(i).ok())
                .collect();
            total += songs.len();
            store_api_songs(mirror, site, songs)?;
        }
    }
    Ok(total)
}

/// Marks the artists whose links would join several library artists, directly
/// or through another page; their links are then ignored. Reads the library
/// only. Returns how many were marked.
pub fn exclude_ambiguous_artists(mirror: &Mirror, library: &Path) -> anyhow::Result<usize> {
    let lib = Connection::open_with_flags(library, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    lib.busy_timeout(Duration::from_secs(60))?;

    #[derive(Clone, PartialEq, Eq, Hash)]
    enum Node {
        Library(i64),
        Page(Site, i64),
        Key(String),
    }
    #[derive(Default)]
    struct Graph {
        ids: HashMap<Node, usize>,
        parent: Vec<usize>,
    }
    impl Graph {
        fn node(&mut self, node: Node) -> usize {
            let next = self.parent.len();
            let id = *self.ids.entry(node).or_insert(next);
            if id == next {
                self.parent.push(next);
            }
            id
        }
        fn root(&mut self, mut i: usize) -> usize {
            while self.parent[i] != i {
                self.parent[i] = self.parent[self.parent[i]];
                i = self.parent[i];
            }
            i
        }
        fn join(&mut self, a: Node, b: Node) {
            let (a, b) = (self.node(a), self.node(b));
            let (a, b) = (self.root(a), self.root(b));
            self.parent[a] = b;
        }
    }

    // Library entries the user sees as one.
    let mut same: HashMap<i64, i64> = HashMap::new();
    let find = |same: &HashMap<i64, i64>, mut id: i64| {
        while let Some(&up) = same.get(&id) {
            id = up;
        }
        id
    };
    let mut stmt = lib.prepare(
        "SELECT entry_a, entry_b FROM entry_relation WHERE kind = 'same_identity' AND enabled = 1",
    )?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
        let (a, b) = row?;
        let (a, b) = (find(&same, a), find(&same, b));
        if a != b {
            same.insert(a.max(b), a.min(b));
        }
    }

    let mut graph = Graph::default();
    let mut linked: HashSet<String> = HashSet::new();
    {
        let conn = mirror.conn();
        // A link one page of a site has; a shared one is never used.
        let mut stmt = conn.prepare(
            "SELECT site, key, min(artist_id) FROM link GROUP BY site, key HAVING count(*) = 1",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (site, key, id) = row?;
            let Some(site) = Site::from_source(&site) else {
                continue;
            };
            linked.insert(key.clone());
            graph.join(Node::Page(site, id), Node::Key(key));
        }
    }
    let mut stmt = lib.prepare(
        "SELECT s.source, s.identifier, s.entry_id FROM entry_source s \
         JOIN entry e ON e.id = s.entry_id WHERE e.entry_type = 'artist'",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (source, identifier, entry) = row?;
        let entry = find(&same, entry);
        if let Some(site) = Site::from_source(&source) {
            if let Some(page) = super::canonicalize::parse(&identifier) {
                graph.join(Node::Library(entry), Node::Page(site, page.id));
            }
        } else if let Some(profile) = links::profile(&identifier)
            && linked.contains(&profile.key)
        {
            graph.join(Node::Library(entry), Node::Key(profile.key));
        }
    }

    let nodes: Vec<(Node, usize)> = graph.ids.iter().map(|(n, i)| (n.clone(), *i)).collect();
    let mut entries: HashMap<usize, u32> = HashMap::new();
    for (node, i) in &nodes {
        if matches!(node, Node::Library(_)) {
            *entries.entry(graph.root(*i)).or_default() += 1;
        }
    }
    let excluded: Vec<(Site, i64)> = nodes
        .iter()
        .filter_map(|(node, i)| match node {
            Node::Page(site, id) if entries.get(&graph.root(*i)).is_some_and(|n| *n > 1) => {
                Some((*site, *id))
            }
            _ => None,
        })
        .collect();

    let mut conn = mirror.conn();
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM unlinked_artist", [])?;
    for (site, id) in &excluded {
        tx.execute(
            "INSERT OR IGNORE INTO unlinked_artist VALUES (?1, ?2)",
            params![site.source(), id],
        )?;
    }
    tx.commit()?;
    Ok(excluded.len())
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}
