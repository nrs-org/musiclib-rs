"""Run with python3 scripts/test_activate_edge.py. No network or sudo required."""

import importlib.util
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location("deploy", Path(__file__).with_name("activate-edge.py"))
deploy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(deploy)

OLD = Path("/nix/store/old-musiclib-edge")
NEW = Path("/nix/store/new-musiclib-edge")


class Deployment(unittest.TestCase):
    def setUp(self):
        self.roots = {deploy.CURRENT: OLD}
        self.restarts = []
        self.answers = {
            "edge": {"server": "edge", "snapshot": {"file": "music.db"}, "discord_sdk": True},
            "spotify": {"client_id": "", "connected": False},
            "lastfm": {"connected": False},
            "discord": {"available": True},
        }
        for mock in [
            patch.object(Path, "is_file", return_value=True),
            patch.object(deploy, "installed", self.roots.__getitem__),
            patch.object(deploy, "pin", self.roots.__setitem__),
            patch.object(deploy, "status", self.answers.__getitem__),
            patch.object(subprocess, "run", self.restart),
            patch.object(deploy.time, "monotonic", side_effect=range(0, 1000, 60)),
        ]:
            mock.start()
            self.addCleanup(mock.stop)

    def restart(self, command, **_):
        self.assertEqual(command, ["sudo", "-n", "systemctl", "restart", deploy.SERVICE])
        self.restarts.append(self.roots[deploy.CURRENT])

    def test_repeat_skips_restart_and_rollback_preserves_other_build(self):
        deploy.activate(str(NEW))
        deploy.activate(str(NEW))
        self.assertEqual(self.roots, {deploy.CURRENT: NEW, deploy.PREVIOUS: OLD})
        deploy.activate("--rollback")
        self.assertEqual(self.restarts, [NEW, OLD])
        self.assertEqual(self.roots, {deploy.CURRENT: OLD, deploy.PREVIOUS: NEW})

    def test_bad_spotify_route_reverts_to_version_without_spotify(self):
        self.answers["spotify"] = {"configured": False, "connected": False}
        with self.assertRaisesRegex(RuntimeError, "Restored"):
            deploy.activate(str(NEW))
        self.assertEqual(self.restarts, [NEW, OLD])
        self.assertEqual(self.roots[deploy.CURRENT], OLD)

    def test_restart_failure_recovers(self):
        with patch.object(subprocess, "run", side_effect=[subprocess.CalledProcessError(1, "restart"), None]) as run:
            with self.assertRaisesRegex(RuntimeError, "Restored"):
                deploy.activate(str(NEW))
        self.assertEqual(run.call_count, 2)
        self.assertEqual(self.roots[deploy.CURRENT], OLD)

    def test_missing_library_does_not_claim_recovery(self):
        self.answers["edge"]["snapshot"] = None
        with self.assertRaisesRegex(RuntimeError, "Recovery .* also failed"):
            deploy.activate(str(NEW))
        self.assertEqual(self.roots[deploy.CURRENT], OLD)


if __name__ == "__main__":
    unittest.main()
