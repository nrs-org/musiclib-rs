//! Splits made by hand stay split until a person links the sides again.
//!
//! An unlink writes a `different_identity` row between the two entries (a
//! cannot-link the identity projections hold transitively) and remembers
//! the pairs on each side as a `barrier_group` of origin [`UNLINK_ORIGIN`],
//! anchors `a` and `b`. The pairs are what survives: the dedup flush never
//! puts the two sides into one entry, and `sync_unlink_blocks` puts the row
//! back on whatever entries hold them after a split.

use super::*;

/// `barrier_group.origin` of the pair record of an unlink. Not a dedup
/// barrier: `DedupConfig::load` leaves these out.
pub const UNLINK_ORIGIN: &str = "unlink";

/// The pairs of one unlink's two sides.
pub type UnlinkSides = [Vec<(String, String)>; 2];

/// `record_identity_feedback` origins that are a person's own judgment.
pub(super) fn is_manual(origin: &str) -> bool {
    matches!(origin, "manual" | "user")
}

/// group id -> the entries now holding each side's pairs.
async fn unlink_entries_on<C: ConnectionTrait>(
    db: &C,
) -> Result<BTreeMap<i64, [BTreeSet<i64>; 2]>, Error> {
    let stmt = Statement::from_sql_and_values(
        db.get_database_backend(),
        "SELECT g.id AS id, m.anchor AS anchor, s.entry_id AS entry_id \
         FROM barrier_group g \
         JOIN barrier_member m ON m.group_id = g.id \
         JOIN entry_source s ON s.source = m.source AND s.identifier = m.identifier \
         WHERE g.origin = ?",
        [UNLINK_ORIGIN.into()],
    );
    let mut out: BTreeMap<i64, [BTreeSet<i64>; 2]> = BTreeMap::new();
    for row in db.query_all_raw(stmt).await? {
        let id: i64 = row.try_get("", "id")?;
        let anchor: String = row.try_get("", "anchor")?;
        let entry: i64 = row.try_get("", "entry_id")?;
        out.entry(id).or_default()[usize::from(anchor == "b")].insert(entry);
    }
    Ok(out)
}

/// Whether one side of an unlink is in `a` and the other in `b`.
fn spans(sides: &[BTreeSet<i64>; 2], a: &HashSet<i64>, b: &HashSet<i64>) -> bool {
    let touches = |side: usize, set: &HashSet<i64>| sides[side].iter().any(|id| set.contains(id));
    (touches(0, a) && touches(1, b)) || (touches(0, b) && touches(1, a))
}

async fn delete_groups_on<C: ConnectionTrait>(db: &C, ids: &[i64]) -> Result<(), Error> {
    for &id in ids {
        barrier_member::Entity::delete_many()
            .filter(barrier_member::Column::GroupId.eq(id))
            .exec(db)
            .await?;
        barrier_group::Entity::delete_by_id(id).exec(db).await?;
    }
    Ok(())
}

async fn insert_group_on<C: ConnectionTrait>(
    db: &C,
    name: &str,
    sides: &UnlinkSides,
) -> Result<(), Error> {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let id = barrier_group::Entity::insert(barrier_group::ActiveModel {
        id: sea_orm::ActiveValue::NotSet,
        name: Set(name.to_string()),
        origin: Set(UNLINK_ORIGIN.to_string()),
        created_at: Set(now),
    })
    .exec(db)
    .await?
    .last_insert_id;
    for (anchor, pairs) in ["a", "b"].into_iter().zip(sides) {
        for chunk in pairs.chunks(200) {
            barrier_member::Entity::insert_many(chunk.iter().map(|(source, identifier)| {
                barrier_member::ActiveModel {
                    group_id: Set(id),
                    source: Set(source.clone()),
                    identifier: Set(identifier.clone()),
                    anchor: Set(anchor.to_string()),
                }
            }))
            .exec(db)
            .await?;
        }
    }
    Ok(())
}

/// Remember the pairs of entries `a` and `b` as the two sides of an unlink,
/// replacing an earlier record of the same two entries.
pub(super) async fn record_unlink_on<C: ConnectionTrait>(
    db: &C,
    a: i64,
    b: i64,
) -> Result<(), Error> {
    let exactly: [BTreeSet<i64>; 2] = [BTreeSet::from([a]), BTreeSet::from([b])];
    let earlier: Vec<i64> = unlink_entries_on(db)
        .await?
        .into_iter()
        .filter(|(_, sides)| *sides == exactly)
        .map(|(id, _)| id)
        .collect();
    delete_groups_on(db, &earlier).await?;
    let mut sides: UnlinkSides = Default::default();
    for (side, entry) in sides.iter_mut().zip([a, b]) {
        *side = entry_source::Entity::find()
            .filter(entry_source::Column::EntryId.eq(entry))
            .all(db)
            .await?
            .into_iter()
            .map(|r| (r.source, r.identifier))
            .collect();
    }
    if sides.iter().any(Vec::is_empty) {
        return Ok(());
    }
    insert_group_on(db, &format!("unlink of entries {a} and {b}"), &sides).await
}

/// A person says the sides `a` and `b` are the same after all: drop every
/// hand-made block between them.
pub(super) async fn lift_blocks_on<C: ConnectionTrait>(
    db: &C,
    a: &HashSet<i64>,
    b: &HashSet<i64>,
) -> Result<(), Error> {
    let groups: Vec<i64> = unlink_entries_on(db)
        .await?
        .into_iter()
        .filter(|(_, sides)| spans(sides, a, b))
        .map(|(id, _)| id)
        .collect();
    delete_groups_on(db, &groups).await?;
    for &x in a {
        for &y in b {
            if x == y {
                continue;
            }
            let (x, y) = ordered_pair(x, y);
            entry_relation::Entity::update_many()
                .col_expr(
                    entry_relation::Column::Enabled,
                    sea_query::Expr::value(false),
                )
                .filter(entry_relation::Column::EntryA.eq(x))
                .filter(entry_relation::Column::EntryB.eq(y))
                .filter(entry_relation::Column::Kind.eq(DIFFERENT_IDENTITY))
                .filter(entry_relation::Column::Origin.is_in(["manual", "user"]))
                .exec(db)
                .await?;
        }
    }
    Ok(())
}

impl MusicDb {
    /// The pairs of each unlink's two sides, for the dedup flush.
    pub async fn unlink_sides(&self) -> Result<Vec<UnlinkSides>, Error> {
        Ok(self
            .barrier_groups()
            .await?
            .into_iter()
            .filter(|g| g.origin == UNLINK_ORIGIN)
            .map(|mut g| {
                [
                    g.anchors.remove("a").unwrap_or_default(),
                    g.anchors.remove("b").unwrap_or_default(),
                ]
            })
            .collect())
    }

    /// Put the `different_identity` row of every unlink on the entries that
    /// hold its pairs now: a split moves pairs to entries without one.
    pub async fn sync_unlink_blocks(&self) -> Result<(), Error> {
        let _guard = self.write_lock.lock().await;
        let txn = begin_write(&self.db).await?;
        for [a, b] in unlink_entries_on(&txn).await?.into_values() {
            for &x in &a {
                for &y in b.iter().filter(|&&y| y != x) {
                    let (low, high) = ordered_pair(x, y);
                    let there = entry_relation::Entity::find()
                        .filter(entry_relation::Column::EntryA.eq(low))
                        .filter(entry_relation::Column::EntryB.eq(high))
                        .filter(entry_relation::Column::Kind.eq(DIFFERENT_IDENTITY))
                        .filter(entry_relation::Column::Enabled.eq(true))
                        .one(&txn)
                        .await?;
                    if there.is_some() {
                        continue;
                    }
                    upsert_relation_on(&txn, x, y, DIFFERENT_IDENTITY, 1.0, "manual", None).await?;
                }
            }
        }
        txn.commit().await?;
        Ok(())
    }

    /// Drop the hand-made blocks between any two of `parts` (an undone
    /// Unmerge).
    pub async fn lift_identity_blocks(&self, parts: &[HashSet<i64>]) -> Result<(), Error> {
        let _guard = self.write_lock.lock().await;
        let txn = begin_write(&self.db).await?;
        for (i, a) in parts.iter().enumerate() {
            for b in &parts[i + 1..] {
                lift_blocks_on(&txn, a, b).await?;
            }
        }
        txn.commit().await?;
        Ok(())
    }

    /// Keep `a` and `b` apart as an unlink made now would, without a ledger
    /// row: the migration of unlinks made before they were permanent.
    pub async fn block_identity(&self, a: i64, b: i64) -> Result<(), Error> {
        let _guard = self.write_lock.lock().await;
        let txn = begin_write(&self.db).await?;
        let (a, b) = ordered_pair(a, b);
        upsert_relation_on(&txn, a, b, DIFFERENT_IDENTITY, 1.0, "manual", None).await?;
        set_relation_enabled_on(&txn, a, b, SAME_IDENTITY, false).await?;
        set_relation_enabled_on(&txn, a, b, "variant", false).await?;
        record_unlink_on(&txn, a, b).await?;
        txn.commit().await?;
        Ok(())
    }
}

/// What `dedup --migrate-unlinks` does to the unlinks made before they
/// were permanent.
#[derive(Debug, Default)]
pub struct UnlinkMigration {
    /// Pairs to keep apart.
    pub block: Vec<(i64, i64)>,
    /// Pairs left alone, and why.
    pub skipped: Vec<(i64, i64, &'static str)>,
    /// Groups the player shows that change: the members now, and the groups
    /// they fall into.
    pub changes: Vec<(Vec<i64>, Vec<Vec<i64>>)>,
}

/// The ledger notes of the player's Unlink and force-unlink, with the
/// judgment each was stored as.
const OLD_UNLINKS: [(&str, &str); 2] = [
    ("unsure", "unlinked from the player UI"),
    (
        DIFFERENT_IDENTITY,
        "force-unlinked (marked different) from the player UI",
    ),
];

impl MusicDb {
    /// The unlinks whose latest manual judgment is still the unlink, and
    /// what blocking them changes. Writes nothing.
    pub async fn plan_unlink_migration(&self) -> Result<UnlinkMigration, Error> {
        let mut latest: BTreeMap<(i64, i64), DedupFeedbackRow> = BTreeMap::new();
        for row in self.all_dedup_feedback().await? {
            if is_manual(&row.origin) {
                latest.insert(ordered_pair(row.entry_a, row.entry_b), row);
            }
        }
        let relations: Vec<RelationRow> = entry_relation::Entity::find()
            .filter(
                entry_relation::Column::Kind.is_in(
                    DISPLAY_SAME_KINDS
                        .iter()
                        .copied()
                        .chain([DIFFERENT_IDENTITY])
                        .chain(EDITION_KINDS.iter().copied()),
                ),
            )
            .all(&self.db)
            .await?
            .into_iter()
            .map(RelationRow::from)
            .collect();
        let entries: HashSet<i64> = entry::Entity::find()
            .select_only()
            .column(entry::Column::Id)
            .into_tuple()
            .all(&self.db)
            .await?
            .into_iter()
            .collect();
        let done: HashSet<[BTreeSet<i64>; 2]> =
            unlink_entries_on(&self.db).await?.into_values().collect();
        let mut by_hand = IdentityDsu::new(entries.iter().copied());
        for r in &relations {
            if r.enabled && r.kind == SAME_IDENTITY && is_manual(&r.origin) {
                by_hand.union(r.entry_a, r.entry_b);
            }
        }

        let mut plan = UnlinkMigration::default();
        for ((a, b), row) in latest {
            let is_unlink = OLD_UNLINKS.iter().any(|&(judgment, note)| {
                row.judgment == judgment && row.note.as_deref() == Some(note)
            });
            if !is_unlink || done.contains(&[BTreeSet::from([a]), BTreeSet::from([b])]) {
                continue;
            }
            if !entries.contains(&a) || !entries.contains(&b) {
                plan.skipped.push((a, b, "an entry no longer exists"));
            } else if by_hand.find(a) == by_hand.find(b) {
                plan.skipped.push((a, b, "linked again by hand"));
            } else {
                plan.block.push((a, b));
            }
        }

        let blocked: HashSet<(i64, i64)> = plan.block.iter().copied().collect();
        let mut after: Vec<RelationRow> = relations
            .iter()
            .filter(|r| {
                !(DISPLAY_SAME_KINDS.contains(&r.kind.as_str())
                    && blocked.contains(&(r.entry_a, r.entry_b)))
            })
            .cloned()
            .collect();
        after.extend(plan.block.iter().map(|&(a, b)| RelationRow {
            entry_a: a,
            entry_b: b,
            kind: DIFFERENT_IDENTITY.to_string(),
            confidence: 1.0,
            origin: "manual".to_string(),
            enabled: true,
            extra: None,
        }));
        let project = |rows: Vec<RelationRow>| {
            build_soft_identity_projection(entries.iter().copied(), rows, DISPLAY_SAME_KINDS)
        };
        let (old, new) = (project(relations), project(after));
        let members = |p: &SoftIdentityProjection, id: i64| {
            p.component_of(id)
                .map(|c| p.members_by_component[&c].clone())
                .unwrap_or_default()
        };
        for group in old.members_by_component.values() {
            let parts: BTreeSet<Vec<i64>> = group.iter().map(|&id| members(&new, id)).collect();
            if parts.len() != 1 || parts.first() != Some(group) {
                plan.changes
                    .push((group.clone(), parts.into_iter().collect()));
            }
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::types::EntryType;

    async fn entries(db: &MusicDb, n: usize) -> Vec<i64> {
        let mut ids = Vec::new();
        for i in 0..n {
            let id = db.insert_entry(Some(EntryType::Track)).await.unwrap();
            db.upsert_stub_pair("x", &format!("p{i}-{id}"), id, None, None)
                .await
                .unwrap();
            ids.push(id);
        }
        ids
    }

    fn judged(a: i64, b: i64, judgment: IdentityJudgment, origin: &str) -> NewDedupFeedback {
        NewDedupFeedback {
            entry_a: a,
            entry_b: b,
            judgment,
            origin: origin.to_string(),
            model_version: None,
            probability: None,
            candidate_channels: None,
            features: None,
            evidence: None,
            note: None,
            supersedes_id: None,
        }
    }

    async fn judge(db: &MusicDb, a: i64, b: i64, judgment: IdentityJudgment, origin: &str) {
        db.record_identity_feedback(judged(a, b, judgment, origin))
            .await
            .unwrap();
    }

    async fn same(db: &MusicDb, a: i64, b: i64) -> bool {
        db.soft_identity_projection_for_display()
            .await
            .unwrap()
            .are_same(a, b)
    }

    use IdentityJudgment::{Different, Same};

    /// A chain through third entries loses its weakest automatic link, a
    /// person's own link staying, and one Link brings everything back.
    #[tokio::test]
    async fn unlink_holds_through_a_third_entry_until_linked() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let ids = entries(&db, 4).await;
        let [a, b, c, d] = ids[..] else {
            unreachable!()
        };
        judge(&db, a, c, Same, "manual").await;
        db.upsert_relation(c, d, SAME_IDENTITY, 0.99, "heuristic", None)
            .await
            .unwrap();
        db.upsert_relation(d, b, "variant", 0.7, "heuristic", None)
            .await
            .unwrap();
        judge(&db, a, b, Different, "manual").await;
        assert!(same(&db, a, c).await && same(&db, a, d).await);
        assert!(!same(&db, a, b).await);

        // The matcher asserting the very pair changes nothing.
        judge(&db, a, b, Same, "heuristic").await;
        assert!(!same(&db, a, b).await);

        judge(&db, a, b, Same, "manual").await;
        assert!(same(&db, a, b).await && same(&db, c, b).await);
        assert!(db.unlink_sides().await.unwrap().is_empty());
    }

    /// Link between any entries of the two sides undoes the unlink.
    #[tokio::test]
    async fn link_through_another_member_lifts_the_block() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let ids = entries(&db, 3).await;
        let [a, b, c] = ids[..] else { unreachable!() };
        judge(&db, b, c, Same, "manual").await;
        judge(&db, a, b, Different, "manual").await;
        judge(&db, a, c, Same, "manual").await;
        assert!(same(&db, a, b).await);
    }

    /// The block follows the pairs through an entry merge and a split.
    #[tokio::test]
    async fn unlink_survives_entry_id_changes() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let ids = entries(&db, 3).await;
        let [a, b, c] = ids[..] else { unreachable!() };
        judge(&db, a, b, Different, "manual").await;
        let pair = db.pairs_by_entry_ids(&[a]).await.unwrap().remove(0);

        db.merge_entries(a, c).await.unwrap();
        db.upsert_relation(c, b, SAME_IDENTITY, 0.9, "heuristic", None)
            .await
            .unwrap();
        assert!(!same(&db, c, b).await);

        // The unlinked pair moves to an entry of its own, as a split does.
        let fresh = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        db.upsert_stub_pair(&pair.0, &pair.1, fresh, None, None)
            .await
            .unwrap();
        entry_source::Entity::update_many()
            .col_expr(entry_source::Column::EntryId, sea_query::Expr::value(fresh))
            .filter(entry_source::Column::Identifier.eq(pair.1.clone()))
            .exec(&db.db)
            .await
            .unwrap();
        db.sync_unlink_blocks().await.unwrap();
        db.upsert_relation(fresh, b, SAME_IDENTITY, 0.9, "heuristic", None)
            .await
            .unwrap();
        assert!(!same(&db, fresh, b).await);
    }

    #[tokio::test]
    async fn migration_blocks_only_unlinks_that_still_stand() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let ids = entries(&db, 7).await;
        let [a, b, c, d, e, f, g] = ids[..] else {
            unreachable!()
        };
        let old_unlink = async |x, y| {
            let mut row = judged(x, y, IdentityJudgment::Unsure, "manual");
            row.note = Some("unlinked from the player UI".into());
            db.upsert_relation(x, y, SAME_IDENTITY, 0.9, "heuristic", None)
                .await
                .unwrap();
            db.record_identity_feedback(row).await.unwrap();
        };
        // Still unlinked, rejoined by the matcher through c.
        old_unlink(a, b).await;
        db.upsert_relation(a, c, SAME_IDENTITY, 0.99, "heuristic", None)
            .await
            .unwrap();
        db.upsert_relation(c, b, SAME_IDENTITY, 0.8, "heuristic", None)
            .await
            .unwrap();
        // Linked again, directly and by hand through g.
        old_unlink(d, e).await;
        judge(&db, d, e, Same, "manual").await;
        old_unlink(e, f).await;
        judge(&db, e, g, Same, "manual").await;
        judge(&db, g, f, Same, "manual").await;

        let plan = db.plan_unlink_migration().await.unwrap();
        assert_eq!(plan.block, [(a, b)]);
        assert_eq!(plan.skipped, [(e, f, "linked again by hand")]);
        assert_eq!(plan.changes, [(vec![a, b, c], vec![vec![a, c], vec![b]])]);
        assert!(same(&db, a, b).await, "planning writes nothing");

        db.block_identity(a, b).await.unwrap();
        assert!(same(&db, a, c).await && !same(&db, a, b).await);
        assert!(db.plan_unlink_migration().await.unwrap().block.is_empty());
    }
}
