"""Tests of tools/rex-agent/compat/rex_compat.py without Rex: which package it picks and what it
checks of it, and that it can't leave its scratch folder. The checks themselves need a Rex build
and are run by hand (tools/rex-agent/compat/README.md).

Run: python3 -I -B -m unittest discover -s tools -p 'test_rex_compat.py' -v
"""

import importlib.util
import os
import shutil
import tempfile
import threading
import time
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
SPEC = importlib.util.spec_from_file_location(
    "rex_compat", os.path.join(HERE, "rex-agent", "compat", "rex_compat.py"))
rc = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(rc)

PACKAGES = """\
Package: rex
Version: 1.1.0~preview.4
Description: The multiplexer
 Version: 9.9 (a continuation line, not a field)
SHA256: aa

Package: rex-archive-keyring
Version: 2026.09.18
SHA256: bb
"""
RELEASE = """\
Suite: preview
MD5Sum:
 00 10 main/binary-amd64/Packages
SHA256:
 11 10 main/binary-amd64/Packages
 22 10 main/binary-arm64/Packages
"""


class FetchTest(unittest.TestCase):
    def test_only_the_rex_package_is_read(self):
        self.assertEqual([(p["Version"], p["SHA256"]) for p in rc.parse_packages(PACKAGES)],
                         [("1.1.0~preview.4", "aa")])

    def test_the_hash_comes_from_the_sha256_section(self):
        self.assertEqual(rc.release_sha256(RELEASE, "main/binary-amd64/Packages"), "11")
        self.assertIsNone(rc.release_sha256(RELEASE, "main/binary-riscv64/Packages"))

    def test_a_full_folder_is_refused(self):
        with self.assertRaises(SystemExit), mock.patch.object(rc, "get", side_effect=AssertionError):
            rc.fetch("preview", HERE)


class ConfinedTest(unittest.TestCase):
    def setUp(self):
        self.s = rc.Scratch("/bin/true")
        self.addCleanup(shutil.rmtree, self.s.root, True)

    def test_nothing_is_inherited(self):
        with mock.patch.dict(os.environ, {"MUSTER_TOKEN": "t", "REX_SERVER": "s", "REX_BLOCK": "b"}):
            env = rc.scratch_env(self.s.root)
        self.assertFalse([k for k in env if k.startswith(("MUSTER_", "REX_SERVER", "REX_BLOCK", "CLAUDE"))])
        for k in ("HOME", "XDG_RUNTIME_DIR", "TMPDIR"):
            self.assertTrue(rc.inside(env[k], self.s.root), k)

    def test_a_server_outside_the_folder_stops_the_run(self):
        for endpoint, ok in (("unix://%s/run/rex/server.sock" % self.s.root, True),
                             ("unix:///run/user/1000/rex/server.sock", False),
                             ("unix://%s/../server.sock" % self.s.root, False),
                             ("https://elsewhere", False)):
            with mock.patch.object(self.s, "json", return_value={"endpoint": endpoint}):
                if ok:
                    self.s.confined()
                else:
                    self.assertRaises(rc.Unsafe, self.s.confined)

    def test_a_pane_with_another_home_stops_the_run(self):
        with open(os.path.join(self.s.root, "pane-env"), "w") as f:
            f.write("HOME=%s\nXDG_RUNTIME_DIR=%s\n" % (tempfile.gettempdir(), self.s.env["XDG_RUNTIME_DIR"]))
        with mock.patch.object(self.s, "json"):
            self.assertRaises(rc.Unsafe, self.s.confined_pane, "s")

    def test_an_interrupted_run_stops_its_checks_but_not_their_cleanup(self):
        rc.STOPPING.set()
        self.addCleanup(rc.STOPPING.clear)
        self.assertRaises(rc.Failed, self.s.run, "true")
        self.s.closing = True
        self.assertEqual(self.s.run("true").returncode, 0)

    def test_an_interrupted_run_ends_the_command_it_is_in(self):
        self.addCleanup(rc.STOPPING.clear)
        timer = threading.Timer(0.3, rc.STOPPING.set)
        timer.start()
        self.addCleanup(timer.cancel)
        began = time.time()
        self.assertRaises(rc.Failed, self.s.run, "sleep", "5")
        self.assertLess(time.time() - began, 3)

    def test_the_end_removes_the_agy_worker_s_hooks_folder(self):
        self.s.agy_hooks = os.path.join(self.s.root + "-hooks", self.s.agy)
        self.addCleanup(shutil.rmtree, self.s.root + "-hooks", True)
        os.makedirs(self.s.agy_hooks)
        with mock.patch.object(self.s, "rex", side_effect=OSError):
            self.assertEqual(self.s.close(), [])
        self.assertFalse(os.path.exists(self.s.agy_hooks))

    def test_a_worker_gets_its_claim_only_after_its_last_hook(self):
        # A hook that found the claim would start the lease keeper that `status` is to start.
        hooked = []
        with mock.patch.object(self.s, "rex_agent"), mock.patch.object(self.s, "session"), \
                mock.patch.object(self.s, "meta", return_value={"claude_session_id": "id"}), \
                mock.patch.object(self.s, "log", lambda event, name=None: hooked), \
                mock.patch.object(rc, "wait_for", lambda test, timeout: test()):
            self.assertRaises(rc.Failed, self.s.spawn, "w")
            self.assertFalse(os.path.exists(os.path.join(self.s.runs, "w", "muster.json")))
            hooked.append({"event": "hooked"})
            self.s.spawn("w")
        self.assertTrue(self.s.claim("w")["token"])

    def test_scratch_agent_runs_with_its_copied_module(self):
        p = self.s.run(self.s.agent, "--help")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("rex-agent", p.stdout)


if __name__ == "__main__":
    unittest.main()
