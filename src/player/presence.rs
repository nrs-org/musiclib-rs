//! Discord activity formatting and cover privacy shared by desktop IPC and the Social SDK.
use super::{
    cover, entries,
    privacy::{YouTubeKind, check_shareable, youtube_id},
};
use crate::musicdb::MusicDb;
use serde_json::{Value, json};
use std::collections::HashSet;

/// Start times closer than this are the same progress bar: snapshots
/// reach this task a little after they're taken.
const DRIFT_MS: i64 = 2_000;
/// The corner image while paused: Twemoji's ⏸ (CC-BY 4.0), at a pinned
/// version so the URL never changes under Discord's image cache.
const PAUSED_ICON: &str =
    "https://cdn.jsdelivr.net/gh/jdecked/twemoji@15.1.0/assets/72x72/23f8.png";
/// Discord's limit for an image or link URL in an activity.
const MAX_URL: usize = 256;

/// What the presence shows for the current track.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Presence {
    /// The current track's entry, whose cover and album (`Extras`) it shows.
    pub entry_id: Option<i64>,
    title: String,
    artist: Option<String>,
    /// The mounted source's provider, and its page when that's a public link.
    pub provider: Option<String>,
    pub url: Option<String>,
    /// Unix ms the track would have started at, given its position; `None`
    /// while paused.
    pub started_ms: Option<i64>,
    duration_ms: Option<u64>,
}

/// What the library adds for an entry: its cover and an album listing it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Extras {
    pub cover: Option<String>,
    pub album: Option<String>,
}

impl Presence {
    /// The presence for a snapshot taken at `now_ms`; `None` with no track,
    /// or a paused one with no player open to resume it.
    pub fn from_snapshot(snapshot: &Value, now_ms: i64) -> Option<Self> {
        let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        let playing = snapshot["playing"].as_bool().unwrap_or(false);
        if !playing && snapshot["devices"].as_array().is_none_or(Vec::is_empty) {
            return None;
        }
        let current = &snapshot["current"];
        let mounted = &snapshot["mounted"];
        let position = snapshot["position_ms"].as_u64().unwrap_or(0);
        Some(Self {
            entry_id: current["entry_id"].as_i64(),
            title: text(&current["title"])?,
            // The library's credits, else what the playing source says.
            artist: text(&snapshot["artist"]).or_else(|| text(&mounted["artist"])),
            provider: text(&mounted["provider"]),
            url: text(&mounted["identifier"])
                .filter(|u| u.starts_with("https://") && u.len() <= MAX_URL),
            started_ms: playing.then(|| now_ms.saturating_sub_unsigned(position)),
            duration_ms: snapshot["duration_ms"].as_u64().filter(|&d| d > 0),
        })
    }

    /// Whether Discord already shows `other`, up to snapshot timing.
    pub fn same_as(&self, other: &Self) -> bool {
        let unpinned = |p: &Self| Self {
            started_ms: None,
            ..p.clone()
        };
        let same_progress = match (self.started_ms, other.started_ms) {
            (Some(a), Some(b)) => (a - b).abs() < DRIFT_MS,
            (a, b) => a.is_none() && b.is_none(),
        };
        same_progress && unpinned(self) == unpinned(other)
    }

    /// The `SET_ACTIVITY` payload.
    pub fn activity(&self, extras: &Extras) -> Value {
        let mut activity = json!({
            "type": 2, // Listening
            // The member list reads "Listening to <details>", not the app.
            "status_display_type": 2,
            "details": field(&self.title),
        });
        if let Some(url) = &self.url {
            activity["details_url"] = json!(url);
        }
        if let Some(start) = self.started_ms {
            activity["timestamps"] = json!({ "start": start });
            if let Some(d) = self.duration_ms {
                activity["timestamps"]["end"] = json!(start.saturating_add_unsigned(d));
            }
        }
        if let Some(artist) = &self.artist {
            activity["state"] = json!(field(artist));
        }
        let mut assets = json!({});
        // Discord proxies an external image given as the asset key.
        if let Some(cover) = &extras.cover
            && cover.starts_with("https://")
            && cover.len() <= MAX_URL
        {
            assets["large_image"] = json!(cover);
            if let Some(album) = &extras.album {
                assets["large_text"] = json!(field(album));
            }
            if let Some(url) = &self.url {
                assets["large_url"] = json!(url);
            }
        }
        let corner = match self.started_ms {
            None => Some((PAUSED_ICON.to_owned(), "Paused")),
            Some(_) => self
                .provider
                .as_deref()
                .and_then(|p| Some((provider_icon(p)?, provider_name(p)))),
        };
        if let Some((icon, text)) = corner {
            assets["small_image"] = json!(icon);
            assets["small_text"] = json!(field(text));
        }
        if assets.as_object().is_some_and(|a| !a.is_empty()) {
            activity["assets"] = assets;
        }
        activity
    }
}

/// A text field as Discord takes it: 2 to 128 characters.
fn field(s: &str) -> String {
    let mut out: String = s.chars().take(128).collect();
    if out.chars().count() == 128 && s.chars().nth(128).is_some() {
        out.pop();
        out.push('…');
    }
    if out.chars().count() < 2 {
        out.push('\u{200b}');
    }
    out
}

fn provider_name(provider: &str) -> &str {
    match provider {
        "youtube" => "YouTube",
        "spotify" => "Spotify",
        "soundcloud" => "SoundCloud",
        "nicovideo" => "Niconico",
        "bandcamp" => "Bandcamp",
        other => other,
    }
}

/// The provider's logo: its site's icon from Google's favicon service, which
/// serves a PNG at a fixed URL (Discord can't show an `.ico` or SVG).
fn provider_icon(provider: &str) -> Option<String> {
    let site = match provider {
        "youtube" => "https://www.youtube.com",
        "spotify" => "https://open.spotify.com",
        "soundcloud" => "https://soundcloud.com",
        "nicovideo" => "https://www.nicovideo.jp",
        "bandcamp" => "https://bandcamp.com",
        _ => return None,
    };
    Some(format!(
        "https://t3.gstatic.com/faviconV2?client=SOCIAL&type=FAVICON\
         &fallback_opts=TYPE,SIZE,URL&url={site}&size=128"
    ))
}

/// The library's cover and album for `entry_id`; a failed lookup is left out.
pub async fn extras(db: &MusicDb, entry_id: i64) -> Extras {
    let cover = cover::resolve(db, entry_id).await.unwrap_or_else(|e| {
        tracing::warn!("cover for entry {entry_id}: {e}");
        None
    });
    let album = album(db, entry_id).await.unwrap_or_else(|e| {
        tracing::warn!("album for entry {entry_id}: {e}");
        None
    });
    Extras { cover, album }
}

/// The title of a release listing the track `entry_id`: an album before a
/// single (often named after the track), then by the cover's provider
/// preference. A playlist isn't an album.
async fn album(db: &MusicDb, entry_id: i64) -> anyhow::Result<Option<String>> {
    let members = entries::component_members(db, entry_id).await?;
    let pairs = db.pairs_by_entry_ids(&members).await?;
    let parents: Vec<(String, String)> = db
        .child_rows_for_child_pairs(&pairs)
        .await?
        .into_iter()
        .map(|c| (c.parent_source, c.parent_identifier))
        .collect();
    if parents.is_empty() {
        return Ok(None);
    }
    let sources = db.source_rows_for_pairs(&parents).await?;
    let ids: Vec<i64> = sources.iter().map(|s| s.entry_id).collect();
    let releases: HashSet<i64> = db
        .entry_rows_by_ids(&ids)
        .await?
        .into_iter()
        .filter(|e| e.entry_type == "release")
        .map(|e| e.id)
        .collect();
    let mut albums: Vec<_> = sources
        .into_iter()
        .filter(|s| releases.contains(&s.entry_id))
        .filter(|s| s.release_type.as_deref() != Some("playlist"))
        .map(|s| {
            let single = s.release_type.as_deref() == Some("single");
            let rank = cover::provider_rank(&s.source);
            ((single, rank), (s.source, s.identifier))
        })
        .collect();
    albums.sort();
    let albums: Vec<(String, String)> = albums.into_iter().map(|(_, pair)| pair).collect();
    let titles = db.pair_titles(&albums).await?;
    Ok(albums.iter().find_map(|pair| titles.get(pair).cloned()))
}

/// What a cover's URL gives away.
#[derive(Clone, Debug, PartialEq)]
enum Reveals {
    /// Nothing that isn't public anyway.
    Nothing,
    /// The YouTube video or playlist it's the thumbnail of.
    Source(Pair),
    /// A YouTube thumbnail of something it can't tell: never shown.
    Unknown,
}

type Pair = (String, String);

/// What a cover's URL gives away: a YouTube thumbnail names its video or
/// playlist, which may be unlisted or private. Anything else is public.
fn cover_reveals(url: &str) -> Reveals {
    let Some((host, path)) = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return Reveals::Unknown;
    };
    if host != "ytimg.com" && !host.ends_with(".ytimg.com") {
        return Reveals::Nothing;
    }
    let mut segments = path.split('/');
    let kind = match segments.next() {
        Some("vi" | "vi_webp") => YouTubeKind::Video,
        Some("s_p") => YouTubeKind::Playlist,
        _ => return Reveals::Unknown,
    };
    match segments.next().and_then(youtube_id) {
        Some(id) => Reveals::Source(("youtube".into(), kind.identifier(id))),
        None => Reveals::Unknown,
    }
}

/// Whether a cover may be shown (`cover_reveals`).
pub async fn cover_shareable(db: &MusicDb, url: &str) -> bool {
    match cover_reveals(url) {
        Reveals::Nothing => true,
        Reveals::Source(pair) => check_shareable(db, &pair).await,
        Reveals::Unknown => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn playing(position_ms: u64) -> Value {
        json!({
            "devices": [{ "id": "d", "name": "Firefox" }],
            "current": { "entry_id": 7, "title": "LETTER☆彡" },
            "artist": "Shirakami Fubuki",
            "mounted": {
                "provider": "youtube",
                "identifier": "https://youtu.be/abc",
                "artist": "Fubuki Ch.",
            },
            "playing": true,
            "position_ms": position_ms,
            "duration_ms": 200_000,
        })
    }

    fn paused() -> Value {
        let mut s = playing(30_000);
        s["playing"] = json!(false);
        s
    }

    const COVER: &str = "https://i.ytimg.com/vi/abc/mqdefault.jpg";

    #[test]
    fn a_playing_snapshot_becomes_a_listening_activity() {
        let p = Presence::from_snapshot(&playing(1_500), 10_000).unwrap();
        assert_eq!(p.started_ms, Some(8_500));
        let extras = Extras {
            cover: Some(COVER.into()),
            album: Some("Fubuki's Album".into()),
        };
        assert_eq!(
            p.activity(&extras),
            json!({
                "type": 2,
                "status_display_type": 2,
                "details": "LETTER☆彡",
                "details_url": "https://youtu.be/abc",
                "state": "Shirakami Fubuki",
                "timestamps": { "start": 8_500, "end": 208_500 },
                "assets": {
                    "large_image": COVER,
                    "large_text": "Fubuki's Album",
                    "large_url": "https://youtu.be/abc",
                    "small_image": provider_icon("youtube").unwrap(),
                    "small_text": "YouTube",
                },
            })
        );
    }

    #[test]
    fn a_paused_track_shows_a_pause_sign_and_no_progress() {
        let p = Presence::from_snapshot(&paused(), 10_000).unwrap();
        assert_eq!(p.started_ms, None);
        let activity = p.activity(&Extras::default());
        assert_eq!(activity.get("timestamps"), None);
        assert_eq!(
            activity["assets"],
            json!({ "small_image": PAUSED_ICON, "small_text": "Paused" })
        );
        // Resuming is a change; a paused card at a later time isn't.
        assert!(p.same_as(&Presence::from_snapshot(&paused(), 99_000).unwrap()));
        assert!(!p.same_as(&Presence::from_snapshot(&playing(30_000), 10_000).unwrap()));
    }

    #[test]
    fn nothing_to_resume_shows_nothing() {
        let mut closed = paused();
        closed["devices"] = json!([]);
        assert_eq!(Presence::from_snapshot(&closed, 0), None);
        assert_eq!(
            Presence::from_snapshot(&json!({ "current": null, "playing": true }), 0),
            None
        );
    }

    #[test]
    fn an_unmounted_track_shows_its_title_alone() {
        let p = Presence::from_snapshot(
            &json!({
                "current": { "entry_id": 7, "title": "x" },
                "mounted": null,
                "playing": true,
                "position_ms": 0,
                "duration_ms": null,
            }),
            5,
        )
        .unwrap();
        assert_eq!(
            p.activity(&Extras::default()),
            json!({
                "type": 2,
                "status_display_type": 2,
                "details": "x\u{200b}",
                "timestamps": { "start": 5 },
            })
        );
    }

    #[test]
    fn timing_jitter_is_the_same_presence_but_a_seek_is_not() {
        let a = Presence::from_snapshot(&playing(10_000), 100_000).unwrap();
        let jitter = Presence::from_snapshot(&playing(10_000), 101_000).unwrap();
        let seek = Presence::from_snapshot(&playing(60_000), 100_000).unwrap();
        assert!(a.same_as(&jitter));
        assert!(!a.same_as(&seek));
    }

    #[test]
    fn a_youtube_thumbnail_gives_away_its_video() {
        let source = |id: &str| Reveals::Source(("youtube".into(), id.into()));
        assert_eq!(
            cover_reveals("https://i.ytimg.com/vi/cZ12Tjci0LA/mqdefault.jpg"),
            source("https://youtu.be/cZ12Tjci0LA")
        );
        assert_eq!(
            cover_reveals("https://i9.ytimg.com/s_p/OLAK5uy_k0LMy/sddefault.jpg?sqp=x"),
            source("https://www.youtube.com/playlist?list=OLAK5uy_k0LMy")
        );
        assert_eq!(
            cover_reveals("https://i.ytimg.com/an_webp/x/y.webp"),
            Reveals::Unknown
        );
        assert_eq!(
            cover_reveals("https://i.ytimg.com/vi/a&b/y.jpg"),
            Reveals::Unknown
        );
        assert_eq!(
            cover_reveals("https://i.scdn.co/image/ab67"),
            Reveals::Nothing
        );
        assert_eq!(
            cover_reveals("https://nicovideo.cdn.nimg.jp/thumbnails/15251289/15251289"),
            Reveals::Nothing
        );
        assert_eq!(
            cover_reveals("https://evilytimg.com/vi/x/y.jpg"),
            Reveals::Nothing
        );
    }

    #[test]
    fn long_text_is_cut_to_discords_limit() {
        let long = "あ".repeat(200);
        let cut = field(&long);
        assert_eq!(cut.chars().count(), 128);
        assert!(cut.ends_with('…'));
        assert_eq!(field(&"a".repeat(128)), "a".repeat(128));
    }
}
