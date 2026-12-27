//! Storage for promoting name-only songs (`pipeline::promote`): which plays
//! there are, and which songs' imports failed. Nothing else is stored: what
//! to promote is selected afresh every run.

use std::collections::HashMap;

use sea_orm::{ConnectionTrait, Statement};

use super::{Error, MusicDb, PlayRow, retry_on_busy};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS promote_failure (
    source TEXT NOT NULL,
    identifier TEXT NOT NULL,
    attempts INTEGER NOT NULL,
    last_attempt_at INTEGER NOT NULL,
    last_error TEXT,
    PRIMARY KEY (source, identifier)
);";

/// A pair whose import gave no full data.
#[derive(Debug, Clone, PartialEq)]
pub struct PromoteFailure {
    pub attempts: i64,
    pub last_attempt_at: i64,
}

impl MusicDb {
    pub async fn all_plays(&self) -> Result<Vec<PlayRow>, Error> {
        let rows = self
            .db
            .query_all_raw(Statement::from_string(
                self.db.get_database_backend(),
                "SELECT id, entry_id, started_at, listened_seconds FROM play_event",
            ))
            .await?;
        rows.iter()
            .map(|r| {
                Ok(PlayRow {
                    id: r.try_get("", "id")?,
                    entry_id: r.try_get("", "entry_id")?,
                    started_at: r.try_get("", "started_at")?,
                    listened_seconds: r.try_get("", "listened_seconds")?,
                })
            })
            .collect()
    }

    pub async fn promote_failures(
        &self,
    ) -> Result<HashMap<(String, String), PromoteFailure>, Error> {
        let rows = self
            .db
            .query_all_raw(Statement::from_string(
                self.db.get_database_backend(),
                "SELECT source, identifier, attempts, last_attempt_at FROM promote_failure",
            ))
            .await?;
        rows.iter()
            .map(|r| {
                Ok((
                    (r.try_get("", "source")?, r.try_get("", "identifier")?),
                    PromoteFailure {
                        attempts: r.try_get("", "attempts")?,
                        last_attempt_at: r.try_get("", "last_attempt_at")?,
                    },
                ))
            })
            .collect()
    }

    pub async fn record_promote_failure(
        &self,
        pair: &(String, String),
        now: i64,
        error: &str,
    ) -> Result<(), Error> {
        self.promote_write(
            "INSERT INTO promote_failure (source, identifier, attempts, last_attempt_at, last_error)
             VALUES (?, ?, 1, ?, ?)
             ON CONFLICT (source, identifier) DO UPDATE SET attempts = attempts + 1,
                 last_attempt_at = excluded.last_attempt_at, last_error = excluded.last_error",
            vec![
                pair.0.clone().into(),
                pair.1.clone().into(),
                now.into(),
                error.into(),
            ],
        )
        .await
    }

    pub async fn clear_promote_failure(&self, pair: &(String, String)) -> Result<(), Error> {
        self.promote_write(
            "DELETE FROM promote_failure WHERE source = ? AND identifier = ?",
            vec![pair.0.clone().into(), pair.1.clone().into()],
        )
        .await
    }

    async fn promote_write(&self, sql: &str, values: Vec<sea_orm::Value>) -> Result<(), Error> {
        let _guard = self.write_lock.lock().await;
        retry_on_busy(|| async {
            self.db
                .execute_raw(Statement::from_sql_and_values(
                    self.db.get_database_backend(),
                    sql,
                    values.clone(),
                ))
                .await?;
            Ok(())
        })
        .await
    }
}
