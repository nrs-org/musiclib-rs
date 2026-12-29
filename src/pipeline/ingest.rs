//! One full "URL in, entry out" ingest run: fetch, flush to the DB, reconcile
//! dedup-barrier tags, and run online soft-dedup. This is exactly the
//! sequence the `import` CLI binary runs; it is factored out here so any
//! caller (the CLI, the `server` binary's store-protocol `ingest` job) can
//! trigger it as a plain function call instead of shelling out.

use std::{collections::HashSet, sync::Arc, time::Duration};

use tracing::warn;

use crate::{
    http::Activity,
    musicdb::MusicDb,
    providers::{
        FetchProvider, registry::canonicalize as canonicalize_raw,
        std_values::StandardProviderKeys, types::EntryFetchOptionsPool,
    },
};

use super::{
    artist_links,
    dedup::DedupConfig,
    flush::flush,
    importer::import,
    softmatch::{SoftMatchConfig, match_changed_entries_offloaded},
    state::{ImportPhase, ImportProgress, LinkVia, Pair, State, StubInfo},
};

/// Once `State`'s estimated buffered size (`State::approx_bytes`) crosses
/// this, the watchdog spawned by `ingest_entry` drains it with a periodic
/// flush. A large artist discography (many tracks, each with its own alias
/// list) can otherwise hold gigabytes of `PairMetadata`/`ChildEdge` in memory
/// for the entire traversal before today's single end-of-import flush ever
/// runs.
const DEFAULT_FLUSH_THRESHOLD_BYTES: usize = 256 * 1024 * 1024;

/// How often the watchdog checks `State::approx_bytes` against the
/// threshold. Cheap (an atomic load), so this can be short without adding
/// meaningful overhead.
const FLUSH_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// Result of ingesting one URL.
pub struct IngestOutcome {
    /// The entry the input URL now belongs to, if any provider recognised it.
    /// `None` means every provider rejected the URL outright (nothing was
    /// fetched or written).
    pub entry_id: Option<i64>,
    /// Every entry touched by the flush (the ingested entry plus anything
    /// that got merged into or cross-linked with it). Useful to callers that
    /// want to look past the single `entry_id`, e.g. for audit logging.
    pub touched_ids: HashSet<i64>,
}

/// Result of ingesting several URLs in one run (see [`ingest_entries`]).
pub struct MultiIngestOutcome {
    /// Per input URL, in input order: the entry it now belongs to (see
    /// [`IngestOutcome::entry_id`]).
    pub entry_ids: Vec<Option<i64>>,
    /// Every entry touched by the run's flush, across all URLs.
    pub touched_ids: HashSet<i64>,
}

/// Ingest `url`: a single-URL [`ingest_entries`].
#[allow(clippy::too_many_arguments)]
pub async fn ingest_entry(
    db: &MusicDb,
    providers: &Arc<Vec<Arc<dyn FetchProvider>>>,
    pool: &Arc<EntryFetchOptionsPool>,
    options_id: crate::providers::types::OptionsId,
    soft_cfg: Option<&SoftMatchConfig>,
    url: String,
    progress: Option<Arc<dyn ImportProgress>>,
) -> anyhow::Result<IngestOutcome> {
    let outcome = ingest_entries(
        db,
        providers,
        pool,
        options_id,
        soft_cfg,
        vec![url],
        progress,
        None,
        false,
    )
    .await?;
    Ok(IngestOutcome {
        entry_id: outcome.entry_ids.into_iter().next().flatten(),
        touched_ids: outcome.touched_ids,
    })
}

/// Ingest every URL in `urls` as one run: fetch via `providers`/`pool` starting at `options_id`, flush
/// into `db` under its stored barriers (`DedupConfig::load`), and (if
/// `soft_cfg` is given) run online soft-dedup against every new or changed
/// entry (`softmatch::match_changed_entries`).
///
/// All URLs are traversed concurrently against one shared `State`, so their
/// fetches land in the same coalescer batches and an entity reachable from
/// several URLs is fetched once.
///
/// `progress`, if given, is wired straight into the `State` driving this
/// run's `import()` traversal — see `state::ImportProgress`. The CLI passes
/// `None`; the `server` binary uses it to feed its job progress display.
///
/// `prune` makes the walk skip what an earlier run already fetched, except
/// the `urls` themselves and owners of growing listings (`State::prunes`):
/// the library update's walk between full walks.
///
/// The whole run is wrapped in an `import_run` (see `MusicDb::start_import_run`):
/// while the traversal is in flight, a background watchdog periodically
/// flushes buffered `State` once it grows past `DEFAULT_FLUSH_THRESHOLD_BYTES`,
/// so a large discography no longer has to be held in memory for the entire
/// import. Every row those periodic flushes write is tagged with the run id,
/// which is what makes this safe: if `ingest_entries` errors out, or the
/// process is killed outright before it gets the chance, the run's rows are
/// purged (immediately on an ordinary error; by `MusicDb::recover_pending_import_runs`
/// on the next startup after a hard crash) rather than left as a
/// half-imported entity sitting in the library. See `pipeline::flush`'s doc
/// comment for why a periodic flush never needs anything more than a plain
/// delete-by-tag to undo.
#[allow(clippy::too_many_arguments)]
pub async fn ingest_entries(
    db: &MusicDb,
    providers: &Arc<Vec<Arc<dyn FetchProvider>>>,
    pool: &Arc<EntryFetchOptionsPool>,
    options_id: crate::providers::types::OptionsId,
    soft_cfg: Option<&SoftMatchConfig>,
    urls: Vec<String>,
    progress: Option<Arc<dyn ImportProgress>>,
    max_fetches: Option<usize>,
    prune: bool,
) -> anyhow::Result<MultiIngestOutcome> {
    ingest_linked(
        db,
        providers,
        pool,
        options_id,
        soft_cfg,
        urls,
        Vec::new(),
        progress,
        max_fetches,
        prune,
    )
    .await
}

/// [`ingest_entries`], also stating that each pair of `links` is one entity,
/// as though a fetch of its first pair had said so. For identity found about
/// entries that won't be fetched again (`vocadb_link`).
#[allow(clippy::too_many_arguments)]
pub async fn ingest_linked(
    db: &MusicDb,
    providers: &Arc<Vec<Arc<dyn FetchProvider>>>,
    pool: &Arc<EntryFetchOptionsPool>,
    options_id: crate::providers::types::OptionsId,
    soft_cfg: Option<&SoftMatchConfig>,
    urls: Vec<String>,
    links: Vec<(Pair, Pair)>,
    progress: Option<Arc<dyn ImportProgress>>,
    max_fetches: Option<usize>,
    prune: bool,
) -> anyhow::Result<MultiIngestOutcome> {
    // A run abandoned by a crash in some earlier invocation (this process or
    // another one that has since died) is only safe to clean up before new
    // work starts referencing the same tables; see
    // `MusicDb::recover_pending_import_runs` for why the pid check makes
    // this safe to call unconditionally, including when another process is
    // legitimately mid-import against the same DB file right now.
    match db.recover_pending_import_runs().await {
        Ok(purged) if !purged.is_empty() => {
            warn!(
                "recovered {} abandoned import run(s): {:?}",
                purged.len(),
                purged
            );
        }
        Ok(_) => {}
        Err(e) => warn!("failed to check for abandoned import runs: {e}"),
    }

    // Resolve the canonical (source, identifier) pair for each URL up front so
    // we can look up its entry_id after flush, regardless of whether flush
    // wrote it under the canonical pair or (no provider recognised it) the raw
    // one.
    let mut lookup_pairs: Vec<(String, String)> = Vec::with_capacity(urls.len());
    for url in &urls {
        lookup_pairs.push(url_pair(providers, url).await);
    }

    let merged_dedup = &DedupConfig::load(db).await?;
    let run_id = db.start_import_run().await?;

    let state = Arc::new(State::with_progress(progress));
    state.set_fetch_budget(max_fetches);
    for (a, b) in links {
        state.push_is_rel(a.clone(), b, a, LinkVia::Fetch);
    }
    if prune {
        let fetched = db.live_fetched_pairs(None).await?.into_iter().collect();
        state.set_prune(fetched, lookup_pairs.iter().cloned().collect());
    }
    let result = run_traversal_with_watchdog(
        Arc::clone(&state),
        providers,
        pool,
        urls,
        options_id,
        db,
        merged_dedup,
        run_id,
    )
    .await;
    // A failed commit leaves nothing applied, so it rolls back like any
    // other failure.
    let progress = state.progress().cloned();
    let result = match result {
        Ok(touched_ids) => {
            if let Some(progress) = &progress {
                progress.phase(&ImportPhase::Committing);
            }
            db.commit_import_run(run_id, &state.take_replacements())
                .await
                .map(|()| touched_ids)
                .map_err(anyhow::Error::from)
        }
        Err(e) => Err(e),
    };

    let touched_ids = match result {
        Ok(touched_ids) => touched_ids,
        Err(e) => {
            if let Err(rollback_err) = db.rollback_import_run(run_id).await {
                warn!("failed to roll back import run {run_id}: {rollback_err}");
            }
            return Err(e);
        }
    };

    // The new and changed artists' accounts MusicBrainz lists. The import
    // stands either way; the nightly update looks at everything again.
    if artist_links::automatic_joins_enabled() {
        let opts = artist_links::Options {
            scope: Some(touched_ids.iter().copied().collect()),
            apply: true,
            suggest: false,
        };
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        if let Err(e) = artist_links::run(db, providers, &opts, now).await {
            warn!("linking the imported artists' accounts failed: {e:#}");
        }
    }

    if let Some(cfg) = soft_cfg {
        let mut cfg = cfg.clone();
        cfg.progress = progress;
        match_changed_entries_offloaded(
            db.clone(),
            merged_dedup.clone(),
            Arc::clone(providers),
            cfg,
        )
        .await?;
    }

    let mut entry_ids = Vec::with_capacity(lookup_pairs.len());
    for (source, identifier) in &lookup_pairs {
        entry_ids.push(db.find_entry_id_by_pair(source, identifier).await?);
    }
    Ok(MultiIngestOutcome {
        entry_ids,
        touched_ids,
    })
}

/// The canonical (source, identifier) pair `url` is stored under.
async fn url_pair(providers: &[Arc<dyn FetchProvider>], url: &str) -> Pair {
    let canonical = match canonicalize_raw(url) {
        Some(c) => Some(c),
        // Some providers (e.g. local files) canonicalize outside the
        // URL registry.
        None => {
            let mut found = None;
            for provider in providers {
                found = provider
                    .canonicalize(StandardProviderKeys::UNKNOWN_URL, url)
                    .await;
                if found.is_some() {
                    break;
                }
            }
            found
        }
    };
    canonical
        .map(|c| (c.canonical_source_key.into_owned(), c.canonical_identifier))
        .unwrap_or_else(|| {
            (
                StandardProviderKeys::UNKNOWN_URL.to_string(),
                url.to_owned(),
            )
        })
}

/// Saves each `(url, stub)` as an unfetched stub entry, in one committed
/// import run that fetches nothing, and returns their entry ids in order
/// (`None` where none could be stored). It takes a moment where an
/// `ingest_entries` of the same URLs takes a fetch and a soft-dedup pass:
/// a recommendation can queue its tracks at once while that import runs in
/// the background, fills the same entries in (a stub's pair is never
/// skipped as fetched) and dedups them.
pub async fn save_stubs(
    db: &MusicDb,
    providers: &[Arc<dyn FetchProvider>],
    stubs: Vec<(String, StubInfo)>,
) -> anyhow::Result<Vec<Option<i64>>> {
    let state = Arc::new(State::new());
    let mut pairs = Vec::with_capacity(stubs.len());
    for (url, info) in stubs {
        let pair = url_pair(providers, &url).await;
        state.insert_root_stub(pair.clone(), info);
        pairs.push(pair);
    }
    let dedup = DedupConfig::load(db).await?;
    let run_id = db.start_import_run().await?;
    let saved = match flush(
        Arc::clone(&state),
        providers,
        db,
        &dedup,
        Some(run_id),
        true,
    )
    .await
    {
        Ok(_) => db
            .commit_import_run(run_id, &state.take_replacements())
            .await
            .map_err(anyhow::Error::from),
        Err(e) => Err(e),
    };
    if let Err(e) = saved {
        if let Err(rollback_err) = db.rollback_import_run(run_id).await {
            warn!("failed to roll back stub run {run_id}: {rollback_err}");
        }
        return Err(e);
    }
    let mut ids = Vec::with_capacity(pairs.len());
    for (source, identifier) in &pairs {
        ids.push(db.find_entry_id_by_pair(source, identifier).await?);
    }
    Ok(ids)
}

/// Run the `import()` traversal to completion while a background watchdog
/// periodically drains `state` (tagged with `run_id`) once it grows past
/// `DEFAULT_FLUSH_THRESHOLD_BYTES`, then performs the run's single final
/// (`final_flush = true`) flush, which -- unlike the periodic ones -- writes
/// every remaining class regardless of whether it touches a pre-existing
/// entry. Returns the touched entry ids from that final flush.
#[allow(clippy::too_many_arguments)]
async fn run_traversal_with_watchdog(
    state: Arc<State>,
    providers: &Arc<Vec<Arc<dyn FetchProvider>>>,
    pool: &Arc<EntryFetchOptionsPool>,
    urls: Vec<String>,
    options_id: crate::providers::types::OptionsId,
    db: &MusicDb,
    merged_dedup: &DedupConfig,
    run_id: i64,
) -> anyhow::Result<HashSet<i64>> {
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let watchdog = tokio::spawn({
        let state = Arc::clone(&state);
        let providers = Arc::clone(providers);
        let db = db.clone();
        let merged_dedup = merged_dedup.clone();
        async move {
            let mut interval = tokio::time::interval(FLUSH_CHECK_INTERVAL);
            interval.tick().await; // skip the immediate first tick
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        if state.approx_bytes() >= DEFAULT_FLUSH_THRESHOLD_BYTES
                            && let Err(e) = flush(
                                Arc::clone(&state),
                                providers.as_slice(),
                                &db,
                                &merged_dedup,
                                Some(run_id),
                                false,
                            )
                            .await
                        {
                            warn!("periodic flush failed (run {run_id}): {e}");
                        }
                    }
                    _ = stop_rx.changed() => break,
                }
            }
        }
    });

    // Tracked so the coalescer knows the traversal's CPU work between awaits
    // is still running (and may yet enqueue more ids) — see `http::activity`.
    let roots = urls.into_iter().map(|url| {
        import(
            Arc::clone(&state),
            Arc::clone(providers),
            Arc::clone(pool),
            (StandardProviderKeys::UNKNOWN_URL.to_string(), url),
            options_id,
        )
    });
    Activity::global()
        .track(futures::future::join_all(roots))
        .await;

    // Stop the watchdog and wait for it to actually exit before the final
    // flush below, so the two never run concurrently against the same state.
    let _ = stop_tx.send(true);
    if let Err(e) = watchdog.await {
        warn!("periodic flush watchdog panicked (run {run_id}): {e}");
    }

    // Over the fetch budget, the traversal stopped fetching partway, so what
    // it collected is incomplete. Fail instead of flushing; the caller rolls
    // the run back (including anything periodic flushes already wrote).
    let (fetches, over_budget) = state.fetch_count();
    tracing::info!(
        "run {run_id}: {fetches} fetch(es), {} skipped as known",
        state.pruned_count()
    );
    if over_budget {
        anyhow::bail!(
            "fetch budget exceeded ({fetches} fetches attempted); run {run_id} rolled back"
        );
    }

    if let Some(progress) = state.progress() {
        progress.phase(&ImportPhase::Saving);
    }
    flush(
        state,
        providers.as_slice(),
        db,
        merged_dedup,
        Some(run_id),
        true,
    )
    .await
}
