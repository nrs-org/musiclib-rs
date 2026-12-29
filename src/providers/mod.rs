use async_trait::async_trait;
use std::{future::Future, sync::Arc};

use crate::providers::types::{
    CanonicalizeResult, EntityResult, EntryFetchOptions, EntryFetchOptionsPool, EntrySpecificData,
    EntryType, Error, ExternalSources, OptionsId,
};

pub mod backends;
pub mod fetch_options_yaml;
pub mod listing;
pub mod matcher;
pub mod registry;
pub mod std_values;
pub mod types;

#[async_trait]
pub trait CanonicalizeProvider: Send + Sync {
    /// Attempt to canonicalize `identifier` of the given `source_key` type.
    ///
    /// `source_key` describes the *format* of the identifier — e.g. `"unknown_url"`
    /// for an arbitrary URL, `"isrc"` for an ISRC code. It is not an external
    /// type: `"youtube:video"` etc. are entity-kind labels (carried in
    /// [`CanonicalizeResult::external_type`]), not source keys.
    ///
    /// Each backend returns `None` for identifier formats it doesn't recognise.
    async fn canonicalize(&self, source_key: &str, identifier: &str) -> Option<CanonicalizeResult>;
}

#[async_trait]
pub trait FetchProvider: CanonicalizeProvider {
    /// Fetch a full entity.
    ///
    /// `source_key` must be this provider's own source key (returned in
    /// [`CanonicalizeResult::canonical_source_key`]). `identifier` is the
    /// canonical identifier returned by the same call. Backends derive the
    /// entity kind internally — typically by re-canonicalizing the identifier
    /// — so the public API doesn't need to surface `external_type`.
    async fn fetch_entry(
        self: Arc<Self>,
        source_key: &str,
        identifier: &str,
        pool: Arc<EntryFetchOptionsPool>,
        root_id: OptionsId,
    ) -> Result<EntityResult, Error>;
    /// Enrich an entity's sources with IDs in this provider's own namespace
    /// (cross-provider linking, e.g. ISRC -> Spotify track).
    async fn resolve_external_source(
        &self,
        _ctx: &ResolveContext<'_>,
    ) -> Result<Option<ExternalSources>, Error> {
        Ok(None)
    }
    /// `(source key, identifier prefix)` pairs naming entries that soft-dedup
    /// (`pipeline::softmatch`) must not link: an entry with a matching source
    /// is skipped in every candidate pair.
    fn soft_match_exclusions(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// What this provider's page `identifier` says about the recording it
    /// describes, when the page is a database's statement about a song
    /// rather than one upload of it. Links through such a page are checked
    /// against it (`pipeline::page_rules`).
    fn stated_recording(&self, _source: &str, _identifier: &str) -> Option<StatedRecording> {
        None
    }
    /// Every artist this provider's database lists the page `url` under,
    /// asked now (no cache). `None` if this provider cannot say
    /// (`pipeline::artist_links`).
    async fn page_artists(&self, _url: &str) -> Result<Option<Vec<ListedArtist>>, Error> {
        Ok(None)
    }
    /// The URL the artist at `url` has today (a database may merge artists),
    /// asked now. `None` if this provider cannot say.
    async fn current_artist(&self, _url: &str) -> Result<Option<String>, Error> {
        Ok(None)
    }
}

/// An artist a database lists a page under
/// (see [`FetchProvider::page_artists`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedArtist {
    /// The artist's own URL in that database.
    pub url: String,
    pub name: String,
    /// The database's name for the relation: `official homepage`,
    /// `free streaming`, `fanpage`, ...
    pub relation: String,
}

/// See [`FetchProvider::stated_recording`].
#[derive(Clone, Debug, Default)]
pub struct StatedRecording {
    /// Every name of everyone the page says sings.
    pub vocalists: Vec<String>,
    /// Every name of everyone on the page, the singers included.
    pub people: Vec<String>,
    pub duration_ms: Option<i64>,
    pub titles: Vec<String>,
    /// `Original`, `Cover`, `Live`, ...
    pub song_type: String,
}

/// Sources whose pages add credits and information but never join two songs
/// or artists of the library by themselves (`pipeline::page_rules`): database
/// pages, which list links rather than being an upload. An info-only provider
/// puts its source here, which holds whether or not it is running.
pub fn is_info_only(source: &str) -> bool {
    info_only_sources().contains(&source)
}

/// See [`is_info_only`].
pub fn info_only_sources() -> [&'static str; 4] {
    let [vocadb, utaitedb, touhoudb] = backends::vocadb::Site::ALL.map(|s| s.source());
    [vocadb, utaitedb, touhoudb, crate::musicdb::ANISONGDB_SOURCE]
}

/// Two recordings sharing an ISRC whose lengths differ by more than this are
/// different versions: labels reuse an ISRC for an edit or a remaster.
pub const ISRC_DURATION_TOLERANCE_MS: i64 = 5_000;

/// The entity a [`FetchProvider::resolve_external_source`] call cross-links.
pub struct ResolveContext<'a> {
    pub specific_data: &'a EntrySpecificData,
    pub sources: &'a ExternalSources,
}

impl ResolveContext<'_> {
    pub fn entry_type(&self) -> EntryType {
        self.specific_data.entry_type()
    }

    /// Whether a recording found through this entity's ISRC, `candidate_ms`
    /// long, is close enough in length to be the same version. True when
    /// either side's length is unknown.
    pub fn isrc_duration_matches(&self, candidate_ms: Option<i64>) -> bool {
        let EntrySpecificData::Track { duration_ms, .. } = self.specific_data else {
            return true;
        };
        let Some(candidate) = candidate_ms else {
            return true;
        };
        duration_ms.is_empty()
            || duration_ms
                .iter()
                .any(|d| (d - candidate).abs() <= ISRC_DURATION_TOLERANCE_MS)
    }
}

pub trait RawFetchProvider: CanonicalizeProvider {
    fn name() -> &'static str;

    /// Fetch the raw API payload for an entity. Takes a `source_key` /
    /// `identifier` pair just like [`FetchProvider::fetch_entry`]; the backend
    /// derives entity kind internally.
    fn raw_fetch<F, E, FR, R>(
        &self,
        source_key: &str,
        identifier: &str,
        fetch_options: EntryFetchOptions,
        path_key: &str,
        callback: F,
    ) -> impl Future<Output = Result<R, E>> + Send
    where
        F: FnOnce(&serde_json::Value) -> FR + Send,
        E: From<Error> + Send + 'static,
        FR: Future<Output = Result<R, E>> + Send + 'static,
        R: Send;
}

pub trait TryDefault {
    type Error;
    fn try_default() -> Result<Self, Error>
    where
        Self: Sized;
}

#[cfg(test)]
mod tests {
    use super::{ExternalSources, ResolveContext};
    use crate::providers::types::EntrySpecificData;

    fn track(duration_ms: Vec<i64>) -> EntrySpecificData {
        EntrySpecificData::Track {
            duration_ms,
            positions: Default::default(),
            songs: vec![],
            credits: vec![],
        }
    }

    #[test]
    fn isrc_duration_guard() {
        let sources = ExternalSources::default();
        // MB 4:50 vs a Spotify 4:58 edit under the same ISRC.
        let data = track(vec![290_000]);
        let ctx = ResolveContext {
            specific_data: &data,
            sources: &sources,
        };
        assert!(ctx.isrc_duration_matches(Some(293_000)));
        assert!(!ctx.isrc_duration_matches(Some(298_000)));
        assert!(ctx.isrc_duration_matches(None), "unknown candidate length");

        // Any of the recording's per-release lengths may match.
        let data = track(vec![290_000, 298_000]);
        let ctx = ResolveContext {
            specific_data: &data,
            sources: &sources,
        };
        assert!(ctx.isrc_duration_matches(Some(298_000)));

        let data = track(vec![]);
        let ctx = ResolveContext {
            specific_data: &data,
            sources: &sources,
        };
        assert!(ctx.isrc_duration_matches(Some(1)), "unknown own length");
    }
}
