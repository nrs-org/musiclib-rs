use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};

use anyhow::Context as _;
use rhai::{AST, Dynamic, Engine, ImmutableString, Map as RhaiMap, Scope};

use crate::pipeline::page_rules::{self, ArtistSide};
use crate::pipeline::pair_facts::PairFactsSource;
use serde::Serialize;
use std::time::Instant;
use tracing::{info, warn};
use unicode_normalization::UnicodeNormalization as _;

use crate::pipeline::embedding::{
    EmbeddingCache, EmbeddingKnn, dynamic_to_serde, embed_stale_entries, register_http_fns,
    serde_to_dynamic,
};

use crate::http::{HeaderName, HeaderValue, HttpClient, Method, Request as HttpRequest};
use crate::musicdb::{
    AliasRow, ChildRow, ContribRow, DIFFERENT_SONG, EDITION_KINDS, EditionProjection,
    IdentityJudgment, MusicDb, NewDedupFeedback, PROVIDER_ORIGIN, RelationRow,
    SoftIdentityProjection, SongGroups, SourceRow, extra_derivations, extra_derived_entry,
    extra_objects, merge_songs,
};
use crate::pipeline::album_load;
use crate::pipeline::dedup::DedupConfig;
use crate::pipeline::merge_guard::{MergeGuard, Objection};
use crate::pipeline::state::{ImportPhase, ImportProgress};
use crate::providers::{FetchProvider, is_info_only};

type Pair = (String, String);

/// All data needed about one entry for candidate scoring.
#[derive(Debug, Clone, Serialize)]
pub struct EntryInfo {
    pub entry_id: i64,
    pub entry_type: String,
    /// Canonical (source, identifier) pairs, sorted by `(source, identifier)`.
    pub pairs: Vec<Pair>,
    /// All known names, deduplicated case-insensitively, in canonical order.
    pub aliases: Vec<String>,
    /// Deterministic display/embedding title: the primary alias with the
    /// smallest canonical key if any, otherwise the first canonical alias.
    /// Derived purely from `sourced_aliases`; not used to drive merge verdicts
    /// (the matcher compares the full alias set instead).
    pub best_title: Option<String>,
    /// Every distinct per-source attribute, kept as a sorted set rather than
    /// collapsed to one value — an entry legitimately carries several (e.g. an
    /// MV cut vs an audio cut have different durations). Sorted + deduped so the
    /// DB-reload path and the in-memory merge path always agree.
    pub durations: Vec<i64>,
    pub release_dates: Vec<String>,
    pub release_types: Vec<String>,
    pub primary_types: Vec<String>,
    /// For tracks: the distinct songs its sources perform, each as its
    /// MusicBrainz works (`musicdb::merge_songs`); empty when unknown. 2+
    /// marks a container of songs (karaoke stream, medley).
    pub songs: Vec<Vec<String>>,
    /// For tracks/releases: entry IDs of credited artists.
    /// For artists: entry IDs of items this artist is credited on.
    pub peer_entry_ids: Vec<i64>,
    /// For tracks: (release_entry_id, disc_no, track_no) from entry_child edges.
    pub track_positions: Vec<(i64, Option<i32>, Option<i32>)>,
    /// For releases: entry IDs of tracks in the release. This is used only for
    /// bounded structural candidate retrieval; order/edition policy stays in
    /// the scorer.
    pub child_entry_ids: Vec<i64>,
    /// (source, alias_name, is_primary) triples in canonical order: clean
    /// sources before video sources, then by `(source, name)`. `pick_main_title`
    /// and `pick_markers` prefer authoritative names by reading this in order.
    pub sourced_aliases: Vec<(String, String, bool)>,
    /// For a merged identity-cluster view (`merged_view`, the edition pass):
    /// its member entry ids, sorted. Empty for a single entry.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<i64>,
}

/// The verdict the Rhai script returns for a pair.
#[derive(Debug, Clone)]
pub enum Verdict {
    Merge {
        confidence: f64,
        reason: String,
    },
    Relate {
        kind: String,
        confidence: f64,
        reason: String,
        /// Dedup-v2 primitive-relation metadata (docs/dedup-v2.md), when the
        /// script called the 4-arg `relate(kind, conf, reason, metadata)`
        /// overload. `None` for every legacy `relate(kind, conf, reason)`
        /// call site that hasn't been migrated onto the new ontology.
        metadata: Option<serde_json::Value>,
    },
    Defer {
        confidence: f64,
        reason: String,
    },
    Distinct,
}

impl Verdict {
    /// The verdict's confidence; 0 for DISTINCT.
    fn confidence(&self) -> f64 {
        match self {
            Verdict::Merge { confidence, .. }
            | Verdict::Relate { confidence, .. }
            | Verdict::Defer { confidence, .. } => *confidence,
            Verdict::Distinct => 0.0,
        }
    }
}

/// A verdict plus who decided it, as recorded on the DB rows it writes
/// (`dedup_feedback.origin`/`model_version`, `entry_relation.origin`). A
/// script sets these with `origin`/`model_version` fields on the verdict map,
/// e.g. when its `refine` hook asked an external model; otherwise the verdict
/// is the script's own (`"heuristic"`, no version).
#[derive(Debug, Clone)]
struct Scored {
    verdict: Verdict,
    origin: String,
    model_version: Option<String>,
    /// The script's own verdict map, extra keys included (e.g. a `diag` map
    /// `decide` attached), handed back to `refine` as `item.verdict`.
    map: RhaiMap,
}

#[derive(Clone)]
pub struct SoftMatchConfig {
    pub script_path: String,
    /// Write RELATE and MERGE decisions to the DB. Both are soft/reversible:
    /// RELATE writes an `entry_relation` row, MERGE writes a `same_identity`
    /// soft-identity assertion via `MusicDb::record_identity_feedback` — the
    /// same reversible path the player's manual "link" button uses. No
    /// softmatch verdict ever calls `MusicDb::merge_entries` (destructive, no
    /// undo path); that stays exclusively an import-time/dedup-barrier
    /// operation.
    pub apply_relates: bool,
    /// Path to the SQLite file used as the embedding cache.
    /// `None` disables semantic blocking entirely.
    pub embed_db_path: Option<String>,
    /// Embedding vector dimension — must match the model used in the Rhai `embed()`
    /// function. The example's naive embedding and the learned matcher's title
    /// encoder are both 256-d.
    pub embed_dim: usize,
    /// Number of semantic KNN neighbours per entry and type. Default: 20.
    pub embed_k: usize,
    /// Minimum cosine similarity to include a semantic pair as a blocking candidate.
    /// Default: 0.45, as calibrated by the entry-level retrieval PoC.
    pub embed_sim_threshold: f64,
    /// Maximum number of KNN pages to walk per entry type. One page is the
    /// calibrated k-neighbour channel; larger values are recall experiments.
    pub embed_max_pages: usize,
    /// Largest posting list expanded by a lexical/structural channel.
    pub candidate_max_block: usize,
    /// Per-entry character-trigram neighbors retained before channel union.
    pub candidate_ngram_k: usize,
    /// Print every non-distinct decision and its full source list to stdout.
    pub verbose_decisions: bool,
    /// Backing client for the script-facing `http_call(...)` primitive.
    /// `None` disables it (`http_call` returns `#{"error": ...}` rather than
    /// panicking) — e.g. no `http.yaml` configured. Uses the same
    /// `DomainScheduler`/`HttpCache` stack as every other backend; the script
    /// alone decides what, if anything, to call with it.
    pub http_client: Option<Arc<dyn HttpClient>>,
    /// Told each step of an online scan (`ImportPhase`), e.g. a server job's
    /// progress.
    pub progress: Option<Arc<dyn ImportProgress>>,
}

fn report(progress: Option<&dyn ImportProgress>, phase: ImportPhase) {
    if let Some(progress) = progress {
        progress.phase(&phase);
    }
}

/// Verdicts written between two `ImportPhase::Applying` reports.
const APPLY_REPORT_EVERY: usize = 100;

/// Entries looked up between two `ImportPhase::Candidates` reports.
const CANDIDATES_REPORT_EVERY: usize = 200;

/// The `SoftMatchConfig` shared by every caller that runs online soft-dedup
/// after an ingest (the `import` CLI, the `server` binary's ingest job):
/// RELATE and soft MERGE (`same_identity`) decisions are both written
/// reversibly (tombstoned via `enabled`, never repoints `entry_source`) —
/// no softmatch verdict destructively merges entries; that stays an
/// import-time/dedup-barrier operation (docs/dedup-v2.md). `http_client` is
/// unset, so `http_call` is disabled until a caller wires one in.
///
/// Resolves the match script path: `$MUSICLIB_MATCH_SCRIPT` if set and
/// non-empty, otherwise `<config_dir>/match.rhai`.
pub fn default_match_script_path() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("MUSICLIB_MATCH_SCRIPT").filter(|v| !v.is_empty()) {
        return std::path::PathBuf::from(p);
    }
    crate::app_dirs::config_dir().join("match.rhai")
}

/// Returns `None` if no match script exists at `$MUSICLIB_MATCH_SCRIPT` or
/// `<config_dir>/match.rhai`, meaning soft-dedup isn't configured and should
/// be skipped entirely.
pub fn default_soft_match_config() -> Option<SoftMatchConfig> {
    let script_path = default_match_script_path();
    if !script_path.exists() {
        return None;
    }
    let embed_db = crate::app_dirs::data_dir().join("embeddings.db");
    Some(SoftMatchConfig {
        script_path: script_path.display().to_string(),
        apply_relates: true,
        embed_db_path: Some(embed_db.display().to_string()),
        embed_dim: 256,
        embed_k: 20,
        embed_sim_threshold: 0.45,
        embed_max_pages: 1,
        candidate_max_block: 50,
        candidate_ngram_k: 30,
        verbose_decisions: false,
        http_client: None,
        progress: None,
    })
}

// ── Blocking helper ────────────────────────────────────────────────────────────

/// Runs `f` (synchronous, CPU/FFI-bound work — Rhai script execution, an
/// embedding model) off the async task without stalling the runtime, on
/// runtimes that support it. `tokio::task::block_in_place` requires a
/// multi-threaded runtime (it hands this task's worker thread to another
/// waiting task while `f` runs) and panics on a current-thread one — which
/// the `server` binary uses deliberately, since its dedup scoring pipeline
/// holds a `rhai::Engine` (not `Send`) across `.await` points and needs
/// `spawn_local` (see `src/bin/server/jobs.rs`). On a current-thread runtime
/// there's no worker pool to hand off to anyway, so `f` just runs in place —
/// blocking the one thread, same as every other request handler already does
/// while `db`/HTTP calls are in flight there.
fn run_blocking<R>(f: impl FnOnce() -> R) -> R {
    if tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::MultiThread
    {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

// ── Source classification ─────────────────────────────────────────────────────

/// Sources whose titles are noisy (artist prefix, "Music Video" suffix, etc.).
/// Clean sources (spotify, musicbrainz, discogs, …) use standard music title
/// formatting: "Main Title (Marker1) [Marker2]".
const VIDEO_SOURCES: &[&str] = &["youtube", "nicovideo", "soundcloud", "bilibili"];

fn is_video_source(src: &str) -> bool {
    VIDEO_SOURCES.contains(&src)
}

// ── Canonical derivation helpers ───────────────────────────────────────────────
//
// An entry's derived collections are produced by these helpers, applied by
// `build_entry_infos`/`entry_infos_by_ids` — the only path that constructs an
// `EntryInfo` (no softmatch verdict merges entries in memory any more; MERGE
// is soft — see `SoftMatchConfig::apply_relates`). Canonical, sorted-set order
// means no verdict can depend on SQLite row order, which is what made
// soft-dedup non-idempotent before.

/// Sort and deduplicate a set-valued attribute (durations, release dates, …).
fn dedup_sorted<T: Ord>(mut v: Vec<T>) -> Vec<T> {
    v.sort();
    v.dedup();
    v
}

/// Collapse duplicate `(source, name)` aliases (OR-ing the primary flag) and
/// sort canonically: clean sources before video sources, then by source, then
/// primary aliases first, then by name.
fn canon_sourced_aliases(sa: Vec<(String, String, bool)>) -> Vec<(String, String, bool)> {
    let mut by_key: HashMap<(String, String), bool> = HashMap::new();
    for (src, name, primary) in sa {
        let e = by_key.entry((src, name)).or_insert(false);
        *e = *e || primary;
    }
    let mut out: Vec<(String, String, bool)> = by_key
        .into_iter()
        .map(|((src, name), primary)| (src, name, primary))
        .collect();
    out.sort_by(|a, b| {
        is_video_source(&a.0)
            .cmp(&is_video_source(&b.0))
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| (!a.2).cmp(&(!b.2)))
            .then_with(|| a.1.cmp(&b.1))
    });
    out
}

/// Flat, case-insensitively deduplicated alias list in canonical order.
fn derive_aliases(sourced: &[(String, String, bool)]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for (_, name, _) in sourced {
        if seen.insert(name.to_lowercase()) {
            out.push(name.clone());
        }
    }
    out
}

/// Deterministic display/embedding title: the first primary alias in canonical
/// order, else the first alias.
fn pick_best_title(sourced: &[(String, String, bool)]) -> Option<String> {
    sourced
        .iter()
        .find(|(_, _, primary)| *primary)
        .or_else(|| sourced.first())
        .map(|(_, name, _)| name.clone())
}

// ── Title normalization ───────────────────────────────────────────────────────

/// Compatibility-normalize, lowercase, keep alphanumerics, collapse whitespace.
/// This matches the normalization contract used to calibrate the Python PoC.
fn normalize(s: &str) -> String {
    s.nfkc()
        .flat_map(char::to_lowercase)
        .map(|c| {
            if c.is_alphabetic() || c.is_numeric() {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn token_jaccard(a: &str, b: &str) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let a_tokens: HashSet<&str> = a.split_whitespace().collect();
    let b_tokens: HashSet<&str> = b.split_whitespace().collect();
    let inter = a_tokens.intersection(&b_tokens).count();
    let union = a_tokens.union(&b_tokens).count();
    if union == 0 {
        1.0
    } else {
        inter as f64 / union as f64
    }
}

// ── Rhai engine ───────────────────────────────────────────────────────────────

type RegexCache = Arc<Mutex<HashMap<String, regex::Regex>>>;

fn get_or_compile(
    cache: &Mutex<HashMap<String, regex::Regex>>,
    pattern: &str,
) -> Result<regex::Regex, regex::Error> {
    let mut c = cache.lock().unwrap();
    if let Some(re) = c.get(pattern) {
        return Ok(re.clone());
    }
    let re = regex::Regex::new(pattern)?;
    c.insert(pattern.to_string(), re.clone());
    Ok(re)
}

/// The embedding cache `semantic_sim` reads, set once the run's embedding
/// phase has brought it up to date (see [`embed_stale`]).
type SemanticSlot = Arc<RwLock<Option<Arc<EmbeddingCache>>>>;

/// The relation snapshot `relation_facts` reads. A focused run fills it once
/// candidate retrieval has found the entries the snapshot must cover (see
/// [`KnownRelations::load_around`]).
type KnownSlot = Arc<RwLock<Option<Arc<KnownRelations>>>>;

fn build_rhai_engine(
    script_dir: &Path,
    regex_cache: RegexCache,
    semantic: Option<SemanticSlot>,
    http_client: Option<Arc<dyn HttpClient>>,
    facts: Option<Arc<PairFactsSource>>,
    known: Option<KnownSlot>,
) -> Engine {
    let mut engine = Engine::new();
    engine.set_max_expr_depths(0, 0); // no limit on expression or function-body nesting depth
    // No string interning: with Rhai's `sync` feature the interner is one
    // global lock taken on every property read, and a contended lock sleeps
    // 10 ms per retry, which left the parallel `decide` threads ~80% asleep.
    engine.set_max_strings_interned(0);

    // Generic FFI (feature `ffi`): the script binds any cdylib's C symbols
    // itself via `ffi::open(...)` / `.func(...)` / `.invoke(...)` (see
    // `pipeline::ffi`). Registered as a STATIC module so it's visible in every
    // call context, including `call_fn` from Rust (which builds a fresh
    // GlobalRuntimeState without dynamic imports). All values cross as plain C
    // types, so there's no rhai-version/TypeId coupling between host and plugin.
    #[cfg(feature = "ffi")]
    engine.register_static_module(
        "ffi",
        crate::pipeline::ffi::module(script_dir.to_path_buf()).into(),
    );

    // Let scripts detect at runtime whether the `ffi` module is available, so a
    // script can pick a backend (e.g. real embeddings vs a naive fallback)
    // without being edited per build. Pairs with a `try { ffi::open(...) }` guard
    // for the library-actually-loads case.
    let ffi_on = cfg!(feature = "ffi");
    engine.register_fn("ffi_available", move || ffi_on);

    // Enable `import` for plain `.rhai` modules, resolved relative to the
    // script's directory (not the process CWD).
    engine.set_module_resolver(rhai::module_resolvers::FileModuleResolver::new_with_path(
        script_dir,
    ));

    // Verdict constructors — the script calls these to return its decision.
    engine.register_fn("merge", |conf: f64, reason: String| -> RhaiMap {
        let mut m = RhaiMap::new();
        m.insert("verdict".into(), Dynamic::from("merge".to_string()));
        m.insert("confidence".into(), Dynamic::from(conf));
        m.insert("reason".into(), Dynamic::from(reason));
        m
    });
    engine.register_fn(
        "relate",
        |kind: String, conf: f64, reason: String| -> RhaiMap {
            let mut m = RhaiMap::new();
            m.insert("verdict".into(), Dynamic::from("relate".to_string()));
            m.insert("kind".into(), Dynamic::from(kind));
            m.insert("confidence".into(), Dynamic::from(conf));
            m.insert("reason".into(), Dynamic::from(reason));
            m
        },
    );
    // Overload carrying dedup-v2 primitive-relation metadata (e.g.
    // `#{"transformation": "instrumental"}`) alongside the legacy
    // kind/confidence/reason shape, dispatched by arity. Kept as an add-on
    // rather than replacing the 3-arg form so every existing `relate(...)`
    // call site that hasn't been deliberately validated against the new
    // ontology keeps behaving exactly as before.
    engine.register_fn(
        "relate",
        |kind: String, conf: f64, reason: String, metadata: RhaiMap| -> RhaiMap {
            let mut m = RhaiMap::new();
            m.insert("verdict".into(), Dynamic::from("relate".to_string()));
            m.insert("kind".into(), Dynamic::from(kind));
            m.insert("confidence".into(), Dynamic::from(conf));
            m.insert("reason".into(), Dynamic::from(reason));
            m.insert("metadata".into(), Dynamic::from_map(metadata));
            m
        },
    );
    engine.register_fn("distinct", || -> RhaiMap {
        let mut m = RhaiMap::new();
        m.insert("verdict".into(), Dynamic::from("distinct".to_string()));
        m
    });
    // Undecided: neither merge nor relate is safe. Counted and written to the
    // CSV as DEFER; a script's `refine` hook can settle it (e.g. by asking an
    // external model).
    engine.register_fn("defer", |conf: f64, reason: String| -> RhaiMap {
        let mut m = RhaiMap::new();
        m.insert("verdict".into(), Dynamic::from("defer".to_string()));
        m.insert("confidence".into(), Dynamic::from(conf));
        m.insert("reason".into(), Dynamic::from(reason));
        m
    });

    register_entry_type(&mut engine);
    crate::pipeline::script_file::register(&mut engine);

    // Lazy per-pair facts (`musiclib-pair-facts/1`, see `pipeline::pair_facts`):
    // `pair_facts_json(source, identifier)` → one JSON object, or
    // `pair_facts_json([[source, identifier] | #{source, identifier}, …])` → a
    // JSON array. `()` when this run has no facts source (e.g. in-memory DB).
    {
        let facts = facts.clone();
        engine.register_fn(
            "pair_facts_json",
            move |source: &str, identifier: &str| -> Dynamic {
                let Some(f) = &facts else {
                    return Dynamic::UNIT;
                };
                match f.facts(source, identifier) {
                    Ok(v) => Dynamic::from(v.to_string()),
                    Err(e) => {
                        warn!("pair_facts_json({source}, {identifier}): {e:#}");
                        Dynamic::UNIT
                    }
                }
            },
        );
    }
    {
        let facts = facts.clone();
        engine.register_fn("pair_facts_json", move |pairs: rhai::Array| -> Dynamic {
            let Some(f) = &facts else {
                return Dynamic::UNIT;
            };
            let mut out = Vec::with_capacity(pairs.len());
            for p in pairs {
                let key = if let Some(m) = p.clone().try_cast::<RhaiMap>() {
                    let get = |k: &str| {
                        m.get(k)
                            .and_then(|v| v.clone().try_cast::<ImmutableString>())
                    };
                    get("source").zip(get("identifier"))
                } else if let Some(a) = p.try_cast::<rhai::Array>() {
                    let get = |i: usize| {
                        a.get(i)
                            .and_then(|v| v.clone().try_cast::<ImmutableString>())
                    };
                    get(0).zip(get(1))
                } else {
                    None
                };
                let Some((s, i)) = key else {
                    warn!(
                        "pair_facts_json: expected [source, identifier] or #{{source, identifier}}"
                    );
                    return Dynamic::UNIT;
                };
                match f.facts(&s, &i) {
                    Ok(v) => out.push(v),
                    Err(e) => {
                        warn!("pair_facts_json({s}, {i}): {e:#}");
                        return Dynamic::UNIT;
                    }
                }
            }
            Dynamic::from(serde_json::Value::Array(out).to_string())
        });
    }

    // ── Low-level string primitives ───────────────────────────────────────────
    engine.register_fn("normalize", |s: String| -> String { normalize(&s) });
    engine.register_fn("jaccard", |a: String, b: String| -> f64 {
        token_jaccard(&a, &b)
    });
    engine.register_fn("levenshtein", |a: String, b: String| -> f64 {
        strsim::normalized_levenshtein(&a, &b)
    });
    engine.register_fn("jaro_winkler", |a: String, b: String| -> f64 {
        strsim::jaro_winkler(&a, &b)
    });
    engine.register_fn("str_sim", |a: String, b: String| -> f64 {
        strsim::normalized_levenshtein(&a, &b).max(token_jaccard(&a, &b))
    });
    engine.register_fn("join", |arr: Vec<Dynamic>, sep: String| -> String {
        arr.iter()
            .map(|d| d.to_string())
            .collect::<Vec<_>>()
            .join(&sep)
    });
    engine.register_fn(
        "any",
        |arr: Vec<Dynamic>, f: rhai::FnPtr| -> Result<bool, Box<rhai::EvalAltResult>> {
            Ok(arr.into_iter().any(|x| {
                f.call::<bool>(&Engine::new(), &AST::empty(), (x,))
                    .unwrap_or(false)
            }))
        },
    );
    engine.register_fn(
        "all",
        |arr: Vec<Dynamic>, f: rhai::FnPtr| -> Result<bool, Box<rhai::EvalAltResult>> {
            Ok(arr.into_iter().all(|x| {
                f.call::<bool>(&Engine::new(), &AST::empty(), (x,))
                    .unwrap_or(false)
            }))
        },
    );

    // HTTP primitive — used by the Rhai embed() function to call the embedding server.
    register_http_fns(&mut engine);

    // semantic_sim(a_entry_id, b_entry_id) → f64
    // Returns cosine similarity [0, 1] between two cached embeddings.
    // Returns 0.0 when either entry has no stored embedding or no usable
    // cache is configured.
    if let Some(slot) = semantic {
        engine.register_fn("semantic_sim", move |a: i64, b: i64| -> f64 {
            match &*slot.read().unwrap() {
                Some(cache) => cache.cosine_similarity(a, b).unwrap_or(0.0).max(0.0),
                None => 0.0,
            }
        });
    } else {
        engine.register_fn("semantic_sim", |_a: i64, _b: i64| -> f64 { 0.0 });
    }

    // relation_facts(a_entry_id, b_entry_id) → map of what the provider graph
    // already implies about the pair (see `KnownRelations::facts`). Empty
    // lists when this run has no relation snapshot.
    engine.register_fn("relation_facts", move |a: i64, b: i64| -> RhaiMap {
        match known.as_ref().and_then(|slot| slot.read().unwrap().clone()) {
            Some(k) => k.facts(a, b),
            None => KnownRelations::default().facts(a, b),
        }
    });

    // ── Regex primitives ──────────────────────────────────────────────────────
    // `compile_re(pattern)` — compile once, store in a variable, reuse in decide().
    // The three re_* functions are overloaded: pass either a pre-compiled Regex or
    // a pattern String (compiled on first use and cached for the engine lifetime).
    engine.register_type_with_name::<regex::Regex>("Regex");
    engine.register_fn(
        "compile_re",
        |pattern: String| -> Result<regex::Regex, Box<rhai::EvalAltResult>> {
            regex::Regex::new(&pattern).map_err(|e| {
                Box::new(rhai::EvalAltResult::ErrorRuntime(
                    format!("compile_re: bad pattern {pattern:?}: {e}").into(),
                    rhai::Position::NONE,
                ))
            })
        },
    );

    // Overloads that accept a pre-compiled Regex:
    engine.register_fn("re_is_match", |re: regex::Regex, text: String| -> bool {
        re.is_match(&text)
    });
    engine.register_fn(
        "re_replace_all",
        |re: regex::Regex, replacement: String, text: String| -> String {
            re.replace_all(&text, regex::NoExpand(replacement.as_str()))
                .into_owned()
        },
    );
    engine.register_fn(
        "re_captures_all",
        |re: regex::Regex, text: String| -> Vec<Dynamic> {
            re.captures_iter(&text)
                .map(|caps| {
                    let arr: Vec<Dynamic> = caps
                        .iter()
                        .map(|m| Dynamic::from(m.map_or("", |m| m.as_str()).to_string()))
                        .collect();
                    Dynamic::from(arr)
                })
                .collect()
        },
    );

    // Overloads that accept a pattern String (compiled lazily, cached per engine):
    {
        let c = regex_cache.clone();
        engine.register_fn(
            "re_is_match",
            move |pattern: String, text: String| -> bool {
                match get_or_compile(&c, &pattern) {
                    Ok(re) => re.is_match(&text),
                    Err(e) => {
                        warn!("re_is_match: bad pattern {pattern:?}: {e}");
                        false
                    }
                }
            },
        );
    }
    {
        let c = regex_cache.clone();
        engine.register_fn(
            "re_replace_all",
            move |pattern: String, replacement: String, text: String| -> String {
                match get_or_compile(&c, &pattern) {
                    Ok(re) => re
                        .replace_all(&text, regex::NoExpand(replacement.as_str()))
                        .into_owned(),
                    Err(e) => {
                        warn!("re_replace_all: bad pattern {pattern:?}: {e}");
                        text
                    }
                }
            },
        );
    }
    {
        let c = regex_cache;
        // Returns [[full_match, group1, group2, …], …]. Unmatched optional groups are "".
        engine.register_fn(
            "re_captures_all",
            move |pattern: String, text: String| -> Vec<Dynamic> {
                match get_or_compile(&c, &pattern) {
                    Err(e) => {
                        warn!("re_captures_all: bad pattern {pattern:?}: {e}");
                        vec![]
                    }
                    Ok(re) => re
                        .captures_iter(&text)
                        .map(|caps| {
                            let arr: Vec<Dynamic> = caps
                                .iter()
                                .map(|m| Dynamic::from(m.map_or("", |m| m.as_str()).to_string()))
                                .collect();
                            Dynamic::from(arr)
                        })
                        .collect(),
                }
            },
        );
    }

    // ── Generic HTTP + JSON primitives ────────────────────────────────────────
    // Deliberately opinion-free: Rust knows how to make an HTTP request and
    // convert JSON, nothing more. What gets called, why, with what evidence,
    // and how the answer changes a verdict is entirely script logic (e.g. a
    // script wiring up an external identity-review model) — see the
    // conversation this was designed in for why that split matters: policy
    // that "different people may disagree about" belongs in the editable
    // `.rhai` file, not compiled into this binary.
    {
        let client = http_client.clone();
        engine.register_fn("http_call", move |request: RhaiMap| -> RhaiMap {
            http_call_impl(client.as_ref(), request)
        });
    }
    engine.register_fn("env_var", |name: String| -> String {
        std::env::var(&name).unwrap_or_default()
    });
    // A text file next to the script (path relative to the script's
    // directory), e.g. prompt files a script sends verbatim.
    {
        let dir = script_dir.to_path_buf();
        engine.register_fn(
            "read_text",
            move |path: &str| -> Result<String, Box<rhai::EvalAltResult>> {
                let full = dir.join(path);
                std::fs::read_to_string(&full)
                    .map_err(|e| format!("read_text({}): {e}", full.display()).into())
            },
        );
    }
    // `<cache_dir>` (`app_dirs::cache_dir`), for script-owned caches.
    engine.register_fn("cache_dir", || -> String {
        crate::app_dirs::cache_dir().display().to_string()
    });
    // Percent-decoding; invalid UTF-8 leaves the input unchanged.
    engine.register_fn("url_decode", |s: &str| -> String {
        urlencoding::decode(s).map_or_else(|_| s.to_owned(), |d| d.into_owned())
    });
    // Script `print`/`debug` go to the log (and so through the progress
    // bars) instead of raw stdout.
    engine.on_print(|s| info!("{s}"));
    engine.on_debug(|s, _, pos| tracing::debug!("{s} ({pos})"));
    engine.register_fn("to_json", |value: Dynamic| -> String {
        serde_json::to_string(&dynamic_to_serde(&value)).unwrap_or_default()
    });
    engine.register_fn("parse_json", |text: String| -> Dynamic {
        match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(v) => serde_to_dynamic(&v),
            Err(e) => {
                warn!("parse_json: invalid JSON ({e}); returning unit");
                Dynamic::UNIT
            }
        }
    });

    engine
}

/// `http_call(request: Map) -> Map` implementation. `request` is
/// `#{method, url, headers?, body?, cache_key?}` (all strings; `headers` is a
/// string→string map); returns `#{status, body}` on completion or
/// `#{error: "..."}` (optionally alongside a `status` if one was received) on
/// failure — never panics or throws into the script, so a script can always
/// check `result.status`/`result` before deciding what to do.
///
/// Goes through the same `HttpClient` stack (`DomainScheduler` concurrency,
/// `HttpCache`) every other backend in this codebase uses; `cache_key`, if
/// given, is passed straight through to that cache layer, opaque to Rust —
/// the script decides what makes two calls "the same" (e.g. hashing whatever
/// evidence it put in the body).
///
/// `register_fn` closures are synchronous; this bridges into the async
/// `HttpClient` the same way `softmatch.rs`'s merge-cascade re-embed step
/// already does (`tokio::task::block_in_place` + `Handle::current().block_on`).
fn http_call_impl(client: Option<&Arc<dyn HttpClient>>, request: RhaiMap) -> RhaiMap {
    let mut out = RhaiMap::new();
    let err = |out: &mut RhaiMap, msg: String| {
        out.insert("error".into(), Dynamic::from(msg));
    };

    let Some(client) = client else {
        err(
            &mut out,
            "http_call: no HTTP client configured for this run".to_string(),
        );
        return out;
    };

    let get_str = |key: &str| -> Option<String> {
        request
            .get(key)
            .and_then(|v| v.clone().try_cast::<ImmutableString>())
            .map(|s| s.to_string())
    };

    let Some(method_str) = get_str("method") else {
        err(&mut out, "http_call: missing 'method'".to_string());
        return out;
    };
    let Some(url) = get_str("url") else {
        err(&mut out, "http_call: missing 'url'".to_string());
        return out;
    };
    let method = match method_str.parse::<Method>() {
        Ok(m) => m,
        Err(e) => {
            err(
                &mut out,
                format!("http_call: bad method {method_str:?}: {e}"),
            );
            return out;
        }
    };

    let mut headers = Vec::new();
    if let Some(h) = request
        .get("headers")
        .and_then(|v| v.clone().try_cast::<RhaiMap>())
    {
        for (k, v) in h.iter() {
            let name = match HeaderName::from_bytes(k.as_bytes()) {
                Ok(n) => n,
                Err(e) => {
                    err(&mut out, format!("http_call: bad header name {k:?}: {e}"));
                    return out;
                }
            };
            let val_str = v
                .clone()
                .try_cast::<ImmutableString>()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let value = match HeaderValue::from_str(&val_str) {
                Ok(v) => v,
                Err(e) => {
                    err(
                        &mut out,
                        format!("http_call: bad header value for {k:?}: {e}"),
                    );
                    return out;
                }
            };
            headers.push((name, value));
        }
    }

    let body = get_str("body").map(bytes::Bytes::from);
    let cache_key = get_str("cache_key");

    let req = HttpRequest {
        method,
        url,
        headers,
        body,
        cache_key,
        ..Default::default()
    };

    let result = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async {
            let resp = client
                .make_request(req, crate::http::text_body_extractor().into())
                .await?;
            let status = resp.status.as_u16();
            let body = resp.text().await?.to_string();
            Ok::<_, crate::http::Error>((status, body))
        })
    });

    match result {
        Ok((status, body)) => {
            out.insert("status".into(), Dynamic::from(status as i64));
            out.insert("body".into(), Dynamic::from(body));
        }
        Err(e) => {
            err(&mut out, format!("http_call: {e}"));
        }
    }

    out
}

/// A script's view of an [`EntryInfo`]: a Rhai custom type (`type_of` is
/// `"Entry"`) whose fields are converted to Rhai values only when a script reads
/// them (`a.durations`, or `a["durations"]` like the map it replaced). Sharing
/// the `Arc` makes passing entries to `decide` free; data a script needs beyond
/// these fields comes from `pair_facts_json(...)`, not from new fields here.
/// The second field is what the script's `prepare` hook returned for this
/// entry (`a.prepared`), `()` without one.
#[derive(Clone)]
pub struct ScriptEntry(pub Arc<EntryInfo>, pub Dynamic);

/// Field names readable on a script entry.
const ENTRY_FIELDS: [&str; 13] = [
    "entry_id",
    "entry_type",
    "title",
    "durations",
    "release_dates",
    "release_types",
    "primary_types",
    "sourced_aliases",
    "pairs",
    "aliases",
    "peer_ids",
    "track_positions",
    "child_ids",
];

fn strings(v: &[String]) -> Dynamic {
    Dynamic::from(v.iter().cloned().map(Dynamic::from).collect::<Vec<_>>())
}

fn ids(v: &[i64]) -> Dynamic {
    Dynamic::from(v.iter().copied().map(Dynamic::from).collect::<Vec<_>>())
}

/// One entry field as the Rhai value scripts see. `None` for unknown names.
fn entry_field(e: &EntryInfo, name: &str) -> Option<Dynamic> {
    let map = |pairs: Vec<(&str, Dynamic)>| -> Dynamic {
        let mut m = RhaiMap::new();
        for (k, v) in pairs {
            m.insert(k.into(), v);
        }
        Dynamic::from_map(m)
    };
    Some(match name {
        "entry_id" => Dynamic::from(e.entry_id),
        "entry_type" => Dynamic::from(e.entry_type.clone()),
        // A deterministic convenience for logging/diagnostics; verdict logic
        // should compare the full alias set instead (see pick_main_title).
        "title" => Dynamic::from(e.best_title.clone().unwrap_or_default()),
        // Multi-valued per-source attributes: an entry can carry several
        // legitimate values (e.g. MV-cut vs audio-cut durations).
        "durations" => ids(&e.durations),
        "release_dates" => strings(&e.release_dates),
        "release_types" => strings(&e.release_types),
        "primary_types" => strings(&e.primary_types),
        // [#{source, name}, …], clean sources first.
        "sourced_aliases" => Dynamic::from(
            e.sourced_aliases
                .iter()
                .map(|(src, name, _)| {
                    map(vec![
                        ("source", Dynamic::from(src.clone())),
                        ("name", Dynamic::from(name.clone())),
                    ])
                })
                .collect::<Vec<_>>(),
        ),
        // [#{source, identifier}, …]: raw canonical DB pairs.
        "pairs" => Dynamic::from(
            e.pairs
                .iter()
                .map(|(src, id)| {
                    map(vec![
                        ("source", Dynamic::from(src.clone())),
                        ("identifier", Dynamic::from(id.clone())),
                    ])
                })
                .collect::<Vec<_>>(),
        ),
        "aliases" => strings(&e.aliases),
        // Credited-artist entry ids for tracks/releases; credited-item entry
        // ids for artists. Opaque integers, for set-overlap checks.
        "peer_ids" => ids(&e.peer_entry_ids),
        // [#{release_id, disc_no, track_no}, …]; disc_no/track_no () when unknown.
        "track_positions" => Dynamic::from(
            e.track_positions
                .iter()
                .map(|(r, d, t)| {
                    map(vec![
                        ("release_id", Dynamic::from(*r)),
                        (
                            "disc_no",
                            d.map_or(Dynamic::UNIT, |x| Dynamic::from(x as i64)),
                        ),
                        (
                            "track_no",
                            t.map_or(Dynamic::UNIT, |x| Dynamic::from(x as i64)),
                        ),
                    ])
                })
                .collect::<Vec<_>>(),
        ),
        "child_ids" => ids(&e.child_entry_ids),
        _ => return None,
    })
}

fn register_entry_type(engine: &mut Engine) {
    engine.register_type_with_name::<ScriptEntry>("Entry");
    for name in ENTRY_FIELDS {
        engine.register_get(name, move |e: &mut ScriptEntry| -> Dynamic {
            entry_field(&e.0, name).unwrap_or(Dynamic::UNIT)
        });
    }
    engine.register_get("prepared", |e: &mut ScriptEntry| -> Dynamic { e.1.clone() });
    engine.register_indexer_get(|e: &mut ScriptEntry, key: ImmutableString| -> Dynamic {
        if key == "prepared" {
            return e.1.clone();
        }
        entry_field(&e.0, &key).unwrap_or(Dynamic::UNIT)
    });
}

fn script_entry(ctx: &ScriptCtx, e: &Arc<EntryInfo>) -> Dynamic {
    let prepared = ctx
        .prepared_for(e)
        .read()
        .unwrap()
        .get(&e.entry_id)
        .cloned()
        .unwrap_or(Dynamic::UNIT);
    Dynamic::from(ScriptEntry(Arc::clone(e), prepared))
}

/// Entries per `prepare(ctx, entries)` call: large, so a script that batches
/// model work (the learned matcher encodes all new texts at once) gets big batches.
const PREPARE_BATCH: usize = 2048;

/// Run the script's optional `prepare(ctx, entries) -> array` hook over every
/// entry not yet prepared, in batches, and keep each entry's value for
/// `a.prepared` in later `decide` calls. Entries are immutable for the run,
/// so the values never go stale. A missing hook is a no-op; a failing batch
/// leaves its entries unprepared (scripts fall back to their unprepared path).
fn prepare_entries(
    ctx: &ScriptCtx,
    entries: &[&Arc<EntryInfo>],
    progress: Option<&dyn ImportProgress>,
) {
    let todo: Vec<&Arc<EntryInfo>> = {
        let mut seen = HashSet::new();
        entries
            .iter()
            .copied()
            .filter(|e| {
                !ctx.prepared_for(e)
                    .read()
                    .unwrap()
                    .contains_key(&e.entry_id)
                    && seen.insert((e.entry_id, e.members.is_empty()))
            })
            .collect()
    };
    if todo.is_empty() {
        return;
    }
    let started = Instant::now();
    let mut prepared = 0usize;
    for (i, chunk) in todo.chunks(PREPARE_BATCH).enumerate() {
        report(
            progress,
            ImportPhase::Preparing {
                done: i * PREPARE_BATCH,
                total: todo.len(),
            },
        );
        let batch: rhai::Array = chunk
            .iter()
            .map(|e| Dynamic::from(ScriptEntry(Arc::clone(e), Dynamic::UNIT)))
            .collect();
        let result = run_blocking(|| {
            ctx.engine.call_fn_with_options::<Dynamic>(
                rhai::CallFnOptions::new().eval_ast(false),
                &mut ctx.base_scope.clone(),
                &ctx.ast,
                "prepare",
                (ctx.call_ctx(), batch),
            )
        });
        match result {
            Err(e) if matches!(*e, rhai::EvalAltResult::ErrorFunctionNotFound(..)) => return,
            Err(e) => warn!("prepare() error for {} entries: {e}", chunk.len()),
            Ok(v) => match v.try_cast::<rhai::Array>() {
                Some(values) if values.len() == chunk.len() => {
                    for (e, v) in chunk.iter().zip(values) {
                        ctx.prepared_for(e).write().unwrap().insert(e.entry_id, v);
                    }
                    prepared += chunk.len();
                }
                _ => warn!(
                    "prepare() must return one value per entry ({} given)",
                    chunk.len()
                ),
            },
        }
    }
    info!("Prepared {prepared} entries in {:.2?}", started.elapsed());
}

/// Pairs per unit of work handed to a scoring thread (`decide`).
const SCORE_CHUNK: usize = 256;

/// Pairs per chunk handed to `decide_batch(ctx, pairs)` when the script
/// defines it: large enough that the ~2–5% surviving Stage-2 candidates
/// saturate batched GPU cross-encoder inference.
const BATCH_SCORE_CHUNK: usize = 4096;

/// The script's `decide` (or `decide_batch`) verdict for every pair, computed
/// concurrently (Rhai is built with `sync`: one engine and AST shared, a scope
/// per call). Refinement, DB writes and CSV rows happen after.
fn script_verdicts<T>(
    ctx: &ScriptCtx,
    pairs: &[(Arc<EntryInfo>, Arc<EntryInfo>, T)],
) -> Vec<anyhow::Result<Scored>>
where
    T: Sync,
{
    let started = Instant::now();
    let has_batch = ctx.ast.iter_functions().any(|f| f.name == "decide_batch");
    // At least two, also under a CPU quota: a batch waits for the GPU, and
    // another thread can work on the next one meanwhile.
    let avail = std::thread::available_parallelism().map_or(2, |n| n.get().max(2));
    let (threads, chunk_size) = if has_batch {
        (avail, BATCH_SCORE_CHUNK)
    } else {
        (avail, SCORE_CHUNK)
    };
    let next = AtomicUsize::new(0);
    let done_pairs = AtomicUsize::new(0);
    let last_log = std::sync::Mutex::new(Instant::now());
    let total_pairs = pairs.len();
    let mut chunks: Vec<(usize, Vec<anyhow::Result<Scored>>)> = run_blocking(|| {
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    let next = &next;
                    let done_pairs = &done_pairs;
                    let last_log = &last_log;
                    std::thread::Builder::new()
                        .name("softmatch-score".into())
                        .spawn_scoped(scope, move || {
                            let mut done = Vec::new();
                            loop {
                                let start = next.fetch_add(chunk_size, Ordering::Relaxed);
                                let Some(chunk) =
                                    pairs.get(start..(start + chunk_size).min(pairs.len()))
                                else {
                                    break;
                                };
                                if chunk.is_empty() {
                                    break;
                                }
                                let scored = if has_batch {
                                    call_script_batch(ctx, chunk)
                                } else {
                                    chunk
                                        .iter()
                                        .map(|(a, b, _)| call_script(ctx, a, b))
                                        .collect()
                                };
                                let completed =
                                    done_pairs.fetch_add(chunk.len(), Ordering::Relaxed)
                                        + chunk.len();
                                if total_pairs >= 50_000
                                    && let Ok(mut guard) = last_log.try_lock()
                                    && guard.elapsed().as_secs() >= 15
                                {
                                    *guard = Instant::now();
                                    let secs = started.elapsed().as_secs_f64().max(1e-6);
                                    let rate = completed as f64 / secs;
                                    let eta = (total_pairs.saturating_sub(completed)) as f64
                                        / rate.max(1e-6);
                                    info!(
                                        "Scoring progress: {completed}/{total_pairs} ({:.1}%, {:.0} pairs/s, ETA {:.0}s)",
                                        100.0 * completed as f64 / total_pairs as f64,
                                        rate,
                                        eta
                                    );
                                }
                                done.push((start, scored));
                            }
                            done
                        })
                        .expect("spawning a scoring thread")
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|w| w.join().expect("scoring thread panicked"))
                .collect()
        })
    });
    chunks.sort_by_key(|(start, _)| *start);
    info!(
        "Scripted {} pair(s) on {threads} thread(s){} in {:.2?}",
        pairs.len(),
        if has_batch { " (batched)" } else { "" },
        started.elapsed()
    );
    chunks.into_iter().flat_map(|(_, v)| v).collect()
}

fn call_script_batch<T>(
    ctx: &ScriptCtx,
    chunk: &[(Arc<EntryInfo>, Arc<EntryInfo>, T)],
) -> Vec<anyhow::Result<Scored>> {
    let items: rhai::Array = chunk
        .iter()
        .map(|(a, b, _)| Dynamic::from(vec![script_entry(ctx, a), script_entry(ctx, b)]))
        .collect();
    let mut scope = ctx.base_scope.clone();
    match ctx.engine.call_fn_with_options::<Dynamic>(
        rhai::CallFnOptions::new().eval_ast(false),
        &mut scope,
        &ctx.ast,
        "decide_batch",
        (ctx.call_ctx(), items),
    ) {
        Ok(val) => match val.try_cast::<rhai::Array>() {
            Some(values) if values.len() == chunk.len() => values
                .into_iter()
                .map(|v| Ok(scored_from_dynamic(v)))
                .collect(),
            _ => {
                warn!(
                    "Rhai decide_batch() must return one verdict per pair ({} given); falling back to decide()",
                    chunk.len()
                );
                chunk
                    .iter()
                    .map(|(a, b, _)| call_script(ctx, a, b))
                    .collect()
            }
        },
        Err(e) => {
            warn!(
                "Rhai decide_batch() error for {} pair(s): {e}; falling back to decide()",
                chunk.len()
            );
            chunk
                .iter()
                .map(|(a, b, _)| call_script(ctx, a, b))
                .collect()
        }
    }
}

/// Convert a Rhai `Dynamic` to a `serde_json::Value`, for turning a script's
/// dedup-v2 relation metadata map (flat string/number/bool fields, plus
/// nested arrays/maps if a script ever needs them) into JSON for the
/// `entry_relation.extra` column. Not exhaustive — falls back to `Null` for
/// types metadata maps aren't expected to carry (closures, blobs, etc.).
fn rhai_dynamic_to_json(d: &Dynamic) -> serde_json::Value {
    if d.is_unit() {
        return serde_json::Value::Null;
    }
    if let Some(b) = d.clone().try_cast::<bool>() {
        return serde_json::Value::Bool(b);
    }
    if let Some(i) = d.clone().try_cast::<i64>() {
        return serde_json::Value::Number(i.into());
    }
    if let Some(f) = d.clone().try_cast::<f64>() {
        return serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null);
    }
    if let Some(s) = d.clone().try_cast::<ImmutableString>() {
        return serde_json::Value::String(s.to_string());
    }
    if let Some(arr) = d.clone().try_cast::<rhai::Array>() {
        return serde_json::Value::Array(arr.iter().map(rhai_dynamic_to_json).collect());
    }
    if let Some(map) = d.clone().try_cast::<RhaiMap>() {
        return serde_json::Value::Object(
            map.iter()
                .map(|(k, v)| (k.to_string(), rhai_dynamic_to_json(v)))
                .collect(),
        );
    }
    serde_json::Value::Null
}

fn call_script(ctx: &ScriptCtx, a: &Arc<EntryInfo>, b: &Arc<EntryInfo>) -> anyhow::Result<Scored> {
    let mut scope = ctx.base_scope.clone();
    let a_dyn = script_entry(ctx, a);
    let b_dyn = script_entry(ctx, b);

    let result: Dynamic = ctx
        .engine
        .call_fn(
            &mut scope,
            &ctx.ast,
            "decide",
            (ctx.call_ctx(), a_dyn, b_dyn),
        )
        .unwrap_or_else(|e| {
            warn!("Rhai decide() error: {e}");
            Dynamic::from_map(RhaiMap::new())
        });
    Ok(scored_from_dynamic(result))
}

/// A verdict map (`merge(...)`, `relate(...)`, …, optionally with `origin` /
/// `model_version` fields) as a `Scored`. Anything that isn't one is DISTINCT.
fn scored_from_dynamic(result: Dynamic) -> Scored {
    let Some(map) = result.try_cast::<RhaiMap>() else {
        return Scored {
            verdict: Verdict::Distinct,
            origin: "heuristic".to_owned(),
            model_version: None,
            map: RhaiMap::new(),
        };
    };

    let rhai_str = |key: &str| -> Option<String> {
        map.get(key)
            .and_then(|v| v.clone().try_cast::<ImmutableString>())
            .map(|s| s.to_string())
    };
    let rhai_f64 = |key: &str| -> f64 {
        map.get(key)
            .and_then(|v| v.clone().try_cast::<f64>())
            .unwrap_or(0.0)
    };

    let verdict = match rhai_str("verdict").as_deref() {
        Some("merge") => Verdict::Merge {
            confidence: rhai_f64("confidence"),
            reason: rhai_str("reason").unwrap_or_default(),
        },
        Some("relate") => Verdict::Relate {
            kind: rhai_str("kind").unwrap_or_else(|| "variant".to_string()),
            confidence: rhai_f64("confidence"),
            reason: rhai_str("reason").unwrap_or_default(),
            metadata: map.get("metadata").map(rhai_dynamic_to_json),
        },
        Some("defer") => Verdict::Defer {
            confidence: rhai_f64("confidence"),
            reason: rhai_str("reason").unwrap_or_default(),
        },
        _ => Verdict::Distinct,
    };
    Scored {
        verdict,
        origin: rhai_str("origin").unwrap_or_else(|| "heuristic".to_owned()),
        model_version: rhai_str("model_version"),
        map,
    }
}

/// Pairs per `refine(ctx, items)` call. One call is one blocking script run,
/// so a script that fans work out (e.g. concurrent API calls) gets a whole
/// chunk at once.
const REFINE_CHUNK: usize = 256;

/// Identity clusters as one run grows them: the stored soft identity
/// (`canon`) plus the merges this run's verdicts have made so far.
struct RunIdentity<'a> {
    canon: &'a dyn Fn(i64) -> i64,
    merged: HashMap<i64, i64>,
}

impl RunIdentity<'_> {
    fn find(&self, id: i64) -> i64 {
        let mut id = (self.canon)(id);
        while let Some(&next) = self.merged.get(&id) {
            id = next;
        }
        id
    }

    fn union(&mut self, a: i64, b: i64) {
        let (a, b) = (self.find(a), self.find(b));
        if a != b {
            self.merged.insert(a.max(b), a.min(b));
        }
    }

    fn key(&self, a: i64, b: i64) -> (i64, i64) {
        candidate_pair(self.find(a), self.find(b))
    }
}

/// The cannot-links between a run's identity clusters, kept up to date as the
/// run joins them.
struct ClusterBlocks(HashMap<i64, HashSet<i64>>);

impl ClusterBlocks {
    fn new(identity: &SoftIdentityProjection) -> Self {
        let mut apart: HashMap<i64, HashSet<i64>> = HashMap::new();
        for &(a, b) in identity.cannot_pairs() {
            apart.entry(a).or_default().insert(b);
            apart.entry(b).or_default().insert(a);
        }
        Self(apart)
    }

    fn between(&self, a: i64, b: i64) -> bool {
        self.0.get(&a).is_some_and(|others| others.contains(&b))
    }

    /// Cluster `gone` became part of `root`.
    fn join(&mut self, root: i64, gone: i64) {
        for other in self.0.remove(&gone).unwrap_or_default() {
            if let Some(back) = self.0.get_mut(&other) {
                back.remove(&gone);
                back.insert(root);
            }
            self.0.entry(root).or_default().insert(other);
        }
    }
}

/// Run the script's optional `refine(ctx, items) -> array` hook over every
/// non-DISTINCT verdict, in chunks. Each item is `#{a, b, verdict}`; the
/// script returns one verdict map per item (`item.verdict`, or `()`, keeps
/// it). This is where slow work belongs (network calls), since `decide` runs
/// on every core at once. A chunk that errors or returns the wrong number of
/// values keeps its verdicts.
///
/// DEFER pairs are the ones a script pays to settle (Jev), so they're asked
/// about identity clusters, not entries (`docs/plan-two-pass-softmatch.md`):
/// after the run's MERGE verdicts, strongest first, a chunk at a time. A pair
/// whose sides a merge has made one identity is not asked, and neither is a
/// pair between two clusters already asked about; both stay DEFER and get no
/// CSV row. `canon` maps an entry to its stored identity component.
fn refine_verdicts<T>(
    ctx: &ScriptCtx,
    pairs: &[(Arc<EntryInfo>, Arc<EntryInfo>, T)],
    verdicts: &mut [anyhow::Result<Scored>],
    canon: &dyn Fn(i64) -> i64,
    progress: Option<&dyn ImportProgress>,
) {
    refine_verdicts_in(ctx, pairs, verdicts, canon, progress, REFINE_CHUNK);
}

fn refine_verdicts_in<T>(
    ctx: &ScriptCtx,
    pairs: &[(Arc<EntryInfo>, Arc<EntryInfo>, T)],
    verdicts: &mut [anyhow::Result<Scored>],
    canon: &dyn Fn(i64) -> i64,
    progress: Option<&dyn ImportProgress>,
    chunk_size: usize,
) {
    if !ctx.ast.iter_functions().any(|f| f.name == "refine") {
        return;
    }
    let ids = |i: usize| (pairs[i].0.entry_id, pairs[i].1.entry_id);
    let mut identity = RunIdentity {
        canon,
        merged: HashMap::new(),
    };
    let mut settled = Vec::new();
    let mut deferred = Vec::new();
    for (i, verdict) in verdicts.iter().enumerate() {
        match verdict.as_ref().map(|s| &s.verdict) {
            Ok(Verdict::Distinct) | Err(_) => {}
            Ok(Verdict::Defer { confidence, .. }) => deferred.push((i, *confidence)),
            Ok(Verdict::Merge { .. }) => {
                let (a, b) = ids(i);
                identity.union(a, b);
                settled.push(i);
            }
            Ok(Verdict::Relate { .. }) => settled.push(i),
        }
    }
    let total = settled.len() + deferred.len();
    if total == 0 {
        return;
    }
    deferred.sort_by(|x, y| y.1.total_cmp(&x.1));

    let started = Instant::now();
    let mut changed: BTreeMap<(String, &'static str), usize> = BTreeMap::new();
    let mut done = 0;
    for chunk in settled.chunks(chunk_size) {
        report(progress, ImportPhase::Refining { done, total });
        refine_chunk(ctx, pairs, verdicts, chunk, &mut changed);
        done += chunk.len();
    }

    let mut asked: Vec<usize> = Vec::new();
    let (mut same_identity, mut repeated) = (0usize, 0usize);
    let mut rest = deferred.into_iter().map(|(i, _)| i);
    loop {
        let asked_keys: HashSet<(i64, i64)> = asked
            .iter()
            .map(|&i| {
                let (a, b) = ids(i);
                identity.key(a, b)
            })
            .collect();
        let before = done;
        let mut chunk = Vec::new();
        let mut chunk_keys = HashSet::new();
        while chunk.len() < chunk_size
            && let Some(i) = rest.next()
        {
            done += 1;
            let (a, b) = ids(i);
            let key = identity.key(a, b);
            if key.0 == key.1 {
                same_identity += 1;
            } else if asked_keys.contains(&key) || !chunk_keys.insert(key) {
                repeated += 1;
            } else {
                chunk.push(i);
            }
        }
        if chunk.is_empty() {
            break;
        }
        report(
            progress,
            ImportPhase::Refining {
                done: before,
                total,
            },
        );
        refine_chunk(ctx, pairs, verdicts, &chunk, &mut changed);
        for &i in &chunk {
            if let Ok(Scored {
                verdict: Verdict::Merge { .. },
                ..
            }) = &verdicts[i]
            {
                let (a, b) = ids(i);
                identity.union(a, b);
            }
        }
        asked.extend(chunk);
    }

    let summary: Vec<String> = changed
        .iter()
        .map(|((origin, verdict), n)| format!("{n} {verdict} [{origin}]"))
        .collect();
    info!(
        "Refined {} pair(s) in {:.2?}; deferred pair(s): {} asked, {same_identity} already one \
         identity, {repeated} between clusters already asked; changed: {}",
        settled.len() + asked.len(),
        started.elapsed(),
        asked.len(),
        if summary.is_empty() {
            "none".to_owned()
        } else {
            summary.join(", ")
        }
    );
}

/// One `refine(ctx, items)` call over the verdicts at `chunk`.
fn refine_chunk<T>(
    ctx: &ScriptCtx,
    pairs: &[(Arc<EntryInfo>, Arc<EntryInfo>, T)],
    verdicts: &mut [anyhow::Result<Scored>],
    chunk: &[usize],
    changed: &mut BTreeMap<(String, &'static str), usize>,
) {
    let items: rhai::Array = chunk
        .iter()
        .map(|&i| {
            let (a, b, _) = &pairs[i];
            let Ok(scored) = &verdicts[i] else {
                unreachable!("only Ok verdicts are refined")
            };
            let mut item = RhaiMap::new();
            item.insert("a".into(), script_entry(ctx, a));
            item.insert("b".into(), script_entry(ctx, b));
            item.insert("verdict".into(), Dynamic::from_map(scored.map.clone()));
            Dynamic::from_map(item)
        })
        .collect();
    let result = run_blocking(|| {
        ctx.engine.call_fn_with_options::<Dynamic>(
            rhai::CallFnOptions::new().eval_ast(false),
            &mut ctx.base_scope.clone(),
            &ctx.ast,
            "refine",
            (ctx.call_ctx(), items),
        )
    });
    let values = match result.map(|v| v.try_cast::<rhai::Array>()) {
        Ok(Some(values)) if values.len() == chunk.len() => values,
        Ok(_) => {
            warn!(
                "refine() must return one verdict per item ({} given); keeping them",
                chunk.len()
            );
            return;
        }
        Err(e) => {
            warn!(
                "refine() error for {} pair(s), keeping them: {e}",
                chunk.len()
            );
            return;
        }
    };
    for (&i, value) in chunk.iter().zip(values) {
        if value.is_unit() {
            continue;
        }
        let refined = scored_from_dynamic(value);
        let Ok(before) = &verdicts[i] else { continue };
        if verdict_name(&refined.verdict) != verdict_name(&before.verdict)
            || refined.origin != before.origin
        {
            *changed
                .entry((refined.origin.clone(), verdict_name(&refined.verdict)))
                .or_default() += 1;
        }
        verdicts[i] = Ok(refined);
    }
}

fn verdict_name(v: &Verdict) -> &'static str {
    match v {
        Verdict::Merge { .. } => "MERGE",
        Verdict::Relate { .. } => "RELATE",
        Verdict::Defer { .. } => "DEFER",
        Verdict::Distinct => "DISTINCT",
    }
}

// ── Candidate blocking ────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Default)]
struct ChannelMask(u16);

impl ChannelMask {
    const CHANNELS: [(&'static str, u16); 8] = [
        ("exact_name", 1 << 0),
        ("token", 1 << 1),
        ("char_ngram", 1 << 2),
        ("duration_credit", 1 << 3),
        ("tracklist", 1 << 4),
        ("tracklist_overlap", 1 << 5),
        ("semantic_ann", 1 << 6),
        ("album", 1 << 7),
    ];

    fn insert(&mut self, channel: &'static str) {
        let bit = Self::CHANNELS
            .iter()
            .find_map(|(name, bit)| (*name == channel).then_some(*bit))
            .expect("registered candidate channel");
        self.0 |= bit;
    }

    #[cfg(test)]
    fn contains(&self, channel: &str) -> bool {
        Self::CHANNELS
            .iter()
            .any(|(name, bit)| *name == channel && self.0 & bit != 0)
    }

    fn csv(self) -> String {
        Self::CHANNELS
            .iter()
            .filter_map(|(name, bit)| (self.0 & bit != 0).then_some(*name))
            .collect::<Vec<_>>()
            .join(";")
    }
}

type CandidateChannels = HashMap<(i64, i64), ChannelMask>;

/// Every provider's soft-dedup exclusions (see
/// `FetchProvider::soft_match_exclusions`).
fn soft_match_exclusions(providers: &[Arc<dyn FetchProvider>]) -> Vec<(String, String)> {
    let exclusions: Vec<(String, String)> = providers
        .iter()
        .flat_map(|provider| provider.soft_match_exclusions())
        .collect();
    if !exclusions.is_empty() {
        let names: Vec<String> = exclusions
            .iter()
            .map(|(source, prefix)| format!("{source}:{prefix}"))
            .collect();
        info!("Soft-dedup skips entries under {}", names.join(", "));
    }
    exclusions
}

/// Whether `entry` has a source under one of `exclusions`.
fn is_excluded(entry: &EntryInfo, exclusions: &[(String, String)]) -> bool {
    entry.pairs.iter().any(|(source, identifier)| {
        exclusions
            .iter()
            .any(|(excluded, prefix)| source == excluded && identifier.starts_with(prefix.as_str()))
    })
}

fn candidate_pair(a: i64, b: i64) -> (i64, i64) {
    (a.min(b), a.max(b))
}

fn add_candidate(
    output: &mut CandidateChannels,
    a: i64,
    b: i64,
    channel: &'static str,
    focus: Option<&HashSet<i64>>,
) {
    if a == b || focus.is_some_and(|ids| !ids.contains(&a) && !ids.contains(&b)) {
        return;
    }
    output
        .entry(candidate_pair(a, b))
        .or_default()
        .insert(channel);
}

pub(crate) fn compact_normalized(value: &str) -> String {
    normalize(value).replace(' ', "")
}

fn char_trigrams(value: &str) -> BTreeSet<String> {
    let chars: Vec<char> = compact_normalized(value).chars().collect();
    if chars.is_empty() {
        return BTreeSet::new();
    }
    if chars.len() <= 3 {
        return [chars.into_iter().collect()].into_iter().collect();
    }
    (0..=chars.len() - 3)
        .map(|index| chars[index..index + 3].iter().collect())
        .collect()
}

/// How much larger than `candidate_max_block` a block of equal names may be:
/// a popular song has over a hundred entries, and equal names are never the
/// noise the cap is for.
pub(crate) const EXACT_NAME_BLOCKS: usize = 4;

/// The five-second blocks of an artist with hundreds of songs outgrow the cap
/// and are dropped whole, and a title in another script (命題 / Meidai) has no
/// other channel. One-second blocks stay small enough for those artists too:
/// two tracks share one when their lengths differ by up to a second.
pub(crate) fn duration_seconds(duration_ms: i64) -> [i64; 2] {
    let second = duration_ms / 1_000;
    [second, second + 1]
}

fn emit_blocks<K: Eq + std::hash::Hash>(
    postings: HashMap<K, Vec<i64>>,
    channel: &'static str,
    max_block: usize,
    focus: Option<&HashSet<i64>>,
    output: &mut CandidateChannels,
) {
    for members in postings.into_values() {
        let members = dedup_sorted(members);
        if !(2..=max_block).contains(&members.len()) {
            continue;
        }
        for (index, &left) in members.iter().enumerate() {
            for &right in &members[index + 1..] {
                add_candidate(output, left, right, channel, focus);
            }
        }
    }
}

/// Bounded, entry-level lexical and structural retrieval. Every posting is
/// capped before pair expansion, and fuzzy trigrams retain only `ngram_k`
/// neighbors per entry. Channels are unioned instead of competing for one
/// global top-k, preserving complementary recall without an all-pairs scan.
fn generate_bounded_candidates(
    entries: &HashMap<i64, EntryInfo>,
    focus: Option<&HashSet<i64>>,
    max_block: usize,
    ngram_k: usize,
) -> CandidateChannels {
    let mut exact: HashMap<(String, String), Vec<i64>> = HashMap::new();
    let mut tokens: HashMap<(String, String), Vec<i64>> = HashMap::new();
    let mut grams: HashMap<(String, String), Vec<i64>> = HashMap::new();
    let mut duration_credit: HashMap<(i64, i64), Vec<i64>> = HashMap::new();
    let mut second_credit: HashMap<(i64, i64), Vec<i64>> = HashMap::new();
    let mut tracklists: HashMap<Vec<i64>, Vec<i64>> = HashMap::new();
    let mut tracks: HashMap<i64, Vec<i64>> = HashMap::new();

    for entry in entries.values() {
        if entry.entry_type == "unknown" {
            continue;
        }
        for alias in &entry.aliases {
            let normalized = normalize(alias);
            let compact = normalized.replace(' ', "");
            if compact.chars().count() >= 2 {
                exact
                    .entry((entry.entry_type.clone(), compact))
                    .or_default()
                    .push(entry.entry_id);
            }
            for token in normalized
                .split_whitespace()
                .filter(|token| token.chars().count() > 1)
            {
                tokens
                    .entry((entry.entry_type.clone(), token.to_string()))
                    .or_default()
                    .push(entry.entry_id);
            }
            for gram in char_trigrams(alias) {
                grams
                    .entry((entry.entry_type.clone(), gram))
                    .or_default()
                    .push(entry.entry_id);
            }
        }
        if entry.entry_type == "track" {
            for &peer in &entry.peer_entry_ids {
                for &duration in &entry.durations {
                    let bucket = duration / 5_000;
                    for nearby in [bucket - 1, bucket, bucket + 1] {
                        duration_credit
                            .entry((peer, nearby))
                            .or_default()
                            .push(entry.entry_id);
                    }
                    for second in duration_seconds(duration) {
                        second_credit
                            .entry((peer, second))
                            .or_default()
                            .push(entry.entry_id);
                    }
                }
            }
        }
        if entry.entry_type == "release" && !entry.child_entry_ids.is_empty() {
            let fingerprint = dedup_sorted(entry.child_entry_ids.clone());
            tracklists
                .entry(fingerprint.clone())
                .or_default()
                .push(entry.entry_id);
            for child in fingerprint {
                tracks.entry(child).or_default().push(entry.entry_id);
            }
        }
    }

    let mut output = CandidateChannels::new();
    emit_blocks(
        exact,
        "exact_name",
        max_block * EXACT_NAME_BLOCKS,
        focus,
        &mut output,
    );
    emit_blocks(tokens, "token", max_block, focus, &mut output);
    emit_blocks(
        duration_credit,
        "duration_credit",
        max_block,
        focus,
        &mut output,
    );
    emit_blocks(
        second_credit,
        "duration_credit",
        max_block * EXACT_NAME_BLOCKS,
        focus,
        &mut output,
    );
    emit_blocks(tracklists, "tracklist", max_block, focus, &mut output);

    let mut gram_overlap: HashMap<i64, HashMap<i64, usize>> = HashMap::new();
    for members in grams.into_values() {
        let members = dedup_sorted(members);
        if !(2..=max_block).contains(&members.len()) {
            continue;
        }
        for (index, &left) in members.iter().enumerate() {
            for &right in &members[index + 1..] {
                *gram_overlap
                    .entry(left)
                    .or_default()
                    .entry(right)
                    .or_default() += 1;
                *gram_overlap
                    .entry(right)
                    .or_default()
                    .entry(left)
                    .or_default() += 1;
            }
        }
    }
    for (left, neighbors) in gram_overlap {
        let mut ranked: Vec<(usize, i64)> = neighbors.into_iter().map(|(id, n)| (n, id)).collect();
        ranked.sort_unstable_by(|a, b| b.cmp(a));
        for (shared, right) in ranked.into_iter().take(ngram_k) {
            if shared >= 2 {
                add_candidate(&mut output, left, right, "char_ngram", focus);
            }
        }
    }

    let mut track_overlap: HashMap<(i64, i64), usize> = HashMap::new();
    for members in tracks.into_values() {
        let members = dedup_sorted(members);
        if !(2..=max_block).contains(&members.len()) {
            continue;
        }
        for (index, &left) in members.iter().enumerate() {
            for &right in &members[index + 1..] {
                *track_overlap
                    .entry(candidate_pair(left, right))
                    .or_default() += 1;
            }
        }
    }
    for ((left, right), shared) in track_overlap {
        if shared < 2 {
            continue;
        }
        let a: HashSet<i64> = entries[&left].child_entry_ids.iter().copied().collect();
        let b: HashSet<i64> = entries[&right].child_entry_ids.iter().copied().collect();
        let union = a.union(&b).count();
        if union > 0 && shared as f64 / union as f64 >= 0.18 {
            add_candidate(&mut output, left, right, "tracklist_overlap", focus);
        }
    }
    output
}

/// Semantic blocking for a single entry: walk up to `max_pages` KNN pages and
/// return all candidate pairs not yet in `already`. Pairs with entries absent
/// from `all_entries` (merge losers) are skipped. Because vec0 returns neighbours
/// sorted by ascending L2 distance, the first neighbour that exceeds the
/// threshold terminates the walk for all subsequent pages too.
trait SemanticKnn {
    fn semantic_knn(
        &self,
        entry_id: i64,
        k: usize,
        entry_type: &str,
    ) -> anyhow::Result<Vec<(i64, f64)>>;
}

impl SemanticKnn for EmbeddingCache {
    fn semantic_knn(
        &self,
        entry_id: i64,
        k: usize,
        entry_type: &str,
    ) -> anyhow::Result<Vec<(i64, f64)>> {
        self.knn(entry_id, k, entry_type)
    }
}

impl SemanticKnn for EmbeddingKnn {
    fn semantic_knn(
        &self,
        entry_id: i64,
        k: usize,
        entry_type: &str,
    ) -> anyhow::Result<Vec<(i64, f64)>> {
        Ok(self.knn(entry_id, k, entry_type))
    }
}

fn generate_semantic_candidates_for_entry(
    entry: &EntryInfo,
    all_entries: &HashMap<i64, EntryInfo>,
    search: &impl SemanticKnn,
    base_k: usize,
    sim_threshold: f64,
    max_pages: usize,
    already: &mut HashSet<(i64, i64)>,
    channels: &mut CandidateChannels,
) -> Vec<(i64, i64)> {
    if entry.best_title.is_none() || entry.entry_type == "unknown" {
        return vec![];
    }
    // For unit vectors: L2² = 2(1 − cos_sim), so L2 = √(2(1 − cos_sim)).
    let l2_threshold = (2.0 * (1.0 - sim_threshold)).sqrt();
    let page_k = base_k;
    let mut pairs = Vec::new();

    for page in 0..max_pages.max(1) {
        let want = (page + 1) * page_k;
        let neighbors = match search.semantic_knn(entry.entry_id, want, &entry.entry_type) {
            Ok(neighbors) => neighbors,
            Err(error) => {
                warn!("semantic KNN failed for entry {}: {error}", entry.entry_id);
                break;
            }
        };
        let mut exhausted = false;
        for (neighbor_id, dist) in neighbors.into_iter().skip(page * page_k) {
            if dist > l2_threshold {
                exhausted = true;
                break;
            }
            if !all_entries.contains_key(&neighbor_id) {
                continue; // already merged away
            }
            let a = entry.entry_id.min(neighbor_id);
            let b = entry.entry_id.max(neighbor_id);
            channels.entry((a, b)).or_default().insert("semantic_ann");
            if already.insert((a, b)) {
                pairs.push((a, b));
            }
        }
        if exhausted {
            break; // all further pages are strictly farther
        }
    }
    pairs
}

// ── Barrier veto check ────────────────────────────────────────────────────────

fn barrier_blocks(
    pairs_a: &[Pair],
    pairs_b: &[Pair],
    barrier: &HashMap<Pair, crate::pipeline::dedup::AnchorId>,
) -> bool {
    let anchor_a = pairs_a.iter().find_map(|p| barrier.get(p));
    let anchor_b = pairs_b.iter().find_map(|p| barrier.get(p));
    matches!((anchor_a, anchor_b), (Some(a), Some(b)) if a != b)
}

// ── Data loading ──────────────────────────────────────────────────────────────

/// Whether all of an entry's pairs are database pages. False for an entry
/// whose pairs weren't loaded.
fn only_pages(sources_by_entry: &HashMap<i64, Vec<&SourceRow>>, entry: i64) -> bool {
    sources_by_entry
        .get(&entry)
        .is_some_and(|sources| sources.iter().all(|s| is_info_only(&s.source)))
}

/// The database pages the matcher doesn't see, names, lengths and credits: those on an entry that is something without them. A page adds
/// information to a song, and must not be what joins it to another
/// (docs/VOCADB.md). An entry of pages only is matched by what they say.
fn muted_pages(
    sources_by_entry: &HashMap<i64, Vec<&SourceRow>>,
    aliases_by_pair: &HashMap<Pair, Vec<&AliasRow>>,
) -> HashSet<Pair> {
    let pair = |s: &SourceRow| (s.source.clone(), s.identifier.clone());
    sources_by_entry
        .values()
        .filter(|sources| {
            sources.iter().any(|s| {
                !is_info_only(&s.source)
                    && (s.fetched_at.is_some() || aliases_by_pair.contains_key(&pair(s)))
            })
        })
        .flatten()
        .filter(|s| is_info_only(&s.source))
        .map(|s| pair(s))
        .collect()
}

async fn build_entry_infos(db: &MusicDb) -> anyhow::Result<HashMap<i64, EntryInfo>> {
    let entry_rows = db.all_entry_rows().await?;
    let source_rows: Vec<SourceRow> = db.all_source_rows().await?;
    let alias_rows: Vec<AliasRow> = db.all_alias_rows().await?;
    let contrib_rows: Vec<ContribRow> = db.all_contrib_rows().await?;
    let child_rows: Vec<ChildRow> = db.all_child_rows().await?;

    // pair → entry_id index
    let pair_to_entry: HashMap<Pair, i64> = source_rows
        .iter()
        .map(|s| ((s.source.clone(), s.identifier.clone()), s.entry_id))
        .collect();

    // entry_id → sources
    let mut sources_by_entry: HashMap<i64, Vec<&SourceRow>> = HashMap::new();
    for s in &source_rows {
        sources_by_entry.entry(s.entry_id).or_default().push(s);
    }

    // pair → aliases
    let mut aliases_by_pair: HashMap<Pair, Vec<&AliasRow>> = HashMap::new();
    for a in &alias_rows {
        aliases_by_pair
            .entry((a.source.clone(), a.identifier.clone()))
            .or_default()
            .push(a);
    }

    let muted = muted_pages(&sources_by_entry, &aliases_by_pair);

    // track positions: child_entry_id → [(release_entry_id, disc_no, track_no)]
    #[allow(clippy::type_complexity)]
    let mut positions_by_track: HashMap<i64, Vec<(i64, Option<i32>, Option<i32>)>> = HashMap::new();
    let mut children_by_release: HashMap<i64, Vec<i64>> = HashMap::new();
    for c in &child_rows {
        let parent_key = (c.parent_source.clone(), c.parent_identifier.clone());
        let child_key = (c.child_source.clone(), c.child_identifier.clone());
        if let (Some(&parent_id), Some(&child_id)) = (
            pair_to_entry.get(&parent_key),
            pair_to_entry.get(&child_key),
        ) && !muted.contains(&parent_key)
        {
            positions_by_track
                .entry(child_id)
                .or_default()
                .push((parent_id, c.disc_no, c.track_no));
            children_by_release
                .entry(parent_id)
                .or_default()
                .push(child_id);
        }
    }

    // credited-artist relationships
    let mut track_to_artists: HashMap<i64, HashSet<i64>> = HashMap::new();
    let mut artist_to_tracks: HashMap<i64, HashSet<i64>> = HashMap::new();
    for c in &contrib_rows {
        let track_key = (c.source.clone(), c.identifier.clone());
        let artist_key = (c.artist_source.clone(), c.artist_identifier.clone());
        if let (Some(&te), Some(&ae)) = (
            pair_to_entry.get(&track_key),
            pair_to_entry.get(&artist_key),
        ) {
            if !muted.contains(&track_key) {
                track_to_artists.entry(te).or_default().insert(ae);
            }
            // A page's credit counts for an artist only known by pages.
            if !is_info_only(&track_key.0) || only_pages(&sources_by_entry, ae) {
                artist_to_tracks.entry(ae).or_default().insert(te);
            }
        }
    }

    let mut infos = Vec::with_capacity(entry_rows.len());
    for e in &entry_rows {
        let sources = sources_by_entry
            .get(&e.id)
            .map_or(&[][..], |v| v.as_slice());
        let mut pairs: Vec<Pair> = sources
            .iter()
            .map(|s| (s.source.clone(), s.identifier.clone()))
            .collect();
        pairs.sort();
        // The matcher looks each pair's facts up, so a muted page isn't one.
        pairs.retain(|p| !muted.contains(p));
        let sources: Vec<&SourceRow> = sources
            .iter()
            .copied()
            .filter(|s| !muted.contains(&(s.source.clone(), s.identifier.clone())))
            .collect();

        // Each per-source attribute is kept as a sorted set rather than collapsed
        // to one value, so the in-memory merge can reproduce it exactly.
        let durations = dedup_sorted(
            sources
                .iter()
                .flat_map(|s| s.duration_ms.iter().copied())
                .collect(),
        );
        let release_dates = dedup_sorted(
            sources
                .iter()
                .filter_map(|s| s.release_date.clone())
                .collect(),
        );
        let release_types = dedup_sorted(
            sources
                .iter()
                .filter_map(|s| s.release_type.clone())
                .collect(),
        );
        let primary_types = dedup_sorted(
            sources
                .iter()
                .filter_map(|s| s.primary_type.clone())
                .collect(),
        );
        let songs = merge_songs(sources.iter().flat_map(|s| s.songs.iter().cloned()));

        // Collect every (source, name, primary) alias, then canonicalize. The
        // canonical order (clean sources first) is what lets pick_main_title /
        // pick_markers prefer authoritative names while staying reproducible.
        let mut sourced_aliases: Vec<(String, String, bool)> = Vec::new();
        for (src, id) in &pairs {
            if let Some(pair_aliases) = aliases_by_pair.get(&(src.clone(), id.clone())) {
                for a in pair_aliases {
                    sourced_aliases.push((src.clone(), a.name.clone(), a.primary_alias));
                }
            }
        }
        let sourced_aliases = canon_sourced_aliases(sourced_aliases);
        let aliases = derive_aliases(&sourced_aliases);
        let best_title = pick_best_title(&sourced_aliases);

        let mut peer_entry_ids: Vec<i64> = if e.entry_type == "artist" {
            artist_to_tracks
                .get(&e.id)
                .map(|s| s.iter().copied().collect())
                .unwrap_or_default()
        } else {
            track_to_artists
                .get(&e.id)
                .map(|s| s.iter().copied().collect())
                .unwrap_or_default()
        };
        peer_entry_ids.sort_unstable();

        let track_positions = positions_by_track.get(&e.id).cloned().unwrap_or_default();
        let child_entry_ids =
            dedup_sorted(children_by_release.get(&e.id).cloned().unwrap_or_default());

        infos.push(EntryInfo {
            entry_id: e.id,
            entry_type: e.entry_type.clone(),
            pairs,
            aliases,
            best_title,
            durations,
            release_dates,
            release_types,
            primary_types,
            songs,
            peer_entry_ids,
            track_positions,
            child_entry_ids,
            sourced_aliases,
            members: Vec::new(),
        });
    }

    Ok(infos.into_iter().map(|e| (e.entry_id, e)).collect())
}

/// Scoped counterpart to `build_entry_infos`: assemble `EntryInfo` for exactly
/// `ids`, touching only those entries' own pairs and their immediate graph
/// neighbors (credited artists/tracks, parent/child releases) — never a full
/// table scan. Ids that no longer exist (e.g. a stale embedding-cache row
/// pointing at a merged-away entry) are silently omitted from the result.
pub async fn entry_infos_by_ids(
    db: &MusicDb,
    ids: &[i64],
) -> anyhow::Result<HashMap<i64, EntryInfo>> {
    let ids = dedup_sorted(ids.to_vec());
    if ids.is_empty() {
        return Ok(HashMap::new());
    }

    // The reads below wait on the disk when the page cache is cold, so the
    // independent ones run concurrently.
    let mut lap = Lap::new();
    let (entry_rows, source_rows) = tokio::try_join!(
        db.entry_rows_by_ids(&ids),
        db.source_rows_by_entry_ids(&ids)
    )?;
    lap.mark("entry infos/entries and sources");

    let own_pairs: Vec<Pair> = dedup_sorted(
        source_rows
            .iter()
            .map(|s| (s.source.clone(), s.identifier.clone()))
            .collect(),
    );

    let (alias_rows, contrib_as_track, contrib_as_artist, child_as_parent, child_as_child) = tokio::try_join!(
        db.alias_rows_for_pairs(&own_pairs),
        db.contrib_rows_for_track_pairs(&own_pairs),
        db.contrib_rows_for_artist_pairs(&own_pairs),
        db.child_rows_for_parent_pairs(&own_pairs),
        db.child_rows_for_child_pairs(&own_pairs)
    )?;
    lap.mark("entry infos/aliases, credits and tracklists");

    // Resolve every pair these rows reference but that isn't already one of
    // our own pairs (the "other side" of a credit or a child edge) to its
    // entry id, so peer/child ids can be filled in without needing the whole
    // library's entry_source table in memory.
    let own_pair_set: HashSet<&Pair> = own_pairs.iter().collect();
    let mut referenced_pairs: Vec<Pair> = Vec::new();
    for c in &contrib_as_track {
        referenced_pairs.push((c.artist_source.clone(), c.artist_identifier.clone()));
    }
    for c in &contrib_as_artist {
        referenced_pairs.push((c.source.clone(), c.identifier.clone()));
    }
    for c in &child_as_parent {
        referenced_pairs.push((c.child_source.clone(), c.child_identifier.clone()));
    }
    for c in &child_as_child {
        referenced_pairs.push((c.parent_source.clone(), c.parent_identifier.clone()));
    }
    let extra_pairs: Vec<Pair> = dedup_sorted(referenced_pairs)
        .into_iter()
        .filter(|p| !own_pair_set.contains(p))
        .collect();
    let extra_sources = db.source_rows_for_pairs(&extra_pairs).await?;
    lap.mark("entry infos/referenced pairs");

    let mut pair_to_entry: HashMap<Pair, i64> = source_rows
        .iter()
        .map(|s| ((s.source.clone(), s.identifier.clone()), s.entry_id))
        .collect();
    for s in &extra_sources {
        pair_to_entry.insert((s.source.clone(), s.identifier.clone()), s.entry_id);
    }

    let mut sources_by_entry: HashMap<i64, Vec<&SourceRow>> = HashMap::new();
    for s in &source_rows {
        sources_by_entry.entry(s.entry_id).or_default().push(s);
    }
    let mut aliases_by_pair: HashMap<Pair, Vec<&AliasRow>> = HashMap::new();
    for a in &alias_rows {
        aliases_by_pair
            .entry((a.source.clone(), a.identifier.clone()))
            .or_default()
            .push(a);
    }

    let muted = muted_pages(&sources_by_entry, &aliases_by_pair);

    // A release and one of its tracks can both be in `ids`, in which case the
    // same underlying child_entry row comes back from both the parent-side and
    // child-side queries — dedupe before folding into the position/children maps.
    let mut seen_child_rows: HashSet<(String, String, String, String)> = HashSet::new();
    #[allow(clippy::type_complexity)]
    let mut positions_by_track: HashMap<i64, Vec<(i64, Option<i32>, Option<i32>)>> = HashMap::new();
    let mut children_by_release: HashMap<i64, Vec<i64>> = HashMap::new();
    for c in child_as_parent.iter().chain(child_as_child.iter()) {
        let key = (
            c.parent_source.clone(),
            c.parent_identifier.clone(),
            c.child_source.clone(),
            c.child_identifier.clone(),
        );
        if !seen_child_rows.insert(key) {
            continue;
        }
        let parent_key = (c.parent_source.clone(), c.parent_identifier.clone());
        let child_key = (c.child_source.clone(), c.child_identifier.clone());
        if let (Some(&parent_id), Some(&child_id)) = (
            pair_to_entry.get(&parent_key),
            pair_to_entry.get(&child_key),
        ) && !muted.contains(&parent_key)
        {
            positions_by_track
                .entry(child_id)
                .or_default()
                .push((parent_id, c.disc_no, c.track_no));
            children_by_release
                .entry(parent_id)
                .or_default()
                .push(child_id);
        }
    }

    // Same duplication risk for a track/artist pair both being in `ids`.
    let mut seen_contrib_rows: HashSet<(String, String, String, String)> = HashSet::new();
    let mut track_to_artists: HashMap<i64, HashSet<i64>> = HashMap::new();
    let mut artist_to_tracks: HashMap<i64, HashSet<i64>> = HashMap::new();
    for c in contrib_as_track.iter().chain(contrib_as_artist.iter()) {
        let key = (
            c.source.clone(),
            c.identifier.clone(),
            c.artist_source.clone(),
            c.artist_identifier.clone(),
        );
        if !seen_contrib_rows.insert(key) {
            continue;
        }
        let track_key = (c.source.clone(), c.identifier.clone());
        let artist_key = (c.artist_source.clone(), c.artist_identifier.clone());
        if let (Some(&te), Some(&ae)) = (
            pair_to_entry.get(&track_key),
            pair_to_entry.get(&artist_key),
        ) {
            if !muted.contains(&track_key) {
                track_to_artists.entry(te).or_default().insert(ae);
            }
            if !is_info_only(&track_key.0) || only_pages(&sources_by_entry, ae) {
                artist_to_tracks.entry(ae).or_default().insert(te);
            }
        }
    }

    let mut infos = HashMap::with_capacity(entry_rows.len());
    for e in &entry_rows {
        let sources = sources_by_entry
            .get(&e.id)
            .map_or(&[][..], |v| v.as_slice());
        let mut pairs: Vec<Pair> = sources
            .iter()
            .map(|s| (s.source.clone(), s.identifier.clone()))
            .collect();
        pairs.sort();
        // The matcher looks each pair's facts up, so a muted page isn't one.
        pairs.retain(|p| !muted.contains(p));
        let sources: Vec<&SourceRow> = sources
            .iter()
            .copied()
            .filter(|s| !muted.contains(&(s.source.clone(), s.identifier.clone())))
            .collect();

        let durations = dedup_sorted(
            sources
                .iter()
                .flat_map(|s| s.duration_ms.iter().copied())
                .collect(),
        );
        let release_dates = dedup_sorted(
            sources
                .iter()
                .filter_map(|s| s.release_date.clone())
                .collect(),
        );
        let release_types = dedup_sorted(
            sources
                .iter()
                .filter_map(|s| s.release_type.clone())
                .collect(),
        );
        let primary_types = dedup_sorted(
            sources
                .iter()
                .filter_map(|s| s.primary_type.clone())
                .collect(),
        );
        let songs = merge_songs(sources.iter().flat_map(|s| s.songs.iter().cloned()));

        let mut sourced_aliases: Vec<(String, String, bool)> = Vec::new();
        for (src, id) in &pairs {
            if let Some(pair_aliases) = aliases_by_pair.get(&(src.clone(), id.clone())) {
                for a in pair_aliases {
                    sourced_aliases.push((src.clone(), a.name.clone(), a.primary_alias));
                }
            }
        }
        let sourced_aliases = canon_sourced_aliases(sourced_aliases);
        let aliases = derive_aliases(&sourced_aliases);
        let best_title = pick_best_title(&sourced_aliases);

        let mut peer_entry_ids: Vec<i64> = if e.entry_type == "artist" {
            artist_to_tracks
                .get(&e.id)
                .map(|s| s.iter().copied().collect())
                .unwrap_or_default()
        } else {
            track_to_artists
                .get(&e.id)
                .map(|s| s.iter().copied().collect())
                .unwrap_or_default()
        };
        peer_entry_ids.sort_unstable();

        let track_positions = positions_by_track.get(&e.id).cloned().unwrap_or_default();
        let child_entry_ids =
            dedup_sorted(children_by_release.get(&e.id).cloned().unwrap_or_default());

        infos.insert(
            e.id,
            EntryInfo {
                entry_id: e.id,
                entry_type: e.entry_type.clone(),
                pairs,
                aliases,
                best_title,
                durations,
                release_dates,
                release_types,
                primary_types,
                songs,
                peer_entry_ids,
                track_positions,
                child_entry_ids,
                sourced_aliases,
                members: Vec::new(),
            },
        );
    }

    Ok(infos)
}

/// Persisted-index equivalent of the per-entry postings `generate_bounded_candidates`
/// builds in memory: every key this entry would insert itself under, across all
/// channels. Symmetric with lookup — an entry is discoverable by anything that
/// shares at least one of these keys via `dedup_block_key`.
fn block_keys_for_entry(entry: &EntryInfo) -> Vec<String> {
    let mut keys = Vec::new();
    if entry.entry_type == "unknown" {
        return keys;
    }
    for alias in &entry.aliases {
        let compact = compact_normalized(alias);
        if compact.chars().count() >= 2 {
            keys.push(format!("exact|{}|{}", entry.entry_type, compact));
        }
        let normalized = normalize(alias);
        for token in normalized
            .split_whitespace()
            .filter(|token| token.chars().count() > 1)
        {
            keys.push(format!("token|{}|{}", entry.entry_type, token));
        }
        for gram in char_trigrams(alias) {
            keys.push(format!("gram|{}|{}", entry.entry_type, gram));
        }
    }
    if entry.entry_type == "track" {
        for &peer in &entry.peer_entry_ids {
            for &duration in &entry.durations {
                let bucket = duration / 5_000;
                for nearby in [bucket - 1, bucket, bucket + 1] {
                    keys.push(format!("dur|{peer}|{nearby}"));
                }
                for second in duration_seconds(duration) {
                    keys.push(format!("sec|{peer}|{second}"));
                }
            }
        }
    }
    if entry.entry_type == "release" && !entry.child_entry_ids.is_empty() {
        let fingerprint = dedup_sorted(entry.child_entry_ids.clone());
        let fp_key = fingerprint
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        keys.push(format!("tracklistfp|{fp_key}"));
        for &child in &fingerprint {
            keys.push(format!("trackchild|{child}"));
        }
    }
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Recompute and persist block keys for `entries`. Call before querying the
/// index against these entries so newly-created or newly-enriched entries are
/// immediately discoverable, and so an existing entry's stale keys (from an
/// alias/credit/tracklist change) don't linger.
async fn reindex_block_keys(db: &MusicDb, entries: &HashMap<i64, EntryInfo>) -> anyhow::Result<()> {
    for entry in entries.values() {
        let keys = block_keys_for_entry(entry);
        db.replace_block_keys(entry.entry_id, &keys).await?;
    }
    Ok(())
}

/// Catch the persisted block-key index up with entries it has never seen — a
/// library that predates this index, or one upgraded from before it existed.
/// Pages through unindexed entries in bounded batches so peak memory stays
/// flat regardless of library size. Safe to call repeatedly: it's a cheap
/// no-op once caught up, since `match_changed_entries` and the full-scan path
/// keep every entry they touch reindexed on their own from then on. Intended
/// to be run once (e.g. from the `dedup` maintenance binary) after adopting
/// the focused/online dedup path against an existing library.
pub async fn backfill_block_key_index(db: &MusicDb) -> anyhow::Result<usize> {
    const BATCH: usize = 500;
    let mut total = 0usize;
    // An entry can have no keys at all, so it would come back forever.
    let mut after = i64::MIN;
    loop {
        let ids = db.unindexed_entry_ids(after, BATCH).await?;
        let Some(&last) = ids.last() else {
            break;
        };
        after = last;
        let batch_len = ids.len();
        let batch_entries = entry_infos_by_ids(db, &ids).await?;
        reindex_block_keys(db, &batch_entries).await?;
        total += batch_entries.len();
        info!("Block-key index backfill: {total} entr(y/ies) indexed so far");
        if batch_len < BATCH {
            break;
        }
    }
    Ok(total)
}

/// Entry ids sharing `key` with the caller, or empty if the block is larger
/// than `max_block` (a hub — too generic to be useful, matching the in-memory
/// blocker's cutoff in `emit_blocks`).
pub(crate) async fn capped_block_members(
    db: &MusicDb,
    key: &str,
    max_block: usize,
) -> anyhow::Result<Vec<i64>> {
    let members = db.block_key_members(key, max_block).await?;
    if members.len() > max_block {
        Ok(Vec::new())
    } else {
        Ok(members)
    }
}

#[allow(clippy::too_many_arguments)]
async fn add_block_candidates(
    db: &MusicDb,
    key: &str,
    max_block: usize,
    from_id: i64,
    channel: &'static str,
    focus_set: &HashSet<i64>,
    output: &mut CandidateChannels,
    candidate_ids: &mut HashSet<i64>,
) -> anyhow::Result<()> {
    for member in capped_block_members(db, key, max_block).await? {
        if member == from_id {
            continue;
        }
        add_candidate(output, from_id, member, channel, Some(focus_set));
        candidate_ids.insert(member);
    }
    Ok(())
}

/// DB-driven candidate retrieval for the online/focused soft-match pass: looks
/// up each focus entry's own block keys against the persisted `dedup_block_key`
/// index (reindexing the focus entries first so their keys are current), plus
/// exact semantic neighbours when embeddings are configured. Cached vectors
/// are read once and searched in parallel for focus entries only; entry metadata
/// is loaded only for focus entries and their candidates.
#[allow(clippy::too_many_arguments)]
async fn generate_focused_candidates(
    db: &MusicDb,
    focus_entries: &HashMap<i64, EntryInfo>,
    max_block: usize,
    ngram_k: usize,
    embed_cache: Option<&EmbeddingCache>,
    embed_k: usize,
    embed_sim_threshold: f64,
    embed_max_pages: usize,
    progress: Option<&dyn ImportProgress>,
) -> anyhow::Result<(CandidateChannels, HashMap<i64, EntryInfo>)> {
    if focus_entries.is_empty() {
        return Ok((CandidateChannels::new(), HashMap::new()));
    }
    let total = focus_entries.len();
    let step = |step: &'static str, done: usize| {
        if done % CANDIDATES_REPORT_EVERY == 0 {
            report(progress, ImportPhase::Candidates { step, done, total });
        }
    };
    let focus_set: HashSet<i64> = focus_entries.keys().copied().collect();
    step("indexing", 0);
    let mut lap = Lap::new();
    reindex_block_keys(db, focus_entries).await?;
    lap.mark("candidates/reindex block keys");

    let mut output = CandidateChannels::new();
    let mut candidate_ids: HashSet<i64> = focus_set.clone();

    // exact_name / token / duration_credit / tracklist(fingerprint): plain
    // membership lookups, capped the same way `emit_blocks` caps in-memory blocks.
    for (i, entry) in focus_entries.values().enumerate() {
        step("names", i);
        if entry.entry_type == "unknown" {
            continue;
        }
        for alias in &entry.aliases {
            let compact = compact_normalized(alias);
            if compact.chars().count() >= 2 {
                let key = format!("exact|{}|{}", entry.entry_type, compact);
                add_block_candidates(
                    db,
                    &key,
                    max_block * EXACT_NAME_BLOCKS,
                    entry.entry_id,
                    "exact_name",
                    &focus_set,
                    &mut output,
                    &mut candidate_ids,
                )
                .await?;
            }
            let normalized = normalize(alias);
            for token in normalized
                .split_whitespace()
                .filter(|token| token.chars().count() > 1)
            {
                let key = format!("token|{}|{}", entry.entry_type, token);
                add_block_candidates(
                    db,
                    &key,
                    max_block,
                    entry.entry_id,
                    "token",
                    &focus_set,
                    &mut output,
                    &mut candidate_ids,
                )
                .await?;
            }
        }
        if entry.entry_type == "track" {
            for &peer in &entry.peer_entry_ids {
                for &duration in &entry.durations {
                    let bucket = duration / 5_000;
                    for nearby in [bucket - 1, bucket, bucket + 1] {
                        let key = format!("dur|{peer}|{nearby}");
                        add_block_candidates(
                            db,
                            &key,
                            max_block,
                            entry.entry_id,
                            "duration_credit",
                            &focus_set,
                            &mut output,
                            &mut candidate_ids,
                        )
                        .await?;
                    }
                    for second in duration_seconds(duration) {
                        add_block_candidates(
                            db,
                            &format!("sec|{peer}|{second}"),
                            max_block * EXACT_NAME_BLOCKS,
                            entry.entry_id,
                            "duration_credit",
                            &focus_set,
                            &mut output,
                            &mut candidate_ids,
                        )
                        .await?;
                    }
                }
            }
        }
        if entry.entry_type == "release" && !entry.child_entry_ids.is_empty() {
            let fingerprint = dedup_sorted(entry.child_entry_ids.clone());
            let fp_key = fingerprint
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let key = format!("tracklistfp|{fp_key}");
            add_block_candidates(
                db,
                &key,
                max_block,
                entry.entry_id,
                "tracklist",
                &focus_set,
                &mut output,
                &mut candidate_ids,
            )
            .await?;
        }
    }

    lap.mark("candidates/name, token, duration blocks");
    // char_ngram: rank by shared-trigram count, same as the in-memory blocker,
    // but only among entries that actually share a trigram with this one.
    for (i, entry) in focus_entries.values().enumerate() {
        step("trigrams", i);
        if entry.entry_type == "unknown" {
            continue;
        }
        let mut grams: HashSet<String> = HashSet::new();
        for alias in &entry.aliases {
            grams.extend(char_trigrams(alias));
        }
        let mut shared: HashMap<i64, usize> = HashMap::new();
        for gram in &grams {
            let key = format!("gram|{}|{}", entry.entry_type, gram);
            for member in capped_block_members(db, &key, max_block).await? {
                if member == entry.entry_id {
                    continue;
                }
                *shared.entry(member).or_default() += 1;
            }
        }
        let mut ranked: Vec<(usize, i64)> = shared.into_iter().map(|(id, n)| (n, id)).collect();
        ranked.sort_unstable_by(|a, b| b.cmp(a));
        for (count, member) in ranked.into_iter().take(ngram_k) {
            if count >= 2 {
                add_candidate(
                    &mut output,
                    entry.entry_id,
                    member,
                    "char_ngram",
                    Some(&focus_set),
                );
                candidate_ids.insert(member);
            }
        }
    }

    lap.mark("candidates/trigrams");
    // tracklist_overlap: candidates found via shared child tracks, confirmed by
    // Jaccard ratio once full child lists are available (after the batched fetch below).
    let mut overlap_pending: Vec<(i64, i64, usize)> = Vec::new();
    for (i, entry) in focus_entries.values().enumerate() {
        step("tracklists", i);
        if entry.entry_type != "release" || entry.child_entry_ids.is_empty() {
            continue;
        }
        let mut shared: HashMap<i64, usize> = HashMap::new();
        for &child in &entry.child_entry_ids {
            let key = format!("trackchild|{child}");
            for member in capped_block_members(db, &key, max_block).await? {
                if member == entry.entry_id {
                    continue;
                }
                *shared.entry(member).or_default() += 1;
            }
        }
        for (member, count) in shared {
            if count >= 2 {
                candidate_ids.insert(member);
                overlap_pending.push((entry.entry_id, member, count));
            }
        }
    }

    // Compute exact neighbours for the focus in parallel. Repeating SQLite's
    // full vector scan per entry dominates bulk imports, even with a warm cache.
    lap.mark("candidates/tracklists");
    let mut semantic_pending: Vec<(i64, i64)> = Vec::new();
    if let Some(cache) = embed_cache {
        step("embeddings", 0);
        let focus_types: HashSet<&str> = focus_entries
            .values()
            .map(|e| e.entry_type.as_str())
            .collect();
        let neighbors = EmbeddingKnn::build_focused(
            cache,
            &focus_set,
            &focus_types,
            embed_k.saturating_mul(embed_max_pages.max(1)),
        )?;
        let l2_threshold = (2.0 * (1.0 - embed_sim_threshold)).sqrt();
        for (i, entry) in focus_entries.values().enumerate() {
            step("embeddings", i);
            if entry.best_title.is_none() || entry.entry_type == "unknown" {
                continue;
            }
            let mut exhausted = false;
            for page in 0..embed_max_pages.max(1) {
                if exhausted {
                    break;
                }
                let want = (page + 1) * embed_k;
                let page_neighbors = neighbors.knn(entry.entry_id, want, &entry.entry_type);
                for (neighbor_id, dist) in page_neighbors.into_iter().skip(page * embed_k) {
                    if dist > l2_threshold {
                        exhausted = true;
                        break;
                    }
                    candidate_ids.insert(neighbor_id);
                    semantic_pending.push((entry.entry_id, neighbor_id));
                }
            }
        }
    }

    lap.mark("candidates/semantic knn");
    let all_ids: Vec<i64> = candidate_ids.into_iter().collect();
    report(
        progress,
        ImportPhase::Candidates {
            step: "loading",
            done: 0,
            total: all_ids.len(),
        },
    );
    let entries = entry_infos_by_ids(db, &all_ids).await?;
    lap.mark("candidates/load entry infos");

    for (a, b, shared) in overlap_pending {
        let (Some(ea), Some(eb)) = (entries.get(&a), entries.get(&b)) else {
            continue;
        };
        let a_children: HashSet<i64> = ea.child_entry_ids.iter().copied().collect();
        let b_children: HashSet<i64> = eb.child_entry_ids.iter().copied().collect();
        let union = a_children.union(&b_children).count();
        if union > 0 && shared as f64 / union as f64 >= 0.18 {
            add_candidate(&mut output, a, b, "tracklist_overlap", Some(&focus_set));
        }
    }

    for (a, b) in semantic_pending {
        if entries.contains_key(&a) && entries.contains_key(&b) {
            add_candidate(&mut output, a, b, "semantic_ann", Some(&focus_set));
        }
    }

    Ok((output, entries))
}

// ── Report helpers ────────────────────────────────────────────────────────────

fn fmt_pairs(pairs: &[Pair]) -> String {
    pairs
        .iter()
        .map(|(s, id)| format!("{s}:{id}"))
        .collect::<Vec<_>>()
        .join(", ")
}

// ── Shared scoring loop ───────────────────────────────────────────────────────

struct ScriptCtx<'a> {
    engine: Engine,
    ast: AST,
    base_scope: Scope<'a>,
    /// Opaque context object returned by the script's `init()` and threaded back
    /// as the first argument of every script entry point (`decide`, `embed_batch`,
    /// …). The script decides what it holds — e.g. a handle to an `ffi`-opened
    /// inference library — and keeping it alive here keeps that state alive for
    /// the whole run. `()` when the script defines no `init()`.
    user_ctx: Dynamic,
    /// What the script's `prepare` hook returned per entry id (`a.prepared`).
    prepared: RwLock<HashMap<i64, Dynamic>>,
    /// The same for merged cluster views, by their canonical entry id.
    view_prepared: RwLock<HashMap<i64, Dynamic>>,
    /// The softmatch pass the host is in, set on the script's context as
    /// `ctx.phase` (see `call_ctx`).
    phase: RwLock<Option<&'static str>>,
    /// The embedding cache behind the script's `semantic_sim`.
    semantic: SemanticSlot,
    /// The relation snapshot behind the script's `relation_facts`.
    known: KnownSlot,
}

impl ScriptCtx<'_> {
    fn prepared_for(&self, e: &EntryInfo) -> &RwLock<HashMap<i64, Dynamic>> {
        if e.members.is_empty() {
            &self.prepared
        } else {
            &self.view_prepared
        }
    }

    /// Sets `ctx.phase` for later calls: `"identity"` (pass 1: only MERGE
    /// verdicts are applied) or `"edition"` (pass 2, over merged cluster
    /// views: only RELATE verdicts are).
    fn set_known(&self, known: Arc<KnownRelations>) {
        *self.known.write().unwrap() = Some(known);
    }

    fn set_phase(&self, phase: &'static str) {
        *self.phase.write().unwrap() = Some(phase);
    }

    /// The script's context object as passed to its entry points: with
    /// `phase` set when it is a map and a phase is.
    fn call_ctx(&self) -> Dynamic {
        let mut ctx = self.user_ctx.clone();
        if let Some(phase) = *self.phase.read().unwrap()
            && let Some(mut map) = ctx.write_lock::<RhaiMap>()
        {
            map.insert("phase".into(), phase.into());
        }
        ctx
    }
}

impl Drop for ScriptCtx<'_> {
    fn drop(&mut self) {
        let ctx = self.user_ctx.clone();
        call_destroy(&self.engine, &mut self.base_scope, &self.ast, ctx);
    }
}

/// Calls the script's optional `destroy(ctx)` hook on a context its `init()`
/// returned. Every `init()` call needs one: what it acquired (an ffi-opened
/// matcher with its model loaded, a Jev client) lives outside Rust's
/// ownership, so dropping the context alone leaks it, about 500 MB per run
/// for the learned matcher. A script without the hook is fine; a failing one
/// is logged.
fn call_destroy(engine: &Engine, scope: &mut Scope, ast: &AST, ctx: Dynamic) {
    let has_destroy = ast
        .iter_functions()
        .any(|f| f.name == "destroy" && f.params.len() == 1);
    if !has_destroy {
        return;
    }
    if let Err(e) = engine.call_fn::<Dynamic>(scope, ast, "destroy", (ctx,)) {
        warn!("destroy() failed: {e}");
    }
}

async fn load_script(
    path: &str,
    http_client: Option<Arc<dyn HttpClient>>,
    facts: Option<Arc<PairFactsSource>>,
    known: Option<Arc<KnownRelations>>,
) -> anyhow::Result<ScriptCtx<'static>> {
    let script = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("reading script {path}"))?;
    let script_dir = Path::new(path)
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_owned();
    let regex_cache: RegexCache = Arc::new(Mutex::new(HashMap::new()));
    let semantic = SemanticSlot::default();
    let known: KnownSlot = Arc::new(RwLock::new(known));
    let engine = build_rhai_engine(
        &script_dir,
        regex_cache,
        Some(Arc::clone(&semantic)),
        http_client,
        facts,
        Some(Arc::clone(&known)),
    );
    let ast = engine
        .compile(&script)
        .map_err(|e| anyhow::anyhow!("Rhai compile error in {path}: {e}"))?;
    let mut base_scope = Scope::new();
    engine
        .run_ast_with_scope(&mut base_scope, &ast)
        .map_err(|e| anyhow::anyhow!("Script init error in {path}: {e}"))?;
    // Call optional init() hook; its return value is the opaque context object
    // threaded into every entry point. A missing init → unit context; a
    // failing one fails the load, so a script that can't run (its matcher
    // library missing, say) stops softmatch instead of scoring every pair
    // without it.
    let has_init = ast
        .iter_functions()
        .any(|f| f.name == "init" && f.params.is_empty());
    let user_ctx = if has_init {
        engine
            .call_fn::<Dynamic>(&mut base_scope, &ast, "init", ())
            .map_err(|e| anyhow::anyhow!("init() failed in {path}: {e}"))?
    } else {
        Dynamic::UNIT
    };
    Ok(ScriptCtx {
        engine,
        ast,
        base_scope,
        user_ctx,
        prepared: RwLock::new(HashMap::new()),
        view_prepared: RwLock::new(HashMap::new()),
        phase: RwLock::new(None),
        semantic,
        known,
    })
}

/// Read-only facts source over the same SQLite file as `db`; `None` (with a
/// warning) for an in-memory DB or when it can't be opened.
async fn pair_facts_source(db: &MusicDb) -> Option<Arc<PairFactsSource>> {
    let path = db.sqlite_path().await?;
    match PairFactsSource::open(&path) {
        Ok(f) => Some(Arc::new(f)),
        Err(e) => {
            warn!("pair_facts_json disabled: {e:#}");
            None
        }
    }
}

/// What the library already says about entry pairs, read once per run so
/// softmatch neither re-proposes nor contradicts it: the soft identity
/// projection, which pairs an edition relation already links, and the
/// provider-asserted original → derived graph (MusicBrainz covers, remixes,
/// arrangements) that scripts read through `relation_facts(a, b)`.
#[derive(Default)]
pub(crate) struct KnownRelations {
    identity: SoftIdentityProjection,
    /// Identity-component pairs joined by an enabled edition relation.
    related: HashSet<(i64, i64)>,
    /// Exact entry pairs with a tombstoned edition relation. Rescoring them
    /// would re-enable a rejected row (`upsert_relation` sets `enabled`).
    rejected: HashSet<(i64, i64)>,
    /// Provider graph over identity components: derived → its originals.
    originals: HashMap<i64, BTreeSet<i64>>,
    /// The inverse: original → its derivatives.
    derivatives: HashMap<i64, BTreeSet<i64>>,
    /// Songs (edition groups) over `identity`, `different_song` blocks
    /// included. `score_candidates` grows a copy (`edition_parents`) as it
    /// writes.
    editions: EditionProjection,
    /// Identity components that already derive from another (see
    /// `EditionParents`).
    parent_taken: HashSet<i64>,
    /// Learned parent pointers (`child -> parent`) over identity components,
    /// used by `EditionParents` to enforce the star-depth firewall.
    learned_parent: HashMap<i64, i64>,
    /// Identity components a trusted row names as the source of a version
    /// and none as derived.
    known_originals: HashSet<i64>,
}

fn warn_conflicts(identity: &SoftIdentityProjection) {
    if !identity.conflicts.is_empty() {
        warn!(
            conflicts = identity.conflicts.len(),
            "soft identity graph contains conflicting assertions; cannot-link edges won"
        );
    }
}

impl KnownRelations {
    /// The whole library's relations: for a full scan, which touches it all.
    async fn load(db: &MusicDb) -> anyhow::Result<Self> {
        let identity = db.soft_identity_projection().await?;
        warn_conflicts(&identity);
        let rows = db.song_relations().await?;
        Ok(Self::build(identity, rows))
    }

    /// The relations of the part of the graph connected to `entry_ids`
    /// (see [`MusicDb::relation_neighborhood`]): the same answers as
    /// [`Self::load`] for those entries and every entry linked to them, at
    /// a cost that scales with that neighbourhood instead of the library.
    /// `entry_ids` must cover every entry the run asks about: the focus,
    /// its candidates, and (through the neighbourhood) their clusters.
    async fn load_around(
        db: &MusicDb,
        entry_ids: impl IntoIterator<Item = i64>,
    ) -> anyhow::Result<Self> {
        let neighborhood = db.relation_neighborhood(entry_ids).await?;
        tracing::debug!(
            "Relation neighbourhood: {} entries, {} rows",
            neighborhood.reached.len(),
            neighborhood.rows.len()
        );
        let identity = neighborhood.soft_identity_projection();
        warn_conflicts(&identity);
        Ok(Self::build(identity, neighborhood.song_relations()))
    }

    fn build(identity: SoftIdentityProjection, rows: Vec<RelationRow>) -> Self {
        let mut known = Self {
            editions: EditionProjection::build(&identity, rows.iter().cloned()),
            identity,
            ..Self::default()
        };
        let mut trusted_derived = HashSet::new();
        let mut trusted_sources = HashSet::new();
        for row in rows {
            // A person said these are different songs: nothing to rescore.
            if !row.enabled || row.kind == DIFFERENT_SONG {
                known
                    .rejected
                    .insert(candidate_pair(row.entry_a, row.entry_b));
                continue;
            }
            let (a, b) = (known.canon(row.entry_a), known.canon(row.entry_b));
            if a == b {
                continue;
            }
            known.related.insert(candidate_pair(a, b));
            let extra: Option<serde_json::Value> = row
                .extra
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok());
            let child = extra
                .as_ref()
                .and_then(|extra| {
                    if is_trusted_origin(&row.origin) {
                        extra_derived_entry(extra)
                    } else {
                        extra_slot_child(extra).or_else(|| extra_derived_entry(extra))
                    }
                })
                .map(|id| known.canon(id))
                .filter(|&id| id == a || id == b);
            if let Some(child) = child {
                let parent = if child == a { b } else { a };
                known.parent_taken.insert(child);
                if is_trusted_origin(&row.origin) {
                    trusted_derived.insert(child);
                    trusted_sources.insert(parent);
                } else {
                    known.learned_parent.insert(child, parent);
                }
            }
            if row.origin != PROVIDER_ORIGIN {
                continue;
            }
            let derivations = extra.as_ref().map(extra_derivations).unwrap_or_default();
            for (derived, original) in derivations {
                let (derived, original) = (known.canon(derived), known.canon(original));
                if derived == original {
                    continue;
                }
                known.originals.entry(derived).or_default().insert(original);
                known
                    .derivatives
                    .entry(original)
                    .or_default()
                    .insert(derived);
            }
        }
        known.known_originals = trusted_sources
            .difference(&trusted_derived)
            .copied()
            .collect();
        known
    }

    fn canon(&self, entry_id: i64) -> i64 {
        self.identity.component_of(entry_id).unwrap_or(entry_id)
    }

    /// The parent slots and songs a run starts from; it grows them as it
    /// writes.
    fn edition_parents(&self) -> EditionParents {
        EditionParents {
            songs: self.editions.song_groups(),
            merged: HashMap::new(),
            taken: self.parent_taken.clone(),
            learned_parent: self.learned_parent.clone(),
            originals: self.known_originals.clone(),
        }
    }

    /// `entry_id` is the original of its song.
    fn is_original(&self, entry_id: i64) -> bool {
        let canonical = self.canon(entry_id);
        self.editions.original_of(canonical) == Some(canonical)
    }

    /// An edition relation already links the pair's identities, or the user
    /// tombstoned one on this exact pair: nothing for softmatch to add.
    fn already_related(&self, a: i64, b: i64) -> bool {
        self.related
            .contains(&candidate_pair(self.canon(a), self.canon(b)))
            || self.rejected.contains(&candidate_pair(a, b))
    }

    /// Provider-graph facts for a pair, as identity-component ids:
    /// `a_originals`/`b_originals` (what each side is a cover/remix/… of),
    /// `a_derivatives`/`b_derivatives` (the reverse), `shared_originals`
    /// (both derive from it: the pair are siblings) and
    /// `shared_derivatives` (both are sources of it, e.g. a medley).
    fn facts(&self, a: i64, b: i64) -> RhaiMap {
        let empty = BTreeSet::new();
        let (a, b) = (self.canon(a), self.canon(b));
        let get = |m: &HashMap<i64, BTreeSet<i64>>, id: i64| m.get(&id).unwrap_or(&empty).clone();
        let list = |set: &BTreeSet<i64>| ids(&set.iter().copied().collect::<Vec<_>>());
        let (a_orig, b_orig) = (get(&self.originals, a), get(&self.originals, b));
        let (a_der, b_der) = (get(&self.derivatives, a), get(&self.derivatives, b));
        let shared = |x: &BTreeSet<i64>, y: &BTreeSet<i64>| x.intersection(y).copied().collect();
        let mut out = RhaiMap::new();
        out.insert("a_originals".into(), list(&a_orig));
        out.insert("b_originals".into(), list(&b_orig));
        out.insert("a_derivatives".into(), list(&a_der));
        out.insert("b_derivatives".into(), list(&b_der));
        out.insert("shared_originals".into(), list(&shared(&a_orig, &b_orig)));
        out.insert("shared_derivatives".into(), list(&shared(&a_der, &b_der)));
        out
    }
}

/// Provider and manual edition rows: never refused by `EditionParents`.
fn is_trusted_origin(origin: &str) -> bool {
    matches!(origin, PROVIDER_ORIGIN | "manual" | "user" | "imported")
}

/// `extra.slot_child`: the side of a learned edition row whose parent slot
/// the row fills, recorded when the script named no direction (see
/// `EditionParents::child`). Unlike `derived_entry` it claims nothing about
/// which version is the original.
fn extra_slot_child(extra: &serde_json::Value) -> Option<i64> {
    extra_objects(extra)
        .into_iter()
        .find_map(|object| object.get("slot_child")?.as_i64())
}

/// `extra` with `slot_child` set on each of its objects.
pub fn with_slot_child(extra: Option<&str>, child: i64) -> String {
    let mut value = extra
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    match &mut value {
        serde_json::Value::Object(object) => {
            object.insert("slot_child".into(), child.into());
        }
        serde_json::Value::Array(items) => {
            for object in items.iter_mut().filter_map(|v| v.as_object_mut()) {
                object.insert("slot_child".into(), child.into());
            }
        }
        _ => value = serde_json::json!({ "slot_child": child }),
    }
    value.to_string()
}

/// The known part of a release date (`2020-03-15 XX:XX:XX` -> `2020-03-15`),
/// or `None` without a real year.
fn known_date(date: &str) -> Option<&str> {
    let end = date.find('X').unwrap_or(date.len());
    let known = date[..end].trim_end_matches(['-', ' ', ':']);
    let year = known.get(..4)?;
    (year.bytes().all(|b| b.is_ascii_digit()) && year != "0000").then_some(known)
}

/// The entry first released in a strictly later calendar year (requiring at
/// least a 1-year gap so same-year upload vs streaming date jitter never
/// fabricates a direction).
fn later_released(a: &EntryInfo, b: &EntryInfo) -> Option<i64> {
    fn first_year(e: &EntryInfo) -> Option<i32> {
        e.release_dates
            .iter()
            .filter_map(|d| known_date(d)?.get(..4)?.parse::<i32>().ok())
            .min()
    }
    let (ya, yb) = (first_year(a)?, first_year(b)?);
    match ya.cmp(&yb) {
        std::cmp::Ordering::Less => Some(b.entry_id),
        std::cmp::Ordering::Greater => Some(a.entry_id),
        std::cmp::Ordering::Equal => None,
    }
}

/// Whether a learned edition edge is allowed to attach at depth 2 (to a
/// cluster that itself has a learned parent): permitted only for same-artist
/// derivations (e.g. a remix's own instrumental) or an exact-title match with
/// an explicit non-cover transformation marker.
fn allow_depth2(a: &EntryInfo, b: &EntryInfo, transformation: Option<&str>) -> bool {
    let same_artist = !a.peer_entry_ids.is_empty()
        && a.peer_entry_ids
            .iter()
            .any(|id| b.peer_entry_ids.binary_search(id).is_ok());
    if same_artist {
        return true;
    }
    let explicit_xform = matches!(
        transformation,
        Some("instrumental" | "remix" | "edit" | "live" | "arrangement")
    );
    if !explicit_xform {
        return false;
    }
    // Lightweight normalized-core check (strip brackets & version markers)
    let core = |s: &str| {
        let stripped = VERSION_MARKER.replace_all(s, " ");
        normalize(&stripped)
    };
    let cores_a: HashSet<String> = a
        .aliases
        .iter()
        .map(|n| core(n))
        .filter(|c| !c.is_empty())
        .collect();
    b.aliases.iter().any(|n| {
        let c = core(n);
        !c.is_empty() && cores_a.contains(&c)
    })
}

/// Title words that mark a derived version: the learned matcher's title
/// markers (`MARKER_PATTERNS` in `../learned-matcher`) minus the ones an
/// original carries too (MV, full version, remaster, "ver.").
static VERSION_MARKER: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)\blive\b|ライブ|生歌|remix|リミックス|\bmix\)|bootleg|instrumental|\binst\b|inst\.|インスト|off ?vocal|karaoke|カラオケ|backing track|acoustic|アコースティック|unplugged|\bcover\b|カバー|歌ってみた|歌わせていただきました|tv ?size|short ?ver|cut ?ver|one chorus|ショート|arrange|アレンジ|\bedit\b|a ?cappella|アカペラ|\bdemo\b",
    )
    .expect("version marker pattern")
});

/// The side of a pair whose names carry a version marker, when only one
/// does.
fn marked_side(a: &EntryInfo, b: &EntryInfo) -> Option<i64> {
    let marked = |e: &EntryInfo| e.aliases.iter().any(|name| VERSION_MARKER.is_match(name));
    match (marked(a), marked(b)) {
        (true, false) => Some(a.entry_id),
        (false, true) => Some(b.entry_id),
        _ => None,
    }
}

/// An identity cluster as one entry, for the edition pass
/// (`docs/plan-two-pass-softmatch.md`, "Merged cluster views"): the union of
/// its members' attribute sets, under the cluster's id `id`.
fn merged_view(id: i64, members: &[&EntryInfo]) -> EntryInfo {
    fn union<T: Ord + Clone>(members: &[&EntryInfo], field: impl Fn(&EntryInfo) -> &[T]) -> Vec<T> {
        dedup_sorted(
            members
                .iter()
                .flat_map(|e| field(e).iter().cloned())
                .collect(),
        )
    }
    let sourced_aliases = canon_sourced_aliases(
        members
            .iter()
            .flat_map(|e| e.sourced_aliases.iter().cloned())
            .collect(),
    );
    let entry_type = members
        .iter()
        .find(|e| e.entry_id == id)
        .or(members.first())
        .map(|e| e.entry_type.clone())
        .unwrap_or_default();
    EntryInfo {
        entry_id: id,
        entry_type,
        pairs: union(members, |e| &e.pairs),
        aliases: derive_aliases(&sourced_aliases),
        best_title: pick_best_title(&sourced_aliases),
        durations: union(members, |e| &e.durations),
        release_dates: union(members, |e| &e.release_dates),
        release_types: union(members, |e| &e.release_types),
        primary_types: union(members, |e| &e.primary_types),
        songs: union(members, |e| &e.songs),
        peer_entry_ids: union(members, |e| &e.peer_entry_ids),
        track_positions: union(members, |e| &e.track_positions),
        child_entry_ids: union(members, |e| &e.child_entry_ids),
        sourced_aliases,
        members: dedup_sorted(members.iter().map(|e| e.entry_id).collect()),
    }
}

/// Why `EditionParents` refused a learned edition edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EditionSkip {
    /// The two sides are already one song.
    SameSong,
    /// A `different_song` row keeps their songs apart.
    Blocked,
    /// The derived side already has a parent.
    SlotTaken,
    /// The derived side is a known original.
    Original,
    /// Neither side carries a directional signal (no free-slot fallback).
    Undirected,
    /// Attaching here would exceed the learned star-depth firewall.
    DepthCap,
}

/// The one-parent + star-depth firewall for learned edition edges
/// (`docs/plan-two-pass-softmatch.md`, softmatch v20). Each identity component
/// derives from at most one parent, known originals take none, undirected
/// learned proposals are refused (no arbitrary free-slot fallback), and learned
/// chains are capped at depth 1 (depth 2 only for same-artist or exact-core
/// explicit transformations). Trusted (provider, manual) rows fill parent
/// slots, may give a component several parents, and are never refused.
///
/// Ids are identity-canonical, as of when the slots were loaded; `merge`
/// follows identity merges made since.
pub(crate) struct EditionParents {
    songs: SongGroups,
    /// Component merged since loading -> the component that holds its slot.
    merged: HashMap<i64, i64>,
    taken: HashSet<i64>,
    /// Learned parent pointers (`child -> parent`) over canonical ids.
    learned_parent: HashMap<i64, i64>,
    originals: HashSet<i64>,
}

impl EditionParents {
    fn find(&self, mut id: i64) -> i64 {
        while let Some(&next) = self.merged.get(&id) {
            id = next;
        }
        id
    }

    fn is_original(&self, id: i64) -> bool {
        self.originals.contains(&self.find(id))
    }

    fn is_free(&self, id: i64) -> bool {
        let id = self.find(id);
        !self.originals.contains(&id) && !self.taken.contains(&id)
    }

    /// Learned chain depth of `id` (0 = root or trusted-only node; 1 = child of
    /// a root via a learned edge; 2+ = deeper). Bounded walk prevents cycles.
    fn learned_depth(&self, id: i64) -> usize {
        let mut cur = self.find(id);
        let mut depth = 0usize;
        while let Some(&parent) = self.learned_parent.get(&cur) {
            let next = self.find(parent);
            if next == cur || depth >= 4 {
                return depth.max(2);
            }
            depth += 1;
            cur = next;
        }
        depth
    }

    /// The side of an edition edge between `a` and `b` that would take the
    /// other as its parent, or why the edge is refused. The derived side must
    /// come from an explicit signal: `derived`, a known original on the other
    /// side, a single-side version marker (`marked`), or a ≥1-year release gap
    /// (`later`). Undirected pairs are refused (`EditionSkip::Undirected`) and
    /// chains deeper than the star firewall are refused (`EditionSkip::DepthCap`).
    fn child(
        &mut self,
        a: i64,
        b: i64,
        derived: Option<i64>,
        marked: Option<i64>,
        later: Option<i64>,
        allow_depth2: bool,
    ) -> Result<i64, EditionSkip> {
        if self.songs.same(a, b) {
            return Err(EditionSkip::SameSong);
        }
        if self.songs.blocker(a, b).is_some() {
            return Err(EditionSkip::Blocked);
        }
        let original_side = match (self.is_original(a), self.is_original(b)) {
            (true, false) => Some(b),
            (false, true) => Some(a),
            _ => None,
        };
        let Some(child) = derived.or(original_side).or(marked).or(later) else {
            return Err(EditionSkip::Undirected);
        };
        if self.is_original(child) {
            return Err(EditionSkip::Original);
        }
        if !self.is_free(child) {
            return Err(EditionSkip::SlotTaken);
        }
        let parent = if child == a { b } else { a };
        let parent_depth = self.learned_depth(parent);
        if parent_depth >= 2 || (parent_depth == 1 && !allow_depth2) {
            return Err(EditionSkip::DepthCap);
        }
        Ok(child)
    }

    /// Records an edge `child` accepted: its slot is taken, its learned parent
    /// is tracked for the star-depth firewall, and the songs are joined.
    fn add_edge(&mut self, a: i64, b: i64, child: i64) {
        let parent = if child == a { b } else { a };
        let (child_c, parent_c) = (self.find(child), self.find(parent));
        self.taken.insert(child_c);
        if child_c != parent_c {
            self.learned_parent.insert(child_c, parent_c);
        }
        let _ = self.songs.join(a, b);
    }

    /// Records an identity merge: the merged component keeps a slot taken
    /// by either side (both parents stay, see the plan) and is an original
    /// when either side was.
    fn merge(&mut self, a: i64, b: i64) {
        // A blocked merge is still a merge (identity wins).
        let _ = self.songs.join(a, b);
        let (a, b) = (self.find(a), self.find(b));
        if a == b {
            return;
        }
        let (root, other) = (a.min(b), a.max(b));
        self.merged.insert(other, root);
        if self.taken.remove(&other) {
            self.taken.insert(root);
        }
        if let Some(p) = self.learned_parent.remove(&other) {
            self.learned_parent.entry(root).or_insert(p);
        }
        if self.originals.remove(&other) {
            self.originals.insert(root);
        }
    }
}

/// What `edition_parent_repairs` decided for the stored learned edition
/// rows.
#[derive(Default)]
pub struct EditionParentRepairs {
    /// Rows kept, each with the endpoint to record as `slot_child` when the
    /// row names no direction of its own.
    pub kept: Vec<(RelationRow, Option<i64>)>,
    /// Rows the one-parent rule refuses, to delete.
    pub dropped: Vec<(RelationRow, EditionSkip)>,
    /// Edition group sizes in identity components, largest first: before,
    /// and with only the kept rows.
    pub sizes_before: Vec<usize>,
    pub sizes_after: Vec<usize>,
}

/// Replays the enabled learned edition rows through `EditionParents`, the
/// way `score_candidates` would write them today: trusted rows, tombstones
/// and `different_song` blocks first, then learned rows strongest first.
/// For rows written before the rule existed.
pub async fn edition_parent_repairs(db: &MusicDb) -> anyhow::Result<EditionParentRepairs> {
    let identity = db.soft_identity_projection().await?;
    let rows = db.song_relations().await?;
    let is_learned = |row: &RelationRow| {
        row.enabled && EDITION_KINDS.contains(&row.kind.as_str()) && !is_trusted_origin(&row.origin)
    };
    let (mut learned, base): (Vec<_>, Vec<_>) = rows.iter().cloned().partition(is_learned);
    let group_sizes = |rows: &[RelationRow]| {
        let editions = EditionProjection::build(&identity, rows.iter().cloned());
        let mut sizes: Vec<usize> = editions.members_by_group.values().map(Vec::len).collect();
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        sizes
    };
    let sizes_before = group_sizes(&rows);

    let known = KnownRelations::build(identity.clone(), base.clone());
    let mut parents = known.edition_parents();
    let entries = build_entry_infos(db).await?;
    learned.sort_by_cached_key(|row| {
        let original = parents.is_original(known.canon(row.entry_a))
            || parents.is_original(known.canon(row.entry_b));
        (
            !original,
            std::cmp::Reverse((row.confidence * 1e6) as i64),
            candidate_pair(row.entry_a, row.entry_b),
            row.kind.clone(),
        )
    });

    let mut repairs = EditionParentRepairs {
        sizes_before,
        ..Default::default()
    };
    for row in learned {
        let (a, b) = (known.canon(row.entry_a), known.canon(row.entry_b));
        if a == b {
            repairs.kept.push((row, None));
            continue;
        }
        let extra: Option<serde_json::Value> = row
            .extra
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok());
        let derived = extra
            .as_ref()
            .and_then(extra_derived_entry)
            .map(|id| known.canon(id))
            .filter(|&id| id == a || id == b);
        let xform = extra.as_ref().and_then(|e| {
            extra_objects(e)
                .into_iter()
                .find_map(|o| o.get("transformation")?.as_str().map(str::to_owned))
        });
        let (marked, later, d2) = match (entries.get(&row.entry_a), entries.get(&row.entry_b)) {
            (Some(ea), Some(eb)) => (
                marked_side(ea, eb).map(|id| known.canon(id)),
                later_released(ea, eb).map(|id| known.canon(id)),
                allow_depth2(ea, eb, xform.as_deref()),
            ),
            _ => (None, None, false),
        };
        match parents.child(a, b, derived, marked, later, d2) {
            Ok(child) => {
                parents.add_edge(a, b, child);
                let record =
                    derived
                        .is_none()
                        .then_some(if child == a { row.entry_a } else { row.entry_b });
                repairs.kept.push((row, record));
            }
            Err(skip) => repairs.dropped.push((row, skip)),
        }
    }
    let after: Vec<RelationRow> = base
        .into_iter()
        .chain(repairs.kept.iter().map(|(row, _)| row.clone()))
        .collect();
    repairs.sizes_after = group_sizes(&after);
    Ok(repairs)
}

/// Confidence of a MERGE from the whole-album step.
const ALBUM_CONFIDENCE: f64 = 0.97;

/// A pair to score and the channels that found it.
type ToScore = (Arc<EntryInfo>, Arc<EntryInfo>, Option<ChannelMask>);

/// The `page_rules` of one scoring run: which entries are database pages
/// only, and what they may join.
struct PageBridges<'a> {
    db: &'a MusicDb,
    providers: &'a [Arc<dyn FetchProvider>],
    identity: &'a SoftIdentityProjection,
    /// Entries that are nothing but pages.
    pages: HashSet<i64>,
    /// Members of the clusters this run's merges made.
    joined: HashMap<i64, Vec<i64>>,
    /// Entry pairs held for review, by this run or an earlier one.
    held: Vec<(i64, i64)>,
    /// Page merges refused because a better one, or none, is to be made.
    passed_over: HashMap<usize, &'static str>,
}

impl<'a> PageBridges<'a> {
    async fn load(
        db: &'a MusicDb,
        providers: &'a [Arc<dyn FetchProvider>],
        identity: &'a SoftIdentityProjection,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            db,
            providers,
            identity,
            pages: db.page_only_entries(None).await?,
            joined: HashMap::new(),
            held: db
                .held_identities()
                .await?
                .into_iter()
                .map(|h| (h.entry_a, h.entry_b))
                .collect(),
            passed_over: HashMap::new(),
        })
    }

    fn members(&self, cluster: i64) -> Vec<i64> {
        self.joined
            .get(&cluster)
            .or_else(|| self.identity.members_by_component.get(&cluster))
            .cloned()
            .unwrap_or_else(|| vec![cluster])
    }

    fn only_pages(&self, cluster: i64) -> bool {
        self.members(cluster)
            .iter()
            .all(|id| self.pages.contains(id))
    }

    fn join(&mut self, into: i64, from: i64) {
        let mut members = self.members(into);
        members.extend(self.members(from));
        members.sort_unstable();
        members.dedup();
        self.joined.insert(into, members);
    }

    /// Moves the merges that would attach a group of pages to a song or
    /// artist to the end of `merges`, keeping their order; returns how many
    /// there are.
    fn order_attaches_last(
        &self,
        merges: &mut [usize],
        pairs: &[ToScore],
        canon: impl Fn(i64) -> i64,
    ) -> usize {
        let attaches = |&i: &usize| {
            let (a, b, _) = &pairs[i];
            let (a, b) = (canon(a.entry_id), canon(b.entry_id));
            self.only_pages(a) != self.only_pages(b)
        };
        merges.sort_by_key(attaches);
        merges.iter().filter(|i| attaches(i)).count()
    }

    /// Picks the song or artist each group of pages attaches to and passes
    /// over every other: a page joins one.
    /// Among artists it must be tied to it by an account or a song, unless it
    /// is the only one it could be.
    async fn choose(
        &mut self,
        merges: &mut [usize],
        pairs: &[ToScore],
        confidence: impl Fn(usize) -> f64,
        find: &mut impl FnMut(i64) -> i64,
    ) -> anyhow::Result<()> {
        // Tie, title, length closeness, confidence, the older entry.
        type Rank = (u8, bool, i64, i64, std::cmp::Reverse<i64>);
        let mut candidates: BTreeMap<i64, Vec<(Rank, i64, usize)>> = BTreeMap::new();
        for &i in merges.iter() {
            let (a, b, _) = &pairs[i];
            let (ra, rb) = (find(a.entry_id), find(b.entry_id));
            let (page, other, page_entry, entry) = match (self.only_pages(ra), self.only_pages(rb))
            {
                (true, false) => (ra, rb, a, b),
                (false, true) => (rb, ra, b, a),
                _ => continue,
            };
            let artist = entry.entry_type == "artist";
            let tie = if artist {
                let left = ArtistSide::load(self.db, &self.members(page)).await?;
                let right = ArtistSide::load(self.db, &self.members(other)).await?;
                page_rules::artist_tie(self.db, &left, &right).await?
            } else if self
                .refusal(&entry.entry_type, page, other)
                .await?
                .is_some()
            {
                continue;
            } else {
                0
            };
            let off = page_entry
                .durations
                .iter()
                .flat_map(|x| entry.durations.iter().map(move |y| (x - y).abs()))
                .min();
            let rank = (
                tie,
                page_rules::title_agrees(&page_entry.aliases, &entry.aliases),
                if artist {
                    0
                } else {
                    -off.unwrap_or(i64::MAX / 2) / 1000
                },
                (confidence(i) * 1e6) as i64,
                std::cmp::Reverse(if artist { 0 } else { other }),
            );
            candidates.entry(page).or_default().push((rank, other, i));
        }
        for (page, mut found) in candidates {
            found.sort_by(|a, b| b.0.cmp(&a.0).then(a.2.cmp(&b.2)));
            let artist = pairs[found[0].2].0.entry_type == "artist";
            // Those it could be, the ones held for it before among them.
            let mut others: HashSet<i64> = found.iter().map(|f| f.1).collect();
            for &(a, b) in &self.held {
                let (a, b) = (find(a), find(b));
                for (x, y) in [(a, b), (b, a)] {
                    if x == page && !self.only_pages(y) {
                        others.insert(y);
                    }
                }
            }
            let best = found[0].0;
            let undecided = artist
                && ((best.0 == 0 && others.len() > 1)
                    || found.iter().any(|f| f.1 != found[0].1 && f.0 == best));
            for &(_, other, i) in &found {
                if undecided {
                    self.passed_over
                        .insert(i, "the page could be any of several artists");
                } else if other != found[0].1 {
                    self.passed_over
                        .insert(i, "the page is joined to a better match");
                }
            }
        }
        Ok(())
    }

    /// Why clusters `a` and `b` must not be merged on their own.
    async fn refusal(&self, entry_type: &str, a: i64, b: i64) -> anyhow::Result<Option<String>> {
        let (pages_a, pages_b) = (self.only_pages(a), self.only_pages(b));
        let (page, other, other_is_pages) = match (pages_a, pages_b) {
            (false, false) => return Ok(None),
            (true, _) => (a, b, pages_b),
            (false, true) => (b, a, false),
        };
        match entry_type {
            "track" => {
                page_rules::track_refusal(
                    self.db,
                    self.providers,
                    &self.members(page),
                    &self.members(other),
                    other_is_pages,
                )
                .await
            }
            _ => Ok(None),
        }
    }

    /// Why the merge of pair `i`, joining `ra` and `rb`, must not be made.
    async fn verdict(
        &self,
        i: usize,
        (a, b, _): &ToScore,
        ra: i64,
        rb: i64,
    ) -> anyhow::Result<Option<String>> {
        let (pages_a, pages_b) = (self.only_pages(ra), self.only_pages(rb));
        // Two songs or artists: only what they are by themselves joins them.
        if !pages_a && !pages_b {
            return Ok(
                (self.pages.contains(&a.entry_id) || self.pages.contains(&b.entry_id))
                    .then(|| "only a database page connects them".to_string()),
            );
        }
        if pages_a != pages_b {
            if let Some(&why) = self.passed_over.get(&i) {
                return Ok(Some(why.to_string()));
            }
            let held = self
                .held
                .iter()
                .any(|&(x, y)| candidate_pair(x, y) == candidate_pair(a.entry_id, b.entry_id));
            if held {
                return Ok(Some("held for review before".to_string()));
            }
        }
        self.refusal(&a.entry_type, ra, rb).await
    }
}

/// The guard over every track cluster a MERGE verdict touches.
async fn track_merge_guard<T>(
    db: &MusicDb,
    known: &KnownRelations,
    entries: &HashMap<i64, EntryInfo>,
    scored: &[(Arc<EntryInfo>, Arc<EntryInfo>, T)],
    verdicts: &[Scored],
    merges: &[usize],
    pages: &HashSet<i64>,
) -> anyhow::Result<MergeGuard> {
    let mut guard = MergeGuard::default();
    for &i in merges {
        let (a, b, _) = &scored[i];
        if a.entry_type != "track" {
            continue;
        }
        for id in [a.entry_id, b.entry_id] {
            let root = known.canon(id);
            match known.identity.members_by_component.get(&root) {
                Some(members) => guard.cluster(root, members),
                None => guard.cluster(root, &[id]),
            }
        }
    }
    let ids: HashSet<i64> = guard.entries().collect();
    for ((a, b, _), scored) in scored.iter().zip(verdicts) {
        let same = match scored.verdict {
            Verdict::Merge { .. } => true,
            Verdict::Distinct | Verdict::Relate { .. } => false,
            Verdict::Defer { .. } => continue,
        };
        // A database page has no say in whether two others are one song.
        if ids.contains(&a.entry_id)
            && ids.contains(&b.entry_id)
            && !pages.contains(&a.entry_id)
            && !pages.contains(&b.entry_id)
        {
            guard.vote(a.entry_id, b.entry_id, same);
        }
    }
    let missing: Vec<i64> = ids
        .iter()
        .copied()
        .filter(|id| !entries.contains_key(id))
        .collect();
    let loaded = entry_infos_by_ids(db, &missing).await?;
    let mut entry_of: HashMap<&Pair, i64> = HashMap::new();
    for &id in &ids {
        if let Some(e) = entries.get(&id).or_else(|| loaded.get(&id)) {
            guard.titles(id, e.aliases.iter().map(|t| normalize(t)));
            // Only entries on a release have a slot to look up.
            if !e.track_positions.is_empty() {
                entry_of.extend(e.pairs.iter().map(|p| (p, id)));
            }
        }
    }
    let pairs: Vec<Pair> = entry_of.keys().map(|&p| p.clone()).collect();
    for row in db.child_rows_for_child_pairs(&pairs).await? {
        let child = (row.child_source, row.child_identifier);
        if let (Some(&id), Some(track)) = (entry_of.get(&child), row.track_no) {
            let disc = (
                (row.parent_source, row.parent_identifier),
                row.disc_no.unwrap_or(1),
            );
            guard.slot(id, disc, track);
        }
    }
    Ok(guard)
}

/// Score candidate pairs with cascade: after each merge, update the winner's
/// `EntryInfo` in memory, re-embed it if its title changed, and seed new KNN
/// candidates for it into the work queue. This converges to a fixed point within
/// a single call without re-scanning the full entry set.
///
/// `focus` restricts the initial seeding to a subset of entries (used by the
/// incremental import path); merge cascades from those seeds are unrestricted.
///
/// `precomputed`, when set, is the candidate/channel map the caller already
/// retrieved from the DB (see `generate_focused_candidates`) — skips the
/// in-memory `generate_bounded_candidates` scan and `EmbeddingKnn` build
/// entirely, since both would otherwise materialize the full library that
/// `entries` (deliberately just focus ∪ candidates for this path) doesn't have.
/// Returns `[merge, relate, distinct, defer]` counts per entry type.
#[allow(clippy::too_many_arguments)]
async fn score_candidates(
    db: &MusicDb,
    entries: HashMap<i64, EntryInfo>,
    focus: Option<&HashSet<i64>>,
    ctx: &ScriptCtx<'_>,
    known: &KnownRelations,
    barrier: &HashMap<Pair, crate::pipeline::dedup::AnchorId>,
    exclusions: &[(String, String)],
    config: &SoftMatchConfig,
    embed_cache: Option<&EmbeddingCache>,
    precomputed: Option<CandidateChannels>,
    album: &[(i64, i64)],
    providers: &[Arc<dyn FetchProvider>],
) -> anyhow::Result<HashMap<String, [usize; 4]>> {
    let soft_identity = &known.identity;
    let mut stats: HashMap<String, [usize; 4]> = HashMap::new();

    // `queued` tracks every pair ever added to `work_queue` or already decided,
    // preventing duplicates. No softmatch verdict physically removes an entry
    // from `entries` any more (MERGE is soft — see `SoftMatchConfig::apply_relates`),
    // so unlike the entry-merging era there is no rerouting/re-queueing to do here.
    // The focused/online path already did retrieval against the DB (see
    // `generate_focused_candidates`) and hands us the finished channel map —
    // recomputing it here in memory would silently fall back to seeing only
    // `entries` (focus ∪ discovered candidates) instead of the full library,
    // which would look like it worked while actually missing most matches.
    let used_precomputed = precomputed.is_some();
    let mut candidate_channels = match precomputed {
        Some(channels) => channels,
        None => generate_bounded_candidates(
            &entries,
            focus,
            config.candidate_max_block,
            config.candidate_ngram_k,
        ),
    };
    // Tracks the whole-album step aligned are candidates whatever the
    // retrieval found; their verdict is set below.
    let album_pairs: HashSet<(i64, i64)> = album
        .iter()
        .map(|&(a, b)| candidate_pair(a, b))
        .filter(|(a, b)| a != b && entries.contains_key(a) && entries.contains_key(b))
        .collect();
    for &pair in &album_pairs {
        candidate_channels.entry(pair).or_default().insert("album");
    }
    let mut queued: HashSet<(i64, i64)> = candidate_channels.keys().copied().collect();
    let mut lexical_pairs: Vec<(i64, i64)> = queued.iter().copied().collect();
    lexical_pairs.sort_unstable();
    let mut work_queue: VecDeque<(i64, i64)> = lexical_pairs.into();
    info!(
        "Bounded lexical/structural retrieval: {} candidate pair(s)",
        work_queue.len()
    );

    // Seed the queue from the focused entries (or all entries for a full scan).
    // The precomputed path already ran semantic retrieval per focus entry via
    // direct indexed KNN queries (see `generate_focused_candidates`), so an
    // in-RAM `EmbeddingKnn` — exact all-pairs neighbours over every vector in
    // the library — is only worth its build cost for a full scan that's going
    // to touch most of the library anyway.
    let seed_ids: Vec<i64> = match focus {
        Some(f) => f.iter().copied().collect(),
        None => entries.keys().copied().collect(),
    };
    if !used_precomputed {
        let knn_k = config.embed_k * config.embed_max_pages.max(1);
        let ann_index = embed_cache
            .map(|c| EmbeddingKnn::build(c, knn_k))
            .transpose()?;
        if let Some(ann) = &ann_index {
            for id in seed_ids {
                if let Some(entry) = entries.get(&id) {
                    let pairs = generate_semantic_candidates_for_entry(
                        entry,
                        &entries,
                        ann,
                        config.embed_k,
                        config.embed_sim_threshold,
                        config.embed_max_pages,
                        &mut queued,
                        &mut candidate_channels,
                    );
                    work_queue.extend(pairs);
                }
            }
        } else {
            info!("Semantic blocking disabled; using lexical/structural candidates only.");
        }
    }
    info!("Initial queue: {} candidate pair(s)", work_queue.len());

    // Sequential pre-filter: soft-identity/barrier skips are cheap and local
    // (no network/DB round trip), and write their own CSV row immediately.
    // Only pairs that need real scoring proceed to the concurrent phase below.
    // Entries are shared (`Arc`) between the pairs that reference them and the
    // script, instead of cloned per pair.
    let mut shared: HashMap<i64, Arc<EntryInfo>> = HashMap::new();
    let mut share = |id: i64| -> Option<Arc<EntryInfo>> {
        if let Some(e) = shared.get(&id) {
            return Some(Arc::clone(e));
        }
        let e = Arc::new(entries.get(&id)?.clone());
        shared.insert(id, Arc::clone(&e));
        Some(e)
    };
    let mut to_score: Vec<(Arc<EntryInfo>, Arc<EntryInfo>, Option<ChannelMask>)> = Vec::new();
    let (mut soft_same, mut related, mut soft_different, mut barred) = (0usize, 0, 0, 0);
    let mut excluded = 0usize;
    while let Some((id_a, id_b)) = work_queue.pop_front() {
        let (ea, eb) = match (share(id_a), share(id_b)) {
            (Some(a), Some(b)) => (a, b),
            _ => continue,
        };

        // Excluded entries (e.g. a local namespace with `soft_match: false`)
        // are authored: their files define identity and originals.
        if is_excluded(&ea, exclusions) || is_excluded(&eb, exclusions) {
            excluded += 1;
            continue;
        }
        if soft_identity.are_same(id_a, id_b) {
            soft_same += 1;
            continue;
        }
        if known.already_related(id_a, id_b) {
            related += 1;
            continue;
        }
        if soft_identity.are_different(id_a, id_b) {
            soft_different += 1;
            continue;
        }
        if barrier_blocks(&ea.pairs, &eb.pairs, barrier) {
            barred += 1;
            continue;
        }

        let channels = candidate_channels.get(&(id_a, id_b)).copied();
        to_score.push((ea, eb, channels));
    }
    info!(
        "Skipped {} candidate pair(s) before scoring: {soft_same} already linked, \
         {related} already related, {soft_different} marked different, \
         {barred} behind a dedup barrier, {excluded} excluded from soft-dedup",
        soft_same + related + soft_different + barred + excluded
    );

    let total_scored = to_score.len();
    let scored_entries: Vec<&Arc<EntryInfo>> =
        to_score.iter().flat_map(|(a, b, _)| [a, b]).collect();
    let progress = config.progress.as_deref();
    prepare_entries(ctx, &scored_entries, progress);

    // Pass 1, identity (docs/plan-two-pass-softmatch.md): the script's
    // verdicts on entry pairs, then its `refine` pass. Only MERGE verdicts
    // are applied here; a RELATE or DEFER nominates the pair's two identity
    // clusters for the edition pass.
    ctx.set_phase("identity");
    report(
        progress,
        ImportPhase::Scoring {
            total: total_scored,
        },
    );
    let mut verdicts = script_verdicts(ctx, &to_score);
    refine_verdicts(
        ctx,
        &to_score,
        &mut verdicts,
        &|id| known.canon(id),
        progress,
    );
    let mut verdicts = verdicts
        .into_iter()
        .collect::<anyhow::Result<Vec<Scored>>>()?;
    // The same tracklist settles what the titles could not.
    let mut album_slots: HashSet<usize> = HashSet::new();
    for (i, (a, b, _)) in to_score.iter().enumerate() {
        if album_pairs.contains(&candidate_pair(a.entry_id, b.entry_id)) {
            album_slots.insert(i);
            if !matches!(verdicts[i].verdict, Verdict::Merge { .. }) {
                verdicts[i] = Scored {
                    verdict: Verdict::Merge {
                        confidence: ALBUM_CONFIDENCE,
                        reason: "album: same tracklist".into(),
                    },
                    origin: "album".into(),
                    model_version: None,
                    map: RhaiMap::new(),
                };
            }
        }
    }

    fn count(stats: &mut HashMap<String, [usize; 4]>, entry_type: &str, verdict: &Verdict) {
        let counters = stats.entry(entry_type.to_owned()).or_insert([0; 4]);
        match verdict {
            Verdict::Merge { .. } => counters[0] += 1,
            Verdict::Relate { .. } => counters[1] += 1,
            Verdict::Distinct => counters[2] += 1,
            Verdict::Defer { .. } => counters[3] += 1,
        }
    }
    let strength = |verdict: &Verdict| std::cmp::Reverse((verdict.confidence() * 1e6) as i64);

    let mut pages = PageBridges::load(db, providers, soft_identity).await?;
    let canon = |id| known.canon(id);
    let mut run = RunIdentity {
        canon: &canon,
        merged: HashMap::new(),
    };
    let mut parents = known.edition_parents();
    let mut merges: Vec<usize> = (0..verdicts.len())
        .filter(|&i| matches!(verdicts[i].verdict, Verdict::Merge { .. }))
        .collect();
    merges.sort_by_key(|&i| {
        let (a, b, _) = &to_score[i];
        (
            strength(&verdicts[i].verdict),
            candidate_pair(a.entry_id, b.entry_id),
        )
    });
    let mut apart = ClusterBlocks::new(soft_identity);
    let mut blocked = 0usize;
    let mut guard = track_merge_guard(
        db,
        known,
        &entries,
        &to_score,
        &verdicts,
        &merges,
        &pages.pages,
    )
    .await?;
    let (mut same_disc, mut outvoted) = (0usize, 0usize);
    // What attaches a database page goes last, so that it can't stand between
    // two songs or artists this run joins by themselves.
    let waiting = pages.order_attaches_last(&mut merges, &to_score, |id| known.canon(id));
    let first_waiting = merges.len() - waiting;
    for done in 0..merges.len() {
        if done == first_waiting {
            pages
                .choose(
                    &mut merges[done..],
                    &to_score,
                    |i| verdicts[i].verdict.confidence(),
                    &mut |id| run.find(id),
                )
                .await?;
        }
        let i = merges[done];
        if done % APPLY_REPORT_EVERY == 0 {
            report(
                progress,
                ImportPhase::Applying {
                    done,
                    total: merges.len(),
                },
            );
        }
        let (ea, eb, channels) = &to_score[i];
        let (ra, rb) = (run.find(ea.entry_id), run.find(eb.entry_id));
        // Merges come strongest first, so the one that would complete a path
        // between two entries kept apart is the weakest link on it.
        if ra != rb && apart.between(ra, rb) {
            blocked += 1;
            verdicts[i].verdict = Verdict::Distinct;
            continue;
        }
        // The votes against an album merge are the title-based verdicts it
        // overrides.
        if ra != rb
            && let Some(objection) = guard.objection(ra, rb)
            && !(album_slots.contains(&i) && matches!(objection, Objection::Outvoted { .. }))
        {
            tracing::debug!(
                "Not merging entry {} and {}: {objection:?}",
                ea.entry_id,
                eb.entry_id
            );
            verdicts[i].verdict = match objection {
                Objection::SameDisc(..) => {
                    same_disc += 1;
                    Verdict::Distinct
                }
                Objection::Outvoted { .. } => {
                    outvoted += 1;
                    Verdict::Defer {
                        confidence: verdicts[i].verdict.confidence(),
                        reason: "outvoted by the clusters' other pairs".into(),
                    }
                }
            };
            continue;
        }
        if ra != rb
            && let Some(why) = pages.verdict(i, &to_score[i], ra, rb).await?
        {
            let confidence = verdicts[i].verdict.confidence();
            let pair = candidate_pair(ea.entry_id, eb.entry_id);
            if !pages
                .held
                .iter()
                .any(|&(a, b)| candidate_pair(a, b) == pair)
            {
                pages.held.push(pair);
                info!(
                    "Held for review: entry {} and {}: {why}",
                    ea.entry_id, eb.entry_id
                );
                if config.apply_relates {
                    db.hold_identity(ea.entry_id, eb.entry_id, confidence, &why)
                        .await?;
                }
            }
            verdicts[i].verdict = Verdict::Defer {
                confidence,
                reason: why,
            };
            continue;
        }
        let scored = verdicts[i].clone();
        let verdict = apply_candidate(db, ea, eb, channels.as_ref(), scored, None, config).await?;
        if let Verdict::Merge { .. } = verdict {
            parents.merge(known.canon(ea.entry_id), known.canon(eb.entry_id));
            run.union(ea.entry_id, eb.entry_id);
            let root = run.find(ea.entry_id);
            pages.join(root, if root == ra { rb } else { ra });
            apart.join(root, if root == ra { rb } else { ra });
            guard.join(root, if root == ra { rb } else { ra });
        }
        count(&mut stats, &ea.entry_type, &verdict);
    }
    if blocked > 0 {
        info!("{blocked} merge(s) dropped: they would join entries kept apart");
    }
    if same_disc + outvoted > 0 {
        info!(
            "Merge guard: {same_disc} merge(s) of two songs on one disc dropped, \
             {outvoted} outvoted by their clusters' other pairs"
        );
    }
    for ((ea, _, _), scored) in to_score.iter().zip(&verdicts) {
        if matches!(scored.verdict, Verdict::Distinct | Verdict::Defer { .. }) {
            count(&mut stats, &ea.entry_type, &scored.verdict);
        }
    }

    // Pass 2, editions: each nominated pair of clusters once, rescored as
    // merged views. A cluster pair already one song (or kept apart by a
    // `different_song` row) can't take an edition edge, so it isn't
    // rescored.
    let related: HashSet<(i64, i64)> = known.related.iter().map(|&(a, b)| run.key(a, b)).collect();
    let rejected: HashSet<(i64, i64)> =
        known.rejected.iter().map(|&(a, b)| run.key(a, b)).collect();
    #[derive(Default)]
    struct Nominee {
        channels: Option<ChannelMask>,
        /// The strongest member pair, RELATE before DEFER, by index into
        /// `to_score`.
        best: Option<usize>,
        /// The strongest RELATE `refine` gave a member pair (Jev's), by
        /// index into `to_score`.
        carried: Option<usize>,
    }
    let rank = |i: usize| {
        let verdict = &verdicts[i].verdict;
        (
            matches!(verdict, Verdict::Relate { .. }),
            (verdict.confidence() * 1e6) as i64,
        )
    };
    let mut nominees: BTreeMap<(i64, i64), Nominee> = BTreeMap::new();
    let (mut nominated, mut inside, mut already, mut tombstoned, mut one_song) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    for (i, ((ea, eb, channels), scored)) in to_score.iter().zip(&verdicts).enumerate() {
        if !matches!(
            scored.verdict,
            Verdict::Relate { .. } | Verdict::Defer { .. }
        ) {
            continue;
        }
        nominated += 1;
        let key = run.key(ea.entry_id, eb.entry_id);
        if key.0 == key.1 {
            inside += 1;
            continue;
        }
        if related.contains(&key) {
            already += 1;
            continue;
        }
        if rejected.contains(&key) {
            tombstoned += 1;
            continue;
        }
        if parents.songs.same(key.0, key.1) || parents.songs.blocker(key.0, key.1).is_some() {
            one_song += 1;
            continue;
        }
        let nominee = nominees.entry(key).or_default();
        if let Some(c) = channels {
            nominee.channels = Some(ChannelMask(nominee.channels.map_or(0, |m| m.0) | c.0));
        }
        if nominee.best.is_none_or(|j| rank(j) < rank(i)) {
            nominee.best = Some(i);
        }
        // A RELATE from outside the script's own model stands for its
        // clusters when the merged views find none.
        if matches!(scored.verdict, Verdict::Relate { .. })
            && scored.origin != "heuristic"
            && nominee
                .carried
                .is_none_or(|j| verdicts[j].verdict.confidence() < scored.verdict.confidence())
        {
            nominee.carried = Some(i);
        }
    }

    // Each nominated cluster's members: the stored components this run's
    // merges joined, and their stored members.
    let mut components: HashMap<i64, BTreeSet<i64>> = HashMap::new();
    for (ea, eb, _) in &to_score {
        for id in [ea.entry_id, eb.entry_id] {
            components
                .entry(run.find(id))
                .or_default()
                .insert(known.canon(id));
        }
    }
    let mut members: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for &(x, y) in nominees.keys() {
        for cluster in [x, y] {
            members.entry(cluster).or_insert_with(|| {
                components[&cluster]
                    .iter()
                    .flat_map(|c| {
                        soft_identity
                            .members_by_component
                            .get(c)
                            .cloned()
                            .unwrap_or_else(|| vec![*c])
                    })
                    .collect()
            });
        }
    }
    let missing: Vec<i64> = members
        .values()
        .flatten()
        .copied()
        .filter(|id| !shared.contains_key(id) && !entries.contains_key(id))
        .collect();
    let loaded = entry_infos_by_ids(db, &missing).await?;
    let info = |id: i64| {
        shared
            .get(&id)
            .map(|e| &**e)
            .or_else(|| entries.get(&id))
            .or_else(|| loaded.get(&id))
    };
    let mut views: HashMap<i64, Arc<EntryInfo>> = HashMap::new();
    for (&cluster, ids) in &members {
        let infos: Vec<&EntryInfo> = ids.iter().filter_map(|&id| info(id)).collect();
        let view = match infos.as_slice() {
            [] => continue,
            [one] if one.entry_id == cluster => shared
                .get(&cluster)
                .cloned()
                .unwrap_or_else(|| Arc::new((*one).clone())),
            _ => Arc::new(merged_view(cluster, &infos)),
        };
        views.insert(cluster, view);
    }
    /// Two views to score, and the cluster pair they stand for.
    type ClusterPair = (Arc<EntryInfo>, Arc<EntryInfo>, (i64, i64));
    let to_rescore: Vec<ClusterPair> = nominees
        .keys()
        .filter_map(|&(x, y)| Some((views.get(&x)?.clone(), views.get(&y)?.clone(), (x, y))))
        .collect();
    let merged_views = views.values().filter(|v| !v.members.is_empty()).count();

    ctx.set_phase("edition");
    let rescored_entries: Vec<&Arc<EntryInfo>> =
        to_rescore.iter().flat_map(|(a, b, _)| [a, b]).collect();
    prepare_entries(ctx, &rescored_entries, progress);
    report(
        progress,
        ImportPhase::Scoring {
            total: to_rescore.len(),
        },
    );
    let rescored = script_verdicts(ctx, &to_rescore)
        .into_iter()
        .collect::<anyhow::Result<Vec<Scored>>>()?;
    // The model reads direction badly off a merged view: its count features
    // and unioned version markers make a large cluster (usually the
    // original, with all its uploads) look derived. A merged view's RELATE
    // takes its direction and kind from its strongest member pair instead,
    // scored in the same phase on entry-sized views.
    let by_member: Vec<ClusterPair> = to_rescore
        .iter()
        .zip(&rescored)
        .filter(|((va, vb, _), scored)| {
            matches!(scored.verdict, Verdict::Relate { .. })
                && (!va.members.is_empty() || !vb.members.is_empty())
        })
        .filter_map(|((_, _, key), _)| {
            let (ea, eb, _) = &to_score[nominees[key].best?];
            Some((Arc::clone(ea), Arc::clone(eb), *key))
        })
        .collect();
    let member_verdicts: HashMap<(i64, i64), (usize, Scored)> = by_member
        .iter()
        .zip(script_verdicts(ctx, &by_member))
        .enumerate()
        .map(|(i, ((_, _, key), scored))| Ok((*key, (i, scored?))))
        .collect::<anyhow::Result<_>>()?;

    let (mut missed_merges, mut carried, mut member_direction) = (0usize, 0usize, 0usize);
    type Proposal<'a> = (
        &'a Arc<EntryInfo>,
        &'a Arc<EntryInfo>,
        Option<ChannelMask>,
        Scored,
    );
    let mut proposals: Vec<Proposal> = Vec::new();
    for ((va, vb, key), mut scored) in to_rescore.iter().zip(rescored) {
        let nominee = &nominees[key];
        match &mut scored.verdict {
            Verdict::Relate { metadata, .. } => {
                let (mut va, mut vb) = (va, vb);
                if let Some((i, member)) = member_verdicts.get(key) {
                    if let Verdict::Relate {
                        metadata: member_metadata,
                        ..
                    } = &member.verdict
                    {
                        // In the member pair's order: its `derived_side`
                        // refers to it.
                        if run.find(by_member[*i].0.entry_id) != key.0 {
                            (va, vb) = (vb, va);
                        }
                        *metadata = member_metadata.clone();
                        member_direction += 1;
                    }
                    // When the single member pair did not reach `Relate` (e.g.
                    // `Defer` because one unmerged pair scored below the relate
                    // cutoff), keep the merged view's `derived_side` rather
                    // than stripping it into an undirected `slot_child` row.
                }
                proposals.push((va, vb, nominee.channels, scored));
                continue;
            }
            // Identity is pass 1's: a merge here means it missed one.
            Verdict::Merge { .. } => missed_merges += 1,
            _ => {}
        }
        if let Some(i) = nominee.carried {
            // In the member pair's order: its `derived_side` refers to it.
            let (va, vb) = if run.find(to_score[i].0.entry_id) == key.0 {
                (va, vb)
            } else {
                (vb, va)
            };
            proposals.push((va, vb, nominee.channels, verdicts[i].clone()));
            carried += 1;
        }
    }
    info!(
        "Edition pass: {} cluster pair(s) ({merged_views} merged view(s)) from {nominated} \
         relate/defer entry pair(s); not rescored: {inside} inside one identity, \
         {already} already related, {tombstoned} rejected, {one_song} already one song or \
         blocked; {} relate(s), {carried} of them refine's, {member_direction} directed by a \
         member pair; {missed_merges} merge verdict(s) on merged views not applied",
        to_rescore.len(),
        proposals.len(),
    );

    // Edition verdicts that involve a song's original first, strongest
    // first: a new version then joins its song through the original, and a
    // later verdict pairing it with another version of the same song only
    // repeats that connection and is skipped.
    proposals.sort_by_cached_key(|(va, vb, _, scored)| {
        let rank = match &scored.verdict {
            Verdict::Relate { kind, .. } if EDITION_KINDS.contains(&kind.as_str()) => {
                let original = known.is_original(va.entry_id) || known.is_original(vb.entry_id);
                if original { 0 } else { 1 }
            }
            _ => 2,
        };
        (rank, strength(&scored.verdict))
    });
    let mut skipped: BTreeMap<EditionSkip, usize> = BTreeMap::new();
    let total_proposals = proposals.len();
    for (done, (va, vb, channels, scored)) in proposals.into_iter().enumerate() {
        if done % APPLY_REPORT_EVERY == 0 {
            report(
                progress,
                ImportPhase::Applying {
                    done,
                    total: total_proposals,
                },
            );
        }
        let (a, b) = (va.entry_id, vb.entry_id);
        let mut child = None;
        let mut slot_child = None;
        if let Verdict::Relate { kind, metadata, .. } = &scored.verdict
            && EDITION_KINDS.contains(&kind.as_str())
        {
            let derived = match metadata
                .as_ref()
                .and_then(|m| m.get("derived_side")?.as_str())
            {
                Some("a") => Some(a),
                Some("b") => Some(b),
                _ => None,
            };
            let xform = metadata
                .as_ref()
                .and_then(|m| m.get("transformation")?.as_str());
            let d2 = allow_depth2(va, vb, xform);
            match parents.child(
                a,
                b,
                derived,
                marked_side(va, vb),
                later_released(va, vb),
                d2,
            ) {
                Ok(c) => {
                    child = Some(c);
                    if derived.is_none() {
                        slot_child = Some(c);
                    }
                }
                Err(skip) => {
                    *skipped.entry(skip).or_default() += 1;
                    continue;
                }
            }
        }
        let verdict =
            apply_candidate(db, va, vb, channels.as_ref(), scored, slot_child, config).await?;
        if let Verdict::Relate { kind, .. } = &verdict {
            if let Some(child) = child
                && EDITION_KINDS.contains(&kind.as_str())
            {
                parents.add_edge(a, b, child);
            }
            count(&mut stats, &va.entry_type, &verdict);
        }
    }

    let skip = |reason| skipped.get(&reason).copied().unwrap_or(0);
    info!(
        "Scored {total_scored} candidate pair(s); skipped edition edge(s): {} inside one song, \
         {} across a different-song block, {} to a version that already has a parent, \
         {} deriving an original, {} undirected, {} exceeding star depth",
        skip(EditionSkip::SameSong),
        skip(EditionSkip::Blocked),
        skip(EditionSkip::SlotTaken),
        skip(EditionSkip::Original),
        skip(EditionSkip::Undirected),
        skip(EditionSkip::DepthCap),
    );
    Ok(stats)
}

/// Resolve a `derived_from` script's script-relative `"derived_side": "a"|"b"`
/// metadata into the two absolute entry ids the direction is actually about
/// (`derived_entry`/`source_entry`), and drop the transient `"a"`/`"b"` label
/// -- it would be ambiguous to a later reader once `entry_a`/`entry_b` have
/// been canonicalized to `(min(id), max(id))` by `upsert_relation_on`, which
/// has nothing to do with which side is the original vs. the transformation.
fn resolve_derived_side(extra: &mut serde_json::Value, ea_id: i64, eb_id: i64) {
    let Some(obj) = extra.as_object_mut() else {
        return;
    };
    let Some(side) = obj.remove("derived_side") else {
        return;
    };
    let (derived, source) = match side.as_str() {
        Some("a") => (ea_id, eb_id),
        Some("b") => (eb_id, ea_id),
        _ => return,
    };
    obj.insert("derived_entry".to_string(), serde_json::json!(derived));
    obj.insert("source_entry".to_string(), serde_json::json!(source));
}

/// A track longer than this is a stream or a long mix, not one song.
const LONG_FORM_MS: i64 = 20 * 60 * 1000;

/// Why an edition-kind relation between `a` and `b` would break "an edition
/// means the same song" (`docs/plan-multi-work-recordings.md`), or `None`
/// when it's plausible. Enforced on every script's verdict, since a single
/// wrong edition edge merges two songs' whole edition groups.
///
/// Deliberately no duration-ratio rule: shorts, TV-size cuts, rehearsal takes
/// and extended mixes are legitimately several times shorter or longer than
/// the song they're an edition of. Only containers of songs are refused.
fn edition_guard(a: &EntryInfo, b: &EntryInfo) -> Option<String> {
    [a, b]
        .into_iter()
        .filter(|e| e.entry_type == "track")
        .find_map(|e| {
            if e.songs.len() > 1 {
                Some(format!("entry {} is a multi-song recording", e.entry_id))
            } else if e.durations.iter().any(|&d| d > LONG_FORM_MS) {
                Some(format!("entry {} is long-form", e.entry_id))
            } else {
                None
            }
        })
}

/// Enabled heuristic/Jev edition-kind relations that break `edition_guard`,
/// with the reason. For repairing rows written before the guard existed;
/// provider and manual rows are left to their owners.
pub async fn edition_guard_violations(db: &MusicDb) -> anyhow::Result<Vec<(RelationRow, String)>> {
    let entries = build_entry_infos(db).await?;
    let mut violations = Vec::new();
    for relation in db.edition_relations().await? {
        if !relation.enabled || !matches!(relation.origin.as_str(), "heuristic" | "jev") {
            continue;
        }
        let (Some(a), Some(b)) = (
            entries.get(&relation.entry_a),
            entries.get(&relation.entry_b),
        ) else {
            continue;
        };
        if let Some(why) = edition_guard(a, b) {
            violations.push((relation, why));
        }
    }
    Ok(violations)
}

/// Emit one candidate pair's console log and apply its verdict's DB write
/// when `apply_relates` is set. `slot_child` is recorded on a relation (see
/// `extra_slot_child`). Returns the verdict so the caller can write its CSV
/// row and bump per-type stats.
async fn apply_candidate(
    db: &MusicDb,
    ea: &Arc<EntryInfo>,
    eb: &Arc<EntryInfo>,
    channels: Option<&ChannelMask>,
    scored: Scored,
    slot_child: Option<i64>,
    config: &SoftMatchConfig,
) -> anyhow::Result<Verdict> {
    let Scored {
        mut verdict,
        origin,
        model_version,
        ..
    } = scored;

    if let Verdict::Relate { kind, .. } = &verdict
        && EDITION_KINDS.contains(&kind.as_str())
        && let Some(why) = edition_guard(ea, eb)
    {
        info!(
            "Dropped {kind} relation between entry {} and {}: {why}",
            ea.entry_id, eb.entry_id
        );
        verdict = Verdict::Distinct;
    }

    match &verdict {
        Verdict::Distinct | Verdict::Defer { .. } => {}
        Verdict::Merge { confidence, reason } => {
            if config.verbose_decisions {
                println!("[MERGE] conf={:.2}  type={}", confidence, ea.entry_type);
                println!(
                    "  A: {:?} (entry {})\n     {}",
                    ea.best_title.as_deref().unwrap_or("?"),
                    ea.entry_id,
                    fmt_pairs(&ea.pairs)
                );
                println!(
                    "  B: {:?} (entry {})\n     {}",
                    eb.best_title.as_deref().unwrap_or("?"),
                    eb.entry_id,
                    fmt_pairs(&eb.pairs)
                );
                println!("  reason: {reason}\n");
            }

            // MERGE is soft: it asserts `same_identity` via the same reversible
            // path the player's manual "link" button uses
            // (`MusicDb::record_identity_feedback`), never `merge_entries`
            // (destructive, no undo path). Hard merge stays exclusively an
            // import-time/dedup-barrier operation — no softmatch verdict, from
            // any backend, triggers it.
            if config.apply_relates {
                db.record_identity_feedback(NewDedupFeedback {
                    entry_a: ea.entry_id,
                    entry_b: eb.entry_id,
                    judgment: IdentityJudgment::Same,
                    origin: origin.clone(),
                    model_version: model_version.clone(),
                    probability: Some(*confidence),
                    candidate_channels: channels.copied().map(ChannelMask::csv),
                    features: None,
                    evidence: Some(reason.clone()),
                    note: None,
                    supersedes_id: None,
                })
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
                info!(
                    "Soft-merged (same_identity) entry {} and {} [{origin}]",
                    ea.entry_id, eb.entry_id
                );
            }
        }
        Verdict::Relate {
            kind,
            confidence,
            reason,
            metadata,
        } => {
            if config.verbose_decisions {
                println!(
                    "[RELATE {}] conf={:.2}  type={}",
                    kind, confidence, ea.entry_type
                );
                println!(
                    "  A: {:?} (entry {})\n     {}",
                    ea.best_title.as_deref().unwrap_or("?"),
                    ea.entry_id,
                    fmt_pairs(&ea.pairs)
                );
                println!(
                    "  B: {:?} (entry {})\n     {}",
                    eb.best_title.as_deref().unwrap_or("?"),
                    eb.entry_id,
                    fmt_pairs(&eb.pairs)
                );
                println!("  reason: {reason}\n");
            }

            if config.apply_relates {
                // `reason` is always present; dedup-v2 metadata (if the script
                // used the 4-arg `relate(...)` overload) is folded in under
                // its own fields so `extra` stays a flat, queryable object
                // rather than nesting a `metadata` object one level deep.
                let mut extra = serde_json::json!({ "reason": reason });
                if let (Some(obj), Some(serde_json::Value::Object(meta))) =
                    (extra.as_object_mut(), metadata)
                {
                    obj.extend(meta.clone());
                }
                // `entry_relation` is undirected in storage (`upsert_relation_on`
                // always canonicalizes to `(min(id), max(id))`), so a script's
                // "a"/"b"-relative direction is meaningless once persisted --
                // resolve it into absolute entry ids now, while `ea`/`eb` (the
                // script's actual a/b) are still in scope.
                resolve_derived_side(&mut extra, ea.entry_id, eb.entry_id);
                if let (Some(obj), Some(child)) = (extra.as_object_mut(), slot_child) {
                    obj.insert("slot_child".to_string(), child.into());
                }
                let extra_json = serde_json::to_string(&extra)?;

                db.upsert_relation(
                    ea.entry_id,
                    eb.entry_id,
                    kind,
                    *confidence,
                    &origin,
                    Some(&extra_json),
                )
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            }
        }
    }

    Ok(verdict)
}

// ── Public entry points ───────────────────────────────────────────────────────

/// Full scan: compare every candidate pair in the DB. Used by the `softmatch`
/// binary for batch dry-runs and bulk apply passes.
pub async fn match_db(
    db: &MusicDb,
    dedup: &DedupConfig,
    providers: &[Arc<dyn FetchProvider>],
    config: &SoftMatchConfig,
) -> anyhow::Result<()> {
    let t0 = Instant::now();

    info!("Loading entry data from DB...");
    let entries = build_entry_infos(db).await?;
    let t_load = t0.elapsed();
    info!("Loaded {} entries in {t_load:.2?}", entries.len());

    let t1 = Instant::now();
    let (barrier, _) = dedup.compile(providers).await;
    let t_dedup = t1.elapsed();
    info!("Compiled dedup barrier in {t_dedup:.2?}");

    let t3 = Instant::now();
    let facts = pair_facts_source(db).await;
    let known = Arc::new(KnownRelations::load(db).await?);
    let ctx = load_script(
        &config.script_path,
        config.http_client.clone(),
        facts,
        Some(Arc::clone(&known)),
    )
    .await?;
    let t_script = t3.elapsed();
    info!("Script loaded in {t_script:.2?}");

    let t2 = Instant::now();
    let entries_slice: Vec<EntryInfo> = entries.values().cloned().collect();
    let embed_cache = embed_stale(config, &entries_slice, &ctx, true);
    let t_embed = t2.elapsed();
    info!("Embedding phase in {t_embed:.2?}");

    let t5 = Instant::now();
    let album = album_load::all(db).await?.pairs();
    info!(
        "Whole-album step: {} track pair(s) in {:.2?}",
        album.len(),
        t5.elapsed()
    );

    let t4 = Instant::now();
    let stats = score_candidates(
        db,
        entries,
        None,
        &ctx,
        &known,
        &barrier,
        &soft_match_exclusions(providers),
        config,
        embed_cache.as_deref(),
        None,
        &album,
        providers,
    )
    .await?;
    let t_score = t4.elapsed();
    info!("Scoring in {t_score:.2?}");

    let t_total = t0.elapsed();
    println!("=== Timing ===");
    println!("  load entries : {t_load:.2?}");
    println!("  dedup barrier: {t_dedup:.2?}");
    println!("  embed phase  : {t_embed:.2?}");
    println!("  script load  : {t_script:.2?}");
    println!("  scoring      : {t_score:.2?}");
    println!("  total        : {t_total:.2?}");
    print_summary(&stats, config);

    Ok(())
}

/// Prints the per-type `[merge, relate, distinct, defer]` counts a scan
/// returned, and whether its decisions were written.
pub fn print_summary(stats: &HashMap<String, [usize; 4]>, config: &SoftMatchConfig) {
    println!("=== Summary ===");
    for t in ["track", "release", "release_group", "artist"] {
        if let Some(c) = stats.get(t) {
            println!(
                "  {t:14}  merge={} relate={} distinct={} defer={}",
                c[0], c[1], c[2], c[3]
            );
        }
    }
    if config.apply_relates {
        info!("RELATE and soft MERGE (same_identity) decisions written to DB.");
    } else {
        info!("Dry-run complete. Pass --apply to write decisions to the DB.");
    }
}

/// Incremental scan: only compare pairs involving an entry whose pairs
/// changed since soft-dedup last checked it (`entry.changed_at`), new
/// entries included. Called automatically after each import so new and
/// changed entries are soft-matched against the existing library online.
/// Entries a canceled or failed pass left unchecked are picked up by the
/// next one.
///
/// Unlike the full-scan path, this never materializes the library: it loads
/// `EntryInfo` for exactly those entries and whatever candidates the
/// persisted block-key index / embedding KNN turn up for them (see
/// `generate_focused_candidates`), so cost scales with candidates found, not
/// library size. Unchanged entries still meet the changed ones as
/// candidates.
pub async fn match_changed_entries(
    db: &MusicDb,
    dedup: &DedupConfig,
    providers: &[Arc<dyn FetchProvider>],
    config: &SoftMatchConfig,
) -> anyhow::Result<()> {
    // Taken before reading the entries, so a change made while this pass
    // runs leaves its entry to be checked again.
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let ids = db.entries_changed_since_softmatch().await?;
    info!("Soft-dedup: {} new or changed entries", ids.len());
    if ids.is_empty() {
        return Ok(());
    }
    let focus_entries = entry_infos_by_ids(db, &ids).await?;
    match_focus(db, focus_entries, dedup, providers, config).await?;
    db.mark_softmatch_checked(&ids, started).await?;
    Ok(())
}

/// Soft-dedup `new_entry_ids` whether or not they changed, returning the
/// per-type `[merge, relate, distinct, defer]` counts. The `softmatch
/// --entries` batch path uses it to re-score a chosen set of existing entries
/// (e.g. ones ingested while the matcher was unavailable) without a
/// full-library scan.
pub async fn match_entries(
    db: &MusicDb,
    new_entry_ids: &HashSet<i64>,
    dedup: &DedupConfig,
    providers: &[Arc<dyn FetchProvider>],
    config: &SoftMatchConfig,
) -> anyhow::Result<HashMap<String, [usize; 4]>> {
    if new_entry_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let focus_ids: Vec<i64> = new_entry_ids.iter().copied().collect();
    let focus_entries = entry_infos_by_ids(db, &focus_ids).await?;
    match_focus(db, focus_entries, dedup, providers, config).await
}

/// Soft-dedup pairs involving one of `focus_entries`.
async fn match_focus(
    db: &MusicDb,
    focus_entries: HashMap<i64, EntryInfo>,
    dedup: &DedupConfig,
    providers: &[Arc<dyn FetchProvider>],
    config: &SoftMatchConfig,
) -> anyhow::Result<HashMap<String, [usize; 4]>> {
    let new_entry_ids: &HashSet<i64> = &focus_entries.keys().copied().collect();
    let mut lap = Lap::new();
    let (barrier, _) = dedup.compile(providers).await;
    lap.mark("compile barrier");
    let entries_slice: Vec<EntryInfo> = focus_entries.values().cloned().collect();
    let facts = pair_facts_source(db).await;
    lap.mark("open pair facts");
    let progress = config.progress.as_deref();
    let ctx = load_script(&config.script_path, config.http_client.clone(), facts, None).await?;
    lap.mark("load script");
    report(progress, ImportPhase::Embedding);
    let embed_cache = embed_stale(config, &entries_slice, &ctx, false);
    lap.mark("embedding cache");
    let (candidate_channels, entries) = generate_focused_candidates(
        db,
        &focus_entries,
        config.candidate_max_block,
        config.candidate_ngram_k,
        embed_cache.as_deref(),
        config.embed_k,
        config.embed_sim_threshold,
        config.embed_max_pages,
        progress,
    )
    .await?;
    lap.mark("candidates");
    let mut entries = entries;
    let album = album_load::focused(db, &focus_entries, config.candidate_max_block)
        .await?
        .pairs();
    let missing: Vec<i64> = album
        .iter()
        .flat_map(|&(a, b)| [a, b])
        .filter(|id| !entries.contains_key(id))
        .collect();
    entries.extend(entry_infos_by_ids(db, &missing).await?);
    lap.mark("album pairs");
    // Every entry the run asks the relation snapshot about is a focus entry
    // or a candidate (clusters are reached through the neighbourhood).
    let known = Arc::new(KnownRelations::load_around(db, entries.keys().copied()).await?);
    ctx.set_known(Arc::clone(&known));
    lap.mark("known relations");
    let stats = score_candidates(
        db,
        entries,
        Some(new_entry_ids),
        &ctx,
        &known,
        &barrier,
        &soft_match_exclusions(providers),
        config,
        embed_cache.as_deref(),
        Some(candidate_channels),
        &album,
        providers,
    )
    .await;
    lap.mark("score");
    stats
}

/// Wall-clock laps for the soft-dedup phases, logged at debug level.
pub(crate) struct Lap(Instant);

impl Lap {
    pub(crate) fn new() -> Self {
        Self(Instant::now())
    }

    pub(crate) fn mark(&mut self, phase: &str) {
        tracing::debug!("softmatch timing: {phase} in {:.2?}", self.0.elapsed());
        self.0 = Instant::now();
    }
}

/// Runs [`match_changed_entries`] on a dedicated OS thread with its own
/// single-threaded Tokio runtime, so the synchronous Rhai/embedding work it
/// does (see [`run_blocking`]) never stalls the *caller's* runtime.
///
/// This matters most for the `server` binary, whose main runtime is
/// `current_thread` (required elsewhere because `rhai::Engine` isn't
/// `Send`/`Sync`): calling `match_changed_entries` directly there froze HTTP
/// dispatch and `MusicDb` connection-pool acquisition for every other
/// in-flight request for as long as scoring ran — for a large ingest, that
/// starved queued pool waiters past `acquire_timeout` and failed the whole
/// job. Offloading to its own thread fixes that without touching
/// `match_changed_entries` itself: `Engine`/`AST`/`Dynamic` values are built and
/// consumed entirely inside the dedicated thread and never cross it, so
/// rhai's `!Send` constraint is satisfied the same way `run_blocking`
/// already satisfies it for the multi-thread case via `block_in_place` —
/// just with a thread of our own instead of borrowing one from the runtime's
/// pool, so it works uniformly regardless of the caller's runtime flavor.
pub async fn match_changed_entries_offloaded(
    db: MusicDb,
    dedup: DedupConfig,
    providers: Arc<Vec<Arc<dyn FetchProvider>>>,
    config: SoftMatchConfig,
) -> anyhow::Result<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("softmatch-worker".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ =
                        tx.send(Err(e).context("building softmatch worker thread's Tokio runtime"));
                    return;
                }
            };
            let result = rt.block_on(match_changed_entries(
                &db,
                &dedup,
                providers.as_slice(),
                &config,
            ));
            let _ = tx.send(result);
        })
        .context("spawning softmatch worker thread")?;
    rx.await
        .context("softmatch worker thread panicked before sending a result")?
}

// ── Embedding cache helper ────────────────────────────────────────────────────

/// Open the embedding cache (if configured) and embed `entries` that are
/// missing or stale with the run's loaded script, then bind the cache to the
/// script's `semantic_sim` and return it for KNN queries. `full` means
/// `entries` is the whole library, so a model change may rebuild the cache;
/// otherwise a model change disables semantic blocking (`None`), as does a
/// cache that fails to open.
fn embed_stale(
    config: &SoftMatchConfig,
    entries: &[EntryInfo],
    ctx: &ScriptCtx,
    full: bool,
) -> Option<Arc<EmbeddingCache>> {
    let path = config.embed_db_path.as_deref()?;
    let cache = match EmbeddingCache::open(path, config.embed_dim) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            warn!("Failed to open embedding cache at {path}: {e} — skipping semantic blocking");
            return None;
        }
    };
    let usable = run_blocking(|| {
        embed_stale_entries(
            entries,
            &ctx.engine,
            &ctx.ast,
            &ctx.base_scope,
            &ctx.user_ctx,
            &cache,
            full,
        )
    });
    if !usable {
        return None;
    }
    *ctx.semantic.write().unwrap() = Some(Arc::clone(&cache));
    Some(cache)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track_entry(id: i64, durations: Vec<i64>, num_songs: usize) -> EntryInfo {
        EntryInfo {
            entry_type: "track".to_string(),
            songs: (0..num_songs).map(|i| vec![format!("work-{i}")]).collect(),
            ..titled_entry(id, "Song", "musicbrainz", durations)
        }
    }

    #[test]
    fn edition_guard_rejects_only_containers_of_songs() {
        let song = track_entry(1, vec![173_000], 1);
        let cover = track_entry(2, vec![172_000], 0);
        assert_eq!(edition_guard(&song, &cover), None);

        let stream = track_entry(3, vec![], 7);
        assert!(edition_guard(&song, &stream).is_some(), "multi-song");

        let long = track_entry(4, vec![15_843_000], 0);
        assert!(edition_guard(&long, &song).is_some(), "long-form");

        let short = track_entry(5, vec![33_000], 0);
        assert_eq!(
            edition_guard(&song, &short),
            None,
            "a #shorts cut is still the song"
        );
    }

    /// Build a release-group entry carrying a single primary alias `title` on
    /// source `src`, with the given durations.
    fn titled_entry(id: i64, title: &str, src: &str, durations: Vec<i64>) -> EntryInfo {
        let sourced_aliases = vec![(src.to_string(), title.to_string(), true)];
        EntryInfo {
            entry_id: id,
            entry_type: "release_group".to_string(),
            pairs: vec![(src.to_string(), id.to_string())],
            aliases: derive_aliases(&sourced_aliases),
            best_title: pick_best_title(&sourced_aliases),
            durations: dedup_sorted(durations),
            release_dates: vec![],
            release_types: vec![],
            primary_types: vec![],
            songs: vec![],
            peer_entry_ids: vec![],
            track_positions: vec![],
            child_entry_ids: vec![],
            sourced_aliases,
            members: vec![],
        }
    }

    #[test]
    fn bounded_candidates_union_exact_and_fuzzy_channels() {
        let mut a = titled_entry(1, "Shared Name", "musicbrainz", vec![]);
        let mut b = titled_entry(2, "shared-name", "discogs", vec![]);
        a.entry_type = "artist".into();
        b.entry_type = "artist".into();
        let entries = [(1, a), (2, b)].into_iter().collect();
        let candidates = generate_bounded_candidates(&entries, None, 50, 30);
        let channels = &candidates[&(1, 2)];
        assert!(channels.contains("exact_name"));
        assert!(channels.contains("char_ngram"));
        assert!(channels.contains("token"));
    }

    #[test]
    fn normalization_uses_nfkc_for_calibration_parity() {
        assert_eq!(normalize("ＡＢＣ—Live!"), "abc live");
    }

    async fn insert_track(
        db: &MusicDb,
        source: &str,
        identifier: &str,
        title: &str,
        duration_ms: i64,
    ) -> i64 {
        use crate::providers::types::{Alias, EntrySpecificData, EntryType};

        let entry_id = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        db.upsert_pair(
            source,
            identifier,
            entry_id,
            None,
            &EntrySpecificData::Track {
                duration_ms: vec![duration_ms],
                positions: Default::default(),
                songs: vec![],
                credits: vec![],
            },
            None,
        )
        .await
        .unwrap();
        db.insert_aliases_for_pair(
            source,
            identifier,
            &[Alias {
                name: title.to_string(),
                source: source.to_string(),
                locale: None,
                extra: serde_json::Value::Null,
                primary: true,
                demoted: false,
            }],
            None,
        )
        .await
        .unwrap();
        entry_id
    }

    /// The focused/online path must find a pre-existing library entry as a
    /// candidate for a newly-imported one purely through the persisted
    /// `dedup_block_key` index — no full-library scan involved — and
    /// `entry_infos_by_ids` must assemble the same `EntryInfo` a full
    /// `build_entry_infos` load would have produced for the touched entries.
    #[tokio::test]
    async fn focused_candidates_find_exact_name_match_via_db_index() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();

        let existing_id = insert_track(&db, "youtube", "vid1", "Shiny Song", 180_000).await;
        // An unrelated entry must never surface as a candidate.
        let unrelated_id = insert_track(&db, "youtube", "vid2", "Totally Different", 42_000).await;
        // Simulate both having gone through a prior online pass, which is what
        // actually indexes an entry (the focused path only reindexes what it
        // touches — see `backfill_block_key_index` for the pre-existing-library
        // migration case this test intentionally isn't exercising).
        let prior = entry_infos_by_ids(&db, &[existing_id, unrelated_id])
            .await
            .unwrap();
        reindex_block_keys(&db, &prior).await.unwrap();

        let new_id = insert_track(&db, "spotify", "trk1", "Shiny Song", 180_500).await;
        let focus_entries = entry_infos_by_ids(&db, &[new_id]).await.unwrap();
        assert_eq!(focus_entries.len(), 1);
        assert_eq!(
            focus_entries[&new_id].aliases,
            vec!["Shiny Song".to_string()]
        );
        assert_eq!(focus_entries[&new_id].durations, vec![180_500]);

        let (channels, entries) =
            generate_focused_candidates(&db, &focus_entries, 50, 30, None, 20, 0.45, 1, None)
                .await
                .unwrap();

        assert!(entries.contains_key(&existing_id));
        let pair = (new_id.min(existing_id), new_id.max(existing_id));
        let mask = channels
            .get(&pair)
            .expect("pre-existing entry found as a candidate via the block-key index");
        assert!(mask.contains("exact_name"));
        assert!(!channels.contains_key(&(unrelated_id.min(new_id), unrelated_id.max(new_id))));
    }

    /// Known relations: provider covers and tombstoned rows are never
    /// rescored (at identity-component level), and two covers of one original
    /// come out of `relation_facts` as siblings.
    #[tokio::test]
    async fn known_relations_skip_related_pairs_and_expose_siblings() {
        use crate::musicdb::{DERIVED_FROM, PROVIDER_ORIGIN, SAME_IDENTITY};

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let original = insert_track(&db, "musicbrainz", "o", "Song", 200_000).await;
        let cover_1 = insert_track(&db, "musicbrainz", "c1", "Song", 210_000).await;
        let cover_1_video = insert_track(&db, "youtube", "c1v", "Song (Cover)", 211_000).await;
        let cover_2 = insert_track(&db, "musicbrainz", "c2", "Song", 190_000).await;
        let other = insert_track(&db, "youtube", "x", "Song", 150_000).await;
        for cover in [cover_1, cover_2] {
            let extra = format!(r#"{{"derived_entry":{cover},"source_entry":{original}}}"#);
            db.upsert_relation(original, cover, "cover", 1.0, PROVIDER_ORIGIN, Some(&extra))
                .await
                .unwrap();
        }
        db.upsert_relation(cover_1, cover_1_video, SAME_IDENTITY, 0.9, "model", None)
            .await
            .unwrap();
        db.upsert_relation(other, original, DERIVED_FROM, 0.7, "heuristic", None)
            .await
            .unwrap();
        db.set_relation_enabled(other, original, DERIVED_FROM, false)
            .await
            .unwrap();

        let known = Arc::new(KnownRelations::load(&db).await.unwrap());
        assert!(known.already_related(original, cover_1));
        assert!(
            known.already_related(original, cover_1_video),
            "through identity"
        );
        assert!(
            known.already_related(other, original),
            "tombstoned stays rejected"
        );
        assert!(!known.already_related(cover_1, cover_2));
        assert!(known.identity.are_different(original, cover_2));

        let engine = build_rhai_engine(
            Path::new("."),
            Arc::new(Mutex::new(HashMap::new())),
            None,
            None,
            None,
            Some(Arc::new(RwLock::new(Some(known)))),
        );
        let shared: rhai::Array = engine
            .eval(&format!(
                "relation_facts({cover_1_video}, {cover_2}).shared_originals"
            ))
            .unwrap();
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].as_int().unwrap(), original);
        let none: rhai::Array = engine
            .eval(&format!(
                "relation_facts({cover_1}, {other}).shared_originals"
            ))
            .unwrap();
        assert!(none.is_empty());
    }

    /// A library that predates the block-key index (or one where the index
    /// somehow drifted) must be recoverable by `backfill_block_key_index`
    /// without the caller doing anything else.
    #[tokio::test]
    async fn backfill_indexes_every_entry_exactly_once() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let mut ids = Vec::new();
        for i in 0..1203 {
            ids.push(
                insert_track(
                    &db,
                    "youtube",
                    &format!("v{i}"),
                    &format!("Song {i}"),
                    1_000,
                )
                .await,
            );
        }

        let indexed = backfill_block_key_index(&db).await.unwrap();
        assert_eq!(indexed, ids.len());
        assert!(
            db.unindexed_entry_ids(i64::MIN, 10)
                .await
                .unwrap()
                .is_empty()
        );

        // Idempotent: nothing left to do on a second run.
        assert_eq!(backfill_block_key_index(&db).await.unwrap(), 0);
    }

    /// Entries that yield no keys must not make the backfill read the same
    /// batch forever, nor hide the entries after them.
    #[tokio::test]
    async fn backfill_passes_entries_without_keys() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        for i in 0..600 {
            insert_track(&db, "youtube", &format!("v{i}"), "", 1_000).await;
        }
        let named = insert_track(&db, "youtube", "named", "Song", 1_000).await;

        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            backfill_block_key_index(&db),
        )
        .await
        .expect("backfill must end")
        .unwrap();
        let left = db.unindexed_entry_ids(i64::MIN, 1000).await.unwrap();
        assert_eq!(left.len(), 600);
        assert!(!left.contains(&named));
    }

    /// Merging an entry away and dropping an emptied one both take its keys
    /// along: rows of dead entries still count toward a block's size.
    #[tokio::test]
    async fn dead_entries_leave_no_block_keys() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let mut ids = Vec::new();
        for i in 0..3 {
            ids.push(insert_track(&db, "youtube", &format!("v{i}"), "Song", 1_000).await);
        }
        backfill_block_key_index(&db).await.unwrap();
        let key = "exact|track|song";
        assert_eq!(db.block_key_members(key, 10).await.unwrap().len(), 3);

        db.merge_entries(ids[0], ids[1]).await.unwrap();
        let mut left = db.block_key_members(key, 10).await.unwrap();
        assert_eq!(left.len(), 2);
        db.set_pair_entry("youtube", "v2", left[0]).await.unwrap();
        db.delete_orphan_entries().await.unwrap();
        left = db.block_key_members(key, 10).await.unwrap();
        assert_eq!(left.len(), 1);
    }

    #[test]
    fn bounded_candidates_use_track_duration_and_credit() {
        let mut a = titled_entry(1, "異なる題", "musicbrainz", vec![180_000]);
        let mut b = titled_entry(2, "Different title", "spotify", vec![183_000]);
        a.entry_type = "track".into();
        b.entry_type = "track".into();
        a.peer_entry_ids = vec![99];
        b.peer_entry_ids = vec![99];
        let entries = [(1, a), (2, b)].into_iter().collect();
        let candidates = generate_bounded_candidates(&entries, None, 50, 30);
        assert!(candidates[&(1, 2)].contains("duration_credit"));
    }

    #[test]
    fn a_prolific_artists_songs_still_meet_by_length() {
        // Sixty songs within five seconds: more than a block holds.
        let mut entries: HashMap<i64, EntryInfo> = (0..60)
            .map(|i| {
                let title = format!("曲{i}");
                (
                    i,
                    titled_entry(i, &title, "musicbrainz", vec![180_000 + 80 * i]),
                )
            })
            .collect();
        entries.insert(100, titled_entry(100, "Meidai", "spotify", vec![181_400]));
        entries.insert(101, titled_entry(101, "Other", "spotify", vec![190_000]));
        for e in entries.values_mut() {
            e.entry_type = "track".into();
            e.peer_entry_ids = vec![99];
        }
        let candidates = generate_bounded_candidates(&entries, None, 50, 30);
        assert!(candidates[&(10, 100)].contains("duration_credit"));
        assert!(!candidates.contains_key(&(10, 101)));
    }

    #[test]
    fn bounded_candidates_use_partial_release_tracklists() {
        let mut a = titled_entry(1, "Edition A", "musicbrainz", vec![]);
        let mut b = titled_entry(2, "Edition B", "discogs", vec![]);
        a.entry_type = "release".into();
        b.entry_type = "release".into();
        a.child_entry_ids = vec![10, 11, 12];
        b.child_entry_ids = vec![10, 11, 13];
        let entries = [(1, a), (2, b)].into_iter().collect();
        let candidates = generate_bounded_candidates(&entries, None, 50, 30);
        assert!(candidates[&(1, 2)].contains("tracklist_overlap"));
    }

    #[test]
    fn bounded_candidates_honor_incremental_focus() {
        let mut a = titled_entry(1, "Shared", "musicbrainz", vec![]);
        let mut b = titled_entry(2, "Shared", "discogs", vec![]);
        a.entry_type = "artist".into();
        b.entry_type = "artist".into();
        let entries = [(1, a), (2, b)].into_iter().collect();
        let absent = HashSet::from([3]);
        assert!(generate_bounded_candidates(&entries, Some(&absent), 50, 30).is_empty());
        let focused = HashSet::from([1]);
        assert!(
            generate_bounded_candidates(&entries, Some(&focused), 50, 30).contains_key(&(1, 2))
        );
    }

    /// The shipped example script must compile under the real engine and run its
    /// dependency-free naive embedding.
    #[test]
    fn example_script_compiles_and_embeds() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config/match.example.rhai");
        let script = std::fs::read_to_string(path).expect("read example script");
        let dir = Path::new(path).parent().unwrap();

        let engine = build_rhai_engine(
            dir,
            Arc::new(Mutex::new(HashMap::new())),
            None,
            None,
            None,
            None,
        );
        let ast = engine.compile(&script).expect("example script compiles");

        let mut scope = Scope::new();
        // The example defines no init(), so its context is unit.
        let user_ctx = Dynamic::UNIT;
        let texts: rhai::Array = vec![Dynamic::from("hello world"), Dynamic::from("hello world")];
        let rows: rhai::Array = engine
            .call_fn(&mut scope, &ast, "embed_batch", (user_ctx, texts))
            .expect("embed_batch runs");

        assert_eq!(rows.len(), 2);
        let v0: rhai::Array = rows[0].clone().cast();
        assert_eq!(
            v0.len(),
            256,
            "embedding dimension (must match SoftMatchConfig.embed_dim)"
        );
        // L2-normalized → sum of squares ≈ 1 for a non-empty title.
        let ss: f64 = v0.iter().map(|d| d.as_float().unwrap().powi(2)).sum();
        assert!(
            (ss - 1.0).abs() < 1e-6,
            "embedding should be L2-normalized, ss={ss}"
        );
    }

    /// `to_json`/`parse_json` must round-trip an arbitrary Rhai value through a
    /// JSON string and back, since a script builds its own request bodies and
    /// parses its own responses with these (Rust never sees the shape).
    #[test]
    fn to_json_and_parse_json_round_trip() {
        let engine = build_rhai_engine(
            Path::new("."),
            Arc::new(Mutex::new(HashMap::new())),
            None,
            None,
            None,
            None,
        );
        let script = r#"
            let original = #{
                "str": "hello",
                "int": 42,
                "float": 1.5,
                "bool": true,
                "null": (),
                "arr": [1, "two", 3.0],
                "nested": #{"inner": "value"},
            };
            let json = to_json(original);
            let parsed = parse_json(json);
            parsed
        "#;
        let ast = engine.compile(script).expect("round-trip script compiles");
        let mut scope = Scope::new();
        let result: RhaiMap = engine
            .eval_ast_with_scope(&mut scope, &ast)
            .expect("round-trip script runs");

        assert_eq!(result["str"].clone().cast::<String>(), "hello");
        assert_eq!(result["int"].clone().as_int().unwrap(), 42);
        assert!((result["float"].clone().as_float().unwrap() - 1.5).abs() < 1e-9);
        assert!(result["bool"].clone().as_bool().unwrap());
        assert!(result["null"].is_unit());
        let arr = result["arr"].clone().cast::<rhai::Array>();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[1].clone().cast::<String>(), "two");
        let nested = result["nested"].clone().cast::<RhaiMap>();
        assert_eq!(nested["inner"].clone().cast::<String>(), "value");
    }

    /// `http_call` must never panic the script engine, even when nothing is
    /// wired up to actually make the request — it should hand back an `error`
    /// field the script can branch on. A live-network exercise of the real
    /// `HttpClient` path isn't done here (no tokio runtime in a plain `#[test]`
    /// for `block_in_place` to hand off to, and no live dependency in CI); the
    /// `None`-client short circuit is what every caller gets when no
    /// `http.yaml`/`--http-config` is configured, so it's the one guaranteed to
    /// run in practice.
    #[test]
    fn http_call_without_a_client_reports_an_error_not_a_panic() {
        let engine = build_rhai_engine(
            Path::new("."),
            Arc::new(Mutex::new(HashMap::new())),
            None,
            None, // no HttpClient configured
            None,
            None,
        );
        let script = r#"
            http_call(#{
                "method": "GET",
                "url": "https://example.invalid/",
            })
        "#;
        let ast = engine.compile(script).expect("http_call script compiles");
        let mut scope = Scope::new();
        let result: RhaiMap = engine
            .eval_ast_with_scope(&mut scope, &ast)
            .expect("http_call does not throw");

        assert!(
            result.contains_key("error"),
            "expected an error field, got {result:?}"
        );
        assert!(!result.contains_key("status"));
    }

    /// A new version the matcher relates to several versions of one song
    /// gets one edge, to the song's original, instead of one per version;
    /// and none at all across a `different_song` block.
    #[tokio::test]
    async fn new_version_joins_its_song_once_through_the_original() {
        use crate::musicdb::DERIVED_FROM;

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let original = insert_track(&db, "musicbrainz", "o", "Song", 200_000).await;
        let cover = insert_track(&db, "youtube", "c", "Song", 210_000).await;
        let new = insert_track(&db, "youtube", "n", "Song", 205_000).await;
        let detached = insert_track(&db, "youtube", "d", "Song", 201_000).await;
        let extra = format!(r#"{{"derived_entry":{cover},"source_entry":{original}}}"#);
        db.upsert_relation(
            original,
            cover,
            "cover",
            0.85,
            PROVIDER_ORIGIN,
            Some(&extra),
        )
        .await
        .unwrap();
        db.upsert_relation(original, detached, DIFFERENT_SONG, 1.0, "manual", None)
            .await
            .unwrap();

        let dir = std::env::temp_dir().join(format!("song-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("match.rhai");
        std::fs::write(
            &path,
            r#"
            fn decide(ctx, a, b) {
                relate("derived_from", 0.8, "test", #{"derived_side": "b", "transformation": "cover"})
            }
            "#,
        )
        .unwrap();
        let ctx = load_script(path.to_str().unwrap(), None, None, None)
            .await
            .unwrap();
        let known = KnownRelations::load(&db).await.unwrap();
        let ids = [original, cover, new, detached];
        let entries = entry_infos_by_ids(&db, &ids).await.unwrap();
        let channels: CandidateChannels = [(cover, new), (original, new), (cover, detached)]
            .into_iter()
            .map(|pair| (pair, ChannelMask(1)))
            .collect();
        let config = SoftMatchConfig {
            script_path: path.display().to_string(),
            apply_relates: true,
            embed_db_path: None,
            embed_dim: 256,
            embed_k: 20,
            embed_sim_threshold: 0.45,
            embed_max_pages: 1,
            candidate_max_block: 50,
            candidate_ngram_k: 30,
            verbose_decisions: false,
            http_client: None,
            progress: None,
        };
        let focus: HashSet<i64> = [new, detached].into();
        score_candidates(
            &db,
            entries,
            Some(&focus),
            &ctx,
            &known,
            &HashMap::new(),
            &[],
            &config,
            None,
            Some(channels),
            &[],
            &[],
        )
        .await
        .unwrap();

        let db = &db;
        let edition_pairs = |id: i64| async move {
            db.relations_around(id)
                .await
                .unwrap()
                .into_iter()
                .filter(|r| r.enabled && r.kind == DERIVED_FROM)
                .map(|r| (r.entry_a, r.entry_b))
                .collect::<Vec<_>>()
        };
        assert_eq!(edition_pairs(new).await, vec![(original, new)]);
        assert!(
            edition_pairs(detached).await.is_empty(),
            "blocked by different_song"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Entries unlinked by hand stay apart through a third entry, both in
    /// an incremental pass and in a full rerun.
    #[tokio::test]
    async fn passes_never_join_entries_unlinked_by_hand() {
        let dir = std::env::temp_dir().join(format!("unlinked-pass-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("match.rhai");
        std::fs::write(&path, r#"fn decide(ctx, a, b) { merge(0.99, "same") }"#).unwrap();
        let config = SoftMatchConfig {
            script_path: path.display().to_string(),
            apply_relates: true,
            embed_db_path: None,
            embed_dim: 256,
            embed_k: 20,
            embed_sim_threshold: 0.45,
            embed_max_pages: 1,
            candidate_max_block: 50,
            candidate_ngram_k: 30,
            verbose_decisions: false,
            http_client: None,
            progress: None,
        };
        for full in [false, true] {
            let db = MusicDb::new("sqlite::memory:").await.unwrap();
            let a = insert_track(&db, "spotify", "a", "Session", 200_000).await;
            let b = insert_track(&db, "youtube", "b", "Session", 200_000).await;
            db.record_identity_feedback(NewDedupFeedback {
                entry_a: a,
                entry_b: b,
                judgment: IdentityJudgment::Different,
                origin: "manual".into(),
                model_version: None,
                probability: None,
                candidate_channels: None,
                features: None,
                evidence: None,
                note: None,
                supersedes_id: None,
            })
            .await
            .unwrap();
            let new = insert_track(&db, "soundcloud", "c", "Session", 200_000).await;
            backfill_block_key_index(&db).await.unwrap();
            if full {
                match_db(&db, &DedupConfig::default(), &[], &config)
                    .await
                    .unwrap();
            } else {
                match_entries(&db, &[new].into(), &DedupConfig::default(), &[], &config)
                    .await
                    .unwrap();
            }
            let identity = db.soft_identity_projection().await.unwrap();
            assert!(!identity.are_same(a, b), "full: {full}");
            assert!(identity.are_same(a, new), "full: {full}");
            assert!(
                identity.conflicts.is_empty(),
                "the second link isn't written"
            );
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// Scores every pair of `ids` with a script that merges whatever involves
    /// an entry titled "PAGE", as a database page bridging older entries does,
    /// and whatever is titled alike.
    async fn merge_through_page(
        db: &MusicDb,
        name: &str,
        ids: &[i64],
        providers: &[Arc<dyn FetchProvider>],
    ) -> SoftIdentityProjection {
        let dir = std::env::temp_dir().join(format!("{name}-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("match.rhai");
        std::fs::write(
            &path,
            r#"fn decide(ctx, a, b) {
                if a.title == "PAGE" || b.title == "PAGE" || a.title == b.title {
                    merge(0.99, "same")
                }
                else { defer(0.5, "no") }
            }"#,
        )
        .unwrap();
        let ctx = load_script(path.to_str().unwrap(), None, None, None)
            .await
            .unwrap();
        let known = KnownRelations::load(db).await.unwrap();
        let entries = entry_infos_by_ids(db, ids).await.unwrap();
        let channels: CandidateChannels = ids
            .iter()
            .enumerate()
            .flat_map(|(i, &a)| ids[i + 1..].iter().map(move |&b| ((a, b), ChannelMask(1))))
            .collect();
        let config = SoftMatchConfig {
            script_path: path.display().to_string(),
            apply_relates: true,
            embed_db_path: None,
            embed_dim: 256,
            embed_k: 20,
            embed_sim_threshold: 0.45,
            embed_max_pages: 1,
            candidate_max_block: 50,
            candidate_ngram_k: 30,
            verbose_decisions: false,
            http_client: None,
            progress: None,
        };
        score_candidates(
            db,
            entries,
            None,
            &ctx,
            &known,
            &HashMap::new(),
            &[],
            &config,
            None,
            Some(channels),
            &[],
            providers,
        )
        .await
        .unwrap();
        std::fs::remove_dir_all(dir).ok();
        db.soft_identity_projection().await.unwrap()
    }

    async fn insert_artist(db: &MusicDb, source: &str, identifier: &str, name: &str) -> i64 {
        use crate::providers::types::{Alias, EntrySpecificData, EntryType};

        let entry_id = db.insert_entry(Some(EntryType::Artist)).await.unwrap();
        let data = EntrySpecificData::Artist { members: vec![] };
        db.upsert_pair(source, identifier, entry_id, None, &data, None)
            .await
            .unwrap();
        let alias = Alias {
            name: name.to_string(),
            source: source.to_string(),
            locale: None,
            extra: serde_json::Value::Null,
            primary: true,
            demoted: false,
        };
        db.insert_aliases_for_pair(source, identifier, &[alias], None)
            .await
            .unwrap();
        entry_id
    }

    /// ゆう。 and ユウ are two people: a database artist page that looks like
    /// both, with no song or account in common with either, joins neither and
    /// is kept as a suggestion. A page with one possible artist joins it.
    #[tokio::test]
    async fn artist_page_does_not_bridge_two_artists() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let a = insert_artist(&db, "youtube", "https://youtube.com/channel/a", "ゆう。").await;
        let b = insert_artist(&db, "youtube", "https://youtube.com/channel/b", "ユウ").await;
        let page = insert_artist(&db, "utaitedb", "https://utaitedb.net/Ar/1", "PAGE").await;
        let identity = merge_through_page(&db, "page-artist", &[a, b, page], &[]).await;
        assert!(!identity.are_same(a, b));
        assert!(!identity.are_same(a, page) && !identity.are_same(b, page));
        assert_eq!(db.held_identities().await.unwrap().len(), 2);

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let a = insert_artist(&db, "youtube", "https://youtube.com/channel/a", "ゆう。").await;
        let page = insert_artist(&db, "utaitedb", "https://utaitedb.net/Ar/1", "PAGE").await;
        let identity = merge_through_page(&db, "page-one-artist", &[a, page], &[]).await;
        assert!(identity.are_same(a, page));
    }

    /// utaitedb.net/S/49546 (ロマンチックウェディング) lists the original and
    /// another group's version: the page joins only its own singers' video,
    /// and no cover upload.
    #[tokio::test]
    async fn song_page_does_not_join_other_versions() {
        use crate::providers::backends::vocadb::{Mirror, Provider, Site, mirror::Song};

        let song: Song = serde_json::from_value(serde_json::json!({
            "id": 49546,
            "names": [{"name": "ロマンチックウェディング", "locale": "ja"}],
            "song_type": "Original",
            "original": null,
            "length": 250,
            "artists": [
                {"id": null, "name": "戸松遥", "roles": "Vocalist", "support": false},
                {"id": null, "name": "阿澄佳奈", "roles": "Vocalist", "support": false},
                {"id": null, "name": "豊崎愛生", "roles": "Vocalist", "support": false}
            ]
        }))
        .unwrap();
        let mirror = Mirror::in_memory().unwrap();
        mirror.store(Site::UtaiteDb, &[song], &[], false).unwrap();
        let providers: Vec<Arc<dyn FetchProvider>> =
            vec![Arc::new(Provider::new(Arc::new(mirror)))];

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let page = "https://utaitedb.net/S/49546";
        let page = insert_track(&db, "utaitedb", page, "PAGE", 250_000).await;
        let original = insert_track(
            &db,
            "youtube",
            "https://youtu.be/SeaC4ZJUhrQ",
            "ロマンチックウェディング feat. 榎本夏樹・早坂あかり・合田美桜（CV：戸松遥・阿澄佳奈・豊崎愛生）",
            250_000,
        )
        .await;
        let other = insert_track(
            &db,
            "youtube",
            "https://youtu.be/T3FwiCSioYg",
            "ロマンチックウェディング (feat. Hanon, Kotoha & かぴ)",
            250_000,
        )
        .await;
        let cover = insert_track(
            &db,
            "youtube",
            "https://youtu.be/cover",
            "ロマンチックウェディング 歌ってみた",
            250_000,
        )
        .await;
        let identity = merge_through_page(
            &db,
            "page-song",
            &[page, original, other, cover],
            &providers,
        )
        .await;
        assert!(identity.are_same(page, original));
        assert!(!identity.are_same(page, other));
        assert!(!identity.are_same(page, cover));
    }

    /// Two database pages matched to each other and each to one song can't
    /// chain the two songs, while songs matched by themselves still merge.
    #[tokio::test]
    async fn pages_chain_nothing_and_stop_nothing() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let a = insert_track(&db, "youtube", "https://youtu.be/a", "one", 200_000).await;
        let b = insert_track(&db, "youtube", "https://youtu.be/b", "two", 200_000).await;
        let p = insert_track(&db, "vocadb", "https://vocadb.net/S/1", "PAGE", 200_000).await;
        let q = insert_track(&db, "utaitedb", "https://utaitedb.net/S/2", "PAGE", 200_000).await;
        let identity = merge_through_page(&db, "page-chain", &[a, b, p, q], &[]).await;
        assert!(!identity.are_same(a, b));
        assert!(identity.are_same(p, q));
        assert!(identity.are_same(p, a) != identity.are_same(p, b));

        // Run again: the page stays where it is.
        let again = merge_through_page(&db, "page-chain-again", &[a, b, p, q], &[]).await;
        assert!(!again.are_same(a, b));

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let a = insert_track(&db, "youtube", "https://youtu.be/a", "one", 200_000).await;
        let b = insert_track(&db, "youtube", "https://youtu.be/b", "one", 200_000).await;
        let p = insert_track(&db, "vocadb", "https://vocadb.net/S/1", "PAGE", 200_000).await;
        let identity = merge_through_page(&db, "page-direct", &[a, b, p], &[]).await;
        assert!(identity.are_same(a, b) && identity.are_same(a, p));
    }

    /// A page's names are not the matcher's on an entry that has its own.
    #[tokio::test]
    async fn a_page_on_a_song_is_not_matched_by() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let song = insert_track(&db, "youtube", "https://youtu.be/a", "own", 200_000).await;
        let other = insert_track(&db, "vocadb", "https://vocadb.net/S/1", "PAGE", 201_000).await;
        db.merge_entries(other, song).await.unwrap();
        for infos in [
            entry_infos_by_ids(&db, &[song]).await.unwrap(),
            build_entry_infos(&db).await.unwrap(),
        ] {
            assert_eq!(infos[&song].aliases, ["own"]);
            assert_eq!(infos[&song].durations, [200_000]);
            assert_eq!(infos[&song].pairs.len(), 1);
        }
        assert!(db.page_only_entries(None).await.unwrap().is_empty());
    }

    /// Two songs on one disc stay apart whatever the script says, also when
    /// a third entry would join them.
    #[tokio::test]
    async fn merges_never_join_two_songs_of_one_disc() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let summer = insert_track(&db, "spotify", "s", "Summer Session", 200_000).await;
        let autumn = insert_track(&db, "spotify", "a", "Autumn Session", 200_000).await;
        let other = insert_track(&db, "youtube", "o", "Session", 200_000).await;
        let album = db
            .insert_entry(Some(crate::providers::types::EntryType::Release))
            .await
            .unwrap();
        db.upsert_stub_pair("spotify", "album", album, None, None)
            .await
            .unwrap();
        for (id, track) in [("s", 3), ("a", 5)] {
            db.insert_child_edge(
                "spotify",
                "album",
                "spotify",
                id,
                Some(1),
                Some(track),
                None,
            )
            .await
            .unwrap();
        }

        let dir = std::env::temp_dir().join(format!("one-disc-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("match.rhai");
        std::fs::write(&path, r#"fn decide(ctx, a, b) { merge(0.99, "same") }"#).unwrap();
        let ctx = load_script(path.to_str().unwrap(), None, None, None)
            .await
            .unwrap();
        let known = KnownRelations::load(&db).await.unwrap();
        let entries = entry_infos_by_ids(&db, &[summer, autumn, other])
            .await
            .unwrap();
        let channels: CandidateChannels = [(summer, autumn), (summer, other), (autumn, other)]
            .into_iter()
            .map(|pair| (pair, ChannelMask(1)))
            .collect();
        let config = SoftMatchConfig {
            script_path: path.display().to_string(),
            apply_relates: true,
            embed_db_path: None,
            embed_dim: 256,
            embed_k: 20,
            embed_sim_threshold: 0.45,
            embed_max_pages: 1,
            candidate_max_block: 50,
            candidate_ngram_k: 30,
            verbose_decisions: false,
            http_client: None,
            progress: None,
        };
        let stats = score_candidates(
            &db,
            entries,
            None,
            &ctx,
            &known,
            &HashMap::new(),
            &[],
            &config,
            None,
            Some(channels),
            &[],
            &[],
        )
        .await
        .unwrap();
        assert_eq!(stats["track"], [1, 0, 2, 0]);
        let identity = db.soft_identity_projection().await.unwrap();
        assert!(!identity.are_same(summer, autumn));
        std::fs::remove_dir_all(dir).ok();
    }

    /// Pass 1 merges two entries of one song; pass 2 then sees that
    /// identity as one merged view and writes one edition row to it, not
    /// one per member, directed by the strongest member pair.
    #[tokio::test]
    async fn edition_pass_scores_merged_clusters_once() {
        use crate::musicdb::DERIVED_FROM;

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let song = insert_track(&db, "musicbrainz", "s", "Song", 200_000).await;
        let upload = insert_track(&db, "youtube", "u", "Song", 201_000).await;
        let cover = insert_track(&db, "youtube", "c", "Song (Cover)", 205_000).await;

        let dir = std::env::temp_dir().join(format!("two-pass-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("match.rhai");
        std::fs::write(
            &path,
            r#"
            fn init() { #{} }
            fn decide(ctx, a, b) {
                if ctx.phase == "identity" {
                    if a.title == b.title { return merge(0.99, "same"); }
                    return defer(0.5, "nominate");
                }
                // The merged view carries both members' pairs; its
                // direction points at the merged cluster (wrong).
                if a.pairs.len() + b.pairs.len() == 3 {
                    let side = if a.pairs.len() == 2 { "a" } else { "b" };
                    return relate("derived_from", 0.9, "view", #{ derived_side: side });
                }
                // A member pair: the cover is derived.
                let side = if a.title == "Song (Cover)" { "a" } else { "b" };
                relate("derived_from", 0.8, "member", #{ derived_side: side })
            }
            "#,
        )
        .unwrap();
        let ctx = load_script(path.to_str().unwrap(), None, None, None)
            .await
            .unwrap();
        let known = KnownRelations::load(&db).await.unwrap();
        let ids = [song, upload, cover];
        let entries = entry_infos_by_ids(&db, &ids).await.unwrap();
        let channels: CandidateChannels = [(song, upload), (song, cover), (upload, cover)]
            .into_iter()
            .map(|pair| (pair, ChannelMask(1)))
            .collect();
        let config = SoftMatchConfig {
            script_path: path.display().to_string(),
            apply_relates: true,
            embed_db_path: None,
            embed_dim: 256,
            embed_k: 20,
            embed_sim_threshold: 0.45,
            embed_max_pages: 1,
            candidate_max_block: 50,
            candidate_ngram_k: 30,
            verbose_decisions: false,
            http_client: None,
            progress: None,
        };
        let stats = score_candidates(
            &db,
            entries,
            None,
            &ctx,
            &known,
            &HashMap::new(),
            &[],
            &config,
            None,
            Some(channels),
            &[],
            &[],
        )
        .await
        .unwrap();
        assert_eq!(
            stats["track"],
            [1, 1, 0, 2],
            "merge, relate, distinct, defer"
        );

        let identity = db.soft_identity_projection().await.unwrap();
        assert!(identity.are_same(song, upload));
        let rows: Vec<_> = db
            .relations_around(cover)
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.enabled && r.kind == DERIVED_FROM)
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].entry_a, rows[0].entry_b),
            (song.min(upload), cover)
        );
        let extra: serde_json::Value =
            serde_json::from_str(rows[0].extra.as_deref().unwrap()).unwrap();
        assert_eq!(
            extra["derived_entry"],
            serde_json::json!(cover),
            "the member pair's direction"
        );
        assert_eq!(extra["reason"], "view");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn edition_pass_keeps_merged_direction_when_member_defers() {
        use crate::musicdb::DERIVED_FROM;

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let inst = insert_track(&db, "musicbrainz", "i", "Song (instrumental)", 200_000).await;
        let song = insert_track(&db, "spotify", "a", "Song", 200_000).await;
        let upload = insert_track(&db, "youtube", "b", "Song", 201_000).await;

        let dir = std::env::temp_dir().join(format!("two-pass-defer-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("match.rhai");
        std::fs::write(
            &path,
            r#"
            fn init() { #{} }
            fn decide(ctx, a, b) {
                if ctx.phase == "identity" {
                    if a.title == b.title { return merge(0.99, "same"); }
                    return defer(0.5, "nominate");
                }
                // Merged view crosses the relate bar with clear direction.
                if a.pairs.len() + b.pairs.len() == 3 {
                    let side = if a.title == "Song (instrumental)" { "a" } else { "b" };
                    return relate("derived_from", 0.91, "view", #{ derived_side: side, transformation: "instrumental" });
                }
                // Single unmerged member pair falls slightly below the relate bar.
                defer(0.82, "below relate threshold")
            }
            "#,
        )
        .unwrap();
        let ctx = load_script(path.to_str().unwrap(), None, None, None)
            .await
            .unwrap();
        let known = KnownRelations::load(&db).await.unwrap();
        let ids = [inst, song, upload];
        let entries = entry_infos_by_ids(&db, &ids).await.unwrap();
        let channels: CandidateChannels = [(song, upload), (inst, song), (inst, upload)]
            .into_iter()
            .map(|pair| (pair, ChannelMask(1)))
            .collect();
        let config = SoftMatchConfig {
            script_path: path.display().to_string(),
            apply_relates: true,
            embed_db_path: None,
            embed_dim: 256,
            embed_k: 20,
            embed_sim_threshold: 0.45,
            embed_max_pages: 1,
            candidate_max_block: 50,
            candidate_ngram_k: 30,
            verbose_decisions: false,
            http_client: None,
            progress: None,
        };
        score_candidates(
            &db,
            entries,
            None,
            &ctx,
            &known,
            &HashMap::new(),
            &[],
            &config,
            None,
            Some(channels),
            &[],
            &[],
        )
        .await
        .unwrap();

        let rows: Vec<_> = db
            .relations_around(inst)
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.enabled && r.kind == DERIVED_FROM)
            .collect();
        assert_eq!(rows.len(), 1);
        let extra: serde_json::Value =
            serde_json::from_str(rows[0].extra.as_deref().unwrap()).unwrap();
        assert_eq!(extra["derived_entry"], serde_json::json!(inst));
        assert_eq!(extra["source_entry"], serde_json::json!(song.min(upload)));
        assert!(extra.get("slot_child").is_none());
        std::fs::remove_dir_all(dir).ok();
    }

    /// A version whose slot is taken refuses the edge, even when the other
    /// side's slot is free; undirected pairs are refused (`Undirected`), and
    /// chains exceeding the star-depth firewall are refused (`DepthCap`).
    #[test]
    fn taken_slot_refuses_the_edge() {
        let known = KnownRelations::build(SoftIdentityProjection::default(), vec![]);
        let mut parents = known.edition_parents();
        parents.taken.insert(2);
        assert_eq!(
            parents.child(1, 2, Some(2), None, None, false),
            Err(EditionSkip::SlotTaken)
        );
        assert_eq!(
            parents.child(1, 2, None, None, None, false),
            Err(EditionSkip::Undirected),
            "undirected pair has no free-slot fallback"
        );
        parents.originals.insert(4);
        assert_eq!(
            parents.child(3, 4, Some(4), None, None, false),
            Err(EditionSkip::Original)
        );
        assert_eq!(
            parents.child(3, 4, None, None, None, false),
            Ok(3),
            "known original directs the other side"
        );
        parents.taken.insert(3);
        assert_eq!(
            parents.child(3, 4, Some(3), None, None, false),
            Err(EditionSkip::SlotTaken),
            "an original takes no parent"
        );
    }

    /// Learned edition edges obey the star-depth firewall: depth 1 attaches to
    /// roots; depth 2 requires `allow_depth2` (same artist or exact-core
    /// explicit transformation); depth 3 is always refused.
    #[test]
    fn star_depth_firewall_blocks_chains() {
        let known = KnownRelations::build(SoftIdentityProjection::default(), vec![]);
        let mut parents = known.edition_parents();
        // Root 1 <- Child 2 (depth 1)
        assert_eq!(parents.child(1, 2, Some(2), None, None, false), Ok(2));
        parents.add_edge(1, 2, 2);
        assert_eq!(parents.learned_depth(1), 0);
        assert_eq!(parents.learned_depth(2), 1);

        // Chaining Child 3 off Child 2 without allow_depth2 is refused
        assert_eq!(
            parents.child(2, 3, Some(3), None, None, false),
            Err(EditionSkip::DepthCap)
        );
        // Same-artist / explicit-xform depth 2 is permitted
        assert_eq!(parents.child(2, 3, Some(3), None, None, true), Ok(3));
        parents.add_edge(2, 3, 3);
        assert_eq!(parents.learned_depth(3), 2);

        // Depth 3 is always refused even with allow_depth2
        assert_eq!(
            parents.child(3, 4, Some(4), None, None, true),
            Err(EditionSkip::DepthCap)
        );
    }

    #[test]
    fn merged_view_unions_member_sets() {
        let mut a = track_entry(1, vec![200_000], 1);
        let mut b = titled_entry(2, "Song (Live)", "youtube", vec![201_000, 200_000]);
        a.release_dates = vec!["2020-01-01".into()];
        b.entry_type = "track".into();
        b.release_dates = vec!["2019-05-05".into()];
        let view = merged_view(1, &[&a, &b]);
        assert_eq!(view.entry_id, 1);
        assert_eq!(view.members, vec![1, 2]);
        assert_eq!(view.durations, vec![200_000, 201_000]);
        assert_eq!(view.release_dates, vec!["2019-05-05", "2020-01-01"]);
        assert_eq!(view.pairs.len(), 2);
        assert_eq!(
            view.best_title.as_deref(),
            Some("Song"),
            "clean sources first"
        );

        let plain = titled_entry(3, "Song", "musicbrainz", vec![]);
        let live = titled_entry(4, "Song (Live at Budokan)", "musicbrainz", vec![]);
        assert_eq!(marked_side(&plain, &live), Some(4));
        assert_eq!(marked_side(&live, &view), None, "both marked");
        let mv = titled_entry(5, "Song (Official MV)", "youtube", vec![]);
        assert_eq!(marked_side(&plain, &mv), None, "an MV is no version");
    }

    /// Stored learned rows replayed under the one-parent rule: a version
    /// takes one parent, a known original none, and the two songs stay
    /// apart.
    #[tokio::test]
    async fn repairs_keep_one_parent_per_version() {
        use crate::musicdb::DERIVED_FROM;

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let original_1 = insert_track(&db, "musicbrainz", "o1", "Song", 200_000).await;
        let cover_1 = insert_track(&db, "musicbrainz", "c1", "Song", 210_000).await;
        let original_2 = insert_track(&db, "musicbrainz", "o2", "Song", 190_000).await;
        let cover_2 = insert_track(&db, "musicbrainz", "c2", "Song", 195_000).await;
        let new = insert_track(&db, "youtube", "n", "Song", 205_000).await;
        for (original, cover) in [(original_1, cover_1), (original_2, cover_2)] {
            let extra = format!(r#"{{"derived_entry":{cover},"source_entry":{original}}}"#);
            db.upsert_relation(original, cover, "cover", 1.0, PROVIDER_ORIGIN, Some(&extra))
                .await
                .unwrap();
        }
        db.upsert_relation(new, cover_1, DERIVED_FROM, 0.9, "heuristic", None)
            .await
            .unwrap();
        db.upsert_relation(new, original_2, DERIVED_FROM, 0.8, "heuristic", None)
            .await
            .unwrap();
        let backwards = format!(r#"{{"derived_entry":{original_1},"source_entry":{new}}}"#);
        db.upsert_relation(
            new,
            original_1,
            DERIVED_FROM,
            0.7,
            "heuristic",
            Some(&backwards),
        )
        .await
        .unwrap();

        let repairs = edition_parent_repairs(&db).await.unwrap();
        let kept: Vec<_> = repairs
            .kept
            .iter()
            .map(|(row, child)| (row.entry_a, row.entry_b, *child))
            .collect();
        assert_eq!(
            kept,
            vec![(original_2, new, Some(new))],
            "through the original"
        );
        let mut dropped: Vec<_> = repairs
            .dropped
            .iter()
            .map(|(row, skip)| (row.entry_a, row.entry_b, *skip))
            .collect();
        dropped.sort();
        assert_eq!(
            dropped,
            vec![
                (original_1, new, EditionSkip::Original),
                (cover_1, new, EditionSkip::Undirected),
            ]
        );
        assert_eq!(repairs.sizes_before[0], 5);
        assert_eq!(repairs.sizes_after[..2], [3, 2]);
    }

    #[test]
    fn later_released_compares_known_precision() {
        let dated = |id, date: &str| EntryInfo {
            release_dates: vec![date.to_string()],
            ..titled_entry(id, "Song", "youtube", vec![])
        };
        let later = |a: &str, b: &str| later_released(&dated(1, a), &dated(2, b));
        assert_eq!(later("2008-08-31 XX:XX:XX", "2021-02-01 10:00:00"), Some(2));
        assert_eq!(later("2021-XX-XX XX:XX:XX", "2008-08-31"), Some(1));
        assert_eq!(
            later("2021-XX-XX XX:XX:XX", "2021-03-04"),
            None,
            "same year"
        );
        assert_eq!(later("0-XX-XX XX:XX:XX", "2021-03-04"), None, "no year");
    }

    /// One disc of `titles` on a provider, as the importer stores a tracklist.
    async fn insert_disc(
        db: &MusicDb,
        source: &str,
        id: &str,
        titles: &[&str],
        lens: &[i64],
    ) -> Vec<i64> {
        let release = db
            .insert_entry(Some(crate::providers::types::EntryType::Release))
            .await
            .unwrap();
        db.upsert_stub_pair(source, id, release, None, None)
            .await
            .unwrap();
        let mut tracks = Vec::new();
        for (i, (title, &ms)) in titles.iter().zip(lens).enumerate() {
            let track_id = format!("{id}-{i}");
            tracks.push(insert_track(db, source, &track_id, title, ms).await);
            db.insert_child_edge(
                source,
                id,
                source,
                &track_id,
                Some(1),
                Some(i as i32 + 1),
                None,
            )
            .await
            .unwrap();
        }
        tracks
    }

    /// Two providers' discs of the same lengths merge track for track, in
    /// the online and in the full scan, though the script calls every pair
    /// distinct and every title but two is in another language.
    #[tokio::test]
    async fn album_pairs_merge_whatever_the_script_says() {
        let lens = [200_000, 215_000, 180_000, 240_000, 199_000];
        let dir = std::env::temp_dir().join(format!("album-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("match.rhai");
        std::fs::write(&path, "fn decide(ctx, a, b) { distinct() }").unwrap();
        let config = SoftMatchConfig {
            script_path: path.display().to_string(),
            apply_relates: true,
            embed_db_path: None,
            embed_dim: 256,
            embed_k: 20,
            embed_sim_threshold: 0.45,
            embed_max_pages: 1,
            candidate_max_block: 50,
            candidate_ngram_k: 30,
            verbose_decisions: false,
            http_client: None,
            progress: None,
        };
        for full in [false, true] {
            let db = MusicDb::new("sqlite::memory:").await.unwrap();
            let en = insert_disc(
                &db,
                "spotify",
                "en",
                &["Glider", "Moon", "Three", "Four", "Five"],
                &lens,
            )
            .await;
            let ja = insert_disc(
                &db,
                "musicbrainz",
                "ja",
                &["グライダー", "Moon", "三", "四", "five"],
                &lens.map(|ms| ms + 600),
            )
            .await;
            // The same lengths with other titles share nothing to go on.
            insert_disc(
                &db,
                "musicbrainz",
                "other",
                &["a", "b", "c", "d", "e"],
                &lens,
            )
            .await;
            if full {
                match_db(&db, &DedupConfig::default(), &[], &config)
                    .await
                    .unwrap();
            } else {
                backfill_block_key_index(&db).await.unwrap();
                match_changed_entries(&db, &DedupConfig::default(), &[], &config)
                    .await
                    .unwrap();
            }
            let identity = db.soft_identity_projection().await.unwrap();
            for (a, b) in en.iter().zip(&ja) {
                assert!(identity.are_same(*a, *b), "full scan: {full}");
            }
            assert!(!identity.are_same(en[0], en[1]));
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// Online soft-dedup checks new entries, skips them once checked, and
    /// checks one again when it gains a pair.
    #[tokio::test]
    async fn online_pass_checks_only_new_or_changed_entries() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        insert_track(&db, "youtube", "a", "Song", 200_000).await;
        let b = insert_track(&db, "spotify", "b", "Song", 200_000).await;

        let dir = std::env::temp_dir().join(format!("changed-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("match.rhai");
        std::fs::write(&path, "fn decide(ctx, a, b) { distinct() }").unwrap();
        #[derive(Default)]
        struct Phases(Mutex<Vec<ImportPhase>>);
        impl ImportProgress for Phases {
            fn phase(&self, phase: &ImportPhase) {
                self.0.lock().unwrap().push(phase.clone());
            }
        }
        let phases = Arc::new(Phases::default());
        let config = SoftMatchConfig {
            script_path: path.display().to_string(),
            apply_relates: true,
            embed_db_path: None,
            embed_dim: 256,
            embed_k: 20,
            embed_sim_threshold: 0.45,
            embed_max_pages: 1,
            candidate_max_block: 50,
            candidate_ngram_k: 30,
            verbose_decisions: false,
            http_client: None,
            progress: Some(phases.clone()),
        };
        // Whether the pass searched for candidates, and what's left to check.
        let pass = || async {
            phases.0.lock().unwrap().clear();
            // A change in the same ms as a pass starts is checked again.
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            match_changed_entries(&db, &DedupConfig::default(), &[], &config)
                .await
                .unwrap();
            let searched = phases
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|phase| matches!(phase, ImportPhase::Candidates { .. }));
            (
                searched,
                db.entries_changed_since_softmatch().await.unwrap(),
            )
        };

        assert_eq!(pass().await, (true, vec![]));
        assert_eq!(pass().await, (false, vec![]), "nothing changed");

        db.upsert_stub_pair("musicbrainz", "b", b, None, None)
            .await
            .unwrap();
        assert_eq!(db.entries_changed_since_softmatch().await.unwrap(), [b]);
        assert_eq!(pass().await, (true, vec![]));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn decide_batch_scores_chunks_in_order() {
        let dir = std::env::temp_dir().join(format!("decide-batch-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("match.rhai");
        std::fs::write(
            &path,
            r#"
            fn decide(ctx, a, b) { throw "decide_batch should be used instead of decide"; }
            fn decide_batch(ctx, items) {
                items.map(|pair| {
                    let a = pair[0];
                    if a.title == "m" { return merge(0.95, "batched"); }
                    if a.title == "r" { return relate("derived_from", 0.9, "batched", #{}); }
                    distinct()
                })
            }
            "#,
        )
        .unwrap();
        let ctx = load_script(path.to_str().unwrap(), None, None, None)
            .await
            .unwrap();
        let pair = |n: i64, t: &str| {
            (
                Arc::new(titled_entry(2 * n, t, "youtube", vec![])),
                Arc::new(titled_entry(2 * n + 1, t, "spotify", vec![])),
                (),
            )
        };
        let pairs = vec![pair(0, "x"), pair(1, "m"), pair(2, "r")];
        let verdicts = script_verdicts(&ctx, &pairs);
        let names: Vec<&str> = verdicts
            .iter()
            .map(|v| verdict_name(&v.as_ref().unwrap().verdict))
            .collect();
        assert_eq!(names, ["DISTINCT", "MERGE", "RELATE"]);
        std::fs::remove_dir_all(dir).ok();
    }

    /// `refine` sees every non-DISTINCT verdict with its entries, can replace
    /// it (carrying `origin`/`model_version` through to the DB writes), keep
    /// it (`item.verdict` or `()`), and never sees DISTINCT pairs.
    #[tokio::test]
    async fn refine_replaces_keeps_and_skips_distinct() {
        let dir = std::env::temp_dir().join(format!("refine-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("match.rhai");
        std::fs::write(
            &path,
            r#"
            fn decide(ctx, a, b) {
                if a.title == "x" { return distinct(); }
                if a.title == "m" { return merge(0.9, "script"); }
                defer(0.4, "unsure")
            }
            fn refine(ctx, items) {
                items.map(|it| {
                    if it.verdict.verdict == "distinct" { throw "refine saw a distinct pair"; }
                    if it.a.title == "d1" {
                        let v = merge(0.8, "asked");
                        v.origin = "jev";
                        v.model_version = "typesafe-jev/2";
                        return v;
                    }
                    if it.a.title == "d2" { return (); }
                    it.verdict
                })
            }
            "#,
        )
        .unwrap();
        let ctx = load_script(path.to_str().unwrap(), None, None, None)
            .await
            .unwrap();
        let pair = |n: i64, t: &str| {
            (
                Arc::new(titled_entry(2 * n, t, "youtube", vec![])),
                Arc::new(titled_entry(2 * n + 1, t, "spotify", vec![])),
                (),
            )
        };
        let pairs = vec![pair(0, "x"), pair(1, "m"), pair(2, "d1"), pair(3, "d2")];
        #[derive(Default)]
        struct Phases(Mutex<Vec<ImportPhase>>);
        impl ImportProgress for Phases {
            fn phase(&self, phase: &ImportPhase) {
                self.0.lock().unwrap().push(phase.clone());
            }
        }
        let phases = Phases::default();
        let mut verdicts = script_verdicts(&ctx, &pairs);
        refine_verdicts(&ctx, &pairs, &mut verdicts, &|id| id, Some(&phases));
        // The three non-DISTINCT pairs: the MERGE, then the two DEFERs.
        assert_eq!(
            *phases.0.lock().unwrap(),
            [
                ImportPhase::Refining { done: 0, total: 3 },
                ImportPhase::Refining { done: 1, total: 3 },
            ]
        );
        let got: Vec<(&str, String, Option<String>)> = verdicts
            .iter()
            .map(|v| {
                let v = v.as_ref().unwrap();
                (
                    verdict_name(&v.verdict),
                    v.origin.clone(),
                    v.model_version.clone(),
                )
            })
            .collect();
        let heuristic = || "heuristic".to_owned();
        assert_eq!(
            got,
            vec![
                ("DISTINCT", heuristic(), None),
                ("MERGE", heuristic(), None),
                ("MERGE", "jev".to_owned(), Some("typesafe-jev/2".to_owned())),
                ("DEFER", heuristic(), None),
            ]
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// DEFER pairs are asked about once per pair of identity clusters,
    /// strongest first, after the run's merges, including merges `refine`
    /// itself returned for an earlier chunk.
    #[tokio::test]
    async fn refine_asks_each_cluster_pair_once() {
        let dir = std::env::temp_dir().join(format!("refine-cluster-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("match.rhai");
        std::fs::write(
            &path,
            r#"
            fn decide(ctx, a, b) {
                if a.title == "m" { return merge(0.9, "script"); }
                defer(parse_float(b.title), "unsure")
            }
            fn refine(ctx, items) {
                items.map(|it| {
                    if it.verdict.verdict != "defer" { return (); }
                    if it.a.title == "jm" { return merge(0.8, "asked"); }
                    defer(0.1, "asked")
                })
            }
            "#,
        )
        .unwrap();
        let ctx = load_script(path.to_str().unwrap(), None, None, None)
            .await
            .unwrap();
        let entry = |id: i64, title: &str| Arc::new(titled_entry(id, title, "youtube", vec![]));
        let pair = |a: i64, label: &str, b: i64, conf: &str| (entry(a, label), entry(b, conf), ());
        let pairs = vec![
            pair(1, "m", 2, "0"),        // model merge: 1 ~ 2
            pair(1, "same", 2, "0.9"),   // already one identity
            pair(1, "weaker", 3, "0.5"), // one identity once "jm" merges
            pair(2, "jm", 3, "0.6"),     // asked first; refine merges 3 in
            pair(3, "later", 5, "0.3"),  // asked
            pair(1, "after", 5, "0.2"),  // same cluster pair as "later"
        ];
        let mut verdicts = script_verdicts(&ctx, &pairs);
        refine_verdicts_in(&ctx, &pairs, &mut verdicts, &|id| id, None, 1);
        let got: Vec<(&str, String)> = verdicts
            .iter()
            .map(|v| {
                let v = v.as_ref().unwrap();
                let reason = match &v.verdict {
                    Verdict::Merge { reason, .. } | Verdict::Defer { reason, .. } => reason.clone(),
                    _ => String::new(),
                };
                (verdict_name(&v.verdict), reason)
            })
            .collect();
        let row = |v: &'static str, r: &str| (v, r.to_owned());
        assert_eq!(
            got,
            vec![
                row("MERGE", "script"),
                row("DEFER", "unsure"),
                row("DEFER", "unsure"),
                row("MERGE", "asked"),
                row("DEFER", "asked"),
                row("DEFER", "unsure"),
            ]
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// learned-matcher's `jev.rhai` pure helpers: handle extraction, the
    /// answer → verdict mapping, ordered JSON, and the question files.
    #[tokio::test]
    async fn jev_module_helpers() {
        let Some(lm) = crate::test_utils::learned_matcher_dir() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("jev-test-{}", std::process::id()));
        let config = lm.join("rhai");
        std::fs::create_dir_all(dir.join("jev")).unwrap();
        std::fs::copy(config.join("jev.rhai"), dir.join("jev.rhai")).unwrap();
        for t in ["track", "artist", "release", "release_group"] {
            let file = format!("jev/{t}.json");
            std::fs::copy(config.join(&file), dir.join(&file)).unwrap();
        }
        let path = dir.join("t.rhai");
        std::fs::write(
            &path,
            r#"
            fn handle(id) { import "jev" as jev; jev::extract_handle(id) }
            fn verdict(args) {
                import "jev" as jev;
                let conf = if args.len() > 3 { parse_float(args[3]) } else { 0.97 };
                let answers = #{ identity: #{ "type": "choice", choice: args[0], confidence: conf } };
                if args.len() > 1 {
                    answers.kind = #{ "type": "choice", choice: args[1] };
                    answers.direction = #{ "type": "choice", choice: args[2] };
                }
                jev::to_verdict(#{ answers: answers }, if args.len() > 1 { "track" } else { "artist" })
            }
            fn ordered(unused) {
                import "jev" as jev;
                jev::obj([["z", 1], ["a", jev::raw(jev::arr(["x", jev::raw("{\"k\":2}")]))]])
            }
            fn questions(unused) { import "jev" as jev; jev::questions() }
            "#,
        )
        .unwrap();
        let ctx = load_script(path.to_str().unwrap(), None, None, None)
            .await
            .unwrap();
        let call = |f: &str, arg: Dynamic| -> Dynamic {
            ctx.engine
                .call_fn(&mut ctx.base_scope.clone(), &ctx.ast, f, (arg,))
                .unwrap()
        };

        let handle = |id: &str| call("handle", id.into()).try_cast::<String>();
        assert_eq!(
            handle("https://www.youtube.com/@SomeArtist").as_deref(),
            Some("SomeArtist")
        );
        assert_eq!(
            handle("https://www.youtube.com/user/10feetVEVOxx").as_deref(),
            Some("10feetVEVOxx")
        );
        assert_eq!(
            handle("https://www.youtube.com/%E3%81%A0%E3%81%84").as_deref(),
            Some("だい")
        );
        for opaque in [
            "https://www.youtube.com/channel/UCxxxxxxxxxxxxxxxxxxxxxx",
            "https://www.discogs.com/artist/123456",
            "https://youtu.be/cl_Qikl7YaE",
            "https://www.youtube.com/watch?v=cl_Qikl7YaE",
            "https://www.youtube.com/shorts/cl_Qikl7YaE",
            "https://musicbrainz.org/artist/5b11f4ce-a62d-471e-81fc-a69a8278c7da",
            "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC",
            "https://www.wikidata.org/wiki/Q12345",
        ] {
            assert_eq!(handle(opaque), None, "{opaque}");
        }

        let verdict = |args: &[&str]| {
            let args: rhai::Array = args.iter().map(|a| Dynamic::from(a.to_string())).collect();
            scored_from_dynamic(call("verdict", args.into()))
        };
        let merge = verdict(&["same_identity", "not_applicable", "neither"]);
        assert!(
            matches!(&merge.verdict, Verdict::Merge { confidence, reason }
            if *confidence == 0.97
                && reason == "jev-latest v2.1: same_identity (kind=not_applicable, direction=neither)")
        );
        assert_eq!(merge.origin, "jev");
        assert_eq!(merge.model_version.as_deref(), Some("typesafe-jev/v2.1"));
        let derived = verdict(&["derived", "cover", "a_is_original"]);
        assert!(
            matches!(&derived.verdict, Verdict::Relate { kind, metadata: Some(m), .. }
            if kind == "derived_from"
                && *m == serde_json::json!({"transformation": "cover", "derived_side": "b"}))
        );
        // Below jev.rhai's min_confidence(), neither answer is acted on.
        for low in [
            ["same_identity", "not_applicable", "neither", "0.6"],
            ["derived", "cover", "a_is_original", "0.6"],
        ] {
            assert!(
                matches!(verdict(&low).verdict, Verdict::Defer { .. }),
                "{low:?}"
            );
        }
        let alt = verdict(&["derived", "alt_version", "neither"]);
        assert!(
            matches!(&alt.verdict, Verdict::Relate { metadata: Some(m), .. }
            if *m == serde_json::json!({}))
        );
        assert!(matches!(
            verdict(&["sibling", "cover", "neither"]).verdict,
            Verdict::Distinct
        ));
        assert!(matches!(
            verdict(&["unrelated", "not_applicable", "neither"]).verdict,
            Verdict::Distinct
        ));
        assert!(matches!(
            verdict(&["different_identity"]).verdict,
            Verdict::Distinct
        ));
        assert!(matches!(
            verdict(&["unsure"]).verdict,
            Verdict::Defer { .. }
        ));

        assert_eq!(
            call("ordered", Dynamic::UNIT).cast::<String>(),
            r#"{"z":1,"a":["x",{"k":2}]}"#
        );

        let qs = call("questions", Dynamic::UNIT).cast::<RhaiMap>();
        let q = |t: &str| -> serde_json::Value {
            serde_json::from_str(&qs[t].clone().cast::<String>()).unwrap()
        };
        let track = q("track");
        let criteria = &track["identity"]["criteria"];
        for c in ["same_identity", "derived", "sibling", "unrelated", "unsure"] {
            assert!(criteria[c].is_string(), "track criterion {c}");
        }
        assert!(track["kind"]["criteria"]["cover"].is_string());
        assert!(track["direction"]["criteria"]["a_is_original"].is_string());
        for t in ["artist", "release", "release_group"] {
            let criteria = &q(t)["identity"]["criteria"];
            for c in ["same_identity", "different_identity", "unsure"] {
                assert!(criteria[c].is_string(), "{t} criterion {c}");
            }
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// A script without `init()` gets a unit context; one whose `init()`
    /// throws (its matcher library missing) doesn't load at all.
    #[tokio::test]
    async fn failing_init_fails_the_load() {
        let dir = std::env::temp_dir().join(format!("init-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let load = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            async move { load_script(path.to_str().unwrap(), None, None, None).await }
        };
        let ctx = load("none.rhai", "fn decide(a, b) { () }").await.unwrap();
        assert!(ctx.user_ctx.is_unit());
        let ctx = load("ok.rhai", "fn init() { #{ h: 1 } }").await.unwrap();
        assert!(ctx.user_ctx.is_map());
        let err = load("bad.rhai", r#"fn init() { throw "needs --features ffi"; }"#)
            .await
            .err()
            .expect("a throwing init() fails the load");
        assert!(err.to_string().contains("init() failed"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// learned-matcher's `csv.rhai` quotes exactly the fields that need it.
    #[tokio::test]
    async fn csv_module_quotes_fields() {
        let Some(lm) = crate::test_utils::learned_matcher_dir() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("csv-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(lm.join("rhai/csv.rhai"), dir.join("csv.rhai")).unwrap();
        let path = dir.join("t.rhai");
        std::fs::write(
            &path,
            r#"fn row(unused) {
                import "csv" as csv;
                csv::row(["plain", (), 1, 0.5, "a,b", "say \"hi\"", "two\nlines"])
            }"#,
        )
        .unwrap();
        let ctx = load_script(path.to_str().unwrap(), None, None, None)
            .await
            .unwrap();
        let row: String = ctx
            .engine
            .call_fn(&mut ctx.base_scope.clone(), &ctx.ast, "row", ((),))
            .unwrap();
        assert_eq!(
            row,
            "plain,,1,0.5,\"a,b\",\"say \"\"hi\"\"\",\"two\nlines\""
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// What a run can read from a relation snapshot about `ids`, in a form
    /// two snapshots can be compared by: per entry its component, song and
    /// provider facts, plus every relation set restricted to these entries.
    fn known_view(known: &KnownRelations, ids: &BTreeSet<i64>) -> Vec<String> {
        let canon: BTreeSet<i64> = ids.iter().map(|&id| known.canon(id)).collect();
        let sorted = |set: Option<&BTreeSet<i64>>| set.cloned().unwrap_or_default();
        let mut view = Vec::new();
        for &id in ids {
            let c = known.canon(id);
            let mut members = known
                .identity
                .members_by_component
                .get(&c)
                .cloned()
                .unwrap_or_else(|| vec![c]);
            members.sort_unstable();
            let mut song = known.editions.members_of(c);
            song.sort_unstable();
            view.push(format!(
                "{id}: canon {c} members {members:?} song {song:?} default {} original {:?} \
                 parent {:?} rank {} originals {:?} derivatives {:?} taken {} learned {:?} \
                 known_original {} is_original {}",
                known.editions.default_member_of(c),
                known.editions.original_of(c),
                known.editions.parent_of(c),
                known.editions.rank_target(c),
                sorted(known.originals.get(&c)),
                sorted(known.derivatives.get(&c)),
                known.parent_taken.contains(&c),
                known.learned_parent.get(&c),
                known.known_originals.contains(&c),
                known.is_original(id),
            ));
        }
        let within = |set: &mut dyn Iterator<Item = (i64, i64)>, keep: &BTreeSet<i64>| {
            set.filter(|(a, b)| keep.contains(a) && keep.contains(b))
                .collect::<BTreeSet<_>>()
        };
        view.push(format!(
            "related {:?}",
            within(&mut known.related.iter().copied(), &canon)
        ));
        view.push(format!(
            "rejected {:?}",
            within(&mut known.rejected.iter().copied(), ids)
        ));
        view.push(format!(
            "cannot {:?}",
            within(&mut known.identity.cannot_pairs().iter().copied(), &canon)
        ));
        view.push(format!(
            "different_song {:?}",
            within(
                &mut known.editions.different_pairs().iter().copied(),
                &canon
            )
        ));
        view
    }

    /// Asserts the focused snapshot around `seeds` reads like `full` on every
    /// entry it reached, and returns how many entries that was.
    async fn assert_focused_matches_full(
        db: &MusicDb,
        full: &KnownRelations,
        seeds: &BTreeSet<i64>,
    ) -> usize {
        let reached: BTreeSet<i64> = db
            .relation_neighborhood(seeds.iter().copied())
            .await
            .unwrap()
            .reached
            .into_iter()
            .collect();
        assert!(reached.is_superset(seeds));
        let focused = KnownRelations::load_around(db, seeds.iter().copied())
            .await
            .unwrap();
        let (want, got) = (known_view(full, &reached), known_view(&focused, &reached));
        for (w, g) in want.iter().zip(&got) {
            assert_eq!(g, w, "focused relation snapshot differs (seeds {seeds:?})");
        }
        assert_eq!(got.len(), want.len());
        reached.len()
    }

    /// Focused relation snapshots answer exactly like the full one, over a
    /// random graph with identity chains, cannot-link conflicts, songs,
    /// `different_song` blocks, tombstones and provider derivations.
    #[tokio::test]
    async fn focused_relations_match_full_load() {
        for seed in [7, 8, 9] {
            focused_relations_match_full_load_for(seed).await;
        }
    }

    async fn focused_relations_match_full_load_for(seed: u64) {
        use crate::musicdb::{DERIVED_FROM, DIFFERENT_IDENTITY, SAME_IDENTITY};

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let mut ids = Vec::new();
        for i in 0..80 {
            ids.push(insert_track(&db, "youtube", &format!("t{i}"), "Song", 200_000).await);
        }
        let mut rng = fastrand::Rng::with_seed(seed);
        let kinds = [
            SAME_IDENTITY,
            SAME_IDENTITY,
            SAME_IDENTITY,
            DIFFERENT_IDENTITY,
            DIFFERENT_SONG,
            DERIVED_FROM,
            DERIVED_FROM,
            "cover",
            "remix",
        ];
        let origins = ["heuristic", "manual", PROVIDER_ORIGIN, "jev"];
        for _ in 0..90 {
            let (a, b) = (ids[rng.usize(..ids.len())], ids[rng.usize(..ids.len())]);
            if a == b {
                continue;
            }
            let kind = kinds[rng.usize(..kinds.len())];
            let origin = origins[rng.usize(..origins.len())];
            let extra = (EDITION_KINDS.contains(&kind) && rng.bool()).then(|| {
                let (derived, source) = if rng.bool() { (a, b) } else { (b, a) };
                format!(r#"{{"derived_entry":{derived},"source_entry":{source}}}"#)
            });
            db.upsert_relation(a, b, kind, rng.f64(), origin, extra.as_deref())
                .await
                .unwrap();
            if rng.u8(..10) == 0 {
                db.set_relation_enabled(a, b, kind, false).await.unwrap();
            }
        }
        let full = KnownRelations::load(&db).await.unwrap();
        let mut largest = 0;
        for round in 0..40 {
            let n = 1 + round % 5;
            let seeds: BTreeSet<i64> = (0..n).map(|_| ids[rng.usize(..ids.len())]).collect();
            largest = largest.max(assert_focused_matches_full(&db, &full, &seeds).await);
        }
        assert!(largest > 10, "the graph should have non-trivial clusters");
    }

    /// The same check on a real library: set `MUSICLIB_EQUIVALENCE_DB` to a
    /// snapshot of musiclib.db (it is opened read-write, so not the live
    /// one) and run with `--ignored`. Seeds are spread over the whole id
    /// range, plus the entries in `MUSICLIB_EQUIVALENCE_SEEDS` (a file of
    /// whitespace-separated ids) when set.
    #[tokio::test]
    #[ignore]
    async fn focused_relations_match_full_load_on_snapshot() {
        let path = std::env::var("MUSICLIB_EQUIVALENCE_DB").expect("MUSICLIB_EQUIVALENCE_DB");
        let db = MusicDb::new(&format!("sqlite://{path}")).await.unwrap();
        let full = KnownRelations::load(&db).await.unwrap();
        let all: Vec<i64> = {
            let mut ids: Vec<i64> = full.identity.component_by_entry.keys().copied().collect();
            ids.sort_unstable();
            ids
        };
        let mut seed_sets: Vec<BTreeSet<i64>> = Vec::new();
        if let Ok(file) = std::env::var("MUSICLIB_EQUIVALENCE_SEEDS") {
            let text = std::fs::read_to_string(file).unwrap();
            seed_sets.push(
                text.split_whitespace()
                    .map(|id| id.parse().unwrap())
                    .collect(),
            );
        }
        let mut rng = fastrand::Rng::with_seed(11);
        for n in [1, 2, 5, 20, 200, 2000] {
            for _ in 0..3 {
                seed_sets.push((0..n).map(|_| all[rng.usize(..all.len())]).collect());
            }
        }
        for seeds in &seed_sets {
            let reached = assert_focused_matches_full(&db, &full, seeds).await;
            eprintln!("{} seed(s): {reached} entries agree", seeds.len());
        }
    }
}
