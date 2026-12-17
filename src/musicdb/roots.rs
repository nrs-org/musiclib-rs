//! Update roots: the URLs the library update walks, each with the fetch
//! options to walk it with (docs/plan-update-roots.md). A root is keyed by
//! its canonical pair, so the same channel entered as two URL forms is one
//! root; the URL as entered is kept for display.
//!
//! Removing a root only stops updating it: what it imported stays.

use sea_orm::{ActiveValue::Set, ConnectionTrait, EntityTrait, Statement};

use super::{Error, MusicDb, begin_write};

pub(super) mod update_root {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "update_root")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        /// As entered.
        pub url: String,
        /// The canonical pair; unique (`idx_update_root_pair`).
        pub source: String,
        pub identifier: String,
        /// A fetch-options file id (`<config_dir>/fetch_options/<id>.yaml`)
        /// and the entry point in it to start from.
        pub fetch_options_file: String,
        pub entry_point: String,
        pub enabled: bool,
        /// Unix seconds.
        pub added_at: i64,
        /// The last update that ran this root: when, `"ok"` or `"failed"`,
        /// the error, and its summary as JSON.
        pub last_run_at: Option<i64>,
        pub last_status: Option<String>,
        pub last_error: Option<String>,
        pub last_stats: Option<String>,
        /// The last full walk of this root (unix seconds), and the hash of
        /// its fetch options then. Between full walks, updates prune what
        /// earlier runs fetched (docs/plan-fast-update.md, Phase 3b).
        pub full_walk_at: Option<i64>,
        pub full_walk_hash: Option<String>,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// A tag on a root: free-form labels the player filters and updates roots
/// by. Tags exist only as the rows roots carry.
pub(super) mod update_root_tag {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "update_root_tag")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub root_id: i64,
        #[sea_orm(primary_key, auto_increment = false)]
        pub tag: String,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// `tag` implies `implies`: a root tagged `tag` counts as tagged `implies`
/// too, and whatever that implies in turn (like Hydrus's tag parents).
pub(super) mod update_root_tag_implication {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "update_root_tag_implication")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub tag: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub implies: String,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// Longest tag accepted, in characters.
const MAX_TAG_CHARS: usize = 200;

/// One root, with the library entry its pair is in, if it's been imported.
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateRootRow {
    pub id: i64,
    pub url: String,
    pub source: String,
    pub identifier: String,
    pub fetch_options_file: String,
    pub entry_point: String,
    /// Sorted.
    pub tags: Vec<String>,
    /// Tags the root's own imply, transitively, that it doesn't carry itself;
    /// sorted.
    pub implied_tags: Vec<String>,
    pub enabled: bool,
    pub added_at: i64,
    pub last_run_at: Option<i64>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
    pub last_stats: Option<String>,
    pub full_walk_at: Option<i64>,
    pub full_walk_hash: Option<String>,
    pub entry_id: Option<i64>,
}

/// A root to add. `source`/`identifier` must already be canonical.
#[derive(Debug, Clone, PartialEq)]
pub struct NewUpdateRoot {
    pub url: String,
    pub source: String,
    pub identifier: String,
    pub fetch_options_file: String,
    pub entry_point: String,
    pub tags: Vec<String>,
}

/// Changes to a root; `None` leaves a field as it is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpdateRootEdit {
    pub fetch_options: Option<(String, String)>,
    /// Replaces the root's whole tag set.
    pub tags: Option<Vec<String>>,
    pub enabled: Option<bool>,
}

/// Most tags on one root.
const MAX_TAGS: usize = 32;

/// Tags in their stored form: trimmed, blanks and repeats dropped, sorted.
pub fn clean_tags(tags: &[String]) -> Result<Vec<String>, Error> {
    let mut out: Vec<String> = Vec::new();
    for tag in tags.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
        if tag.chars().count() > MAX_TAG_CHARS {
            return Err(Error::InvalidInput(format!(
                "tag is longer than {MAX_TAG_CHARS} characters"
            )));
        }
        if !out.iter().any(|t| t == tag) {
            out.push(tag.to_owned());
        }
    }
    if out.len() > MAX_TAGS {
        return Err(Error::InvalidInput(format!(
            "a root has at most {MAX_TAGS} tags"
        )));
    }
    out.sort();
    Ok(out)
}

const ROOT_COLUMNS: &str = "r.id, r.url, r.source, r.identifier, r.fetch_options_file, \
     r.entry_point, r.enabled, r.added_at, r.last_run_at, r.last_status, \
     r.last_error, r.last_stats, r.full_walk_at, r.full_walk_hash, s.entry_id";

const ROOT_FROM: &str = "update_root r \
     LEFT JOIN entry_source s ON s.source = r.source AND s.identifier = r.identifier";

fn root_row(row: &sea_orm::QueryResult) -> Result<UpdateRootRow, Error> {
    Ok(UpdateRootRow {
        id: row.try_get("", "id")?,
        url: row.try_get("", "url")?,
        source: row.try_get("", "source")?,
        identifier: row.try_get("", "identifier")?,
        fetch_options_file: row.try_get("", "fetch_options_file")?,
        entry_point: row.try_get("", "entry_point")?,
        tags: Vec::new(),
        implied_tags: Vec::new(),
        enabled: row.try_get("", "enabled")?,
        added_at: row.try_get("", "added_at")?,
        last_run_at: row.try_get("", "last_run_at")?,
        last_status: row.try_get("", "last_status")?,
        last_error: row.try_get("", "last_error")?,
        last_stats: row.try_get("", "last_stats")?,
        full_walk_at: row.try_get("", "full_walk_at")?,
        full_walk_hash: row.try_get("", "full_walk_hash")?,
        entry_id: row.try_get("", "entry_id")?,
    })
}

/// What `tags` imply through `implications` (`(tag, implies)` pairs),
/// transitively, leaving out the tags themselves; sorted.
pub fn implied_tags(tags: &[String], implications: &[(String, String)]) -> Vec<String> {
    let mut seen: std::collections::BTreeSet<&str> = tags.iter().map(String::as_str).collect();
    let mut queue: Vec<&str> = seen.iter().copied().collect();
    let mut implied = std::collections::BTreeSet::new();
    while let Some(tag) = queue.pop() {
        for (_, to) in implications.iter().filter(|(from, _)| from == tag) {
            if seen.insert(to) {
                implied.insert(to.clone());
                queue.push(to);
            }
        }
    }
    implied.into_iter().collect()
}

/// Roots were once filed in folders (`update_root.folder`, `/`-separated
/// paths). Each path segment becomes a tag on the root, then the column goes.
/// Runs before schema sync, which would drop the column with its data; a
/// database without the column (new, or already moved) is left alone.
pub(super) async fn migrate_folders_to_tags(db: &sea_orm::DatabaseConnection) -> Result<(), Error> {
    use sea_orm::TransactionTrait;
    let backend = db.get_database_backend();
    // Roots once had a `label` (a name of their own); the entry's title and
    // aliases name them now. Dropped here, before schema sync.
    let has_label = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT 1 AS one FROM pragma_table_info('update_root') WHERE name = 'label'",
        ))
        .await?
        .is_some();
    if has_label {
        db.execute_unprepared("ALTER TABLE update_root DROP COLUMN label")
            .await?;
    }
    let has_folder = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT 1 AS one FROM pragma_table_info('update_root') WHERE name = 'folder'",
        ))
        .await?
        .is_some();
    if !has_folder {
        return Ok(());
    }
    let txn = db.begin().await?;
    // What schema sync would create for `update_root_tag`.
    txn.execute_unprepared(
        "CREATE TABLE IF NOT EXISTS \"update_root_tag\" ( \"root_id\" integer NOT NULL, \
         \"tag\" varchar NOT NULL, PRIMARY KEY (\"root_id\", \"tag\") )",
    )
    .await?;
    let rows = txn
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT id, folder FROM update_root WHERE folder IS NOT NULL",
        ))
        .await?;
    for row in rows {
        let id: i64 = row.try_get("", "id")?;
        let folder: String = row.try_get("", "folder")?;
        for tag in folder.split('/').map(str::trim).filter(|t| !t.is_empty()) {
            txn.execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT OR IGNORE INTO update_root_tag (root_id, tag) VALUES (?, ?)",
                [id.into(), tag.into()],
            ))
            .await?;
        }
    }
    txn.execute_unprepared("ALTER TABLE update_root DROP COLUMN folder")
        .await?;
    txn.commit().await?;
    Ok(())
}

impl MusicDb {
    /// Every root, in the order they were added.
    pub async fn update_roots(&self) -> Result<Vec<UpdateRootRow>, Error> {
        let rows = self
            .db
            .query_all_raw(Statement::from_string(
                self.db.get_database_backend(),
                format!("SELECT {ROOT_COLUMNS} FROM {ROOT_FROM} ORDER BY r.id"),
            ))
            .await?;
        let mut roots = rows.iter().map(root_row).collect::<Result<Vec<_>, _>>()?;
        let mut tags = self.root_tags(None).await?;
        let implications = self.tag_implications().await?;
        for r in &mut roots {
            r.tags = tags.remove(&r.id).unwrap_or_default();
            r.implied_tags = implied_tags(&r.tags, &implications);
        }
        Ok(roots)
    }

    /// Tags by root id, sorted; of one root, or of every root.
    async fn root_tags(
        &self,
        id: Option<i64>,
    ) -> Result<std::collections::HashMap<i64, Vec<String>>, Error> {
        let rows = self
            .db
            .query_all_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "SELECT root_id, tag FROM update_root_tag \
                 WHERE ?1 IS NULL OR root_id = ?1 ORDER BY tag",
                [id.into()],
            ))
            .await?;
        let mut out: std::collections::HashMap<i64, Vec<String>> = Default::default();
        for row in rows {
            out.entry(row.try_get("", "root_id")?)
                .or_default()
                .push(row.try_get("", "tag")?);
        }
        Ok(out)
    }

    /// Every implication as `(tag, implies)`, sorted.
    pub async fn tag_implications(&self) -> Result<Vec<(String, String)>, Error> {
        let rows = self
            .db
            .query_all_raw(Statement::from_string(
                self.db.get_database_backend(),
                "SELECT tag, implies FROM update_root_tag_implication ORDER BY tag, implies",
            ))
            .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("", "tag")?, r.try_get("", "implies")?)))
            .collect()
    }

    /// Makes `tag` imply `implies`. `InvalidInput` for a tag implying itself
    /// or a loop (`implies` already implying `tag`, however indirectly).
    pub async fn add_tag_implication(&self, tag: &str, implies: &str) -> Result<(), Error> {
        let [tag] = clean_tags(&[tag.to_owned()])?
            .try_into()
            .map_err(|_| Error::InvalidInput("the tag is empty".into()))?;
        let [implies] = clean_tags(&[implies.to_owned()])?
            .try_into()
            .map_err(|_| Error::InvalidInput("the implied tag is empty".into()))?;
        if tag == implies {
            return Err(Error::InvalidInput("a tag can't imply itself".into()));
        }
        let _guard = self.write_lock.lock().await;
        let existing = self.tag_implications().await?;
        if implied_tags(std::slice::from_ref(&implies), &existing).contains(&tag) {
            return Err(Error::InvalidInput(format!(
                "{implies} already implies {tag}, which would make a loop"
            )));
        }
        self.db
            .execute_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "INSERT OR IGNORE INTO update_root_tag_implication (tag, implies) VALUES (?, ?)",
                [tag.into(), implies.into()],
            ))
            .await?;
        Ok(())
    }

    /// Returns false when there was no such implication.
    pub async fn remove_tag_implication(&self, tag: &str, implies: &str) -> Result<bool, Error> {
        let _guard = self.write_lock.lock().await;
        let result = self
            .db
            .execute_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "DELETE FROM update_root_tag_implication WHERE tag = ? AND implies = ?",
                [tag.into(), implies.into()],
            ))
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Every tag in use with the number of roots carrying it, by name.
    pub async fn update_root_tags(&self) -> Result<Vec<(String, i64)>, Error> {
        let rows = self
            .db
            .query_all_raw(Statement::from_string(
                self.db.get_database_backend(),
                "SELECT tag, count(*) AS n FROM update_root_tag GROUP BY tag ORDER BY tag",
            ))
            .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("", "tag")?, r.try_get("", "n")?)))
            .collect()
    }

    /// Renames a tag on every root carrying it; a root that already has the
    /// new tag just loses the old one (a merge). Returns the roots changed.
    pub async fn rename_update_root_tag(&self, from: &str, to: &str) -> Result<u64, Error> {
        let to = clean_tags(&[to.to_owned()])?;
        let [to] = to.as_slice() else {
            return Err(Error::InvalidInput("the new tag is empty".into()));
        };
        let _guard = self.write_lock.lock().await;
        let backend = self.db.get_database_backend();
        let txn = begin_write(&self.db).await?;
        txn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT OR IGNORE INTO update_root_tag (root_id, tag) \
             SELECT root_id, ? FROM update_root_tag WHERE tag = ?",
            [to.clone().into(), from.into()],
        ))
        .await?;
        let removed = txn
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "DELETE FROM update_root_tag WHERE tag = ? AND tag <> ?",
                [from.into(), to.clone().into()],
            ))
            .await?;
        // Implications follow the rename, either side; one that ends up
        // implying itself goes.
        for (col, other) in [("tag", "implies"), ("implies", "tag")] {
            txn.execute_raw(Statement::from_sql_and_values(
                backend,
                format!(
                    "INSERT OR IGNORE INTO update_root_tag_implication ({col}, {other}) \
                     SELECT ?, {other} FROM update_root_tag_implication WHERE {col} = ?"
                ),
                [to.clone().into(), from.into()],
            ))
            .await?;
            txn.execute_raw(Statement::from_sql_and_values(
                backend,
                format!("DELETE FROM update_root_tag_implication WHERE {col} = ? AND {col} <> ?"),
                [from.into(), to.clone().into()],
            ))
            .await?;
        }
        txn.execute_unprepared("DELETE FROM update_root_tag_implication WHERE tag = implies")
            .await?;
        txn.commit().await?;
        Ok(removed.rows_affected())
    }

    /// Removes a tag from every root with it, and the implications it is in
    /// either side of. Returns the roots that had it.
    pub async fn delete_update_root_tag(&self, tag: &str) -> Result<u64, Error> {
        let _guard = self.write_lock.lock().await;
        let backend = self.db.get_database_backend();
        let txn = begin_write(&self.db).await?;
        txn.execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM update_root_tag_implication WHERE tag = ?1 OR implies = ?1",
            [tag.into()],
        ))
        .await?;
        let removed = txn
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "DELETE FROM update_root_tag WHERE tag = ?",
                [tag.into()],
            ))
            .await?;
        txn.commit().await?;
        Ok(removed.rows_affected())
    }

    async fn replace_root_tags(&self, id: i64, tags: &[String]) -> Result<(), Error> {
        let backend = self.db.get_database_backend();
        let txn = begin_write(&self.db).await?;
        txn.execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM update_root_tag WHERE root_id = ?",
            [id.into()],
        ))
        .await?;
        for tag in tags {
            txn.execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO update_root_tag (root_id, tag) VALUES (?, ?)",
                [id.into(), tag.clone().into()],
            ))
            .await?;
        }
        txn.commit().await?;
        Ok(())
    }

    pub async fn update_root(&self, id: i64) -> Result<Option<UpdateRootRow>, Error> {
        let row = self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                format!("SELECT {ROOT_COLUMNS} FROM {ROOT_FROM} WHERE r.id = ?"),
                [id.into()],
            ))
            .await?;
        let Some(mut root) = row.as_ref().map(root_row).transpose()? else {
            return Ok(None);
        };
        let implications = self.tag_implications().await?;
        root.tags = self
            .root_tags(Some(id))
            .await?
            .remove(&id)
            .unwrap_or_default();
        root.implied_tags = implied_tags(&root.tags, &implications);
        Ok(Some(root))
    }

    /// Adds a root, enabled; returns its id. `InvalidInput` if a root with
    /// the same pair exists. Roots in one library entry are allowed: an
    /// artist's two channels both need walking.
    pub async fn add_update_root(&self, root: &NewUpdateRoot, now: i64) -> Result<i64, Error> {
        let tags = clean_tags(&root.tags)?;
        let _guard = self.write_lock.lock().await;
        let existing = self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "SELECT id FROM update_root WHERE source = ? AND identifier = ?",
                [root.source.clone().into(), root.identifier.clone().into()],
            ))
            .await?;
        if let Some(row) = existing {
            let id: i64 = row.try_get("", "id")?;
            return Err(Error::InvalidInput(format!(
                "{} is already root {id}",
                root.identifier
            )));
        }
        let result = update_root::Entity::insert(update_root::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            url: Set(root.url.clone()),
            source: Set(root.source.clone()),
            identifier: Set(root.identifier.clone()),
            fetch_options_file: Set(root.fetch_options_file.clone()),
            entry_point: Set(root.entry_point.clone()),
            enabled: Set(true),
            added_at: Set(now),
            last_run_at: Set(None),
            last_status: Set(None),
            last_error: Set(None),
            last_stats: Set(None),
            full_walk_at: Set(None),
            full_walk_hash: Set(None),
        })
        .exec(&self.db)
        .await?;
        self.replace_root_tags(result.last_insert_id, &tags).await?;
        Ok(result.last_insert_id)
    }

    /// Returns false for an unknown root.
    pub async fn edit_update_root(&self, id: i64, edit: &UpdateRootEdit) -> Result<bool, Error> {
        let mut sets = Vec::new();
        let mut values: Vec<sea_orm::Value> = Vec::new();
        if let Some((file, entry_point)) = &edit.fetch_options {
            sets.push("fetch_options_file = ?, entry_point = ?");
            values.push(file.clone().into());
            values.push(entry_point.clone().into());
        }
        let tags = edit.tags.as_deref().map(clean_tags).transpose()?;
        if let Some(enabled) = edit.enabled {
            sets.push("enabled = ?");
            values.push(enabled.into());
        }
        let _guard = self.write_lock.lock().await;
        if sets.is_empty() && tags.is_none() {
            return Ok(self.update_root(id).await?.is_some());
        }
        if sets.is_empty() {
            if self.update_root(id).await?.is_none() {
                return Ok(false);
            }
        } else {
            values.push(id.into());
            let result = self
                .db
                .execute_raw(Statement::from_sql_and_values(
                    self.db.get_database_backend(),
                    format!("UPDATE update_root SET {} WHERE id = ?", sets.join(", ")),
                    values,
                ))
                .await?;
            if result.rows_affected() == 0 {
                return Ok(false);
            }
        }
        if let Some(tags) = &tags {
            self.replace_root_tags(id, tags).await?;
        }
        Ok(true)
    }

    /// Returns false for an unknown root.
    pub async fn delete_update_root(&self, id: i64) -> Result<bool, Error> {
        let _guard = self.write_lock.lock().await;
        self.db
            .execute_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "DELETE FROM update_root_tag WHERE root_id = ?",
                [id.into()],
            ))
            .await?;
        let result = self
            .db
            .execute_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "DELETE FROM update_root WHERE id = ?",
                [id.into()],
            ))
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Records the outcome of an update run on a root.
    /// Records that `ids` were walked in full at `at` with fetch options
    /// hashing to `hash`.
    pub async fn record_full_walk(&self, ids: &[i64], at: i64, hash: &str) -> Result<(), Error> {
        let _guard = self.write_lock.lock().await;
        for id in ids {
            self.db
                .execute_raw(Statement::from_sql_and_values(
                    self.db.get_database_backend(),
                    "UPDATE update_root SET full_walk_at = ?, full_walk_hash = ? WHERE id = ?",
                    [at.into(), hash.into(), (*id).into()],
                ))
                .await?;
        }
        Ok(())
    }

    pub async fn record_update_root_run(
        &self,
        id: i64,
        at: i64,
        result: Result<&str, &str>,
    ) -> Result<(), Error> {
        let (status, error, stats) = match result {
            Ok(stats) => ("ok", None, Some(stats.to_owned())),
            Err(error) => ("failed", Some(error.to_owned()), None),
        };
        let _guard = self.write_lock.lock().await;
        self.db
            .execute_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "UPDATE update_root SET last_run_at = ?, last_status = ?, last_error = ?, \
                 last_stats = ? WHERE id = ?",
                [
                    at.into(),
                    status.into(),
                    error.into(),
                    stats.into(),
                    id.into(),
                ],
            ))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::types::EntryType;

    async fn mem_db() -> MusicDb {
        MusicDb::new("sqlite::memory:").await.unwrap()
    }

    fn root(identifier: &str) -> NewUpdateRoot {
        NewUpdateRoot {
            url: format!("{identifier}?as=entered"),
            source: "youtube".into(),
            identifier: identifier.into(),
            fetch_options_file: "vtuber_fetch_discography".into(),
            entry_point: "main".into(),
            tags: Vec::new(),
        }
    }

    #[tokio::test]
    async fn add_list_and_resolve_entry() {
        let mdb = mem_db().await;
        let id = mdb.add_update_root(&root("chan/UC1"), 10).await.unwrap();
        let roots = mdb.update_roots().await.unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].id, id);
        assert!(roots[0].enabled);
        assert_eq!(roots[0].url, "chan/UC1?as=entered");
        assert_eq!(roots[0].entry_id, None);

        let entry = mdb.insert_entry(Some(EntryType::Artist)).await.unwrap();
        mdb.upsert_stub_pair("youtube", "chan/UC1", entry, None, None)
            .await
            .unwrap();
        assert_eq!(
            mdb.update_root(id).await.unwrap().unwrap().entry_id,
            Some(entry)
        );
    }

    #[tokio::test]
    async fn one_root_per_pair() {
        let mdb = mem_db().await;
        mdb.add_update_root(&root("chan/UC1"), 10).await.unwrap();
        let mut again = root("chan/UC1");
        again.fetch_options_file = "fetch_discography".into();
        assert!(matches!(
            mdb.add_update_root(&again, 11).await,
            Err(Error::InvalidInput(_))
        ));
    }

    /// Two pairs in one entry (an artist's two channels) are two roots.
    #[tokio::test]
    async fn roots_may_share_an_entry() {
        let mdb = mem_db().await;
        let entry = mdb.insert_entry(Some(EntryType::Artist)).await.unwrap();
        for identifier in ["chan/UC1", "chan/UC2"] {
            mdb.upsert_stub_pair("youtube", identifier, entry, None, None)
                .await
                .unwrap();
        }
        mdb.add_update_root(&root("chan/UC1"), 10).await.unwrap();
        mdb.add_update_root(&root("chan/UC2"), 11).await.unwrap();
        assert_eq!(mdb.update_roots().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn edit_record_and_delete() {
        let mdb = mem_db().await;
        let id = mdb.add_update_root(&root("chan/UC1"), 10).await.unwrap();
        let edit = UpdateRootEdit {
            fetch_options: Some(("fetch_discography".into(), "track".into())),
            tags: Some(vec![
                " VTubers ".into(),
                "".into(),
                "Hololive".into(),
                "VTubers".into(),
            ]),
            enabled: Some(false),
        };
        assert!(mdb.edit_update_root(id, &edit).await.unwrap());
        mdb.record_update_root_run(id, 20, Err("boom"))
            .await
            .unwrap();
        let r = mdb.update_root(id).await.unwrap().unwrap();
        assert_eq!(
            (r.fetch_options_file.as_str(), r.entry_point.as_str()),
            ("fetch_discography", "track")
        );
        assert_eq!(r.tags, ["Hololive", "VTubers"]);
        assert!(!r.enabled);
        assert_eq!(
            (
                r.last_run_at,
                r.last_status.as_deref(),
                r.last_error.as_deref()
            ),
            (Some(20), Some("failed"), Some("boom"))
        );

        let untag = UpdateRootEdit {
            tags: Some(vec!["  ".into()]),
            ..Default::default()
        };
        assert!(mdb.edit_update_root(id, &untag).await.unwrap());
        assert!(mdb.update_root(id).await.unwrap().unwrap().tags.is_empty());
        assert!(!mdb.edit_update_root(id + 99, &untag).await.unwrap());

        let retag = UpdateRootEdit {
            tags: Some(vec!["a".into(), "b".into()]),
            ..Default::default()
        };
        assert!(mdb.edit_update_root(id, &retag).await.unwrap());
        let other = mdb
            .add_update_root(
                &NewUpdateRoot {
                    tags: vec!["b".into(), "c".into()],
                    ..root("other")
                },
                1,
            )
            .await
            .unwrap();
        assert_eq!(mdb.rename_update_root_tag("a", "b").await.unwrap(), 1);
        assert_eq!(mdb.rename_update_root_tag("b", "c").await.unwrap(), 2);
        assert_eq!(mdb.update_root(id).await.unwrap().unwrap().tags, ["c"]);
        assert_eq!(mdb.update_root(other).await.unwrap().unwrap().tags, ["c"]);
        assert_eq!(
            mdb.update_root_tags().await.unwrap(),
            [("c".to_string(), 2)]
        );
        assert!(mdb.delete_update_root(other).await.unwrap());
        mdb.add_tag_implication("c", "d").await.unwrap();
        assert_eq!(mdb.delete_update_root_tag("c").await.unwrap(), 1);
        assert!(mdb.update_root(id).await.unwrap().unwrap().tags.is_empty());
        assert!(mdb.tag_implications().await.unwrap().is_empty());
        assert_eq!(mdb.delete_update_root_tag("c").await.unwrap(), 0);
        mdb.edit_update_root(
            id,
            &UpdateRootEdit {
                tags: Some(vec!["c".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            mdb.update_root_tags().await.unwrap(),
            [("c".to_string(), 1)]
        );

        assert!(mdb.delete_update_root(id).await.unwrap());
        assert!(mdb.update_root_tags().await.unwrap().is_empty());
        assert!(!mdb.delete_update_root(id).await.unwrap());
        assert!(
            !mdb.edit_update_root(id, &UpdateRootEdit::default())
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn implications_chain_and_refuse_loops() {
        let mdb = mem_db().await;
        let id = mdb
            .add_update_root(
                &NewUpdateRoot {
                    tags: vec!["Aqours".into()],
                    ..root("a")
                },
                0,
            )
            .await
            .unwrap();
        mdb.add_tag_implication("Aqours", "Love Live!")
            .await
            .unwrap();
        mdb.add_tag_implication("Love Live!", "Idols")
            .await
            .unwrap();
        mdb.add_tag_implication("Aqours", "Idols").await.unwrap();
        let r = mdb.update_root(id).await.unwrap().unwrap();
        assert_eq!(r.tags, ["Aqours"]);
        assert_eq!(r.implied_tags, ["Idols", "Love Live!"]);
        assert!(mdb.add_tag_implication("Idols", "Aqours").await.is_err());
        assert!(mdb.add_tag_implication("Idols", "Idols").await.is_err());
        // Renaming carries implications along, merging included.
        mdb.rename_update_root_tag("Love Live!", "LL")
            .await
            .unwrap();
        mdb.rename_update_root_tag("LL", "Idols").await.unwrap();
        assert_eq!(
            mdb.tag_implications().await.unwrap(),
            [("Aqours".to_string(), "Idols".to_string())]
        );
        assert!(mdb.remove_tag_implication("Aqours", "Idols").await.unwrap());
        assert!(!mdb.remove_tag_implication("Aqours", "Idols").await.unwrap());
    }

    #[tokio::test]
    async fn folders_become_tags() {
        let mut opts = sea_orm::ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1);
        let db = sea_orm::Database::connect(opts).await.unwrap();
        db.execute_unprepared(
            "CREATE TABLE update_root (id integer PRIMARY KEY, label varchar, folder varchar); \
             INSERT INTO update_root VALUES (1, 'x', 'J-pop/Utaite'), (2, NULL, ' Utaite / '), (3, NULL, NULL);",
        )
        .await
        .unwrap();
        migrate_folders_to_tags(&db).await.unwrap();
        // Idempotent: the columns are gone the second time.
        migrate_folders_to_tags(&db).await.unwrap();
        let columns = db
            .query_all_raw(Statement::from_string(
                db.get_database_backend(),
                "SELECT name FROM pragma_table_info('update_root')",
            ))
            .await
            .unwrap();
        assert_eq!(columns.len(), 1, "only id is left");
        let rows = db
            .query_all_raw(Statement::from_string(
                db.get_database_backend(),
                "SELECT root_id, tag FROM update_root_tag ORDER BY root_id, tag",
            ))
            .await
            .unwrap();
        let tags: Vec<(i64, String)> = rows
            .iter()
            .map(|r| {
                (
                    r.try_get("", "root_id").unwrap(),
                    r.try_get("", "tag").unwrap(),
                )
            })
            .collect();
        assert_eq!(
            tags,
            [
                (1, "J-pop".to_string()),
                (1, "Utaite".into()),
                (2, "Utaite".into())
            ]
        );
    }
}
