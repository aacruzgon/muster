"""Tests of tools/merge-pr against stand-ins for `muster` and `gh`: what it asks before it merges,
what it refuses, and what it records.

Run: python3 -I -B -m unittest discover -s tools -p 'test_merge_pr.py' (CI runs every tools/test_*.py).
"""
import contextlib
import importlib.machinery
import importlib.util
import io
import json
import os
import subprocess
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
_loader = importlib.machinery.SourceFileLoader("merge_pr", os.path.join(HERE, "merge-pr"))
_spec = importlib.util.spec_from_loader("merge_pr", _loader)
mp = importlib.util.module_from_spec(_spec)
_loader.exec_module(mp)

HEAD, OTHER, MERGE = "1" * 40, "2" * 40, "3" * 40


class World:
    """One task, its run and its pull request, answering the calls merge-pr makes."""

    def __init__(self, gate=(0, ""), state="OPEN", pr_head=HEAD, procedure=True, merge=(0, True),
                 record=(0, ""), issue=("CLOSED",), step="merge"):
        self.gate, self.state, self.pr_head = gate, state, pr_head
        self.merge, self.record, self.calls = merge, record, []
        self.issue = list(issue)  # what GitHub says of it, look after look; the last one stays
        self.task = {"id": "muster-9"}
        if procedure:
            self.task["procedure"] = {
                "step": step, "head": HEAD, "start": {"issue": 303},
                "evidence": {"build": {"fields": {"pr": 17, "head": HEAD, "branch": "agent/x"}}}}

    def __call__(self, argv, **kw):
        self.calls.append(argv)
        words = [w for w in argv if w != "--json"]
        code, out, err = 0, "", ""
        if words[0] != "gh" and "show" in words:
            out = json.dumps({"task": self.task, "links": []})
        elif "gate" in words:
            code, err = self.gate
        elif words[:3] == ["gh", "pr", "view"]:
            merged = {"oid": MERGE} if self.state == "MERGED" else None
            out = json.dumps({"state": self.state, "headRefOid": self.pr_head,
                              "mergeCommit": merged})
        elif words[:3] == ["gh", "pr", "merge"]:
            code, landed = self.merge
            err = "" if code == 0 else "gh: timed out"
            self.state = "MERGED" if landed else self.state
        elif "step" in words:
            code, err = self.record
            if code == 0:  # the run moves on, as musterd moves it
                self.task["procedure"]["step"] = "issue"
        elif words[:3] == ["gh", "issue", "view"]:
            out = json.dumps({"state": self.issue.pop(0) if self.issue[1:] else self.issue[0]})
        else:
            raise AssertionError(argv)
        return subprocess.CompletedProcess(argv, code, out, err)

    def made(self, *words):
        """The calls that hold WORDS in a row."""
        n = len(words)
        return [c for c in self.calls
                if any(tuple(c[i:i + n]) == words for i in range(len(c) - n + 1))]


class MergePr(unittest.TestCase):
    def setUp(self):
        self.slept = []

    def merge(self, world, *args):
        """(exit code, stdout, stderr) of merge-pr on muster-9."""
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(mp.subprocess, "run", world), \
                mock.patch.object(mp.sys, "argv", ["merge-pr", "muster-9", *args]), \
                mock.patch.object(mp.time, "sleep", self.slept.append), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = mp.main()
        return code, out.getvalue(), err.getvalue()

    def test_asks_the_gate_merges_the_audited_head_and_records_it(self):
        w = World()
        code, out, err = self.merge(w, "--agent", "orch")
        self.assertEqual((code, err), (0, ""))
        gate, merged, step = (w.made("procedure", "gate"), w.made("gh", "pr", "merge"),
                              w.made("step", "pass"))
        self.assertEqual(gate, [["muster", "--agent", "orch", "procedure", "gate", "muster-9",
                                 "merge"]])
        self.assertEqual(merged, [["gh", "pr", "merge", "17", "--merge", "--match-head-commit",
                                   HEAD]])
        self.assertEqual(step, [["muster", "--agent", "orch", "step", "pass", "muster-9", "merge",
                                 "--evidence", "merge=" + MERGE, "--evidence", "head=" + HEAD],
                                ["muster", "--agent", "orch", "step", "pass", "muster-9", "issue",
                                 "--evidence", "issue_closed=303"]])
        looked = w.made("gh", "issue", "view")
        self.assertEqual(looked, [["gh", "issue", "view", "303", "--json", "state"]])
        order = [w.calls.index(c) for c in (gate[0], merged[0], step[0], looked[0], step[1])]
        self.assertEqual(order, sorted(order))
        self.assertIn("muster-9 is done", out)
        self.assertFalse(w.made("gh", "issue", "close"))

    def test_an_issue_github_closes_a_moment_later_is_recorded(self):
        w = World(issue=("OPEN", "OPEN", "CLOSED"))
        self.assertEqual(self.merge(w)[0], 0)
        self.assertEqual(self.slept, [mp.ISSUE_PAUSE] * 2)
        self.assertTrue(w.made("issue", "--evidence", "issue_closed=303"))

    def test_an_issue_left_open_is_never_recorded_closed_until_it_is(self):
        w = World(issue=("OPEN",))
        code, _, err = self.merge(w)
        self.assertEqual(code, 1)
        self.assertIn("gh issue close 303", err)
        self.assertEqual(len(w.made("step", "pass")), 1)  # the merge alone
        # Closed since, and run again: the run is at `issue`, so nothing is merged again.
        w.issue, w.calls = ["CLOSED"], []
        self.assertEqual(self.merge(w)[0], 0)
        self.assertTrue(w.made("procedure", "gate", "muster-9", "issue"))
        self.assertFalse(w.made("gh", "pr", "merge"))
        self.assertEqual([c[-1] for c in w.made("step", "pass")], ["issue_closed=303"])

    def test_a_run_at_issue_whose_pull_request_isnt_merged_records_nothing(self):
        for state in ("OPEN", "CLOSED"):
            w = World(step="issue", state=state)
            code, _, err = self.merge(w)
            self.assertEqual(code, 1)
            self.assertIn("a person should look", err)
            self.assertFalse(w.made("gh", "pr", "merge") or w.made("step", "pass"), state)

    def test_a_gate_that_refuses_merges_nothing_and_says_why(self):
        for gate in ((1, "muster-9 can't pass `merge` now: the run is at audit, not merge"),
                     (1, "error: unrecognized subcommand 'procedure'"), (6, "no answer")):
            w = World(gate=gate)
            code, _, err = self.merge(w)
            self.assertEqual(code, 1)
            self.assertIn(gate[1], err)
            self.assertFalse(w.made("gh", "pr", "merge") or w.made("step", "pass"), gate)

    def test_a_task_with_no_run_is_left_to_the_merge_rule(self):
        w = World(procedure=False)
        code, _, err = self.merge(w)
        self.assertEqual(code, 1)
        self.assertIn("follows no procedure", err)
        self.assertEqual(len(w.calls), 1)

    def test_a_head_the_run_never_saw_isnt_merged_or_recorded(self):
        for state in ("OPEN", "MERGED"):
            w = World(pr_head=OTHER, state=state)
            code, _, err = self.merge(w)
            self.assertEqual(code, 1)
            self.assertIn("muster step head muster-9 --head " + OTHER, err)
            self.assertFalse(w.made("gh", "pr", "merge") or w.made("step", "pass"), state)

    def test_a_closed_pull_request_isnt_merged(self):
        w = World(state="CLOSED")
        self.assertEqual(self.merge(w)[0], 1)
        self.assertFalse(w.made("gh", "pr", "merge") or w.made("step", "pass"))

    def test_a_merge_github_refuses_records_nothing(self):
        w = World(merge=(1, False))
        code, _, err = self.merge(w)
        self.assertEqual(code, 1)
        self.assertIn("timed out", err)
        self.assertFalse(w.made("step", "pass"))

    def test_a_merge_that_landed_though_gh_failed_is_recorded(self):
        w = World(merge=(1, True))
        self.assertEqual(self.merge(w)[0], 0)
        self.assertEqual(len(w.made("step", "pass")), 2)

    def test_run_again_after_a_lost_record_only_records(self):
        w = World(record=(6, "no answer"))
        code, _, err = self.merge(w)
        self.assertEqual(code, 1)
        self.assertIn("is merged as " + MERGE, err)
        w.record, w.calls = (0, ""), []
        self.assertEqual(self.merge(w)[0], 0)
        self.assertFalse(w.made("gh", "pr", "merge"))
        self.assertEqual(len(w.made("step", "pass")), 2)

    def test_a_dry_run_merges_and_records_nothing(self):
        for state, step in (("OPEN", "merge"), ("MERGED", "merge"), ("MERGED", "issue")):
            w = World(state=state, step=step)
            code, out, _ = self.merge(w, "--dry-run")
            self.assertEqual(code, 0)
            self.assertIn("would", out)
            self.assertTrue(w.made("procedure", "gate"))
            self.assertFalse(w.made("gh", "pr", "merge") or w.made("step", "pass"), state)


if __name__ == "__main__":
    unittest.main()
