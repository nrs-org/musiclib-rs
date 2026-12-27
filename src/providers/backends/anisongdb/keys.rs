//! One spelling for titles and names written in Japanese, romaji or Latin
//! script. Kanji are read by `kakasi`'s dictionary, which gets some readings
//! wrong: that only loses a match, since a key must be equal.

use std::{collections::BTreeSet, sync::LazyLock};

use regex::Regex;
use unicode_normalization::UnicodeNormalization as _;

/// Hiragana (katakana is shifted onto it) with its Hepburn reading.
const KANA: &str = "あa いi うu えe おo かka きki くku けke こko がga ぎgi ぐgu げge ごgo \
さsa しshi すsu せse そso ざza じji ずzu ぜze ぞzo たta ちchi つtsu てte とto だda ぢji づzu \
でde どdo なna にni ぬnu ねne のno はha ひhi ふfu へhe ほho ばba びbi ぶbu べbe ぼbo ぱpa ぴpi \
ぷpu ぺpe ぽpo まma みmi むmu めme もmo やya ゆyu よyo らra りri るru れre ろro わwa ゐi ゑe \
をo んn ゔvu ぁa ぃi ぅu ぇe ぉo ゃya ゅyu ょyo ゎwa";

fn reading(c: char) -> Option<&'static str> {
    static MAP: LazyLock<std::collections::HashMap<char, &'static str>> = LazyLock::new(|| {
        KANA.split_whitespace()
            .map(|pair| {
                let mut chars = pair.chars();
                let kana = chars.next().expect("a kana");
                (kana, chars.as_str())
            })
            .collect()
    });
    MAP.get(&c).copied()
}

/// Katakana as hiragana.
fn fold_kana(c: char) -> char {
    match c {
        'ァ'..='ヴ' => char::from_u32(c as u32 - 0x60).unwrap_or(c),
        _ => c,
    }
}

/// `text` (NFKC, lower case) with its kana romanised. `particles` reads は
/// and へ as they are said when they mark a phrase.
fn romanise(text: &str, particles: bool) -> String {
    let mut out = String::new();
    let mut double = false;
    for c in text.chars().map(fold_kana) {
        if c == 'っ' {
            double = true;
            continue;
        }
        if c == 'ー' {
            continue;
        }
        let read = match c {
            'は' if particles => Some("wa"),
            'へ' if particles => Some("e"),
            _ => reading(c),
        };
        let Some(mut read) = read.map(str::to_owned) else {
            double = false;
            out.push(c);
            continue;
        };
        // きゃ, しゅ, ふぁ: the small kana changes the one before.
        if matches!(c, 'ゃ' | 'ゅ' | 'ょ') && out.ends_with('i') {
            out.pop();
            if ["sh", "ch", "j"].iter().any(|s| out.ends_with(s)) {
                read.remove(0);
            }
        } else if matches!(c, 'ぁ' | 'ぃ' | 'ぅ' | 'ぇ' | 'ぉ') && out.ends_with(['i', 'u']) {
            let prefix = &out[..out.len() - 1];
            if ["f", "v", "j", "ch", "sh", "t", "d", "w"]
                .iter()
                .any(|s| prefix.ends_with(s))
            {
                out.pop();
            }
        }
        if std::mem::take(&mut double)
            && let Some(first) = read.chars().next()
        {
            out.push(if first == 'c' { 't' } else { first });
        }
        out.push_str(&read);
    }
    out
}

/// The words of a romanised text, long vowels written short.
fn words(text: &str) -> Vec<String> {
    let text: String = text
        .nfkd()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect::<String>()
        .replace(['\'', '’'], "")
        .replace('&', " and ");
    // Kana marks decomposed above go back onto their kana.
    let text: String = text.nfc().collect();
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| {
            w.replace("ou", "o")
                .replace("oo", "o")
                .replace("uu", "u")
                .replace("wo", "o")
        })
        .collect()
}

fn is_kanji(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '々')
}

/// The text as written, then with its kanji read, each romanised.
fn spellings(text: &str) -> Vec<String> {
    let text = text.nfkc().collect::<String>();
    let read = text
        .chars()
        .any(is_kanji)
        .then(|| kakasi::convert(&text).hiragana.to_lowercase());
    let mut out: Vec<String> = Vec::new();
    for text in std::iter::once(text.to_lowercase()).chain(read) {
        for particles in [false, true] {
            let spelling = romanise(&text, particles);
            if !out.contains(&spelling) {
                out.push(spelling);
            }
        }
    }
    out
}

/// The keys a title is compared by. Equal titles share one.
pub fn title_keys(title: &str) -> BTreeSet<String> {
    spellings(title)
        .iter()
        .map(|s| words(s).concat())
        .filter(|k| !k.is_empty())
        .collect()
}

/// The keys a name is compared by: as written, reversed and with its words
/// sorted, since family and given name come in either order.
pub fn name_keys(name: &str) -> BTreeSet<String> {
    let name = name.strip_suffix(" - Topic").unwrap_or(name);
    let mut out = BTreeSet::new();
    for spelling in spellings(name) {
        let mut parts = words(&spelling);
        out.insert(parts.concat());
        parts.reverse();
        out.insert(parts.concat());
        parts.sort();
        out.insert(parts.concat());
    }
    out.retain(|k| !k.is_empty());
    out
}

static CV: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(.+?)\s*[\(（\[]\s*(?:c\.?\s?v\s?[.:：]?|voiced by)\s*[:：]?\s*(.+?)\s*[\)）\]]$",
    )
    .expect("valid regex")
});

/// `Character (CV: Person)` as its two names.
pub fn character_and_voice(name: &str) -> Option<(&str, &str)> {
    let caps = CV.captures(name.trim())?;
    Some((caps.get(1)?.as_str(), caps.get(2)?.as_str()))
}

/// A name without what only tells it apart: Discogs' `(86)`, a byline's
/// `(from AliA)`.
pub fn plain_name(name: &str) -> &str {
    static SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\s*[\(（]\s*(?:[0-9]+|from\s[^)）]*)\s*[\)）]$").expect("valid regex")
    });
    let name = name.trim();
    SUFFIX
        .find(name)
        .map_or(name, |found| &name[..found.start()])
}

/// The names a byline joins, split outside brackets.
pub fn byline_parts(byline: &str) -> Vec<String> {
    static JOIN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(\s*[,、&＆×]\s*|\s+(?:and|x|with|feat\.?|ft\.?|featuring)\s+)")
            .expect("valid regex")
    });
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let (mut start, mut i) = (0, 0);
    while i < byline.len() {
        let c = byline[i..].chars().next().expect("within the text");
        match c {
            '(' | '（' | '[' => depth += 1,
            ')' | '）' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => {
                if let Some(found) = JOIN.find(&byline[i..]) {
                    parts.push(&byline[start..i]);
                    i += found.end();
                    start = i;
                    continue;
                }
            }
            _ => {}
        }
        i += c.len_utf8();
    }
    parts.push(&byline[start..]);
    parts
        .into_iter()
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Words that make a title name another recording of a song.
static VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?-u:\b)(tv|anime|movie|game|short|full)[\s-]*(size|edit|ver)(?-u:\b)|",
        r"tvサイズ|アニメver|(?-u:\b)(live|cover|covered|remix|remixed|rmx|mix|mixed|instrumental|inst|",
        r"karaoke|acoustic|piano|orchestra|orchestral|arrange|arranged|arrangement|ver|version|",
        r"edit|remaster|remastered|reprise|acappella|a ?cappella|demo|off ?vocal|solo|",
        r"self[- ]cover|english|nightcore|sped up|slowed)(?-u:\b)|",
        r"(カバー|歌ってみた|弾いてみた|叩いてみた|踊ってみた|ライブ|カラオケ|バージョン|アレンジ|伴奏|生演奏)"
    ))
    .expect("valid regex")
});

/// The version words of a title, lower case.
pub fn version_words(title: &str) -> BTreeSet<String> {
    let title: String = title.nfkc().collect();
    VERSION
        .find_iter(&title)
        .map(|m| m.as_str().to_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same_title(a: &str, b: &str) -> bool {
        !title_keys(a).is_disjoint(&title_keys(b))
    }

    #[test]
    fn kana_meets_romaji() {
        assert!(same_title("コネクト", "Konekuto"));
        assert!(same_title("恋文", "Koibumi"));
        assert!(same_title("だんご大家族", "Dango大家族"));
        assert!(same_title(
            "きみのしらないものがたり",
            "Kimi no Shiranai Monogatari"
        ));
        assert!(same_title("がっこう", "Gakkou"));
        assert!(same_title("しゃぼんだま", "Shabon Dama"));
        assert!(same_title("ファイト", "Faito"));
        assert!(same_title("あしたはれ", "Ashita wa Re"));
        assert!(same_title("Tōkyō", "Toukyou"));
        assert!(same_title("Don't say \"lazy\"", "Dont Say Lazy"));
        assert!(!same_title("コネクト", "Connect"));
    }

    #[test]
    fn names_match_in_either_order() {
        assert!(!name_keys("Ishida Yoko").is_disjoint(&name_keys("Yoko Ishida")));
        assert!(!name_keys("Anna Yano").is_disjoint(&name_keys("やのあんな")));
        assert!(!name_keys("LiSA - Topic").is_disjoint(&name_keys("Lisa")));
    }

    #[test]
    fn bylines_split_outside_brackets() {
        assert_eq!(
            byline_parts("Megumin (CV: Rie Takahashi), Aqua (CV: Sora Amamiya) & Max"),
            [
                "Megumin (CV: Rie Takahashi)",
                "Aqua (CV: Sora Amamiya)",
                "Max"
            ]
        );
        assert_eq!(byline_parts("Sphere (A & B)"), ["Sphere (A & B)"]);
        assert_eq!(plain_name("AYAME(from AliA)"), "AYAME");
        assert_eq!(plain_name("Chico (86)"), "Chico");
        assert_eq!(
            character_and_voice("チノ（CV.水瀬いのり）"),
            Some(("チノ", "水瀬いのり"))
        );
    }

    #[test]
    fn version_words_are_whole_words() {
        for title in [
            "Connect -TV Size-",
            "Connect (TV ver.)",
            "Connect [Live]",
            "Connect カバー",
            "Connect (instrumental)",
            "Cagayake!GIRLS (4人Ver.)",
            "Agape (DJ-mixed: アニソン)",
        ] {
            assert!(!version_words(title).is_empty(), "{title}");
        }
        for title in ["Alive", "Discovery", "Mixture", "Universe"] {
            assert!(version_words(title).is_empty(), "{title}");
        }
    }
}
