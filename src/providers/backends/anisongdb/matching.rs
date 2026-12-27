//! Which library songs AnisongDB's rows are. Its rows link to nothing a
//! library has, so a row is a library source only when that one source says
//! all of: the same title, the same singers, no other version, and a length
//! the row allows. Where unsure, nothing is said.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::{
    keys::{byline_parts, character_and_voice, name_keys, plain_name, title_keys, version_words},
    mirror::{Matched, Person, Song},
    pair_url,
};
use crate::{
    musicdb::{AnimeSong, AnisongPair},
    player::roles::{Billing, billings},
    providers::types::TextCredit,
};

/// Audio no longer than this is a TV size, which is not the recording a
/// library's full song is.
const TV_SIZE_S: f64 = 105.0;
/// A full recording of a song an anime played the TV size of.
const FULL_S: std::ops::RangeInclusive<f64> = 150.0..=480.0;
/// How far a source's length may be from a row's own full-length audio.
const SAME_LENGTH_S: f64 = 10.0;

/// One source of a library track.
#[derive(Clone, Debug, Default)]
pub struct LibPair {
    pub source: String,
    pub identifier: String,
    pub entry: i64,
    /// Its own titles.
    pub titles: Vec<String>,
    /// Seconds.
    pub durations: Vec<f64>,
    /// The main artists it lists, in order.
    pub billed: Vec<Billed>,
    /// It is on a release named as a live recording.
    pub on_live_release: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Billed {
    /// Their library entry.
    pub artist: i64,
    /// The name the source used.
    pub credited: Option<String>,
    /// What joins this name to the next.
    pub joinphrase: String,
}

#[derive(Debug, Default)]
pub struct Library {
    pub pairs: Vec<LibPair>,
    /// Every name of each artist entry.
    pub artists: HashMap<i64, Vec<String>>,
    /// Entries that are no plain recording: a cover, remix or other version
    /// of another, or several songs in one.
    pub other_versions: HashSet<i64>,
    /// The entry standing for an entry's soft-identity group, where it has
    /// one: its entries are one song.
    pub same_song: HashMap<i64, i64>,
}

/// Why a row that fits more than the plain match was left out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Held {
    /// Two songs fit it equally.
    SeveralSongs { ann_song_id: i64, entries: Vec<i64> },
    /// The rows that fit this entry name different composers, so they are
    /// not one song.
    ComposersDisagree { entry: i64, ann_song_ids: Vec<i64> },
}

#[derive(Debug, Default)]
pub struct Plan {
    pub pairs: Vec<AnisongPair>,
    pub matched: Vec<Matched>,
    /// The entry each of `pairs` goes to.
    pub entries: Vec<i64>,
    pub held: Vec<Held>,
}

/// A row's singers: its byline whole and by the names it joins, and one set
/// of spellings per singer.
struct Singers {
    byline: BTreeSet<String>,
    joined: Vec<BTreeSet<String>>,
    each: Vec<BTreeSet<String>>,
}

/// A name's keys, and those of both halves of `Character (CV: Person)`.
fn all_keys(name: &str) -> BTreeSet<String> {
    let name = plain_name(name);
    let mut out = name_keys(name);
    if let Some((character, voice)) = character_and_voice(name) {
        out.extend(name_keys(character));
        out.extend(name_keys(voice));
    }
    out
}

fn singers(song: &Song) -> Singers {
    let spellings =
        |p: &Person| -> BTreeSet<String> { p.names.iter().flat_map(|n| all_keys(n)).collect() };
    let mut each: Vec<BTreeSet<String>> = song
        .vocalists
        .iter()
        .map(spellings)
        .filter(|s| !s.is_empty())
        .collect();
    let listed = !each.is_empty();
    let mut joined = Vec::new();
    for part in byline_parts(&song.artist) {
        let keys = all_keys(&part);
        joined.push(keys.clone());
        match each.iter_mut().find(|s| !s.is_disjoint(&keys)) {
            // `Character (CV: Person)` names a singer two ways.
            Some(singer) => singer.extend(keys),
            None if !listed && !keys.is_empty() => each.push(keys),
            None => {}
        }
    }
    Singers {
        byline: name_keys(&song.artist),
        joined,
        each,
    }
}

/// Whether the artists a source lists are the row's singers: all of them and
/// no one else, everyone the byline joins, or the act the byline names and at
/// most its singers.
fn same_singers(billed: &[BTreeSet<String>], row: &Singers) -> bool {
    if billed.is_empty() {
        return false;
    }
    let meets = |a: &BTreeSet<String>, b: &BTreeSet<String>| !a.is_disjoint(b);
    let known = |b: &BTreeSet<String>| {
        meets(b, &row.byline) || row.each.iter().chain(&row.joined).any(|s| meets(s, b))
    };
    let byline = row.joined.len() > 1
        && row
            .joined
            .iter()
            .all(|s| billed.iter().any(|b| meets(s, b)))
        && billed.iter().all(known);
    let act = billed.iter().any(|b| meets(b, &row.byline)) && billed.iter().all(known);
    let everyone = !row.each.is_empty()
        && row.each.iter().all(|s| billed.iter().any(|b| meets(s, b)))
        && billed.iter().all(|b| row.each.iter().any(|s| meets(s, b)));
    act || byline || everyone
}

/// Audio longer than a TV size but shorter than this is still taken for an
/// anime's cut of a much longer song.
const LONG_CUT_S: f64 = 150.0;
/// How much longer than a long cut the full song is, at least.
const CUT_AWAY_S: f64 = 60.0;

/// Whether a source this long can be the recording of `row`.
fn length_fits(durations: &[f64], row: Option<f64>) -> bool {
    if durations.is_empty() || durations.iter().any(|d| *d <= TV_SIZE_S) {
        return false;
    }
    let full = |least: f64| durations.iter().all(|d| FULL_S.contains(d) && *d >= least);
    match row {
        Some(row) if row > TV_SIZE_S => {
            durations.iter().any(|d| (d - row).abs() <= SAME_LENGTH_S)
                || (row < LONG_CUT_S && full(row + CUT_AWAY_S))
        }
        _ => full(0.0),
    }
}

/// Which of a song's sources carries the attached pair.
fn source_rank(source: &str) -> usize {
    ["musicbrainz", "spotify", "youtube", "discogs"]
        .iter()
        .position(|s| *s == source)
        .unwrap_or(4)
}

fn usable(song: &Song) -> bool {
    !song.dub && song.category.as_deref() != Some("Instrumental")
}

pub fn plan(library: &Library, songs: &[Song]) -> Plan {
    // Source titles by key; a source naming another version is left out.
    let mut by_title: HashMap<String, Vec<usize>> = HashMap::new();
    let mut versions: Vec<BTreeSet<String>> = Vec::with_capacity(library.pairs.len());
    for (i, pair) in library.pairs.iter().enumerate() {
        let mut words: BTreeSet<String> =
            pair.titles.iter().flat_map(|t| version_words(t)).collect();
        if pair.on_live_release {
            words.insert("live".into());
        }
        versions.push(words);
        if library.other_versions.contains(&pair.entry) || pair.billed.is_empty() {
            continue;
        }
        let keys: BTreeSet<String> = pair.titles.iter().flat_map(|t| title_keys(t)).collect();
        for key in keys {
            by_title.entry(key).or_default().push(i);
        }
    }
    let artist_keys: HashMap<i64, BTreeSet<String>> = library
        .artists
        .iter()
        .map(|(id, names)| (*id, names.iter().flat_map(|n| all_keys(n)).collect()))
        .collect();
    // A character's voice goes by every name of the one artist so named.
    let mut named: HashMap<&String, BTreeSet<i64>> = HashMap::new();
    for (id, keys) in &artist_keys {
        for key in keys {
            named.entry(key).or_default().insert(*id);
        }
    }
    let voice_keys: HashMap<i64, BTreeSet<String>> = library
        .artists
        .iter()
        .filter_map(|(id, names)| {
            let others: BTreeSet<String> = names
                .iter()
                .filter_map(|n| character_and_voice(n))
                .flat_map(|(_, voice)| name_keys(voice))
                .filter_map(|key| named.get(&key).filter(|ids| ids.len() == 1))
                .flat_map(|ids| artist_keys[ids.first().expect("one")].clone())
                .collect();
            (!others.is_empty()).then_some((*id, others))
        })
        .collect();

    // Who a source lists, and who it lists once the characters are left to
    // their voices (`チノ (CV.水瀬いのり)` as two artists).
    let billed_keys = |pair: &LibPair| -> [Vec<BTreeSet<String>>; 2] {
        let all: Vec<BTreeSet<String>> = pair
            .billed
            .iter()
            .map(|billed| {
                let mut keys = artist_keys.get(&billed.artist).cloned().unwrap_or_default();
                if let Some(more) = voice_keys.get(&billed.artist) {
                    keys.extend(more.iter().cloned());
                }
                if let Some(name) = &billed.credited {
                    keys.extend(all_keys(name));
                }
                keys
            })
            .collect();
        let billing = billings(pair.billed.iter().map(|b| b.joinphrase.as_str()));
        let voices = (0..all.len())
            .filter(|&i| billing.get(i + 1) != Some(&Billing::Voice))
            .map(|i| all[i].clone())
            .collect();
        [all, voices]
    };

    // What is known of each anime from any of its rows.
    let mut ids = HashMap::new();
    for song in songs {
        if song.ids.mal.is_some() || song.ids.anilist.is_some() {
            ids.insert(song.ann_id, song.ids.clone());
        }
    }

    let group = |entry: i64| library.same_song.get(&entry).copied().unwrap_or(entry);
    let mut plan = Plan::default();
    // entry -> (row, the pair it was recognised by)
    let mut found: BTreeMap<i64, Vec<(&Song, usize)>> = BTreeMap::new();
    for song in songs.iter().filter(|s| usable(s)) {
        let row = singers(song);
        let allowed = version_words(&song.name);
        let candidates: BTreeSet<usize> = title_keys(&song.name)
            .iter()
            .filter_map(|k| by_title.get(k))
            .flatten()
            .copied()
            .collect();
        let fits: Vec<usize> = candidates
            .into_iter()
            .filter(|&i| {
                let pair = &library.pairs[i];
                versions[i].is_subset(&allowed)
                    && length_fits(&pair.durations, song.length)
                    && billed_keys(pair)
                        .iter()
                        .any(|billed| same_singers(billed, &row))
            })
            .collect();
        let groups: BTreeSet<i64> = fits
            .iter()
            .map(|&i| group(library.pairs[i].entry))
            .collect();
        if groups.len() > 1 {
            plan.held.push(Held::SeveralSongs {
                ann_song_id: song.ann_song_id,
                entries: fits.iter().map(|&i| library.pairs[i].entry).collect(),
            });
            continue;
        }
        let Some(best) = fits.into_iter().min_by_key(|&i| {
            let p = &library.pairs[i];
            (source_rank(&p.source), p.entry, &p.identifier)
        }) else {
            continue;
        };
        found
            .entry(library.pairs[best].entry)
            .or_default()
            .push((song, best));
    }

    for (entry, mut rows) in found {
        rows.sort_by_key(|(song, _)| song.ann_song_id);
        let composers: Vec<BTreeSet<String>> = rows
            .iter()
            .map(|(song, _)| {
                song.composers
                    .iter()
                    .flat_map(|p| p.names.iter().flat_map(|n| name_keys(n)))
                    .collect()
            })
            .filter(|c: &BTreeSet<String>| !c.is_empty())
            .collect();
        if composers
            .iter()
            .any(|a| composers.iter().any(|b| a.is_disjoint(b)))
        {
            plan.held.push(Held::ComposersDisagree {
                entry,
                ann_song_ids: rows.iter().map(|(s, _)| s.ann_song_id).collect(),
            });
            continue;
        }
        let id = rows[0].0.ann_song_id;
        let anchor = rows
            .iter()
            .map(|(_, i)| *i)
            .min_by_key(|&i| {
                let p = &library.pairs[i];
                (source_rank(&p.source), &p.identifier)
            })
            .expect("at least one row");
        let anchor = &library.pairs[anchor];
        let mut credits: Vec<TextCredit> = Vec::new();
        let mut seen: HashSet<(&str, BTreeSet<String>)> = HashSet::new();
        for (song, _) in &rows {
            for (role, people) in [("Composer", &song.composers), ("Arranger", &song.arrangers)] {
                for name in people.iter().filter_map(|p| p.names.first()) {
                    if seen.insert((role, name_keys(name))) {
                        credits.push(TextCredit {
                            role: role.into(),
                            name: name.clone(),
                        });
                    }
                }
            }
        }
        plan.matched.extend(rows.iter().map(|(song, _)| Matched {
            pair: id,
            ann_song_id: song.ann_song_id,
            source: anchor.source.clone(),
            identifier: anchor.identifier.clone(),
        }));
        plan.pairs.push(AnisongPair {
            identifier: pair_url(id),
            anchor: (anchor.source.clone(), anchor.identifier.clone()),
            credits,
            anime: rows
                .iter()
                .map(|(song, _)| anime_song(song, ids.get(&song.ann_id)))
                .collect(),
        });
        plan.entries.push(entry);
    }
    plan
}

fn anime_song(song: &Song, known: Option<&crate::musicdb::AnimeIds>) -> AnimeSong {
    AnimeSong {
        ann_song_id: song.ann_song_id,
        kind: song.kind,
        number: song.number,
        song_name: song.name.clone(),
        song_artist: song.artist.clone(),
        anime_en: song.anime_en.clone(),
        anime_ja: song.anime_ja.clone(),
        vintage: song.vintage.clone(),
        anime_type: song.anime_type.clone(),
        ids: known.unwrap_or(&song.ids).clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::musicdb::AnimeSongKind;

    fn person(names: &[&str]) -> Person {
        Person {
            names: names.iter().map(|n| (*n).into()).collect(),
        }
    }

    fn row(id: i64, name: &str, artist: &str, vocalists: &[&str]) -> Song {
        Song {
            ann_song_id: id,
            ann_id: 1,
            kind: AnimeSongKind::Opening,
            number: 1,
            name: name.into(),
            artist: artist.into(),
            vocalists: vocalists.iter().map(|v| person(&[v])).collect(),
            composers: vec![person(&["Composer"])],
            length: Some(89.0),
            ..Default::default()
        }
    }

    /// One entry per source, billing artists numbered by name.
    fn library(sources: &[(i64, &str, &[&str], f64)]) -> Library {
        let mut library = Library::default();
        let mut ids: HashMap<String, i64> = HashMap::new();
        for (n, (entry, title, artists, seconds)) in sources.iter().enumerate() {
            let billed = artists
                .iter()
                .map(|a| {
                    let next = 1000 + ids.len() as i64;
                    let id = *ids.entry((*a).into()).or_insert(next);
                    library.artists.insert(id, vec![(*a).into()]);
                    Billed {
                        artist: id,
                        ..Default::default()
                    }
                })
                .collect();
            library.pairs.push(LibPair {
                source: "musicbrainz".into(),
                identifier: n.to_string(),
                entry: *entry,
                titles: vec![(*title).into()],
                durations: vec![*seconds],
                billed,
                on_live_release: false,
            });
        }
        library
    }

    fn entries(library: &Library, songs: &[Song]) -> Vec<i64> {
        plan(library, songs).entries
    }

    #[test]
    fn a_full_song_by_the_same_singer_matches() {
        let songs = [row(1, "Connect", "ClariS", &["ClariS"])];
        let lib = library(&[(1, "Connect", &["ClariS"], 270.0)]);
        let plan = plan(&lib, &songs);
        assert_eq!(plan.entries, [1]);
        assert_eq!(plan.pairs[0].identifier, pair_url(1));
        assert_eq!(plan.pairs[0].credits[0].name, "Composer");
        assert_eq!(plan.pairs[0].anime[0].ann_song_id, 1);
    }

    #[test]
    fn other_recordings_do_not_match() {
        let songs = [row(1, "Connect", "ClariS", &["ClariS"])];
        for (why, source) in [
            ("another singer", (1, "Connect", &["Lisa"][..], 270.0)),
            (
                "a guest too",
                (1, "Connect", &["ClariS", "Lisa"][..], 270.0),
            ),
            ("TV size", (1, "Connect", &["ClariS"][..], 90.0)),
            ("live", (1, "Connect (Live)", &["ClariS"][..], 270.0)),
            (
                "marked version",
                (1, "Connect -movie ver.-", &["ClariS"][..], 270.0),
            ),
            ("a medley's length", (1, "Connect", &["ClariS"][..], 900.0)),
            ("another title", (1, "Connected", &["ClariS"][..], 270.0)),
        ] {
            assert!(entries(&library(&[source]), &songs).is_empty(), "{why}");
        }
        let mut lib = library(&[(1, "Connect", &["ClariS"], 270.0)]);
        lib.other_versions.insert(1);
        assert!(entries(&lib, &songs).is_empty(), "a known cover");
    }

    #[test]
    fn full_length_audio_needs_the_same_length() {
        let mut song = row(1, "Ana", "Lia", &["Lia"]);
        song.length = Some(227.0);
        let songs = [song];
        assert_eq!(
            entries(&library(&[(1, "Ana", &["Lia"], 230.0)]), &songs),
            [1]
        );
        assert!(entries(&library(&[(1, "Ana", &["Lia"], 290.0)]), &songs).is_empty());
    }

    #[test]
    fn singers_are_known_by_their_character_or_voice() {
        let songs = [row(
            1,
            "Song",
            "Megumin (CV: Rie Takahashi)",
            &["Rie Takahashi"],
        )];
        for billed in ["Megumin", "Rie Takahashi", "Megumin (CV:Rie Takahashi)"] {
            let lib = library(&[(1, "Song", &[billed], 240.0)]);
            assert_eq!(entries(&lib, &songs), [1], "{billed}");
        }
        let duo = [row(1, "Song", "Unit", &["A-ko", "B-ko"])];
        for billed in [&["Unit"][..], &["A-ko", "B-ko"][..]] {
            assert_eq!(entries(&library(&[(1, "Song", billed, 240.0)]), &duo), [1]);
        }
        assert!(entries(&library(&[(1, "Song", &["A-ko"], 240.0)]), &duo).is_empty());
    }

    #[test]
    fn a_character_and_its_voice_listed_apart_are_one_singer() {
        let songs = [row(1, "Song", "Saori", &["Saori"])];
        let mut lib = library(&[(1, "Song", &["Yuzuki", "Saori"], 240.0)]);
        lib.pairs[0].billed[0].joinphrase = " (CV: ".into();
        assert_eq!(entries(&lib, &songs), [1]);
        lib.pairs[0].on_live_release = true;
        assert!(entries(&lib, &songs).is_empty());
    }

    #[test]
    fn everyone_a_byline_joins_is_the_song_s_singers() {
        let songs = [row(1, "Song", "Sizuk feat. AYAME(from AliA)", &["AYAME"])];
        let lib = library(&[(1, "Song", &["Sizuk", "AYAME"], 240.0)]);
        assert_eq!(entries(&lib, &songs), [1]);
        let lib = library(&[(1, "Song", &["Sizuk"], 240.0)]);
        assert!(entries(&lib, &songs).is_empty());
    }

    #[test]
    fn two_songs_that_fit_hold_the_row_back() {
        let songs = [row(1, "Connect", "ClariS", &["ClariS"])];
        let mut lib = library(&[
            (1, "Connect", &["ClariS"], 270.0),
            (2, "Connect", &["ClariS"], 271.0),
        ]);
        let held = plan(&lib, &songs);
        assert!(held.pairs.is_empty());
        assert_eq!(
            held.held,
            [Held::SeveralSongs {
                ann_song_id: 1,
                entries: vec![1, 2]
            }]
        );
        // Two entries of one soft-identity group are one song.
        lib.same_song = HashMap::from([(1, 1), (2, 1)]);
        assert_eq!(entries(&lib, &songs), [1]);
    }

    #[test]
    fn rows_of_one_song_share_a_pair_and_strangers_are_held() {
        let lib = library(&[(1, "Connect", &["ClariS"], 270.0)]);
        let mut again = row(2, "Connect", "ClariS", &["ClariS"]);
        again.ann_id = 2;
        let songs = [row(1, "Connect", "ClariS", &["ClariS"]), again.clone()];
        let both = plan(&lib, &songs);
        assert_eq!(both.pairs.len(), 1);
        assert_eq!(both.pairs[0].anime.len(), 2);
        assert_eq!(both.matched.len(), 2);

        again.composers = vec![person(&["Somebody else"])];
        let songs = [row(1, "Connect", "ClariS", &["ClariS"]), again];
        assert!(plan(&lib, &songs).pairs.is_empty());
    }
}
