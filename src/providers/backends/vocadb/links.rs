//! The links that mean identity: which video ids name a recording, and which
//! profile URLs name an artist.

use std::sync::LazyLock;

use regex::Regex;

use crate::providers::backends::youtube_api::canonicalize::decode_handle;

/// A video service whose ids identify recordings, under its source key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoService {
    Youtube,
    Nicovideo,
}

impl VideoService {
    pub const fn source(self) -> &'static str {
        match self {
            VideoService::Youtube => "youtube",
            VideoService::Nicovideo => "nicovideo",
        }
    }

    /// The sites' name for it, in dumps and API answers alike.
    pub fn from_site_name(name: &str) -> Option<Self> {
        match name {
            "Youtube" => Some(VideoService::Youtube),
            "NicoNicoDouga" => Some(VideoService::Nicovideo),
            _ => None,
        }
    }

    /// The canonical URL, as the YouTube and Niconico backends write it.
    pub fn url(self, id: &str) -> String {
        match self {
            VideoService::Youtube => format!("https://youtu.be/{id}"),
            VideoService::Nicovideo => format!("https://www.nicovideo.jp/watch/{id}"),
        }
    }

    pub fn parse(url: &str) -> Option<(Self, &str)> {
        let found = url
            .strip_prefix("https://youtu.be/")
            .map(|id| (VideoService::Youtube, id))
            .or_else(|| {
                url.strip_prefix("https://www.nicovideo.jp/watch/")
                    .map(|id| (VideoService::Nicovideo, id))
            })?;
        (!found.1.is_empty() && !found.1.contains(['?', '/', '&'])).then_some(found)
    }
}

/// One profile an artist page links to, in the form the other providers
/// write it: a key to compare by and the `(source, URL)` to store.
#[derive(Debug, PartialEq, Eq)]
pub struct Profile {
    pub key: String,
    pub source: &'static str,
    pub url: String,
}

/// What a profile URL names, or `None` for a link that says nothing about
/// identity (a blog, a shop, a wiki).
pub fn profile(url: &str) -> Option<Profile> {
    static STRIP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^https?://(?:(?:www|m|mobile|jp)\.)?").unwrap());
    type Pattern = (Regex, &'static str, &'static str, &'static str);
    static PATTERNS: LazyLock<Vec<Pattern>> = LazyLock::new(|| {
        // (pattern, key prefix, source, canonical URL before the id)
        [
            (
                r"musicbrainz\.org/artist/([0-9a-f-]{36})",
                "mb:",
                "musicbrainz",
                "https://musicbrainz.org/artist/",
            ),
            (
                r"youtube\.com/channel/(UC[\w-]{22})",
                "yt:",
                "youtube",
                "https://www.youtube.com/channel/",
            ),
            (
                r"youtube\.com/(@[^/?#]+)",
                "yt@",
                "youtube",
                "https://www.youtube.com/",
            ),
            (
                r"youtube\.com/user/([^/?#]+)",
                "ytu:",
                "youtube",
                "https://www.youtube.com/user/",
            ),
            (
                r"(?:twitter|x)\.com/(?:#!/)?@?(\w+)(?:/?(?:\?.*)?)$",
                "tw:",
                "unknown_url",
                "https://twitter.com/",
            ),
            (
                r"nicovideo\.jp/user/(\d+)",
                "nico:",
                "nicovideo",
                "https://www.nicovideo.jp/user/",
            ),
            (
                r"open\.spotify\.com/(?:intl-\w+/)?artist/(\w{22})",
                "sp:",
                "spotify",
                "https://open.spotify.com/artist/",
            ),
            (
                r"vgmdb\.net/artist/(\d+)",
                "vgmdb:",
                "vgmdb",
                "https://vgmdb.net/artist/",
            ),
            (
                r"discogs\.com/(?:\w+/)?artist/(\d+)",
                "discogs:",
                "discogs",
                "https://www.discogs.com/artist/",
            ),
            (
                r"soundcloud\.com/([\w-]+)/?(?:\?.*)?$",
                "sc:",
                "soundcloud",
                "https://soundcloud.com/",
            ),
        ]
        .into_iter()
        .map(|(p, key, source, base)| {
            (Regex::new(&format!("(?i)^{p}")).unwrap(), key, source, base)
        })
        .collect()
    });
    let url = urlencoding::decode(url.trim()).ok()?;
    let url = url.split('#').next()?.trim_end_matches('/');
    let rest = STRIP.replace(url, "");
    if rest.len() == url.len() {
        return None;
    }
    let (caps, key, source, base) = PATTERNS
        .iter()
        .find_map(|(re, key, source, base)| Some((re.captures(&rest)?, *key, *source, *base)))?;
    let id = &caps[1];
    // Channel ids, Spotify ids and MBIDs are exact; names are not case-bound.
    let folded = match key {
        "yt:" | "sp:" => id.to_owned(),
        _ => id.to_lowercase(),
    };
    let id = if key == "yt@" {
        decode_handle(id).into_owned()
    } else {
        id.to_owned()
    };
    Some(Profile {
        key: format!("{key}{folded}"),
        source,
        url: format!("{base}{id}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_take_the_providers_forms() {
        let show = |url| profile(url).map(|p| (p.source, p.url));
        assert_eq!(
            show("http://www.youtube.com/channel/UCqm3BQLlJfvkTsX_hvm0UmA/videos"),
            Some((
                "youtube",
                "https://www.youtube.com/channel/UCqm3BQLlJfvkTsX_hvm0UmA".into()
            ))
        );
        assert_eq!(
            show("https://x.com/SomeOne/"),
            Some(("unknown_url", "https://twitter.com/SomeOne".into()))
        );
        assert_eq!(
            show("https://www.discogs.com/artist/123-Some-Name"),
            Some(("discogs", "https://www.discogs.com/artist/123".into()))
        );
        assert_eq!(
            show("https://www.nicovideo.jp/user/42"),
            Some(("nicovideo", "https://www.nicovideo.jp/user/42".into()))
        );
    }

    #[test]
    fn keys_ignore_how_the_url_was_written() {
        let key = |url| profile(url).unwrap().key;
        assert_eq!(
            key("https://twitter.com/Name"),
            key("https://x.com/name?lang=ja")
        );
        assert!(profile("https://example.com/name").is_none());
        assert!(profile("https://twitter.com/name/status/1").is_none());
    }

    #[test]
    fn only_video_pages_are_videos() {
        assert_eq!(
            VideoService::parse("https://youtu.be/abc"),
            Some((VideoService::Youtube, "abc"))
        );
        assert!(VideoService::parse("https://www.youtube.com/channel/UC1").is_none());
    }
}
