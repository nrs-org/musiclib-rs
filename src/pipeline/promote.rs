//! Full data for name-only songs the user cares about (docs/promote-songs.md).
//!
//! A song (a soft-identity component of tracks) is *name-only* when none of
//! its pairs was ever fetched: it only appeared in some listing. The library
//! update selects the ones the user played, put in a playlist or has in NRS
//! and imports them (the track, its album and credited artists; no
//! discographies), adding the YouTube Music "Topic" video found by ISRC. It
//! never runs soft-dedup itself: the caller runs one pass for everything.
//!
//! Nothing is queued: the selection is made afresh each time. Only failures
//! are remembered (`promote_failure`), to retry them with growing gaps.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, LazyLock},
    time::Duration,
};

use regex::Regex;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use unicode_normalization::UnicodeNormalization;

use crate::{
    fetch_presets,
    http::{HttpClient, Request, quota::QuotaLedger},
    musicdb::{IdentityJudgment, MusicDb, NewDedupFeedback, SourceRow},
    providers::{
        FetchProvider, is_info_only,
        types::{EntryFetchOptionsPool, OptionsId},
    },
};

use super::{ingest::ingest_entries, state::ImportProgress};

/// Songs imported by one update at most, unless configured otherwise.
pub const DEFAULT_CAP: usize = 200;

/// The fetch options each song is imported with: itself only (its album and
/// artists come as stubs), as radio tracks are.
const FETCH_OPTIONS: &str = "no_fetch_discography";

/// Sources whose pairs a provider can fetch.
const FETCHABLE: [&str; 7] = [
    "spotify",
    "musicbrainz",
    "youtube",
    "soundcloud",
    "nicovideo",
    "discogs",
    "local",
];

/// Songs imported in one ingest run: small enough that a failed run costs
/// little, large enough to batch provider requests.
const CHUNK: usize = 20;

/// Days to wait after the 1st, 2nd and 3rd failed attempt; after the 4th the
/// song is left alone (the player's "Get full info" still tries it).
const RETRY_DAYS: [i64; 3] = [1, 7, 30];

/// Without any known length, a play counts from here.
const UNKNOWN_LENGTH_PLAYED_SECONDS: f64 = 120.0;

/// A Topic video's length may differ from the song's by this much.
const TOPIC_LENGTH_TOLERANCE_MS: i64 = 2_000;

/// Gap between searches sent to the ytmusicapi helper.
const SEARCH_INTERVAL: Duration = Duration::from_secs(1);

/// This many searches failing in a row means the helper is down.
const HELPER_DOWN_AFTER: usize = 3;

/// `MUSICLIB_PROMOTE` (`off`, `0`, `false` turn it off) and
/// `MUSICLIB_PROMOTE_CAP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromoteConfig {
    pub enabled: bool,
    pub cap: usize,
}

impl PromoteConfig {
    pub fn from_env() -> Self {
        let var = |k| std::env::var(k).ok().filter(|v: &String| !v.is_empty());
        Self::parse(var("MUSICLIB_PROMOTE"), var("MUSICLIB_PROMOTE_CAP"))
    }

    fn parse(enabled: Option<String>, cap: Option<String>) -> Self {
        let enabled = !matches!(
            enabled.as_deref().map(str::to_ascii_lowercase).as_deref(),
            Some("off" | "0" | "false" | "no")
        );
        let cap = cap
            .and_then(|c| {
                c.parse()
                    .inspect_err(|_| warn!("MUSICLIB_PROMOTE_CAP {c:?} is not a number"))
                    .ok()
            })
            .unwrap_or(DEFAULT_CAP);
        Self { enabled, cap }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// In NRS.
    Nrs,
    Playlist,
    /// Played past half its length or 4 minutes.
    Played,
}

/// One name-only song to import.
#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    /// The song's identity canonical when it was selected.
    pub entry_id: i64,
    pub title: Option<String>,
    pub artists: Vec<String>,
    pub reasons: Vec<Reason>,
    /// Plays that count.
    pub plays: usize,
    pub last_played: i64,
    /// `(source, identifier)` pairs to fetch.
    pub pairs: Vec<(String, String)>,
    pub isrcs: Vec<String>,
    /// Every title any of its pairs has.
    #[serde(skip)]
    pub names: Vec<String>,
    /// Every name of its credited artists.
    #[serde(skip)]
    pub artist_names: Vec<String>,
    #[serde(skip)]
    pub durations_ms: Vec<i64>,
    /// Failed attempts so far.
    pub attempts: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Selection {
    /// What this run takes, best first, at most the cap.
    pub candidates: Vec<Candidate>,
    /// Name-only songs that qualify, cap or not.
    pub eligible: usize,
    /// Qualifying songs waiting to be retried, or given up on.
    pub waiting: usize,
    /// Qualifying songs with no URL any provider fetches.
    pub unfetchable: usize,
}

/// Whether `seconds` of a play count: past half the length or 4 minutes.
/// Imported last.fm plays are stored with the whole track as listened (or
/// the library's median length when it has none), so they count.
pub fn counts_as_played(seconds: f64, duration_ms: Option<i64>) -> bool {
    let needed = match duration_ms {
        Some(ms) if ms > 0 => (ms as f64 / 2000.0).min(240.0),
        _ => UNKNOWN_LENGTH_PLAYED_SECONDS,
    };
    seconds >= needed
}

fn retry_due(attempts: i64, last_attempt_at: i64, now: i64) -> bool {
    match usize::try_from(attempts - 1)
        .ok()
        .and_then(|i| RETRY_DAYS.get(i))
    {
        Some(days) => now - last_attempt_at >= days * 86_400,
        None => attempts <= 0,
    }
}

/// A track entry's song: its identity component's canonical and members.
pub(super) async fn songs_of(
    db: &MusicDb,
    ids: &[i64],
) -> anyhow::Result<HashMap<i64, (i64, Vec<i64>)>> {
    let mut out = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(2_000) {
        let (identity, _) = db.display_projections_around(chunk).await?;
        for &id in chunk {
            let canonical = identity.component_of(id).unwrap_or(id);
            let members = identity
                .members_by_component
                .get(&canonical)
                .cloned()
                .unwrap_or_else(|| vec![id]);
            out.insert(id, (canonical, members));
        }
    }
    Ok(out)
}

fn has_full_data<'a>(rows: impl IntoIterator<Item = &'a SourceRow>) -> bool {
    rows.into_iter()
        .any(|r| r.fetched_at.is_some() && !matches!(r.source.as_str(), "isrc" | "upc"))
}

fn by_entry(rows: Vec<SourceRow>) -> HashMap<i64, Vec<SourceRow>> {
    let mut out: HashMap<i64, Vec<SourceRow>> = HashMap::new();
    for row in rows {
        out.entry(row.entry_id).or_default().push(row);
    }
    out
}

/// Which of `ids` (track entries) are name-only songs.
pub async fn name_only(db: &MusicDb, ids: &[i64]) -> anyhow::Result<HashSet<i64>> {
    let songs = songs_of(db, ids).await?;
    let members: Vec<i64> = songs
        .values()
        .flat_map(|(_, m)| m.iter().copied())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let rows = by_entry(db.source_rows_by_entry_ids(&members).await?);
    Ok(songs
        .into_iter()
        .filter(|(_, (_, members))| {
            !members
                .iter()
                .any(|m| rows.get(m).is_some_and(has_full_data))
        })
        .map(|(id, _)| id)
        .collect())
}

/// Track URLs of the NRS app's music entries (`GET /api/v1/entries`).
pub async fn nrs_track_urls(base: &str) -> anyhow::Result<Vec<String>> {
    nrs_urls(base, true).await
}

/// The URLs of the NRS app's entries, of every kind or of tracks only.
pub async fn nrs_urls(base: &str, tracks_only: bool) -> anyhow::Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Page {
        entries: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        store: String,
        store_id: String,
        kind: Option<String>,
    }
    let page: Page = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?
        .get(format!(
            "{}/api/v1/entries?limit=100000",
            base.trim_end_matches('/')
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(page
        .entries
        .into_iter()
        .filter(|e| e.store.starts_with("url") && e.store_id.contains("://"))
        .filter(|e| !tracks_only || e.kind.as_deref().is_none_or(|k| k == "track"))
        .map(|e| e.store_id)
        .collect())
}

/// The library entries the URLs belong to.
async fn entries_of_urls(db: &MusicDb, urls: &[String]) -> anyhow::Result<Vec<i64>> {
    let mut out = Vec::new();
    for url in urls {
        let mut id = match crate::providers::registry::canonicalize(url) {
            Some(c) => {
                db.find_entry_id_by_pair(&c.canonical_source_key, &c.canonical_identifier)
                    .await?
            }
            None => None,
        };
        if id.is_none() {
            id = db.find_entry_by_identifier(url).await?.map(|(_, id)| id);
        }
        out.extend(id);
    }
    Ok(out)
}

/// The name-only songs to import now: played, in a playlist or in NRS
/// (`nrs_urls`, see [`nrs_track_urls`]). NRS songs come first, then
/// playlisted, then the most played.
pub async fn select(
    db: &MusicDb,
    nrs_urls: &[String],
    now: i64,
    cap: usize,
) -> anyhow::Result<Selection> {
    db.refresh_display_groups().await?;
    let plays = db.all_plays().await?;
    let mut playlisted = Vec::new();
    for playlist in db.playlists().await? {
        playlisted.extend(
            db.playlist_items(playlist.id)
                .await?
                .into_iter()
                .filter_map(|i| i.entry_id),
        );
    }
    let in_nrs = entries_of_urls(db, nrs_urls).await?;

    let seeds: Vec<i64> = plays
        .iter()
        .map(|p| p.entry_id)
        .chain(playlisted.iter().copied())
        .chain(in_nrs.iter().copied())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let types: HashMap<i64, String> = db
        .entry_rows_by_ids(&seeds)
        .await?
        .into_iter()
        .map(|e| (e.id, e.entry_type))
        .collect();
    let seeds: Vec<i64> = seeds
        .into_iter()
        .filter(|id| types.get(id).is_some_and(|t| t == "track"))
        .collect();
    let songs = songs_of(db, &seeds).await?;
    let members: Vec<i64> = songs
        .values()
        .flat_map(|(_, m)| m.iter().copied())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let rows = by_entry(db.source_rows_by_entry_ids(&members).await?);

    #[derive(Default)]
    struct Song {
        members: Vec<i64>,
        reasons: BTreeSet<Reason>,
        plays: Vec<(f64, i64)>,
        last_played: i64,
    }
    let mut by_song: BTreeMap<i64, Song> = BTreeMap::new();
    let mut add = |id: i64| -> Option<i64> {
        let (canonical, members) = songs.get(&id)?;
        by_song.entry(*canonical).or_insert_with(|| Song {
            members: members.clone(),
            ..Default::default()
        });
        Some(*canonical)
    };
    let play_songs: Vec<(Option<i64>, f64, i64)> = plays
        .iter()
        .map(|p| (add(p.entry_id), p.listened_seconds, p.started_at))
        .collect();
    let playlisted: Vec<i64> = playlisted.into_iter().filter_map(&mut add).collect();
    let in_nrs: Vec<i64> = in_nrs.into_iter().filter_map(&mut add).collect();
    for (song, seconds, at) in play_songs {
        if let Some(s) = song.and_then(|c| by_song.get_mut(&c)) {
            s.plays.push((seconds, at));
        }
    }
    for (ids, reason) in [(playlisted, Reason::Playlist), (in_nrs, Reason::Nrs)] {
        for id in ids {
            if let Some(s) = by_song.get_mut(&id) {
                s.reasons.insert(reason);
            }
        }
    }

    let failures = db.promote_failures().await?;
    let mut selection = Selection::default();
    let mut picked = Vec::new();
    for (canonical, mut song) in by_song {
        let song_rows: Vec<&SourceRow> = song
            .members
            .iter()
            .flat_map(|m| rows.get(m).into_iter().flatten())
            .collect();
        if has_full_data(song_rows.iter().copied()) {
            continue;
        }
        let durations_ms: Vec<i64> = song_rows
            .iter()
            .flat_map(|r| r.duration_ms.iter().copied())
            .collect();
        let longest = durations_ms.iter().copied().max();
        let played: Vec<i64> = song
            .plays
            .iter()
            .filter(|(seconds, _)| counts_as_played(*seconds, longest))
            .map(|&(_, at)| at)
            .collect();
        if !played.is_empty() {
            song.reasons.insert(Reason::Played);
            song.last_played = played.iter().copied().max().unwrap_or(0);
        }
        if song.reasons.is_empty() {
            continue;
        }
        let pairs: BTreeSet<(String, String)> = song_rows
            .iter()
            .filter(|r| {
                FETCHABLE.contains(&r.source.as_str())
                    && r.identifier.contains("://")
                    && r.gone_at.is_none()
            })
            .map(|r| (r.source.clone(), r.identifier.clone()))
            .collect();
        if pairs.is_empty() {
            selection.unfetchable += 1;
            continue;
        }
        let failed: Vec<_> = pairs.iter().filter_map(|p| failures.get(p)).collect();
        if failed
            .iter()
            .any(|f| !retry_due(f.attempts, f.last_attempt_at, now))
        {
            selection.waiting += 1;
            continue;
        }
        let isrcs: BTreeSet<String> = song_rows
            .iter()
            .filter(|r| r.source == "isrc")
            .map(|r| r.identifier.clone())
            .collect();
        picked.push(Candidate {
            entry_id: canonical,
            title: None,
            artists: Vec::new(),
            reasons: song.reasons.into_iter().collect(),
            plays: played.len(),
            last_played: song.last_played,
            pairs: pairs.into_iter().collect(),
            isrcs: isrcs.into_iter().collect(),
            names: Vec::new(),
            artist_names: Vec::new(),
            durations_ms,
            attempts: failed.iter().map(|f| f.attempts).max().unwrap_or(0),
        });
    }
    selection.eligible = picked.len();
    // Never-tried songs before retries, so failures don't crowd them out.
    picked.sort_by_key(|c| {
        (
            c.attempts,
            !c.reasons.contains(&Reason::Nrs),
            !c.reasons.contains(&Reason::Playlist),
            std::cmp::Reverse(c.plays),
            std::cmp::Reverse(c.last_played),
            c.entry_id,
        )
    });
    picked.truncate(cap);
    for c in &mut picked {
        describe(db, c).await?;
    }
    selection.candidates = picked;
    Ok(selection)
}

/// Fills a candidate's titles and artist names.
pub(super) async fn describe(db: &MusicDb, c: &mut Candidate) -> anyhow::Result<()> {
    let songs = songs_of(db, &[c.entry_id]).await?;
    let members = songs
        .get(&c.entry_id)
        .map(|s| s.1.clone())
        .unwrap_or_default();
    // Database pages' names and credits don't decide which video is this
    // song's, unless the song is nothing but pages.
    let pages_only = db.page_only_entries(Some(&members)).await?.len() == members.len();
    let mut rows = db.source_rows_by_entry_ids(&members).await?;
    rows.retain(|r| pages_only || !is_info_only(&r.source));
    c.durations_ms = rows.iter().flat_map(|r| r.duration_ms.clone()).collect();
    let pairs: Vec<(String, String)> = rows.into_iter().map(|r| (r.source, r.identifier)).collect();
    let mut aliases = db.alias_rows_for_pairs(&pairs).await?;
    aliases.sort_by_key(|a| (!a.primary_alias, a.source != "spotify", a.name.clone()));
    c.title = aliases.first().map(|a| a.name.clone());
    c.names = dedup_strings(aliases.into_iter().map(|a| a.name));
    let credits = db.contrib_rows_for_track_pairs(&pairs).await?;
    let artists: Vec<(String, String)> = credits
        .iter()
        .filter(|r| r.main_artist)
        .chain(credits.iter().filter(|r| !r.main_artist))
        .map(|r| (r.artist_source.clone(), r.artist_identifier.clone()))
        .collect();
    let artist_aliases = db.alias_rows_for_pairs(&artists).await?;
    c.artists = dedup_strings(credits.iter().filter(|r| r.main_artist).filter_map(|r| {
        artist_aliases
            .iter()
            .find(|a| a.source == r.artist_source && a.identifier == r.artist_identifier)
            .map(|a| a.name.clone())
    }));
    c.artist_names = dedup_strings(artist_aliases.into_iter().map(|a| a.name));
    Ok(())
}

fn dedup_strings(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    names
        .into_iter()
        .filter(|n| seen.insert(n.clone()))
        .collect()
}

/// A song's candidate for one entry, whatever its reasons or past failures
/// (the player's "Get full info"). `None` when it has full data already or
/// nothing to fetch.
pub async fn candidate_for(db: &MusicDb, entry_id: i64) -> anyhow::Result<Option<Candidate>> {
    db.refresh_display_groups().await?;
    let songs = songs_of(db, &[entry_id]).await?;
    let Some((canonical, members)) = songs.get(&entry_id).cloned() else {
        return Ok(None);
    };
    let rows = db.source_rows_by_entry_ids(&members).await?;
    if has_full_data(&rows) {
        return Ok(None);
    }
    let pairs: BTreeSet<(String, String)> = rows
        .iter()
        .filter(|r| FETCHABLE.contains(&r.source.as_str()) && r.identifier.contains("://"))
        .map(|r| (r.source.clone(), r.identifier.clone()))
        .collect();
    if pairs.is_empty() {
        return Ok(None);
    }
    let mut candidate = Candidate {
        entry_id: canonical,
        title: None,
        artists: Vec::new(),
        reasons: Vec::new(),
        plays: 0,
        last_played: 0,
        pairs: pairs.into_iter().collect(),
        isrcs: rows
            .iter()
            .filter(|r| r.source == "isrc")
            .map(|r| r.identifier.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        names: Vec::new(),
        artist_names: Vec::new(),
        durations_ms: rows.iter().flat_map(|r| r.duration_ms.clone()).collect(),
        attempts: 0,
    };
    describe(db, &mut candidate).await?;
    Ok(Some(candidate))
}

// ── Matching a Topic video ──────────────────────────────────────────────

/// One row of the ytmusicapi helper's `/search`.
#[derive(Debug, Clone, Deserialize)]
pub struct SearchResult {
    pub video_id: String,
    /// `song` (a Topic upload) or `video`.
    pub kind: String,
    pub title: Option<String>,
    #[serde(default)]
    pub artists: Vec<String>,
    pub duration_seconds: Option<i64>,
}

fn fold(s: &str) -> String {
    s.nfkc().collect::<String>().to_lowercase()
}

/// Letters and digits only.
fn squash(s: &str) -> String {
    fold(s).chars().filter(|c| c.is_alphanumeric()).collect()
}

static SEGMENTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"[(\[{【（《<〈][^)\]}】）》>〉]*[)\]}】）》>〉]|\s[-~〜–—]\s?[^-~〜–—]+[-~〜–—]?\s*$",
    )
    .expect("segments regex")
});

static MARKERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?P<remix>remix|rmx|\bmix\b|リミックス)|",
        r"(?P<inst>instrumental|\binst\b|off[ -]?vocal|karaoke|backing track|",
        r"カラオケ|インスト|オフボーカル)|",
        r"(?P<live>\blive\b|ライブ)|",
        r"(?P<acoustic>acoustic|unplugged|アコースティック)|",
        r"(?P<remaster>remaster|リマスター)|",
        r"(?P<tv>tv[ -]?(size|ver|edit)|テレビサイズ|tvサイズ|movie ver|anime ver)|",
        r"(?P<short>\bshort\b|ショート)|",
        r"(?P<edit>\bedit\b)|",
        r"(?P<cover>\bcover(ed)?\b|カバー)|",
        r"(?P<arrange>arrange|アレンジ|piano|ピアノ|orchestra|music box|オルゴール|8[ -]?bit)|",
        r"(?P<voice>a ?cappella|acappella|アカペラ|solo ver)|",
        r"(?P<speed>sped[ -]?up|slowed|nightcore)|",
        r"(?P<other>reprise|\bdemo\b|extended|\bmono\b)|",
        r"(?P<ver>\bver\b|\bver\.|version|バージョン)"
    ))
    .expect("markers regex")
});

/// What `title` says about which version of a song it is. A "… ver."
/// keeps its words, so two different versions differ.
pub(super) fn version_markers(title: &str) -> BTreeSet<String> {
    let folded = fold(title);
    let mut out = BTreeSet::new();
    for caps in MARKERS.captures_iter(&folded) {
        for name in MARKERS.capture_names().flatten() {
            if name != "ver" && caps.name(name).is_some() {
                out.insert(name.to_string());
            }
        }
        if let Some(ver) = caps.name("ver") {
            let segment = SEGMENTS
                .find_iter(&folded)
                .find(|s| s.start() <= ver.start() && ver.start() < s.end())
                .map_or(ver.as_str(), |s| s.as_str());
            out.insert(format!("ver:{}", squash(segment)));
        }
    }
    out
}

/// The forms a title is compared in: whole, without its bracketed and dashed
/// parts, and each side of a ` - ` ("曲名 - Romaji").
pub(super) fn title_forms(title: &str) -> HashSet<String> {
    let folded = fold(title);
    let mut base = folded.clone();
    loop {
        let next = SEGMENTS.replace_all(&base, "").trim().to_string();
        if next == base || next.is_empty() {
            break;
        }
        base = next;
    }
    [folded.as_str(), base.as_str()]
        .into_iter()
        .chain(folded.split(" - "))
        .map(squash)
        .filter(|f| !f.is_empty())
        .collect()
}

fn latin(s: &str) -> bool {
    squash(s)
        .chars()
        .filter(|c| c.is_alphabetic())
        .all(|c| (c as u32) < 0x250)
}

/// Whether two lists of names are written so they can be compared at all.
fn comparable(a: &[String], b: &[String]) -> bool {
    a.iter().any(|x| b.iter().any(|y| latin(x) == latin(y)))
}

pub(super) fn artists_agree(a: &[String], b: &[String]) -> bool {
    a.iter().map(|x| squash(x)).any(|x| {
        b.iter().map(|y| squash(y)).any(|y| {
            x == y
                || (x.chars().count() >= 3
                    && y.chars().count() >= 3
                    && (x.contains(&y) || y.contains(&x)))
        })
    })
}

/// Whether `result` is the Topic upload of the song. It must be a song
/// result within 2 s of its length, naming the same version, with the title
/// or the artist agreeing and the other not contradicting (they may be in
/// scripts that can't be compared).
pub fn topic_matches(
    result: &SearchResult,
    names: &[String],
    artist_names: &[String],
    durations_ms: &[i64],
) -> bool {
    let (Some(title), Some(seconds)) = (&result.title, result.duration_seconds) else {
        return false;
    };
    if result.kind != "song"
        || !durations_ms
            .iter()
            .any(|d| (d - seconds * 1000).abs() <= TOPIC_LENGTH_TOLERANCE_MS)
    {
        return false;
    }
    let markers: BTreeSet<String> = names.iter().flat_map(|n| version_markers(n)).collect();
    if version_markers(title) != markers {
        return false;
    }
    let forms = title_forms(title);
    let title_ok = names.iter().any(|n| !forms.is_disjoint(&title_forms(n)));
    let artist_ok = artists_agree(&result.artists, artist_names);
    let title_vague = !comparable(std::slice::from_ref(title), names);
    let artist_vague = !comparable(&result.artists, artist_names);
    (title_ok && (artist_ok || artist_vague)) || (artist_ok && title_vague)
}

// ── Running ─────────────────────────────────────────────────────────────

pub struct PromoteContext<'a> {
    pub db: &'a MusicDb,
    pub providers: &'a Arc<Vec<Arc<dyn FetchProvider>>>,
    /// Searches go through it, so they're cached.
    pub http: Arc<dyn HttpClient>,
    /// Where YouTube Data API units spent today are counted, and the day's
    /// budget: past it, no YouTube video is fetched.
    pub youtube_budget: Option<(Arc<QuotaLedger>, u64)>,
    pub ytmusicapi_url: Option<String>,
    pub fetch_options_dir: std::path::PathBuf,
    pub progress: Option<Arc<dyn ImportProgress>>,
    /// Told `(songs done, songs in all)`.
    pub on_progress: Option<Arc<dyn Fn(usize, usize) + Send + Sync>>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PromoteReport {
    pub selected: usize,
    /// Qualifying songs in all, and those left for retry or unfetchable.
    pub eligible: usize,
    pub waiting: usize,
    pub unfetchable: usize,
    /// Songs that have full data now.
    pub promoted: usize,
    pub failed: usize,
    /// Left for another run: the helper or the YouTube budget.
    pub deferred: usize,
    pub topic_searches: usize,
    pub topic_found: usize,
    pub topic_linked: usize,
    /// The NRS app didn't answer, or another note on the run.
    pub notes: Vec<String>,
    pub promoted_ids: Vec<i64>,
}

enum Search {
    Found(String),
    Nothing,
    Failed,
}

struct Searcher<'a> {
    http: &'a Arc<dyn HttpClient>,
    base: Option<&'a str>,
    searches: usize,
    failures_in_a_row: usize,
    last: Option<tokio::time::Instant>,
}

impl Searcher<'_> {
    fn down(&self) -> bool {
        self.failures_in_a_row >= HELPER_DOWN_AFTER
    }

    async fn request(&mut self, base: &str, isrc: &str) -> anyhow::Result<Vec<SearchResult>> {
        if let Some(last) = self.last {
            tokio::time::sleep_until(last + SEARCH_INTERVAL).await;
        }
        self.last = Some(tokio::time::Instant::now());
        self.searches += 1;
        let response = self
            .http
            .get_bytes(Request {
                url: format!(
                    "{}/search?q={}&limit=3",
                    base.trim_end_matches('/'),
                    urlencoding::encode(isrc)
                ),
                ..Default::default()
            })
            .await?;
        anyhow::ensure!(
            response.status.is_success(),
            "the helper answered {}",
            response.status
        );
        Ok(serde_json::from_slice(&response.body_to_bytes().await?)?)
    }

    /// The Topic video of the song with these names, by its ISRCs.
    async fn topic(&mut self, c: &Candidate, isrcs: &[String]) -> Search {
        let Some(base) = self.base else {
            return Search::Nothing;
        };
        for isrc in isrcs.iter().take(2) {
            if self.down() {
                return Search::Failed;
            }
            match self.request(base, isrc).await {
                Ok(results) => {
                    self.failures_in_a_row = 0;
                    if let Some(hit) = results
                        .iter()
                        .find(|r| topic_matches(r, &c.names, &c.artist_names, &c.durations_ms))
                    {
                        return Search::Found(format!("https://youtu.be/{}", hit.video_id));
                    }
                }
                Err(e) => {
                    self.failures_in_a_row += 1;
                    warn!("searching YouTube Music for {isrc}: {e:#}");
                    return Search::Failed;
                }
            }
        }
        Search::Nothing
    }
}

/// Imports the songs' URLs in runs of [`CHUNK`]; a run that fails is redone
/// song by song, so one bad song costs only itself. Returns each failed
/// song's error.
async fn import_songs(
    ctx: &PromoteContext<'_>,
    pool: &Arc<EntryFetchOptionsPool>,
    options_id: OptionsId,
    songs: &[(usize, Vec<String>)],
    mut done: usize,
    total: usize,
) -> HashMap<usize, String> {
    let run = |urls: Vec<String>| {
        ingest_entries(
            ctx.db,
            ctx.providers,
            pool,
            options_id,
            None,
            urls,
            ctx.progress.clone(),
            None,
            false,
        )
    };
    let mut errors = HashMap::new();
    for chunk in songs.chunks(CHUNK) {
        let urls: Vec<String> = chunk.iter().flat_map(|(_, u)| u.clone()).collect();
        if let Err(e) = run(urls).await {
            warn!(
                "importing {} song(s) failed, one at a time now: {e:#}",
                chunk.len()
            );
            for (index, urls) in chunk {
                if let Err(e) = run(urls.clone()).await {
                    errors.insert(*index, format!("{e:#}"));
                }
            }
        }
        done += chunk.len();
        if let Some(f) = &ctx.on_progress {
            f(done.min(total), total);
        }
    }
    errors
}

/// Links a Topic video's entry to its song, unless anything says they differ
/// (a `different_identity`, an unlinked or edition relation between them).
async fn link_topic(db: &MusicDb, song: i64, url: &str) -> anyhow::Result<bool> {
    let Some(video) = db.find_entry_id_by_pair("youtube", url).await? else {
        return Ok(false);
    };
    db.refresh_display_groups().await?;
    let songs = songs_of(db, &[song, video]).await?;
    let (Some((a, a_members)), Some((b, b_members))) = (songs.get(&song), songs.get(&video)) else {
        return Ok(false);
    };
    if a == b {
        return Ok(true);
    }
    let b_members: HashSet<i64> = b_members.iter().copied().collect();
    for &member in a_members {
        let differs = db.relations_around(member).await?.into_iter().any(|r| {
            let other = if r.entry_a == member {
                r.entry_b
            } else {
                r.entry_a
            };
            b_members.contains(&other)
                && !(r.kind == "same_identity" && r.enabled)
                // A merge merely held back for review says nothing.
                && r.origin != crate::musicdb::HELD_ORIGIN
        });
        if differs {
            return Ok(false);
        }
    }
    db.record_identity_feedback(NewDedupFeedback {
        entry_a: song,
        entry_b: video,
        judgment: IdentityJudgment::Same,
        origin: "isrc_search".to_string(),
        model_version: None,
        probability: None,
        candidate_channels: None,
        features: None,
        evidence: None,
        note: Some("YouTube Music Topic video found by ISRC".to_string()),
        supersedes_id: None,
    })
    .await?;
    Ok(true)
}

/// Imports `selection`'s songs. Runs no soft-dedup: the caller does, once.
pub async fn promote(
    ctx: PromoteContext<'_>,
    selection: Selection,
    now: i64,
) -> anyhow::Result<PromoteReport> {
    let candidates = selection.candidates;
    let total = candidates.len();
    let mut report = PromoteReport {
        selected: total,
        eligible: selection.eligible,
        waiting: selection.waiting,
        unfetchable: selection.unfetchable,
        ..Default::default()
    };
    if candidates.is_empty() {
        return Ok(report);
    }
    let (pool, options_id) =
        match fetch_presets::resolve(&ctx.fetch_options_dir, FETCH_OPTIONS, "main").await {
            Some(preset) => preset,
            None => (
                Arc::new(EntryFetchOptionsPool::default()),
                EntryFetchOptionsPool::DEFAULT_ID,
            ),
        };
    let youtube_spent = match &ctx.youtube_budget {
        Some((ledger, budget)) => ledger.used_today().await? >= *budget,
        None => false,
    };
    let mut searcher = Searcher {
        http: &ctx.http,
        base: ctx.ytmusicapi_url.as_deref().filter(|_| !youtube_spent),
        searches: 0,
        failures_in_a_row: 0,
        last: None,
    };
    if youtube_spent {
        report.notes.push("the YouTube budget is spent".to_string());
    }

    // Songs with an ISRC get their Topic video in the same run as the rest.
    let mut topics: HashMap<usize, String> = HashMap::new();
    let mut deferred: HashSet<usize> = HashSet::new();
    let mut batch = Vec::new();
    for (i, c) in candidates.iter().enumerate() {
        if !c.isrcs.is_empty() {
            match searcher.topic(c, &c.isrcs).await {
                Search::Found(url) => {
                    topics.insert(i, url);
                }
                Search::Nothing => {}
                // Without the helper, or on a first failure of this song's
                // search, leave it for another night.
                Search::Failed => {
                    if searcher.down() {
                        deferred.insert(i);
                        continue;
                    }
                    if c.attempts < 2 {
                        deferred.insert(i);
                        for pair in &c.pairs {
                            ctx.db
                                .record_promote_failure(pair, now, "YouTube Music search failed")
                                .await?;
                        }
                        continue;
                    }
                }
            }
        }
        let mut urls: Vec<String> = c
            .pairs
            .iter()
            .filter(|(source, _)| !(youtube_spent && source == "youtube"))
            .map(|(_, id)| id.clone())
            .collect();
        urls.extend(topics.get(&i).cloned());
        if urls.is_empty() {
            deferred.insert(i);
            continue;
        }
        batch.push((i, urls));
    }
    let errors = import_songs(&ctx, &pool, options_id, &batch, 0, total).await;

    // Songs whose ISRC only their fetch told.
    let mut second = Vec::new();
    for &(i, _) in &batch {
        let c = &candidates[i];
        if !c.isrcs.is_empty() || searcher.down() {
            continue;
        }
        let Some(now_has) = candidate_isrcs(ctx.db, c).await? else {
            continue;
        };
        if let Search::Found(url) = searcher.topic(c, &now_has).await {
            topics.insert(i, url.clone());
            second.push((i, vec![url]));
        }
    }
    import_songs(&ctx, &pool, options_id, &second, total, total).await;

    for (i, url) in &topics {
        if deferred.contains(i) {
            continue;
        }
        report.topic_found += 1;
        let c = &candidates[*i];
        if let Some(song) = entry_of(ctx.db, c).await?
            && link_topic(ctx.db, song, url).await?
        {
            report.topic_linked += 1;
        }
    }

    for (i, c) in candidates.iter().enumerate() {
        if deferred.contains(&i) {
            report.deferred += 1;
            continue;
        }
        let song = entry_of(ctx.db, c).await?;
        let full = match song {
            Some(id) => !name_only(ctx.db, &[id]).await?.contains(&id),
            None => false,
        };
        if let Some(id) = song.filter(|_| full) {
            report.promoted += 1;
            report.promoted_ids.push(id);
            for pair in &c.pairs {
                ctx.db.clear_promote_failure(pair).await?;
            }
        } else {
            report.failed += 1;
            let error = errors
                .get(&i)
                .map_or("no source gave full data", String::as_str);
            for pair in &c.pairs {
                ctx.db.record_promote_failure(pair, now, error).await?;
            }
        }
    }
    report.topic_searches = searcher.searches;
    if searcher.down() {
        report
            .notes
            .push("the YouTube Music helper didn't answer".to_string());
    }
    info!(
        "promoted {} of {} song(s) ({} failed, {} deferred, {} Topic video(s))",
        report.promoted, report.selected, report.failed, report.deferred, report.topic_found
    );
    Ok(report)
}

/// The entry a candidate's song is under now (an import may have merged it).
async fn entry_of(db: &MusicDb, c: &Candidate) -> anyhow::Result<Option<i64>> {
    for (source, identifier) in &c.pairs {
        if let Some(id) = db.find_entry_id_by_pair(source, identifier).await? {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

async fn candidate_isrcs(db: &MusicDb, c: &Candidate) -> anyhow::Result<Option<Vec<String>>> {
    let Some(id) = entry_of(db, c).await? else {
        return Ok(None);
    };
    db.refresh_display_groups().await?;
    let songs = songs_of(db, &[id]).await?;
    let members = songs.get(&id).map(|s| s.1.clone()).unwrap_or_default();
    let isrcs: BTreeSet<String> = db
        .source_rows_by_entry_ids(&members)
        .await?
        .into_iter()
        .filter(|r| r.source == "isrc")
        .map(|r| r.identifier)
        .collect();
    Ok((!isrcs.is_empty()).then(|| isrcs.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;
    use crate::{
        http::Method,
        musicdb::NewPlaylistItem,
        pipeline::{ingest::save_stubs, state::StubInfo},
        providers::{
            CanonicalizeProvider,
            types::{
                Alias, CanonicalizeResult, EntityResult, EntrySpecificData, EntryType, Error,
                ExternalSources,
            },
        },
        test_utils::MockHttpClient,
    };

    /// Tracks at `https://s/<name>` (Spotify) and `https://y/<name>`
    /// (YouTube); "gone" fails to fetch, "good" states an ISRC.
    struct FakeProvider;

    fn source_of(url: &str) -> Option<&'static str> {
        if url.starts_with("https://s/") {
            Some("spotify")
        } else if url.starts_with("https://youtu.be/") {
            Some("youtube")
        } else {
            None
        }
    }

    #[async_trait::async_trait]
    impl CanonicalizeProvider for FakeProvider {
        async fn canonicalize(&self, _key: &str, url: &str) -> Option<CanonicalizeResult> {
            Some(CanonicalizeResult {
                canonical_source_key: Cow::Borrowed(source_of(url)?),
                canonical_identifier: url.to_string(),
                entry_type: EntryType::Track,
                external_type: Cow::Borrowed(""),
            })
        }
    }

    #[async_trait::async_trait]
    impl FetchProvider for FakeProvider {
        async fn fetch_entry(
            self: Arc<Self>,
            key: &str,
            url: &str,
            _pool: Arc<EntryFetchOptionsPool>,
            _root_id: OptionsId,
        ) -> Result<EntityResult, Error> {
            if url.ends_with("gone") {
                return Err(Error::InvalidUrl(url.to_string()));
            }
            let mut sources = ExternalSources::default();
            if url == "https://s/good" {
                sources
                    .0
                    .insert("isrc".into(), HashSet::from(["JPAA00000001".to_string()]));
            }
            Ok(EntityResult {
                privacy: None,
                image: None,
                release_date: None,
                sources,
                extra: Default::default(),
                specific_data: EntrySpecificData::Track {
                    duration_ms: vec![200_000],
                    positions: Default::default(),
                    songs: vec![],
                    credits: vec![],
                },
                children: vec![],
                aliases: vec![Alias {
                    name: "Good Song".to_string(),
                    source: key.to_string(),
                    primary: true,
                    ..Default::default()
                }],
            })
        }
    }

    async fn stub(db: &MusicDb, url: &str) -> i64 {
        let info = StubInfo {
            entry_type: EntryType::Track,
            name: Some("Good Song".to_string()),
            duration_ms: Some(200_000),
            image: None,
        };
        let providers: Vec<Arc<dyn FetchProvider>> = vec![Arc::new(FakeProvider)];
        save_stubs(db, &providers, vec![(url.to_string(), info)])
            .await
            .unwrap()[0]
            .unwrap()
    }

    async fn play(db: &MusicDb, entry: i64, seconds: f64) {
        let id = db.start_play(entry, 1_000).await.unwrap();
        db.set_play_listened(id, seconds).await.unwrap();
    }

    #[tokio::test]
    async fn selects_imports_links_and_backs_off() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("m.db").display());
        let db = MusicDb::new(&url).await?;
        let good = stub(&db, "https://s/good").await;
        let gone = stub(&db, "https://s/gone").await;
        let skipped = stub(&db, "https://s/skipped").await;
        let listed = stub(&db, "https://s/listed").await;
        let in_nrs = stub(&db, "https://s/nrs").await;
        play(&db, good, 150.0).await;
        play(&db, gone, 150.0).await;
        play(&db, skipped, 10.0).await;
        let playlist = db.create_playlist("p", 0).await?;
        db.add_playlist_items(
            playlist,
            &[NewPlaylistItem {
                source: "spotify".into(),
                identifier: "https://s/listed".into(),
                title: None,
            }],
            0,
        )
        .await?;

        let nrs = vec!["https://s/nrs".to_string()];
        let selection = select(&db, &nrs, 10_000, 10).await?;
        let picked: Vec<i64> = selection.candidates.iter().map(|c| c.entry_id).collect();
        assert_eq!(picked, [in_nrs, listed, good, gone]);
        assert_eq!(select(&db, &nrs, 10_000, 1).await?.eligible, 4);
        assert_eq!(
            name_only(&db, &[good, skipped]).await?,
            HashSet::from([good, skipped])
        );

        let mut http = MockHttpClient::new();
        http.add_route_json::<serde_json::Value>(
            Method::GET,
            "http://helper/search?q=JPAA00000001&limit=3",
            r#"[{"video_id":"topic","kind":"song","title":"Good Song",
                 "artists":["A"],"duration_seconds":200}]"#,
        );
        let providers: Arc<Vec<Arc<dyn FetchProvider>>> = Arc::new(vec![Arc::new(FakeProvider)]);
        let dir = tempfile::tempdir()?;
        let report = promote(
            PromoteContext {
                db: &db,
                providers: &providers,
                http: Arc::new(http),
                youtube_budget: None,
                ytmusicapi_url: Some("http://helper".into()),
                fetch_options_dir: dir.path().to_path_buf(),
                progress: None,
                on_progress: None,
            },
            selection,
            10_000,
        )
        .await?;
        assert_eq!((report.promoted, report.failed), (3, 1), "{report:?}");
        assert_eq!((report.topic_found, report.topic_linked), (1, 1));
        let video = db
            .find_entry_id_by_pair("youtube", "https://youtu.be/topic")
            .await?
            .unwrap();
        let songs = songs_of(&db, &[good, video]).await?;
        assert_eq!(songs[&good].0, songs[&video].0);

        let again = select(&db, &nrs, 10_100, 10).await?;
        assert!(again.candidates.is_empty(), "{again:?}");
        assert_eq!(again.waiting, 1);
        let later = select(&db, &nrs, 10_000 + 86_400, 10).await?;
        assert_eq!(later.candidates.len(), 1);
        Ok(())
    }

    /// A database page on a song doesn't say which video the song is.
    #[tokio::test]
    async fn a_pages_names_do_not_describe_its_song() -> anyhow::Result<()> {
        let db = MusicDb::new("sqlite::memory:").await?;
        let song = stub(&db, "https://s/good").await;
        db.upsert_pair(
            "vocadb",
            "https://vocadb.net/S/1",
            song,
            None,
            &EntrySpecificData::Track {
                duration_ms: vec![300_000],
                positions: Default::default(),
                songs: vec![],
                credits: vec![],
            },
            None,
        )
        .await?;
        db.insert_stub_alias("vocadb", "https://vocadb.net/S/1", "Page Name", None)
            .await?;
        // The song's own pair was never fetched, but it has a name.
        let candidate = candidate_for(&db, song).await?;
        assert!(candidate.is_none_or(|c| c.names == ["Good Song"]));
        Ok(())
    }

    fn result(title: &str, artist: &str, seconds: i64) -> SearchResult {
        SearchResult {
            video_id: "v".into(),
            kind: "song".into(),
            title: Some(title.into()),
            artists: vec![artist.into()],
            duration_seconds: Some(seconds),
        }
    }

    fn matches(found: &SearchResult, name: &str, artist: &str) -> bool {
        topic_matches(found, &[name.into()], &[artist.into()], &[236_000])
    }

    #[test]
    fn topic_needs_the_length_and_an_agreeing_name() {
        let hit = result("1日は25時間。 - 25 hours in a day.", "TsurushimaAnna", 236);
        assert!(matches(&hit, "1日は25時間。", "鶴島乃愛"));
        assert!(matches(&result("Song", "Singer", 238), "Song", "Singer"));
        assert!(!matches(&result("Song", "Singer", 239), "Song", "Singer"));
        // A cover: same title, another artist in the same script.
        assert!(!matches(&result("Song", "Other", 236), "Song", "Singer"));
        // Another song of the artist with about the same length.
        assert!(!matches(
            &result("Elsewhere", "Singer", 236),
            "Song",
            "Singer"
        ));
        // A romaji title, the artist agreeing.
        assert!(matches(&result("Mirai", "Singer", 236), "未来", "Singer"));
        assert!(!matches(&result("Mirai", "Other", 236), "未来", "Singer"));
        let video = SearchResult {
            kind: "video".into(),
            ..result("Song", "Singer", 236)
        };
        assert!(!matches(&video, "Song", "Singer"));
    }

    #[test]
    fn topic_rejects_other_versions() {
        for other in [
            "Song (Instrumental)",
            "Song -Remix-",
            "Song (Live)",
            "Song - Off Vocal",
            "Song (2020 Remaster)",
            "Song (TV size)",
            "Song (Acoustic ver.)",
            "曲 (インスト)",
        ] {
            assert!(
                !matches(&result(other, "Singer", 236), "Song", "Singer"),
                "{other}"
            );
            assert!(
                !matches(&result("Song", "Singer", 236), other, "Singer"),
                "{other}"
            );
            if other.starts_with("Song") {
                assert!(
                    matches(&result(other, "Singer", 236), other, "Singer"),
                    "{other}"
                );
            }
        }
        assert!(!matches(
            &result("Song (Rin ver.)", "Singer", 236),
            "Song (Len ver.)",
            "Singer"
        ));
    }

    #[test]
    fn a_play_counts_past_half_or_four_minutes() {
        assert!(counts_as_played(100.0, Some(200_000)));
        assert!(!counts_as_played(99.0, Some(200_000)));
        assert!(counts_as_played(240.0, Some(900_000)));
        assert!(!counts_as_played(0.0, None));
        assert!(counts_as_played(120.0, None));
    }

    #[test]
    fn retries_wait_longer_then_stop() {
        let day = 86_400;
        assert!(!retry_due(1, 0, day - 1));
        assert!(retry_due(1, 0, day));
        assert!(!retry_due(2, 0, 6 * day));
        assert!(retry_due(3, 0, 30 * day));
        assert!(!retry_due(4, 0, 10_000 * day));
    }

    #[test]
    fn config_from_env_values() {
        let parse = |a: Option<&str>, b: Option<&str>| {
            PromoteConfig::parse(a.map(Into::into), b.map(Into::into))
        };
        assert_eq!(
            parse(None, None),
            PromoteConfig {
                enabled: true,
                cap: DEFAULT_CAP
            }
        );
        assert!(!parse(Some("off"), None).enabled);
        assert_eq!(parse(Some("on"), Some("5")).cap, 5);
    }
}
