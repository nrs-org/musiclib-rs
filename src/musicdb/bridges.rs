//! What `pipeline::page_rules` reads and writes: the recordings behind
//! entries, the songs artists are credited on, and the identity links held
//! back for a person.

use sea_orm::QueryResult;

/// A credit: the recording's source and identifier, then the artist's.
type CreditKey = (String, String, String, String);

use super::*;

/// `entry_relation.origin` of a suggestion held back for a person: a
/// disabled `same_identity` row. Enabling it (the player's graph, under
/// removed links) accepts it.
pub const HELD_ORIGIN: &str = "vocadb_hold";

/// One source of an entry, with what tells recordings apart.
#[derive(Clone, Debug, Default)]
pub struct RecordingRow {
    pub entry_id: i64,
    pub source: String,
    pub identifier: String,
    pub duration_ms: Option<i64>,
    pub titles: Vec<String>,
    /// Every name of each performer the source credits.
    pub performers: Vec<Vec<String>>,
}

/// A suggestion held back: the two entries and why.
#[derive(Debug)]
pub struct Held {
    pub entry_a: i64,
    pub entry_b: i64,
    pub confidence: f64,
    pub reason: String,
}

/// Roles that don't say who is heard.
static NOT_PERFORMING: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)lyric|compos|arrang|written|writer|produc|\bmix|master|record|engineer|illustrat|design|artwork|video|movie|instrument|guitar|\bbass\b|drum|piano|keyboard|strings|violin|program|chorus|background|translat|direct|photo|作詞|作曲|編曲",
    )
    .expect("role pattern")
});

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

impl MusicDb {
    async fn raw(
        &self,
        sql: String,
        values: Vec<sea_orm::Value>,
    ) -> Result<Vec<QueryResult>, Error> {
        let stmt = Statement::from_sql_and_values(self.db.get_database_backend(), sql, values);
        Ok(self.db.query_all_raw(stmt).await?)
    }

    /// Every source of `entry_ids`. With `performers`, also who each credits.
    pub async fn recording_rows(
        &self,
        entry_ids: &[i64],
        performers: bool,
    ) -> Result<Vec<RecordingRow>, Error> {
        let mut out: BTreeMap<(String, String), RecordingRow> = BTreeMap::new();
        for chunk in entry_ids.chunks(400) {
            let marks = placeholders(chunk.len());
            let ids = || {
                chunk
                    .iter()
                    .map(|&id| id.into())
                    .collect::<Vec<sea_orm::Value>>()
            };
            for row in self
                .raw(
                    format!(
                        "SELECT s.entry_id, s.source, s.identifier, s.duration_ms, a.name \
                         FROM entry_source s LEFT JOIN entry_alias a \
                         ON a.source = s.source AND a.identifier = s.identifier \
                         WHERE s.entry_id IN ({marks})"
                    ),
                    ids(),
                )
                .await?
            {
                let key: (String, String) =
                    (row.try_get("", "source")?, row.try_get("", "identifier")?);
                let entry_id = row.try_get("", "entry_id")?;
                let duration_ms = row.try_get("", "duration_ms")?;
                let name: Option<String> = row.try_get("", "name")?;
                let rec = out.entry(key.clone()).or_insert_with(|| RecordingRow {
                    entry_id,
                    source: key.0,
                    identifier: key.1,
                    duration_ms,
                    ..Default::default()
                });
                rec.titles.extend(name);
            }
            if !performers {
                continue;
            }
            let mut credits: BTreeMap<CreditKey, (bool, BTreeSet<String>)> = BTreeMap::new();
            for row in self
                .raw(
                    format!(
                        "SELECT s.source, s.identifier, c.role, c.artist_source, \
                         c.artist_identifier, a.name \
                         FROM entry_source s \
                         JOIN contribution c ON c.source = s.source AND c.identifier = s.identifier \
                         JOIN entry_source w ON w.source = c.artist_source \
                         AND w.identifier = c.artist_identifier \
                         JOIN entry_source o ON o.entry_id = w.entry_id \
                         JOIN entry_alias a ON a.source = o.source AND a.identifier = o.identifier \
                         WHERE s.entry_id IN ({marks})"
                    ),
                    ids(),
                )
                .await?
            {
                let role: String = row.try_get("", "role")?;
                if NOT_PERFORMING.is_match(&role) {
                    continue;
                }
                let key = (
                    row.try_get("", "source")?,
                    row.try_get("", "identifier")?,
                    row.try_get("", "artist_source")?,
                    row.try_get("", "artist_identifier")?,
                );
                let name: String = row.try_get("", "name")?;
                let uploader = role == "uploader";
                let credit = credits.entry(key).or_insert((uploader, BTreeSet::new()));
                credit.0 &= uploader;
                credit.1.insert(name);
            }
            for ((source, identifier, _, _), (uploader, names)) in credits {
                // An uploading channel says who sings only when it is the
                // artist's own Topic channel.
                // `Release - Topic` is YouTube's catch-all, not an artist.
                if uploader
                    && !names
                        .iter()
                        .any(|n| n.ends_with(" - Topic") && n != "Release - Topic")
                {
                    continue;
                }
                if let Some(rec) = out.get_mut(&(source, identifier)) {
                    rec.performers.push(
                        names
                            .iter()
                            .map(|n| n.trim_end_matches(" - Topic").to_string())
                            .collect(),
                    );
                }
            }
        }
        Ok(out.into_values().collect())
    }

    /// The track entries any of `artists` (artist pairs) is credited on.
    pub async fn credited_tracks(&self, artists: &[(String, String)]) -> Result<Vec<i64>, Error> {
        let mut out = BTreeSet::new();
        for chunk in artists.chunks(200) {
            let values = chunk
                .iter()
                .flat_map(|(s, i)| [s.clone().into(), i.clone().into()])
                .collect();
            let rows = vec!["(?,?)"; chunk.len()].join(",");
            for row in self
                .raw(
                    format!(
                        "SELECT DISTINCT s.entry_id FROM contribution c \
                         JOIN entry_source s ON s.source = c.source AND s.identifier = c.identifier \
                         JOIN entry e ON e.id = s.entry_id \
                         WHERE e.entry_type = 'track' \
                         AND (c.artist_source, c.artist_identifier) IN (VALUES {rows})"
                    ),
                    values,
                )
                .await?
            {
                out.insert(row.try_get("", "entry_id")?);
            }
        }
        Ok(out.into_iter().collect())
    }

    /// The entries, of `among` or else of the whole library, that are
    /// nothing but database pages: they hold an info-only pair
    /// (`providers::is_info_only`), and no other pair that was fetched or
    /// has a name. Pairs a page merely lists say nothing of their own.
    pub async fn page_only_entries(&self, among: Option<&[i64]>) -> Result<HashSet<i64>, Error> {
        let sources = crate::providers::info_only_sources();
        let marks = placeholders(sources.len());
        let mut out = HashSet::new();
        let chunks: Vec<Option<&[i64]>> = match among {
            Some(ids) => ids.chunks(400).map(Some).collect(),
            None => vec![None],
        };
        for chunk in chunks {
            let only = chunk.map_or_else(String::new, |c| {
                format!(" AND s.entry_id IN ({})", placeholders(c.len()))
            });
            let mut values: Vec<sea_orm::Value> = sources.iter().map(|&s| s.into()).collect();
            values.extend(chunk.into_iter().flatten().map(|&id| id.into()));
            values.extend(sources.iter().map(|&s| sea_orm::Value::from(s)));
            for row in self
                .raw(
                    format!(
                        "SELECT DISTINCT s.entry_id FROM entry_source s \
                         WHERE s.source IN ({marks}){only} AND NOT EXISTS ( \
                         SELECT 1 FROM entry_source o WHERE o.entry_id = s.entry_id \
                         AND o.source NOT IN ({marks}) AND (o.fetched_at IS NOT NULL OR EXISTS ( \
                         SELECT 1 FROM entry_alias a WHERE a.source = o.source \
                         AND a.identifier = o.identifier)))"
                    ),
                    values,
                )
                .await?
            {
                out.insert(row.try_get("", "entry_id")?);
            }
        }
        Ok(out)
    }

    /// Stores `a` = `b` as a suggestion for a person. An existing row of the
    /// pair, whatever its state, is left as it is.
    pub async fn hold_identity(
        &self,
        a: i64,
        b: i64,
        confidence: f64,
        reason: &str,
    ) -> Result<(), Error> {
        let (a, b) = ordered_pair(a, b);
        let _guard = self.write_lock.lock().await;
        let stmt = Statement::from_sql_and_values(
            self.db.get_database_backend(),
            "INSERT OR IGNORE INTO entry_relation \
             (entry_a, entry_b, kind, confidence, origin, enabled, extra) \
             VALUES (?, ?, ?, ?, ?, 0, ?)",
            [
                a.into(),
                b.into(),
                SAME_IDENTITY.into(),
                confidence.into(),
                HELD_ORIGIN.into(),
                serde_json::json!({ "reason": reason }).to_string().into(),
            ],
        );
        self.db.execute_raw(stmt).await?;
        Ok(())
    }

    /// The suggestions still waiting for a person.
    pub async fn held_identities(&self) -> Result<Vec<Held>, Error> {
        let rows = self
            .raw(
                "SELECT entry_a, entry_b, confidence, extra FROM entry_relation \
                 WHERE origin = ? AND enabled = 0 ORDER BY rowid"
                    .to_string(),
                vec![HELD_ORIGIN.into()],
            )
            .await?;
        rows.into_iter()
            .map(|row| {
                let extra: Option<String> = row.try_get("", "extra")?;
                let reason = extra
                    .and_then(|e| serde_json::from_str::<serde_json::Value>(&e).ok())
                    .and_then(|e| e["reason"].as_str().map(str::to_string))
                    .unwrap_or_default();
                Ok(Held {
                    entry_a: row.try_get("", "entry_a")?,
                    entry_b: row.try_get("", "entry_b")?,
                    confidence: row.try_get("", "confidence")?,
                    reason,
                })
            })
            .collect()
    }
}
