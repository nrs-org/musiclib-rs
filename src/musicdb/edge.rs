//! Bookkeeping for edits made on the edge server (docs/plan-edge-server.md).
//!
//! The edge serves a copy of this DB and records the user's edits as ops;
//! the PC applies them here. Rows the edge creates (plays, playlists,
//! playlist items) get ids from a range of their own (`EDGE_ID_BASE` and
//! up), so later ops can name them before the PC has seen them.
//! `edge_id_map` records which row each became on the PC, and
//! `edge_op_applied` which ops were handled, so applying a batch twice
//! changes nothing. Both travel back to the edge with the next snapshot.
//!
//! An edge set up afresh hands out the same ids again, for other rows, so
//! `edge_id_map` only ever holds the ids of the edge syncing now
//! (`MusicDb::use_edge_epoch`). Other edges' ids wait in `edge_id_map_other`.

use sea_orm::{ConnectionTrait, EntityTrait, Statement};

use super::{Error, MusicDb, begin_write};

/// The `setting` naming the edge (outbox epoch) `edge_id_map` belongs to.
const EPOCH_SETTING: &str = "edge_id_map_epoch";

/// The first id the edge gives a row it creates. The PC's own ids never get
/// this high, and every id still fits a JavaScript number.
pub const EDGE_ID_BASE: i64 = 1 << 40;

pub(super) mod edge_id_map {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "edge_id_map")]
    pub struct Model {
        /// `play`, `playlist` or `playlist_item`.
        #[sea_orm(primary_key, auto_increment = false)]
        pub kind: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub edge_id: i64,
        pub local_id: i64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// The ids of edges other than the one syncing now, by outbox epoch.
pub(super) mod edge_id_map_other {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "edge_id_map_other")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub epoch: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub kind: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub edge_id: i64,
        pub local_id: i64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

pub(super) mod edge_op_applied {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "edge_op_applied")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub uuid: String,
        /// The edge outbox this op came from: a new edge starts a new one.
        #[sea_orm(indexed)]
        pub epoch: String,
        pub seq: i64,
        /// `applied` or `rejected`.
        pub status: String,
        pub error: Option<String>,
        /// The op as received, for looking into a rejection.
        pub op: String,
        pub applied_at: i64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// An edge op the PC couldn't apply.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RejectedEdgeOp {
    pub epoch: String,
    pub seq: i64,
    pub error: Option<String>,
    pub op: serde_json::Value,
    pub applied_at: i64,
}

/// What became of one edge op.
pub struct EdgeOpRecord<'a> {
    pub uuid: &'a str,
    pub epoch: &'a str,
    pub seq: i64,
    pub rejected: Option<&'a str>,
    pub op: &'a str,
    pub at: i64,
}

impl MusicDb {
    /// Makes `edge_id_map` hold the ids of the edge whose outbox is `epoch`.
    /// Call it before applying that edge's ops and before exporting a
    /// snapshot for it, even when it has no ops: a new edge must not start
    /// with an earlier edge's ids.
    pub async fn use_edge_epoch(&self, epoch: &str) -> Result<(), Error> {
        let _guard = self.write_lock.lock().await;
        let backend = self.db.get_database_backend();
        let txn = begin_write(&self.db).await?;
        // Before this setting existed, every id came from the edge whose
        // ops were applied.
        let current: Option<String> = txn
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT COALESCE(
                     (SELECT value FROM setting WHERE key = ?),
                     (SELECT epoch FROM edge_op_applied ORDER BY applied_at DESC, seq DESC LIMIT 1)
                 ) AS epoch",
                [EPOCH_SETTING.into()],
            ))
            .await?
            .map(|r| r.try_get("", "epoch"))
            .transpose()?
            .flatten();
        if let Some(current) = current.filter(|c| c != epoch) {
            for (sql, epoch) in [
                (
                    "INSERT OR REPLACE INTO edge_id_map_other (epoch, kind, edge_id, local_id)
                     SELECT ?, kind, edge_id, local_id FROM edge_id_map",
                    Some(current.as_str()),
                ),
                ("DELETE FROM edge_id_map", None),
                (
                    "INSERT INTO edge_id_map (kind, edge_id, local_id)
                     SELECT kind, edge_id, local_id FROM edge_id_map_other WHERE epoch = ?",
                    Some(epoch),
                ),
                ("DELETE FROM edge_id_map_other WHERE epoch = ?", Some(epoch)),
            ] {
                let values: Vec<sea_orm::Value> = epoch.map(Into::into).into_iter().collect();
                txn.execute_raw(Statement::from_sql_and_values(backend, sql, values))
                    .await?;
            }
        }
        txn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO setting (key, value) VALUES (?, ?)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [EPOCH_SETTING.into(), epoch.into()],
        ))
        .await?;
        txn.commit().await?;
        Ok(())
    }

    /// The row an edge-created id became on the PC, if the PC has applied
    /// the op that created it.
    pub async fn edge_mapped_id(&self, kind: &str, edge_id: i64) -> Result<Option<i64>, Error> {
        Ok(edge_id_map::Entity::find_by_id((kind.to_owned(), edge_id))
            .one(&self.db)
            .await?
            .map(|row| row.local_id))
    }

    pub async fn map_edge_id(&self, kind: &str, edge_id: i64, local_id: i64) -> Result<(), Error> {
        let _guard = self.write_lock.lock().await;
        self.db
            .execute_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "INSERT INTO edge_id_map (kind, edge_id, local_id) VALUES (?, ?, ?)
                 ON CONFLICT (kind, edge_id) DO UPDATE SET local_id = excluded.local_id",
                [kind.into(), edge_id.into(), local_id.into()],
            ))
            .await?;
        Ok(())
    }

    pub async fn edge_op_seen(&self, uuid: &str) -> Result<bool, Error> {
        Ok(edge_op_applied::Entity::find_by_id(uuid.to_owned())
            .one(&self.db)
            .await?
            .is_some())
    }

    pub async fn record_edge_op(&self, record: EdgeOpRecord<'_>) -> Result<(), Error> {
        let _guard = self.write_lock.lock().await;
        self.db
            .execute_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "INSERT INTO edge_op_applied (uuid, epoch, seq, status, error, op, applied_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?) ON CONFLICT (uuid) DO NOTHING",
                [
                    record.uuid.into(),
                    record.epoch.into(),
                    record.seq.into(),
                    if record.rejected.is_some() {
                        "rejected"
                    } else {
                        "applied"
                    }
                    .into(),
                    record.rejected.map(str::to_owned).into(),
                    record.op.into(),
                    record.at.into(),
                ],
            ))
            .await?;
        Ok(())
    }

    /// The highest op sequence of `epoch` handled here (0 for none): every
    /// op up to it is applied or rejected, since a batch stops at the first
    /// op it can't settle.
    pub async fn edge_watermark(&self, epoch: &str) -> Result<i64, Error> {
        let row = self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "SELECT COALESCE(MAX(seq), 0) AS seq FROM edge_op_applied WHERE epoch = ?",
                [epoch.into()],
            ))
            .await?;
        Ok(row.map(|r| r.try_get("", "seq")).transpose()?.unwrap_or(0))
    }

    /// The most recent rejected edge ops, newest first.
    pub async fn rejected_edge_ops(&self, limit: u64) -> Result<Vec<RejectedEdgeOp>, Error> {
        let rows = self
            .db
            .query_all_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "SELECT epoch, seq, error, op, applied_at FROM edge_op_applied
                 WHERE status = 'rejected' ORDER BY applied_at DESC, seq DESC LIMIT ?",
                [(limit as i64).into()],
            ))
            .await?;
        rows.iter()
            .map(|r| {
                let op: String = r.try_get("", "op")?;
                Ok(RejectedEdgeOp {
                    epoch: r.try_get("", "epoch")?,
                    seq: r.try_get("", "seq")?,
                    error: r.try_get("", "error")?,
                    op: serde_json::from_str(&op).unwrap_or(serde_json::Value::String(op)),
                    applied_at: r.try_get("", "applied_at")?,
                })
            })
            .collect()
    }

    /// The entry holding `(source, identifier)` now, if any.
    pub async fn entry_for_pair(
        &self,
        source: &str,
        identifier: &str,
    ) -> Result<Option<i64>, Error> {
        let rows = self
            .source_rows_for_pairs(&[(source.to_owned(), identifier.to_owned())])
            .await?;
        Ok(rows.first().map(|r| r.entry_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn db() -> MusicDb {
        MusicDb::new("sqlite::memory:").await.unwrap()
    }

    #[tokio::test]
    async fn maps_and_records_edge_ops() {
        let db = db().await;
        assert_eq!(db.edge_mapped_id("play", EDGE_ID_BASE).await.unwrap(), None);
        db.map_edge_id("play", EDGE_ID_BASE, 7).await.unwrap();
        assert_eq!(
            db.edge_mapped_id("play", EDGE_ID_BASE).await.unwrap(),
            Some(7)
        );

        assert_eq!(db.edge_watermark("e1").await.unwrap(), 0);
        let record = |uuid, seq, rejected| EdgeOpRecord {
            uuid,
            epoch: "e1",
            seq,
            rejected,
            op: "{\"op\":\"x\"}",
            at: 10,
        };
        db.record_edge_op(record("a", 1, None)).await.unwrap();
        db.record_edge_op(record("b", 2, Some("gone")))
            .await
            .unwrap();
        // A second record of the same op changes nothing.
        db.record_edge_op(record("b", 2, None)).await.unwrap();
        assert!(db.edge_op_seen("a").await.unwrap());
        assert!(!db.edge_op_seen("c").await.unwrap());
        assert_eq!(db.edge_watermark("e1").await.unwrap(), 2);
        assert_eq!(db.edge_watermark("e2").await.unwrap(), 0);
        let rejected = db.rejected_edge_ops(10).await.unwrap();
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].error.as_deref(), Some("gone"));
        assert_eq!(rejected[0].op["op"], "x");
    }

    /// Two edges hand out the same ids; each keeps its own mapping.
    #[tokio::test]
    async fn ids_are_kept_per_edge() {
        let db = db().await;
        // From before the epoch was recorded: known only from its ops.
        db.map_edge_id("play", EDGE_ID_BASE, 7).await.unwrap();
        db.record_edge_op(EdgeOpRecord {
            uuid: "a",
            epoch: "old",
            seq: 1,
            rejected: None,
            op: "{}",
            at: 10,
        })
        .await
        .unwrap();
        let mapped = || async { db.edge_mapped_id("play", EDGE_ID_BASE).await.unwrap() };

        db.use_edge_epoch("old").await.unwrap();
        assert_eq!(mapped().await, Some(7));
        db.use_edge_epoch("new").await.unwrap();
        assert_eq!(mapped().await, None);
        db.map_edge_id("play", EDGE_ID_BASE, 8).await.unwrap();
        db.use_edge_epoch("new").await.unwrap();
        assert_eq!(mapped().await, Some(8));
        db.use_edge_epoch("old").await.unwrap();
        assert_eq!(mapped().await, Some(7));
        db.use_edge_epoch("new").await.unwrap();
        assert_eq!(mapped().await, Some(8));
    }
}
