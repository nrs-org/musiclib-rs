//! Fetch-options presets: the files in `<config_dir>/fetch_options/` and
//! their entry points, as the player UI's import form and update roots name
//! them (a file id plus an entry point), for the server and the library
//! update (`pipeline::update`).
//!
//! There is no bundled or hardcoded config here — `<config_dir>/fetch_options/`
//! is a plain directory the user manages themselves (copying in whatever
//! `.yaml` files they want, editing them, removing them), and every call
//! below re-reads it from disk. Dropping in a new file — or a new named
//! entry point inside an existing one — takes effect on the next request,
//! no server restart needed. These are small YAML files parsed by hand-rolled
//! `serde_yaml_ng`, not something that needs a network round trip or heavy
//! compute, so re-reading per request is cheap enough that caching would
//! only buy staleness bugs for no real benefit.
//!
//! Each visible named option set is a preset in the player. Its optional
//! YAML title is for display. Imports and saved roots use the file id and
//! entry-point name, including when a set is hidden from the picker.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;

use crate::providers::{
    fetch_options_yaml::{YamlFetchDocument, load_from_file_with_root},
    types::{
        ChildMatcher, ChildMatcherExpr, ChildRule, EntryFetchOptions, EntryFetchOptionsPool,
        OptionsId,
    },
};

/// `<config_dir>/fetch_options/`, where presets live.
pub fn dir() -> PathBuf {
    crate::app_dirs::config_dir().join("fetch_options")
}

/// Reserved id for the built-in fallback (see `shallow`) — not a real file,
/// so it can't collide with a genuine `<file-stem>.yaml`.
pub const SHALLOW_ID: &str = "__shallow__";

/// The conventional root key in a fetch-options file — what a file's picked
/// entry point defaults to when the caller doesn't say otherwise (e.g. a
/// request that names a file but omits `entry_point`).
pub const DEFAULT_ENTRY_POINT: &str = "main";

/// The built-in "1 level deep" fallback: fetch every direct child of the
/// ingested entry and stop. Used both as the process-wide default when no
/// `--fetch-options` is given (`main.rs`), and as the always-available
/// `__shallow__` choice here — the only option that isn't backed by a file,
/// for when `<config_dir>/fetch_options/` is empty or the user just wants a
/// quick default without picking a config.
pub fn shallow() -> (Arc<EntryFetchOptionsPool>, OptionsId) {
    let mut pool = EntryFetchOptionsPool::default();
    let root_id = pool.insert(EntryFetchOptions {
        child_rules: vec![ChildRule {
            matcher: ChildMatcherExpr::Matcher(ChildMatcher::Always),
            options_id: Some(EntryFetchOptionsPool::DEFAULT_ID),
        }],
    });
    (Arc::new(pool), root_id)
}

pub struct FileEntry {
    /// The bare filename stem (e.g. `fetch_discography` for
    /// `fetch_discography.yaml`) — what the client sends back as `file` in
    /// `/api/ingest`'s `fetch_options` field and an update root.
    pub id: String,
    pub presets: Vec<PresetEntry>,
}

#[derive(Serialize)]
pub struct PresetEntry {
    pub file: String,
    pub entry_point: String,
    pub label: String,
}

/// Validates `id` is safe to turn into `dir.join(format!("{id}.yaml"))`:
/// non-empty and restricted to letters/digits/underscore/hyphen, so it can
/// never contain a path separator or `..`. Every function below that turns a
/// client-supplied id into a path calls this first.
fn valid_file_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn yaml_paths_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "yaml"))
        .collect();
    paths.sort();
    paths
}

/// Lists top-level YAML files and their visible starting points. Reading
/// display metadata does not load cross-file references. Subdirectories can
/// hold shared rules without adding more presets to the picker.
pub fn list_files(dir: &Path) -> Vec<FileEntry> {
    yaml_paths_in(dir)
        .into_iter()
        .filter_map(|path| {
            let id = path.file_stem()?.to_str()?.to_owned();
            let presets = std::fs::read_to_string(path)
                .ok()
                .and_then(|text| serde_yaml_ng::from_str::<YamlFetchDocument>(&text).ok())
                .into_iter()
                .flat_map(|doc| doc.0)
                .filter(|(_, options)| !options.hidden.unwrap_or_default())
                .map(|(entry_point, options)| {
                    let label = options
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let label = match label {
                        Some(title) => title.to_owned(),
                        None if entry_point == DEFAULT_ENTRY_POINT => format!("{id}.yaml"),
                        None => format!("{id}.yaml · {entry_point}"),
                    };
                    PresetEntry {
                        file: id.clone(),
                        entry_point,
                        label,
                    }
                })
                .collect();
            Some(FileEntry { id, presets })
        })
        .collect()
}

/// The entry-point names `file_id` (as returned by `list_files`) offers —
/// its YAML document's top-level keys, `main` first if present, the rest
/// alphabetical. Only parses `file_id` itself, not anything it cross-file
/// references, so this stays fast and correct even if a referenced file is
/// broken. `Err` carries a message fit to show the user directly (invalid
/// id, missing file, or a YAML parse error).
pub async fn entry_points(dir: &Path, file_id: &str) -> Result<Vec<String>, String> {
    if !valid_file_id(file_id) {
        return Err("invalid file id".to_string());
    }
    let path = dir.join(format!("{file_id}.yaml"));
    let text = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("reading {}: {e}", path.display()))?;
    let doc: YamlFetchDocument =
        serde_yaml_ng::from_str(&text).map_err(|e| format!("parsing {}: {e}", path.display()))?;
    let mut names: Vec<String> = doc.0.into_keys().collect();
    names.sort();
    if let Some(i) = names.iter().position(|n| n == DEFAULT_ENTRY_POINT) {
        let main = names.remove(i);
        names.insert(0, main);
    }
    Ok(names)
}

/// Resolves one `(file_id, entry_point)` pair to a loaded pool. `file_id ==
/// SHALLOW_ID` returns the built-in fallback regardless of `entry_point`.
/// Otherwise loads only the one file named via
/// `load_from_file_with_root(path, entry_point)` — unlike `list_files`, this
/// never scans the directory, so it stays cheap and correct even with many
/// files present. Returns `None` for an invalid id, a file that doesn't
/// exist, or one that fails to parse (logged as a warning either way, since
/// a `None` here becomes a generic 400 to the client).
pub async fn resolve(
    dir: &Path,
    file_id: &str,
    entry_point: &str,
) -> Option<(Arc<EntryFetchOptionsPool>, OptionsId)> {
    resolve_with_hash(dir, file_id, entry_point)
        .await
        .map(|(pool, root_id, _)| (pool, root_id))
}

/// [`resolve`], plus a hex hash of the preset's content: every file it
/// reads (cross-file references included) and the entry point, so a library
/// update can tell when a preset changed since a root's last full walk.
pub async fn resolve_with_hash(
    dir: &Path,
    file_id: &str,
    entry_point: &str,
) -> Option<(Arc<EntryFetchOptionsPool>, OptionsId, String)> {
    use sha2::{Digest, Sha256};
    let hex = |files: &[u8]| {
        let mut hash = Sha256::new();
        hash.update(files);
        hash.update(entry_point.as_bytes());
        format!("{:x}", hash.finalize())
    };
    if file_id == SHALLOW_ID {
        let (pool, root_id) = shallow();
        return Some((pool, root_id, hex(SHALLOW_ID.as_bytes())));
    }
    if !valid_file_id(file_id) {
        return None;
    }
    let path = dir.join(format!("{file_id}.yaml"));
    if !path.is_file() {
        return None;
    }
    match load_from_file_with_root(&path, entry_point).await {
        Ok((pool, root_id, files)) => Some((pool, root_id, hex(&files))),
        Err(e) => {
            tracing::warn!("Failed to load fetch-options file {}: {e}", path.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn catalog_uses_titles_and_keeps_hidden_sets_addressable() {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        std::fs::write(
            dir.join("artist.yaml"),
            r#"
main:
  title: Artist discography
  child_rules:
    - match: always
      fetch: track
music_videos:
  title: Music videos
track:
  title: Track details
  hidden: true
  child_rules:
    - match: always
      fetch: null
"#,
        )
        .unwrap();
        std::fs::write(dir.join("legacy.yaml"), "main: {}\nother: {}\n").unwrap();
        std::fs::write(dir.join("invalid.yaml"), "main: [").unwrap();

        let found = list_files(dir);
        let mut labels: Vec<_> = found
            .iter()
            .flat_map(|file| &file.presets)
            .map(|preset| {
                (
                    preset.file.as_str(),
                    preset.entry_point.as_str(),
                    preset.label.as_str(),
                )
            })
            .collect();
        labels.sort_unstable();
        assert_eq!(
            labels,
            [
                ("artist", "main", "Artist discography"),
                ("artist", "music_videos", "Music videos"),
                ("legacy", "main", "legacy.yaml"),
                ("legacy", "other", "legacy.yaml · other"),
            ],
        );
        assert_eq!(
            entry_points(dir, "artist").await.unwrap(),
            ["main", "music_videos", "track"],
        );

        let (pool, root_id) = resolve(dir, "artist", "main").await.unwrap();
        let track_id = pool.get(root_id).child_rules[0].options_id.unwrap();
        assert!(pool.get(track_id).child_rules[0].options_id.is_none());
        let (pool, track_id) = resolve(dir, "artist", "track").await.unwrap();
        assert_eq!(pool.get(track_id).child_rules.len(), 1);
    }
}
