//! The display projections, stored (docs/plan-read-model.md, Part 1).
//!
//! `display_group` holds, for every entry whose display identity component
//! or edition group has more than one member, its identity canonical, its
//! edition group and the group's default member. A missing row means the
//! entry is alone in both. Triggers on `entry_relation` and `entry` queue
//! the entries any write touches in `display_group_dirty`, whichever
//! process makes it; `refresh_display_groups` recomputes the region around
//! them.
//!
//! Reads (`display_projections_around`) load only the relations inside the
//! seeds' own edition groups instead of walking the region around them.
//! While the queue holds anything they fall back to that walk
//! (`display_projections_region`), so a read is never stale and never
//! waits on the write lock.

use std::collections::{BTreeSet, HashMap};

use sea_orm::{ConnectionTrait, EntityTrait, Statement};

use super::{
    EditionProjection, Error, MusicDb, RelationRow, SoftIdentityProjection, begin_write,
    build_display_projections, display_kinds_sql, entry_relation, region_relations_on,
    retry_on_busy,
};

pub(super) mod display_group {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "display_group")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub entry_id: i64,
        /// `SoftIdentityProjection::component_of` (`idx_display_group_identity`).
        pub identity_canonical: i64,
        /// `EditionProjection::group_of` of the identity canonical
        /// (`idx_display_group_edition`).
        pub edition_group: i64,
        /// `EditionProjection::default_member_of` of the identity canonical.
        pub default_member: i64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// Entries whose rows a write may have changed, waiting for
/// `refresh_display_groups`.
pub(super) mod display_group_dirty {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "display_group_dirty")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub entry_id: i64,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// Above this many queued entries a refresh rebuilds every row instead of
/// walking the region around them (after a softmatch apply, say).
const FULL_REBUILD_THRESHOLD: usize = 5_000;

/// The group index, and triggers that queue every endpoint, old and new,
/// of a relation write the projections read, and every deleted entry. The
/// triggers are dropped and recreated on open so a change to the kinds
/// takes effect.
pub(super) fn schema_sql() -> String {
    let kinds = display_kinds_sql();
    // Not `INSERT OR IGNORE`: an outer statement's conflict clause (the
    // relation upserts' `ON CONFLICT`) overrides a trigger's.
    let queue = |ids: &[&str]| {
        ids.iter()
            .map(|id| {
                format!(
                    "INSERT INTO display_group_dirty (entry_id) SELECT {id} \
                     WHERE NOT EXISTS (SELECT 1 FROM display_group_dirty WHERE entry_id = {id});"
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "CREATE INDEX IF NOT EXISTS idx_display_group_edition ON display_group(edition_group);
         CREATE INDEX IF NOT EXISTS idx_display_group_identity ON display_group(identity_canonical);
         DROP TRIGGER IF EXISTS display_group_rel_ai;
         DROP TRIGGER IF EXISTS display_group_rel_ad;
         DROP TRIGGER IF EXISTS display_group_rel_au;
         DROP TRIGGER IF EXISTS display_group_entry_ad;
         CREATE TRIGGER display_group_rel_ai AFTER INSERT ON entry_relation
         WHEN new.kind IN ({kinds}) BEGIN {} END;
         CREATE TRIGGER display_group_rel_ad AFTER DELETE ON entry_relation
         WHEN old.kind IN ({kinds}) BEGIN {} END;
         CREATE TRIGGER display_group_rel_au AFTER UPDATE ON entry_relation
         WHEN old.kind IN ({kinds}) OR new.kind IN ({kinds}) BEGIN {} END;
         CREATE TRIGGER display_group_entry_ad AFTER DELETE ON entry BEGIN {} END;",
        queue(&["new.entry_a", "new.entry_b"]),
        queue(&["old.entry_a", "old.entry_b"]),
        queue(&["old.entry_a", "old.entry_b", "new.entry_a", "new.entry_b"]),
        queue(&["old.id"]),
    )
}

fn ids_json(ids: impl IntoIterator<Item = i64>) -> String {
    serde_json::to_string(&ids.into_iter().collect::<Vec<_>>()).expect("ids serialize")
}

async fn ids_on<C: ConnectionTrait>(db: &C, sql: &str, ids: &[i64]) -> Result<Vec<i64>, Error> {
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            db.get_database_backend(),
            sql,
            [ids_json(ids.iter().copied()).into()],
        ))
        .await?;
    Ok(rows
        .iter()
        .map(|r| r.try_get::<i64>("", "id"))
        .collect::<Result<_, _>>()?)
}

/// Rewrites the rows of `nodes` from projections built over them, which
/// must hold every member of their identity components and edition groups.
async fn write_rows_on<C: ConnectionTrait>(
    db: &C,
    nodes: &BTreeSet<i64>,
    identity: &SoftIdentityProjection,
    editions: &EditionProjection,
) -> Result<(), Error> {
    let backend = db.get_database_backend();
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        "DELETE FROM display_group WHERE entry_id IN (SELECT value FROM json_each(?))",
        [ids_json(nodes.iter().copied()).into()],
    ))
    .await?;
    let rows: Vec<[i64; 4]> = nodes
        .iter()
        .filter_map(|&id| {
            let canonical = identity.component_of(id).unwrap_or(id);
            let group = editions.group_of(canonical);
            let alone = identity
                .members_by_component
                .get(&canonical)
                .is_none_or(|m| m.len() == 1)
                && editions
                    .members_by_group
                    .get(&group)
                    .is_none_or(|m| m.len() == 1);
            (!alone).then(|| [id, canonical, group, editions.default_member_of(canonical)])
        })
        .collect();
    if !rows.is_empty() {
        db.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO display_group (entry_id, identity_canonical, edition_group, default_member)
             SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]'),
                    json_extract(value, '$[2]'), json_extract(value, '$[3]')
             FROM json_each(?)",
            [serde_json::to_string(&rows).expect("rows serialize").into()],
        ))
        .await?;
    }
    Ok(())
}

/// Every row, from every display-kind relation.
async fn rebuild_all_on<C: ConnectionTrait>(db: &C) -> Result<(), Error> {
    let relations: Vec<RelationRow> = entry_relation::Entity::find()
        .from_raw_sql(Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT * FROM entry_relation WHERE enabled AND kind IN ({})",
                display_kinds_sql()
            ),
        ))
        .all(db)
        .await?
        .into_iter()
        .map(RelationRow::from)
        .collect();
    let nodes: BTreeSet<i64> = relations
        .iter()
        .flat_map(|r| [r.entry_a, r.entry_b])
        .collect();
    let (identity, editions) = build_display_projections(nodes.iter().copied(), relations);
    db.execute_unprepared("DELETE FROM display_group").await?;
    write_rows_on(db, &nodes, &identity, &editions).await
}

impl MusicDb {
    /// Whether writes are queued that `display_group` doesn't reflect yet.
    pub async fn display_groups_stale(&self) -> Result<bool, Error> {
        let row = self
            .db
            .query_one_raw(Statement::from_string(
                self.db.get_database_backend(),
                "SELECT EXISTS (SELECT 1 FROM display_group_dirty) AS stale",
            ))
            .await?;
        Ok(row.is_some_and(|r| r.try_get::<i64>("", "stale").ok() != Some(0)))
    }

    /// Brings `display_group` up to date with the queued writes, and returns
    /// how many queued entries it took.
    pub async fn refresh_display_groups(&self) -> Result<usize, Error> {
        if !self.display_groups_stale().await? {
            return Ok(0);
        }
        let _guard = self.write_lock.lock().await;
        retry_on_busy(|| self.refresh_display_groups_once()).await
    }

    async fn refresh_display_groups_once(&self) -> Result<usize, Error> {
        let txn = begin_write(&self.db).await?;
        let dirty = ids_on(&txn, "SELECT entry_id AS id FROM display_group_dirty", &[]).await?;
        if dirty.len() > FULL_REBUILD_THRESHOLD {
            rebuild_all_on(&txn).await?;
        } else if !dirty.is_empty() {
            // The queued entries, the groups they were in (so a group a
            // write split is rewritten whole), and the region around both.
            let mut seeds: BTreeSet<i64> = dirty.iter().copied().collect();
            seeds.extend(
                ids_on(
                    &txn,
                    "SELECT d2.entry_id AS id FROM display_group d1
                     JOIN display_group d2 ON d2.edition_group = d1.edition_group
                     WHERE d1.entry_id IN (SELECT value FROM json_each(?))",
                    &dirty,
                )
                .await?,
            );
            let seeds: Vec<i64> = seeds.into_iter().collect();
            let relations = region_relations_on(&txn, &seeds).await?;
            let nodes: BTreeSet<i64> = seeds
                .iter()
                .copied()
                .chain(relations.iter().flat_map(|r| [r.entry_a, r.entry_b]))
                .collect();
            let (identity, editions) = build_display_projections(nodes.iter().copied(), relations);
            write_rows_on(&txn, &nodes, &identity, &editions).await?;
        }
        txn.execute_unprepared("DELETE FROM display_group_dirty")
            .await?;
        txn.commit().await?;
        Ok(dirty.len())
    }

    /// Rewrites every `display_group` row and clears the queue.
    pub async fn rebuild_display_groups(&self) -> Result<(), Error> {
        let started = std::time::Instant::now();
        let _guard = self.write_lock.lock().await;
        retry_on_busy(|| async {
            let txn = begin_write(&self.db).await?;
            rebuild_all_on(&txn).await?;
            txn.execute_unprepared("DELETE FROM display_group_dirty")
                .await?;
            txn.commit().await?;
            Ok(())
        })
        .await?;
        tracing::info!(
            "rebuilt display groups in {:.0} ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
        Ok(())
    }

    /// `soft_identity_projection_for_display` + `edition_projection_for_display`,
    /// exact for every member of the seeds' edition groups (which hold their
    /// identity components). Built from the relations inside those groups,
    /// found through `display_group`: whatever lies outside a group can't
    /// change it, since a union with an outside entry would have put that
    /// entry inside. Falls back to `display_projections_region` while
    /// `display_group` is stale.
    pub async fn display_projections_around(
        &self,
        seeds: &[i64],
    ) -> Result<(SoftIdentityProjection, EditionProjection), Error> {
        if seeds.is_empty() {
            return Ok(Default::default());
        }
        if self.display_groups_stale().await? {
            return self.display_projections_region(seeds).await;
        }
        let stmt = Statement::from_sql_and_values(
            self.db.get_database_backend(),
            format!(
                // Driven from the members, with `entry_b` a filter (`+`): as
                // two `IN` probes, SQLite tries every (a, b, kind) triple.
                "WITH members(id) AS MATERIALIZED (
                   SELECT DISTINCT d2.entry_id FROM display_group d1
                   JOIN display_group d2 ON d2.edition_group = d1.edition_group
                   WHERE d1.entry_id IN (SELECT value FROM json_each(?))
                 )
                 SELECT r.* FROM members m CROSS JOIN entry_relation r ON r.entry_a = m.id
                 WHERE r.enabled AND r.kind IN ({}) AND +r.entry_b IN members",
                display_kinds_sql()
            ),
            [ids_json(seeds.iter().copied()).into()],
        );
        let relations: Vec<RelationRow> = entry_relation::Entity::find()
            .from_raw_sql(stmt)
            .all(&self.db)
            .await?
            .into_iter()
            .map(RelationRow::from)
            .collect();
        Ok(build_display_projections(seeds.iter().copied(), relations))
    }

    /// What the display projections say about `ids`: each one's identity
    /// component and its members, its edition group and the group's
    /// default. Read from `display_group` alone, without loading relations,
    /// so it stays cheap for an entry in a large edition group; from
    /// `display_projections_region` while the table is stale.
    pub async fn display_groups(&self, ids: &[i64]) -> Result<DisplayGroups, Error> {
        let mut out = DisplayGroups::default();
        if ids.is_empty() {
            return Ok(out);
        }
        if self.display_groups_stale().await? {
            let (identity, editions) = self.display_projections_region(ids).await?;
            for &id in ids {
                let canonical = identity.component_of(id).unwrap_or(id);
                out.by_entry.insert(
                    id,
                    (
                        canonical,
                        editions.group_of(canonical),
                        editions.default_member_of(canonical),
                    ),
                );
                if let Some(members) = identity.members_by_component.get(&canonical) {
                    out.members_by_component.insert(canonical, members.clone());
                }
            }
            return Ok(out);
        }
        let rows = self
            .db
            .query_all_raw(Statement::from_sql_and_values(
                self.db.get_database_backend(),
                "WITH ids(id) AS (SELECT value FROM json_each(?)),
                      own AS (SELECT d.* FROM display_group d WHERE d.entry_id IN ids)
                 SELECT own.entry_id, own.identity_canonical, own.edition_group,
                        own.default_member, NULL AS member
                 FROM own
                 UNION ALL
                 SELECT NULL, d.identity_canonical, NULL, NULL, d.entry_id
                 FROM display_group d
                 WHERE d.identity_canonical IN (SELECT DISTINCT identity_canonical FROM own)",
                [ids_json(ids.iter().copied()).into()],
            ))
            .await?;
        for r in &rows {
            let canonical: i64 = r.try_get("", "identity_canonical")?;
            if let Some(member) = r.try_get::<Option<i64>>("", "member")? {
                out.members_by_component
                    .entry(canonical)
                    .or_default()
                    .push(member);
            } else {
                out.by_entry.insert(
                    r.try_get("", "entry_id")?,
                    (
                        canonical,
                        r.try_get("", "edition_group")?,
                        r.try_get("", "default_member")?,
                    ),
                );
            }
        }
        for members in out.members_by_component.values_mut() {
            members.sort_unstable();
            members.dedup();
        }
        out.members_by_component.retain(|_, m| m.len() > 1);
        Ok(out)
    }
}

/// See `MusicDb::display_groups`. An entry it wasn't asked about, or one
/// alone in both, is its own component, group and default.
#[derive(Debug, Default)]
pub struct DisplayGroups {
    /// Entry -> (identity canonical, edition group, default member).
    by_entry: HashMap<i64, (i64, i64, i64)>,
    /// Identity canonical -> its members, for components of more than one.
    members_by_component: HashMap<i64, Vec<i64>>,
}

impl DisplayGroups {
    pub fn component_of(&self, id: i64) -> i64 {
        self.by_entry.get(&id).map_or(id, |r| r.0)
    }

    pub fn group_of(&self, id: i64) -> i64 {
        self.by_entry.get(&id).map_or(id, |r| r.1)
    }

    /// The default member of `id`'s edition group.
    pub fn default_of(&self, id: i64) -> i64 {
        self.by_entry.get(&id).map_or(id, |r| r.2)
    }

    /// Every member of `id`'s identity component, `id` included.
    pub fn members(&self, id: i64) -> Vec<i64> {
        self.members_by_component
            .get(&self.component_of(id))
            .cloned()
            .unwrap_or_else(|| vec![id])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::musicdb::{DERIVED_FROM, PROVIDER_ORIGIN, SAME_IDENTITY};
    use crate::providers::types::EntryType;

    async fn mem_db() -> MusicDb {
        MusicDb::new("sqlite::memory:").await.unwrap()
    }

    async fn stored(mdb: &MusicDb) -> Vec<(i64, i64, i64, i64)> {
        let mut rows: Vec<_> = display_group::Entity::find()
            .all(&mdb.db)
            .await
            .unwrap()
            .into_iter()
            .map(|m| {
                (
                    m.entry_id,
                    m.identity_canonical,
                    m.edition_group,
                    m.default_member,
                )
            })
            .collect();
        rows.sort_unstable();
        rows
    }

    /// The rows a full rebuild writes, from the same DB.
    async fn rebuilt(mdb: &MusicDb) -> Vec<(i64, i64, i64, i64)> {
        let before = stored(mdb).await;
        mdb.rebuild_display_groups().await.unwrap();
        let after = stored(mdb).await;
        // Put the incremental rows back for the caller's comparison.
        let txn = begin_write(&mdb.db).await.unwrap();
        txn.execute_unprepared("DELETE FROM display_group")
            .await
            .unwrap();
        for (id, c, g, d) in &before {
            txn.execute_unprepared(&format!(
                "INSERT INTO display_group VALUES ({id}, {c}, {g}, {d})"
            ))
            .await
            .unwrap();
        }
        txn.commit().await.unwrap();
        after
    }

    async fn insert_entries(mdb: &MusicDb, n: i64) {
        for id in 1..=n {
            assert_eq!(mdb.insert_entry(Some(EntryType::Track)).await.unwrap(), id);
        }
    }

    /// After any sequence of relation writes, merges and toggles, an
    /// incremental refresh leaves exactly the rows a full rebuild would, and
    /// reads through the table agree with the region walk.
    #[tokio::test]
    async fn incremental_refresh_matches_full_rebuild() {
        let mdb = mem_db().await;
        insert_entries(&mdb, 12).await;
        let check = |step: &'static str| {
            let mdb = &mdb;
            async move {
                mdb.refresh_display_groups().await.unwrap();
                assert!(!mdb.display_groups_stale().await.unwrap());
                let incremental = stored(mdb).await;
                assert_eq!(incremental, rebuilt(mdb).await, "after {step}");
                for seed in 1..=12i64 {
                    let (ti, te) = mdb.display_projections_around(&[seed]).await.unwrap();
                    let (ri, re) = mdb.display_projections_region(&[seed]).await.unwrap();
                    let c = ri.component_of(seed).unwrap();
                    assert_eq!(ti.component_of(seed), Some(c), "{step}: seed {seed}");
                    assert_eq!(
                        ti.members_by_component.get(&c),
                        ri.members_by_component.get(&c),
                        "{step}: seed {seed}"
                    );
                    assert_eq!(te.members_of(c), re.members_of(c), "{step}: seed {seed}");
                    assert_eq!(te.default_member_of(c), re.default_member_of(c));
                    assert_eq!(te.original_of(c), re.original_of(c));
                    assert_eq!(te.parent_of(c), re.parent_of(c));
                    assert_eq!(te.rank_target(c), re.rank_target(c));
                    let groups = mdb.display_groups(&[seed]).await.unwrap();
                    assert_eq!(groups.component_of(seed), c, "{step}: seed {seed}");
                    assert_eq!(Some(&groups.members(seed)), ri.members_by_component.get(&c));
                    assert_eq!(groups.group_of(seed), re.group_of(c), "{step}: seed {seed}");
                    assert_eq!(groups.default_of(seed), re.default_member_of(c));
                }
            }
        };

        let rels: &[(i64, i64, &str, &str, Option<&str>)] = &[
            (1, 2, SAME_IDENTITY, "user", None),
            (2, 3, "variant", "heuristic", None),
            (
                3,
                4,
                DERIVED_FROM,
                "heuristic",
                Some(r#"{"derived_entry":4,"transformation":"instrumental"}"#),
            ),
            (
                5,
                6,
                "cover",
                PROVIDER_ORIGIN,
                Some(r#"{"derived_entry":6}"#),
            ),
            (5, 7, SAME_IDENTITY, "heuristic", None),
            (6, 7, SAME_IDENTITY, "heuristic", None),
            (8, 9, SAME_IDENTITY, "heuristic", None),
            (4, 10, "cover", "heuristic", Some(r#"{"derived_entry":10}"#)),
            (10, 11, "different_song", "user", None),
            (
                11,
                12,
                "remix",
                "heuristic",
                Some(r#"{"derived_entry":12}"#),
            ),
            (4, 11, "cover", "heuristic", Some(r#"{"derived_entry":11}"#)),
        ];
        for &(a, b, kind, origin, extra) in rels {
            mdb.upsert_relation(a, b, kind, 0.9, origin, extra)
                .await
                .unwrap();
        }
        assert!(mdb.display_groups_stale().await.unwrap());
        check("inserts").await;

        // Splitting a group: the deleted edge's far side must lose its row.
        mdb.set_relation_enabled(3, 4, DERIVED_FROM, false)
            .await
            .unwrap();
        check("disable").await;
        mdb.set_relation_enabled(3, 4, DERIVED_FROM, true)
            .await
            .unwrap();
        check("re-enable").await;
        mdb.db
            .execute_unprepared("DELETE FROM entry_relation WHERE entry_a = 1 AND entry_b = 2")
            .await
            .unwrap();
        check("delete").await;

        mdb.merge_entries(9, 1).await.unwrap();
        check("merge").await;
    }

    #[tokio::test]
    async fn stale_reads_fall_back_to_the_region_walk() {
        let mdb = mem_db().await;
        insert_entries(&mdb, 3).await;
        mdb.upsert_relation(1, 2, SAME_IDENTITY, 0.9, "user", None)
            .await
            .unwrap();
        mdb.refresh_display_groups().await.unwrap();
        // A write the table hasn't seen yet still shows on the next read.
        mdb.upsert_relation(2, 3, SAME_IDENTITY, 0.9, "user", None)
            .await
            .unwrap();
        assert!(mdb.display_groups_stale().await.unwrap());
        let (identity, _) = mdb.display_projections_around(&[3]).await.unwrap();
        assert_eq!(identity.component_of(3), Some(1));
        let groups = mdb.display_groups(&[3]).await.unwrap();
        assert_eq!(
            (groups.component_of(3), groups.members(3)),
            (1, vec![1, 2, 3])
        );
        mdb.refresh_display_groups().await.unwrap();
        let groups = mdb.display_groups(&[3]).await.unwrap();
        assert_eq!(
            (groups.component_of(3), groups.members(3)),
            (1, vec![1, 2, 3])
        );
        assert_eq!((groups.group_of(3), groups.default_of(3)), (1, 1));
    }
}
