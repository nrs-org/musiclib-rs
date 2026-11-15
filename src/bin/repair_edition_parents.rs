//! One-shot repair for `docs/plan-two-pass-softmatch.md`: applies the
//! one-parent rule (`EditionParents`) to the learned edition rows written
//! before softmatch enforced it.
//!
//! Replays every enabled heuristic/Jev edition row strongest first over the
//! trusted rows, tombstones and `different_song` blocks, deletes the rows
//! the rule refuses, and records `slot_child` on kept rows that name no
//! direction, so later softmatch runs see which slot each one fills.
//! Deleted, not tombstoned: a tombstone means a person rejected the pair.
//!
//! Backs the DB up with `VACUUM INTO` first. `--dry-run` reports without
//! writing.

use std::{collections::BTreeMap, path::PathBuf};

use clap::Parser;
use musiclib_rs::{
    app_dirs,
    musicdb::MusicDb,
    pipeline::softmatch::{edition_parent_repairs, with_slot_child},
};
use rusqlite::{Connection, params};
use tracing::info;

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Apply the one-parent rule to stored learned edition relations"
)]
struct Args {
    /// Music library database. Defaults to <data_dir>/musiclib.db.
    #[arg(long)]
    db: Option<String>,
    /// Report what would change, write nothing.
    #[arg(long)]
    dry_run: bool,
    #[command(flatten)]
    dirs: musiclib_rs::app_dirs::DirArgs,
}

/// The largest sizes and how many groups reach 50 and 20.
fn describe(sizes: &[usize]) -> String {
    let at_least = |n| sizes.iter().filter(|&&s| s >= n).count();
    format!(
        "largest {:?}, {} group(s) >= 50, {} >= 20",
        &sizes[..sizes.len().min(8)],
        at_least(50),
        at_least(20)
    )
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("warn,repair_edition_parents=info")
            }),
        )
        .init();

    let args = Args::parse();
    args.dirs.apply();
    let db_path = args
        .db
        .map(PathBuf::from)
        .unwrap_or_else(|| app_dirs::data_dir().join("musiclib.db"));
    let db_url = format!("sqlite://{}?mode=rw", db_path.display());

    let repairs = edition_parent_repairs(&MusicDb::new(&db_url).await?).await?;
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    for (_, skip) in &repairs.dropped {
        *reasons.entry(format!("{skip:?}")).or_default() += 1;
    }
    let recorded = repairs.kept.iter().filter(|(_, c)| c.is_some()).count();
    let prefix = if args.dry_run { "[dry run] " } else { "" };
    info!(
        "{prefix}keep {} learned edition row(s) ({recorded} gain slot_child), delete {} {reasons:?}",
        repairs.kept.len(),
        repairs.dropped.len()
    );
    info!(
        "{prefix}edition groups before: {}",
        describe(&repairs.sizes_before)
    );
    info!(
        "{prefix}edition groups after:  {}",
        describe(&repairs.sizes_after)
    );
    if args.dry_run {
        return Ok(());
    }

    let mut conn = Connection::open(&db_path)?;
    conn.busy_timeout(std::time::Duration::from_secs(60))?;
    let backup = db_path.with_extension(format!(
        "db.pre-edition-parents-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
    ));
    info!("Backing up to {}", backup.display());
    conn.execute("VACUUM INTO ?1", params![backup.display().to_string()])?;

    let tx = conn.transaction()?;
    for (row, _) in &repairs.dropped {
        tx.execute(
            "DELETE FROM entry_relation WHERE entry_a = ?1 AND entry_b = ?2 AND kind = ?3",
            params![row.entry_a, row.entry_b, row.kind],
        )?;
    }
    for (row, child) in &repairs.kept {
        let Some(child) = child else { continue };
        tx.execute(
            "UPDATE entry_relation SET extra = ?4 WHERE entry_a = ?1 AND entry_b = ?2 AND kind = ?3",
            params![
                row.entry_a,
                row.entry_b,
                row.kind,
                with_slot_child(row.extra.as_deref(), *child)
            ],
        )?;
    }
    tx.commit()?;
    info!("Done");
    Ok(())
}
