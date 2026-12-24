//! The PC's side of the edge sync (docs/plan-edge-server.md): applies the
//! edits the edge server recorded, through the same `ops::apply` the
//! player's own handlers use, and lists the ones it couldn't.
//!
//! - `POST /api/edge/apply` `{"epoch", "ops": [OpRecord, ...]}` applies the
//!   ops in sequence order: `{"watermark", "applied", "skipped",
//!   "rejected": [{"seq", "error"}], "stopped"}`. An op already applied
//!   (by UUID) is skipped, so a batch can be sent again. One that can't be
//!   applied (its playlist deleted here, profiles changed here since, ...)
//!   is rejected and recorded. One that failed in a way that might not
//!   recur stops the batch (`stopped`), so the watermark never passes an
//!   op that wasn't settled. The sync sends every batch, even an empty one:
//!   it also names the edge the next snapshot is for (`use_edge_epoch`).
//! - `GET /api/edge/rejected[?limit=]`: the most recent rejected ops.
//! - `GET /api/edge/watermark?epoch=`: the highest sequence settled.

use std::sync::Arc;

use bytes::Bytes;
use hyper::{Method, StatusCode};
use musiclib_rs::{
    musicdb::EdgeOpRecord,
    player::{
        ops::{self, Mode, Op, OpError, Outcome},
        outbox::OpRecord,
    },
};
use serde::Deserialize;
use serde_json::json;
use tracing::{info, warn};

use crate::{
    respond::{self, HyperResponse, parse_query},
    state::AppState,
};

pub fn handles(path: &str) -> bool {
    path.starts_with("/api/edge/")
}

pub async fn route(
    state: &Arc<AppState>,
    method: &Method,
    path: &str,
    body: Bytes,
) -> HyperResponse {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    match (method, path) {
        (&Method::POST, "/api/edge/apply") => apply_batch(state, &body).await,
        (&Method::GET, "/api/edge/rejected") => {
            let limit = parse_query(query)
                .get("limit")
                .and_then(|l| l.parse().ok())
                .unwrap_or(100);
            match state.db.rejected_edge_ops(limit).await {
                Ok(rows) => respond::json(StatusCode::OK, json!({ "rejected": rows })),
                Err(e) => respond::op_error(e.into()),
            }
        }
        (_, "/api/edge/apply" | "/api/edge/rejected") => respond::method_not_allowed(),
        _ => respond::not_found(),
    }
}

#[derive(Deserialize)]
struct Batch {
    epoch: String,
    ops: Vec<OpRecord>,
}

async fn apply_one(state: &Arc<AppState>, op: &Op) -> Result<(), OpError> {
    match op {
        #[cfg(feature = "nrs")]
        Op::NrsScore { request } => crate::nrs_bridge::score_from_edge(state, request).await,
        #[cfg(not(feature = "nrs"))]
        Op::NrsScore { .. } => Err(OpError::Invalid(
            "this server was built without the NRS extension".into(),
        )),
        op => match ops::apply(&state.core, op, Mode::FromEdge).await? {
            Outcome::NotFound => Err(OpError::Invalid("what it edits is gone".into())),
            _ => Ok(()),
        },
    }
}

async fn apply_batch(state: &Arc<AppState>, body: &[u8]) -> HyperResponse {
    let mut batch: Batch = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(e) => return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string()),
    };
    batch.ops.sort_by_key(|r| r.seq);
    if let Err(e) = state.db.use_edge_epoch(&batch.epoch).await {
        return respond::op_error(e.into());
    }
    let (mut applied, mut skipped) = (0usize, 0usize);
    let mut rejected = Vec::new();
    let mut stopped = None;
    for record in &batch.ops {
        match state.db.edge_op_seen(&record.uuid).await {
            Ok(true) => {
                skipped += 1;
                continue;
            }
            Ok(false) => {}
            Err(e) => {
                stopped = Some(e.to_string());
                break;
            }
        }
        let error = match apply_one(state, &record.op).await {
            Ok(()) => None,
            Err(OpError::Invalid(m)) => Some(m),
            Err(OpError::Internal(m)) => {
                warn!("edge op {} failed, stopping the batch: {m}", record.seq);
                stopped = Some(m);
                break;
            }
        };
        let text = serde_json::to_string(&record.op).unwrap_or_default();
        let recorded = state
            .db
            .record_edge_op(EdgeOpRecord {
                uuid: &record.uuid,
                epoch: &batch.epoch,
                seq: record.seq,
                rejected: error.as_deref(),
                op: &text,
                at: record.at,
            })
            .await;
        if let Err(e) = recorded {
            stopped = Some(e.to_string());
            break;
        }
        match error {
            None => applied += 1,
            Some(error) => {
                warn!("edge op {} rejected: {error}", record.seq);
                rejected.push(json!({ "seq": record.seq, "error": error }));
            }
        }
    }
    if applied > 0 {
        info!("applied {applied} edit(s) from the edge");
        // Playlists, preferences and names may have changed under queued
        // tracks.
        state.playback.recredit();
    }
    let watermark = match state.db.edge_watermark(&batch.epoch).await {
        Ok(w) => w,
        Err(e) => return respond::op_error(e.into()),
    };
    respond::json(
        StatusCode::OK,
        json!({
            "watermark": watermark,
            "applied": applied,
            "skipped": skipped,
            "rejected": rejected,
            "stopped": stopped,
        }),
    )
}
