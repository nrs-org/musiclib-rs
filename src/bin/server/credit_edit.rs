//! Editing an entry's credits from the player: hide what a provider states
//! wrongly, add what none states (`musicdb/credits.rs`). PC only: the edge
//! shows the result.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use hyper::StatusCode;
use musiclib_rs::{
    musicdb::{ContribRow, CreditKey, MusicDb, SourceRow},
    player::{
        entries::{canonical_id, component_members, credit_name, entry_summaries, role_sort_rank},
        inherited::version_credits,
        library::{credits_json, parse_entry_id},
        roles::{Role, stated_roles},
    },
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    respond::{self, HyperResponse},
    state::AppState,
};

const MAIN_ARTIST: &str = "listed_artist";
const MAX_ROLE_CHARS: usize = 100;

/// One line of the editor: an artist in a role, whoever states it. A
/// provider can state several roles in one credit (Discogs' "Lyrics By,
/// Composed By"); those hide together, and so does every credit sharing a
/// shown role with them, or the role would stay on the page.
#[derive(Debug, Serialize)]
struct Item {
    artist_id: i64,
    name: String,
    /// As shown (`stated_roles`).
    roles: Vec<String>,
    /// The same with their attributes, one by one as stated.
    #[serde(skip)]
    stated: Vec<Role>,
    main_artist: bool,
    /// The user's own, removed rather than hidden.
    manual: bool,
    /// Every credit in it is hidden.
    hidden: bool,
    /// From the song's original; hiding it hides it on this version only.
    inherited: bool,
    /// The providers stating it.
    providers: BTreeSet<String>,
    /// What to send back to hide, show or remove it.
    credits: Vec<CreditKey>,
}

/// What the editor needs: every credit, hidden ones included, and the
/// sources a new one can go on, the best first.
async fn editor(db: &MusicDb, entry_id: i64) -> anyhow::Result<Value> {
    let targets = targets(db, entry_id).await?;
    let mut items = items(db, entry_id, &targets).await?;
    for (artist_id, name, key) in inherited_keys(db, entry_id, &targets).await? {
        items.push(Item {
            artist_id,
            name,
            roles: vec![key.role.clone()],
            stated: Vec::new(),
            main_artist: false,
            manual: false,
            hidden: false,
            inherited: true,
            providers: BTreeSet::new(),
            credits: vec![key],
        });
    }
    // A code or a bare link is a poor thing to pick, unless it's all there is.
    let is_page = |source: &str| !matches!(source, "isrc" | "unknown_url");
    let any_page = targets.iter().any(|(source, _)| is_page(source));
    let targets: Vec<_> = targets
        .iter()
        .filter(|(source, _)| !any_page || is_page(source))
        .map(|(source, identifier)| json!({ "source": source, "identifier": identifier }))
        .collect();
    Ok(json!({ "items": items, "targets": targets }))
}

/// Preference among a pair's providers: the ones that play come first for a
/// credited entry, since what they play is what the user is crediting.
fn pair_rank(row: &SourceRow, order: &[&str]) -> (bool, bool, usize) {
    (
        row.gone_at.is_some(),
        row.fetched_at.is_none(),
        order
            .iter()
            .position(|s| *s == row.source)
            .unwrap_or(order.len()),
    )
}

/// The pairs of `entry_id`'s identity component, the entry's own first.
async fn targets(db: &MusicDb, entry_id: i64) -> anyhow::Result<Vec<(String, String)>> {
    const ORDER: &[&str] = &[
        "youtube",
        "spotify",
        "soundcloud",
        "nicovideo",
        "musicbrainz",
        "discogs",
        "local",
    ];
    let members = component_members(db, entry_id).await?;
    let mut rows = db.source_rows_by_entry_ids(&members).await?;
    rows.sort_by(|a, b| {
        let key = |r: &SourceRow| (r.entry_id != entry_id, pair_rank(r, ORDER));
        key(a)
            .cmp(&key(b))
            .then_with(|| (&a.source, &a.identifier).cmp(&(&b.source, &b.identifier)))
    });
    Ok(rows.into_iter().map(|r| (r.source, r.identifier)).collect())
}

/// What hiding each inherited credit on this version alone would store: a
/// hide on the version's own best pair, naming no provider's row.
async fn inherited_keys(
    db: &MusicDb,
    entry_id: i64,
    targets: &[(String, String)],
) -> anyhow::Result<Vec<(i64, String, CreditKey)>> {
    let Some((source, identifier)) = targets.first() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for inherited in version_credits(db, entry_id).await?.inherited {
        let credit = inherited.credit;
        // A name given only as text has no artist to key the hide by.
        let Some(artist_id) = credit.artist_id else {
            continue;
        };
        let Some((artist_source, artist_identifier)) = artist_pair(db, artist_id).await? else {
            continue;
        };
        let key = CreditKey {
            source: source.clone(),
            identifier: identifier.clone(),
            artist_source,
            artist_identifier,
            role: credit.role.to_ascii_lowercase(),
        };
        // Lead and backing vocals share one hide.
        if !out.iter().any(|(_, _, known)| *known == key) {
            out.push((artist_id, credit.name, key));
        }
    }
    Ok(out)
}

/// The pair an added credit names `artist_id` by: its MusicBrainz one if it
/// has one, being the least likely to be split off to another entry.
async fn artist_pair(db: &MusicDb, artist_id: i64) -> anyhow::Result<Option<(String, String)>> {
    const ORDER: &[&str] = &[
        "musicbrainz",
        "spotify",
        "youtube",
        "discogs",
        "soundcloud",
        "nicovideo",
        "local",
    ];
    let rows = db.source_rows_by_entry_ids(&[artist_id]).await?;
    Ok(rows
        .into_iter()
        .min_by_key(|r| (pair_rank(r, ORDER), r.identifier.clone()))
        .map(|r| (r.source, r.identifier)))
}

async fn items(
    db: &MusicDb,
    entry_id: i64,
    pairs: &[(String, String)],
) -> anyhow::Result<Vec<Item>> {
    let members = component_members(db, entry_id).await?;
    let hidden: HashSet<CreditKey> = db.hidden_credits(pairs).await?.into_iter().collect();
    let mut rows = db.contrib_rows_for_track_pairs(pairs).await?;
    rows.extend(
        db.credit_rows_for_track_pairs(pairs)
            .await?
            .into_iter()
            .filter(|r| r.manual),
    );
    // A hide no provider row matches: an inherited credit hidden here.
    let listed: HashSet<CreditKey> = rows.iter().map(CreditKey::of).collect();
    let orphans: HashSet<CreditKey> = hidden.difference(&listed).cloned().collect();
    rows.extend(orphans.iter().map(|key| ContribRow {
        id: 0,
        source: key.source.clone(),
        identifier: key.identifier.clone(),
        artist_source: key.artist_source.clone(),
        artist_identifier: key.artist_identifier.clone(),
        role: key.role.clone(),
        main_artist: false,
        extra: None,
        manual: false,
    }));
    let artist_pairs: Vec<_> = rows
        .iter()
        .map(|r| (r.artist_source.clone(), r.artist_identifier.clone()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let artist_of_pair: HashMap<_, _> = db
        .source_rows_for_pairs(&artist_pairs)
        .await?
        .into_iter()
        .map(|s| ((s.source, s.identifier), s.entry_id))
        .collect();
    let ids: Vec<i64> = artist_of_pair.values().copied().collect();
    let artists = entry_summaries(db, &ids).await?;
    let overrides = db.credit_display_names(&members).await?;

    let mut items: Vec<Item> = Vec::new();
    for row in &rows {
        let pair = (row.artist_source.clone(), row.artist_identifier.clone());
        let Some(artist) = artist_of_pair
            .get(&pair)
            .and_then(|id| artists.get(id))
            .filter(|a| a.entry_type == "artist")
        else {
            continue;
        };
        let extra = row
            .extra
            .as_deref()
            .and_then(|e| serde_json::from_str(e).ok())
            .unwrap_or(Value::Null);
        let key = CreditKey::of(row);
        let provider = if row.manual { "manual" } else { &row.source };
        let stated = stated_roles(provider, &row.role, &extra);
        let mut item = Item {
            artist_id: canonical_id(artist),
            name: credit_name(&overrides, &members, artist)
                .or(extra["credited_name"].as_str().filter(|n| !n.is_empty()))
                .or(artist.title.as_deref())
                .unwrap_or_default()
                .to_owned(),
            roles: stated.iter().map(|stated| stated.role.clone()).collect(),
            stated,
            main_artist: row.main_artist,
            manual: row.manual,
            hidden: !row.manual && hidden.contains(&key),
            inherited: orphans.contains(&key),
            providers: BTreeSet::from([row.source.clone()]),
            credits: vec![key],
        };
        // Everything it shares a role with becomes one line.
        let (same, rest): (Vec<_>, Vec<_>) = items.into_iter().partition(|other| {
            other.artist_id == item.artist_id
                && other.manual == item.manual
                && other.roles.iter().any(|role| has_role(&item.roles, role))
        });
        items = rest;
        for mut other in same.into_iter().rev() {
            for role in std::mem::take(&mut item.roles) {
                if !has_role(&other.roles, &role) {
                    other.roles.push(role);
                }
            }
            other.stated.append(&mut item.stated);
            other.main_artist |= item.main_artist;
            other.hidden &= item.hidden;
            other.inherited &= item.inherited;
            other.providers.append(&mut item.providers);
            for key in item.credits {
                if !other.credits.contains(&key) {
                    other.credits.push(key);
                }
            }
            item = other;
        }
        items.push(item);
    }
    let rank = |item: &Item| item.roles.iter().map(|r| role_sort_rank(r)).min();
    items.sort_by(|a, b| {
        (!a.main_artist, rank(a), &a.roles, a.manual).cmp(&(
            !b.main_artist,
            rank(b),
            &b.roles,
            b.manual,
        ))
    });
    Ok(items)
}

fn has_role(roles: &[String], role: &str) -> bool {
    roles.iter().any(|r| r.eq_ignore_ascii_case(role))
}

#[derive(Deserialize)]
struct HideRequest {
    credits: Vec<CreditKey>,
    hidden: bool,
}

#[derive(Deserialize)]
struct AddRequest {
    artist_id: i64,
    /// Stored as given; `listed_artist` makes a main artist.
    role: String,
    /// The source to credit the artist on; by default the entry's own best.
    #[serde(default)]
    target: Option<(String, String)>,
}

#[derive(Deserialize)]
struct RemoveRequest {
    credits: Vec<CreditKey>,
}

/// An edit the request can't make: the status, code and message.
#[derive(Debug)]
struct Refused(StatusCode, &'static str, &'static str);

const NOT_HERE: Refused = Refused(
    StatusCode::BAD_REQUEST,
    "invalid_input",
    "that credit isn't on this entry any more",
);

async fn hide(
    db: &MusicDb,
    entry_id: i64,
    req: HideRequest,
) -> anyhow::Result<Result<(), Refused>> {
    let pairs = targets(db, entry_id).await?;
    let mut stated: HashSet<CreditKey> = db
        .contrib_rows_for_track_pairs(&pairs)
        .await?
        .iter()
        .map(CreditKey::of)
        .collect();
    // Inherited credits, and earlier hides of them, have no row of their own.
    stated.extend(db.hidden_credits(&pairs).await?);
    stated.extend(
        inherited_keys(db, entry_id, &pairs)
            .await?
            .into_iter()
            .map(|(_, _, key)| key),
    );
    if req.credits.is_empty() || !req.credits.iter().all(|key| stated.contains(key)) {
        return Ok(Err(NOT_HERE));
    }
    db.set_credits_hidden(&req.credits, req.hidden).await?;
    Ok(Ok(()))
}

async fn add(db: &MusicDb, entry_id: i64, req: AddRequest) -> anyhow::Result<Result<(), Refused>> {
    let bad = |message| {
        Ok(Err(Refused(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            message,
        )))
    };
    let role = req.role.trim();
    if role.is_empty() || role.chars().count() > MAX_ROLE_CHARS {
        return bad("role must be 1 to 100 characters");
    }
    let summaries = entry_summaries(db, &[entry_id, req.artist_id]).await?;
    if summaries
        .get(&entry_id)
        .is_none_or(|e| e.entry_type == "artist")
    {
        return bad("only tracks and releases have credits");
    }
    let Some(artist) = summaries
        .get(&req.artist_id)
        .filter(|a| a.entry_type == "artist")
    else {
        return bad("pick an artist from the library");
    };
    let pairs = targets(db, entry_id).await?;
    let target = match req.target {
        Some(pair) if pairs.contains(&pair) => pair,
        Some(_) => return bad("that source isn't on this entry"),
        None => match pairs.first() {
            Some(pair) => pair.clone(),
            None => return bad("this entry has no source to credit"),
        },
    };
    let Some((artist_source, artist_identifier)) = artist_pair(db, req.artist_id).await? else {
        return bad("that artist has no source");
    };
    let shown = stated_roles("manual", role, &Value::Null);
    if items(db, entry_id, &pairs).await?.iter().any(|item| {
        !item.hidden
            && item.artist_id == canonical_id(artist)
            && shown
                .iter()
                .any(|role| item.stated.iter().any(|known| known.covers(role)))
    }) {
        return Ok(Err(Refused(
            StatusCode::CONFLICT,
            "already_credited",
            "this artist already has that credit here",
        )));
    }
    let key = CreditKey {
        source: target.0,
        identifier: target.1,
        artist_source,
        artist_identifier,
        role: role.to_owned(),
    };
    db.add_credit(&key, role == MAIN_ARTIST).await?;
    Ok(Ok(()))
}

async fn remove(
    db: &MusicDb,
    entry_id: i64,
    req: RemoveRequest,
) -> anyhow::Result<Result<(), Refused>> {
    let pairs: HashSet<_> = targets(db, entry_id).await?.into_iter().collect();
    if req.credits.is_empty()
        || !req
            .credits
            .iter()
            .all(|key| pairs.contains(&(key.source.clone(), key.identifier.clone())))
    {
        return Ok(Err(NOT_HERE));
    }
    db.remove_added_credits(&req.credits).await?;
    Ok(Ok(()))
}

fn internal(e: &anyhow::Error) -> HyperResponse {
    respond::error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        &format!("{e:#}"),
    )
}

/// `GET /api/entries/{id}/credits/edits` — `editor`.
pub async fn show(state: &Arc<AppState>, id: &str) -> HyperResponse {
    let entry_id = match parse_entry_id(id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match editor(&state.db, entry_id).await {
        Ok(editor) => respond::json(StatusCode::OK, editor),
        Err(e) => internal(&e),
    }
}

/// `POST /api/entries/{id}/credits/{hide,add,remove}` — hide provider
/// credits or show them again (`{"credits": […], "hidden": bool}`, credits
/// as `edits` lists them), add one of the user's own (`{"artist_id",
/// "role", "target"?: [source, identifier]}`) or remove some
/// (`{"credits": […]}`). Answers like `GET …/credits`, with the new `edits`.
pub async fn edit(state: &Arc<AppState>, id: &str, action: &str, body: &[u8]) -> HyperResponse {
    let entry_id = match parse_entry_id(id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, HyperResponse> {
        serde_json::from_slice(body)
            .map_err(|e| respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string()))
    }
    let db = &state.db;
    let done = match action {
        "hide" => match parse(body) {
            Ok(req) => hide(db, entry_id, req).await,
            Err(resp) => return resp,
        },
        "add" => match parse(body) {
            Ok(req) => add(db, entry_id, req).await,
            Err(resp) => return resp,
        },
        "remove" => match parse(body) {
            Ok(req) => remove(db, entry_id, req).await,
            Err(resp) => return resp,
        },
        _ => return respond::not_found(),
    };
    match done {
        Ok(Ok(())) => {}
        Ok(Err(Refused(status, code, message))) => return respond::error(status, code, message),
        Err(e) => return internal(&e),
    }
    state.playback.recredit();
    // The pool's artist scores reach tracks through their credits.
    #[cfg(feature = "nrs")]
    crate::nrs_pool::invalidate(state);
    match tokio::try_join!(credits_json(db, entry_id), editor(db, entry_id)) {
        Ok((mut credits, editor)) => {
            credits["edits"] = editor;
            respond::json(StatusCode::OK, credits)
        }
        Err(e) => internal(&e),
    }
}

#[cfg(test)]
mod tests {
    use musiclib_rs::{
        player::{discography, playback},
        providers::types::{Alias, Contribution, EntryType},
    };

    use super::*;

    async fn entry(db: &MusicDb, kind: EntryType, pair: (&str, &str), name: &str) -> i64 {
        let id = db.insert_entry(Some(kind)).await.unwrap();
        db.upsert_stub_pair(pair.0, pair.1, id, None, None)
            .await
            .unwrap();
        let alias = Alias {
            name: name.into(),
            source: pair.0.to_owned().into(),
            primary: true,
            ..Default::default()
        };
        db.insert_aliases_for_pair(pair.0, pair.1, &[alias], None)
            .await
            .unwrap();
        id
    }

    async fn state_credit(db: &MusicDb, pair: (&str, &str), artist: (&str, &str), role: &str) {
        let credit = Contribution {
            role: role.into(),
            main_artist: matches!(role, "uploader" | "listed_artist"),
            source: pair.0.to_owned().into(),
            extra: Value::Null,
        };
        db.insert_contribution(pair.0, pair.1, artist.0, artist.1, &credit, None)
            .await
            .unwrap();
    }

    async fn all_items(db: &MusicDb, entry_id: i64) -> Vec<Item> {
        let pairs = targets(db, entry_id).await.unwrap();
        items(db, entry_id, &pairs).await.unwrap()
    }

    async fn line(db: &MusicDb, entry_id: i64) -> String {
        playback::credit_line(&playback::artist_line(db, entry_id, None).await.unwrap())
    }

    async fn tracks_of(db: &MusicDb, artist: i64) -> Value {
        let page = discography::summary(db, artist).await.unwrap();
        serde_json::to_value(&page).unwrap()["tracks"]["items"].clone()
    }

    fn add_request(artist_id: i64, role: &str) -> AddRequest {
        AddRequest {
            artist_id,
            role: role.into(),
            target: None,
        }
    }

    /// A reupload credited only to its uploader, corrected to the singer.
    #[tokio::test]
    async fn hiding_an_uploader_and_adding_the_singer_shows_everywhere() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let video = ("youtube", "https://youtu.be/video");
        let channel = ("youtube", "https://www.youtube.com/channel/c");
        let singer = ("musicbrainz", "https://musicbrainz.org/artist/singer");
        let track = entry(&db, EntryType::Track, video, "Song").await;
        let uploader = entry(&db, EntryType::Artist, channel, "Zeklewa").await;
        let singer = entry(&db, EntryType::Artist, singer, "百鬼あやめ").await;
        state_credit(&db, video, channel, "uploader").await;
        // A channel lists its uploads, credited or not.
        db.insert_child_edge(channel.0, channel.1, video.0, video.1, None, None, None)
            .await
            .unwrap();

        let original = credits_json(&db, track).await.unwrap();
        assert_eq!(line(&db, track).await, "Zeklewa");
        assert_eq!(tracks_of(&db, uploader).await.as_array().unwrap().len(), 1);
        assert!(tracks_of(&db, singer).await.as_array().unwrap().is_empty());

        // Added, the singer replaces the uploader on the artist line.
        for role in ["listed_artist", "vocal"] {
            add(&db, track, add_request(singer, role))
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(line(&db, track).await, "百鬼あやめ");
        let again = add(&db, track, add_request(singer, "Vocals"))
            .await
            .unwrap();
        assert_eq!(again.unwrap_err().0, StatusCode::CONFLICT);
        // Two instruments, or the lead and the backing, are two credits.
        for role in ["Guitar", "Drums", "Backing Vocals"] {
            assert!(
                add(&db, track, add_request(uploader, role))
                    .await
                    .unwrap()
                    .is_ok()
            );
            let again = add(&db, track, add_request(uploader, role)).await.unwrap();
            assert_eq!(again.unwrap_err().0, StatusCode::CONFLICT);
        }
        assert!(
            add(&db, track, add_request(uploader, "vocal"))
                .await
                .unwrap()
                .is_ok()
        );
        for item in all_items(&db, track).await {
            if item.manual && item.artist_id == uploader {
                let req = RemoveRequest {
                    credits: item.credits,
                };
                remove(&db, track, req).await.unwrap().unwrap();
            }
        }
        assert!(
            add(&db, track, add_request(track, "vocal"))
                .await
                .unwrap()
                .is_err()
        );

        let item = all_items(&db, track)
            .await
            .into_iter()
            .find(|i| i.artist_id == uploader)
            .unwrap();
        assert!(!item.hidden && !item.manual);
        let hide_item = |hidden| HideRequest {
            credits: item.credits.clone(),
            hidden,
        };
        hide(&db, track, hide_item(true)).await.unwrap().unwrap();
        assert_eq!(line(&db, track).await, "百鬼あやめ");
        let credits = credits_json(&db, track).await.unwrap();
        assert_eq!(credits["credits"].as_array().unwrap().len(), 1);
        assert_eq!(credits["credits"][0]["manual"], true);
        assert_eq!(credits["roles"][0]["role"], "vocal");
        assert_eq!(credits["roles"][0]["sources"], json!(["manual"]));
        // The page of the uploader loses the track, the singer's gains it.
        assert!(
            tracks_of(&db, uploader)
                .await
                .as_array()
                .unwrap()
                .is_empty()
        );
        let sung = tracks_of(&db, singer).await;
        assert_eq!(sung[0]["entry_id"], track);
        assert_eq!(sung[0]["main"], true);
        assert_eq!(sung[0]["roles"], json!(["vocal"]));
        // Hidden, it stays in the editor.
        let items = all_items(&db, track).await;
        assert_eq!(items.len(), 3);
        assert!(items.iter().any(|i| i.artist_id == uploader && i.hidden));

        // Undoing both restores exactly what was there.
        hide(&db, track, hide_item(false)).await.unwrap().unwrap();
        for item in items.into_iter().filter(|i| i.manual) {
            let req = RemoveRequest {
                credits: item.credits,
            };
            remove(&db, track, req).await.unwrap().unwrap();
        }
        assert_eq!(credits_json(&db, track).await.unwrap(), original);
        assert_eq!(tracks_of(&db, uploader).await.as_array().unwrap().len(), 1);
        assert!(tracks_of(&db, singer).await.as_array().unwrap().is_empty());
    }

    /// One action hides a credit wherever the component states it, in any
    /// provider's words.
    #[tokio::test]
    async fn a_credit_several_providers_state_hides_as_one() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let recording = ("musicbrainz", "https://musicbrainz.org/recording/r");
        let release_track = ("discogs", "https://www.discogs.com/release/1#1");
        let mb = ("musicbrainz", "https://musicbrainz.org/artist/a");
        let discogs = ("discogs", "https://www.discogs.com/artist/1");
        let a = entry(&db, EntryType::Track, recording, "Song").await;
        let b = entry(&db, EntryType::Track, release_track, "Song").await;
        let artist = entry(&db, EntryType::Artist, mb, "Writer").await;
        let artist_too = entry(&db, EntryType::Artist, discogs, "Writer").await;
        for (x, y) in [(a, b), (artist, artist_too)] {
            db.upsert_relation(x, y, "same_identity", 1.0, "test", None)
                .await
                .unwrap();
        }
        state_credit(&db, recording, mb, "composer").await;
        state_credit(&db, recording, mb, "vocal").await;
        state_credit(&db, release_track, discogs, "Lyrics By, Composed By").await;

        let before = all_items(&db, a).await;
        assert_eq!(before.len(), 2);
        assert_eq!(before[0].roles, ["composer", "lyricist"]);
        assert_eq!(before[0].credits.len(), 2);
        assert_eq!(before[1].roles, ["vocal"]);
        let req = HideRequest {
            credits: before[0].credits.clone(),
            hidden: true,
        };
        hide(&db, a, req).await.unwrap().unwrap();
        let roles = credits_json(&db, a).await.unwrap()["roles"].clone();
        assert_eq!(roles.as_array().unwrap().len(), 1);
        assert_eq!(roles[0]["role"], "vocal");
        assert!(all_items(&db, b).await[0].hidden);

        // A key that isn't on the entry changes nothing.
        let mut key = before[0].credits[0].clone();
        key.identifier = "elsewhere".into();
        let req = HideRequest {
            credits: vec![key],
            hidden: true,
        };
        assert!(hide(&db, a, req).await.unwrap().is_err());
    }

    #[tokio::test]
    async fn an_inherited_credit_is_hidden_on_one_version() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let original_pair = ("youtube", "https://www.youtube.com/watch?v=original");
        let cover_pair = ("youtube", "https://www.youtube.com/watch?v=cover");
        let writer = ("musicbrainz", "https://musicbrainz.org/artist/writer");
        let original = entry(&db, EntryType::Track, original_pair, "Song").await;
        let cover = entry(&db, EntryType::Track, cover_pair, "Song (cover)").await;
        let other = entry(&db, EntryType::Track, ("local", "local://other"), "Other").await;
        entry(&db, EntryType::Artist, writer, "Writer").await;
        state_credit(&db, original_pair, writer, "composer").await;
        for version in [cover, other] {
            let extra = json!({ "derived_entry": version, "source_entry": original });
            db.upsert_relation(
                original,
                version,
                "cover",
                1.0,
                "manual",
                Some(&extra.to_string()),
            )
            .await
            .unwrap();
        }
        let inherited = async |id| {
            credits_json(&db, id).await.unwrap()["inherited"]
                .as_array()
                .unwrap()
                .len()
        };

        let listed = editor(&db, cover).await.unwrap()["items"].clone();
        assert_eq!(listed[0]["inherited"], true);
        let keys: Vec<CreditKey> = serde_json::from_value(listed[0]["credits"].clone()).unwrap();
        let hide_it = |hidden| HideRequest {
            credits: keys.clone(),
            hidden,
        };
        hide(&db, cover, hide_it(true)).await.unwrap().unwrap();
        assert_eq!((inherited(cover).await, inherited(other).await), (0, 1));
        // Still listed, so it can be shown again.
        let listed = editor(&db, cover).await.unwrap()["items"].clone();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["hidden"], true);
        hide(&db, cover, hide_it(false)).await.unwrap().unwrap();
        assert_eq!(inherited(cover).await, 1);
    }
}
