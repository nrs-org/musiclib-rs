"""Exercise the export with a small synthetic library, including uncheckpointed writes."""

from contextlib import closing
from pathlib import Path
import runpy
import sqlite3
import tempfile
import unittest
from unittest.mock import patch


sync = runpy.run_path(str(Path(__file__).with_name("edge-sync.py")))


class EdgeSnapshotTest(unittest.TestCase):
    def test_player_projection(self):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "PC library.db"
            target = Path(directory) / "edge.db"
            with closing(sqlite3.connect(source)) as pc:
                pc.executescript("""
                    PRAGMA journal_mode=WAL;
                    CREATE TABLE entry(id,entry_type);
                    CREATE TABLE entry_source(source,identifier,entry_id,release_date,gone_at,
                        duration_ms,duration_ms_all,release_type,primary_type);
                    CREATE TABLE entry_alias(id,source,identifier,name,locale,"primary",demoted);
                    CREATE TABLE entry_child(parent_source,parent_identifier,child_source,
                        child_identifier,disc_no,track_no);
                    CREATE TABLE contribution(id,source,identifier,artist_source,artist_identifier,
                        role,main_artist,extra);
                    CREATE TABLE pair_image(source,identifier,url,width,height,origin);
                    CREATE TABLE entry_relation(entry_a,entry_b,kind,confidence,origin,enabled,extra);
                    CREATE TABLE display_group(entry_id,identity_canonical,edition_group,default_member);
                    CREATE TABLE display_group_dirty(entry_id);
                    CREATE TABLE entry_display_name(entry_id,name);
                    CREATE TABLE credit_display_name(entry_id,artist_entry_id,name);
                    CREATE TABLE preferred_edition(entry_id,weight);
                    CREATE TABLE preferred_source(source,identifier,weight);
                    CREATE TABLE pair_privacy(source,identifier,provider,manual,checked_at);
                    CREATE TABLE playlist(id,name,created_at,updated_at);
                    CREATE TABLE playlist_item(id,playlist_id,position,source,identifier,title,added_at);
                    CREATE TABLE play_event(id,entry_id,started_at,listened_seconds);
                    CREATE TABLE play_session(session_key,play_id);
                    CREATE TABLE play_report(play_id,reporter,listened_seconds);
                    CREATE TABLE edge_id_map(kind,edge_id,local_id);
                    CREATE TABLE edge_op_applied(epoch,seq,op);
                    CREATE TABLE setting(key,value);
                    CREATE TABLE dedup_block_key(entry_id,block_key);
                    INSERT INTO entry VALUES(31,'artist'),(55,'track');
                    INSERT INTO entry_source(source,identifier,entry_id) VALUES
                        ('test','a',31),('test','b',55);
                    INSERT INTO entry_alias VALUES
                        (18,'test','b','first song','en',1,0),(19,'test','b','hidden',NULL,0,1);
                    INSERT INTO entry_child VALUES('test','a','test','b',1,2);
                    INSERT INTO contribution VALUES(29,'test','b','test','a','vocals',0,
                        '{"credited_name":"Singer","attributes":["guest"],"work":"discard"}');
                    INSERT INTO edge_op_applied VALUES('a',7,'x'),('a',11,'y'),('b',5,'z');
                    INSERT INTO setting VALUES('youtube_playback','signed_in'),('private','discard');
                """)
                snapshot_id = sync["export_snapshot"](source, target)
                self.assertEqual(pc.execute("SELECT count(*) FROM setting").fetchone(), (2,))
            with closing(sqlite3.connect(target)) as db:
                def rows(query):
                    return db.execute(query).fetchall()

                self.assertEqual(rows("PRAGMA quick_check"), [("ok",)])
                self.assertEqual(rows("PRAGMA application_id"), [(0x4D4C4544,)])
                self.assertEqual(rows("PRAGMA user_version"), [(sync["SNAPSHOT_VERSION"],)])
                self.assertEqual(rows("SELECT id FROM edge_snapshot"), [(snapshot_id,)])
                self.assertEqual(rows("SELECT * FROM setting"), [("youtube_playback", "signed_in")])
                self.assertEqual(rows("SELECT * FROM edge_op_applied ORDER BY epoch"), [("a", 11), ("b", 5)])
                self.assertFalse(rows("SELECT name FROM sqlite_master WHERE name='dedup_block_key'"))
                self.assertEqual(rows("SELECT parent_identifier,child_identifier,track_no FROM entry_child"),
                                 [("a", "b", 2)])
                self.assertEqual(rows("SELECT name FROM entry_alias"), [("first song",)])
                self.assertEqual(rows("SELECT rowid FROM entry_alias_fts WHERE entry_alias_fts MATCH 'song'"),
                                 [(18,)])
                self.assertEqual(rows("""SELECT artist_identifier, json_extract(extra,'$.credited_name'),
                    json_extract(extra,'$.attributes[0]'), json_extract(extra,'$.work')
                    FROM contribution"""), [("a", "Singer", "guest", None)])

    def test_old_server_cannot_receive_a_snapshot(self):
        calls = []

        def old_server(method, *args, **kwargs):
            calls.append(method)
            return {"ops": []}

        with patch.dict(sync["main"].__globals__, http=old_server,
                        config=lambda: {"NRS_EDGE_URL": "test", "NRS_EDGE_SSH": "test"}):
            with self.assertRaisesRegex(RuntimeError, "update musiclib-edge"):
                sync["main"]()
        self.assertEqual(calls, ["GET"])


if __name__ == "__main__":
    unittest.main()
