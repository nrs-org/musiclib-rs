//! Source-scoped artist credits for NRS. Keep each provider's assertions
//! separate: a listed artist or uploader alone says nothing about whether
//! that artist sang, composed, wrote lyrics, or played an instrument.

use std::collections::{BTreeMap, HashMap, HashSet};

use musiclib_rs::{
    musicdb::MusicDb,
    player::roles::{Billing, Role, billings, gives_way, stated_roles, text_roles},
};
use serde_json::{Value, json};

use crate::entries::{
    CreditedArtists, EntrySummary, HiddenRoles, canonical_id, credit_name, entry_role_credits,
    entry_summaries,
};

use super::{SummaryExtras, URL_PRIORITY, summary_json};

pub(super) struct Credit {
    artist: EntrySummary,
    source: String,
    identifier: String,
    artist_source: String,
    artist_identifier: String,
    role: String,
    /// `role` in the shared vocabulary; empty for one that only bills.
    roles: Vec<Role>,
    billing: Option<Billing>,
    main_artist: bool,
    name: String,
    credited_name: Option<String>,
    renamed: bool,
    /// The user added it; `source` is the pair they added it to.
    manual: bool,
    extra: Value,
}

impl Credit {
    fn artist_id(&self) -> i64 {
        canonical_id(&self.artist)
    }
}

/// The roles that say what someone did, without those that only bill them.
fn working_roles(roles: Vec<Role>) -> Vec<Role> {
    roles
        .into_iter()
        .filter(|r| !r.is("listed_artist") && !r.is("uploader"))
        .collect()
}

/// All roles on the entries' own soft-identity components. In particular,
/// never inherit a release's staff onto its tracks, or a song's performers
/// onto its covers/other editions. All lookups are batched by source pair.
pub(super) async fn load(
    db: &MusicDb,
    entries: &[&EntrySummary],
) -> anyhow::Result<HashMap<i64, Vec<Credit>>> {
    let entries: Vec<_> = entries
        .iter()
        .copied()
        .filter(|e| e.entry_type != "artist")
        .collect();
    let mut pairs: Vec<_> = entries
        .iter()
        .flat_map(|e| &e.sources)
        .map(|s| (s.source.clone(), s.identifier.clone()))
        .collect();
    pairs.sort();
    pairs.dedup();
    let mut rows: Vec<_> = db
        .credit_rows_for_track_pairs(&pairs)
        .await?
        .into_iter()
        .map(|row| {
            let extra = row
                .extra
                .as_deref()
                .and_then(|extra| serde_json::from_str::<Value>(extra).ok())
                .unwrap_or(Value::Null);
            (row, extra)
        })
        .collect();
    rows.sort_by(|(a, ax), (b, bx)| {
        (&a.source, &a.identifier)
            .cmp(&(&b.source, &b.identifier))
            .then_with(|| {
                ax["index"]
                    .as_i64()
                    .unwrap_or(i64::MAX)
                    .cmp(&bx["index"].as_i64().unwrap_or(i64::MAX))
            })
            .then(a.id.cmp(&b.id))
    });
    let mut artist_pairs: Vec<_> = rows
        .iter()
        .map(|(c, _)| (c.artist_source.clone(), c.artist_identifier.clone()))
        .collect();
    artist_pairs.sort();
    artist_pairs.dedup();
    let artist_of_pair: HashMap<_, _> = db
        .source_rows_for_pairs(&artist_pairs)
        .await?
        .into_iter()
        .map(|s| ((s.source, s.identifier), s.entry_id))
        .collect();
    let candidate_ids: Vec<_> = artist_of_pair.values().copied().collect();
    let artist_ids: Vec<_> = db
        .entry_rows_by_ids(&candidate_ids)
        .await?
        .into_iter()
        .filter(|e| e.entry_type == "artist")
        .map(|e| e.id)
        .collect();
    let artists = entry_summaries(db, &artist_ids).await?;
    let mut member_ids: Vec<_> = entries
        .iter()
        .flat_map(|e| &e.members)
        .map(|m| m.entry_id)
        .collect();
    member_ids.sort_unstable();
    member_ids.dedup();
    let overrides = db.credit_display_names(&member_ids).await?;

    let mut out = HashMap::new();
    for entry in entries {
        let own: HashSet<_> = entry
            .sources
            .iter()
            .map(|s| (s.source.as_str(), s.identifier.as_str()))
            .collect();
        let members: Vec<_> = entry.members.iter().map(|m| m.entry_id).collect();
        let mut credits = Vec::new();
        for (row, extra) in &rows {
            if !own.contains(&(row.source.as_str(), row.identifier.as_str())) {
                continue;
            }
            let Some(artist) = artist_of_pair
                .get(&(row.artist_source.clone(), row.artist_identifier.clone()))
                .and_then(|id| artists.get(id))
            else {
                // Some historical contribution rows point at releases or
                // recordings; they are not evidence of an artist credit.
                continue;
            };
            let credited_name = extra["credited_name"].as_str().filter(|n| !n.is_empty());
            let chosen = credit_name(&overrides, &members, artist);
            let stated_by = if row.manual { "manual" } else { &row.source };
            let roles = stated_roles(stated_by, &row.role, extra);
            let billing = if roles.iter().any(|r| r.is("featuring")) {
                Some(Billing::Featured)
            } else if roles.iter().any(|r| r.is("uploader")) {
                Some(Billing::Uploader)
            } else if row.main_artist {
                // Placed by its line's joinphrases below.
                Some(Billing::Main)
            } else {
                None
            };
            credits.push(Credit {
                artist: artist.clone(),
                source: row.source.clone(),
                identifier: row.identifier.clone(),
                artist_source: row.artist_source.clone(),
                artist_identifier: row.artist_identifier.clone(),
                role: row.role.clone(),
                roles: working_roles(roles),
                billing,
                main_artist: row.main_artist,
                name: chosen
                    .or(credited_name)
                    .or(artist.title.as_deref())
                    .unwrap_or_default()
                    .to_owned(),
                credited_name: credited_name.map(str::to_owned),
                renamed: chosen.is_some(),
                manual: row.manual,
                extra: extra.clone(),
            });
        }
        bill(&mut credits);
        out.insert(entry.entry_id, credits);
    }
    Ok(out)
}

/// Reads who is featured, or voices a character, off each source's artist
/// line. `credits` are in the order `load` gives them.
fn bill(credits: &mut [Credit]) {
    let mut lines: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    for (i, c) in credits.iter().enumerate() {
        if c.role == "listed_artist" && c.main_artist && !c.manual {
            lines
                .entry((c.source.clone(), c.identifier.clone()))
                .or_default()
                .push(i);
        }
    }
    for line in lines.values() {
        let joined = billings(
            line.iter()
                .map(|&i| credits[i].extra["joinphrase"].as_str().unwrap_or_default()),
        );
        for (&i, billing) in line.iter().zip(joined) {
            credits[i].billing = Some(billing);
        }
    }
}

/// `json`, plus what takes the credited artists' own pages to tell: who is
/// in which of the entry's groups, who the names in credits stated as text
/// (`TextCredit`) are, and the credits read from descriptions.
pub(super) async fn resolved_json(
    db: &MusicDb,
    entry: &EntrySummary,
    credits: &[Credit],
) -> anyhow::Result<Value> {
    let artists: HashMap<i64, EntrySummary> = credits
        .iter()
        .map(|c| (c.artist_id(), c.artist.clone()))
        .collect();
    let mut credited = CreditedArtists::load(db, artists.values()).await?;
    let members: Vec<i64> = entry.members.iter().map(|m| m.entry_id).collect();
    let sources = db.source_rows_by_entry_ids(&members).await?;
    let any_text = sources.iter().any(|s| !s.text_credits.is_empty());
    if any_text {
        credited = credited.named(db).await?;
    }
    let here: HashSet<i64> = artists.keys().copied().collect();
    let mut billed: Vec<i64> = credits
        .iter()
        .filter(|c| c.billing.is_some())
        .map(Credit::artist_id)
        .collect();
    billed.sort_unstable();
    billed.dedup();
    let member_of = |artist: Option<i64>, name: &str| -> Vec<String> {
        credited
            .groups_of(artist, name, &billed)
            .iter()
            .map(i64::to_string)
            .collect()
    };

    let Value::Array(mut out) = json(credits) else {
        return Ok(Value::Array(Vec::new()));
    };
    for (row, c) in out.iter_mut().zip(credits) {
        row["member_of"] = json!(member_of(Some(c.artist_id()), &c.name));
    }

    let pairs: Vec<_> = sources
        .iter()
        .map(|s| (s.source.clone(), s.identifier.clone()))
        .collect();
    let described = described_json(db, entry, &pairs, &member_of).await?;
    if !any_text {
        out.extend(described);
        return Ok(Value::Array(out));
    }
    let hidden = HiddenRoles::load(db, &pairs).await?;
    let overrides = db.credit_display_names(&members).await?;
    let extras = SummaryExtras::default();
    // Sources that give way come last, after what the others state.
    let mut lines: Vec<_> = sources
        .iter()
        .flat_map(|s| s.text_credits.iter().map(move |line| (s, line)))
        .collect();
    lines.sort_by_key(|(s, _)| gives_way(&s.source));
    let mut stated: HashSet<String> = credits
        .iter()
        .flat_map(|c| &c.roles)
        .map(|r| r.role.to_ascii_lowercase())
        .collect();
    for (source, line) in lines {
        let artist = credited.find(&line.name, &here);
        let id = artist.map(canonical_id);
        let mut roles = working_roles(text_roles(&line.role));
        roles.retain(|r| !hidden.contains(&r.role, artist, &line.name));
        if gives_way(&source.source) {
            roles.retain(|r| {
                !hidden.any_of(&r.role) && !stated.contains(&r.role.to_ascii_lowercase())
            });
        }
        if roles.is_empty() {
            continue;
        }
        if !gives_way(&source.source) {
            stated.extend(roles.iter().map(|r| r.role.to_ascii_lowercase()));
        }
        let chosen = artist.and_then(|a| credit_name(&overrides, &members, a));
        let featured = roles.iter().any(|r| r.is("featuring"));
        out.push(json!({
            "artist": artist.map(|a| {
                let mut summary = summary_json(a, &extras);
                summary["store_id"] = json!(canonical_id(a).to_string());
                summary
            }),
            "name": chosen.unwrap_or(&line.name),
            "credited_name": line.name,
            "renamed": chosen.is_some(),
            "role": line.role,
            "roles": roles,
            "billing": featured.then_some(Billing::Featured),
            "member_of": member_of(id, &line.name),
            "main_artist": false,
            "origin": "text",
            "source": {"source": source.source, "identifier": source.identifier},
            "artist_source": null,
            "extra": null,
        }));
    }
    out.extend(described);
    Ok(Value::Array(out))
}

/// The credits read from descriptions that the player shows, for the roles
/// nothing else states. A weak label's are left out: they often name the
/// band or the original performer.
async fn described_json(
    db: &MusicDb,
    entry: &EntrySummary,
    pairs: &[(String, String)],
    member_of: &impl Fn(Option<i64>, &str) -> Vec<String>,
) -> anyhow::Result<Vec<Value>> {
    let lines = db.description_credits(pairs).await?;
    if lines.is_empty() {
        return Ok(Vec::new());
    }
    let mut credits = entry_role_credits(db, entry.entry_id).await?;
    credits.retain(|c| c.from_description && !c.weak_label);
    let ids: Vec<i64> = credits.iter().filter_map(|c| c.artist_id).collect();
    let artists = entry_summaries(db, &ids).await?;
    let extras = SummaryExtras::default();
    Ok(credits
        .iter()
        .filter_map(|c| {
            let stated = || lines.iter().filter(|l| l.role == c.role && !l.weak);
            // A handle is shown by the artist's name instead.
            let line = stated()
                .find(|l| l.name == c.name)
                .or_else(|| stated().next())?;
            let artist = c.artist_id.and_then(|id| Some((id, artists.get(&id)?)));
            Some(json!({
                "artist": artist.map(|(id, a)| {
                    let mut summary = summary_json(a, &extras);
                    summary["store_id"] = json!(id.to_string());
                    summary
                }),
                "name": c.name,
                "credited_name": line.name,
                "renamed": false,
                "role": c.role,
                "roles": text_roles(&c.role),
                "billing": null,
                "member_of": member_of(c.artist_id, &c.name),
                "main_artist": false,
                "origin": "description",
                "source": {"source": line.source, "identifier": line.identifier},
                "artist_source": null,
                "extra": null,
            }))
        })
        .collect())
}

/// Each credit carries an artist summary so NRS can recognize/bind the
/// artist without an extra resolve, plus the exact pair behind the claim.
pub(super) fn json(credits: &[Credit]) -> Value {
    let extras = SummaryExtras::default();
    Value::Array(
        credits
            .iter()
            .map(|c| {
                let mut artist = summary_json(&c.artist, &extras);
                artist["store_id"] = json!(c.artist_id().to_string());
                json!({
                    "artist": artist,
                    "name": c.name,
                    "credited_name": c.credited_name,
                    "renamed": c.renamed,
                    "role": c.role,
                    "roles": c.roles,
                    "billing": c.billing,
                    "main_artist": c.main_artist,
                    "origin": if c.manual { "manual" } else { "provider" },
                    "source": {"source": c.source, "identifier": c.identifier},
                    "artist_source": {
                        "source": c.artist_source, "identifier": c.artist_identifier,
                    },
                    "extra": c.extra,
                })
            })
            .collect(),
    )
}

/// One provider's main-artist line, in its own credit order. Listed artists
/// win over uploaders; MusicBrainz wins over other catalogs. Combining all
/// providers' names would duplicate artists credited under different names.
/// Main artists the user added follow that list, and replace an uploader.
pub(super) fn subtitle(credits: &[Credit]) -> Option<String> {
    let mut by_source: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for c in credits.iter().filter(|c| c.main_artist && !c.manual) {
        by_source
            .entry((c.source.as_str(), c.identifier.as_str()))
            .or_default()
            .push(c);
    }
    let list = by_source.into_iter().min_by_key(|((source, _), list)| {
        (
            list.iter().all(|c| c.role != "listed_artist"),
            list.iter().all(|c| c.role == "uploader"),
            *source != "musicbrainz",
            URL_PRIORITY
                .iter()
                .position(|s| s == source)
                .unwrap_or(URL_PRIORITY.len()),
        )
    });
    let mut list = list.map(|(_, list)| list).unwrap_or_default();
    let listed = list.iter().any(|c| c.role == "listed_artist");
    if listed {
        list.retain(|c| c.role == "listed_artist");
    }
    let mut added: Vec<_> = credits
        .iter()
        .filter(|c| c.main_artist && c.manual)
        .collect();
    if !added.is_empty() {
        list.retain(|c| c.role != "uploader");
    }
    added.retain(|c| !list.iter().any(|l| l.artist_id() == c.artist_id()));
    let joined = listed && list[0].source == "musicbrainz";
    let mut text = String::new();
    for (i, c) in list.iter().enumerate() {
        text.push_str(&c.name);
        if i + 1 == list.len() && !added.is_empty() {
            text.push_str(", ");
        } else if joined {
            text.push_str(c.extra["joinphrase"].as_str().unwrap_or_default());
        } else if i + 1 < list.len() {
            text.push_str(", ");
        }
    }
    let names: Vec<_> = added.iter().map(|c| c.name.as_str()).collect();
    text.push_str(&names.join(", "));
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use musiclib_rs::providers::types::{Alias, Contribution, EntryType};

    use super::*;

    async fn entry(db: &MusicDb, kind: EntryType, pair: (&str, &str), name: &str) -> i64 {
        let id = db.insert_entry(Some(kind)).await.unwrap();
        db.upsert_stub_pair(pair.0, pair.1, id, None, None)
            .await
            .unwrap();
        db.insert_aliases_for_pair(
            pair.0,
            pair.1,
            &[Alias {
                name: name.into(),
                source: pair.0.to_owned().into(),
                primary: true,
                ..Default::default()
            }],
            None,
        )
        .await
        .unwrap();
        id
    }

    async fn contribute(
        db: &MusicDb,
        pair: (&str, &str),
        artist: (&str, &str),
        role: &str,
        main_artist: bool,
        extra: Value,
    ) {
        db.insert_contribution(
            pair.0,
            pair.1,
            artist.0,
            artist.1,
            &Contribution {
                role: role.into(),
                main_artist,
                source: pair.0.to_owned().into(),
                extra,
            },
            None,
        )
        .await
        .unwrap();
    }

    /// NRS pays a writer or singer for the original alone: what the player
    /// shows a version as inheriting never reaches the protocol.
    #[tokio::test]
    async fn versions_state_no_inherited_credits() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let original = ("musicbrainz", "https://musicbrainz.org/recording/original");
        let remix = ("musicbrainz", "https://musicbrainz.org/recording/remix");
        let composer = ("musicbrainz", "https://musicbrainz.org/artist/composer");
        let original_id = entry(&db, EntryType::Track, original, "Song").await;
        let remix_id = entry(&db, EntryType::Track, remix, "Song (remix)").await;
        entry(&db, EntryType::Artist, composer, "Composer").await;
        contribute(&db, original, composer, "composer", false, Value::Null).await;
        contribute(&db, original, composer, "vocal", false, Value::Null).await;
        let extra = json!({
            "derived_entry": remix_id, "source_entry": original_id, "transformation": "remix",
        });
        db.upsert_relation(
            original_id,
            remix_id,
            "derived_from",
            1.0,
            "manual",
            Some(&extra.to_string()),
        )
        .await
        .unwrap();

        let shown = musiclib_rs::player::library::credits_json(&db, remix_id)
            .await
            .unwrap();
        assert_eq!(shown["inherited"].as_array().unwrap().len(), 2);

        let summaries = entry_summaries(&db, &[remix_id]).await.unwrap();
        let summary = &summaries[&remix_id];
        let credits = load(&db, &[summary])
            .await
            .unwrap()
            .remove(&remix_id)
            .unwrap();
        assert_eq!(
            resolved_json(&db, summary, &credits).await.unwrap(),
            json!([])
        );
        assert_eq!(subtitle(&credits), None);
    }

    #[tokio::test]
    async fn artist_credits_keep_roles_names_order_and_source_evidence() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let track = ("musicbrainz", "https://musicbrainz.org/recording/track");
        let video = ("youtube", "https://www.youtube.com/watch?v=video");
        let cover = ("local", "local://cover");
        let singer = ("musicbrainz", "https://musicbrainz.org/artist/singer");
        let singer_sp = ("spotify", "https://open.spotify.com/artist/singer");
        let guest = ("musicbrainz", "https://musicbrainz.org/artist/guest");
        let uploader = ("youtube", "https://www.youtube.com/@uploader");
        let track_id = entry(&db, EntryType::Track, track, "Song").await;
        let video_id = entry(&db, EntryType::Track, video, "Song MV").await;
        let cover_id = entry(&db, EntryType::Track, cover, "Cover").await;
        let singer_id = entry(&db, EntryType::Artist, singer, "Singer").await;
        let singer_sp_id = entry(&db, EntryType::Artist, singer_sp, "Singer SP").await;
        let guest_id = entry(&db, EntryType::Artist, guest, "Guest").await;
        entry(&db, EntryType::Artist, uploader, "Channel").await;
        db.upsert_relation(track_id, video_id, "same_identity", 1.0, "test", None)
            .await
            .unwrap();
        db.upsert_relation(singer_id, singer_sp_id, "same_identity", 1.0, "test", None)
            .await
            .unwrap();
        db.upsert_relation(track_id, cover_id, "cover", 1.0, "test", None)
            .await
            .unwrap();

        // Deliberately insert the guest first; source ordering must win.
        contribute(
            &db,
            track,
            guest,
            "listed_artist",
            true,
            json!({"index": 1, "credited_name": "Guest"}),
        )
        .await;
        contribute(
            &db,
            track,
            singer,
            "listed_artist",
            true,
            json!({"index": 0, "credited_name": "Character", "joinphrase": " feat. "}),
        )
        .await;
        contribute(
            &db,
            track,
            singer,
            "instrument",
            false,
            json!({"attributes": ["guitar"], "direction": "backward"}),
        )
        .await;
        contribute(&db, video, uploader, "uploader", true, Value::Null).await;
        // Two source pairs for one artist retain distinct claims and one ID.
        contribute(&db, video, singer_sp, "vocal", false, Value::Null).await;
        contribute(&db, cover, guest, "vocal", false, Value::Null).await;
        // Historical bad rows point at non-artists; do not export them.
        contribute(&db, track, cover, "listed_artist", true, Value::Null).await;

        let summaries = entry_summaries(&db, &[track_id, video_id, cover_id, singer_id])
            .await
            .unwrap();
        let entries: Vec<_> = summaries.values().collect();
        let credits = load(&db, &entries).await.unwrap();
        let rows = json(&credits[&track_id]);
        assert_eq!(rows.as_array().unwrap().len(), 5);
        assert_eq!(rows, json(&credits[&video_id]));
        assert_eq!(rows[0]["name"], "Character");
        assert_eq!(rows[0]["credited_name"], "Character");
        assert_eq!(rows[0]["artist"]["title"], "Singer");
        assert_eq!(rows[0]["artist"]["store_id"], singer_id.to_string());
        assert_eq!(rows[0]["artist"]["canonical_url"], singer.1);
        assert_eq!(rows[0]["artist"]["urls"].as_array().unwrap().len(), 2);
        assert_eq!(
            rows[0]["source"],
            json!({"source": track.0, "identifier": track.1})
        );
        assert_eq!(rows[0]["artist_source"]["identifier"], singer.1);
        assert_eq!(rows[0]["role"], "listed_artist");
        assert_eq!(rows[0]["main_artist"], true);
        assert_eq!(rows[0]["renamed"], false);
        assert_eq!(rows[1]["artist"]["store_id"], guest_id.to_string());
        assert_eq!(rows[2]["extra"]["attributes"], json!(["guitar"]));
        assert_eq!(rows[2]["main_artist"], false);
        assert_eq!(rows[3]["role"], "uploader");
        assert_eq!(rows[3]["credited_name"], Value::Null);
        assert_eq!(rows[4]["artist"]["store_id"], singer_id.to_string());
        assert_eq!(rows[4]["artist_source"]["identifier"], singer_sp.1);
        assert_eq!(
            subtitle(&credits[&track_id]).as_deref(),
            Some("Character feat. Guest")
        );
        assert_eq!(json(&credits[&cover_id]).as_array().unwrap().len(), 1);
        assert_eq!(json(&credits[&cover_id])[0]["role"], "vocal");
        assert!(subtitle(&credits[&cover_id]).is_none());
        assert!(!credits.contains_key(&singer_id));

        // Overrides on either soft-linked member apply to that work only,
        // without replacing the provider's original credited-name evidence.
        db.set_credit_display_name(
            video_id,
            &[track_id, video_id],
            singer_sp_id,
            &[singer_id, singer_sp_id],
            Some("Chosen name"),
        )
        .await
        .unwrap();
        let credits = load(&db, &entries).await.unwrap();
        let rows = json(&credits[&track_id]);
        assert_eq!(rows[0]["name"], "Chosen name");
        assert_eq!(rows[0]["renamed"], true);
        assert_eq!(rows[0]["credited_name"], "Character");
        assert_eq!(rows[4]["name"], "Chosen name");
        assert_eq!(json(&credits[&cover_id])[0]["name"], "Guest");
    }

    #[tokio::test]
    async fn artist_credits_support_legacy_rows_and_empty_entries() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let video = ("youtube", "https://www.youtube.com/watch?v=video");
        let uploader = ("youtube", "https://www.youtube.com/@uploader");
        let video_id = entry(&db, EntryType::Track, video, "Video").await;
        let empty_id = entry(&db, EntryType::Release, ("local", "local://empty"), "Empty").await;
        entry(&db, EntryType::Artist, uploader, "Channel").await;
        contribute(&db, video, uploader, "uploader", true, Value::Null).await;
        let summaries = entry_summaries(&db, &[video_id, empty_id]).await.unwrap();
        let credits = load(&db, &summaries.values().collect::<Vec<_>>())
            .await
            .unwrap();
        assert_eq!(json(&credits[&video_id])[0]["name"], "Channel");
        assert_eq!(json(&credits[&video_id])[0]["extra"], Value::Null);
        assert_eq!(subtitle(&credits[&video_id]).as_deref(), Some("Channel"));
        assert_eq!(json(&credits[&empty_id]), json!([]));
        assert!(subtitle(&credits[&empty_id]).is_none());
    }

    /// The user's edits reach NRS: hidden credits are gone, added ones say
    /// so, and the subtitle credits the added artist over the uploader.
    #[tokio::test]
    async fn credit_edits_apply_with_their_origin() {
        use musiclib_rs::musicdb::CreditKey;

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let video = ("youtube", "https://www.youtube.com/watch?v=video");
        let recording = ("musicbrainz", "https://musicbrainz.org/recording/r");
        let uploader = ("youtube", "https://www.youtube.com/@uploader");
        let singer = ("musicbrainz", "https://musicbrainz.org/artist/singer");
        let guest = ("musicbrainz", "https://musicbrainz.org/artist/guest");
        let id = entry(&db, EntryType::Track, video, "Video").await;
        entry(&db, EntryType::Artist, uploader, "Channel").await;
        entry(&db, EntryType::Artist, singer, "Singer").await;
        entry(&db, EntryType::Artist, guest, "Guest").await;
        contribute(&db, video, uploader, "uploader", true, Value::Null).await;
        let key = |artist: (&str, &str), role: &str| CreditKey {
            source: video.0.into(),
            identifier: video.1.into(),
            artist_source: artist.0.into(),
            artist_identifier: artist.1.into(),
            role: role.into(),
        };
        let load_one = async || {
            let summaries = entry_summaries(&db, &[id]).await.unwrap();
            load(&db, &[&summaries[&id]])
                .await
                .unwrap()
                .remove(&id)
                .unwrap()
        };
        let original = json(&load_one().await);
        assert_eq!(original[0]["origin"], "provider");

        db.add_credit(&key(singer, "listed_artist"), true)
            .await
            .unwrap();
        assert_eq!(subtitle(&load_one().await).as_deref(), Some("Singer"));
        let hidden = [key(uploader, "uploader")];
        db.set_credits_hidden(&hidden, true).await.unwrap();
        let credits = load_one().await;
        assert_eq!(subtitle(&credits).as_deref(), Some("Singer"));
        let rows = json(&credits);
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["origin"], "manual");
        assert_eq!(rows[0]["role"], "listed_artist");
        assert_eq!(rows[0]["main_artist"], true);
        assert_eq!(rows[0]["source"]["identifier"], video.1);
        assert_eq!(rows[0]["artist_source"]["identifier"], singer.1);

        // Beside a source that lists artists, the added one follows them.
        db.upsert_stub_pair(recording.0, recording.1, id, None, None)
            .await
            .unwrap();
        contribute(&db, recording, guest, "listed_artist", true, Value::Null).await;
        assert_eq!(
            subtitle(&load_one().await).as_deref(),
            Some("Guest, Singer")
        );
        db.set_credits_hidden(
            &[CreditKey {
                source: recording.0.into(),
                identifier: recording.1.into(),
                ..key(guest, "listed_artist")
            }],
            true,
        )
        .await
        .unwrap();

        db.set_credits_hidden(&hidden, false).await.unwrap();
        db.remove_added_credits(&[key(singer, "listed_artist")])
            .await
            .unwrap();
        assert_eq!(json(&load_one().await), original);
    }

    /// What NRS reads: roles in one vocabulary, who is featured or a voice,
    /// who belongs to a credited group, and credits stated as text.
    #[tokio::test]
    async fn credits_say_roles_billing_and_groups() {
        use musiclib_rs::{
            musicdb::CreditKey,
            providers::types::{EntrySpecificData, GroupMember, TextCredit},
        };

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let video = ("youtube", "https://www.youtube.com/watch?v=video");
        let recording = ("musicbrainz", "https://musicbrainz.org/recording/r");
        let band = ("musicbrainz", "https://musicbrainz.org/artist/band");
        let character = ("musicbrainz", "https://musicbrainz.org/artist/character");
        let actor = ("musicbrainz", "https://musicbrainz.org/artist/actor");
        let gom = ("musicbrainz", "https://musicbrainz.org/artist/gom");
        let id = entry(&db, EntryType::Track, recording, "Song").await;
        let line = |role: &str, name: &str| TextCredit {
            role: role.into(),
            name: name.into(),
        };
        let data = EntrySpecificData::Track {
            duration_ms: vec![],
            positions: Default::default(),
            songs: vec![],
            credits: vec![
                line("Composer, Lyricist", "GOM"),
                line("Stringarranger", "Shito"),
                line("Main Artist", "Band"),
            ],
        };
        db.upsert_pair(video.0, video.1, id, None, &data, None)
            .await
            .unwrap();
        let band_id = entry(&db, EntryType::Artist, band, "Band").await;
        entry(&db, EntryType::Artist, character, "Character").await;
        entry(&db, EntryType::Artist, actor, "Actor").await;
        let gom_id = entry(&db, EntryType::Artist, gom, "Gom").await;
        let member = |id: &str, name: &str| GroupMember {
            identifier: id.into(),
            name: name.into(),
        };
        let members = EntrySpecificData::Artist {
            members: vec![
                member(gom.1, "Gom"),
                member("https://musicbrainz.org/artist/shito", "shito"),
            ],
        };
        db.upsert_pair(band.0, band.1, band_id, None, &members, None)
            .await
            .unwrap();
        for (i, (artist, joinphrase)) in [(band, " feat. "), (character, "(CV."), (actor, ")")]
            .into_iter()
            .enumerate()
        {
            let extra = json!({"index": i, "joinphrase": joinphrase});
            contribute(&db, recording, artist, "listed_artist", true, extra).await;
        }
        contribute(&db, recording, gom, "arranger", false, Value::Null).await;

        let summaries = entry_summaries(&db, &[id]).await.unwrap();
        let credits = load(&db, &[&summaries[&id]]).await.unwrap();
        let rows = resolved_json(&db, &summaries[&id], &credits[&id])
            .await
            .unwrap();
        let shown: Vec<_> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                let roles: Vec<_> = r["roles"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|role| role["role"].as_str().unwrap())
                    .collect();
                (
                    r["name"].as_str().unwrap(),
                    roles.join("+"),
                    r["billing"].as_str(),
                    r["member_of"].as_array().unwrap().len(),
                    r["origin"].as_str().unwrap(),
                )
            })
            .collect();
        let row = |name, roles: &str, billing, groups, origin| {
            (name, roles.to_owned(), billing, groups, origin)
        };
        assert_eq!(
            shown,
            [
                row("Band", "", Some("main"), 0, "provider"),
                row("Character", "", Some("featured"), 0, "provider"),
                row("Actor", "", Some("voice"), 0, "provider"),
                row("Gom", "arranger", None, 1, "provider"),
                row("GOM", "composer+lyricist", None, 1, "text"),
                row("Shito", "instrument arranger", None, 1, "text"),
            ]
        );
        assert_eq!(rows[3]["member_of"], json!([band_id.to_string()]));
        assert_eq!(rows[4]["artist"]["store_id"], gom_id.to_string());
        assert_eq!(rows[5]["artist"], Value::Null);
        assert_eq!(rows[5]["roles"][0]["attributes"], json!(["strings"]));

        // With all of a member's own credits hidden, the text doesn't bring
        // them back through the group.
        let hidden = ["arranger", "composer"].map(|role| CreditKey {
            source: recording.0.into(),
            identifier: recording.1.into(),
            artist_source: gom.0.into(),
            artist_identifier: gom.1.into(),
            role: role.into(),
        });
        db.set_credits_hidden(&hidden, true).await.unwrap();
        let credits = load(&db, &[&summaries[&id]]).await.unwrap();
        let rows = resolved_json(&db, &summaries[&id], &credits[&id])
            .await
            .unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 5);
        assert_eq!(rows[3]["name"], "GOM");
        assert_eq!(
            rows[3]["roles"],
            json!([{ "role": "lyricist", "known": true }])
        );
    }

    /// A description's credit reaches NRS only while nothing else states
    /// the role, and not from a weak label.
    #[tokio::test]
    async fn credits_read_from_descriptions_are_listed() {
        use musiclib_rs::musicdb::DescriptionCredit;

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let video = ("youtube", "https://youtu.be/video");
        let singer = ("youtube", "https://www.youtube.com/@singer");
        let id = entry(&db, EntryType::Track, video, "Song").await;
        let singer_id = entry(&db, EntryType::Artist, singer, "Singer").await;
        contribute(&db, video, singer, "uploader", true, Value::Null).await;
        let line = |role: &str, name: &str, weak: bool| DescriptionCredit {
            source: video.0.into(),
            identifier: video.1.into(),
            role: role.into(),
            name: name.into(),
            artist: None,
            label: String::new(),
            line: String::new(),
            weak,
        };
        let lines = [
            line("vocal", "Singer", false),
            line("lyricist", "Stranger", false),
            line("composer", "Band", true),
        ];
        db.add_description_credits(&lines, &[], "test", 0)
            .await
            .unwrap();
        let rows = async || {
            let summaries = entry_summaries(&db, &[id]).await.unwrap();
            let credits = load(&db, &[&summaries[&id]]).await.unwrap();
            let rows = resolved_json(&db, &summaries[&id], &credits[&id])
                .await
                .unwrap();
            let Value::Array(mut rows) = rows else {
                panic!("not a list")
            };
            rows.retain(|r| r["origin"] == "description");
            rows
        };
        let shown = rows().await;
        assert_eq!(shown.len(), 2, "{shown:?}");
        let vocal = shown.iter().find(|r| r["role"] == "vocal").unwrap();
        assert_eq!(vocal["artist"]["store_id"], singer_id.to_string());
        assert_eq!(vocal["roles"], json!([{"role": "vocal", "known": true}]));
        assert_eq!(vocal["source"]["identifier"], video.1);
        let lyrics = shown.iter().find(|r| r["role"] == "lyricist").unwrap();
        assert_eq!(lyrics["artist"], Value::Null);

        contribute(&db, video, singer, "vocal", false, Value::Null).await;
        let shown = rows().await;
        assert!(shown.iter().all(|r| r["role"] != "vocal"), "{shown:?}");
    }
}
