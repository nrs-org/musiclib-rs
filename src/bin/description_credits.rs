//! Credits read from video descriptions (docs/description-credits.md): load
//! the first run's file, take it out again, or run the nightly step (or a
//! catch-up over older videos) by hand.

use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use musiclib_rs::{
    app_dirs,
    musicdb::MusicDb,
    pipeline::description_credits::{self, CatchUp, Config, OpenRouter, Row},
};

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// The library [default: the data directory's musiclib.db]
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Store the accepted credits of a `credits.jsonl`. Adds what's missing.
    Import {
        credits: PathBuf,
        /// The run's `results/all.jsonl`: every video in it counts as read,
        /// those without credits too.
        #[arg(long)]
        results: Option<PathBuf>,
        /// Only report; write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove what was imported (or, with `--batch`, the batches matching).
    Undo {
        /// SQL `LIKE` pattern over batch names: `import:%`, `nightly:%`, `%`.
        #[arg(long, default_value = "import:%")]
        batch: String,
    },
    /// The update's step, now: read descriptions fetched in the last week.
    Nightly {
        /// Count what would be read; ask the model nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Drop the nightly runs' read marks that cost nothing, then read older
    /// videos too.
    CatchUp {
        /// Videos fetched in this many days.
        #[arg(long, default_value_t = 14)]
        days: u32,
        /// US$ this run may spend, apart from the nights' budget.
        #[arg(long, default_value_t = description_credits::CATCH_UP_BUDGET)]
        budget: f64,
        /// Count what would be read; ask the model nothing, write nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

/// The settings and clients a run by hand needs.
fn model_run() -> anyhow::Result<(Config, Arc<dyn musiclib_rs::http::HttpClient>, OpenRouter)> {
    let config = Config::from_env().context(
        "off: needs MUSICLIB_DESCRIPTION_CREDITS=on, OPENROUTER_API_KEY and YOUTUBE_API_KEY",
    )?;
    let model = OpenRouter::new(config.openrouter_key.clone())?;
    Ok((config, musiclib_rs::http::default_http_client(), model))
}

#[derive(serde::Deserialize)]
struct Asked {
    id: String,
}

fn lines<T: serde::de::DeserializeOwned>(path: &PathBuf) -> anyhow::Result<Vec<T>> {
    std::fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| Ok(serde_json::from_str(l)?))
        .collect()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let args = Args::parse();
    let path = args
        .db
        .unwrap_or_else(|| app_dirs::data_dir().join("musiclib.db"));
    anyhow::ensure!(path.is_file(), "no library at {}", path.display());
    let url = format!("sqlite://{}", path.display());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let dry_run = matches!(
        args.command,
        Command::Import { dry_run: true, .. }
            | Command::Nightly { dry_run: true }
            | Command::CatchUp { dry_run: true, .. }
    );
    // A dry run doesn't migrate the library either.
    let db = if dry_run {
        MusicDb::open_edge(&url).await?
    } else {
        MusicDb::new(&url).await?
    };
    match args.command {
        Command::Import {
            credits,
            results,
            dry_run,
        } => {
            let rows: Vec<Row> = lines(&credits)?;
            let asked: BTreeSet<String> = match &results {
                Some(path) => lines::<Asked>(path)?.into_iter().map(|a| a.id).collect(),
                None => BTreeSet::new(),
            };
            let asked: Vec<String> = asked.into_iter().collect();
            let batch = format!("import:{now}");
            let report =
                description_credits::import(&db, &rows, &asked, &batch, dry_run, now).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !dry_run {
                println!("batch {batch}");
            }
        }
        Command::Undo { batch } => {
            let (credits, reads) = db.remove_description_batches(&batch).await?;
            println!("removed {credits} credit(s) and {reads} read mark(s)");
        }
        Command::Nightly { dry_run } => {
            let (config, http, model) = model_run()?;
            let report =
                description_credits::nightly(&db, &http, &config, &model, now, dry_run).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::CatchUp {
            days,
            budget,
            dry_run,
        } => {
            anyhow::ensure!(budget.is_finite(), "the budget must be a number");
            let (config, http, model) = model_run()?;
            let run = CatchUp { days, budget };
            let report =
                description_credits::catch_up(&db, &http, &config, &model, now, run, dry_run)
                    .await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
    }
    Ok(())
}
