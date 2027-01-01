use super::*;
use crate::{
    http::Method,
    musicdb::CreditKey,
    player::entries::{RoleCredit, entry_role_credits},
    providers::types::{Alias, Contribution, EntrySpecificData, EntryType},
    test_utils::MockHttpClient,
};

async fn library(dir: &tempfile::TempDir) -> MusicDb {
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("m.db").display());
    MusicDb::new(&url).await.unwrap()
}

fn track() -> EntrySpecificData {
    EntrySpecificData::Track {
        duration_ms: vec![200_000],
        positions: Default::default(),
        songs: vec![],
        credits: vec![],
    }
}

async fn entry(db: &MusicDb, kind: EntryType, source: &str, pair: &str, name: &str) -> i64 {
    let id = db.insert_entry(Some(kind)).await.unwrap();
    db.upsert_pair(source, pair, id, None, &track(), None)
        .await
        .unwrap();
    db.insert_aliases_for_pair(
        source,
        pair,
        &[Alias {
            name: name.into(),
            source: source.to_owned(),
            primary: true,
            ..Default::default()
        }],
        None,
    )
    .await
    .unwrap();
    id
}

async fn video(db: &MusicDb, id: &str, title: &str) -> i64 {
    entry(db, EntryType::Track, "youtube", &video_url(id), title).await
}

async fn artist(db: &MusicDb, pair: &str, name: &str) -> i64 {
    entry(db, EntryType::Artist, "musicbrainz", pair, name).await
}

async fn contribute(db: &MusicDb, video: &str, artist: &str, role: &str) {
    db.insert_contribution(
        "youtube",
        &video_url(video),
        "musicbrainz",
        artist,
        &Contribution {
            role: role.into(),
            main_artist: false,
            source: "musicbrainz".into(),
            ..Default::default()
        },
        None,
    )
    .await
    .unwrap();
}

fn row(id: &str, kind: &str, label: &str, name: &str) -> Row {
    Row {
        id: id.into(),
        text: format!("{label}: {name}"),
        label: label.into(),
        kinds: vec![kind.into()],
        name: name.into(),
        of: "this".into(),
        status: "accepted".into(),
    }
}

async fn shown(db: &MusicDb, entry: i64) -> Vec<RoleCredit> {
    entry_role_credits(db, entry).await.unwrap()
}

/// `(role, name, from the description)`.
fn brief(credits: &[RoleCredit]) -> Vec<(&str, &str, bool)> {
    credits
        .iter()
        .map(|c| (c.role.as_str(), c.name.as_str(), c.from_description))
        .collect()
}

#[test]
fn takes_accepted_music_credits_only() {
    let mut held = row("v", "vocal", "Vocal", "A");
    held.status = "held".into();
    let mut original = row("v", "vocal", "Vocal", "Original singer");
    original.of = "original".into();
    let mut writer_of_original = row("v", "composer", "作曲", "W");
    writer_of_original.of = "original".into();
    let rows = [
        held,
        original,
        writer_of_original,
        row("v", "writer", "Written by", "A"),
        row("v", "mix", "Mix", "A"),
        row("v", "vocal", "feat.", "Miku"),
        row("v", "composer", "■Music", "Band"),
        row("v", "composer", "Music", "Band2"),
    ];
    let titles = HashMap::from([("v".to_owned(), "Song (cover)".to_owned())]);
    let (credits, skipped) = planned(&rows, &titles);
    let taken: Vec<_> = credits
        .iter()
        .map(|c| (c.role.as_str(), c.name.as_str(), c.weak))
        .collect();
    assert_eq!(
        taken,
        [
            ("composer", "W", false),
            ("composer", "Band", true),
            ("composer", "Band2", true),
        ]
    );
    assert_eq!(skipped, 1);
}

#[tokio::test]
async fn higher_sources_win_and_undo_restores() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = library(&dir).await;
    let song = video(&db, "v", "Song").await;
    let other = video(&db, "w", "Other").await;
    artist(&db, "mb-composer", "Database Composer").await;
    artist(&db, "mb-known", "Only One").await;
    artist(&db, "mb-twin-1", "Twin").await;
    artist(&db, "mb-twin-2", "Twin").await;
    contribute(&db, "v", "mb-composer", "composer").await;
    let before = shown(&db, song).await;
    let entries = db.delete_orphan_entries().await;
    drop(entries);
    let contributions = db.all_contrib_rows().await?.len();

    let rows = [
        row("v", "composer", "Music", "Someone Else"),
        row("v", "lyricist", "詞", "Only One"),
        row("v", "arranger", "編曲", "Twin"),
        row("v", "vocal", "Vocal", "Nobody Known"),
        row("gone", "vocal", "Vocal", "X"),
    ];
    let dry = import(&db, &rows, &[], "import:1", true, 100).await?;
    assert_eq!((dry.added, dry.credits, dry.videos_missing), (0, 4, 1));
    assert_eq!(dry.roles["composer"].songs_gained, 0);
    assert_eq!(dry.roles["lyricist"].songs_gained, 1);
    assert_eq!(shown(&db, song).await.len(), before.len());

    let first = import(&db, &rows, &["v".into()], "import:1", false, 100).await?;
    assert_eq!((first.added, first.linked_by_name), (4, 1));
    let again = import(&db, &rows, &["v".into()], "import:2", false, 200).await?;
    assert_eq!(again.added, 0);
    assert_eq!(db.all_contrib_rows().await?.len(), contributions);

    let after = shown(&db, song).await;
    assert_eq!(
        brief(&after),
        [
            ("composer", "Database Composer", false),
            ("lyricist", "Only One", true),
            ("arranger", "Twin", true),
            ("vocal", "Nobody Known", true),
        ]
    );
    assert!(after[1].artist_id.is_some());
    assert_eq!(after[2].artist_id, None, "two artists go by Twin");

    // A higher source arriving later takes over by itself.
    contribute(&db, "v", "mb-known", "vocal").await;
    assert_eq!(
        brief(&shown(&db, song).await)[3],
        ("vocal", "Only One", false)
    );

    // The credit goes where its video goes.
    db.set_pair_entry("youtube", &video_url("v"), other).await?;
    assert!(brief(&shown(&db, other).await).contains(&("lyricist", "Only One", true)));
    db.set_pair_entry("youtube", &video_url("v"), song).await?;

    // The user's hide of a role keeps the description out of it too.
    let hidden = CreditKey {
        source: "youtube".into(),
        identifier: video_url("v"),
        artist_source: "musicbrainz".into(),
        artist_identifier: "mb-composer".into(),
        role: "composer".into(),
    };
    db.set_credits_hidden(std::slice::from_ref(&hidden), true)
        .await?;
    assert!(!shown(&db, song).await.iter().any(|c| c.role == "composer"));
    db.set_credits_hidden(&[hidden], false).await?;

    let (credits, reads) = db.remove_description_batches("import:%").await?;
    assert_eq!((credits, reads), (4, 1));
    assert!(shown(&db, song).await.iter().all(|c| !c.from_description));
    Ok(())
}

#[tokio::test]
async fn an_artist_on_the_song_goes_first() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = library(&dir).await;
    let song = video(&db, "v", "Song").await;
    let singer = artist(&db, "mb-twin-1", "Twin").await;
    artist(&db, "mb-twin-2", "Twin").await;
    contribute(&db, "v", "mb-twin-1", "mix").await;
    import(
        &db,
        &[row("v", "vocal", "歌", "Twin")],
        &[],
        "import:1",
        false,
        1,
    )
    .await?;
    let vocal = shown(&db, song).await.remove(0);
    assert_eq!(
        (vocal.role.as_str(), vocal.artist_id),
        ("vocal", Some(singer))
    );
    Ok(())
}

/// A handle is its channel's artist, by their name, even if another artist's
/// name is written like it.
#[tokio::test]
async fn a_handle_is_its_channel() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = library(&dir).await;
    let song = video(&db, "v1", "Song").await;
    let channel = "https://www.youtube.com/@nanahira_confetto";
    let singer = entry(&db, EntryType::Artist, "youtube", channel, "ななひら").await;
    artist(&db, "other", "Nanahira Confetto").await;
    contribute(&db, "v1", "other", "mix").await;
    let rows = [
        row("v1", "vocal", "Vocal", "@Nanahira_Confetto"),
        row("v1", "vocal", "Vocal", "ななひら"),
        row("v1", "arranger", "Arrange", "@nobody_here"),
    ];
    import(&db, &rows, &[], "b", false, 1).await?;
    let credits = shown(&db, song).await;
    assert!(
        credits
            .iter()
            .any(|c| c.role == "arranger" && c.name == "@nobody_here" && c.artist_id.is_none())
    );
    let singers: Vec<_> = credits
        .iter()
        .filter(|c| c.role == "vocal")
        .map(|c| (c.name.as_str(), c.artist_id))
        .collect();
    assert_eq!(singers, [("ななひら", Some(singer))]);
    Ok(())
}

#[test]
fn reads_a_recorded_answer() -> anyhow::Result<()> {
    let answer = read_answer(&json!({
        "choices": [{"message": {"content":
            "{\"credits\":[{\"line\":1,\"role\":\"作曲\",\"kinds\":[\"composer\"],\"name\":\"A\",\"of\":\"this\"}]}"}}],
        "usage": {"cost": 0.0001},
    }))?;
    assert_eq!((answer.credits.unwrap().len(), answer.cost), (1, 0.0001));
    let cut = read_answer(&json!({"choices": [{"message": {"content": "{\"cred"}}]}))?;
    assert!(cut.credits.is_none());
    assert_eq!(cut.cost, RESERVE);
    assert!(read_answer(&json!({"error": {"message": "no credit"}})).is_err());
    Ok(())
}

#[test]
fn off_without_the_setting_and_the_keys() {
    let parse = |vars: &[(&str, &str)]| {
        let vars: HashMap<_, _> = vars.iter().copied().collect();
        Config::parse(|k| vars.get(k).map(|v| v.to_string()))
    };
    let keys = [("OPENROUTER_API_KEY", "k"), ("YOUTUBE_API_KEY", "y")];
    assert_eq!(parse(&keys), None);
    let on = ("MUSICLIB_DESCRIPTION_CREDITS", "on");
    assert_eq!(parse(&[on, keys[1]]), None);
    assert_eq!(
        parse(&[on, keys[0], keys[1]]).unwrap().budget,
        DEFAULT_BUDGET
    );
    let bad = ("MUSICLIB_DESCRIPTION_CREDITS_BUDGET", "lots");
    assert_eq!(parse(&[on, keys[0], keys[1], bad]).unwrap().budget, 0.0);
}

/// Answers every video the same, at a fixed price.
struct Recorded {
    asked: std::sync::Mutex<Vec<String>>,
    cost: f64,
}

#[async_trait]
impl Model for Recorded {
    async fn ask(&self, message: &str) -> anyhow::Result<Answer> {
        self.asked.lock().unwrap().push(message.to_owned());
        Ok(Answer {
            credits: Some(vec![
                json!({"line": 1, "role": "作詞", "kinds": ["lyricist"], "name": "詞の人", "of": "this"}),
                json!({"line": 2, "role": "作曲", "kinds": ["composer"], "name": "曲の人", "of": "this"}),
                // Not in the text: the checks hold it.
                json!({"line": 2, "role": "編曲", "kinds": ["arranger"], "name": "Invented", "of": "this"}),
            ]),
            cost: self.cost,
        })
    }
}

#[tokio::test]
async fn reads_new_descriptions_within_the_budget() -> anyhow::Result<()> {
    if std::process::Command::new("python3")
        .arg("-V")
        .output()
        .is_err()
    {
        eprintln!("no python3: skipped");
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let db = library(&dir).await;
    let first = video(&db, "aaa", "First").await;
    let second = video(&db, "bbb", "Second").await;
    video(&db, "ccc", "Silent").await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;

    // Newest first, then by identifier.
    let item = |id: &str, description: &str| json!({"id": id, "snippet": {"title": "Song", "channelTitle": "Ch", "description": description}});
    let credits = "作詞:詞の人\n作曲:曲の人";
    let reply = json!({"items": [
        item("aaa", credits), item("bbb", credits), item("ccc", "Thanks for watching"),
    ]})
    .to_string();
    let ids = candidates(&db, now - FRESH_SECONDS, MAX_VIDEOS, false, None).await?;
    assert_eq!(ids.len(), 3);
    let mut http = MockHttpClient::new();
    http.add_route(
        Method::GET,
        &format!(
            "https://www.googleapis.com/youtube/v3/videos?part=snippet&id={}",
            ids.join(",")
        ),
        crate::http::ResponseStatus::OK,
        reply.into(),
    );
    let http: Arc<dyn HttpClient> = Arc::new(http);
    let config = Config {
        budget: 0.0025,
        python: "python3".into(),
        openrouter_key: "unused".into(),
        youtube_key: "unused".into(),
    };
    let model = Recorded {
        asked: Default::default(),
        cost: 0.001,
    };

    let dry = nightly(&db, &http, &config, &model, now, true).await?;
    assert_eq!((dry.to_read, dry.read), (2, 0));
    assert!(model.asked.lock().unwrap().is_empty());

    let report = nightly(&db, &http, &config, &model, now, false).await?;
    assert_eq!(
        (report.to_read, report.read, report.added),
        (2, 1, 2),
        "{report:?}"
    );
    assert_eq!(model.asked.lock().unwrap().len(), 1);
    let mut read = shown(&db, first).await;
    read.extend(shown(&db, second).await);
    assert_eq!(
        brief(&read),
        [("composer", "曲の人", true), ("lyricist", "詞の人", true)]
    );
    // The same night, the budget stays spent; the silent video isn't looked
    // up again.
    assert_eq!(
        candidates(&db, now - FRESH_SECONDS, MAX_VIDEOS, false, None)
            .await?
            .len(),
        1
    );
    assert!(db.description_spend_since(now - 1).await? > 0.0);
    Ok(())
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn config() -> Config {
    Config {
        budget: 0.05,
        python: "python3".into(),
        openrouter_key: "unused".into(),
        youtube_key: "unused".into(),
    }
}

/// YouTube answering for exactly `ids`, each with `description`.
fn youtube(ids: &[&str], description: &str) -> Arc<dyn HttpClient> {
    let items: Vec<Value> = ids
        .iter()
        .map(|id| json!({"id": id, "snippet": {"title": "Song", "channelTitle": "Ch", "description": description}}))
        .collect();
    let mut http = MockHttpClient::new();
    http.add_route(
        Method::GET,
        &format!(
            "https://www.googleapis.com/youtube/v3/videos?part=snippet&id={}",
            ids.join(",")
        ),
        crate::http::ResponseStatus::OK,
        json!({"items": items}).to_string().into(),
    );
    Arc::new(http)
}

#[tokio::test]
async fn a_song_is_complete_with_a_writer_and_a_singer() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = library(&dir).await;
    artist(&db, "mb", "Someone").await;
    video(&db, "both", "Song").await;
    video(&db, "inst", "Song (Instrumental)").await;
    video(&db, "sung", "Song").await;
    video(&db, "uploaded", "Song").await;
    video(&db, "written", "Song").await;
    for (id, role) in [
        ("both", "composer"),
        ("both", "vocal"),
        ("inst", "composer"),
        ("sung", "vocal"),
        ("uploaded", "composer"),
        ("uploaded", "uploader"),
        ("written", "lyricist"),
    ] {
        contribute(&db, id, "mb", role).await;
    }
    let mut ids = candidates(&db, unix_now() - FRESH_SECONDS, MAX_VIDEOS, false, None).await?;
    ids.sort();
    assert_eq!(ids, ["sung", "uploaded", "written"]);
    Ok(())
}

#[tokio::test]
async fn an_import_reads_only_its_own_videos() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = library(&dir).await;
    let mine = video(&db, "aaa", "First").await;
    video(&db, "bbb", "Second").await;
    let only = HashSet::from([mine]);
    let since = unix_now() - FRESH_SECONDS;
    assert_eq!(
        candidates(&db, since, MAX_VIDEOS, false, Some(&only)).await?,
        ["aaa"]
    );
    // The lookup fails (no route), for that one video alone.
    let http: Arc<dyn HttpClient> = Arc::new(MockHttpClient::new());
    let model = Recorded {
        asked: Default::default(),
        cost: 0.001,
    };
    let report = imported(&db, &http, &config(), &model, unix_now(), only).await?;
    assert_eq!((report.candidates, report.notes.len()), (1, 1));
    Ok(())
}

#[tokio::test]
async fn a_failed_lookup_is_noted_and_marks_nothing() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = library(&dir).await;
    video(&db, "aaa", "First").await;
    let now = unix_now();
    let http: Arc<dyn HttpClient> = Arc::new(MockHttpClient::new());
    let model = Recorded {
        asked: Default::default(),
        cost: 0.001,
    };
    let report = nightly(&db, &http, &config(), &model, now, false).await?;
    assert_eq!(
        (report.candidates, report.to_read, report.notes.len()),
        (1, 0, 1),
        "{report:?}"
    );
    assert_eq!(db.unpaid_reads().await?, 0);
    Ok(())
}

#[tokio::test]
async fn catching_up_reads_again_what_cost_nothing() -> anyhow::Result<()> {
    if std::process::Command::new("python3")
        .arg("-V")
        .output()
        .is_err()
    {
        eprintln!("no python3: skipped");
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let db = library(&dir).await;
    let now = unix_now();
    for (id, cost, batch) in [
        ("aaa", 0.0, "nightly:1"),
        ("bbb", 0.001, "nightly:1"),
        ("ccc", 0.0, "import:1"),
    ] {
        video(&db, id, "Song").await;
        let read = ((SOURCE.to_owned(), video_url(id)), cost);
        db.add_description_credits(&[], &[read], batch, now).await?;
    }
    let http = youtube(&["aaa"], "作詞:詞の人\n作曲:曲の人");
    let model = Recorded {
        asked: Default::default(),
        cost: 0.001,
    };
    let run = || CatchUp {
        days: 14,
        budget: 0.05,
    };

    let dry = catch_up(&db, &http, &config(), &model, now, run(), true).await?;
    assert_eq!((dry.marks_dropped, dry.reading.to_read), (1, 1), "{dry:?}");
    assert_eq!(db.unpaid_reads().await?, 1);
    assert!(model.asked.lock().unwrap().is_empty());

    let done = catch_up(&db, &http, &config(), &model, now, run(), false).await?;
    assert_eq!(
        (done.marks_dropped, done.reading.read, done.reading.added),
        (1, 1, 2),
        "{done:?}"
    );
    assert_eq!(db.unpaid_reads().await?, 0);
    // Only the nights' own spending counts against theirs.
    assert_eq!(db.description_spend_since(now - 1).await?, 0.001);
    Ok(())
}

#[tokio::test]
async fn composition_among_the_video_staff_is_not_composing() -> anyhow::Result<()> {
    if std::process::Command::new("python3")
        .arg("-V")
        .output()
        .is_err()
    {
        eprintln!("no python3: skipped");
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let db = library(&dir).await;
    let path = db.file_path().await?.expect("a file");
    let videos = [Video {
        id: "aaa".into(),
        channel: "Ch".into(),
        title: "Song".into(),
        description: "Music:曲の人\n\nAnimation:絵の人\nComposition:HAR".into(),
    }];
    let items: Vec<Value> = script(
        Path::new("python3"),
        &json!({"mode": "prepare", "db": path, "videos": videos}),
    )
    .await?;
    let answers = json!({"aaa": [
        {"line": 3, "role": "Composition", "kinds": ["composer"], "name": "HAR", "of": "this"},
    ]});
    let rows: Vec<Row> = script(
        Path::new("python3"),
        &json!({"mode": "check", "db": path, "items": items, "answers": answers}),
    )
    .await?;
    let har: Vec<_> = rows
        .iter()
        .filter(|r| r.name == "HAR")
        .map(|r| r.status.as_str())
        .collect();
    assert_eq!(har, ["held"]);
    Ok(())
}
