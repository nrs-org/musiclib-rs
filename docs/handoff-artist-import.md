# Handoff: bulk import of favourite artists (2026-10-27)

The user is importing ~68 favourite artists into the real library
(`~/.local/share/musiclib-rs/musiclib.db`). Each artist becomes an update
root in the player. The roots run in 7 waves. **Waves 1–2 are done. Waves
3–7 are next.** The user switched to a perf task mid-way, so a new agent picks
this up.

## Decisions already made (don't revisit)

- **Every root is an MB artist URL** (`https://musicbrainz.org/artist/<mbid>`).
  The walk follows the artist's linked YouTube, Spotify, Discogs, Niconico
  and SoundCloud pages with the same preset.
- **Discography = works with ANY MB relationship** (credited recordings, plus
  recordings linked as vocal, arranger, producer, mix…). This is the existing
  importer behavior; no code change. Spotify `appears_on` albums and Discogs
  `Appearance`/`TrackAppearance` releases stay leaves.
- **Preset by artist kind:**
  - Singers (utaite, doujin vocalists) use `utaite_fetch_discography`. Their
    YouTube/Niconico uploads are the discography; many covers exist only
    there.
  - Producers, franchises and HoneyWorks use `fetch_discography`. MB has more
    of their work than their channels do, and some channels aren't even
    theirs (n-buna → Yorushika, Nor → Aice room).
  - まふまふ uses `vtuber_fetch_discography`, because his channel has variety
    content.
- **`fetch_discography` was changed on 2026-10-27 to lean on MB.** It now
  skips YouTube channel and Niconico account contents (videos, playlists,
  mylists, series). It still fetches YouTube Music `OLAK5uy_` releases, with
  their tracks, through a new `ytmusic_release` set. It's installed in
  `~/.config/musiclib-rs/fetch_options/` too; the player reads presets from
  there. Root 1 (めらみぽっぷ) was moved to the utaite preset because of this
  change.
- **Not imported:**
  - mona: her songs are "HoneyWorks feat. 成海萌奈" and come in with
    HoneyWorks.
  - CTB Girls' Dorm: already in the library from local files.
  - Sanada / Takahiro Yuba: unidentifiable; GPT likely garbled the name.
- **SB69:** only the 6 central bands for now. The thin tail (bands with ≤26
  recordings) may come later as an extra wave.

## State

- **Wave 1:** roots 57–62 (鹿乃, nayuta, 棗いつき, 藍月なくる, ゆいこんぬ,
  こぬこ). Job `6adf2024-6` succeeded in 28.5 min.
  - 9,923 entries fetched. The 80 failures are all dead links.
  - Soft-dedup made 2,118 Jev calls, ≈ $0.15.
  - 279 YouTube quota units used.
  - Backup: `~/.local/share/musiclib-rs/musiclib.db.pre-artists-w1-20261027`.
- **Wave 2:** roots 65–95, run 2026-11-04 on the debug player. Job
  `6aeb3df3-1` succeeded in 15.5 min (4 of them catching up the MB mirror).
  - 5,902 entries fetched; 55 failures, all dead links (34 YouTube, 7
    Discogs, the rest Spotify/SoundCloud/two missing YT handles).
  - Soft-dedup: 1,420 Jev calls, ≈ $0.08. 150 YouTube units.
  - Credited tracks rose for every root (虹ヶ咲 27 → 498; members ~1–9 →
    ~35–50). Re:STAGE! ALL IDOL stays at 1: MB has only one recording.
  - Backup: `~/.local/share/musiclib-rs/musiclib.db.pre-artists-w2-20261104`.
- **Wave 3:** root 96 (ななひら). Job `6aeb3df3-2` succeeded in 34 min.
  - 5,517 entries fetched; 53 failures (dead links, plus the two cache/
    lookup issues below). Soft-dedup: 1,994 Jev calls, ≈ $0.14. 144 YouTube
    units. Credited tracks 76 → 2,090.
  - Backup: `~/.local/share/musiclib-rs/musiclib.db.pre-artists-w3-20261104`.
- **Wave 4:** roots 97–99 (HoneyWorks, Kotoha, Hanon). Job `6aeb3df3-3`
  succeeded in 24 min. 9,259 entries fetched; 46 failures (23 the Spotify
  artists below, still in the player's memory cache). Soft-dedup: 5,200 Jev
  calls, ≈ $0.37. 328 YouTube units. Credited tracks: HoneyWorks 350 →
  2,669, Kotoha 15 → 556, Hanon 15 → 428.
  - Backup: `~/.local/share/musiclib-rs/musiclib.db.pre-artists-w4-20261105`.
- **Wave 5:** roots 100–110 (producers). Job `6aeb3df3-4` succeeded in
  60 min. 11,181 entries fetched; 82 failures: 24 Spotify artists (memory
  cache), 19 transient SoundCloud 403s through yt-dlp (not cached; retried
  next update), the rest dead links and `/c/` lookups. Soft-dedup: 8,402 Jev
  calls, ≈ $0.61. 397 YouTube units. Credited tracks rose for all 11
  (DECO*27 240 → 1,336, *Luna 50 → 764).
  - Pre-existing merges, for the user to check: kemu's entry 4410 also holds
    堀江晶太 (MB "is person"); Vivid Lila's entry 4613 also holds its founder
    すずやみ / 鈴谷皆人.
  - Backup: `~/.local/share/musiclib-rs/musiclib.db.pre-artists-w5-20261105`.
- **Wave 6:** roots 111–124 (producers). Job `6aeb3df3-5` succeeded in
  2 h 11 min on the debug player, swapping hard (server ~14 GB with swap).
  20,513 entries fetched; 239 failures (mostly transient SoundCloud 403s
  through yt-dlp, plus Spotify cache rows, dead links, `/c/` lookups).
  Soft-dedup: 11,282 Jev calls, ≈ $0.80. 651 YouTube units. Credited tracks
  rose for all 14 (kz/livetune 20 → 926, ryo 77 → 767).
  - **New wrong merge:** ミツキヨ (Moon Kwangho) is now entry 30799 together
    with KARUT (김제경, MB `d3d376e5-…`), a different person. Unmerge in the
    player.
  - kz and livetune already shared entry 33547 before the wave.
  - Backup: `~/.local/share/musiclib-rs/musiclib.db.pre-artists-w6-20261105`.
- The player was restarted on a release build on 2026-11-05 after wave 6.
- **Wave 7:** roots 125–126 (まふまふ, 天月). Job `6aeb8137-1` succeeded in
  27 min on the release player. 5,898 entries fetched; 40 failures.
  Soft-dedup: 1,703 Jev calls, ≈ $0.12. 171 YouTube units. Credited tracks:
  まふまふ 39 → 1,262, 天月 13 → 808. **All 7 waves are done.**
- **Spotify "Not found" artists were stale cache rows.** Spotify merged
  those artist pages; the live API now answers the old ID with the merged
  artist (a different `id`), but the DB cache kept the old 404s forever. The
  260 cached artist 404s were deleted on 2026-11-05 (dump:
  `~/.cache/musiclib-rs/spotify-artist-404s-backup-20261105.sql`). The
  player's memory cache keeps them until it restarts.
- **`youtube.com/c/<name>` links fail.** `channel_endpoint_and_params` sends
  custom names to `forUsername`, which only knows legacy usernames; most of
  them resolve as `forHandle` (Kikuo_sound, BlackY_official, YukaFUJINO).
  Not fixed yet.
- **Known data issue, for the user to fix by hand:** ゆいこんぬ's entry
  14420 also contains the doujin circle **Primary**
  (`c7803db2-dbf0-4626-ae7c-8c8937789fcc`), merged with its member. The merge
  predates this import; wave 1 just made it visible. The user fixes it with
  **Unmerge…** in the player.
- **Uncommitted on `master`:**
  - `config/fetch_options/fetch_discography.yaml` (the MB-led change above)
  - soft-dedup candidate progress: `ImportPhase::Candidates { step, done,
    total }` in `src/pipeline/state.rs`, `src/pipeline/softmatch.rs` and
    `src/bin/server/ingest_progress.rs`; tests pass
  - `docs/ticket-job-quota-units.md` (a ticket)
  - this file

  Commit only when the user asks: Conventional Commits, subject under 50
  characters, on a branch.
- **The player** (nrs-next process-compose, port 4600) still runs
  `target/debug/server`. Release `server` and `ytdlp_server` binaries with
  `ffi-system` are built. The user restarts with
  `NRS_BUILD_PROFILE=release ./dev up -D` in `../nrs-next`. Ask whether
  they've restarted before wave 2; soft-dedup is ~3× faster in release.
- **A bench server may still be running** on 127.0.0.1:4699, against a DB
  snapshot in this session's scratchpad. It belongs to the perf work; leave
  it alone.

## Procedure per wave

1. **Back up:**
   `sqlite3 ~/.local/share/musiclib-rs/musiclib.db ".backup ~/.local/share/musiclib-rs/musiclib.db.pre-artists-w<N>-20261027"`
   (use the actual date). Check free disk; it was 24 GB on 2026-10-27.
2. **Preview** each root (`POST /api/roots/preview`; read-only). Expect
   `fetch` and `undecided` counts and no errors. "Undecided" means a track
   with no duration in the listing; it's normal.
3. **Add** the roots with `POST /api/roots` (label = name), then start
   `POST /api/update {"root_ids": [...]}` for only those roots.
4. **Watch** `GET /api/jobs/<id>` until it's done (the user watches
   `http://127.0.0.1:4600/jobs`). Then report: the outcome of each root, the
   failures grouped by message, and the Jev cost (below). Compare each
   artist's credited-track count before and after (below).

Scripts (stdlib Python; save the root table below as `roots.tsv`):

```python
# preview.py <roots.tsv> <wave>
import json, sys, collections, urllib.request
for line in open(sys.argv[1]):
    if line.startswith("#") or not line.strip(): continue
    w, preset, label, mbid = line.rstrip("\n").split("\t")
    if w != sys.argv[2]: continue
    body = json.dumps({"url": f"https://musicbrainz.org/artist/{mbid}", "fetch_options": {"file": preset}}).encode()
    req = urllib.request.Request("http://127.0.0.1:4600/api/roots/preview", body, {"content-type": "application/json"})
    d = json.load(urllib.request.urlopen(req, timeout=600))
    c = collections.Counter(ch.get("decision") for L in d["listings"] for ch in L.get("children", []))
    print(f"{label:12} existing_root={d.get('existing_root_id')} errors={d.get('errors')} {dict(c)}")
```

```python
# addroots.py <roots.tsv> <wave>   (adds the roots, then starts the update)
import json, sys, urllib.request
def post(path, body):
    req = urllib.request.Request("http://127.0.0.1:4600" + path, json.dumps(body).encode(), {"content-type": "application/json"})
    return json.load(urllib.request.urlopen(req, timeout=120))
ids = []
for line in open(sys.argv[1]):
    if line.startswith("#") or not line.strip(): continue
    w, preset, label, mbid = line.rstrip("\n").split("\t")
    if w != sys.argv[2]: continue
    r = post("/api/roots", {"url": f"https://musicbrainz.org/artist/{mbid}", "fetch_options": {"file": preset}, "label": label})
    print("root", r["id"], label); ids.append(r["id"])
print("update:", post("/api/update", {"root_ids": ids}))
```

**Jev cost of a pass:** sum the token usage of the response-cache rows the
pass created:
`sqlite3 ~/.cache/musiclib-rs/typesafe.db "select count(*), sum(json_extract(response,'$.usage.input_tokens')) from response where created_at >= <unix secs at pass start>"`.
The price is $0.042 per 1M input tokens. Per the user's memory, don't ask
before spending under $0.01. A whole wave costs ~$0.15, and it runs inside
the update job, so there's nothing to approve.

**Credited tracks per artist:** for the artist's entry (the one holding the
MB artist pair), count the distinct track entries in `contribution` whose
`(artist_source, artist_identifier)` is any pair of that entry. Run it on the
backup and the live DB to compare.

## Root table (the `roots.tsv` contents; wave 1 is done)

```
# wave	preset	label	musicbrainz artist id
1	utaite_fetch_discography	鹿乃	487cda72-0633-46d5-a80e-f9ee94080080
1	utaite_fetch_discography	nayuta	aaff2992-f4a6-41f0-adea-89ace171600a
1	utaite_fetch_discography	棗いつき	a9197307-e2d6-4a54-847a-00a02103b9e5
1	utaite_fetch_discography	藍月なくる	439f95cd-0799-4090-b6e3-f2a9fa331fcb
1	utaite_fetch_discography	ゆいこんぬ	433cf508-9673-4f24-8d7a-6893683c61c4
1	utaite_fetch_discography	こぬこ	7a8ec820-69b9-4365-989c-b623827d611b
2	fetch_discography	KiRaRe	b3f3d2a7-dfde-477f-9701-8de7a6fa9723
2	fetch_discography	オルタンシア	0ede9cb4-2b41-4eed-bb9c-520f3fa03629
2	fetch_discography	ステラマリス	b54b81ba-b3f3-441f-a1b3-1c693ec51d97
2	fetch_discography	テトラルキア	3895303e-5b23-4873-8491-e6d035a6158c
2	fetch_discography	トロワアンジュ	300ddad9-01a3-4471-b8dc-5d5e9642cd63
2	fetch_discography	Re:STAGE! ALL IDOL	d23cfd88-e4fc-4d9c-97ff-9b0a12d38dc1
2	fetch_discography	虹ヶ咲学園スクールアイドル同好会	b5f3bdb8-b446-48b5-8db1-ca9946689fc7
2	fetch_discography	A・ZU・NA	58d7914a-4322-48b2-829f-9da1bf358629
2	fetch_discography	DiverDiva	1c5da474-48df-4e2e-b268-92bca7b2eb85
2	fetch_discography	QU4RTZ	c7408584-ca2c-4a3d-a4dc-9d650701141a
2	fetch_discography	R3BIRTH	059366db-30cf-4d86-bbfe-90b65dae3c75
2	fetch_discography	AiScReam	baa2bc3a-152f-424f-88b4-867c4768fd6c
2	fetch_discography	上原歩夢	5837b292-fd51-4dd9-9d50-b1b1bb6333c9
2	fetch_discography	中須かすみ	9862d3b1-9298-4765-bbfc-505de47a6098
2	fetch_discography	桜坂しずく	4ece32ac-b980-45c0-a8a6-bda40af55238
2	fetch_discography	朝香果林	20d22b2f-c3f3-4717-8525-93e8b4bb21f4
2	fetch_discography	宮下愛	07cc2488-682b-4846-b532-81ba683125f6
2	fetch_discography	近江彼方	d57df236-6d4d-4689-926a-fe5da52d8ddd
2	fetch_discography	優木せつ菜	b15f8170-135b-4081-9eca-6110db9168da
2	fetch_discography	エマ・ヴェルデ	1566c0b0-3a75-4751-9ba3-598447ff484c
2	fetch_discography	天王寺璃奈	ef85b9cd-3986-44a0-b349-281008e82cd6
2	fetch_discography	三船栞子	d74939a1-8e6e-419b-b5e1-53e84c01caeb
2	fetch_discography	ミア・テイラー	143c055e-0a80-4f92-a946-58ee1b9f35e2
2	fetch_discography	鐘嵐珠	5a02716b-fe81-41ae-aa2e-4814dbedf675
2	fetch_discography	高咲侑	5535f789-541d-4fa1-8345-5421ffa86522
2	fetch_discography	プラズマジカ	e01245b2-c6a7-4884-a83a-347abd2b060f
2	fetch_discography	シンガンクリムゾンズ	9cb78ea6-59c9-4602-af61-66bb6880d853
2	fetch_discography	クリティクリスタ	82203e13-5640-475d-b8f0-b5bcd45a863a
2	fetch_discography	徒然なる操り霧幻庵	04221ce1-41dc-4a9a-8530-cf219f9d71ed
2	fetch_discography	Mashumairesh!!	2e6d8fb2-befb-4113-9146-085d23d54803
2	fetch_discography	BUD VIRGIN LOGIC	569e5ea4-f955-4a09-a635-636488ea3bee
3	utaite_fetch_discography	ななひら	a553b88d-5b09-450b-b745-731761946f3a
4	fetch_discography	HoneyWorks	1dc670f7-1a43-4a71-973a-2ad181f4edd4
4	utaite_fetch_discography	Kotoha	c2fbffd8-2e2b-49b6-94dd-ba953ac12ebe
4	utaite_fetch_discography	Hanon	5aced5b4-3934-416f-83df-25cea8e4ee53
5	fetch_discography	keeno	a746be50-ec09-4591-9cb1-e105918a3c25
5	fetch_discography	ナノウ	304fa746-49e2-45fd-a42f-114775cb7d21
5	fetch_discography	すこっぷ	9f81ad5a-8c16-4525-980d-074c99cd0ae8
5	fetch_discography	Orangestar	14d1eb21-860f-45b8-9a42-3e265d6b7b22
5	fetch_discography	kemu	3c4ba899-c856-4df3-8324-5ca7693084e0
5	fetch_discography	*Luna	0156b332-0d4a-448c-8f69-2ab41cb0736f
5	fetch_discography	DECO*27	bd247ab3-c22d-4b5d-a6fd-437771cacbbe
5	fetch_discography	n-buna	e963b252-7f3e-450e-b3d8-85bb495e96c1
5	fetch_discography	ナユタン星人	dacc1893-3dc2-4620-b588-40c5e69373bc
5	fetch_discography	Qutabire	38e5b0ab-7d69-46c7-a28f-e78c0a839a03
5	fetch_discography	Vivid Lila	d4b2df13-33ce-413b-9178-4711c04d0293
6	fetch_discography	ryo	aabc3d78-218b-4e98-95b7-fe6388adef2d
6	fetch_discography	supercell	9b15ff5e-5bd1-43c2-821d-e31240aad334
6	fetch_discography	kz	169bcab4-7821-4f1e-8052-c0a6736b65db
6	fetch_discography	livetune	00b812dc-dcb7-41bf-833f-feba6e9eeea1
6	fetch_discography	40mP	e1719c24-118e-425b-8f94-954dcf583fb0
6	fetch_discography	cosMo@暴走P	eceb2a11-fa7e-496e-9adf-a540810d932b
6	fetch_discography	ミツキヨ	2f39bcb3-6fbe-4579-9842-990d385b4689
6	fetch_discography	Nor	80ff6fdf-ccea-4f83-85f2-d4d726622cb7
6	fetch_discography	xi	16d6d00d-31af-480d-8700-a68a74eea1ac
6	fetch_discography	emon(Tes.)	deb3ad6b-70e2-4f19-8811-6a620a6af2ca
6	fetch_discography	KOTONOHOUSE	c4e45a3c-aaa5-4ca8-9311-0e7aa161c9c8
6	fetch_discography	FROZEN QUALIA	1607d5eb-d139-48f3-87a4-fba1ad24fb2d
6	fetch_discography	Omoi	c932914d-88b6-4eea-b937-43c834fe0077
6	fetch_discography	Aqu3ra	317ba09c-6dbe-4fed-a834-8f1b4c733432
7	vtuber_fetch_discography	まふまふ	8c37481e-8a91-4df1-b77b-864b5808b14d
7	utaite_fetch_discography	天月-あまつき-	dc00a712-15fb-4870-92b1-ff316a721eac
```

Re:Stage! units and the Nijigasaki members and subunits came from MB artist
relations: the members and subgroups of 虹ヶ咲, and the collaborations of
Re:STAGE! ALL IDOL. 高咲侑 isn't linked to the group in MB, so she was added
by hand.

## Per-wave notes

- **Wave 2:** 31 small roots, no YouTube channels. Cheap. 虹ヶ咲's YouTube
  Music artist adds OLAK releases.
- **Wave 3 (ななひら) and wave 4 (HoneyWorks):** the biggest. ななひら has 880
  credited recordings plus 520 relationship-linked; HoneyWorks has 878 plus
  429. Expect a soft-dedup pass the size of wave 1's (~11k changed entries)
  or bigger.
- **Wave 6:** ryo has 716 relationship-linked recordings (arranger 305,
  producer 175), so most of his walk is other artists' songs. That's
  intended.
- **Check xi in the preview:** MB's note says "Yusuke Ishiwata". Make sure
  it's the rhythm-game xi.

## What to expect while it runs (all known, none blocking)

- **Discogs paces everything.** Discogs allows 60 requests/min. While its
  queue is non-empty, the coalescer's partial YouTube and Spotify batches
  wait, because the process never looks idle. The user said to leave
  batching as is.
- **Live numbers on the Jobs page are player-lifetime totals.** That's the
  YouTube units and per-host HTTP `done` in progress. The update's final
  report (`youtube_units`) is per-run. Ticket:
  `docs/ticket-job-quota-units.md`.
- **Soft-dedup also checks stub-only entries.** Most of wave 1's 11,355
  changed entries were stubs. Nothing filters them (selection, loading and
  `match.learned.rhai` all include them). Not changed. If anyone changes it:
  a stub that becomes fetched doesn't reliably bump `changed_at`, so it could
  then go unchecked.
- **The full-refresh step at the end of every update** re-refreshes every
  recently used YouTube uploads snapshot, not only the run's own roots,
  limited by the day's budget. Cheap now. Suggested later: skip snapshots
  fully refreshed in the last ~20 h.
- **Jev cost isn't reported anywhere;** compute it from `typesafe.db` as
  above.

## Related memory

`artist-import-waves`, `library-update-plan`, `local-services-and-config-drift`,
`build-with-ffi-for-real-db`, `no-perm-under-1-cent`.
