//! What a database page (`providers::is_info_only`) may join
//! (docs/VOCADB.md, "Joining rules").
//!
//! A page is a database's statement about a song or an artist, not another
//! upload: it adds credits and information, and never joins two songs or
//! artists of the library. It attaches to at most one of them. This is
//! enforced where links are made: the flush ([`join_pages`]) and soft-dedup
//! (`softmatch`). The matcher's scores are not touched; a refused join is kept
//! as a suggestion for a person.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, LazyLock},
};

use regex::Regex;

use crate::musicdb::{DIFFERENT_IDENTITY, MusicDb, RecordingRow, SAME_IDENTITY};
use crate::providers::types::{EntrySpecificData, EntryType};
use crate::providers::{
    FetchProvider, ISRC_DURATION_TOLERANCE_MS, StatedRecording, backends::vocadb::links::profile,
    is_info_only,
};

use super::state::{ChildEdge, IsRel, PairMetadata, StubInfo};

type Pair = (String, String);

/// Lengths further apart than this are different versions.
const VERSION_LENGTH_MS: i64 = 30_000;

/// Version words, by what they say about a recording. Two recordings of one
/// song must carry the same ones.
static VERSIONS: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    [
        ("English", r"english (?:ver|version|cover)\b|\(english\)|\[english\]|英語版|英語ver"),
        // ライブ only as a word of its own: ラブライブ and ドライブ are not live.
        ("live", r"\blive (?:ver|version|at|from)\b|[(\[（【]live\b|live ?(?:映像|音源)|(?:^|[^ァ-ヶー])ライブ(?:[^ァ-ヶー]|$)|ライブ(?:版|映像|音源)|生歌"),
        ("short", r"tv ?size|tv ?ver|anime ?ver|short ?ver|game ?ver|cut ?ver|one ?chorus|(?:^|[^ァ-ヶー])ショート(?:[^ァ-ヶー]|$)|ショート(?:版|バージョン)|tvサイズ"),
        ("instrumental", r"instrumental|\binst\b|inst\.|off ?vocal|karaoke|カラオケ|インスト"),
        ("remix", r"remix|リミックス|bootleg"),
        ("acoustic", r"acoustic|アコースティック|unplugged"),
        ("remake", r"remake|re-?record|self ?cover|セルフカバー|リメイク|\b20\d\d ?ver|周年(?:記念)? ?ver|【\d+周年】"),
        ("sing-along", r"sing-?along"),
    ]
    .into_iter()
    .map(|(name, p)| (name, Regex::new(&format!("(?i){p}")).expect("version pattern")))
    .collect()
});

static COVER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)歌ってみた|\bcover(?:ed)?\b|カバー").expect("cover pattern"));

/// Who a title says sings.
static FEATURED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\bfeat\.?|\bft\.|\bcovered by\b)\s*([^/／】\]|｜]+)").expect("feat pattern")
});

fn versions<'a>(titles: impl Iterator<Item = &'a String> + Clone) -> BTreeSet<&'static str> {
    VERSIONS
        .iter()
        .filter(|(_, re)| titles.clone().any(|t| re.is_match(t)))
        .map(|(name, _)| *name)
        .collect()
}

fn squash(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The words of a name in any order: `Nakuru Aitsuki` is `Aitsuki Nakuru`.
fn words(s: &str) -> Vec<String> {
    let mut words: Vec<String> = s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    words.sort_unstable();
    words
}

/// Whether `text` names one of `names`.
fn names_one(text: &str, names: &[String]) -> bool {
    let swapped = words(text);
    if swapped.len() > 1 && names.iter().any(|n| words(n) == swapped) {
        return true;
    }
    let text = squash(text);
    names.iter().map(|n| squash(n)).any(|name| {
        !name.is_empty() && (text == name || (name.chars().count() >= 2 && text.contains(&name)))
    })
}

/// Why `page` is not about `rec`, or `None` if it may be.
pub fn page_refusal(page: &StatedRecording, rec: &RecordingRow) -> Option<String> {
    if let (Some(a), Some(b)) = (page.duration_ms, rec.duration_ms)
        && (a - b).abs() > VERSION_LENGTH_MS
    {
        return Some(format!("length {}s, the page's {}s", b / 1000, a / 1000));
    }
    let kind = page.song_type.as_str();
    let page_versions = versions(page.titles.iter());
    let extra = versions(rec.titles.iter()).into_iter().find(|v| {
        !page_versions.contains(v)
            && !matches!(
                (kind, *v),
                ("Remix", "remix")
                    | ("Instrumental", "instrumental")
                    | ("Live", "live")
                    | ("ShortVersion", "short")
                    | ("Remaster", "remake")
            )
    });
    if let Some(v) = extra {
        return Some(format!("a {v} version, the page's song is not"));
    }
    if page.vocalists.is_empty() {
        return None;
    }
    for title in &rec.titles {
        for featured in FEATURED.captures_iter(title) {
            if !names_one(&featured[1], &page.people) {
                return Some(format!("sung by {}, not on the page", featured[1].trim()));
            }
        }
    }
    let of = |performer: &[String], names: &[String]| performer.iter().any(|p| names_one(p, names));
    let page_sings = rec.performers.iter().any(|p| of(p, &page.vocalists))
        || rec.titles.iter().any(|t| names_one(t, &page.vocalists));
    if page_sings {
        return None;
    }
    if let Some(outsider) = rec.performers.iter().find(|p| !of(p, &page.people)) {
        return Some(format!(
            "credits {}, and none of the page's singers",
            outsider.first().map_or("?", String::as_str)
        ));
    }
    if kind != "Cover" && rec.titles.iter().any(|t| COVER.is_match(t)) {
        return Some("a cover, the page's song is not".into());
    }
    None
}

/// What the pages among `pairs` say.
pub fn stated(providers: &[Arc<dyn FetchProvider>], pair: &Pair) -> Option<StatedRecording> {
    is_info_only(&pair.0)
        .then(|| {
            providers
                .iter()
                .find_map(|p| p.stated_recording(&pair.0, &pair.1))
        })
        .flatten()
}

/// Why the song in `pages`, entries that are only database pages, must not
/// attach to `target`, or why two such groups must not be one.
pub async fn track_refusal(
    db: &MusicDb,
    providers: &[Arc<dyn FetchProvider>],
    pages: &[i64],
    target: &[i64],
    target_is_pages: bool,
) -> anyhow::Result<Option<String>> {
    let said = async |ids: &[i64]| -> anyhow::Result<Vec<StatedRecording>> {
        Ok(db
            .pairs_by_entry_ids(ids)
            .await?
            .iter()
            .filter_map(|pair| stated(providers, pair))
            .collect())
    };
    let mine = said(pages).await?;
    if !target_is_pages {
        let recordings: Vec<RecordingRow> = db
            .recording_rows(target, true)
            .await?
            .into_iter()
            .filter(|r| !is_info_only(&r.source))
            .collect();
        return Ok(mine
            .iter()
            .find_map(|page| recordings.iter().find_map(|r| page_refusal(page, r))));
    }
    // Two pages, on whichever sites, must be about one version.
    for page in &mine {
        for other in &said(target).await? {
            let apart = !page.vocalists.is_empty()
                && !other.vocalists.is_empty()
                && !other
                    .vocalists
                    .iter()
                    .any(|v| names_one(v, &page.vocalists));
            if apart {
                return Ok(Some("the two pages name different singers".into()));
            }
            if let (Some(x), Some(y)) = (page.duration_ms, other.duration_ms)
                && (x - y).abs() > VERSION_LENGTH_MS
            {
                return Ok(Some("the two pages' lengths differ".into()));
            }
        }
    }
    Ok(None)
}

/// How squarely `titles` name the song or artist the page calls `names`.
pub fn title_agrees(names: &[String], titles: &[String]) -> bool {
    titles.iter().any(|t| names_one(t, names))
}

/// Which account is the better sign of who an artist is, smallest first: a
/// music database's ID, then the channels they publish on.
fn account_rank(source: &str) -> usize {
    [
        "musicbrainz",
        "youtube",
        "nicovideo",
        "spotify",
        "soundcloud",
        "vgmdb",
        "discogs",
    ]
    .iter()
    .position(|s| *s == source)
    .unwrap_or(usize::MAX)
}

/// The outcome of [`join_pages`].
pub struct PageJoins {
    /// The run's links without those a page may not make.
    pub is_rel: Vec<IsRel>,
    /// Refused joins to keep for a person: a pair on each side, and why.
    pub held: Vec<(Pair, Pair, String)>,
}

fn root(parents: &mut [usize], mut i: usize) -> usize {
    while parents[i] != i {
        parents[i] = parents[parents[i]];
        i = parents[i];
    }
    i
}

fn union(parents: &mut [usize], a: usize, b: usize) {
    let (a, b) = (root(parents, a), root(parents, b));
    parents[a.max(b)] = a.min(b);
}

/// What one class of pairs, joined by everything but pages, amounts to.
#[derive(Default)]
struct Class {
    nodes: Vec<usize>,
    entries: BTreeSet<i64>,
    /// Identity components of those entries: the songs or artists it is in.
    groups: BTreeSet<i64>,
    /// Holds a database page.
    page: bool,
    /// Holds something of its own: more than pages and what they list.
    real: bool,
}

/// Applies the rule to a flush's links. Every link a page is part of (at
/// either end, or as what stated it) may only:
///
/// - stay within what is one entry already, or is joined without any page;
/// - attach a group made of pages only to one song or artist, the best of
///   those it links to, or to the one it is already softly part of.
///
/// Other such links are dropped and returned as held. A pair only a page
/// speaks of, which the library lacks, is dropped too when the page has a
/// song or artist to attach to, so that a later import of it is not joined
/// there by the page.
pub async fn join_pages(
    db: &MusicDb,
    providers: &[Arc<dyn FetchProvider>],
    metadata: &HashMap<Pair, PairMetadata>,
    stubs: &HashMap<Pair, StubInfo>,
    root_stubs: &HashSet<Pair>,
    has_rel: &[ChildEdge],
    is_rel: Vec<IsRel>,
) -> anyhow::Result<PageJoins> {
    let by_page = |r: &IsRel| {
        [&r.a, &r.b, &r.asserted_by]
            .into_iter()
            .any(|p| is_info_only(&p.0))
    };
    if !is_rel.iter().any(by_page) {
        return Ok(PageJoins {
            is_rel,
            held: Vec::new(),
        });
    }

    // Every pair linked, and every pair of the entries they are on.
    let linked: BTreeSet<Pair> = is_rel
        .iter()
        .flat_map(|r| [r.a.clone(), r.b.clone()])
        .collect();
    let linked: Vec<Pair> = linked.into_iter().collect();
    let mut entry_of = db.entry_ids_by_pairs(&linked).await?;
    let ids: Vec<i64> = entry_of
        .values()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut nodes: BTreeSet<Pair> = linked.into_iter().collect();
    for row in db.source_rows_by_entry_ids(&ids).await? {
        let pair = (row.source, row.identifier);
        entry_of.insert(pair.clone(), row.entry_id);
        nodes.insert(pair);
    }
    let nodes: Vec<Pair> = nodes.into_iter().collect();
    let index: HashMap<&Pair, usize> = nodes.iter().enumerate().map(|(i, p)| (p, i)).collect();

    let mut parents: Vec<usize> = (0..nodes.len()).collect();
    for r in is_rel.iter().filter(|r| !by_page(r)) {
        union(&mut parents, index[&r.a], index[&r.b]);
    }
    let mut first_of: HashMap<i64, usize> = HashMap::new();
    for (i, pair) in nodes.iter().enumerate() {
        if let Some(&id) = entry_of.get(pair) {
            let first = *first_of.entry(id).or_insert(i);
            union(&mut parents, first, i);
        }
    }

    // The songs and artists those entries are part of, and which of them are
    // nothing but pages.
    let neighbourhood = db.relation_neighborhood(ids.iter().copied()).await?;
    let identity = neighbourhood.soft_identity_projection();
    let group_of = |id: i64| identity.component_of(id).unwrap_or(id);
    let members = |group: i64| -> Vec<i64> {
        identity
            .members_by_component
            .get(&group)
            .cloned()
            .unwrap_or_else(|| vec![group])
    };
    let everyone: Vec<i64> = ids
        .iter()
        .flat_map(|&id| members(group_of(id)))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let page_only = db.page_only_entries(Some(&everyone)).await?;

    // Pairs that are something without any page saying so.
    let mut own: HashSet<Pair> = metadata.keys().chain(root_stubs).cloned().collect();
    for r in is_rel.iter().filter(|r| !by_page(r)) {
        own.extend([r.a.clone(), r.b.clone()]);
    }
    own.extend(
        has_rel
            .iter()
            .filter(|e| !is_info_only(&e.parent.0))
            .map(|e| e.child.clone()),
    );

    let mut classes: BTreeMap<usize, Class> = BTreeMap::new();
    for (i, pair) in nodes.iter().enumerate() {
        let class = classes.entry(root(&mut parents, i)).or_default();
        class.nodes.push(i);
        let entry = entry_of.get(pair).copied();
        if let Some(id) = entry {
            class.entries.insert(id);
            class.groups.insert(group_of(id));
        }
        if is_info_only(&pair.0) {
            class.page = true;
        } else {
            class.real |= own.contains(pair) || entry.is_some_and(|id| !page_only.contains(&id));
        }
    }
    let attached = |class: &Class| {
        class.real
            || class
                .groups
                .iter()
                .any(|&g| members(g).iter().any(|id| !page_only.contains(id)))
    };
    let loose = |i: usize| !is_info_only(&nodes[i].0) && !entry_of.contains_key(&nodes[i]);
    let class_at: Vec<usize> = (0..nodes.len()).map(|i| root(&mut parents, i)).collect();

    // Pages that list each other are one, unless they are in two songs.
    let mut merged: Vec<usize> = (0..nodes.len()).map(|i| class_at[i]).collect();
    let mut groups_at: HashMap<usize, BTreeSet<i64>> = classes
        .iter()
        .map(|(&k, c)| (k, c.groups.clone()))
        .collect();
    for r in is_rel.iter().filter(|r| by_page(r)) {
        let (a, b) = (class_at[index[&r.a]], class_at[index[&r.b]]);
        let (ca, cb) = (&classes[&a], &classes[&b]);
        if !(ca.page && cb.page) || ca.real || cb.real {
            continue;
        }
        let (ra, rb) = (root(&mut merged, a), root(&mut merged, b));
        if ra == rb {
            continue;
        }
        let groups: BTreeSet<i64> = [ra, rb]
            .iter()
            .flat_map(|k| groups_at.get(k).into_iter().flatten().copied())
            .collect();
        if groups.len() <= 1 {
            union(&mut merged, ra, rb);
            groups_at.insert(ra.min(rb), groups);
        }
    }

    // Unlinks and removed links between two entries, which no page undoes.
    let unlinks = db.unlink_sides().await?;
    let removed: HashSet<(i64, i64)> = neighbourhood
        .rows
        .iter()
        .filter(|r| {
            (r.kind == SAME_IDENTITY && !r.enabled) || (r.kind == DIFFERENT_IDENTITY && r.enabled)
        })
        .flat_map(|r| [(r.entry_a, r.entry_b), (r.entry_b, r.entry_a)])
        .collect();
    let apart = |page: &Class, other: &Class| -> Option<String> {
        let side =
            |class: &Class, pairs: &[Pair]| class.nodes.iter().any(|&i| pairs.contains(&nodes[i]));
        let unlinked = unlinks
            .iter()
            .any(|[x, y]| (side(page, x) && side(other, y)) || (side(page, y) && side(other, x)));
        let barred = page.entries.iter().any(|&a| {
            other
                .groups
                .iter()
                .any(|&g| members(g).iter().any(|&b| removed.contains(&(a, b))))
        });
        (unlinked || barred).then(|| "kept apart before".to_string())
    };

    // Rows of the existing songs a page might join, to check versions.
    let mut rows: HashMap<Pair, RecordingRow> = db
        .recording_rows(&ids, true)
        .await?
        .into_iter()
        .map(|r| ((r.source.clone(), r.identifier.clone()), r))
        .collect();
    for pair in &nodes {
        let row = rows.entry(pair.clone()).or_default();
        if let Some(meta) = metadata.get(pair) {
            row.titles
                .extend(meta.aliases.iter().map(|a| a.name.clone()));
            if let EntrySpecificData::Track { duration_ms, .. } = &meta.specific_data {
                row.duration_ms = duration_ms.first().copied().or(row.duration_ms);
            }
        } else if let Some(stub) = stubs.get(pair) {
            row.titles.extend(stub.name.clone());
            row.duration_ms = row.duration_ms.or(stub.duration_ms);
        }
    }
    let mut page_types: HashMap<usize, EntryType> = HashMap::new();
    for (i, pair) in nodes.iter().enumerate() {
        if !is_info_only(&pair.0) {
            continue;
        }
        for p in providers {
            if let Some(c) = p.canonicalize(&pair.0, &pair.1).await {
                page_types.insert(root(&mut merged, class_at[i]), c.entry_type);
                break;
            }
        }
    }

    // Why each refused group of pages did not join each candidate.
    let mut reasons: HashMap<(usize, usize), String> = HashMap::new();
    let mut alone: HashSet<usize> = HashSet::new();
    let page_roots: BTreeSet<usize> = classes
        .iter()
        .filter(|(_, c)| c.page && !c.real)
        .map(|(&k, _)| root(&mut merged, k))
        .collect();
    for &page in &page_roots {
        let mut whole = Class::default();
        for (&k, c) in &classes {
            if root(&mut merged, k) == page {
                whole.nodes.extend(&c.nodes);
                whole.entries.extend(&c.entries);
                whole.groups.extend(&c.groups);
            }
        }
        let is_attached = attached(&whole);
        // Candidate class -> the pairs of it the page links, and whether the
        // page states the link itself.
        let mut candidates: BTreeMap<usize, (BTreeSet<usize>, bool)> = BTreeMap::new();
        for r in is_rel.iter().filter(|r| by_page(r)) {
            for (x, y) in [(&r.a, &r.b), (&r.b, &r.a)] {
                let (x, y) = (index[x], index[y]);
                if root(&mut merged, class_at[x]) != page || !classes[&class_at[y]].real {
                    continue;
                }
                let found = candidates.entry(class_at[y]).or_default();
                found.0.insert(y);
                found.1 |= is_info_only(&r.asserted_by.0);
            }
        }
        if candidates.is_empty() {
            if !is_attached {
                alone.insert(page);
            }
            continue;
        }
        let artist = page_types.get(&page) == Some(&EntryType::Artist);
        let pages: Vec<&Pair> = whole
            .nodes
            .iter()
            .map(|&i| &nodes[i])
            .filter(|p| is_info_only(&p.0))
            .collect();
        let said: Vec<StatedRecording> =
            pages.iter().filter_map(|p| stated(providers, p)).collect();
        let page_names: Vec<String> = whole
            .nodes
            .iter()
            .filter(|&&i| is_info_only(&nodes[i].0))
            .flat_map(|&i| rows[&nodes[i]].titles.clone())
            .chain(said.iter().flat_map(|s| s.titles.iter().cloned()))
            .collect();
        let page_length = said.iter().find_map(|s| s.duration_ms);

        type Rank = (bool, bool, bool, i64, std::cmp::Reverse<usize>);
        let mut ranked: Vec<(Rank, usize)> = Vec::new();
        for (&target, (pairs, stated_by_page)) in &candidates {
            let class = &classes[&target];
            let mut refusal = apart(&whole, class);
            if refusal.is_none() && !whole.groups.is_empty() && is_attached {
                refusal = (!whole.groups.iter().all(|g| class.groups.contains(g)))
                    .then(|| "the page is part of another already".to_string());
            }
            if refusal.is_none() {
                refusal = said.iter().find_map(|page| {
                    pairs
                        .iter()
                        .find_map(|&i| page_refusal(page, &rows[&nodes[i]]))
                });
            }
            if let Some(why) = refusal {
                reasons.insert((page, target), why);
                continue;
            }
            let titles: Vec<String> = class
                .nodes
                .iter()
                .filter(|&&i| !is_info_only(&nodes[i].0))
                .flat_map(|&i| rows[&nodes[i]].titles.clone())
                .collect();
            let agrees = title_agrees(&page_names, &titles);
            let existing = !class.entries.is_empty();
            let rank = if artist {
                (
                    existing,
                    agrees,
                    false,
                    pairs.len() as i64,
                    std::cmp::Reverse(
                        pairs
                            .iter()
                            .map(|&i| account_rank(&nodes[i].0))
                            .min()
                            .unwrap_or(usize::MAX),
                    ),
                )
            } else {
                let off = page_length.and_then(|length| {
                    pairs
                        .iter()
                        .filter_map(|&i| rows[&nodes[i]].duration_ms)
                        .map(|ms| (ms - length).abs())
                        .min()
                });
                (
                    existing,
                    agrees,
                    *stated_by_page,
                    -off.map_or(VERSION_LENGTH_MS, |ms| ms) / 1000,
                    // A tie between two songs the page lists: the older.
                    std::cmp::Reverse(class.entries.first().map_or(usize::MAX, |&id| id as usize)),
                )
            };
            ranked.push((rank, target));
        }
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        // Two accounts that say equally much of who the artist is: neither.
        let undecided = artist && ranked.len() > 1 && ranked[0].0 == ranked[1].0;
        for (n, &(_, target)) in ranked.iter().enumerate() {
            if n > 0 || undecided {
                let why = if undecided {
                    "the page could be any of several artists"
                } else {
                    "the page is joined to another of its links"
                };
                reasons.insert((page, target), why.to_string());
            }
        }
        if let Some(&(_, chosen)) = ranked.first()
            && !undecided
        {
            union(&mut merged, page, chosen);
        }
    }

    let mut kept = Vec::with_capacity(is_rel.len());
    let mut held = BTreeMap::new();
    for r in is_rel {
        if !by_page(&r) {
            kept.push(r);
            continue;
        }
        let (x, y) = (index[&r.a], index[&r.b]);
        let (a, b) = (class_at[x], class_at[y]);
        let (ra, rb) = (root(&mut merged, a), root(&mut merged, b));
        // A page that joins nothing keeps what only it speaks of.
        if ra == rb || (loose(x) && alone.contains(&rb)) || (loose(y) && alone.contains(&ra)) {
            kept.push(r);
            continue;
        }
        let why = reasons
            .get(&(ra, b))
            .or_else(|| reasons.get(&(rb, a)))
            .cloned()
            .unwrap_or_else(|| "only a database page connects them".to_string());
        tracing::debug!("{} not linked to {}: {why}", r.a.1, r.b.1);
        let written = |i: usize, k: usize| !loose(i) || classes[&k].real || own.contains(&nodes[i]);
        if written(x, a) && written(y, b) {
            held.insert((r.a.clone(), r.b.clone()), why);
        }
    }
    Ok(PageJoins {
        is_rel: kept,
        held: held.into_iter().map(|((a, b), why)| (a, b, why)).collect(),
    })
}

/// Everything one side of a proposed artist merge holds.
#[derive(Debug, Default)]
pub struct ArtistSide {
    pub pairs: Vec<Pair>,
}

impl ArtistSide {
    pub async fn load(db: &MusicDb, entries: &[i64]) -> anyhow::Result<Self> {
        Ok(Self {
            pairs: db.pairs_by_entry_ids(entries).await?,
        })
    }

    fn accounts(&self) -> HashSet<String> {
        self.pairs
            .iter()
            .filter_map(|(_, identifier)| profile(identifier))
            .map(|p| p.key)
            .collect()
    }
}

/// How two sides are tied: 2, both state one account; 1, both are credited
/// on one song (the same library song, or tracks of one title and length);
/// 0, neither.
pub async fn artist_tie(db: &MusicDb, a: &ArtistSide, b: &ArtistSide) -> anyhow::Result<u8> {
    if !a.accounts().is_disjoint(&b.accounts()) {
        return Ok(2);
    }
    let left = db.credited_tracks(&a.pairs).await?;
    let right = db.credited_tracks(&b.pairs).await?;
    if left.is_empty() || right.is_empty() {
        return Ok(0);
    }
    let identity = db
        .relation_neighborhood(left.iter().chain(&right).copied())
        .await?
        .soft_identity_projection();
    let canon = |id: &i64| identity.component_of(*id).unwrap_or(*id);
    let songs: HashSet<i64> = left.iter().map(canon).collect();
    if right.iter().any(|id| songs.contains(&canon(id))) {
        return Ok(1);
    }
    let mut lengths: HashMap<String, Vec<i64>> = HashMap::new();
    for row in db.recording_rows(&left, false).await? {
        let Some(ms) = row.duration_ms else { continue };
        for title in &row.titles {
            lengths.entry(squash(title)).or_default().push(ms);
        }
    }
    Ok(u8::from(
        db.recording_rows(&right, false).await?.iter().any(|row| {
            row.duration_ms.is_some_and(|ms| {
                row.titles.iter().any(|title| {
                    lengths.get(&squash(title)).is_some_and(|others| {
                        others
                            .iter()
                            .any(|o| (o - ms).abs() <= ISRC_DURATION_TOLERANCE_MS)
                    })
                })
            })
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(title: &str) -> Vec<&'static str> {
        versions([title.to_string()].iter()).into_iter().collect()
    }

    #[test]
    fn version_words_are_words() {
        assert_eq!(found("ラブライブ！ リリックビデオ"), [""; 0]);
        assert_eq!(found("ドライブ・ショートカット"), [""; 0]);
        assert_eq!(found("〔5周年に〕ODDS&ENDS 歌ってみた"), [""; 0]);
        assert_eq!(found("【10周年】曲 歌ってみた"), ["remake"]);
        assert_eq!(found("天月 LIVE映像"), ["live"]);
        assert_eq!(found("【ライブ】曲"), ["live"]);
        assert_eq!(found("曲 ショートver"), ["short"]);
    }

    #[test]
    fn a_name_in_either_word_order() {
        let names = ["Aitsuki Nakuru".to_string()];
        assert!(names_one("Nakuru Aitsuki", &names));
        assert!(!names_one("Nakuru", &names));
    }
}
