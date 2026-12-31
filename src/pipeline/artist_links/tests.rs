use std::borrow::Cow;
use std::sync::Mutex;

use super::*;
use crate::musicdb::{IdentityJudgment, LinkRow, NewDedupFeedback, link_key};
use crate::providers::CanonicalizeProvider;
use crate::providers::types::{
    Alias, CanonicalizeResult, Contribution, EntityResult, EntryFetchOptionsPool, EntryType, Error,
    OptionsId,
};

const NOW: i64 = 1_000;

fn mb(n: u8) -> Pair {
    (
        "musicbrainz".into(),
        format!("https://musicbrainz.org/artist/00000000-0000-4000-8000-{n:012}"),
    )
}

fn spotify(id: &str) -> Pair {
    (
        "spotify".into(),
        format!("https://open.spotify.com/artist/{id}"),
    )
}

/// MusicBrainz as a table of page to `(artist, relation)`.
#[derive(Default)]
struct Listings(Mutex<HashMap<String, Vec<(Pair, &'static str)>>>);

impl Listings {
    fn set(&self, page: &Pair, artists: &[(&Pair, &'static str)]) {
        self.0.lock().unwrap().insert(
            page.1.clone(),
            artists.iter().map(|&(a, r)| (a.clone(), r)).collect(),
        );
    }
}

#[async_trait::async_trait]
impl CanonicalizeProvider for Listings {
    async fn canonicalize(&self, _: &str, _: &str) -> Option<CanonicalizeResult> {
        None
    }
}

#[async_trait::async_trait]
impl FetchProvider for Listings {
    async fn fetch_entry(
        self: Arc<Self>,
        _: &str,
        identifier: &str,
        _: Arc<EntryFetchOptionsPool>,
        _: OptionsId,
    ) -> Result<EntityResult, Error> {
        Err(Error::InvalidUrl(identifier.to_string()))
    }

    async fn page_artists(&self, url: &str) -> Result<Option<Vec<ListedArtist>>, Error> {
        let listed = self.0.lock().unwrap().get(url).cloned().unwrap_or_default();
        Ok(Some(
            listed
                .into_iter()
                .map(|(artist, relation)| ListedArtist {
                    url: artist.1,
                    name: String::new(),
                    relation: relation.to_string(),
                })
                .collect(),
        ))
    }
}

struct Library {
    db: MusicDb,
    listings: Arc<Listings>,
}

impl Library {
    async fn new() -> Self {
        Self {
            db: MusicDb::new("sqlite::memory:").await.unwrap(),
            listings: Arc::default(),
        }
    }

    fn providers(&self) -> Vec<Arc<dyn FetchProvider>> {
        vec![self.listings.clone()]
    }

    async fn account(&self, entry: i64, pair: &Pair, name: &str) {
        self.db
            .upsert_stub_pair(&pair.0, &pair.1, entry, None, None)
            .await
            .unwrap();
        let alias = Alias {
            name: name.into(),
            source: pair.0.clone(),
            primary: true,
            ..Default::default()
        };
        self.db
            .insert_aliases_for_pair(&pair.0, &pair.1, &[alias], None)
            .await
            .unwrap();
    }

    async fn artist(&self, pair: &Pair, name: &str) -> i64 {
        let id = self.db.insert_entry(Some(EntryType::Artist)).await.unwrap();
        self.account(id, pair, name).await;
        id
    }

    /// One song, credited to each of `artists` by a different account of it.
    async fn song(&self, title: &str, artists: &[&Pair]) {
        let id = self.db.insert_entry(Some(EntryType::Track)).await.unwrap();
        for (i, artist) in artists.iter().enumerate() {
            let track: Pair = ("spotify".into(), format!("https://t/{title}/{i}"));
            self.account(id, &track, title).await;
            let credit = Contribution {
                role: "listed_artist".into(),
                main_artist: true,
                source: Cow::Owned(track.0.clone()),
                extra: serde_json::Value::Null,
            };
            self.db
                .insert_contribution(&track.0, &track.1, &artist.0, &artist.1, &credit, None)
                .await
                .unwrap();
        }
    }

    async fn relate(&self, a: i64, b: i64, kind: &str, enabled: bool) {
        self.db
            .upsert_relation(a.min(b), a.max(b), kind, 1.0, "manual", None)
            .await
            .unwrap();
        if !enabled {
            self.db
                .set_relation_enabled(a.min(b), a.max(b), kind, false)
                .await
                .unwrap();
        }
    }

    async fn run(&self) -> Report {
        let opts = Options {
            scope: None,
            apply: true,
            suggest: true,
        };
        run(&self.db, &self.providers(), &opts, NOW).await.unwrap()
    }

    async fn joined(&self, a: i64, b: i64) -> bool {
        let projection = self
            .db
            .soft_identity_projection_for_display()
            .await
            .unwrap();
        let group = |e| projection.component_of(e).unwrap_or(e);
        group(a) == group(b)
    }

    async fn open_kinds(&self) -> Vec<String> {
        open_suggestions(&self.db)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.stored.kind)
            .collect()
    }

    async fn say_different(&self, a: i64, b: i64) {
        self.db
            .record_identity_feedback(NewDedupFeedback {
                entry_a: a,
                entry_b: b,
                judgment: IdentityJudgment::Different,
                origin: "manual".into(),
                model_version: None,
                probability: None,
                candidate_channels: None,
                features: None,
                evidence: None,
                note: None,
                supersedes_id: None,
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_page_listed_under_one_artist_joins_it_once() {
    let lib = Library::new().await;
    let a = lib.artist(&mb(1), "A").await;
    let page = lib.artist(&spotify("a"), "A").await;
    lib.listings
        .set(&spotify("a"), &[(&mb(1), "free streaming")]);

    let dry = run(
        &lib.db,
        &lib.providers(),
        &Options {
            scope: None,
            apply: false,
            suggest: false,
        },
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(dry.joins.len(), 1);
    assert!(!lib.joined(a, page).await);

    assert_eq!(lib.run().await.joins.len(), 1);
    assert!(lib.joined(a, page).await);
    assert_eq!(lib.run().await.joins.len(), 0);
    let listed = list(&lib.db).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].link.mb_artist, mb(1).1);
    assert_eq!(listed[0].link.page, spotify("a").1);
    assert_eq!(listed[0].link.batch, NOW);
}

#[tokio::test]
async fn an_import_judges_only_its_own_artists() {
    let lib = Library::new().await;
    lib.artist(&mb(1), "A").await;
    let a_page = lib.artist(&spotify("a"), "A").await;
    lib.artist(&mb(2), "B").await;
    lib.artist(&spotify("b"), "B").await;
    lib.listings
        .set(&spotify("a"), &[(&mb(1), "free streaming")]);
    lib.listings
        .set(&spotify("b"), &[(&mb(2), "free streaming")]);
    let opts = Options {
        scope: Some(HashSet::from([a_page])),
        apply: true,
        suggest: false,
    };

    let report = run(&lib.db, &lib.providers(), &opts, NOW).await.unwrap();

    assert_eq!(report.joins.len(), 1);
    assert_eq!(report.joins[0].page_entry, a_page);
}

#[tokio::test]
async fn a_shared_page_joins_nobody_and_is_asked_about() {
    let lib = Library::new().await;
    let a = lib.artist(&mb(1), "May'n").await;
    let b = lib.artist(&mb(2), "Wake Up, Girls!").await;
    let page = lib.artist(&spotify("x"), "Wake Up, May'n!").await;
    lib.song("one", &[&spotify("x")]).await;
    lib.listings.set(
        &spotify("x"),
        &[(&mb(1), "free streaming"), (&mb(2), "free streaming")],
    );

    let report = lib.run().await;

    assert!(report.joins.is_empty());
    assert_eq!(report.shared_pages, 1);
    assert!(!lib.joined(a, page).await && !lib.joined(b, page).await);
    assert_eq!(lib.open_kinds().await, ["shared_page", "shared_page"]);
}

#[tokio::test]
async fn a_link_between_two_artists_is_suggested() {
    let lib = Library::new().await;
    lib.artist(&mb(1), "A").await;
    lib.artist(&mb(2), "B").await;
    lib.song("one", &[&mb(1)]).await;
    let link = LinkRow {
        link: link_key(&mb(1), &mb(2)),
        asserted_by: mb(1),
        via: "fetch",
    };
    lib.db.insert_links(&[link], None).await.unwrap();

    lib.run().await;

    assert_eq!(lib.open_kinds().await, ["linked_artists"]);
}

#[tokio::test]
async fn two_musicbrainz_artists_are_never_brought_together() {
    let lib = Library::new().await;
    let a = lib.artist(&mb(1), "A").await;
    let b = lib.artist(&mb(2), "B").await;
    let page = lib.artist(&spotify("p"), "P").await;
    lib.relate(b, page, SAME_IDENTITY, true).await;
    lib.song("one", &[&spotify("p")]).await;
    lib.listings
        .set(&spotify("p"), &[(&mb(1), "free streaming")]);

    assert!(lib.run().await.joins.is_empty());

    assert!(!lib.joined(a, b).await);
    assert_eq!(lib.open_kinds().await, ["two_artists"]);
}

#[tokio::test]
async fn a_barrier_on_a_third_entry_holds() {
    let lib = Library::new().await;
    let a = lib.artist(&mb(1), "A").await;
    let other = lib.artist(&spotify("other"), "A").await;
    let page = lib.artist(&spotify("p"), "A").await;
    lib.relate(a, other, SAME_IDENTITY, true).await;
    lib.relate(other, page, DIFFERENT_IDENTITY, true).await;
    lib.listings
        .set(&spotify("p"), &[(&mb(1), "free streaming")]);

    assert!(lib.run().await.joins.is_empty());
    assert!(!lib.joined(a, page).await);
    assert!(lib.open_kinds().await.is_empty());
}

#[tokio::test]
async fn a_persons_unlink_wins() {
    let lib = Library::new().await;
    let a = lib.artist(&mb(1), "A").await;
    let page = lib.artist(&spotify("p"), "A").await;
    lib.say_different(a, page).await;
    lib.listings
        .set(&spotify("p"), &[(&mb(1), "free streaming")]);

    assert!(lib.run().await.joins.is_empty());
    assert!(!lib.joined(a, page).await);
}

#[tokio::test]
async fn a_removed_link_and_a_page_about_the_artist_are_only_suggested() {
    let lib = Library::new().await;
    let a = lib.artist(&mb(1), "A").await;
    let page = lib.artist(&spotify("p"), "A").await;
    let b = lib.artist(&mb(2), "B").await;
    let fan = lib.artist(&spotify("fan"), "B fans").await;
    lib.relate(a, page, SAME_IDENTITY, false).await;
    lib.song("one", &[&spotify("p")]).await;
    lib.song("two", &[&spotify("fan")]).await;
    lib.listings
        .set(&spotify("p"), &[(&mb(1), "free streaming")]);
    lib.listings.set(&spotify("fan"), &[(&mb(2), "fanpage")]);

    assert!(lib.run().await.joins.is_empty());

    assert!(!lib.joined(a, page).await && !lib.joined(b, fan).await);
    let mut kinds = lib.open_kinds().await;
    kinds.sort();
    assert_eq!(kinds, ["removed_link", "weak_relation"]);
}

#[tokio::test]
async fn a_join_follows_musicbrainz_off_and_back_on() {
    let lib = Library::new().await;
    let a = lib.artist(&mb(1), "A").await;
    let page = lib.artist(&spotify("p"), "A").await;
    lib.listings
        .set(&spotify("p"), &[(&mb(1), "free streaming")]);
    lib.run().await;

    lib.listings.set(&spotify("p"), &[]);
    assert_eq!(lib.run().await.retracted.len(), 1);
    assert!(!lib.joined(a, page).await);

    lib.listings
        .set(&spotify("p"), &[(&mb(1), "free streaming")]);
    assert_eq!(lib.run().await.joins.len(), 1);
    assert!(lib.joined(a, page).await);
}

#[tokio::test]
async fn an_undone_join_is_not_made_again() {
    let lib = Library::new().await;
    let a = lib.artist(&mb(1), "A").await;
    let page = lib.artist(&spotify("p"), "A").await;
    lib.listings
        .set(&spotify("p"), &[(&mb(1), "free streaming")]);
    lib.run().await;

    assert!(undo(&lib.db, Some(NOW + 1), true).await.unwrap().is_empty());
    assert_eq!(undo(&lib.db, Some(NOW), true).await.unwrap().len(), 1);

    assert!(!lib.joined(a, page).await);
    assert!(lib.run().await.joins.is_empty());
    assert!(!lib.joined(a, page).await);
}

#[tokio::test]
async fn one_name_and_one_song_is_suggested_until_answered() {
    let lib = Library::new().await;
    let x = lib.artist(&spotify("x"), "Some One").await;
    let y = lib.artist(&spotify("y"), "One Some").await;
    lib.song("shared", &[&spotify("x"), &spotify("y")]).await;

    let report = lib.run().await;
    assert!(report.joins.is_empty());
    assert_eq!(report.suggestions, 1);
    assert!(!lib.joined(x, y).await);
    let stored = lib.db.artist_suggestions().await.unwrap().remove(0);
    lib.db
        .set_suggestion_skipped(&stored.a, &stored.b, Some(NOW))
        .await
        .unwrap();
    lib.run().await;
    let again = lib.db.artist_suggestions().await.unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].skipped_at, Some(NOW));

    lib.say_different(x, y).await;
    assert!(lib.open_kinds().await.is_empty());
    assert_eq!(lib.run().await.suggestions, 0);
}

#[tokio::test]
async fn a_name_alone_is_not_suggested() {
    let lib = Library::new().await;
    lib.artist(&spotify("x"), "Same").await;
    lib.artist(&spotify("y"), "Same").await;
    lib.song("one", &[&spotify("x")]).await;
    lib.song("two", &[&spotify("y")]).await;

    assert_eq!(lib.run().await.suggestions, 0);
}

#[tokio::test]
async fn links_through_a_shared_page_join_no_entries() {
    let lib = Library::new().await;
    let page = spotify("x");
    let links = [(mb(1), page.clone()), (page.clone(), mb(2))];

    let shared = shared_page_links(&lib.db, &lib.providers(), links.iter().map(|(a, b)| (a, b)))
        .await
        .unwrap();
    assert!(shared.contains(&(mb(1), page.clone())));
    assert!(shared.contains(&(page.clone(), mb(2))));

    let single = shared_page_links(
        &lib.db,
        &lib.providers(),
        links[..1].iter().map(|(a, b)| (a, b)),
    )
    .await
    .unwrap();
    assert!(single.is_empty());
}

#[tokio::test]
async fn a_placeholder_artist_is_neither_joined_nor_suggested() {
    let lib = Library::new().await;
    lib.artist(&mb(1), "[dialogue]").await;
    lib.artist(&spotify("p"), "Drama").await;
    lib.artist(&spotify("q"), "[dialogue]").await;
    lib.song("one", &[&mb(1), &spotify("q")]).await;
    lib.listings
        .set(&spotify("p"), &[(&mb(1), "free streaming")]);

    let report = lib.run().await;

    assert!(report.joins.is_empty());
    assert_eq!(report.suggestions, 0);
}

/// The ledger alone, with no relation row, is enough to keep two apart.
#[tokio::test]
async fn an_old_judgment_without_a_row_still_holds() {
    let lib = Library::new().await;
    let a = lib.artist(&mb(1), "A").await;
    let page = lib.artist(&spotify("p"), "A").await;
    lib.say_different(a, page).await;
    lib.db
        .set_relation_enabled(a.min(page), a.max(page), DIFFERENT_IDENTITY, false)
        .await
        .unwrap();
    lib.db
        .lift_identity_blocks(&[HashSet::from([a]), HashSet::from([page])])
        .await
        .unwrap();
    lib.listings
        .set(&spotify("p"), &[(&mb(1), "free streaming")]);

    assert!(lib.run().await.joins.is_empty());
}
