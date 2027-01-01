//! Music credits an LLM read from video descriptions
//! (docs/description-credits.md).
//!
//! Three ways in: [`import`] loads the file of the first, offline run,
//! [`nightly`] reads the descriptions fetched since, inside the library update,
//! and [`imported`] reads those of songs just imported by hand.
//! Both store only composer, lyricist, arranger and vocal credits that passed
//! the checks, keyed by the video, and never an artist entry or a relation.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::Context as _;
use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};
use unicode_normalization::UnicodeNormalization as _;

use crate::{
    http::{HeaderName, HeaderValue, HttpClient, Request},
    musicdb::{DescriptionCredit, MusicDb},
    pipeline::promote::version_markers,
    player::entries::{name_key, stated_roles_of},
};

/// The only jobs taken. `writer` doesn't say words or music, and the other
/// jobs weren't measured.
pub const ROLES: [&str; 4] = ["composer", "lyricist", "arranger", "vocal"];

const SOURCE: &str = "youtube";

/// The prompt, model and request of the first run (`ask.py`).
const PROMPT: &str = include_str!("prompt.md");
const MODEL: &str = "deepseek/deepseek-v4.1-flash-1214";
const PROVIDER: &str = "morph/fp8";
const KINDS: [&str; 16] = [
    "composer",
    "lyricist",
    "arranger",
    "vocal",
    "chorus",
    "instrument",
    "producer",
    "mix",
    "mastering",
    "recording",
    "remixer",
    "translator",
    "illustration",
    "video",
    "writer",
    "original_artist",
];

const SCRIPTS: [(&str, &str); 3] = [
    ("main.py", include_str!("main.py")),
    ("checks.py", include_str!("checks.py")),
    ("render.py", include_str!("render.py")),
];

fn video_url(id: &str) -> String {
    format!("https://youtu.be/{id}")
}

/// One line of `credits.jsonl`, and of what the checks give back.
#[derive(Debug, Clone, Deserialize)]
pub struct Row {
    /// The video.
    pub id: String,
    pub text: String,
    pub label: String,
    pub kinds: Vec<String>,
    pub name: String,
    /// `this` recording, or the `original` it covers.
    pub of: String,
    pub status: String,
}

static COVER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("(?i)cover|歌ってみた|歌いました|歌わせて|うたってみた|カバー").expect("cover regex")
});

static FEAT_ONLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\W*(feat|ft|featuring)\W*$").expect("featuring regex"));

fn folded(s: &str) -> String {
    s.nfkc()
        .collect::<String>()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// What of `rows` is taken, each with no artist yet. `titles` are the videos'.
///
/// Left out: anything not accepted, other jobs, a "feat." read as singing, and
/// the singer or arranger of the original on a cover.
pub fn planned(rows: &[Row], titles: &HashMap<String, String>) -> (Vec<DescriptionCredit>, usize) {
    let accepted = || rows.iter().filter(|r| r.status == "accepted");
    let names_original: HashSet<&str> = accepted()
        .filter(|r| r.kinds.iter().any(|k| k == "original_artist"))
        .map(|r| r.id.as_str())
        .collect();
    let mut out: Vec<DescriptionCredit> = Vec::new();
    let mut seen = HashSet::new();
    let mut of_original = 0;
    for row in accepted() {
        let cover = names_original.contains(row.id.as_str())
            || titles.get(&row.id).is_some_and(|t| COVER.is_match(t));
        let name = row.name.trim();
        if name.is_empty() {
            continue;
        }
        for role in ROLES.iter().filter(|r| row.kinds.iter().any(|k| k == *r)) {
            if cover && row.of == "original" && matches!(*role, "vocal" | "arranger") {
                of_original += 1;
                continue;
            }
            if *role == "vocal" && FEAT_ONLY.is_match(&row.label) {
                continue;
            }
            if !seen.insert((row.id.clone(), *role, name.to_owned())) {
                continue;
            }
            out.push(DescriptionCredit {
                source: SOURCE.to_owned(),
                identifier: video_url(&row.id),
                role: (*role).to_owned(),
                name: name.to_owned(),
                artist: None,
                label: row.label.clone(),
                line: row.text.clone(),
                weak: *role == "composer"
                    && matches!(folded(&row.label).as_str(), "music" | "musicby" | "音楽"),
            });
        }
    }
    (out, of_original)
}

/// An artist's identity and the pair a name was found on; `None` for a name
/// two artists go by.
type Named = Option<(i64, (String, String))>;

/// Names only one artist of the library goes by.
pub struct Names(HashMap<String, Named>);

impl Names {
    pub async fn load(db: &MusicDb) -> anyhow::Result<Self> {
        let mut out: HashMap<String, Named> = HashMap::new();
        for a in db.artist_names().await? {
            let key = name_key(&a.name);
            match out.get_mut(&key) {
                None => {
                    out.insert(key, Some((a.identity, (a.source, a.identifier))));
                }
                // Two artists by one name: nobody's.
                Some(known) => {
                    if known.as_ref().is_some_and(|(id, _)| *id != a.identity) {
                        *known = None;
                    }
                }
            }
        }
        Ok(Self(out))
    }

    /// The artist pair to link `name` to. One letter is nobody's name.
    pub fn only(&self, name: &str) -> Option<(String, String)> {
        let key = name_key(name);
        if key.chars().count() < 2 {
            return None;
        }
        self.0.get(&key)?.as_ref().map(|(_, pair)| pair.clone())
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RoleCount {
    /// Credits taken for videos in the library.
    pub credits: usize,
    /// Songs that have the role now and had none.
    pub songs_gained: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ImportReport {
    pub videos: usize,
    /// Videos of the file that aren't in the library, or were never fetched.
    pub videos_missing: usize,
    /// Credits of the original's singer or arranger on covers, left out.
    pub of_original_skipped: usize,
    pub credits: usize,
    /// Linked to the only artist of that name; the rest keep the name alone,
    /// unless someone on the song goes by it.
    pub linked_by_name: usize,
    pub weak: usize,
    /// Rows that weren't stored yet (0 on a dry run).
    pub added: u64,
    pub roles: BTreeMap<String, RoleCount>,
}

/// The videos of `ids` that are fetched tracks of the library: id, title and
/// entry.
async fn videos_in_library(
    db: &MusicDb,
    ids: &BTreeSet<String>,
) -> anyhow::Result<BTreeMap<String, (String, i64)>> {
    let pairs: Vec<_> = ids
        .iter()
        .map(|id| (SOURCE.to_owned(), video_url(id)))
        .collect();
    let fetched: HashMap<String, i64> = db
        .source_rows_for_pairs(&pairs)
        .await?
        .into_iter()
        .filter(|r| r.fetched_at.is_some())
        .map(|r| (r.identifier, r.entry_id))
        .collect();
    let titles: HashMap<String, String> = db
        .alias_rows_for_pairs(&pairs)
        .await?
        .into_iter()
        .map(|a| (a.identifier, a.name))
        .collect();
    Ok(ids
        .iter()
        .filter_map(|id| {
            let url = video_url(id);
            let entry = *fetched.get(&url)?;
            Some((
                id.clone(),
                (titles.get(&url).cloned().unwrap_or_default(), entry),
            ))
        })
        .collect())
}

/// How many songs get each role that nothing states for them now.
async fn songs_gaining(
    db: &MusicDb,
    credits: &[DescriptionCredit],
    entry_of: &HashMap<String, i64>,
) -> anyhow::Result<BTreeMap<String, usize>> {
    let mut wanted: BTreeMap<i64, BTreeSet<&str>> = BTreeMap::new();
    for c in credits {
        if let Some(&entry) = entry_of.get(&c.identifier) {
            wanted.entry(entry).or_default().insert(&c.role);
        }
    }
    let mut seen_songs: HashSet<(i64, String)> = HashSet::new();
    let mut out: BTreeMap<String, usize> = BTreeMap::new();
    for (entry, roles) in wanted {
        let song = crate::player::entries::component_members(db, entry)
            .await?
            .into_iter()
            .min()
            .unwrap_or(entry);
        let stated = stated_roles_of(db, entry).await?;
        for role in roles {
            if !stated.contains(role) && seen_songs.insert((song, role.to_owned())) {
                *out.entry(role.to_owned()).or_default() += 1;
            }
        }
    }
    Ok(out)
}

/// Stores the accepted credits of `rows`, and marks every video of `asked` as
/// read so the nightly step doesn't pay for it again. Adds only what's
/// missing; `dry_run` writes nothing.
pub async fn import(
    db: &MusicDb,
    rows: &[Row],
    asked: &[String],
    batch: &str,
    dry_run: bool,
    now: i64,
) -> anyhow::Result<ImportReport> {
    let ids: BTreeSet<String> = rows
        .iter()
        .map(|r| r.id.clone())
        .chain(asked.iter().cloned())
        .collect();
    let videos = videos_in_library(db, &ids).await?;
    let titles: HashMap<String, String> = videos
        .iter()
        .map(|(id, (title, _))| (id.clone(), title.clone()))
        .collect();
    let entry_of: HashMap<String, i64> = videos
        .iter()
        .map(|(id, (_, entry))| (video_url(id), *entry))
        .collect();
    let here: Vec<Row> = rows
        .iter()
        .filter(|r| videos.contains_key(&r.id))
        .cloned()
        .collect();
    let (mut credits, of_original_skipped) = planned(&here, &titles);
    if !dry_run {
        db.refresh_display_groups().await?;
    }
    let names = Names::load(db).await?;
    for c in &mut credits {
        c.artist = names.only(&c.name);
    }

    let mut report = ImportReport {
        videos: videos.len(),
        videos_missing: ids.len() - videos.len(),
        of_original_skipped,
        credits: credits.len(),
        linked_by_name: credits.iter().filter(|c| c.artist.is_some()).count(),
        weak: credits.iter().filter(|c| c.weak).count(),
        ..Default::default()
    };
    for c in &credits {
        report.roles.entry(c.role.clone()).or_default().credits += 1;
    }
    for (role, songs) in songs_gaining(db, &credits, &entry_of).await? {
        report.roles.entry(role).or_default().songs_gained = songs;
    }
    if !dry_run {
        let reads: Vec<_> = videos
            .keys()
            .map(|id| ((SOURCE.to_owned(), video_url(id)), 0.0))
            .collect();
        report.added = db
            .add_description_credits(&credits, &reads, batch, now)
            .await?;
    }
    Ok(report)
}

// ── Nightly ─────────────────────────────────────────────────────────────

/// US$ a night, unless configured otherwise: some 500 descriptions.
pub const DEFAULT_BUDGET: f64 = 0.05;
/// US$ for a catch-up run by hand: some 3,000 descriptions.
pub const CATCH_UP_BUDGET: f64 = 0.25;
/// A night's spending is what was spent this long before now.
const BUDGET_WINDOW: i64 = 20 * 3600;
/// Videos fetched longer ago than this aren't "newly fetched".
const FRESH_SECONDS: i64 = 7 * 86_400;
/// Held back before a request: more than any request has cost.
const RESERVE: f64 = 0.002;
const MAX_VIDEOS: usize = 500;
/// Videos looked up, asked about and stored before the next ones, so a run
/// that stops keeps what it paid for.
const PAGE: usize = 200;

/// `MUSICLIB_DESCRIPTION_CREDITS=on` turns the step on; it also needs
/// `OPENROUTER_API_KEY` and `YOUTUBE_API_KEY`.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// US$ per night (`MUSICLIB_DESCRIPTION_CREDITS_BUDGET`).
    pub budget: f64,
    /// `MUSICLIB_PYTHON`, else `python3`: runs the checks.
    pub python: PathBuf,
    pub openrouter_key: String,
    pub youtube_key: String,
}

impl Config {
    /// `None` when the step is off.
    pub fn from_env() -> Option<Self> {
        Self::parse(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
    }

    fn parse(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let on = var("MUSICLIB_DESCRIPTION_CREDITS")?.to_ascii_lowercase();
        if !matches!(on.as_str(), "on" | "1" | "true" | "yes") {
            return None;
        }
        let budget = match var("MUSICLIB_DESCRIPTION_CREDITS_BUDGET") {
            None => DEFAULT_BUDGET,
            // A budget that can't be read spends nothing.
            Some(b) => b
                .parse()
                .ok()
                .filter(|b: &f64| b.is_finite())
                .unwrap_or(0.0),
        };
        Some(Self {
            budget,
            python: var("MUSICLIB_PYTHON").map_or_else(|| "python3".into(), PathBuf::from),
            openrouter_key: var("OPENROUTER_API_KEY")?,
            youtube_key: var("YOUTUBE_API_KEY")?,
        })
    }
}

/// One answer: the credits, if the reply could be read, and what it cost.
pub struct Answer {
    pub credits: Option<Vec<Value>>,
    pub cost: f64,
}

#[async_trait]
pub trait Model: Send + Sync {
    /// `Err` when asking again today is pointless or the request never got
    /// an answer; nothing is recorded then.
    async fn ask(&self, message: &str) -> anyhow::Result<Answer>;
}

pub struct OpenRouter {
    client: reqwest::Client,
    key: String,
}

impl OpenRouter {
    pub fn new(key: String) -> anyhow::Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(120))
                .build()?,
            key,
        })
    }
}

fn request_body(message: &str) -> Value {
    let credit = json!({
        "type": "object", "additionalProperties": false,
        "required": ["line", "role", "kinds", "name", "of"],
        "properties": {
            "line": {"type": "integer"}, "role": {"type": "string"},
            "kinds": {"type": "array", "items": {"type": "string", "enum": KINDS}},
            "name": {"type": "string"},
            "of": {"type": "string", "enum": ["this", "original"]},
        },
    });
    json!({
        "model": MODEL, "temperature": 0, "max_tokens": 6000,
        "reasoning": {"enabled": false},
        "messages": [
            {"role": "system", "content": PROMPT},
            {"role": "user", "content": message},
        ],
        "response_format": {"type": "json_schema", "json_schema": {
            "name": "credits", "strict": true, "schema": {
                "type": "object", "additionalProperties": false, "required": ["credits"],
                "properties": {"credits": {"type": "array", "items": credit}},
            },
        }},
        "provider": {"only": [PROVIDER], "allow_fallbacks": false, "require_parameters": true},
        "usage": {"include": true},
    })
}

/// A chat completion's credits and cost. A reply without a cost is counted as
/// the reserve, so the budget still ends.
fn read_answer(reply: &Value) -> anyhow::Result<Answer> {
    anyhow::ensure!(
        reply.get("choices").is_some(),
        "no answer: {}",
        reply["error"]
            .to_string()
            .chars()
            .take(200)
            .collect::<String>()
    );
    let credits = reply["choices"][0]["message"]["content"]
        .as_str()
        .and_then(|c| serde_json::from_str::<Value>(c).ok())
        .and_then(|v| v["credits"].as_array().cloned())
        // Only answers the checks can read.
        .filter(|list| {
            list.iter().all(|c| {
                c["line"].is_i64()
                    && c["role"].is_string()
                    && c["name"].is_string()
                    && c["of"].is_string()
                    && c["kinds"]
                        .as_array()
                        .is_some_and(|k| k.iter().all(Value::is_string))
            })
        });
    Ok(Answer {
        credits,
        cost: reply["usage"]["cost"].as_f64().unwrap_or(RESERVE),
    })
}

#[async_trait]
impl Model for OpenRouter {
    async fn ask(&self, message: &str) -> anyhow::Result<Answer> {
        let reply = self
            .client
            .post("https://openrouter.ai/api/v1/chat/completions")
            .bearer_auth(&self.key)
            .json(&request_body(message))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        read_answer(&reply)
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct NightlyReport {
    /// Videos fetched lately whose song lacks a stated writer or singer.
    pub candidates: usize,
    /// Of those, with a description naming a job.
    pub to_read: usize,
    pub read: usize,
    pub added: u64,
    pub cost: f64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Video {
    id: String,
    channel: String,
    title: String,
    description: String,
}

/// Whether the video's title says it has no singing.
async fn instrumental(db: &MusicDb, identifier: &str) -> anyhow::Result<bool> {
    let pair = (SOURCE.to_owned(), identifier.to_owned());
    Ok(db
        .alias_rows_for_pairs(std::slice::from_ref(&pair))
        .await?
        .iter()
        .any(|a| version_markers(&a.name).contains("inst")))
}

/// Up to `max` videos fetched since `since` and not asked about, newest first,
/// whose song lacks a writer or a singer from everywhere else. The complete
/// ones get no read mark: looking again costs nothing, and they are read if
/// their song loses a credit.
async fn candidates(
    db: &MusicDb,
    since: i64,
    max: usize,
    unpaid_too: bool,
    only: Option<&HashSet<i64>>,
) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    for (identifier, entry) in db.unread_videos_since(since, unpaid_too).await? {
        if out.len() == max {
            break;
        }
        if only.is_some_and(|only| !only.contains(&entry)) {
            continue;
        }
        let Some(id) = identifier.strip_prefix("https://youtu.be/") else {
            continue;
        };
        // The same roles that keep a description's credit from showing.
        let stated = stated_roles_of(db, entry).await?;
        let written = ["composer", "lyricist", "writer"]
            .iter()
            .any(|r| stated.contains(*r));
        if written && (stated.contains("vocal") || instrumental(db, &identifier).await?) {
            continue;
        }
        out.push(id.to_owned());
    }
    Ok(out)
}

/// The descriptions of up to 50 videos, Topic channels' left out (the YouTube
/// provider reads those itself). One quota unit.
async fn descriptions(
    http: &Arc<dyn HttpClient>,
    key: &str,
    ids: &[String],
) -> anyhow::Result<Vec<Video>> {
    let mut key = HeaderValue::from_str(key).context("the YouTube key")?;
    key.set_sensitive(true);
    let response = http
        .get_bytes(Request {
            url: format!(
                "https://www.googleapis.com/youtube/v3/videos?part=snippet&id={}",
                ids.join(",")
            ),
            headers: vec![(HeaderName::from_static("x-goog-api-key"), key)],
            no_cache: true,
            ..Default::default()
        })
        .await?;
    anyhow::ensure!(
        response.status.is_success(),
        "YouTube answered {}",
        response.status
    );
    let reply: Value = serde_json::from_slice(&response.body_to_bytes().await?)?;
    let mut out = Vec::new();
    for item in reply["items"].as_array().into_iter().flatten() {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let snippet = &item["snippet"];
        let video = Video {
            id: text(&item["id"]),
            channel: text(&snippet["channelTitle"]),
            title: text(&snippet["title"]),
            description: text(&snippet["description"]),
        };
        if !video.channel.ends_with(" - Topic") {
            out.push(video);
        }
    }
    Ok(out)
}

/// Runs `main.py` over the request, without credentials in its environment.
async fn script<T: serde::de::DeserializeOwned>(
    python: &Path,
    request: &Value,
) -> anyhow::Result<T> {
    let dir = tempfile::tempdir()?;
    for (name, body) in SCRIPTS {
        tokio::fs::write(dir.path().join(name), body).await?;
    }
    let input = dir.path().join("request.json");
    tokio::fs::write(&input, serde_json::to_vec(request)?).await?;
    let mut command = tokio::process::Command::new(python);
    command
        .args(["-E", "-s", "-B"])
        .arg(dir.path().join("main.py"))
        .stdin(Stdio::from(std::fs::File::open(&input)?))
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("YOUTUBE_API_KEY")
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(600), command.output())
        .await
        .context("the checks took too long")?
        .with_context(|| format!("running {}", python.display()))?;
    anyhow::ensure!(
        output.status.success(),
        "the checks failed: {}",
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .last()
            .unwrap_or_default()
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// What one run reads and may spend.
struct Scope {
    /// Videos fetched since then.
    since: i64,
    max_videos: usize,
    budget: f64,
    /// Already counted against `budget`.
    spent: f64,
    batch: String,
    /// See [`MusicDb::unread_videos_since`].
    unpaid_too: bool,
    /// Only videos of these entries.
    only: Option<HashSet<i64>>,
}

/// Reads the descriptions of the videos fetched lately, within the budget.
/// `dry_run` asks the model nothing and writes nothing.
pub async fn nightly(
    db: &MusicDb,
    http: &Arc<dyn HttpClient>,
    config: &Config,
    model: &dyn Model,
    now: i64,
    dry_run: bool,
) -> anyhow::Result<NightlyReport> {
    let scope = Scope {
        since: now - FRESH_SECONDS,
        max_videos: MAX_VIDEOS,
        budget: config.budget,
        spent: db.description_spend_since(now - BUDGET_WINDOW).await?,
        batch: format!("nightly:{now}"),
        unpaid_too: false,
        only: None,
    };
    read_videos(db, http, config, model, now, dry_run, scope).await
}

/// Reads now what the next [`nightly`] would read of `entries`, out of the
/// same budget. Its batch has a night's name, so a catch-up treats it as one.
pub async fn imported(
    db: &MusicDb,
    http: &Arc<dyn HttpClient>,
    config: &Config,
    model: &dyn Model,
    now: i64,
    entries: HashSet<i64>,
) -> anyhow::Result<NightlyReport> {
    let scope = Scope {
        since: now - FRESH_SECONDS,
        max_videos: MAX_VIDEOS,
        budget: config.budget,
        spent: db.description_spend_since(now - BUDGET_WINDOW).await?,
        batch: format!("nightly:{now}"),
        unpaid_too: false,
        only: Some(entries),
    };
    read_videos(db, http, config, model, now, false, scope).await
}

/// What a catch-up run goes back over.
pub struct CatchUp {
    /// Videos fetched in this many days.
    pub days: u32,
    /// US$ for this run, apart from the nights'.
    pub budget: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CatchUpReport {
    /// Nightly read marks that cost nothing, dropped (on a dry run: that
    /// would be).
    pub marks_dropped: u64,
    #[serde(flatten)]
    pub reading: NightlyReport,
}

/// Drops the nightly runs' unpaid read marks, then reads a wider window than
/// a night does, with no limit on the videos but the budget. `dry_run` asks
/// the model nothing and writes nothing.
pub async fn catch_up(
    db: &MusicDb,
    http: &Arc<dyn HttpClient>,
    config: &Config,
    model: &dyn Model,
    now: i64,
    run: CatchUp,
    dry_run: bool,
) -> anyhow::Result<CatchUpReport> {
    let marks_dropped = if dry_run {
        db.unpaid_reads().await?
    } else {
        db.forget_unpaid_reads().await?
    };
    let scope = Scope {
        since: now - i64::from(run.days) * 86_400,
        max_videos: usize::MAX,
        budget: run.budget,
        spent: 0.0,
        batch: format!("catchup:{now}"),
        unpaid_too: dry_run,
        only: None,
    };
    let reading = read_videos(db, http, config, model, now, dry_run, scope).await?;
    Ok(CatchUpReport {
        marks_dropped,
        reading,
    })
}

async fn read_videos(
    db: &MusicDb,
    http: &Arc<dyn HttpClient>,
    config: &Config,
    model: &dyn Model,
    now: i64,
    dry_run: bool,
    scope: Scope,
) -> anyhow::Result<NightlyReport> {
    let mut report = NightlyReport::default();
    if !dry_run {
        db.refresh_display_groups().await?;
    }
    let batch = scope.batch.as_str();
    let ids = candidates(
        db,
        scope.since,
        scope.max_videos,
        scope.unpaid_too,
        scope.only.as_ref(),
    )
    .await?;
    report.candidates = ids.len();
    if ids.is_empty() {
        return Ok(report);
    }
    let Some(path) = db.file_path().await? else {
        anyhow::bail!("the library isn't a file");
    };
    let mut spent = scope.spent;
    let mut failures = 0;
    let mut stop = false;
    // Videos whose lookup failed, and the first error.
    let mut unfetched = 0;
    let mut lookup_error = None;
    for page in ids.chunks(PAGE) {
        if stop {
            break;
        }
        let mut videos = Vec::new();
        let mut looked_up = Vec::new();
        for chunk in page.chunks(50) {
            match descriptions(http, &config.youtube_key, chunk).await {
                Ok(found) => {
                    videos.extend(found);
                    looked_up.extend_from_slice(chunk);
                }
                Err(e) => {
                    warn!("looking up {} description(s): {e:#}", chunk.len());
                    unfetched += chunk.len();
                    lookup_error.get_or_insert(e);
                }
            }
        }
        if looked_up.is_empty() {
            continue;
        }
        let items: Vec<Value> = script(
            &config.python,
            &json!({"mode": "prepare", "db": path, "videos": videos}),
        )
        .await?;
        report.to_read += items.len();
        if dry_run {
            continue;
        }
        // Videos with nothing to ask about (gone and Topic channels' ones
        // included) aren't looked up again.
        let asked: HashSet<&str> = items.iter().filter_map(|i| i["id"].as_str()).collect();
        let silent: Vec<_> = looked_up
            .iter()
            .filter(|id| !asked.contains(id.as_str()))
            .map(|id| ((SOURCE.to_owned(), video_url(id)), 0.0))
            .collect();
        db.add_description_credits(&[], &silent, batch, now).await?;

        let mut answers = serde_json::Map::new();
        let mut costs = HashMap::new();
        for item in &items {
            if spent + RESERVE > scope.budget {
                report
                    .notes
                    .push("the budget is spent; the rest waits".to_owned());
                stop = true;
                break;
            }
            let (Some(id), Some(message)) = (item["id"].as_str(), item["message"].as_str()) else {
                continue;
            };
            match model.ask(message).await {
                Ok(answer) => {
                    failures = 0;
                    spent += answer.cost;
                    report.cost += answer.cost;
                    match answer.credits {
                        Some(credits) => {
                            answers.insert(id.to_owned(), Value::Array(credits));
                            costs.insert(id.to_owned(), answer.cost);
                        }
                        // Paid for and unreadable: don't pay again.
                        None => {
                            let read = ((SOURCE.to_owned(), video_url(id)), answer.cost);
                            db.add_description_credits(&[], &[read], batch, now).await?;
                        }
                    }
                }
                Err(e) => {
                    warn!("asking about {id}: {e:#}");
                    failures += 1;
                    if failures >= 3 {
                        report.notes.push(format!("the model didn't answer: {e}"));
                        stop = true;
                        break;
                    }
                }
            }
        }
        report.read += answers.len();
        if answers.is_empty() {
            continue;
        }
        let reads: Vec<_> = costs
            .iter()
            .map(|(id, cost)| ((SOURCE.to_owned(), video_url(id)), *cost))
            .collect();
        let checked: anyhow::Result<Vec<Row>> = script(
            &config.python,
            &json!({"mode": "check", "db": path, "items": items, "answers": answers}),
        )
        .await;
        let rows = match checked {
            Ok(rows) => rows,
            Err(e) => {
                // The spending still counts.
                db.add_description_credits(&[], &reads, batch, now).await?;
                return Err(e);
            }
        };
        let titles = videos.into_iter().map(|v| (v.id, v.title)).collect();
        let (mut credits, _) = planned(&rows, &titles);
        let names = Names::load(db).await?;
        for c in &mut credits {
            c.artist = names.only(&c.name);
        }
        report.added += db
            .add_description_credits(&credits, &reads, batch, now)
            .await?;
    }
    if let Some(e) = lookup_error {
        report.notes.push(format!(
            "{unfetched} video description(s) couldn't be looked up: {e:#}"
        ));
    }
    Ok(report)
}

/// Held while reading, so an import and the update never pay for the same
/// video twice.
static READING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The library update's step: nothing when it isn't turned on, and a note
/// instead of a failure.
pub async fn nightly_step(
    db: &MusicDb,
    http: &Arc<dyn HttpClient>,
    now: i64,
) -> Option<NightlyReport> {
    let config = Config::from_env()?;
    let _reading = READING.lock().await;
    let result = match OpenRouter::new(config.openrouter_key.clone()) {
        Ok(model) => nightly(db, http, &config, &model, now, false).await,
        Err(e) => Err(e),
    };
    Some(match result {
        Ok(report) => {
            info!(
                "description credits: read {} of {} video(s), {} credit(s), ${:.4}",
                report.read, report.to_read, report.added, report.cost
            );
            report
        }
        Err(e) => {
            warn!("reading description credits failed: {e:#}");
            NightlyReport {
                notes: vec![format!("{e:#}")],
                ..Default::default()
            }
        }
    })
}

/// [`imported`], when descriptions are turned on; returns how many credits it
/// added. A failure is only logged: the next night tries again.
pub async fn imported_step(
    db: &MusicDb,
    http: &Arc<dyn HttpClient>,
    now: i64,
    entries: HashSet<i64>,
) -> u64 {
    let Some(config) = Config::from_env() else {
        return 0;
    };
    let _reading = READING.lock().await;
    let result = match OpenRouter::new(config.openrouter_key.clone()) {
        Ok(model) => imported(db, http, &config, &model, now, entries).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(report) => {
            info!(
                "description credits of an import: read {} of {} video(s), {} credit(s), ${:.4}{}",
                report.read,
                report.to_read,
                report.added,
                report.cost,
                report
                    .notes
                    .iter()
                    .map(|n| format!("; {n}"))
                    .collect::<String>()
            );
            report.added
        }
        Err(e) => {
            warn!("reading an import's description credits failed: {e:#}");
            0
        }
    }
}

#[cfg(test)]
mod tests;
