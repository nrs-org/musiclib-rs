//! Whole-album matching: when two providers list a disc with the same track
//! count and the same lengths in the same order, track 7 is track 7 whatever
//! language its title is in.
//!
//! Pure logic over prepared discs; `album_load` fetches them from the DB.
//! Ported from the Python prototype (`album.py`, `album2.py`), config
//! `(4, .25, 1, 1)`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

pub(crate) type Pair = (String, String);

const MIN_TRACKS: usize = 4;
/// A position is aligned when its lengths differ by at most this.
const ALIGNED_MS: i64 = 2_500;
/// A position yields a pair when its lengths differ by at most this.
const PAIRED_MS: i64 = 3_000;
const ALIGNED_MIN: usize = 3;
const ALIGNED_SHARE: f64 = 0.85;
/// Share of tracks that must agree on a title or an artist.
const EVIDENCE: f64 = 0.25;
/// Rivals claiming one disc must be this close to the best artist agreement.
const RIVAL_MARGIN: f64 = 0.15;
/// The index looks at this many leading tracks of a disc.
const INDEXED_TRACKS: usize = 40;

#[derive(Clone, Debug, Default)]
pub(crate) struct Track {
    /// The provider's own track.
    pub pair: Pair,
    /// Its number on the disc.
    pub number: i32,
    pub entry_id: i64,
    pub duration_ms: i64,
    /// Every name of the track's entry.
    pub titles: Vec<String>,
    /// Credited artist entries, and the names of the credited artists.
    pub artist_ids: Vec<i64>,
    pub artists: Vec<String>,
    /// Whether the release is named a remaster, which its track titles need
    /// not repeat.
    pub on_remaster: bool,
}

pub(crate) fn names_remaster(name: &str) -> bool {
    name.to_lowercase().contains("remaster") || name.contains("リマスター")
}

#[derive(Clone, Debug)]
pub(crate) struct Disc {
    pub release: Pair,
    /// In track order.
    pub tracks: Vec<Track>,
}

impl Disc {
    pub(crate) fn provider(&self) -> &str {
        &self.release.0
    }

    pub(crate) fn usable(&self) -> bool {
        self.tracks.len() >= MIN_TRACKS && self.tracks.iter().all(|t| t.duration_ms > 0)
    }
}

/// Two discs of different providers whose lengths line up, by index into the
/// disc list, with the positions that yield track pairs.
#[derive(Clone, Debug)]
pub(crate) struct Link {
    pub a: usize,
    pub b: usize,
    pub positions: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Match {
    pub a_disc: usize,
    pub b_disc: usize,
    /// Track position on both discs.
    pub pos: usize,
    pub a: i64,
    pub b: i64,
}

fn aligned(a: &Disc, b: &Disc) -> Option<Vec<usize>> {
    let n = a.tracks.len();
    if n != b.tracks.len() {
        return None;
    }
    let gaps: Vec<i64> = a
        .tracks
        .iter()
        .zip(&b.tracks)
        .map(|(x, y)| (x.duration_ms - y.duration_ms).abs())
        .collect();
    let good = gaps.iter().filter(|&&g| g <= ALIGNED_MS).count();
    if good < ALIGNED_MIN || (good as f64) < ALIGNED_SHARE * n as f64 {
        return None;
    }
    Some(
        (0..n)
            .filter(|&i| gaps[i] <= PAIRED_MS)
            .collect::<Vec<usize>>(),
    )
}

/// The aligned discs of different providers. `seeds` limits the search to
/// links with at least one end among them; otherwise every pair is found.
pub(crate) fn find_links(discs: &[Disc], seeds: Option<&HashSet<usize>>) -> Vec<Link> {
    let bucket = |ms: i64| ms / 3_000;
    let mut index: HashMap<(usize, usize, i64), Vec<usize>> = HashMap::new();
    for (i, d) in discs.iter().enumerate().filter(|(_, d)| d.usable()) {
        for (j, t) in d.tracks.iter().take(INDEXED_TRACKS).enumerate() {
            index
                .entry((d.tracks.len(), j, bucket(t.duration_ms)))
                .or_default()
                .push(i);
        }
    }
    let mut found: BTreeMap<(usize, usize), Vec<usize>> = BTreeMap::new();
    for (i, d) in discs.iter().enumerate().filter(|(_, d)| d.usable()) {
        if seeds.is_some_and(|s| !s.contains(&i)) {
            continue;
        }
        let mut others: BTreeSet<usize> = BTreeSet::new();
        for (j, t) in d.tracks.iter().take(INDEXED_TRACKS).enumerate() {
            let q = bucket(t.duration_ms);
            for z in q - 1..=q + 1 {
                for &o in index.get(&(d.tracks.len(), j, z)).into_iter().flatten() {
                    if discs[o].provider() != d.provider() {
                        others.insert(o);
                    }
                }
            }
        }
        for o in others {
            let key = (i.min(o), i.max(o));
            if found.contains_key(&key) {
                continue;
            }
            if let Some(positions) = aligned(&discs[key.0], &discs[key.1]) {
                found.insert(key, positions);
            }
        }
    }
    found
        .into_iter()
        .map(|((a, b), positions)| Link { a, b, positions })
        .collect()
}

static HOLO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)hololive|ホロライブ").unwrap());
static BRACKETS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[(（\[【<＜〈《][^)）\]】>＞〉》]*[)）\]】>＞〉》]").unwrap());
static SLASH_TAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*[/／|｜]\s*[^/／|｜]*$").unwrap());
/// Words that mark a recording as another cut of the song.
static CUT_MARKERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\blive\b|ライブ|生歌|remix|リミックス|\bmix\)|bootleg|instrumental|\binst\b|inst\.|インスト|off ?vocal|karaoke|カラオケ|backing track|acoustic|アコースティック|unplugged|\bcover\b|カバー|歌ってみた|歌わせていただきました|medley|メドレー|tv ?size|short ?ver|short version|cut ?ver|one chorus|ショート|tv ?ver|\bshort\b|#shorts|試聴|preview|teaser|crossfade|クロスフェード|\bmv\b|music video|\bpv\b|ミュージックビデオ|official video|arrange|アレンジ|編曲|\bedit\b|radio edit|remaster|リマスター|\bver\b|ver\.|version|バージョン|a ?cappella|アカペラ|full ?ver|full size|フル|\bdemo\b",
    )
    .unwrap()
});
static ARTIST_STRIP: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"\s*-\s*topic$",
        r"\s*\((?:cv|c\.v|vo|voice)[.:：]?[^)]*\)",
        r"\s*（(?:cv|vo)[.:：]?[^）]*）",
        r"\s*\(\d+\)$",
        r"\s*\(all\)$",
        r"様$",
        r"\s*official$",
        r"\s*公式$",
        r"\s*vevo$",
        r"\s*\bch\..*$",
        r"\s*ch\.?$",
        r"\s*channel$",
        r"\s*チャンネル$",
    ]
    .iter()
    .map(|p| Regex::new(&format!("(?i){p}")).unwrap())
    .collect()
});
static GENERIC_ARTIST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(release|various|various artists|ヴァリアス・アーティスト|v\.?a\.?|unknown artist|不明|anonymous|traditional)$",
    )
    .unwrap()
});
static VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)[(（\[【~～–-]\s*([^()（）\[\]【】~～–-]+?)\s*(?:ver\b|version\b|バージョン|mix\b|remix\b)",
    )
    .unwrap()
});
static MARK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\binst(?:rumental)?\b|karaoke|カラオケ|\boff ?vocal|remaster|リマスター|\b(?:english|korean|japanese|chinese)\b",
    )
    .unwrap()
});

fn fold(s: &str) -> String {
    s.nfkc()
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Letters and digits only.
fn compact(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).collect()
}

/// The title with brackets, a trailing "/ artist" and cut markers removed.
fn core_title(name: &str) -> String {
    let mut t = HOLO.replace_all(&fold(name), "").into_owned();
    let stripped = BRACKETS.replace_all(&t, " ").into_owned();
    if !stripped.trim().is_empty() {
        t = stripped;
    }
    let tail = SLASH_TAIL.replace(&t, "").into_owned();
    if !tail.trim().is_empty() {
        t = tail;
    }
    compact(&CUT_MARKERS.replace_all(&t, " "))
}

fn artist_core(name: &str) -> String {
    let mut t = fold(name);
    for re in ARTIST_STRIP.iter() {
        let next = re.replace(&t, "").trim().to_owned();
        if !next.is_empty() {
            t = next;
        }
    }
    t.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '・' | '.' | '_' | '-'))
        .collect()
}

/// What two tracks are compared by.
#[derive(Default)]
struct Keys {
    titles: HashSet<String>,
    artist_ids: HashSet<i64>,
    artists: HashSet<String>,
    versions: HashSet<String>,
    marks: BTreeSet<String>,
}

impl Keys {
    fn of(t: &Track) -> Keys {
        let mut k = Keys::default();
        for title in &t.titles {
            k.titles.insert(compact(&fold(title)));
            k.titles.insert(core_title(title));
            for m in VERSION.captures_iter(title) {
                k.versions.insert(compact(&m[1]));
            }
            for m in MARK.find_iter(title) {
                let m = m.as_str().to_lowercase();
                k.marks.insert(
                    if m.starts_with("inst") || m.contains("karaoke") || m.contains("カラオケ")
                    {
                        "inst".to_owned()
                    } else if m.starts_with("off") {
                        "inst".to_owned()
                    } else if m.contains("remaster") || m.contains("リマスター") {
                        "remaster".to_owned()
                    } else {
                        m
                    },
                );
            }
        }
        if t.on_remaster {
            k.marks.insert("remaster".to_owned());
        }
        k.titles.remove("");
        k.artist_ids.extend(&t.artist_ids);
        for name in &t.artists {
            let core = artist_core(name);
            if !core.is_empty() && !GENERIC_ARTIST.is_match(&fold(name)) {
                k.artists.insert(core);
            }
        }
        k
    }

    fn same_title(&self, o: &Keys) -> bool {
        !self.titles.is_disjoint(&o.titles)
    }

    fn same_artist(&self, o: &Keys) -> bool {
        !self.artists.is_disjoint(&o.artists) || !self.artist_ids.is_disjoint(&o.artist_ids)
    }
}

/// How well two linked discs agree on titles and on artists.
struct Evidence {
    titles: f64,
    artists: f64,
}

fn evidence(link: &Link, keys: &[Vec<Keys>]) -> Evidence {
    let (ka, kb) = (&keys[link.a], &keys[link.b]);
    let n = ka.len() as f64;
    let share = |f: fn(&Keys, &Keys) -> bool| {
        link.positions
            .iter()
            .filter(|&&p| f(&ka[p], &kb[p]))
            .count() as f64
            / n
    };
    Evidence {
        titles: share(Keys::same_title),
        artists: share(Keys::same_artist),
    }
}

fn disc_keys(discs: &[Disc]) -> Vec<Vec<Keys>> {
    discs
        .iter()
        .map(|d| d.tracks.iter().map(Keys::of).collect())
        .collect()
}

/// Whether the link has the evidence of being the same album (the caller may
/// then look for discs that rival it).
pub(crate) fn credible(discs: &[Disc], links: &[Link]) -> Vec<bool> {
    let keys = disc_keys(discs);
    links
        .iter()
        .map(|l| {
            let e = evidence(l, &keys);
            e.titles.max(e.artists) >= EVIDENCE
        })
        .collect()
}

/// The end of a link its rivals are judged at.
pub(crate) fn claimed(l: &Link, discs: &[Disc]) -> usize {
    if discs[l.a].provider() <= discs[l.b].provider() {
        l.a
    } else {
        l.b
    }
}

/// Solo-singer albums share every length. Of the discs of one provider that
/// align with one disc, only those whose artist agreement is near the best
/// keep their link; when even the best is weak and the rivals are by
/// different artists, none does.
fn rivals_allow(
    links: &[Link],
    alive: &[bool],
    artist_share: &[f64],
    keys: &[Vec<Keys>],
    discs: &[Disc],
) -> Vec<bool> {
    // Each link is judged at the end whose provider sorts first, the side
    // with several editions of one album (MusicBrainz, Discogs): the discs of
    // another provider that line up with it are its rivals.
    let mut groups: HashMap<(usize, &str), Vec<usize>> = HashMap::new();
    for (i, l) in links.iter().enumerate().filter(|(i, _)| alive[*i]) {
        let at = claimed(l, discs);
        let other = l.a + l.b - at;
        groups
            .entry((at, discs[other].provider()))
            .or_default()
            .push(i);
    }
    let mut allowed = vec![true; links.len()];
    for ((disc, _), members) in groups {
        let best = members
            .iter()
            .map(|&i| artist_share[i])
            .fold(0.0_f64, f64::max);
        let rival_artists: Vec<BTreeSet<&String>> = members
            .iter()
            .map(|&i| {
                let l = &links[i];
                let other = if l.a == disc { l.b } else { l.a };
                l.positions
                    .iter()
                    .flat_map(|&p| &keys[other][p].artists)
                    .collect()
            })
            .collect();
        // Rivals by different artists share none. Credits that merely overlap
        // (one lists a featured singer) are one artist's.
        let split = rival_artists.iter().enumerate().any(|(i, x)| {
            rival_artists[i + 1..]
                .iter()
                .any(|y| !x.is_empty() && !y.is_empty() && x.is_disjoint(y))
        });
        let none = best < EVIDENCE && split;
        for &i in &members {
            if none || artist_share[i] < best - RIVAL_MARGIN {
                allowed[i] = false;
            }
        }
    }
    allowed
}

/// Two titles that each name a version ("(Yui ver.)", "(ELI Mix)") and
/// differ are two recordings.
fn compatible(x: &Keys, y: &Keys) -> bool {
    if !x.versions.is_empty() && !y.versions.is_empty() && x.versions.is_disjoint(&y.versions) {
        return false;
    }
    // Instrumental, remaster, other-language cuts are other recordings.
    x.marks == y.marks
}

/// The track pairs the links yield, for links that survive the evidence and
/// rival rules.
pub(crate) fn judge(discs: &[Disc], links: &[Link]) -> Vec<Match> {
    let keys = disc_keys(discs);
    let ev: Vec<Evidence> = links.iter().map(|l| evidence(l, &keys)).collect();
    let alive: Vec<bool> = ev
        .iter()
        .map(|e| e.titles.max(e.artists) >= EVIDENCE)
        .collect();
    let artist_share: Vec<f64> = ev.iter().map(|e| e.artists).collect();
    let allowed = rivals_allow(links, &alive, &artist_share, &keys, discs);
    let mut out = BTreeSet::new();
    for (i, l) in links.iter().enumerate() {
        if !alive[i] || !allowed[i] {
            continue;
        }
        for &p in &l.positions {
            let (x, y) = (&discs[l.a].tracks[p], &discs[l.b].tracks[p]);
            if compatible(&keys[l.a][p], &keys[l.b][p]) {
                out.insert(Match {
                    a_disc: l.a,
                    b_disc: l.b,
                    pos: p,
                    a: x.entry_id.min(y.entry_id),
                    b: x.entry_id.max(y.entry_id),
                });
            }
        }
    }
    out.into_iter().collect()
}

/// Why the link between two discs did or did not yield pairs, for debugging
/// a scan against the prototype.
#[cfg(test)]
pub(crate) fn explain(discs: &[Disc], links: &[Link], a: usize, b: usize, pos: usize) -> String {
    let keys = disc_keys(discs);
    let ev: Vec<Evidence> = links.iter().map(|l| evidence(l, &keys)).collect();
    let alive: Vec<bool> = ev
        .iter()
        .map(|e| e.titles.max(e.artists) >= EVIDENCE)
        .collect();
    let share: Vec<f64> = ev.iter().map(|e| e.artists).collect();
    let allowed = rivals_allow(links, &alive, &share, &keys, discs);
    let Some(i) = links
        .iter()
        .position(|l| (l.a, l.b) == (a.min(b), a.max(b)))
    else {
        return "no link".into();
    };
    let l = &links[i];
    let others = |d: usize| {
        links
            .iter()
            .enumerate()
            .filter(|(j, o)| alive[*j] && (o.a == d || o.b == d))
            .map(|(j, o)| {
                let other = if o.a == d { o.b } else { o.a };
                format!(
                    "{}:{:.2}",
                    discs[other].release.1.rsplit('/').next().unwrap_or(""),
                    share[j]
                )
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    format!(
        "titles {:.2} artists {:.2} alive {} allowed {} compatible {} | at a [{}] | at b [{}] | a artists {:?} b artists {:?}",
        ev[i].titles,
        ev[i].artists,
        alive[i],
        allowed[i],
        compatible(&keys[l.a][pos], &keys[l.b][pos]),
        others(l.a),
        others(l.b),
        keys[l.a][pos].artists,
        keys[l.b][pos].artists,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    static NEXT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);

    fn disc(provider: &str, id: &str, lens: &[i64], titles: &[&str], artist: &str) -> Disc {
        let base = NEXT.fetch_add(100, std::sync::atomic::Ordering::Relaxed);
        Disc {
            release: (provider.into(), id.into()),
            tracks: lens
                .iter()
                .zip(titles)
                .enumerate()
                .map(|(i, (&ms, title))| Track {
                    entry_id: base + i as i64,
                    duration_ms: ms,
                    titles: vec![title.to_string()],
                    artist_ids: vec![],
                    artists: vec![artist.to_string()],
                    ..Track::default()
                })
                .collect(),
        }
    }

    const LENS: [i64; 5] = [200_000, 215_000, 180_000, 240_000, 199_000];

    fn pairs(discs: &[Disc]) -> Vec<(i64, i64)> {
        let links = find_links(discs, None);
        judge(discs, &links)
            .into_iter()
            .map(|m| (m.a, m.b))
            .collect()
    }

    #[test]
    fn translated_titles_align_through_the_artist() {
        let a = disc(
            "spotify",
            "s",
            &LENS,
            &["さよならグライダー", "b", "c", "d", "e"],
            "Aimer",
        );
        let b = disc(
            "musicbrainz",
            "m",
            &[200_900, 214_000, 181_000, 239_000, 199_500],
            &["Goodbye Glider", "B2", "C2", "D2", "E2"],
            "aimer",
        );
        assert_eq!(pairs(&[a, b]).len(), 5);
    }

    #[test]
    fn same_provider_discs_never_link() {
        let a = disc("spotify", "s", &LENS, &["a", "b", "c", "d", "e"], "X");
        let b = disc("spotify", "t", &LENS, &["a", "b", "c", "d", "e"], "X");
        assert!(find_links(&[a, b], None).is_empty());
    }

    #[test]
    fn short_discs_and_different_lengths_do_not_align() {
        let three = disc("spotify", "s", &LENS[..3], &["a", "b", "c"], "X");
        let three2 = disc("musicbrainz", "m", &LENS[..3], &["a", "b", "c"], "X");
        assert!(find_links(&[three, three2], None).is_empty());
        let a = disc("spotify", "s", &LENS, &["a", "b", "c", "d", "e"], "X");
        let mut shifted = LENS;
        shifted[0] += 10_000;
        shifted[1] += 10_000;
        let b = disc(
            "musicbrainz",
            "m",
            &shifted,
            &["a", "b", "c", "d", "e"],
            "X",
        );
        assert!(find_links(&[a, b], None).is_empty());
    }

    #[test]
    fn no_shared_title_or_artist_is_no_evidence() {
        let a = disc("spotify", "s", &LENS, &["a", "b", "c", "d", "e"], "Aimer");
        let b = disc(
            "musicbrainz",
            "m",
            &LENS,
            &["v", "w", "x", "y", "z"],
            "Someone",
        );
        assert_eq!(find_links(&[a.clone(), b.clone()], None).len(), 1);
        assert!(pairs(&[a, b]).is_empty());
    }

    #[test]
    fn an_equal_title_is_enough_evidence() {
        let a = disc(
            "spotify",
            "s",
            &LENS,
            &["Song", "Two", "c", "d", "e"],
            "Aimer",
        );
        let b = disc(
            "musicbrainz",
            "m",
            &LENS,
            &["song", "TWO", "x", "y", "z"],
            "エメ",
        );
        assert_eq!(pairs(&[a, b]).len(), 5);
    }

    #[test]
    fn rival_solo_albums_of_other_singers_do_not_claim_the_disc() {
        let mb = disc(
            "musicbrainz",
            "m",
            &LENS,
            &["v", "w", "x", "y", "z"],
            "Aimer",
        );
        let right = disc(
            "spotify",
            "right",
            &LENS,
            &["a", "b", "c", "d", "e"],
            "Aimer",
        );
        // Equal titles give the other album evidence of its own, but its
        // artist agreement is far below the best.
        let wrong = disc("spotify", "wrong", &LENS, &["v", "w", "x", "y", "z"], "Eir");
        let right_ids: Vec<i64> = right.tracks.iter().map(|t| t.entry_id).collect();
        let out = pairs(&[mb, right, wrong]);
        assert_eq!(out.len(), 5);
        assert!(
            out.iter()
                .all(|(a, b)| right_ids.contains(a) || right_ids.contains(b))
        );
    }

    #[test]
    fn all_weak_rivals_by_different_singers_claim_nothing() {
        let mb = disc(
            "musicbrainz",
            "m",
            &LENS,
            &["v", "w", "x", "y", "z"],
            "Aimer",
        );
        let one = disc("spotify", "one", &LENS, &["v", "w", "x", "y", "z"], "Eir");
        let two = disc("spotify", "two", &LENS, &["v", "w", "x", "y", "z"], "Lisa");
        assert!(pairs(&[mb, one, two]).is_empty());
    }

    #[test]
    fn recording_marks_and_named_versions_keep_tracks_apart() {
        let mut a = disc(
            "spotify",
            "s",
            &LENS,
            &["Song", "Two", "Three", "Four", "Five"],
            "X",
        );
        let mut b = disc(
            "musicbrainz",
            "m",
            &LENS,
            &["Song", "Two", "Three", "Four", "Five"],
            "X",
        );
        a.tracks[0].titles = vec!["Song (Instrumental)".into()];
        a.tracks[1].titles = vec!["Two (Remastered 2011)".into()];
        a.tracks[2].titles = vec!["Three (Yui ver.)".into()];
        b.tracks[2].titles = vec!["Three (ELI Mix)".into()];
        a.tracks[3].titles = vec!["Four (English Version)".into()];
        let out = pairs(&[a.clone(), b.clone()]);
        let ids: Vec<(i64, i64)> = (0..5)
            .map(|i| (a.tracks[i].entry_id, b.tracks[i].entry_id))
            .collect();
        let at = |i: usize| ids[i];
        assert!(!out.contains(&at(0)), "instrumental vs vocal");
        assert!(!out.contains(&at(1)), "remaster vs original");
        assert!(!out.contains(&at(2)), "two named versions");
        assert!(!out.contains(&at(3)), "English version vs original");
        assert!(out.contains(&at(4)));
        // A remaster on both sides is the same recording.
        b.tracks[1].titles = vec!["Two (2011 Remaster)".into()];
        assert!(pairs(&[a.clone(), b.clone()]).contains(&at(1)));
    }

    #[test]
    fn a_remastered_album_is_kept_apart_from_the_original() {
        let lens = [200_000, 210_000, 220_000, 230_000];
        let titles = ["One", "Two", "Three", "Four"];
        let plain = disc("musicbrainz", "m", &lens, &titles, "A");
        let mut remaster = disc("spotify", "s", &lens, &titles, "A");
        let pairs = |s: &Disc| {
            let discs = [plain.clone(), s.clone()];
            judge(&discs, &find_links(&discs, None)).len()
        };
        assert_eq!(pairs(&remaster), 4);
        for t in &mut remaster.tracks {
            t.on_remaster = true;
        }
        assert_eq!(pairs(&remaster), 0);
    }

    #[test]
    fn titles_fold_width_case_and_brackets() {
        assert_eq!(core_title("Ｓｏｎｇ (Instrumental) / Artist"), "song");
        assert_eq!(artist_core("Aimer - Topic"), "aimer");
        assert_eq!(artist_core("AIMER (CV. X)"), "aimer");
    }
}
