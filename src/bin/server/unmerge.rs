//! Unmerging an entry from the player: splitting off pairs that were merged
//! into it, by storing a dedup barrier (`barrier_group`) that keeps them
//! apart and regrouping the entry right away.
//!
//! - `GET /api/entries/{id}/identity` — the entry's pairs, the identity
//!   links between them (`pair_link`) with what stated each, and the
//!   barriers holding any of its pairs.
//! - `POST /api/entries/{id}/split` `{ "groups": [[{source, identifier}]] }`
//!   — store a barrier with one anchor per group, then regroup: each group
//!   becomes its own entry, the first keeping the entry's id. Pairs in no
//!   group are left to their links (the player's identity graph sends the
//!   bare web links it cut loose that way).
//! - `DELETE /api/barriers/{id}` — undo a barrier: delete it and regroup
//!   the entries its pairs are in, which merges back whatever links still
//!   join them.
//!
//! An unmerge pins both sides: each side's pairs stay together even if a
//! later re-import drops a link between them, until the barrier is undone.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use hyper::StatusCode;
use musiclib_rs::{
    musicdb::{BarrierGroupRow, LINKS_COMPLETE, MusicDb, UNLINK_ORIGIN},
    pipeline::dedup::regroup_entries,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    respond::{self, HyperResponse},
    state::AppState,
};

type Pair = (String, String);

#[derive(Deserialize)]
struct PairRef {
    source: String,
    identifier: String,
}

#[derive(Deserialize)]
struct SplitRequest {
    groups: Vec<Vec<PairRef>>,
}

fn internal(e: impl std::fmt::Display) -> HyperResponse {
    respond::error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        &e.to_string(),
    )
}

fn pair_json(pair: &Pair) -> Value {
    json!({ "source": pair.0, "identifier": pair.1 })
}

/// Each pair's own best name: primary first, then the oldest.
async fn names_of(db: &MusicDb, pairs: &[Pair]) -> anyhow::Result<HashMap<Pair, String>> {
    let mut best: HashMap<Pair, (bool, String)> = HashMap::new();
    for a in db.alias_rows_for_pairs(pairs).await? {
        let key = (a.source, a.identifier);
        if best
            .get(&key)
            .is_none_or(|(primary, _)| a.primary_alias && !primary)
        {
            best.insert(key, (a.primary_alias, a.name));
        }
    }
    Ok(best.into_iter().map(|(k, (_, n))| (k, n)).collect())
}

/// The barriers with a pair in `pairs`, each member with the entry it is in.
async fn barriers_touching(db: &MusicDb, pairs: &HashSet<Pair>) -> anyhow::Result<Vec<Value>> {
    let mut out = Vec::new();
    for group in db.barrier_groups().await? {
        // An unlink's record; the graph's Link undoes it.
        if group.origin == UNLINK_ORIGIN {
            continue;
        }
        if !group.anchors.values().flatten().any(|p| pairs.contains(p)) {
            continue;
        }
        out.push(barrier_json(db, &group).await?);
    }
    Ok(out)
}

async fn barrier_json(db: &MusicDb, group: &BarrierGroupRow) -> anyhow::Result<Value> {
    let mut anchors = Vec::new();
    for (name, members) in &group.anchors {
        let mut list = Vec::new();
        for pair in members {
            let entry_id = db.find_entry_id_by_pair(&pair.0, &pair.1).await?;
            list.push(json!({ "source": pair.0, "identifier": pair.1, "entry_id": entry_id }));
        }
        anchors.push(json!({ "name": name, "pairs": list }));
    }
    Ok(json!({
        "id": group.id,
        "name": group.name,
        "origin": group.origin,
        "created_at": group.created_at,
        "anchors": anchors,
    }))
}

/// `GET /api/entries/{id}/identity`.
pub async fn identity(state: &Arc<AppState>, entry_id: i64) -> HyperResponse {
    match identity_json(&state.db, entry_id).await {
        Ok(Some(body)) => respond::json(StatusCode::OK, body),
        Ok(None) => respond::not_found(),
        Err(e) => internal(e),
    }
}

async fn identity_json(db: &MusicDb, entry_id: i64) -> anyhow::Result<Option<Value>> {
    let rows = db.source_rows_by_entry_ids(&[entry_id]).await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let pairs: Vec<Pair> = rows
        .iter()
        .map(|r| (r.source.clone(), r.identifier.clone()))
        .collect();
    let names = names_of(db, &pairs).await?;
    let mut links: BTreeMap<(Pair, Pair), Vec<Value>> = BTreeMap::new();
    for row in db.links_among(&pairs).await? {
        links.entry(row.link).or_default().push(json!({
            "source": row.asserted_by.0,
            "identifier": row.asserted_by.1,
            "via": row.via,
        }));
    }
    let pair_set: HashSet<Pair> = pairs.iter().cloned().collect();
    Ok(Some(json!({
        "entry_id": entry_id,
        "links_complete": db.setting(LINKS_COMPLETE).await?.as_deref() == Some("1"),
        "pairs": rows
            .iter()
            .map(|r| {
                let pair = (r.source.clone(), r.identifier.clone());
                json!({
                    "source": r.source,
                    "identifier": r.identifier,
                    "name": names.get(&pair),
                    "fetched": r.fetched_at.is_some(),
                    "gone_at": r.gone_at,
                })
            })
            .collect::<Vec<_>>(),
        "links": links
            .into_iter()
            .map(|((a, b), stated_by)| json!({ "a": pair_json(&a), "b": pair_json(&b), "stated_by": stated_by }))
            .collect::<Vec<_>>(),
        "barriers": barriers_touching(db, &pair_set).await?,
    })))
}

/// `POST /api/entries/{id}/split`.
pub async fn split(state: &Arc<AppState>, entry_id: i64, body: &[u8]) -> HyperResponse {
    let req: SplitRequest = match serde_json::from_slice(body) {
        Ok(req) => req,
        Err(e) => return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string()),
    };
    let db = &state.db;
    let pairs: HashSet<Pair> = match db.pairs_by_entry_ids(&[entry_id]).await {
        Ok(pairs) if !pairs.is_empty() => pairs.into_iter().collect(),
        Ok(_) => return respond::not_found(),
        Err(e) => return internal(e),
    };
    let groups: Vec<Vec<Pair>> = req
        .groups
        .into_iter()
        .map(|g| {
            g.into_iter()
                .map(|p| (p.source, p.identifier))
                .collect::<Vec<_>>()
        })
        .filter(|g| !g.is_empty())
        .collect();
    if let Err(msg) = check_groups(entry_id, &pairs, &groups) {
        return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &msg);
    }
    match split_entry(state, entry_id, groups).await {
        Ok(body) => {
            state.playback.recredit();
            respond::json(StatusCode::OK, body)
        }
        Err(e) => internal(e),
    }
}

/// At least two groups, of the entry's own pairs, none in two groups.
fn check_groups(entry_id: i64, pairs: &HashSet<Pair>, groups: &[Vec<Pair>]) -> Result<(), String> {
    if groups.len() < 2 {
        return Err("split the entry's sources into two groups or more".into());
    }
    let mut seen = HashSet::new();
    for pair in groups.iter().flatten() {
        if !pairs.contains(pair) {
            return Err(format!("{}:{} is not in entry {entry_id}", pair.0, pair.1));
        }
        if !seen.insert(pair) {
            return Err(format!("{}:{} is in two groups", pair.0, pair.1));
        }
    }
    Ok(())
}

async fn split_entry(
    state: &Arc<AppState>,
    entry_id: i64,
    groups: Vec<Vec<Pair>>,
) -> anyhow::Result<Value> {
    let db = &state.db;
    let all: Vec<Pair> = groups.iter().flatten().cloned().collect();
    let names = names_of(db, &all).await?;
    let label = |side: &[Pair]| {
        side.iter()
            .find_map(|p| names.get(p).cloned())
            .unwrap_or_else(|| format!("{}:{}", side[0].0, side[0].1))
    };
    let labels: Vec<String> = groups.iter().map(|g| label(g)).collect();
    let name = format!("{} (entry {entry_id})", labels.join(" / "));
    let anchors: BTreeMap<String, Vec<Pair>> = groups
        .iter()
        .enumerate()
        .map(|(i, g)| (format!("group-{}", i + 1), g.clone()))
        .collect();
    let barrier_id = db.insert_barrier_group(&name, "ui", &anchors).await?;
    regroup_entries(&state.providers, db, &[entry_id], &groups[0]).await?;
    let mut entry_ids = Vec::new();
    for g in &groups {
        entry_ids.push(db.find_entry_id_by_pair(&g[0].0, &g[0].1).await?);
    }
    keep_apart(db, &entry_ids.iter().flatten().copied().collect::<Vec<_>>()).await?;
    Ok(json!({ "barrier_id": barrier_id, "entry_ids": entry_ids }))
}

/// The barrier keeps the parts' own pairs out of one entry; this also keeps
/// the parts from being linked again through a third entry.
async fn keep_apart(db: &MusicDb, entry_ids: &[i64]) -> anyhow::Result<()> {
    let types: HashMap<i64, _> = db
        .entry_rows_by_ids(entry_ids)
        .await?
        .into_iter()
        .map(|e| (e.id, e.entry_type))
        .collect();
    for (i, &a) in entry_ids.iter().enumerate() {
        for &b in &entry_ids[i + 1..] {
            if a != b && types.get(&a) == types.get(&b) {
                db.block_identity(a, b).await?;
            }
        }
    }
    Ok(())
}

/// `DELETE /api/barriers/{id}`.
pub async fn remove_barrier(state: &Arc<AppState>, id: &str) -> HyperResponse {
    let Ok(id) = id.parse::<i64>() else {
        return respond::error(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "id must be numeric",
        );
    };
    match remove(state, id).await {
        Ok(Some(body)) => {
            state.playback.recredit();
            respond::json(StatusCode::OK, body)
        }
        Ok(None) => respond::not_found(),
        Err(e) => internal(e),
    }
}

async fn remove(state: &Arc<AppState>, id: i64) -> anyhow::Result<Option<Value>> {
    let db = &state.db;
    let Some(group) = db.delete_barrier_group(id).await? else {
        return Ok(None);
    };
    let mut entries: Vec<i64> = Vec::new();
    for pair in group.anchors.values().flatten() {
        if let Some(entry) = db.find_entry_id_by_pair(&pair.0, &pair.1).await? {
            entries.push(entry);
        }
    }
    entries.sort_unstable();
    entries.dedup();
    // Undoing the Unmerge also drops what kept its parts apart.
    let mut parts = Vec::new();
    for pairs in group.anchors.values() {
        let mut part = HashSet::new();
        for pair in pairs {
            part.extend(db.find_entry_id_by_pair(&pair.0, &pair.1).await?);
        }
        parts.push(part);
    }
    db.lift_identity_blocks(&parts).await?;
    regroup_entries(&state.providers, db, &entries, &[]).await?;
    let mut now: Vec<i64> = Vec::new();
    for pair in group.anchors.values().flatten() {
        if let Some(entry) = db.find_entry_id_by_pair(&pair.0, &pair.1).await? {
            now.push(entry);
        }
    }
    now.sort_unstable();
    now.dedup();
    Ok(Some(json!({ "removed": id, "entries": now })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(id: &str) -> Pair {
        ("musicbrainz".into(), id.into())
    }

    #[test]
    fn check_groups_wants_two_disjoint_groups_of_own_pairs() {
        let pairs: HashSet<Pair> = ["a", "b", "c"].into_iter().map(pair).collect();
        assert!(check_groups(1, &pairs, &[vec![pair("a")], vec![pair("b")]]).is_ok());
        assert!(check_groups(1, &pairs, &[vec![pair("a"), pair("b"), pair("c")]]).is_err());
        assert!(check_groups(1, &pairs, &[vec![pair("a")], vec![pair("z")]]).is_err());
        assert!(check_groups(1, &pairs, &[vec![pair("a")], vec![pair("a"), pair("b")]]).is_err());
    }
}
