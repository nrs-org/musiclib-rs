//! AnisongDB: the songs anime open, end and play, with who wrote them.
//!
//! Nothing here asks the site anything. A local SQLite copy (`mirror`),
//! loaded by `anisongdb_update` from files somebody already has, answers.
//! Its rows link to nothing a library holds, so library songs are recognised
//! by title, singers and length (`matching`) by `anisongdb_link`, which adds
//! one `anisongdb` pair to each (`MusicDb::apply_anisong`). See
//! `docs/ANISONGDB.md`.

use std::{borrow::Cow, collections::HashSet, sync::Arc};

use async_trait::async_trait;
use regex::Regex;

use crate::{
    musicdb::ANISONGDB_SOURCE,
    providers::{
        CanonicalizeProvider, FetchProvider, ResolveContext,
        std_values::StandardProviderKeys,
        types::{
            CanonicalizeResult, EntityResult, EntryFetchOptionsPool, EntrySpecificData, EntryType,
            Error, ExternalSources, OptionsId, TextCredit,
        },
    },
};

pub mod keys;
pub mod link;
pub mod load;
pub mod matching;
pub mod mirror;
#[cfg(test)]
mod tests;

pub use mirror::Mirror;

pub const EXTERNAL_TYPE_SONG: &str = "anisongdb:song";

/// The identifier of the pair for a row. AnisongDB has no page per song; the
/// link opens the site.
pub fn pair_url(ann_song_id: i64) -> String {
    format!("https://anisongdb.com/#ann_song_id={ann_song_id}")
}

pub fn parse(url: &str) -> Option<i64> {
    static URL: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)^https?://(?:www\.)?anisongdb\.com/?#ann_song_id=([1-9][0-9]{0,11})$")
            .expect("valid regex")
    });
    URL.captures(url.trim())?[1].parse().ok()
}

pub fn canonicalize(source_key: &str, identifier: &str) -> Option<CanonicalizeResult> {
    let id = parse(identifier)?;
    if source_key != StandardProviderKeys::UNKNOWN_URL && source_key != ANISONGDB_SOURCE {
        return None;
    }
    Some(CanonicalizeResult {
        canonical_source_key: ANISONGDB_SOURCE.into(),
        canonical_identifier: pair_url(id),
        entry_type: EntryType::Track,
        external_type: EXTERNAL_TYPE_SONG.into(),
    })
}

pub struct Canonicalizer;

#[async_trait]
impl CanonicalizeProvider for Canonicalizer {
    async fn canonicalize(&self, source_key: &str, identifier: &str) -> Option<CanonicalizeResult> {
        canonicalize(source_key, identifier)
    }
}

pub struct Provider {
    mirror: Arc<Mirror>,
}

impl Provider {
    pub fn new(mirror: Arc<Mirror>) -> Self {
        Self { mirror }
    }
}

#[async_trait]
impl CanonicalizeProvider for Provider {
    async fn canonicalize(&self, source_key: &str, identifier: &str) -> Option<CanonicalizeResult> {
        canonicalize(source_key, identifier)
    }
}

fn mirror_error(e: rusqlite::Error) -> Error {
    Error::Listing(format!("anisongdb mirror: {e}"))
}

#[async_trait]
impl FetchProvider for Provider {
    /// A pair `anisongdb_link` made, with the library source it was made
    /// for, so a re-fetch states the link again. Composer and arranger are
    /// text credits; its singers are not credits, since a row's vocals often
    /// name the band.
    async fn fetch_entry(
        self: Arc<Self>,
        _source_key: &str,
        identifier: &str,
        _pool: Arc<EntryFetchOptionsPool>,
        _root_id: OptionsId,
    ) -> Result<EntityResult, Error> {
        let id = parse(identifier).ok_or_else(|| Error::InvalidUrl(identifier.to_owned()))?;
        let matched = self.mirror.matched(id).map_err(mirror_error)?;
        // Not `NotFound`, which would mark the pair gone.
        if matched.is_empty() {
            return Err(Error::Listing(format!(
                "{identifier} is not attached to anything in the local AnisongDB copy"
            )));
        }
        let mut sources: ExternalSources =
            [(ANISONGDB_SOURCE.into(), HashSet::from([pair_url(id)]))].into();
        let mut credits: Vec<TextCredit> = Vec::new();
        for m in &matched {
            sources
                .0
                .entry(Cow::Owned(m.source.clone()))
                .or_default()
                .insert(m.identifier.clone());
            let Some(song) = self.mirror.song(m.ann_song_id).map_err(mirror_error)? else {
                continue;
            };
            for (role, people) in [("Composer", &song.composers), ("Arranger", &song.arrangers)] {
                for name in people.iter().filter_map(|p| p.names.first()) {
                    let credit = TextCredit {
                        role: role.into(),
                        name: name.clone(),
                    };
                    if !credits.contains(&credit) {
                        credits.push(credit);
                    }
                }
            }
        }
        Ok(EntityResult {
            release_date: None,
            sources,
            extra: serde_json::Value::Null,
            specific_data: EntrySpecificData::Track {
                duration_ms: vec![],
                positions: Default::default(),
                songs: vec![],
                credits,
            },
            children: vec![],
            aliases: vec![],
            image: None,
            privacy: None,
        })
    }

    async fn resolve_external_source(
        &self,
        _ctx: &ResolveContext<'_>,
    ) -> Result<Option<ExternalSources>, Error> {
        Ok(None)
    }
}
