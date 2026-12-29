"""Tests for install-tools.sh: it refuses a file that isn't the pinned one, knows both systems, and
pins the versions the rest of the repository names. Nothing is downloaded: `curl` is a stand-in."""

import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
SCRIPT = HERE / "install-tools.sh"
TOOLS = ("surreal", "age", "nextest", "rex")

# Writes a file that no pinned checksum matches, and records the address it was asked for.
CURL = """while [ $# -gt 1 ]; do [ "$1" = -o ] && out="$2"; shift; done
echo "$1" >> "$URLS"
echo "not the release" > "$out"
"""


class InstallTools(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.tmp = Path(self.dir.name)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.program("curl", CURL)

    def program(self, name, body):
        path = self.bin / name
        path.write_text("#!/bin/sh\n" + body, encoding="utf-8")
        path.chmod(0o755)

    def run_script(self, *tools, system="Linux", machine="x86_64"):
        self.program("uname", f'case "$1" in -s) echo {system} ;; -m) echo {machine} ;; esac\n')
        return subprocess.run(
            ["/bin/bash", str(SCRIPT), *tools], capture_output=True, text=True,
            env={"PATH": f"{self.bin}:{os.environ['PATH']}", "RUNNER_TEMP": str(self.tmp / "temp"),
                 "GITHUB_ENV": str(self.tmp / "env"), "GITHUB_PATH": str(self.tmp / "path"),
                 "URLS": str(self.tmp / "urls")},
        )

    def test_a_file_that_is_not_the_pinned_one_is_refused_and_removed(self):
        for system, machine in (("Linux", "x86_64"), ("Darwin", "arm64")):
            for tool in TOOLS:
                with self.subTest(system=system, tool=tool):
                    done = self.run_script(tool, system=system, machine=machine)
                    self.assertEqual(done.returncode, 1, done.stderr)
                    self.assertIn("not the pinned", done.stderr)
                    left = [p for p in (self.tmp / "temp").rglob("*") if p.is_file()]
                    self.assertEqual(left, [])
                    self.assertFalse((self.tmp / "env").exists())
                    self.assertFalse((self.tmp / "path").exists())
        urls = (self.tmp / "urls").read_text(encoding="utf-8").split()
        self.assertEqual(len(set(urls)), 2 * len(TOOLS), urls)

    def test_an_unknown_tool_or_system_downloads_nothing(self):
        self.assertEqual(self.run_script("surreal", "nonesuch").returncode, 2)
        self.assertEqual(self.run_script().returncode, 2)
        self.assertEqual(self.run_script("surreal", system="Darwin", machine="x86_64").returncode, 1)
        self.assertFalse((self.tmp / "urls").exists())

    def test_the_pins_are_the_repositorys(self):
        script = SCRIPT.read_text(encoding="utf-8")

        def installed(tool):
            return re.search(rf"install_{tool}\(\) {{\n  local version=(\S+)", script)[1]

        surreal = (ROOT / "crates/muster-testkit/src/surreal.rs").read_text(encoding="utf-8")
        self.assertEqual(installed("surreal"), re.search(r'PINNED_VERSION: &str = "(.+)"', surreal)[1])
        pc = (ROOT / "deploy/install-pc.sh").read_text(encoding="utf-8")
        for tool in ("surreal", "age"):
            with self.subTest(tool=tool):
                version = re.search(rf'^{tool.upper()}_VERSION="(.+)"', pc, re.M)[1]
                self.assertEqual(installed(tool), version)
                self.assertIn(re.search(rf'^{tool.upper()}_SHA256="(.+)"', pc, re.M)[1], script)


if __name__ == "__main__":
    unittest.main()
