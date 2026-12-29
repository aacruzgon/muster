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
                 record=(0, ""), issue=None, step="merge"):
        self.gate, self.state, self.pr_head = gate, state, pr_head
        self.merge, self.record, self.calls = merge, record, []
        self.lost = False  # a record that failed was taken all the same, and its answer lost
        self.detached = False  # somebody detaches the run as a record is taken
        # A run of the procedure's earlier version has an `issue` step after the merge. ISSUE says
        # what GitHub answers about that run's issue, look after look; the last one stays.
        old = issue is not None or step == "issue"
        self.issue = list(issue or ("CLOSED",))
        self.task = {"id": "muster-9"}
        if procedure:
            self.task["procedure"] = {
                "step": step, "head": HEAD, "start": {"issue": 303} if old else {},
                "authors": ["pc:builder", "mac:aud-1"],
                "evidence": {"build": {"fields": {"pr": 17, "head": HEAD, "branch": "agent/x"}}}}

    def __call__(self, argv, **kw):
        self.calls.append(argv)
        words = [w for w in argv if w != "--json"]
        code, out, err = 0, "", ""
        if words[0] != "gh" and "show" in words:
            out = json.dumps({"task": self.task, "links": []})
        elif "gate" in words:
            code, err = self.gate
            name = words[2] if words[1] == "--agent" else os.environ.get("MUSTER_AGENT", "human")
            if code == 0 and "mac:" + name in self.task["procedure"]["authors"]:
                code, err = 1, "an author can't give this verdict"  # as musterd says it
            elif code == 0 and words[-1] != self.task["procedure"]["step"]:
                code, err = 1, "the run is at %s" % self.task["procedure"]["step"]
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
            if code == 0 or self.lost:  # the run moves on, as musterd moves it
                run = self.task["procedure"]
                if run["step"] == "merge" and run["start"]:
                    run["step"] = "issue"
                else:
                    run["ended"] = "done"
                if self.detached:
                    run["ended"] = "detached"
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

    def merge(self, world, *args, **env):
        """(exit code, stdout, stderr) of merge-pr on muster-9, with ENV beside a bare one."""
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.dict(os.environ, env, clear=True), \
                mock.patch.object(mp.subprocess, "run", world), \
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
                                 "--evidence", "merge=" + MERGE, "--evidence", "head=" + HEAD]])
        order = [w.calls.index(c) for c in (gate[0], merged[0], step[0])]
        self.assertEqual(order, sorted(order))
        self.assertIn("muster-9 is done", out)
        self.assertFalse(w.made("gh", "issue"))

    def test_an_old_runs_closed_issue_is_recorded_after_the_merge(self):
        w = World(issue=("CLOSED",))
        code, out, err = self.merge(w)
        self.assertEqual((code, err), (0, ""))
        step = w.made("step", "pass")
        self.assertEqual([c[-1] for c in step], ["head=" + HEAD, "issue_closed=303"])
        looked = w.made("gh", "issue", "view")
        self.assertEqual(looked, [["gh", "issue", "view", "303", "--json", "state"]])
        order = [w.calls.index(c) for c in (step[0], looked[0], step[1])]
        self.assertEqual(order, sorted(order))
        self.assertIn("muster-9 is done", out)
        self.assertFalse(w.made("gh", "issue", "close"))

    def test_a_merge_recorded_as_a_breach_isnt_called_done(self):
        w = World()

        def breaches(argv, **kw):
            p = w(argv, **kw)
            if "step" in argv:
                w.task["procedure"]["ended"] = "breached"
            return p

        with mock.patch.dict(os.environ, {}, clear=True), \
                mock.patch.object(mp.subprocess, "run", breaches):
            with self.assertRaises(mp.Refused) as e:
                with contextlib.redirect_stdout(io.StringIO()):
                    mp.merge("muster-9", ["muster"])
        self.assertIn("is breached", str(e.exception))

    def test_an_old_run_detached_once_its_merge_is_recorded_has_no_issue_recorded(self):
        w = World(issue=("CLOSED",))
        w.detached = True
        code, _, err = self.merge(w)
        self.assertEqual(code, 1)
        self.assertIn("run is detached", err)
        self.assertEqual(len(w.made("step", "pass")), 1)
        self.assertFalse(w.made("gh", "issue", "view"))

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

    def test_a_worker_never_merges(self):
        for var in ("MUSTER_LAUNCHER", "REX_AGENT_RUN", "MUSTER_TASK"):
            w = World()
            code, _, err = self.merge(w, "--agent", "orch", **{var: "x"})
            self.assertEqual(code, 1, var)
            self.assertIn("a worker never merges", err)
            self.assertEqual(w.calls, [], var)

    def test_an_author_never_merges(self):
        for args, env in ((["--agent", "aud-1"], {}), ([], {"MUSTER_AGENT": "aud-1"})):
            w = World()
            code, _, err = self.merge(w, *args, **env)
            self.assertEqual(code, 1, args)
            self.assertIn("not merged: an author can't", err)
            self.assertFalse(w.made("gh", "pr", "merge") or w.made("step", "pass"), args)

    def test_an_authors_namesake_on_another_machine_merges(self):
        w = World()  # run on the Mac; `pc:builder` is the author
        self.assertEqual(self.merge(w, "--agent", "builder")[0], 0)
        self.assertEqual(self.merge(World(), MUSTER_AGENT="orch")[0], 0)

    def test_a_merges_record_taken_whose_answer_was_lost_is_done(self):
        w = World(record=(6, "no answer"))
        w.lost = True
        self.assertEqual(self.merge(w)[0], 1)
        w.calls = []
        code, out, _ = self.merge(w)
        self.assertEqual(code, 0)
        self.assertIn("run is done", out)
        self.assertEqual(len(w.calls), 1)

    def test_an_old_runs_record_taken_whose_answer_was_lost_is_finished_by_running_it_again(self):
        w = World(record=(6, "no answer"), issue=("CLOSED",))
        w.lost = True
        # The merge's record, then the issue's: each stops the script, and each was taken.
        for step, left in (("merge", "issue"), ("issue", None)):
            code, _, err = self.merge(w)
            self.assertEqual(code, 1)
            self.assertNotIn("not merged", err)
            self.assertEqual([c[c.index("muster-9") + 1] for c in w.made("step", "pass")], [step])
            self.assertEqual(w.task["procedure"].get("ended"), None if left else "done")
            w.calls = []
        code, out, _ = self.merge(w)
        self.assertEqual(code, 0)
        self.assertIn("run is done", out)
        self.assertEqual(len(w.calls), 1)

    def test_a_run_that_ended_any_other_way_is_refused(self):
        w = World(gate=(1, "the run has ended"))
        w.task["procedure"]["ended"] = "breached"
        self.assertEqual(self.merge(w)[0], 1)
        self.assertFalse(w.made("gh", "pr", "merge") or w.made("step", "pass"))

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
        self.assertEqual(len(w.made("step", "pass")), 1)

    def test_run_again_after_a_lost_record_only_records(self):
        w = World(record=(6, "no answer"))
        code, _, err = self.merge(w)
        self.assertEqual(code, 1)
        self.assertIn("is merged as " + MERGE, err)
        w.record, w.calls = (0, ""), []
        self.assertEqual(self.merge(w)[0], 0)
        self.assertFalse(w.made("gh", "pr", "merge"))
        self.assertEqual(len(w.made("step", "pass")), 1)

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
