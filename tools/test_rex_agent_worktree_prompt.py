"""worktree_prompt() and muster_labels(): what a worker's first prompt says about pushing.

Run: python3 -I -B -m unittest discover -s tools -p 'test_rex_agent*.py' (CI runs every tools/test_*.py).
"""
import importlib.machinery
import importlib.util
import json
import os
import re
import subprocess
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
BRIEF_RS = os.path.join(HERE, os.pardir, "crates", "muster-core", "src", "brief.rs")
_loader = importlib.machinery.SourceFileLoader("rex_agent", os.path.join(HERE, "rex-agent", "rex_agent.py"))
_spec = importlib.util.spec_from_loader("rex_agent", _loader)
ra = importlib.util.module_from_spec(_spec)
_loader.exec_module(ra)


def done(code, out="", err=""):
    return subprocess.CompletedProcess([], code, out, err)


def gh(out, code=0):
    """What `gh pr view N --json headRefName,isCrossRepository` printed."""
    return subprocess.CompletedProcess([], code, out if isinstance(out, str) else json.dumps(out), "")


def facts_from(p):
    with mock.patch.object(ra, "muster", return_value=p):
        return ra.muster_labels_title("muster-80", "w")


TITLE = "Audit PR #253: feat(rex-agent): name the push line"


class WorktreePrompt(unittest.TestCase):
    def test_plain_task_names_the_push_and_no_other_branch(self):
        text = ra.worktree_prompt("agent/w")
        self.assertIn("git push origin HEAD:agent/w", text)
        self.assertIn("push only your own branch", text)
        self.assertNotIn("audit", text)

    def test_audit_task_may_push_to_the_named_pr_branch_and_nowhere_else(self):
        text = ra.worktree_prompt("agent/w", "agent/m-wt-prompt")
        self.assertTrue(text.startswith(ra.worktree_prompt("agent/w")))
        self.assertIn("push your fixes to agent/m-wt-prompt, the audited pull request's branch",
                      text)
        self.assertIn("git push origin HEAD:agent/m-wt-prompt", text)
        self.assertIn("and to no other branch", text)

    def test_task_facts_are_the_labels_and_the_title(self):
        body = json.dumps({"task": {"id": "muster-80", "title": TITLE, "labels": ["ops", "audit"]}})
        self.assertEqual(facts_from(done(0, body)), ({"ops", "audit"}, TITLE))

    def test_unreadable_task_gives_no_facts_and_so_the_plain_prompt(self):
        body = json.dumps({"task": {"id": "muster-80", "title": TITLE, "labels": ["audit"]}})
        for p in (done(1, "", "boom"), done(1, body, "boom"), done(0, "not json"), done(0, "{}"), done(0, "[]"),
                  done(0, json.dumps({"task": {"labels": None, "title": 5}})),
                  done(0, json.dumps({"task": {"labels": "audit", "title": TITLE}})),
                  done(6, "", "can't run muster")):
            labels, title = facts_from(p)
            self.assertEqual((labels, title), (set(), ""), p)
            self.assertIsNone(ra.audit_branch(labels, title, "origin/b", ".", pr_head="b"))


class AuditBranch(unittest.TestCase):
    def grant(self, labels=("audit",), title=TITLE, base="origin/agent/m-wt-prompt",
              pr_head="agent/m-wt-prompt"):
        return ra.audit_branch(set(labels), title, base, ".", pr_head=pr_head)

    def test_all_conditions_name_the_branch(self):
        self.assertEqual(self.grant(), "agent/m-wt-prompt")
        self.assertEqual(self.grant(title="Audit PR #253: x (re-audit)"), "agent/m-wt-prompt")

    def test_a_missing_label_grants_nothing(self):
        self.assertIsNone(self.grant(labels=("ops",)))
        self.assertIsNone(self.grant(labels=()))

    def test_a_title_that_is_not_an_audit_title_grants_nothing(self):
        for t in ("feat: thing", "", None, "audit PR #253: x", "Audit PR 253: x",
                  "Audit PR #: x", "Re: Audit PR #253: x", "Audit PR #253 x"):
            self.assertIsNone(self.grant(title=t), t)

    def test_a_base_that_is_not_origin_branch_grants_nothing(self):
        # Even with gh naming what a laxer pattern would take from the base as the head.
        for b in ("HEAD", "main", "", None, "origin/", "origin/-x", "upstream/agent/x",
                  "origin/a b", "origin/a\nb", "origin/a;rm", "origin/a`b`"):
            tail = (b or "").split("/", 1)[-1]
            for head in {tail, re.match(r"[A-Za-z0-9._/-]*", tail).group(0)}:
                self.assertIsNone(self.grant(base=b, pr_head=head), (b, head))

    def test_a_base_that_is_not_the_prs_head_branch_grants_nothing(self):
        self.assertIsNone(self.grant(base="origin/main"))
        self.assertIsNone(self.grant(pr_head="agent/other"))
        self.assertIsNone(self.grant(pr_head=""))

    def test_gh_failing_or_missing_grants_nothing(self):
        same = {"headRefName": "agent/x", "isCrossRepository": False}
        for result in (gh("", 1), gh(same, 1), gh("\n"), gh("agent/x\n"), gh("not json"),
                       gh([]), gh({}), gh({"headRefName": "agent/x"}),
                       gh({"headRefName": None, "isCrossRepository": False}),
                       gh({"headRefName": "agent/other", "isCrossRepository": False})):
            with mock.patch.object(ra.subprocess, "run", return_value=result):
                self.assertIsNone(ra.audit_branch({"audit"}, TITLE, "origin/agent/x", "."),
                                  result.stdout)
        for err in (OSError("no gh"), subprocess.TimeoutExpired("gh", 30)):
            with mock.patch.object(ra.subprocess, "run", side_effect=err):
                self.assertIsNone(ra.audit_branch({"audit"}, TITLE, "origin/agent/x", "."))

    def test_a_fork_s_branch_of_the_same_name_grants_nothing(self):
        # The push goes to origin: a fork's agent/x isn't origin's agent/x.
        for cross in (True, None, "false"):
            fork = gh({"headRefName": "agent/x", "isCrossRepository": cross})
            with mock.patch.object(ra.subprocess, "run", return_value=fork):
                self.assertIsNone(ra.audit_branch({"audit"}, TITLE, "origin/agent/x", "."), cross)

    def test_gh_is_asked_for_the_title_s_pr_and_its_answer_must_match(self):
        ok = gh({"headRefName": "agent/x", "isCrossRepository": False})
        with mock.patch.object(ra.subprocess, "run", return_value=ok) as run:
            self.assertEqual(ra.audit_branch({"audit"}, TITLE, "origin/agent/x", "/r"), "agent/x")
        argv = run.call_args[0][0]
        self.assertEqual(argv, ["gh", "pr", "view", "253", "--json",
                                "headRefName,isCrossRepository"])
        self.assertEqual(run.call_args[1]["cwd"], "/r")
        self.assertEqual(run.call_args[1]["timeout"], 30)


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


class BriefComments(unittest.TestCase):
    """The same texts as crates/muster-core/src/brief.rs's last_notes(), read from that file, so
    that neither can change alone."""
    TASK = {"id": "uwb-17", "title": "Fix the relay", "priority": 1, "body": "x"}

    @staticmethod
    def note(n, kind):
        return {"author": "mac:w-1", "kind": kind, "created_at": "2027-01-15T08:00:0%dZ" % n,
                "body": "note number %d" % n}

    def test_a_comment_is_explained_as_brief_rs_does_and_only_where_one_is_shown(self):
        notes = [self.note(n, "finding") for n in range(1, 7)]
        self.assertNotIn(ra.A_COMMENT, ra.render_brief({"task": self.TASK, "notes": notes}))
        notes[2]["kind"] = "comment"
        text = ra.render_brief({"task": self.TASK, "notes": notes})
        self.assertIn("something your task doesn't.\n\n%s\n\nmac:w-1 (finding" % ra.A_COMMENT, text)
        self.assertIn("mac:w-1 (comment, 2027-01-15T08:00:03Z):\n\n```text\nnote number 3\n", text)
        with open(BRIEF_RS) as f:
            rust = re.search(r'const A_COMMENT: &str = "(.*?)";\n', f.read(), re.S).group(1)
        self.assertEqual(re.sub(r"\\\n\s*", "", rust), ra.A_COMMENT)

    def test_notes_from_outside_are_counted_and_push_no_other_note_out(self):
        notes = [self.note(n, "finding") for n in range(1, 7)] + [
            dict(self.note(n, "outside"), author="pc:stranger") for n in (7, 8, 9)]
        text = ra.render_brief({"task": self.TASK, "notes": notes})
        self.assertIn("The last 5 of its 6 notes, oldest first", text)
        for n in range(2, 7):
            self.assertIn("note number %d\n" % n, text)
        for hidden in ("note number 7", "note number 8", "note number 9", "pc:stranger"):
            self.assertNotIn(hidden, text)
        said = ("Not shown: 3 comments from outside, by people who can't write to the repository. "
                "The text is withheld, for a person to read, and asks nothing of you.\n")
        self.assertIn("\n\n" + said, text)
        text = ra.render_brief({"task": self.TASK, "notes": notes[-1:]})
        self.assertIn("\n## Notes\n\nNot shown: 1 comment from outside, by people", text)
        self.assertNotIn("oldest first", text)
        with open(BRIEF_RS) as f:
            rust = re.sub(r"\\\n\s*", "", f.read())
        self.assertIn(said.replace("3 comments", "{n} comment{s}").rstrip("\n"), rust)



if __name__ == "__main__":
    unittest.main()
