//! The edge's outbox: the ops its user made that the PC may not have
//! applied yet, in order (docs/plan-edge-server.md). It lives in a small
//! SQLite file of the edge's own, never in the library copy, which the next
//! snapshot replaces.
//!
//! Every op gets a sequence number and a UUID. The PC fetches the ops,
//! applies them, and records each UUID and the highest sequence it settled
//! (`MusicDb::edge_watermark`); that record comes back inside the next
//! snapshot, and the edge then drops the ops up to it. `epoch` names this
//! outbox: an edge set up afresh starts a new one, so its sequence numbers
//! can't be mistaken for the old one's.

use std::{
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Context as _;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{
    musicdb::EDGE_ID_BASE,
    player::{lastfm::EdgeUpdate, ops::Op},
};

/// One recorded op.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpRecord {
    pub seq: i64,
    pub uuid: String,
    /// Unix seconds, when the user made it.
    pub at: i64,
    pub op: Op,
}

pub struct Outbox {
    conn: Mutex<Connection>,
    epoch: String,
    /// Held across an edit's assign-apply-record, and across a snapshot
    /// swap's replay, so neither sees the other half done.
    lock: tokio::sync::Mutex<()>,
}

/// 128 random bits, as hex: op and outbox ids only need to be unique.
fn random_id() -> String {
    format!("{:016x}{:016x}", fastrand::u64(..), fastrand::u64(..))
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Outbox {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS scrobble_submission (
                 account TEXT NOT NULL, play_id INTEGER NOT NULL, payload TEXT NOT NULL,
                 status TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                 next_attempt_at INTEGER NOT NULL DEFAULT 0, last_error TEXT,
                 threshold REAL NOT NULL, PRIMARY KEY(account, play_id)
             );
             CREATE INDEX IF NOT EXISTS scrobble_listening
                 ON scrobble_submission(play_id) WHERE status='listening';
             CREATE INDEX IF NOT EXISTS scrobble_due
                 ON scrobble_submission(account, status, play_id);
             CREATE TABLE IF NOT EXISTS outbox (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 uuid TEXT NOT NULL UNIQUE,
                 at INTEGER NOT NULL,
                 op TEXT NOT NULL
             );",
        )?;
        let epoch: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = 'epoch'", [], |r| {
                r.get(0)
            })
            .optional()?;
        let epoch = match epoch {
            Some(e) => e,
            None => {
                let e = random_id();
                conn.execute(
                    "INSERT INTO meta (key, value) VALUES ('epoch', ?1), ('next_id', ?2)",
                    params![e, EDGE_ID_BASE.to_string()],
                )?;
                e
            }
        };
        Ok(Self {
            conn: Mutex::new(conn),
            epoch,
            lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    pub async fn write_lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.lock.lock().await
    }

    /// Gives `op`'s new rows ids, from a counter kept here so they're never
    /// handed out twice.
    pub fn assign_ids(&self, op: &mut Op) -> anyhow::Result<()> {
        let conn = self.conn.lock().expect("outbox lock");
        let mut next: i64 = conn
            .query_row("SELECT value FROM meta WHERE key = 'next_id'", [], |r| {
                r.get::<_, String>(0)
            })?
            .parse()?;
        let start = next;
        op.assign_ids(|| {
            let id = next;
            next += 1;
            id
        });
        if next != start {
            conn.execute(
                "UPDATE meta SET value = ?1 WHERE key = 'next_id'",
                params![next.to_string()],
            )?;
        }
        Ok(())
    }

    /// Records `op` after every op so far. A pending op it supersedes
    /// (`Op::supersedes`) is dropped.
    pub fn append(&self, op: &Op) -> anyhow::Result<OpRecord> {
        self.append_with_lastfm(op, None)
    }

    pub(super) fn append_with_lastfm(
        &self,
        op: &Op,
        update: Option<EdgeUpdate>,
    ) -> anyhow::Result<OpRecord> {
        let mut conn = self.conn.lock().expect("outbox lock");
        let tx = conn.transaction()?;
        if matches!(op, Op::PlayProgress { .. }) {
            let stale: Vec<i64> = {
                let mut stmt = tx.prepare(
                    "SELECT seq, op FROM outbox WHERE op LIKE '{\"op\":\"play_progress\"%'",
                )?;
                let rows =
                    stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
                rows.filter_map(Result::ok)
                    .filter(|(_, text)| {
                        serde_json::from_str::<Op>(text)
                            .is_ok_and(|earlier| op.supersedes(&earlier))
                    })
                    .map(|(seq, _)| seq)
                    .collect()
            };
            for seq in stale {
                tx.execute("DELETE FROM outbox WHERE seq = ?1", params![seq])?;
            }
        }
        let uuid = random_id();
        let at = now();
        tx.execute(
            "INSERT INTO outbox (uuid, at, op) VALUES (?1, ?2, ?3)",
            params![uuid, at, serde_json::to_string(op)?],
        )?;
        let seq = tx.last_insert_rowid();
        // Publish the claim and locally frozen payload together. A sync
        // can never observe a play with progress but no ownership marker.
        match update {
            Some(EdgeUpdate::Start {
                account,
                play_id,
                payload,
                threshold,
            }) => {
                tx.execute(
                    "INSERT INTO scrobble_submission(account,play_id,payload,status,threshold)
                     VALUES (?1,?2,?3,'listening',?4)",
                    params![account, play_id, payload, threshold],
                )?;
                let claim = Op::LastfmClaim { account, play_id };
                tx.execute(
                    "INSERT INTO outbox (uuid, at, op) VALUES (?1, ?2, ?3)",
                    params![random_id(), at, serde_json::to_string(&claim)?],
                )?;
            }
            Some(EdgeUpdate::Progress { play_id, seconds }) => {
                tx.execute(
                    "UPDATE scrobble_submission SET status='pending'
                     WHERE play_id=?1 AND status='listening' AND threshold<=?2",
                    params![play_id, seconds],
                )?;
            }
            None => {}
        }
        tx.commit()?;
        Ok(OpRecord {
            seq,
            uuid,
            at,
            op: op.clone(),
        })
    }

    /// The recorded ops after `seq`, in order.
    pub fn after(&self, seq: i64) -> anyhow::Result<Vec<OpRecord>> {
        let conn = self.conn.lock().expect("outbox lock");
        let mut stmt =
            conn.prepare("SELECT seq, uuid, at, op FROM outbox WHERE seq > ?1 ORDER BY seq")?;
        let rows = stmt.query_map(params![seq], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        rows.map(|row| {
            let (seq, uuid, at, op) = row?;
            Ok(OpRecord {
                seq,
                uuid,
                at,
                op: serde_json::from_str(&op).with_context(|| format!("outbox op {seq}"))?,
            })
        })
        .collect()
    }

    /// Forgets the ops up to `seq`: the PC has settled them.
    pub fn drop_through(&self, seq: i64) -> anyhow::Result<usize> {
        let conn = self.conn.lock().expect("outbox lock");
        Ok(conn.execute("DELETE FROM outbox WHERE seq <= ?1", params![seq])?)
    }

    pub fn pending(&self) -> anyhow::Result<i64> {
        let conn = self.conn.lock().expect("outbox lock");
        Ok(conn.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0))?)
    }

    /// A value the edge keeps between runs (the snapshot it serves, ...).
    pub fn get_meta(&self, key: &str) -> anyhow::Result<Option<String>> {
        let conn = self.conn.lock().expect("outbox lock");
        Ok(conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().expect("outbox lock");
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::ops::NewItem;

    fn progress(play_id: i64, seconds: f64) -> Op {
        Op::PlayProgress {
            play_id,
            listened_seconds: seconds,
            reporter: Some("r".into()),
        }
    }

    #[test]
    fn records_assigns_ids_and_drops_settled_ops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edge.db");
        let outbox = Outbox::open(&path).unwrap();
        let mut op = Op::PlaylistAdd {
            playlist_id: 1,
            items: vec![
                NewItem {
                    item_id: None,
                    source: "youtube".into(),
                    identifier: "https://youtu.be/a".into(),
                    title: None,
                },
                NewItem {
                    item_id: None,
                    source: "youtube".into(),
                    identifier: "https://youtu.be/b".into(),
                    title: None,
                },
            ],
            at: 5,
        };
        outbox.assign_ids(&mut op).unwrap();
        let Op::PlaylistAdd { items, .. } = &op else {
            unreachable!()
        };
        assert_eq!(items[0].item_id, Some(EDGE_ID_BASE));
        assert_eq!(items[1].item_id, Some(EDGE_ID_BASE + 1));
        let first = outbox.append(&op).unwrap();
        let second = outbox.append(&progress(9, 1.0)).unwrap();
        assert!(second.seq > first.seq);

        // The counter and the epoch survive a reopen.
        let epoch = outbox.epoch().to_owned();
        drop(outbox);
        let outbox = Outbox::open(&path).unwrap();
        assert_eq!(outbox.epoch(), epoch);
        let mut next = Op::PlaylistCreate {
            playlist_id: None,
            name: "x".into(),
            at: 1,
        };
        outbox.assign_ids(&mut next).unwrap();
        assert_eq!(
            next,
            Op::PlaylistCreate {
                playlist_id: Some(EDGE_ID_BASE + 2),
                name: "x".into(),
                at: 1
            }
        );

        assert_eq!(outbox.after(0).unwrap().len(), 2);
        assert_eq!(outbox.drop_through(first.seq).unwrap(), 1);
        let left = outbox.after(0).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].op, progress(9, 1.0));
    }

    #[test]
    fn later_progress_replaces_earlier() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::open(&dir.path().join("edge.db")).unwrap();
        outbox.append(&progress(1, 10.0)).unwrap();
        outbox.append(&progress(2, 10.0)).unwrap();
        outbox.append(&progress(1, 20.0)).unwrap();
        let ops: Vec<Op> = outbox.after(0).unwrap().into_iter().map(|r| r.op).collect();
        assert_eq!(ops, vec![progress(2, 10.0), progress(1, 20.0)]);
    }
}
