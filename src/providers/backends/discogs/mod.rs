pub mod artist;
pub mod canonicalize;
pub mod client;
pub mod master;
pub mod release;
pub mod track;
pub mod types;

pub const SOURCE: &str = "discogs";

/// The names a raw Discogs name stands for, original first. Discogs joins a
/// title's translations with ` = ` (`琥珀糖 = Kohakutou`), and numbers
/// artists who share a name (`Hama (20)`), which isn't part of the name.
pub(crate) fn names(raw: &str, artist: bool) -> Vec<&str> {
    let parts: Vec<&str> = raw.split(" = ").map(str::trim).collect();
    let mut out: Vec<&str> = Vec::new();
    if parts.len() > 1 && parts.iter().all(|p| !p.is_empty()) {
        out.extend(parts);
    } else {
        out.push(raw);
    }
    if artist {
        for name in &mut out {
            *name = strip_artist_number(name);
        }
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|name| seen.insert(*name));
    out
}

/// `raw` without a trailing Discogs artist number (` (20)`).
fn strip_artist_number(raw: &str) -> &str {
    raw.strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
        .filter(|(name, n)| {
            !name.trim().is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
        })
        .map_or(raw, |(name, _)| name)
}

/// The name to show for a raw Discogs name: its original (first) one.
pub(crate) fn display_name(raw: &str, artist: bool) -> String {
    names(raw, artist)[0].to_string()
}

/// The aliases for a raw Discogs name (`Alias::cleaned`).
pub(crate) fn aliases(raw: &str, artist: bool, primary: bool) -> Vec<Alias> {
    Alias::cleaned(SOURCE, raw, &names(raw, artist), primary)
}

use std::{env, future::Future, sync::Arc};

use async_trait::async_trait;

use crate::{
    http::HttpClient,
    providers::{
        CanonicalizeProvider, FetchProvider, RawFetchProvider, TryDefault,
        backends::discogs::{
            artist::{get_artist, get_artist_raw, get_artist_releases_raw},
            canonicalize::{canonicalize, match_track_url},
            client::DiscogsClient,
            master::{get_master, get_master_raw},
            release::{get_release, get_release_raw},
            track::get_track,
        },
        matcher::filter_children,
        types::{
            Alias, CanonicalizeResult, EntityResult, EntryFetchOptions, EntryFetchOptionsPool,
            Error, OptionsId,
        },
    },
};

pub struct Provider {
    client: DiscogsClient,
}

impl Provider {
    pub fn new(token: Option<String>) -> Result<Self, Error> {
        Ok(Self {
            client: DiscogsClient::new(token)?,
        })
    }

    pub fn new_with_client(
        http_client: Arc<dyn HttpClient>,
        token: Option<String>,
    ) -> Result<Self, Error> {
        Self::new_with_client_and_base_url(http_client, token, None)
    }

    pub fn new_with_client_and_base_url(
        http_client: Arc<dyn HttpClient>,
        token: Option<String>,
        base_url: Option<String>,
    ) -> Result<Self, Error> {
        Ok(Self {
            client: DiscogsClient::new_with_client_and_base_url(http_client, token, base_url)?,
        })
    }

    /// Serve artist release listings as snapshots.
    pub fn with_listings(mut self, store: Arc<crate::providers::listing::ListingStore>) -> Self {
        self.client.listings = Some(store);
        self
    }
}

impl TryDefault for Provider {
    type Error = Error;

    fn try_default() -> Result<Self, Error> {
        let token = env::var("DISCOGS_USER_TOKEN").ok();
        let base_url = env::var("DISCOGS_BASE_URL").ok();
        Ok(Self {
            client: DiscogsClient::new_with_client_and_base_url(
                crate::http::default_http_client(),
                token,
                base_url,
            )?,
        })
    }
}

#[async_trait]
impl CanonicalizeProvider for Provider {
    async fn canonicalize(&self, source_key: &str, identifier: &str) -> Option<CanonicalizeResult> {
        canonicalize::Canonicalizer
            .canonicalize(source_key, identifier)
            .await
    }
}

#[async_trait]
impl FetchProvider for Provider {
    async fn fetch_entry(
        self: Arc<Self>,
        source_key: &str,
        identifier: &str,
        pool: Arc<EntryFetchOptionsPool>,
        root_id: OptionsId,
    ) -> Result<EntityResult, Error> {
        use crate::providers::backends::discogs::types::{
            EXTERNAL_TYPE_ARTIST, EXTERNAL_TYPE_MASTER, EXTERNAL_TYPE_RELEASE, EXTERNAL_TYPE_TRACK,
        };
        let external_type = canonicalize(
            crate::providers::std_values::StandardProviderKeys::UNKNOWN_URL,
            identifier,
        )
        .map(|c| c.external_type)
        .ok_or_else(|| Error::UnsupportedSourceKey(source_key.to_string()))?;
        let external_type: &str = &external_type;
        let result = if external_type == EXTERNAL_TYPE_TRACK {
            get_track(&self.client, identifier).await?
        } else if external_type == EXTERNAL_TYPE_RELEASE {
            get_release(&self.client, identifier).await?
        } else if external_type == EXTERNAL_TYPE_MASTER {
            get_master(&self.client, identifier).await?
        } else if external_type == EXTERNAL_TYPE_ARTIST {
            get_artist(&self.client, identifier).await?
        } else {
            return Err(Error::UnsupportedSourceKey(source_key.to_string()));
        };

        Ok(EntityResult {
            privacy: None,
            image: result.image.clone(),
            children: result
                .children
                .iter()
                .map(|s| {
                    Ok(Arc::new(filter_children(
                        s.clone(),
                        pool.clone(),
                        root_id,
                        self.clone(),
                        result.specific_data.entry_type(),
                    )?))
                })
                .collect::<Result<Vec<_>, Error>>()?,
            release_date: result.release_date,
            sources: result.sources,
            extra: result.extra,
            specific_data: result.specific_data,
            aliases: result.aliases,
        })
    }
}

impl RawFetchProvider for Provider {
    fn name() -> &'static str {
        "discogs"
    }

    async fn raw_fetch<F, E, FR, R>(
        &self,
        source_key: &str,
        identifier: &str,
        _fetch_options: EntryFetchOptions,
        path_key: &str,
        callback: F,
    ) -> Result<R, E>
    where
        F: FnOnce(&serde_json::Value) -> FR + Send,
        E: From<Error> + Send + 'static,
        FR: Future<Output = Result<R, E>> + Send + 'static,
        R: Send,
    {
        use crate::providers::backends::discogs::types::{
            EXTERNAL_TYPE_ARTIST, EXTERNAL_TYPE_MASTER, EXTERNAL_TYPE_RELEASE, EXTERNAL_TYPE_TRACK,
        };
        let external_type = canonicalize(
            crate::providers::std_values::StandardProviderKeys::UNKNOWN_URL,
            identifier,
        )
        .map(|c| c.external_type)
        .ok_or_else(|| E::from(Error::UnsupportedSourceKey(source_key.to_string())))?;
        let external_type: &str = &external_type;
        if external_type == EXTERNAL_TYPE_TRACK {
            // A track pseudo-URL is backed by the parent release endpoint.
            let (release_id, _) = match_track_url(identifier)
                .ok_or_else(|| Error::InvalidUrl(identifier.to_string()))?;
            let release_url = format!("https://www.discogs.com/release/{release_id}");
            return get_release_raw(&self.client, &release_url, |v: &serde_json::Value, _id| {
                callback(v)
            })
            .await;
        }
        if external_type == EXTERNAL_TYPE_RELEASE {
            return get_release_raw(&self.client, identifier, |v: &serde_json::Value, _id| {
                callback(v)
            })
            .await;
        }
        if external_type == EXTERNAL_TYPE_MASTER {
            return get_master_raw(&self.client, identifier, |v: &serde_json::Value, _id| {
                callback(v)
            })
            .await;
        }
        if external_type == EXTERNAL_TYPE_ARTIST {
            if path_key == "releases" {
                return get_artist_releases_raw(
                    &self.client,
                    identifier,
                    |v: &serde_json::Value| callback(v),
                )
                .await;
            }
            return get_artist_raw(&self.client, identifier, |v: &serde_json::Value, _id| {
                callback(v)
            })
            .await;
        }
        Err(Error::UnsupportedSourceKey(source_key.to_string()).into())
    }
}

#[cfg(test)]
mod tests {
    use super::{aliases, display_name, names};

    #[test]
    fn names_split_translations_and_drop_artist_numbers() {
        assert_eq!(names("琥珀糖 = Kohakutou", false), ["琥珀糖", "Kohakutou"]);
        assert_eq!(names("Hama (20)", true), ["Hama"]);
        assert_eq!(
            names("坂口弦太郎 (2) = Sakaguchi Gentaro", true),
            ["坂口弦太郎", "Sakaguchi Gentaro"]
        );
        // Only an artist's number goes, and only a bare number.
        assert_eq!(names("Hama (20)", false), ["Hama (20)"]);
        assert_eq!(names("いのち (2024 Ver.)", true), ["いのち (2024 Ver.)"]);
        assert_eq!(names("(1)", true), ["(1)"]);
        // A side left empty means the ` = ` is part of the title.
        assert_eq!(names("Yes = ", false), ["Yes = "]);
        assert_eq!(names("Same = Same", false), ["Same"]);
        assert_eq!(display_name("光 = Hikari (Instrumental)", false), "光");
    }

    #[test]
    fn aliases_keep_the_raw_name_demoted() {
        let got: Vec<_> = aliases("琥珀糖 = Kohakutou", false, true)
            .into_iter()
            .map(|a| (a.name, a.primary, a.demoted))
            .collect();
        assert_eq!(
            got,
            [
                ("琥珀糖".to_string(), true, false),
                ("Kohakutou".to_string(), false, false),
                ("琥珀糖 = Kohakutou".to_string(), false, true),
            ]
        );
        let plain: Vec<_> = aliases("Watame", true, true)
            .into_iter()
            .map(|a| (a.name, a.primary, a.demoted))
            .collect();
        assert_eq!(plain, [("Watame".to_string(), true, false)]);
    }
}
