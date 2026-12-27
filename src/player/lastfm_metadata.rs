//! Scrobble names and duration come from a single catalog pair, never a video's
//! title or uploader. Spotify wins over MusicBrainz within the played identity.
//! A recording MBID can supplement these from the same identity; edition-group
//! relatives (covers, live takes, instrumentals) are excluded.

use crate::{
    musicdb::{AliasRow, ContribRow, MusicDb},
    providers::backends::musicbrainz::canonicalize::match_recording_url,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Metadata {
    pub artist: String,
    pub track: String,
    pub album: Option<String>,
    /// Optional for compatibility with existing frozen outbox payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mbid: Option<String>,
    pub duration_seconds: f64,
    pub source: String,
    pub identifier: String,
}

impl Metadata {
    pub fn threshold(&self) -> Option<f64> {
        (self.duration_seconds.is_finite() && self.duration_seconds > 30.0)
            .then(|| (self.duration_seconds / 2.0).min(240.0))
    }

    pub fn eligible(&self, listened: f64) -> bool {
        listened.is_finite() && self.threshold().is_some_and(|limit| listened >= limit)
    }
}

fn name(aliases: &[AliasRow], source: &str, identifier: &str) -> Option<String> {
    aliases
        .iter()
        .filter(|a| a.source == source && a.identifier == identifier)
        .filter(|a| !a.name.trim().is_empty())
        .min_by_key(|a| (!a.primary_alias, &a.name))
        .map(|a| a.name.trim().to_owned())
}

pub async fn resolve(db: &MusicDb, entry_id: i64) -> anyhow::Result<Option<Metadata>> {
    let members = super::entries::component_members(db, entry_id).await?;
    let mut sources = db.source_rows_by_entry_ids(&members).await?;
    // Main artists the user added to any source of the song stand in for a
    // catalog pair's own, when it lists none (or the user hid them).
    let pairs: Vec<_> = sources
        .iter()
        .map(|s| (s.source.clone(), s.identifier.clone()))
        .collect();
    let mut credits_by_pair: HashMap<(String, String), Vec<ContribRow>> = HashMap::new();
    let mut added = Vec::new();
    for c in db.credit_rows_for_track_pairs(&pairs).await? {
        // Other MusicBrainz performance relationships are not the recording's
        // listed artist. In particular, never substitute a composer/uploader.
        if !c.main_artist || c.role != "listed_artist" {
            continue;
        }
        if c.manual {
            added.push(c);
        } else {
            let pair = (c.source.clone(), c.identifier.clone());
            credits_by_pair.entry(pair).or_default().push(c);
        }
    }
    sources.retain(|s| matches!(s.source.as_str(), "spotify" | "musicbrainz"));
    sources.sort_by(|a, b| {
        (a.source != "spotify", &a.identifier).cmp(&(b.source != "spotify", &b.identifier))
    });
    // A Spotify metadata preference must not hide a linked recording MBID.
    // Only recording URLs qualify: artist, work, release and release-track
    // identifiers refer to different MusicBrainz entities.
    let linked_mbid = sources
        .iter()
        .filter(|s| s.source == "musicbrainz")
        .filter_map(|s| match_recording_url(&s.identifier))
        .min()
        .map(str::to_owned);
    // Stable: a pair listing its own artists comes before one borrowing them.
    sources
        .sort_by_key(|s| !credits_by_pair.contains_key(&(s.source.clone(), s.identifier.clone())));
    for source in sources {
        let Some(ms) = source.duration_ms.iter().copied().filter(|&d| d > 0).max() else {
            continue;
        };
        let pair = (source.source.clone(), source.identifier.clone());
        let aliases = db.alias_rows_for_pairs(std::slice::from_ref(&pair)).await?;
        let Some(track) = name(&aliases, &pair.0, &pair.1) else {
            continue;
        };
        let mut credits = credits_by_pair.remove(&pair).unwrap_or_default();
        credits.sort_by_key(|c| {
            let extra: serde_json::Value = c
                .extra
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            (extra["index"].as_i64().unwrap_or(i64::MAX), c.id)
        });
        let Some(credit) = credits.first().or(added.first()) else {
            continue;
        };
        let extra: serde_json::Value = credit
            .extra
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let artist_aliases = db
            .alias_rows_for_pairs(&[(
                credit.artist_source.clone(),
                credit.artist_identifier.clone(),
            )])
            .await?;
        let artist = extra["credited_name"]
            .as_str()
            .filter(|n| !n.trim().is_empty())
            .map(|n| n.trim().to_owned())
            .or_else(|| {
                name(
                    &artist_aliases,
                    &credit.artist_source,
                    &credit.artist_identifier,
                )
            });
        let Some(artist) = artist else { continue };
        // Album is optional. Only use a release containing this exact catalog
        // pair, not an arbitrary album/playlist from a linked provider.
        let mut parents = db
            .child_rows_for_child_pairs(std::slice::from_ref(&pair))
            .await?;
        parents.retain(|p| p.parent_source == pair.0);
        parents.sort_by(|a, b| a.parent_identifier.cmp(&b.parent_identifier));
        let mut album = None;
        for parent in parents {
            let pp = (parent.parent_source, parent.parent_identifier);
            let rows = db.source_rows_for_pairs(std::slice::from_ref(&pp)).await?;
            let ids: Vec<_> = rows.iter().map(|r| r.entry_id).collect();
            if !db
                .entry_rows_by_ids(&ids)
                .await?
                .iter()
                .any(|e| e.entry_type == "release")
            {
                continue;
            }
            album = name(
                &db.alias_rows_for_pairs(std::slice::from_ref(&pp)).await?,
                &pp.0,
                &pp.1,
            );
            if album.is_some() {
                break;
            }
        }
        return Ok(Some(Metadata {
            artist,
            track,
            album,
            mbid: (pair.0 == "musicbrainz")
                .then(|| match_recording_url(&pair.1).map(str::to_owned))
                .flatten()
                .or_else(|| linked_mbid.clone()),
            duration_seconds: ms as f64 / 1000.0,
            source: pair.0,
            identifier: pair.1,
        }));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::types::{Alias, Contribution, EntrySpecificData, EntryType};

    const RECORDING: &str =
        "https://musicbrainz.org/recording/1c75e623-32dc-4e2d-82d2-72d966cbe82b";
    const COVER: &str = "https://musicbrainz.org/recording/cfe0e8fb-2e0d-4a8c-81bb-5448cbc3d391";

    fn metadata(duration: f64) -> Metadata {
        Metadata {
            artist: "Singer".into(),
            track: "Song".into(),
            album: None,
            mbid: None,
            duration_seconds: duration,
            source: "spotify".into(),
            identifier: "track".into(),
        }
    }

    #[test]
    fn lastfm_threshold_boundaries() {
        assert!(!metadata(30.0).eligible(30.0));
        assert!(!metadata(31.0).eligible(15.49));
        assert!(metadata(31.0).eligible(15.5));
        assert!(!metadata(180.0).eligible(89.9));
        assert!(metadata(180.0).eligible(90.0));
        assert!(!metadata(900.0).eligible(239.9));
        assert!(metadata(900.0).eligible(240.0));
        assert!(!metadata(f64::NAN).eligible(500.0));
    }

    async fn pair(db: &MusicDb, id: i64, source: &str, url: &str, title: &str, ms: i64) {
        db.upsert_pair(
            source,
            url,
            id,
            None,
            &EntrySpecificData::Track {
                duration_ms: vec![ms],
                positions: Default::default(),
                songs: vec![],
                credits: vec![],
            },
            None,
        )
        .await
        .unwrap();
        db.insert_aliases_for_pair(
            source,
            url,
            &[Alias {
                name: title.into(),
                primary: true,
                ..Default::default()
            }],
            None,
        )
        .await
        .unwrap();
    }

    async fn artist(db: &MusicDb, source: &str, track: &str, who: &str) {
        let id = db.insert_entry(Some(EntryType::Artist)).await.unwrap();
        db.upsert_pair(
            source,
            "artist",
            id,
            None,
            &EntrySpecificData::Artist { members: vec![] },
            None,
        )
        .await
        .unwrap();
        db.insert_aliases_for_pair(
            source,
            "artist",
            &[Alias {
                name: who.into(),
                primary: true,
                ..Default::default()
            }],
            None,
        )
        .await
        .unwrap();
        db.insert_contribution(
            source,
            track,
            source,
            "artist",
            &Contribution {
                role: "listed_artist".into(),
                main_artist: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn credit_edits_change_the_scrobbled_artist() {
        use crate::musicdb::CreditKey;

        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let id = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        pair(&db, id, "youtube", "video", "Song MV", 190000).await;
        pair(&db, id, "spotify", "track", "Song", 190000).await;
        artist(&db, "spotify", "track", "Wrong Singer").await;
        let right = db.insert_entry(Some(EntryType::Artist)).await.unwrap();
        pair(&db, right, "musicbrainz", "right", "Right Singer", 1).await;
        let key = |source: &str, identifier: &str, artist: (&str, &str)| CreditKey {
            source: source.into(),
            identifier: identifier.into(),
            artist_source: artist.0.into(),
            artist_identifier: artist.1.into(),
            role: "listed_artist".into(),
        };
        let wrong = key("spotify", "track", ("spotify", "artist"));
        // Added to the video, while the names come from Spotify.
        let added = key("youtube", "video", ("musicbrainz", "right"));

        db.set_credits_hidden(std::slice::from_ref(&wrong), true)
            .await
            .unwrap();
        assert_eq!(resolve(&db, id).await.unwrap(), None);
        db.add_credit(&added, true).await.unwrap();
        let resolved = resolve(&db, id).await.unwrap().unwrap();
        assert_eq!(resolved.artist, "Right Singer");
        assert_eq!(resolved.source, "spotify");
        db.set_credits_hidden(&[wrong], false).await.unwrap();
        db.remove_added_credits(&[added]).await.unwrap();
        assert_eq!(
            resolve(&db, id).await.unwrap().unwrap().artist,
            "Wrong Singer"
        );
    }

    #[tokio::test]
    async fn prefers_coherent_spotify_metadata_and_falls_back_to_musicbrainz() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let id = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        pair(
            &db,
            id,
            "youtube",
            "video",
            "Singer – Song [Official MV]",
            220000,
        )
        .await;
        assert_eq!(
            resolve(&db, id).await.unwrap(),
            None,
            "never guess from video titles"
        );
        pair(&db, id, "musicbrainz", RECORDING, "MB Song", 180000).await;
        artist(&db, "musicbrainz", RECORDING, "MB Singer").await;
        assert_eq!(
            resolve(&db, id).await.unwrap().unwrap().source,
            "musicbrainz"
        );
        pair(&db, id, "spotify", "track", "Spotify Song", 190000).await;
        assert_eq!(
            resolve(&db, id).await.unwrap().unwrap().source,
            "musicbrainz",
            "incomplete Spotify credit falls back"
        );
        artist(&db, "spotify", "track", "Spotify Singer").await;
        let resolved = resolve(&db, id).await.unwrap().unwrap();
        assert_eq!(resolved.mbid.as_deref(), match_recording_url(RECORDING));
        assert_eq!(
            (
                resolved.track.as_str(),
                resolved.artist.as_str(),
                resolved.duration_seconds
            ),
            ("Spotify Song", "Spotify Singer", 190.0)
        );
    }

    #[tokio::test]
    async fn follows_identity_links_but_preserves_cover_and_instrumental_metadata() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let video = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        let spotify = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        let musicbrainz = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        let cover = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        pair(&db, video, "youtube", "mv", "Song [Official MV]", 200000).await;
        pair(&db, spotify, "spotify", "original", "Song", 180000).await;
        artist(&db, "spotify", "original", "Original singer").await;
        pair(
            &db,
            musicbrainz,
            "musicbrainz",
            RECORDING,
            "MB Song",
            180000,
        )
        .await;
        db.upsert_relation(spotify, musicbrainz, "same_identity", 1.0, "manual", None)
            .await
            .unwrap();
        db.upsert_relation(video, spotify, "same_identity", 1.0, "manual", None)
            .await
            .unwrap();
        db.upsert_relation(spotify, cover, "cover", 1.0, "manual", None)
            .await
            .unwrap();
        let resolved = resolve(&db, video).await.unwrap().unwrap();
        assert_eq!(resolved.track, "Song");
        assert_eq!(resolved.mbid.as_deref(), match_recording_url(RECORDING));
        assert_eq!(
            resolve(&db, cover).await.unwrap(),
            None,
            "never borrow the original's metadata for a cover"
        );
        pair(&db, cover, "musicbrainz", COVER, "Song (cover)", 190000).await;
        artist(&db, "musicbrainz", COVER, "Cover singer").await;
        let resolved = resolve(&db, cover).await.unwrap().unwrap();
        assert_eq!(resolved.artist, "Cover singer");
        assert_eq!(resolved.mbid.as_deref(), match_recording_url(COVER));
        let instrumental = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        db.set_edition_derivation(spotify, instrumental, Some("instrumental"))
            .await
            .unwrap();
        assert_eq!(resolve(&db, instrumental).await.unwrap(), None);
    }

    #[tokio::test]
    async fn omits_non_recording_ids_and_never_borrows_another_editions_mbid() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let instrumental = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        let original = db.insert_entry(Some(EntryType::Track)).await.unwrap();
        pair(
            &db,
            instrumental,
            "spotify",
            "instrumental",
            "Song (Instrumental)",
            180000,
        )
        .await;
        artist(&db, "spotify", "instrumental", "Singer").await;
        pair(&db, original, "musicbrainz", RECORDING, "Song", 180000).await;
        db.set_edition_derivation(original, instrumental, Some("instrumental"))
            .await
            .unwrap();
        for kind in ["artist", "release", "work", "track"] {
            let identifier =
                format!("https://musicbrainz.org/{kind}/1c75e623-32dc-4e2d-82d2-72d966cbe82b");
            pair(
                &db,
                instrumental,
                "musicbrainz",
                &identifier,
                "Unrelated entity",
                180000,
            )
            .await;
        }
        assert_eq!(
            resolve(&db, instrumental).await.unwrap().unwrap().mbid,
            None
        );
    }
}
