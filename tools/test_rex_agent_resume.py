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
        # Nor on an answer of a shape it doesn't know: the worker starts all the same.
        for never in ([], "not json", "[]", "null", "5", ["x"], [{"owner": 5}], [None],
                      '{"records": 5}'):
            self.calls.clear()
            # A clock that only the wait's own sleeps move, so a slow machine changes nothing.
            slept = []
            clock = argparse.Namespace(time=lambda: 1000 + sum(slept), sleep=slept.append)
            with self.subTest(answer=never), self.rex(never), \
                    mock.patch.object(self.ra, "time", clock), \
                    mock.patch.object(self.ra, "RESUME_JUDGED_SECONDS", 0.2):
                self.ra.wait_resume_judged()
                self.assertTrue(0.2 <= sum(slept) < 0.3, slept)
                self.assertEqual(len(self.calls), len(slept))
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
            did, mark = [], os.path.join(self.ra.run_dir("w"), self.ra.STARTED_MARK)
            with contextlib.suppress(FileNotFoundError):
                os.unlink(mark)

            def report(*a):
                self.assertTrue(os.path.exists(mark))  # from here on it isn't starting
                did.append("report")
                return reported
            with self.subTest(reported=reported), \
                    mock.patch.object(self.ra, "report_resume", report), \
                    mock.patch.object(self.ra, "wait_resume_judged", lambda: did.append("wait")), \
                    mock.patch.object(self.ra.os, "execvpe", lambda *a: did.append("exec")):
                self.ra.exec_worker("w", ["claude"])
            self.assertEqual(did, want)


class RestoredPaneTest(launch.Base):
    """The worker w in pane block:b, its tab window:w; self.process is what the pane runs, and
    self.panes the panes of the session, each with its tab."""

    def setUp(self):
        super().setUp()
        self.d, self.meta = self.run_dir("w", agent="claude", window="window:w", cwd=self.tmp.name)
        self.process, self.did = SHELL, []
        self.panes = [("block:b", "window:w"), ("block:m", "window:mine")]
        self.labels = {"window:mine": "home"}  # any other tab is the worker's
        for name, fake in (("rex", self.rex), ("rex_program_status", lambda m: None),
                           ("muster_renew", lambda *a, **k: self.did.append("renew") or 0),
                           ("EventFeed", None)):
            p = mock.patch.object(self.ra, name, fake)
            p.start()
            self.addCleanup(p.stop)

    def rex(self, *args, check=True, timeout=None):
        if args[:2] == ("window", "ls"):
            return answer({"windows": [{"window_id": w, "label": self.labels.get(w, "w")}
                                       for w in sorted({w for _, w in self.panes})]})
        if args[:2] == ("block", "ls"):
            return answer({"blocks": [{"block_id": b, "window_id": w} for b, w in self.panes]})
        if args[:2] == ("block", "call") and args[-1] == "process":
            return answer(self.process() if callable(self.process) else self.process)
        if args[:2] in (("window", "close"), ("block", "close"), ("window", "new")):
            self.did.append((args[0], args[1], args[4]))
            return answer({"window_id": "window:n", "block_ids": ["block:n"]})
        if args[0] == "capture":
            return answer("")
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
        with mock.patch.object(self.ra, "keeper_pid", lambda *a: os.getpid()), \
                mock.patch.object(self.ra, "find_hand_claims", lambda d, log: (set(), True)):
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

    def test_the_pane_is_looked_at_until_the_grace_period_ends(self):
        self.ra.set_status(self.d, "working")

        def started(sec):
            self.process = SPAWNED
        with mock.patch.object(self.ra.time, "sleep", started):
            self.assertEqual(self.ra.snapshot("w")["state"], "working")

    def spawned(self):
        """As `spawn` leaves the run until `rex-agent run` starts in the pane."""
        self.ra.write_json(os.path.join(self.d, "first-launch.json"), {"cmd": ["claude"]})
        self.ra.set_status(self.d, "working")

    def started(self):
        self.ra.write_atomic(os.path.join(self.d, self.ra.STARTED_MARK), "1\n")

    @contextlib.contextmanager
    def login_shell_takes(self, seconds):
        """The worker starts SECONDS from now, on a clock that only `sleep` moves."""
        start = time.time()
        clock = [start]

        def sleep(sec):
            clock[0] += sec
            if clock[0] - start >= seconds and self.process is SHELL:
                self.started()
                self.process = SPAWNED
        with mock.patch.object(self.ra.time, "sleep", sleep), \
                mock.patch.object(self.ra.time, "time", lambda: clock[0]):
            yield lambda: clock[0] - start

    def test_a_worker_whose_login_shell_is_slow_isnt_gone(self):
        # Rex starts a pane's command from a login shell: until that is ready the pane is `zsh`.
        self.spawned()
        with self.login_shell_takes(10) as passed:
            for _ in range(8):
                self.assertEqual(self.ra.snapshot("w")["state"], "working")
                self.assertEqual(self.ra.worker_liveness("w", self.meta), "alive")
                self.ra.time.sleep(2)
            self.assertGreater(passed(), 10)
        self.process = SHELL  # and once it has started, a shell isn't the worker
        with mock.patch.object(self.ra, "PANE_GRACE", 0):
            self.assertEqual(self.ra.snapshot("w")["state"], "exited")

    def test_a_worker_that_starts_while_rex_is_asked_isnt_gone(self):
        # Rex looks at the shell, and the worker starts before the answer is read.
        self.spawned()

        def process():
            self.started()
            return SHELL
        self.process = process
        self.assertTrue(self.ra.pane_alive(self.meta))
        os.unlink(os.path.join(self.d, self.ra.STARTED_MARK))
        self.assertEqual(self.ra.worker_liveness("w", self.meta), "alive")

    def test_a_worker_that_never_starts_is_gone_in_the_end(self):
        self.spawned()
        self.assertTrue(self.ra.pane_alive(self.meta))
        past = time.time() - self.ra.START_SECONDS - 1
        os.utime(os.path.join(self.d, "first-launch.json"), (past, past))
        self.assertFalse(self.ra.pane_alive(self.meta))

    def test_a_codex_watcher_stays_while_the_login_shell_starts(self):
        # It looks at the pane at once when it finds no thread, and left for good (#1014's audit).
        self.run_dir("w", agent="codex", window="window:w")
        self.spawned()
        ended = []

        class Daemon:
            def __init__(self, **kw):
                pass

            def close(self):
                pass

        with self.login_shell_takes(10) as passed:
            def find(*a):
                if passed() > 14:
                    ended.append(1)
                    raise KeyboardInterrupt
            with mock.patch.object(self.ra, "Codex", Daemon), \
                    mock.patch.object(self.ra, "find_codex_thread", find), \
                    contextlib.suppress(KeyboardInterrupt):
                self.ra.cmd_codex_watch(argparse.Namespace(name="w"))
        self.assertEqual(ended, [1])
        self.assertEqual(self.ra.load_status(self.d)["state"], "working")
        self.assertEqual(self.ra.read_json(os.path.join(self.d, "meta.json"))["watcher_pid"], os.getpid())

    def revive(self, dry_run=False):
        with mock.patch.object(self.ra, "revive_command", lambda *a: (["claude"], None)), \
                mock.patch.object(self.ra, "revive_pool_reserve", lambda *a: (None, None, False)), \
                mock.patch.object(self.ra, "release_pool", lambda p: None), \
                mock.patch.object(self.ra, "REVIVE_SETTLE", 0), \
                contextlib.redirect_stdout(io.StringIO()):
            self.ra.cmd_revive(argparse.Namespace(names=["w"], session=None, dry_run=dry_run))
        return self.did

    def test_revive_closes_the_workers_old_pane_and_no_other(self):
        # The user split a shell beside the worker: the tab and that shell stay.
        self.panes.append(("block:users", "window:w"))
        self.assertEqual(self.revive(), [("window", "new", "w"), ("block", "close", "block:b")])

    def test_revive_leaves_the_users_shell_when_the_workers_pane_is_gone(self):
        self.panes[0] = ("block:users", "window:w")
        with mock.patch.object(self.ra, "pane_alive", lambda m: False):
            self.assertEqual(self.revive(), [("window", "new", "w")])

    def test_revive_doesnt_close_the_pane_it_runs_in(self):
        with mock.patch.dict(os.environ, {"REX_BLOCK": "block:b"}):
            self.assertEqual(self.revive(), [("window", "new", "w")])

    def test_revive_goes_by_the_label_only_when_rex_changed_the_ids(self):
        with mock.patch.object(self.ra, "pane_alive", lambda m: False):
            self.panes[0] = ("block:new", "window:new")
            self.assertEqual(self.revive(), [("window", "new", "w"), ("block", "close", "block:new")])
            self.did.clear()
            self.panes.append(("block:users", "window:new"))  # which is the worker's can't be told
            self.assertEqual(self.revive(), [("window", "new", "w")])

    def test_revive_closes_no_pane_that_runs_a_program(self):
        # Rex gave the tab new IDs, and resumed the worker there itself.
        self.panes[0], self.process = ("block:new", "window:new"), SPAWNED
        with mock.patch.object(self.ra, "pane_alive", lambda m: False):
            self.assertEqual(self.revive(), [("window", "new", "w")])

    def test_a_dry_run_of_revive_changes_nothing(self):
        def files():
            return {f: open(os.path.join(self.d, f)).read() for f in os.listdir(self.d)}
        before = files()
        self.assertEqual(self.revive(dry_run=True), [])
        self.assertEqual(files(), before)


if __name__ == "__main__":
    unittest.main()
