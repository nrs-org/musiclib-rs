//! Credits a version has from the song it was made from, computed when read
//! and never stored (docs/ARTIST_CREDITS.md, "Inherited credits").
//!
//! For display in the player only. The NRS Store Protocol states what
//! sources say about the recording itself, so NRS never pays a writer or
//! singer for an original twice.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::musicdb::{MusicDb, extra_derived_entry, extra_objects, transformation_of};
use crate::player::entries::{
    HiddenRoles, RoleCredit, entry_summaries, name_key, role_credits_of, sort_by_role,
};
use crate::player::roles::{only_backs, push_unique_ci};

const COMPOSER: u8 = 1;
const LYRICIST: u8 = 2;
/// Words or music, unsaid: passes only where both do.
const WRITER: u8 = 4;
const VOCAL: u8 = 8;
const ARRANGER: u8 = 16;
const INSTRUMENT: u8 = 32;

/// The roles that can be inherited, by the name `RoleCredit` gives them.
const ROLES: [(&str, u8); 6] = [
    ("composer", COMPOSER),
    ("lyricist", LYRICIST),
    ("writer", WRITER),
    ("vocal", VOCAL),
    ("arranger", ARRANGER),
    ("instrument", INSTRUMENT),
];

const WRITERS: u8 = COMPOSER | LYRICIST | WRITER;

/// Chains longer than this are a tangle, not a history.
const MAX_DEPTH: usize = 8;

/// What a version takes from what it was made from.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Step {
    always: u8,
    /// Only when the version is sung.
    if_sung: u8,
}

impl Step {
    const fn of(always: u8) -> Self {
        Self { always, if_sung: 0 }
    }

    /// For a `transformation` token or relation kind.
    fn named(label: &str) -> Self {
        match label {
            "remix" => Self::of(WRITERS | VOCAL),
            "instrumental" | "off_vocal" | "karaoke" => Self::of(COMPOSER | ARRANGER | INSTRUMENT),
            // The same recording cut to another length.
            "tv_size" | "short_ver" | "game_ver" | "edit" => {
                Self::of(WRITERS | VOCAL | ARRANGER | INSTRUMENT)
            }
            "arrangement" => Self {
                always: COMPOSER,
                if_sung: LYRICIST | WRITER,
            },
            // A cover, a live take, and whatever isn't said: the writing.
            _ => Self::of(WRITERS),
        }
    }

    /// What passes a version that is both.
    fn and(self, other: Self) -> Self {
        let always = self.always & other.always;
        let ever = (self.always | self.if_sung) & (other.always | other.if_sung);
        Self {
            always,
            if_sung: ever & !always,
        }
    }

    fn passes(self, role: u8, sung: bool) -> bool {
        (self.always | if sung { self.if_sung } else { 0 }) & role != 0
    }
}

/// An original a credit is stated on.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Origin {
    pub entry_id: i64,
    pub title: Option<String>,
}

#[derive(Serialize)]
pub struct InheritedCredit {
    #[serde(flatten)]
    pub credit: RoleCredit,
    /// Empty when only the provider's `inherited` mark says so.
    pub from: Vec<Origin>,
}

#[derive(Default, Serialize)]
pub struct VersionCredits {
    /// What sources state for this recording.
    pub roles: Vec<RoleCredit>,
    pub inherited: Vec<InheritedCredit>,
}

struct Node {
    members: Vec<i64>,
    /// What it was made from, directly.
    sources: Vec<(i64, Step)>,
}

/// The versions `start` was made from, directly or through a chain, by
/// identity component. One query per step of the chain.
async fn lineage(db: &MusicDb, start: i64) -> anyhow::Result<(i64, HashMap<i64, Node>)> {
    let groups = db.display_groups(&[start]).await?;
    let root = groups.component_of(start);
    let mut nodes = HashMap::from([(
        root,
        Node {
            members: groups.members(start),
            sources: Vec::new(),
        },
    )]);
    let mut editions = HashMap::from([(root, groups.group_of(start))]);
    let mut frontier = vec![root];
    for _ in 0..MAX_DEPTH {
        if frontier.is_empty() {
            break;
        }
        let owner: HashMap<i64, i64> = frontier
            .iter()
            .flat_map(|&id| nodes[&id].members.iter().map(move |&m| (m, id)))
            .collect();
        let members: Vec<i64> = owner.keys().copied().collect();
        // (version's component, what it was made from)
        let mut found: Vec<(i64, i64, Step)> = Vec::new();
        for row in db.edition_rows_touching(&members).await? {
            let Some(extra) = row
                .extra
                .as_deref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            else {
                continue;
            };
            let derived = match extra_derived_entry(&extra) {
                Some(id) if id == row.entry_a || id == row.entry_b => id,
                _ => continue,
            };
            let source = row.entry_a + row.entry_b - derived;
            let Some(&version) = owner.get(&derived) else {
                continue;
            };
            let label = extra_objects(&extra)
                .into_iter()
                .find_map(transformation_of)
                .unwrap_or_else(|| row.kind.clone());
            let step = label
                .split_whitespace()
                .map(Step::named)
                .reduce(Step::and)
                .unwrap_or(Step::of(WRITERS));
            found.push((version, source, step));
        }
        let ids: Vec<i64> = found.iter().map(|f| f.1).collect();
        let groups = db.display_groups(&ids).await?;
        let mut next = Vec::new();
        for (version, source, step) in found {
            let canonical = groups.component_of(source);
            // A relation a "different song" mark keeps out of the song
            // leaves the two in separate edition groups.
            if canonical == version || groups.group_of(source) != editions[&version] {
                continue;
            }
            nodes.entry(canonical).or_insert_with(|| {
                next.push(canonical);
                editions.insert(canonical, groups.group_of(source));
                Node {
                    members: groups.members(source),
                    sources: Vec::new(),
                }
            });
            let sources = &mut nodes.get_mut(&version).expect("on the frontier").sources;
            match sources.iter_mut().find(|(id, _)| *id == canonical) {
                Some((_, known)) => *known = known.and(step),
                None => sources.push((canonical, step)),
            }
        }
        frontier = next;
    }

    // Of a remix linked to both a song and a cover of it, the song is what
    // was remixed: a link to another version is the likelier mistake.
    let made_from = |a: i64, b: i64| nodes[&a].sources.iter().any(|(id, _)| *id == b);
    let dropped: HashSet<(i64, i64)> = nodes
        .iter()
        .flat_map(|(&id, node)| node.sources.iter().map(move |&(source, _)| (id, source)))
        .filter(|&(id, source)| {
            nodes[&id].sources.iter().any(|&(other, _)| {
                other != source && made_from(source, other) && !made_from(other, source)
            })
        })
        .collect();
    for (&id, node) in &mut nodes {
        node.sources
            .retain(|&(source, _)| !dropped.contains(&(id, source)));
    }
    Ok((root, nodes))
}

struct Walk<'a> {
    nodes: &'a HashMap<i64, Node>,
    credits: &'a HashMap<i64, Vec<RoleCredit>>,
    root: i64,
    role: (&'a str, u8),
    seen: HashSet<i64>,
    /// Each credit with the original stating it, if it is in the library.
    out: Vec<(RoleCredit, Option<i64>)>,
}

impl Walk<'_> {
    fn of(&self, id: i64) -> impl Iterator<Item = &RoleCredit> {
        let role = self.role.0;
        self.credits
            .get(&id)
            .into_iter()
            .flatten()
            .filter(move |c| c.role.eq_ignore_ascii_case(role))
    }

    fn sung(&self, id: i64) -> bool {
        self.credits
            .get(&id)
            .is_some_and(|c| c.iter().any(|c| c.role.eq_ignore_ascii_case("vocal")))
    }

    /// What `id` shows for the role: what it states itself, or else what it
    /// has from further back.
    fn visit(&mut self, id: i64) {
        if !self.seen.insert(id) {
            return;
        }
        let stated: Vec<_> = self.of(id).filter(|c| !c.inherited).cloned().collect();
        if !stated.is_empty() {
            self.out.extend(stated.into_iter().map(|c| (c, Some(id))));
            return;
        }
        self.follow(id);
    }

    fn follow(&mut self, id: i64) {
        let marked: Vec<_> = self.of(id).filter(|c| c.inherited).cloned().collect();
        let sources = self
            .nodes
            .get(&id)
            .map_or(&[][..], |n| n.sources.as_slice());
        let sung = self.sung(id) || self.sung(self.root);
        for &(source, step) in sources {
            if step.passes(self.role.1, sung) {
                self.visit(source);
            }
        }
        self.out.extend(marked.into_iter().map(|c| (c, None)));
    }
}

/// `entry_id`'s role credits, split into what it states itself and what it
/// has from its originals. What it states wins, one role at a time.
pub async fn version_credits(db: &MusicDb, entry_id: i64) -> anyhow::Result<VersionCredits> {
    let (root, nodes) = lineage(db, entry_id).await?;
    let entries: Vec<_> = nodes
        .iter()
        .map(|(&id, node)| (id, node.members.clone()))
        .collect();
    let credits = role_credits_of(db, &entries, true).await?;
    let own = credits.get(&root).map_or(&[][..], Vec::as_slice);
    let roles: Vec<RoleCredit> = own.iter().filter(|c| !c.inherited).cloned().collect();
    let states = |role: &str| roles.iter().any(|c| c.role.eq_ignore_ascii_case(role));

    let mut found: Vec<(RoleCredit, Option<i64>)> = Vec::new();
    for role in ROLES {
        // A writer adds nothing beside a stated composer or lyricist.
        if states(role.0) || (role.1 == WRITER && (states("composer") || states("lyricist"))) {
            continue;
        }
        let mut walk = Walk {
            nodes: &nodes,
            credits: &credits,
            root,
            role,
            seen: HashSet::from([root]),
            out: Vec::new(),
        };
        walk.follow(root);
        found.append(&mut walk.out);
    }
    if found.is_empty() {
        return Ok(VersionCredits {
            roles,
            inherited: Vec::new(),
        });
    }

    let pairs: Vec<_> = db
        .source_rows_by_entry_ids(&nodes[&root].members)
        .await?
        .into_iter()
        .map(|s| (s.source, s.identifier))
        .collect();
    let hidden = HiddenRoles::load(db, &pairs).await?;
    let ids: Vec<i64> = found.iter().filter_map(|f| f.1).collect();
    let titles = entry_summaries(db, &ids).await?;

    let mut index: HashMap<(String, bool, Option<i64>, String), usize> = HashMap::new();
    let mut inherited: Vec<InheritedCredit> = Vec::new();
    for (credit, origin) in found {
        if hidden.hides(&credit.role, credit.artist_id, &credit.name) {
            continue;
        }
        let key = (
            credit.role.to_ascii_lowercase(),
            only_backs(&credit.attributes),
            credit.artist_id,
            match credit.artist_id {
                Some(_) => String::new(),
                None => name_key(&credit.name),
            },
        );
        let at = match index.get(&key) {
            Some(&at) => {
                let known = &mut inherited[at].credit;
                known.guessed &= credit.guessed;
                known.weak_label &= credit.weak_label;
                for attr in &credit.attributes {
                    push_unique_ci(&mut known.attributes, attr);
                }
                for source in &credit.sources {
                    if !known.sources.contains(source) {
                        known.sources.push(source.clone());
                    }
                }
                at
            }
            None => {
                index.insert(key, inherited.len());
                inherited.push(InheritedCredit {
                    credit: RoleCredit {
                        inherited: true,
                        ..credit
                    },
                    from: Vec::new(),
                });
                inherited.len() - 1
            }
        };
        let from = &mut inherited[at].from;
        if let Some(id) = origin
            && !from.iter().any(|o| o.entry_id == id)
        {
            from.push(Origin {
                entry_id: id,
                title: titles.get(&id).and_then(|e| e.title.clone()),
            });
        }
    }
    sort_by_role(&mut inherited, |c| &c.credit.role);
    Ok(VersionCredits { roles, inherited })
}

#[cfg(test)]
mod tests;
