//! Attaches the local AnisongDB copy to the library's songs: composer and
//! arranger as text credits, and which anime they open, end or play in.
//!
//! Each matched song gets an `anisongdb` pair on its entry, linked to the
//! source it was recognised by. Entries are never joined or split, and no
//! artist, alias or song entry is added. A run replaces what the last one
//! attached, so running it again after `anisongdb_update` or an import is how
//! it stays current, and `--remove` takes it all back.
//!
//! Backs the library up with `VACUUM INTO` first. `--dry-run` only reports.

use std::{io::Write as _, path::PathBuf};

use anyhow::Context as _;
use clap::Parser;
use musiclib_rs::{
    app_dirs,
    musicdb::MusicDb,
    providers::{
        backends::anisongdb::{Mirror, link, matching},
        registry::RegistryConfig,
    },
};
use rusqlite::params;
use tracing::info;

#[derive(Parser, Debug)]
#[command(version, about = "Attach AnisongDB's songs to library tracks")]
struct Args {
    /// Music library database. Defaults to <data_dir>/musiclib.db.
    #[arg(long)]
    db: Option<PathBuf>,
    /// The local copy. Defaults to the provider's.
    #[arg(long)]
    mirror: Option<PathBuf>,
    /// Provider config. Defaults to <config_dir>/providers.yaml.
    #[arg(long)]
    registry_config: Option<PathBuf>,
    /// Report what would be attached, write nothing.
    #[arg(long)]
    dry_run: bool,
    /// Remove everything attached.
    #[arg(long)]
    remove: bool,
    /// Write what matched and what was held back, one JSON object a line.
    #[arg(long)]
    report: Option<PathBuf>,
    #[command(flatten)]
    dirs: app_dirs::DirArgs,
}

fn report(path: &PathBuf, plan: &matching::Plan) -> anyhow::Result<()> {
    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    for (pair, entry) in plan.pairs.iter().zip(&plan.entries) {
        writeln!(
            out,
            "{}",
            serde_json::json!({
                "entry": entry, "source": pair.anchor.0, "identifier": pair.anchor.1,
                "pair": pair.identifier, "credits": pair.credits, "anime": pair.anime,
            })
        )?;
    }
    for held in &plan.held {
        let line = match held {
            matching::Held::SeveralSongs {
                ann_song_id,
                entries,
            } => serde_json::json!({
                "held": "several_songs", "ann_song_id": ann_song_id, "entries": entries,
            }),
            matching::Held::ComposersDisagree {
                entry,
                ann_song_ids,
            } => serde_json::json!({
                "held": "composers_disagree", "entry": entry, "ann_song_ids": ann_song_ids,
            }),
        };
        writeln!(out, "{line}")?;
    }
    out.flush()?;
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,anisongdb_link=info")),
        )
        .init();
    let args = Args::parse();
    args.dirs.apply();
    let db_path = args
        .db
        .unwrap_or_else(|| app_dirs::data_dir().join("musiclib.db"));
    let mirror = if args.remove {
        None
    } else {
        let path = match args.mirror {
            Some(path) => path,
            None => RegistryConfig::load(args.registry_config.as_deref())?
                .anisongdb
                .context("anisongdb is turned off in the provider config")?
                .db_path(),
        };
        anyhow::ensure!(
            path.exists(),
            "{} is missing; run anisongdb_update",
            path.display()
        );
        Some(Mirror::create(&path).with_context(|| format!("opening {}", path.display()))?)
    };

    let read = link::open(&db_path).with_context(|| format!("opening {}", db_path.display()))?;
    let plan = match &mirror {
        None => matching::Plan::default(),
        Some(mirror) => {
            let songs = mirror.songs()?;
            anyhow::ensure!(!songs.is_empty(), "the local copy is empty");
            matching::plan(&link::read(&read)?, &songs)
        }
    };
    info!(
        "{}{} song(s) matched by {} row(s), {} held back",
        if args.dry_run { "[dry run] " } else { "" },
        plan.pairs.len(),
        plan.matched.len(),
        plan.held.len()
    );
    if let Some(path) = &args.report {
        report(path, &plan)?;
    }
    if args.dry_run {
        return Ok(());
    }

    let backup = db_path.with_extension(format!(
        "db.pre-anisongdb-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
    ));
    info!("Backing up to {}", backup.display());
    read.execute("VACUUM INTO ?1", params![backup.display().to_string()])?;
    drop(read);

    let db = MusicDb::new(&format!("sqlite://{}?mode=rw", db_path.display())).await?;
    let done = db.apply_anisong(&plan.pairs).await?;
    if let Some(mirror) = &mirror {
        mirror.set_matched(&plan.matched)?;
    }
    info!(
        "{} pair(s) added, {} updated, {} removed",
        done.added, done.updated, done.removed
    );
    Ok(())
}
