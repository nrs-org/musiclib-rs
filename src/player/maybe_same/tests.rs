use super::*;
use crate::providers::types::{Alias, Contribution, EntryType};

struct Library(MusicDb);

impl Library {
    async fn account(&self, entry: i64, pair: &Pair, name: &str) {
        self.0
            .upsert_stub_pair(&pair.0, &pair.1, entry, None, None)
            .await
            .unwrap();
        let alias = Alias {
            name: name.into(),
            source: pair.0.clone(),
            primary: true,
            ..Default::default()
        };
        self.0
            .insert_aliases_for_pair(&pair.0, &pair.1, &[alias], None)
            .await
            .unwrap();
    }

    async fn artist(&self, id: &str) -> (i64, Pair) {
        let pair = (
            "spotify".to_owned(),
            format!("https://open.spotify.com/artist/{id}"),
        );
        let entry = self.0.insert_entry(Some(EntryType::Artist)).await.unwrap();
        self.account(entry, &pair, id).await;
        (entry, pair)
    }

    async fn song(&self, title: &str, artist: &Pair) {
        let id = self.0.insert_entry(Some(EntryType::Track)).await.unwrap();
        let track = ("spotify".to_owned(), format!("https://t/{title}"));
        self.account(id, &track, title).await;
        let credit = Contribution {
            role: "listed_artist".into(),
            main_artist: true,
            source: track.0.clone().into(),
            extra: Value::Null,
        };
        self.0
            .insert_contribution(&track.0, &track.1, &artist.0, &artist.1, &credit, None)
            .await
            .unwrap();
    }

    async fn suggest(&self, a: &Pair, b: &Pair) {
        let mut all = self.0.artist_suggestions().await.unwrap();
        all.push(crate::musicdb::StoredSuggestion {
            a: a.clone(),
            b: b.clone(),
            kind: "name_and_song".into(),
            score: 1.0,
            evidence: r#"{"shared":1}"#.into(),
            skipped_at: None,
        });
        self.0.replace_artist_suggestions(&all, 0).await.unwrap();
    }

    async fn listing(&self) -> Listing {
        list(&self.0, &HashSet::new(), &Order::default(), None, 0, 10)
            .await
            .unwrap()
    }

    async fn joined(&self, a: i64, b: i64) -> bool {
        let projection = self.0.soft_identity_projection_for_display().await.unwrap();
        let group = |e| projection.component_of(e).unwrap_or(e);
        group(a) == group(b)
    }
}

async fn library() -> Library {
    Library(MusicDb::new("sqlite::memory:").await.unwrap())
}

#[tokio::test]
async fn nrs_artists_come_first_then_those_with_more_songs() {
    let lib = library().await;
    let mut pairs = Vec::new();
    for id in ["a", "b", "c", "d", "e", "f"] {
        pairs.push(lib.artist(id).await.1);
    }
    lib.song("one", &pairs[2]).await;
    lib.song("two", &pairs[2]).await;
    lib.suggest(&pairs[0], &pairs[1]).await;
    lib.suggest(&pairs[2], &pairs[3]).await;
    lib.suggest(&pairs[4], &pairs[5]).await;
    let nrs = HashSet::from([url_key(&pairs[4].1).to_owned()]);

    let order = Order::default();
    let listing = list(&lib.0, &nrs, &order, None, 0, 10).await.unwrap();

    let first: Vec<_> = listing.items.iter().map(|i| i.a.clone()).collect();
    assert_eq!(
        first,
        [pairs[4].clone(), pairs[2].clone(), pairs[0].clone()]
    );
    assert_eq!(listing.items[1].sides[0].songs, ["two", "one"]);
    assert_eq!(
        list(&lib.0, &nrs, &order, None, 2, 10)
            .await
            .unwrap()
            .items
            .len(),
        1
    );
}

#[tokio::test]
async fn each_answer_can_be_taken_back() {
    let lib = library().await;
    let (a, pa) = lib.artist("a").await;
    let (b, pb) = lib.artist("b").await;
    lib.suggest(&pa, &pb).await;
    let reply = |answer| Reply {
        a: pa.clone(),
        b: pb.clone(),
        answer,
    };

    for said in [Answer::Same, Answer::Different] {
        assert!(super::answer(&lib.0, &reply(said), false, 5).await.unwrap());
        assert_eq!(lib.joined(a, b).await, said == Answer::Same);
        assert_eq!(lib.listing().await.total, 0);
        assert_eq!(count_for(&lib.0, a).await.unwrap(), 0);

        super::answer(&lib.0, &reply(said), true, 6).await.unwrap();
        assert!(!lib.joined(a, b).await);
        assert_eq!(lib.listing().await.total, 1);
        assert_eq!(count_for(&lib.0, b).await.unwrap(), 1);
    }

    super::answer(&lib.0, &reply(Answer::Skip), false, 7)
        .await
        .unwrap();
    assert!(lib.listing().await.items[0].skipped);
    super::answer(&lib.0, &reply(Answer::Skip), true, 8)
        .await
        .unwrap();
    assert!(!lib.listing().await.items[0].skipped);
}

#[tokio::test]
async fn different_is_kept_as_a_barrier_and_as_a_label() {
    let lib = library().await;
    let (a, pa) = lib.artist("a").await;
    let (b, pb) = lib.artist("b").await;
    let (c, _) = lib.artist("c").await;
    lib.suggest(&pa, &pb).await;
    let reply = Reply {
        a: pa.clone(),
        b: pb.clone(),
        answer: Answer::Different,
    };
    super::answer(&lib.0, &reply, false, 5).await.unwrap();

    // Linking both to a third artist must not bring them together.
    for (x, y) in [(a, c), (c, b)] {
        lib.0
            .upsert_relation(x.min(y), x.max(y), "same_identity", 1.0, "heuristic", None)
            .await
            .unwrap();
    }
    assert!(!lib.joined(a, b).await);
    let kept = lib.0.manual_judgments().await.unwrap();
    assert_eq!(kept.last().unwrap().2, "different_identity");
}

#[tokio::test]
async fn a_remembered_order_keeps_up_with_new_and_answered_suggestions() {
    let lib = library().await;
    let mut pairs = Vec::new();
    for id in ["a", "b", "c", "d"] {
        pairs.push(lib.artist(id).await);
    }
    let order = Order::default();
    let nrs = HashSet::new();
    lib.suggest(&pairs[0].1, &pairs[1].1).await;
    assert!(order.is_old());
    let one = list(&lib.0, &nrs, &order, None, 0, 10).await.unwrap();
    assert_eq!((one.total, order.is_old()), (1, false));

    lib.song("one", &pairs[2].1).await;
    lib.suggest(&pairs[2].1, &pairs[3].1).await;
    let of_one = list(&lib.0, &nrs, &order, Some(pairs[2].0), 0, 10)
        .await
        .unwrap();
    assert_eq!(of_one.total, 1);
    let two = list(&lib.0, &nrs, &order, None, 0, 10).await.unwrap();
    assert_eq!(two.total, 2);
    assert_eq!(two.items[0].a, pairs[2].1);

    let reply = Reply {
        a: pairs[2].1.clone(),
        b: pairs[3].1.clone(),
        answer: Answer::Same,
    };
    super::answer(&lib.0, &reply, false, 5).await.unwrap();
    let left = list(&lib.0, &nrs, &order, None, 0, 10).await.unwrap();
    assert_eq!(left.total, 1);
    assert_eq!(left.items[0].a, pairs[0].1);
}
