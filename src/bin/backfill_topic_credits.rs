//! One-shot backfill of the credits in YouTube's auto-generated videos.
//!
//! The importer stores them as `credits` in `entry_source.track_extra`
//! (`youtube_api/topic.rs`). This re-fetches the videos on "- Topic"
//! channels that were imported before it did, and writes that one field.
//! 50 videos cost one YouTube quota unit.
//!
//! Backs the DB up with `VACUUM INTO` first. `--dry-run` reports without
//! writing.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context as _;
use clap::Parser;
use futures::StreamExt as _;
use musiclib_rs::{
    app_dirs,
    http::HttpClientConfig,
    providers::{
        FetchProvider,
        registry::{RegistryConfig, build_providers},
        types::{EntryFetchOptionsPool, EntrySpecificData, TextCredit},
    },
};
use rusqlite::{Connection, params};
use tracing::{info, warn};

const YOUTUBE: &str = "youtube";

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Store the credits of already imported YouTube Topic videos"
)]
struct Args {
    /// Music library database. Defaults to <data_dir>/musiclib.db.
    #[arg(long)]
    db: Option<PathBuf>,
    /// Provider credentials config. Defaults to <config_dir>/providers.yaml.
    #[arg(long)]
    registry_config: Option<PathBuf>,
    /// HTTP client config. Defaults to <config_dir>/http.yaml.
    #[arg(long)]
    http_config: Option<PathBuf>,
    /// Report what would change, write nothing.
    #[arg(long)]
    dry_run: bool,
    /// Concurrent video fetches; requests are only batched when concurrent.
    #[arg(long, default_value_t = 200)]
    concurrency: usize,
    #[command(flatten)]
    dirs: app_dirs::DirArgs,
}

async fn load_config<T: Default + serde::de::DeserializeOwned>(
    explicit: Option<PathBuf>,
    default: &Path,
) -> anyhow::Result<T> {
    let path = match explicit {
        Some(p) => p,
        None if default.exists() => default.to_owned(),
        None => return Ok(T::default()),
    };
    let text = tokio::fs::read_to_string(&path)
        .await
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(serde_yaml_ng::from_str(&text)?)
}

async fn credits_of(
    provider: Arc<dyn FetchProvider>,
    url: &str,
) -> anyhow::Result<Vec<TextCredit>> {
    let pool = Arc::new(EntryFetchOptionsPool::default());
    let result = provider
        .fetch_entry(YOUTUBE, url, pool, EntryFetchOptionsPool::DEFAULT_ID)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    match result.specific_data {
        EntrySpecificData::Track { credits, .. } => Ok(credits),
        _ => anyhow::bail!("{url} is not a track"),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let res = run().await;
    // Responses still queued for the HTTP cache would be lost on exit.
    musiclib_rs::httpcache::db::flush_all().await;
    res
}

async fn run() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("warn,backfill_topic_credits=info")
            }),
        )
        .init();

    let args = Args::parse();
    args.dirs.apply();
    let config_dir = app_dirs::config_dir();
    let registry_config: RegistryConfig =
        load_config(args.registry_config, &config_dir.join("providers.yaml")).await?;
    let mut http_config: HttpClientConfig =
        load_config(args.http_config, &config_dir.join("http.yaml")).await?;
    http_config.coalescer_rules = musiclib_rs::providers::registry::coalesce_rules();
    let providers = build_providers(&registry_config, http_config.build().await?)?;

    let db_path = args
        .db
        .unwrap_or_else(|| app_dirs::data_dir().join("musiclib.db"));
    let mut conn = Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(60))?;
    let videos: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT v.identifier FROM contribution c \
             JOIN entry_source v ON v.source = c.source AND v.identifier = c.identifier \
             WHERE c.source = ?1 AND c.role = 'uploader' AND c.artist_source = ?1 \
               AND v.fetched_at IS NOT NULL AND v.gone_at IS NULL \
               AND json_extract(v.track_extra, '$.credits') IS NULL \
               AND EXISTS (SELECT 1 FROM entry_alias a WHERE a.source = ?1 \
                 AND a.identifier = c.artist_identifier AND a.name LIKE '% - Topic')",
        )?
        .query_map(params![YOUTUBE], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let Some(sample) = videos.first() else {
        info!("No Topic videos without credits");
        return Ok(());
    };
    let mut provider = None;
    for p in &providers {
        if p.canonicalize(YOUTUBE, sample).await.is_some() {
            provider = Some(Arc::clone(p));
            break;
        }
    }
    let provider = provider.context("no YouTube provider configured")?;

    info!("Re-fetching {} Topic video(s)", videos.len());
    let results = musiclib_rs::http::Activity::global()
        .track(
            futures::stream::iter(videos.into_iter().map(|url| {
                let provider = Arc::clone(&provider);
                async move {
                    let result = credits_of(provider, &url).await;
                    (url, result)
                }
            }))
            .buffer_unordered(args.concurrency.max(1))
            .collect::<Vec<_>>(),
        )
        .await;

    let (mut found, mut uncredited, mut failed) = (Vec::new(), 0, 0);
    for (url, result) in results {
        match result {
            Ok(credits) if credits.is_empty() => uncredited += 1,
            Ok(credits) => found.push((url, credits)),
            Err(e) => {
                failed += 1;
                warn!("Skipping {url}: {e}");
            }
        }
    }
    let lines: usize = found.iter().map(|(_, credits)| credits.len()).sum();
    info!(
        "{}{} video(s) with {lines} credit line(s), {uncredited} without any, {failed} failed",
        if args.dry_run { "[dry run] " } else { "" },
        found.len(),
    );
    if args.dry_run || found.is_empty() {
        return Ok(());
    }

    let backup = db_path.with_extension(format!(
        "db.pre-topic-credits-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
    ));
    info!("Backing up to {}", backup.display());
    conn.execute("VACUUM INTO ?1", params![backup.display().to_string()])?;
    let tx = conn.transaction()?;
    for (url, credits) in &found {
        tx.prepare_cached(
            "UPDATE entry_source \
             SET track_extra = json_set(COALESCE(track_extra, '{}'), '$.credits', json(?1)) \
             WHERE source = ?2 AND identifier = ?3",
        )?
        .execute(params![serde_json::to_string(credits)?, YOUTUBE, url])?;
    }
    tx.commit()?;
    Ok(())
}
