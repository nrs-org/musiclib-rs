//! Keeps the local copy of VocaDB, UtaiteDB and TouhouDB the `vocadb`
//! provider answers from.
//!
//! A site with nothing loaded has its dump downloaded (one request) and
//! loaded. Then the API's newest-first listings are read for what the dump
//! lacks, at most `--max-requests` per site and never more than 700 a day, so
//! filling VocaDB's gap takes many runs. Safe to run on a schedule; it asks
//! nothing twice but the newest pages.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use clap::Parser;
use musiclib_rs::{
    app_dirs,
    providers::{
        backends::vocadb::{
            Mirror, Site,
            update::{
                Api, Kind, dump_url, exclude_ambiguous_artists, load_dump, load_saved_answers,
                top_up,
            },
        },
        registry::RegistryConfig,
    },
};
use tracing::{info, warn};

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Update the local copy of VocaDB, UtaiteDB and TouhouDB"
)]
struct Args {
    /// The copy. Defaults to the provider's (`vocadb.db` in the registry
    /// config).
    #[arg(long)]
    db: Option<PathBuf>,
    /// Sites to update. Defaults to all three.
    #[arg(long = "site", value_parser = parse_site)]
    sites: Vec<Site>,
    /// Load this dump instead of downloading it, as `SITE=PATH`.
    #[arg(long = "dump", value_parser = parse_dump)]
    dumps: Vec<(Site, PathBuf)>,
    /// Download and load the dumps again.
    #[arg(long)]
    reload_dumps: bool,
    /// API requests per site in this run; 0 loads dumps only.
    #[arg(long, default_value_t = 300)]
    max_requests: u32,
    /// Saved API answers (`{"url", "response"}` JSON files) to load first.
    #[arg(long)]
    saved_answers: Option<PathBuf>,
    /// Music library, only read: to leave out artist pages whose links would
    /// join several library artists. Defaults to <data_dir>/musiclib.db.
    #[arg(long)]
    library: Option<PathBuf>,
    /// Provider config. Defaults to <config_dir>/providers.yaml.
    #[arg(long)]
    registry_config: Option<PathBuf>,
    #[command(flatten)]
    dirs: app_dirs::DirArgs,
}

fn parse_site(s: &str) -> Result<Site, String> {
    Site::from_source(s).ok_or_else(|| "expected vocadb, utaitedb or touhoudb".into())
}

fn parse_dump(s: &str) -> Result<(Site, PathBuf), String> {
    let (site, path) = s.split_once('=').ok_or("expected SITE=PATH")?;
    Ok((parse_site(site)?, path.into()))
}

fn download(site: Site, to: &Path) -> anyhow::Result<()> {
    let url = dump_url(site);
    info!("Downloading {url}");
    let client = reqwest::blocking::Client::builder()
        .user_agent("generic-music-client/1.0")
        .timeout(std::time::Duration::from_secs(1800))
        .build()?;
    let mut response = client.get(&url).send()?.error_for_status()?;
    let mut file = std::fs::File::create(to)?;
    response.copy_to(&mut file)?;
    Ok(())
}

fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,vocadb_update=info")),
        )
        .init();
    let args = Args::parse();
    args.dirs.apply();
    let path = match args.db {
        Some(path) => path,
        None => RegistryConfig::load(args.registry_config.as_deref())?
            .vocadb
            .context("vocadb is turned off in the provider config")?
            .db_path(),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mirror = Mirror::create(&path)?;
    let sites = if args.sites.is_empty() {
        Site::ALL.to_vec()
    } else {
        args.sites
    };

    for &site in &sites {
        let given = args.dumps.iter().find(|(s, _)| *s == site);
        let loaded = mirror.meta(site, "dump_loaded_at")?.is_some();
        if loaded && !args.reload_dumps && given.is_none() {
            continue;
        }
        let (songs, artists) = match given {
            Some((_, zip)) => load_dump(&mirror, site, zip)?,
            None => {
                let zip = path.with_extension(format!("{}.zip", site.source()));
                download(site, &zip)?;
                let loaded = load_dump(&mirror, site, &zip);
                std::fs::remove_file(&zip)?;
                loaded?
            }
        };
        info!(
            "{}: loaded {songs} songs, {artists} artists from the dump",
            site.source()
        );
    }

    if let Some(dir) = &args.saved_answers {
        let songs = load_saved_answers(&mirror, dir)?;
        info!("Loaded {songs} songs from saved answers");
    }

    let mut failed = false;
    if args.max_requests > 0 {
        let mut api = Api::new(&mirror, args.max_requests)?;
        for &site in &sites {
            // Artists first: there are few new ones, and songs name them.
            for kind in [Kind::Artists, Kind::Songs] {
                match top_up(&mirror, &mut api, site, kind) {
                    Ok(p) => info!(
                        "{} {kind:?}: {} page(s), {}",
                        site.source(),
                        p.pages,
                        if p.complete {
                            "complete back to the dump".to_owned()
                        } else {
                            format!("still missing ids {}..{}", p.floor + 1, p.low - 1)
                        }
                    ),
                    Err(e) => {
                        failed = true;
                        warn!("{} {kind:?}: {e:#}", site.source());
                        break;
                    }
                }
            }
            info!("{}: {} request(s)", site.source(), api.used(site));
        }
    }

    let library = args
        .library
        .unwrap_or_else(|| app_dirs::data_dir().join("musiclib.db"));
    if library.exists() {
        let left_out = exclude_ambiguous_artists(&mirror, &library)?;
        info!("{left_out} artist page(s) whose links would join library artists: links ignored");
    } else {
        warn!(
            "{} not found: no artist links are left out",
            library.display()
        );
    }
    anyhow::ensure!(!failed, "some listings could not be read");
    Ok(())
}
