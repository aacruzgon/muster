"""Tests for report-issue.sh: which open issue a scheduled check's report goes to. `gh` is a stand-in
that answers `issue list` from a file, through `jq` as gh's own --jq does, and records the rest."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "report-issue.sh"
TITLE = "Nightly: cargo deny fails on main"
BOT = {"is_bot": True, "login": "app/github-actions"}

GH = f"""#!{sys.executable} -I
import json, os, subprocess, sys
args = sys.argv[1:]
if args[:2] == ["issue", "list"]:
    fields = args[args.index("--json") + 1].split(",")
    with open(os.environ["ISSUES"]) as f:
        rows = [{{field: issue[field] for field in fields}} for issue in json.load(f)]
    jq = ["jq", "-r", args[args.index("--jq") + 1]]
    sys.exit(subprocess.run(jq, input=json.dumps(rows), text=True).returncode)
with open(os.environ["CALLS"], "a") as calls:
    print(*args[:3], file=calls)
"""


class ReportIssue(unittest.TestCase):
    def setUp(self):
        if not shutil.which("jq"):
            self.assertNotEqual(os.environ.get("CI"), "true", "CI needs jq")
            self.skipTest("needs jq")

    def report(self, action, issues):
        with tempfile.TemporaryDirectory() as folder:
            tmp = Path(folder)
            gh = tmp / "gh"
            gh.write_text(GH, encoding="utf-8")
            gh.chmod(0o755)
            (tmp / "issues.json").write_text(json.dumps(issues), encoding="utf-8")
            (tmp / "body.md").write_text("body\n", encoding="utf-8")
            calls = tmp / "calls"
            done = subprocess.run(
                ["bash", str(SCRIPT), action, TITLE, str(tmp / "body.md")],
                capture_output=True, text=True,
                env={"PATH": f"{tmp}:{os.environ['PATH']}", "GITHUB_REPOSITORY": "someone/project",
                     "ISSUES": str(tmp / "issues.json"), "CALLS": str(calls)},
            )
            self.assertEqual(done.returncode, 0, done.stderr)
            return calls.read_text(encoding="utf-8").splitlines() if calls.exists() else []

    def test_the_workflows_oldest_issue_with_the_title_is_commented_on_and_closed(self):
        issues = [{"number": 9, "title": TITLE, "author": BOT},
                  {"number": 7, "title": TITLE, "author": BOT},
                  {"number": 3, "title": TITLE + " again", "author": BOT}]
        self.assertEqual(self.report("open", issues), ["issue comment 7"])
        self.assertEqual(self.report("close", issues), ["issue comment 7", "issue close 7"])

    def test_an_issue_someone_else_opened_with_the_title_is_left_alone(self):
        """Anyone can open an issue on a public repository."""
        for author in ({"is_bot": False, "login": "someone"},
                       {"is_bot": False, "login": "app/github-actions"},
                       {"is_bot": True, "login": "app/another"}):
            with self.subTest(author=author):
                issues = [{"number": 1, "title": TITLE, "author": author}]
                self.assertEqual(self.report("close", issues), [])
                self.assertEqual(self.report("open", issues), ["issue create --repo"])
                issues.append({"number": 5, "title": TITLE, "author": BOT})
                self.assertEqual(self.report("close", issues), ["issue comment 5", "issue close 5"])


if __name__ == "__main__":
    unittest.main()
