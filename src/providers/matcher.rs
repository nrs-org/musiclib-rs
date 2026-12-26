use std::sync::Arc;

use futures::{Stream, StreamExt, stream::BoxStream};
use regex::Regex;
use std::{
    pin::Pin,
    task::{Context, Poll},
};
use tokio::sync::OnceCell;

use crate::providers::std_values::StandardProviderKeys;
use crate::providers::{
    CanonicalizeProvider, FetchProvider,
    backends::{
        musicbrainz::matcher::evaluate as evaluate_musicbrainz,
        youtube_api::matcher::evaluate as evaluate_youtube,
    },
    types::{
        CachedChildSource, CanonicalizeResult, ChildFetchOptions, ChildMatcher, ChildMatcherExpr,
        ChildRef, ChildSource, CompiledChildMatcher, CompiledEntryDataMatcher, CompiledMatcherExpr,
        CompiledMusicBrainzDataMatcher, CompiledYouTubeDataMatcher, EntityResult, EntryDataMatcher,
        EntryFetchOptionsPool, EntrySpecificData, EntryType, Error, MusicBrainzDataMatcher,
        OptionsId, OwnedCachedChildCursor, QuantifierMode, RelationMatcher, Tribool,
        YouTubeDataMatcher, child_next,
    },
};

pub struct CompiledChildRule {
    pub matcher: CompiledMatcherExpr,
    /// `None` means skip this child entirely; `Some(id)` means fetch with those options.
    pub options_id: Option<OptionsId>,
}

// --- Compilation ---

/// The compiled `child_rules` of `pool`'s entry `id`, compiled once per pool.
fn compiled_rules(
    pool: &EntryFetchOptionsPool,
    id: OptionsId,
) -> Result<Arc<[CompiledChildRule]>, Error> {
    if let Some(rules) = pool.compiled.0.get(&id) {
        return Ok(Arc::clone(&rules));
    }
    let rules: Arc<[CompiledChildRule]> = pool
        .get(id)
        .child_rules
        .iter()
        .map(|r| {
            Ok(CompiledChildRule {
                matcher: compile_expr(&r.matcher)?,
                options_id: r.options_id,
            })
        })
        .collect::<Result<_, Error>>()?;
    pool.compiled.0.insert(id, Arc::clone(&rules));
    Ok(rules)
}

fn compiled_expr_cost(expr: &CompiledMatcherExpr) -> u32 {
    match expr {
        CompiledMatcherExpr::Matcher(m) => match m {
            CompiledChildMatcher::Always => 0,
            CompiledChildMatcher::Relation(_) => 1,
            CompiledChildMatcher::EntryData(d) => match d {
                CompiledEntryDataMatcher::EntryType(_) => 2,
                CompiledEntryDataMatcher::ExternalType(_) => 2,
                CompiledEntryDataMatcher::HasSource(_) => 2,
                CompiledEntryDataMatcher::AppearsOn(_) => 1,
                CompiledEntryDataMatcher::CreditRole(_) => 5,
                CompiledEntryDataMatcher::NameRegex(_) => 5,
                CompiledEntryDataMatcher::UrlRegex(_) => 5,
                CompiledEntryDataMatcher::DurationRange { .. } => 20,
                CompiledEntryDataMatcher::YouTube(_) => 20,
                CompiledEntryDataMatcher::MusicBrainz(_) => 20,
            },
            CompiledChildMatcher::ChildrenSatisfy { .. } => 100,
        },
        CompiledMatcherExpr::Not(inner) => compiled_expr_cost(inner),
        // Cost of All/Any is their cheapest child — short-circuit means we may only
        // pay that minimum.
        CompiledMatcherExpr::All(exprs) | CompiledMatcherExpr::Any(exprs) => {
            exprs.iter().map(compiled_expr_cost).min().unwrap_or(0)
        }
    }
}

/// Compile a `ChildMatcherExpr` into a `CompiledMatcherExpr`: pre-compiles regexes and
/// sorts `All`/`Any` sub-expressions by ascending cost (post-order, so children are sorted
/// before their cost contributes to the parent's sort key).
pub fn compile_expr(expr: &ChildMatcherExpr) -> Result<CompiledMatcherExpr, Error> {
    Ok(match expr {
        ChildMatcherExpr::Matcher(m) => CompiledMatcherExpr::Matcher(compile_matcher(m)?),
        ChildMatcherExpr::Not(inner) => CompiledMatcherExpr::Not(Box::new(compile_expr(inner)?)),
        ChildMatcherExpr::All(exprs) => {
            let mut compiled: Vec<CompiledMatcherExpr> =
                exprs.iter().map(compile_expr).collect::<Result<_, _>>()?;
            compiled.sort_by_key(compiled_expr_cost);
            CompiledMatcherExpr::All(compiled)
        }
        ChildMatcherExpr::Any(exprs) => {
            let mut compiled: Vec<CompiledMatcherExpr> =
                exprs.iter().map(compile_expr).collect::<Result<_, _>>()?;
            compiled.sort_by_key(compiled_expr_cost);
            CompiledMatcherExpr::Any(compiled)
        }
    })
}

fn compile_matcher(m: &ChildMatcher) -> Result<CompiledChildMatcher, Error> {
    Ok(match m {
        ChildMatcher::Always => CompiledChildMatcher::Always,
        ChildMatcher::Relation(r) => CompiledChildMatcher::Relation(r.clone()),
        ChildMatcher::EntryData(d) => CompiledChildMatcher::EntryData(compile_entry_data(d)?),
        ChildMatcher::ChildrenSatisfy { matcher, mode } => CompiledChildMatcher::ChildrenSatisfy {
            matcher: Box::new(compile_expr(matcher)?),
            mode: *mode,
        },
    })
}

fn compile_entry_data(d: &EntryDataMatcher) -> Result<CompiledEntryDataMatcher, Error> {
    Ok(match d {
        EntryDataMatcher::EntryType(t) => CompiledEntryDataMatcher::EntryType(*t),
        EntryDataMatcher::ExternalType(s) => CompiledEntryDataMatcher::ExternalType(s.clone()),
        EntryDataMatcher::NameRegex(p) => CompiledEntryDataMatcher::NameRegex(Arc::new(
            Regex::new(p).map_err(|e| Error::InvalidPattern(e.to_string()))?,
        )),
        EntryDataMatcher::UrlRegex(p) => CompiledEntryDataMatcher::UrlRegex(Arc::new(
            Regex::new(p).map_err(|e| Error::InvalidPattern(e.to_string()))?,
        )),
        EntryDataMatcher::DurationRange { min, max } => CompiledEntryDataMatcher::DurationRange {
            min: *min,
            max: *max,
        },
        EntryDataMatcher::HasSource(s) => CompiledEntryDataMatcher::HasSource(s.clone()),
        EntryDataMatcher::AppearsOn(b) => CompiledEntryDataMatcher::AppearsOn(*b),
        EntryDataMatcher::CreditRole(p) => CompiledEntryDataMatcher::CreditRole(Arc::new(
            Regex::new(p).map_err(|e| Error::InvalidPattern(e.to_string()))?,
        )),
        EntryDataMatcher::YouTube(yt) => CompiledEntryDataMatcher::YouTube(match yt {
            YouTubeDataMatcher::DescriptionRegex(p) => {
                CompiledYouTubeDataMatcher::DescriptionRegex(Arc::new(
                    Regex::new(p).map_err(|e| Error::InvalidPattern(e.to_string()))?,
                ))
            }
            YouTubeDataMatcher::CategoryId(id) => {
                CompiledYouTubeDataMatcher::CategoryId(id.clone())
            }
        }),
        EntryDataMatcher::MusicBrainz(mb) => CompiledEntryDataMatcher::MusicBrainz(match mb {
            MusicBrainzDataMatcher::ReleaseGroupPrimaryType(t) => {
                CompiledMusicBrainzDataMatcher::ReleaseGroupPrimaryType(t.clone())
            }
            MusicBrainzDataMatcher::ReleaseGroupHasSecondaryType(t) => {
                CompiledMusicBrainzDataMatcher::ReleaseGroupHasSecondaryType(t.clone())
            }
            MusicBrainzDataMatcher::ReleaseStatus(s) => {
                CompiledMusicBrainzDataMatcher::ReleaseStatus(s.clone())
            }
            MusicBrainzDataMatcher::ReleaseCountry(c) => {
                CompiledMusicBrainzDataMatcher::ReleaseCountry(c.clone())
            }
            MusicBrainzDataMatcher::RecordingIsVideo => {
                CompiledMusicBrainzDataMatcher::RecordingIsVideo
            }
        }),
    })
}

// --- Future-match pruning ---

/// Returns `false` when it can prove no item at `index` or beyond can ever match `expr`.
/// Conservative: unknown/fetch-required matchers return `true`.
fn can_future_items_match(expr: &CompiledMatcherExpr, index: usize) -> bool {
    match expr {
        CompiledMatcherExpr::Matcher(CompiledChildMatcher::Relation(
            RelationMatcher::IndexRange { max: Some(max), .. },
        )) => index < *max as usize,
        CompiledMatcherExpr::All(exprs) => exprs.iter().all(|e| can_future_items_match(e, index)),
        CompiledMatcherExpr::Any(exprs) => exprs.iter().any(|e| can_future_items_match(e, index)),
        _ => true,
    }
}

// --- Filtering child source ---

struct FilteringChildSource {
    stream: BoxStream<'static, Result<(ChildRef, ChildFetchOptions), Error>>,
}

fn filtering_stream(
    cursor: OwnedCachedChildCursor,
    rules: Arc<[CompiledChildRule]>,
    pool: Arc<EntryFetchOptionsPool>,
    provider: Arc<dyn FetchProvider>,
    exhaustive: bool,
    preview: Option<(Arc<PreviewLog>, usize)>,
) -> BoxStream<'static, Result<(ChildRef, ChildFetchOptions), Error>> {
    // A preview decides from what the listing says, never fetching a child,
    // unless it was asked to fetch them.
    let provider: Arc<dyn FetchProvider> = match &preview {
        Some((log, _)) if !log.fetch_children => Arc::new(NoFetch),
        _ => provider,
    };
    // Matcher eval may fetch the child's entity (duration_range, youtube/MB
    // data matchers). Serial eval = one fetch RTT per child, which collapses
    // request-batching downstream (the coalescer only ever sees a single
    // in-flight call). Drive up to this many evals at once so per-child
    // fetches reach the coalescer in parallel.
    const CONCURRENCY: usize = 50;

    let rules_pull = Arc::clone(&rules);

    // Sequential cursor walk (fast — no matcher eval here). Tags each child
    // with its index so out-of-order eval below still gets a stable
    // `child_index` for `IndexRange` matchers. A non-exhaustive (artist)
    // listing early-exits via `can_future_items_match` once no rule could
    // ever match further items; an exhaustive one is always walked to the
    // end, since every child is recorded.
    // The `bool` is set once the listing fails: the error is yielded and the
    // stream ends there, rather than re-requesting the failed page on the
    // next poll (which `buffer_unordered` below would do eagerly).
    let child_stream = futures::stream::unfold(
        (cursor, 0usize, false),
        move |(mut cursor, index, failed)| {
            let rules = Arc::clone(&rules_pull);
            async move {
                if failed
                    || (!exhaustive
                        && !rules
                            .iter()
                            .any(|r| can_future_items_match(&r.matcher, index)))
                {
                    return None;
                }
                match child_next(&mut cursor).await {
                    Ok(Some((child, _))) => Some((Ok((child, index)), (cursor, index + 1, false))),
                    Ok(None) => None,
                    Err(e) => Some((Err(e), (cursor, index, true))),
                }
            }
        },
    );

    child_stream
        .map(move |item| {
            let rules = Arc::clone(&rules);
            let pool = Arc::clone(&pool);
            let provider = Arc::clone(&provider);
            let preview = preview.clone();
            async move {
                // A listing error (the parent's pagination failed) propagates:
                // the importer must know the child list is incomplete.
                let (child, child_index) = item?;
                let entity_cell = OnceCell::new();
                let matched_id: Option<Option<OptionsId>> = {
                    let ctx = MatchContext {
                        child: &child,
                        child_index,
                        entity_cell: &entity_cell,
                    };
                    let mut found = None;
                    let mut outcome = (None, PreviewDecision::NoRule);
                    for (i, rule) in rules.iter().enumerate() {
                        match evaluate_expr(&rule.matcher, &ctx, provider.clone()).await {
                            Ok(true) => {
                                found = Some(rule.options_id);
                                outcome = match rule.options_id {
                                    Some(_) => (Some(i + 1), PreviewDecision::Fetch),
                                    None => (Some(i + 1), PreviewDecision::Skip),
                                };
                                break;
                            }
                            Ok(false) => {}
                            // In a preview, the rule needs the child's own
                            // data, which a preview doesn't fetch.
                            Err(_) if preview.is_some() => {
                                outcome = (Some(i + 1), PreviewDecision::Undecided);
                                break;
                            }
                            // A matcher error (e.g. `duration_range` fetching a
                            // deleted video) only concerns this child, so it
                            // must not end the listing. Treat the child as
                            // unmatched (not fetched) rather than trying
                            // lower-priority rules: if a VOD filter can't be
                            // evaluated, falling through to a catch-all would
                            // import it.
                            Err(e) => {
                                tracing::warn!(
                                    "matcher failed for child {:?}; not fetching it: {e}",
                                    child.name
                                );
                                break;
                            }
                        }
                    }
                    if let Some((log, listing)) = &preview {
                        log.record(*listing, &child, child_index, outcome);
                    }
                    found
                };
                Ok::<_, Error>(match matched_id {
                    Some(Some(id)) => Some((child, ChildFetchOptions::new(pool, id))),
                    // `fetch: null`, no rule matched, or the matcher failed.
                    Some(None) | None if exhaustive => Some((child, ChildFetchOptions::stub(pool))),
                    Some(None) | None => None,
                })
            }
        })
        .buffer_unordered(CONCURRENCY)
        .filter_map(|res| async move {
            match res {
                Ok(Some(item)) => Some(Ok(item)),
                Ok(None) => None,
                Err(e) => Some(Err(e)),
            }
        })
        .boxed()
}

impl Stream for FilteringChildSource {
    type Item = Result<(ChildRef, ChildFetchOptions), Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.stream.as_mut().poll_next(cx)
    }
}

impl Unpin for FilteringChildSource {}

impl ChildSource<ChildFetchOptions> for FilteringChildSource {}

/// Filter a `CachedChildSource` through the `child_rules` stored in `pool` at `root_id`.
/// Compiles all matchers (pre-compiling regexes, sorting All/Any by cost) upfront, then
/// returns a lazy `CachedChildSource<ChildFetchOptions>` that evaluates rules on demand.
///
/// Rules decide which children are *fetched*. Which are *recorded* depends on
/// the parent (`parent_type`):
/// - a non-artist parent's listing (an album's tracks, a track's credits and
///   album) is structural, so every child is yielded; children not to fetch
///   come with `ChildFetchOptions::stub` and are stored as stubs.
/// - an artist's listing is its discography, which is opt-in: only children
///   to fetch are yielded, and paging stops once no rule can match further.
pub fn filter_children(
    source: Arc<CachedChildSource>,
    pool: Arc<EntryFetchOptionsPool>,
    root_id: OptionsId,
    provider: Arc<dyn FetchProvider>,
    parent_type: EntryType,
) -> Result<CachedChildSource<ChildFetchOptions>, Error> {
    let rules = compiled_rules(&pool, root_id)?;
    let preview = PREVIEW
        .try_with(Arc::clone)
        .ok()
        .filter(|log| !log.muted)
        .map(|log| (Arc::clone(&log), log.open_listing(parent_type)));

    // An artist's listing whose every item the rules would drop is never read,
    // so a lazy listing never makes its request (a channel's uploads pages, a
    // Niconico account's full upload list).
    if parent_type == EntryType::Artist
        && let Some(reason) = drops_every_item(&source, &rules)
    {
        // A leaf (no rules at all) is the common, uninteresting case. The
        // rest are worth seeing: a skip trusts the listing's declaration, and
        // a wrong one would otherwise hide data silently. The importer's
        // `fetch` span names the entity.
        if !rules.is_empty() {
            tracing::info!("listing skipped without reading it: {reason}");
        }
        if let Some((log, listing)) = &preview {
            log.skip(*listing, reason);
        }
        return Ok(CachedChildSource::from_vec(Vec::new()));
    }

    Ok(CachedChildSource::new(Box::new(FilteringChildSource {
        stream: filtering_stream(
            source.owned_cursor(),
            rules,
            pool,
            provider,
            parent_type != EntryType::Artist,
            preview,
        ),
    })))
}

// --- Preview ---

tokio::task_local! {
    static PREVIEW: Arc<PreviewLog>;
}

/// Run `fut`, recording what `filter_children` decides for every child of
/// every listing filtered inside it. Without `fetch_children`, no child is
/// fetched: a rule that needs a child's own data (`duration_range`, a YouTube
/// description) leaves it `Undecided`. With it, those children are fetched
/// as the import would (batched, and cached for it). Listings are in the
/// order they were filtered.
pub async fn preview<F: Future>(fut: F, fetch_children: bool) -> (F::Output, Vec<PreviewListing>) {
    let log = Arc::new(PreviewLog {
        fetch_children,
        ..Default::default()
    });
    let out = PREVIEW.scope(Arc::clone(&log), fut).await;
    let mut listings = std::mem::take(&mut *log.listings.lock().unwrap());
    for listing in &mut listings {
        listing.children.sort_by_key(|c| c.index);
    }
    (out, listings)
}

#[derive(Default)]
pub struct PreviewLog {
    fetch_children: bool,
    /// Records nothing: the scope of a fetch a preview made to decide a child.
    muted: bool,
    listings: std::sync::Mutex<Vec<PreviewListing>>,
}

impl PreviewLog {
    fn muted() -> Self {
        Self {
            muted: true,
            ..Default::default()
        }
    }

    fn open_listing(&self, parent_type: EntryType) -> usize {
        let mut listings = self.listings.lock().unwrap();
        listings.push(PreviewListing {
            discography: parent_type == EntryType::Artist,
            skipped: None,
            children: Vec::new(),
        });
        listings.len() - 1
    }

    fn skip(&self, listing: usize, reason: String) {
        self.listings.lock().unwrap()[listing].skipped = Some(reason);
    }

    fn record(
        &self,
        listing: usize,
        child: &ChildRef,
        index: usize,
        (rule, decision): (Option<usize>, PreviewDecision),
    ) {
        self.listings.lock().unwrap()[listing]
            .children
            .push(PreviewChild {
                index,
                name: child.name.clone(),
                url: child.sources.first_identifier().map(str::to_owned),
                entry_type: child.entry_type,
                external_type: child.external_type.to_string(),
                rule,
                decision,
            });
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PreviewListing {
    /// An artist's listing (its discography): children not fetched are
    /// dropped. Otherwise they're kept as stubs.
    pub discography: bool,
    /// Why the listing wasn't read at all.
    pub skipped: Option<String>,
    pub children: Vec<PreviewChild>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PreviewChild {
    pub index: usize,
    pub name: Option<String>,
    pub url: Option<String>,
    pub entry_type: EntryType,
    pub external_type: String,
    /// The deciding rule, 1-based in the entry point's `child_rules`.
    pub rule: Option<usize>,
    pub decision: PreviewDecision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewDecision {
    /// A rule matched and fetches it.
    Fetch,
    /// A rule matched with `fetch: null`.
    Skip,
    /// No rule matched.
    NoRule,
    /// The deciding rule needs the child's own data.
    Undecided,
}

/// The provider a preview evaluates rules with: every entity fetch fails.
struct NoFetch;

#[async_trait::async_trait]
impl CanonicalizeProvider for NoFetch {
    async fn canonicalize(&self, _: &str, _: &str) -> Option<CanonicalizeResult> {
        None
    }
}

#[async_trait::async_trait]
impl FetchProvider for NoFetch {
    async fn fetch_entry(
        self: Arc<Self>,
        _: &str,
        _: &str,
        _: Arc<EntryFetchOptionsPool>,
        _: OptionsId,
    ) -> Result<EntityResult, Error> {
        Err(Error::NotFound("a preview doesn't fetch children".into()))
    }
}

/// Decide, from what `source` declares about all of its items (its static
/// `evaluate_expr`), whether every item would end up with no options, i.e.
/// dropped under an artist parent, without reading the listing.
///
/// Rules are first-match-wins, so they're checked in order: a rule that
/// matches **no** item can be passed over; one that matches **every** item
/// settles the outcome for all of them (no earlier rule matched any), and it's
/// a skip only if that rule says `fetch: null`. Anything the source can't
/// answer is `Indeterminate`, which means the listing has to be read. A source
/// that declares nothing therefore never gets skipped.
///
/// Returns why the listing can be skipped, for logging.
fn drops_every_item(source: &CachedChildSource, rules: &[CompiledChildRule]) -> Option<String> {
    let cursor = source.cursor();
    for (i, rule) in rules.iter().enumerate() {
        match cursor.evaluate_expr(&rule.matcher) {
            Tribool::True => {
                return rule
                    .options_id
                    .is_none()
                    .then(|| format!("rule {} (`fetch: null`) matches every item", i + 1));
            }
            Tribool::False => continue,
            Tribool::Indeterminate => return None,
        }
    }
    Some("no rule matches any item".to_string())
}

// --- Evaluation ---

struct MatchContext<'a> {
    child: &'a ChildRef,
    child_index: usize,
    entity_cell: &'a OnceCell<EntityResult>,
}

impl MatchContext<'_> {
    async fn get_entity(&self, provider: Arc<dyn FetchProvider>) -> Result<&EntityResult, Error> {
        self.entity_cell
            .get_or_try_init(|| async {
                let identifier =
                    self.child.sources.first_identifier().ok_or_else(|| {
                        Error::InvalidUrl("child has no source identifiers".into())
                    })?;
                // Backends derive entity kind internally via canonicalize; passing
                // UNKNOWN_URL lets them re-canonicalize the identifier for dispatch.
                let pool = Arc::new(EntryFetchOptionsPool::default());
                let root_id = EntryFetchOptionsPool::DEFAULT_ID;
                let fetch = provider.fetch_entry(
                    StandardProviderKeys::UNKNOWN_URL,
                    identifier,
                    pool,
                    root_id,
                );
                // A preview that fetches children records only the root's own
                // listings, not the listings of the children it fetched.
                match PREVIEW.try_with(|_| ()) {
                    Ok(()) => PREVIEW.scope(Arc::new(PreviewLog::muted()), fetch).await,
                    Err(_) => fetch.await,
                }
            })
            .await
    }
}

fn evaluate_expr<'a>(
    expr: &'a CompiledMatcherExpr,
    ctx: &'a MatchContext<'a>,
    provider: Arc<dyn FetchProvider>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, Error>> + Send + 'a>> {
    Box::pin(async move {
        match expr {
            CompiledMatcherExpr::Matcher(m) => evaluate_matcher(m, ctx, provider).await,
            CompiledMatcherExpr::Not(inner) => Ok(!evaluate_expr(inner, ctx, provider).await?),
            CompiledMatcherExpr::All(exprs) => {
                for e in exprs.iter() {
                    if !evaluate_expr(e, ctx, provider.clone()).await? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            CompiledMatcherExpr::Any(exprs) => {
                for e in exprs.iter() {
                    if evaluate_expr(e, ctx, provider.clone()).await? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    })
}

async fn evaluate_matcher(
    matcher: &CompiledChildMatcher,
    ctx: &MatchContext<'_>,
    provider: Arc<dyn FetchProvider>,
) -> Result<bool, Error> {
    match matcher {
        CompiledChildMatcher::Always => Ok(true),
        CompiledChildMatcher::Relation(rel) => Ok(evaluate_relation(rel, ctx)),
        CompiledChildMatcher::EntryData(data) => evaluate_entry_data(data, ctx, provider).await,
        CompiledChildMatcher::ChildrenSatisfy { matcher, mode } => {
            evaluate_children_satisfy(matcher, mode, ctx, provider).await
        }
    }
}

fn evaluate_relation(rel: &RelationMatcher, ctx: &MatchContext<'_>) -> bool {
    match rel {
        RelationMatcher::IndexRange { min, max } => {
            let idx = ctx.child_index as u32;
            if let Some(min) = min
                && idx < *min
            {
                return false;
            }
            if let Some(max) = max
                && idx >= *max
            {
                return false;
            }
            true
        }
    }
}

async fn evaluate_entry_data(
    data: &CompiledEntryDataMatcher,
    ctx: &MatchContext<'_>,
    provider: Arc<dyn FetchProvider>,
) -> Result<bool, Error> {
    match data {
        CompiledEntryDataMatcher::EntryType(t) => Ok(ctx.child.entry_type == *t),
        CompiledEntryDataMatcher::NameRegex(regex) => {
            // The listing's own name, when it has one, saves fetching the
            // child just to read it.
            if let Some(name) = ctx.child.name.as_deref() {
                return Ok(regex.is_match(name));
            }
            let entity = ctx.get_entity(provider).await?;
            let name = entity
                .aliases
                .iter()
                .find(|a| a.primary)
                .or_else(|| entity.aliases.first());
            Ok(name.is_some_and(|a| regex.is_match(&a.name)))
        }
        CompiledEntryDataMatcher::UrlRegex(regex) => Ok(ctx
            .child
            .sources
            .0
            .values()
            .flatten()
            .any(|id| regex.is_match(id))),
        CompiledEntryDataMatcher::HasSource(source) => Ok(ctx.child.sources.get(source).is_some()),
        CompiledEntryDataMatcher::AppearsOn(want) => Ok(ctx.child.appears_on == *want),
        CompiledEntryDataMatcher::CreditRole(regex) => Ok(ctx
            .child
            .contributions
            .iter()
            .any(|c| regex.is_match(&c.role))),
        CompiledEntryDataMatcher::DurationRange { min, max } => {
            // The listing's own duration, when it has one, saves fetching the
            // child just to read it.
            let duration = match ctx.child.duration_ms {
                Some(d) => Some(d as u64),
                None => match &ctx.get_entity(provider).await?.specific_data {
                    EntrySpecificData::Track { duration_ms, .. } => {
                        duration_ms.first().map(|d| *d as u64)
                    }
                    _ => None,
                },
            };
            let Some(duration) = duration else {
                return Ok(false);
            };
            if let Some(min) = min
                && duration < *min
            {
                return Ok(false);
            }
            if let Some(max) = max
                && duration >= *max
            {
                return Ok(false);
            }
            Ok(true)
        }
        CompiledEntryDataMatcher::ExternalType(t) => {
            Ok(ctx.child.external_type.as_ref() == t.as_str())
        }
        CompiledEntryDataMatcher::YouTube(yt) => {
            let entity = ctx.get_entity(provider).await?;
            Ok(evaluate_youtube(yt, entity))
        }
        CompiledEntryDataMatcher::MusicBrainz(mb) => {
            let entity = ctx.get_entity(provider).await?;
            Ok(evaluate_musicbrainz(mb, entity))
        }
    }
}

async fn evaluate_children_satisfy(
    matcher: &CompiledMatcherExpr,
    mode: &QuantifierMode,
    ctx: &MatchContext<'_>,
    provider: Arc<dyn FetchProvider>,
) -> Result<bool, Error> {
    let entity = ctx.get_entity(provider.clone()).await?;

    let mut match_count: u32 = 0;
    let mut total: u32 = 0;

    'sources: for source in &entity.children {
        let mut cursor = source.cursor();
        let mut i: usize = 0;

        while let Some((child, _)) = child_next(&mut cursor).await? {
            total += 1;
            let child_entity_cell = OnceCell::new();
            let child_ctx = MatchContext {
                child: &child,
                child_index: i,
                entity_cell: &child_entity_cell,
            };
            if evaluate_expr(matcher, &child_ctx, provider.clone()).await? {
                match_count += 1;
            }
            i += 1;

            // Early exit when outcome is already determined regardless of remaining children.
            match mode {
                QuantifierMode::Count { max: Some(max), .. } if match_count > *max => {
                    return Ok(false);
                }
                _ => {}
            }

            // Combined static check: type knowledge + count bounds.
            let (tribool, remaining) = cursor.static_check(matcher);
            match tribool {
                Tribool::False => {
                    // No remaining items in this source will match; move to the next source.
                    continue 'sources;
                }
                Tribool::True => {
                    // All remaining items in this source will match; drain and count them.
                    while child_next(&mut cursor).await?.is_some() {
                        match_count += 1;
                        total += 1;
                    }
                    continue 'sources;
                }
                Tribool::Indeterminate => {}
            }
            if let Some(remaining) = remaining {
                let remaining = remaining as u32;
                let early_fail = match mode {
                    QuantifierMode::Count { min, max } => {
                        min.is_some_and(|min| match_count + remaining < min)
                            || max.is_some_and(|max| match_count > max)
                    }
                    QuantifierMode::Ratio { min, max } => {
                        let denom = (total + remaining) as f64;
                        min.is_some_and(|min| (match_count + remaining) as f64 / denom < min)
                            || max.is_some_and(|max| match_count as f64 / denom > max)
                    }
                };
                if early_fail {
                    return Ok(false);
                }
            }
        }
    }

    if total == 0 {
        return match mode {
            QuantifierMode::Count { min, .. } => Ok(min.unwrap_or(0) == 0),
            QuantifierMode::Ratio { .. } => Ok(false),
        };
    }

    Ok(match mode {
        QuantifierMode::Count { min, max } => {
            if let Some(min) = min
                && match_count < *min
            {
                return Ok(false);
            }
            if let Some(max) = max
                && match_count > *max
            {
                return Ok(false);
            }
            true
        }
        QuantifierMode::Ratio { min, max } => {
            let ratio = match_count as f64 / total as f64;
            if let Some(min) = min
                && ratio < *min
            {
                return Ok(false);
            }
            if let Some(max) = max
                && ratio > *max
            {
                return Ok(false);
            }
            true
        }
    })
}

#[cfg(test)]
mod tests {
    use std::{borrow::Cow, collections::HashSet, sync::Arc};

    use crate::providers::types::*;

    use super::*;

    fn make_child(entry_type: EntryType, name: &str, source: &'static str) -> ChildRef {
        ChildRef {
            entry_type,
            name: Some(name.to_string()),
            sources: [(Cow::Borrowed(source), HashSet::from([name.to_string()]))].into(),
            ..Default::default()
        }
    }

    /// Rules are compiled once per pool entry, and recompiled after a patch.
    #[test]
    fn compiled_rules_are_cached_per_entry() {
        let mut pool = EntryFetchOptionsPool::default();
        let rule = always_rule(&mut pool, EntryFetchOptions::default());
        let id = pool.insert(EntryFetchOptions {
            child_rules: vec![rule.clone()],
        });
        let first = compiled_rules(&pool, id).unwrap();
        assert!(Arc::ptr_eq(&first, &compiled_rules(&pool, id).unwrap()));

        pool.patch(
            id,
            EntryFetchOptions {
                child_rules: vec![rule.clone(), rule],
            },
        );
        let patched = compiled_rules(&pool, id).unwrap();
        assert_eq!(patched.len(), 2);
        assert!(!Arc::ptr_eq(&first, &patched));
    }

    fn always_rule(pool: &mut EntryFetchOptionsPool, options: EntryFetchOptions) -> ChildRule {
        ChildRule {
            matcher: ChildMatcherExpr::Matcher(ChildMatcher::Always),
            options_id: Some(pool.insert(options)),
        }
    }

    fn entry_type_rule(
        pool: &mut EntryFetchOptionsPool,
        t: EntryType,
        options: EntryFetchOptions,
    ) -> ChildRule {
        ChildRule {
            matcher: ChildMatcherExpr::Matcher(ChildMatcher::EntryData(
                EntryDataMatcher::EntryType(t),
            )),
            options_id: Some(pool.insert(options)),
        }
    }

    fn name_regex_rule(
        pool: &mut EntryFetchOptionsPool,
        pattern: &str,
        options: EntryFetchOptions,
    ) -> ChildRule {
        ChildRule {
            matcher: ChildMatcherExpr::Matcher(ChildMatcher::EntryData(
                EntryDataMatcher::NameRegex(pattern.to_string()),
            )),
            options_id: Some(pool.insert(options)),
        }
    }

    fn index_range_rule(
        pool: &mut EntryFetchOptionsPool,
        min: Option<u32>,
        max: Option<u32>,
        options: EntryFetchOptions,
    ) -> ChildRule {
        ChildRule {
            matcher: ChildMatcherExpr::Matcher(ChildMatcher::Relation(
                RelationMatcher::IndexRange { min, max },
            )),
            options_id: Some(pool.insert(options)),
        }
    }

    /// `url_regex` matches a child by any of its source URLs: a YouTube Music
    /// album (`OLAK5uy_…` playlist) and a channel playlist look alike
    /// otherwise.
    #[tokio::test]
    async fn url_regex_matches_source_urls() {
        let yaml = r#"
main:
  child_rules:
    - match: { url_regex: "[?&]list=OLAK5uy_" }
      fetch: main
    - match: always
      fetch: null
"#;
        let doc: crate::providers::fetch_options_yaml::YamlFetchDocument =
            serde_yaml_ng::from_str(yaml).unwrap();
        let (pool, root) = doc.into_pool().unwrap();
        let playlist = |id: &str| {
            let url = format!("https://www.youtube.com/playlist?list={id}");
            ChildRef {
                entry_type: EntryType::Release,
                name: Some(id.into()),
                sources: [(Cow::Borrowed("youtube"), HashSet::from([url]))].into(),
                ..Default::default()
            }
        };
        let source = Arc::new(CachedChildSource::from_vec(vec![
            (playlist("OLAK5uy_album"), ()),
            (playlist("PLchannel"), ()),
        ]));
        let filtered = filter_children(
            source,
            pool,
            root,
            Arc::new(PanicProvider),
            EntryType::Artist,
        )
        .unwrap();
        let mut cursor = filtered.cursor();
        let mut fetched = Vec::new();
        while let Some((c, _)) = child_next(&mut cursor).await.unwrap() {
            fetched.push(c.name.unwrap());
        }
        assert_eq!(fetched, ["OLAK5uy_album"]);
    }

    /// A preview records each child's deciding rule, and leaves a child
    /// undecided when the deciding rule needs its own data, never fetching.
    #[tokio::test]
    async fn preview_records_decisions_without_fetching() {
        let mut pool = EntryFetchOptionsPool::default();
        let skip_karaoke = ChildRule {
            options_id: None,
            ..name_regex_rule(&mut pool, "歌枠", EntryFetchOptions::default())
        };
        let tracks = entry_type_rule(&mut pool, EntryType::Track, EntryFetchOptions::default());
        let described = ChildRule {
            matcher: ChildMatcherExpr::Matcher(ChildMatcher::EntryData(EntryDataMatcher::YouTube(
                YouTubeDataMatcher::DescriptionRegex("MV".into()),
            ))),
            options_id: Some(pool.insert(EntryFetchOptions::default())),
        };
        let root = pool.insert(EntryFetchOptions {
            child_rules: vec![skip_karaoke, tracks, described],
        });
        let source = Arc::new(CachedChildSource::from_vec(vec![
            (make_child(EntryType::Release, "歌枠まとめ", "youtube"), ()),
            (make_child(EntryType::Track, "Song", "youtube"), ()),
            (make_child(EntryType::Release, "Album", "youtube"), ()),
        ]));
        let pool = Arc::new(pool);
        let (fetched, listings) = preview(
            async {
                let filtered = filter_children(
                    source,
                    pool,
                    root,
                    Arc::new(PanicProvider),
                    EntryType::Artist,
                )
                .unwrap();
                let mut cursor = filtered.cursor();
                let mut fetched = Vec::new();
                while let Some((c, _)) = child_next(&mut cursor).await.unwrap() {
                    fetched.push(c.name.unwrap());
                }
                fetched
            },
            false,
        )
        .await;
        assert_eq!(fetched, ["Song"]);
        assert_eq!(listings.len(), 1);
        assert!(listings[0].discography);
        let got: Vec<_> = listings[0]
            .children
            .iter()
            .map(|c| (c.name.as_deref().unwrap(), c.rule, c.decision))
            .collect();
        assert_eq!(
            got,
            [
                ("歌枠まとめ", Some(1), PreviewDecision::Skip),
                ("Song", Some(2), PreviewDecision::Fetch),
                ("Album", Some(3), PreviewDecision::Undecided),
            ]
        );
    }

    // Dummy provider that panics if called — for tests that only use ChildRef-level matchers
    struct PanicProvider;

    #[async_trait::async_trait]
    impl crate::providers::CanonicalizeProvider for PanicProvider {
        async fn canonicalize(
            &self,
            _source_key: &str,
            _identifier: &str,
        ) -> Option<CanonicalizeResult> {
            panic!("should not be called")
        }
    }

    #[async_trait::async_trait]
    impl FetchProvider for PanicProvider {
        async fn fetch_entry(
            self: Arc<Self>,
            _source_key: &str,
            _identifier: &str,
            _pool: Arc<EntryFetchOptionsPool>,
            _root_id: OptionsId,
        ) -> Result<EntityResult, Error> {
            panic!("should not be called — test only uses ChildRef-level matchers")
        }
    }

    /// Drain a `CachedChildSource<ChildFetchOptions>` into a vec of `(ChildRef, ChildFetchOptions)`.
    async fn drain(
        source: CachedChildSource<ChildFetchOptions>,
    ) -> Vec<(ChildRef, ChildFetchOptions)> {
        let mut cursor = source.cursor();
        let mut out = Vec::new();
        while let Some(item) = child_next(&mut cursor).await.unwrap() {
            out.push(item);
        }
        out
    }

    fn run_filter(
        children: Vec<ChildRef>,
        pool: EntryFetchOptionsPool,
        root_rules: Vec<ChildRule>,
    ) -> impl std::future::Future<Output = Vec<(ChildRef, ChildFetchOptions)>> {
        let source = Arc::new(CachedChildSource::from_children(children));
        let mut pool = pool;
        let root_id = pool.insert(EntryFetchOptions {
            child_rules: root_rules,
        });
        let pool = Arc::new(pool);
        let filtered = filter_children(
            source,
            pool,
            root_id,
            Arc::new(PanicProvider),
            EntryType::Artist,
        )
        .unwrap();
        drain(filtered)
    }

    #[tokio::test]
    async fn test_always_matches_all() {
        let children = vec![
            make_child(EntryType::Track, "Song A", "youtube"),
            make_child(EntryType::Artist, "Artist B", "spotify"),
        ];
        let mut pool = EntryFetchOptionsPool::default();
        let rule = always_rule(&mut pool, EntryFetchOptions::default());
        let result = run_filter(children, pool, vec![rule]).await;
        assert_eq!(result.len(), 2);
    }

    #[tokio::test]
    async fn test_entry_type_filter() {
        let children = vec![
            make_child(EntryType::Track, "Song", "youtube"),
            make_child(EntryType::Artist, "Artist", "youtube"),
            make_child(EntryType::Track, "Another Song", "youtube"),
        ];
        let mut pool = EntryFetchOptionsPool::default();
        let rule = entry_type_rule(&mut pool, EntryType::Track, EntryFetchOptions::default());
        let result = run_filter(children, pool, vec![rule]).await;
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].0.name.as_deref(), Some("Song"));
        assert_eq!(result[1].0.name.as_deref(), Some("Another Song"));
    }

    #[tokio::test]
    async fn test_name_regex_filter() {
        let children = vec![
            make_child(EntryType::Track, "Original Song【MV】", "youtube"),
            make_child(EntryType::Track, "Cover Song", "youtube"),
            make_child(EntryType::Track, "Another Original【MV】", "youtube"),
        ];
        let mut pool = EntryFetchOptionsPool::default();
        let rule = name_regex_rule(&mut pool, "【MV】", EntryFetchOptions::default());
        let result = run_filter(children, pool, vec![rule]).await;
        assert_eq!(result.len(), 2);
    }

    #[tokio::test]
    async fn test_index_range() {
        let children = vec![
            make_child(EntryType::Track, "A", "yt"),
            make_child(EntryType::Track, "B", "yt"),
            make_child(EntryType::Track, "C", "yt"),
            make_child(EntryType::Track, "D", "yt"),
        ];
        // Only match children at index 1..3 (B and C)
        let mut pool = EntryFetchOptionsPool::default();
        let rule = index_range_rule(&mut pool, Some(1), Some(3), EntryFetchOptions::default());
        let result = run_filter(children, pool, vec![rule]).await;
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].0.name.as_deref(), Some("B"));
        assert_eq!(result[1].0.name.as_deref(), Some("C"));
    }

    #[tokio::test]
    async fn test_first_match_wins() {
        let children = vec![make_child(EntryType::Track, "Original Song", "youtube")];
        let mut pool = EntryFetchOptionsPool::default();
        // opts_a has one child rule (always); opts_b is empty
        let inner_rule = always_rule(&mut pool, EntryFetchOptions::default());
        let opts_a = EntryFetchOptions {
            child_rules: vec![inner_rule],
        };
        let rule_a = name_regex_rule(&mut pool, "Original", opts_a);
        let rule_b = always_rule(&mut pool, EntryFetchOptions::default());
        let result = run_filter(children, pool, vec![rule_a, rule_b]).await;
        assert_eq!(result.len(), 1);
        // Should match the first rule (opts_a, which has child_rules) not the second (empty)
        assert_eq!(result[0].1.get().unwrap().child_rules.len(), 1);
    }

    #[tokio::test]
    async fn test_no_match_excluded() {
        let children = vec![make_child(EntryType::Artist, "Artist", "youtube")];
        let mut pool = EntryFetchOptionsPool::default();
        let rule = entry_type_rule(&mut pool, EntryType::Track, EntryFetchOptions::default());
        let result = run_filter(children, pool, vec![rule]).await;
        assert_eq!(result.len(), 0);
    }

    #[tokio::test]
    async fn test_not_combinator() {
        let children = vec![
            make_child(EntryType::Track, "Song", "youtube"),
            make_child(EntryType::Artist, "Artist", "youtube"),
        ];
        let mut pool = EntryFetchOptionsPool::default();
        let options_id = pool.insert(EntryFetchOptions::default());
        let result = run_filter(
            children,
            pool,
            vec![ChildRule {
                matcher: ChildMatcherExpr::Not(Box::new(ChildMatcherExpr::Matcher(
                    ChildMatcher::EntryData(EntryDataMatcher::EntryType(EntryType::Artist)),
                ))),
                options_id: Some(options_id),
            }],
        )
        .await;
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0.entry_type, EntryType::Track);
    }

    #[tokio::test]
    async fn test_all_combinator() {
        let children = vec![
            make_child(EntryType::Track, "Original Song", "youtube"),
            make_child(EntryType::Track, "Cover Song", "youtube"),
            make_child(EntryType::Artist, "Original Artist", "youtube"),
        ];
        // Track AND name contains "Original"
        let mut pool = EntryFetchOptionsPool::default();
        let options_id = pool.insert(EntryFetchOptions::default());
        let result = run_filter(
            children,
            pool,
            vec![ChildRule {
                matcher: ChildMatcherExpr::All(vec![
                    ChildMatcherExpr::Matcher(ChildMatcher::EntryData(
                        EntryDataMatcher::EntryType(EntryType::Track),
                    )),
                    ChildMatcherExpr::Matcher(ChildMatcher::EntryData(
                        EntryDataMatcher::NameRegex("Original".to_string()),
                    )),
                ]),
                options_id: Some(options_id),
            }],
        )
        .await;
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0.name.as_deref(), Some("Original Song"));
    }

    // --- IndexRange: early exit without over-consuming ---

    /// Lazy source that generates `total` items on demand, counting every `next()` call.
    struct GenerativeChildSource {
        current: u64,
        total: u64,
        call_count: Arc<AtomicUsize>,
    }

    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex;

    fn generative_evaluate_expr(expr: &CompiledMatcherExpr) -> Tribool {
        use crate::providers::types::{default_eval_leaf, static_eval_expr};
        static_eval_expr(expr, &|matcher| match matcher {
            CompiledChildMatcher::EntryData(CompiledEntryDataMatcher::EntryType(t)) => {
                (*t == EntryType::Track).into()
            }
            _ => default_eval_leaf(matcher),
        })
    }

    // GenerativeChildSource produces Track children on demand.
    // It implements Stream<Item = Result<(ChildRef, T), Error>> for both T=() and T=ChildFetchOptions
    // via a macro-like pattern: one concrete impl, one forwarding impl.

    impl Stream for GenerativeChildSource {
        type Item = Result<(ChildRef, ()), Error>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            if self.current >= self.total {
                return Poll::Ready(None);
            }
            let child = make_child(EntryType::Track, "track", "youtube");
            self.current += 1;
            Poll::Ready(Some(Ok((child, ()))))
        }

        fn size_hint(&self) -> (usize, Option<usize>) {
            let remaining = (self.total - self.current) as usize;
            (remaining, Some(remaining))
        }
    }

    impl Unpin for GenerativeChildSource {}

    impl ChildSource<()> for GenerativeChildSource {
        fn evaluate_expr(&self, expr: &CompiledMatcherExpr) -> Tribool {
            generative_evaluate_expr(expr)
        }
    }

    // For ChildFetchOptions we need a separate wrapper that maps items.
    struct GenerativeChildSourceOpts(GenerativeChildSource);

    impl Stream for GenerativeChildSourceOpts {
        type Item = Result<(ChildRef, ChildFetchOptions), Error>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Pin::new(&mut self.0).poll_next(cx).map(|opt| {
                opt.map(|res| {
                    res.map(|(child, ())| {
                        let pool = Arc::new(EntryFetchOptionsPool::default());
                        (
                            child,
                            ChildFetchOptions::new(pool, EntryFetchOptionsPool::DEFAULT_ID),
                        )
                    })
                })
            })
        }

        fn size_hint(&self) -> (usize, Option<usize>) {
            self.0.size_hint()
        }
    }

    impl Unpin for GenerativeChildSourceOpts {}

    impl ChildSource<ChildFetchOptions> for GenerativeChildSourceOpts {
        fn evaluate_expr(&self, expr: &CompiledMatcherExpr) -> Tribool {
            generative_evaluate_expr(expr)
        }
    }

    #[tokio::test]
    async fn test_index_range_does_not_over_consume() {
        let call_count = Arc::new(AtomicUsize::new(0));
        let source = GenerativeChildSource {
            current: 0,
            total: 200_000,
            call_count: Arc::clone(&call_count),
        };
        let cached = Arc::new(CachedChildSource::new(Box::new(source)));
        let mut pool = EntryFetchOptionsPool::default();
        let rule = index_range_rule(&mut pool, None, Some(100), EntryFetchOptions::default());
        let root_id = pool.insert(EntryFetchOptions {
            child_rules: vec![rule],
        });
        let pool = Arc::new(pool);
        let filtered = filter_children(
            cached,
            pool,
            root_id,
            Arc::new(PanicProvider),
            EntryType::Artist,
        )
        .unwrap();
        let result = drain(filtered).await;

        assert_eq!(result.len(), 100);
        // Exactly 100 source calls: the guard fires before fetching item at index 100.
        assert_eq!(call_count.load(Ordering::SeqCst), 100);
    }

    // --- ChildrenSatisfy with lazy source ---

    /// A lazy `ChildSource<ChildFetchOptions>` that counts every `next()` call.
    struct CountingSource {
        items: std::vec::IntoIter<ChildRef>,
        call_count: Arc<AtomicUsize>,
    }

    impl Stream for CountingSource {
        type Item = Result<(ChildRef, ChildFetchOptions), Error>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            let pool = Arc::new(EntryFetchOptionsPool::default());
            Poll::Ready(self.items.next().map(|c| {
                Ok((
                    c,
                    ChildFetchOptions::new(pool, EntryFetchOptionsPool::DEFAULT_ID),
                ))
            }))
        }

        fn size_hint(&self) -> (usize, Option<usize>) {
            self.items.size_hint()
        }
    }

    impl Unpin for CountingSource {}
    impl ChildSource<ChildFetchOptions> for CountingSource {}

    /// Provider that returns a pre-built `EntityResult` exactly once for a given identifier.
    struct SingleResultProvider {
        identifier: String,
        result: Mutex<Option<EntityResult>>,
    }

    impl SingleResultProvider {
        fn new(identifier: impl Into<String>, result: EntityResult) -> Self {
            Self {
                identifier: identifier.into(),
                result: Mutex::new(Some(result)),
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::providers::CanonicalizeProvider for SingleResultProvider {
        async fn canonicalize(
            &self,
            _source_key: &str,
            _identifier: &str,
        ) -> Option<CanonicalizeResult> {
            None
        }
    }

    #[async_trait::async_trait]
    impl FetchProvider for SingleResultProvider {
        async fn fetch_entry(
            self: Arc<Self>,
            _source_key: &str,
            identifier: &str,
            _pool: Arc<EntryFetchOptionsPool>,
            _root_id: OptionsId,
        ) -> Result<EntityResult, Error> {
            assert_eq!(
                identifier, self.identifier,
                "unexpected identifier passed to fetch_entry"
            );
            self.result
                .lock()
                .await
                .take()
                .ok_or_else(|| Error::InvalidUrl("fetch_entry called more than once".into()))
        }
    }

    fn make_playlist_entity(songs: Vec<ChildRef>, call_count: Arc<AtomicUsize>) -> EntityResult {
        let source = CountingSource {
            items: songs.into_iter(),
            call_count,
        };
        EntityResult {
            privacy: None,
            image: None,
            release_date: None,
            sources: Default::default(),
            extra: Default::default(),
            specific_data: EntrySpecificData::Release {
                release_type: Some("playlist".into()),
                num_discs: None,
                num_tracks: None,
            },
            children: vec![Arc::new(CachedChildSource::new(Box::new(source)))],
            aliases: vec![],
        }
    }

    fn make_playlist_ref(url: &'static str) -> ChildRef {
        ChildRef {
            entry_type: EntryType::Release,
            name: Some("Playlist B".to_string()),
            sources: [(Cow::Borrowed("youtube"), HashSet::from([url.to_string()]))].into(),
            ..Default::default()
        }
    }

    fn children_satisfy_rule(
        pool: &mut EntryFetchOptionsPool,
        pattern: &str,
        min_ratio: f64,
        options: EntryFetchOptions,
    ) -> ChildRule {
        ChildRule {
            matcher: ChildMatcherExpr::Matcher(ChildMatcher::ChildrenSatisfy {
                matcher: Box::new(ChildMatcherExpr::Matcher(ChildMatcher::EntryData(
                    EntryDataMatcher::NameRegex(pattern.to_string()),
                ))),
                mode: QuantifierMode::Ratio {
                    min: Some(min_ratio),
                    max: None,
                },
            }),
            options_id: Some(pool.insert(options)),
        }
    }

    /// A listing without names (a Niconico user's uploads): the name comes
    /// from fetching the child.
    #[tokio::test]
    async fn test_name_regex_fetches_unnamed_child() {
        const VIDEO_URL: &str = "https://www.nicovideo.jp/watch/sm1";
        for (name, kept) in [
            ("1st アルバム【クロスフェード】", false),
            ("歌ってみた", true),
        ] {
            let entity = EntityResult {
                aliases: vec![crate::providers::types::Alias {
                    name: name.into(),
                    primary: true,
                    ..Default::default()
                }],
                ..make_playlist_entity(vec![], Arc::new(AtomicUsize::new(0)))
            };
            let provider = Arc::new(SingleResultProvider::new(VIDEO_URL, entity));
            let child = ChildRef {
                entry_type: EntryType::Track,
                sources: [(
                    Cow::Borrowed("nicovideo"),
                    HashSet::from([VIDEO_URL.into()]),
                )]
                .into(),
                ..Default::default()
            };
            let source = Arc::new(CachedChildSource::from_children(vec![child]));
            let mut pool = EntryFetchOptionsPool::default();
            let skip = ChildRule {
                matcher: ChildMatcherExpr::Matcher(ChildMatcher::EntryData(
                    EntryDataMatcher::NameRegex("クロスフェード".into()),
                )),
                options_id: None,
            };
            let rest = always_rule(&mut pool, EntryFetchOptions::default());
            let root_id = pool.insert(EntryFetchOptions {
                child_rules: vec![skip, rest],
            });
            let filtered =
                filter_children(source, Arc::new(pool), root_id, provider, EntryType::Artist)
                    .unwrap();
            assert_eq!(drain(filtered).await.len(), usize::from(kept), "{name}");
        }
    }

    // ratio = 1/2 = 0.5, required ≥ 0.75 → no match
    #[tokio::test]
    async fn test_children_satisfy_ratio_fails() {
        const PLAYLIST_URL: &str = "https://www.youtube.com/playlist?list=TEST";
        let call_count = Arc::new(AtomicUsize::new(0));

        let song1 = make_child(EntryType::Track, "Song A", "youtube"); // no MV
        let song2 = make_child(EntryType::Track, "Song B【MV】", "youtube"); // has MV

        let playlist = make_playlist_entity(vec![song1, song2], Arc::clone(&call_count));
        let provider = Arc::new(SingleResultProvider::new(PLAYLIST_URL, playlist));

        // Before filtering, children of playlist B have not been touched
        assert_eq!(call_count.load(Ordering::SeqCst), 0);

        let result = {
            let source = Arc::new(CachedChildSource::from_children(vec![make_playlist_ref(
                PLAYLIST_URL,
            )]));
            let mut pool = EntryFetchOptionsPool::default();
            let rule = children_satisfy_rule(&mut pool, "MV", 0.75, EntryFetchOptions::default());
            let root_id = pool.insert(EntryFetchOptions {
                child_rules: vec![rule],
            });
            let pool = Arc::new(pool);
            let filtered =
                filter_children(source, pool, root_id, provider, EntryType::Artist).unwrap();
            drain(filtered).await
        };

        // Playlist B matched 1/2 = 0.5 < 0.75 — excluded
        assert_eq!(result.len(), 0);

        // After song1 (no match): best possible = (0+1)/(1+1) = 0.5 < 0.75 → exit early.
        // Song2 is never fetched.
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    // ratio = 2/2 = 1.0, required ≥ 0.75 → match
    #[tokio::test]
    async fn test_children_satisfy_ratio_passes() {
        const PLAYLIST_URL: &str = "https://www.youtube.com/playlist?list=TEST2";
        let call_count = Arc::new(AtomicUsize::new(0));

        let song1 = make_child(EntryType::Track, "Song A【MV】", "youtube");
        let song2 = make_child(EntryType::Track, "Song B【MV】", "youtube");

        let playlist = make_playlist_entity(vec![song1, song2], Arc::clone(&call_count));
        let provider = Arc::new(SingleResultProvider::new(PLAYLIST_URL, playlist));

        let result = {
            let source = Arc::new(CachedChildSource::from_children(vec![make_playlist_ref(
                PLAYLIST_URL,
            )]));
            let mut pool = EntryFetchOptionsPool::default();
            let rule = children_satisfy_rule(&mut pool, "MV", 0.75, EntryFetchOptions::default());
            let root_id = pool.insert(EntryFetchOptions {
                child_rules: vec![rule],
            });
            let pool = Arc::new(pool);
            let filtered =
                filter_children(source, pool, root_id, provider, EntryType::Artist).unwrap();
            drain(filtered).await
        };

        // Playlist B matched 2/2 = 1.0 ≥ 0.75 — included
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0.name.as_deref(), Some("Playlist B"));

        // Both songs consumed lazily
        assert_eq!(call_count.load(Ordering::SeqCst), 3);
    }

    // --- evaluate_expr / static_check early exit ---

    fn make_entity_with_generative_source(n: u64, call_count: Arc<AtomicUsize>) -> EntityResult {
        let source = GenerativeChildSourceOpts(GenerativeChildSource {
            current: 0,
            total: n,
            call_count,
        });
        EntityResult {
            privacy: None,
            image: None,
            release_date: None,
            sources: Default::default(),
            extra: Default::default(),
            specific_data: EntrySpecificData::Release {
                release_type: Some("playlist".into()),
                num_discs: None,
                num_tracks: None,
            },
            children: vec![Arc::new(CachedChildSource::new(Box::new(source)))],
            aliases: vec![],
        }
    }

    fn children_satisfy_type_rule(
        pool: &mut EntryFetchOptionsPool,
        t: EntryType,
        min: u32,
        options: EntryFetchOptions,
    ) -> ChildRule {
        ChildRule {
            matcher: ChildMatcherExpr::Matcher(ChildMatcher::ChildrenSatisfy {
                matcher: Box::new(ChildMatcherExpr::Matcher(ChildMatcher::EntryData(
                    EntryDataMatcher::EntryType(t),
                ))),
                mode: QuantifierMode::Count {
                    min: Some(min),
                    max: None,
                },
            }),
            options_id: Some(pool.insert(options)),
        }
    }

    // Source yields only tracks. Filtering for Album (min=1):
    // evaluate_expr returns False after first item → only 1 next() call instead of N.
    #[tokio::test]
    async fn test_evaluate_expr_false_exits_after_first_item() {
        const URL: &str = "https://www.youtube.com/playlist?list=EVAL_FALSE";
        let call_count = Arc::new(AtomicUsize::new(0));

        let entity = make_entity_with_generative_source(5, Arc::clone(&call_count));
        let provider = Arc::new(SingleResultProvider::new(URL, entity));

        let source = Arc::new(CachedChildSource::from_children(vec![make_playlist_ref(
            URL,
        )]));
        let mut pool = EntryFetchOptionsPool::default();
        let rule = children_satisfy_type_rule(
            &mut pool,
            EntryType::Artist,
            1,
            EntryFetchOptions::default(),
        );
        let root_id = pool.insert(EntryFetchOptions {
            child_rules: vec![rule],
        });
        let pool = Arc::new(pool);
        let filtered = filter_children(source, pool, root_id, provider, EntryType::Artist).unwrap();
        let result = drain(filtered).await;

        // Source only yields tracks → ChildrenSatisfy(Album, min=1) can never be satisfied.
        assert_eq!(result.len(), 0);
        // evaluate_expr returns False after the first item; remaining 4 are never fetched.
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    // Source yields only tracks. Filtering for Track (min=1):
    // evaluate_expr returns True after first item → remaining items drained without per-item
    // evaluation, but all next() calls still happen to count them.
    #[tokio::test]
    async fn test_evaluate_expr_true_drains_without_per_item_eval() {
        const URL: &str = "https://www.youtube.com/playlist?list=EVAL_TRUE";
        let call_count = Arc::new(AtomicUsize::new(0));

        let entity = make_entity_with_generative_source(5, Arc::clone(&call_count));
        let provider = Arc::new(SingleResultProvider::new(URL, entity));

        let source = Arc::new(CachedChildSource::from_children(vec![make_playlist_ref(
            URL,
        )]));
        let mut pool = EntryFetchOptionsPool::default();
        let rule = children_satisfy_type_rule(
            &mut pool,
            EntryType::Track,
            1,
            EntryFetchOptions::default(),
        );
        let root_id = pool.insert(EntryFetchOptions {
            child_rules: vec![rule],
        });
        let pool = Arc::new(pool);
        let filtered = filter_children(source, pool, root_id, provider, EntryType::Artist).unwrap();
        let result = drain(filtered).await;

        // All 5 children are tracks → ChildrenSatisfy(Track, min=1) passes.
        assert_eq!(result.len(), 1);
        // 6 next() calls: 1 evaluated + 4 drained + 1 None sentinel. Items 2-5 skip
        // per-item evaluation thanks to evaluate_expr returning True.
        assert_eq!(call_count.load(Ordering::SeqCst), 6);
    }

    /// Fetch fails for `"deleted"`; every other child is a 3-minute track.
    struct FlakyProvider;

    #[async_trait::async_trait]
    impl crate::providers::CanonicalizeProvider for FlakyProvider {
        async fn canonicalize(
            &self,
            _source_key: &str,
            _identifier: &str,
        ) -> Option<CanonicalizeResult> {
            None
        }
    }

    #[async_trait::async_trait]
    impl FetchProvider for FlakyProvider {
        async fn fetch_entry(
            self: Arc<Self>,
            _source_key: &str,
            identifier: &str,
            _pool: Arc<EntryFetchOptionsPool>,
            _root_id: OptionsId,
        ) -> Result<EntityResult, Error> {
            if identifier == "deleted" {
                return Err(Error::InvalidUrl("video unavailable".into()));
            }
            Ok(EntityResult {
                privacy: None,
                image: None,
                release_date: None,
                sources: Default::default(),
                extra: Default::default(),
                specific_data: EntrySpecificData::Track {
                    duration_ms: vec![180_000],
                    positions: Default::default(),
                    songs: vec![],
                    credits: vec![],
                },
                children: vec![],
                aliases: vec![],
            })
        }
    }

    /// A matcher that fails on one child (its fetch errors) skips that child
    /// without ending the listing: the children after it still come through.
    #[tokio::test]
    async fn matcher_error_skips_only_that_child() {
        let children = vec![
            make_child(EntryType::Track, "ok1", "youtube"),
            make_child(EntryType::Track, "deleted", "youtube"),
            make_child(EntryType::Track, "ok2", "youtube"),
        ];
        let mut pool = EntryFetchOptionsPool::default();
        let options_id = Some(pool.insert(EntryFetchOptions::default()));
        let root_id = pool.insert(EntryFetchOptions {
            child_rules: vec![ChildRule {
                matcher: ChildMatcherExpr::Matcher(ChildMatcher::EntryData(
                    EntryDataMatcher::DurationRange {
                        min: None,
                        max: Some(3_600_000),
                    },
                )),
                options_id,
            }],
        });
        let source = Arc::new(CachedChildSource::from_children(children));
        let filtered = filter_children(
            source,
            Arc::new(pool),
            root_id,
            Arc::new(FlakyProvider),
            EntryType::Artist,
        )
        .unwrap();

        let mut names: Vec<String> = drain(filtered)
            .await
            .into_iter()
            .filter_map(|(c, _)| c.name)
            .collect();
        names.sort();
        assert_eq!(names, vec!["ok1", "ok2"]);
    }

    /// `duration_range` uses the listing's own duration when it has one,
    /// without fetching the child (`PanicProvider` would panic if it did).
    #[tokio::test]
    async fn duration_range_uses_listing_duration_without_fetching() {
        let mut short = make_child(EntryType::Track, "short", "youtube");
        short.duration_ms = Some(240_000);
        let mut vod = make_child(EntryType::Track, "vod", "youtube");
        vod.duration_ms = Some(3 * 3_600_000);
        let mut pool = EntryFetchOptionsPool::default();
        let options_id = Some(pool.insert(EntryFetchOptions::default()));
        let rule = ChildRule {
            matcher: ChildMatcherExpr::Matcher(ChildMatcher::EntryData(
                EntryDataMatcher::DurationRange {
                    min: None,
                    max: Some(3_600_000),
                },
            )),
            options_id,
        };
        let result = run_filter(vec![short, vod], pool, vec![rule]).await;
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0.name.as_deref(), Some("short"));
    }

    /// A non-artist listing is structural: every child is yielded, and the
    /// ones not to fetch (`fetch: null`, no rule matched, matcher failed) come
    /// as stubs. Paging doesn't stop early.
    #[tokio::test]
    async fn non_artist_listing_yields_every_child() {
        let children = vec![
            make_child(EntryType::Track, "first", "youtube"),
            make_child(EntryType::Artist, "unmatched", "youtube"),
            make_child(EntryType::Track, "deleted", "youtube"),
            make_child(EntryType::Track, "past_index_range", "youtube"),
        ];
        let mut pool = EntryFetchOptionsPool::default();
        let options_id = Some(pool.insert(EntryFetchOptions::default()));
        let root_id = pool.insert(EntryFetchOptions {
            child_rules: vec![
                // Fetch only the first track; everything else matches nothing.
                ChildRule {
                    matcher: ChildMatcherExpr::All(vec![
                        ChildMatcherExpr::Matcher(ChildMatcher::Relation(
                            RelationMatcher::IndexRange {
                                min: None,
                                max: Some(1),
                            },
                        )),
                        ChildMatcherExpr::Matcher(ChildMatcher::EntryData(
                            EntryDataMatcher::DurationRange {
                                min: None,
                                max: Some(3_600_000),
                            },
                        )),
                    ]),
                    options_id,
                },
            ],
        });
        let source = Arc::new(CachedChildSource::from_children(children));
        let filtered = filter_children(
            source,
            Arc::new(pool),
            root_id,
            Arc::new(FlakyProvider),
            EntryType::Release,
        )
        .unwrap();

        let mut got: Vec<(String, bool)> = drain(filtered)
            .await
            .into_iter()
            .map(|(c, o)| (c.name.unwrap(), o.id.is_some()))
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                ("deleted".to_string(), false),
                ("first".to_string(), true),
                ("past_index_range".to_string(), false),
                ("unmatched".to_string(), false),
            ]
        );
    }

    #[tokio::test]
    async fn appears_on_filter() {
        let own = make_child(EntryType::Release, "own album", "spotify");
        let mut compilation = make_child(EntryType::Release, "compilation", "spotify");
        compilation.appears_on = true;
        let mut pool = EntryFetchOptionsPool::default();
        let options_id = Some(pool.insert(EntryFetchOptions::default()));
        let rule = ChildRule {
            matcher: ChildMatcherExpr::Matcher(ChildMatcher::EntryData(
                EntryDataMatcher::AppearsOn(true),
            )),
            options_id,
        };
        let result = run_filter(vec![own, compilation], pool, vec![rule]).await;
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0.name.as_deref(), Some("compilation"));
    }

    #[tokio::test]
    async fn credit_role_filter() {
        let credited = |name: &str, roles: &[&str]| {
            let mut c = make_child(EntryType::Artist, name, "musicbrainz");
            c.contributions = roles
                .iter()
                .map(|r| Contribution {
                    role: r.to_string(),
                    ..Default::default()
                })
                .collect();
            c
        };
        let children = vec![
            credited("singer", &["listed_artist"]),
            credited("engineer", &["mix", "recording"]),
            credited("singing engineer", &["mix", "vocal"]),
            credited("uncredited", &[]),
        ];
        let role = |p: &str| {
            ChildMatcherExpr::Matcher(ChildMatcher::EntryData(EntryDataMatcher::CreditRole(
                p.to_string(),
            )))
        };
        let mut pool = EntryFetchOptionsPool::default();
        let options_id = Some(pool.insert(EntryFetchOptions::default()));
        let rule = ChildRule {
            matcher: ChildMatcherExpr::All(vec![
                role("."),
                ChildMatcherExpr::Not(Box::new(role("^(listed_artist|vocal)$"))),
            ]),
            options_id,
        };
        let result = run_filter(children, pool, vec![rule]).await;
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0.name.as_deref(), Some("engineer"));
    }

    /// Yields `items`, then a listing error, then `after` (if polled again).
    struct FailingListing {
        items: std::vec::IntoIter<ChildRef>,
        after: Option<ChildRef>,
        polls_after_error: Arc<AtomicUsize>,
        failed: bool,
    }

    impl Stream for FailingListing {
        type Item = Result<(ChildRef, ()), Error>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if let Some(c) = self.items.next() {
                return Poll::Ready(Some(Ok((c, ()))));
            }
            if !self.failed {
                self.failed = true;
                return Poll::Ready(Some(Err(Error::InvalidUrl("page 2: 429".into()))));
            }
            self.polls_after_error.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(self.after.take().map(|c| Ok((c, ()))))
        }
    }

    impl Unpin for FailingListing {}
    impl ChildSource for FailingListing {}

    /// After a listing error the filtered stream ends instead of polling the
    /// listing again: `buffer_unordered` would otherwise re-request the
    /// failed page ahead of a consumer that has already stopped reading,
    /// leaving that request in flight (and `http::Activity` busy) forever.
    #[tokio::test]
    async fn listing_error_ends_the_filtered_stream() {
        let polls_after_error = Arc::new(AtomicUsize::new(0));
        let source = Arc::new(CachedChildSource::new(Box::new(FailingListing {
            items: vec![make_child(EntryType::Track, "before", "youtube")].into_iter(),
            after: Some(make_child(EntryType::Track, "after", "youtube")),
            polls_after_error: Arc::clone(&polls_after_error),
            failed: false,
        })));
        let mut pool = EntryFetchOptionsPool::default();
        let rule = always_rule(&mut pool, EntryFetchOptions::default());
        let root_id = pool.insert(EntryFetchOptions {
            child_rules: vec![rule],
        });
        let filtered = filter_children(
            source,
            Arc::new(pool),
            root_id,
            Arc::new(PanicProvider),
            EntryType::Release,
        )
        .unwrap();

        let mut cursor = filtered.cursor();
        let first = child_next(&mut cursor).await.unwrap().unwrap();
        assert_eq!(first.0.name.as_deref(), Some("before"));
        assert!(child_next(&mut cursor).await.is_err());
        assert!(child_next(&mut cursor).await.unwrap().is_none());
        assert_eq!(polls_after_error.load(Ordering::SeqCst), 0);
    }

    /// A listing that declares what its items are (like YouTube uploads) and
    /// counts how often it's read.
    struct DeclaredListing {
        items: std::vec::IntoIter<ChildRef>,
        reads: Arc<AtomicUsize>,
        external_type: &'static str,
        entry_type: EntryType,
    }

    impl Stream for DeclaredListing {
        type Item = Result<(ChildRef, ()), Error>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(self.items.next().map(|c| Ok((c, ()))))
        }
    }

    impl Unpin for DeclaredListing {}
    impl ChildSource for DeclaredListing {
        fn evaluate_expr(&self, expr: &CompiledMatcherExpr) -> Tribool {
            use crate::providers::types::static_eval_expr;
            static_eval_expr(expr, &|m| match m {
                CompiledChildMatcher::EntryData(CompiledEntryDataMatcher::EntryType(t)) => {
                    (*t == self.entry_type).into()
                }
                CompiledChildMatcher::EntryData(CompiledEntryDataMatcher::ExternalType(t)) => {
                    (t == self.external_type).into()
                }
                _ => crate::providers::types::default_eval_leaf(m),
            })
        }
    }

    fn declared(
        external_type: &'static str,
        entry_type: EntryType,
        names: &[&str],
    ) -> (Arc<CachedChildSource>, Arc<AtomicUsize>) {
        let reads = Arc::new(AtomicUsize::new(0));
        let items: Vec<ChildRef> = names
            .iter()
            .map(|n| ChildRef {
                external_type: external_type.into(),
                ..make_child(entry_type, n, "youtube")
            })
            .collect();
        let source = DeclaredListing {
            items: items.into_iter(),
            reads: Arc::clone(&reads),
            external_type,
            entry_type,
        };
        (Arc::new(CachedChildSource::new(Box::new(source))), reads)
    }

    fn ext_rule(t: &str, options_id: Option<OptionsId>) -> ChildRule {
        ChildRule {
            matcher: ChildMatcherExpr::Matcher(ChildMatcher::EntryData(
                EntryDataMatcher::ExternalType(t.to_string()),
            )),
            options_id,
        }
    }

    /// Filter `source` with `rules` under a parent of `parent_type`; returns
    /// (children yielded, with whether each is fetched).
    async fn filter_declared(
        source: Arc<CachedChildSource>,
        mut pool: EntryFetchOptionsPool,
        rules: Vec<ChildRule>,
        parent_type: EntryType,
    ) -> Vec<(String, bool)> {
        let root_id = pool.insert(EntryFetchOptions { child_rules: rules });
        let filtered = filter_children(
            source,
            Arc::new(pool),
            root_id,
            Arc::new(PanicProvider),
            parent_type,
        )
        .unwrap();
        drain(filtered)
            .await
            .into_iter()
            .map(|(c, o)| (c.name.unwrap(), o.id.is_some()))
            .collect()
    }

    /// An artist listing whose first statically-certain rule is `fetch: null`
    /// is never read.
    #[tokio::test]
    async fn artist_listing_dropped_by_rule_is_not_read() {
        let (source, reads) = declared("youtube:video", EntryType::Track, &["a", "b"]);
        let got = filter_declared(
            source,
            EntryFetchOptionsPool::default(),
            vec![ext_rule("youtube:video", None)],
            EntryType::Artist,
        )
        .await;
        assert!(got.is_empty());
        assert_eq!(reads.load(Ordering::SeqCst), 0);
    }

    /// Rules that match no item are passed over; if none matches anything, the
    /// listing is skipped too (every item would be dropped).
    #[tokio::test]
    async fn artist_listing_matched_by_no_rule_is_not_read() {
        let (source, reads) = declared("nicovideo:video", EntryType::Track, &["a"]);
        let mut pool = EntryFetchOptionsPool::default();
        let fetch = Some(pool.insert(EntryFetchOptions::default()));
        let got = filter_declared(
            source,
            pool,
            vec![
                ext_rule("youtube:video", None),
                ext_rule("youtube:playlist", fetch),
            ],
            EntryType::Artist,
        )
        .await;
        assert!(got.is_empty());
        assert_eq!(reads.load(Ordering::SeqCst), 0);
    }

    /// The listing is read when its items are wanted, or when an earlier rule
    /// can't be decided without them (first match wins).
    #[tokio::test]
    async fn artist_listing_is_read_when_items_may_be_wanted() {
        let mut pool = EntryFetchOptionsPool::default();
        let fetch = Some(pool.insert(EntryFetchOptions::default()));

        let (source, reads) = declared("youtube:video", EntryType::Track, &["a"]);
        let got = filter_declared(
            source,
            pool,
            vec![ext_rule("youtube:video", fetch)],
            EntryType::Artist,
        )
        .await;
        assert_eq!(got, vec![("a".to_string(), true)]);
        assert!(reads.load(Ordering::SeqCst) > 0);

        let (source, reads) = declared("youtube:video", EntryType::Track, &["MV", "stream"]);
        let mut pool = EntryFetchOptionsPool::default();
        let fetch = Some(pool.insert(EntryFetchOptions::default()));
        let mv_rule = ChildRule {
            matcher: ChildMatcherExpr::Matcher(ChildMatcher::EntryData(
                EntryDataMatcher::NameRegex("MV".to_string()),
            )),
            options_id: fetch,
        };
        let got = filter_declared(
            source,
            pool,
            vec![mv_rule, ext_rule("youtube:video", None)],
            EntryType::Artist,
        )
        .await;
        assert_eq!(got, vec![("MV".to_string(), true)]);
        assert!(reads.load(Ordering::SeqCst) > 0);
    }

    /// A non-artist listing is structural: always read, its dropped items
    /// recorded as stubs.
    #[tokio::test]
    async fn non_artist_listing_is_always_read() {
        let (source, reads) = declared("youtube:video", EntryType::Track, &["a"]);
        let got = filter_declared(
            source,
            EntryFetchOptionsPool::default(),
            vec![ext_rule("youtube:video", None)],
            EntryType::Release,
        )
        .await;
        assert_eq!(got, vec![("a".to_string(), false)]);
        assert!(reads.load(Ordering::SeqCst) > 0);
    }

    /// With the shipped vtuber config, a channel's uploads and a Niconico
    /// account's uploads are skipped unread; its playlists are still read.
    #[tokio::test]
    async fn vtuber_config_skips_upload_listings() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("config/fetch_options/vtuber_fetch_discography.yaml");
        let (pool, main, _) = crate::providers::fetch_options_yaml::load_from_file(&path)
            .await
            .unwrap();
        let filter = |source: Arc<CachedChildSource>| {
            filter_children(
                source,
                Arc::clone(&pool),
                main,
                Arc::new(PanicProvider),
                EntryType::Artist,
            )
            .unwrap()
        };

        for t in ["youtube:video", "nicovideo:video"] {
            let (source, reads) = declared(t, EntryType::Track, &["stream archive"]);
            assert!(drain(filter(source)).await.is_empty());
            assert_eq!(reads.load(Ordering::SeqCst), 0, "{t} listing was read");
        }

        let (source, reads) = declared(
            "youtube:playlist",
            EntryType::Release,
            &["Original Songs / オリジナル曲"],
        );
        assert_eq!(drain(filter(source)).await.len(), 1);
        assert!(reads.load(Ordering::SeqCst) > 0);
    }
}
