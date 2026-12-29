//! "Maybe the same?": the suggested artist joins a person answers
//! (docs/artist-page-links.md).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::musicdb::{IdentityJudgment, MusicDb, NewDedupFeedback};
use crate::pipeline::artist_links::{OpenSuggestion, open_suggestions};

use super::entries::{EntrySummary, SourceRef, entry_summaries};

type Pair = (String, String);

/// Songs shown for each side.
const SONGS: usize = 4;

#[derive(Serialize)]
pub struct Side {
    pub entry_id: i64,
    pub name: Option<String>,
    pub sources: Vec<SourceRef>,
    pub song_count: usize,
    pub songs: Vec<String>,
    pub followed: bool,
    pub in_nrs: bool,
}

#[derive(Serialize)]
pub struct Item {
    /// The stored accounts, which an answer names the suggestion by.
    pub a: Pair,
    pub b: Pair,
    pub kind: String,
    pub evidence: Value,
    pub skipped: bool,
    pub sides: [Side; 2],
}

#[derive(Serialize)]
pub struct Listing {
    pub total: usize,
    pub items: Vec<Item>,
}

/// A URL without what differs between two ways of writing it.
pub fn url_key(url: &str) -> &str {
    let url = url.trim().trim_end_matches('/');
    let url = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let url = url.strip_prefix("www.").unwrap_or(url);
    if url.starts_with("music.youtube") {
        &url["music.".len()..]
    } else {
        url
    }
}

/// A side as the ranking sees it.
#[derive(Default)]
struct Rank {
    followed: bool,
    in_nrs: bool,
    songs: BTreeMap<i64, Pair>,
}

/// The open suggestions: followed and NRS artists first, then by number of
/// songs, the skipped last. `nrs` holds the [`url_key`]s of NRS's entries;
/// with `of`, only those concerning that artist.
pub async fn list(
    db: &MusicDb,
    nrs: &HashSet<String>,
    of: Option<i64>,
    offset: usize,
    limit: usize,
) -> anyhow::Result<Listing> {
    let open = match of {
        Some(entry) => open_for(db, entry).await?,
        None => open_suggestions(db).await?,
    };
    let ids: Vec<i64> = open
        .iter()
        .flat_map(|s| [s.entries.0, s.entries.1])
        .collect();
    let summaries = entry_summaries(db, &ids).await?;

    let mut group_of_pair: HashMap<Pair, i64> = HashMap::new();
    let mut ranks: HashMap<i64, Rank> = HashMap::new();
    let followed: HashSet<String> = db
        .update_roots()
        .await?
        .into_iter()
        .flat_map(|r| {
            [
                url_key(&r.identifier).to_owned(),
                url_key(&r.url).to_owned(),
            ]
        })
        .collect();
    for s in &open {
        for (entry, group) in [(s.entries.0, s.groups.0), (s.entries.1, s.groups.1)] {
            let rank = ranks.entry(group).or_default();
            for source in summaries.get(&entry).into_iter().flat_map(|e| &e.sources) {
                let key = url_key(&source.identifier);
                rank.followed |= followed.contains(key);
                rank.in_nrs |= nrs.contains(key);
                group_of_pair.insert((source.source.clone(), source.identifier.clone()), group);
            }
        }
    }
    let accounts: Vec<Pair> = group_of_pair.keys().cloned().collect();
    for (artist, track, pair) in db.tracks_of_artists(&accounts).await? {
        if let Some(rank) = group_of_pair.get(&artist).and_then(|g| ranks.get_mut(g)) {
            rank.songs.entry(track).or_insert(pair);
        }
    }

    let weight = |s: &OpenSuggestion| {
        let sides = [s.groups.0, s.groups.1].map(|g| &ranks[&g]);
        (
            s.stored.skipped_at.is_some(),
            !sides.iter().any(|r| r.followed || r.in_nrs),
            std::cmp::Reverse(sides.iter().map(|r| r.songs.len()).sum::<usize>()),
        )
    };
    let mut order: Vec<&OpenSuggestion> = open.iter().collect();
    order.sort_by(|x, y| {
        weight(x)
            .cmp(&weight(y))
            .then_with(|| y.stored.score.total_cmp(&x.stored.score))
            .then_with(|| x.groups.cmp(&y.groups))
    });
    let shown: Vec<&OpenSuggestion> = order.into_iter().skip(offset).take(limit).collect();

    // Titles of the newest few songs of the sides shown, the newest first.
    let newest: BTreeSet<Pair> = shown
        .iter()
        .flat_map(|s| [s.groups.0, s.groups.1])
        .flat_map(|g| ranks[&g].songs.values().rev().take(SONGS * 3).cloned())
        .collect();
    let mut titles: HashMap<Pair, String> = HashMap::new();
    for (pair, name) in db
        .names_of_pairs(&newest.into_iter().collect::<Vec<_>>())
        .await?
    {
        titles.entry(pair).or_insert(name);
    }
    let side = |entry: i64, group: i64| {
        let summary: Option<&EntrySummary> = summaries.get(&entry);
        let rank = &ranks[&group];
        let mut songs: Vec<String> = Vec::new();
        for title in rank.songs.values().rev().filter_map(|p| titles.get(p)) {
            if songs.len() < SONGS && !songs.contains(title) {
                songs.push(title.clone());
            }
        }
        Side {
            entry_id: entry,
            name: summary.and_then(|s| s.title.clone()),
            sources: summary.map(|s| s.sources.clone()).unwrap_or_default(),
            song_count: rank.songs.len(),
            songs,
            followed: rank.followed,
            in_nrs: rank.in_nrs,
        }
    };
    Ok(Listing {
        total: open.len(),
        items: shown
            .iter()
            .map(|s| Item {
                a: s.stored.a.clone(),
                b: s.stored.b.clone(),
                kind: s.stored.kind.clone(),
                evidence: serde_json::from_str(&s.stored.evidence).unwrap_or_default(),
                skipped: s.stored.skipped_at.is_some(),
                sides: [side(s.entries.0, s.groups.0), side(s.entries.1, s.groups.1)],
            })
            .collect(),
    })
}

/// The open suggestions concerning the artist `entry`.
async fn open_for(db: &MusicDb, entry: i64) -> anyhow::Result<Vec<OpenSuggestion>> {
    let (projection, _) = db.display_projections_around(&[entry]).await?;
    let group = projection.component_of(entry).unwrap_or(entry);
    let members: HashSet<i64> = projection
        .members_by_component
        .get(&group)
        .map_or_else(|| HashSet::from([entry]), |m| m.iter().copied().collect());
    Ok(open_suggestions(db)
        .await?
        .into_iter()
        .filter(|s| members.contains(&s.entries.0) || members.contains(&s.entries.1))
        .collect())
}

pub async fn count_for(db: &MusicDb, entry: i64) -> anyhow::Result<usize> {
    Ok(open_for(db, entry).await?.len())
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Answer {
    Same,
    Different,
    Skip,
}

#[derive(Deserialize)]
pub struct Reply {
    pub a: Pair,
    pub b: Pair,
    pub answer: Answer,
}

/// Records an answer, or with `undo` takes it back. "Same" is a manual Link
/// and "Different" a manual Unlink (a barrier), each kept in
/// `dedup_feedback` with both accounts and what was shown. `false` if the
/// accounts are no longer in the library.
pub async fn answer(db: &MusicDb, reply: &Reply, undo: bool, now: i64) -> anyhow::Result<bool> {
    if reply.answer == Answer::Skip {
        db.set_suggestion_skipped(&reply.a, &reply.b, (!undo).then_some(now))
            .await?;
        return Ok(true);
    }
    let entries = db
        .entry_ids_by_pairs(&[reply.a.clone(), reply.b.clone()])
        .await?;
    let (Some(&a), Some(&b)) = (entries.get(&reply.a), entries.get(&reply.b)) else {
        return Ok(false);
    };
    let shown = db
        .artist_suggestions()
        .await?
        .into_iter()
        .find(|s| s.a == reply.a && s.b == reply.b);
    let (judgment, note) = match (undo, reply.answer) {
        (true, _) => (
            IdentityJudgment::Unsure,
            "\"maybe the same?\" answer undone",
        ),
        (false, Answer::Same) => (IdentityJudgment::Same, "\"maybe the same?\": same"),
        (false, _) => (
            IdentityJudgment::Different,
            "\"maybe the same?\": different",
        ),
    };
    if undo && reply.answer == Answer::Different {
        let (projection, _) = db.display_projections_around(&[a, b]).await?;
        let members = |e: i64| -> HashSet<i64> {
            let group = projection.component_of(e).unwrap_or(e);
            projection
                .members_by_component
                .get(&group)
                .map_or_else(|| HashSet::from([e]), |m| m.iter().copied().collect())
        };
        db.lift_identity_blocks(&[members(a), members(b)]).await?;
    }
    db.record_identity_feedback(NewDedupFeedback {
        entry_a: a,
        entry_b: b,
        judgment,
        origin: "manual".into(),
        model_version: None,
        probability: None,
        candidate_channels: Some("artist_suggestion".into()),
        features: None,
        evidence: shown.map(|s| {
            json!({
                "a": s.a,
                "b": s.b,
                "kind": s.kind,
                "score": s.score,
                "shown": serde_json::from_str::<Value>(&s.evidence).unwrap_or_default(),
            })
            .to_string()
        }),
        note: Some(note.into()),
        supersedes_id: None,
    })
    .await?;
    Ok(true)
}

#[cfg(test)]
mod tests;
