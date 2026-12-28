//! A dump and an API answer, loaded and fetched as pages.

use std::{collections::HashSet, io::Write as _, sync::Arc};

use super::{
    Mirror, Provider, Site,
    update::{self, Kind, Listing},
};
use crate::providers::{
    FetchProvider, ResolveContext,
    types::{ChildRef, EntityResult, EntryFetchOptionsPool, EntrySpecificData, child_next},
};

const SONGS: &str = include_str!("dump_songs_example.json");
const ARTISTS: &str = include_str!("dump_artists_example.json");
const API_SONGS: &str = include_str!("api_songs_example.json");

fn loaded() -> Mirror {
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut zip = zip::ZipWriter::new(file.reopen().unwrap());
    let options = zip::write::SimpleFileOptions::default();
    for (name, body) in [("Songs/0.json", SONGS), ("Artists/0.json", ARTISTS)] {
        zip.start_file(name, options).unwrap();
        // The dumps start each file with a byte order mark.
        zip.write_all("\u{feff}".as_bytes()).unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
    let mirror = Mirror::in_memory().unwrap();
    assert_eq!(
        update::load_dump(&mirror, Site::VocaDb, file.path()).unwrap(),
        (2, 4)
    );
    mirror
}

async fn fetch(mirror: Mirror, url: &str) -> (EntityResult, Vec<ChildRef>) {
    let result = Arc::new(Provider::new(Arc::new(mirror)))
        .fetch_entry(
            "vocadb",
            url,
            Arc::new(EntryFetchOptionsPool::default()),
            EntryFetchOptionsPool::DEFAULT_ID,
        )
        .await
        .unwrap();
    let mut children = Vec::new();
    for source in &result.children {
        let mut cursor = source.owned_cursor();
        while let Some((child, _)) = child_next(&mut cursor).await.unwrap() {
            children.push(child);
        }
    }
    (result, children)
}

fn urls(sources: &crate::providers::types::ExternalSources, key: &str) -> HashSet<String> {
    sources.get(key).cloned().unwrap_or_default()
}

#[tokio::test]
async fn a_song_states_its_videos_and_artists() {
    let (song, children) = fetch(loaded(), "https://vocadb.net/S/10").await;
    assert_eq!(
        urls(&song.sources, "youtube"),
        HashSet::from(["https://youtu.be/original_yt".into()])
    );
    assert_eq!(
        urls(&song.sources, "nicovideo"),
        HashSet::from(["https://www.nicovideo.jp/watch/sm100".into()])
    );
    assert_eq!(song.aliases[0].name, "原曲");
    let EntrySpecificData::Track { duration_ms, .. } = &song.specific_data else {
        panic!("a song is a track");
    };
    assert_eq!(duration_ms, &[240_000]);

    // A version of a voicebank is the voice itself, credited once.
    assert_eq!(children.len(), 2);
    assert_eq!(
        urls(&children[0].sources, "vocadb"),
        HashSet::from(["https://vocadb.net/Ar/1".into()])
    );

    let producer = &children[1];
    assert_eq!(
        urls(&producer.sources, "vocadb"),
        HashSet::from(["https://vocadb.net/Ar/2".into()])
    );
    assert_eq!(
        urls(&producer.sources, "youtube"),
        HashSet::from(["https://www.youtube.com/channel/UCaaaaaaaaaaaaaaaaaaaaaa".into()])
    );
    assert!(
        urls(&producer.sources, "nicovideo").is_empty(),
        "a disabled link"
    );
    let credit = &producer.contributions[0];
    assert_eq!(credit.role, "Default");
    assert_eq!(credit.extra["sole_producer"], true);
    assert_eq!(credit.extra["artist_type"], "Producer");
}

#[tokio::test]
async fn a_cover_inherits_writers_and_points_at_its_original() {
    let (_, children) = fetch(loaded(), "https://vocadb.net/S/11").await;
    let [singer, producer, original] = &children[..] else {
        panic!("singer, producer and original, got {}", children.len());
    };
    assert_eq!(singer.contributions[0].role, "Default");
    assert_eq!(
        singer.contributions[0].extra["credited_name"],
        "歌い手 (cover)"
    );
    // The cover states its arranger; the writers come from the original,
    // whose arranger and singer don't.
    let credit = &producer.contributions[0];
    assert_eq!(credit.role, "Arranger");
    assert_eq!(
        credit.extra["inherit"],
        serde_json::json!([
            {"role": "composer", "guessed": true},
            {"role": "lyricist", "guessed": true},
        ])
    );
    assert_eq!(credit.extra["inherited_from"], "https://vocadb.net/S/10");
    assert_eq!(original.original_relation_kind.as_deref(), Some("cover"));
    assert_eq!(
        urls(&original.sources, "youtube"),
        HashSet::from(["https://youtu.be/original_yt".into()])
    );
}

#[tokio::test]
async fn videos_and_profiles_find_their_pages() {
    let provider = Provider::new(Arc::new(loaded()));
    let resolve = async |data: EntrySpecificData, key: &'static str, url: &str| {
        let sources = [(key.into(), HashSet::from([url.to_owned()]))].into();
        provider
            .resolve_external_source(&ResolveContext {
                specific_data: &data,
                sources: &sources,
            })
            .await
            .unwrap()
    };
    let track = || EntrySpecificData::Track {
        duration_ms: vec![],
        positions: Default::default(),
        songs: vec![],
        credits: vec![],
    };
    let found = resolve(track(), "youtube", "https://youtu.be/cover_yt")
        .await
        .unwrap();
    assert_eq!(
        urls(&found, "vocadb"),
        HashSet::from(["https://vocadb.net/S/11".into()])
    );
    assert!(
        resolve(track(), "youtube", "https://youtu.be/unknown")
            .await
            .is_none()
    );
    let artist = EntrySpecificData::Artist { members: vec![] };
    let found = resolve(artist, "unknown_url", "https://x.com/producer_example")
        .await
        .unwrap();
    assert_eq!(
        urls(&found, "vocadb"),
        HashSet::from(["https://vocadb.net/Ar/2".into()])
    );
}

/// Pages of a listing whose ids run down from `newest`.
struct Countdown {
    newest: i64,
    pages: u32,
    budget: u32,
}

impl Listing for Countdown {
    fn page(
        &mut self,
        _site: Site,
        _kind: Kind,
        start: usize,
    ) -> anyhow::Result<Vec<serde_json::Value>> {
        if self.pages == self.budget {
            return Err(update::OutOfRequests.into());
        }
        self.pages += 1;
        Ok((0..100)
            .map(|i| self.newest - start as i64 - i)
            .filter(|id| *id > 0)
            .map(|id| serde_json::json!({"id": id, "songType": "Original"}))
            .collect())
    }
}

#[test]
fn a_top_up_resumes_until_it_reaches_the_dump() {
    let mirror = loaded();
    let mut listing = Countdown {
        newest: 400,
        pages: 0,
        budget: 2,
    };
    let first = update::top_up(&mirror, &mut listing, Site::VocaDb, Kind::Songs).unwrap();
    assert!(!first.complete);
    assert!(mirror.song(Site::VocaDb, 400).unwrap().is_some());
    assert!(mirror.song(Site::VocaDb, 100).unwrap().is_none());

    // Five songs are added meanwhile.
    listing.newest = 405;
    listing.budget = 100;
    let second = update::top_up(&mirror, &mut listing, Site::VocaDb, Kind::Songs).unwrap();
    assert!(second.complete);
    for id in [405, 401, 200, 101, 50, 12] {
        assert!(mirror.song(Site::VocaDb, id).unwrap().is_some(), "{id}");
    }

    // Nothing new: one page.
    let before = listing.pages;
    let third = update::top_up(&mirror, &mut listing, Site::VocaDb, Kind::Songs).unwrap();
    assert_eq!((third.pages, listing.pages - before), (0 + 1, 1));
}

#[test]
fn api_songs_keep_reprints_and_role_text() {
    let mirror = loaded();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("answer.json"),
        format!(r#"{{"url": "https://vocadb.net/api/songs?start=0", "response": {API_SONGS}}}"#),
    )
    .unwrap();
    assert_eq!(update::load_saved_answers(&mirror, dir.path()).unwrap(), 1);
    let song = mirror.song(Site::VocaDb, 12).unwrap().unwrap();
    assert_eq!(song.original, None);
    assert_eq!(song.artists[1].id, None);
    assert_eq!(song.artists[1].roles, "Composer, Lyricist");
    assert_eq!(
        mirror.artist(Site::VocaDb, 4).unwrap().unwrap().artist_type,
        "Producer"
    );
    let pages = |video: &str| {
        mirror
            .songs_of_video(&format!("https://youtu.be/{video}"))
            .unwrap()
            .len()
    };
    assert_eq!(
        (pages("new_yt"), pages("reprint_yt"), pages("other_yt")),
        (1, 1, 0)
    );
}

#[test]
fn artists_that_would_join_library_artists_are_left_out() {
    let mirror = loaded();
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library.db");
    let db = rusqlite::Connection::open(&library).unwrap();
    db.execute_batch(
        "CREATE TABLE entry (id INTEGER PRIMARY KEY, entry_type TEXT);
         CREATE TABLE entry_source (source TEXT, identifier TEXT, entry_id INTEGER);
         CREATE TABLE entry_relation (entry_a INTEGER, entry_b INTEGER, kind TEXT, enabled INTEGER);
         INSERT INTO entry VALUES (1, 'artist'), (2, 'artist');
         INSERT INTO entry_source VALUES ('unknown_url', 'https://twitter.com/Producer_Example', 1);
         INSERT INTO entry_source VALUES ('youtube', 'https://www.youtube.com/channel/UCaaaaaaaaaaaaaaaaaaaaaa', 2);",
    )
    .unwrap();
    assert_eq!(
        update::exclude_ambiguous_artists(&mirror, &library).unwrap(),
        1
    );
    assert!(
        mirror
            .artists_of_link("https://twitter.com/producer_example")
            .unwrap()
            .is_empty()
    );

    // Once the library has them as one artist, the page's links count.
    db.execute_batch("UPDATE entry_source SET entry_id = 1")
        .unwrap();
    assert_eq!(
        update::exclude_ambiguous_artists(&mirror, &library).unwrap(),
        0
    );
}

/// What `vocadb_link` does: a page stating two videos the library has as two
/// songs joins one and holds the other.
#[tokio::test]
async fn linking_the_library_joins_no_two_songs() -> anyhow::Result<()> {
    use crate::{musicdb::MusicDb, pipeline::ingest::ingest_linked, providers::types::EntryType};

    let song: super::mirror::Song = serde_json::from_value(serde_json::json!({
        "id": 7,
        "names": [{"name": "Song", "locale": "ja"}],
        "song_type": "Original",
        "original": null,
        "length": 200,
        "artists": [],
        "pvs": [
            {"service": "Youtube", "id": "aaaaaaaaaaa", "pv_type": "Original",
             "disabled": false, "length": 200},
            {"service": "Youtube", "id": "bbbbbbbbbbb", "pv_type": "Original",
             "disabled": false, "length": 200}
        ]
    }))?;
    let mirror = Mirror::in_memory()?;
    mirror.store(Site::VocaDb, &[song], &[], false)?;
    let providers: Arc<Vec<Arc<dyn FetchProvider>>> =
        Arc::new(vec![Arc::new(Provider::new(Arc::new(mirror)))]);

    let tmp = tempfile::tempdir()?;
    let db = MusicDb::new(&format!(
        "sqlite://{}?mode=rwc",
        tmp.path().join("m.db").display()
    ))
    .await?;
    let videos = ["aaaaaaaaaaa", "bbbbbbbbbbb"].map(|id| format!("https://youtu.be/{id}"));
    for url in &videos {
        let id = db.insert_entry(Some(EntryType::Track)).await?;
        let data = EntrySpecificData::Track {
            duration_ms: vec![200_000],
            positions: Default::default(),
            songs: vec![],
            credits: vec![],
        };
        db.upsert_pair("youtube", url, id, None, &data, None)
            .await?;
    }
    let entry = async |source: &str, url: &str| db.find_entry_id_by_pair(source, url).await;
    let before = [
        entry("youtube", &videos[0]).await?,
        entry("youtube", &videos[1]).await?,
    ];
    assert!(before[0].is_some() && before[0] != before[1]);

    let page = "https://vocadb.net/S/7".to_string();
    let links = videos
        .iter()
        .map(|v| {
            (
                ("youtube".to_string(), v.clone()),
                ("vocadb".to_string(), page.clone()),
            )
        })
        .collect();
    ingest_linked(
        &db,
        &providers,
        &Arc::new(EntryFetchOptionsPool::default()),
        EntryFetchOptionsPool::DEFAULT_ID,
        None,
        vec![page.clone()],
        links,
        None,
        None,
        true,
    )
    .await?;
    let after = [
        entry("youtube", &videos[0]).await?,
        entry("youtube", &videos[1]).await?,
    ];
    assert_ne!(after[0], after[1]);
    assert!(after.contains(&entry("vocadb", &page).await?));
    assert_eq!(db.held_identities().await?.len(), 1);
    Ok(())
}
