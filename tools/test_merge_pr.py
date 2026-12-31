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
        self.others = {}  # the tasks --also-closes may name, as `muster show` answers them
        self.fail = {}  # (verb, id): the answers its next calls get, one each, instead of musterd's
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
        cmd = words[3:] if words[1:2] == ["--agent"] else words[1:]
        if words[0] == "muster" and (cmd[0] in ("link", "close") or cmd[:2] == ["procedure",
                                                                              "detach"]):
            return self.change(argv, cmd)
        if words[0] == "muster" and cmd[0] == "show" and cmd[1] != "muster-9":
            if self.fail.get(("show", cmd[1])):
                return subprocess.CompletedProcess(argv, *self.fail["show", cmd[1]].pop(0))
            if cmd[1] not in self.others:
                return subprocess.CompletedProcess(argv, 2, "", "error: no task %s" % cmd[1])
            return subprocess.CompletedProcess(argv, 0, json.dumps(self.others[cmd[1]]), "")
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
                fields = [argv[n + 1] for n, w in enumerate(argv) if w == "--evidence"]
                run["evidence"][words[words.index("pass") + 2]] = {
                    "fields": dict(f.split("=", 1) for f in fields)}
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

    def other(self, i, links=(), **fields):
        """Adds a task --also-closes may name: open, held by nobody, unless FIELDS say otherwise."""
        self.others[i] = {"task": dict({"id": i, "kind": "task", "status": "open"}, **fields),
                          "links": [dict(zip(("from", "kind", "to"), l)) for l in links]}
        return self.others[i]["task"]

    def change(self, argv, cmd):
        """A link, a detach or a close of another task, as musterd takes it, or the failure that
        `fail` holds for it."""
        verb = "detach" if cmd[0] == "procedure" else cmd[0]
        i = cmd[2] if verb == "detach" else cmd[1]
        failures = self.fail.get((verb, i))
        if failures:
            return subprocess.CompletedProcess(argv, *failures.pop(0))
        t = self.others[i]["task"]
        if verb == "link":
            self.others[i]["links"].append({"from": i, "kind": cmd[2], "to": cmd[3]})
        elif verb == "detach":
            t["procedure"]["ended"] = "detached"
            audit = self.others.get(t["procedure"].get("awaits"), {}).get("task")
            if audit and audit["status"] == "open":  # void, and held by nobody
                audit.update(status="closed", outcome="superseded")
        elif t.get("procedure") and not t["procedure"].get("ended"):  # as musterd refuses it
            return subprocess.CompletedProcess(argv, 1, "", "the run is at %s"
                                               % t["procedure"]["step"])
        elif t["status"] == "closed":
            return subprocess.CompletedProcess(argv, 1, "", "%s is closed" % i)
        else:
            t.update(status="closed", outcome=cmd[cmd.index("--outcome") + 1])
            t.pop("claim", None)
        return subprocess.CompletedProcess(argv, 0, json.dumps(t), "")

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


REPORT = "Finished by PR #17, merged as %s, for muster-9" % MERGE
LIVE_RUN = {"step": "audit", "round": 1, "evidence": {"build": {"fields": {"pr": 40}}}}
SERVES = {"task": "muster-7", "step": "audit", "round": 1}


class Stopped(BaseException):
    """The script, stopped where it stood."""


class AlsoCloses(unittest.TestCase):
    """--also-closes, row by row of docs/duplicate-tasks.md's "Closing other tasks at the merge"."""

    setUp = MergePr.setUp
    merge = MergePr.merge

    def changed(self, w):
        """The links, detaches and closes merge-pr asked for."""
        return w.made("link") + w.made("procedure", "detach") + w.made("close")

    def test_a_task_nobody_holds_is_linked_and_closed_as_done_after_the_merge(self):
        for status in ("open", "blocked"):
            w = World()
            w.other("muster-12", status=status)
            code, out, err = self.merge(w, "--agent", "orch", "--also-closes", "muster-12")
            self.assertEqual((code, err), (0, ""), status)
            read, gate = w.made("show", "muster-12"), w.made("procedure", "gate")
            merged, step = w.made("gh", "pr", "merge"), w.made("step", "pass")
            link, close = w.made("link"), w.made("close")
            self.assertEqual(link, [["muster", "--agent", "orch", "link", "muster-12", "relates_to",
                                     "muster-9"]])
            self.assertEqual(close, [["muster", "--agent", "orch", "close", "muster-12", "--force",
                                      "--outcome", "done", "--report", REPORT]])
            order = [w.calls.index(c[0]) for c in (read, gate, merged, step, link, close)]
            self.assertEqual(order, sorted(order), status)
            self.assertEqual(w.others["muster-12"]["task"]["outcome"], "done")
            self.assertIn("closed muster-12 as done, finished by #17 for muster-9", out)
            self.assertFalse(w.made("procedure", "detach"))

    def test_a_task_a_worker_holds_is_closed_and_the_holder_named(self):
        w = World()
        w.other("muster-12", status="in_progress", claim={"agent": "mac:w-1", "epoch": 2})
        code, out, err = self.merge(w, "--also-closes", "muster-12")
        self.assertEqual((code, err), (0, ""))
        self.assertEqual(len(w.made("close", "muster-12", "--force")), 1)
        self.assertIn("mac:w-1 held it, and is sent taken_back", out)
        self.assertEqual(w.others["muster-12"]["task"]["status"], "closed")

    def test_a_task_with_a_live_run_has_it_detached_first_and_its_pull_request_left_open(self):
        w = World()
        w.other("muster-12", procedure=dict(LIVE_RUN))
        code, out, err = self.merge(w, "--also-closes", "muster-12")
        self.assertEqual((code, err), (0, ""))
        detach, close = w.made("procedure", "detach"), w.made("close")
        self.assertEqual(detach, [["muster", "procedure", "detach", "muster-12", "--reason",
                                   REPORT]])
        self.assertLess(w.calls.index(detach[0]), w.calls.index(close[0]))
        self.assertIn("its pull request #40 stays open on GitHub", out)
        self.assertEqual([c for c in w.calls if c[0] == "gh" and "40" in c], [])
        self.assertEqual(w.others["muster-12"]["task"]["outcome"], "done")

    def test_a_task_that_serves_a_live_run_is_closed_and_the_retry_printed(self):
        for round_, waits in ((1, True), (2, False)):
            w = World()
            w.other("muster-7", procedure=dict(LIVE_RUN, round=round_))
            w.other("muster-13", labels=["audit"],
                    serves={"task": "muster-7", "step": "audit", "round": 1})
            code, out, err = self.merge(w, "--also-closes", "muster-13")
            self.assertEqual((code, err), (0, ""))
            self.assertEqual(w.others["muster-13"]["task"]["outcome"], "done")
            self.assertEqual("muster step retry muster-7 audit" in out, waits, round_)
            self.assertFalse(w.made("procedure", "detach") or w.made("close", "muster-7"))

    def test_a_task_in_another_project_is_closed_the_same_way(self):
        w = World()
        w.other("web-3")
        code, out, err = self.merge(w, "--also-closes", "web-3")
        self.assertEqual((code, err), (0, ""))
        self.assertTrue(w.made("link", "web-3", "relates_to", "muster-9"))
        self.assertEqual(w.made("close")[0][-1], REPORT)
        self.assertIn("it is in another project, web", out)

    def test_a_task_already_closed_is_left_as_it_is(self):
        w = World()
        w.other("muster-12", status="closed", outcome="wontfix")
        code, out, err = self.merge(w, "--also-closes", "muster-12")
        self.assertEqual((code, err), (0, ""))
        self.assertEqual(self.changed(w), [])
        self.assertIn("muster-12 is already closed (wontfix): left as it is", out)

    def test_two_tasks_linked_already_are_not_linked_again(self):
        for link in (("muster-9", "blocks", "muster-12"), ("muster-12", "relates_to", "muster-9")):
            w = World()
            w.other("muster-12", links=[link])
            self.assertEqual(self.merge(w, "--also-closes", "muster-12")[0], 0)
            self.assertEqual(w.made("link"), [], link)
            self.assertEqual(len(w.made("close")), 1)

    def test_a_missing_task_the_task_itself_or_an_epic_stops_everything_before_the_merge(self):
        for named, why in (("muster-404", "muster-404, which doesn't exist"),
                           ("muster-9", "names muster-9 itself"),
                           ("muster-20", "muster-20 is an epic")):
            w = World()
            w.other("muster-12")
            w.other("muster-20", kind="epic")
            code, _, err = self.merge(w, "--also-closes", "muster-12," + named)
            self.assertEqual(code, 1, named)
            self.assertIn("nothing done: ", err)
            self.assertNotIn("not merged", err)  # it may be, on a second run
            self.assertIn(why, err)
            self.assertFalse(w.made("procedure", "gate") or w.made("gh", "pr", "merge")
                             or w.made("step", "pass") or self.changed(w), named)

    def test_a_comma_list_and_repeats_close_each_task_once_in_order(self):
        w = World()
        for i in ("muster-12", "muster-13", "muster-14"):
            w.other(i)
        code, _, err = self.merge(w, "--also-closes", "muster-12,muster-13",
                                  "--also-closes", "muster-12", "--also-closes", "muster-14")
        self.assertEqual((code, err), (0, ""))
        self.assertEqual([c[c.index("close") + 1] for c in w.made("close")],
                         ["muster-12", "muster-13", "muster-14"])

    def test_a_run_that_doesnt_end_as_done_closes_nothing_else(self):
        w = World(gate=(1, "the run is at audit"))
        w.other("muster-12")
        self.assertEqual(self.merge(w, "--also-closes", "muster-12")[0], 1)
        self.assertEqual(self.changed(w), [])

        w = World()
        w.other("muster-12")

        def breaches(argv, **kw):
            p = w(argv, **kw)
            if "step" in argv:
                w.task["procedure"]["ended"] = "breached"
            return p

        with mock.patch.dict(os.environ, {}, clear=True), \
                mock.patch.object(mp.subprocess, "run", breaches):
            with self.assertRaises(mp.Refused):
                with contextlib.redirect_stdout(io.StringIO()):
                    mp.merge("muster-9", ["muster"], also=["muster-12"])
        self.assertEqual(self.changed(w), [])

    def test_a_failed_close_leaves_the_others_and_a_second_run_finishes_it(self):
        w = World()
        w.other("muster-12")
        w.other("muster-13")
        w.fail[("close", "muster-12")] = [(6, "", "no answer")]
        code, out, err = self.merge(w, "--also-closes", "muster-12,muster-13")
        self.assertEqual(code, 1)
        self.assertIn("#17 is merged and recorded on muster-9", err)
        self.assertIn("muster-12 (its close failed: no answer)", err)
        self.assertIn("Run the same command again", err)
        self.assertNotIn("muster-13 (", err)
        self.assertEqual(w.others["muster-12"]["task"]["status"], "open")
        self.assertEqual(w.others["muster-13"]["task"]["outcome"], "done")
        # Again: the run is done, so nothing is merged or recorded, and only muster-12 is left.
        w.calls = []
        code, out, err = self.merge(w, "--also-closes", "muster-12,muster-13")
        self.assertEqual((code, err), (0, ""))
        self.assertFalse(w.made("gh", "pr", "merge") or w.made("step", "pass"))
        self.assertEqual(w.made("link"), [])  # linked by the first run
        self.assertEqual(w.made("close"), [["muster", "close", "muster-12", "--force", "--outcome",
                                            "done", "--report", REPORT]])
        self.assertIn("muster-13 is already closed (done)", out)
        self.assertEqual(w.others["muster-12"]["task"]["outcome"], "done")

    def test_a_close_that_fails_after_its_detach_isnt_detached_again(self):
        w = World()
        w.other("muster-12", procedure=dict(LIVE_RUN))
        w.fail[("close", "muster-12")] = [(1, "", "conflict")]
        code, _, err = self.merge(w, "--also-closes", "muster-12")
        self.assertEqual(code, 1)
        self.assertIn("muster-12 (its close failed: conflict)", err)
        self.assertEqual(len(w.made("procedure", "detach")), 1)
        w.calls = []
        self.assertEqual(self.merge(w, "--also-closes", "muster-12")[0], 0)
        self.assertFalse(w.made("procedure", "detach") or w.made("link"))
        self.assertEqual(w.others["muster-12"]["task"]["outcome"], "done")

    def test_a_failed_link_leaves_its_task_open_until_a_second_run(self):
        w = World()
        w.other("muster-12", procedure=dict(LIVE_RUN))
        w.fail[("link", "muster-12")] = [(1, "", "no answer")]
        code, _, err = self.merge(w, "--also-closes", "muster-12")
        self.assertEqual(code, 1)
        self.assertIn("muster-12 (its link failed: no answer)", err)
        self.assertFalse(w.made("procedure", "detach") or w.made("close"))
        w.calls = []
        self.assertEqual(self.merge(w, "--also-closes", "muster-12")[0], 0)
        self.assertEqual([c[1] for c in self.changed(w)], ["link", "procedure", "close"])

    def test_a_dry_run_says_what_it_would_do_to_each_and_changes_nothing(self):
        w = World()
        w.other("muster-12", procedure=dict(LIVE_RUN), claim={"agent": "mac:w-1", "epoch": 1})
        w.other("muster-13", links=[("muster-13", "relates_to", "muster-9")])
        w.other("muster-14", status="closed", outcome="done")
        code, out, err = self.merge(w, "--dry-run", "--also-closes",
                                    "muster-12,muster-13,muster-14")
        self.assertEqual((code, err), (0, ""))
        self.assertIn("would merge #17", out)
        self.assertIn("would link it relates_to muster-9, detach its run (#40 would stay open on "
                      "GitHub), then close muster-12 as done\n  mac:w-1 held it", out)
        self.assertIn("would close muster-13 as done", out)
        self.assertIn("muster-14 is already closed (done): it would be left as it is", out)
        self.assertFalse(w.made("gh", "pr", "merge") or w.made("step", "pass") or self.changed(w))

    def test_a_retry_lost_with_a_closes_answer_or_a_stop_is_printed_by_the_next_run(self):
        for stops in (False, True):
            w = World()
            w.other("muster-7", procedure=dict(LIVE_RUN))
            w.other("muster-13", serves=SERVES)

            def cut(argv, **kw):
                p = w(argv, **kw)
                if "close" not in argv:
                    return p
                if stops:
                    raise Stopped
                return subprocess.CompletedProcess(argv, 6, "", "no answer")

            if stops:
                with self.assertRaises(Stopped):
                    self.merge(cut, "--also-closes", "muster-13")
            else:
                code, out, _ = self.merge(cut, "--also-closes", "muster-13")
                self.assertEqual((code, "step retry" in out), (1, False))
            for args in (("--dry-run",), ()):
                code, out, _ = self.merge(w, "--also-closes", "muster-13", *args)
                self.assertEqual(code, 0)
                self.assertIn("muster-13 is already closed (done)", out)
                self.assertIn("which still waits there: muster step retry muster-7 audit", out)

    def test_the_retry_is_printed_only_for_a_run_that_waits_or_cant_be_read(self):
        for run, hint in ((dict(LIVE_RUN, step="ci"), None), (dict(LIVE_RUN, ended="done"), None),
                          (None, "which may still wait there:")):
            w = World()
            if run:
                w.other("muster-7", procedure=run)
            w.other("muster-13", serves=SERVES)
            code, out, _ = self.merge(w, "--also-closes", "muster-13")
            self.assertEqual((code, "step retry" in out), (0, bool(hint)), run)
            self.assertIn(hint or "", out)

    def test_a_task_and_its_own_audit_are_both_closed_as_done_in_either_order(self):
        for named in ("muster-7,muster-13", "muster-13,muster-7"):
            w = World()
            w.other("muster-7", procedure=dict(LIVE_RUN, awaits="muster-13"))
            w.other("muster-13", serves=SERVES)
            code, out, err = self.merge(w, "--also-closes", named)
            self.assertEqual((code, err), (0, ""), named)
            self.assertEqual([w.others[i]["task"]["outcome"] for i in ("muster-7", "muster-13")],
                             ["done", "done"])
            self.assertNotIn("step retry", out)

    def test_an_audit_of_a_named_task_left_at_its_detach_still_has_its_retry_printed(self):
        hint = "muster-13 is closed, and it serves muster-7's run at `audit`"
        for verb, printed in (("link", True), ("detach", True), ("close", False)):
            w = World()
            w.other("muster-7", procedure=dict(LIVE_RUN, awaits="muster-13"))
            w.other("muster-13", serves=SERVES)
            w.fail[(verb, "muster-7")] = [(1, "", "no answer")]
            code, out, _ = self.merge(w, "--also-closes", "muster-7,muster-13")
            self.assertEqual((code, hint in out), (1, printed), verb)
        # Not of an audit that is itself left open: the same command takes it up again.
        w = World()
        w.other("muster-7", procedure=dict(LIVE_RUN))
        w.other("muster-13", serves=SERVES)
        for i in ("muster-7", "muster-13"):
            w.fail[("link", i)] = [(1, "", "no answer")]
        code, out, _ = self.merge(w, "--also-closes", "muster-7,muster-13")
        self.assertEqual((code, "step retry" in out), (1, False))

    def test_an_empty_task_id_stops_everything_before_any_call(self):
        for values in (("",), (" , ",), ("muster-12,",), (",muster-12",), ("muster-12,,muster-13",),
                       ("muster-12", "")):
            w = World()
            w.other("muster-12")
            w.other("muster-13")
            code, _, err = self.merge(w, *[a for v in values for a in ("--also-closes", v)])
            self.assertEqual(code, 1, values)
            self.assertIn("nothing done: --also-closes has an empty task id in", err)
            self.assertEqual(w.calls, [], values)

    def test_a_named_task_that_cant_be_read_stops_everything_before_the_merge(self):
        w = World()
        w.other("muster-12")
        w.fail[("show", "muster-12")] = [(6, "", "no answer")]
        code, _, err = self.merge(w, "--also-closes", "muster-12")
        self.assertEqual(code, 1)
        self.assertIn("can't read muster-12: no answer", err)
        self.assertFalse(w.made("gh", "pr", "merge") or w.made("step", "pass") or self.changed(w))

    def test_a_link_to_a_third_task_doesnt_count_as_one_to_the_task(self):
        w = World()
        w.other("muster-12", links=[("muster-12", "relates_to", "muster-3")])
        self.assertEqual(self.merge(w, "--also-closes", "muster-12")[0], 0)
        self.assertEqual(len(w.made("link", "muster-12", "relates_to", "muster-9")), 1)

    def test_a_run_with_no_merge_evidence_takes_the_commit_from_github_or_closes_nothing(self):
        for state, code in (("MERGED", 0), ("OPEN", 1)):
            w = World(state=state)
            w.task["procedure"]["ended"] = "done"
            w.other("muster-12", procedure=dict(LIVE_RUN))
            got, _, err = self.merge(w, "--agent", "orch", "--also-closes", "muster-12")
            self.assertEqual(got, code, err)
            if code:
                self.assertEqual(self.changed(w), [])
                self.assertIn("no task --also-closes names is closed yet", err)
            else:
                self.assertEqual(w.made("close")[0][-1], REPORT)
                detach = w.made("procedure", "detach")[0]
                self.assertEqual(detach[:3], ["muster", "--agent", "orch"])

    def test_the_holder_named_is_the_one_at_the_close_not_before_the_merge(self):
        claim = {"agent": "mac:w-1", "epoch": 1}
        for before, after, unreadable, named in ((None, claim, False, True),
                                                 (claim, None, False, False),
                                                 (claim, claim, True, True)):
            w = World()
            t = w.other("muster-12", **({"claim": before} if before else {}))

            def meanwhile(argv, **kw):
                p = w(argv, **kw)
                if argv[:3] == ["gh", "pr", "merge"]:
                    t.pop("claim", None)
                    if after:
                        t["claim"] = after
                    if unreadable:
                        w.fail[("show", "muster-12")] = [(6, "", "no answer")]
                return p

            code, out, err = self.merge(meanwhile, "--also-closes", "muster-12")
            self.assertEqual((code, err), (0, ""))
            self.assertEqual("mac:w-1 held it" in out, named, (before, after, unreadable))

    def test_a_worker_never_closes_others(self):
        w = World()
        w.other("muster-12")
        code, _, err = self.merge(w, "--also-closes", "muster-12", MUSTER_TASK="muster-1")
        self.assertEqual(code, 1)
        self.assertEqual(w.calls, [])


if __name__ == "__main__":
    unittest.main()
