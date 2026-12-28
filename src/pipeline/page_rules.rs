//! Rules for links made through VocaDB, UtaiteDB and TouhouDB pages
//! (docs/VOCADB.md, "Joining rules").
//!
//! A page is a database's statement about a song or an artist, not another
//! upload, so what it may join is checked here, where the links are made: the
//! flush (a page's video links) and soft-dedup (bridges). The matcher's scores
//! are not touched; a refused merge is kept as a suggestion for a person.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::{Arc, LazyLock},
};

use regex::Regex;

use crate::musicdb::{MusicDb, RecordingRow};
use crate::providers::{
    FetchProvider, ISRC_DURATION_TOLERANCE_MS, StatedRecording,
    backends::vocadb::{Site, links::profile},
};

type Pair = (String, String);

/// Lengths further apart than this are different versions.
const VERSION_LENGTH_MS: i64 = 30_000;

pub fn is_page_source(source: &str) -> bool {
    Site::from_source(source).is_some()
}

/// Version words, by what they say about a recording. Two recordings of one
/// song must carry the same ones.
static VERSIONS: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    [
        ("English", r"english (?:ver|version|cover)\b|\(english\)|\[english\]|英語版|英語ver"),
        // ライブ only as a word of its own: ラブライブ and ドライブ are not live.
        ("live", r"\blive (?:ver|version|at|from)\b|[(\[（【]live\b|live ?(?:映像|音源)|(?:^|[^ァ-ヶー])ライブ(?:[^ァ-ヶー]|$)|ライブ(?:版|映像|音源)|生歌"),
        ("short", r"tv ?size|tv ?ver|anime ?ver|short ?ver|game ?ver|cut ?ver|one ?chorus|(?:^|[^ァ-ヶー])ショート(?:[^ァ-ヶー]|$)|ショート(?:版|バージョン)|tvサイズ"),
        ("instrumental", r"instrumental|\binst\b|inst\.|off ?vocal|karaoke|カラオケ|インスト"),
        ("remix", r"remix|リミックス|bootleg"),
        ("acoustic", r"acoustic|アコースティック|unplugged"),
        ("remake", r"remake|re-?record|self ?cover|セルフカバー|リメイク|\b20\d\d ?ver|周年(?:記念)? ?ver|【\d+周年】"),
        ("sing-along", r"sing-?along"),
    ]
    .into_iter()
    .map(|(name, p)| (name, Regex::new(&format!("(?i){p}")).expect("version pattern")))
    .collect()
});

static COVER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)歌ってみた|\bcover(?:ed)?\b|カバー").expect("cover pattern"));

/// Who a title says sings.
static FEATURED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\bfeat\.?|\bft\.|\bcovered by\b)\s*([^/／】\]|｜]+)").expect("feat pattern")
});

fn versions<'a>(titles: impl Iterator<Item = &'a String> + Clone) -> BTreeSet<&'static str> {
    VERSIONS
        .iter()
        .filter(|(_, re)| titles.clone().any(|t| re.is_match(t)))
        .map(|(name, _)| *name)
        .collect()
}

fn squash(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The words of a name in any order: `Nakuru Aitsuki` is `Aitsuki Nakuru`.
fn words(s: &str) -> Vec<String> {
    let mut words: Vec<String> = s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    words.sort_unstable();
    words
}

/// Whether `text` names one of `names`.
fn names_one(text: &str, names: &[String]) -> bool {
    let swapped = words(text);
    if swapped.len() > 1 && names.iter().any(|n| words(n) == swapped) {
        return true;
    }
    let text = squash(text);
    names.iter().map(|n| squash(n)).any(|name| {
        !name.is_empty() && (text == name || (name.chars().count() >= 2 && text.contains(&name)))
    })
}

/// Why `page` is not about `rec`, or `None` if it may be.
pub fn page_refusal(page: &StatedRecording, rec: &RecordingRow) -> Option<String> {
    if let (Some(a), Some(b)) = (page.duration_ms, rec.duration_ms)
        && (a - b).abs() > VERSION_LENGTH_MS
    {
        return Some(format!("length {}s, the page's {}s", b / 1000, a / 1000));
    }
    let kind = page.song_type.as_str();
    let page_versions = versions(page.titles.iter());
    let extra = versions(rec.titles.iter()).into_iter().find(|v| {
        !page_versions.contains(v)
            && !matches!(
                (kind, *v),
                ("Remix", "remix")
                    | ("Instrumental", "instrumental")
                    | ("Live", "live")
                    | ("ShortVersion", "short")
                    | ("Remaster", "remake")
            )
    });
    if let Some(v) = extra {
        return Some(format!("a {v} version, the page's song is not"));
    }
    if page.vocalists.is_empty() {
        return None;
    }
    for title in &rec.titles {
        for featured in FEATURED.captures_iter(title) {
            if !names_one(&featured[1], &page.people) {
                return Some(format!("sung by {}, not on the page", featured[1].trim()));
            }
        }
    }
    let of = |performer: &[String], names: &[String]| performer.iter().any(|p| names_one(p, names));
    let page_sings = rec.performers.iter().any(|p| of(p, &page.vocalists))
        || rec.titles.iter().any(|t| names_one(t, &page.vocalists));
    if page_sings {
        return None;
    }
    if let Some(outsider) = rec.performers.iter().find(|p| !of(p, &page.people)) {
        return Some(format!(
            "credits {}, and none of the page's singers",
            outsider.first().map_or("?", String::as_str)
        ));
    }
    if kind != "Cover" && rec.titles.iter().any(|t| COVER.is_match(t)) {
        return Some("a cover, the page's song is not".into());
    }
    None
}

/// Why two sides' recordings are not one, or `None` if they may be.
pub fn versions_differ(a: &[RecordingRow], b: &[RecordingRow]) -> Option<String> {
    if a.is_empty() || b.is_empty() {
        return None;
    }
    let of = |side: &[RecordingRow]| versions(side.iter().flat_map(|r| &r.titles));
    if let Some(v) = of(a).symmetric_difference(&of(b)).next() {
        return Some(format!("only one side is a {v} version"));
    }
    let lengths =
        |side: &[RecordingRow]| -> Vec<i64> { side.iter().filter_map(|r| r.duration_ms).collect() };
    let (x, y) = (lengths(a), lengths(b));
    if !x.is_empty()
        && !y.is_empty()
        && !x
            .iter()
            .any(|x| y.iter().any(|y| (x - y).abs() <= VERSION_LENGTH_MS))
    {
        return Some("clearly different lengths".into());
    }
    None
}

/// What the pages among `pairs` say.
pub fn stated(providers: &[Arc<dyn FetchProvider>], pair: &Pair) -> Option<StatedRecording> {
    is_page_source(&pair.0)
        .then(|| {
            providers
                .iter()
                .find_map(|p| p.stated_recording(&pair.0, &pair.1))
        })
        .flatten()
}

/// Why two tracks must not be merged on their own, when either holds a page.
pub async fn track_refusal(
    db: &MusicDb,
    providers: &[Arc<dyn FetchProvider>],
    a: &[i64],
    b: &[i64],
) -> anyhow::Result<Option<String>> {
    let split = |rows: Vec<RecordingRow>| -> (Vec<StatedRecording>, Vec<RecordingRow>) {
        let mut pages = Vec::new();
        let mut recordings = Vec::new();
        for row in rows {
            if is_page_source(&row.source) {
                pages.extend(stated(providers, &(row.source, row.identifier)));
            } else {
                recordings.push(row);
            }
        }
        (pages, recordings)
    };
    let (pages_a, a) = split(db.recording_rows(a, true).await?);
    let (pages_b, b) = split(db.recording_rows(b, true).await?);
    if pages_a.is_empty() && pages_b.is_empty() {
        return Ok(None);
    }
    for page in pages_a.iter().chain(&pages_b) {
        if let Some(why) = a.iter().chain(&b).find_map(|r| page_refusal(page, r)) {
            return Ok(Some(why));
        }
    }
    // Two pages, on whichever sites, must be about one version too.
    for page in &pages_a {
        for other in &pages_b {
            let as_recording = RecordingRow {
                duration_ms: other.duration_ms,
                titles: other.titles.clone(),
                performers: other.vocalists.iter().map(|v| vec![v.clone()]).collect(),
                ..Default::default()
            };
            let apart = !page.vocalists.is_empty()
                && !other.vocalists.is_empty()
                && !other
                    .vocalists
                    .iter()
                    .any(|v| names_one(v, &page.vocalists));
            if apart {
                return Ok(Some("the two pages name different singers".into()));
            }
            if let (Some(x), Some(y)) = (page.duration_ms, as_recording.duration_ms)
                && (x - y).abs() > VERSION_LENGTH_MS
            {
                return Ok(Some("the two pages' lengths differ".into()));
            }
        }
    }
    Ok(versions_differ(&a, &b))
}

/// Everything one side of a proposed artist merge holds.
#[derive(Debug, Default)]
pub struct ArtistSide {
    pub pairs: Vec<Pair>,
}

impl ArtistSide {
    pub async fn load(db: &MusicDb, entries: &[i64]) -> anyhow::Result<Self> {
        Ok(Self {
            pairs: db.pairs_by_entry_ids(entries).await?,
        })
    }

    pub fn has_page(&self) -> bool {
        self.pairs.iter().any(|p| is_page_source(&p.0))
    }

    /// Only database pages: not an artist the library had yet.
    pub fn only_pages(&self) -> bool {
        !self.pairs.is_empty() && self.pairs.iter().all(|p| is_page_source(&p.0))
    }

    fn accounts(&self) -> HashSet<String> {
        self.pairs
            .iter()
            .filter_map(|(_, identifier)| profile(identifier))
            .map(|p| p.key)
            .collect()
    }
}

/// Whether both sides state one account, or are credited on one song: the
/// same library song, or tracks of one title and length.
pub async fn artists_tied(db: &MusicDb, a: &ArtistSide, b: &ArtistSide) -> anyhow::Result<bool> {
    if !a.accounts().is_disjoint(&b.accounts()) {
        return Ok(true);
    }
    let left = db.credited_tracks(&a.pairs).await?;
    let right = db.credited_tracks(&b.pairs).await?;
    if left.is_empty() || right.is_empty() {
        return Ok(false);
    }
    let identity = db
        .relation_neighborhood(left.iter().chain(&right).copied())
        .await?
        .soft_identity_projection();
    let canon = |id: &i64| identity.component_of(*id).unwrap_or(*id);
    let songs: HashSet<i64> = left.iter().map(canon).collect();
    if right.iter().any(|id| songs.contains(&canon(id))) {
        return Ok(true);
    }
    let mut lengths: HashMap<String, Vec<i64>> = HashMap::new();
    for row in db.recording_rows(&left, false).await? {
        let Some(ms) = row.duration_ms else { continue };
        for title in &row.titles {
            lengths.entry(squash(title)).or_default().push(ms);
        }
    }
    Ok(db.recording_rows(&right, false).await?.iter().any(|row| {
        row.duration_ms.is_some_and(|ms| {
            row.titles.iter().any(|title| {
                lengths.get(&squash(title)).is_some_and(|others| {
                    others
                        .iter()
                        .any(|o| (o - ms).abs() <= ISRC_DURATION_TOLERANCE_MS)
                })
            })
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(title: &str) -> Vec<&'static str> {
        versions([title.to_string()].iter()).into_iter().collect()
    }

    #[test]
    fn version_words_are_words() {
        assert_eq!(found("ラブライブ！ リリックビデオ"), [""; 0]);
        assert_eq!(found("ドライブ・ショートカット"), [""; 0]);
        assert_eq!(found("〔5周年に〕ODDS&ENDS 歌ってみた"), [""; 0]);
        assert_eq!(found("【10周年】曲 歌ってみた"), ["remake"]);
        assert_eq!(found("天月 LIVE映像"), ["live"]);
        assert_eq!(found("【ライブ】曲"), ["live"]);
        assert_eq!(found("曲 ショートver"), ["short"]);
    }

    #[test]
    fn a_name_in_either_word_order() {
        let names = ["Aitsuki Nakuru".to_string()];
        assert!(names_one("Nakuru Aitsuki", &names));
        assert!(!names_one("Nakuru", &names));
    }
}
