//! Loads a copy of AnisongDB into the local file the `anisongdb` provider
//! and `anisongdb_link` answer from. It reads files only: the SQLite database
//! AnisongDB's repository publishes (`app/data/`), or JSON arrays of its API
//! answers. Rows already held stay unless the file is as new or newer.

use std::path::PathBuf;

use anyhow::Context as _;
use clap::Parser;
use musiclib_rs::{
    app_dirs,
    providers::{
        backends::anisongdb::{Mirror, load},
        registry::RegistryConfig,
    },
};

#[derive(Parser, Debug)]
#[command(version, about = "Load a copy of AnisongDB")]
struct Args {
    /// The local copy. Defaults to the provider's (`anisongdb.db` in the
    /// registry config).
    #[arg(long)]
    db: Option<PathBuf>,
    /// A SQLite database or a JSON file, any number of times.
    #[arg(long = "load", required = true)]
    files: Vec<PathBuf>,
    /// The date the files were read off AnisongDB, `YYYY-MM-DD`.
    #[arg(long, value_parser = parse_date)]
    as_of: String,
    /// Provider config. Defaults to <config_dir>/providers.yaml.
    #[arg(long)]
    registry_config: Option<PathBuf>,
    #[command(flatten)]
    dirs: app_dirs::DirArgs,
}

fn parse_date(s: &str) -> Result<String, String> {
    let ok = s.len() == 10
        && s.char_indices().all(|(i, c)| match i {
            4 | 7 => c == '-',
            _ => c.is_ascii_digit(),
        });
    ok.then(|| s.to_owned())
        .ok_or_else(|| "expected YYYY-MM-DD".into())
}

fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    let args = Args::parse();
    args.dirs.apply();
    let path = match args.db {
        Some(path) => path,
        None => RegistryConfig::load(args.registry_config.as_deref())?
            .anisongdb
            .context("anisongdb is turned off in the provider config")?
            .db_path(),
    };
    let mirror = Mirror::create(&path).with_context(|| format!("opening {}", path.display()))?;
    for file in &args.files {
        let songs = load::read(file).with_context(|| format!("reading {}", file.display()))?;
        let written = mirror.store(&songs, &args.as_of)?;
        println!(
            "{}: {} rows, {written} written",
            file.display(),
            songs.len()
        );
    }
    for (as_of, rows) in mirror.ages()? {
        println!("held as of {as_of}: {rows} rows");
    }
    Ok(())
}
