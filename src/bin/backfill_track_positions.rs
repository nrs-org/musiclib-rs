//! One-shot backfill of the track numbers of YouTube album playlists
//! (`OLAK5uy_…`), which the importer did not store. Without them whole-album
//! matching skips every YouTube release.
//!
//! It reads the playlist pages already in the HTTP cache, however old (an
//! album's tracklist doesn't change), so it costs no quota; playlists not
//! there are reported and left alone. Only unnumbered edges are written.
//!
//! Backs the DB up with `VACUUM INTO` first. `--dry-run` reports without
//! writing. `--entries-out` lists the releases' entry ids, to match them with
//! `softmatch --apply --entries <file>`.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::Read as _,
    path::PathBuf,
};

use anyhow::Context as _;
use clap::Parser;
use musiclib_rs::{
    app_dirs,
    providers::{
        backends::youtube_api::{album_page_positions, playlist_items_url},
        types::TrackPosition,
    },
};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};

#[derive(Parser, Debug)]
#[command(version, about = "Number the tracks of YouTube album playlists")]
struct Args {
    /// Music library database. Defaults to <data_dir>/musiclib.db.
    #[arg(long)]
    db: Option<PathBuf>,
    /// HTTP cache, opened read-only. Defaults to <cache_dir>/http_cache.db.
    #[arg(long)]
    http_cache: Option<PathBuf>,
    /// Report what would change, write nothing to the database.
    #[arg(long)]
    dry_run: bool,
    /// Write the entry ids of the releases that gain numbers here.
    #[arg(long)]
    entries_out: Option<PathBuf>,
    #[command(flatten)]
    dirs: app_dirs::DirArgs,
}

/// Every video of an album playlist with its place, from the cached pages;
/// `None` when a page is missing.
fn cached_positions(
    cache: &Connection,
    playlist_id: &str,
) -> anyhow::Result<Option<HashMap<String, TrackPosition>>> {
    let mut found = HashMap::new();
    let mut token: Option<String> = None;
    let mut seen = BTreeSet::new();
    loop {
        let key = format!("GET:{}", playlist_items_url(playlist_id, token.as_deref()));
        let row: Option<(Vec<u8>, Option<String>)> = cache
            .prepare_cached(
                "SELECT body, body_encoding FROM cache_entry WHERE key = ?1 AND status = 200",
            )?
            .query_row([&key], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((mut body, encoding)) = row else {
            return Ok(None);
        };
        match encoding.as_deref() {
            None => {}
            Some("zlib") => {
                let mut plain = Vec::new();
                flate2::read::ZlibDecoder::new(body.as_slice()).read_to_end(&mut plain)?;
                body = plain;
            }
            Some(other) => anyhow::bail!("unknown body encoding {other}"),
        }
        let (positions, next) = album_page_positions(playlist_id, &body)?;
        for (video, position) in positions {
            // A video listed twice keeps its first place, as the importer's
            // one edge per pair does.
            found.entry(video).or_insert(position);
        }
        match next {
            Some(next) if seen.insert(next.clone()) => token = Some(next),
            _ => return Ok(Some(found)),
        }
    }
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    args.dirs.apply();
    let db_path = args
        .db
        .unwrap_or_else(|| app_dirs::data_dir().join("musiclib.db"));
    let cache_path = args
        .http_cache
        .unwrap_or_else(|| app_dirs::cache_dir().join("http_cache.db"));
    let flags = if args.dry_run {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let mut conn = Connection::open_with_flags(&db_path, flags)
        .with_context(|| format!("opening {}", db_path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(60))?;
    let cache = Connection::open_with_flags(&cache_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {}", cache_path.display()))?;

    // Playlist URL to its unnumbered videos.
    let mut wanted: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let rows = conn
        .prepare(
            "SELECT parent_identifier, child_identifier FROM entry_child \
             WHERE parent_source = 'youtube' AND child_source = 'youtube' \
               AND track_no IS NULL AND parent_identifier LIKE '%list=OLAK5uy\\_%' ESCAPE '\\'",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
    for (playlist, video) in rows {
        wanted.entry(playlist).or_default().push(video);
    }

    let mut updates = Vec::new();
    let (mut uncached, mut unlisted) = (0usize, 0usize);
    let mut releases = BTreeSet::new();
    for (playlist, videos) in &wanted {
        let id = playlist.split_once("list=").map_or("", |(_, id)| id);
        let Some(positions) = cached_positions(&cache, id)? else {
            uncached += 1;
            continue;
        };
        for video in videos {
            match positions.get(video) {
                Some(position) => {
                    updates.push((playlist, video, position.track_no));
                    releases.insert(playlist);
                }
                None => unlisted += 1,
            }
        }
    }
    println!(
        "{}{} playlist(s) without numbers; {} track(s) numbered on {} playlist(s); \
         {uncached} playlist(s) not cached, {unlisted} track(s) no longer listed",
        if args.dry_run { "[dry run] " } else { "" },
        wanted.len(),
        updates.len(),
        releases.len(),
    );

    if let Some(path) = &args.entries_out {
        let mut ids = BTreeSet::new();
        for playlist in &releases {
            let id: Option<i64> = conn
                .prepare_cached(
                    "SELECT entry_id FROM entry_source \
                     WHERE source = 'youtube' AND identifier = ?1",
                )?
                .query_row([playlist], |r| r.get(0))
                .optional()?;
            ids.extend(id);
        }
        let text: String = ids.iter().map(|id| format!("{id}\n")).collect();
        std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
        println!("{} release entry id(s) in {}", ids.len(), path.display());
    }
    if args.dry_run || updates.is_empty() {
        return Ok(());
    }

    let backup = db_path.with_extension(format!(
        "db.pre-track-positions-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
    ));
    println!("Backing up to {}", backup.display());
    conn.execute("VACUUM INTO ?1", params![backup.display().to_string()])?;
    let tx = conn.transaction()?;
    for (playlist, video, track_no) in &updates {
        tx.prepare_cached(
            "UPDATE entry_child SET track_no = ?1 \
             WHERE parent_source = 'youtube' AND parent_identifier = ?2 \
               AND child_source = 'youtube' AND child_identifier = ?3 AND track_no IS NULL",
        )?
        .execute(params![track_no, playlist, video])?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(items: &[(&str, u64)], next: Option<&str>) -> Vec<u8> {
        let items: Vec<_> = items
            .iter()
            .map(|(id, position)| {
                serde_json::json!({"snippet": {
                    "position": position,
                    "resourceId": {"videoId": id},
                }})
            })
            .collect();
        serde_json::to_vec(&serde_json::json!({"items": items, "nextPageToken": next})).unwrap()
    }

    #[test]
    fn positions_follow_every_cached_page_and_need_all_of_them() {
        let cache = Connection::open_in_memory().unwrap();
        cache
            .execute_batch(
                "CREATE TABLE cache_entry \
                 (key TEXT PRIMARY KEY, status INTEGER, body BLOB, body_encoding TEXT)",
            )
            .unwrap();
        let id = "OLAK5uy_aaaaaaaaaaaa";
        let put = |token: Option<&str>, body: Vec<u8>| {
            cache
                .execute(
                    "INSERT INTO cache_entry VALUES (?1, 200, ?2, NULL)",
                    params![format!("GET:{}", playlist_items_url(id, token)), body],
                )
                .unwrap();
        };
        put(None, page(&[("a", 0), ("b", 2), ("a", 3)], Some("t")));
        assert!(cached_positions(&cache, id).unwrap().is_none());
        put(Some("t"), page(&[("c", 4)], None));
        let found = cached_positions(&cache, id).unwrap().unwrap();
        let number = |v: &str| found[&format!("https://youtu.be/{v}")].track_no;
        assert_eq!((number("a"), number("b"), number("c")), (1, 3, 5));
    }
}
