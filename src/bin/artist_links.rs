//! Joins of artist accounts that MusicBrainz lists, and the suggestions for
//! the rest (`pipeline::artist_links`, docs/artist-page-links.md).
//!
//! `backfill` only reports unless `--apply` is given. It asks the local
//! MusicBrainz server (never musicbrainz.org) and needs its URL mirror.

use std::{path::PathBuf, sync::Arc};

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use musiclib_rs::{
    app_dirs,
    musicdb::MusicDb,
    pipeline::artist_links::{self, Join, Options},
    providers::{
        FetchProvider,
        registry::{RegistryConfig, build_providers},
    },
};
use serde_json::json;

#[derive(Parser, Debug)]
#[command(version, about = "Join artist accounts MusicBrainz lists")]
struct Args {
    /// Music library database. Defaults to <data_dir>/musiclib.db.
    #[arg(long)]
    db: Option<PathBuf>,
    /// Provider config. Defaults to <config_dir>/providers.yaml.
    #[arg(long)]
    registry_config: Option<PathBuf>,
    #[command(flatten)]
    dirs: app_dirs::DirArgs,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Join every account MusicBrainz lists under one artist. A dry run
    /// without `--apply`.
    Backfill {
        #[arg(long)]
        apply: bool,
        /// Write the joins, with the names of both sides, to this file.
        #[arg(long)]
        json: Option<PathBuf>,
    },
    /// Refresh the stored suggestions. Joins nothing.
    Suggest,
    /// The page joins in force.
    List {
        /// Only one run's.
        #[arg(long)]
        batch: Option<i64>,
    },
    /// Turn page joins off for good: they are not made again. A dry run
    /// without `--apply`.
    Undo {
        /// Only one run's.
        #[arg(long)]
        batch: Option<i64>,
        #[arg(long)]
        apply: bool,
    },
}

async fn providers(args: &Args) -> anyhow::Result<Vec<Arc<dyn FetchProvider>>> {
    let config = RegistryConfig::load(args.registry_config.as_deref())?;
    Ok(build_providers(
        &config,
        musiclib_rs::http::default_http_client(),
    )?)
}

/// A join with the names and accounts of the two sides.
async fn described(db: &MusicDb, join: &Join) -> anyhow::Result<serde_json::Value> {
    let side = async |entry: i64| -> anyhow::Result<serde_json::Value> {
        let pairs = db.pairs_by_entry_ids(&[entry]).await?;
        let names = db.names_of_pairs(&pairs).await?;
        Ok(json!({
            "entry": entry,
            "name": names.first().map(|(_, n)| n),
            "accounts": pairs.iter().map(|(s, i)| format!("{s} {i}")).collect::<Vec<_>>(),
        }))
    };
    let mut out = serde_json::to_value(join)?;
    out["artist"] = side(join.artist_entry).await?;
    out["account"] = side(join.page_entry).await?;
    Ok(out)
}

fn line(join: &Join) -> String {
    format!(
        "batch {} entries {} + {}: {} lists {} ({})",
        join.link.batch,
        join.artist_entry,
        join.page_entry,
        join.link.mb_name,
        join.link.page,
        join.link.relation
    )
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("warn,musiclib_rs::pipeline::artist_links=info")
            }),
        )
        .init();
    let args = Args::parse();
    args.dirs.apply();
    let db_path = args
        .db
        .clone()
        .unwrap_or_else(|| app_dirs::data_dir().join("musiclib.db"));
    let db = MusicDb::new(&format!("sqlite://{}?mode=rwc", db_path.display()))
        .await
        .with_context(|| format!("opening {}", db_path.display()))?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    match &args.command {
        Command::Backfill { apply, json } => {
            let providers = providers(&args).await?;
            let opts = Options {
                scope: None,
                apply: *apply,
                suggest: false,
            };
            let report = artist_links::run(&db, &providers, &opts, now).await?;
            anyhow::ensure!(
                report.pages > 0,
                "no local MusicBrainz server and URL mirror to ask (providers.yaml)"
            );
            if let Some(path) = json {
                let mut joins = Vec::with_capacity(report.joins.len());
                for join in &report.joins {
                    joins.push(described(&db, join).await?);
                }
                std::fs::write(path, serde_json::to_string_pretty(&joins)?)?;
            }
            println!(
                "{} page(s) asked, {} failed; {} shared page(s)",
                report.pages, report.failed_lookups, report.shared_pages
            );
            println!(
                "{} join(s) {}; {} turned off",
                report.joins.len(),
                if *apply {
                    format!("made (batch {now})")
                } else {
                    "would be made (dry run)".to_owned()
                },
                report.retracted.len()
            );
        }
        Command::Suggest => {
            let providers = providers(&args).await?;
            let opts = Options {
                scope: None,
                apply: false,
                suggest: true,
            };
            let report = artist_links::run(&db, &providers, &opts, now).await?;
            println!(
                "{} suggestion(s): {:?}",
                report.suggestions, report.suggestions_by_kind
            );
        }
        Command::List { batch } => {
            for join in artist_links::list(&db).await? {
                if batch.is_none_or(|b| b == join.link.batch) {
                    println!("{}", line(&join));
                }
            }
        }
        Command::Undo { batch, apply } => {
            let undone = artist_links::undo(&db, *batch, *apply).await?;
            for join in &undone {
                println!("{}", line(join));
            }
            println!(
                "{} join(s) {}",
                undone.len(),
                if *apply {
                    "turned off"
                } else {
                    "would be turned off (dry run)"
                }
            );
        }
    }
    Ok(())
}
