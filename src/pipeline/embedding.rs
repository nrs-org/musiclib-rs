use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Once};

use anyhow::Context as _;
use rhai::{Dynamic, Engine, Map as RhaiMap};
use rusqlite::{Connection, params};
use tracing::{info, warn};

use crate::pipeline::softmatch::{EntryInfo, ScriptEntry};

// ── sqlite-vec extension registration ────────────────────────────────────────

static VEC_EXT_REGISTERED: Once = Once::new();

fn ensure_vec_extension() {
    VEC_EXT_REGISTERED.call_once(|| unsafe {
        // sqlite_vec::sqlite3_vec_init is declared `unsafe extern "C" fn()` (no params)
        // but the actual symbol has the auto_extension signature — transmute is needed.
        let fn_ptr: rusqlite::auto_extension::RawAutoExtension =
            std::mem::transmute(sqlite_vec::sqlite3_vec_init as unsafe extern "C" fn());
        rusqlite::auto_extension::register_auto_extension(fn_ptr)
            .expect("register sqlite-vec auto extension");
    });
}

// ── EmbeddingCache ────────────────────────────────────────────────────────────

/// Entry types that get their own vec0 table. "unknown" is excluded.
const KNOWN_TYPES: &[&str] = &["track", "artist", "release", "release_group"];

fn table_for_type(entry_type: &str) -> Option<&'static str> {
    match entry_type {
        "track" => Some("vec_embeddings_track"),
        "artist" => Some("vec_embeddings_artist"),
        "release" => Some("vec_embeddings_release"),
        "release_group" => Some("vec_embeddings_release_group"),
        _ => None,
    }
}

/// In-process cache of multilingual entry embeddings backed by sqlite-vec.
///
/// Uses a separate rusqlite connection (possibly to the same on-disk file as the
/// main sea-orm connection; WAL mode allows safe concurrent access). All methods
/// are sync; call from async code inside `tokio::task::block_in_place`.
pub struct EmbeddingCache {
    conn: Arc<Mutex<Connection>>,
    pub dim: usize,
}

/// Exhaustive same-type nearest neighbours of every cached vector, computed once
/// per run (`build`) and then looked up (`knn`).
///
/// Every candidate vector is searched. Work is batched on the GPU when the
/// native helper is available, with an optimized, tiled CPU fallback. Only
/// vectors, bounded query/candidate score tiles and the best `k` neighbours
/// are retained; the full query-by-library distance matrix is never stored.
pub struct EmbeddingKnn {
    by_type: HashMap<String, TypeKnn>,
}

struct TypeKnn {
    index_by_entry: HashMap<i64, usize>,
    /// Per vector: up to `k` nearest others as `(entry_id, L2 distance)`,
    /// nearest first.
    neighbors: Vec<Vec<(i64, f64)>>,
}

/// Rows per unit of work, and columns per cache tile.
const KNN_ROWS: usize = 128;
const KNN_COLS: usize = 1024;

fn dot(a: &[f32], b: &[f32]) -> f32 {
    // Eight independent accumulators so the compiler can vectorise the sum.
    let mut acc = [0f32; 8];
    let (ca, cb) = (a.chunks_exact(8), b.chunks_exact(8));
    let tail: f32 = ca
        .remainder()
        .iter()
        .zip(cb.remainder())
        .map(|(x, y)| x * y)
        .sum();
    for (x, y) in ca.zip(cb) {
        for k in 0..8 {
            acc[k] += x[k] * y[k];
        }
    }
    acc.iter().sum::<f32>() + tail
}

/// A row's nearest others so far: `(squared distance, row)`, ascending.
pub(super) type Nearest = Vec<(f32, u32)>;

/// Insert `(d2, j)` into `best` (at most `k` long).
pub(super) fn push_nearest(best: &mut Nearest, k: usize, d2: f32, j: u32) {
    if best.len() == k && (d2, j) >= best[k - 1] {
        return;
    }
    let at = best.partition_point(|&e| e < (d2, j));
    best.insert(at, (d2, j));
    best.truncate(k);
}

/// Exhaustive same-type search. Large batches can use Vulkan; the portable
/// CPU path computes query/candidate tiles with SIMD matrix multiplication.
fn nearest_rows(flat: &[f32], dim: usize, k: usize, queries: &[usize]) -> Vec<Nearest> {
    if queries.is_empty() {
        return Vec::new();
    }
    if k == 0 {
        return vec![Vec::new(); queries.len()];
    }
    assert!(dim > 0 && flat.len().is_multiple_of(dim));
    let n = flat.len() / dim;
    assert!(queries.iter().all(|&i| i < n));
    if queries.len() >= 32 && n >= 4096 {
        if let Some(result) = super::embedding_gpu::nearest_rows(flat, dim, k, queries) {
            match result {
                Ok(neighbors) => return neighbors,
                Err(error) => warn!("GPU vector search unavailable; using CPU: {error}"),
            }
        }
    }
    nearest_rows_cpu(flat, dim, k, queries)
}

fn nearest_rows_cpu(flat: &[f32], dim: usize, k: usize, queries: &[usize]) -> Vec<Nearest> {
    let (rows, cols) = (KNN_ROWS, KNN_COLS);
    let n = flat.len() / dim;
    let norms: Vec<f32> = flat.chunks_exact(dim).map(|v| dot(v, v)).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism()
        .map_or(1, |t| t.get())
        .min(queries.len().div_ceil(rows));
    let mut blocks = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let (next, norms) = (&next, &norms);
                scope.spawn(move || {
                    let mut done = Vec::new();
                    let mut packed = Vec::with_capacity(rows * dim);
                    let mut scores = vec![0f32; rows * cols];
                    loop {
                        let r0 = next.fetch_add(rows, std::sync::atomic::Ordering::Relaxed);
                        if r0 >= queries.len() {
                            break;
                        }
                        let r1 = (r0 + rows).min(queries.len());
                        packed.clear();
                        for &i in &queries[r0..r1] {
                            packed.extend_from_slice(&flat[i * dim..(i + 1) * dim]);
                        }
                        let mut best = vec![Vec::with_capacity(k + 1); r1 - r0];
                        for c0 in (0..n).step_by(cols) {
                            let c1 = (c0 + cols).min(n);
                            // SAFETY: lhs is (r1-r0) x dim, rhs is the
                            // transposed contiguous (c1-c0) x dim candidate tile,
                            // and scores has rows*cols initialized floats. All
                            // strides stay within these disjoint allocations;
                            // each worker exclusively owns its output buffer.
                            unsafe {
                                gemm::gemm(
                                    r1 - r0,
                                    c1 - c0,
                                    dim,
                                    scores.as_mut_ptr(),
                                    1,
                                    cols as isize,
                                    false,
                                    packed.as_ptr(),
                                    1,
                                    dim as isize,
                                    flat.as_ptr().add(c0 * dim),
                                    dim as isize,
                                    1,
                                    0.0f32,
                                    1.0,
                                    false,
                                    false,
                                    false,
                                    gemm::Parallelism::None,
                                );
                            }
                            for (q, &i) in queries[r0..r1].iter().enumerate() {
                                for j in c0..c1 {
                                    if i == j {
                                        continue;
                                    }
                                    let d2 = (norms[i] + norms[j]
                                        - 2.0 * scores[q * cols + j - c0])
                                        .max(0.0);
                                    push_nearest(&mut best[q], k, d2, j as u32);
                                }
                            }
                        }
                        done.push((r0, best));
                    }
                    done
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    blocks.sort_unstable_by_key(|b| b.0);
    blocks.into_iter().flat_map(|b| b.1).collect()
}
/// One entry type's vectors: `ids[i]` owns `flat[i * dim..(i + 1) * dim]`.
#[derive(Debug, Default, PartialEq)]
struct TypeVectors {
    ids: Vec<i64>,
    flat: Vec<f32>,
}

/// Read a vec0 table through its virtual-table interface. sqlite-vec reads
/// each row's vector separately, which takes over a second for a library of
/// ~170k tracks; [`read_vec0_chunks`] is the fast path.
fn read_vec0_rows(conn: &Connection, table: &str, dim: usize) -> anyhow::Result<TypeVectors> {
    let mut statement = conn.prepare(&format!(
        "SELECT entry_id, embedding FROM {table} ORDER BY entry_id"
    ))?;
    let mut rows = statement.query([])?;
    let mut output = TypeVectors::default();
    while let Some(row) = rows.next()? {
        let entry_id: i64 = row.get(0)?;
        let bytes = row.get_ref(1)?.as_blob()?;
        if bytes.len() != dim * std::mem::size_of::<f32>() {
            anyhow::bail!(
                "embedding {entry_id} has {} bytes, expected {}",
                bytes.len(),
                dim * std::mem::size_of::<f32>()
            );
        }
        output.ids.push(entry_id);
        extend_f32s(&mut output.flat, bytes);
    }
    Ok(output)
}

/// Append the little-endian `f32`s in `bytes` (a multiple of four long). A
/// bulk copy: converting value by value takes seconds for the whole library
/// in unoptimized builds.
fn extend_f32s(out: &mut Vec<f32>, bytes: &[u8]) {
    debug_assert!(bytes.len().is_multiple_of(4));
    let start = out.len();
    out.resize(start + bytes.len() / 4, 0.0);
    let dest = &mut out[start..];
    // SAFETY: `dest` holds exactly `bytes.len()` bytes, the two do not
    // overlap, and every bit pattern is a valid `f32`.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dest.as_mut_ptr().cast::<u8>(), bytes.len());
    }
    if cfg!(target_endian = "big") {
        for v in dest {
            *v = f32::from_bits(v.to_bits().swap_bytes());
        }
    }
}

/// Read a vec0 table's vectors in bulk from its shadow tables, as sqlite-vec
/// 0.1 lays them out: `{table}_chunks` holds per chunk a validity bitmap and
/// the rowid (here the entry id) of each slot, `{table}_vector_chunks00` the
/// chunk's vectors, slot after slot. Returns `None` for a table created by
/// another sqlite-vec version or whose valid slots disagree with
/// `{table}_rowids`, so the caller reads it row by row instead.
fn read_vec0_chunks(
    conn: &Connection,
    table: &str,
    dim: usize,
) -> anyhow::Result<Option<TypeVectors>> {
    let version: (i64, i64) = conn.query_row(
        &format!(
            "SELECT (SELECT value FROM {table}_info WHERE key = 'CREATE_VERSION_MAJOR'), \
                    (SELECT value FROM {table}_info WHERE key = 'CREATE_VERSION_MINOR')"
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if version != (0, 1) {
        return Ok(None);
    }
    let vector_bytes = dim * std::mem::size_of::<f32>();
    let mut statement = conn.prepare(&format!(
        "SELECT c.size, c.validity, c.rowids, v.vectors \
         FROM {table}_chunks c JOIN {table}_vector_chunks00 v ON v.rowid = c.chunk_id"
    ))?;
    let mut rows = statement.query([])?;
    let mut slots: Vec<(i64, usize, usize)> = Vec::new();
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    while let Some(row) = rows.next()? {
        let size = usize::try_from(row.get::<_, i64>(0)?)?;
        let validity = row.get_ref(1)?.as_blob()?;
        let rowids = row.get_ref(2)?.as_blob()?;
        let vectors = row.get_ref(3)?.as_blob()?;
        if validity.len() * 8 < size
            || rowids.len() != size * 8
            || vectors.len() != size * vector_bytes
        {
            return Ok(None);
        }
        let chunk = chunks.len();
        for slot in 0..size {
            if validity[slot / 8] >> (slot % 8) & 1 == 1 {
                let id = i64::from_le_bytes(rowids[slot * 8..slot * 8 + 8].try_into()?);
                slots.push((id, chunk, slot));
            }
        }
        chunks.push(vectors.to_vec());
    }
    let stored: i64 = conn.query_row(&format!("SELECT count(*) FROM {table}_rowids"), [], |r| {
        r.get(0)
    })?;
    if usize::try_from(stored)? != slots.len() {
        return Ok(None);
    }
    slots.sort_unstable_by_key(|s| s.0);
    let mut output = TypeVectors {
        ids: Vec::with_capacity(slots.len()),
        flat: Vec::with_capacity(slots.len() * dim),
    };
    for (id, chunk, slot) in slots {
        output.ids.push(id);
        extend_f32s(
            &mut output.flat,
            &chunks[chunk][slot * vector_bytes..(slot + 1) * vector_bytes],
        );
    }
    Ok(Some(output))
}

impl EmbeddingKnn {
    /// Compute the `k` nearest same-type neighbours of every cached vector.
    pub fn build(cache: &EmbeddingCache, k: usize) -> anyhow::Result<Self> {
        Self::build_selected(cache, k, None)
    }

    /// Read cached vectors once and compute exact neighbours only for focus
    /// entries. Candidates still come from the entire same-type library, but
    /// only types in `focus_types` (the focus entries' types) are read: an
    /// import of tracks has no use for the artist or release vectors.
    pub fn build_focused(
        cache: &EmbeddingCache,
        focus: &HashSet<i64>,
        focus_types: &HashSet<&str>,
        k: usize,
    ) -> anyhow::Result<Self> {
        Self::build_selected(cache, k, Some((focus, focus_types)))
    }

    fn build_selected(
        cache: &EmbeddingCache,
        k: usize,
        focus: Option<(&HashSet<i64>, &HashSet<&str>)>,
    ) -> anyhow::Result<Self> {
        let mut by_type = HashMap::new();
        let (focus, focus_types) = focus.unzip();
        for entry_type in KNOWN_TYPES {
            if focus_types.is_some_and(|types| !types.contains(entry_type)) {
                continue;
            }
            let t_read = std::time::Instant::now();
            let TypeVectors {
                ids: entry_ids,
                flat,
            } = cache.all_vectors(entry_type)?;
            tracing::debug!(
                "softmatch timing: read {} {entry_type} vectors in {:.2?}",
                entry_ids.len(),
                t_read.elapsed()
            );
            if entry_ids.is_empty() || k == 0 {
                continue;
            }
            let started = std::time::Instant::now();
            let queries: Vec<usize> = entry_ids
                .iter()
                .enumerate()
                .filter(|(_, id)| focus.is_none_or(|focus| focus.contains(*id)))
                .map(|(i, _)| i)
                .collect();
            if queries.is_empty() {
                continue;
            }
            let query_ids: Vec<i64> = queries.iter().map(|&i| entry_ids[i]).collect();
            let neighbors = nearest_rows(&flat, cache.dim, k, &queries)
                .into_iter()
                .map(|best| {
                    best.into_iter()
                        .map(|(d2, j)| (entry_ids[j as usize], (d2 as f64).sqrt()))
                        .collect()
                })
                .collect();
            info!(
                "Exhaustive {k}-NN for {} of {} {entry_type} vector(s) in {:.2?}",
                query_ids.len(),
                entry_ids.len(),
                started.elapsed()
            );
            by_type.insert(
                (*entry_type).to_string(),
                TypeKnn {
                    index_by_entry: query_ids
                        .iter()
                        .enumerate()
                        .map(|(i, &id)| (id, i))
                        .collect(),
                    neighbors,
                },
            );
        }
        Ok(Self { by_type })
    }

    /// Up to `k` same-type neighbours as `(entry_id, L2 distance)`, nearest
    /// first (at most the `k` given to `build`).
    pub fn knn(&self, entry_id: i64, k: usize, entry_type: &str) -> Vec<(i64, f64)> {
        let Some(t) = self.by_type.get(entry_type) else {
            return vec![];
        };
        let Some(&i) = t.index_by_entry.get(&entry_id) else {
            return vec![];
        };
        t.neighbors[i].iter().take(k).copied().collect()
    }
}

impl EmbeddingCache {
    /// Open (or create) the embedding DB at `path`. Registers the sqlite-vec
    /// extension on first call and creates the required tables.
    ///
    /// Each entry type gets its own vec0 table so KNN searches are type-local
    /// and all k slots go to same-type neighbours. If the old monolithic
    /// `vec_embeddings` table is detected the schema is migrated automatically
    /// (existing embeddings are cleared and will be re-computed on the next run).
    pub fn open(path: &str, dim: usize) -> anyhow::Result<Self> {
        ensure_vec_extension();
        let conn =
            Connection::open(path).with_context(|| format!("opening embedding db {path}"))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;

        // Create meta table first so migration can DELETE from it safely.
        // `title` is the text the entry was embedded from (see `embed_text`).
        // `embedding_cache_meta.model_id` names the model every vector came
        // from; a cache written before it was recorded counts as model "".
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS entry_embedding_meta (\
                entry_id INTEGER PRIMARY KEY, \
                title    TEXT NOT NULL \
             ); \
             CREATE TABLE IF NOT EXISTS embedding_cache_meta (\
                key   TEXT PRIMARY KEY, \
                value TEXT NOT NULL \
             );",
        )?;

        // Migration: old schema had a single mixed-type vec_embeddings table.
        // Drop it and clear meta so all entries are re-embedded into the new
        // per-type tables.
        let old_exists: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE name = 'vec_embeddings'",
                [],
                |_| Ok(true),
            )
            .unwrap_or(false);
        if old_exists {
            tracing::info!(
                "Migrating embedding DB to per-type tables; embeddings will be recomputed."
            );
            conn.execute_batch(
                "DROP TABLE IF EXISTS vec_embeddings; \
                 DELETE FROM entry_embedding_meta;",
            )?;
        }

        // One vec0 table per entry type. KNN on each table returns only
        // same-type neighbours, so k slots are never wasted on other types.
        // NOTE: vec0 uses L2 distance for FLOAT[n]; pre-normalising vectors
        // makes L2 order equivalent to cosine order.
        let mut batch = String::new();
        for t in KNOWN_TYPES {
            batch.push_str(&format!(
                "CREATE VIRTUAL TABLE IF NOT EXISTS vec_embeddings_{t} USING vec0(\
                    entry_id INTEGER PRIMARY KEY, \
                    embedding FLOAT[{dim}]\
                 );"
            ));
        }
        conn.execute_batch(&batch)?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            dim,
        })
    }

    /// The model id the cached vectors were made with ("" when none was recorded).
    pub fn model_id(&self) -> anyhow::Result<String> {
        let conn = self.conn.lock().unwrap();
        let id: Option<String> = conn
            .query_row(
                "SELECT value FROM embedding_cache_meta WHERE key = 'model_id'",
                [],
                |r| r.get(0),
            )
            .ok();
        Ok(id.unwrap_or_default())
    }

    /// Drop every cached vector and record `model_id` as the source of the
    /// vectors stored from now on.
    pub fn reset_for_model(&self, model_id: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        let mut batch = String::from("BEGIN; DELETE FROM entry_embedding_meta;");
        for t in KNOWN_TYPES {
            batch.push_str(&format!(" DELETE FROM vec_embeddings_{t};"));
        }
        batch.push_str(" COMMIT;");
        conn.execute_batch(&batch)?;
        conn.execute(
            "INSERT OR REPLACE INTO embedding_cache_meta (key, value) VALUES ('model_id', ?)",
            params![model_id],
        )?;
        Ok(())
    }

    /// The `(entry_id, text, entry_type)` items whose embedding is missing or
    /// was made from a different text. Unknown entry types are skipped.
    pub fn stale_entries(&self, items: &[(i64, String, String)]) -> Vec<(i64, String, String)> {
        let conn = self.conn.lock().unwrap();
        // Two bulk reads instead of two lookups per entry.
        // (entry id → embedded text, vector table → entry ids)
        type Stored = (
            HashMap<i64, String>,
            HashMap<&'static str, std::collections::HashSet<i64>>,
        );
        let read = || -> rusqlite::Result<Stored> {
            let texts = conn
                .prepare("SELECT entry_id, title FROM entry_embedding_meta")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let mut stored = HashMap::new();
            for t in KNOWN_TYPES {
                let table = table_for_type(t).expect("known type");
                let ids = conn
                    .prepare(&format!("SELECT entry_id FROM {table}"))?
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                stored.insert(table, ids);
            }
            Ok((texts, stored))
        };
        let (texts, stored) = match read() {
            Ok(r) => r,
            Err(e) => {
                warn!("Reading the embedding cache failed: {e}; re-embedding everything");
                Default::default()
            }
        };
        items
            .iter()
            .filter(|(entry_id, text, entry_type)| {
                let Some(table) = table_for_type(entry_type) else {
                    return false;
                };
                // Text mismatch (or no meta row) → stale. Text matches but the
                // vector is absent from the type's table (e.g. entry_type
                // changed between runs) → also stale.
                texts.get(entry_id) != Some(text)
                    || !stored.get(table).is_some_and(|ids| ids.contains(entry_id))
            })
            .cloned()
            .collect()
    }

    /// Store an embedding vector for an entry.
    /// The vector should be unit-normalised so L2 ≡ cosine order.
    /// Entries with unrecognised types are silently skipped.
    pub fn upsert(
        &self,
        entry_id: i64,
        title: &str,
        entry_type: &str,
        vector: &[f64],
    ) -> anyhow::Result<()> {
        self.upsert_many(&[(entry_id, title, entry_type, vector)])
    }

    /// `upsert` for many entries in one transaction. Vectors go in as raw
    /// little-endian f32 blobs (sqlite-vec's native format), not JSON text.
    pub fn upsert_many(&self, rows: &[(i64, &str, &str, &[f64])]) -> anyhow::Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        for &(entry_id, title, entry_type, vector) in rows {
            let Some(table) = table_for_type(entry_type) else {
                continue;
            };
            let blob: Vec<u8> = vector
                .iter()
                .flat_map(|&f| (f as f32).to_le_bytes())
                .collect();
            tx.prepare_cached(
                "INSERT OR REPLACE INTO entry_embedding_meta (entry_id, title) VALUES (?, ?)",
            )?
            .execute(params![entry_id, title])?;
            // vec0 tables don't honour OR REPLACE: drop the old vector, from
            // every type's table in case the entry's type changed.
            for t in KNOWN_TYPES {
                tx.prepare_cached(&format!(
                    "DELETE FROM vec_embeddings_{t} WHERE entry_id = ?"
                ))?
                .execute(params![entry_id])?;
            }
            tx.prepare_cached(&format!(
                "INSERT INTO {table} (entry_id, embedding) VALUES (?, ?)"
            ))?
            .execute(params![entry_id, blob])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Every stored vector of `entry_type`, ordered by entry id.
    fn all_vectors(&self, entry_type: &str) -> anyhow::Result<TypeVectors> {
        let Some(table) = table_for_type(entry_type) else {
            return Ok(TypeVectors::default());
        };
        let conn = self.conn.lock().unwrap();
        match read_vec0_chunks(&conn, table, self.dim) {
            Ok(Some(vectors)) => return Ok(vectors),
            Ok(None) => {}
            Err(e) => warn!("Reading {table} chunks failed ({e}); reading row by row"),
        }
        read_vec0_rows(&conn, table, self.dim)
    }

    /// KNN search: up to `k` nearest neighbours of `entry_id` within the same
    /// entry type (self excluded). Returns `(neighbor_entry_id, l2_distance)`
    /// sorted by distance ascending. Returns an empty vec if `entry_id` has no
    /// stored embedding or its type is unrecognised.
    pub fn knn(
        &self,
        entry_id: i64,
        k: usize,
        entry_type: &str,
    ) -> anyhow::Result<Vec<(i64, f64)>> {
        let Some(table) = table_for_type(entry_type) else {
            return Ok(vec![]);
        };
        let conn = self.conn.lock().unwrap();
        // Request k+1 results to account for the query vector itself appearing
        // in the result set at distance 0.
        let mut stmt = conn.prepare(&format!(
            "SELECT entry_id, distance \
             FROM {table} \
             WHERE embedding MATCH (SELECT embedding FROM {table} WHERE entry_id = ?) \
               AND k = ? \
             ORDER BY distance",
        ))?;
        let results: Vec<(i64, f64)> = stmt
            .query_map(params![entry_id, (k + 1) as i64], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
            })?
            .filter_map(|r| r.ok())
            .filter(|(id, _)| *id != entry_id)
            .take(k)
            .collect();
        Ok(results)
    }

    /// Cosine similarity in [−1, 1] between two cached entries.
    /// Returns `None` if either entry has no stored embedding.
    /// Tries all per-type tables; both entries must be in the same table.
    pub fn cosine_similarity(&self, a: i64, b: i64) -> Option<f64> {
        let conn = self.conn.lock().unwrap();
        // vec_distance_cosine returns cosine distance in [0, 2]; convert to similarity.
        for t in KNOWN_TYPES {
            let table = format!("vec_embeddings_{t}");
            if let Ok(sim) = conn.query_row(
                &format!(
                    "SELECT 1.0 - vec_distance_cosine(\
                        (SELECT embedding FROM {table} WHERE entry_id = ?1), \
                        (SELECT embedding FROM {table} WHERE entry_id = ?2)\
                     )"
                ),
                params![a, b],
                |r| r.get::<_, f64>(0),
            ) {
                return Some(sim);
            }
        }
        None
    }
}

// ── Rhai ↔ serde_json conversions ────────────────────────────────────────────

pub fn dynamic_to_serde(v: &Dynamic) -> serde_json::Value {
    if v.is_unit() {
        serde_json::Value::Null
    } else if let Ok(b) = v.as_bool() {
        serde_json::Value::Bool(b)
    } else if let Ok(i) = v.as_int() {
        serde_json::Value::Number(i.into())
    } else if let Ok(f) = v.as_float() {
        serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null)
    } else if let Some(s) = v.clone().try_cast::<String>() {
        serde_json::Value::String(s)
    } else if let Some(arr) = v.clone().try_cast::<Vec<Dynamic>>() {
        serde_json::Value::Array(arr.iter().map(dynamic_to_serde).collect())
    } else if let Some(map) = v.clone().try_cast::<RhaiMap>() {
        let mut obj = serde_json::Map::new();
        for (k, val) in map.iter() {
            obj.insert(k.to_string(), dynamic_to_serde(val));
        }
        serde_json::Value::Object(obj)
    } else {
        serde_json::Value::Null
    }
}

pub fn serde_to_dynamic(v: &serde_json::Value) -> Dynamic {
    match v {
        serde_json::Value::Null => Dynamic::UNIT,
        serde_json::Value::Bool(b) => Dynamic::from(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Dynamic::from(i)
            } else {
                Dynamic::from(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => Dynamic::from(s.clone()),
        serde_json::Value::Array(arr) => {
            Dynamic::from(arr.iter().map(serde_to_dynamic).collect::<Vec<Dynamic>>())
        }
        serde_json::Value::Object(obj) => {
            let map: RhaiMap = obj
                .iter()
                .map(|(k, v)| (k.clone().into(), serde_to_dynamic(v)))
                .collect();
            Dynamic::from_map(map)
        }
    }
}

// ── HTTP primitive for Rhai scripts ──────────────────────────────────────────

/// Register `http_post_json(url, body_map) -> map` on the engine.
///
/// Uses ureq (blocking, no tokio dependency) so it is safe to call from Rhai
/// script code running inside `tokio::task::block_in_place`. Errors are surfaced
/// as Rhai runtime errors.
pub fn register_http_fns(engine: &mut Engine) {
    engine.register_fn(
        "http_post_json",
        |url: String, body: RhaiMap| -> Result<Dynamic, Box<rhai::EvalAltResult>> {
            let body_val = dynamic_to_serde(&Dynamic::from_map(body));
            let mut resp = ureq::post(&url).send_json(&body_val).map_err(|e| {
                Box::new(rhai::EvalAltResult::ErrorRuntime(
                    format!("http_post_json({url}): {e}").into(),
                    rhai::Position::NONE,
                ))
            })?;
            let json: serde_json::Value = resp.body_mut().read_json().map_err(|e| {
                Box::new(rhai::EvalAltResult::ErrorRuntime(
                    format!("http_post_json({url}): bad JSON response: {e}").into(),
                    rhai::Position::NONE,
                ))
            })?;
            Ok(serde_to_dynamic(&json))
        },
    );
}

// ── Embedding phase ───────────────────────────────────────────────────────────

/// Texts per `embed_batch` call. Large, so a model that length-sorts its
/// input (the title encoder does) pads little and runs few forward passes.
const EMBED_BATCH_SIZE: usize = 512;

/// Call the Rhai `embed_batch(texts)` (preferred) or `embed(text)` (fallback)
/// for every stale entry and store results.
///
/// Must be called from inside `tokio::task::block_in_place` (or a thread without
/// an active tokio context) because `http_post_json` uses blocking IO.
///
/// The script's optional `embedding_model_id(ctx)` names its model; when that
/// differs from the cache's, every cached vector is dropped and re-embedded
/// (`full`), or, for a run that only embeds some entries (`!full`), left alone
/// and `false` returned so the caller skips semantic blocking rather than
/// mixing two models' vectors. Optional `embed_text(ctx, entry)` picks the text
/// each entry is embedded from (default: its best title).
///
/// Returns whether the cache holds this script's vectors and may be used for
/// semantic blocking.
pub fn embed_stale_entries(
    entries: &[EntryInfo],
    engine: &rhai::Engine,
    ast: &rhai::AST,
    base_scope: &rhai::Scope<'_>,
    user_ctx: &Dynamic,
    cache: &EmbeddingCache,
    full: bool,
) -> bool {
    // eval_ast=false: re-evaluating the AST would re-run the script's top-level
    // statements (and any `import`); we only want to invoke the function. The
    // context object from init() is threaded in as the first argument instead.
    let no_eval = || rhai::CallFnOptions::new().eval_ast(false);

    let model_id = match engine.call_fn_with_options::<Dynamic>(
        no_eval(),
        &mut base_scope.clone(),
        ast,
        "embedding_model_id",
        (user_ctx.clone(),),
    ) {
        Ok(v) => v
            .into_immutable_string()
            .map(|s| s.to_string())
            .unwrap_or_default(),
        Err(e) if is_fn_not_found(&e) => String::new(),
        Err(e) => {
            warn!("embedding_model_id() error: {e}; semantic blocking disabled");
            return false;
        }
    };
    let cached_model = match cache.model_id() {
        Ok(id) => id,
        Err(e) => {
            warn!("Reading the embedding cache's model id failed: {e}; semantic blocking disabled");
            return false;
        }
    };
    if cached_model != model_id {
        if !full {
            warn!(
                "Embedding cache holds {cached_model:?} vectors but the script embeds with \
                 {model_id:?}; semantic blocking disabled until a full softmatch run re-embeds it"
            );
            return false;
        }
        info!(
            "Embedding model changed ({cached_model:?} → {model_id:?}); re-embedding every entry"
        );
        if let Err(e) = cache.reset_for_model(&model_id) {
            warn!("Resetting the embedding cache failed: {e}; semantic blocking disabled");
            return false;
        }
    }

    let items = entry_texts(entries, engine, ast, base_scope, user_ctx);
    let stale = cache.stale_entries(&items);
    if stale.is_empty() {
        return true;
    }
    tracing::info!("Embedding {} stale entries...", stale.len());

    // Probe: call embed_batch(ctx, []) to check if the function exists without
    // doing real work (an empty batch returns immediately).
    let probe: Result<Dynamic, _> = engine.call_fn_with_options(
        no_eval(),
        &mut base_scope.clone(),
        ast,
        "embed_batch",
        (user_ctx.clone(), Vec::<Dynamic>::new()),
    );
    let has_batch = !matches!(&probe, Err(e) if is_fn_not_found(e));

    // Track the densest vector produced this pass; a low maximum is the
    // signature of the naive token-hash fallback (see `report_embed_health`).
    let mut max_nonzero = 0usize;
    let embedded = if has_batch {
        embed_via_batch(
            engine,
            ast,
            base_scope,
            user_ctx,
            cache,
            &stale,
            &mut max_nonzero,
        )
    } else {
        embed_via_single(
            engine,
            ast,
            base_scope,
            user_ctx,
            cache,
            &stale,
            &mut max_nonzero,
        )
    };
    if embedded {
        report_embed_health(cache.dim, max_nonzero);
    }
    // A script without embed hooks leaves the cache as an earlier run stored it.
    true
}

/// `(entry_id, text, entry_type)` for every embeddable entry: the text is the
/// script's `embed_text(ctx, entry)` when defined (`()` skips the entry),
/// otherwise the entry's best title.
fn entry_texts(
    entries: &[EntryInfo],
    engine: &rhai::Engine,
    ast: &rhai::AST,
    base_scope: &rhai::Scope<'_>,
    user_ctx: &Dynamic,
) -> Vec<(i64, String, String)> {
    let mut has_hook = true;
    let mut failures = 0usize;
    let mut out = Vec::with_capacity(entries.len());
    for e in entries {
        if table_for_type(&e.entry_type).is_none() {
            continue;
        }
        let Some(title) = &e.best_title else {
            continue;
        };
        if has_hook {
            let result = engine.call_fn_with_options::<Dynamic>(
                rhai::CallFnOptions::new().eval_ast(false),
                &mut base_scope.clone(),
                ast,
                "embed_text",
                (
                    user_ctx.clone(),
                    Dynamic::from(ScriptEntry(Arc::new(e.clone()), Dynamic::UNIT)),
                ),
            );
            match result {
                Ok(v) if v.is_unit() => continue,
                Ok(v) => match v.into_immutable_string() {
                    Ok(text) => {
                        out.push((e.entry_id, text.to_string(), e.entry_type.clone()));
                        continue;
                    }
                    Err(t) => {
                        failures += 1;
                        if failures <= 5 {
                            warn!(
                                "embed_text() returned {t} for entry {}; using its title",
                                e.entry_id
                            );
                        }
                    }
                },
                Err(err) if is_fn_not_found(&err) => has_hook = false,
                Err(err) => {
                    failures += 1;
                    if failures <= 5 {
                        warn!(
                            "embed_text() error for entry {}: {err}; using its title",
                            e.entry_id
                        );
                    }
                }
            }
        }
        out.push((e.entry_id, title.clone(), e.entry_type.clone()));
    }
    if failures > 5 {
        warn!("embed_text() failed for {failures} entries in total");
    }
    out
}

/// Number of vector components above a small magnitude epsilon.
fn nonzero_dims(arr: &[f64]) -> usize {
    arr.iter().filter(|x| x.abs() > 1e-6).count()
}

/// After an embedding pass, loudly flag the degenerate case where every vector
/// is sparse and near-orthogonal — the fingerprint of the token-hash naive
/// fallback (a handful of non-zero dims) rather than a real dense sentence
/// embedder. The example script's fallback only `print`s to stdout, which never
/// reaches `tracing`, so this is the signal operators actually see: it fires on
/// exactly the runs that populate the embedding cache with junk.
fn report_embed_health(dim: usize, max_nonzero: usize) {
    if dim == 0 {
        return;
    }
    // Real embedders (the title encoder, LaBSE) are essentially fully dense;
    // the naive histogram lights up only as many dims as a title has distinct
    // token buckets. Anything under 25% density across the *whole* batch means
    // no real model ran.
    if max_nonzero * 4 < dim {
        warn!(
            "Embedding backend produced only sparse, near-orthogonal vectors \
             (at most {max_nonzero}/{dim} non-zero dims) — this is the naive \
             token-hash fallback, NOT a real model, so semantic blocking is \
             effectively disabled. Run learned-matcher's match.learned.rhai (needs the \
             `ffi` feature and a loadable libinference.so) so a real \
             embedder runs."
        );
    } else {
        info!("Embedding backend healthy: dense {dim}-d vectors.");
    }
}

fn embed_via_batch(
    engine: &rhai::Engine,
    ast: &rhai::AST,
    base_scope: &rhai::Scope<'_>,
    user_ctx: &Dynamic,
    cache: &EmbeddingCache,
    stale: &[(i64, String, String)],
    max_nonzero: &mut usize,
) -> bool {
    for chunk in stale.chunks(EMBED_BATCH_SIZE) {
        let texts: Vec<Dynamic> = chunk
            .iter()
            .map(|(_, t, _)| Dynamic::from(t.clone()))
            .collect();
        let result: Result<Dynamic, _> = engine.call_fn_with_options(
            rhai::CallFnOptions::new().eval_ast(false),
            &mut base_scope.clone(),
            ast,
            "embed_batch",
            (user_ctx.clone(), texts),
        );
        match result {
            Err(e) => {
                warn!("embed_batch error: {e}");
                continue;
            }
            Ok(val) => {
                let vectors = match val.try_cast::<Vec<Dynamic>>() {
                    Some(v) => v,
                    None => {
                        warn!("embed_batch did not return an array");
                        continue;
                    }
                };
                let arrays: Vec<Vec<f64>> = vectors
                    .into_iter()
                    .map(|vec_dyn| {
                        vec_dyn
                            .try_cast::<Vec<Dynamic>>()
                            .unwrap_or_default()
                            .iter()
                            .filter_map(|d| d.as_float().ok())
                            .collect()
                    })
                    .collect();
                let mut rows = Vec::with_capacity(arrays.len());
                for ((entry_id, title, entry_type), arr) in chunk.iter().zip(&arrays) {
                    *max_nonzero = (*max_nonzero).max(nonzero_dims(arr));
                    if checked_dim(cache, title, arr) {
                        rows.push((
                            *entry_id,
                            title.as_str(),
                            entry_type.as_str(),
                            arr.as_slice(),
                        ));
                    }
                }
                if let Err(e) = cache.upsert_many(&rows) {
                    warn!("Failed to store {} embeddings: {e}", rows.len());
                }
            }
        }
    }
    true
}

fn embed_via_single(
    engine: &rhai::Engine,
    ast: &rhai::AST,
    base_scope: &rhai::Scope<'_>,
    user_ctx: &Dynamic,
    cache: &EmbeddingCache,
    stale: &[(i64, String, String)],
    max_nonzero: &mut usize,
) -> bool {
    for (entry_id, title, entry_type) in stale {
        let result: Result<Dynamic, _> = engine.call_fn_with_options(
            rhai::CallFnOptions::new().eval_ast(false),
            &mut base_scope.clone(),
            ast,
            "embed",
            (user_ctx.clone(), title.clone()),
        );
        match result {
            Err(e) if is_fn_not_found(&e) => {
                warn!("embed() not defined in Rhai script — semantic blocking disabled");
                return false;
            }
            Err(e) => warn!("embed({title:?}) error: {e}"),
            Ok(val) => {
                let arr: Vec<f64> = val
                    .try_cast::<Vec<Dynamic>>()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|d| d.as_float().ok())
                    .collect();
                *max_nonzero = (*max_nonzero).max(nonzero_dims(&arr));
                store_vec(cache, *entry_id, title, entry_type, &arr);
            }
        }
    }
    true
}

/// Whether `arr` has the cache's dimension (warning when it doesn't).
fn checked_dim(cache: &EmbeddingCache, title: &str, arr: &[f64]) -> bool {
    if arr.len() != cache.dim {
        warn!(
            "embed({title:?}) returned {} values, expected {}; skipping",
            arr.len(),
            cache.dim
        );
        return false;
    }
    true
}

fn store_vec(cache: &EmbeddingCache, entry_id: i64, title: &str, entry_type: &str, arr: &[f64]) {
    if !checked_dim(cache, title, arr) {
        return;
    }
    if let Err(e) = cache.upsert(entry_id, title, entry_type, arr) {
        warn!("Failed to store embedding for entry {entry_id}: {e}");
    }
}

fn is_fn_not_found(e: &rhai::EvalAltResult) -> bool {
    matches!(e, rhai::EvalAltResult::ErrorFunctionNotFound(..))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knn_reads_cached_vectors_and_returns_nearest_entry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("embeddings.db");
        let cache = EmbeddingCache::open(path.to_str().unwrap(), 2).unwrap();
        cache.upsert(1, "one", "track", &[1.0, 0.0]).unwrap();
        cache.upsert(2, "two", "track", &[0.99, 0.01]).unwrap();
        cache.upsert(3, "three", "track", &[0.0, 1.0]).unwrap();

        let index = EmbeddingKnn::build(&cache, 2).unwrap();
        let neighbors = index.knn(1, 1, "track");
        assert_eq!(neighbors.len(), 1);
        assert_eq!(neighbors[0].0, 2);
        assert!(neighbors[0].1 < 0.02);
    }

    #[test]
    fn focused_knn_matches_sqlite_vec_and_preserves_type_boundaries() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("embeddings.db");
        let cache = EmbeddingCache::open(path.to_str().unwrap(), 2).unwrap();
        for (id, vector) in [
            (1, [1.0, 0.0]),
            (2, [0.6, 0.8]),
            (3, [-0.8, 0.6]),
            (4, [0.0, -1.0]),
        ] {
            cache.upsert(id, "track", "track", &vector).unwrap();
        }
        cache.upsert(10, "artist", "artist", &[1.0, 0.0]).unwrap();
        cache.upsert(11, "artist", "artist", &[0.0, 1.0]).unwrap();
        let focus = HashSet::from([1, 3, 10, 999]);
        let index =
            EmbeddingKnn::build_focused(&cache, &focus, &HashSet::from(["track", "artist"]), 2)
                .unwrap();
        for (id, entry_type) in [(1, "track"), (3, "track"), (10, "artist")] {
            let expected = cache.knn(id, 2, entry_type).unwrap();
            let actual = index.knn(id, 2, entry_type);
            assert_eq!(actual.len(), expected.len());
            for ((actual_id, distance), (expected_id, expected_distance)) in
                actual.into_iter().zip(expected)
            {
                assert_eq!(actual_id, expected_id);
                assert!((distance - expected_distance).abs() < 1e-4);
            }
        }
        assert!(index.knn(2, 2, "track").is_empty());
        assert!(index.knn(999, 2, "track").is_empty());
        assert!(index.knn(1, 2, "artist").is_empty());
        // A type without focus entries is not read at all.
        let tracks_only =
            EmbeddingKnn::build_focused(&cache, &focus, &HashSet::from(["track"]), 2).unwrap();
        assert_eq!(tracks_only.knn(1, 2, "track"), index.knn(1, 2, "track"));
        assert!(tracks_only.knn(10, 2, "artist").is_empty());
    }

    #[test]
    fn tiled_search_matches_independent_l2_across_partial_tiles() {
        // Cross both tile boundaries and use a non-SIMD-aligned dimension.
        let (n, dim, k) = (KNN_COLS + 17, 7, 9);
        let flat: Vec<f32> = (0..n * dim)
            .map(|i| (((i * 7919 + i * i * 31) % 104729) as f32 / 52364.5) - 1.0)
            .collect();
        let queries: Vec<usize> = (0..KNN_ROWS + 3).map(|i| (i * 7) % n).collect();
        let actual = nearest_rows_cpu(&flat, dim, k, &queries);
        for (&row, neighbors) in queries.iter().zip(actual) {
            let mut expected: Vec<(f64, u32)> = (0..n)
                .filter(|&j| j != row)
                .map(|j| {
                    let d = (0..dim)
                        .map(|d| {
                            let delta = flat[row * dim + d] as f64 - flat[j * dim + d] as f64;
                            delta * delta
                        })
                        .sum();
                    (d, j as u32)
                })
                .collect();
            expected.sort_unstable_by(|a, b| a.partial_cmp(b).unwrap());
            assert_eq!(neighbors.len(), k);
            for ((distance, id), (expected_distance, expected_id)) in
                neighbors.into_iter().zip(expected)
            {
                assert_eq!(id, expected_id);
                assert!((distance as f64 - expected_distance).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn tiled_search_handles_empty_zero_k_and_duplicate_vectors() {
        assert!(nearest_rows(&[], 3, 2, &[]).is_empty());
        assert_eq!(
            nearest_rows(&[1.0, 0.0], 2, 0, &[0]),
            vec![Vec::<(f32, u32)>::new()]
        );
        let flat = [1.0, 0.0, 1.0, 0.0, 0.0, 1.0];
        let neighbors = nearest_rows_cpu(&flat, 2, 10, &[0]);
        assert_eq!(neighbors[0].iter().map(|v| v.1).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(neighbors[0][0].0, 0.0);
        assert_eq!(neighbors[0][1].0, 2.0);
    }

    #[test]
    fn upsert_replaces_a_stored_vector() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("embeddings.db");
        let cache = EmbeddingCache::open(path.to_str().unwrap(), 2).unwrap();
        cache.upsert(1, "one", "track", &[1.0, 0.0]).unwrap();
        cache.upsert(2, "two", "track", &[0.0, 1.0]).unwrap();
        // A retitled entry, and one whose type changed.
        cache.upsert(1, "uno", "track", &[0.0, 1.0]).unwrap();
        cache.upsert(2, "two", "release", &[0.0, 1.0]).unwrap();

        assert_eq!(cache.all_vectors("track").unwrap().ids, [1]);
        assert_eq!(cache.all_vectors("release").unwrap().ids, [2]);
        assert!(cache.all_vectors("track").unwrap().flat[1] > 0.99);
    }

    /// The bulk shadow-table read returns exactly what sqlite-vec itself
    /// returns, across chunk boundaries and with deleted slots. Fails when a
    /// sqlite-vec upgrade changes the layout `read_vec0_chunks` decodes.
    #[test]
    fn chunk_read_matches_vec0_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("embeddings.db");
        let cache = EmbeddingCache::open(path.to_str().unwrap(), 4).unwrap();
        // Over two chunks of sqlite-vec's default 1024 slots, inserted out of order.
        let ids: Vec<i64> = (1..=2500).rev().map(|i| i * 3).collect();
        let vectors: Vec<Vec<f64>> = ids
            .iter()
            .map(|&id| (0..4).map(|d| ((id * 7 + d) % 11) as f64 - 5.0).collect())
            .collect();
        let rows: Vec<(i64, &str, &str, &[f64])> = ids
            .iter()
            .zip(&vectors)
            .map(|(&id, v)| (id, "t", "track", v.as_slice()))
            .collect();
        cache.upsert_many(&rows).unwrap();
        // Delete a few slots and move one entry to another type.
        {
            let conn = cache.conn.lock().unwrap();
            for id in [3, 1500, 7497] {
                conn.execute("DELETE FROM vec_embeddings_track WHERE entry_id = ?", [id])
                    .unwrap();
            }
        }
        cache
            .upsert(6, "t", "release", &[1.0, 0.0, 0.0, 0.0])
            .unwrap();

        let conn = cache.conn.lock().unwrap();
        let rows = read_vec0_rows(&conn, "vec_embeddings_track", 4).unwrap();
        let chunks = read_vec0_chunks(&conn, "vec_embeddings_track", 4)
            .unwrap()
            .expect("sqlite-vec 0.1 layout");
        assert_eq!(rows.ids.len(), 2500 - 4);
        assert_eq!(chunks, rows);
        let release = read_vec0_chunks(&conn, "vec_embeddings_release", 4)
            .unwrap()
            .expect("sqlite-vec 0.1 layout");
        assert_eq!(
            release,
            read_vec0_rows(&conn, "vec_embeddings_release", 4).unwrap()
        );
    }
}
