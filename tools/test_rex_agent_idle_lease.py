"""Tests that a worker idle between turns, its work done and waiting for its audit and merge,
keeps its lease without being woken (GitHub #351). rex-agent renews the claim itself: its lease
keeper while the worker's pane runs it, and also when musterd pushes a `lease_expiring` or
`expired` notice about the worker's own task, which then never reaches the worker. A prompt
hook leaves out a lease notice its own renewal has answered. A dead worker gets no renewal, so
its lease still lapses and the task can be recovered. Muster and Rex are never called: the
renewal, the liveness look and the delivery are faked. The script is loaded as a module with
HOME and REX_AGENT_HOME in a temporary folder (test_rex_agent_codex_launch.Base)."""

import argparse
import json
import os
import subprocess
import sys
import time
import unittest
from unittest import mock

import test_rex_agent_codex_launch as launch

TOKEN = "claim-token-for-tests"
NAME = "w-idle"
TASK = "p-7"


class Base(launch.Base):
    def setUp(self):
        super().setUp()
        self.d, self.meta = self.run_dir(NAME, agent="claude")
        self.ra.write_claim(self.d, {"agent": "mac:" + NAME, "task": TASK, "token": TOKEN,
                                     "project": "p", "epoch": 1, "lease": "15m",
                                     "lease_until": "2026-12-13T05:53:48Z",
                                     "muster_bin": "/bin/muster"})
        self.ra.set_status(self.d, "done")
        self.renewals = []
        self.renew_code = 0
        self.liveness = "alive"
        self.sent = []

    def fake_renew(self, d, why, even_ended=False):
        self.renewals.append(why)
        if self.renew_code == 0:
            self.ra.update_claim(d, renewed=time.time())
        return self.renew_code

    def patched(self):
        """The fakes every test runs under."""
        return [mock.patch.object(self.ra, "muster_renew", self.fake_renew),
                mock.patch.object(self.ra, "worker_liveness", lambda name, meta: self.liveness),
                mock.patch.object(self.ra, "ensure_lease_keeper", lambda d, name: False)]

    def tell(self, text):
        """`rex-agent tell` of a push from musterd: what it says, with SENT the text delivered."""
        def send(t):
            self.sent.append(t)
            return "%s: delivered to its pane" % NAME
        with self.patched()[0], self.patched()[1], self.patched()[2]:
            return self.ra.tell_notices(NAME, text, send)


class PushedLeaseNoticeTest(Base):
    def test_an_idle_live_workers_lease_notice_is_answered_by_renewing_not_delivered(self):
        note = self.tell("[muster #41] %s: the lease ends in 4m" % TASK)
        self.assertEqual(self.renewals, ["lease notice"])
        self.assertEqual(self.sent, [], "the worker is not woken")
        self.assertIn("answered", note)
        self.assertEqual(self.ra.load_status(self.d).get("state"), "done")
        # Recorded as delivered: the prompt hook's inbox and a repeated push drop it.
        with self.ra.NoticeLog(NAME) as seen:
            self.assertTrue(seen.seen(41))
        self.tell("[muster #41] %s: the lease ends in 4m" % TASK)
        self.assertEqual(self.sent, [])

    def test_an_expired_notice_revives_the_claim_quietly(self):
        self.tell("[muster #42] %s: the claim expired" % TASK)
        self.assertEqual(self.renewals, ["lease notice"])
        self.assertEqual(self.sent, [])

    def test_other_notices_in_the_same_push_are_still_delivered(self):
        self.tell("[muster #43] %s: the lease ends in 4m\n"
                  "[muster #44] %s: another agent added a note" % (TASK, TASK))
        self.assertEqual(self.sent, ["[muster #44] %s: another agent added a note" % TASK])

    def test_a_dead_workers_notice_is_delivered_and_nothing_renews(self):
        # Its lease lapses and the reaper gives the task back, so it can be recovered.
        for number, liveness in ((45, "dead"), (50, "unknown")):
            self.liveness, self.sent = liveness, []
            self.tell("[muster #%d] %s: the lease ends in 4m" % (number, TASK))
            self.assertEqual(self.renewals, [], liveness)
            self.assertEqual(len(self.sent), 1, liveness)

    def test_a_renewal_that_fails_delivers_the_notice(self):
        self.renew_code = 4
        self.tell("[muster #46] %s: the lease ends in 4m" % TASK)
        self.assertEqual(self.renewals, ["lease notice"])
        self.assertEqual(len(self.sent), 1)

    def test_a_notice_about_another_task_or_a_closed_worker_is_delivered(self):
        self.tell("[muster #47] p-8: the lease ends in 4m")
        self.ra.set_status(self.d, "closed")
        self.tell("[muster #48] %s: the lease ends in 4m" % TASK)
        self.assertEqual(self.renewals, [])
        self.assertEqual(len(self.sent), 2)

    def test_a_given_back_claim_is_not_renewed(self):
        self.ra.update_claim(self.d, ended={"how": "released"})
        self.tell("[muster #49] %s: the claim expired" % TASK)
        self.assertEqual(self.renewals, [])
        self.assertEqual(len(self.sent), 1)


class GreenStepTest(Base):
    """musterd's side of the wording is pinned by muster-core's `a_check_that_passed_tells_the_
    holder_once` and `a_step_notice_says_each_way_a_run_moves_or_ends`: these lines are theirs."""

    GREEN = "[muster #%d] " + TASK + " pr: ci \u2192 audit (head 3f2a1c9)"

    def test_a_check_that_passed_stays_in_the_inbox_and_the_worker_isnt_woken(self):
        for number, line in ((61, self.GREEN % 61),
                             (62, "[muster #62] %s pr: ci \u2192 done (head 3f2a1c9)" % TASK),
                             (63, "[muster #63] %s pr: ci \u2192 audit" % TASK)):
            note = self.tell(line)
            self.assertEqual(self.sent, [], line)
            self.assertIn("left in its inbox", note)
            # Not recorded as delivered, or the prompt hook would leave it out.
            with self.ra.NoticeLog(NAME) as seen:
                self.assertFalse(seen.seen(number), line)
        with open(os.path.join(self.d, "events.log")) as f:
            self.assertIn("notice #61 left in its inbox", f.read())
        notice = {"number": 61, "kind": "step", "task": TASK, "created_at": "2026-12-30T10:00:00Z",
                  "summary": "%s pr: ci \u2192 audit (head 3f2a1c9)" % TASK}
        done = subprocess.CompletedProcess([], 0, json.dumps({"notices": [notice]}), "")
        with mock.patch.object(self.ra, "muster", lambda *a, **k: done):
            lines = self.ra.muster_inbox(self.d, "prompt")
        self.assertEqual(lines, ["#61 step %s pr: ci \u2192 audit (head 3f2a1c9)" % TASK])

    def test_every_other_step_line_wakes_it(self):
        for what in ("ci failed \u2192 build (head 3f2a1c9): clippy fails",
                     "audit reset \u2192 ci (head 3f2a1c9)",
                     "audit restarted (head 3f2a1c9)",
                     "breached at ci (head 3f2a1c9)",
                     "detached at ci (head 3f2a1c9): by hand",
                     "abandoned at ci (head 3f2a1c9)",
                     "ci \u2192 audit (head 3f2a1c9): with a reason"):
            line = "[muster #70] %s pr: %s" % (TASK, what)
            self.sent = []
            with mock.patch.object(self.ra.NoticeLog, "seen", lambda *a: False):
                self.tell(line)
            self.assertEqual(self.sent, [line])

    def test_a_step_of_another_task_or_without_a_live_claim_is_delivered(self):
        # An orchestrator subscribed to `step`, or a worker that gave its task back.
        other = "[muster #71] p-8 pr: ci \u2192 audit (head 3f2a1c9)"
        self.tell(other)
        self.ra.update_claim(self.d, ended={"how": "released"})
        self.tell(self.GREEN % 72)
        self.assertEqual(self.sent, [other, self.GREEN % 72])

    def test_the_rest_of_the_same_push_is_delivered(self):
        added = "[muster #74] %s: another agent added a note" % TASK
        note = self.tell("\n".join([self.GREEN % 73, added,
                                    "[muster #75] %s: the lease ends in 4m" % TASK]))
        self.assertEqual(self.sent, [added])
        self.assertEqual(self.renewals, ["lease notice"])
        self.assertIn("#73 left in its inbox", note)
        with self.ra.NoticeLog(NAME) as seen:
            self.assertEqual([seen.seen(n) for n in (73, 74, 75)], [False, True, True])


class PromptInboxTest(Base):
    def inbox(self, notices):
        out = '{"notices": %s}' % json.dumps(notices)
        done = subprocess.CompletedProcess([], 0, out, "")
        with mock.patch.object(self.ra, "muster", lambda *a, **k: done):
            return self.ra.muster_inbox(self.d, "prompt")

    def notice(self, number, kind, created, task=TASK):
        return {"number": number, "kind": kind, "task": task, "created_at": created,
                "summary": "%s: something" % task}

    def test_a_lease_notice_the_hooks_renewal_answered_is_left_out(self):
        # The hook renewed at 05:39:10; the warning was written at 05:38:48.
        renewed = self.ra.iso_epoch("2026-12-13T05:39:10Z")
        self.ra.update_claim(self.d, renewed=renewed)
        lines = self.inbox([
            self.notice(1, "lease_expiring", "2026-12-13T05:38:48.835371767Z"),
            self.notice(2, "expired", "2026-12-13T05:30:00Z"),
            self.notice(3, "note_added", "2026-12-13T05:38:00Z"),
            self.notice(4, "lease_expiring", "2026-12-13T05:38:00Z", task="p-8"),
            self.notice(5, "lease_expiring", "2026-12-13T05:40:00Z"),
        ])
        self.assertEqual([l.split()[0] for l in lines], ["#3", "#4", "#5"])

    def test_nothing_is_left_out_without_a_renewal(self):
        lines = self.inbox([self.notice(1, "lease_expiring", "2026-12-13T05:38:48Z")])
        self.assertEqual(len(lines), 1)

    def test_iso_epoch_reads_musters_nanoseconds(self):
        self.assertAlmostEqual(self.ra.iso_epoch("1970-01-01T00:01:00.5Z"), 60.5)
        self.assertEqual(self.ra.iso_epoch("2026-12-13T05:38:48.835371767Z") // 1, 1797140328)
        self.assertIsNone(self.ra.iso_epoch("yesterday"))


class LeaseKeeperTest(Base):
    def keep_once(self):
        logged = []
        with self.patched()[0], self.patched()[1], \
                mock.patch.object(self.ra, "keeper_pid", lambda d, name: os.getpid()), \
                mock.patch.object(self.ra, "find_hand_claims", lambda d, log: (set(), True)), \
                mock.patch.object(self.ra, "deliver", side_effect=AssertionError("woken")), \
                mock.patch.object(self.ra, "paste_into_pane", side_effect=AssertionError("woken")):
            leave = self.ra.lease_keep_once(self.d, NAME, logged.append)
        return leave, logged

    def test_an_idle_worker_is_renewed_without_a_turn(self):
        leave, _ = self.keep_once()
        self.assertFalse(leave)
        self.assertEqual(self.renewals, ["keeper"])
        self.assertEqual(self.ra.load_status(self.d).get("state"), "done")

    def test_a_dead_worker_is_not_renewed(self):
        self.liveness = "dead"
        with mock.patch.object(self.ra, "muster_release_dead", lambda *a: False):
            leave, logged = self.keep_once()
        self.assertFalse(leave)
        self.assertEqual(self.renewals, [])
        self.assertIn("looks dead", logged[-1])

    def test_a_failing_turn_doesnt_end_the_keeper(self):
        turns, logged = [], []

        def once(d, name, log):
            turns.append(1)
            if len(turns) == 1:
                raise OSError("rex went away")
            return True

        with mock.patch.object(self.ra, "keeper_pid", lambda d, name: None), \
                mock.patch.object(self.ra.time, "sleep", lambda s: None), \
                mock.patch.object(self.ra, "lease_keep_once", once), \
                mock.patch("builtins.print", lambda *a, **k: logged.append(a[0])):
            self.ra.cmd_lease_keep(argparse.Namespace(name=NAME))
        self.assertEqual(len(turns), 2, "it went on after the failure")
        self.assertTrue(any("this turn failed" in l and "rex went away" in l for l in logged))

    def test_a_keeper_is_found_whatever_columns_says(self):
        # Claude Code runs its hooks with COLUMNS set to the pane's width, and a keeper started
        # by a hook inherits it. procps `ps` cut `-o command=` to that width, so in a pane
        # narrower than the keeper's command line neither the hook nor the keeper found it:
        # each keeper left after one period ("another keeper took over") and the claim went
        # unkept between turns (m-graph-fields, muster-147, on the PC, 2026-12-13).
        name = "w-" + "n" * 40
        keeper = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)", "lease-keep", name])
        try:
            with open(os.path.join(self.d, "lease-keeper.pid"), "w") as f:
                f.write("%d\n" % keeper.pid)
            with mock.patch.dict(os.environ, {"COLUMNS": "40"}):
                self.assertEqual(self.ra.keeper_pid(self.d, name), keeper.pid)
            self.assertIsNone(self.ra.keeper_pid(self.d, "w-other"))
        finally:
            keeper.kill()
            keeper.wait()


if __name__ == "__main__":
    unittest.main()
