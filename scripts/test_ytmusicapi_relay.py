"""The helper's relay transport against a fake broker (no phone, no network).

Run with: uv run --with ytmusicapi python scripts/test_ytmusicapi_relay.py
"""

import base64
import importlib.machinery
import importlib.util
import json
import os
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

SOURCE = Path(__file__).parent.parent / "src/bin/ytmusicapi_server.py"
loader = importlib.machinery.SourceFileLoader("helper", str(SOURCE))
spec = importlib.util.spec_from_loader("helper", loader)
helper = importlib.util.module_from_spec(spec)
loader.exec_module(helper)


class FakeBroker(ThreadingHTTPServer):
    """Answers every job from `answer(job)`, and keeps the jobs it saw."""

    def __init__(self, answer):
        super().__init__(("127.0.0.1", 0), self.Handler)
        self.answer = answer
        self.jobs = []
        threading.Thread(target=self.serve_forever, daemon=True).start()

    @property
    def url(self):
        return f"http://127.0.0.1:{self.server_port}/api/relay/fetch"

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            job = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            self.server.jobs.append(job)
            status, body = self.server.answer(job)
            data = json.dumps(body).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)


def ok(body=b"{}", headers=(), status=200):
    return 200, {
        "status": status,
        "headers": [list(h) for h in headers],
        "body_b64": base64.b64encode(body).decode(),
    }


class Relay(unittest.TestCase):
    def session(self, broker):
        import requests

        session = requests.Session()
        session.mount("https://", helper.RelayAdapter(broker.url))
        return session

    def test_request_and_answer_cross_the_broker(self):
        broker = FakeBroker(lambda job: ok(b'{"hello": "world"}', [("Content-Type", "application/json")]))
        self.addCleanup(broker.shutdown)
        r = self.session(broker).post(
            "https://www.youtube.com/youtubei/v1/next?prettyPrint=false",
            json={"videoId": "abc"},
            headers={"X-Test": "1"},
        )
        self.assertEqual((r.status_code, r.json()), (200, {"hello": "world"}))
        job = broker.jobs[0]
        self.assertEqual(job["method"], "POST")
        self.assertEqual(job["url"], "https://www.youtube.com/youtubei/v1/next?prettyPrint=false")
        self.assertIn(["X-Test", "1"], job["headers"])
        self.assertEqual(json.loads(base64.b64decode(job["body_b64"])), {"videoId": "abc"})

    def test_repeated_set_cookie_fills_the_jar(self):
        broker = FakeBroker(
            lambda job: ok(
                b"", [("Set-Cookie", "A=1; Domain=.youtube.com; Path=/"), ("Set-Cookie", "B=2; Domain=.youtube.com; Path=/")]
            )
        )
        self.addCleanup(broker.shutdown)
        session = self.session(broker)
        r = session.get("https://www.youtube.com/")
        self.assertEqual(r.cookies.get("A"), "1")
        self.assertEqual(r.cookies.get("B"), "2")
        self.assertEqual(session.cookies.get("A"), "1")

    def test_http_errors_pass_through_unchanged(self):
        broker = FakeBroker(lambda job: ok(b"nope", status=403))
        self.addCleanup(broker.shutdown)
        r = self.session(broker).get("https://www.youtube.com/")
        self.assertEqual((r.status_code, r.text), (403, "nope"))

    def test_no_phone_is_a_connection_error(self):
        import requests

        broker = FakeBroker(lambda job: (503, {"error": "no_relay"}))
        self.addCleanup(broker.shutdown)
        with self.assertRaisesRegex(requests.ConnectionError, "no_relay"):
            self.session(broker).get("https://www.youtube.com/")

    def test_only_set_when_configured(self):
        import requests

        os.environ.pop("YT_RELAY_URL", None)
        plain = helper.with_relay(requests.Session())
        self.assertNotIsInstance(plain.get_adapter("https://www.youtube.com/"), helper.RelayAdapter)
        os.environ["YT_RELAY_URL"] = "http://127.0.0.1:1/x"
        self.addCleanup(os.environ.pop, "YT_RELAY_URL")
        relayed = helper.with_relay(requests.Session())
        self.assertIsInstance(relayed.get_adapter("https://music.youtube.com/"), helper.RelayAdapter)


if __name__ == "__main__":
    unittest.main()
