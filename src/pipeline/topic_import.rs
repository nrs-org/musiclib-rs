//! Adds the YouTube "- Topic" video of a song as another source of it, from a
//! list of videos already looked up elsewhere (`topic_import` binary,
//! docs/topic-import.md).
//!
//! A video is taken only if its title, artist and length agree with the song,
//! and only if adding it joins nothing that was apart: no two entries that
//! already exist, and nothing a person, a provider or a barrier keeps apart.
//! The video is a new entry soft-linked to the song (`same_identity`, origin
//! `topic_import`). One soft-dedup pass follows, after which any new identity
//! link that joins two things that were apart is taken back.
//!
//! The state file holds the identity links of before the run, so an
//! interrupted run resumes without losing that baseline.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context as _;
use futures::StreamExt as _;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    http::{Activity, quota::QuotaLedger},
    musicdb::{
        DIFFERENT_IDENTITY, DIFFERENT_SONG, EDITION_KINDS, IdentityJudgment, MusicDb,
        NewDedupFeedback, RelationRow, SAME_IDENTITY,
    },
    providers::{
        FetchProvider,
        types::{EntityResult, EntryFetchOptionsPool, EntrySpecificData},
    },
};

use super::{
    dedup::DedupConfig,
    flush::canonicalize_pair,
    importer::import,
    ingest::ingest_entries,
    promote,
    softmatch::{SoftMatchConfig, match_changed_entries_offloaded},
    state::{Pair, State},
};

const ORIGIN: &str = "topic_import";
const TOPIC_SUFFIX: &str = " - Topic";
const TOLERANCE_MS: i64 = 2_000;
/// Videos looked up between two budget checks.
const FETCH_CHUNK: usize = 100;
/// Checks run at once. Each reads several databases, and hundreds waiting
/// together time out on their connection pools.
const CHECKS_AT_ONCE: usize = 8;
/// Videos imported in one committed run.
const IMPORT_CHUNK: usize = 200;

/// One song of the looked-up list (`tracks.jsonl`).
#[derive(Debug, Clone, Deserialize)]
pub struct Row {
    #[serde(default)]
    pub video_id: Option<String>,
    #[serde(default)]
    pub status: String,
    /// The video's title as YouTube Music shows it, which often has both the
    /// original and the romanized form where the Data API has one.
    #[serde(default)]
    pub yt_title: Option<String>,
    #[serde(default)]
    pub wanted: bool,
    #[serde(default)]
    pub has_topic_now: bool,
    #[serde(default)]
    pub spotify_track: Option<String>,
    #[serde(default)]
    pub entry_now: Option<i64>,
    #[serde(default)]
    pub library_entry: Option<i64>,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub in_nrs: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub video: String,
    pub song: Option<i64>,
    pub nrs: bool,
    pub group: String,
    /// `linked`, `merged`, `planned`, `skipped`, `held` or `deferred`.
    pub status: &'static str,
    pub reason: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub outcomes: Vec<Outcome>,
    /// Identity links taken back after the soft-dedup pass: `(a, b, origin)`.
    pub removed_links: Vec<(i64, i64, String)>,
    pub youtube_units_today: u64,
}

pub struct Options {
    pub state: PathBuf,
    pub dry_run: bool,
    /// YouTube units this run's cache may have spent today, at most.
    pub budget: u64,
    /// Songs taken at most, NRS songs first.
    pub limit: Option<usize>,
}

pub struct Context<'a> {
    pub db: &'a MusicDb,
    pub providers: &'a Arc<Vec<Arc<dyn FetchProvider>>>,
    pub ledger: Arc<QuotaLedger>,
    pub soft_cfg: Option<&'a SoftMatchConfig>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Baseline {
    complete: bool,
    max_entry_id: i64,
    same: BTreeSet<(i64, i64)>,
    /// Videos this run imports, with their song.
    imported: BTreeMap<String, i64>,
}

impl Baseline {
    async fn load(path: &Path, db: &MusicDb) -> anyhow::Result<Self> {
        if let Ok(text) = std::fs::read_to_string(path) {
            let saved: Self = serde_json::from_str(&text)
                .with_context(|| format!("reading {}", path.display()))?;
            if !saved.complete {
                info!("resuming the run of {}", path.display());
                return Ok(saved);
            }
        }
        let relations = db.all_relations().await?;
        Ok(Self {
            complete: false,
            max_entry_id: db.max_entry_id().await?,
            same: relations
                .iter()
                .filter(|r| r.kind == SAME_IDENTITY && r.enabled)
                .map(|r| (r.entry_a, r.entry_b))
                .collect(),
            imported: BTreeMap::new(),
        })
    }

    fn save(&self, path: &Path) -> anyhow::Result<()> {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

fn video_url(id: &str) -> String {
    format!("https://youtu.be/{id}")
}

/// A song of the list, resolved against the library.
#[derive(Debug, Clone)]
struct Song {
    canonical: i64,
    members: Vec<i64>,
    names: Vec<String>,
    artists: Vec<String>,
    durations_ms: Vec<i64>,
    has_topic: bool,
}

#[derive(Debug, Clone)]
struct Item {
    video: String,
    yt_title: Option<String>,
    url: String,
    song: Option<i64>,
    nrs: bool,
    group: String,
}

impl Item {
    fn outcome(&self, status: &'static str, reason: impl Into<String>) -> Outcome {
        Outcome {
            video: self.video.clone(),
            song: self.song,
            nrs: self.nrs,
            group: self.group.clone(),
            status,
            reason: reason.into(),
        }
    }
}

async fn describe_song(db: &MusicDb, entry: i64) -> anyhow::Result<Song> {
    let songs = promote::songs_of(db, &[entry]).await?;
    let (canonical, members) = songs
        .get(&entry)
        .cloned()
        .unwrap_or_else(|| (entry, vec![entry]));
    let rows = db.source_rows_by_entry_ids(&members).await?;
    let pairs: Vec<Pair> = rows
        .iter()
        .map(|r| (r.source.clone(), r.identifier.clone()))
        .collect();
    let aliases = db.alias_rows_for_pairs(&pairs).await?;
    let credits = db.contrib_rows_for_track_pairs(&pairs).await?;
    let artist_pairs: Vec<Pair> = credits
        .iter()
        .map(|r| (r.artist_source.clone(), r.artist_identifier.clone()))
        .collect();
    let artist_aliases = db.alias_rows_for_pairs(&artist_pairs).await?;
    let has_topic = credits.iter().any(|c| {
        c.source == "youtube"
            && c.role.eq_ignore_ascii_case("uploader")
            && artist_aliases.iter().any(|a| {
                a.source == c.artist_source
                    && a.identifier == c.artist_identifier
                    && a.name.ends_with(TOPIC_SUFFIX)
            })
    });
    let names = |it: Vec<String>| -> Vec<String> {
        it.into_iter()
            .map(|n| n.trim_end_matches(TOPIC_SUFFIX).to_string())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };
    Ok(Song {
        canonical,
        members,
        names: names(aliases.into_iter().map(|a| a.name).collect()),
        artists: names(artist_aliases.into_iter().map(|a| a.name).collect()),
        durations_ms: rows.iter().flat_map(|r| r.duration_ms.clone()).collect(),
        has_topic,
    })
}

/// Why the video is not the song's Topic upload, if it isn't.
fn mismatch(video: &EntityResult, yt_title: Option<&str>, song: &Song) -> Option<&'static str> {
    let snippet = &video.extra["snippet"];
    let channel = snippet["channelTitle"].as_str().unwrap_or_default();
    let Some(channel) = channel.strip_suffix(TOPIC_SUFFIX) else {
        return Some("not a Topic video");
    };
    let title = snippet["title"].as_str().unwrap_or_default();
    let EntrySpecificData::Track { duration_ms, .. } = &video.specific_data else {
        return Some("not a track");
    };
    if !duration_ms.iter().any(|v| {
        song.durations_ms
            .iter()
            .any(|s| (s - v).abs() <= TOLERANCE_MS)
    }) {
        return Some("length differs");
    }
    // The second line of the description is "title · artist · artist".
    let mut artists: Vec<String> = vec![channel.to_string()];
    if let Some(line) = snippet["description"]
        .as_str()
        .unwrap_or_default()
        .split("\n\n")
        .nth(1)
    {
        artists.extend(line.split(" · ").skip(1).map(str::to_string));
    }
    // Either title of the video may be the one that agrees.
    let mut verdicts = std::iter::once(title)
        .chain(yt_title)
        .map(|t| title_mismatch(t, &song.names));
    let first = verdicts.next().flatten();
    if let Some(why) = first
        && !verdicts.any(|v| v.is_none())
    {
        return Some(why);
    }
    (!promote::artists_agree(&artists, &song.artists)).then_some("artist differs")
}

/// Why `title` doesn't name the version of the song `names` do.
fn title_mismatch(title: &str, names: &[String]) -> Option<&'static str> {
    let markers = promote::version_markers(title);
    let kinds = |m: &BTreeSet<String>| -> BTreeSet<String> {
        m.iter()
            .filter(|k| !k.starts_with("ver:"))
            .cloned()
            .collect()
    };
    if names
        .iter()
        .any(|n| !kinds(&promote::version_markers(n)).is_subset(&kinds(&markers)))
    {
        return Some("version differs");
    }
    let forms = promote::title_forms(title);
    let mut same_title = names
        .iter()
        .filter(|n| !forms.is_disjoint(&promote::title_forms(n)))
        .peekable();
    if same_title.peek().is_none() {
        return Some("title differs");
    }
    (!same_title.any(|n| promote::version_markers(n) == markers)).then_some("version differs")
}

/// A union-find over entry ids.
#[derive(Default)]
struct Sets(HashMap<i64, i64>);

impl Sets {
    fn find(&mut self, id: i64) -> i64 {
        let mut root = id;
        while let Some(&parent) = self.0.get(&root) {
            root = parent;
        }
        if root != id {
            self.0.insert(id, root);
        }
        root
    }

    fn union(&mut self, a: i64, b: i64) {
        let (a, b) = (self.find(a), self.find(b));
        if a != b {
            self.0.insert(a.max(b), a.min(b));
        }
    }
}

/// Entry pairs that must never share a song.
async fn apart(
    db: &MusicDb,
    providers: &[Arc<dyn FetchProvider>],
    relations: &[RelationRow],
) -> anyhow::Result<Vec<(i64, i64)>> {
    let mut out: Vec<(i64, i64)> = relations
        .iter()
        .filter(|r| {
            let kind = r.kind.as_str();
            (kind == SAME_IDENTITY && !r.enabled)
                || (r.enabled
                    && (kind == DIFFERENT_IDENTITY
                        || kind == DIFFERENT_SONG
                        || EDITION_KINDS.contains(&kind)))
        })
        .map(|r| (r.entry_a, r.entry_b))
        .collect();
    let (barrier, _) = DedupConfig::load(db).await?.compile(providers).await;
    let mut groups: HashMap<usize, Vec<(String, i64)>> = HashMap::new();
    for (pair, (group, anchor)) in &barrier {
        if let Some(id) = db.find_entry_id_by_pair(&pair.0, &pair.1).await? {
            groups.entry(*group).or_default().push((anchor.clone(), id));
        }
    }
    for members in groups.values() {
        for (i, (anchor, a)) in members.iter().enumerate() {
            for (other, b) in &members[i + 1..] {
                if anchor != other && a != b {
                    out.push((*a, *b));
                }
            }
        }
    }
    Ok(out)
}

/// The identity links added since `baseline` that would join two songs (or
/// artists, releases) that were apart, or two that are kept apart. Links are
/// taken in this order, so a refused one is the weaker: the run's own video
/// links, then the matcher's by confidence.
fn links_to_refuse(
    baseline: &Baseline,
    relations: &[RelationRow],
    kept_apart: &[(i64, i64)],
) -> Vec<(i64, i64, String)> {
    let mut before = Sets::default();
    for &(a, b) in &baseline.same {
        before.union(a, b);
    }
    let mut new: Vec<&RelationRow> = Vec::new();
    let mut now = Sets::default();
    for r in relations {
        if r.kind != SAME_IDENTITY || !r.enabled {
            continue;
        }
        if baseline.same.contains(&(r.entry_a, r.entry_b)) {
            now.union(r.entry_a, r.entry_b);
        } else {
            new.push(r);
        }
    }
    new.sort_by(|a, b| {
        (a.origin != ORIGIN)
            .cmp(&(b.origin != ORIGIN))
            .then(b.confidence.total_cmp(&a.confidence))
            .then((a.entry_a, a.entry_b).cmp(&(b.entry_a, b.entry_b)))
    });
    // Per cluster: the old songs in it, and what it is kept apart from.
    let mut old: HashMap<i64, BTreeSet<i64>> = HashMap::new();
    let ids: BTreeSet<i64> = relations
        .iter()
        .flat_map(|r| [r.entry_a, r.entry_b])
        .collect();
    for &id in ids.iter().filter(|&&id| id <= baseline.max_entry_id) {
        let (root, was) = (now.find(id), before.find(id));
        old.entry(root).or_default().insert(was);
    }
    let mut refused = Vec::new();
    for r in new {
        let (a, b) = (now.find(r.entry_a), now.find(r.entry_b));
        if a == b {
            continue;
        }
        let joined: BTreeSet<i64> = old
            .get(&a)
            .into_iter()
            .chain(old.get(&b))
            .flatten()
            .copied()
            .collect();
        let crosses = kept_apart.iter().any(|&(x, y)| {
            let (x, y) = (now.find(x), now.find(y));
            (x == a && y == b) || (x == b && y == a)
        });
        // A link a person made stands.
        if (joined.len() > 1 || crosses) && r.origin != "manual" {
            refused.push((r.entry_a, r.entry_b, r.origin.clone()));
            continue;
        }
        now.union(a, b);
        old.remove(&a);
        old.remove(&b);
        old.insert(now.find(a), joined);
    }
    refused
}

/// Looks up each URL's video. Requests are batched by the HTTP client.
async fn fetch_videos(
    providers: &Arc<Vec<Arc<dyn FetchProvider>>>,
    urls: &[String],
) -> anyhow::Result<HashMap<String, Result<EntityResult, String>>> {
    let pool = Arc::new(EntryFetchOptionsPool::default());
    let tasks: Vec<_> = urls
        .iter()
        .map(|url| {
            let (providers, pool, url) = (Arc::clone(providers), Arc::clone(&pool), url.clone());
            Activity::global().spawn(async move {
                let mut result = Err("no provider".to_string());
                for p in providers.iter() {
                    if p.canonicalize("youtube", &url).await.is_some() {
                        result = Arc::clone(p)
                            .fetch_entry("youtube", &url, pool, EntryFetchOptionsPool::DEFAULT_ID)
                            .await
                            .map_err(|e| e.to_string());
                        break;
                    }
                }
                (url, result)
            })
        })
        .collect();
    let mut out = HashMap::new();
    for task in futures::future::join_all(tasks).await {
        let (url, result) = task?;
        out.insert(url, result);
    }
    Ok(out)
}

/// What importing `url` would link, without writing: the pairs it states as
/// one entity, grouped.
async fn stated_groups(
    providers: &Arc<Vec<Arc<dyn FetchProvider>>>,
    fetched: &HashSet<Pair>,
    url: &str,
) -> anyhow::Result<Vec<BTreeSet<Pair>>> {
    let state = Arc::new(State::new());
    state.set_prune(
        fetched.clone(),
        [("youtube".to_string(), url.to_string())].into(),
    );
    Activity::global()
        .spawn(import(
            Arc::clone(&state),
            Arc::clone(providers),
            Arc::new(EntryFetchOptionsPool::default()),
            ("unknown_url".to_string(), url.to_string()),
            EntryFetchOptionsPool::DEFAULT_ID,
        ))
        .await?;
    let links = std::mem::take(&mut *state.is_rel.lock().unwrap());
    let mut groups: Vec<BTreeSet<Pair>> = vec![[("youtube".to_string(), url.to_string())].into()];
    for link in links {
        let a = canonicalize_pair(providers, &link.a).await;
        let b = canonicalize_pair(providers, &link.b).await;
        let mut merged: BTreeSet<Pair> = [a, b].into();
        groups.retain(|g| {
            let touches = !g.is_disjoint(&merged);
            if touches {
                merged.extend(g.iter().cloned());
            }
            !touches
        });
        groups.push(merged);
    }
    Ok(groups)
}

/// What importing a video would do: the entries it would merge that must not
/// be (`Err`), or the pairs it would make one with the video (`Ok`).
async fn would_join(
    db: &MusicDb,
    providers: &Arc<Vec<Arc<dyn FetchProvider>>>,
    fetched: &HashSet<Pair>,
    url: &str,
    song: &Song,
) -> anyhow::Result<Result<BTreeSet<Pair>, String>> {
    let video = ("youtube".to_string(), url.to_string());
    let mut tied = BTreeSet::new();
    for group in stated_groups(providers, fetched, url).await? {
        let pairs: Vec<Pair> = group.iter().cloned().collect();
        let entries: BTreeSet<i64> = db.entry_ids_by_pairs(&pairs).await?.into_values().collect();
        let joins = if group.contains(&video) {
            entries.iter().any(|e| !song.members.contains(e))
        } else {
            entries.len() > 1
        };
        if joins {
            return Ok(Err(format!(
                "import would merge entries {entries:?} ({pairs:?})"
            )));
        }
        if group.contains(&video) {
            tied = group;
        }
    }
    Ok(Ok(tied))
}

/// Soft-links the video's entry to the song, unless they are kept apart.
async fn link(
    db: &MusicDb,
    song: &Song,
    video: i64,
    kept_apart: &[(i64, i64)],
) -> anyhow::Result<Result<&'static str, String>> {
    if song.members.contains(&video) {
        return Ok(Ok("merged"));
    }
    let other = promote::songs_of(db, &[video]).await?;
    let others = other
        .get(&video)
        .map_or_else(|| vec![video], |s| s.1.clone());
    if others.len() > 1 {
        return Ok(Err(format!(
            "the video's entry is already one song with {others:?}"
        )));
    }
    if kept_apart.iter().any(|&(a, b)| {
        (song.members.contains(&a) && b == video) || (song.members.contains(&b) && a == video)
    }) {
        return Ok(Err("kept apart from the song".to_string()));
    }
    db.record_identity_feedback(NewDedupFeedback {
        entry_a: song.canonical,
        entry_b: video,
        judgment: IdentityJudgment::Same,
        origin: ORIGIN.to_string(),
        model_version: None,
        probability: None,
        candidate_channels: None,
        features: None,
        evidence: None,
        note: Some("Topic video found on the song's album".to_string()),
        supersedes_id: None,
    })
    .await?;
    Ok(Ok("linked"))
}

/// The list's rows that ask for a video, one per video, NRS songs first.
async fn select(db: &MusicDb, rows: Vec<Row>, report: &mut Report) -> anyhow::Result<Vec<Item>> {
    let rank = |r: &Row| match () {
        () if r.in_nrs => 0,
        () if r.group.starts_with("nrs") => 1,
        () if r.group.starts_with("followed") => 2,
        () => 3,
    };
    let mut rows: Vec<Row> = rows
        .into_iter()
        .filter(|r| r.status == "accepted" && r.wanted && !r.has_topic_now && r.video_id.is_some())
        .collect();
    rows.sort_by_key(rank);

    let spotify: Vec<Pair> = rows
        .iter()
        .filter_map(|r| r.spotify_track.clone())
        .map(|url| ("spotify".to_string(), url))
        .collect();
    let by_pair = db.entry_ids_by_pairs(&spotify).await?;
    let recorded: Vec<i64> = rows
        .iter()
        .filter_map(|r| r.entry_now.or(r.library_entry))
        .collect();
    let existing: HashSet<i64> = db
        .source_rows_by_entry_ids(&recorded)
        .await?
        .into_iter()
        .map(|r| r.entry_id)
        .collect();

    let resolved: Vec<Option<i64>> = rows
        .iter()
        .map(|r| {
            r.spotify_track
                .as_ref()
                .and_then(|u| by_pair.get(&("spotify".to_string(), u.clone())).copied())
                .or_else(|| {
                    r.entry_now
                        .or(r.library_entry)
                        .filter(|e| existing.contains(e))
                })
        })
        .collect();
    let ids: Vec<i64> = resolved.iter().flatten().copied().collect();
    let songs = promote::songs_of(db, &ids).await?;
    let mut videos: HashMap<String, BTreeSet<i64>> = HashMap::new();
    for (r, entry) in rows.iter().zip(&resolved) {
        if let (Some(video), Some(entry)) = (&r.video_id, entry) {
            videos
                .entry(video.clone())
                .or_default()
                .insert(songs.get(entry).map_or(*entry, |s| s.0));
        }
    }

    let mut seen_videos = HashSet::new();
    let mut seen_songs = HashSet::new();
    let mut out = Vec::new();
    for (r, entry) in rows.into_iter().zip(resolved) {
        let Some(video) = r.video_id.clone() else {
            continue;
        };
        if !seen_videos.insert(video.clone()) {
            continue;
        }
        let song = entry.map(|e| songs.get(&e).map_or(e, |s| s.0));
        let item = Item {
            url: video_url(&video),
            video,
            yt_title: r.yt_title,
            song,
            nrs: r.in_nrs,
            group: r.group,
        };
        let Some(song) = song else {
            report
                .outcomes
                .push(item.outcome("skipped", "the song is no longer in the library"));
            continue;
        };
        if let Some(all) = videos.get(&item.video).filter(|s| s.len() > 1) {
            let reason = format!("one video for separate songs {all:?}");
            report.outcomes.push(item.outcome("held", reason));
        } else if !seen_songs.insert(song) {
            report
                .outcomes
                .push(item.outcome("skipped", "the song takes another video"));
        } else {
            out.push(item);
        }
    }
    Ok(out)
}

pub async fn run(ctx: Context<'_>, rows: Vec<Row>, opts: &Options) -> anyhow::Result<Report> {
    let db = ctx.db;
    let mut report = Report::default();
    db.refresh_display_groups().await?;
    let mut items = select(db, rows, &mut report).await?;
    if let Some(limit) = opts.limit {
        items.truncate(limit);
    }
    info!("{} video(s) to check", items.len());

    let mut baseline = Baseline::load(&opts.state, db).await?;
    let relations = db.all_relations().await?;
    let kept_apart = apart(db, ctx.providers, &relations).await?;

    // Songs that need nothing, and videos the library already has.
    let pairs: Vec<Pair> = items
        .iter()
        .map(|i| ("youtube".to_string(), i.url.clone()))
        .collect();
    let present = db.entry_ids_by_pairs(&pairs).await?;
    let mut todo = Vec::new();
    for item in items {
        let song = describe_song(db, item.song.expect("selected with a song")).await?;
        let existing = present.get(&("youtube".to_string(), item.url.clone()));
        let resumed = baseline.imported.contains_key(&item.video);
        match existing {
            Some(&e) if resumed => {
                let linked = link(db, &song, e, &kept_apart).await?;
                report.outcomes.push(match linked {
                    Ok(status) => item.outcome(status, "resumed"),
                    Err(reason) => item.outcome("held", reason),
                });
            }
            Some(e) if song.members.contains(e) => report
                .outcomes
                .push(item.outcome("skipped", "the song has this video")),
            Some(e) => report
                .outcomes
                .push(item.outcome("held", format!("the video is already a separate entry {e}"))),
            None if song.has_topic => report
                .outcomes
                .push(item.outcome("skipped", "the song has a Topic video")),
            None => todo.push((item, song)),
        }
    }

    if opts.dry_run {
        for (item, _) in &todo {
            report
                .outcomes
                .push(item.outcome("planned", "not yet looked up"));
        }
        report.youtube_units_today = ctx.ledger.used_today().await?;
        return Ok(report);
    }
    baseline.save(&opts.state)?;

    let fetched: HashSet<Pair> = db.live_fetched_pairs(None).await?.into_iter().collect();
    let pool = Arc::new(EntryFetchOptionsPool::default());
    // Each checked video, with the pairs its import would tie to it.
    let mut checked: Vec<(Item, Song, BTreeSet<Pair>)> = Vec::new();
    let total = todo.len();
    let mut done = 0;
    for chunk in todo.chunks(FETCH_CHUNK) {
        // 50 videos a call.
        let cost = chunk.len().div_ceil(50) as u64;
        let used = ctx.ledger.used_today().await?;
        if used + cost > opts.budget {
            warn!("the YouTube budget is spent ({used} of {})", opts.budget);
            for (item, _) in chunk {
                report
                    .outcomes
                    .push(item.outcome("deferred", "YouTube budget"));
            }
            continue;
        }
        let urls: Vec<String> = chunk.iter().map(|(i, _)| i.url.clone()).collect();
        let videos = fetch_videos(ctx.providers, &urls).await?;
        let checks: Vec<_> = chunk
            .iter()
            .filter_map(|(item, song)| match videos.get(&item.url) {
                Some(Ok(video)) => match mismatch(video, item.yt_title.as_deref(), song) {
                    Some(why) => {
                        let title = video.extra["snippet"]["title"].as_str().unwrap_or("?");
                        report.outcomes.push(item.outcome(
                            "held",
                            format!("{why}: video \"{title}\", song {:?}", song.names),
                        ));
                        None
                    }
                    None => Some((item, song)),
                },
                Some(Err(e)) => {
                    report
                        .outcomes
                        .push(item.outcome("held", format!("video not fetched: {e}")));
                    None
                }
                None => None,
            })
            .collect();
        let joins: Vec<_> = futures::stream::iter(
            checks
                .iter()
                .map(|(item, song)| would_join(db, ctx.providers, &fetched, &item.url, song)),
        )
        .buffered(CHECKS_AT_ONCE)
        .collect()
        .await;
        for ((item, song), join) in checks.into_iter().zip(joins) {
            match join? {
                Ok(tied) => checked.push((item.clone(), song.clone(), tied)),
                Err(reason) => report.outcomes.push(item.outcome("held", reason)),
            }
        }
        done += chunk.len();
        info!(
            "checked {done} of {total}: {} YouTube unit(s) today",
            ctx.ledger.used_today().await?
        );
    }

    // Two new videos a provider calls one must not go to two songs.
    let mut claims: HashMap<&Pair, BTreeSet<i64>> = HashMap::new();
    for (_, song, tied) in &checked {
        for pair in tied {
            claims.entry(pair).or_default().insert(song.canonical);
        }
    }
    let mut clean: Vec<(Item, Song)> = Vec::new();
    for (item, song, tied) in &checked {
        match tied.iter().find(|p| claims[p].len() > 1) {
            Some(pair) => report.outcomes.push(item.outcome(
                "held",
                format!(
                    "one source for separate songs {:?} ({})",
                    claims[pair], pair.1
                ),
            )),
            None => clean.push((item.clone(), song.clone())),
        }
    }

    // Outcomes of the videos this run linked, by the video's entry.
    let mut linked: HashMap<i64, usize> = HashMap::new();
    let mut imported = 0;
    for chunk in clean.chunks(IMPORT_CHUNK) {
        for (item, song) in chunk {
            baseline.imported.insert(item.video.clone(), song.canonical);
        }
        baseline.save(&opts.state)?;
        ingest_entries(
            db,
            ctx.providers,
            &pool,
            EntryFetchOptionsPool::DEFAULT_ID,
            None,
            chunk.iter().map(|(i, _)| i.url.clone()).collect(),
            None,
            None,
            true,
        )
        .await?;
        for (item, song) in chunk {
            let Some(video) = db.find_entry_id_by_pair("youtube", &item.url).await? else {
                report
                    .outcomes
                    .push(item.outcome("held", "the import stored nothing"));
                continue;
            };
            let outcome = match link(db, song, video, &kept_apart).await? {
                Ok(status) => {
                    linked.insert(video, report.outcomes.len());
                    item.outcome(status, "")
                }
                Err(reason) => item.outcome("held", reason),
            };
            report.outcomes.push(outcome);
        }
        imported += chunk.len();
        info!("imported {imported} of {}", clean.len());
    }
    ctx.ledger.flush().await?;

    if let Some(cfg) = ctx.soft_cfg {
        match_changed_entries_offloaded(
            db.clone(),
            DedupConfig::load(db).await?,
            Arc::clone(ctx.providers),
            cfg.clone(),
        )
        .await?;
    }

    let relations = db.all_relations().await?;
    let kept_apart = apart(db, ctx.providers, &relations).await?;
    for (a, b, origin) in links_to_refuse(&baseline, &relations, &kept_apart) {
        db.delete_relation(a, b, SAME_IDENTITY).await?;
        // The run's own link can only be refused for what the import or the
        // matcher learned about the video.
        if origin == ORIGIN
            && let Some(&i) = linked.get(&a).or_else(|| linked.get(&b))
        {
            report.outcomes[i].status = "held";
            report.outcomes[i].reason = "imported, but kept apart from the song".to_string();
        }
        report.removed_links.push((a, b, origin));
    }
    db.refresh_display_groups().await?;
    baseline.complete = true;
    baseline.save(&opts.state)?;
    report.youtube_units_today = ctx.ledger.used_today().await?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(a: i64, b: i64, origin: &str, confidence: f64) -> RelationRow {
        RelationRow {
            entry_a: a,
            entry_b: b,
            kind: SAME_IDENTITY.to_string(),
            confidence,
            origin: origin.to_string(),
            enabled: true,
            extra: None,
        }
    }

    fn baseline(max: i64, pairs: &[(i64, i64)]) -> Baseline {
        Baseline {
            max_entry_id: max,
            same: pairs.iter().copied().collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_new_video_never_joins_two_old_songs() {
        // Songs 1+2 and 3 are old; 10 is the new video of song 1.
        let relations = [
            same(1, 2, "heuristic", 1.0),
            same(1, 10, ORIGIN, 1.0),
            same(3, 10, "heuristic", 0.99),
        ];
        let refused = links_to_refuse(&baseline(5, &[(1, 2)]), &relations, &[]);
        assert_eq!(refused, [(3, 10, "heuristic".to_string())]);
    }

    #[test]
    fn links_among_new_entries_stand() {
        let relations = [same(1, 10, ORIGIN, 1.0), same(10, 11, "heuristic", 0.9)];
        assert!(links_to_refuse(&baseline(5, &[]), &relations, &[]).is_empty());
    }

    #[test]
    fn kept_apart_holds_through_a_third_entry() {
        // Song 1 is kept apart from new entry 11; 11 reaches it through 10.
        let relations = [same(1, 10, ORIGIN, 1.0), same(10, 11, "heuristic", 0.9)];
        let refused = links_to_refuse(&baseline(5, &[]), &relations, &[(1, 11)]);
        assert_eq!(refused, [(10, 11, "heuristic".to_string())]);
    }

    fn video(title: &str, channel: &str, ms: i64) -> EntityResult {
        EntityResult {
            release_date: None,
            sources: Default::default(),
            extra: serde_json::json!({"snippet": {
                "title": title,
                "channelTitle": channel,
                "description": format!("Provided to YouTube by X\n\n{title} · Guest\n\nAlbum"),
            }}),
            specific_data: EntrySpecificData::Track {
                duration_ms: vec![ms],
                positions: Default::default(),
                songs: vec![],
                credits: vec![],
            },
            children: vec![],
            aliases: vec![],
            image: None,
            privacy: None,
        }
    }

    #[test]
    fn title_artist_and_length_must_all_agree() {
        let song = Song {
            canonical: 1,
            members: vec![1],
            names: vec!["Sunny Day".into()],
            artists: vec!["Singer".into()],
            durations_ms: vec![200_000],
            has_topic: false,
        };
        let check = |v| mismatch(&v, None, &song);
        assert_eq!(
            mismatch(
                &video("Sanny", "Singer - Topic", 200_000),
                Some("Sunny Day - Sanny"),
                &song
            ),
            None
        );
        assert_eq!(check(video("Sunny Day", "Singer - Topic", 201_000)), None);
        assert_eq!(
            check(video("Sunny Day", "Singer - Topic", 203_000)),
            Some("length differs")
        );
        assert_eq!(
            check(video("Rainy Day", "Singer - Topic", 200_000)),
            Some("title differs")
        );
        assert_eq!(
            check(video("Sunny Day", "Other - Topic", 200_000)),
            Some("artist differs")
        );
        assert_eq!(
            check(video("Sunny Day (Live)", "Singer - Topic", 200_000)),
            Some("version differs")
        );
        assert_eq!(
            check(video("Sunny Day", "Singer", 200_000)),
            Some("not a Topic video")
        );
    }
}
