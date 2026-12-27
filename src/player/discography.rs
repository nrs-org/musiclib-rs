//! `GET /api/entries/{id}/discography` — what an artist page lists: the
//! releases and tracks the library ties to the artist, gathered from two
//! kinds of edge on any of the artist's pairs (across its soft-identity
//! component):
//!
//! - `entry_child` — a provider's own listing under the artist (a Spotify
//!   artist's albums, a MusicBrainz artist's release groups, a YouTube
//!   channel's playlists);
//! - `contribution` — a release or track crediting the artist (listed
//!   artist, uploader, vocal, lyrics, ...).
//!
//! Releases fold into their release group when one is in the library (a
//! MusicBrainz release under its release group, a Discogs release under its
//! master), so an album shows once, not once per pressing. Entries in one
//! edition group (`musicdb::EDITION_KINDS`) fold into one row too — but
//! only among *this artist's* entries: an artist's cover of a song stays
//! their own row, never swapped for another artist's original the way
//! search's `dedupe_by_edition` would.
//!
//! The page is paged (docs/plan-read-model.md, Part 2): the summary carries
//! the counts and the first rows, and `/discography/releases`, `/tracks` and
//! `/shuffle` serve the rest on demand. Each builds the artist's rows from
//! narrow per-entry facts (`musicdb::discography`) and the stored display
//! groups, and resolves titles only for the rows it returns.
//!
//! `GET /api/entries/{id}/appearances` is the same release folding from a
//! track's side: the releases whose tracklists list it.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::musicdb::{CreditFact, DisplayGroups, MusicDb, SourceFact};
use serde::Serialize;

use crate::player::{
    entries::{SourceRef, entry_titles_by},
    library::embed_for,
};

#[derive(Serialize, Clone)]
pub struct ReleaseRow {
    pub entry_id: i64,
    pub title: Option<String>,
    /// `album`, `ep`, `single`, `compilation`, `broadcast`, `playlist` or
    /// `other` — see `release_kind`.
    pub kind: &'static str,
    /// False when the release credits other main artists but not this one
    /// (a compilation or split the artist appears on).
    pub main: bool,
    pub release_date: Option<String>,
    /// The longest tracklist any one provider lists for it; `None` when no
    /// provider's tracklist is in the library.
    pub track_count: Option<usize>,
    pub source_kinds: Vec<String>,
    /// How many library entries this row stands for (pressings, soft links,
    /// editions), itself included.
    pub entries: usize,
    /// Other entries folded into this row by title alone (`fold_by_title`):
    /// most likely the same release, but not linked in the library.
    pub also: Vec<i64>,
}

#[derive(Serialize, Clone)]
pub struct TrackRow {
    pub entry_id: i64,
    pub title: Option<String>,
    /// False when the track credits the artist only in a non-main role
    /// (`roles`), e.g. as a featured vocalist or lyricist.
    pub main: bool,
    /// The artist's non-main roles on the track, if any.
    pub roles: Vec<String>,
    pub release_date: Option<String>,
    pub playable: bool,
    /// Counted plays (`MIN_COUNTED_PLAY_SECONDS`) across the row's entries.
    pub plays: i64,
    pub source_kinds: Vec<String>,
    /// Name-only (`pipeline::promote`): the row offers "Get full info".
    pub stub: bool,
}

/// A release's kind, from the most specific data its sources carry:
/// MusicBrainz's release-group primary type, then a release's own type
/// (Spotify's `album_type`), then the length of its tracklist. YouTube
/// calls every playlist a `playlist` — an album's too — so that only counts
/// when nothing else names a kind. Discogs' `release_type` is a moderation
/// status (`Accepted`), not a kind, and falls through.
pub fn release_kind<'a>(
    primary_types: impl IntoIterator<Item = &'a str>,
    release_types: impl IntoIterator<Item = &'a str>,
    track_count: Option<usize>,
) -> &'static str {
    fn known(t: &str) -> Option<&'static str> {
        Some(match t.to_ascii_lowercase().as_str() {
            "album" => "album",
            "ep" => "ep",
            "single" => "single",
            "compilation" => "compilation",
            "broadcast" => "broadcast",
            "playlist" => "playlist",
            "other" => "other",
            _ => return None,
        })
    }
    if let Some(kind) = primary_types.into_iter().find_map(known) {
        return kind;
    }
    let release_kinds: Vec<&'static str> = release_types.into_iter().filter_map(known).collect();
    if let Some(kind) = release_kinds.iter().find(|&&k| k != "playlist") {
        return kind;
    }
    if !release_kinds.is_empty() {
        return "playlist";
    }
    match track_count {
        Some(0) | None => "other",
        Some(1..=3) => "single",
        Some(4..=6) => "ep",
        Some(_) => "album",
    }
}

/// Entries folded into one row: `rep` is the id the row links to.
struct Group {
    rep: i64,
    /// Every member of the soft-identity components of the folded entries.
    entries: Vec<i64>,
}

/// Buckets `candidates` by edition group. Each candidate brings along
/// `extra[candidate]` (releases folded under a release group) and every
/// member of its own soft-identity component. The row links to the group's
/// default edition when that is one of the candidates, else to the lowest
/// candidate id.
fn group_by_edition(
    candidates: &[i64],
    extra: &HashMap<i64, Vec<i64>>,
    groups: &DisplayGroups,
) -> Vec<Group> {
    let mut buckets: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for &id in candidates {
        buckets.entry(groups.group_of(id)).or_default().push(id);
    }
    buckets
        .into_values()
        .map(|ids| {
            let canonicals: Vec<i64> = ids.iter().map(|&id| groups.component_of(id)).collect();
            let default = groups.default_of(ids[0]);
            let rep = if canonicals.contains(&default) {
                default
            } else {
                *canonicals.iter().min().expect("bucket is non-empty")
            };
            let mut entries: Vec<i64> = Vec::new();
            for &id in ids.iter().chain(
                ids.iter()
                    .flat_map(|id| extra.get(id).into_iter().flatten()),
            ) {
                for m in groups.members(id) {
                    if !entries.contains(&m) {
                        entries.push(m);
                    }
                }
            }
            Group { rep, entries }
        })
        .collect()
}

/// How the artist is credited on `entries`: `(main, non-main roles)`. Main
/// when a main credit names the artist — or when nothing names any main
/// artist, since then the row is only here because a provider lists it
/// under the artist.
fn credit_of(entries: &[i64], credits: &HashMap<i64, Vec<&CreditFact>>) -> (bool, Vec<String>) {
    let (mut any_main, mut artist_main) = (false, false);
    let mut roles: Vec<String> = Vec::new();
    for c in entries
        .iter()
        .flat_map(|e| credits.get(e).into_iter().flatten())
    {
        if c.main_artist {
            any_main = true;
            artist_main |= c.is_artist;
        } else if c.is_artist && !roles.contains(&c.role) {
            roles.push(c.role.clone());
        }
    }
    roles.sort();
    (artist_main || !any_main, roles)
}

/// `title` as compared by `fold_by_title`: NFKC (full-width forms),
/// lowercase, whitespace dropped — `わためのうた vol.1` and
/// `わためのうた Vol. １` compare equal.
fn title_key(title: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    title
        .nfkc()
        .flat_map(char::to_lowercase)
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// Folds rows with the same `title_key`, kind and credit into one. An
/// artist rarely puts out two singles of one name, but the library often
/// holds one release twice: a MusicBrainz release group and a Spotify or
/// Discogs release dedup never linked to it. The row with the most
/// providers stands for the rest, which are kept in `also`.
fn fold_by_title(rows: Vec<ReleaseRow>) -> Vec<ReleaseRow> {
    let mut out: Vec<ReleaseRow> = Vec::new();
    let mut index: HashMap<(String, &'static str, bool), usize> = HashMap::new();
    for row in rows {
        let Some(key) = row
            .title
            .as_deref()
            .map(|t| (title_key(t), row.kind, row.main))
        else {
            out.push(row);
            continue;
        };
        let Some(&i) = index.get(&key) else {
            index.insert(key, out.len());
            out.push(row);
            continue;
        };
        let (kept, mut other) = (&mut out[i], row);
        if other.source_kinds.len() > kept.source_kinds.len() {
            std::mem::swap(kept, &mut other);
        }
        kept.also.push(other.entry_id);
        kept.also.append(&mut other.also);
        kept.release_date = match (kept.release_date.take(), other.release_date) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        kept.track_count = kept.track_count.max(other.track_count);
        kept.entries += other.entries;
        for k in other.source_kinds {
            if !kept.source_kinds.contains(&k) {
                kept.source_kinds.push(k);
            }
        }
    }
    out
}

fn source_kinds(sources: &[SourceRef]) -> Vec<String> {
    let mut kinds: Vec<String> = Vec::new();
    for s in sources {
        if !kinds.contains(&s.source) {
            kinds.push(s.source.clone());
        }
    }
    kinds
}

fn by_entry<T>(items: &[T], entry_of: impl Fn(&T) -> i64) -> HashMap<i64, Vec<&T>> {
    let mut out: HashMap<i64, Vec<&T>> = HashMap::new();
    for item in items {
        out.entry(entry_of(item)).or_default().push(item);
    }
    out
}

/// Each release group of `releases` that a release is folded under, and
/// the candidates for release rows: `release_groups`, the groups found, then
/// every release with no group.
async fn fold_into_release_groups(
    db: &MusicDb,
    mut release_groups: Vec<i64>,
    releases: &[i64],
) -> anyhow::Result<(Vec<i64>, HashMap<i64, Vec<i64>>)> {
    let mut folded: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut has_group: HashSet<i64> = HashSet::new();
    for (release, group) in db.release_group_parents(releases).await? {
        has_group.insert(release);
        folded.entry(group).or_default().push(release);
        if !release_groups.contains(&group) {
            release_groups.push(group);
        }
    }
    let mut release_rows = release_groups;
    release_rows.extend(releases.iter().filter(|r| !has_group.contains(r)));
    Ok((release_rows, folded))
}

/// The release rows of `groups`, before folding by title. Resolves the
/// title of every row's rep. The queries run at once: sqlx gives each
/// SQLite connection its own thread.
async fn release_rows(
    db: &MusicDb,
    groups: &[Group],
    display: &DisplayGroups,
    artist_entries: &[i64],
) -> anyhow::Result<Vec<ReleaseRow>> {
    let entries: Vec<i64> = groups.iter().flat_map(|g| g.entries.clone()).collect();
    let reps: Vec<i64> = groups.iter().map(|g| g.rep).collect();
    let (facts, credits, track_counts, titles) = tokio::try_join!(
        async { Ok::<_, anyhow::Error>(db.source_facts(&entries).await?) },
        async { Ok(db.credit_facts(&entries, artist_entries).await?) },
        async { Ok(db.tracklist_counts(&entries).await?) },
        entry_titles_by(db, &reps, |id| display.members(id)),
    )?;
    let facts_by_entry = by_entry(&facts, |f| f.entry_id);
    let credits_by_entry = by_entry(&credits, |c| c.entry_id);
    Ok(groups
        .iter()
        .map(|g| {
            let rows: Vec<&SourceFact> = g
                .entries
                .iter()
                .flat_map(|e| facts_by_entry.get(e).into_iter().flatten().copied())
                .collect();
            let track_count = g
                .entries
                .iter()
                .filter_map(|e| track_counts.get(e).copied())
                .max();
            let (title, sources) = titles.get(&g.rep).cloned().unwrap_or_default();
            ReleaseRow {
                entry_id: g.rep,
                title,
                kind: release_kind(
                    rows.iter().filter_map(|s| s.primary_type.as_deref()),
                    rows.iter().filter_map(|s| s.release_type.as_deref()),
                    track_count,
                ),
                main: credit_of(&g.entries, &credits_by_entry).0,
                release_date: rows.iter().filter_map(|s| s.release_date.clone()).min(),
                track_count,
                source_kinds: source_kinds(&sources),
                entries: g.entries.len(),
                also: Vec::new(),
            }
        })
        .collect())
}

/// Newest first, then by id.
fn by_date_desc(
    a: &Option<String>,
    b: &Option<String>,
    id_a: i64,
    id_b: i64,
) -> std::cmp::Ordering {
    b.cmp(a).then(id_a.cmp(&id_b))
}

/// An artist's rows, every one but without track titles (see
/// `Catalogue::titled`).
struct Catalogue {
    /// Folded by title, newest first.
    releases: Vec<ReleaseRow>,
    /// Newest first; `title` is `None` until `titled`.
    tracks: Vec<TrackRow>,
    display: DisplayGroups,
}

impl Catalogue {
    async fn build(db: &MusicDb, artist_id: i64) -> anyhow::Result<Self> {
        let artist_entries = db.display_groups(&[artist_id]).await?.members(artist_id);
        let linked = db.artist_linked_entries(&artist_entries).await?;
        let of_type = |t: &str| -> Vec<i64> {
            let mut ids: Vec<i64> = linked
                .iter()
                .filter(|(_, et)| et == t)
                .map(|(id, _)| *id)
                .collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        };
        let tracks = of_type("track");
        // Pulls in a release's group even if the artist doesn't list it directly.
        let (release_candidates, folded) =
            fold_into_release_groups(db, of_type("release_group"), &of_type("release")).await?;

        let mut asked: Vec<i64> = release_candidates.clone();
        asked.extend(&tracks);
        asked.extend(folded.values().flatten());
        let display = db.display_groups(&asked).await?;
        let release_groups = group_by_edition(&release_candidates, &folded, &display);
        let track_groups = group_by_edition(&tracks, &HashMap::new(), &display);

        let entries: Vec<i64> = track_groups
            .iter()
            .flat_map(|g| g.entries.clone())
            .collect();
        let (releases, facts, credits, plays) = tokio::try_join!(
            release_rows(db, &release_groups, &display, &artist_entries),
            async { Ok(db.source_facts(&entries).await?) },
            async { Ok(db.credit_facts(&entries, &artist_entries).await?) },
            async { Ok(db.counted_plays_of(&entries).await?) },
        )?;
        let mut releases = fold_by_title(releases);
        releases
            .sort_by(|a, b| by_date_desc(&a.release_date, &b.release_date, a.entry_id, b.entry_id));
        let facts_by_entry = by_entry(&facts, |f| f.entry_id);
        let credits_by_entry = by_entry(&credits, |c| c.entry_id);
        let mut tracks: Vec<TrackRow> = track_groups
            .iter()
            .map(|g| {
                let (main, roles) = credit_of(&g.entries, &credits_by_entry);
                // What the row shows of its sources is its rep's, like its title.
                let rep_sources: Vec<&SourceFact> = display
                    .members(g.rep)
                    .iter()
                    .flat_map(|e| facts_by_entry.get(e).into_iter().flatten().copied())
                    .collect();
                let mut kinds: Vec<String> = Vec::new();
                for s in &rep_sources {
                    if !kinds.contains(&s.source) {
                        kinds.push(s.source.clone());
                    }
                }
                TrackRow {
                    entry_id: g.rep,
                    title: None,
                    main,
                    roles,
                    release_date: g
                        .entries
                        .iter()
                        .flat_map(|e| facts_by_entry.get(e).into_iter().flatten())
                        .filter_map(|s| s.release_date.clone())
                        .min(),
                    playable: rep_sources
                        .iter()
                        .any(|s| embed_for(&s.source, &s.identifier).is_some()),
                    plays: g.entries.iter().filter_map(|e| plays.get(e)).sum(),
                    source_kinds: kinds,
                    stub: false,
                }
            })
            .collect();
        tracks
            .sort_by(|a, b| by_date_desc(&a.release_date, &b.release_date, a.entry_id, b.entry_id));
        Ok(Self {
            releases,
            tracks,
            display,
        })
    }

    /// `tracks` with their titles and sources resolved.
    async fn titled(&self, db: &MusicDb, tracks: Vec<TrackRow>) -> anyhow::Result<Vec<TrackRow>> {
        let reps: Vec<i64> = tracks.iter().map(|t| t.entry_id).collect();
        let titles = entry_titles_by(db, &reps, |id| self.display.members(id)).await?;
        let stubs = crate::pipeline::promote::name_only(db, &reps).await?;
        Ok(tracks
            .into_iter()
            .map(|mut t| {
                if let Some((title, sources)) = titles.get(&t.entry_id) {
                    t.title = title.clone();
                    t.source_kinds = source_kinds(sources);
                }
                t.stub = stubs.contains(&t.entry_id);
                t
            })
            .collect())
    }
}

type ReleaseTest = fn(&ReleaseRow) -> bool;

/// The release list's filter chips: `(key, label, test)`.
const RELEASE_FILTERS: &[(&str, &str, ReleaseTest)] = &[
    ("all", "All", |r| r.main && r.kind != "playlist"),
    ("albums", "Albums", |r| {
        r.main && (r.kind == "album" || r.kind == "compilation")
    }),
    ("eps", "EPs", |r| r.main && r.kind == "ep"),
    ("singles", "Singles", |r| r.main && r.kind == "single"),
    ("other", "Other", |r| r.main && r.kind == "other"),
    ("live", "Live", |r| r.main && r.kind == "broadcast"),
    ("appears_on", "Appears on", |r| {
        !r.main && r.kind != "playlist"
    }),
    ("playlists", "Playlists", |r| r.kind == "playlist"),
];

/// "All" lists albums first, then EPs, singles, ...: newest first within
/// each. The other chips hold one kind each and stay chronological.
const RELEASE_KIND_RANK: &[&str] = &[
    "album",
    "compilation",
    "ep",
    "single",
    "other",
    "broadcast",
    "playlist",
];

type TrackTest = fn(&TrackRow) -> bool;

const TRACK_FILTERS: &[(&str, &str, TrackTest)] = &[
    ("all", "All", |_| true),
    ("main", "Main", |t| t.main),
    ("featured", "Featured & credits", |t| !t.main),
];

/// Rows the summary carries: the most played tracks, and the first page of
/// releases and of tracks.
const TOP_TRACKS: usize = 5;
const RELEASE_PREVIEW: usize = 12;
const TRACK_PREVIEW: usize = 15;

#[derive(Serialize)]
pub struct FilterCount {
    pub key: &'static str,
    pub label: &'static str,
    pub count: usize,
}

#[derive(Serialize)]
pub struct Page<T> {
    pub filter: &'static str,
    pub items: Vec<T>,
    pub total: usize,
    pub offset: usize,
}

#[derive(Serialize)]
pub struct Counts {
    /// Every release row, whatever its filter.
    pub releases: usize,
    pub albums: usize,
    pub eps: usize,
    pub singles: usize,
    pub tracks: usize,
    pub plays: i64,
    pub playable: usize,
}

/// `GET /api/entries/{id}/discography`.
#[derive(Serialize)]
pub struct Summary {
    pub counts: Counts,
    pub release_filters: Vec<FilterCount>,
    pub track_filters: Vec<FilterCount>,
    pub top_tracks: Vec<TrackRow>,
    /// The first page of the first release filter with any rows.
    pub releases: Page<ReleaseRow>,
    pub tracks: Page<TrackRow>,
}

fn release_filter(key: &str) -> Option<(&'static str, ReleaseTest)> {
    RELEASE_FILTERS
        .iter()
        .find(|(k, _, _)| *k == key)
        .map(|&(k, _, test)| (k, test))
}

fn track_filter(key: &str) -> Option<(&'static str, TrackTest)> {
    TRACK_FILTERS
        .iter()
        .find(|(k, _, _)| *k == key)
        .map(|&(k, _, test)| (k, test))
}

fn release_page(
    releases: &[ReleaseRow],
    (key, test): (&'static str, ReleaseTest),
    offset: usize,
    limit: usize,
) -> Page<ReleaseRow> {
    let mut shown: Vec<&ReleaseRow> = releases.iter().filter(|r| test(r)).collect();
    if key == "all" {
        // Stable: newest first within each kind.
        shown.sort_by_key(|r| RELEASE_KIND_RANK.iter().position(|k| *k == r.kind));
    }
    Page {
        filter: key,
        total: shown.len(),
        items: shown
            .into_iter()
            .skip(offset)
            .take(limit)
            .cloned()
            .collect(),
        offset,
    }
}

pub async fn summary(db: &MusicDb, artist_id: i64) -> anyhow::Result<Summary> {
    let c = Catalogue::build(db, artist_id).await?;
    let main = |kinds: &[&str]| {
        c.releases
            .iter()
            .filter(|r| r.main && kinds.contains(&r.kind))
            .count()
    };
    let counts = Counts {
        releases: c.releases.len(),
        albums: main(&["album", "compilation"]),
        eps: main(&["ep"]),
        singles: main(&["single"]),
        tracks: c.tracks.len(),
        plays: c.tracks.iter().map(|t| t.plays).sum(),
        playable: c.tracks.iter().filter(|t| t.playable).count(),
    };
    let release_filters: Vec<FilterCount> = RELEASE_FILTERS
        .iter()
        .map(|&(key, label, test)| FilterCount {
            key,
            label,
            count: c.releases.iter().filter(|r| test(r)).count(),
        })
        .collect();
    let track_filters: Vec<FilterCount> = TRACK_FILTERS
        .iter()
        .map(|&(key, label, test)| FilterCount {
            key,
            label,
            count: c.tracks.iter().filter(|t| test(t)).count(),
        })
        .collect();
    let first_release_filter = RELEASE_FILTERS
        .iter()
        .zip(&release_filters)
        .find(|(_, f)| f.count > 0)
        .map_or(&RELEASE_FILTERS[0], |(f, _)| f);
    let releases = release_page(
        &c.releases,
        (first_release_filter.0, first_release_filter.2),
        0,
        RELEASE_PREVIEW,
    );

    let mut top: Vec<TrackRow> = c.tracks.iter().filter(|t| t.plays > 0).cloned().collect();
    top.sort_by(|a, b| {
        b.plays
            .cmp(&a.plays)
            .then(b.release_date.cmp(&a.release_date))
    });
    top.truncate(TOP_TRACKS);
    let first: Vec<TrackRow> = c.tracks.iter().take(TRACK_PREVIEW).cloned().collect();
    let n_top = top.len();
    let mut top = c.titled(db, top.into_iter().chain(first).collect()).await?;
    let first = top.split_off(n_top);
    Ok(Summary {
        counts,
        release_filters,
        track_filters,
        top_tracks: top,
        releases,
        tracks: Page {
            filter: "all",
            total: c.tracks.len(),
            items: first,
            offset: 0,
        },
    })
}

/// `GET /api/entries/{id}/discography/releases?filter=&offset=&limit=`.
pub async fn releases(
    db: &MusicDb,
    artist_id: i64,
    filter: &str,
    offset: usize,
    limit: usize,
) -> anyhow::Result<Option<Page<ReleaseRow>>> {
    let Some(filter) = release_filter(filter) else {
        return Ok(None);
    };
    let c = Catalogue::build(db, artist_id).await?;
    Ok(Some(release_page(&c.releases, filter, offset, limit)))
}

/// `GET /api/entries/{id}/discography/tracks?filter=&q=&offset=&limit=`.
/// `q` matches titles, case-insensitively, anywhere in them.
pub async fn tracks(
    db: &MusicDb,
    artist_id: i64,
    filter: &str,
    q: &str,
    offset: usize,
    limit: usize,
) -> anyhow::Result<Option<Page<TrackRow>>> {
    let Some((key, test)) = track_filter(filter) else {
        return Ok(None);
    };
    let c = Catalogue::build(db, artist_id).await?;
    let shown: Vec<TrackRow> = c.tracks.iter().filter(|t| test(t)).cloned().collect();
    let q = q.trim().to_lowercase();
    let (total, items) = if q.is_empty() {
        let total = shown.len();
        let page = shown.into_iter().skip(offset).take(limit).collect();
        (total, c.titled(db, page).await?)
    } else {
        let matches: Vec<TrackRow> = c
            .titled(db, shown)
            .await?
            .into_iter()
            .filter(|t| t.title.as_deref().unwrap_or("").to_lowercase().contains(&q))
            .collect();
        let total = matches.len();
        (
            total,
            matches.into_iter().skip(offset).take(limit).collect(),
        )
    };
    Ok(Some(Page {
        filter: key,
        items,
        total,
        offset,
    }))
}

#[derive(Serialize)]
pub struct ShuffleTrack {
    pub entry_id: i64,
    pub title: Option<String>,
}

/// `GET /api/entries/{id}/discography/shuffle` — the playable tracks to
/// shuffle: the main ones, or every one when none is main.
pub async fn shuffle(db: &MusicDb, artist_id: i64) -> anyhow::Result<Vec<ShuffleTrack>> {
    let c = Catalogue::build(db, artist_id).await?;
    let playable: Vec<&TrackRow> = c.tracks.iter().filter(|t| t.playable).collect();
    let pool: Vec<TrackRow> = if playable.iter().any(|t| t.main) {
        playable.into_iter().filter(|t| t.main).cloned().collect()
    } else {
        playable.into_iter().cloned().collect()
    };
    Ok(c.titled(db, pool)
        .await?
        .into_iter()
        .map(|t| ShuffleTrack {
            entry_id: t.entry_id,
            title: t.title,
        })
        .collect())
}

type Position = (Option<i32>, Option<i32>);

/// Orders `(disc_no, track_no)` positions best first: one with a track
/// number before one without, then the earliest.
fn position_rank(p: &Position) -> (bool, Option<i32>, Option<i32>) {
    (p.1.is_none(), p.0, p.1)
}

#[derive(Serialize)]
pub struct Appearances {
    pub releases: Vec<Appearance>,
}

/// A release that lists the track. `main` is false when the release credits
/// main artists but none of the track's own (a compilation or split).
#[derive(Serialize)]
pub struct Appearance {
    #[serde(flatten)]
    pub release: ReleaseRow,
    pub disc_no: Option<i32>,
    pub track_no: Option<i32>,
}

/// `GET /api/entries/{id}/appearances` — the releases whose tracklists list
/// the entry (across its soft-identity component), folded the same way as
/// an artist's discography, with where each one lists it. The track's own
/// artists' releases come first, then the rest, each oldest first.
pub async fn appearances(db: &MusicDb, entry_id: i64) -> anyhow::Result<Appearances> {
    let members = db.display_groups(&[entry_id]).await?.members(entry_id);

    let mut position_of: HashMap<i64, Position> = HashMap::new();
    let mut type_of: HashMap<i64, String> = HashMap::new();
    for l in db.listing_facts(&members).await? {
        if members.contains(&l.parent_id) {
            continue;
        }
        let position = (l.disc_no, l.track_no);
        position_of
            .entry(l.parent_id)
            .and_modify(|p| {
                if position_rank(&position) < position_rank(p) {
                    *p = position;
                }
            })
            .or_insert(position);
        type_of.insert(l.parent_id, l.parent_type);
    }
    let of_type = |t: &str| -> Vec<i64> {
        let mut ids: Vec<i64> = type_of
            .iter()
            .filter(|(_, et)| *et == t)
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    };
    let (release_candidates, folded) =
        fold_into_release_groups(db, of_type("release_group"), &of_type("release")).await?;

    // The entry's main artists, across their soft-identity components, to
    // tell their own releases from compilations.
    let main_artists = db.main_artist_entries(&members).await?;
    let mut asked: Vec<i64> = release_candidates.clone();
    asked.extend(folded.values().flatten());
    asked.extend(&main_artists);
    let display = db.display_groups(&asked).await?;
    let artist_entries: Vec<i64> = main_artists
        .iter()
        .flat_map(|&id| display.members(id))
        .collect();

    let groups = group_by_edition(&release_candidates, &folded, &display);
    let mut positions: HashMap<i64, Position> = HashMap::new();
    for g in &groups {
        if let Some(position) = g
            .entries
            .iter()
            .filter_map(|e| position_of.get(e))
            .min_by_key(|p| position_rank(p))
        {
            positions.insert(g.rep, *position);
        }
    }
    let rows = release_rows(db, &groups, &display, &artist_entries).await?;
    let mut releases: Vec<Appearance> = fold_by_title(rows)
        .into_iter()
        .map(|release| {
            let (disc_no, track_no) = std::iter::once(&release.entry_id)
                .chain(&release.also)
                .find_map(|id| positions.get(id))
                .copied()
                .unwrap_or_default();
            Appearance {
                release,
                disc_no,
                track_no,
            }
        })
        .collect();
    releases.sort_by(|a, b| {
        let (a, b) = (&a.release, &b.release);
        b.main
            .cmp(&a.main)
            .then(a.release_date.is_none().cmp(&b.release_date.is_none()))
            .then(a.release_date.cmp(&b.release_date))
            .then(a.entry_id.cmp(&b.entry_id))
    });
    Ok(Appearances { releases })
}

#[cfg(test)]
mod tests {
    use super::{ReleaseRow, fold_by_title, release_kind};

    #[test]
    fn primary_type_wins_over_release_type() {
        assert_eq!(release_kind(["EP"], ["single"], Some(2)), "ep");
    }

    #[test]
    fn release_type_used_without_primary_type() {
        assert_eq!(release_kind([], ["compilation"], Some(20)), "compilation");
        assert_eq!(release_kind([], ["playlist"], None), "playlist");
    }

    #[test]
    fn youtube_playlist_yields_to_another_providers_kind() {
        assert_eq!(release_kind([], ["playlist", "album"], Some(10)), "album");
    }

    #[test]
    fn same_title_releases_fold_into_the_richer_row() {
        let row = |id, title: &str, kinds: &[&str], date: &str| ReleaseRow {
            entry_id: id,
            title: Some(title.to_owned()),
            kind: "album",
            main: true,
            release_date: Some(date.to_owned()),
            track_count: Some(9),
            source_kinds: kinds.iter().map(|k| (*k).to_owned()).collect(),
            entries: 1,
            also: Vec::new(),
        };
        let rows = fold_by_title(vec![
            row(1, "わためのうた vol.1", &["musicbrainz"], "2020-12-29"),
            row(
                2,
                "わためのうた Vol. １",
                &["discogs", "spotify"],
                "2021-05-31",
            ),
            row(3, "わためのうた vol.2", &["musicbrainz"], "2021-12-29"),
        ]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].entry_id, 2);
        assert_eq!(rows[0].also, [1]);
        assert_eq!(rows[0].release_date.as_deref(), Some("2020-12-29"));
        assert_eq!(rows[0].source_kinds, ["discogs", "spotify", "musicbrainz"]);
    }

    #[test]
    fn discogs_status_falls_back_to_track_count() {
        assert_eq!(release_kind([], ["Accepted"], Some(2)), "single");
        assert_eq!(release_kind([], ["Accepted"], Some(5)), "ep");
        assert_eq!(release_kind([], ["Accepted"], Some(13)), "album");
        assert_eq!(release_kind([], ["Accepted"], None), "other");
    }
}
