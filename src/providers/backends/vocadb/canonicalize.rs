use std::sync::LazyLock;

use async_trait::async_trait;
use regex::Regex;

use super::{EXTERNAL_TYPE_ARTIST, EXTERNAL_TYPE_SONG, Site};
use crate::providers::{
    CanonicalizeProvider,
    std_values::StandardProviderKeys,
    types::{CanonicalizeResult, EntryType},
};

static PAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^https?://(?:www\.)?(vocadb\.net|utaitedb\.net|touhoudb\.com)/(S|Song/Details|Ar|Artist/Details)/([1-9][0-9]{0,11})(?:[/?#].*)?$",
    )
    .unwrap()
});

pub struct Page {
    pub site: Site,
    pub entry_type: EntryType,
    pub id: i64,
}

pub fn parse(url: &str) -> Option<Page> {
    let caps = PAGE_RE.captures(url.trim())?;
    let host = caps[1].to_ascii_lowercase();
    let kind = caps[2].to_ascii_lowercase();
    Some(Page {
        site: Site::ALL.into_iter().find(|s| s.host() == host)?,
        entry_type: if kind.starts_with('s') {
            EntryType::Track
        } else {
            EntryType::Artist
        },
        id: caps[3].parse().ok()?,
    })
}

pub fn canonicalize(source_key: &str, identifier: &str) -> Option<CanonicalizeResult> {
    let page = parse(identifier)?;
    if source_key != StandardProviderKeys::UNKNOWN_URL && source_key != page.site.source() {
        return None;
    }
    let (url, external_type) = match page.entry_type {
        EntryType::Artist => (page.site.artist_url(page.id), EXTERNAL_TYPE_ARTIST),
        _ => (page.site.song_url(page.id), EXTERNAL_TYPE_SONG),
    };
    Some(CanonicalizeResult {
        canonical_source_key: page.site.source().into(),
        canonical_identifier: url,
        entry_type: page.entry_type,
        external_type: external_type.into(),
    })
}

pub struct Canonicalizer;

#[async_trait]
impl CanonicalizeProvider for Canonicalizer {
    async fn canonicalize(&self, source_key: &str, identifier: &str) -> Option<CanonicalizeResult> {
        canonicalize(source_key, identifier)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canonical(url: &str) -> Option<(String, String)> {
        canonicalize(StandardProviderKeys::UNKNOWN_URL, url)
            .map(|c| (c.canonical_source_key.into_owned(), c.canonical_identifier))
    }

    #[test]
    fn page_forms_collapse() {
        let song = Some(("vocadb".into(), "https://vocadb.net/S/1501".into()));
        for url in [
            "https://vocadb.net/S/1501",
            "http://www.vocadb.net/Song/Details/1501?tab=x",
            "https://vocadb.net/S/1501/tell-your-world",
        ] {
            assert_eq!(canonical(url), song, "{url}");
        }
        assert_eq!(
            canonical("https://utaitedb.net/Artist/Details/12"),
            Some(("utaitedb".into(), "https://utaitedb.net/Ar/12".into()))
        );
        assert_eq!(
            canonical("https://touhoudb.com/Ar/7/"),
            Some(("touhoudb".into(), "https://touhoudb.com/Ar/7".into()))
        );
    }

    #[test]
    fn other_pages_are_not_claimed() {
        for url in [
            "https://vocadb.net/Al/12",
            "https://vocadb.net/S/",
            "https://vocadb.net.example/S/1",
        ] {
            assert_eq!(canonical(url), None, "{url}");
        }
        assert!(canonicalize("utaitedb", "https://vocadb.net/S/1").is_none());
    }
}
