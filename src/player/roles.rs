//! One vocabulary for what providers call the same job.
//!
//! Sources name roles freely (`Written-By`, `Recordingarranger`,
//! `Drums [Tambourine]`). The database keeps what they wrote, since import
//! rules and the matcher read it; everything that shows or interprets
//! credits translates it here first. The names are MusicBrainz's
//! relationship types, its attributes included (`vocal` + `background
//! vocals`, `instrument` + `guitar`), plus `featuring`, `listed_artist` and
//! `uploader`. A label nothing here knows is kept as written, with
//! `known: false`.
//!
//! Two of them stay as vague as the source left them: `writer` doesn't say
//! words or music, and `featuring` doesn't say doing what.

use serde::Serialize;
use unicode_normalization::UnicodeNormalization as _;

use crate::providers::backends::vocadb;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Role {
    pub role: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attributes: Vec<String>,
    pub known: bool,
    /// Read into what the source left unsaid (a VocaDB `Default`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub guessed: bool,
    /// Taken from the original version of the song.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub inherited: bool,
}

impl Role {
    fn new(role: &str, attributes: &[&str]) -> Self {
        Self {
            role: role.to_owned(),
            attributes: attributes.iter().map(|a| (*a).to_owned()).collect(),
            known: true,
            guessed: false,
            inherited: false,
        }
    }

    fn unknown(label: &str) -> Self {
        Self {
            known: false,
            ..Self::new(label, &[])
        }
    }

    fn with(mut self, attributes: &[String]) -> Self {
        for attr in attributes {
            push_unique_ci(&mut self.attributes, attr);
        }
        self
    }

    pub fn is(&self, role: &str) -> bool {
        self.role.eq_ignore_ascii_case(role)
    }

    /// Whether this already says all that `other` does. Backing vocals don't
    /// say someone sings the lead.
    pub fn covers(&self, other: &Role) -> bool {
        self.is(&other.role)
            && only_backs(&self.attributes) == only_backs(&other.attributes)
            && other.attributes.iter().all(|a| {
                self.attributes
                    .iter()
                    .any(|own| own.eq_ignore_ascii_case(a))
            })
    }
}

pub(super) fn push_unique_ci(list: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if !value.is_empty() && !list.iter().any(|known| known.eq_ignore_ascii_case(value)) {
        list.push(value.to_owned());
    }
}

/// Whether a `vocal` with these attributes is backing vocals and no more. A
/// choir's are: what one source calls choir vocals is another's chorus.
pub fn only_backs(attributes: &[String]) -> bool {
    let has = |name: &str| attributes.iter().any(|a| a.eq_ignore_ascii_case(name));
    (has("background vocals") || has("choir vocals")) && !has("lead vocals")
}

/// Whether a source's credit for a role counts only where no other source
/// states that role. The user's edits, MusicBrainz, the YouTube Topic text,
/// UtaiteDB and VocaDB all come before AnisongDB.
pub fn gives_way(source: &str) -> bool {
    source == crate::musicdb::ANISONGDB_SOURCE
}

/// The roles a stored credit states: one, except for a Discogs credit
/// listing several. `extra` is the credit's stored metadata.
pub fn stated_roles(source: &str, role: &str, extra: &serde_json::Value) -> Vec<Role> {
    if source == "discogs" {
        return discogs_roles(role);
    }
    if let Some(site) = vocadb::Site::from_source(source) {
        return vocadb_roles(site, role, extra);
    }
    let attributes: Vec<String> = extra["attributes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str().map(str::to_owned))
        .collect();
    let roles = if source == "musicbrainz" && !role.trim().is_empty() {
        // Its own vocabulary, not a label to read.
        vec![Role::new(role.trim(), &[])]
    } else {
        label_roles(role)
    };
    roles.into_iter().map(|r| r.with(&attributes)).collect()
}

/// A VocaDB-family credit, read with what was stored about its song
/// (`providers/backends/vocadb/roles.rs`).
fn vocadb_roles(site: vocadb::Site, role: &str, extra: &serde_json::Value) -> Vec<Role> {
    let facts = serde::Deserialize::deserialize(extra).unwrap_or_default();
    vocadb::roles::read(site, role, &facts)
        .into_iter()
        .map(|read| Role {
            attributes: read.attributes.iter().map(|a| (*a).to_owned()).collect(),
            role: read.role,
            known: read.known,
            guessed: read.guessed,
            inherited: read.inherited,
        })
        .collect()
}

/// The roles in one line of credits stated as text (`youtube_api/topic.rs`):
/// `Composer, Producer`, `Composer Lyricist`, `Recordingarranger`,
/// `Re- Mixer`.
pub fn text_roles(line: &str) -> Vec<Role> {
    line.split(',')
        .map(|part| {
            part.replace("- ", "-")
                .replace("( ", "(")
                .replace("& ", "&")
        })
        // These say nothing, or only what the byline does.
        .filter(|part| {
            !["unknown", "other", "artist", "main artist"]
                .contains(&part.trim().to_lowercase().as_str())
        })
        .flat_map(|part| label_roles(&part))
        .collect()
}

/// Discogs stores several roles in one comma-separated string with optional
/// `[qualifier]`s: `Composed By, Instruments [All Other Instruments]`.
fn discogs_roles(raw: &str) -> Vec<Role> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, ch) in raw.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&raw[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&raw[start..]);

    let mut out = Vec::new();
    for part in parts {
        let mut base = String::new();
        let mut qualifiers = Vec::new();
        let mut rest = part.trim();
        while let Some(open) = rest.find('[') {
            base.push_str(&rest[..open]);
            let after_open = &rest[open + 1..];
            let Some(close) = after_open.find(']') else {
                base.push_str(&rest[open..]);
                rest = "";
                break;
            };
            qualifiers.push(after_open[..close].trim());
            rest = &after_open[close + 1..];
        }
        base.push_str(rest);
        for mut role in label_roles(&base) {
            for qualifier in &qualifiers {
                qualify(&mut role, qualifier);
            }
            out.push(role);
        }
    }
    out
}

/// Adds what a Discogs `[qualifier]` says about `role`. It is the sleeve's
/// own wording, so often just the role again (`Lyrics By [作詞]`), and
/// sometimes a more exact one (`Arranged By [Strings]`).
fn qualify(role: &mut Role, qualifier: &str) {
    if role.is("arranger") {
        let qualifier = qualifier.to_lowercase();
        let part = qualifier
            .trim_end_matches(" by")
            .trim_end_matches(" arranged")
            .trim_end_matches(" arrangement")
            .trim_end_matches(" arrange");
        if let Some(exact) = arranger_of(part) {
            *role = exact.with(&role.attributes);
            return;
        }
    }
    match label_roles(qualifier).as_slice() {
        [same] if same.known && same.role == role.role => {
            *role = role.clone().with(&same.attributes);
        }
        _ => {
            let word = qualifier.to_lowercase();
            let attribute = match word.as_str() {
                "assisted" | "assisted by" | "assistant" => "assistant",
                "additional" | "additional by" => "additional",
                _ => qualifier,
            };
            push_unique_ci(&mut role.attributes, attribute);
        }
    }
}

/// Words that qualify any role, as MusicBrainz attributes.
const MODIFIERS: &[(&str, &str)] = &[
    ("additional", "additional"),
    ("assistant", "assistant"),
    ("asst.", "assistant"),
    ("associate", "associate"),
    ("executive", "executive"),
    ("co", "co"),
];

/// What a label written for people names. Empty for a blank one.
fn label_roles(label: &str) -> Vec<Role> {
    let label = label.trim();
    if label.is_empty() {
        return Vec::new();
    }
    let lower = label.nfkc().collect::<String>().to_lowercase();
    if let Some(roles) = lookup(&lower) {
        return roles;
    }
    // `Additional Vocals`, `Co-Producer`, `Coarranger`, `Additionalproducer`.
    for (word, attribute) in MODIFIERS {
        let Some(rest) = lower.strip_prefix(word) else {
            continue;
        };
        let rest = rest.trim_start_matches([' ', '-']);
        let roles = label_roles(rest);
        if !roles.is_empty() && roles.iter().all(|r| r.known) {
            return roles
                .into_iter()
                .map(|r| r.with(&[(*attribute).to_owned()]))
                .collect();
        }
    }
    vec![Role::unknown(label)]
}

/// `label` is lower case.
fn lookup(label: &str) -> Option<Vec<Role>> {
    let one = |role: &str, attributes: &[&str]| Some(vec![Role::new(role, attributes)]);
    match label {
        "listed_artist" | "main" => one("listed_artist", &[]),
        "uploader" => one("uploader", &[]),
        "featuring" | "featured artist" => one("featuring", &[]),

        "composer" | "composed by" | "music by" | "作曲" => one("composer", &[]),
        // On labels' own credits, the author is who wrote the words (the
        // term of the rights societies).
        "lyricist" | "lyrics" | "lyrics by" | "words by" | "author" | "作詞" => {
            one("lyricist", &[])
        }
        "composer lyricist" | "words & music by" | "作詞作曲" | "作詞・作曲" => {
            Some(vec![Role::new("composer", &[]), Role::new("lyricist", &[])])
        }
        "writer" | "written-by" | "written by" | "songwriter" => one("writer", &[]),
        "translator" | "translated by" => one("translator", &[]),
        "librettist" => one("librettist", &[]),
        "arranger" | "arranged by" | "arrange" | "arrangement" | "編曲" => one("arranger", &[]),
        "orchestrator" | "orchestrated by" => one("orchestrator", &[]),
        "remixer" | "remix" | "re-mixer" | "remixed by" => one("remixer", &[]),

        "vocal" | "vocals" | "vocals by" | "vocalist" | "voice" | "singer" | "歌" | "唄"
        | "ボーカル" | "ヴォーカル" => one("vocal", &[]),
        "lead vocal" | "lead vocals" | "lead vocalist" => one("vocal", &["lead vocals"]),
        "background"
        | "background vocal"
        | "background vocals"
        | "background vocalist"
        | "backing vocal"
        | "backing vocals"
        | "backing vocalist"
        | "chorus"
        | "コーラス" => one("vocal", &["background vocals"]),
        "choir" | "choir vocals" => one("vocal", &["choir vocals"]),
        "speech" | "narrator" | "spoken vocals" => one("vocal", &["spoken vocals"]),
        "featured vocals" => one("vocal", &["guest"]),
        "vocal solo" => one("vocal", &["solo"]),
        "rap" | "rapper" | "rap vocalist" => one("vocal", &["rap"]),
        "bassvocalist" | "bass vocalist" | "bass (vocal)" => one("vocal", &["bass vocals"]),

        "performer" | "associated performer" | "performance" => one("performer", &[]),
        "orchestra" | "performing orchestra" => one("performing orchestra", &[]),
        "conductor" | "conducted by" => one("conductor", &[]),
        "chorus master" => one("chorus master", &[]),
        "instrument" | "instruments" | "all instruments" | "instrumentation by" | "musician"
        | "musicians" => one("instrument", &[]),

        "producer" | "produced by" | "production" | "music production" | "musicproduction" => {
            one("producer", &[])
        }
        "vocal producer" => one("producer", &["vocal"]),
        "mix" | "mixer" | "mixed by" | "mixing" | "ミックス" => one("mix", &[]),
        "mastering" | "masterer" | "mastered by" => one("mastering", &[]),
        "recording" | "recorded by" | "tracking by" => one("recording", &[]),
        "editor" | "edited by" | "digital editor" | "sound editor" | "soundeditor" => {
            one("editor", &[])
        }
        "voice editor" | "vocal editing" => one("editor", &["vocal"]),
        "sound effects" | "sound effects (sfx)" => one("sound effects", &[]),
        "field recording" => one("field recordist", &[]),
        "lacquer cut by" => one("lacquer cut", &[]),
        "mix-dj" | "dj mix" => one("mix-DJ", &[]),
        "compiler" | "compiled by" => one("compiler", &[]),

        "illustration" | "illustrator" | "illustrated by" | "イラスト" => {
            one("illustration", &[])
        }
        "artwork" | "artwork by" | "cover" => one("artwork", &[]),
        "design" => one("design", &[]),
        "graphic design" | "graphic designer" | "graphic artist" | "graphics" => {
            one("graphic design", &[])
        }
        "art direction" | "art director" => one("art direction", &[]),
        "creative direction" | "creative director" => one("creative direction", &[]),
        "photography" | "photography by" => one("photography", &[]),
        "animation" => one("animation", &[]),
        "video director" | "film director" => one("video director", &[]),
        "cinematographer" | "director of photography" => one("cinematographer", &[]),
        "choreographer" | "choreography" => one("choreographer", &[]),
        "booklet editor" => one("booklet editor", &[]),
        "liner notes" => one("liner notes", &[]),
        "publishing" | "music publisher" => one("publishing", &[]),
        _ => instrument(label)
            .map(|name| Role::new("instrument", &[name]))
            .or_else(|| compound(label))
            .map(|role| vec![role]),
    }
}

/// Labels built from a part and a job: `Strings Arranger`, `Hornarranger`,
/// `Drum Programmer`, `Assistant Vocal Recording Engineer`.
fn compound(label: &str) -> Option<Role> {
    let part_of = |suffixes: &[&str]| {
        suffixes
            .iter()
            .find_map(|suffix| label.strip_suffix(suffix))
            .map(str::trim)
    };
    if let Some(part) = part_of(&["arranger", "arrangement"]) {
        return arranger_of(part);
    }
    if let Some(part) = part_of(&["programmer", "programming", "programmed by"]) {
        return match part {
            "" | "computermusic" => Some(Role::new("programming", &[])),
            _ => Some(Role::new("programming", &[instrument(part)?])),
        };
    }
    if let Some(part) = part_of(&["technician"]) {
        return Some(Role::new("instrument technician", &[instrument(part)?]));
    }
    let mut attributes = Vec::new();
    let mut words: Vec<&str> = part_of(&["engineer"])?.split_whitespace().collect();
    words.retain(|word| {
        let attribute = match *word {
            "assistant" | "asst." | "second" => "assistant",
            "additional" => "additional",
            "immersive" => "immersive",
            "digital" | "audio" => return false,
            _ => return true,
        };
        push_unique_ci(&mut attributes, attribute);
        false
    });
    let role = match words.last().copied() {
        Some("mixing" | "mix") => "mix",
        Some("mastering" | "remastering") => "mastering",
        Some("recording") => "recording",
        Some("editing") => "editor",
        _ => "engineer",
    };
    if role != "engineer" {
        words.pop();
    }
    let role = match words.join(" ").as_str() {
        "" => Role::new(role, &[]),
        "vocal" => Role::new(role, &["vocal"]),
        part => Role::new(role, &[instrument(part)?]),
    };
    Some(role.with(&attributes))
}

/// Who arranges `part`: the whole recording, the voices, or an instrument.
fn arranger_of(part: &str) -> Option<Role> {
    Some(match part {
        "" | "recording" | "music" | "work" | "performance" => Role::new("arranger", &[]),
        "co" | "co-" => Role::new("arranger", &["co"]),
        "vocal" => Role::new("vocal arranger", &[]),
        "chorus" => Role::new("vocal arranger", &["background vocals"]),
        "choir" => Role::new("vocal arranger", &["choir vocals"]),
        "rhythm" => Role::new("instrument arranger", &["rhythm section"]),
        _ => Role::new("instrument arranger", &[instrument(part)?]),
    })
}

/// An instrument's MusicBrainz name.
fn instrument(label: &str) -> Option<&'static str> {
    // Spelled differently there.
    const OTHER_NAMES: &[(&str, &str)] = &[
        ("drum", "drums (drum set)"),
        ("drums", "drums (drum set)"),
        ("keyboards", "keyboard"),
        ("electric bass", "electric bass guitar"),
        ("synth", "synthesizer"),
        ("synth bass", "bass synthesizer"),
        ("string", "strings"),
        ("violoncello", "cello"),
        ("contrabass", "double bass"),
        ("upright bass", "double bass"),
        ("horns", "horn"),
        ("saxophones", "saxophone"),
        ("fluegelhorn", "flugelhorn"),
        ("piccolo flute", "piccolo"),
        ("bells", "bell"),
        ("cymbal", "cymbals"),
        ("snare", "snare drum"),
        ("tom tom", "tom-tom"),
        ("talkbox", "talk box"),
        ("rhodes piano", "Rhodes piano"),
        ("fender rhodes piano", "Rhodes piano"),
        ("hammond organ", "Hammond organ"),
        ("guitar (electric)", "electric guitar"),
        ("guitar (any type)", "guitar"),
        ("guitarra", "guitar"),
        ("whistling", "whistle"),
        ("clapping", "handclaps"),
        ("scratches", "turntable"),
        ("turntables", "turntable"),
        ("blues harp", "harmonica"),
    ];
    const SAME_NAME: &[&str] = &[
        "accordion",
        "acoustic bass",
        "acoustic guitar",
        "alto saxophone",
        "autoharp",
        "banjo",
        "baritone saxophone",
        "bass",
        "bass clarinet",
        "bass guitar",
        "bass synthesizer",
        "bass trombone",
        "bassoon",
        "body percussion",
        "bongos",
        "bouzouki",
        "brass",
        "cabasa",
        "cajon",
        "celesta",
        "cello",
        "clarinet",
        "classical guitar",
        "clavinet",
        "congas",
        "contrabassoon",
        "cowbell",
        "double bass",
        "electric bass guitar",
        "electric guitar",
        "electric piano",
        "erhu",
        "euphonium",
        "finger snaps",
        "flugelhorn",
        "flute",
        "glockenspiel",
        "gong",
        "guitar",
        "handclaps",
        "harmonica",
        "harp",
        "harpsichord",
        "horn",
        "kalimba",
        "kazoo",
        "keyboard",
        "lead guitar",
        "lute",
        "mandolin",
        "marimba",
        "mellotron",
        "oboe",
        "organ",
        "pedal steel guitar",
        "percussion",
        "piano",
        "piccolo",
        "piccolo trumpet",
        "recorder",
        "rhythm guitar",
        "sampler",
        "saxophone",
        "shaker",
        "shakuhachi",
        "shamisen",
        "shinobue",
        "sitar",
        "slide guitar",
        "snare drum",
        "soprano saxophone",
        "steel guitar",
        "strings",
        "synthesizer",
        "tambourine",
        "tenor saxophone",
        "theremin",
        "timbales",
        "timpani",
        "tin whistle",
        "triangle",
        "trombone",
        "trumpet",
        "tuba",
        "upright piano",
        "vibraphone",
        "vibraslap",
        "viola",
        "violin",
        "vocoder",
        "whistle",
        "wind chimes",
    ];
    OTHER_NAMES
        .iter()
        .find(|(other, _)| *other == label)
        .map(|(_, name)| *name)
        .or_else(|| SAME_NAME.iter().find(|name| **name == label).copied())
}

/// How an artist appears in the byline: evidence for the image share of an
/// NRS role, never for what they did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Billing {
    Main,
    /// Behind a `feat.`.
    Featured,
    /// The person behind a character: `チノ (CV.水瀬いのり)`. The character
    /// has the billing its own place gives it.
    Voice,
    /// Whose channel it is on. No one says they are the artist.
    Uploader,
}

/// The billing of each artist of one source's artist line, from what joins
/// each to the next. Brackets are read across phrases, so `A (feat. B) & C`
/// features B alone, and a bare `CV:` covers the next name only.
pub fn billings<'a>(joinphrases: impl IntoIterator<Item = &'a str>) -> Vec<Billing> {
    let mut out = Vec::new();
    let mut now = Billing::Main;
    let mut outer = Vec::new();
    let mut before_bare_cv = None;
    for phrase in joinphrases {
        out.push(now);
        if let Some(before) = before_bare_cv.take() {
            now = before;
        }
        let phrase: String = phrase
            .nfkc()
            .filter(|c| *c != '.')
            .collect::<String>()
            .to_lowercase();
        let mut bracket = false;
        let mut rest = phrase.as_str();
        while let Some(c) = rest.chars().next() {
            let word_len = rest
                .find(|c: char| !c.is_ascii_alphabetic())
                .unwrap_or(rest.len());
            if word_len > 0 {
                match &rest[..word_len] {
                    "feat" | "ft" | "fe" | "featuring" => now = Billing::Featured,
                    "cv" => {
                        if !bracket {
                            before_bare_cv = Some(now);
                        }
                        now = Billing::Voice;
                    }
                    _ => {}
                }
                rest = &rest[word_len..];
                continue;
            }
            match c {
                '(' | '[' | '《' | '〈' | '【' | '「' | '『' => {
                    outer.push(now);
                    bracket = true;
                }
                ')' | ']' | '》' | '〉' | '】' | '」' | '』' => {
                    now = outer.pop().unwrap_or(now);
                    bracket = false;
                }
                _ => {}
            }
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn show(roles: Vec<Role>) -> Vec<String> {
        roles
            .into_iter()
            .map(|r| {
                let known = if r.known { "" } else { "?" };
                format!("{known}{}", [vec![r.role], r.attributes].concat().join("/"))
            })
            .collect()
    }

    #[test]
    fn topic_labels_become_roles() {
        let roles = |raw: &str| show(text_roles(raw));
        assert_eq!(roles("Composer, Lyricist"), ["composer", "lyricist"]);
        assert_eq!(
            roles("Vocalist, Composer Lyricist"),
            ["vocal", "composer", "lyricist"]
        );
        assert_eq!(roles("Producer, Re- Mixer"), ["producer", "remixer"]);
        assert_eq!(roles("Author"), ["lyricist"]);
        assert_eq!(roles("Background Vocalist"), ["vocal/background vocals"]);
        assert_eq!(roles("Bass ( Vocal)"), ["vocal/bass vocals"]);
        assert_eq!(roles("Electric Guitar"), ["instrument/electric guitar"]);
        assert_eq!(roles("A& R Direction"), ["?A&R Direction"]);
        assert!(roles("Unknown").is_empty());
        assert!(roles("Main Artist").is_empty());
    }

    #[test]
    fn compound_labels_name_a_part_and_a_job() {
        for (label, role) in [
            ("Recordingarranger", "arranger"),
            ("Coarranger", "arranger/co"),
            ("Stringarranger", "instrument arranger/strings"),
            ("Horns Arranger", "instrument arranger/horn"),
            ("Choir Arranger", "vocal arranger/choir vocals"),
            ("Drumprogrammer", "programming/drums (drum set)"),
            ("Guitar Technician", "instrument technician/guitar"),
            ("Mixing Second Engineer", "mix/assistant"),
            ("Immersive Mix Engineer", "mix/immersive"),
            (
                "Additional Vocal Recording Engineer",
                "recording/vocal/additional",
            ),
            ("Vocal Engineer", "engineer/vocal"),
            ("Second Engineer", "engineer/assistant"),
            ("Digital Editing Engineer", "editor"),
            ("Co- Producer", "producer/co"),
            ("Co- Executive Producer", "producer/executive/co"),
            ("Additionalvocalist", "vocal/additional"),
            // No instrument is called this, so it isn't guessed at.
            ("Production Engineer", "?Production Engineer"),
            ("Studio Technician", "?Studio Technician"),
            ("Compositor", "?Compositor"),
        ] {
            assert_eq!(show(text_roles(label)), [role], "{label}");
        }
    }

    #[test]
    fn backing_vocals_are_apart_from_the_lead() {
        let role = |label: &str| text_roles(label).remove(0);
        let backs = |label: &str| only_backs(&role(label).attributes);
        assert!(backs("Chorus") && backs("Choir"));
        assert!(!backs("Vocalist") && !backs("Lead Vocals"));
        assert!(role("Lead Vocals").covers(&role("Vocalist")));
        assert!(!role("Vocalist").covers(&role("Lead Vocals")));
        assert!(!role("Chorus").covers(&role("Vocalist")));
        assert!(!role("Guitar").covers(&role("Drums")));
    }

    #[test]
    fn discogs_credits_split_and_qualify() {
        let roles = |raw: &str| show(stated_roles("discogs", raw, &Value::Null));
        assert_eq!(
            roles("Composed By, Instruments [All, Other], Written-By"),
            ["composer", "instrument/All, Other", "writer"]
        );
        assert_eq!(roles("Lyrics By [作詞]"), ["lyricist"]);
        assert_eq!(roles("Mixed By [Assisted By]"), ["mix/assistant"]);
        assert_eq!(roles("Executive-Producer"), ["producer/executive"]);
        assert_eq!(
            roles("Arranged By [Strings Arrangement]"),
            ["instrument arranger/strings"]
        );
        assert_eq!(roles("Arranged By [Vocal Arrangement]"), ["vocal arranger"]);
        assert_eq!(roles("Arranged By [Arrange]"), ["arranger"]);
        assert_eq!(roles("Chorus [Gaya]"), ["vocal/background vocals/Gaya"]);
        assert_eq!(roles("Voice Actor"), ["?Voice Actor"]);
        assert!(roles("").is_empty());
    }

    #[test]
    fn musicbrainz_roles_keep_their_name() {
        let guitar = json!({"attributes": ["guitar", "additional"]});
        assert_eq!(
            show(stated_roles("musicbrainz", "instrument", &guitar)),
            ["instrument/guitar/additional"]
        );
        // Not in the table, but its own word for it.
        assert_eq!(
            show(stated_roles("musicbrainz", "misc", &Value::Null)),
            ["misc"]
        );
        assert_eq!(
            show(stated_roles("manual", "Vocals", &Value::Null)),
            ["vocal"]
        );
        assert_eq!(
            show(stated_roles("manual", "Lead dancer", &Value::Null)),
            ["?Lead dancer"]
        );
        assert_eq!(
            show(stated_roles("local", "main", &Value::Null)),
            ["listed_artist"]
        );
    }

    #[test]
    fn joinphrases_give_the_billing() {
        use Billing::{Featured as F, Main as M, Voice as V};
        let cases: &[(&[&str], &[Billing])] = &[
            (&[" & ", ""], &[M, M]),
            (&[" feat. ", " & ", ""], &[M, F, F]),
            (&["Feat.", ""], &[M, F]),
            (&[" (feat. ", ") & ", ""], &[M, F, M]),
            // チノ(CV.水瀬いのり)、ココア(CV.佐倉綾音)
            (&["(CV.", ")、", "(CV.", ")"], &[M, V, M, V]),
            (&["（ＣＶ：", "）、", ""], &[M, V, M]),
            // MARUMOCHI from HoneyWorks feat. 赤石黒絵(CV:千賀光莉)
            (&[" from ", " feat. ", "(CV:", ")"], &[M, M, F, V]),
            // Group[A、B(CV:C、D)]
            (&["[", "、", "(CV:", "、", ")]"], &[M, M, M, V, V]),
            // Without brackets, a CV covers one name.
            (&["CV", ",", "CV", ""], &[M, V, M, V]),
            (&["Feat.", "CV:", " & ", ""], &[M, F, V, F]),
            // Not a word of its own.
            (&[" life of ", ""], &[M, M]),
            (&[")", ""], &[M, M]),
        ];
        for (phrases, expected) in cases {
            assert_eq!(&billings(phrases.iter().copied()), expected, "{phrases:?}");
        }
    }
}
