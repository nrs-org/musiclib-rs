-- Edge library v1. The attached PC database is read-only. Read the catalogue,
-- editable state and replay boundary in a single SQLite snapshot. Explicit
-- column lists keep new PC-only fields out of the export.
BEGIN;
PRAGMA main.application_id = 0x4d4c4544; -- MLED
PRAGMA main.user_version = 1;
CREATE TABLE edge_snapshot (id TEXT PRIMARY KEY) WITHOUT ROWID;
INSERT INTO edge_snapshot VALUES (lower(hex(randomblob(16))));

-- The player shares queries with the PC via views. A pair id is local to
-- this snapshot. Entry ids and the (provider, identifier) anchors used by
-- playlists and outbox operations keep their original meaning across swaps.
CREATE TABLE item (id INTEGER PRIMARY KEY, entry_type TEXT NOT NULL);
INSERT INTO item SELECT id, entry_type FROM pc.entry ORDER BY id;
CREATE VIEW entry AS
    SELECT id, entry_type, NULL AS changed_at, NULL AS softmatch_checked_at FROM item;

CREATE TABLE pair (
    id INTEGER PRIMARY KEY, source TEXT NOT NULL, identifier TEXT NOT NULL,
    entry_id INTEGER NOT NULL, release_date TEXT, gone_at INTEGER, duration_ms INTEGER,
    duration_ms_all TEXT, release_type TEXT, primary_type TEXT, credits TEXT, members TEXT
);
INSERT INTO pair
    SELECT rowid, source, identifier, entry_id, release_date, gone_at, duration_ms,
           duration_ms_all, release_type, primary_type, json_extract(track_extra, '$.credits'),
           json_extract(track_extra, '$.members')
    FROM pc.entry_source ORDER BY rowid;
CREATE UNIQUE INDEX pair_key ON pair(source, identifier);
CREATE INDEX pair_entry ON pair(entry_id);
CREATE VIEW entry_source AS
    SELECT source, identifier, entry_id, release_date, gone_at, duration_ms,
           duration_ms_all, release_type, primary_type, NULL AS fetched_at,
           CASE WHEN credits IS NOT NULL THEN json_object('credits', json(credits))
                WHEN members IS NOT NULL THEN json_object('members', json(members)) END AS track_extra,
           NULL AS num_discs, NULL AS num_tracks, NULL AS run_id
    FROM pair;

CREATE TABLE alias (
    id INTEGER PRIMARY KEY, pair_id INTEGER NOT NULL, name TEXT NOT NULL,
    locale TEXT, "primary" INTEGER NOT NULL
);
INSERT INTO alias
    SELECT a.id, p.id, a.name, a.locale, a."primary"
    FROM pc.entry_alias a JOIN pair p USING(source, identifier)
    WHERE NOT a.demoted ORDER BY a.id;
CREATE INDEX alias_pair ON alias(pair_id);
CREATE VIEW entry_alias AS
    SELECT a.id, p.source, p.identifier, a.name, a.locale, a."primary",
           0 AS demoted, NULL AS extra, NULL AS run_id
    FROM alias a JOIN pair p ON p.id = a.pair_id;
CREATE VIRTUAL TABLE entry_alias_fts USING fts5(
    name, content='alias', content_rowid='id', tokenize='trigram'
);
INSERT INTO entry_alias_fts(entry_alias_fts) VALUES('rebuild');

CREATE TABLE listing (
    parent INTEGER NOT NULL, child INTEGER NOT NULL, disc_no INTEGER, track_no INTEGER,
    PRIMARY KEY(parent, child)
) WITHOUT ROWID;
INSERT INTO listing
    SELECT p.id, c.id, l.disc_no, l.track_no FROM pc.entry_child l
    JOIN pair p ON p.source = l.parent_source AND p.identifier = l.parent_identifier
    JOIN pair c ON c.source = l.child_source AND c.identifier = l.child_identifier
    ORDER BY p.id, c.id;
CREATE INDEX listing_child ON listing(child);
CREATE VIEW entry_child AS
    SELECT p.source AS parent_source, p.identifier AS parent_identifier,
           c.source AS child_source, c.identifier AS child_identifier,
           l.disc_no, l.track_no, NULL AS run_id
    FROM listing l JOIN pair p ON p.id = l.parent JOIN pair c ON c.id = l.child;

-- `pc_credit` and `pc_hidden_credit` are set up by edge-sync.py: the PC's
-- credits with the user's edits applied, and the ones they hid.
CREATE TABLE credit (
    id INTEGER PRIMARY KEY, work INTEGER NOT NULL, artist INTEGER NOT NULL,
    role TEXT NOT NULL, main_artist INTEGER NOT NULL, position INTEGER,
    credited_name TEXT, joinphrase TEXT, attributes TEXT, manual INTEGER NOT NULL
);
INSERT INTO credit
    SELECT k.id, w.id, a.id, k.role, k.main_artist,
           json_extract(k.extra, '$.index'), json_extract(k.extra, '$.credited_name'),
           json_extract(k.extra, '$.joinphrase'), json_extract(k.extra, '$.attributes'),
           k.manual
    FROM temp.pc_credit k JOIN pair w USING(source, identifier)
    JOIN pair a ON a.source = k.artist_source AND a.identifier = k.artist_identifier
    ORDER BY k.id;
CREATE INDEX credit_work ON credit(work);
CREATE INDEX credit_artist ON credit(artist);
CREATE VIEW contribution AS
    SELECT k.id, w.source, w.identifier, a.source AS artist_source,
           a.identifier AS artist_identifier, k.role, k.main_artist,
           json_object('index', k.position, 'credited_name', k.credited_name,
                       'joinphrase', k.joinphrase, 'attributes', json(k.attributes)) AS extra,
           NULL AS run_id
    FROM credit k JOIN pair w ON w.id = k.work JOIN pair a ON a.id = k.artist;
CREATE VIEW effective_credit AS
    SELECT k.id, w.source, w.identifier, a.source AS artist_source,
           a.identifier AS artist_identifier, k.role, k.main_artist,
           json_object('index', k.position, 'credited_name', k.credited_name,
                       'joinphrase', k.joinphrase, 'attributes', json(k.attributes)) AS extra,
           k.manual
    FROM credit k JOIN pair w ON w.id = k.work JOIN pair a ON a.id = k.artist;
-- Only the hidden ones: an artist's page leaves out what it lists but isn't
-- credited on any more. It has every column of the PC's table, since the
-- player reads whole rows.
CREATE TABLE credit_edit (
    source TEXT, identifier TEXT, artist_source TEXT, artist_identifier TEXT, role TEXT, action TEXT,
    main_artist INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL DEFAULT 0
);
INSERT INTO credit_edit(source, identifier, artist_source, artist_identifier, role, action)
    SELECT source, identifier, artist_source, artist_identifier, role, action
    FROM temp.pc_hidden_credit;

-- Credits read from descriptions (src/musicdb/description_credits.rs).
-- `pc_description_credit` is set up by edge-sync.py.
CREATE TABLE description_credit (
    source TEXT NOT NULL, identifier TEXT NOT NULL, role TEXT NOT NULL, name TEXT NOT NULL,
    artist_source TEXT, artist_identifier TEXT, label TEXT NOT NULL, line TEXT NOT NULL,
    weak INTEGER NOT NULL, batch TEXT NOT NULL, created_at INTEGER NOT NULL,
    PRIMARY KEY (source, identifier, role, name)
);
INSERT INTO description_credit
    SELECT source, identifier, role, name, artist_source, artist_identifier, label, line,
           weak, batch, created_at
    FROM temp.pc_description_credit;

CREATE TABLE image (pair_id INTEGER PRIMARY KEY, url TEXT, width INTEGER, height INTEGER, origin TEXT);
INSERT INTO image
    SELECT p.id, i.url, i.width, i.height, i.origin
    FROM pc.pair_image i JOIN pair p USING(source, identifier) ORDER BY p.id;
CREATE VIEW pair_image AS
    SELECT p.source, p.identifier, i.url, i.width, i.height, i.origin, NULL AS run_id
    FROM image i JOIN pair p ON p.id = i.pair_id;

-- The graph and display groups describe resolved relationships. The evidence
-- used to infer them (pair_link, dedup keys and feedback) stays on the PC.
CREATE TABLE entry_relation (
    entry_a INTEGER, entry_b INTEGER, kind TEXT, confidence REAL, origin TEXT,
    enabled INTEGER, extra TEXT, PRIMARY KEY(entry_a, entry_b, kind)
) WITHOUT ROWID;
INSERT INTO entry_relation
    SELECT entry_a, entry_b, kind, confidence, origin, enabled, extra
    FROM pc.entry_relation ORDER BY entry_a, entry_b, kind;
CREATE INDEX relation_b ON entry_relation(entry_b);
CREATE TABLE display_group (
    entry_id INTEGER PRIMARY KEY, identity_canonical INTEGER, edition_group INTEGER,
    default_member INTEGER
);
INSERT INTO display_group SELECT entry_id, identity_canonical, edition_group, default_member
    FROM pc.display_group;
CREATE INDEX display_identity ON display_group(identity_canonical);
CREATE INDEX display_edition ON display_group(edition_group);
CREATE TABLE display_group_dirty (entry_id INTEGER PRIMARY KEY);
INSERT INTO display_group_dirty SELECT entry_id FROM pc.display_group_dirty;
CREATE TABLE entry_display_name (entry_id INTEGER PRIMARY KEY, name TEXT);
INSERT INTO entry_display_name SELECT entry_id, name FROM pc.entry_display_name;
CREATE TABLE credit_display_name (
    entry_id INTEGER, artist_entry_id INTEGER, name TEXT, PRIMARY KEY(entry_id, artist_entry_id)
) WITHOUT ROWID;
INSERT INTO credit_display_name SELECT entry_id, artist_entry_id, name FROM pc.credit_display_name;

-- Writable player state. The PC's provider accounts, job logs, exports,
-- scrobble queue, rejected edits and other settings never travel.
CREATE TABLE setting (key TEXT PRIMARY KEY, value TEXT) WITHOUT ROWID;
INSERT INTO setting SELECT key, value FROM pc.setting WHERE key = 'youtube_playback';
CREATE TABLE preferred_edition (entry_id INTEGER PRIMARY KEY, weight INTEGER);
INSERT INTO preferred_edition SELECT entry_id, weight FROM pc.preferred_edition;
CREATE TABLE preferred_source (source TEXT, identifier TEXT, weight INTEGER, PRIMARY KEY(source, identifier));
INSERT INTO preferred_source SELECT source, identifier, weight FROM pc.preferred_source;
CREATE TABLE pair_privacy (
    source TEXT, identifier TEXT, provider TEXT, manual TEXT, checked_at INTEGER,
    PRIMARY KEY(source, identifier)
);
INSERT INTO pair_privacy SELECT source, identifier, provider, manual, checked_at FROM pc.pair_privacy;
CREATE TABLE playlist (id INTEGER PRIMARY KEY, name TEXT, created_at INTEGER, updated_at INTEGER);
INSERT INTO playlist SELECT id, name, created_at, updated_at FROM pc.playlist;
CREATE TABLE playlist_item (
    id INTEGER PRIMARY KEY, playlist_id INTEGER, position INTEGER, source TEXT,
    identifier TEXT, title TEXT, added_at INTEGER
);
INSERT INTO playlist_item SELECT id, playlist_id, position, source, identifier, title, added_at
    FROM pc.playlist_item;
CREATE INDEX playlist_items ON playlist_item(playlist_id);
CREATE TABLE play_event (id INTEGER PRIMARY KEY, entry_id INTEGER, started_at INTEGER, listened_seconds REAL);
INSERT INTO play_event SELECT id, entry_id, started_at, listened_seconds FROM pc.play_event;
CREATE INDEX event_entry ON play_event(entry_id);
CREATE INDEX event_time ON play_event(started_at);
CREATE TABLE play_session (session_key TEXT PRIMARY KEY, play_id INTEGER);
INSERT INTO play_session SELECT session_key, play_id FROM pc.play_session;
CREATE TABLE play_report (
    play_id INTEGER, reporter TEXT, listened_seconds REAL, PRIMARY KEY(play_id, reporter)
);
INSERT INTO play_report SELECT play_id, reporter, listened_seconds FROM pc.play_report;
CREATE TABLE edge_id_map (kind TEXT, edge_id INTEGER, local_id INTEGER, PRIMARY KEY(kind, edge_id));
INSERT INTO edge_id_map SELECT kind, edge_id, local_id FROM pc.edge_id_map;
CREATE TABLE edge_op_applied (epoch TEXT PRIMARY KEY, seq INTEGER) WITHOUT ROWID;
INSERT INTO edge_op_applied SELECT epoch, max(seq) FROM pc.edge_op_applied GROUP BY epoch;
COMMIT;
