"""The helper's discography listing against a fake client (no network).

Run with: python3 scripts/test_ytmusicapi_discography.py (ytmusicapi installed)
"""

import importlib.machinery
import importlib.util
import unittest
from pathlib import Path

SOURCE = Path(__file__).parent.parent / "src/bin/ytmusicapi_server.py"
loader = importlib.machinery.SourceFileLoader("helper", str(SOURCE))
spec = importlib.util.spec_from_loader("helper", loader)
helper = importlib.util.module_from_spec(spec)
loader.exec_module(helper)

HEADER = {"musicImmersiveHeaderRenderer": {}}


def page(*tabs):
    return {"header": HEADER, "contents": {"singleColumnBrowseResultsRenderer": {
        "tabs": [{"tabRenderer": tab} for tab in tabs]}}}


class FakeClient:
    def __init__(self, artist, raw=None, albums=None):
        self.artist, self.raw, self.albums = artist, raw, albums
        self.limits = []

    def get_artist(self, channel_id):
        if isinstance(self.artist, Exception):
            raise self.artist
        return self.artist

    def get_artist_albums(self, browse_id, params, limit=100):
        self.limits.append(limit)
        if isinstance(self.albums, Exception):
            raise self.albums
        return self.albums

    def _send_request(self, endpoint, body):
        return self.raw


class Discography(unittest.TestCase):
    def test_reads_every_release(self):
        yt = FakeClient(
            {"albums": {"params": "p", "browseId": "b"}, "singles": {"results": [2]}},
            albums=[1])
        self.assertEqual(helper.discography(yt, "c"), [1, 2])
        self.assertEqual(yt.limits, [None])

    def test_a_failed_section_is_an_error_not_a_short_list(self):
        yt = FakeClient(
            {"albums": {"params": "p", "browseId": "b", "results": [1]}},
            albums=RuntimeError("boom"))
        with self.assertRaises(RuntimeError):
            helper.discography(yt, "c")

    def test_an_empty_page_has_no_releases(self):
        error = KeyError("Unable to find 'twoColumnBrowseResultsRenderer'")
        yt = FakeClient(error, raw=page({"title": "Music"}))
        self.assertEqual(helper.discography(yt, "c"), [])

    def test_other_parse_failures_stay_errors(self):
        error = KeyError("Unable to find 'something'")
        for raw in (page({"content": {}}), {"contents": {}}, page()):
            with self.assertRaises(KeyError):
                helper.discography(FakeClient(error, raw=raw), "c")

    def test_no_artist_page_has_no_releases(self):
        yt = FakeClient(KeyError(helper.NON_ARTIST_PAGE_KEY))
        self.assertEqual(helper.discography(yt, "c"), [])


if __name__ == "__main__":
    unittest.main()
