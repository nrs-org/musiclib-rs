use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::Context as _;
use clap::Parser;
use musiclib_rs::{
    app_dirs, fetch_presets,
    http::{HttpClientConfig, quota::QuotaLedger},
    httpcache,
    musicdb::{LINKS_COMPLETE, MusicDb},
    pipeline::{
        dedup::{DedupConfig, enforce_barriers},
        ingest::ingest_entries,
        progress,
        promote::{self, PromoteConfig, PromoteContext},
        softmatch::default_soft_match_config,
        softmatch::match_changed_entries_offloaded,
        update::{PromoteRequest, UpdateContext, UpdateOptions, run_update},
    },
    providers::{
        fetch_options_yaml::load_from_file,
        listing::{ListingMode, ListingStore, QuotaBudget},
        registry::{RegistryConfig, build_providers_with_listings},
        types::{
            ChildMatcher, ChildMatcherExpr, ChildRule, EntryFetchOptions, EntryFetchOptionsPool,
        },
    },
};
use tracing::{info, warn};

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// URL(s) to import. All are traversed together in one run, so their
    /// fetches share API batches.
    #[arg(required_unless_present_any = ["url_file", "backfill_links", "update", "promote"])]
    urls: Vec<String>,
    /// File with more URLs to import, one per line (blank lines and lines
    /// starting with `#` are ignored).
    #[arg(long)]
    url_file: Option<PathBuf>,
    /// Fetch-options YAML file. A bare filename (no path separator) is resolved
    /// relative to <config_dir>/fetch_options/.
    #[arg(long)]
    fetch_options: Option<String>,
    /// Music library database. Defaults to <state_dir>/musiclib.db.
    #[arg(long)]
    db: Option<String>,
    /// Provider credentials config. Defaults to <config_dir>/providers.yaml.
    #[arg(long)]
    registry_config: Option<String>,
    /// HTTP client config. Defaults to <config_dir>/http.yaml.
    #[arg(long)]
    http_config: Option<String>,
    /// Instead of importing URLs, re-import every fetched pair (listing
    /// children, fetching none) to record the identity links each states,
    /// retry the ones that fail once, then mark the DB's links complete so
    /// re-imports can split entries (docs/plan-identity-retraction.md).
    #[arg(long, conflicts_with_all = ["urls", "url_file", "fetch_options"])]
    backfill_links: bool,
    /// Instead of importing URLs, run the library update over the update
    /// roots the player keeps (every enabled one): sync the MusicBrainz
    /// mirror, walk the roots refreshing their listings within
    /// `--quota-budget` (default 8000), then full-refresh the oldest
    /// snapshots with what's left (docs/plan-update-roots.md). For cron.
    #[arg(
        long,
        conflicts_with_all = ["urls", "url_file", "fetch_options", "backfill_links", "refresh"]
    )]
    update: bool,
    /// Instead of importing URLs, give full data to the name-only songs the
    /// update would (`pipeline::promote`): played, in a playlist or in NRS
    /// (`$NRS_APP_URL`), then one soft-dedup pass. `--quota-budget` (default
    /// 8000) bounds the day's YouTube units.
    #[arg(
        long,
        conflicts_with_all = ["urls", "url_file", "fetch_options", "backfill_links", "refresh", "update"]
    )]
    promote: bool,
    /// With `--promote`: only list what would be imported.
    #[arg(long, requires = "promote")]
    dry_run: bool,
    /// With `--promote`: songs to take at most (default
    /// `$MUSICLIB_PROMOTE_CAP`, or 200).
    #[arg(long, requires = "promote")]
    cap: Option<usize>,
    /// With `--update`: packets a self-hosted MusicBrainz server may be
    /// behind the newest published one before the update refuses to run.
    #[arg(long, default_value_t = 36, requires = "update")]
    mb_max_server_lag: i64,
    /// With `--update`: walk every root in full. Otherwise a root is walked
    /// in full only when it never was, its fetch options changed, or its
    /// last full walk is a week old; between those, what earlier runs
    /// fetched is skipped (docs/plan-fast-update.md, Phase 3b).
    #[arg(long, requires = "update")]
    full: bool,
    /// Skip the pre-import pass that re-applies violated barriers.
    #[arg(long)]
    skip_dedup: bool,
    /// Skip the post-import online soft-match pass.
    #[arg(long)]
    skip_softmatch: bool,
    /// Safety cap on entity fetches for the whole run. If the traversal
    /// needs more, it stops fetching and the run fails and is rolled back,
    /// rather than committing a partial import (re-running with a higher cap
    /// is cheap: responses are in the HTTP cache).
    #[arg(long)]
    max_fetches: Option<usize>,
    /// Refresh growing listings (uploads, discographies, playlists) instead
    /// of serving their snapshots. `auto` (the bare flag) refreshes YouTube
    /// uploads incrementally and the rest in full; `full` refetches all.
    /// (`--refresh=full` needs the `=`, so `--refresh <url>` reads the URL.)
    #[arg(
        long,
        value_enum,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "auto"
    )]
    refresh: Option<RefreshArg>,
    /// YouTube units refreshes may use today, counting every run's usage
    /// (Pacific-time day). Once spent, listings are served from their
    /// snapshots. With `--refresh`, the rest of the budget goes to full
    /// refreshes of the oldest uploads snapshots after the import. Meant for
    /// the cron job; leave it off for manual refreshes.
    #[arg(long)]
    quota_budget: Option<u64>,
    /// Skip the full-refresh pass after the import. For all but the last of
    /// several runs sharing one day's budget, so an early run's pass doesn't
    /// spend what later runs need for finding new items.
    #[arg(long)]
    no_full_refresh_pass: bool,
    #[command(flatten)]
    dirs: musiclib_rs::app_dirs::DirArgs,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum RefreshArg {
    Auto,
    Full,
}

/// Load YAML config from an explicit path (errors if missing) or a default
/// path (silently falls back to T::default() if missing).
async fn load_config<T: Default + serde::de::DeserializeOwned>(
    explicit: Option<&str>,
    default: &Path,
) -> anyhow::Result<T> {
    let path = match explicit {
        Some(p) => PathBuf::from(p),
        None if default.exists() => default.to_owned(),
        None => return Ok(T::default()),
    };
    let text = tokio::fs::read_to_string(&path)
        .await
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(serde_yaml_ng::from_str(&text)?)
}

fn resolve_fetch_options(s: &str) -> PathBuf {
    let p = Path::new(s);
    if p.is_absolute() || p.components().count() > 1 {
        p.to_owned()
    } else {
        app_dirs::config_dir().join("fetch_options").join(p)
    }
}

/// `--backfill-links`: see its doc on `Args`.
async fn backfill_links(
    db: &MusicDb,
    providers: &Arc<Vec<Arc<dyn musiclib_rs::providers::FetchProvider>>>,
) -> anyhow::Result<()> {
    /// Pairs per import run: each commits on its own, so an interrupted
    /// backfill keeps what it finished.
    const RUN_SIZE: usize = 1000;
    let mut pool = EntryFetchOptionsPool::default();
    let root_id = pool.insert(EntryFetchOptions {
        child_rules: vec![],
    });
    let pool = Arc::new(pool);
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let mut pending = db.live_fetched_pairs(None).await?;
    info!(
        "Backfilling links: re-importing {} fetched pair(s)",
        pending.len()
    );
    for pass in 1..=2 {
        let urls: Vec<String> = pending.iter().map(|(_, id)| id.clone()).collect();
        let runs = urls.len().div_ceil(RUN_SIZE);
        for (n, chunk) in urls.chunks(RUN_SIZE).enumerate() {
            info!("Pass {pass}, run {}/{runs}", n + 1);
            ingest_entries(
                db,
                providers,
                &pool,
                root_id,
                None,
                chunk.to_vec(),
                None,
                None,
                false,
            )
            .await?;
        }
        pending = db.live_fetched_pairs(Some(started)).await?;
        if pending.is_empty() {
            break;
        }
        warn!(
            "{} pair(s) failed to re-fetch{}: {:?}",
            pending.len(),
            if pass == 1 {
                "; retrying them once"
            } else {
                ""
            },
            pending.iter().take(20).collect::<Vec<_>>(),
        );
    }
    db.set_setting(LINKS_COMPLETE, "1").await?;
    info!(
        "Links backfilled ({} pair(s) never re-fetched); re-imports now split entries a removed link disconnects",
        pending.len()
    );
    Ok(())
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

    let args = Args::parse();
    args.dirs.apply();
    let config_dir = app_dirs::config_dir();

    let registry_config: RegistryConfig = load_config(
        args.registry_config.as_deref(),
        &config_dir.join("providers.yaml"),
    )
    .await?;

    let mut http_config: HttpClientConfig =
        load_config(args.http_config.as_deref(), &config_dir.join("http.yaml")).await?;
    http_config.coalescer_rules = musiclib_rs::providers::registry::coalesce_rules();

    let youtube_quota = Arc::new(AtomicU64::new(0));
    http_config.youtube_quota_counter = Some(Arc::clone(&youtube_quota));

    // Listing snapshots and the quota ledger live in the HTTP cache DB
    // (in memory when there's none: every listing is then a snapshot miss).
    let cache_db_url = http_config
        .db_cache
        .as_ref()
        .map_or_else(|| "sqlite::memory:".to_owned(), |c| c.path.clone());
    let cache_db = httpcache::db::connect(cache_db_url).await?;
    let ledger = Arc::new(QuotaLedger::new(cache_db.clone(), Arc::clone(&youtube_quota)).await?);
    let listing_db = cache_db.clone();
    let mode = match args.refresh {
        None => ListingMode::Cached,
        Some(RefreshArg::Auto) => ListingMode::Auto,
        Some(RefreshArg::Full) => ListingMode::Full,
    };
    let mut listings = ListingStore::new(cache_db, mode)
        .await?
        .with_kind_modes(registry_config.listings.clone());
    if let Some(units) = args.quota_budget {
        listings = listings.with_budget(QuotaBudget {
            units,
            ledger: Arc::clone(&ledger),
        });
    }
    let listings = Arc::new(listings);

    // The quota total is otherwise only logged once, at clean exit — a killed
    // process (SIGTERM during a batch, common when driving many imports and
    // culling stuck/unwanted ones) leaves no record at all of what it really
    // consumed, even though the counter itself was tracking correctly the
    // whole time. Log it periodically too so a killed run's log still has a
    // recent, accurate figure instead of nothing.
    // The ledger is flushed on the same tick, so a killed run's units still
    // count toward the day.
    {
        let youtube_quota = Arc::clone(&youtube_quota);
        let ledger = Arc::clone(&ledger);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            interval.tick().await; // skip the immediate first tick
            loop {
                interval.tick().await;
                info!(
                    "YouTube Data API quota used so far: {} unit(s)",
                    youtube_quota.load(Ordering::Relaxed),
                );
                if let Err(e) = ledger.flush().await {
                    warn!("recording YouTube quota use failed: {e}");
                }
            }
        });
    }

    let http = http_config.build().await?;
    // Cloned before `http` is wrapped/consumed below — see softmatch.rs's
    // analogous clone for why the script-facing `http_call(...)` primitive
    // gets the raw (non-progress-wrapped) client.
    let http_for_script = Arc::clone(&http);
    let http = progress::ProgressHttpClient::new(http);

    tracing_subscriber::fmt()
        .with_writer(progress::MultiProgressMakeWriter::new(Arc::clone(
            &http.multi,
        )))
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    // A MusicBrainz URL mirror ahead of its self-hosted server would send
    // lookups for links the server doesn't have yet, and cache the 404s.
    // (`--update` syncs the mirror itself, which checks the same.)
    if !args.update
        && let Some(mb) = registry_config.musicbrainz.clone()
    {
        tokio::task::spawn_blocking(move || musiclib_rs::mb_freshness::check_before_import(&mb))
            .await??;
    }

    let providers = build_providers_with_listings(
        &registry_config,
        Arc::clone(&http) as Arc<dyn musiclib_rs::http::HttpClient>,
        Some(Arc::clone(&listings)),
    )?;
    if providers.is_empty() {
        anyhow::bail!("No providers available -- check your credential env vars");
    }
    info!("Loaded {} provider(s)", providers.len());
    let providers = Arc::new(providers);

    let db_path = args
        .db
        .map(PathBuf::from)
        .unwrap_or_else(|| app_dirs::data_dir().join("musiclib.db"));
    tokio::fs::create_dir_all(db_path.parent().unwrap()).await?;
    let db = MusicDb::new(&format!("sqlite://{}?mode=rwc", db_path.display())).await?;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let nrs_url = std::env::var("NRS_APP_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:3737".to_string());
    let cap = args.cap.unwrap_or_else(|| PromoteConfig::from_env().cap);

    // Before anything that writes, so listing is as harmless as it can be.
    if args.dry_run {
        let nrs_urls = promote::nrs_track_urls(&nrs_url).await.unwrap_or_else(|e| {
            warn!("NRS didn't answer, its songs aren't listed: {e:#}");
            Vec::new()
        });
        let selection = promote::select(&db, &nrs_urls, now, cap).await?;
        for c in &selection.candidates {
            println!(
                "e{}\t{}\t{}\t{:?}\t{} play(s)\t{}",
                c.entry_id,
                c.title.as_deref().unwrap_or("?"),
                c.artists.join(", "),
                c.reasons,
                c.plays,
                c.pairs.first().map_or("", |p| p.1.as_str()),
            );
        }
        println!(
            "{} of {} qualifying song(s); {} waiting to be retried, {} with nothing to fetch",
            selection.candidates.len(),
            selection.eligible,
            selection.waiting,
            selection.unfetchable,
        );
        return Ok(());
    }

    if !args.skip_dedup {
        enforce_barriers(&providers, &db).await?;
    }

    if args.backfill_links {
        backfill_links(&db, &providers).await?;
        info!(
            "YouTube Data API quota used: {} unit(s)",
            youtube_quota.load(Ordering::Relaxed),
        );
        return Ok(());
    }

    let mut soft_cfg = (!args.skip_softmatch)
        .then(default_soft_match_config)
        .flatten();
    if let Some(cfg) = soft_cfg.as_mut() {
        cfg.http_client = Some(Arc::clone(&http_for_script));
    }

    if args.promote {
        let nrs_urls = promote::nrs_track_urls(&nrs_url).await.unwrap_or_else(|e| {
            warn!("NRS didn't answer, its songs wait for another run: {e:#}");
            Vec::new()
        });
        let selection = promote::select(&db, &nrs_urls, now, cap).await?;
        info!(
            "{} qualifying song(s), {} taken",
            selection.eligible,
            selection.candidates.len()
        );
        let report = promote::promote(
            PromoteContext {
                db: &db,
                providers: &providers,
                http: Arc::clone(&http) as Arc<dyn musiclib_rs::http::HttpClient>,
                youtube_budget: Some((Arc::clone(&ledger), args.quota_budget.unwrap_or(8000))),
                ytmusicapi_url: registry_config.ytmusicapi_url(),
                fetch_options_dir: fetch_presets::dir(),
                progress: None,
                on_progress: Some(Arc::new(|done, of| info!("promoted {done} of {of}"))),
            },
            selection,
            now,
        )
        .await?;
        // Record the quota now: a failed soft dedup must not lose it.
        ledger.flush().await?;
        if let Some(cfg) = &soft_cfg {
            match_changed_entries_offloaded(
                db.clone(),
                DedupConfig::load(&db).await?,
                Arc::clone(&providers),
                cfg.clone(),
            )
            .await?;
        }
        ledger.flush().await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    if args.update {
        let roots: Vec<_> = db
            .update_roots()
            .await?
            .into_iter()
            .filter(|r| r.enabled)
            .collect();
        if roots.is_empty() {
            anyhow::bail!("no enabled update roots; add some in the player");
        }
        info!("Updating {} root(s)", roots.len());
        let report = run_update(
            UpdateContext {
                db: &db,
                registry: &registry_config,
                http,
                listing_db,
                ledger: Arc::clone(&ledger),
                youtube_quota: Arc::clone(&youtube_quota),
                soft_cfg: soft_cfg.as_ref(),
                progress: None,
                on_step: None,
                fetch_options_dir: fetch_presets::dir(),
                promote: PromoteConfig::from_env().enabled.then(|| PromoteRequest {
                    cap,
                    nrs_url: Some(nrs_url.clone()),
                }),
            },
            &roots,
            &UpdateOptions {
                quota_budget: Some(args.quota_budget.unwrap_or(8000)),
                mb_max_server_lag: Some(args.mb_max_server_lag),
                full: args.full,
                ..UpdateOptions::default()
            },
            now,
        )
        .await?;
        let failed: Vec<_> = report.roots.iter().filter(|r| r.error.is_some()).collect();
        for root in &failed {
            warn!(
                "root {} ({}) failed: {}",
                root.id,
                root.url,
                root.error.as_deref().unwrap_or_default()
            );
        }
        if !failed.is_empty() {
            anyhow::bail!("{} of {} root(s) failed", failed.len(), report.roots.len());
        }
        info!("Done.");
        return Ok(());
    }

    let (pool, root_id) = match args.fetch_options.as_deref() {
        Some(s) => {
            let path = resolve_fetch_options(s);
            let (pool, root_id, _hash) = load_from_file(&path).await?;
            info!("Fetch options: {}", path.display());
            (pool, root_id)
        }
        None => {
            let mut pool = EntryFetchOptionsPool::default();
            let root_id = pool.insert(EntryFetchOptions {
                child_rules: vec![ChildRule {
                    matcher: ChildMatcherExpr::Matcher(ChildMatcher::Always),
                    options_id: Some(EntryFetchOptionsPool::DEFAULT_ID),
                }],
            });
            info!("Fetch options: default (1 level deep)");
            (Arc::new(pool), root_id)
        }
    };

    let mut urls = args.urls;
    if let Some(path) = &args.url_file {
        let text = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("reading {}", path.display()))?;
        urls.extend(
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(str::to_owned),
        );
    }
    if urls.is_empty() {
        anyhow::bail!("no URLs to import");
    }
    info!("Importing {} URL(s)", urls.len());

    let outcome = ingest_entries(
        &db,
        &providers,
        &pool,
        root_id,
        soft_cfg.as_ref(),
        urls.clone(),
        None,
        args.max_fetches,
        false,
    )
    .await?;
    for (url, entry_id) in urls.iter().zip(&outcome.entry_ids) {
        match entry_id {
            Some(id) => info!(entry_id = id, url, "Ingested"),
            None => info!(
                url,
                "No provider recognised the input URL; nothing ingested"
            ),
        }
    }

    // Full refreshes of the oldest uploads snapshots, with whatever budget
    // the import left. Items they find are imported by the next run.
    if args.refresh.is_some() && !args.no_full_refresh_pass {
        listings.full_refresh_pass().await?;
    }
    listings.log_summary().await;

    info!(
        "YouTube Data API quota used: {} unit(s)",
        youtube_quota.load(Ordering::Relaxed),
    );
    match ledger.used_today().await {
        Ok(units) => info!("YouTube Data API quota used today, all runs: {units} unit(s)"),
        Err(e) => warn!("recording YouTube quota use failed: {e}"),
    }
    info!("Done.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{Args, RefreshArg};

    /// A bare `--refresh` is `auto` and leaves a following URL alone; only
    /// `--refresh=full` takes a value.
    #[test]
    fn refresh_flag_parsing() {
        let args = Args::try_parse_from(["import", "--refresh", "https://youtu.be/x"]).unwrap();
        assert!(matches!(args.refresh, Some(RefreshArg::Auto)));
        assert_eq!(args.urls, ["https://youtu.be/x"]);

        let args = Args::try_parse_from(["import", "--refresh=full", "u"]).unwrap();
        assert!(matches!(args.refresh, Some(RefreshArg::Full)));

        let args = Args::try_parse_from(["import", "u"]).unwrap();
        assert!(args.refresh.is_none());
        assert!(Args::try_parse_from(["import", "--refresh=bogus", "u"]).is_err());
    }
}
