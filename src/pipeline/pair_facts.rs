//! Per-pair facts for match scripts: the `musiclib-pair-facts/1` contract
//! (learned-matcher's docs/plan-v15-runtime.md §2b).
//!
//! Scripts read these lazily through the `pair_facts_json(...)` Rhai host
//! function instead of `EntryInfo` growing a field per consumer. Facts are keyed
//! by `(source, identifier)`, so they stay valid when entries merge, and they
//! mirror the pair-centric DB rather than any one script's needs.
//!
//! Reads go through their own read-only SQLite connection: Rhai host functions
//! are synchronous, and the facts are plain lookups on indexed columns.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Context as _;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};

pub const SCHEMA: &str = "musiclib-pair-facts/1";
/// Items listed per artist pair in `credited` (as in the training reference).
const CREDITED_CAP: i64 = 500;

pub struct PairFactsSource {
    conn: Mutex<Connection>,
    /// Artist entry -> the entry its soft-identity cluster goes by, for
    /// artists in one: without it a song credited to 角巻わため and its upload
    /// by "Tsunomaki Watame - Topic" have two different artists.
    artists: HashMap<i64, i64>,
    cache: Mutex<HashMap<(String, String), Value>>,
}

/// Integral numbers as JSON integers (the reference writes Python ints).
fn number(x: f64) -> Value {
    if x.fract() == 0.0 && x.abs() < 9.0e15 {
        json!(x as i64)
    } else {
        json!(x)
    }
}

impl PairFactsSource {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .with_context(|| format!("opening {} read-only for pair facts", path.display()))?;
        // A DB from before `entry_alias.demoted` (an eval snapshot) has no
        // demoted aliases: a temp view, which shadows the table, says so.
        let has_demoted: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('entry_alias') WHERE name = 'demoted')",
            [],
            |r| r.get(0),
        )?;
        if !has_demoted {
            conn.execute_batch(
                "CREATE TEMP VIEW entry_alias AS SELECT *, 0 AS demoted FROM main.entry_alias",
            )?;
        }
        Ok(Self {
            artists: artist_clusters(&conn)?,
            conn: Mutex::new(conn),
            cache: Mutex::new(HashMap::new()),
        })
    }

    /// Facts for one pair (cached for the life of this source).
    pub fn facts(&self, source: &str, identifier: &str) -> anyhow::Result<Value> {
        let key = (source.to_owned(), identifier.to_owned());
        if let Some(v) = self.cache.lock().unwrap().get(&key) {
            return Ok(v.clone());
        }
        let v = build(
            &self.conn.lock().unwrap(),
            &self.artists,
            source,
            identifier,
        )?;
        self.cache.lock().unwrap().insert(key, v.clone());
        Ok(v)
    }
}

/// Every soft-merged artist entry with its cluster's lowest entry id.
fn artist_clusters(c: &Connection) -> rusqlite::Result<HashMap<i64, i64>> {
    fn root(parent: &HashMap<i64, i64>, mut id: i64) -> i64 {
        while let Some(&p) = parent.get(&id).filter(|&&p| p != id) {
            id = p;
        }
        id
    }
    let mut parent: HashMap<i64, i64> = HashMap::new();
    let mut links = c.prepare(
        "SELECT r.entry_a, r.entry_b FROM entry_relation r JOIN entry e ON e.id = r.entry_a \
         WHERE r.kind = 'same_identity' AND r.enabled AND e.entry_type = 'artist'",
    )?;
    for link in links.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
        let (a, b): (i64, i64) = link?;
        let (ra, rb) = (root(&parent, a), root(&parent, b));
        for id in [a, b, ra, rb] {
            parent.insert(id, ra.min(rb));
        }
    }
    Ok(parent.keys().map(|&id| (id, root(&parent, id))).collect())
}

fn entry_of(c: &Connection, s: &str, i: &str) -> rusqlite::Result<Option<i64>> {
    c.prepare_cached("SELECT entry_id FROM entry_source WHERE source = ?1 AND identifier = ?2")?
        .query_row(params![s, i], |r| r.get(0))
        .optional()
}

/// `(name, primary)` in the reference order: primary first, then alias id.
fn names(c: &Connection, s: &str, i: &str) -> rusqlite::Result<Vec<(String, bool)>> {
    c.prepare_cached(
        r#"SELECT name, "primary" FROM entry_alias WHERE source = ?1 AND identifier = ?2 AND NOT demoted ORDER BY "primary" DESC, id"#,
    )?
    .query_map(params![s, i], |r| Ok((r.get(0)?, r.get::<_, Option<bool>>(1)?.unwrap_or(false))))?
    .collect()
}

/// The pair's own first name; else the first name among its entry's pairs in
/// `(source, identifier)` order.
fn best_name(c: &Connection, s: &str, i: &str) -> rusqlite::Result<Option<String>> {
    if let Some((n, _)) = names(c, s, i)?.into_iter().next() {
        return Ok(Some(n));
    }
    let Some(e) = entry_of(c, s, i)? else {
        return Ok(None);
    };
    let pairs: Vec<(String, String)> = c
        .prepare_cached("SELECT source, identifier FROM entry_source WHERE entry_id = ?1 ORDER BY source, identifier")?
        .query_map(params![e], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (ps, pi) in pairs {
        if let Some((n, _)) = names(c, &ps, &pi)?.into_iter().next() {
            return Ok(Some(n));
        }
    }
    Ok(None)
}

fn cluster(artists: &HashMap<i64, i64>, entry: Option<i64>) -> Option<i64> {
    entry.map(|e| *artists.get(&e).unwrap_or(&e))
}

/// `(entry id, name)` of a pair's main listed artists, in credit order.
fn main_artists(
    c: &Connection,
    artists: &HashMap<i64, i64>,
    s: &str,
    i: &str,
) -> rusqlite::Result<Vec<(Option<i64>, Option<String>)>> {
    let rows: Vec<(String, String, Option<i64>)> = c
        .prepare_cached(
            "SELECT c.artist_source, c.artist_identifier, es.entry_id FROM contribution c \
             LEFT JOIN entry_source es ON es.source = c.artist_source AND es.identifier = c.artist_identifier \
             WHERE c.source = ?1 AND c.identifier = ?2 AND c.role = 'listed_artist' AND c.main_artist \
             ORDER BY c.id",
        )?
        .query_map(params![s, i], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(|(s, i, e)| Ok((cluster(artists, e), best_name(c, &s, &i)?)))
        .collect()
}

/// A pair's first name in `names` order, as a correlated subquery over the
/// pair columns `{s}`/`{i}` of the enclosing query.
fn first_name_sql(s: &str, i: &str) -> String {
    format!(
        r#"(SELECT a.name FROM entry_alias a WHERE a.source = {s} AND a.identifier = {i}
            AND NOT a.demoted ORDER BY a."primary" DESC, a.id LIMIT 1)"#
    )
}

// Related pairs (artists, parents, children, credited items) are resolved to
// entry ids, types and names with joins in the listing query itself rather
// than a query per related pair: an artist lists up to CREDITED_CAP items.
fn build(c: &Connection, artists: &HashMap<i64, i64>, s: &str, i: &str) -> anyhow::Result<Value> {
    type SourceRow = (
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<SourceRow> = c
        .prepare_cached(
            "SELECT es.entry_id, es.release_date, es.duration_ms, es.duration_ms_all, es.release_type, \
             es.primary_type, e.entry_type \
             FROM entry_source es LEFT JOIN entry e ON e.id = es.entry_id \
             WHERE es.source = ?1 AND es.identifier = ?2",
        )?
        .query_row(params![s, i], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        })
        .optional()?;
    let (entry_id, release_date, duration, duration_all, release_type, primary_type, entry_type) =
        row.unwrap_or((None, None, None, None, None, None, None));

    let mut durations: Vec<f64> = Vec::new();
    if let Some(d) = duration.filter(|&d| d != 0) {
        durations.push(d as f64);
    }
    if let Some(Ok(Value::Array(all))) = duration_all.as_deref().map(serde_json::from_str::<Value>)
    {
        durations.extend(all.iter().filter_map(Value::as_f64));
    }
    durations.sort_by(f64::total_cmp);
    durations.dedup();

    type ContributionRow = (
        String,
        String,
        Option<String>,
        bool,
        Option<i64>,
        Option<String>,
    );
    let contributions: Vec<ContributionRow> = c
        .prepare_cached(&format!(
            "SELECT c.artist_source, c.artist_identifier, c.role, c.main_artist, es.entry_id, {} \
             FROM contribution c \
             LEFT JOIN entry_source es ON es.source = c.artist_source AND es.identifier = c.artist_identifier \
             WHERE c.source = ?1 AND c.identifier = ?2 ORDER BY c.id",
            first_name_sql("c.artist_source", "c.artist_identifier"),
        ))?
        .query_map(params![s, i], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, Option<bool>>(3)?.unwrap_or(false),
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    // A track credited only through its release (most Spotify and Discogs
    // tracks) also lists that release's main artists.
    let uncredited_track = entry_type.as_deref() == Some("track")
        && !contributions.iter().any(|(_, _, role, main, _, _)| {
            *main
                || matches!(
                    role.as_deref(),
                    Some("listed_artist" | "uploader" | "vocal")
                )
        });
    let contributions: Vec<Value> = contributions
        .into_iter()
        .map(|(as_, ai, role, main, artist_entry, own_name)| {
            // An artist pair without names of its own falls back to its
            // entry's other pairs (rare: one query chain, only then).
            let artist_name = match own_name {
                Some(n) => Some(n),
                None => best_name(c, &as_, &ai)?,
            };
            Ok(json!({
                "artist": [as_, ai],
                "artist_entry_id": cluster(artists, artist_entry),
                "artist_name": artist_name,
                "role": role,
                "main": main,
            }))
        })
        .collect::<rusqlite::Result<_>>()?;

    type ParentRow = (
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        String,
        String,
    );
    let parents: Vec<Value> = c
        .prepare_cached(&format!(
            "SELECT es.entry_id, e.entry_type, ch.disc_no, ch.track_no, {}, \
             ch.parent_source, ch.parent_identifier FROM entry_child ch \
             LEFT JOIN entry_source es ON es.source = ch.parent_source AND es.identifier = ch.parent_identifier \
             LEFT JOIN entry e ON e.id = es.entry_id \
             WHERE ch.child_source = ?1 AND ch.child_identifier = ?2",
            first_name_sql("ch.parent_source", "ch.parent_identifier"),
        ))?
        .query_map(params![s, i], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        })?
        .collect::<rusqlite::Result<Vec<ParentRow>>>()?
        .into_iter()
        .map(|(e, t, disc, track, name, ps, pi)| {
            let mut v =
                json!({"entry_id": e, "entry_type": t, "disc": disc, "track": track, "name": name});
            if uncredited_track && t.as_deref() == Some("release") {
                v["artists"] = json!(main_artists(c, artists, &ps, &pi)?);
            }
            Ok(v)
        })
        .collect::<rusqlite::Result<_>>()?;

    let children: Vec<Value> = c
        .prepare_cached(&format!(
            "SELECT es.entry_id, e.entry_type, {} FROM entry_child ch \
             LEFT JOIN entry_source es ON es.source = ch.child_source AND es.identifier = ch.child_identifier \
             LEFT JOIN entry e ON e.id = es.entry_id \
             WHERE ch.parent_source = ?1 AND ch.parent_identifier = ?2",
            first_name_sql("ch.child_source", "ch.child_identifier"),
        ))?
        .query_map(params![s, i], |r| {
            let (e, t, name): (Option<i64>, Option<String>, Option<String>) = (r.get(0)?, r.get(1)?, r.get(2)?);
            Ok(json!({"entry_id": e, "entry_type": t, "name": name}))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let credited: Vec<(Option<i64>, Option<String>)> = c
        .prepare_cached(&format!(
            "SELECT es.entry_id, {} FROM contribution c \
             LEFT JOIN entry_source es ON es.source = c.source AND es.identifier = c.identifier \
             WHERE c.artist_source = ?1 AND c.artist_identifier = ?2 ORDER BY c.id LIMIT ?3",
            first_name_sql("c.source", "c.identifier"),
        ))?
        .query_map(params![s, i, CREDITED_CAP], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let (credited, credited_names): (Vec<_>, Vec<_>) = credited.into_iter().unzip();

    let names: Vec<Value> = names(c, s, i)?
        .into_iter()
        .map(|(n, p)| json!([n, p]))
        .collect();
    Ok(json!({
        "source": s,
        "identifier": i,
        "entry_id": entry_id,
        "entry_type": entry_type,
        "names": names,
        "durations": durations.into_iter().map(number).collect::<Vec<_>>(),
        "release_date": release_date,
        "release_type": release_type,
        "primary_type": primary_type,
        "contributions": contributions,
        "parents": parents,
        "children": children,
        "credited": credited,
        "credited_names": credited_names,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_merged_artists_go_by_one_entry() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE entry (id INTEGER, entry_type TEXT);
             CREATE TABLE entry_relation (entry_a INTEGER, entry_b INTEGER, kind TEXT, enabled INTEGER);
             INSERT INTO entry VALUES (1,'artist'),(2,'artist'),(3,'artist'),(4,'artist'),(5,'artist'),
                 (6,'artist'),(8,'track'),(9,'track');
             INSERT INTO entry_relation VALUES (3,4,'same_identity',1),(1,2,'same_identity',1),
                 (2,4,'same_identity',1),(5,6,'same_identity',0),(8,9,'same_identity',1);",
        )
        .unwrap();
        let mut got: Vec<_> = artist_clusters(&c).unwrap().into_iter().collect();
        got.sort_unstable();
        assert_eq!(got, [(1, 1), (2, 1), (3, 1), (4, 1)]);
    }

    /// Golden check against the Python reference facts
    /// (learned-matcher's `train/export_parity.py`), when the gitignored
    /// snapshot and fixture are present.
    #[test]
    fn matches_reference_facts() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
        let db = root.join("eval/live-2026-10-03.db");
        let fixture = root.join("learned-matcher/parity/v17/facts.jsonl");
        if !db.exists() || !fixture.exists() {
            eprintln!(
                "skipping: {} or {} missing",
                db.display(),
                fixture.display()
            );
            return;
        }
        let mut src = PairFactsSource::open(&db).unwrap();
        // The reference lists raw entry ids.
        src.artists.clear();
        let mut n = 0;
        for line in std::fs::read_to_string(fixture).unwrap().lines() {
            let want: Value = serde_json::from_str(line).unwrap();
            let got = src
                .facts(
                    want["source"].as_str().unwrap(),
                    want["identifier"].as_str().unwrap(),
                )
                .unwrap();
            // Parents and children are unordered in the contract. Parent
            // names and `credited_names` are additions the reference predates.
            let mut g = got.clone();
            let mut w = want.clone();
            g.as_object_mut().unwrap().remove("credited_names");
            for p in g["parents"].as_array_mut().unwrap() {
                p.as_object_mut().unwrap().remove("name");
                p.as_object_mut().unwrap().remove("artists");
            }
            for k in ["parents", "children"] {
                for v in [&mut g, &mut w] {
                    v[k].as_array_mut().unwrap().sort_by_key(|x| x.to_string());
                }
            }
            assert_eq!(g, w, "pair {} {}", want["source"], want["identifier"]);
            n += 1;
        }
        eprintln!("{n} pairs match the reference facts");
    }
}
