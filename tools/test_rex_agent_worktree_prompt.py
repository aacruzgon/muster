"""worktree_prompt() and muster_labels(): what a worker's first prompt says about pushing.

Run: python3 -I -B -m unittest discover -s tools -p 'test_rex_agent*.py' (CI runs every tools/test_*.py).
"""
import importlib.machinery
import importlib.util
import json
import os
import subprocess
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
_loader = importlib.machinery.SourceFileLoader("rex_agent", os.path.join(HERE, "rex-agent", "rex-agent"))
_spec = importlib.util.spec_from_loader("rex_agent", _loader)
ra = importlib.util.module_from_spec(_spec)
_loader.exec_module(ra)


def done(code, out="", err=""):
    return subprocess.CompletedProcess([], code, out, err)


def labels_from(p):
    with mock.patch.object(ra, "muster", return_value=p):
        return ra.muster_labels("muster-80", "w")


class WorktreePrompt(unittest.TestCase):
    def test_plain_task_names_the_push_and_no_other_branch(self):
        text = ra.worktree_prompt("agent/w")
        self.assertIn("git push origin HEAD:agent/w", text)
        self.assertIn("push only your own branch", text)
        self.assertNotIn("audit", text)

    def test_audit_task_may_push_to_the_pr_branch_and_nowhere_else(self):
        text = ra.worktree_prompt("agent/w", audit=True)
        self.assertTrue(text.startswith(ra.worktree_prompt("agent/w")))
        self.assertIn("audited pull request's branch", text)
        self.assertIn("git push origin HEAD:<that branch>", text)
        self.assertIn("and to no other branch", text)

    def test_audit_label_selects_the_audit_prompt(self):
        body = json.dumps({"task": {"id": "muster-80", "labels": ["ops", "audit"]}})
        self.assertIn("audit", labels_from(done(0, body)))
        self.assertNotIn("audit", labels_from(done(0, json.dumps({"task": {"labels": ["ops"]}}))))

    def test_unreadable_labels_give_the_plain_prompt(self):
        for p in (done(1, "", "boom"), done(0, "not json"), done(0, "{}"),
                  done(0, json.dumps({"task": {"labels": None}})), done(0, "[]"),
                  done(6, "", "can't run muster")):
            labels = labels_from(p)
            self.assertEqual(labels, set(), p)
            self.assertEqual(ra.worktree_prompt("agent/w", "audit" in labels),
                             ra.worktree_prompt("agent/w"))


class BriefCloseLine(unittest.TestCase):
    # The same line as crates/muster-core/src/brief.rs's finishing() (its test
    # the_close_line_defers_to_a_repository_that_says_to_leave_the_task_open): render_brief is
    # the fallback for a CLI without `show --brief`, and the two must say the same thing.
    CLOSE = ("- When every acceptance criterion passes, close the task with your report on "
             "standard input: `muster close \"$MUSTER_TASK\" --report -`, unless the "
             "repository's own rules (its AGENTS.md or CLAUDE.md) say to leave the task open: "
             "then do as they say.\n")

    def test_the_fallback_brief_defers_to_the_repository_as_brief_rs_does(self):
        text = ra.render_brief({"task": {"id": "uwb-17", "title": "Fix the relay", "priority": 1,
                                         "body": "x", "criteria": [], "labels": []}})
        self.assertIn(self.CLOSE, text)


if __name__ == "__main__":
    unittest.main()
