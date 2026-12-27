//! Reading what matching needs from the music library.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use rusqlite::{Connection, OpenFlags};

use super::{
    keys::{character_and_voice, version_words},
    matching::{Billed, LibPair, Library},
};

/// Relations saying an entry is another version of a second one.
const VERSION_KINDS: &str = "'cover', 'remix', 'arrangement', 'instrumental', 'derived_from'";

pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(std::time::Duration::from_secs(60))?;
    Ok(db)
}

/// The smallest id of `id`'s group so far.
fn root(parents: &HashMap<i64, i64>, mut id: i64) -> i64 {
    while let Some(&up) = parents.get(&id) {
        id = up;
    }
    id
}

fn entries_of(value: &serde_json::Value) -> Vec<i64> {
    match value {
        serde_json::Value::Array(objects) => objects.iter().flat_map(entries_of).collect(),
        other => other["derived_entry"].as_i64().into_iter().collect(),
    }
}

/// The library's track sources, but those this provider attached. One only
/// listed somewhere (unfetched) still states its title, length and artists.
pub fn read(db: &Connection) -> rusqlite::Result<Library> {
    let mut library = Library::default();
    let mut at: HashMap<(String, String), usize> = HashMap::new();

    let mut stmt = db.prepare(
        "SELECT s.source, s.identifier, s.entry_id, s.duration_ms, s.duration_ms_all, \
                COALESCE(s.num_tracks, 1) \
         FROM entry_source s JOIN entry e ON e.id = s.entry_id \
         WHERE e.entry_type = 'track' AND s.source != 'anisongdb' AND s.gone_at IS NULL \
         ORDER BY s.source, s.identifier",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let (source, identifier, entry): (String, String, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
        let all: Option<String> = r.get(4)?;
        let durations: Vec<i64> = all
            .and_then(|a| serde_json::from_str(&a).ok())
            .unwrap_or_else(|| {
                r.get::<_, Option<i64>>(3)
                    .ok()
                    .flatten()
                    .into_iter()
                    .collect()
            });
        if r.get::<_, i64>(5)? > 1 {
            library.other_versions.insert(entry);
        }
        at.insert((source.clone(), identifier.clone()), library.pairs.len());
        library.pairs.push(LibPair {
            source,
            identifier,
            entry,
            durations: durations.iter().map(|ms| *ms as f64 / 1000.0).collect(),
            ..Default::default()
        });
    }

    let mut stmt =
        db.prepare("SELECT source, identifier, name FROM entry_alias WHERE NOT demoted")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        if let Some(&i) = at.get(&(r.get(0)?, r.get(1)?)) {
            library.pairs[i].titles.push(r.get(2)?);
        }
    }

    let mut stmt = db.prepare(
        "SELECT c.source, c.identifier, a.entry_id, json_extract(c.extra, '$.credited_name'), \
                json_extract(c.extra, '$.joinphrase') \
         FROM effective_credit c \
         JOIN entry_source a ON a.source = c.artist_source AND a.identifier = c.artist_identifier \
         JOIN entry e ON e.id = a.entry_id AND e.entry_type = 'artist' \
         WHERE c.main_artist AND c.role != 'uploader' \
         ORDER BY c.source, c.identifier, json_extract(c.extra, '$.index'), c.id",
    )?;
    let mut rows = stmt.query([])?;
    let mut artists: HashSet<i64> = HashSet::new();
    while let Some(r) = rows.next()? {
        if let Some(&i) = at.get(&(r.get(0)?, r.get(1)?)) {
            let artist: i64 = r.get(2)?;
            artists.insert(artist);
            let billed = &mut library.pairs[i].billed;
            if !billed.iter().any(|b| b.artist == artist) {
                billed.push(Billed {
                    artist,
                    credited: r.get(3)?,
                    joinphrase: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                });
            }
        }
    }

    let mut stmt = db.prepare(
        "SELECT s.entry_id, a.name FROM entry_source s \
         JOIN entry e ON e.id = s.entry_id AND e.entry_type = 'artist' \
         JOIN entry_alias a ON a.source = s.source AND a.identifier = s.identifier \
         WHERE NOT a.demoted",
    )?;
    let mut rows = stmt.query([])?;
    let mut all: HashMap<i64, Vec<String>> = HashMap::new();
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        all.entry(id).or_default().push(r.get(1)?);
    }
    // Those billed, and those a billed `Character (CV: Person)` names.
    let voices: HashSet<String> = artists
        .iter()
        .filter_map(|id| all.get(id))
        .flatten()
        .filter_map(|n| character_and_voice(n))
        .map(|(_, voice)| voice.to_lowercase())
        .collect();
    library.artists = all
        .into_iter()
        .filter(|(id, names)| {
            artists.contains(id) || names.iter().any(|n| voices.contains(&n.to_lowercase()))
        })
        .collect();

    // Releases named as concerts: their tracks are live recordings however
    // the track itself is titled.
    let mut stmt = db.prepare(
        "SELECT c.child_source, c.child_identifier, a.name FROM entry_child c \
         JOIN entry_alias a ON a.source = c.parent_source AND a.identifier = c.parent_identifier \
         WHERE NOT a.demoted",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        if let Some(&i) = at.get(&(r.get(0)?, r.get(1)?))
            && version_words(&r.get::<_, String>(2)?)
                .iter()
                .any(|w| w == "live" || w == "ライブ")
        {
            library.pairs[i].on_live_release = true;
        }
    }

    let mut parents: HashMap<i64, i64> = HashMap::new();
    let mut stmt = db.prepare(
        "SELECT entry_a, entry_b FROM entry_relation WHERE kind = 'same_identity' AND enabled",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let (a, b) = (root(&parents, r.get(0)?), root(&parents, r.get(1)?));
        if a != b {
            parents.insert(a.max(b), a.min(b));
        }
    }
    library.same_song = parents.keys().map(|&id| (id, root(&parents, id))).collect();

    let mut stmt = db.prepare(&format!(
        "SELECT extra FROM entry_relation WHERE kind IN ({VERSION_KINDS}) AND enabled"
    ))?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let extra: Option<String> = r.get(0)?;
        if let Some(extra) = extra.and_then(|e| serde_json::from_str(&e).ok()) {
            library.other_versions.extend(entries_of(&extra));
        }
    }
    Ok(library)
}
