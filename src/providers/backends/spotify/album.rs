use std::{collections::HashSet, future::Future, sync::Arc};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::providers::{
    backends::spotify::{
        SOURCE,
        canonicalize::{album_url, artist_url, match_album_url, match_track_url, track_url},
        client::SpotifyClient,
        track::TrackResponse,
        types::{
            EXTERNAL_TYPE_ARTIST, EXTERNAL_TYPE_TRACK, Image, Paging, SimpleArtist, pick_image,
        },
    },
    std_values::StandardRoleNames,
    types::{
        Alias, CachedChildSource, ChildPage, ChildRef, CompiledChildMatcher,
        CompiledEntryDataMatcher, CompiledMatcherExpr, Contribution, EntityResult,
        EntrySpecificData, EntryType, Error, PageFetcher, PaginatedChildSource, TrackPosition,
        Tribool, default_eval_leaf, static_eval_expr,
    },
};

// --- API response types ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AlbumResponse {
    pub id: String,
    pub name: String,
    pub album_type: Option<String>,
    pub release_date: Option<String>,
    pub release_date_precision: Option<String>,
    pub total_tracks: u32,
    pub artists: Vec<SimpleArtist>,
    pub tracks: Paging<SimplifiedTrack>,
    #[serde(default)]
    pub external_ids: AlbumExternalIds,
    #[serde(default)]
    pub images: Vec<Image>,
    #[serde(flatten)]
    pub extra: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimplifiedTrack {
    pub id: String,
    pub name: String,
    pub duration_ms: i64,
    pub track_number: i32,
    pub disc_number: i32,
    pub artists: Vec<SimpleArtist>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AlbumExternalIds {
    pub upc: Option<String>,
    pub isrc: Option<String>,
    pub ean: Option<String>,
}

// --- Helpers ---

pub(crate) fn parse_release_date(date_str: &str, precision: Option<&str>) -> Option<String> {
    Some(match precision {
        Some("year") | None if date_str.len() == 4 => format!("{date_str}-XX-XX XX:XX:XX"),
        Some("month") | None if date_str.len() == 7 => format!("{date_str}-XX XX:XX:XX"),
        _ if date_str.len() == 10 => format!("{date_str} XX:XX:XX"),
        _ => return None,
    })
}

/// The artists an album or track is credited to, in order.
pub(crate) fn listed_artist_refs(artists: &[SimpleArtist]) -> Vec<ChildRef> {
    artists
        .iter()
        .enumerate()
        .map(|(i, a)| ChildRef {
            entry_type: EntryType::Artist,
            external_type: EXTERNAL_TYPE_ARTIST.into(),
            sources: [(SOURCE.into(), HashSet::from([artist_url(&a.id)]))].into(),
            name: Some(a.name.clone()),
            contributions: vec![Contribution {
                role: StandardRoleNames::LISTED_ARTIST.into(),
                main_artist: true,
                source: SOURCE.into(),
                extra: serde_json::json!({ "index": i }),
            }],
            ..Default::default()
        })
        .collect()
}

fn simplified_track_to_child_ref(track: &SimplifiedTrack) -> ChildRef {
    ChildRef {
        image: None,
        entry_type: EntryType::Track,
        external_type: EXTERNAL_TYPE_TRACK.into(),
        sources: [(SOURCE.into(), HashSet::from([track_url(&track.id)]))].into(),
        name: Some(track.name.clone()),
        duration_ms: Some(track.duration_ms),
        appears_on: false,
        position: Some(TrackPosition {
            disc_no: if track.disc_number > 1 {
                Some(track.disc_number)
            } else {
                None
            },
            track_no: track.track_number,
            synthetic: false,
        }),
        contributions: vec![],
        credits: listed_artist_refs(&track.artists),
        original_relation_kind: None,
        identity_unknown: false,
    }
}

/// A listing's tracks are simplified and carry no ISRC. Reads each one's
/// full object and states its code. The concurrent single-track GETs are
/// merged by the HTTP layer into `tracks?ids=` calls of up to 50, also across
/// albums fetched at the same time. A failed lookup is logged and the track is
/// left without a code, marked so the codes stored for it earlier are kept.
pub(crate) async fn add_isrcs(client: &SpotifyClient, tracks: &mut [ChildRef]) {
    let lookups = tracks.iter().map(|track| async move {
        let url = track.sources.get(SOURCE)?.iter().next()?;
        let id = match_track_url(url)?;
        Some(
            client
                .get::<TrackResponse, _, _, Error, _>(&format!("tracks/{id}"), &[], |t| {
                    let isrc = t.external_ids.isrc.clone();
                    async move { Ok(isrc) }
                })
                .await,
        )
    });
    let found = futures::future::join_all(lookups).await;
    let mut failed = 0;
    let mut first_error = None;
    for (track, result) in tracks.iter_mut().zip(found) {
        match result {
            Some(Ok(Some(isrc))) => track.add_isrc(&isrc),
            Some(Ok(None)) | None => {}
            Some(Err(e)) => {
                failed += 1;
                track.identity_unknown = true;
                first_error.get_or_insert(e);
            }
        }
    }
    if let Some(e) = first_error {
        tracing::warn!(
            "spotify: ISRC lookup failed for {failed} of {} listed track(s), stored without codes: {e}",
            tracks.len()
        );
    }
}

pub(crate) const ALBUM_TRACKS_LIMIT: u32 = 50;

// --- Page fetcher ---

struct AlbumTracksPageFetcher {
    client: SpotifyClient,
    album_id: String,
}

#[async_trait::async_trait]
impl PageFetcher for AlbumTracksPageFetcher {
    async fn fetch_page(&mut self, page_token: Option<&str>) -> Result<ChildPage, Error> {
        let offset: u32 = page_token.and_then(|t| t.parse().ok()).unwrap_or(0);
        let limit_str = ALBUM_TRACKS_LIMIT.to_string();
        let offset_str = offset.to_string();

        let response = self
            .client
            .get::<Paging<SimplifiedTrack>, _, _, Error, _>(
                &format!("albums/{}/tracks", self.album_id),
                &[
                    ("limit", limit_str.as_str()),
                    ("offset", offset_str.as_str()),
                ],
                |r| {
                    let r = r.clone();
                    async move { Ok(r) }
                },
            )
            .await?;

        let fetched = response.items.len() as u32;
        let next_offset = offset + fetched;
        let next_page_token = if next_offset < response.total {
            Some(next_offset.to_string())
        } else {
            None
        };

        let mut children: Vec<ChildRef> = response
            .items
            .iter()
            .map(simplified_track_to_child_ref)
            .collect();
        add_isrcs(&self.client, &mut children).await;

        Ok(ChildPage {
            children,
            next_page_token,
        })
    }
}

// --- Static eval helpers ---

fn track_eval(expr: &CompiledMatcherExpr) -> Tribool {
    static_eval_expr(expr, &|matcher| match matcher {
        CompiledChildMatcher::EntryData(CompiledEntryDataMatcher::EntryType(t)) => {
            (*t == EntryType::Track).into()
        }
        CompiledChildMatcher::EntryData(CompiledEntryDataMatcher::ExternalType(t)) => {
            (t == EXTERNAL_TYPE_TRACK).into()
        }
        _ => default_eval_leaf(matcher),
    })
}

// --- Public API ---

pub async fn get_album_raw<T, F, R, E, FR>(
    client: &SpotifyClient,
    url: &str,
    callback: F,
) -> Result<R, E>
where
    T: std::any::Any + Serialize + DeserializeOwned + Send + Sync + Clone + 'static,
    F: FnOnce(&T, &str) -> FR,
    E: From<Error> + Send + 'static,
    FR: Future<Output = Result<R, E>> + Send + 'static,
{
    let id = match_album_url(url).expect("Invalid Spotify album URL");
    client
        .get::<T, _, _, _, _>(&format!("albums/{id}"), &[], |value| callback(value, id))
        .await
}

pub async fn get_album(client: &SpotifyClient, url: &str) -> Result<EntityResult<()>, Error> {
    let (mut album, inline_tracks) =
        get_album_raw::<AlbumResponse, _, _, Error, _>(client, url, |a, id| {
            let canonical = album_url(id);

            let release_date = a
                .release_date
                .as_deref()
                .and_then(|d| parse_release_date(d, a.release_date_precision.as_deref()));

            let artist_refs = listed_artist_refs(&a.artists);

            // Use inline tracks if they cover the full album; otherwise paginate from offset 0.
            let inline_count = a.tracks.items.len() as u32;
            let mut children: Vec<Arc<CachedChildSource<()>>> =
                vec![Arc::new(CachedChildSource::from_children(artist_refs))];
            let mut inline_tracks = None;
            if inline_count >= a.tracks.total {
                // Added as the last child once their ISRCs are read.
                inline_tracks = Some(
                    a.tracks
                        .items
                        .iter()
                        .map(simplified_track_to_child_ref)
                        .collect::<Vec<ChildRef>>(),
                );
            } else {
                let paginator = PaginatedChildSource::new(Box::new(AlbumTracksPageFetcher {
                    client: client.clone(),
                    album_id: id.to_string(),
                }))
                .with_static_eval(track_eval);
                children.push(Arc::new(CachedChildSource::new(Box::new(paginator))));
            }

            let mut sources: crate::providers::types::ExternalSources =
                [(SOURCE.into(), HashSet::from([canonical]))].into();
            if let Some(upc) = &a.external_ids.upc {
                sources
                    .0
                    .entry("upc".into())
                    .or_default()
                    .insert(upc.clone());
            }

            let result: Result<EntityResult<()>, Error> = Ok(EntityResult {
                privacy: None,
                image: pick_image(&a.images),
                release_date,
                sources,
                extra: a.extra.clone(),
                specific_data: EntrySpecificData::Release {
                    release_type: a.album_type.clone(),
                    num_discs: None,
                    num_tracks: Some(a.total_tracks as i32),
                },
                children,
                aliases: vec![Alias {
                    name: a.name.clone(),
                    source: SOURCE.into(),
                    primary: true,
                    ..Default::default()
                }],
            });
            async move { result.map(|r| (r, inline_tracks)) }
        })
        .await?;
    if let Some(mut tracks) = inline_tracks {
        add_isrcs(client, &mut tracks).await;
        album
            .children
            .push(Arc::new(CachedChildSource::from_children(tracks)));
    }
    Ok(album)
}

#[cfg(test)]
mod tests {
    use crate::providers::types::child_next;
    use std::sync::Arc;

    use http::Method;

    use crate::{
        providers::{
            backends::spotify::{
                SOURCE,
                album::{AlbumResponse, get_album},
                canonicalize::album_url,
                client::SpotifyClient,
                types::{EXTERNAL_TYPE_ARTIST, EXTERNAL_TYPE_TRACK},
            },
            types::{ChildSource, EntrySpecificData, EntryType},
        },
        test_utils::MockHttpClient,
    };

    fn album_api_url(id: &str) -> String {
        SpotifyClient::build_url(&format!("albums/{id}"), &[])
    }

    #[tokio::test]
    async fn test_get_album() -> anyhow::Result<()> {
        let id = "0LCmjkgN0CqcPtLuNHUBma";
        let mut http_client = MockHttpClient::new();
        http_client.add_route_json::<AlbumResponse>(
            Method::GET,
            &album_api_url(id),
            include_str!("./album_hop_step_sheep.json"),
        );

        let client = SpotifyClient::new_with_token(Arc::new(http_client), "test_token");
        let album = get_album(&client, &album_url(id)).await?;

        // Title and release metadata
        assert_eq!(album.aliases.len(), 1);
        assert_eq!(album.aliases[0].name, "Hop Step Sheep");
        assert_eq!(
            album.image.as_ref().map(|i| i.url.as_str()),
            Some("https://i.scdn.co/image/ab67616d00001e028e57b5670089512e1e4c2da5")
        );
        assert!(album.aliases[0].primary);
        assert!(matches!(
            album.specific_data,
            EntrySpecificData::Release {
                release_type: Some(_),
                num_tracks: Some(10),
                ..
            }
        ));

        // Release date: 2024-01-10
        assert_eq!(album.release_date.as_deref(), Some("2024-01-10 XX:XX:XX"));

        // Sources
        assert_eq!(
            album.sources.get(SOURCE).unwrap(),
            &std::collections::HashSet::from([format!("https://open.spotify.com/album/{id}")])
        );

        // children[0] = artists, children[1] = tracks
        assert_eq!(album.children.len(), 2);

        let mut artists = album.children[0].cursor();
        let (artist, _) = child_next(&mut artists).await?.expect("expected artist");
        assert_eq!(artist.entry_type, EntryType::Artist);
        assert_eq!(artist.external_type.as_ref(), EXTERNAL_TYPE_ARTIST);
        assert_eq!(artist.name.as_deref(), Some("角巻わため"));
        assert_eq!(
            artist.sources.get(SOURCE).unwrap(),
            &std::collections::HashSet::from([
                "https://open.spotify.com/artist/68609MOnEU86kVyMf26JnM".to_string()
            ])
        );

        // All 10 tracks are inline — first track is Beautiful Circle
        let mut tracks = album.children[1].cursor();
        let (track, _) = child_next(&mut tracks)
            .await?
            .expect("expected first track");
        assert_eq!(track.entry_type, EntryType::Track);
        assert_eq!(track.external_type.as_ref(), EXTERNAL_TYPE_TRACK);
        assert_eq!(track.name.as_deref(), Some("Beautiful Circle"));
        assert_eq!(track.credits.len(), 1);
        assert_eq!(track.credits[0].entry_type, EntryType::Artist);
        assert_eq!(
            track.sources.get(SOURCE).unwrap(),
            &std::collections::HashSet::from([
                "https://open.spotify.com/track/4C3klfwXqCFv61VJ4bP7oJ".to_string()
            ])
        );
        let pos = track.position.as_ref().expect("expected position");
        assert_eq!(pos.track_no, 1);
        assert_eq!(pos.disc_no, None);

        Ok(())
    }

    // --- ISRC lookups for a listing's tracks ---

    use std::{borrow::Cow, sync::Mutex};

    use async_trait::async_trait;
    use bytes::Bytes;
    use serde_json::{Value, json};

    use crate::http::{
        Activity, BodyExtractor, BodyExtractorCow, Coalescer, HttpClient, RawResponse, Request,
        Response, ResponseStatus,
    };
    use crate::providers::{backends::spotify::SpotifyBatchRule, types::ChildRef};

    fn album_id(n: usize) -> String {
        format!("alb{n:019}")
    }

    fn track_id(album: usize, i: usize) -> String {
        format!("t{album:010}x{i:010}")
    }

    fn code_of(track: &str) -> String {
        format!("CODE{}", track.to_uppercase())
    }

    /// The fixture album with `tracks` tracks and its ids replaced.
    fn album_json(n: usize, tracks: usize) -> Value {
        let mut album: Value =
            serde_json::from_str(include_str!("./album_hop_step_sheep.json")).unwrap();
        let template = album["tracks"]["items"][0].clone();
        let items: Vec<Value> = (0..tracks)
            .map(|i| {
                let mut t = template.clone();
                t["id"] = json!(track_id(n, i));
                t["track_number"] = json!(i + 1);
                t
            })
            .collect();
        album["id"] = json!(album_id(n));
        album["total_tracks"] = json!(tracks);
        album["tracks"]["items"] = json!(items);
        album["tracks"]["total"] = json!(tracks);
        album
    }

    fn full_track_json(id: &str) -> Value {
        let mut t: Value =
            serde_json::from_str(include_str!("./track_beautiful_circle.json")).unwrap();
        t["id"] = json!(id);
        t["external_ids"] = json!({ "isrc": code_of(id) });
        t
    }

    /// Spotify's side: albums of 12 tracks and the batch endpoints, recording
    /// every request that reaches it.
    struct SpotifyStub {
        calls: Mutex<Vec<String>>,
        tracks_status: ResponseStatus,
    }

    impl SpotifyStub {
        fn new(tracks_status: ResponseStatus) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(vec![]),
                tracks_status,
            })
        }

        /// The ids of every call to `endpoint` (`tracks`, `albums`), one list
        /// per call; a single-id path counts as a call of one.
        fn calls_to(&self, endpoint: &str) -> Vec<Vec<String>> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter_map(|url| {
                    let url = reqwest::Url::parse(url).unwrap();
                    let segs: Vec<&str> = url.path_segments().unwrap().collect();
                    if segs.get(1) != Some(&endpoint) || segs.len() > 3 {
                        return None;
                    }
                    Some(match segs.get(2) {
                        Some(id) => vec![id.to_string()],
                        None => url
                            .query_pairs()
                            .find(|(k, _)| k == "ids")
                            .unwrap()
                            .1
                            .split(',')
                            .map(str::to_string)
                            .collect(),
                    })
                })
                .collect()
        }
    }

    #[async_trait]
    impl HttpClient for SpotifyStub {
        async fn make_request(
            &self,
            req: Request,
            extractor: BodyExtractorCow<'static>,
        ) -> Result<Arc<Response>, crate::http::Error> {
            self.calls.lock().unwrap().push(req.url.clone());
            let url = reqwest::Url::parse(&req.url).unwrap();
            let segs: Vec<&str> = url.path_segments().unwrap().collect();
            let ids: Vec<String> = url
                .query_pairs()
                .find(|(k, _)| k == "ids")
                .map(|(_, v)| v.split(',').map(str::to_string).collect())
                .unwrap_or_default();
            let album_of = |id: &str| id[3..].parse::<usize>().unwrap();
            let (status, body) = match segs.as_slice() {
                ["v1", "albums", id] => (ResponseStatus::OK, album_json(album_of(id), 12)),
                ["v1", "albums"] => (
                    ResponseStatus::OK,
                    json!({ "albums": ids.iter().map(|id| album_json(album_of(id), 12)).collect::<Vec<_>>() }),
                ),
                ["v1", "tracks"] if self.tracks_status != ResponseStatus::OK => {
                    (self.tracks_status, json!({ "error": { "status": 429 } }))
                }
                ["v1", "tracks"] => (
                    ResponseStatus::OK,
                    json!({ "tracks": ids.iter().map(|id| full_track_json(id)).collect::<Vec<_>>() }),
                ),
                other => panic!("unexpected request {other:?}"),
            };
            let headers = [(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/json"),
            )];
            let response = extractor
                .extract_response(RawResponse {
                    status,
                    headers: Cow::Borrowed(&headers),
                    body: reqwest::Body::from(Bytes::from(body.to_string())),
                })
                .await?;
            Ok(Arc::new(response))
        }
    }

    /// A client over `stub` with the app's batching for tracks and albums.
    fn batching_client(stub: &Arc<SpotifyStub>) -> SpotifyClient {
        let activity = Activity::new();
        let coalescer = Coalescer::new(
            stub.clone(),
            vec![SpotifyBatchRule::tracks(), SpotifyBatchRule::albums()],
            activity.clone(),
            None,
        );
        SpotifyClient::new_with_token(activity.layer(coalescer), "test_token")
    }

    async fn listed_tracks(
        album: &crate::providers::types::EntityResult<()>,
    ) -> anyhow::Result<Vec<ChildRef>> {
        let mut cursor = album.children[1].cursor();
        let mut out = vec![];
        while let Some((track, _)) = child_next(&mut cursor).await? {
            out.push(track);
        }
        Ok(out)
    }

    /// A 12-track album costs one more request for all its codes, not 12.
    #[tokio::test]
    async fn album_tracks_carry_isrcs_from_one_batched_request() -> anyhow::Result<()> {
        let stub = SpotifyStub::new(ResponseStatus::OK);
        let client = batching_client(&stub);
        let album = get_album(&client, &album_url(&album_id(1))).await?;

        let tracks = listed_tracks(&album).await?;
        assert_eq!(tracks.len(), 12);
        for (i, track) in tracks.iter().enumerate() {
            assert_eq!(
                track.sources.get("isrc"),
                Some(&std::collections::HashSet::from([code_of(&track_id(1, i))]))
            );
            assert_eq!(track.sources.get(SOURCE).unwrap().len(), 1);
            assert!(!track.identity_unknown);
        }
        let batches = stub.calls_to("tracks");
        assert_eq!(batches.len(), 1, "{batches:?}");
        assert_eq!(batches[0].len(), 12);
        Ok(())
    }

    /// An artist's albums fetched together share their track batches: 20
    /// albums of 12 tracks are one albums call and 240 ids in batches of 50.
    #[tokio::test]
    async fn albums_fetched_together_share_isrc_batches() -> anyhow::Result<()> {
        let stub = SpotifyStub::new(ResponseStatus::OK);
        let client = batching_client(&stub);
        let fetches = (0..20).map(|n| {
            let client = &client;
            async move { get_album(client, &album_url(&album_id(n))).await }
        });
        let albums = futures::future::try_join_all(fetches).await?;
        for album in &albums {
            assert!(
                listed_tracks(album)
                    .await?
                    .iter()
                    .all(|t| t.sources.get("isrc").is_some())
            );
        }
        assert_eq!(stub.calls_to("albums").len(), 1);
        let mut sizes: Vec<usize> = stub.calls_to("tracks").iter().map(Vec::len).collect();
        sizes.sort();
        assert_eq!(sizes, vec![40, 50, 50, 50, 50]);
        Ok(())
    }

    /// A rate-limited ISRC request doesn't fail the album: its tracks are
    /// listed without codes, marked so earlier codes stay stored.
    #[tokio::test]
    async fn failed_isrc_request_lists_tracks_without_codes() -> anyhow::Result<()> {
        let stub = SpotifyStub::new(ResponseStatus::TOO_MANY_REQUESTS);
        let client = batching_client(&stub);
        let album = get_album(&client, &album_url(&album_id(1))).await?;
        let tracks = listed_tracks(&album).await?;
        assert_eq!(tracks.len(), 12);
        assert!(tracks.iter().all(|t| t.sources.get("isrc").is_none()));
        assert!(tracks.iter().all(|t| t.identity_unknown));
        Ok(())
    }
}
