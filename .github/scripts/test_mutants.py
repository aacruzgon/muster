"""Tests for mutants.sh: which mutants each job of the weekly run tests. `cargo` is a stand-in."""

import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "mutants.sh"
NIGHTLY = (HERE.parent / "workflows" / "nightly.yml").read_text(encoding="utf-8")

CARGO = """#!/bin/sh
if [ "$1" = metadata ]; then echo '{"packages":[]}'; exit; fi
echo "$@" >> "$CALLS"
if [ -n "$ALLOCATE" ]; then
  python3 -I -c 'import sys; print(len(b"x" * (int(sys.argv[1]) << 20)))' "$ALLOCATE" > "$CALLS.allocated"
  echo "$?" > "$CALLS.status"
fi
exit "${STATUS:-0}"
"""


def setting(name):
    return re.search(rf'^      {name}: "(\d+)"', NIGHTLY, re.M)[1]


class Mutants(unittest.TestCase):
    def setUp(self):
        for tool in ("jq", "timeout"):
            if not shutil.which(tool):
                self.assertNotEqual(os.environ.get("CI"), "true", f"CI needs {tool}")
                self.skipTest(f"needs {tool}")
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.tmp = Path(self.dir.name)
        cargo = self.tmp / "cargo"
        cargo.write_text(CARGO, encoding="utf-8")
        cargo.chmod(0o755)

    def run_part(self, part, week=0, status=0, **more):
        """The exit code, and the crate and shard that cargo-mutants was asked for."""
        calls = self.tmp / "calls"
        calls.unlink(missing_ok=True)
        done = subprocess.run(
            ["bash", str(SCRIPT)], cwd=self.tmp, capture_output=True, text=True,
            env={"PATH": f"{self.tmp}:{os.environ['PATH']}", "RUNNER_TEMP": str(self.tmp),
                 "GITHUB_STEP_SUMMARY": str(self.tmp / "summary"), "CALLS": str(calls),
                 "STATUS": str(status), "SHARD_WEEK": str(week), "PART": part,
                 "STORE_SHARDS": setting("STORE_SHARDS"), "CAP_MINUTES": setting("CAP_MINUTES"),
                 "STORE_SHARDS_A_WEEK": setting("STORE_SHARDS_A_WEEK"), **more},
        )
        text = calls.read_text(encoding="utf-8") if calls.exists() else ""
        return done.returncode, re.findall(r"--package (\S+) .*--shard (\S+)", text)

    def test_the_jobs_of_ten_weeks_test_every_shard_once(self):
        parts = re.search(r"^        part: \[(.+)\]$", NIGHTLY, re.M)[1].split(", ")
        self.assertEqual(self.run_part(parts[0], week=2973), (0, [("muster-core", "0/1")]))
        seen = [shard for week in range(2973, 2983) for part in parts[1:]
                for crate, shard in self.run_part(part, week)[1] if crate == "muster-store"]
        self.assertEqual(sorted(seen), sorted(f"{n}/80" for n in range(80)))

    def test_every_job_of_a_run_gets_the_same_week(self):
        self.assertIn("      SHARD_WEEK: ${{ needs.mutants-week.outputs.week }}\n", NIGHTLY)
        self.assertEqual(self.run_part("store-0", week=""), (1, []))

    def test_survivors_pass_and_a_run_that_could_not_test_fails(self):
        for status, code in ((0, 0), (2, 0), (3, 0), (124, 0), (4, 1), (1, 1)):
            with self.subTest(status=status):
                self.assertEqual(self.run_part("core", status=status)[0], code)
                self.assertIn("muster-core: shard 0 of 1", (self.tmp / "mutants-report.md").read_text())

    # Only on GitHub's Linux runners, whose sudo asks for nothing: it makes a cgroup.
    @unittest.skipUnless(sys.platform == "linux" and os.environ.get("GITHUB_ACTIONS") == "true",
                         "needs a GitHub-hosted Linux runner")
    def test_a_test_that_takes_too_much_memory_is_killed_and_the_run_reports(self):
        for mib, status, killed in ((32, 0, 0), (1024, 137, 1)):
            with self.subTest(mib=mib):
                self.assertEqual(self.run_part("core", MEMORY_MAX="256M", ALLOCATE=str(mib)),
                                 (0, [("muster-core", "0/1")]))
                self.assertEqual((self.tmp / "calls.status").read_text(), f"{status}\n")
                report = (self.tmp / "mutants-report.md").read_text()
                self.assertIn("muster-core: shard 0 of 1", report)
                self.assertIn(f"MiB of 256M; processes killed at the limit: {killed}.", report)

    def test_the_weekly_run_has_a_memory_limit(self):
        self.assertRegex(NIGHTLY, r"(?m)^      MEMORY_MAX: \d+G ")

    def test_an_unknown_part_tests_nothing(self):
        for part in ("store", "store-8", "store-x", "all"):
            self.assertEqual(self.run_part(part), (2, []), part)


if __name__ == "__main__":
    unittest.main()
