//! Checks a softmatch MERGE against the two identity clusters it would join.
//!
//! The matcher sees one pair at a time, so a single wrong verdict used to
//! fuse two whole songs. Merges are applied strongest first; each one asks
//! this guard whether the clusters, as grown so far, can be one recording.

use std::collections::{BTreeSet, HashMap};

/// A place on one provider's tracklist: that release pair and the disc.
pub(crate) type Disc = ((String, String), i32);

#[derive(Debug, PartialEq)]
pub(crate) enum Objection {
    /// Two members are different tracks of one disc and share no title.
    SameDisc(i64, i64),
    /// More scored pairs between the clusters say "not the same" than "same".
    Outvoted { same: usize, not: usize },
}

#[derive(Default)]
pub(crate) struct MergeGuard {
    members: HashMap<i64, Vec<i64>>,
    slots: HashMap<i64, Vec<(Disc, i32)>>,
    titles: HashMap<i64, BTreeSet<String>>,
    /// Scored pairs by entry: the other entry, and whether it was a MERGE.
    votes: HashMap<i64, Vec<(i64, bool)>>,
}

impl MergeGuard {
    /// A cluster's members before this run's merges. The first call wins.
    pub(crate) fn cluster(&mut self, root: i64, members: &[i64]) {
        self.members.entry(root).or_insert_with(|| members.to_vec());
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = i64> + '_ {
        self.members.values().flatten().copied()
    }

    pub(crate) fn slot(&mut self, entry: i64, disc: Disc, track: i32) {
        self.slots.entry(entry).or_default().push((disc, track));
    }

    /// `titles` normalized, as `softmatch::normalize` writes them.
    pub(crate) fn titles(&mut self, entry: i64, titles: impl Iterator<Item = String>) {
        self.titles
            .entry(entry)
            .or_default()
            .extend(titles.map(|t| t.replace(' ', "")).filter(|t| !t.is_empty()));
    }

    pub(crate) fn vote(&mut self, a: i64, b: i64, same: bool) {
        self.votes.entry(a).or_default().push((b, same));
        self.votes.entry(b).or_default().push((a, same));
    }

    /// Why the clusters `a` and `b` (two different roots) can't be merged.
    pub(crate) fn objection(&self, a: i64, b: i64) -> Option<Objection> {
        let (ma, mb) = (self.members.get(&a)?, self.members.get(&b)?);
        let (small, large) = if ma.len() <= mb.len() {
            (ma, mb)
        } else {
            (mb, ma)
        };
        let mut discs: HashMap<&Disc, Vec<(i64, i32)>> = HashMap::new();
        for &x in small {
            for (disc, track) in self.slots.get(&x).into_iter().flatten() {
                discs.entry(disc).or_default().push((x, *track));
            }
        }
        for &y in large {
            for (disc, track) in self.slots.get(&y).into_iter().flatten() {
                for &(x, other) in discs.get(disc).into_iter().flatten() {
                    if other != *track
                        && !self.at(x, disc, *track)
                        && !self.at(y, disc, other)
                        && !self.share_title(x, y)
                    {
                        return Some(Objection::SameDisc(x.min(y), x.max(y)));
                    }
                }
            }
        }
        // One pair is only the verdict itself; the vote needs a cluster.
        let large: BTreeSet<i64> = large.iter().copied().collect();
        let (mut same, mut not) = (0, 0);
        for x in small {
            for (y, yes) in self.votes.get(x).into_iter().flatten() {
                if large.contains(y) {
                    *(if *yes { &mut same } else { &mut not }) += 1;
                }
            }
        }
        (not > same).then_some(Objection::Outvoted { same, not })
    }

    pub(crate) fn join(&mut self, into: i64, from: i64) {
        if into != from {
            let moved = self.members.remove(&from).unwrap_or_default();
            self.members.entry(into).or_default().extend(moved);
        }
    }

    fn at(&self, entry: i64, disc: &Disc, track: i32) -> bool {
        self.slots[&entry]
            .iter()
            .any(|(d, t)| d == disc && *t == track)
    }

    /// Whether one title contains the other: a release may carry a song and
    /// its music video, or two mixes the providers title alike. Those are the
    /// matcher's to judge.
    fn share_title(&self, a: i64, b: i64) -> bool {
        let (Some(a), Some(b)) = (self.titles.get(&a), self.titles.get(&b)) else {
            return false;
        };
        a.iter().any(|x| {
            b.iter()
                .any(|y| x.contains(y.as_str()) || y.contains(x.as_str()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard(titles: &[(i64, &str, i32)]) -> MergeGuard {
        let mut g = MergeGuard::default();
        for &(id, title, track) in titles {
            g.cluster(id, &[id]);
            g.titles(id, std::iter::once(title.to_owned()));
            if track > 0 {
                g.slot(id, (("spotify".into(), "album".into()), 1), track);
            }
        }
        g
    }

    #[test]
    fn two_songs_of_one_disc_never_merge_even_through_a_third() {
        let mut g = guard(&[
            (1, "東京サマーセッション", 3),
            (2, "東京オータムセッション", 5),
            (3, "tokyo session", 0),
        ]);
        assert_eq!(g.objection(1, 2), Some(Objection::SameDisc(1, 2)));
        assert_eq!(g.objection(1, 3), None);
        g.join(1, 3);
        assert_eq!(g.objection(1, 2), Some(Objection::SameDisc(1, 2)));
    }

    #[test]
    fn a_song_and_its_video_on_one_disc_are_the_matchers_to_judge() {
        let g = guard(&[(1, "眠りの森", 5), (2, "眠りの森 music video", 20)]);
        assert_eq!(g.objection(1, 2), None);
    }

    #[test]
    fn one_merge_verdict_does_not_outvote_two_against() {
        let mut g = guard(&[(1, "a", 0), (2, "a", 0), (3, "b", 0)]);
        g.join(1, 2);
        g.vote(1, 3, true);
        g.vote(2, 3, false);
        assert_eq!(g.objection(1, 3), None, "a tie stands");
        g.cluster(4, &[4]);
        g.join(3, 4);
        g.vote(2, 4, false);
        assert_eq!(
            g.objection(1, 3),
            Some(Objection::Outvoted { same: 1, not: 2 })
        );
    }
}
