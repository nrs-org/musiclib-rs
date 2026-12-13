//! The shuffle mix's familiar side, as far as the server needs it: which
//! library tracks the NRS pool reaches, and how. The PC builds the pool from
//! NRS (`bin/server/nrs_pool.rs`); the edge gets the PC's pool document with
//! each snapshot. Both read it back here, from the same JSON shape the
//! player's `/api/library/nrs-pool` serves.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How an NRS score reaches a track.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    Track,
    Album,
    Artist,
}

impl Via {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "track" => Some(Self::Track),
            "album" => Some(Self::Album),
            "artist" => Some(Self::Artist),
            _ => None,
        }
    }
}

/// Familiar entry ids by the ways they're reached.
#[derive(Debug, Default)]
pub struct Familiar {
    by_via: HashMap<Via, HashSet<i64>>,
}

#[derive(Deserialize)]
struct PoolDoc {
    sources: Vec<SourceDoc>,
    tracks: Vec<TrackDoc>,
}

#[derive(Deserialize)]
struct SourceDoc {
    via: Via,
}

#[derive(Deserialize)]
struct TrackDoc {
    entry_id: i64,
    #[serde(default)]
    direct: Vec<usize>,
    #[serde(default)]
    albums: Vec<usize>,
    #[serde(default)]
    artists: Vec<(usize, bool)>,
}

impl Familiar {
    /// From a pool document (`NrsPool` serialized). Indices out of range
    /// are ignored.
    pub fn from_pool_json(pool: &Value) -> anyhow::Result<Self> {
        let doc: PoolDoc = serde_json::from_value(pool.clone())?;
        let mut by_via: HashMap<Via, HashSet<i64>> = HashMap::new();
        for track in &doc.tracks {
            let reached = track
                .direct
                .iter()
                .chain(&track.albums)
                .chain(track.artists.iter().map(|(i, _)| i))
                .filter_map(|i| doc.sources.get(*i));
            for source in reached {
                by_via.entry(source.via).or_default().insert(track.entry_id);
            }
        }
        Ok(Self { by_via })
    }

    /// Entry ids reached any of the ways `exclude` lists
    /// (`track,album,artist`, any subset).
    pub fn excluded(&self, exclude: &str) -> HashSet<i64> {
        let mut vias: Vec<Via> = exclude.split(',').filter_map(Via::parse).collect();
        vias.dedup();
        vias.iter()
            .filter_map(|via| self.by_via.get(via))
            .flatten()
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn excludes_by_the_ways_tracks_are_reached() {
        let pool = json!({
            "sources": [{ "via": "track" }, { "via": "album" }, { "via": "artist" }],
            "tracks": [
                { "entry_id": 1, "direct": [0], "albums": [], "artists": [] },
                { "entry_id": 2, "direct": [], "albums": [1], "artists": [[2, true]] },
                { "entry_id": 3, "direct": [], "albums": [], "artists": [[2, false], [9, true]] },
            ],
        });
        let familiar = Familiar::from_pool_json(&pool).unwrap();
        assert_eq!(familiar.excluded("track"), HashSet::from([1]));
        assert_eq!(familiar.excluded("album,artist"), HashSet::from([2, 3]));
        assert!(familiar.excluded("").is_empty());
        assert!(familiar.excluded("bogus").is_empty());
    }
}
