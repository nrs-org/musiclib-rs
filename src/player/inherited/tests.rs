use serde_json::{Value, json};

use super::*;
use crate::musicdb::CreditKey;
use crate::player::library::credits_json;
use crate::providers::types::{Alias, Contribution, EntryType};

type Pair = (&'static str, String);

struct Library {
    db: MusicDb,
}

impl Library {
    async fn new() -> Self {
        Self {
            db: MusicDb::new("sqlite::memory:").await.unwrap(),
        }
    }

    async fn entry(&self, kind: EntryType, name: &str) -> (i64, Pair) {
        let pair = ("musicbrainz", format!("https://musicbrainz.org/x/{name}"));
        let id = self.db.insert_entry(Some(kind)).await.unwrap();
        self.db
            .upsert_stub_pair(pair.0, &pair.1, id, None, None)
            .await
            .unwrap();
        let alias = Alias {
            name: name.into(),
            source: pair.0.into(),
            primary: true,
            ..Default::default()
        };
        self.db
            .insert_aliases_for_pair(pair.0, &pair.1, &[alias], None)
            .await
            .unwrap();
        (id, pair)
    }

    /// A track crediting `credits` as `(role, artist name)`.
    async fn track(&self, name: &str, credits: &[(&str, &str)]) -> (i64, Pair) {
        let track = self.entry(EntryType::Track, name).await;
        for (role, artist) in credits {
            self.credit(&track.1, artist, role).await;
        }
        track
    }

    async fn artist(&self, name: &str) -> Pair {
        let pair = ("musicbrainz", format!("https://musicbrainz.org/x/{name}"));
        if self
            .db
            .source_rows_for_pairs(&[(pair.0.to_owned(), pair.1.clone())])
            .await
            .unwrap()
            .is_empty()
        {
            self.entry(EntryType::Artist, name).await;
        }
        pair
    }

    async fn credit(&self, track: &Pair, artist: &str, role: &str) {
        let artist = self.artist(artist).await;
        let credit = Contribution {
            role: role.into(),
            main_artist: role == "listed_artist" || role == "uploader",
            source: track.0.into(),
            extra: Value::Null,
        };
        self.db
            .insert_contribution(track.0, &track.1, artist.0, &artist.1, &credit, None)
            .await
            .unwrap();
    }

    /// `derived` was made from `source` by `transformation`.
    async fn derive(&self, derived: i64, source: i64, transformation: &str) {
        let mut extra = json!({ "derived_entry": derived, "source_entry": source });
        if !transformation.is_empty() {
            extra["transformation"] = transformation.into();
        }
        self.db
            .upsert_relation(
                derived,
                source,
                "derived_from",
                1.0,
                "manual",
                Some(&extra.to_string()),
            )
            .await
            .unwrap();
    }

    /// `role artist` lines, sorted.
    async fn inherited(&self, id: i64) -> Vec<String> {
        lines(
            version_credits(&self.db, id)
                .await
                .unwrap()
                .inherited
                .iter()
                .map(|c| &c.credit),
        )
    }
}

fn lines<'a>(credits: impl Iterator<Item = &'a RoleCredit>) -> Vec<String> {
    let mut out: Vec<_> = credits.map(|c| format!("{} {}", c.role, c.name)).collect();
    out.sort();
    out
}

const EVERYTHING: &[(&str, &str)] = &[
    ("composer", "C"),
    ("lyricist", "L"),
    ("arranger", "A"),
    ("vocal", "V"),
    ("instrument", "I"),
    ("mix", "M"),
    ("mastering", "M"),
    ("recording", "M"),
    ("producer", "P"),
    ("listed_artist", "B"),
];

#[tokio::test]
async fn each_kind_of_version_inherits_its_own_roles() {
    const WRITING: &[&str] = &["composer C", "lyricist L"];
    const ALL: &[&str] = &[
        "arranger A",
        "composer C",
        "instrument I",
        "lyricist L",
        "vocal V",
    ];
    let table: &[(&str, &[&str])] = &[
        ("cover", WRITING),
        ("remix", &["composer C", "lyricist L", "vocal V"]),
        ("live", WRITING),
        ("", WRITING),
        (
            "instrumental",
            &["arranger A", "composer C", "instrument I"],
        ),
        ("off_vocal", &["arranger A", "composer C", "instrument I"]),
        ("tv_size", ALL),
        ("short_ver", ALL),
        ("edit", ALL),
        ("arrangement", &["composer C"]),
        // Both at once: only what passes both.
        ("instrumental remix", &["composer C"]),
        ("live edit", WRITING),
    ];
    let lib = Library::new().await;
    let (original, _) = lib.track("original", EVERYTHING).await;
    for (i, (kind, expected)) in table.iter().enumerate() {
        let (version, _) = lib.track(&format!("v{i}"), &[]).await;
        lib.derive(version, original, kind).await;
        assert_eq!(lib.inherited(version).await, *expected, "{kind}");
    }
    // The original takes nothing from its versions.
    assert!(lib.inherited(original).await.is_empty());
}

#[tokio::test]
async fn relation_kinds_apply_without_a_transformation() {
    let lib = Library::new().await;
    let (original, _) = lib.track("original", EVERYTHING).await;
    let (version, _) = lib.track("remix", &[]).await;
    let extra = json!({ "derived_entry": version, "source_entry": original });
    lib.db
        .upsert_relation(
            original,
            version,
            "remix",
            0.9,
            "provider",
            Some(&extra.to_string()),
        )
        .await
        .unwrap();
    assert_eq!(
        lib.inherited(version).await,
        ["composer C", "lyricist L", "vocal V"]
    );
}

#[tokio::test]
async fn a_sung_arrangement_inherits_the_lyricist() {
    let lib = Library::new().await;
    let (original, _) = lib.track("original", EVERYTHING).await;
    let (sung, _) = lib.track("sung", &[("vocal", "W")]).await;
    lib.derive(sung, original, "arrangement").await;
    assert_eq!(lib.inherited(sung).await, ["composer C", "lyricist L"]);
}

#[tokio::test]
async fn own_credits_win_one_role_at_a_time() {
    let lib = Library::new().await;
    let (original, _) = lib.track("original", EVERYTHING).await;
    let (remix, _) = lib
        .track(
            "remix",
            &[
                ("composer", "Other"),
                ("vocal", "Resinger"),
                ("listed_artist", "Remixer"),
                ("uploader", "Channel"),
            ],
        )
        .await;
    lib.derive(remix, original, "remix").await;
    assert_eq!(lib.inherited(remix).await, ["lyricist L"]);
    // The byline and the credited artists are the version's own.
    let shown = credits_json(&lib.db, remix).await.unwrap();
    let names: Vec<_> = shown["credits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Remixer", "Channel"]);
    assert_eq!(shown["inherited"][0]["from"][0]["entry_id"], original);
    assert_eq!(shown["inherited"][0]["from"][0]["title"], "original");
}

#[tokio::test]
async fn a_chain_passes_a_role_only_if_every_step_does() {
    let lib = Library::new().await;
    let (original, _) = lib.track("original", EVERYTHING).await;
    let (cover, _) = lib.track("cover", &[("vocal", "Cover singer")]).await;
    let (remix, _) = lib.track("remix", &[]).await;
    let (inst, _) = lib.track("inst", &[]).await;
    lib.derive(cover, original, "cover").await;
    lib.derive(remix, cover, "remix").await;
    lib.derive(inst, cover, "instrumental").await;
    // The cover's singer, the original's writers: never the original's singer.
    assert_eq!(
        lib.inherited(remix).await,
        ["composer C", "lyricist L", "vocal Cover singer"]
    );
    // The cover passes no lyricist on to an instrumental of it, and states
    // no arranger of its own to have one from.
    assert_eq!(lib.inherited(inst).await, ["composer C"]);
}

#[tokio::test]
async fn cycles_end() {
    let lib = Library::new().await;
    let (a, _) = lib.track("a", &[("composer", "A")]).await;
    let (b, _) = lib.track("b", &[("lyricist", "B")]).await;
    let (c, _) = lib.track("c", &[]).await;
    lib.derive(a, b, "cover").await;
    lib.derive(b, c, "cover").await;
    lib.derive(c, a, "cover").await;
    assert_eq!(lib.inherited(a).await, ["lyricist B"]);
    assert_eq!(lib.inherited(b).await, ["composer A"]);
    assert_eq!(lib.inherited(c).await, ["composer A", "lyricist B"]);
}

#[tokio::test]
async fn several_originals_all_pass_their_credits() {
    let lib = Library::new().await;
    let (one, _) = lib.track("one", &[("composer", "A")]).await;
    let (two, _) = lib
        .track("two", &[("composer", "B"), ("composer", "A")])
        .await;
    let (medley, _) = lib.track("medley", &[]).await;
    lib.derive(medley, one, "cover").await;
    lib.derive(medley, two, "cover").await;
    let credits = version_credits(&lib.db, medley).await.unwrap().inherited;
    assert_eq!(
        lines(credits.iter().map(|c| &c.credit)),
        ["composer A", "composer B"]
    );
    let a = credits.iter().find(|c| c.credit.name == "A").unwrap();
    assert_eq!(a.from.len(), 2);
}

#[tokio::test]
async fn the_original_wins_over_another_version_of_it() {
    let lib = Library::new().await;
    let (original, _) = lib.track("original", &[("vocal", "O")]).await;
    let (cover, _) = lib.track("cover", &[("vocal", "Coverer")]).await;
    let (remix, _) = lib.track("remix", &[]).await;
    lib.derive(cover, original, "cover").await;
    lib.derive(remix, original, "remix").await;
    lib.derive(remix, cover, "remix").await;
    assert_eq!(lib.inherited(remix).await, ["vocal O"]);
}

#[tokio::test]
async fn both_ends_are_whole_songs() {
    let lib = Library::new().await;
    let (original, _) = lib.track("original", &[]).await;
    let (credited, _) = lib.track("credited", &[("composer", "C")]).await;
    let (version, _) = lib.track("version", &[]).await;
    let (copy, _) = lib.track("copy", &[]).await;
    for (a, b) in [(original, credited), (version, copy)] {
        lib.db
            .upsert_relation(a, b, "same_identity", 1.0, "manual", None)
            .await
            .unwrap();
    }
    lib.derive(version, original, "cover").await;
    assert_eq!(lib.inherited(copy).await, ["composer C"]);
}

#[tokio::test]
async fn a_disabled_or_blocked_relation_passes_nothing() {
    let lib = Library::new().await;
    let (original, _) = lib.track("original", EVERYTHING).await;
    let (version, _) = lib.track("version", &[]).await;
    lib.derive(version, original, "cover").await;
    assert!(!lib.inherited(version).await.is_empty());
    lib.db
        .upsert_relation(version, original, "different_song", 1.0, "manual", None)
        .await
        .unwrap();
    assert!(lib.inherited(version).await.is_empty());

    let (other, _) = lib.track("other", &[]).await;
    lib.derive(other, original, "cover").await;
    assert!(!lib.inherited(other).await.is_empty());
    lib.db
        .set_relation_enabled(original, other, "derived_from", false)
        .await
        .unwrap();
    assert!(lib.inherited(other).await.is_empty());
}

#[tokio::test]
async fn hides_on_the_original_and_on_the_version_apply() {
    let lib = Library::new().await;
    let (original, original_pair) = lib.track("original", EVERYTHING).await;
    let (version, version_pair) = lib.track("version", &[]).await;
    lib.derive(version, original, "cover").await;
    let hide = async |pair: &Pair, artist: &str, role: &str| {
        let artist = lib.artist(artist).await;
        let key = CreditKey {
            source: pair.0.into(),
            identifier: pair.1.clone(),
            artist_source: artist.0.into(),
            artist_identifier: artist.1,
            role: role.into(),
        };
        lib.db.set_credits_hidden(&[key], true).await.unwrap();
    };
    hide(&original_pair, "C", "composer").await;
    assert_eq!(lib.inherited(version).await, ["lyricist L"]);
    hide(&version_pair, "L", "lyricist").await;
    assert!(lib.inherited(version).await.is_empty());
    assert_eq!(lib.inherited(original).await, Vec::<String>::new());
}

#[tokio::test]
async fn a_stated_role_beats_the_providers_inherited_mark() {
    let lib = Library::new().await;
    let (original, _) = lib.track("original", &[("composer", "C")]).await;
    let (cover, pair) = lib.track("cover", &[]).await;
    let artist = lib.artist("C").await;
    let marked = Contribution {
        role: "Inherited".into(),
        main_artist: false,
        source: "vocadb".into(),
        extra: json!({ "inherit": [{ "role": "composer", "guessed": false }] }),
    };
    let vocadb = ("vocadb", "https://vocadb.net/S/1");
    lib.db
        .upsert_stub_pair(vocadb.0, vocadb.1, cover, None, None)
        .await
        .unwrap();
    lib.db
        .insert_contribution(vocadb.0, vocadb.1, artist.0, &artist.1, &marked, None)
        .await
        .unwrap();

    // Without the original in the library it stays, marked as before.
    let shown = version_credits(&lib.db, cover).await.unwrap();
    assert!(shown.roles.is_empty());
    assert_eq!(
        lines(shown.inherited.iter().map(|c| &c.credit)),
        ["composer C"]
    );
    assert!(shown.inherited[0].from.is_empty());

    // With it, one line, naming where it is from.
    lib.derive(cover, original, "cover").await;
    let shown = version_credits(&lib.db, cover).await.unwrap().inherited;
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].from[0].entry_id, original);

    // What another source states for the cover itself replaces it.
    lib.credit(&pair, "Own", "composer").await;
    let shown = version_credits(&lib.db, cover).await.unwrap();
    assert_eq!(lines(shown.roles.iter()), ["composer Own"]);
    assert!(shown.inherited.is_empty());
}
