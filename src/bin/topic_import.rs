//! Adds looked-up "- Topic" videos to their songs (`pipeline::topic_import`,
//! docs/topic-import.md).

use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicU64},
};

use anyhow::Context as _;
use clap::Parser;
use musiclib_rs::{
    app_dirs,
    http::{HttpClientConfig, quota::QuotaLedger},
    httpcache,
    musicdb::MusicDb,
    pipeline::{
        softmatch::default_soft_match_config,
        topic_import::{self, Row},
    },
    providers::registry::{RegistryConfig, build_providers},
};

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// The looked-up songs, one JSON object a line (`tracks.jsonl`).
    #[arg(long)]
    tracks: PathBuf,
    /// Where the run keeps the identity links of before it, to resume.
    #[arg(long)]
    state: PathBuf,
    /// Where to write what became of every video (JSON).
    #[arg(long)]
    report: PathBuf,
    /// Only select: no request, nothing written to the library.
    #[arg(long)]
    dry_run: bool,
    /// YouTube units the quota ledger (in the HTTP cache) may reach today.
    #[arg(long, default_value_t = 1000)]
    budget: u64,
    /// Songs to take at most, NRS songs first.
    #[arg(long)]
    limit: Option<usize>,
    /// Skip the soft-dedup pass.
    #[arg(long)]
    skip_softmatch: bool,
    /// Music library database. Defaults to <data_dir>/musiclib.db.
    #[arg(long)]
    db: Option<PathBuf>,
    #[command(flatten)]
    dirs: musiclib_rs::app_dirs::DirArgs,
}

async fn config<T: Default + serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    if !path.exists() {
        return Ok(T::default());
    }
    let text = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(serde_yaml_ng::from_str(&text)?)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let result = run().await;
    // Responses still queued for the HTTP cache would be lost on exit.
    httpcache::db::flush_all().await;
    result
}

async fn run() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    let args = Args::parse();
    args.dirs.apply();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let rows: Vec<Row> = std::fs::read_to_string(&args.tracks)
        .with_context(|| format!("reading {}", args.tracks.display()))?
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;

    let config_dir = app_dirs::config_dir();
    let registry: RegistryConfig = config(&config_dir.join("providers.yaml")).await?;
    let mut http_config: HttpClientConfig = config(&config_dir.join("http.yaml")).await?;
    http_config.coalescer_rules = musiclib_rs::providers::registry::coalesce_rules();
    let quota = Arc::new(AtomicU64::new(0));
    http_config.youtube_quota_counter = Some(Arc::clone(&quota));
    let cache_url = http_config
        .db_cache
        .as_ref()
        .context("http.yaml needs a db_cache: the live run reuses the responses")?
        .path
        .clone();
    let ledger = Arc::new(QuotaLedger::new(httpcache::db::connect(cache_url).await?, quota).await?);
    let http = http_config.build().await?;
    let providers = Arc::new(build_providers(&registry, Arc::clone(&http))?);

    let db_path = args
        .db
        .unwrap_or_else(|| app_dirs::data_dir().join("musiclib.db"));
    anyhow::ensure!(db_path.exists(), "no library at {}", db_path.display());
    let db = MusicDb::new(&format!("sqlite://{}?mode=rw", db_path.display())).await?;

    let mut soft_cfg = (!args.skip_softmatch && !args.dry_run)
        .then(default_soft_match_config)
        .flatten();
    anyhow::ensure!(
        args.skip_softmatch || args.dry_run || soft_cfg.is_some(),
        "no match script; pass --skip-softmatch to go without"
    );
    if let Some(cfg) = soft_cfg.as_mut() {
        cfg.http_client = Some(http);
    }

    let report = topic_import::run(
        topic_import::Context {
            db: &db,
            providers: &providers,
            ledger: Arc::clone(&ledger),
            soft_cfg: soft_cfg.as_ref(),
        },
        rows,
        &topic_import::Options {
            state: args.state,
            dry_run: args.dry_run,
            budget: args.budget,
            limit: args.limit,
        },
    )
    .await;
    ledger.flush().await?;
    let report = report?;
    std::fs::write(&args.report, serde_json::to_vec_pretty(&report)?)?;

    let mut counts = std::collections::BTreeMap::new();
    for o in &report.outcomes {
        let kind = o.reason.split([':', '(', '{']).next().unwrap_or_default();
        *counts
            .entry((
                o.status,
                o.nrs,
                kind.trim_end_matches(|c: char| c.is_ascii_digit() || c == ' '),
            ))
            .or_insert(0) += 1;
    }
    for ((status, nrs, reason), n) in counts {
        println!("{n}\t{status}\t{}\t{reason}", if nrs { "nrs" } else { "" });
    }
    println!(
        "{} link(s) taken back after soft-dedup; {} YouTube unit(s) today",
        report.removed_links.len(),
        report.youtube_units_today
    );
    Ok(())
}
