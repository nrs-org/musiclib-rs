//! The copy loaded from files, the provider over it, and what the credits
//! show when other sources say more.

use std::{io::Write as _, sync::Arc};

use super::{
    Mirror, Provider, link, load, matching,
    mirror::{Matched, Person},
    pair_url,
};
use crate::{
    musicdb::{AnimeSongKind, MusicDb},
    player::entries::{entry_anime, entry_role_credits},
    providers::{
        FetchProvider,
        types::{EntryFetchOptionsPool, EntrySpecificData, EntryType, TextCredit},
    },
};

const API_ROWS: &str = r#"{"url": "x", "response": [{
  "annId": 7809, "annSongId": 8845, "amqSongId": 18224,
  "animeENName": "Clannad", "animeJPName": "Clannad", "animeVintage": "Fall 2007",
  "linked_ids": {"myanimelist": 2167, "anidb": 5101, "anilist": 2167, "kitsu": 1962},
  "animeType": "TV", "songType": "Ending 1", "songName": "Dango Daikazoku",
  "songArtist": "Chata", "songCategory": "Standard", "songLength": 87.0, "isDub": false,
  "artists": [{"id": 1, "names": ["Chata"]}],
  "composers": [{"id": 2, "names": ["Jun Maeda"]}],
  "arrangers": [{"id": 3, "names": ["Takumaru"]}]
}, {"annId": 1, "annSongId": -1, "songType": "Opening 1", "songName": "x"}]}"#;

fn published_copy() -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().unwrap();
    rusqlite::Connection::open(file.path())
        .unwrap()
        .execute_batch(
            "CREATE TABLE animes (ann_id INTEGER, anime_en_name, anime_jp_name, anime_season, anime_type);
             CREATE TABLE songs (id INTEGER, ann_song_id, ann_id, song_type, song_number, song_name,
                                 song_artist, song_category);
             CREATE TABLE link_artist_name (inserted_order INTEGER, artist_id, name);
             CREATE TABLE link_song_artist (song_id, artist_id, artist_line_up_id, role_type);
             INSERT INTO animes VALUES (7809, 'Clannad', NULL, 'Fall 2007', 'TV');
             INSERT INTO songs VALUES (1, 8845, 7809, 2, 1, 'Dango', 'Chata', 'Standard');
             INSERT INTO link_artist_name VALUES (1, 10, 'Chata'), (2, 11, 'Jun Maeda');
             INSERT INTO link_song_artist VALUES (1, 10, 0, 'vocalist'), (1, 11, 0, 'composer');",
        )
        .unwrap();
    file
}

#[test]
fn an_older_copy_never_replaces_newer_rows() {
    let mirror = Mirror::in_memory().unwrap();
    let old = load::read(published_copy().path()).unwrap();
    assert_eq!(old[0].kind, AnimeSongKind::Ending);
    assert_eq!(
        old[0].composers,
        [Person {
            names: vec!["Jun Maeda".into()]
        }]
    );
    assert_eq!(old[0].ids.ann, Some(7809));
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(API_ROWS.as_bytes()).unwrap();
    let new = load::read(file.path()).unwrap();
    assert_eq!(new.len(), 1, "a row without a usable id is skipped");
    assert_eq!(new[0].ids.mal, Some(2167));

    assert_eq!(mirror.store(&new, "2026-12-27").unwrap(), 1);
    assert_eq!(mirror.store(&old, "2023-05-01").unwrap(), 0);
    assert_eq!(mirror.song(8845).unwrap().unwrap().name, "Dango Daikazoku");
}

async fn track(db: &MusicDb, pair: (&str, &str), credits: Vec<TextCredit>) -> i64 {
    let id = db.insert_entry(Some(EntryType::Track)).await.unwrap();
    db.upsert_pair(
        pair.0,
        pair.1,
        id,
        None,
        &EntrySpecificData::Track {
            duration_ms: vec![250_000],
            positions: Default::default(),
            songs: vec![],
            credits,
        },
        None,
    )
    .await
    .unwrap();
    id
}

fn plan_for(anchor: (&str, &str)) -> matching::Plan {
    let library = matching::Library {
        pairs: vec![matching::LibPair {
            source: anchor.0.into(),
            identifier: anchor.1.into(),
            entry: 1,
            titles: vec!["Dango Daikazoku".into()],
            durations: vec![250.0],
            billed: vec![matching::Billed {
                artist: 9,
                credited: Some("Chata".into()),
                ..Default::default()
            }],
            on_live_release: false,
        }],
        ..Default::default()
    };
    matching::plan(&library, &load::read_json(API_ROWS.as_bytes()).unwrap())
}

async fn roles(db: &MusicDb, entry: i64) -> Vec<(String, String, Vec<String>)> {
    entry_role_credits(db, entry)
        .await
        .unwrap()
        .into_iter()
        .map(|c| (c.role, c.name, c.sources))
        .collect()
}

#[tokio::test]
async fn its_credits_show_only_for_roles_nothing_else_states() {
    let db = MusicDb::new("sqlite::memory:").await.unwrap();
    let entry = track(&db, ("youtube", "v"), vec![]).await;
    let plan = plan_for(("youtube", "v"));
    db.apply_anisong(&plan.pairs).await.unwrap();
    assert_eq!(
        roles(&db, entry).await,
        [
            (
                "composer".into(),
                "Jun Maeda".into(),
                vec!["anisongdb".to_string()]
            ),
            (
                "arranger".into(),
                "Takumaru".into(),
                vec!["anisongdb".to_string()]
            ),
        ]
    );
    let anime = entry_anime(&db, entry).await.unwrap();
    assert_eq!(anime[0].ids.mal, Some(2167));
    assert_eq!(anime[0].kind, AnimeSongKind::Ending);

    // A source that states a composer is believed; the arranger stays ours.
    let other = TextCredit {
        role: "Composer".into(),
        name: "麻枝准".into(),
    };
    db.upsert_pair(
        "youtube",
        "v",
        entry,
        None,
        &EntrySpecificData::Track {
            duration_ms: vec![250_000],
            positions: Default::default(),
            songs: vec![],
            credits: vec![other],
        },
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        roles(&db, entry).await,
        [
            (
                "composer".into(),
                "麻枝准".into(),
                vec!["youtube".to_string()]
            ),
            (
                "arranger".into(),
                "Takumaru".into(),
                vec!["anisongdb".to_string()]
            ),
        ]
    );
}

#[tokio::test]
async fn a_refetch_restates_the_link_to_the_library_source() {
    let mirror = Arc::new(Mirror::in_memory().unwrap());
    mirror
        .store(&load::read_json(API_ROWS.as_bytes()).unwrap(), "2026-12-27")
        .unwrap();
    mirror
        .set_matched(&[Matched {
            pair: 8845,
            ann_song_id: 8845,
            source: "youtube".into(),
            identifier: "v".into(),
        }])
        .unwrap();
    let found = Arc::new(Provider::new(mirror))
        .fetch_entry(
            "anisongdb",
            &pair_url(8845),
            Arc::new(EntryFetchOptionsPool::default()),
            EntryFetchOptionsPool::DEFAULT_ID,
        )
        .await
        .unwrap();
    assert_eq!(found.sources.0["youtube"].len(), 1);
    assert!(found.aliases.is_empty() && found.children.is_empty());
    let EntrySpecificData::Track { credits, .. } = found.specific_data else {
        panic!("a track");
    };
    assert_eq!(credits.len(), 2);
}

#[tokio::test]
async fn the_library_is_read_as_matching_needs_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lib.db");
    let db = MusicDb::new(&format!("sqlite://{}?mode=rwc", path.display()))
        .await
        .unwrap();
    let entry = track(&db, ("youtube", "v"), vec![]).await;
    db.apply_anisong(&plan_for(("youtube", "v")).pairs)
        .await
        .unwrap();
    let library = link::read(&link::open(&path).unwrap()).unwrap();
    assert_eq!(library.pairs.len(), 1, "what it attached is not read back");
    assert_eq!(library.pairs[0].entry, entry);
    assert_eq!(library.pairs[0].durations, [250.0]);
}
