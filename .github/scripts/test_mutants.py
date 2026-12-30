"""Tests for mutants.sh, mutants-report.sh, and nightly.yml's mutation jobs."""

import json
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
REPORT_SCRIPT = HERE / "mutants-report.sh"
NIGHTLY = (HERE.parent / "workflows" / "nightly.yml").read_text(encoding="utf-8")
ISSUE_TITLE = "Weekly: surviving mutants in muster-core and muster-store"
BOT = {"is_bot": True, "login": "app/github-actions"}

GH = f"""#!{sys.executable} -I
import json, os, shutil, subprocess, sys
args = sys.argv[1:]
if args[:2] == ["issue", "list"]:
    fields = args[args.index("--json") + 1].split(",")
    with open(os.environ["ISSUES"]) as f:
        rows = [{{field: issue[field] for field in fields}} for issue in json.load(f)]
    jq = ["jq", "-r", args[args.index("--jq") + 1]]
    sys.exit(subprocess.run(jq, input=json.dumps(rows), text=True).returncode)
with open(os.environ["CALLS"], "a") as calls:
    print(*args[:3], file=calls)
if "--body-file" in args:
    shutil.copyfile(args[args.index("--body-file") + 1], os.environ["BODY_OUT"])
"""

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


class MutantsReport(unittest.TestCase):
    SHA = "0123456789abcdef0123456789abcdef01234567"
    RUN_URL = "https://github.com/someone/project/actions/runs/12345"

    def setUp(self):
        if not shutil.which("jq"):
            self.assertNotEqual(os.environ.get("CI"), "true", "CI needs jq")
            self.skipTest("needs jq")
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.tmp = Path(self.dir.name)
        gh = self.tmp / "gh"
        gh.write_text(GH, encoding="utf-8")
        gh.chmod(0o755)

    def run_report(self, week_result, mutants_result, reports=None, issues=None, **more):
        runner_temp = self.tmp / "runner"
        if runner_temp.exists():
            shutil.rmtree(runner_temp)
        runner_temp.mkdir()
        if reports:
            for name, content in reports.items():
                # As download-artifact lays them out: a folder each, but none for a lone artifact.
                folder = runner_temp / "reports" / (name if len(reports) > 1 else "")
                path = folder / "mutants-report.md"
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content, encoding="utf-8")
        if issues is None:
            issues = [{"number": 42, "title": ISSUE_TITLE, "author": BOT}]
        issues_file = self.tmp / "issues.json"
        issues_file.write_text(json.dumps(issues), encoding="utf-8")
        calls = self.tmp / "calls"
        calls.unlink(missing_ok=True)
        body_out = self.tmp / "posted-body.md"
        body_out.unlink(missing_ok=True)
        env = {
            "PATH": f"{self.tmp}:{os.environ['PATH']}",
            "GITHUB_REPOSITORY": "someone/project",
            "GITHUB_SHA": self.SHA,
            "RUN_URL": self.RUN_URL,
            "WEEK_RESULT": week_result,
            "MUTANTS_RESULT": mutants_result,
            "RUNNER_TEMP": str(runner_temp),
            "ISSUES": str(issues_file),
            "CALLS": str(calls),
            "BODY_OUT": str(body_out),
            **more,
        }
        done = subprocess.run(["bash", str(REPORT_SCRIPT)], capture_output=True, text=True, env=env)
        call_lines = calls.read_text(encoding="utf-8").splitlines() if calls.exists() else []
        body = body_out.read_text(encoding="utf-8") if body_out.exists() else ""
        return done, call_lines, body

    def test_mutants_week_failure_comments_which_job_failed_and_links_the_run(self):
        for week_result in ("failure", "cancelled"):
            with self.subTest(week_result=week_result):
                done, calls, body = self.run_report(week_result, "skipped")
                self.assertEqual(done.returncode, 0, done.stderr)
                self.assertEqual(calls, ["issue comment 42"])
                self.assertIn(f"## Mutation testing at {self.SHA}: {week_result}", body)
                self.assertIn("`mutants-week`", body)
                self.assertIn(f"**{week_result}**", body)
                self.assertIn("`mutants` was skipped", body)
                self.assertIn(f"Run: {self.RUN_URL}", body)
                self.assertNotIn("No shard uploaded a report.", body)

        done, calls, body = self.run_report("failure", "skipped", issues=[])
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(calls, ["issue create --repo"])
        self.assertIn("`mutants-week`", body)
        self.assertIn(f"Run: {self.RUN_URL}", body)

        done, calls, body = self.run_report("failure", "failure")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(calls, ["issue comment 42"])
        self.assertIn(f"## Mutation testing at {self.SHA}: failure", body)
        self.assertIn("`mutants-week` job ended with **failure**", body)
        self.assertIn("`mutants` ended with **failure**", body)
        self.assertIn(f"Run: {self.RUN_URL}", body)

    def test_mutants_failure_comments_which_job_failed_with_partial_reports(self):
        shard = "\n### muster-core: shard 0 of 1 (mutants survived)\n"
        for mutants_result in ("failure", "cancelled"):
            with self.subTest(mutants_result=mutants_result):
                done, calls, body = self.run_report(
                    "success", mutants_result, reports={"mutants-core": shard},
                )
                self.assertEqual(done.returncode, 0, done.stderr)
                self.assertEqual(calls, ["issue comment 42"])
                self.assertIn(f"## Mutation testing at {self.SHA}: {mutants_result}", body)
                self.assertIn(f"`mutants` job ended with **{mutants_result}**", body)
                self.assertIn(f"Run: {self.RUN_URL}", body)
                self.assertIn(shard, body)
                self.assertNotIn("No shard uploaded a report.", body)

    def test_mutants_failure_without_reports_still_comments(self):
        done, calls, body = self.run_report("success", "failure")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(calls, ["issue comment 42"])
        self.assertIn(f"## Mutation testing at {self.SHA}: failure", body)
        self.assertIn("`mutants` job ended with **failure**", body)
        self.assertIn(f"Run: {self.RUN_URL}", body)
        self.assertIn("No shard uploaded a report.", body)

    def test_successful_run_posts_shard_reports_and_caps_comment_size(self):
        reports = {
            "mutants-core": "\n### muster-core: shard 0 of 1 (every mutant tested was caught)\n",
            "mutants-store-0": "\n### muster-store: shard 0 of 80 (mutants survived)\n",
        }
        done, calls, body = self.run_report("success", "success", reports=reports)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(calls, ["issue comment 42"])
        self.assertIn(f"## Mutation testing at {self.SHA}: success", body)
        self.assertNotIn("job ended with", body)
        self.assertIn(f"Run: {self.RUN_URL}", body)
        self.assertIn("muster-core: shard 0 of 1", body)
        self.assertIn("muster-store: shard 0 of 80", body)

        big = {"mutants-core": "\n### muster-core\n", "mutants-store-0": "x" * 60000}
        done, calls, body = self.run_report("success", "success", reports=big)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("muster-core", body)
        self.assertIn("(more in the run: this comment is full)", body)
        self.assertLess(len(body), 65536)

    def test_the_comment_is_full_at_60000_bytes_and_says_so_once(self):
        head = len(self.run_report("success", "success", reports={"a": "", "b": ""})[2])
        for size, full in ((60000, False), (60001, True)):
            with self.subTest(size=size):
                first = "x" * (size - head - 1)
                reports = {"a": first, "b": "y", "c": "" if size == 60000 else "z" * 60000}
                done, _, body = self.run_report("success", "success", reports=reports)
                self.assertEqual(done.returncode, 0, done.stderr)
                self.assertIn(first, body)
                self.assertEqual(body.endswith("y"), not full)
                self.assertEqual(body.count("(more in the run: this comment is full)"), int(full))

    def test_mutants_skipped_after_week_succeeded_is_reported(self):
        done, calls, body = self.run_report("success", "skipped")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(calls, ["issue comment 42"])
        self.assertIn(f"## Mutation testing at {self.SHA}: skipped", body)
        self.assertIn("`mutants` job was **skipped**", body)
        self.assertIn(f"Run: {self.RUN_URL}", body)

    def test_missing_required_env_fails_without_commenting(self):
        for env in ({"WEEK_RESULT": ""}, {"MUTANTS_RESULT": ""}, {"RUN_URL": ""}):
            with self.subTest(env=env):
                done, calls, _ = self.run_report("success", "success", **env)
                self.assertNotEqual(done.returncode, 0)
                self.assertEqual(calls, [])

    def test_workflow_runs_mutants_report_when_mutants_week_fails(self):
        jobs = dict(re.findall(
            r"^  ([a-z-]+):\n((?:(?:    .*)?\n)+)", NIGHTLY.split("\njobs:\n")[1], re.M,
        ))
        week_if = re.search(r"^    if: (.+)$", jobs["mutants-week"], re.M)[1]
        self.assertEqual(week_if, "github.event.schedule == '30 2 * * 0' || inputs.run == 'weekly'")
        report = jobs["mutants-report"]
        self.assertIn(
            "    permissions:\n      contents: read\n      issues: write\n    steps:\n", report,
        )
        self.assertIn("    needs: [mutants-week, mutants]\n", report)
        self.assertIn(
            f"    if: always() && github.ref == 'refs/heads/main' && ({week_if})\n",
            report,
        )
        self.assertIn("        if: needs.mutants.result != 'skipped'\n", report)
        self.assertIn("          WEEK_RESULT: ${{ needs.mutants-week.result }}\n", report)
        self.assertIn("          MUTANTS_RESULT: ${{ needs.mutants.result }}\n", report)
        self.assertIn("        run: .github/scripts/mutants-report.sh\n", report)


if __name__ == "__main__":
    unittest.main()
