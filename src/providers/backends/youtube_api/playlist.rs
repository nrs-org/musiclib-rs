use std::{collections::HashSet, sync::Arc};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::future::Future;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::providers::{
    backends::{
        ExtraJSON,
        youtube_api::{
            SOURCE,
            canonicalize::{match_playlist_url, playlist_url, video_url},
            client::YoutubeClient,
            types::EXTERNAL_TYPE_VIDEO,
            video::uploader_ref,
        },
    },
    listing::{ListingKey, ListingOrder, listing_source},
    types::{
        Alias, CachedChildSource, ChildPage, ChildRef, CompiledChildMatcher,
        CompiledEntryDataMatcher, EntityResult, EntrySpecificData, EntryType, Error, PageFetcher,
        PaginatedChildSource, TrackPosition, default_eval_leaf, static_eval_expr,
    },
};

/// Listing kind of a playlist's items (`providers::listing`).
pub(crate) const PLAYLIST_ITEMS_KIND: &str = "youtube:playlist_items";

/// A YouTube Music album or single (`OLAK5uy_…`): a tracklist, which doesn't
/// grow, so it stays on the per-page HTTP cache like other tracklists rather
/// than being refetched by every `--refresh`.
fn is_album_playlist(id: &str) -> bool {
    id.starts_with("OLAK5uy_")
}

/// A playlist's title without the `Album - ` (or `EP - `, `Single - `)
/// YouTube Music puts before an album playlist's name.
pub(crate) fn playlist_title<'a>(id: &str, raw: &'a str) -> &'a str {
    if !is_album_playlist(id) {
        return raw;
    }
    ["Album - ", "EP - ", "Single - "]
        .iter()
        .find_map(|prefix| raw.strip_prefix(prefix))
        .filter(|rest| !rest.trim().is_empty())
        .unwrap_or(raw)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlaylistListResponse {
    items: Vec<Playlist>,
    #[serde(flatten)]
    extra: ExtraJSON,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Playlist {
    snippet: PlaylistSnippet,
    #[serde(flatten)]
    extra: ExtraJSON,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlaylistSnippet {
    title: String,
    #[serde(rename = "publishedAt")]
    published_at: String,
    #[serde(flatten)]
    extra: ExtraJSON,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlaylistItemsResponse {
    items: Vec<PlaylistItem>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
    #[serde(flatten)]
    extra: ExtraJSON,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlaylistItem {
    snippet: PlaylistItemSnippet,
    #[serde(flatten)]
    extra: ExtraJSON,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlaylistItemSnippet {
    title: Option<String>,
    #[serde(rename = "resourceId")]
    resource_id: PlaylistItemResourceId,
    #[serde(flatten)]
    extra: ExtraJSON,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlaylistItemResourceId {
    #[serde(rename = "videoId")]
    video_id: Option<String>,
    #[serde(flatten)]
    extra: ExtraJSON,
}

const PARTS: &str = "snippet";
const PLAYLIST_ITEM_PARTS: &str = "snippet";
const PLAYLIST_ITEMS_MAX_RESULTS: &str = "50";

pub async fn get_playlist_raw<T, F, R, E, FR>(
    client: &YoutubeClient,
    url: &str,
    callback: F,
) -> Result<R, E>
where
    T: std::any::Any + Serialize + DeserializeOwned + Send + Sync + Clone + 'static,
    F: FnOnce(&T, &str) -> FR,
    E: From<Error> + Send + 'static,
    FR: Future<Output = Result<R, E>> + Send + 'static,
{
    let id = match_playlist_url(url).expect("Invalid YouTube playlist URL");
    client
        .get::<T, _, _, _, _>("playlists", &[("part", PARTS), ("id", id)], |value| {
            callback(value, id)
        })
        .await
}

pub async fn get_playlist_items_raw<T, F, R, E, FR>(
    client: &YoutubeClient,
    url: &str,
    callback: F,
) -> Result<R, E>
where
    T: std::any::Any + Serialize + DeserializeOwned + Send + Sync + Clone + 'static,
    F: FnOnce(&T, &str) -> FR,
    E: From<Error> + Send + 'static,
    FR: Future<Output = Result<R, E>> + Send + 'static,
{
    let id = match_playlist_url(url).expect("Invalid YouTube playlist URL");
    client
        .get::<T, _, _, _, _>(
            "playlistItems",
            &[
                ("part", PLAYLIST_ITEM_PARTS),
                ("playlistId", id),
                ("maxResults", PLAYLIST_ITEMS_MAX_RESULTS),
            ],
            |value| callback(value, id),
        )
        .await
}

/// Where an album playlist's item sits on the album. YouTube makes these
/// playlists in track order, and `position` (0-based) counts items that are
/// deleted or private too, so a missing video shifts nothing. An album of
/// several discs is numbered straight through, as YouTube lists it.
fn album_position(playlist_id: &str, snippet: &ExtraJSON) -> Option<TrackPosition> {
    if !is_album_playlist(playlist_id) {
        return None;
    }
    let position = snippet.get("position")?.as_u64()?;
    Some(TrackPosition {
        disc_no: None,
        track_no: i32::try_from(position).ok()?.checked_add(1)?,
        synthetic: false,
    })
}

/// The query for one page of a playlist's items.
fn items_params<'a>(id: &'a str, page_token: Option<&'a str>) -> Vec<(&'a str, &'a str)> {
    let mut params = vec![
        ("part", PLAYLIST_ITEM_PARTS),
        ("playlistId", id),
        ("maxResults", PLAYLIST_ITEMS_MAX_RESULTS),
    ];
    if let Some(token) = page_token {
        params.push(("pageToken", token));
    }
    params
}

/// The URL of one page of a playlist's items, as the HTTP cache keys it.
pub fn playlist_items_url(id: &str, page_token: Option<&str>) -> String {
    YoutubeClient::build_url("playlistItems", &items_params(id, page_token))
}

/// Video URLs with their place on the album.
type AlbumPositions = Vec<(String, TrackPosition)>;

/// The videos on a stored page of an album playlist's items and their place
/// on the album, with the next page's token. For backfilling positions.
pub fn album_page_positions(
    playlist_id: &str,
    body: &[u8],
) -> Result<(AlbumPositions, Option<String>), serde_json::Error> {
    let page: PlaylistItemsResponse = serde_json::from_slice(body)?;
    let positions = page
        .items
        .iter()
        .filter_map(|item| {
            let video_id = item.snippet.resource_id.video_id.as_deref()?;
            let position = album_position(playlist_id, &item.snippet.extra)?;
            Some((video_url(video_id), position))
        })
        .collect();
    Ok((positions, page.next_page_token))
}

struct PlaylistItemsPageFetcher {
    client: YoutubeClient,
    playlist_id: String,
}

#[async_trait::async_trait]
impl PageFetcher for PlaylistItemsPageFetcher {
    async fn fetch_page(&mut self, page_token: Option<&str>) -> Result<ChildPage, Error> {
        let params = items_params(&self.playlist_id, page_token);
        let (items, next_page_token) = self
            .client
            .get::<PlaylistItemsResponse, _, _, Error, _>(
                "playlistItems",
                &params,
                move |response| {
                    let items = response.items.clone();
                    let next_page_token = response.next_page_token.clone();
                    async move { Ok((items, next_page_token)) }
                },
            )
            .await?;

        let playlist_id = &self.playlist_id;
        let children = items
            .into_iter()
            .filter_map(|item| {
                let video_id = item.snippet.resource_id.video_id?;
                // Absent for a deleted or private video.
                let extra = |key| item.snippet.extra.get(key).and_then(|v| v.as_str());
                let credits = extra("videoOwnerChannelId")
                    .zip(extra("videoOwnerChannelTitle"))
                    .map(|(id, title)| uploader_ref(id, title))
                    .into_iter()
                    .collect();
                Some(ChildRef {
                    credits,
                    entry_type: EntryType::Track,
                    sources: [(SOURCE.into(), HashSet::from([video_url(&video_id)]))].into(),
                    name: item.snippet.title.clone(),
                    external_type: EXTERNAL_TYPE_VIDEO.into(),
                    image: super::snippet_thumbnail(&item.snippet.extra),
                    position: album_position(playlist_id, &item.snippet.extra),
                    ..Default::default()
                })
            })
            .collect();

        Ok(ChildPage {
            children,
            next_page_token,
        })
    }
}

pub async fn get_playlist(client: &YoutubeClient, url: &str) -> Result<EntityResult<()>, Error> {
    let id = match_playlist_url(url).expect("Invalid YouTube playlist URL");
    let url = playlist_url(id);
    let fetcher: Box<dyn PageFetcher> = Box::new(PlaylistItemsPageFetcher {
        client: client.clone(),
        playlist_id: id.to_string(),
    });
    let children_source = if is_album_playlist(id) {
        PaginatedChildSource::new(fetcher)
    } else {
        // A playlist's order is whatever its owner made it, so a refresh
        // refetches it whole.
        listing_source(
            client.listings.as_ref(),
            ListingKey::new(PLAYLIST_ITEMS_KIND, id),
            ListingOrder::Unordered,
            fetcher,
        )
    }
    .with_static_eval(|expr| {
        static_eval_expr(expr, &|matcher| match matcher {
            CompiledChildMatcher::EntryData(CompiledEntryDataMatcher::EntryType(t)) => {
                (*t == EntryType::Track).into()
            }
            CompiledChildMatcher::EntryData(CompiledEntryDataMatcher::ExternalType(t)) => {
                (t == EXTERNAL_TYPE_VIDEO).into()
            }
            _ => default_eval_leaf(matcher),
        })
    });
    let result = get_playlist_raw::<PlaylistListResponse, _, _, Error, _>(
        client,
        url.as_str(),
        move |p, id| {
            let p = p.items.first().cloned();
            let id = id.to_string();
            async move {
                let id = id.as_str();
                let p =
                    p.ok_or_else(|| Error::NotFound(format!("YouTube playlist not found: {id}")))?;
                let url = playlist_url(id);
                let release_date = OffsetDateTime::parse(&p.snippet.published_at, &Rfc3339)
                    .ok()
                    .map(|dt| {
                        format!(
                            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                            dt.year(),
                            dt.month() as u8,
                            dt.day(),
                            dt.hour(),
                            dt.minute(),
                            dt.second(),
                        )
                    });
                Ok(EntityResult {
                    privacy: None,
                    image: super::snippet_thumbnail(&p.snippet.extra),
                    release_date,
                    sources: [(SOURCE.into(), HashSet::from([url.to_string()]))].into(),
                    extra: serde_json::to_value(&p).unwrap_or_default(),
                    specific_data: EntrySpecificData::Release {
                        release_type: Some("playlist".into()),
                        num_discs: None,
                        num_tracks: None,
                    },
                    children: vec![Arc::new(CachedChildSource::new(Box::new(children_source)))],
                    aliases: Alias::cleaned(
                        SOURCE,
                        &p.snippet.title,
                        &[playlist_title(id, &p.snippet.title)],
                        true,
                    ),
                })
            }
        },
    )
    .await?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use crate::providers::types::child_next;

    #[test]
    fn album_playlist_titles_lose_their_kind_prefix() {
        use super::playlist_title;
        let album = "OLAK5uy_k0LMyMgS9wHxzWVO1uZ4JEtqoFUEEMu3I";
        assert_eq!(
            playlist_title(album, "Album - Going My Way"),
            "Going My Way"
        );
        assert_eq!(playlist_title(album, "Single - Way 2 U"), "Way 2 U");
        assert_eq!(playlist_title(album, "Album - "), "Album - ");
        assert_eq!(playlist_title(album, "Okaerinasai"), "Okaerinasai");
        // A user's own playlist keeps whatever it is called.
        assert_eq!(
            playlist_title("PLabcdefghijk", "Album - Going My Way"),
            "Album - Going My Way"
        );
    }
    use std::{collections::HashSet, sync::Arc};

    use http::Method;

    use crate::{
        providers::{
            backends::youtube_api::{
                SOURCE,
                client::YoutubeClient,
                playlist::{
                    PARTS, PLAYLIST_ITEM_PARTS, PLAYLIST_ITEMS_MAX_RESULTS, PlaylistItemsResponse,
                    PlaylistListResponse, get_playlist,
                },
            },
            types::{ChildSource, EntrySpecificData},
        },
        test_utils::MockHttpClient,
    };

    /// Album playlists number their tracks by the API's position, which
    /// keeps its value when an item before it is hidden; other playlists
    /// have no track numbers.
    #[test]
    fn only_album_playlists_number_their_tracks() {
        use super::album_position;
        let snippet = |v: serde_json::Value| serde_json::from_value(v).unwrap();
        let album = "OLAK5uy_k0LMyMgS9wHxzWVO1uZ4JEtqoFUEEMu3I";
        let at = |id, v| album_position(id, &snippet(v)).map(|p| (p.disc_no, p.track_no));
        assert_eq!(
            at(album, serde_json::json!({"position": 0})),
            Some((None, 1))
        );
        assert_eq!(
            at(album, serde_json::json!({"position": 4})),
            Some((None, 5))
        );
        assert_eq!(at(album, serde_json::json!({})), None);
        assert_eq!(
            at("PLabcdefghijk", serde_json::json!({"position": 0})),
            None
        );
    }
    fn playlist_api_url(id: &str) -> String {
        YoutubeClient::build_url("playlists", &[("part", PARTS), ("id", id)])
    }

    fn playlist_items_api_url(id: &str) -> String {
        YoutubeClient::build_url(
            "playlistItems",
            &[
                ("part", PLAYLIST_ITEM_PARTS),
                ("playlistId", id),
                ("maxResults", PLAYLIST_ITEMS_MAX_RESULTS),
            ],
        )
    }

    #[tokio::test]
    async fn test_get_playlist_with_children() -> anyhow::Result<()> {
        let id = "PLZ34fLWik_iBK39rTWRAs_G93pnUW3K-7";
        let api_key = "doesnotmatter";

        let mut http_client = MockHttpClient::new();
        http_client.add_route_json::<PlaylistListResponse>(
            Method::GET,
            &playlist_api_url(id),
            include_str!("./playlist_watame_original_song.json"),
        );
        http_client.add_route_json::<PlaylistItemsResponse>(
            Method::GET,
            &playlist_items_api_url(id),
            include_str!("./playlist_watame_original_song_items_page1.json"),
        );

        let client = YoutubeClient::new_with_client(Arc::new(http_client), api_key.to_string())?;

        let playlist = get_playlist(
            &client,
            &format!("https://www.youtube.com/playlist?list={id}"),
        )
        .await?;

        assert_eq!(
            playlist.release_date.as_deref(),
            Some("2021-06-27 23:12:09")
        );
        assert_eq!(playlist.sources.len(), 1);
        assert_eq!(
            playlist.sources.get(SOURCE).unwrap(),
            &HashSet::from([format!("https://www.youtube.com/playlist?list={id}")])
        );
        assert!(matches!(
            playlist.specific_data,
            EntrySpecificData::Release { .. }
        ));
        let mut children_cursor = playlist.children[0].cursor();
        let mut children_vec = Vec::new();
        while let Some((child, _)) = child_next(&mut children_cursor).await? {
            children_vec.push(child);
        }
        assert_eq!(children_vec.len(), 32);
        let child = &children_vec[0];
        assert_eq!(child.entry_type, crate::providers::types::EntryType::Track);
        assert_eq!(
            child.sources.get(SOURCE).unwrap(),
            &HashSet::from(["https://youtu.be/2wClKY6mmyU".to_string()])
        );
        assert_eq!(
            child.name.as_ref().unwrap(),
            "ぼくらのなぞなぞ／角巻わため【original】"
        );

        Ok(())
    }

    /// A YouTube Music album (`OLAK5uy_…`) is a fixed tracklist: it gets no
    /// listing snapshot, so `--refresh` never refetches it. An ordinary
    /// playlist does.
    #[tokio::test]
    async fn album_playlists_get_no_snapshot() -> anyhow::Result<()> {
        use crate::providers::listing::{ListingMode, ListingStore};
        use sea_orm::{ConnectionTrait, Statement};

        let db = crate::httpcache::db::connect("sqlite::memory:".into()).await?;
        let store = Arc::new(ListingStore::new(db.clone(), ListingMode::Full).await?);
        let ordinary = "PLZ34fLWik_iBK39rTWRAs_G93pnUW3K-7";
        for id in [ordinary, "OLAK5uy_lOizyx1uJ3ZXUYLvkQV7tAodOXrN19Fwo"] {
            let mut http_client = MockHttpClient::new();
            http_client.add_route_json::<PlaylistListResponse>(
                Method::GET,
                &playlist_api_url(id),
                include_str!("./playlist_watame_original_song.json"),
            );
            http_client.add_route_json::<PlaylistItemsResponse>(
                Method::GET,
                &playlist_items_api_url(id),
                include_str!("./playlist_watame_original_song_items_page1.json"),
            );
            let mut client =
                YoutubeClient::new_with_client(Arc::new(http_client), "key".to_string())?;
            client.listings = Some(Arc::clone(&store));
            let playlist = get_playlist(
                &client,
                &format!("https://www.youtube.com/playlist?list={id}"),
            )
            .await?;
            let mut cursor = playlist.children[0].cursor();
            let mut numbers = Vec::new();
            while let Some((child, _)) = child_next(&mut cursor).await? {
                numbers.extend(child.position.map(|p| p.track_no));
            }
            let want: Vec<i32> = if id == ordinary {
                Vec::new()
            } else {
                (1..=32).collect()
            };
            assert_eq!(numbers, want);
        }

        let rows = db
            .query_all_raw(Statement::from_string(
                db.get_database_backend(),
                "SELECT key FROM listing_snapshot",
            ))
            .await?;
        let keys: Vec<String> = rows
            .iter()
            .map(|r| r.try_get("", "key"))
            .collect::<Result<_, _>>()?;
        assert_eq!(keys, [format!("youtube:playlist_items:{ordinary}")]);
        Ok(())
    }
}
