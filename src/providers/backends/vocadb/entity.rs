//! A page of the local copy as the importer takes it.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
};

use super::{
    EXTERNAL_TYPE_ARTIST, EXTERNAL_TYPE_SONG_ORIGINAL, Site,
    links::VideoService,
    mirror::{Artist, Mirror, Name, Song, SongArtist},
    roles::{self, Facts, Inherited},
};
use crate::providers::{
    StatedRecording,
    types::{
        Alias, CachedChildSource, ChildRef, Contribution, EntityResult, EntrySpecificData,
        EntryType, ExternalSources,
    },
};

/// Song types that keep the original's words and tune.
const SAME_WRITING: &[&str] = &[
    "Cover",
    "Remix",
    "Instrumental",
    "Remaster",
    "MusicPV",
    "Live",
    "ShortVersion",
];

/// The relation a song of `song_type` has to its original version.
fn original_kind(song_type: &str) -> Option<&'static str> {
    match song_type {
        "Cover" => Some("cover"),
        "Remix" => Some("remix"),
        "Arrangement" | "Rearrangement" => Some("arrangement"),
        _ => None,
    }
}

fn aliases(site: Site, names: &[Name]) -> Vec<Alias> {
    names
        .iter()
        .enumerate()
        .map(|(i, n)| Alias {
            name: n.name.clone(),
            source: site.source().into(),
            locale: n.locale.clone(),
            primary: i == 0,
            ..Default::default()
        })
        .collect()
}

/// The page and the videos that are its recording's official uploads. A
/// reprint links itself to the page when it is fetched
/// (`FetchProvider::resolve_external_source`), but isn't brought in by it.
fn song_sources(mirror: &Mirror, site: Site, song: &Song) -> rusqlite::Result<ExternalSources> {
    let mut sources: ExternalSources = [(
        site.source().into(),
        HashSet::from([site.song_url(song.id)]),
    )]
    .into();
    for pv in &song.pvs {
        if pv.pv_type != "Original" || !song.is_recording(pv) {
            continue;
        }
        let Some(service) = VideoService::from_site_name(&pv.service) else {
            continue;
        };
        if mirror.song_of_video(site, service, &pv.id)? == Some(song.id) {
            sources
                .0
                .entry(service.source().into())
                .or_default()
                .insert(service.url(&pv.id));
        }
    }
    Ok(sources)
}

/// A song's credits, one per artist page, and what is needed to read them.
struct Credit {
    id: i64,
    credited_name: String,
    artist: Artist,
    roles: String,
    facts: Facts,
}

/// `roles` of two rows naming one artist.
fn join_roles(a: &str, b: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in a.split(", ").chain(b.split(", ")) {
        if part != "Default" && !parts.contains(&part) {
            parts.push(part);
        }
    }
    if parts.is_empty() {
        "Default".into()
    } else {
        parts.join(", ")
    }
}

fn credits(mirror: &Mirror, site: Site, song: &Song) -> rusqlite::Result<Vec<Credit>> {
    // By the id the row names; the artist is the voice it counts for.
    let mut artists: HashMap<i64, Artist> = HashMap::new();
    for row in &song.artists {
        if let Some(id) = row.id
            && !artists.contains_key(&id)
        {
            let artist = mirror.voice(site, id)?.unwrap_or_else(|| Artist {
                id,
                ..Default::default()
            });
            artists.insert(id, artist);
        }
    }
    let kind = |row: &SongArtist| {
        row.id
            .and_then(|id| artists.get(&id))
            .map_or("", |a| a.artist_type.as_str())
    };
    let has = |row: &SongArtist, role: &str| row.roles.split(", ").any(|r| r == role);
    let default_of =
        |row: &SongArtist, kind_is: &str| row.roles == "Default" && kind(row) == kind_is;
    let base = Facts {
        song_type: song.song_type.clone(),
        sole_producer: song
            .artists
            .iter()
            .filter(|a| default_of(a, "Producer"))
            .count()
            == 1,
        composer_stated: song.artists.iter().any(|a| has(a, "Composer")),
        lyricist_stated: song
            .artists
            .iter()
            .any(|a| has(a, "Lyricist") || default_of(a, "Lyricist")),
        arranger_stated: song.artists.iter().any(|a| has(a, "Arranger")),
        default_singer: song
            .artists
            .iter()
            .any(|a| a.roles == "Default" && roles::is_singer_type(kind(a))),
        ..Default::default()
    };

    let mut out: Vec<Credit> = Vec::new();
    for row in &song.artists {
        // A name without a page is no artist entry.
        let Some(id) = row.id.map(|id| artists[&id].id) else {
            continue;
        };
        if let Some(seen) = out.iter_mut().find(|c| c.id == id) {
            seen.roles = join_roles(&seen.roles, &row.roles);
            seen.facts.support &= row.support;
            continue;
        }
        let artist = artists[&row.id.unwrap_or(id)].clone();
        out.push(Credit {
            id,
            credited_name: row.name.clone(),
            roles: row.roles.clone(),
            facts: Facts {
                artist_type: artist.artist_type.clone(),
                support: row.support,
                ..base.clone()
            },
            artist,
        });
    }
    Ok(out)
}

/// The first version of `song`, following `originalVersion`.
fn root_original(mirror: &Mirror, site: Site, song: &Song) -> rusqlite::Result<Option<Song>> {
    let mut seen = HashSet::from([song.id]);
    let mut root: Option<Song> = None;
    let mut next = song.original;
    while let Some(id) = next {
        if !seen.insert(id) {
            break;
        }
        let Some(found) = mirror.song(site, id)? else {
            break;
        };
        next = found.original;
        root = Some(found);
    }
    Ok(root)
}

/// Adds the original's writers a cover's page doesn't name itself. Only
/// writers: its arranger and singers did not make this recording.
fn inherit_writers(
    mirror: &Mirror,
    site: Site,
    song: &Song,
    own: &mut Vec<Credit>,
) -> rusqlite::Result<()> {
    if !SAME_WRITING.contains(&song.song_type.as_str()) {
        return Ok(());
    }
    let Some(root) = root_original(mirror, site, song)? else {
        return Ok(());
    };
    let theirs = credits(mirror, site, &root)?;
    for writer in ["composer", "lyricist"] {
        if writer == "lyricist" && song.song_type == "Instrumental" {
            continue;
        }
        let named_here = own.iter().any(|c| {
            roles::read(site, &c.roles, &c.facts)
                .iter()
                .any(|r| r.known && r.role == writer)
        });
        if named_here {
            continue;
        }
        // What the original states, else what its lone producer's `Default`
        // reads as.
        let read: Vec<(&Credit, bool)> = theirs
            .iter()
            .filter_map(|c| {
                roles::read(site, &c.roles, &c.facts)
                    .into_iter()
                    .find(|r| r.known && r.role == writer)
                    .map(|r| (c, r.guessed))
            })
            .collect();
        for (credit, guessed) in read {
            // A `Lyricist`-type artist's `Default` counts as stated there.
            let guessed = guessed && credit.artist.artist_type != "Lyricist";
            let inherited = Inherited {
                role: writer.into(),
                guessed,
            };
            let at = match own.iter().position(|c| c.id == credit.id) {
                Some(at) => at,
                None => {
                    own.push(Credit {
                        id: credit.id,
                        credited_name: credit.credited_name.clone(),
                        artist: credit.artist.clone(),
                        roles: roles::INHERITED.into(),
                        facts: Facts {
                            artist_type: credit.artist.artist_type.clone(),
                            song_type: song.song_type.clone(),
                            ..Default::default()
                        },
                    });
                    own.len() - 1
                }
            };
            own[at].facts.inherit.push(inherited);
            own[at].facts.inherited_from = Some(site.song_url(root.id));
        }
    }
    Ok(())
}

fn artist_ref(mirror: &Mirror, site: Site, credit: &Credit) -> rusqlite::Result<ChildRef> {
    let mut sources: ExternalSources = [(
        site.source().into(),
        HashSet::from([site.artist_url(credit.id)]),
    )]
    .into();
    for (source, urls) in mirror.profiles(site, &credit.artist)? {
        sources.0.insert(Cow::Borrowed(source), urls);
    }
    let name = credit
        .artist
        .names
        .first()
        .map_or(&credit.credited_name, |n| &n.name)
        .clone();
    let mut extra = serde_json::to_value(&credit.facts).expect("plain data serializes");
    extra["credited_name"] = serde_json::json!(credit.credited_name);
    Ok(ChildRef {
        entry_type: EntryType::Artist,
        external_type: EXTERNAL_TYPE_ARTIST.into(),
        sources,
        name: Some(name),
        contributions: vec![Contribution {
            role: credit.roles.clone(),
            main_artist: false,
            source: site.source().into(),
            extra,
        }],
        ..Default::default()
    })
}

/// What a song page says about its recording.
pub(super) fn stated(
    mirror: &Mirror,
    site: Site,
    id: i64,
) -> rusqlite::Result<Option<StatedRecording>> {
    let Some(song) = mirror.song(site, id)? else {
        return Ok(None);
    };
    let mut out = StatedRecording {
        duration_ms: (song.length > 0).then(|| song.length * 1000),
        titles: song.names.iter().map(|n| n.name.clone()).collect(),
        song_type: song.song_type.clone(),
        ..Default::default()
    };
    for row in &song.artists {
        let mut names = vec![row.name.clone()];
        let mut singer = row.roles.split(", ").any(|r| r == "Vocalist");
        if let Some(id) = row.id {
            let own = mirror.artist(site, id)?;
            let voice = mirror.voice(site, id)?;
            singer |= row.roles == "Default"
                && voice
                    .as_ref()
                    .is_some_and(|a| roles::is_singer_type(&a.artist_type));
            names.extend(
                [own, voice]
                    .into_iter()
                    .flatten()
                    .flat_map(|a| a.names.into_iter().map(|n| n.name)),
            );
        }
        if singer {
            out.vocalists.extend(names.iter().cloned());
        }
        out.people.extend(names);
    }
    Ok(Some(out))
}

pub(super) fn song(
    mirror: &Mirror,
    site: Site,
    id: i64,
    resolve_originals: bool,
) -> rusqlite::Result<Option<EntityResult<()>>> {
    let Some(song) = mirror.song(site, id)? else {
        return Ok(None);
    };
    let mut own = credits(mirror, site, &song)?;
    inherit_writers(mirror, site, &song, &mut own)?;
    let artists = own
        .iter()
        .map(|c| artist_ref(mirror, site, c))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut children = vec![Arc::new(CachedChildSource::from_children(artists))];

    let original = match (original_kind(&song.song_type), song.original) {
        (Some(kind), Some(original)) if resolve_originals && original != song.id => mirror
            .song(site, original)?
            .map(|original| (kind, original)),
        _ => None,
    };
    if let Some((kind, original)) = original {
        let reference = ChildRef {
            entry_type: EntryType::Track,
            external_type: EXTERNAL_TYPE_SONG_ORIGINAL.into(),
            sources: song_sources(mirror, site, &original)?,
            name: original.names.first().map(|n| n.name.clone()),
            duration_ms: (original.length > 0).then(|| original.length * 1000),
            original_relation_kind: Some(Cow::Borrowed(kind)),
            ..Default::default()
        };
        children.push(Arc::new(CachedChildSource::from_children(vec![reference])));
    }

    Ok(Some(EntityResult {
        release_date: None,
        sources: song_sources(mirror, site, &song)?,
        extra: serde_json::Value::Null,
        specific_data: EntrySpecificData::Track {
            duration_ms: (song.length > 0)
                .then(|| song.length * 1000)
                .into_iter()
                .collect(),
            positions: Default::default(),
            songs: vec![],
            credits: vec![],
        },
        children,
        aliases: aliases(site, &song.names),
        image: None,
        privacy: None,
    }))
}

pub(super) fn artist(
    mirror: &Mirror,
    site: Site,
    id: i64,
) -> rusqlite::Result<Option<EntityResult<()>>> {
    let Some(artist) = mirror.artist(site, id)? else {
        return Ok(None);
    };
    let mut sources: ExternalSources =
        [(site.source().into(), HashSet::from([site.artist_url(id)]))].into();
    for (source, urls) in mirror.profiles(site, &artist)? {
        sources.0.insert(Cow::Borrowed(source), urls);
    }
    Ok(Some(EntityResult {
        release_date: None,
        sources,
        extra: serde_json::Value::Null,
        specific_data: EntrySpecificData::Artist { members: vec![] },
        children: vec![],
        aliases: aliases(site, &artist.names),
        image: None,
        privacy: None,
    }))
}
