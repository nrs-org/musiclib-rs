//! What a VocaDB-family credit says someone did.
//!
//! A credit keeps the site's role text, mostly `Default`: the artist type's
//! usual job, which depends on the type, the song's type and the site. These
//! rules were measured against MusicBrainz on songs both know (2026-12-27);
//! a role read into a `Default` is marked a guess, and where no rule held
//! (several producers, bands, circles, cover artists) none is read.

use serde::{Deserialize, Serialize};

use super::Site;

/// What one credit row needs to be read, stored with it (`extra`): the rules
/// depend on the artist, the song and its other credits.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Facts {
    pub artist_type: String,
    pub song_type: String,
    /// A guest or backing part (`isSupport`).
    pub support: bool,
    /// The song has exactly one `Default` producer.
    pub sole_producer: bool,
    pub composer_stated: bool,
    pub lyricist_stated: bool,
    pub arranger_stated: bool,
    /// A voicebank or singer is on the song with a `Default` role.
    pub default_singer: bool,
    /// Writers taken over from the original version's page, in addition to
    /// what `role` says.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub inherit: Vec<Inherited>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inherited_from: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inherited {
    /// `composer` or `lyricist`.
    pub role: String,
    /// Read from the original's `Default` rather than stated there.
    pub guessed: bool,
}

/// The role string of a row that only carries inherited writers.
pub const INHERITED: &str = "Inherited";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteRole {
    /// A MusicBrainz relationship type, or the label when `!known`.
    pub role: String,
    pub attributes: &'static [&'static str],
    pub known: bool,
    pub guessed: bool,
    pub inherited: bool,
}

fn stated(role: &str, attributes: &'static [&'static str]) -> SiteRole {
    SiteRole {
        role: role.to_owned(),
        attributes,
        known: true,
        guessed: false,
        inherited: false,
    }
}

fn guess(role: &str) -> SiteRole {
    SiteRole {
        guessed: true,
        ..stated(role, &[])
    }
}

fn unread(label: &str) -> SiteRole {
    SiteRole {
        known: false,
        ..stated(label, &[])
    }
}

/// Artist types that sing. A generic voice synthesizer (AquesTalk) mostly
/// speaks an aside, so it is left out.
pub(super) fn is_singer_type(artist_type: &str) -> bool {
    matches!(
        artist_type,
        "OtherVocalist"
            | "Utaite"
            | "UTAU"
            | "CeVIO"
            | "Vocaloid"
            | "Vocalist"
            | "SynthesizerV"
            | "NEUTRINO"
            | "VoiSona"
            | "NewType"
            | "Voiceroid"
            | "VOICEVOX"
            | "ACEVirtualSinger"
            | "AIVOICE"
    )
}

/// The roles one credit states or implies.
pub fn read(site: Site, role: &str, facts: &Facts) -> Vec<SiteRole> {
    let mut out = if role == INHERITED {
        Vec::new()
    } else if role == "Default" {
        read_default(site, facts)
    } else {
        role.split(", ")
            .filter_map(|r| read_stated(r, facts))
            .collect()
    };
    for inherited in &facts.inherit {
        if !out.iter().any(|r| r.known && r.role == inherited.role) {
            out.push(SiteRole {
                guessed: inherited.guessed,
                inherited: true,
                ..stated(&inherited.role, &[])
            });
        }
    }
    out
}

fn read_stated(role: &str, facts: &Facts) -> Option<SiteRole> {
    Some(match role.trim() {
        "" => return None,
        "Composer" => stated("composer", &[]),
        "Lyricist" => stated("lyricist", &[]),
        "Arranger" => stated("arranger", &[]),
        // Stated vocals agreed with MusicBrainz 75% of the time on VocaDB.
        // The misses were guests marked as support, and producers adding
        // their own voice beside the voicebank that sings.
        "Vocalist" => {
            let backing = facts.support
                || (matches!(facts.artist_type.as_str(), "Producer" | "CoverArtist")
                    && facts.default_singer);
            if backing {
                unread("Vocalist")
            } else {
                stated("vocal", &[])
            }
        }
        "Chorus" => stated("vocal", &["background vocals"]),
        "Instrumentalist" => stated("instrument", &[]),
        "Mixer" => stated("mix", &[]),
        "Mastering" => stated("mastering", &[]),
        "RecordingEngineer" => stated("recording", &[]),
        "VoiceManipulator" => stated("programming", &[]),
        "Illustrator" => stated("illustration", &[]),
        "Animator" => stated("animation", &[]),
        "Publisher" => stated("publishing", &[]),
        other => unread(other),
    })
}

fn read_default(site: Site, facts: &Facts) -> Vec<SiteRole> {
    let kind = facts.artist_type.as_str();
    let out = if is_singer_type(kind) {
        if facts.support {
            vec![]
        } else {
            vec![guess("vocal")]
        }
    } else {
        match kind {
            "Lyricist" => vec![guess("lyricist")],
            "Illustrator" => vec![guess("illustration")],
            "Animator" => vec![guess("animation")],
            "Producer" => producer_default(site, facts),
            _ => vec![],
        }
    };
    if out.is_empty() {
        vec![unread("unspecified")]
    } else {
        out
    }
}

fn producer_default(site: Site, facts: &Facts) -> Vec<SiteRole> {
    let mut out = Vec::new();
    let song = facts.song_type.as_str();
    // The only producer of an original made it.
    if site != Site::TouhouDb && song == "Original" && facts.sole_producer && !facts.composer_stated
    {
        out.push(guess("composer"));
        if !facts.lyricist_stated {
            out.push(guess("lyricist"));
        }
        if !facts.arranger_stated {
            out.push(guess("arranger"));
        }
    }
    // UtaiteDB lists a cover's songwriter as its producer.
    if site == Site::UtaiteDb && song == "Cover" && !facts.composer_stated {
        out.push(guess("composer"));
    }
    if site == Site::VocaDb && song == "Remix" {
        out.push(guess("arranger"));
    }
    if site == Site::TouhouDb
        && matches!(song, "Arrangement" | "Rearrangement")
        && !facts.arranger_stated
    {
        out.push(guess("arranger"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(site: Site, role: &str, facts: &Facts) -> Vec<String> {
        read(site, role, facts)
            .into_iter()
            .map(|r| {
                let mut s = r.role;
                for a in r.attributes {
                    s = format!("{s}/{a}");
                }
                if !r.known {
                    s.insert(0, '?');
                }
                if r.guessed {
                    s.push('~');
                }
                if r.inherited {
                    s.push('^');
                }
                s
            })
            .collect()
    }

    fn facts(artist_type: &str, song_type: &str) -> Facts {
        Facts {
            artist_type: artist_type.into(),
            song_type: song_type.into(),
            sole_producer: artist_type == "Producer",
            ..Default::default()
        }
    }

    #[test]
    fn a_lone_producer_wrote_an_original() {
        let f = facts("Producer", "Original");
        assert_eq!(
            show(Site::VocaDb, "Default", &f),
            ["composer~", "lyricist~", "arranger~"]
        );
        let with_lyricist = Facts {
            lyricist_stated: true,
            ..f.clone()
        };
        assert_eq!(
            show(Site::VocaDb, "Default", &with_lyricist),
            ["composer~", "arranger~"]
        );
        for unresolved in [
            Facts {
                sole_producer: false,
                ..f.clone()
            },
            Facts {
                composer_stated: true,
                ..f.clone()
            },
        ] {
            assert_eq!(show(Site::VocaDb, "Default", &unresolved), ["?unspecified"]);
        }
        assert_eq!(show(Site::TouhouDb, "Default", &f), ["?unspecified"]);
        for kind in ["Band", "Circle", "CoverArtist", "OtherVoiceSynthesizer"] {
            assert_eq!(
                show(Site::VocaDb, "Default", &facts(kind, "Original")),
                ["?unspecified"]
            );
        }
    }

    #[test]
    fn a_producer_default_depends_on_song_and_site() {
        let cover = facts("Producer", "Cover");
        assert_eq!(show(Site::UtaiteDb, "Default", &cover), ["composer~"]);
        assert_eq!(show(Site::VocaDb, "Default", &cover), ["?unspecified"]);
        let remix = facts("Producer", "Remix");
        assert_eq!(show(Site::VocaDb, "Default", &remix), ["arranger~"]);
        let touhou = facts("Producer", "Arrangement");
        assert_eq!(show(Site::TouhouDb, "Default", &touhou), ["arranger~"]);
    }

    #[test]
    fn stated_vocals_skip_guests_and_self_backing() {
        let guest = Facts {
            support: true,
            ..facts("OtherVocalist", "Original")
        };
        assert_eq!(show(Site::VocaDb, "Vocalist", &guest), ["?Vocalist"]);
        assert_eq!(show(Site::VocaDb, "Default", &guest), ["?unspecified"]);
        let self_backing = Facts {
            default_singer: true,
            ..facts("Producer", "Original")
        };
        assert_eq!(
            show(Site::VocaDb, "Composer, Vocalist", &self_backing),
            ["composer", "?Vocalist"]
        );
        let singing_producer = facts("Producer", "Original");
        assert_eq!(show(Site::VocaDb, "Vocalist", &singing_producer), ["vocal"]);
        assert_eq!(
            show(Site::VocaDb, "Default", &facts("Vocaloid", "Original")),
            ["vocal~"]
        );
    }

    #[test]
    fn inherited_writers_are_marked() {
        let f = Facts {
            inherit: vec![
                Inherited {
                    role: "composer".into(),
                    guessed: false,
                },
                Inherited {
                    role: "lyricist".into(),
                    guessed: true,
                },
            ],
            ..facts("Producer", "Cover")
        };
        assert_eq!(
            show(Site::VocaDb, INHERITED, &f),
            ["composer^", "lyricist~^"]
        );
        assert_eq!(
            show(Site::VocaDb, "Arranger", &f),
            ["arranger", "composer^", "lyricist~^"]
        );
    }
}
