//! What the radio sources share, for both server binaries: the request, a
//! radio track, finding the seed and matching a radio's tracks to library
//! entries. Importing what the library lacks is the PC server's job
//! (`bin/server/radio.rs`); the edge only matches (docs/radio.md).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::entries::component_members;
use crate::musicdb::MusicDb;

const DEFAULT_LIMIT: usize = 20;

#[derive(Deserialize)]
pub struct RadioRequest {
    pub seeds: Vec<i64>,
    #[serde(default)]
    pub skip: Vec<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub options: RadioOptions,
    /// A client-chosen id: the imports of every radio request sharing it
    /// go out as one ingest job, when the client posts `/api/radio/flush`
    /// with it (or a minute after the first one). None: imported at once.
    #[serde(default)]
    pub batch: Option<String>,
}

/// A profile's choices for its radio; see the module docs.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default)]
pub struct RadioOptions {
    pub signed_in: bool,
    pub import: bool,
    pub related: bool,
    pub fallback: bool,
}

impl Default for RadioOptions {
    fn default() -> Self {
        Self {
            signed_in: true,
            import: true,
            related: true,
            fallback: true,
        }
    }
}

impl RadioRequest {
    pub fn limit(&self) -> usize {
        self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, 100)
    }
}

/// One radio track, by its canonical source URL.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RadioTrack {
    pub url: String,
    pub name: Option<String>,
    pub artists: Vec<String>,
    pub album: Option<String>,
    /// Whether to import it when the library lacks it. Off for tracks that
    /// only count once in the library (youtube.com's related videos, which
    /// aren't all music).
    #[serde(skip)]
    pub import: bool,
}

/// The first of `seeds` with a live `source` identifier that `pick`
/// accepts in its identity component, preferring the seed's own sources:
/// `(entry, identifier, what pick returned)`.
pub async fn find_seed(
    db: &MusicDb,
    seeds: &[i64],
    source: &str,
    pick: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<Option<(i64, String, String)>> {
    for &seed in seeds {
        let members = component_members(db, seed).await?;
        let pairs: Vec<(String, String)> = db
            .pairs_by_entry_ids(&members)
            .await?
            .into_iter()
            .filter(|(s, id)| s == source && pick(id).is_some())
            .collect();
        let mut rows = db.source_rows_for_pairs(&pairs).await?;
        rows.retain(|r| r.gone_at.is_none());
        rows.sort_by_key(|r| (r.entry_id != seed, r.identifier.clone()));
        if let Some(row) = rows.into_iter().next() {
            let picked = pick(&row.identifier).expect("filtered to accepted identifiers");
            return Ok(Some((seed, row.identifier, picked)));
        }
    }
    Ok(None)
}

/// The library entries (by track URL) that hold a live source of `provider`
/// for each of `tracks`.
pub async fn in_library(
    db: &MusicDb,
    provider: &str,
    tracks: &[RadioTrack],
) -> anyhow::Result<HashMap<String, i64>> {
    let pairs: Vec<(String, String)> = tracks
        .iter()
        .map(|t| (provider.to_string(), t.url.clone()))
        .collect();
    Ok(db
        .source_rows_for_pairs(&pairs)
        .await?
        .into_iter()
        .filter(|r| r.gone_at.is_none())
        .map(|r| (r.identifier, r.entry_id))
        .collect())
}

/// The entries to recommend, in radio order: at most `req.limit()`, one per
/// edition group, none in the group of a `skip` entry or the seed.
pub async fn pick_entries(
    db: &MusicDb,
    tracks: &[RadioTrack],
    in_library: &HashMap<String, i64>,
    seed_entry: Option<i64>,
    req: &RadioRequest,
) -> anyhow::Result<Vec<i64>> {
    let mut ids: Vec<i64> = in_library.values().copied().collect();
    ids.extend(&req.skip);
    ids.extend(seed_entry);
    let groups = db.display_groups(&ids).await?;
    let mut taken: HashSet<i64> = req
        .skip
        .iter()
        .chain(seed_entry.as_ref())
        .map(|&id| groups.group_of(id))
        .collect();
    Ok(tracks
        .iter()
        .filter_map(|t| in_library.get(&t.url).copied())
        .filter(|&id| taken.insert(groups.group_of(id)))
        .take(req.limit())
        .collect())
}
