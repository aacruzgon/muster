"""Tests of what rex-agent adds for tasks that follow a procedure (docs/procedures.md, "Without
Rex"): an audit a run spawned starts at the pull request's head, its push grant is read from the
run, an auditor's push is reported as the run's new head, and a worker never answers the user's
decisions. Against a Muster without procedures nothing changes. Git is real, in throwaway
repositories; `muster` is a stand-in, and Rex is never called.

Run: python3 -I -B -m unittest discover -s tools -p 'test_rex_agent_procedures.py'
"""

import argparse
import contextlib
import io
import json
import os
import subprocess
import sys
import unittest
from unittest import mock

import test_rex_agent_codex_launch as launch

TOKEN = "claim-token-for-tests"
RUN = {"task": "p-1", "pr": 17, "branch": "agent/x"}
TITLE = "Audit PR #17: Fix the relay"


def answer(task=None, code=0, err=""):
    out = json.dumps({"task": task, "links": []}) if task is not None else ""
    return subprocess.CompletedProcess([], code, out, err)


class Base(launch.Base):
    """`muster show` answers from self.tasks; one not in it is exit 2."""

    def setUp(self):
        super().setUp()
        self.tasks = {
            "p-2": {"id": "p-2", "title": TITLE, "labels": ["audit"],
                    "serves": {"task": "p-1", "step": "audit", "round": 1}},
            "p-1": {"id": "p-1", "title": "Fix the relay", "labels": [], "procedure": {
                "step": "audit", "awaits": "p-2", "head": "1" * 40, "evidence": {
                    "build": {"fields": {"pr": 17, "branch": "agent/x", "head": "1" * 40}},
                    "ci": {"fields": {"head": "1" * 40}}}}}}
        self.asked = []
        patch = mock.patch.object(self.ra, "muster", self.muster)
        patch.start()
        self.addCleanup(patch.stop)

    def muster(self, args, **kw):
        self.asked.append(list(args))
        if "show" in args and args[-1] in self.tasks:
            return answer(self.tasks[args[-1]])
        return answer(code=2, err="not found")

    @property
    def run_of_p1(self):
        return self.tasks["p-1"]["procedure"]


class AuditedRunTest(Base):
    def test_the_run_names_the_pull_request_and_its_branch(self):
        self.assertEqual(self.ra.audited_run("p-2", "w"), RUN)

    def test_a_muster_without_procedures_gives_none(self):
        del self.tasks["p-2"]["serves"]
        self.assertIsNone(self.ra.audited_run("p-2", "w"))
        self.assertEqual(len(self.asked), 1)
        self.assertIsNone(self.ra.audited_run("p-404", "w"))

    def test_a_round_that_is_over_gives_none(self):
        self.run_of_p1["awaits"] = "p-3"
        self.assertIsNone(self.ra.audited_run("p-2", "w"))
        self.run_of_p1.update(awaits="p-2", ended="detached")
        self.assertIsNone(self.ra.audited_run("p-2", "w"))

    def test_a_branch_no_auditor_may_push_to_gives_none(self):
        fields = self.run_of_p1["evidence"]["build"]["fields"]
        for branch in ("main", "Master", "-x", "a b", "a;rm", "", 7):
            fields["branch"] = branch
            self.assertIsNone(self.ra.audited_run("p-2", "w"), branch)

    def test_a_run_that_doesnt_say_gives_none(self):
        build = self.run_of_p1["evidence"].pop("build")
        self.assertIsNone(self.ra.audited_run("p-2", "w"))
        # Two steps that name a pull request: which one is audited isn't rex-agent's to guess.
        self.run_of_p1["evidence"].update(build=build, again=build)
        self.assertIsNone(self.ra.audited_run("p-2", "w"))


class GrantTest(Base):
    def grant(self, run=RUN, title=TITLE, base="origin/agent/x", labels=("audit",)):
        with mock.patch.object(self.ra, "pr_head_branch", side_effect=AssertionError("gh asked")):
            return self.ra.audit_branch(set(labels), title, base, ".", run=run)

    def test_a_run_that_agrees_with_the_typed_base_grants_the_push_without_gh(self):
        self.assertEqual(self.grant(), "agent/x")

    def test_every_other_check_stays(self):
        self.assertIsNone(self.grant(base="origin/agent/y"))
        self.assertIsNone(self.grant(title="Audit PR #18: Fix the relay"))
        self.assertIsNone(self.grant(title="Fix the relay"))
        self.assertIsNone(self.grant(labels=()))
        self.assertIsNone(self.grant(base=None))


class Repos(Base):
    """An origin with main and agent/x, the checkout workers are spawned from, and the author's
    worktree of agent/x in that same checkout."""

    def setUp(self):
        super().setUp()
        env = {"GIT_CONFIG_GLOBAL": os.path.join(self.tmp.name, "gitconfig"),
               "GIT_CONFIG_NOSYSTEM": "1"}
        with open(env["GIT_CONFIG_GLOBAL"], "w") as f:
            f.write("[user]\nname = t\nemail = t@t\n[init]\ndefaultBranch = main\n")
        for target in (os.environ, launch.GIT_ENV):
            patch = mock.patch.dict(target, env)
            patch.start()
            self.addCleanup(patch.stop)
        self.origin = os.path.join(self.tmp.name, "origin.git")
        self.repo = os.path.join(self.tmp.name, "repo")
        self.author = os.path.join(self.tmp.name, "author")
        subprocess.run(["git", "init", "-q", "--bare", self.origin], check=True)
        subprocess.run(["git", "clone", "-q", self.origin, self.repo], check=True,
                       capture_output=True)
        self.commit(self.repo, "init")
        self.git(self.repo, "push", "-q", "origin", "HEAD:main")
        self.git(self.repo, "worktree", "add", "-q", self.author, "-b", "agent/x")
        self.head = self.commit(self.author, "the change")
        self.git(self.author, "push", "-q", "origin", "HEAD:agent/x")

    def commit(self, cwd, message):
        self.git(cwd, "commit", "-q", "--allow-empty", "-m", message)
        return self.git(cwd, "rev-parse", "HEAD").strip()


class SpawnTest(Repos):
    def launched(self, name="aud", agent="claude", base=None, gh="agent/x", **given):
        """_spawn of p-2's auditor in a worktree: (its command, its meta)."""
        a = argparse.Namespace(role=None, orchestrator=None, no_push=True, worktree=True,
                               permission_mode=None, codex_arg=None, agy_arg=None, split=False,
                               model=None, effort=None, autocompact=None, lean=False, base=base,
                               branch=None, in_repo=True, no_seed=True, seed_from=None)
        vars(a).update(given)
        claim = {"agent": name, "task": "p-2", "token": TOKEN, "project": "p",
                 "lease_until": "x", "lease": "15m"}
        opened = subprocess.CompletedProcess([], 0, '{"block_ids": ["b"], "window_id": "w"}', "")
        self.gh = mock.Mock(return_value=gh)
        off = {n: mock.DEFAULT for n in ("muster_notices_setup", "start_trust_watch",
                                         "start_lease_keeper")}
        with mock.patch.multiple(self.ra, own_claude_session=lambda: None,
                                 own_agy_session=lambda: None, share_root=lambda: self.tmp.name,
                                 muster_brief=lambda *x: "# the brief\n", pr_head_branch=self.gh,
                                 rex=lambda *x, **k: opened), \
                mock.patch.multiple(self.ra, **off), contextlib.redirect_stdout(io.StringIO()):
            d = self.ra.run_dir(name)
            self.ra._spawn(a, "session:s", name, d, "", self.repo, agent, None, None, [], None,
                           None, claim, [])
        with open(os.path.join(d, "first-launch.json")) as f:
            cmd = json.load(f)["cmd"]
        with open(os.path.join(d, "meta.json")) as f:
            meta = json.load(f)
        return cmd, meta

    def spawn(self, **args):
        """A Claude auditor's (settings' hooks, prompt, meta)."""
        cmd, meta = self.launched(**args)
        return (json.loads(cmd[cmd.index("--settings") + 1])["hooks"],
                cmd[cmd.index("--append-system-prompt") + 1], meta)

    def reports_pushes(self, hooks):
        return any("hook pushed" in h["command"] for e in hooks["PostToolUse"] for h in e["hooks"])

    def test_with_no_base_the_auditor_starts_at_the_pull_requests_head(self):
        # Pushed from another machine since: the spawn fetches the branch itself.
        other = os.path.join(self.tmp.name, "other")
        subprocess.run(["git", "clone", "-q", "-b", "agent/x", self.origin, other], check=True,
                       capture_output=True)
        tip = self.commit(other, "a later push")
        self.git(other, "push", "-q", "origin", "HEAD:agent/x")
        hooks, prompt, meta = self.spawn()
        self.assertEqual(self.git(meta["worktree"], "rev-parse", "HEAD").strip(), tip)
        self.assertEqual(meta["base"], "origin/agent/x")
        self.assertIn("git push origin HEAD:agent/x", prompt)
        self.assertEqual(meta["audit_run"], dict(RUN, seen=tip))
        self.assertTrue(self.reports_pushes(hooks))
        # The base came from the run, which holds what the worker reported: gh confirms it.
        self.gh.assert_called_once()

    def test_a_base_from_the_run_that_gh_doesnt_confirm_grants_no_push(self):
        for i, gh in enumerate((None, "agent/y")):
            hooks, prompt, meta = self.spawn(name="aud%d" % i, gh=gh)
            self.assertEqual(self.git(meta["worktree"], "rev-parse", "HEAD").strip(), self.head)
            self.assertNotIn("HEAD:agent/x", prompt)
            self.assertNotIn("audit_run", meta)
            self.assertFalse(self.reports_pushes(hooks))

    def test_a_typed_base_that_the_run_agrees_with_needs_no_gh(self):
        hooks, prompt, _ = self.spawn(base="origin/agent/x")
        self.gh.assert_not_called()
        self.assertIn("git push origin HEAD:agent/x", prompt)
        self.assertTrue(self.reports_pushes(hooks))

    def test_an_audit_with_no_run_is_spawned_as_before(self):
        del self.tasks["p-2"]["serves"]
        hooks, prompt, meta = self.spawn(base="origin/agent/x")
        self.gh.assert_called_once()
        self.assertIn("git push origin HEAD:agent/x", prompt)
        self.assertNotIn("audit_run", meta)
        self.assertFalse(self.reports_pushes(hooks))
        _, _, meta = self.spawn(name="aud-2")
        self.assertEqual(meta["base"], "HEAD")

    def other(self, agent, **args):
        """launched() for a Codex or agy worker, neither of which need be installed."""
        with mock.patch.multiple(self.ra, agy_bin=lambda: "/bin/agy",
                                 write_agy_hooks=lambda *x, **k: self.tmp.name,
                                 ensure_codex_watcher=mock.DEFAULT), \
                mock.patch.object(self.ra.shutil, "which", lambda n, *x: "/bin/" + n), \
                mock.patch.object(self.ra, "SELF", os.devnull):  # agy's peers refresh
            return self.launched(agent=agent, **args)

    def test_a_worker_that_cant_give_the_verdict_is_refused_before_its_worktree(self):
        for i, args in enumerate(({"codex_arg": ["-s", "read-only"]}, {"worktree": False},
                                  {"codex_arg": ["-c", "sandbox_workspace_write."
                                                       "network_access=false"]})):
            with contextlib.redirect_stderr(io.StringIO()) as err:
                with self.assertRaises(SystemExit):
                    self.other("codex", name="mute%d" % i, **args)
            self.assertIn("p-2 waits for a verdict", err.getvalue())
            self.assertFalse(os.path.exists(self.ra.run_dir("mute%d" % i)))
            self.assertNotIn("mute", self.git(self.repo, "worktree", "list"))
        # A repository with a .codex/ of its own leaves no place for the worker's claim.
        os.makedirs(os.path.join(self.author, ".codex"))
        with open(os.path.join(self.author, ".codex", "config.toml"), "w") as f:
            f.write("model = 'x'\n")
        self.git(self.author, "add", ".codex")
        self.commit(self.author, "a .codex of its own")
        self.git(self.author, "push", "-q", "origin", "HEAD:agent/x")
        with contextlib.redirect_stderr(io.StringIO()) as err, self.assertRaises(SystemExit):
            self.other("codex", name="own")
        self.assertIn("p-2 waits for a verdict", err.getvalue())
        # Any other task is still such a worker's: its final message acts on it.
        del self.tasks["p-2"]["serves"]
        _, meta = self.other("codex", name="plain", codex_arg=["-s", "read-only"])
        self.assertIn("read-only", meta["muster_fallback"])

    def test_any_kind_of_worker_takes_a_runs_audit(self):
        for agent in ("codex", "agy"):
            cmd, meta = self.other(agent, name=agent)
            self.assertEqual(self.git(meta["worktree"], "rev-parse", "HEAD").strip(), self.head)
            self.assertEqual(meta["audit_run"], dict(RUN, seen=self.head))
            prompt = cmd[-1]
            if agent == "agy":
                with open(os.path.join(self.ra.run_dir(agent), "system-prompt.md")) as f:
                    prompt = f.read()
            self.assertIn("git push origin HEAD:agent/x", prompt, agent)


class PushedTest(Repos):
    """audit_push after an auditor's command, with a real push."""

    def setUp(self):
        super().setUp()
        self.wt = os.path.join(self.tmp.name, "aud")
        self.git(self.repo, "worktree", "add", "-q", self.wt, "-b", "agent/aud", "origin/agent/x")
        self.d, _ = self.run_dir("aud", agent="claude", repo=self.repo, worktree=self.wt,
                                 audit_run=dict(RUN, seen=self.head))
        self.ra.write_claim(self.d, {"agent": "aud", "task": "p-2", "token": TOKEN})
        self.reports, self.reply = [], answer(self.tasks["p-1"])

    def muster(self, args, **kw):
        if "head" in args:
            self.reports.append((args, kw["task"], kw["token"], kw["agent"]))
            return self.reply
        return super().muster(args, **kw)

    def after(self, command, cwd=None):
        """Runs COMMAND, as the worker would, between the two hooks: the second one's answer."""
        self.calls = getattr(self, "calls", 0) + 1
        call = "toolu_%d" % self.calls
        self.ra.audit_push_before(self.d, {"tool_name": "Bash", "tool_use_id": call,
                                           "tool_input": {"command": command}})
        subprocess.run(["sh", "-c", command], cwd=cwd or self.wt, capture_output=True, check=True)
        return self.ra.audit_push(self.d, command, call)

    PUSH = "git push origin HEAD:agent/x"

    def test_a_push_to_the_audited_branch_is_reported_with_the_audits_claim(self):
        fix = self.commit(self.wt, "a fix")
        said = self.after("git status && %s 2>&1 | tail -1" % self.PUSH)
        self.assertEqual(self.reports, [(["--json", "step", "head", "p-1", "--head", fix], "p-2",
                                         TOKEN, "aud")])
        self.assertIn(fix, said)
        self.assertIn("give no verdict", said)
        # Pushed again with nothing new, and then a second fix.
        self.assertIsNone(self.after(self.PUSH))
        second = self.commit(self.wt, "another")
        self.after("git push origin +HEAD:refs/heads/agent/x")
        self.assertEqual([r[0][-1] for r in self.reports], [fix, second])

    def test_a_push_that_lands_nothing_new_there_reports_nothing(self):
        self.assertIsNone(self.after(self.PUSH))  # up to date: the author's push, not ours
        self.commit(self.wt, "a fix")
        for command in ("git push origin HEAD:agent/aud", "git status",
                        "echo 'git push origin HEAD:agent/x'"):
            self.assertIsNone(self.after(command), command)
        self.assertEqual(self.reports, [])

    def test_a_refused_push_never_names_the_authors_commit_as_ours(self):
        # The author pushed from the same checkout meanwhile, which moved the same tracking ref.
        self.commit(self.author, "the author's own fix")
        self.git(self.author, "push", "-q", "origin", "HEAD:agent/x")
        self.commit(self.wt, "a fix")
        said = self.after(self.PUSH + " || true")
        self.assertEqual(self.reports, [])
        self.assertIn("muster step head p-1", said)

    def test_a_commit_only_fetched_is_never_named_as_ours(self):
        other = os.path.join(self.tmp.name, "other")  # the author, on another machine
        subprocess.run(["git", "clone", "-q", "-b", "agent/x", self.origin, other], check=True,
                       capture_output=True)
        self.commit(other, "the author's own fix")
        self.git(other, "push", "-q", "origin", "HEAD:agent/x")
        self.assertIsNone(self.after("git fetch -q origin && git merge -q --ff-only origin/agent/x "
                                     "&& " + self.PUSH))
        self.assertEqual(self.reports, [])

    def test_the_authors_push_from_the_same_checkout_is_never_named_as_ours(self):
        # The same tracking ref, moved by a push, and then the auditor's worktree at that commit:
        # only where the branch was before the command says that this push sent nothing.
        theirs = self.commit(self.author, "the author's own fix")
        self.git(self.author, "push", "-q", "origin", "HEAD:agent/x")
        said = self.after("git merge -q --ff-only origin/agent/x && " + self.PUSH)
        self.assertEqual(self.git(self.wt, "rev-parse", "HEAD").strip(), theirs)
        self.assertEqual(self.reports, [])
        self.assertIn("If you wrote that commit", said)
        self.assertIn("muster step head p-1", said)
        # A fix of our own on top is ours.
        fix = self.commit(self.wt, "a fix")
        self.assertIn("reported your push", self.after(self.PUSH))
        self.assertEqual([r[0][-1] for r in self.reports], [fix])

    def test_a_push_nothing_was_noted_before_is_the_auditors_to_report(self):
        self.commit(self.wt, "a fix")
        self.git(self.wt, "push", "-q", "origin", "HEAD:agent/x")
        for noted in (None, {"call": "toolu_8", "ref": self.head}):  # none, or another command's
            if noted:
                with open(os.path.join(self.d, self.ra.PUSH_BEFORE), "w") as f:
                    json.dump(noted, f)
            said = self.ra.audit_push(self.d, self.PUSH, "toolu_9")
            self.assertIn("muster step head p-1", said)
            self.assertEqual(self.reports, [])

    def test_a_monitors_push_leaves_what_a_bash_push_noted(self):
        # The guard hook gets Monitor's commands too, and only Bash has the hook that reports.
        fix = self.commit(self.wt, "a fix")
        for tool, call in (("Bash", "toolu_1"), ("Monitor", "toolu_2"), ("PowerShell", "toolu_3")):
            self.ra.audit_push_before(self.d, {"tool_name": tool, "tool_use_id": call,
                                               "tool_input": {"command": self.PUSH}})
        with open(os.path.join(self.d, self.ra.PUSH_BEFORE)) as f:
            self.assertEqual(json.load(f), {"call": "toolu_1", "ref": self.head})
        self.git(self.wt, "push", "-q", "origin", "HEAD:agent/x")
        self.assertIn("reported your push", self.ra.audit_push(self.d, self.PUSH, "toolu_1"))
        self.assertEqual([r[0][-1] for r in self.reports], [fix])

    def test_a_report_muster_refuses_is_the_auditors_to_make(self):
        self.reply = answer(code=6, err="no answer")
        self.commit(self.wt, "a fix")
        said = self.after(self.PUSH)
        self.assertIn("no answer", said)
        self.assertIn("muster step head p-1", said)
        self.assertNotIn(TOKEN, said)
        # Not taken for reported: pushed again, it is still the auditor's to report.
        self.reply = answer(self.tasks["p-1"])
        self.assertIn("muster step head p-1", self.after(self.PUSH))

    def test_a_worker_with_no_audited_run_is_left_alone(self):
        self.run_dir("aud", agent="claude", repo=self.repo, worktree=self.wt)
        self.commit(self.wt, "a fix")
        self.assertIsNone(self.after(self.PUSH))
        self.assertEqual(self.reports, [])

    def test_the_hook_hands_claude_code_the_answer_as_context(self):
        fix = self.commit(self.wt, "a fix")
        muster = os.path.join(self.tmp.name, "muster")
        with open(muster, "w") as f:
            f.write("#!/bin/sh\necho \"$MUSTER_TASK $*\" >> %s.log\necho '{}'\n" % muster)
        os.chmod(muster, 0o755)
        self.ra.update_claim(self.d, muster_bin=muster)
        def hook(event):
            p = subprocess.run([sys.executable, "-I", "-B", launch.SCRIPT, "hook", event],
                               input=json.dumps({"tool_name": "Bash", "tool_use_id": "toolu_1",
                                                 "tool_input": {"command": self.PUSH}}),
                               env=dict(os.environ, REX_AGENT_RUN=self.d), capture_output=True,
                               text=True)
            self.assertEqual((p.returncode, p.stderr), (0, ""))
            return p
        self.assertEqual(hook("guard").stdout, "")
        self.git(self.wt, "push", "-q", "origin", "HEAD:agent/x")
        p = hook("pushed")
        out = json.loads(p.stdout)["hookSpecificOutput"]
        self.assertEqual(out["hookEventName"], "PostToolUse")
        self.assertIn(fix, out["additionalContext"])
        with open(muster + ".log") as f:
            self.assertEqual(f.read(), "p-2 --json step head p-1 --head %s\n" % fix)


class SettingsTest(Base):
    def test_a_resumed_auditor_keeps_the_hook_and_nobody_else_gets_it(self):
        old = ["claude", "--settings", json.dumps({"hooks": {}})]
        for audit in (True, False):
            for settings in (self.ra.worker_settings(audit),
                             json.loads(self.ra.fresh_worker_settings(old, audit)[2])):
                self.assertEqual("hook pushed" in json.dumps(settings), audit)
        self.assertNotIn("hook pushed", json.dumps(self.ra.worker_settings()))

    def test_revive_starts_an_auditor_with_the_hook(self):
        old = ["claude", "--settings", json.dumps({"hooks": {}})]
        for run in (RUN, None):
            for launched in (old, None):  # None: a worker from before its launch was recorded
                d, meta = self.run_dir("aud", agent="claude", claude_session_id="s1",
                                       launch=launched, **({"audit_run": run} if run else {}))
                cmd, why = self.ra.revive_command("aud", d, meta)
                self.assertIsNone(why)
                self.assertEqual("hook pushed" in cmd[cmd.index("--settings") + 1], bool(run))


class GuardTest(Base):
    def setUp(self):
        super().setUp()
        self.tasks["p-1"]["decisions"] = [{"n": 1, "to": "person"}, {"n": 2, "to": "mac:orch"}]

    def reason(self, command):
        return self.ra.guard_reason(command, self.tmp.name)

    def test_a_worker_never_answers_the_persons_decision(self):
        for command in ("muster decision answer p-1 1 --answer yes",
                        "muster --agent human decision answer --answer=yes p-1 1",
                        "env -u MUSTER_TASK -u MUSTER_TOKEN ~/.local/bin/muster decision answer "
                        "p-1 1 --answer yes",
                        "cd /tmp && echo yes | muster decision answer p-1 1 --answer - --send-back"):
            self.assertIn("only the user answers", self.reason(command) or "", command)

    def test_one_whose_addressee_cant_be_read_is_refused(self):
        for command in ("muster decision answer p-404 1 --answer yes",
                        "muster decision answer p-1 9 --answer yes",
                        'muster decision answer "$MUSTER_TASK" 1 --answer yes',
                        "muster decision answer"):
            self.assertIn("couldn't be read", self.reason(command) or "", command)

    def test_the_workers_own_task_is_read_by_its_variable(self):
        with mock.patch.dict(os.environ, MUSTER_TASK="p-1"):
            self.assertIsNone(self.reason('muster decision answer "$MUSTER_TASK" 2 --answer yes'))
            self.assertTrue(self.reason('muster decision answer "$MUSTER_TASK" 1 --answer yes'))

    def test_an_agents_decision_and_every_other_command_pass(self):
        for command in ("muster decision answer p-1 2 --answer yes",
                        "muster decision answer --answer yes p-1 2",
                        "muster decision raise p-1 --question 'Keep it?'",
                        "muster note p-1 --body 'muster decision answer p-1 1'",
                        "muster step pass p-1 audit --evidence head=1"):
            self.assertIsNone(self.reason(command), command)

    def test_the_merge_script_is_a_merge(self):
        for command in ("tools/merge-pr muster-9", "python3 tools/merge-pr muster-9",
                        "MUSTER_AGENT=orch ./tools/merge-pr muster-9 --dry-run",
                        "sh -c 'cd /r && tools/merge-pr muster-9'",
                        'bash -lc "tools/merge-pr muster-9"', "eval 'tools/merge-pr muster-9'",
                        "timeout 60 tools/merge-pr muster-9", "nice -n 19 tools/merge-pr muster-9",
                        "if true; then tools/merge-pr muster-9; fi",
                        "for t in muster-9; do tools/merge-pr $t; done",
                        "uv run tools/merge-pr muster-9", "/usr/bin/env tools/merge-pr muster-9",
                        "env -u MUSTER_TASK -u REX_AGENT_RUN tools/merge-pr muster-9",
                        "python3 -X utf8 tools/merge-pr muster-9",
                        "A=$B tools/merge-pr muster-9", "A=${B}/x tools/merge-pr muster-9",
                        "env -i PATH=$PATH:/x tools/merge-pr muster-9",
                        "env -S 'tools/merge-pr muster-9'",
                        "timeout -s KILL 60 tools/merge-pr muster-9",
                        "timeout -k 5 60s tools/merge-pr muster-9",
                        "echo muster-9 | xargs -I {} tools/merge-pr {}",
                        "uv run --with x tools/merge-pr muster-9",
                        "function f { tools/merge-pr muster-9; }; f",
                        "f() { tools/merge-pr muster-9; }; f",
                        "alias m='tools/merge-pr muster-9'",
                        "bash <<'EOF'\ncd /r\ntools/merge-pr muster-9\nEOF",
                        "cat <<EOF | sh -s\ntools/merge-pr muster-9\nEOF\necho done",
                        "cat <<EOF && tools/merge-pr muster-9\ntext\nEOF"):
            self.assertEqual(self.ra.merge_rule(command), "merge-pr", command)
        for command in ("cat tools/merge-pr", "python3 -m unittest tools/test_merge_pr.py",
                        "git push origin HEAD:agent/x", "sh -c 'cat tools/merge-pr'",
                        "git commit -m 'timeout 60 tools/merge-pr'",
                        "echo then tools/merge-pr", "timeout 60 cargo test",
                        "cat > notes.md <<'EOF'\ntools/merge-pr muster-9\nEOF",
                        "cat <<EOF\nxEOF\ntools/merge-pr muster-9\nEOF",
                        "bash build.sh <<EOF\ntools/merge-pr muster-9\nEOF",
                        "alias m='cat tools/merge-pr'", "A=$B git push origin HEAD:agent/x"):
            self.assertIsNone(self.ra.merge_rule(command), command)
        for command in ("timeout 60 gh pr merge 17", "sh -c 'gh pr merge 17 --merge'"):
            self.assertEqual(self.ra.merge_rule(command), "gh pr merge", command)
        self.assertEqual(self.ra.merge_rule("git push origin HEAD:main"), "git push to main")
        for command in ("git push origin +HEAD:refs/heads/main", "git push origin main 2>&1 | tail",
                        "git push origin HEAD:main > log", "git push 2>/dev/null origin main",
                        "timeout -s KILL 60 git push origin $X:main"):
            self.assertEqual(self.ra.merge_rule(command), "git push to main", command)
        for command in ("gh pr --repo a/b merge 17", "gh --repo a/b pr merge 17",
                        "gh api graphql -f query='mutation { mergePullRequest(input: {}) }'"):
            self.assertTrue(self.ra.merge_rule(command), command)


if __name__ == "__main__":
    unittest.main()
