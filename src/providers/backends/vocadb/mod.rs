//! VocaDB, UtaiteDB and TouhouDB: one software, three sites, one backend.
//!
//! Nothing here asks the sites anything while importing: their API rules
//! call thousands of requests a day an attack. A local SQLite copy
//! (`mirror`), loaded from their dumps and topped up by `vocadb_update`
//! (`update`), answers instead. Each site is its own source key. Its data is
//! CC BY 4.0, so an entry links back to the song page; lyrics and pictures
//! are not copied.

use std::sync::Arc;

use async_trait::async_trait;

use crate::providers::{
    CanonicalizeProvider, FetchProvider, ResolveContext, StatedRecording,
    matcher::filter_children,
    types::{
        CanonicalizeResult, EntityResult, EntryFetchOptionsPool, EntryType, Error, ExternalSources,
        OptionsId,
    },
};

pub mod canonicalize;
mod entity;
pub mod links;
pub mod mirror;
pub mod roles;
#[cfg(test)]
mod tests;
pub mod update;

pub use mirror::Mirror;

pub const EXTERNAL_TYPE_SONG: &str = "vocadb:song";
pub const EXTERNAL_TYPE_SONG_ORIGINAL: &str = "vocadb:song_original";
pub const EXTERNAL_TYPE_ARTIST: &str = "vocadb:artist";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Site {
    VocaDb,
    UtaiteDb,
    TouhouDb,
}

impl Site {
    pub const ALL: [Site; 3] = [Site::VocaDb, Site::UtaiteDb, Site::TouhouDb];

    /// Its source key.
    pub const fn source(self) -> &'static str {
        match self {
            Site::VocaDb => "vocadb",
            Site::UtaiteDb => "utaitedb",
            Site::TouhouDb => "touhoudb",
        }
    }

    pub const fn host(self) -> &'static str {
        match self {
            Site::VocaDb => "vocadb.net",
            Site::UtaiteDb => "utaitedb.net",
            Site::TouhouDb => "touhoudb.com",
        }
    }

    pub fn from_source(source: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.source() == source)
    }

    pub fn song_url(self, id: i64) -> String {
        format!("https://{}/S/{id}", self.host())
    }

    pub fn artist_url(self, id: i64) -> String {
        format!("https://{}/Ar/{id}", self.host())
    }
}

pub struct Provider {
    mirror: Arc<Mirror>,
    resolve_originals: bool,
}

impl Provider {
    pub fn new(mirror: Arc<Mirror>) -> Self {
        Self {
            mirror,
            resolve_originals: true,
        }
    }

    /// Whether a cover, remix or arrangement also lists its original version.
    pub fn with_resolve_originals(mut self, resolve: bool) -> Self {
        self.resolve_originals = resolve;
        self
    }
}

#[async_trait]
impl CanonicalizeProvider for Provider {
    async fn canonicalize(&self, source_key: &str, identifier: &str) -> Option<CanonicalizeResult> {
        canonicalize::canonicalize(source_key, identifier)
    }
}

fn mirror_error(e: rusqlite::Error) -> Error {
    Error::Listing(format!("vocadb mirror: {e}"))
}

#[async_trait]
impl FetchProvider for Provider {
    fn stated_recording(&self, source: &str, identifier: &str) -> Option<StatedRecording> {
        let page = canonicalize::parse(identifier)?;
        if page.entry_type != EntryType::Track || page.site.source() != source {
            return None;
        }
        entity::stated(&self.mirror, page.site, page.id)
            .inspect_err(|e| tracing::warn!("vocadb mirror: {identifier}: {e}"))
            .ok()
            .flatten()
    }

    async fn fetch_entry(
        self: Arc<Self>,
        _source_key: &str,
        identifier: &str,
        pool: Arc<EntryFetchOptionsPool>,
        root_id: OptionsId,
    ) -> Result<EntityResult, Error> {
        let page = canonicalize::parse(identifier)
            .ok_or_else(|| Error::InvalidUrl(identifier.to_owned()))?;
        let found = match page.entry_type {
            EntryType::Artist => entity::artist(&self.mirror, page.site, page.id),
            _ => entity::song(&self.mirror, page.site, page.id, self.resolve_originals),
        }
        .map_err(mirror_error)?;
        // Not in the local copy: newer than the dump and not topped up yet,
        // or deleted. Not `NotFound`, which would mark the pair gone.
        let found = found.ok_or_else(|| {
            Error::Listing(format!("{identifier} is not in the local VocaDB copy"))
        })?;
        let entry_type = found.specific_data.entry_type();
        let mut children = Vec::new();
        for source in found.children {
            children.push(Arc::new(filter_children(
                source,
                pool.clone(),
                root_id,
                self.clone(),
                entry_type,
            )?));
        }
        Ok(EntityResult {
            release_date: found.release_date,
            sources: found.sources,
            extra: found.extra,
            specific_data: found.specific_data,
            children,
            aliases: found.aliases,
            image: found.image,
            privacy: found.privacy,
        })
    }

    /// The song or artist pages that state this entry's videos or profiles.
    async fn resolve_external_source(
        &self,
        ctx: &ResolveContext<'_>,
    ) -> Result<Option<ExternalSources>, Error> {
        let mut found = ExternalSources::default();
        for url in ctx.sources.0.values().flatten() {
            let pages = match ctx.entry_type() {
                EntryType::Track => self.mirror.songs_of_video(url),
                EntryType::Artist => self.mirror.artists_of_link(url),
                _ => return Ok(None),
            }
            .map_err(mirror_error)?;
            for (site, page) in pages {
                found
                    .0
                    .entry(site.source().into())
                    .or_default()
                    .insert(page);
            }
        }
        Ok((!found.is_empty()).then_some(found))
    }
}
