//! Joining artist accounts on what MusicBrainz lists, and suggesting the
//! rest to a person (docs/artist-page-links.md).
//!
//! An account (a Spotify artist, a YouTube channel, a Discogs page, ...) that
//! MusicBrainz lists under exactly one artist is joined to that artist's
//! entry with a `same_identity` row of origin `mb_page_link`. A page listed
//! under several artists joins nobody, two groups with different MusicBrainz
//! artists are never brought together, and a person's Link or Unlink always
//! wins. Everything else that looks like one artist is only suggested.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use anyhow::Context as _;
use futures::StreamExt as _;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{info, warn};

use crate::musicdb::{
    ArtistRelationRow, DIFFERENT_IDENTITY, MusicDb, PAGE_LINK_ORIGIN, SAME_IDENTITY,
    SoftIdentityProjection, StoredSuggestion,
};
use crate::player::entries::name_key;
use crate::providers::backends::musicbrainz::canonicalize::match_artist_url;
use crate::providers::{FetchProvider, ListedArtist};

use super::dedup::DedupConfig;

type Pair = (String, String);

/// `MUSICLIB_ARTIST_PAGE_LINKS=on` lets imports and the nightly update make
/// page joins. Off by default: the first run is made by hand, after its dry
/// run has been read.
pub const ENABLE_ENV: &str = "MUSICLIB_ARTIST_PAGE_LINKS";

pub fn automatic_joins_enabled() -> bool {
    std::env::var(ENABLE_ENV).is_ok_and(|v| v.eq_ignore_ascii_case("on"))
}

/// Pages asked about at once.
const CONCURRENCY: usize = 8;

/// Relations that are about an artist rather than the artist's own account.
const NOT_OWN_PAGE: [&str; 6] = [
    "fanpage",
    "interview",
    "biography",
    "discography",
    "review",
    "online community",
];

/// MusicBrainz's special-purpose artists, which stand for nobody.
const SPECIAL_ARTISTS: [&str; 6] = [
    "89ad4ac3-39f7-470e-963a-56509c546377", // Various Artists
    "125ec42a-7229-4250-afc5-e057484327fe", // [unknown]
    "f731ccc4-e22a-43af-a747-64213329e088", // [anonymous]
    "9be7f096-97ec-4615-8957-8d40b5dcbc41", // [traditional]
    "eec63d3c-3b81-4ad4-b1e4-7c147d4d2b61", // [no artist]
    "33cf029c-63b0-41a0-9855-be2a3665fb3b", // [data]
];

/// A share of the page joins that, turned off at once, means MusicBrainz's
/// answers are wrong rather than its links.
const RETRACTION_LIMIT: (usize, usize) = (20, 10);

/// The stored record of one page join (`entry_relation.extra`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PageLink {
    /// The MusicBrainz artist, and its name there.
    pub mb_artist: String,
    pub mb_name: String,
    /// The account MusicBrainz lists under it.
    pub page: String,
    pub page_source: String,
    /// The relation MusicBrainz states.
    pub relation: String,
    /// The run that made it, as Unix seconds.
    pub batch: i64,
    /// Why it is off: `musicbrainz` (no longer listed, joined again if it
    /// returns) or `undone` (by hand, never joined again).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retracted: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Join {
    /// The entry holding the MusicBrainz artist, and the one holding the page.
    pub artist_entry: i64,
    pub page_entry: i64,
    #[serde(flatten)]
    pub link: PageLink,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    /// Joins made, or that would be on a dry run.
    pub joins: Vec<Join>,
    /// Page joins turned off because MusicBrainz no longer lists the page.
    pub retracted: Vec<Join>,
    /// Pages MusicBrainz lists under several artists.
    pub shared_pages: usize,
    /// How many suggestions are stored (a full run).
    pub suggestions: usize,
    pub suggestions_by_kind: BTreeMap<String, usize>,
    /// Pages asked about, and those the lookup failed for.
    pub pages: usize,
    pub failed_lookups: usize,
}

pub struct Options {
    /// Only the accounts of these entries' artists (an import's new and
    /// changed ones). `None` also turns off joins MusicBrainz no longer
    /// backs and refreshes the suggestions.
    pub scope: Option<HashSet<i64>>,
    /// Make and turn off joins. Without it nothing about joins is written.
    pub apply: bool,
    /// Store the suggestions (full runs only).
    pub suggest: bool,
}

/// Why two groups must not be joined.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Barred {
    /// A person, or a declared barrier, said they differ: not even suggested.
    Apart,
    /// A join between them was removed before: a person may remake it.
    Removed,
}

/// The library's artists as identity groups.
pub struct ArtistGraph {
    pub projection: SoftIdentityProjection,
    /// Group (canonical entry id) to its accounts.
    pub accounts: BTreeMap<i64, Vec<(Pair, i64)>>,
    group_of_pair: HashMap<Pair, i64>,
    barred: HashMap<(i64, i64), Barred>,
    pub relations: Vec<ArtistRelationRow>,
}

fn ordered(a: i64, b: i64) -> (i64, i64) {
    (a.min(b), a.max(b))
}

/// The MusicBrainz artist URL of an account that is one.
pub fn mb_artist(pair: &Pair) -> Option<&str> {
    (pair.0 == "musicbrainz" && match_artist_url(&pair.1).is_some()).then_some(pair.1.as_str())
}

/// MusicBrainz's `[dialogue]`, `[unknown]` and the like.
fn is_placeholder(name: &str) -> bool {
    name.starts_with('[') && name.ends_with(']')
}

fn is_special(artist: &ListedArtist) -> bool {
    is_placeholder(&artist.name)
        || match_artist_url(&artist.url).is_some_and(|id| SPECIAL_ARTISTS.contains(&id))
}

impl ArtistGraph {
    pub async fn load(db: &MusicDb, providers: &[Arc<dyn FetchProvider>]) -> anyhow::Result<Self> {
        let projection = db.soft_identity_projection_for_display().await?;
        let mut accounts: BTreeMap<i64, Vec<(Pair, i64)>> = BTreeMap::new();
        let mut group_of_pair = HashMap::new();
        let mut group_of_entry = HashMap::new();
        for p in db.artist_pairs().await? {
            let group = projection.component_of(p.entry_id).unwrap_or(p.entry_id);
            let pair = (p.source, p.identifier);
            group_of_pair.insert(pair.clone(), group);
            group_of_entry.insert(p.entry_id, group);
            accounts.entry(group).or_default().push((pair, p.entry_id));
        }
        let relations = db.artist_relation_rows().await?;
        let mut barred: HashMap<(i64, i64), Barred> = HashMap::new();
        let mut bar = |a: i64, b: i64, why: Barred| {
            if a != b {
                let kept = barred.entry(ordered(a, b)).or_insert(why);
                *kept = (*kept).min(why);
            }
        };
        let group = |entry: i64| projection.component_of(entry).unwrap_or(entry);
        for &(a, b) in projection.cannot_pairs() {
            bar(a, b, Barred::Apart);
        }
        for r in &relations {
            let (a, b) = (group(r.entry_a), group(r.entry_b));
            if r.kind == DIFFERENT_IDENTITY {
                if r.enabled {
                    bar(a, b, Barred::Apart);
                }
            } else if !r.enabled && !musicbrainz_dropped(r) {
                bar(a, b, Barred::Removed);
            }
        }
        // A person's last word on a pair of entries.
        let mut judged = BTreeMap::new();
        for (a, b, judgment) in db.manual_judgments().await? {
            judged.insert(ordered(a, b), judgment);
        }
        for ((a, b), judgment) in judged {
            match judgment.as_str() {
                DIFFERENT_IDENTITY => bar(group(a), group(b), Barred::Apart),
                "unsure" => bar(group(a), group(b), Barred::Removed),
                _ => {}
            }
        }
        // Declared barriers: two anchors of one barrier group stay apart.
        let (anchors, _) = DedupConfig::load(db).await?.compile(providers).await;
        let mut anchored: HashMap<usize, Vec<(String, i64)>> = HashMap::new();
        for (pair, (barrier, anchor)) in anchors {
            if let Some(&g) = group_of_pair.get(&pair) {
                anchored.entry(barrier).or_default().push((anchor, g));
            }
        }
        for sides in anchored.values() {
            for (x, a) in sides {
                for (y, b) in sides {
                    if x != y {
                        bar(*a, *b, Barred::Apart);
                    }
                }
            }
        }
        Ok(Self {
            projection,
            accounts,
            group_of_pair,
            barred,
            relations,
        })
    }

    pub fn group_of(&self, pair: &Pair) -> Option<i64> {
        self.group_of_pair.get(pair).copied()
    }

    pub fn barred(&self, a: i64, b: i64) -> Option<Barred> {
        self.barred.get(&ordered(a, b)).copied()
    }

    /// The account that stands for a group in the suggestion store: a
    /// database ID before an account, an account before a bare link.
    pub fn representative(&self, group: i64) -> Option<&(Pair, i64)> {
        self.accounts.get(&group)?.iter().min_by_key(|(pair, _)| {
            (
                mb_artist(pair).is_none(),
                pair.0 == "unknown_url",
                pair.clone(),
            )
        })
    }

    fn own_artists(&self, group: i64) -> BTreeSet<String> {
        self.accounts
            .get(&group)
            .into_iter()
            .flatten()
            .filter_map(|(pair, _)| mb_artist(pair).map(str::to_owned))
            .collect()
    }
}

fn musicbrainz_dropped(r: &ArtistRelationRow) -> bool {
    r.origin == PAGE_LINK_ORIGIN
        && page_link(r).is_some_and(|l| l.retracted.as_deref() == Some("musicbrainz"))
}

fn page_link(r: &ArtistRelationRow) -> Option<PageLink> {
    serde_json::from_str(r.extra.as_deref()?).ok()
}

/// A page of the library and the artists MusicBrainz lists it under.
#[derive(Clone, Debug)]
struct Page {
    pair: Pair,
    entry: i64,
    artists: Vec<ListedArtist>,
}

impl Page {
    fn distinct_artists(&self) -> BTreeMap<&str, &str> {
        self.artists
            .iter()
            .map(|a| (a.url.as_str(), a.name.as_str()))
            .collect()
    }

    /// The relation under which `artist` has this page as its own.
    fn own_relation(&self, artist: &str) -> Option<&str> {
        self.artists
            .iter()
            .filter(|a| a.url == artist)
            .map(|a| a.relation.as_str())
            .find(|r| !NOT_OWN_PAGE.contains(r))
    }
}

/// MusicBrainz answers a page lookup with artist IDs only: names them as the
/// library's own entries for them do.
async fn name_artists(db: &MusicDb, graph: &ArtistGraph, pages: &mut [Page]) -> anyhow::Result<()> {
    let listed: HashSet<&str> = pages
        .iter()
        .flat_map(|p| p.artists.iter().map(|a| a.url.as_str()))
        .collect();
    let accounts: Vec<Pair> = graph
        .accounts
        .values()
        .flatten()
        .filter(|(p, _)| mb_artist(p).is_some_and(|a| listed.contains(a)))
        .map(|(p, _)| p.clone())
        .collect();
    let mut names: HashMap<String, String> = HashMap::new();
    for (pair, name) in db.names_of_pairs(&accounts).await? {
        names.entry(pair.1).or_insert(name);
    }
    for artist in pages.iter_mut().flat_map(|p| &mut p.artists) {
        if artist.name.is_empty()
            && let Some(name) = names.get(&artist.url)
        {
            artist.name.clone_from(name);
        }
    }
    Ok(())
}

/// Asks every provider about one page; `None` if none can say.
async fn listed_under(
    providers: &[Arc<dyn FetchProvider>],
    url: &str,
) -> anyhow::Result<Option<Vec<ListedArtist>>> {
    for provider in providers {
        if let Some(mut artists) = provider.page_artists(url).await? {
            artists.retain(|a| !is_special(a));
            return Ok(Some(artists));
        }
    }
    Ok(None)
}

/// The pages of `wanted`, and how many lookups failed. `None` when there is
/// nobody to ask.
async fn look_up(
    providers: &[Arc<dyn FetchProvider>],
    wanted: Vec<(Pair, i64)>,
) -> anyhow::Result<Option<(Vec<Page>, usize)>> {
    let mut answers = futures::stream::iter(wanted)
        .map(|(pair, entry)| async move {
            let found = listed_under(providers, &pair.1).await;
            (pair, entry, found)
        })
        .buffered(CONCURRENCY);
    let (mut pages, mut failed) = (Vec::new(), 0);
    while let Some((pair, entry, found)) = answers.next().await {
        match found {
            Ok(Some(artists)) => pages.push(Page {
                pair,
                entry,
                artists,
            }),
            Ok(None) => return Ok(None),
            Err(e) => {
                failed += 1;
                if failed <= 5 {
                    warn!("asking MusicBrainz about {}: {e:#}", pair.1);
                }
                // The server is down: asking the rest is no use.
                if failed >= 50 && pages.is_empty() {
                    return Err(e.context("MusicBrainz lookups keep failing"));
                }
            }
        }
    }
    Ok(Some((pages, failed)))
}

fn is_page(pair: &Pair) -> bool {
    pair.0 != "musicbrainz" && pair.0 != "local" && pair.1.starts_with("http")
}

struct Cluster {
    parent: HashMap<i64, i64>,
    members: HashMap<i64, Vec<i64>>,
    artists: HashMap<i64, BTreeSet<String>>,
}

impl Cluster {
    fn root(&mut self, mut id: i64) -> i64 {
        while let Some(&up) = self.parent.get(&id) {
            id = up;
        }
        id
    }

    /// Puts `a` and `b` together unless that brings two MusicBrainz artists,
    /// or two groups kept apart, into one.
    fn join(
        &mut self,
        graph: &ArtistGraph,
        artists: &HashMap<i64, BTreeSet<String>>,
        a: i64,
        b: i64,
    ) -> bool {
        let (ra, rb) = (self.root(a), self.root(b));
        if ra == rb {
            return true;
        }
        let side = |cluster: &Cluster, root: i64| {
            (
                cluster.members.get(&root).cloned().unwrap_or(vec![root]),
                cluster
                    .artists
                    .get(&root)
                    .or_else(|| artists.get(&root))
                    .cloned()
                    .unwrap_or_default(),
            )
        };
        let (mut members, mut names) = side(self, ra);
        let (others, other_names) = side(self, rb);
        names.extend(other_names);
        if names.len() > 1
            || members
                .iter()
                .any(|&x| others.iter().any(|&y| graph.barred(x, y).is_some()))
        {
            return false;
        }
        members.extend(others);
        self.parent.insert(rb, ra);
        self.members.insert(ra, members);
        self.artists.insert(ra, names);
        true
    }
}

/// A join a person is asked about, between two groups.
struct Doubt {
    a: i64,
    b: i64,
    kind: &'static str,
    evidence: serde_json::Value,
}

/// Finds, and with `apply` makes, the page joins; on a full run also turns
/// off those MusicBrainz no longer backs and refreshes the suggestions.
pub async fn run(
    db: &MusicDb,
    providers: &[Arc<dyn FetchProvider>],
    opts: &Options,
    now: i64,
) -> anyhow::Result<Report> {
    let graph = ArtistGraph::load(db, providers).await?;
    let in_scope = |group: i64| match &opts.scope {
        None => true,
        Some(ids) => graph
            .accounts
            .get(&group)
            .is_some_and(|a| a.iter().any(|(_, entry)| ids.contains(entry))),
    };
    let mut wanted: Vec<(Pair, i64)> = graph
        .accounts
        .iter()
        .filter(|&(&group, _)| in_scope(group))
        .flat_map(|(_, accounts)| accounts.iter().filter(|(p, _)| is_page(p)).cloned())
        .collect();
    wanted.sort();
    let mut report = Report {
        pages: wanted.len(),
        ..Default::default()
    };
    let Some((mut pages, mut failed)) = look_up(providers, wanted).await? else {
        info!("artist page links: no local MusicBrainz server and URL mirror, skipped");
        report.pages = 0;
        if opts.scope.is_none() && opts.suggest {
            suggest(db, &graph, Vec::new(), now, &mut report).await?;
        }
        return Ok(report);
    };
    // An artist a scoped run would join to is judged on all its pages too.
    if opts.scope.is_some() {
        let asked: HashSet<Pair> = pages.iter().map(|p| p.pair.clone()).collect();
        let listed: HashSet<&str> = pages
            .iter()
            .flat_map(|p| p.artists.iter().map(|a| a.url.as_str()))
            .collect();
        let more: Vec<(Pair, i64)> = graph
            .accounts
            .values()
            .filter(|accounts| {
                accounts
                    .iter()
                    .any(|(p, _)| mb_artist(p).is_some_and(|a| listed.contains(a)))
            })
            .flatten()
            .filter(|(p, _)| is_page(p) && !asked.contains(p))
            .cloned()
            .collect();
        if let Some((found, lost)) = look_up(providers, more).await? {
            pages.extend(found);
            failed += lost;
        }
    }
    report.failed_lookups = failed;
    name_artists(db, &graph, &mut pages).await?;

    // Which MusicBrainz artists each group is: its own entries for them, and
    // those its pages are listed under.
    let mut home: HashMap<&str, i64> = HashMap::new();
    let mut artists: HashMap<i64, BTreeSet<String>> = HashMap::new();
    for &group in graph.accounts.keys() {
        let own = graph.own_artists(group);
        if !own.is_empty() {
            artists.insert(group, own);
        }
    }
    for (&group, accounts) in &graph.accounts {
        for (pair, _) in accounts {
            if let Some(artist) = mb_artist(pair) {
                home.insert(artist, group);
            }
        }
    }
    for page in &pages {
        let listed = page.distinct_artists();
        if listed.len() == 1 {
            let group = graph.group_of(&page.pair).expect("a page of a group");
            artists
                .entry(group)
                .or_default()
                .extend(listed.keys().map(|a| a.to_string()));
        }
    }

    // A bare link with no name joins nothing anyone would see.
    let named: HashSet<i64> = db
        .artist_account_names()
        .await?
        .iter()
        .filter_map(|(pair, _)| graph.group_of(pair))
        .collect();

    let mut cluster = Cluster {
        parent: HashMap::new(),
        members: HashMap::new(),
        artists: HashMap::new(),
    };
    let mut doubts: Vec<Doubt> = Vec::new();
    for page in &pages {
        let group = graph.group_of(&page.pair).expect("a page of a group");
        let listed = page.distinct_artists();
        if listed.len() > 1 {
            report.shared_pages += 1;
            // A group that already is an artist is not offered another.
            if artists.contains_key(&group) {
                continue;
            }
            let names: Vec<&str> = listed
                .iter()
                .map(|(&url, &name)| if name.is_empty() { url } else { name })
                .collect();
            for artist in listed.keys() {
                if let Some(&other) = home.get(artist)
                    && other != group
                    && graph.barred(group, other) != Some(Barred::Apart)
                {
                    doubts.push(Doubt {
                        a: other,
                        b: group,
                        kind: "shared_page",
                        evidence: json!({ "page": page.pair.1, "artists": names }),
                    });
                }
            }
            continue;
        }
        let Some((&artist, &name)) = listed.iter().next() else {
            continue;
        };
        let Some(&other) = home.get(artist) else {
            continue;
        };
        if other == group || !named.contains(&group) || is_placeholder(name) {
            continue;
        }
        let barred = graph.barred(group, other);
        if barred == Some(Barred::Apart) {
            continue;
        }
        let mut doubt = |kind| {
            doubts.push(Doubt {
                a: other,
                b: group,
                kind,
                evidence: json!({ "page": page.pair.1, "mb_name": name, "mb_artist": artist }),
            })
        };
        let Some(relation) = page.own_relation(artist) else {
            doubt("weak_relation");
            continue;
        };
        if barred == Some(Barred::Removed) {
            doubt("removed_link");
            continue;
        }
        if !cluster.join(&graph, &artists, other, group) {
            doubt("two_artists");
            continue;
        }
        let artist_entry = graph.accounts[&other]
            .iter()
            .find(|(p, _)| mb_artist(p) == Some(artist))
            .expect("the artist's account")
            .1;
        report.joins.push(Join {
            artist_entry,
            page_entry: page.entry,
            link: PageLink {
                mb_artist: artist.to_owned(),
                mb_name: name.to_owned(),
                page: page.pair.1.clone(),
                page_source: page.pair.0.clone(),
                relation: relation.to_owned(),
                batch: now,
                retracted: None,
            },
        });
    }
    // One join per pair of groups: the other pages only repeat it.
    let mut seen = HashSet::new();
    report
        .joins
        .retain(|j| seen.insert((j.artist_entry, graph.projection.component_of(j.page_entry))));

    if opts.apply {
        for join in &report.joins {
            db.add_page_link(
                join.artist_entry,
                join.page_entry,
                &serde_json::to_string(&join.link)?,
            )
            .await?;
        }
    }
    if opts.scope.is_none() {
        retract(db, providers, &graph, opts.apply, &mut report).await?;
        if opts.suggest {
            // With the joins made, what they cover needs no asking.
            let graph = if opts.apply {
                ArtistGraph::load(db, providers).await?
            } else {
                graph
            };
            suggest(db, &graph, doubts, now, &mut report).await?;
        }
    }
    info!(
        "artist page links: {} page(s), {} join(s){}, {} turned off, {} shared page(s), {} suggestion(s)",
        report.pages,
        report.joins.len(),
        if opts.apply { "" } else { " (dry run)" },
        report.retracted.len(),
        report.shared_pages,
        report.suggestions,
    );
    Ok(report)
}

/// Turns off page joins whose page MusicBrainz now lists under another
/// artist, several, or none. A failed lookup turns off nothing.
async fn retract(
    db: &MusicDb,
    providers: &[Arc<dyn FetchProvider>],
    graph: &ArtistGraph,
    apply: bool,
    report: &mut Report,
) -> anyhow::Result<()> {
    let mine: Vec<(&ArtistRelationRow, PageLink)> = graph
        .relations
        .iter()
        .filter(|r| r.enabled && r.kind == SAME_IDENTITY && r.origin == PAGE_LINK_ORIGIN)
        .filter_map(|r| page_link(r).map(|l| (r, l)))
        .collect();
    let mut off = Vec::new();
    for (row, link) in &mine {
        let found = match listed_under(providers, &link.page).await {
            Ok(Some(found)) => found,
            Ok(None) => return Ok(()),
            Err(e) => {
                warn!("asking MusicBrainz about {}: {e:#}", link.page);
                continue;
            }
        };
        let listed: BTreeSet<&str> = found.iter().map(|a| a.url.as_str()).collect();
        if listed.len() == 1 && listed.contains(link.mb_artist.as_str()) {
            continue;
        }
        if listed.len() == 1 {
            // MusicBrainz may have merged the artist into another.
            let mut merged = None;
            for provider in providers {
                merged = merged.or(provider.current_artist(&link.mb_artist).await?);
            }
            if merged.is_some_and(|m| listed.contains(m.as_str())) {
                continue;
            }
        }
        off.push((*row, link.clone()));
    }
    let (count, percent) = RETRACTION_LIMIT;
    if off.len() > count && off.len() * 100 > mine.len() * percent {
        warn!(
            "artist page links: MusicBrainz no longer lists {} of {} joined pages; turning off none",
            off.len(),
            mine.len()
        );
        return Ok(());
    }
    for (row, mut link) in off {
        link.retracted = Some("musicbrainz".into());
        if apply {
            db.set_page_link(
                row.entry_a,
                row.entry_b,
                false,
                &serde_json::to_string(&link)?,
            )
            .await?;
        }
        report.retracted.push(Join {
            artist_entry: row.entry_a,
            page_entry: row.entry_b,
            link,
        });
    }
    Ok(())
}

/// The names a group goes by, as keys two groups can be matched on.
fn name_keys(name: &str) -> Vec<String> {
    let mut keys = vec![name_key(name)];
    // `Family Given` and `Given Family`.
    let words: Vec<&str> = name.split_whitespace().collect();
    if words.len() == 2 && name.is_ascii() {
        keys.push(name_key(&format!("{} {}", words[1], words[0])));
    }
    keys.retain(|k| k.chars().count() >= 2);
    keys
}

/// Groups sharing more than this many others' name say nothing by it.
const COMMON_NAME: usize = 30;

/// Recordings of one title this close in length are one song.
const SAME_LENGTH_MS: i64 = 3_000;

#[derive(Default)]
struct Songs {
    /// Song groups of the library.
    groups: HashSet<i64>,
    /// Title key to the lengths it was seen with, and a title to show.
    titles: HashMap<String, (Vec<i64>, String)>,
    /// Track accounts crediting the group.
    tracks: HashSet<Pair>,
}

impl Songs {
    /// Titles of `self` that are songs of `other` too.
    fn shared(&self, other: &Songs, mine: &[(i64, String, Option<i64>, String)]) -> Vec<String> {
        let mut out: BTreeMap<i64, String> = BTreeMap::new();
        for (group, key, length, title) in mine {
            let by_title = other.titles.get(key).is_some_and(|(lengths, _)| {
                length.is_some_and(|l| lengths.iter().any(|o| (o - l).abs() <= SAME_LENGTH_MS))
            });
            if other.groups.contains(group) || by_title {
                out.entry(*group).or_insert_with(|| title.clone());
            }
        }
        out.into_values().collect()
    }
}

/// Accounts of two different MusicBrainz artists that something links: the
/// importer keeps them in two entries, so a person is asked.
async fn linked_apart(db: &MusicDb, graph: &ArtistGraph) -> anyhow::Result<Vec<Doubt>> {
    let mut out = Vec::new();
    for (x, y) in db.links_across_artists().await? {
        let (Some(a), Some(b)) = (graph.group_of(&x), graph.group_of(&y)) else {
            continue;
        };
        let (mine, theirs) = (graph.own_artists(a), graph.own_artists(b));
        if a == b
            || mine.is_empty()
            || theirs.is_empty()
            || !mine.is_disjoint(&theirs)
            || graph.barred(a, b) == Some(Barred::Apart)
        {
            continue;
        }
        let page = if mb_artist(&y).is_some() { x } else { y };
        out.push(Doubt {
            a,
            b,
            kind: "linked_artists",
            evidence: json!({ "page": page.1 }),
        });
    }
    Ok(out)
}

/// Stores what a person might join: the doubtful MusicBrainz cases, and
/// groups that go by one name and share a song.
async fn suggest(
    db: &MusicDb,
    graph: &ArtistGraph,
    doubts: Vec<Doubt>,
    now: i64,
    report: &mut Report,
) -> anyhow::Result<()> {
    // First, so that what a MusicBrainz listing says of the same two wins.
    let mut doubts = doubts;
    doubts.splice(0..0, linked_apart(db, graph).await?);
    let mut by_name: HashMap<String, BTreeSet<i64>> = HashMap::new();
    let mut placeholders = HashSet::new();
    let mut shown_name: HashMap<(i64, String), String> = HashMap::new();
    for (pair, name) in db.artist_account_names().await? {
        let Some(group) = graph.group_of(&pair) else {
            continue;
        };
        if mb_artist(&pair).is_some() && is_placeholder(&name) {
            placeholders.insert(group);
        }
        for key in name_keys(&name) {
            shown_name
                .entry((group, key.clone()))
                .or_insert_with(|| name.clone());
            by_name.entry(key).or_default().insert(group);
        }
    }
    let mut candidates: BTreeMap<(i64, i64), String> = BTreeMap::new();
    let mut keys: Vec<&String> = by_name.keys().collect();
    keys.sort();
    for key in keys {
        let groups = &by_name[key];
        if groups.len() < 2 || groups.len() > COMMON_NAME {
            continue;
        }
        for &a in groups {
            for &b in groups.range(a + 1..) {
                if graph.barred(a, b) != Some(Barred::Apart)
                    && !placeholders.contains(&a)
                    && !placeholders.contains(&b)
                {
                    candidates.entry((a, b)).or_insert_with(|| key.clone());
                }
            }
        }
    }

    let wanted: HashSet<i64> = candidates
        .keys()
        .flat_map(|&(a, b)| [a, b])
        .chain(doubts.iter().flat_map(|d| [d.a, d.b]))
        .collect();
    let group_of_entry: HashMap<i64, i64> = graph
        .accounts
        .iter()
        .flat_map(|(&g, accounts)| accounts.iter().map(move |(_, e)| (*e, g)))
        .collect();
    let credits = db.artist_credits().await?;
    let tracks: Vec<Pair> = credits
        .iter()
        .filter(|c| {
            group_of_entry
                .get(&c.artist_entry)
                .is_some_and(|g| wanted.contains(g))
        })
        .map(|c| c.track.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut titles: HashMap<Pair, Vec<String>> = HashMap::new();
    for (pair, name) in db.names_of_pairs(&tracks).await? {
        titles.entry(pair).or_default().push(name);
    }
    let mut songs: HashMap<i64, Songs> = HashMap::new();
    type Mine = Vec<(i64, String, Option<i64>, String)>;
    let mut listed: HashMap<i64, Mine> = HashMap::new();
    // The groups credited side by side on some track account.
    let mut on_track: HashMap<&Pair, BTreeSet<i64>> = HashMap::new();
    for credit in &credits {
        let Some(&group) = group_of_entry.get(&credit.artist_entry) else {
            continue;
        };
        if !wanted.contains(&group) {
            continue;
        }
        on_track.entry(&credit.track).or_default().insert(group);
        let song = graph
            .projection
            .component_of(credit.track_entry)
            .unwrap_or(credit.track_entry);
        let mine = songs.entry(group).or_default();
        mine.groups.insert(song);
        mine.tracks.insert(credit.track.clone());
        for title in titles.get(&credit.track).into_iter().flatten() {
            let key = name_key(title);
            if key.is_empty() {
                continue;
            }
            let found = mine
                .titles
                .entry(key.clone())
                .or_insert_with(|| (Vec::new(), title.clone()));
            found.0.extend(credit.duration_ms);
            listed
                .entry(group)
                .or_default()
                .push((song, key, credit.duration_ms, title.clone()));
        }
    }
    let side_by_side: HashSet<(i64, i64)> = on_track
        .values()
        .flat_map(|groups| {
            groups
                .iter()
                .flat_map(|&a| groups.range(a + 1..).map(move |&b| (a, b)))
        })
        .collect();

    let mut out: BTreeMap<(i64, i64), (&str, f64, serde_json::Value)> = BTreeMap::new();
    let empty = Songs::default();
    let shared = |a: i64, b: i64| -> Vec<String> {
        let (x, y) = (
            songs.get(&a).unwrap_or(&empty),
            songs.get(&b).unwrap_or(&empty),
        );
        let (from, to) = if x.groups.len() <= y.groups.len() {
            (a, y)
        } else {
            (b, x)
        };
        listed.get(&from).map_or_else(Vec::new, |mine| {
            songs.get(&from).unwrap_or(&empty).shared(to, mine)
        })
    };
    let fraction = |a: i64, b: i64, n: usize| {
        let count = |g: i64| songs.get(&g).map_or(0, |s| s.groups.len());
        n as f64 / count(a).min(count(b)).max(1) as f64
    };
    for doubt in doubts {
        let (a, b) = ordered(doubt.a, doubt.b);
        // A page nothing is credited to is nothing to decide about.
        if !songs.contains_key(&a) && !songs.contains_key(&b) {
            continue;
        }
        let common = shared(a, b);
        let mut evidence = doubt.evidence;
        evidence["shared"] = json!(common.len());
        evidence["examples"] = json!(common.iter().take(5).collect::<Vec<_>>());
        out.insert((a, b), (doubt.kind, fraction(a, b, common.len()), evidence));
    }
    for (&(a, b), key) in &candidates {
        if out.contains_key(&(a, b)) || side_by_side.contains(&(a, b)) {
            continue;
        }
        let (x, y) = (graph.own_artists(a), graph.own_artists(b));
        // MusicBrainz knows them as two.
        if !x.is_empty() && !y.is_empty() && x.is_disjoint(&y) {
            continue;
        }
        let common = shared(a, b);
        if common.is_empty() {
            continue;
        }
        let score = fraction(a, b, common.len());
        out.insert(
            (a, b),
            (
                "name_and_song",
                score,
                json!({
                    "name": shown_name.get(&(a, key.clone())),
                    "shared": common.len(),
                    "examples": common.iter().take(5).collect::<Vec<_>>(),
                }),
            ),
        );
    }
    let stored: Vec<StoredSuggestion> = out
        .into_iter()
        .filter_map(|((a, b), (kind, score, evidence))| {
            let (a, _) = graph.representative(a)?.clone();
            let (b, _) = graph.representative(b)?.clone();
            let (a, b) = if a <= b { (a, b) } else { (b, a) };
            Some(StoredSuggestion {
                a,
                b,
                kind: kind.to_owned(),
                score,
                evidence: evidence.to_string(),
                skipped_at: None,
            })
        })
        .collect();
    for s in &stored {
        *report
            .suggestions_by_kind
            .entry(s.kind.clone())
            .or_default() += 1;
    }
    report.suggestions = stored.len();
    db.replace_artist_suggestions(&stored, now)
        .await
        .context("storing artist suggestions")?;
    Ok(())
}

/// A suggestion that still stands: its two sides are neither joined nor
/// kept apart.
pub struct OpenSuggestion {
    pub stored: StoredSuggestion,
    /// The entries of the two accounts, and their groups.
    pub entries: (i64, i64),
    pub groups: (i64, i64),
}

/// Reads only around the suggested entries, so that a page can ask.
pub async fn open_suggestions(db: &MusicDb) -> anyhow::Result<Vec<OpenSuggestion>> {
    open_among(db, db.artist_suggestions().await?).await
}

/// Those of `stored` that still stand.
pub async fn open_among(
    db: &MusicDb,
    stored: Vec<StoredSuggestion>,
) -> anyhow::Result<Vec<OpenSuggestion>> {
    if stored.is_empty() {
        return Ok(Vec::new());
    }
    let pairs: Vec<Pair> = stored
        .iter()
        .flat_map(|s| [s.a.clone(), s.b.clone()])
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let entries = db.entry_ids_by_pairs(&pairs).await?;
    let ids: Vec<i64> = entries.values().copied().collect();
    let (projection, _) = db.display_projections_around(&ids).await?;
    let group = |e: i64| projection.component_of(e).unwrap_or(e);
    let mut apart: HashSet<(i64, i64)> = projection
        .cannot_pairs()
        .iter()
        .map(|&(a, b)| ordered(group(a), group(b)))
        .collect();
    let mut judged = BTreeMap::new();
    for (a, b, judgment) in db.manual_judgments().await? {
        judged.insert(ordered(a, b), judgment);
    }
    apart.extend(
        judged
            .into_iter()
            .filter(|(_, judgment)| judgment == DIFFERENT_IDENTITY)
            .map(|((a, b), _)| ordered(group(a), group(b))),
    );
    let mut seen = HashSet::new();
    Ok(stored
        .into_iter()
        .filter_map(|s| {
            let (a, b) = (*entries.get(&s.a)?, *entries.get(&s.b)?);
            let groups = (group(a), group(b));
            let key = ordered(groups.0, groups.1);
            (groups.0 != groups.1 && !apart.contains(&key) && seen.insert(key)).then_some(
                OpenSuggestion {
                    stored: s,
                    entries: (a, b),
                    groups,
                },
            )
        })
        .collect())
}

/// Turns off the page joins of one run, or all of them, for good: they are
/// not made again. Returns them.
pub async fn undo(db: &MusicDb, batch: Option<i64>, apply: bool) -> anyhow::Result<Vec<Join>> {
    let mut out = Vec::new();
    for row in db.artist_relation_rows().await? {
        if row.origin != PAGE_LINK_ORIGIN || row.kind != SAME_IDENTITY || !row.enabled {
            continue;
        }
        let Some(mut link) = page_link(&row) else {
            continue;
        };
        if batch.is_some_and(|b| b != link.batch) {
            continue;
        }
        link.retracted = Some("undone".into());
        if apply {
            db.set_page_link(
                row.entry_a,
                row.entry_b,
                false,
                &serde_json::to_string(&link)?,
            )
            .await?;
        }
        out.push(Join {
            artist_entry: row.entry_a,
            page_entry: row.entry_b,
            link,
        });
    }
    Ok(out)
}

/// The page joins in force.
pub async fn list(db: &MusicDb) -> anyhow::Result<Vec<Join>> {
    Ok(db
        .artist_relation_rows()
        .await?
        .iter()
        .filter(|r| r.enabled && r.kind == SAME_IDENTITY && r.origin == PAGE_LINK_ORIGIN)
        .filter_map(|r| {
            page_link(r).map(|link| Join {
                artist_entry: r.entry_a,
                page_entry: r.entry_b,
                link,
            })
        })
        .collect())
}

/// The URL MusicBrainz has the artist under now, after any merge there; the
/// one given if nobody can say.
pub async fn current_artist(providers: &[Arc<dyn FetchProvider>], url: &str) -> String {
    let mut now = None;
    for provider in providers {
        match provider.current_artist(url).await {
            Ok(found) => now = now.or(found),
            Err(e) => warn!("looking up {url}: {e:#}"),
        }
    }
    now.unwrap_or_else(|| url.to_owned())
}

/// The MusicBrainz-artist links of a flush that go through a page listed
/// under two or more artists, as `(pair, pair)` in both directions. Those
/// links are stored like any other but join no entries: a shared page is no
/// sign that two artists are one.
pub async fn shared_page_links(
    db: &MusicDb,
    providers: &[Arc<dyn FetchProvider>],
    links: impl Iterator<Item = (&Pair, &Pair)>,
) -> anyhow::Result<HashSet<(Pair, Pair)>> {
    // (artist, page) of the links that join a page to a MusicBrainz artist.
    let attributions: Vec<(&Pair, &Pair)> = links
        .filter_map(|(a, b)| match (mb_artist(a), mb_artist(b)) {
            (Some(_), None) => Some((a, b)),
            (None, Some(_)) => Some((b, a)),
            _ => None,
        })
        .collect();
    if attributions.is_empty() {
        return Ok(HashSet::new());
    }
    let pages: Vec<Pair> = attributions
        .iter()
        .map(|&(_, page)| page.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut listed: HashMap<Pair, BTreeSet<String>> = HashMap::new();
    for &(artist, page) in &attributions {
        listed
            .entry(page.clone())
            .or_default()
            .insert(artist.1.clone());
    }
    for (page, other) in db.linked_pairs(&pages).await? {
        if let Some(artist) = mb_artist(&other) {
            listed.entry(page).or_default().insert(artist.to_owned());
        }
    }
    let mut shared = HashSet::new();
    for (page, artists) in listed {
        if artists.len() < 2 {
            continue;
        }
        // One artist under a retired ID and its current one is not two.
        let mut current = BTreeSet::new();
        for artist in &artists {
            current.insert(current_artist(providers, artist).await);
        }
        if current.len() < 2 {
            continue;
        }
        info!(
            "{} is listed under {} MusicBrainz artists: not joining them through it",
            page.1,
            current.len()
        );
        for artist in artists {
            let artist: Pair = ("musicbrainz".into(), artist);
            shared.insert((artist.clone(), page.clone()));
            shared.insert((page.clone(), artist));
        }
    }
    Ok(shared)
}

#[cfg(test)]
mod tests;
