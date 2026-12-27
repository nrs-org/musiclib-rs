//! Fetches the discs `album_match` aligns: the whole library for a full scan,
//! or only the neighbourhood of the entries an import touched.
//!
//! The incremental path never loads the library. From the focus release's
//! tracks it looks up, in the persisted block-key index, the tracks that share
//! a credited artist and a length, or an equal title; their releases are the
//! candidate discs. Only discs with the focus disc's track count are read in
//! full, and titles and credits only for discs that line up.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::musicdb::{AliasRow, ChildRow, ContribRow, EntryRow, MusicDb, SourceRow};
use crate::pipeline::album_match::{self, Disc, Link, Match, Pair, Track};
use crate::pipeline::softmatch::{
    EXACT_NAME_BLOCKS, EntryInfo, Lap, capped_block_members, compact_normalized, duration_seconds,
};

/// What a scan found: the discs it looked at and the track pairs they yield.
pub(crate) struct Albums {
    pub discs: Vec<Disc>,
    pub matches: Vec<Match>,
}

impl Albums {
    /// The pairs of two different entries, ordered `(low, high)`, once each.
    pub(crate) fn pairs(&self) -> Vec<(i64, i64)> {
        let set: BTreeSet<(i64, i64)> = self
            .matches
            .iter()
            .filter(|m| m.a != m.b)
            .map(|m| (m.a, m.b))
            .collect();
        set.into_iter().collect()
    }
}

#[derive(Default)]
struct Facts {
    /// Release pair to its (disc, track, child pair) rows.
    children: HashMap<Pair, Vec<(i32, i32, Pair)>>,
    /// Release pairs whose tracklists were read.
    loaded: HashSet<Pair>,
    /// Pair to (entry, first known duration in ms, 0 when none).
    source: HashMap<Pair, (i64, i64)>,
    kind: HashMap<i64, String>,
    by_entry: HashMap<i64, BTreeSet<Pair>>,
    /// Names of a pair, a primary one first.
    aliases: HashMap<Pair, Vec<String>>,
    /// Artist pairs credited on a pair.
    credits: HashMap<Pair, Vec<Pair>>,
    /// Track entries whose names and credits are loaded.
    named: HashSet<i64>,
    /// Artist entry to every entry merged with it. An artist's channel or
    /// profile on one provider is often its own entry, joined by a relation.
    same: HashMap<i64, Vec<i64>>,
}

fn credited(c: &ContribRow) -> bool {
    c.main_artist || matches!(c.role.as_str(), "listed_artist" | "uploader" | "vocal")
}

impl Facts {
    fn add_children(
        &mut self,
        releases: &[Pair],
        mut rows: Vec<ChildRow>,
        sizes: Option<&HashSet<usize>>,
    ) -> Vec<Pair> {
        self.loaded.extend(releases.iter().cloned());
        rows.sort_by(|a, b| {
            (&a.child_source, &a.child_identifier).cmp(&(&b.child_source, &b.child_identifier))
        });
        // (release, disc) -> track number -> child; a repeated number is
        // overwritten, as the prototype did.
        let mut discs: BTreeMap<(Pair, i32), BTreeMap<i32, Pair>> = BTreeMap::new();
        for r in rows {
            let Some(track) = r.track_no else { continue };
            discs
                .entry((
                    (r.parent_source, r.parent_identifier),
                    r.disc_no.unwrap_or(1),
                ))
                .or_default()
                .insert(track, (r.child_source, r.child_identifier));
        }
        let mut kept = Vec::new();
        for ((release, disc), tracks) in discs {
            if tracks.len() < 4 || sizes.is_some_and(|s| !s.contains(&tracks.len())) {
                continue;
            }
            for (track, child) in tracks {
                kept.push(child.clone());
                self.children
                    .entry(release.clone())
                    .or_default()
                    .push((disc, track, child));
            }
        }
        kept
    }

    fn add_sources(&mut self, rows: Vec<SourceRow>) {
        for r in rows {
            let pair = (r.source, r.identifier);
            self.by_entry
                .entry(r.entry_id)
                .or_default()
                .insert(pair.clone());
            let ms = r.duration_ms.first().copied().unwrap_or(0);
            self.source.insert(pair, (r.entry_id, ms));
        }
    }

    fn add_kinds(&mut self, rows: Vec<EntryRow>) {
        for r in rows {
            self.kind.insert(r.id, r.entry_type);
        }
    }

    fn add_aliases(&mut self, rows: Vec<AliasRow>) {
        for r in rows {
            let names = self.aliases.entry((r.source, r.identifier)).or_default();
            if r.primary_alias {
                names.insert(0, r.name);
            } else {
                names.push(r.name);
            }
        }
    }

    fn add_credits(&mut self, rows: Vec<ContribRow>) {
        for r in rows.into_iter().filter(credited) {
            let artists = self.credits.entry((r.source, r.identifier)).or_default();
            let artist = (r.artist_source, r.artist_identifier);
            if !artists.contains(&artist) {
                artists.push(artist);
            }
        }
    }

    /// Records which entries are merged with each of `artists`' entries.
    async fn load_identities(&mut self, db: &MusicDb, artists: &[Pair]) -> anyhow::Result<()> {
        let entries: BTreeSet<i64> = artists
            .iter()
            .filter_map(|a| self.source.get(a))
            .map(|&(entry, _)| entry)
            .filter(|e| !self.same.contains_key(e))
            .collect();
        if entries.is_empty() {
            return Ok(());
        }
        let identity = db
            .relation_neighborhood(entries.iter().copied())
            .await?
            .soft_identity_projection();
        for entry in entries {
            let members = identity
                .component_of(entry)
                .and_then(|c| identity.members_by_component.get(&c));
            self.same
                .insert(entry, members.cloned().unwrap_or_else(|| vec![entry]));
        }
        Ok(())
    }

    async fn load_all(db: &MusicDb) -> anyhow::Result<Facts> {
        let mut facts = Facts::default();
        let rows = db.all_child_rows().await?;
        let releases: Vec<Pair> = rows
            .iter()
            .map(|r| (r.parent_source.clone(), r.parent_identifier.clone()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        facts.add_children(&releases, rows, None);
        facts.add_sources(db.all_source_rows().await?);
        facts.add_kinds(db.all_entry_rows().await?);
        facts.add_aliases(db.all_alias_rows().await?);
        facts.add_credits(db.all_contrib_rows().await?);
        let artists: Vec<Pair> = facts.credits.values().flatten().cloned().collect();
        facts.load_identities(db, &artists).await?;
        facts.named = facts.kind.keys().copied().collect();
        Ok(facts)
    }

    /// Reads the tracklists of the releases not read yet. With `sizes`, only
    /// discs of those track counts are kept.
    async fn load_structure(
        &mut self,
        db: &MusicDb,
        releases: &[Pair],
        sizes: Option<&HashSet<usize>>,
    ) -> anyhow::Result<()> {
        let fresh: Vec<Pair> = releases
            .iter()
            .filter(|r| !self.loaded.contains(*r))
            .cloned()
            .collect();
        if fresh.is_empty() {
            return Ok(());
        }
        let rows = db.child_rows_for_parent_pairs(&fresh).await?;
        let children = self.add_children(&fresh, rows, sizes);
        // Releases with no kept disc need no further reading.
        let mut wanted: Vec<Pair> = fresh
            .iter()
            .filter(|r| self.children.contains_key(*r))
            .cloned()
            .collect();
        wanted.extend(children);
        wanted.retain(|p| !self.source.contains_key(p));
        self.add_sources(db.source_rows_for_pairs(&wanted).await?);
        let unknown: Vec<i64> = wanted
            .iter()
            .filter_map(|p| self.source.get(p))
            .map(|&(entry, _)| entry)
            .filter(|e| !self.kind.contains_key(e))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self.add_kinds(db.entry_rows_by_ids(&unknown).await?);
        Ok(())
    }

    /// Titles and credits of the tracks on `discs`.
    async fn load_names(&mut self, db: &MusicDb, discs: &[&Disc]) -> anyhow::Result<()> {
        let entries: Vec<i64> = discs
            .iter()
            .flat_map(|d| d.tracks.iter().map(|t| t.entry_id))
            .filter(|e| !self.named.contains(e))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self.add_sources(db.source_rows_by_entry_ids(&entries).await?);
        let mut pairs: BTreeSet<Pair> = entries
            .iter()
            .flat_map(|e| self.by_entry.get(e).into_iter().flatten().cloned())
            .collect();
        pairs.extend(discs.iter().map(|d| d.release.clone()));
        self.add_aliases(
            db.alias_rows_for_pairs(&pairs.iter().cloned().collect::<Vec<_>>())
                .await?,
        );
        self.add_credits(
            db.contrib_rows_for_track_pairs(&pairs.iter().cloned().collect::<Vec<_>>())
                .await?,
        );
        let artists: Vec<Pair> = pairs
            .iter()
            .flat_map(|p| self.credits.get(p).into_iter().flatten().cloned())
            .filter(|a| !self.source.contains_key(a) || !self.aliases.contains_key(a))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self.add_sources(db.source_rows_for_pairs(&artists).await?);
        self.add_aliases(db.alias_rows_for_pairs(&artists).await?);
        // Every artist credited here, those read by an earlier call too.
        let credited: Vec<Pair> = pairs
            .iter()
            .flat_map(|p| self.credits.get(p).into_iter().flatten().cloned())
            .collect();
        self.load_identities(db, &credited).await?;
        self.named.extend(entries);
        Ok(())
    }

    fn track(&self, pair: &Pair, number: i32, entry: i64, ms: i64, release: &Pair) -> Track {
        let mut track = Track {
            pair: pair.clone(),
            number,
            entry_id: entry,
            duration_ms: ms,
            ..Track::default()
        };
        if !self.named.contains(&entry) {
            return track;
        }
        let pairs = self.by_entry.get(&entry).into_iter().flatten();
        let mut artists: BTreeSet<&Pair> = BTreeSet::new();
        let mut titles: BTreeSet<&String> = BTreeSet::new();
        for p in pairs {
            titles.extend(self.aliases.get(p).into_iter().flatten());
            artists.extend(self.credits.get(p).into_iter().flatten());
        }
        artists.extend(self.credits.get(release).into_iter().flatten());
        track.on_remaster = self
            .aliases
            .get(release)
            .is_some_and(|names| names.iter().any(|n| album_match::names_remaster(n)));
        track.titles = titles.into_iter().cloned().collect();
        for a in artists {
            if let Some(&(id, _)) = self.source.get(a) {
                match self.same.get(&id) {
                    Some(members) => track.artist_ids.extend(members),
                    None => track.artist_ids.push(id),
                }
            }
            if let Some(name) = self.aliases.get(a).and_then(|n| n.first()) {
                track.artists.push(name.clone());
            }
        }
        track.artist_ids.sort_unstable();
        track.artist_ids.dedup();
        track
    }

    /// Every loaded disc, in release order. A disc with a track that has no
    /// known length stays, unusable.
    fn discs(&self) -> Vec<Disc> {
        let mut releases: Vec<&Pair> = self.children.keys().collect();
        releases.sort();
        let mut out = Vec::new();
        for release in releases {
            if self
                .source
                .get(release)
                .and_then(|(e, _)| self.kind.get(e))
                .is_none_or(|k| k != "release")
            {
                continue;
            }
            let mut discs: BTreeMap<i32, BTreeMap<i32, &Pair>> = BTreeMap::new();
            for (disc, track, child) in &self.children[release] {
                discs.entry(*disc).or_default().insert(*track, child);
            }
            for tracks in discs.into_values() {
                let mut list = Vec::new();
                for (&number, child) in &tracks {
                    let Some(&(entry, ms)) = self.source.get(*child) else {
                        list.push(Track::default());
                        continue;
                    };
                    // Only tracks are on the tracklist the prototype read.
                    if self.kind.get(&entry).is_some_and(|k| k == "track") {
                        list.push(self.track(*child, number, entry, ms, release));
                    }
                }
                out.push(Disc {
                    release: release.clone(),
                    tracks: list,
                });
            }
        }
        out
    }
}

/// Every album pair of the library.
pub(crate) async fn all(db: &MusicDb) -> anyhow::Result<Albums> {
    let facts = Facts::load_all(db).await?;
    let discs = facts.discs();
    let links = album_match::find_links(&discs, None);
    let matches = album_match::judge(&discs, &links);
    Ok(Albums { discs, matches })
}

/// The release pairs listing the tracks in `track_entries` and the release
/// entries among `focus`.
async fn seed_releases(
    db: &MusicDb,
    focus: &HashMap<i64, EntryInfo>,
) -> anyhow::Result<BTreeSet<Pair>> {
    let mut releases = BTreeSet::new();
    let mut tracks: Vec<Pair> = Vec::new();
    for e in focus.values() {
        match e.entry_type.as_str() {
            "release" => releases.extend(e.pairs.iter().cloned()),
            "track" => tracks.extend(e.pairs.iter().cloned()),
            _ => {}
        }
    }
    for r in db.child_rows_for_child_pairs(&tracks).await? {
        releases.insert((r.parent_source, r.parent_identifier));
    }
    Ok(releases)
}

/// Tracks whose artist and length are looked up per disc: a disc that lines
/// up does so on most of its tracks, so a few find it.
const SAMPLED_TRACKS: usize = 6;

/// Releases that list a track which could be one of `discs`' tracks: it
/// shares a credited artist entry and a length, or an equal title, and its
/// length is that of a track of the same number.
async fn neighbours(db: &MusicDb, discs: &[&Disc], max_block: usize) -> anyhow::Result<Vec<Pair>> {
    let mut keys: BTreeMap<String, usize> = BTreeMap::new();
    let mut lengths: HashMap<i32, Vec<i64>> = HashMap::new();
    for d in discs {
        let step = d.tracks.len().div_ceil(SAMPLED_TRACKS).max(1);
        for (i, t) in d.tracks.iter().enumerate() {
            lengths.entry(t.number).or_default().push(t.duration_ms);
            if i % step == 0 {
                let bucket = t.duration_ms / 5_000;
                for artist in &t.artist_ids {
                    for near in [bucket - 1, bucket, bucket + 1] {
                        keys.insert(format!("dur|{artist}|{near}"), max_block);
                    }
                    for second in duration_seconds(t.duration_ms) {
                        keys.insert(
                            format!("sec|{artist}|{second}"),
                            max_block * EXACT_NAME_BLOCKS,
                        );
                    }
                }
            }
            for title in &t.titles {
                let compact = compact_normalized(title);
                if compact.chars().count() >= 2 {
                    keys.insert(
                        format!("exact|track|{compact}"),
                        max_block * EXACT_NAME_BLOCKS,
                    );
                }
            }
        }
    }
    let mut tracks: BTreeSet<i64> = BTreeSet::new();
    for (key, cap) in keys {
        tracks.extend(capped_block_members(db, &key, cap).await?);
    }
    let tracks: Vec<i64> = tracks.into_iter().collect();
    let mut found: HashMap<Pair, i64> = HashMap::new();
    for s in db.source_rows_by_entry_ids(&tracks).await? {
        if let Some(&ms) = s.duration_ms.first() {
            found.insert((s.source, s.identifier), ms);
        }
    }
    let pairs: Vec<Pair> = found.keys().cloned().collect();
    let parents: BTreeSet<Pair> = db
        .child_rows_for_child_pairs(&pairs)
        .await?
        .into_iter()
        .filter(|r| {
            let ms = found[&(r.child_source.clone(), r.child_identifier.clone())];
            r.track_no
                .and_then(|n| lengths.get(&n))
                .is_some_and(|l| l.iter().any(|&other| (other - ms).abs() <= 3_000))
        })
        .map(|r| (r.parent_source, r.parent_identifier))
        .collect();
    Ok(parents.into_iter().collect())
}

fn indices(discs: &[Disc], releases: &BTreeSet<Pair>) -> HashSet<usize> {
    (0..discs.len())
        .filter(|&i| releases.contains(&discs[i].release))
        .collect()
}

/// The album pairs of the discs listed by the focus entries' releases.
pub(crate) async fn focused(
    db: &MusicDb,
    focus: &HashMap<i64, EntryInfo>,
    max_block: usize,
) -> anyhow::Result<Albums> {
    let mut lap = Lap::new();
    let none = || Albums {
        discs: Vec::new(),
        matches: Vec::new(),
    };
    let seeds = seed_releases(db, focus).await?;
    lap.mark("album/seeds");
    let mut facts = Facts::default();
    let seed_list: Vec<Pair> = seeds.iter().cloned().collect();
    facts.load_structure(db, &seed_list, None).await?;
    lap.mark("album/seed structure");
    let mut discs = facts.discs();
    let sizes: HashSet<usize> = discs
        .iter()
        .filter(|d| seeds.contains(&d.release) && d.usable())
        .map(|d| d.tracks.len())
        .collect();
    if sizes.is_empty() {
        return Ok(none());
    }
    let mut seed_discs = indices(&discs, &seeds);
    let own: Vec<&Disc> = seed_discs.iter().map(|&i| &discs[i]).collect();
    facts.load_names(db, &own).await?;
    lap.mark("album/seed names");
    discs = facts.discs();
    seed_discs = indices(&discs, &seeds);

    // Discs that line up with a focus disc ...
    let own: Vec<&Disc> = seed_discs.iter().map(|&i| &discs[i]).collect();
    let near = neighbours(db, &own, max_block).await?;
    lap.mark("album/neighbours");
    facts.load_structure(db, &near, Some(&sizes)).await?;
    lap.mark("album/near structure");
    discs = facts.discs();
    seed_discs = indices(&discs, &seeds);
    let links = album_match::find_links(&discs, Some(&seed_discs));
    let ends: Vec<&Disc> = links
        .iter()
        .flat_map(|l| [&discs[l.a], &discs[l.b]])
        .collect();
    facts.load_names(db, &ends).await?;
    lap.mark("album/partner names");
    discs = facts.discs();
    seed_discs = indices(&discs, &seeds);
    let links = album_match::find_links(&discs, Some(&seed_discs));

    // ... and the rivals of each partner that is the claimed end of its link:
    // other discs of the focus disc's provider that line up with it. Only a
    // partner with evidence is asked.
    let credible = album_match::credible(&discs, &links);
    let partners: BTreeSet<Pair> = links
        .iter()
        .zip(&credible)
        .filter(|(_, ok)| **ok)
        .map(|(l, _)| &discs[album_match::claimed(l, &discs)])
        .map(|d| d.release.clone())
        .filter(|r| !seeds.contains(r))
        .collect();
    let mut asked = indices(&discs, &partners);
    let others: Vec<&Disc> = asked.iter().map(|&i| &discs[i]).collect();
    let rivals = neighbours(db, &others, max_block).await?;
    lap.mark("album/rival neighbours");
    facts.load_structure(db, &rivals, Some(&sizes)).await?;
    lap.mark("album/rival structure");
    discs = facts.discs();
    seed_discs = indices(&discs, &seeds);
    asked = indices(&discs, &partners);
    let search: HashSet<usize> = seed_discs.union(&asked).copied().collect();
    let links: Vec<Link> = album_match::find_links(&discs, Some(&search));
    let ends: Vec<&Disc> = links
        .iter()
        .flat_map(|l| [&discs[l.a], &discs[l.b]])
        .collect();
    facts.load_names(db, &ends).await?;
    discs = facts.discs();
    seed_discs = indices(&discs, &seeds);
    asked = indices(&discs, &partners);
    let search: HashSet<usize> = seed_discs.union(&asked).copied().collect();
    let links = album_match::find_links(&discs, Some(&search));
    let matches = album_match::judge(&discs, &links)
        .into_iter()
        .filter(|m| seed_discs.contains(&m.a_disc) || seed_discs.contains(&m.b_disc))
        .collect();
    Ok(Albums { discs, matches })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::softmatch::{backfill_block_key_index, entry_infos_by_ids};
    use crate::providers::types::{Alias, Contribution, EntrySpecificData, EntryType};

    async fn named(db: &MusicDb, pair: &Pair, name: &str) {
        db.insert_aliases_for_pair(
            &pair.0,
            &pair.1,
            &[Alias {
                name: name.into(),
                source: pair.0.clone(),
                locale: None,
                extra: serde_json::Value::Null,
                primary: true,
                demoted: false,
            }],
            None,
        )
        .await
        .unwrap();
    }

    /// An artist entry; a second provider's pair joins it when `entry` is given.
    async fn artist(db: &MusicDb, source: &str, name: &str, entry: Option<i64>) -> (Pair, i64) {
        let pair = (source.to_string(), format!("artist-{name}"));
        let entry = match entry {
            Some(e) => e,
            None => db.insert_entry(Some(EntryType::Artist)).await.unwrap(),
        };
        db.upsert_pair(
            &pair.0,
            &pair.1,
            entry,
            None,
            &EntrySpecificData::Artist { members: vec![] },
            None,
        )
        .await
        .unwrap();
        named(db, &pair, name).await;
        (pair, entry)
    }

    /// A release with one disc; returns its entry and its tracks' entries.
    async fn album(
        db: &MusicDb,
        source: &str,
        id: &str,
        by: &Pair,
        titles: &[&str],
        lens: &[i64],
    ) -> (i64, Vec<i64>) {
        let release = db.insert_entry(Some(EntryType::Release)).await.unwrap();
        db.upsert_pair(
            source,
            id,
            release,
            None,
            &EntrySpecificData::Release {
                release_type: None,
                num_discs: Some(1),
                num_tracks: Some(lens.len() as i32),
            },
            None,
        )
        .await
        .unwrap();
        named(db, &(source.into(), id.into()), id).await;
        let credit = Contribution {
            role: "listed_artist".into(),
            main_artist: true,
            extra: serde_json::Value::Null,
            source: source.to_string().into(),
        };
        let mut tracks = Vec::new();
        for (i, (title, &ms)) in titles.iter().zip(lens).enumerate() {
            let entry = db.insert_entry(Some(EntryType::Track)).await.unwrap();
            let pair = (source.to_string(), format!("{id}-{i}"));
            db.upsert_pair(
                &pair.0,
                &pair.1,
                entry,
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
            named(db, &pair, title).await;
            db.insert_child_edge(
                source,
                id,
                &pair.0,
                &pair.1,
                Some(1),
                Some(i as i32 + 1),
                None,
            )
            .await
            .unwrap();
            db.insert_contribution(&pair.0, &pair.1, &by.0, &by.1, &credit, None)
                .await
                .unwrap();
            tracks.push(entry);
        }
        (release, tracks)
    }

    const A: [i64; 6] = [200_000, 215_000, 180_000, 240_000, 199_000, 261_000];
    const B: [i64; 6] = [190_000, 205_000, 170_000, 230_000, 189_000, 251_000];
    const T: [&str; 6] = ["p", "q", "r", "s", "t", "u"];

    /// Two albums per provider that line up, one by a shared artist entry
    /// with every title translated, one by unmerged artists and two equal
    /// titles, and a rival of the first's Spotify disc: another singer's album of
    /// the same lengths that only shares titles with the MusicBrainz one.
    async fn library() -> (MusicDb, Vec<(i64, Vec<i64>)>) {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let (aimer, aimer_entry) = artist(&db, "spotify", "Aimer", None).await;
        let (aimer_mb, _) = artist(&db, "musicbrainz", "Aimer", Some(aimer_entry)).await;
        let (eir, _) = artist(&db, "spotify", "Eir", None).await;
        let (eir_mb, _) = artist(&db, "musicbrainz", "エイル", None).await;
        let (lisa, _) = artist(&db, "spotify", "Lisa", None).await;
        let albums = vec![
            album(
                &db,
                "spotify",
                "a-sp",
                &aimer,
                &["Glider", "Two", "Three", "Four", "Five", "Six"],
                &A,
            )
            .await,
            album(
                &db,
                "musicbrainz",
                "a-mb",
                &aimer_mb,
                &["グライダー", "二", "三", "四", "五", "六"],
                &A.map(|ms| ms + 700),
            )
            .await,
            album(
                &db,
                "spotify",
                "b-sp",
                &eir,
                &["Moon", "Sun", "x1", "x2", "x3", "x4"],
                &B,
            )
            .await,
            album(
                &db,
                "musicbrainz",
                "b-mb",
                &eir_mb,
                &["moon", "sun", "月", "星", "雲", "雨"],
                &B.map(|ms| ms - 900),
            )
            .await,
            album(
                &db,
                "spotify",
                "rival",
                &lisa,
                &["グライダー", "二", "z1", "z2", "z3", "z4"],
                &A,
            )
            .await,
        ];
        backfill_block_key_index(&db).await.unwrap();
        (db, albums)
    }

    async fn focus_on(db: &MusicDb, album: &(i64, Vec<i64>)) -> HashMap<i64, EntryInfo> {
        let mut ids = album.1.clone();
        ids.push(album.0);
        entry_infos_by_ids(db, &ids).await.unwrap()
    }

    fn rows(pairs: &[(i64, i64)], tracks: &[i64]) -> Vec<(i64, i64)> {
        pairs
            .iter()
            .copied()
            .filter(|(a, b)| tracks.contains(a) || tracks.contains(b))
            .collect()
    }

    #[tokio::test]
    async fn focused_album_pairs_match_the_full_scan() {
        let (db, albums) = library().await;
        let full = all(&db).await.unwrap().pairs();
        // The rival shares titles but not the artist: it keeps its two equal
        // titles' worth of evidence and still claims nothing.
        let rival = &albums[4].1;
        assert!(rows(&full, rival).is_empty(), "{full:?}");
        for (sp, mb) in [(0, 1), (2, 3)] {
            let expected: Vec<(i64, i64)> = (0..6)
                .map(|i| {
                    let (a, b) = (albums[sp].1[i], albums[mb].1[i]);
                    (a.min(b), a.max(b))
                })
                .collect();
            assert_eq!(rows(&full, &albums[sp].1), expected);
            for side in [sp, mb] {
                let focus = focus_on(&db, &albums[side]).await;
                let found = focused(&db, &focus, 50).await.unwrap().pairs();
                assert_eq!(found, rows(&full, &albums[side].1), "focus album {side}");
            }
        }
    }

    /// An artist's YouTube channel is its own entry, merged with the artist
    /// by a relation, and spells the name its own way; its titles are
    /// romanised. The merged artist is the evidence that the albums match.
    #[tokio::test]
    async fn albums_by_merged_artist_entries_match() {
        let db = MusicDb::new("sqlite::memory:").await.unwrap();
        let (sp, sp_entry) = artist(&db, "spotify", "Macaroni Empitsu", None).await;
        let (yt, yt_entry) = artist(&db, "youtube", "macaroni enpitsu - Topic", None).await;
        let a = album(
            &db,
            "spotify",
            "s",
            &sp,
            &["一", "二", "三", "四", "五", "六"],
            &A,
        )
        .await;
        let b = album(&db, "youtube", "y", &yt, &T, &A).await;
        backfill_block_key_index(&db).await.unwrap();
        assert!(all(&db).await.unwrap().pairs().is_empty());

        db.upsert_relation(
            sp_entry,
            yt_entry,
            crate::musicdb::SAME_IDENTITY,
            1.0,
            "manual",
            None,
        )
        .await
        .unwrap();
        assert_eq!(all(&db).await.unwrap().pairs().len(), 6);
        for side in [&a, &b] {
            let focus = focus_on(&db, side).await;
            assert_eq!(focused(&db, &focus, 50).await.unwrap().pairs().len(), 6);
        }
    }

    #[tokio::test]
    async fn an_album_without_a_mate_finds_nothing() {
        let (db, albums) = library().await;
        let focus = focus_on(&db, &albums[4]).await;
        assert!(focused(&db, &focus, 50).await.unwrap().pairs().is_empty());
        let (lone, _) = artist(&db, "spotify", "Nobody", None).await;
        let alone = album(
            &db,
            "spotify",
            "lone",
            &lone,
            &T,
            &[1_000, 2_000, 3_000, 4_000, 5_000, 6_000],
        )
        .await;
        let focus = focus_on(&db, &alone).await;
        assert!(focused(&db, &focus, 50).await.unwrap().pairs().is_empty());
    }

    /// Set `MUSICLIB_ALBUM_DB` to a COPY of a test library (it is opened
    /// read-write) to count the album pairs of a full scan, and to check
    /// sampled releases against the incremental lookup.
    #[tokio::test]
    #[ignore]
    async fn album_pairs_of_a_library() {
        let path = std::env::var("MUSICLIB_ALBUM_DB").expect("MUSICLIB_ALBUM_DB");
        let db = MusicDb::new(&format!("sqlite://{path}")).await.unwrap();
        let t = std::time::Instant::now();
        let found = all(&db).await.unwrap();
        eprintln!("full scan: {:.1?}", t.elapsed());
        let usable = found.discs.iter().filter(|d| d.usable()).count();
        eprintln!("discs {} usable {usable}", found.discs.len());
        let mut by: BTreeMap<(String, String), BTreeSet<(i64, i64)>> = BTreeMap::new();
        let mut sources: BTreeSet<(Pair, Pair)> = BTreeSet::new();
        for m in &found.matches {
            let (a, b) = (&found.discs[m.a_disc], &found.discs[m.b_disc]);
            let (pa, pb) = (a.provider().to_owned(), b.provider().to_owned());
            let key = if pa <= pb { (pa, pb) } else { (pb, pa) };
            by.entry(key.clone()).or_default().insert((m.a, m.b));
            if key == ("musicbrainz".into(), "spotify".into()) {
                let (x, y) = (a.tracks[m.pos].pair.clone(), b.tracks[m.pos].pair.clone());
                sources.insert(if a.provider() == "spotify" {
                    (x, y)
                } else {
                    (y, x)
                });
            }
        }
        for (k, v) in &by {
            eprintln!("entry pairs {k:?}: {}", v.len());
        }
        eprintln!("spotify x musicbrainz source-pair pairs: {}", sources.len());
        if let Ok(path) = std::env::var("MUSICLIB_ALBUM_DUMP") {
            std::fs::write(path, serde_json::to_string(&sources).unwrap()).unwrap();
        }
        eprintln!("entry pairs overall: {}", found.pairs().len());

        if let Ok(path) = std::env::var("MUSICLIB_ALBUM_EXPLAIN") {
            // `[[ [src, id], [src, id] ], ...]`: pairs to look up.
            let wanted: Vec<(Pair, Pair)> =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            let links = album_match::find_links(&found.discs, None);
            let mut at: HashMap<&Pair, Vec<(usize, usize)>> = HashMap::new();
            for (d, disc) in found.discs.iter().enumerate() {
                for (p, t) in disc.tracks.iter().enumerate() {
                    at.entry(&t.pair).or_default().push((d, p));
                }
            }
            for (x, y) in wanted.iter().take(40) {
                let mut said = false;
                for &(dx, px) in at.get(x).into_iter().flatten() {
                    for &(dy, py) in at.get(y).into_iter().flatten() {
                        if px == py {
                            said = true;
                            eprintln!(
                                "{:?} ~ {:?}: {}",
                                found.discs[dx].release.1,
                                found.discs[dy].release.1,
                                album_match::explain(&found.discs, &links, dx, dy, px)
                            );
                        }
                    }
                }
                if !said {
                    eprintln!("{x:?} ~ {y:?}: not on aligned positions");
                }
            }
        }
        // Incremental check on sampled releases.
        let mut releases: Vec<(usize, i64)> = Vec::new();
        let mut seen = BTreeSet::new();
        for m in &found.matches {
            for d in [m.a_disc, m.b_disc] {
                if seen.insert(d) {
                    releases.push((d, 0));
                }
            }
        }
        let step = (releases.len() / 40).max(1);
        let (mut agree, mut differ, mut total) = (0, 0, std::time::Duration::ZERO);
        for &(d, _) in releases.iter().step_by(step) {
            let disc = &found.discs[d];
            let Some(entry) = db
                .source_rows_for_pairs(std::slice::from_ref(&disc.release))
                .await
                .unwrap()
                .first()
                .map(|s| s.entry_id)
            else {
                continue;
            };
            let mut ids: Vec<i64> = disc.tracks.iter().map(|t| t.entry_id).collect();
            ids.push(entry);
            let focus = entry_infos_by_ids(&db, &ids).await.unwrap();
            let own = seed_releases(&db, &focus).await.unwrap();
            let t = std::time::Instant::now();
            let got = focused(&db, &focus, 50).await.unwrap().pairs();
            total += t.elapsed();
            let mut want: Vec<(i64, i64)> = found
                .matches
                .iter()
                .filter(|m| {
                    own.contains(&found.discs[m.a_disc].release)
                        || own.contains(&found.discs[m.b_disc].release)
                })
                .filter(|m| m.a != m.b)
                .map(|m| (m.a, m.b))
                .collect();
            want.sort_unstable();
            want.dedup();
            if got == want {
                agree += 1;
            } else {
                differ += 1;
                let missing: Vec<_> = want.iter().filter(|p| !got.contains(p)).collect();
                for m in found
                    .matches
                    .iter()
                    .filter(|m| missing.contains(&&(m.a, m.b)))
                    .take(2)
                {
                    eprintln!(
                        "  missing via {:?} ~ {:?}",
                        found.discs[m.a_disc].release, found.discs[m.b_disc].release
                    );
                }
                let extra: Vec<_> = got.iter().filter(|p| !want.contains(p)).collect();
                eprintln!(
                    "release {:?}: full {} focused {} missing {} extra {}",
                    disc.release,
                    want.len(),
                    got.len(),
                    missing.len(),
                    extra.len()
                );
            }
        }
        eprintln!(
            "sampled releases: {agree} agree, {differ} differ; focused lookup {:.1?} each",
            total / (agree + differ).max(1)
        );
    }
}
