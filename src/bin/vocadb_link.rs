//! Links library tracks imported before the `vocadb` provider to their song
//! pages, by exact video id, without asking any site anything: the pages and
//! their artists come from the local copy (`vocadb_update`). New imports link
//! themselves.
//!
//! Backs the library up with `VACUUM INTO` first. `--dry-run` only reports.
//! Entries the links merge stay merged if the run is rolled back, so undoing
//! it means restoring that backup.

use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use anyhow::Context as _;
use clap::Parser;
use musiclib_rs::{
    app_dirs,
    musicdb::MusicDb,
    pipeline::ingest::ingest_linked,
    providers::{
        FetchProvider,
        backends::vocadb::{Mirror, Provider},
        registry::RegistryConfig,
        types::EntryFetchOptionsPool,
    },
};
use rusqlite::{Connection, OpenFlags, params};
use tracing::info;

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Link library tracks to their VocaDB, UtaiteDB and TouhouDB pages"
)]
struct Args {
    /// Music library database. Defaults to <data_dir>/musiclib.db.
    #[arg(long)]
    db: Option<PathBuf>,
    /// Provider config. Defaults to <config_dir>/providers.yaml.
    #[arg(long)]
    registry_config: Option<PathBuf>,
    /// Link at most this many song pages.
    #[arg(long)]
    limit: Option<usize>,
    /// Report what would be linked, write nothing.
    #[arg(long)]
    dry_run: bool,
    #[command(flatten)]
    dirs: app_dirs::DirArgs,
}

type Pair = (String, String);

/// The links not stored yet between a library video and a song page. Songs
/// only known by name (no fetched pair), such as the originals a run adds, are
/// left alone.
fn missing_links(db: &Connection, mirror: &Mirror) -> anyhow::Result<Vec<(Pair, Pair)>> {
    let mut stmt = db.prepare(
        "SELECT s.source, s.identifier, s.entry_id FROM entry_source s \
         JOIN entry e ON e.id = s.entry_id \
         WHERE e.entry_type = 'track' AND s.source IN ('youtube', 'nicovideo') \
         AND EXISTS (SELECT 1 FROM entry_source f \
                     WHERE f.entry_id = s.entry_id AND f.fetched_at IS NOT NULL) \
         ORDER BY s.source, s.identifier",
    )?;
    let videos = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut linked = db.prepare(
        "SELECT 1 FROM entry_source WHERE source = ?1 AND identifier = ?2 AND entry_id = ?3",
    )?;
    let mut out = Vec::new();
    for (source, identifier, entry) in videos {
        for (site, page) in mirror.songs_of_video(&identifier)? {
            if !linked.exists(params![site.source(), page, entry])? {
                out.push((
                    (source.clone(), identifier.clone()),
                    (site.source().to_owned(), page),
                ));
            }
        }
    }
    Ok(out)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,vocadb_link=info")),
        )
        .init();
    let args = Args::parse();
    args.dirs.apply();
    let config = RegistryConfig::load(args.registry_config.as_deref())?
        .vocadb
        .context("vocadb is turned off in the provider config")?;
    let mirror =
        Arc::new(Mirror::open(&config.db_path()).with_context(|| {
            format!("opening {}; run vocadb_update", config.db_path().display())
        })?);
    let db_path = args
        .db
        .unwrap_or_else(|| app_dirs::data_dir().join("musiclib.db"));

    let read = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    read.busy_timeout(std::time::Duration::from_secs(60))?;
    let mut links = missing_links(&read, &mirror)?;
    let mut pages: BTreeSet<String> = links.iter().map(|(_, (_, page))| page.clone()).collect();
    if let Some(limit) = args.limit {
        pages = pages.into_iter().take(limit).collect();
        links.retain(|(_, (_, page))| pages.contains(page));
    }
    info!(
        "{}{} video link(s) to {} song page(s)",
        if args.dry_run { "[dry run] " } else { "" },
        links.len(),
        pages.len()
    );
    if args.dry_run || links.is_empty() {
        return Ok(());
    }

    let backup = db_path.with_extension(format!(
        "db.pre-vocadb-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
    ));
    info!("Backing up to {}", backup.display());
    read.execute("VACUUM INTO ?1", params![backup.display().to_string()])?;
    drop(read);

    // Only this provider: nothing is fetched over the network. A page joins
    // at most one of the library's songs (docs/VOCADB.md); videos it lists
    // that the library lacks are stored only if it joins none.
    let providers: Arc<Vec<Arc<dyn FetchProvider>>> = Arc::new(vec![Arc::new(
        Provider::new(mirror.clone()).with_resolve_originals(config.resolve_original_recordings),
    )]);
    let db = MusicDb::new(&format!("sqlite://{}?mode=rw", db_path.display())).await?;
    // A page's videos join its song, and they may be on another site's page:
    // go on until a pass finds nothing new.
    let pool = Arc::new(EntryFetchOptionsPool::default());
    let mut written = BTreeSet::new();
    for pass in 0.. {
        // No child rules: artists and originals are stored from what the song
        // pages say about them. Soft-dedup is left to later imports.
        let outcome = ingest_linked(
            &db,
            &providers,
            &pool,
            EntryFetchOptionsPool::DEFAULT_ID,
            None,
            pages.into_iter().collect(),
            links.clone(),
            None,
            None,
            true,
        )
        .await?;
        written.extend(outcome.touched_ids);
        if args.limit.is_some() || pass == 3 {
            break;
        }
        let read = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let next = missing_links(&read, &mirror)?;
        if next.is_empty() || next == links {
            break;
        }
        links = next;
        pages = links.iter().map(|(_, (_, page))| page.clone()).collect();
        info!(
            "{} more video link(s) to {} song page(s)",
            links.len(),
            pages.len()
        );
    }
    info!("{} entries written or merged", written.len());
    Ok(())
}
