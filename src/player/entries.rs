//! Entry-lookup helpers shared by both route groups. Deliberately not
//! `pipeline::softmatch::EntryInfo` — that type (and the title-merging logic
//! around it) is coupled to the dedup-scoring engine; the server just needs a
//! cheap display title and source list per entry.
//!
//! These helpers resolve through *soft* dedup (`entry_relation` same_identity
//! links) in addition to *hard* dedup (physical `entry_source` grouping) —
//! two entries the dedup pipeline has linked but not physically merged are
//! presented as one, with sources unioned across every linked member. Hard
//! dedup needs nothing extra here: it already collapsed to a single
//! `entry_id` at import time, so it's just an ordinary entry.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::musicdb::{
    AnimeSong, DescriptionCredit, EditionProjection, MusicDb, SoftIdentityProjection,
};
use serde::Serialize;

use crate::pipeline::softmatch::compact_normalized;
use crate::player::Playability;
use crate::player::roles::{gives_way, only_backs, push_unique_ci, stated_roles, text_roles};
use crate::providers::types::TextCredit;

#[derive(Clone, Serialize)]
pub struct SourceRef {
    pub source: String,
    pub identifier: String,
    /// When the provider last reported this pair deleted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gone_at: Option<i64>,
}

impl From<&crate::musicdb::SourceRow> for SourceRef {
    fn from(s: &crate::musicdb::SourceRow) -> Self {
        Self {
            source: s.source.clone(),
            identifier: s.identifier.clone(),
            gone_at: s.gone_at,
        }
    }
}

#[derive(Clone, Serialize)]
pub struct EntrySummary {
    pub entry_id: i64,
    pub entry_type: String,
    pub title: Option<String>,
    /// True when `title` is a name the user chose (`entry_display_name`)
    /// rather than one picked from the sources' aliases.
    pub renamed: bool,
    pub release_date: Option<String>,
    /// Union of sources across this entry and every entry it's soft-linked
    /// with (see `soft_linked_ids`) — not just this one row's own sources.
    pub sources: Vec<SourceRef>,
    /// Other entry ids soft dedup has linked to this one (`entry_relation`
    /// `same_identity`, enabled, not physically merged). Empty for an entry
    /// with no soft links. The UI uses this to show that what's displayed
    /// spans more than one underlying catalog row, distinct from a
    /// genuinely single entry.
    pub soft_linked_ids: Vec<i64>,
    /// Every component member (this entry included) with *only its own*
    /// sources, not the union above. `title`/`sources` are identical no
    /// matter which member you look at, so this is the only thing that
    /// actually tells soft-linked duplicates apart in a merge UI.
    pub members: Vec<MemberSources>,
    /// Other identities in this entry's *edition group* (`musicdb::EDITION_KINDS`
    /// — `derived_from` plus the version-ish `RELATE_KINDS`), this entry's own
    /// identity included. A track and its instrumental are two distinct
    /// identities (unlike `members`, which are the same identity) presented
    /// as one library row with a picker — the same way the player already
    /// treats multiple provider links to one identity as alternate playback
    /// sources. Exactly one entry (`entry_id`) per underlying identity, even
    /// though a caller may pass any member of that identity's own soft-identity
    /// component. Length 1 (just this entry) for an entry with no edition links.
    pub editions: Vec<EditionRef>,
}

#[derive(Clone, Serialize)]
pub struct MemberSources {
    pub entry_id: i64,
    pub sources: Vec<SourceRef>,
    /// This member's own title — picked the same way as `EntrySummary::title`
    /// but scoped to just this member's own sources, not the component-wide
    /// union. Soft-linked members can still differ slightly in title text
    /// (alias capitalization/romanization across providers), so callers that
    /// render one member at a time (the relations graph, a node dropped into
    /// it) need this instead of the merged `EntrySummary.title` or every
    /// member renders identically. A track and its instrumental are *not*
    /// soft-identity members of each other any more — see `EntrySummary::editions`.
    pub title: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct EditionRef {
    pub entry_id: i64,
    /// This edition's own display title — same derivation as `MemberSources::title`.
    pub title: Option<String>,
    /// The `entry_relation.kind` connecting this edition to the default one
    /// (`None` for the default edition itself, or when it's related only
    /// transitively through a third edition — see `EditionProjection::edge_label`).
    pub kind: Option<String>,
    /// `extra.transformation` off that same edge, when present (e.g.
    /// `"instrumental"`, `"live"`) — a more specific label than `kind` alone.
    pub transformation: Option<String>,
    pub is_default: bool,
    /// True for the one edition matching the requested entry's own identity
    /// (`EntrySummary::entry_id`'s soft-identity component) — lets a switcher
    /// highlight "you are here" even when `entry_id` isn't itself the
    /// identity's canonical id.
    pub is_current: bool,
    /// The edition ranked as a work when this one plays — itself, or the
    /// original a degenerate edition (instrumental, TV size, ...) folds into
    /// (`EditionProjection::rank_target`).
    pub rank_target: i64,
    /// Earliest release date across this edition's own sources.
    pub release_date: Option<String>,
    /// Distinct `source` keys across this edition's own sources, in source
    /// order — enough for a switcher to show where each edition lives.
    pub source_kinds: Vec<String>,
    /// The edition's credited artists (`playback::artist_line`) — what tells
    /// twenty covers of one song apart. Only `GET /api/entries/{id}` fills
    /// this; `entry_summaries` leaves it empty, since search and the queue
    /// summarize far more entries than they show editions for.
    pub artists: Vec<String>,
    /// Complete rendered credit, including the source's join phrases.
    pub artist_credit: Option<String>,
    /// How strongly the user prefers this edition when its group is queued
    /// (`preferences`); 0 for no preference. Filled like `artists`.
    pub preferred_weight: u32,
    /// Whether the player can switch to this edition, over the sources of
    /// its whole soft-identity component.
    pub playability: Playability,
}

/// Edition switcher order: the original first, then full alternate versions,
/// then degenerate ones (`musicdb::DEGENERATE_MARKERS` — the same ranking
/// `EditionProjection::default_member_of` uses to pick the playback default
/// when no edition is preferred (`preferences`), so the switcher's left-to-right order
/// matches what actually plays). `transformation` may hold several
/// space-separated markers at once (e.g. `"instrumental named:long"`); one
/// degenerate token is enough to sort the whole edition last.
fn edition_sort_rank(ed: &EditionRef) -> u8 {
    if ed.is_default {
        return 0;
    }
    let degenerate = ed.transformation.as_deref().is_some_and(|t| {
        t.split_whitespace()
            .any(|tok| crate::musicdb::DEGENERATE_MARKERS.contains(&tok))
    });
    if degenerate { 2 } else { 1 }
}

/// Every member of `entry_id`'s soft-identity component, `entry_id` included
/// — a solo (no soft links) entry is a one-member component of itself.
pub async fn component_members(db: &MusicDb, entry_id: i64) -> anyhow::Result<Vec<i64>> {
    Ok(db.display_groups(&[entry_id]).await?.members(entry_id))
}

/// One row of `dedupe_by_edition`: the edition group's default edition,
/// plus the edition that actually matched when it isn't the default.
pub struct EditionMatch {
    pub entry_id: i64,
    /// The identity-canonical id of the best-ranked matching edition, or
    /// `None` when the default edition matched too.
    pub matched_edition: Option<i64>,
}

/// Fold `ids` down to one id per *edition group* (`musicdb::EDITION_KINDS`,
/// layered on top of soft-identity components), so a caller presenting a
/// list — search results in particular — doesn't show the same song, or a
/// different edition of it (a track and its instrumental), more than once.
/// Each group is represented by its designated default edition
/// (`EditionProjection::default_member_of`), not necessarily whichever
/// member of `ids` triggered the fold; that member is kept in
/// `EditionMatch::matched_edition` unless the default is in `ids` too.
/// Groups keep the order of their first member in `ids`.
pub async fn dedupe_by_edition(db: &MusicDb, ids: &[i64]) -> anyhow::Result<Vec<EditionMatch>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let (identity, editions) = db.display_projections_around(ids).await?;
    let mut index_by_group: HashMap<i64, usize> = HashMap::new();
    let mut out: Vec<EditionMatch> = Vec::with_capacity(ids.len());
    for &id in ids {
        let canonical = identity.component_of(id).unwrap_or(id);
        let default = editions.default_member_of(canonical);
        let matched = (canonical != default).then_some(canonical);
        match index_by_group.entry(editions.group_of(canonical)) {
            Entry::Occupied(i) => {
                if matched.is_none() {
                    out[*i.get()].matched_edition = None;
                }
            }
            Entry::Vacant(slot) => {
                slot.insert(out.len());
                out.push(EditionMatch {
                    entry_id: default,
                    matched_edition: matched,
                });
            }
        }
    }
    Ok(out)
}

/// Picks a display title for a set of sources: a primary alias on any of
/// them if one exists, else the first alias found, else falls back to
/// `source:identifier` on the first source. Shared by the component-wide
/// title (all members' sources) and each member's own title (just its own).
///
/// YouTube sources are tried last (stable sort, so relative order among the
/// rest is unchanged): YouTube video titles routinely bundle the artist name,
/// a "Music Video"/"Official Audio" suffix, etc., so a clean title from any
/// other source (Spotify, MusicBrainz, ...) should win whenever one exists.
fn pick_title(
    sources: &[&crate::musicdb::SourceRow],
    aliases_by_pair: &HashMap<(String, String), Vec<&crate::musicdb::AliasRow>>,
) -> Option<String> {
    let mut ordered: Vec<&crate::musicdb::SourceRow> = sources.to_vec();
    ordered.sort_by_key(|s| s.source == "youtube");

    let mut title = None;
    for s in &ordered {
        let Some(names) = aliases_by_pair.get(&(s.source.clone(), s.identifier.clone())) else {
            continue;
        };
        if let Some(primary) = names.iter().find(|a| a.primary_alias) {
            return Some(primary.name.clone());
        }
        if title.is_none() {
            title = names.first().map(|a| a.name.clone());
        }
    }
    title.or_else(|| {
        ordered
            .first()
            .map(|s| format!("{}:{}", s.source, s.identifier))
    })
}

/// The earliest release date any of `sources` carries. Dates are ISO-ish
/// strings of varying precision (`2022`, `2022-01-17 03:00:11`), which
/// still order correctly as plain strings.
fn earliest_release(sources: &[&crate::musicdb::SourceRow]) -> Option<String> {
    sources.iter().filter_map(|s| s.release_date.clone()).min()
}

/// The name the user chose for any of a component's `members`, which wins
/// over `pick_title`. `set_display_name` keeps at most one per component;
/// if soft dedup later joins two named entries, the first member's wins.
fn chosen_name(members: &[i64], display_names: &HashMap<i64, String>) -> Option<String> {
    members.iter().find_map(|m| display_names.get(m).cloned())
}

/// The name the user chose for crediting `artist` on an entry whose
/// soft-identity component is `entry_members`, out of `overrides`
/// (`MusicDb::credit_display_names` for those members).
pub fn credit_name<'a>(
    overrides: &'a [(i64, i64, String)],
    entry_members: &[i64],
    artist: &EntrySummary,
) -> Option<&'a str> {
    overrides
        .iter()
        .find(|(entry, credited, _)| {
            entry_members.contains(entry)
                && (*credited == artist.entry_id || artist.soft_linked_ids.contains(credited))
        })
        .map(|(_, _, name)| name.as_str())
}

/// One artist credited on an entry, for renaming the credit.
#[derive(Serialize)]
pub struct Credit {
    pub artist_id: i64,
    /// What the entry credits the artist as: `credit_name`, else
    /// `artist_name`.
    pub name: String,
    /// The artist's own display name.
    pub artist_name: String,
    /// This entry's imported name, restored when a rename is cleared.
    pub credited_name: Option<String>,
    pub renamed: bool,
    /// Only the user credits this artist (`musicdb/credits.rs`).
    pub manual: bool,
    /// The artist's aliases (`entry_aliases`).
    pub aliases: Vec<String>,
}

/// The main artists any source credits on `entry_id`'s component, one per
/// artist identity, in the order the sources list them.
pub async fn entry_credits(db: &MusicDb, entry_id: i64) -> anyhow::Result<Vec<Credit>> {
    let members = component_members(db, entry_id).await?;
    let mut artist_ids: Vec<i64> = Vec::new();
    let mut imported_names = HashMap::new();
    let mut stated: HashSet<i64> = HashSet::new();
    for &m in &members {
        for (_, c) in db.main_artist_credits(&[m]).await? {
            if let Some(name) = c.credited_name.filter(|n| !n.is_empty()) {
                imported_names.entry(c.artist_entry_id).or_insert(name);
            }
            if !c.manual {
                stated.insert(c.artist_entry_id);
            }
            if !artist_ids.contains(&c.artist_entry_id) {
                artist_ids.push(c.artist_entry_id);
            }
        }
    }
    let artists = entry_summaries(db, &artist_ids).await?;
    let overrides = db.credit_display_names(&members).await?;
    let mut seen: HashSet<i64> = HashSet::new();
    let mut out = Vec::new();
    for id in artist_ids {
        let Some(artist) = artists.get(&id) else {
            continue;
        };
        if artist.entry_type != "artist" || seen.contains(&id) {
            continue;
        }
        seen.insert(id);
        seen.extend(&artist.soft_linked_ids);
        let artist_name = artist.title.clone().unwrap_or_default();
        let chosen = credit_name(&overrides, &members, artist);
        let credited_name = imported_names.get(&id).cloned();
        out.push(Credit {
            artist_id: id,
            name: chosen
                .or(credited_name.as_deref())
                .unwrap_or(&artist_name)
                .to_owned(),
            artist_name,
            credited_name,
            renamed: chosen.is_some(),
            manual: !stated.contains(&id)
                && !artist.soft_linked_ids.iter().any(|m| stated.contains(m)),
            aliases: entry_aliases(db, id).await?,
        });
    }
    Ok(out)
}

/// One non-main role credit on an entry (e.g. composer, lyricist, vocals,
/// instrument), deduplicated per `(role, artist)` across sources. Someone who
/// both leads and backs has a `vocal` for each: one with the other's
/// attributes would say they only back.
#[derive(Clone, Serialize)]
pub struct RoleCredit {
    /// `None` for a name a source states as text, when it isn't one of the
    /// entry's other credited artists.
    pub artist_id: Option<i64>,
    pub name: String,
    pub artist_name: String,
    pub role: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attributes: Vec<String>,
    /// The providers stating it; `manual` for the user's own.
    pub sources: Vec<String>,
    /// No source states it; it is read into one's unsaid role.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub guessed: bool,
    /// Only known from the song's original version.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub inherited: bool,
    /// Read by an LLM from a video's description; no provider states the
    /// role.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub from_description: bool,
    /// A `from_description` composer from a bare "Music:", which often names
    /// the band, not the writer.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub weak_label: bool,
}

pub fn role_sort_rank(role: &str) -> usize {
    match role.to_ascii_lowercase().as_str() {
        "composer" => 0,
        "lyricist" => 1,
        "writer" => 2,
        "arranger" => 3,
        "instrument arranger" => 4,
        "vocal" => 5,
        "featuring" => 6,
        "performer" => 7,
        "instrument" => 8,
        "producer" => 9,
        "programming" => 10,
        "remixer" => 11,
        "recording" => 12,
        "mix" => 13,
        "mastering" => 14,
        "engineer" => 15,
        "illustration" => 16,
        "animation" => 17,
        "artwork" => 18,
        "design" => 19,
        "video director" => 20,
        _ => 100,
    }
}

/// A name for comparing how sources write it: width, case, spaces and
/// punctuation don't count.
pub(crate) fn name_key(name: &str) -> String {
    compact_normalized(name.strip_suffix(" - Topic").unwrap_or(name))
}

/// Non-main role credits on `entry_id`'s component (composer, lyricist,
/// vocals, instruments, mix, etc.), deduplicated per `(role, artist)` across
/// sources and ordered by role priority. A name a source only states as text
/// counts as the artist it is written like, if exactly one of the entry's
/// credited artists goes by it, or else one of their members; otherwise it is
/// shown without one.
pub async fn entry_role_credits(db: &MusicDb, entry_id: i64) -> anyhow::Result<Vec<RoleCredit>> {
    role_credits(db, entry_id, true).await
}

/// [`entry_role_credits`], with or without what was read from descriptions.
pub(crate) async fn role_credits(
    db: &MusicDb,
    entry_id: i64,
    descriptions: bool,
) -> anyhow::Result<Vec<RoleCredit>> {
    let groups = db.display_groups(&[entry_id]).await?;
    let mut out =
        role_credits_of(db, &[(entry_id, groups.members(entry_id))], descriptions).await?;
    Ok(out.remove(&entry_id).unwrap_or_default())
}

/// [`role_credits`] of many entries, each given with the members of its
/// soft-identity component, at the cost of one: every lookup is batched.
pub(crate) async fn role_credits_of(
    db: &MusicDb,
    entries: &[(i64, Vec<i64>)],
    descriptions: bool,
) -> anyhow::Result<HashMap<i64, Vec<RoleCredit>>> {
    let members: Vec<i64> = entries.iter().flat_map(|(_, m)| m.clone()).collect();
    let sources = db.source_rows_by_entry_ids(&members).await?;
    let mut all_pairs: Vec<(String, String)> = sources
        .iter()
        .map(|s| (s.source.clone(), s.identifier.clone()))
        .collect();
    all_pairs.sort();
    all_pairs.dedup();
    if all_pairs.is_empty() {
        return Ok(HashMap::new());
    }
    let described = if descriptions {
        db.description_credits(&all_pairs).await?
    } else {
        Vec::new()
    };
    let mut rows: Vec<_> = db
        .credit_rows_for_track_pairs(&all_pairs)
        .await?
        .into_iter()
        .map(|row| {
            let extra = row
                .extra
                .as_deref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                .unwrap_or(serde_json::Value::Null);
            (row, extra)
        })
        .collect();
    rows.sort_by(|(a, ax), (b, bx)| {
        (a.source != "musicbrainz")
            .cmp(&(b.source != "musicbrainz"))
            .then_with(|| (&a.source, &a.identifier).cmp(&(&b.source, &b.identifier)))
            .then_with(|| {
                ax["index"]
                    .as_i64()
                    .unwrap_or(i64::MAX)
                    .cmp(&bx["index"].as_i64().unwrap_or(i64::MAX))
            })
            .then_with(|| a.id.cmp(&b.id))
    });

    // Each entry's own slice of what was read above.
    struct Group<'a> {
        id: i64,
        members: &'a [i64],
        pairs: HashSet<(String, String)>,
        text_credits: Vec<(&'a str, &'a TextCredit)>,
        named: bool,
    }
    let mut groups = Vec::with_capacity(entries.len());
    for (id, members) in entries {
        let own: Vec<_> = sources
            .iter()
            .filter(|s| members.contains(&s.entry_id))
            .collect();
        let pairs: HashSet<(String, String)> = own
            .iter()
            .map(|s| (s.source.clone(), s.identifier.clone()))
            .collect();
        let mut text_credits: Vec<(&str, &TextCredit)> = own
            .iter()
            .flat_map(|s| s.text_credits.iter().map(|c| (s.source.as_str(), c)))
            .collect();
        text_credits.sort_by_key(|(source, _)| gives_way(source));
        // Whether a name stated as text has to be recognised.
        let named = !text_credits.is_empty()
            || described
                .iter()
                .any(|c| pairs.contains(&(c.source.clone(), c.identifier.clone())));
        groups.push(Group {
            id: *id,
            members,
            pairs,
            text_credits,
            named,
        });
    }
    // The main artists are only here to recognise names in text.
    let named_pairs: HashSet<&(String, String)> = groups
        .iter()
        .filter(|g| g.named)
        .flat_map(|g| &g.pairs)
        .collect();
    rows.retain(|(row, _)| {
        !row.main_artist || named_pairs.contains(&(row.source.clone(), row.identifier.clone()))
    });
    if rows.is_empty() && named_pairs.is_empty() {
        return Ok(HashMap::new());
    }

    let mut artist_pairs: Vec<(String, String)> = rows
        .iter()
        .map(|(c, _)| (c.artist_source.clone(), c.artist_identifier.clone()))
        .collect();
    artist_pairs.sort();
    artist_pairs.dedup();
    let artist_of_pair: HashMap<(String, String), i64> = db
        .source_rows_for_pairs(&artist_pairs)
        .await?
        .into_iter()
        .map(|s| ((s.source, s.identifier), s.entry_id))
        .collect();
    let candidate_ids: Vec<i64> = artist_of_pair.values().copied().collect();
    let artist_ids: Vec<i64> = db
        .entry_rows_by_ids(&candidate_ids)
        .await?
        .into_iter()
        .filter(|e| e.entry_type == "artist")
        .map(|e| e.id)
        .collect();
    let artists = entry_summaries(db, &artist_ids).await?;
    let overrides = db.credit_display_names(&members).await?;

    let credited = if named_pairs.is_empty() {
        CreditedArtists::default()
    } else {
        CreditedArtists::load(db, artists.values())
            .await?
            .named(db)
            .await?
    };
    let text_pairs: Vec<(String, String)> =
        named_pairs.iter().map(|pair| (*pair).clone()).collect();
    let hidden_keys = db.hidden_credits(&text_pairs).await?;
    let described_artists: Vec<_> = described
        .iter()
        .flat_map(|c| c.artist.iter().cloned().chain(handle_pairs(&c.name)))
        .collect();
    let described_entry: HashMap<_, _> = db
        .source_rows_for_pairs(&described_artists)
        .await?
        .into_iter()
        .map(|s| ((s.source, s.identifier), s.entry_id))
        .collect();
    let described_ids: Vec<i64> = described_entry.values().copied().collect();
    let mut known = entry_summaries(db, &described_ids).await?;
    known.retain(|_, a| a.entry_type == "artist");

    let mut result = HashMap::with_capacity(groups.len());
    for group in &groups {
        let members = group.members;
        let mut index: HashMap<(String, bool, i64), usize> = HashMap::new();
        let mut out: Vec<RoleCredit> = Vec::new();
        let mut here: HashSet<i64> = HashSet::new();
        for (row, extra) in &rows {
            if !group
                .pairs
                .contains(&(row.source.clone(), row.identifier.clone()))
            {
                continue;
            }
            let Some(artist) = artist_of_pair
                .get(&(row.artist_source.clone(), row.artist_identifier.clone()))
                .and_then(|id| artists.get(id))
            else {
                continue;
            };
            let canonical_artist_id = canonical_id(artist);
            here.insert(canonical_artist_id);
            if row.main_artist {
                continue;
            }
            let artist_name = artist.title.clone().unwrap_or_default();
            let chosen = credit_name(&overrides, members, artist);
            let credited_name = extra["credited_name"].as_str().filter(|n| !n.is_empty());
            let display_name = chosen.or(credited_name).unwrap_or(&artist_name).to_owned();

            let source = if row.manual { "manual" } else { &row.source };
            for stated in stated_roles(source, &row.role, extra) {
                let (guessed, inherited) = (stated.guessed, stated.inherited);
                let (role, attrs) = (stated.role, stated.attributes);
                let key = (
                    role.to_ascii_lowercase(),
                    only_backs(&attrs),
                    canonical_artist_id,
                );
                if let Some(&pos) = index.get(&key) {
                    let existing = &mut out[pos];
                    existing.guessed &= guessed;
                    existing.inherited &= inherited;
                    for attr in &attrs {
                        push_unique_ci(&mut existing.attributes, attr);
                    }
                    if !existing.sources.iter().any(|s| s == source) {
                        existing.sources.push(source.to_owned());
                    }
                } else {
                    let pos = out.len();
                    index.insert(key, pos);
                    out.push(RoleCredit {
                        artist_id: Some(canonical_artist_id),
                        name: display_name.clone(),
                        artist_name: artist_name.clone(),
                        role,
                        attributes: attrs,
                        sources: vec![source.to_owned()],
                        guessed,
                        inherited,
                        from_description: false,
                        weak_label: false,
                    });
                }
            }
        }

        if group.named {
            let pairs: Vec<_> = group.pairs.iter().cloned().collect();
            let hides = hidden_keys.iter().any(|k| {
                group
                    .pairs
                    .contains(&(k.source.clone(), k.identifier.clone()))
            });
            let hidden = if hides {
                HiddenRoles::load(db, &pairs).await?
            } else {
                HiddenRoles::default()
            };
            for (source, credit) in &group.text_credits {
                let artist = credited.find(&credit.name, &here);
                add_text_credit(
                    source,
                    credit,
                    artist,
                    &hidden,
                    |a| credit_name(&overrides, members, a),
                    &mut out,
                );
            }
            let described: Vec<DescriptionCredit> = described
                .iter()
                .filter(|c| {
                    group
                        .pairs
                        .contains(&(c.source.clone(), c.identifier.clone()))
                })
                .cloned()
                .collect();
            if !described.is_empty() {
                let known_as = |pair: &(String, String)| {
                    described_entry.get(pair).and_then(|id| known.get(id))
                };
                add_description_credits(&described, &hidden, &mut out, |c| {
                    // A handle is one channel's. Else someone on the song
                    // first, then the only one so named.
                    handle_pairs(&c.name)
                        .iter()
                        .find_map(known_as)
                        .or_else(|| credited.find(&c.name, &here))
                        .or_else(|| c.artist.as_ref().and_then(known_as))
                });
            }
        }

        sort_by_role(&mut out, |c| &c.role);
        result.insert(group.id, out);
    }
    Ok(result)
}

/// Writers first, then performers, then the rest.
pub(crate) fn sort_by_role<T>(credits: &mut [T], role: impl Fn(&T) -> &String) {
    credits.sort_by(|a, b| {
        let (a, b) = (role(a), role(b));
        role_sort_rank(a)
            .cmp(&role_sort_rank(b))
            .then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
    });
}

/// The roles a description's credit can't add on `entry_id`'s song: those
/// the user or a provider states, and those the user hid a credit of.
pub(crate) async fn stated_roles_of(
    db: &MusicDb,
    entry_id: i64,
) -> anyhow::Result<HashSet<String>> {
    let mut out: HashSet<String> = role_credits(db, entry_id, false)
        .await?
        .into_iter()
        .map(|c| c.role.to_ascii_lowercase())
        .collect();
    let members = component_members(db, entry_id).await?;
    let pairs: Vec<(String, String)> = db
        .source_rows_by_entry_ids(&members)
        .await?
        .into_iter()
        .map(|s| (s.source, s.identifier))
        .collect();
    let hidden = HiddenRoles::load(db, &pairs).await?;
    out.extend(hidden.roles.into_iter().map(|(role, _)| role));
    Ok(out)
}

/// The anime uses of `entry_id`'s song, over its soft-identity component.
pub async fn entry_anime(db: &MusicDb, entry_id: i64) -> anyhow::Result<Vec<AnimeSong>> {
    let members = component_members(db, entry_id).await?;
    let pairs: Vec<(String, String)> = db
        .source_rows_by_entry_ids(&members)
        .await?
        .into_iter()
        .map(|s| (s.source, s.identifier))
        .collect();
    Ok(db.anime_of_pairs(&pairs).await?)
}

/// The id an artist's soft-identity component goes by.
pub fn canonical_id(artist: &EntrySummary) -> i64 {
    artist
        .soft_linked_ids
        .iter()
        .copied()
        .fold(artist.entry_id, i64::min)
}

/// The roles the user hid, as shown, by artist: a source stating the same as
/// text doesn't bring them back.
#[derive(Default)]
pub struct HiddenRoles {
    roles: HashSet<(String, i64)>,
    /// Who they were hidden from. Often credited with nothing else, so not
    /// among the entry's own.
    artists: CreditedArtists,
    ids: HashSet<i64>,
}

impl HiddenRoles {
    /// Whether the user hid anyone's `role` here.
    fn hides_role(&self, role: &str) -> bool {
        self.roles
            .iter()
            .any(|(hidden, _)| hidden.eq_ignore_ascii_case(role))
    }

    pub async fn load(db: &MusicDb, pairs: &[(String, String)]) -> anyhow::Result<Self> {
        let keys = db.hidden_credits(pairs).await?;
        if keys.is_empty() {
            return Ok(Self::default());
        }
        let artist_pairs: Vec<_> = keys
            .iter()
            .map(|key| (key.artist_source.clone(), key.artist_identifier.clone()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let entry_of_pair: HashMap<_, _> = db
            .source_rows_for_pairs(&artist_pairs)
            .await?
            .into_iter()
            .map(|s| ((s.source, s.identifier), s.entry_id))
            .collect();
        let entry_ids: Vec<i64> = entry_of_pair.values().copied().collect();
        let mut artists = entry_summaries(db, &entry_ids).await?;
        artists.retain(|_, a| a.entry_type == "artist");
        let mut roles = HashSet::new();
        for key in keys {
            let Some(artist) = entry_of_pair
                .get(&(key.artist_source, key.artist_identifier))
                .and_then(|id| artists.get(id))
            else {
                continue;
            };
            for stated in stated_roles(&key.source, &key.role, &serde_json::Value::Null) {
                roles.insert((stated.role.to_ascii_lowercase(), canonical_id(artist)));
            }
        }
        Ok(Self {
            roles,
            ids: artists.values().map(canonical_id).collect(),
            artists: CreditedArtists::load(db, artists.values())
                .await?
                .named(db)
                .await?,
        })
    }

    /// Whether the user hid anyone's `role` here.
    pub fn any_of(&self, role: &str) -> bool {
        self.roles
            .iter()
            .any(|(hidden, _)| hidden.eq_ignore_ascii_case(role))
    }

    /// `contains`, for a credit that has only its artist's id.
    pub fn hides(&self, role: &str, artist_id: Option<i64>, name: &str) -> bool {
        match artist_id {
            Some(id) => self.roles.contains(&(role.to_ascii_lowercase(), id)),
            None => self.contains(role, None, name),
        }
    }

    /// Whether `role` is hidden for `artist`, or for the one hidden here who
    /// goes by `name` when it is no credited artist's.
    pub fn contains(&self, role: &str, artist: Option<&EntrySummary>, name: &str) -> bool {
        artist
            .or_else(|| self.artists.find(name, &self.ids))
            .is_some_and(|a| {
                self.roles
                    .contains(&(role.to_ascii_lowercase(), canonical_id(a)))
            })
    }
}

/// Adds what one line of text credits says to `out`.
fn add_text_credit<'a>(
    source: &str,
    credit: &TextCredit,
    artist: Option<&'a EntrySummary>,
    hidden: &HiddenRoles,
    chosen_name: impl Fn(&'a EntrySummary) -> Option<&'a str>,
    out: &mut Vec<RoleCredit>,
) {
    let key = name_key(&credit.name);
    if key.is_empty() {
        return;
    }
    let artist_id = artist.map(canonical_id);
    for stated in text_roles(&credit.role) {
        let (role, attributes) = (stated.role, stated.attributes);
        if hidden.contains(&role, artist, &credit.name) {
            continue;
        }
        let known = out.iter_mut().find(|c| {
            c.role.eq_ignore_ascii_case(&role)
                && only_backs(&c.attributes) == only_backs(&attributes)
                && match artist_id {
                    Some(id) => c.artist_id == Some(id),
                    None => name_key(&c.name) == key || name_key(&c.artist_name) == key,
                }
        });
        if let Some(known) = known {
            for attr in &attributes {
                push_unique_ci(&mut known.attributes, attr);
            }
            if !known.sources.iter().any(|s| s == source) {
                known.sources.push(source.to_owned());
            }
            continue;
        }
        // Another source, or the user's hiding one, already decides it.
        if gives_way(source)
            && (hidden.any_of(&role)
                || out.iter().any(|c| {
                    c.role.eq_ignore_ascii_case(&role) && !c.sources.iter().all(|s| gives_way(s))
                }))
        {
            continue;
        }
        out.push(RoleCredit {
            artist_id,
            name: artist
                .and_then(&chosen_name)
                .unwrap_or(&credit.name)
                .to_owned(),
            artist_name: artist
                .and_then(|a| a.title.clone())
                .unwrap_or_else(|| credit.name.clone()),
            role,
            attributes,
            sources: vec![source.to_owned()],
            guessed: false,
            inherited: false,
            from_description: false,
            weak_label: false,
        });
    }
}

/// The pairs of the channel a name that is only its YouTube handle (`@name`)
/// stands for: as written, and in the lower case most are stored in.
fn handle_pairs(name: &str) -> Vec<(String, String)> {
    let Some(handle) = name.trim().strip_prefix('@') else {
        return Vec::new();
    };
    if handle.is_empty() || handle.contains(|c: char| c.is_whitespace() || c == '/') {
        return Vec::new();
    }
    let mut handles = vec![handle.to_owned(), handle.to_lowercase()];
    handles.dedup();
    handles
        .into_iter()
        .map(|h| {
            (
                "youtube".to_owned(),
                format!("https://www.youtube.com/@{h}"),
            )
        })
        .collect()
}

/// Adds the credits read from descriptions, for the roles nothing else
/// states: the user's edits and every provider come first. A role the user
/// hid a credit of is theirs too.
fn add_description_credits<'a>(
    described: &[DescriptionCredit],
    hidden: &HiddenRoles,
    out: &mut Vec<RoleCredit>,
    artist_of: impl Fn(&DescriptionCredit) -> Option<&'a EntrySummary>,
) {
    let stated: HashSet<String> = out.iter().map(|c| c.role.to_ascii_lowercase()).collect();
    for credit in described {
        if stated.contains(&credit.role) || hidden.hides_role(&credit.role) {
            continue;
        }
        let artist = artist_of(credit);
        let artist_id = artist.map(canonical_id);
        let title = artist.and_then(|a| a.title.clone());
        // An artist's name reads better than their handle.
        let name = title
            .clone()
            .filter(|_| credit.name.trim().starts_with('@'))
            .unwrap_or_else(|| credit.name.clone());
        let key = name_key(&name);
        let known = out.iter_mut().find(|c| {
            c.role == credit.role
                && (artist_id.is_some() && c.artist_id == artist_id || name_key(&c.name) == key)
        });
        if let Some(known) = known {
            known.weak_label &= credit.weak;
            continue;
        }
        out.push(RoleCredit {
            artist_id,
            artist_name: title.unwrap_or_else(|| name.clone()),
            name,
            role: credit.role.clone(),
            attributes: Vec::new(),
            sources: vec!["description".to_owned()],
            guessed: false,
            inherited: false,
            from_description: true,
            weak_label: credit.weak,
        });
    }
}

/// The artists credited on some entries with the members of the groups among
/// them, for telling who a name in text is and who belongs to whom. Artists
/// go by `canonical_id`.
#[derive(Default)]
pub struct CreditedArtists {
    artists: HashMap<i64, EntrySummary>,
    /// Empty without `named`.
    by_name: HashMap<String, Vec<i64>>,
    /// Each group's members: the library's artist, if it has them, and the
    /// name the group's source gives.
    members: HashMap<i64, Vec<(Option<i64>, String)>>,
}

impl CreditedArtists {
    pub async fn load(
        db: &MusicDb,
        credited: impl Iterator<Item = &EntrySummary>,
    ) -> anyhow::Result<Self> {
        let mut artists: HashMap<i64, EntrySummary> = credited
            .map(|artist| (canonical_id(artist), artist.clone()))
            .collect();
        let group_of_pair = Self::own_pairs(&artists);
        let pairs: Vec<_> = group_of_pair.keys().cloned().collect();
        let mut stated = Vec::new();
        for row in db.source_rows_for_pairs(&pairs).await? {
            let group = group_of_pair[&(row.source.clone(), row.identifier)];
            for member in row.members {
                stated.push((group, (row.source.clone(), member.identifier), member.name));
            }
        }
        let mut member_pairs: Vec<_> = stated.iter().map(|(_, pair, _)| pair.clone()).collect();
        member_pairs.sort();
        member_pairs.dedup();
        let entry_of_pair: HashMap<_, _> = db
            .source_rows_for_pairs(&member_pairs)
            .await?
            .into_iter()
            .map(|s| ((s.source, s.identifier), s.entry_id))
            .collect();
        let ids: Vec<i64> = entry_of_pair.values().copied().collect();
        let summaries = entry_summaries(db, &ids).await?;
        let mut members: HashMap<i64, Vec<(Option<i64>, String)>> = HashMap::new();
        for (group, pair, name) in stated {
            let artist = entry_of_pair
                .get(&pair)
                .and_then(|id| summaries.get(id))
                .filter(|a| a.entry_type == "artist");
            let id = artist.map(canonical_id);
            // A group wrongly merged with its member isn't its own.
            if id == Some(group) {
                continue;
            }
            if let Some(artist) = artist {
                artists
                    .entry(canonical_id(artist))
                    .or_insert_with(|| artist.clone());
            }
            members
                .entry(group)
                .or_default()
                .push((id, name_key(&name)));
        }
        Ok(Self {
            artists,
            by_name: HashMap::new(),
            members,
        })
    }

    fn own_pairs(artists: &HashMap<i64, EntrySummary>) -> HashMap<(String, String), i64> {
        artists
            .iter()
            .flat_map(|(id, a)| {
                a.sources
                    .iter()
                    .map(|s| ((s.source.clone(), s.identifier.clone()), *id))
            })
            .collect()
    }

    /// Adds the names they go by, for `find`.
    pub async fn named(mut self, db: &MusicDb) -> anyhow::Result<Self> {
        let artist_of_pair = Self::own_pairs(&self.artists);
        let pairs: Vec<_> = artist_of_pair.keys().cloned().collect();
        let aliases = db.alias_rows_for_pairs(&pairs).await?;
        let named = aliases.into_iter().map(|alias| {
            let id = artist_of_pair[&(alias.source, alias.identifier)];
            (name_key(&alias.name), id)
        });
        let known_as = self.members.values().flatten();
        let known_as = known_as.filter_map(|(id, name)| Some((name.clone(), (*id)?)));
        for (name, id) in named.chain(known_as) {
            let ids = self.by_name.entry(name).or_default();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        Ok(self)
    }

    /// The artist going by `name`: one of `here`, or else a member of one of
    /// them. `None` when nobody does, or more than one.
    pub fn find(&self, name: &str, here: &HashSet<i64>) -> Option<&EntrySummary> {
        let named = self.by_name.get(&name_key(name))?;
        let is_member = |id: &i64| {
            here.iter()
                .filter_map(|group| self.members.get(group))
                .flatten()
                .any(|(member, _)| *member == Some(*id))
        };
        let credited: Vec<_> = named.iter().filter(|id| here.contains(id)).collect();
        let found = if credited.is_empty() {
            named.iter().filter(|id| is_member(id)).collect()
        } else {
            credited
        };
        match found[..] {
            [id] => self.artists.get(id),
            _ => None,
        }
    }

    /// Which of `groups` the artist is in: by id, or by name for someone the
    /// library has no entry for.
    pub fn groups_of(&self, artist: Option<i64>, name: &str, groups: &[i64]) -> Vec<i64> {
        let name = name_key(name);
        groups
            .iter()
            .copied()
            .filter(|group| {
                self.members.get(group).is_some_and(|members| {
                    members.iter().any(|(id, known_as)| match artist {
                        Some(artist) => *id == Some(artist),
                        None => *known_as == name,
                    })
                })
            })
            .collect()
    }
}

/// Every distinct alias across `entry_id`'s soft-identity component, in
/// `pick_title`'s order of preference: the names a user can choose between
/// when renaming it.
pub async fn entry_aliases(db: &MusicDb, entry_id: i64) -> anyhow::Result<Vec<String>> {
    let members = component_members(db, entry_id).await?;
    let mut sources = db.source_rows_by_entry_ids(&members).await?;
    sources.sort_by_key(|s| s.source == "youtube");
    let pairs: Vec<(String, String)> = sources
        .iter()
        .map(|s| (s.source.clone(), s.identifier.clone()))
        .collect();
    let aliases = db.alias_rows_for_pairs(&pairs).await?;
    let rank: HashMap<&(String, String), usize> =
        pairs.iter().enumerate().map(|(i, p)| (p, i)).collect();
    let mut ordered: Vec<_> = aliases
        .iter()
        .map(|a| {
            let pair_rank = rank
                .get(&(a.source.clone(), a.identifier.clone()))
                .copied()
                .unwrap_or(usize::MAX);
            (!a.primary_alias, pair_rank, a.name.as_str())
        })
        .collect();
    ordered.sort();
    let mut names: Vec<String> = Vec::new();
    for (_, _, name) in ordered {
        if !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// Just the display title and component-wide sources of each of `ids` —
/// what `entry_summaries_with` computes for `title`/`sources`, without
/// resolving every edition sibling. `members_of` gives each id's
/// soft-identity members. For listings of hundreds of entries,
/// where some may sit in a huge edition group.
pub async fn entry_titles_by(
    db: &MusicDb,
    ids: &[i64],
    members_of: impl Fn(i64) -> Vec<i64>,
) -> anyhow::Result<HashMap<i64, (Option<String>, Vec<SourceRef>)>> {
    let expanded: Vec<i64> = ids
        .iter()
        .flat_map(|&id| members_of(id))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let source_rows = db.source_rows_by_entry_ids(&expanded).await?;
    let pairs: Vec<(String, String)> = source_rows
        .iter()
        .map(|s| (s.source.clone(), s.identifier.clone()))
        .collect();
    let alias_rows = db.alias_rows_for_pairs(&pairs).await?;
    let display_names = db.display_names(&expanded).await?;
    let mut aliases_by_pair: HashMap<(String, String), Vec<&crate::musicdb::AliasRow>> =
        HashMap::new();
    for a in &alias_rows {
        aliases_by_pair
            .entry((a.source.clone(), a.identifier.clone()))
            .or_default()
            .push(a);
    }
    let mut sources_by_entry: HashMap<i64, Vec<&crate::musicdb::SourceRow>> = HashMap::new();
    for s in &source_rows {
        sources_by_entry.entry(s.entry_id).or_default().push(s);
    }
    Ok(ids
        .iter()
        .map(|&id| {
            let members = members_of(id);
            let sources: Vec<&crate::musicdb::SourceRow> = members
                .iter()
                .flat_map(|m| sources_by_entry.get(m).cloned().unwrap_or_default())
                .collect();
            let title = chosen_name(&members, &display_names)
                .or_else(|| pick_title(&sources, &aliases_by_pair));
            let refs = sources.iter().map(|&s| SourceRef::from(s)).collect();
            (id, (title, refs))
        })
        .collect())
}

/// Resolve `ids` to display-ready summaries in a handful of batch queries
/// (not one round trip per id, nor one per soft-identity component). Title
/// picks a primary alias if any member's source has one, else the first
/// alias found across the component, else falls back to `source:identifier`.
pub async fn entry_summaries(
    db: &MusicDb,
    ids: &[i64],
) -> anyhow::Result<HashMap<i64, EntrySummary>> {
    let (projection, editions) = db.display_projections_around(ids).await?;
    entry_summaries_with(db, ids, &projection, &editions).await
}

/// `entry_summaries` over projections the caller already has — they must
/// cover `ids` (e.g. `display_projections_around` some superset of them).
pub async fn entry_summaries_with(
    db: &MusicDb,
    ids: &[i64],
    projection: &SoftIdentityProjection,
    editions: &EditionProjection,
) -> anyhow::Result<HashMap<i64, EntrySummary>> {
    summaries(db, ids, projection, editions, true).await
}

/// Entry metadata for the supplied ids, with each entry's own sources and
/// names and no identity or edition expansion.
pub async fn own_entry_summaries(
    db: &MusicDb,
    ids: &[i64],
) -> anyhow::Result<HashMap<i64, EntrySummary>> {
    entry_summaries_without_editions(
        db,
        ids,
        &SoftIdentityProjection::default(),
        &EditionProjection::default(),
    )
    .await
}

/// `entry_summaries_with` without `editions`, which is every sibling of
/// every id: quadratic over a song when `ids` are its versions (the
/// relations graph).
pub async fn entry_summaries_without_editions(
    db: &MusicDb,
    ids: &[i64],
    projection: &SoftIdentityProjection,
    editions: &EditionProjection,
) -> anyhow::Result<HashMap<i64, EntrySummary>> {
    summaries(db, ids, projection, editions, false).await
}

async fn summaries(
    db: &MusicDb,
    ids: &[i64],
    projection: &SoftIdentityProjection,
    editions: &EditionProjection,
    with_editions: bool,
) -> anyhow::Result<HashMap<i64, EntrySummary>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }

    // Resolve every requested id to its full soft-identity component (a
    // solo entry is its own one-member component), keyed by canonical id so
    // repeated requests for members of the same component don't redo work.
    // Also resolve every edition sibling's own component the same way —
    // `editions` only needs their *own* title (never a component-wide
    // union across editions), but that still means fetching their sources.
    let mut components: HashMap<i64, Vec<i64>> = HashMap::new();
    let fetch_component = |canonical: i64, components: &mut HashMap<i64, Vec<i64>>| {
        components.entry(canonical).or_insert_with(|| {
            projection
                .members_by_component
                .get(&canonical)
                .cloned()
                .unwrap_or_else(|| vec![canonical])
        });
    };
    for &id in ids {
        let canonical = projection.component_of(id).unwrap_or(id);
        fetch_component(canonical, &mut components);
        if !with_editions {
            continue;
        }
        for sibling in editions.members_of(canonical) {
            fetch_component(sibling, &mut components);
        }
    }
    let expanded_ids: Vec<i64> = components.values().flatten().copied().collect();

    let entry_rows = db.entry_rows_by_ids(&expanded_ids).await?;
    let source_rows = db.source_rows_by_entry_ids(&expanded_ids).await?;
    let pairs: Vec<(String, String)> = source_rows
        .iter()
        .map(|s| (s.source.clone(), s.identifier.clone()))
        .collect();
    let alias_rows = db.alias_rows_for_pairs(&pairs).await?;
    let display_names = db.display_names(&expanded_ids).await?;

    let mut aliases_by_pair: HashMap<(String, String), Vec<&crate::musicdb::AliasRow>> =
        HashMap::new();
    for a in &alias_rows {
        aliases_by_pair
            .entry((a.source.clone(), a.identifier.clone()))
            .or_default()
            .push(a);
    }
    let mut sources_by_entry: HashMap<i64, Vec<&crate::musicdb::SourceRow>> = HashMap::new();
    for s in &source_rows {
        sources_by_entry.entry(s.entry_id).or_default().push(s);
    }
    let entry_type_by_id: HashMap<i64, &str> = entry_rows
        .iter()
        .map(|e| (e.id, e.entry_type.as_str()))
        .collect();

    let mut out = HashMap::with_capacity(ids.len());
    for &id in ids {
        // Skip ids that don't actually exist — callers rely on absence from
        // the map to mean "not found" (404), not a synthesized empty entry.
        let Some(&entry_type) = entry_type_by_id.get(&id) else {
            continue;
        };
        let canonical = projection.component_of(id).unwrap_or(id);
        let Some(members) = components.get(&canonical) else {
            continue;
        };
        let member_sources: Vec<&crate::musicdb::SourceRow> = members
            .iter()
            .flat_map(|m| sources_by_entry.get(m).cloned().unwrap_or_default())
            .collect();

        let chosen = chosen_name(members, &display_names);
        let renamed = chosen.is_some();
        let title = chosen.or_else(|| pick_title(&member_sources, &aliases_by_pair));
        let release_date = earliest_release(&member_sources);

        let default_canonical = editions.default_member_of(canonical);
        let siblings = if with_editions {
            editions.members_of(canonical)
        } else {
            Vec::new()
        };
        let mut edition_list: Vec<EditionRef> = siblings
            .into_iter()
            .map(|sib| {
                let sib_members = components.get(&sib).cloned().unwrap_or_else(|| vec![sib]);
                let sib_sources: Vec<&crate::musicdb::SourceRow> = sib_members
                    .iter()
                    .flat_map(|m| sources_by_entry.get(m).cloned().unwrap_or_default())
                    .collect();
                let (kind, transformation) = editions
                    .edge_label(sib, default_canonical)
                    .map(|(kind, transformation)| {
                        (Some(kind.to_string()), transformation.map(str::to_string))
                    })
                    .unwrap_or((None, None));
                EditionRef {
                    entry_id: sib,
                    title: chosen_name(&sib_members, &display_names)
                        .or_else(|| pick_title(&sib_sources, &aliases_by_pair)),
                    kind,
                    transformation,
                    is_default: sib == default_canonical,
                    is_current: sib == canonical,
                    rank_target: editions.rank_target(sib),
                    release_date: earliest_release(&sib_sources),
                    source_kinds: sib_sources.iter().fold(Vec::new(), |mut kinds, s| {
                        if !kinds.contains(&s.source) {
                            kinds.push(s.source.clone());
                        }
                        kinds
                    }),
                    artists: Vec::new(),
                    artist_credit: None,
                    preferred_weight: 0,
                    playability: Playability::of(
                        sib_sources
                            .iter()
                            .map(|s| (s.source.as_str(), s.identifier.as_str())),
                    ),
                }
            })
            .collect();
        edition_list.sort_by_key(|ed| (edition_sort_rank(ed), ed.entry_id));

        out.insert(
            id,
            EntrySummary {
                entry_id: id,
                entry_type: entry_type.to_string(),
                title,
                renamed,
                release_date,
                sources: member_sources.iter().map(|&s| SourceRef::from(s)).collect(),
                soft_linked_ids: members.iter().copied().filter(|&m| m != id).collect(),
                members: members
                    .iter()
                    .map(|&m| {
                        let own_sources = sources_by_entry.get(&m).cloned().unwrap_or_default();
                        MemberSources {
                            entry_id: m,
                            title: pick_title(&own_sources, &aliases_by_pair),
                            sources: own_sources.iter().map(|&s| SourceRef::from(s)).collect(),
                        }
                    })
                    .collect(),
                editions: edition_list,
            },
        );
    }
    Ok(out)
}

/// Imported sources that can be registered through the same URL-based
/// path as the import form. The canonical pair must belong to this entry.
pub fn root_sources(entry: &EntrySummary) -> Vec<&SourceRef> {
    entry
        .members
        .iter()
        .find(|member| member.entry_id == entry.entry_id)
        .into_iter()
        .flat_map(|member| &member.sources)
        .filter(|source| {
            source.gone_at.is_none()
                && crate::providers::registry::canonicalize(&source.identifier).is_some_and(
                    |pair| {
                        pair.canonical_source_key == source.source
                            && pair.canonical_identifier == source.identifier
                    },
                )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::types::{Contribution, EntrySpecificData, EntryType};

    #[tokio::test]
    async fn text_credits_join_the_credited_artists() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let video = "https://youtu.be/video";
        let line = |role: &str, name: &str| TextCredit {
            role: role.into(),
            name: name.into(),
        };
        let singer = db.insert_entry(Some(EntryType::Artist)).await.unwrap();
        db.upsert_stub_pair("youtube", "channel", singer, None, None)
            .await
            .unwrap();
        db.insert_stub_alias("youtube", "channel", "Ｓｉｎｇ er - Topic", None)
            .await
            .unwrap();
        let track = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        let data = EntrySpecificData::Track {
            duration_ms: vec![],
            positions: Default::default(),
            songs: vec![],
            credits: vec![
                line("Arranger", "Someone Else"),
                line("Vocalist, Composer Lyricist", "SINGER"),
                line("Composer", "Someone Else"),
                line("Chorus", "Singer"),
            ],
        };
        db.upsert_pair("youtube", video, track, None, &data, None)
            .await
            .unwrap();
        let uploader = Contribution {
            role: "uploader".into(),
            main_artist: true,
            source: "youtube".into(),
            extra: serde_json::Value::Null,
        };
        db.insert_contribution("youtube", video, "youtube", "channel", &uploader, None)
            .await
            .unwrap();

        let shown: Vec<_> = entry_role_credits(&db, track)
            .await
            .unwrap()
            .into_iter()
            .map(|c| (c.role, c.name, c.artist_id))
            .collect();
        let expected = [
            ("composer", "SINGER", Some(singer)),
            ("composer", "Someone Else", None),
            ("lyricist", "SINGER", Some(singer)),
            ("arranger", "Someone Else", None),
            ("vocal", "SINGER", Some(singer)),
            ("vocal", "Singer", Some(singer)),
        ];
        assert_eq!(
            shown,
            expected.map(|(r, n, a)| (r.to_owned(), n.to_owned(), a))
        );

        // Hiding someone's only credit hides the same one stated as text.
        let other = db.insert_entry(Some(EntryType::Artist)).await.unwrap();
        db.upsert_stub_pair("discogs", "other", other, None, None)
            .await
            .unwrap();
        db.insert_stub_alias("discogs", "other", "Someone Else", None)
            .await
            .unwrap();
        let arranged = crate::musicdb::CreditKey {
            source: "youtube".into(),
            identifier: video.into(),
            artist_source: "discogs".into(),
            artist_identifier: "other".into(),
            role: "Arranged By".into(),
        };
        db.set_credits_hidden(&[arranged], true).await.unwrap();
        let shown = entry_role_credits(&db, track).await.unwrap();
        let shown: Vec<_> = shown
            .iter()
            .filter(|c| c.name == "Someone Else")
            .map(|c| (c.role.as_str(), c.artist_id))
            .collect();
        assert_eq!(shown, [("composer", None)]);
    }

    /// A band's own page says who is in it: a name in text links to a
    /// member the library has, unless a credited artist goes by it.
    #[tokio::test]
    async fn text_credits_find_a_groups_members() {
        use crate::providers::types::GroupMember;

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let member = |id: &str, name: &str| GroupMember {
            identifier: id.into(),
            name: name.into(),
        };
        let artist = async |id: &str, name: &str, members: Vec<GroupMember>| {
            let entry = db.insert_entry(Some(EntryType::Artist)).await.unwrap();
            let data = EntrySpecificData::Artist { members };
            db.upsert_pair("musicbrainz", id, entry, None, &data, None)
                .await
                .unwrap();
            let alias = crate::providers::types::Alias {
                name: name.into(),
                source: "musicbrainz".into(),
                primary: true,
                ..Default::default()
            };
            db.insert_aliases_for_pair("musicbrainz", id, &[alias], None)
                .await
                .unwrap();
            entry
        };
        let gom = artist("gom", "Gom", vec![]).await;
        let stranger = artist("stranger", "Shito", vec![]).await;
        let band = artist(
            "band",
            "HoneyWorks",
            vec![member("gom", "ゴム"), member("shito", "shito")],
        )
        .await;
        let summaries = entry_summaries(&db, &[band, stranger]).await.unwrap();
        let credited = CreditedArtists::load(&db, [&summaries[&band]].into_iter())
            .await
            .unwrap()
            .named(&db)
            .await
            .unwrap();
        let find = |name: &str, here: &[i64]| {
            credited
                .find(name, &here.iter().copied().collect())
                .map(|a| a.entry_id)
        };
        assert_eq!(find("GOM", &[band]), Some(gom));
        assert_eq!(find("ゴム", &[band]), Some(gom));
        assert_eq!(find("GOM", &[]), None);
        // The library has no entry for this one, and the artist elsewhere
        // of the same name isn't them.
        assert_eq!(find("shito", &[band]), None);
        assert_eq!(credited.groups_of(Some(gom), "Gom", &[band]), [band]);
        assert_eq!(credited.groups_of(None, "Shito", &[band]), [band]);
        assert!(
            credited
                .groups_of(Some(stranger), "Shito", &[band])
                .is_empty()
        );
        assert!(credited.groups_of(None, "Someone", &[band]).is_empty());
    }
}
