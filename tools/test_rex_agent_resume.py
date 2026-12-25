"""Tests of what a Rex server restart leaves of a worker (GitHub #1008). Rex resumes a worker only
if it trusted its resume record, which it judges a moment after the report, so `exec_worker` waits
for that before it becomes the worker's program. A pane Rex restores without its worker keeps its
ID and runs only a shell, which isn't the worker. Rex is never called: its answers are faked. How a
real Rex behaves is checked by tools/rex-agent/compat. The script is loaded as a module with HOME
and REX_AGENT_HOME in a temporary folder (test_rex_agent_codex_launch.Base)."""

import argparse
import contextlib
import io
import json
import os
import time
import unittest
from unittest import mock

import test_rex_agent_codex_launch as launch

ZSH = {"name": "zsh", "argv0": "-zsh"}
CLAUDE = {"name": "claude", "argv0": "claude"}
SHELL = {"child": ZSH, "foreground": ZSH}             # restored, its worker not resumed
SPAWNED = {"child": CLAUDE, "foreground": CLAUDE}     # started by spawn or revive
RESUMED = {"child": ZSH, "foreground": CLAUDE}        # resumed by Rex, as a job of a shell
ENDED = {"child": None, "last_exit": {"code": 0}}


def answer(data, code=0):
    return argparse.Namespace(returncode=code, stderr="",
                              stdout=data if isinstance(data, str) else json.dumps(data))


class ResumeJudgedTest(launch.Base):
    def setUp(self):
        super().setUp()
        self.calls = []
        env = mock.patch.dict(os.environ, {"REX_BLOCK": "block:b"})
        env.start()
        self.addCleanup(env.stop)

    def rex(self, *answers):
        """Rex answers with each of ANSWERS (records, text, or an exception), the last for ever."""
        left = list(answers)

        def rex(*args, check=True, timeout=None):
            self.calls.append(args)
            got = left.pop(0) if len(left) > 1 else left[0]
            if isinstance(got, Exception):
                raise got
            return answer({"records": got} if isinstance(got, list) else got)
        return mock.patch.object(self.ra, "rex", rex)

    def record(self, pid=None, **verdict):
        return dict({"owner": {"pid": pid or os.getpid()}, "program": "rex-agent"}, **verdict)

    def test_it_returns_once_the_record_is_judged(self):
        for verdict in ({"trusted": True}, {"untrusted_reason": "no_rule"}):
            self.calls.clear()
            with self.subTest(verdict=verdict), \
                    self.rex([], [self.record(pid=1, trusted=True)], [self.record()],
                             [self.record(**verdict)]):
                self.ra.wait_resume_judged()
            # Not at no record, another process's, or its own before the verdict.
            self.assertEqual(self.calls, [("block", "call", "-b", "block:b",
                                           "program_resume_records")] * 4)

    def test_it_gives_up_when_rex_never_judges_it(self):
        for never in ([], "not json", "[]"):
            self.calls.clear()
            start = time.time()
            with self.subTest(answer=never), self.rex(never), \
                    mock.patch.object(self.ra, "RESUME_JUDGED_SECONDS", 0.2):
                self.ra.wait_resume_judged()
            self.assertTrue(0.2 <= time.time() - start < 2)
            self.assertGreater(len(self.calls), 1)

    def test_it_asks_nothing_outside_a_pane(self):
        del os.environ["REX_BLOCK"]
        with self.rex([]):
            self.ra.wait_resume_judged()
        self.assertEqual(self.calls, [])

    def test_a_missing_rex_doesnt_stop_the_worker(self):
        with self.rex(FileNotFoundError("rex")):
            self.ra.wait_resume_judged()
        self.assertEqual(len(self.calls), 1)

    def test_exec_worker_waits_between_the_report_and_the_exec(self):
        self.run_dir("w", agent="claude")
        for reported, want in ((True, ["report", "wait", "exec"]), (False, ["report", "exec"])):
            did = []
            with self.subTest(reported=reported), \
                    mock.patch.object(self.ra, "report_resume",
                                      lambda *a: did.append("report") or reported), \
                    mock.patch.object(self.ra, "wait_resume_judged", lambda: did.append("wait")), \
                    mock.patch.object(self.ra.os, "execvpe", lambda *a: did.append("exec")):
                self.ra.exec_worker("w", ["claude"])
            self.assertEqual(did, want)


class RestoredPaneTest(launch.Base):
    """The worker w in pane block:b, its tab window:w; self.process is what the pane runs."""

    def setUp(self):
        super().setUp()
        self.d, self.meta = self.run_dir("w", agent="claude", window="window:w", cwd=self.tmp.name)
        self.process, self.did = SHELL, []
        for name, fake in (("rex", self.rex), ("rex_program_status", lambda m: None),
                           ("muster_renew", lambda *a, **k: self.did.append("renew") or 0),
                           ("EventFeed", None)):
            p = mock.patch.object(self.ra, name, fake)
            p.start()
            self.addCleanup(p.stop)

    def rex(self, *args, check=True, timeout=None):
        if args[:2] == ("window", "ls"):
            return answer({"windows": [{"window_id": "window:w", "label": "w"},
                                       {"window_id": "window:mine", "label": "home"}]})
        if args[:2] == ("block", "ls"):
            return answer({"blocks": [{"block_id": "block:b", "window_id": "window:w"},
                                      {"block_id": "block:m", "window_id": "window:mine"}]})
        if args[:2] == ("block", "call") and args[-1] == "process":
            return answer(self.process)
        if args[:2] in (("window", "close"), ("window", "new")):
            self.did.append((args[1], args[4]))
            return answer({"window_id": "window:n", "block_ids": ["block:n"]})
        self.fail("unexpected: rex %s" % " ".join(args))

    def test_only_a_running_worker_is_alive(self):
        for process, alive in ((SPAWNED, True), (RESUMED, True), (SHELL, False), (ENDED, False),
                               ({"child": {"name": "bash"}}, False)):
            with self.subTest(process=process):
                self.process = process
                self.assertIs(self.ra.pane_alive(self.meta), alive)
                self.assertEqual(self.ra.worker_liveness("w", self.meta), "alive" if alive else "dead")

    def test_the_lease_keeper_renews_only_for_the_worker(self):
        self.ra.write_claim(self.d, {"agent": "pc:w", "task": "p-1", "token": "t", "lease": "15m"})
        with mock.patch.object(self.ra, "keeper_pid", lambda *a: os.getpid()):
            for process, want in ((RESUMED, ["renew"]), (SHELL, [])):
                self.did.clear()
                self.process = process
                self.assertFalse(self.ra.lease_keep_once(self.d, "w", lambda msg: None))
                self.assertEqual(self.did, want)
        self.assertTrue(self.ra.live_claim(self.d).get("dead_seen"))  # given back at a later look

    def test_status_says_a_worker_that_wasnt_resumed_is_gone(self):
        for process, state in ((RESUMED, "working"), (SHELL, "exited")):
            self.ra.set_status(self.d, "working")
            self.process = process
            with mock.patch.object(self.ra, "PANE_GRACE", 0.1), \
                    mock.patch.object(self.ra, "screen_has_trust_prompt", lambda m: False):
                self.assertEqual(self.ra.snapshot("w")["state"], state)

    def test_a_status_while_rex_restores_the_worker_keeps_it(self):
        # The pane, its ID unchanged, is a shell until `rex-agent resume` runs in it.
        self.ra.set_status(self.d, "working")

        def resumed(sec):
            self.process = RESUMED
            self.ra.write_json(os.path.join(self.d, "meta.json"),
                               dict(self.meta, resumed_at=time.time()))
        with mock.patch.object(self.ra.time, "sleep", resumed):
            self.assertEqual(self.ra.snapshot("w")["state"], "working")

    def test_revive_closes_the_shell_it_replaces(self):
        with mock.patch.object(self.ra, "revive_command", lambda *a: (["claude"], None)), \
                mock.patch.object(self.ra, "revive_pool_reserve", lambda *a: (None, None, False)), \
                mock.patch.object(self.ra, "release_pool", lambda p: None), \
                mock.patch.object(self.ra, "REVIVE_SETTLE", 0), \
                contextlib.redirect_stdout(io.StringIO()):
            self.ra.cmd_revive(argparse.Namespace(names=["w"], session=None, dry_run=False))
        self.assertEqual(self.did, [("close", "window:w"), ("new", "w")])


if __name__ == "__main__":
    unittest.main()
