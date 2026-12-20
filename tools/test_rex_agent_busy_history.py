"""Tests that a task history `musterd` answers busy (exit 5: its pages wait for a turn, GitHub
#464) is read again, and that one that stays busy is unknown, never a lost lease (GitHub #495),
as `muster run` treats it. Muster is never called: its answers are faked. The script is loaded
as a module with HOME and REX_AGENT_HOME in a temporary folder
(test_rex_agent_codex_launch.Base)."""

import json
import subprocess
import unittest
from unittest import mock

import test_rex_agent_codex_launch as launch

TOKEN = "claim-token-for-tests"
NAME = "w-busy"
TASK = "p-7"


def done(code, out="", err=""):
    return subprocess.CompletedProcess([], code, out, err)


def history(actor):
    """`muster --json show TASK --events` of a task ACTOR closed."""
    return done(0, json.dumps({"task": {"status": "closed"},
                               "events": [{"verb": "closed", "actor": {"agent": actor}}]}))


BUSY = done(5, err='{"code": 5, "detail": "too many task lists or histories at once"}')
LOST = done(4, err='{"code": 4, "detail": "you no longer hold p-7"}')


class BusyHistoryTest(launch.Base):
    def setUp(self):
        super().setUp()
        self.d, self.meta = self.run_dir(NAME, agent="claude")
        self.ra.write_claim(self.d, {"agent": NAME, "task": TASK, "token": TOKEN,
                                     "project": "p", "epoch": 1, "lease": "15m",
                                     "muster_bin": "/bin/muster"})
        self.shows = []  # the answers `muster show` gives, in turn; the last is repeated
        self.asked = 0
        self.renew_answer = LOST  # the claim is over
        self.pushed = []
        for patch in (
                mock.patch.object(self.ra, "muster", self.fake_muster),
                mock.patch.object(self.ra, "push_to_orchestrator",
                                  lambda d, meta, text: self.pushed.append(text)),
                mock.patch.object(self.ra, "MUSTER_BUSY_PAUSE", 0, create=True)):
            patch.start()
            self.addCleanup(patch.stop)

    def fake_muster(self, args, **kwargs):
        if "show" not in args:
            return self.renew_answer  # renew and close
        self.asked += 1
        return self.shows.pop(0) if len(self.shows) > 1 else self.shows[0]

    def claim(self):
        return self.ra.read_json(self.d + "/muster.json")

    def test_a_busy_history_is_read_again(self):
        self.shows = [BUSY, BUSY, history("mac:" + NAME)]
        self.assertEqual(self.ra.muster_renew(self.d, "keeper"), 4)
        self.assertTrue(self.claim()["ended"]["by_worker"])
        self.assertEqual(self.pushed, [], "the worker closed its own task")
        self.assertEqual(self.ra.lost_notice(self.d), "")

    def test_a_history_that_stays_busy_is_not_a_lost_lease(self):
        self.shows = [BUSY]
        # Busy, so tried again at the next hook or timer: not exit 4, which ends the keeper.
        self.assertEqual(self.ra.muster_renew(self.d, "keeper"), 5)
        self.assertEqual(self.asked, 3)
        self.assertNotIn("ended", self.claim())
        self.assertEqual(self.pushed, [])
        self.assertEqual(self.ra.lost_notice(self.d), "")
        # The next renewal asks again, and hears that another agent took the task.
        self.shows = [history("pc:other")]
        self.assertEqual(self.ra.muster_renew(self.d, "keeper"), 4)
        self.assertEqual(self.claim()["ended"]["how"], "lost")
        self.assertEqual(len(self.pushed), 1)

    def test_a_resume_with_a_busy_history_is_asked_again(self):
        # `close` released the claim; `resume` renews all the same, and can't tell who ended it.
        self.ra.update_claim(self.d, ended={"how": "released", "at": 1})
        self.shows = [BUSY]
        self.assertEqual(self.ra.muster_renew(self.d, "resume", even_ended=True), 5)
        self.assertEqual(self.ra.lost_notice(self.d), "")
        self.assertEqual(self.pushed, [])
        # The worker's next prompt asks again, and hears that another agent has the task.
        self.asked = 0
        self.shows = [history("pc:other")]
        self.assertEqual(self.ra.muster_renew(self.d, "prompt"), 4)
        self.assertEqual(self.asked, 1)
        self.assertIn("Stop working on it", self.ra.lost_notice(self.d))
        self.assertEqual(len(self.pushed), 1)

    def test_a_resume_that_got_no_answer_is_asked_again(self):
        # A resume straight after a restart can find the server busy (5) or the network not
        # up yet (6): the claim rex-agent gave back stays unsettled until a hook hears.
        for code in (5, 6):
            with self.subTest(code=code):
                self.ra.update_claim(self.d, ended={"how": "released", "at": 1})
                self.renew_answer = done(code, err='{"code": %d, "detail": "no answer"}' % code)
                self.shows = [history("pc:other")]
                self.assertEqual(self.ra.muster_renew(self.d, "resume", even_ended=True), code)
                self.assertEqual(self.ra.lost_notice(self.d), "")
                # The keeper leaves an ended claim alone; the worker's next prompt asks.
                self.assertIsNone(self.ra.muster_renew(self.d, "keeper"))
                self.renew_answer = LOST
                self.assertEqual(self.ra.muster_renew(self.d, "prompt"), 4)
                self.assertIn("Stop working on it", self.ra.lost_notice(self.d))

    def test_giving_back_with_a_busy_history_says_it_is_unknown(self):
        self.shows = [BUSY]
        said = self.ra.muster_give_back(self.d, "close", report="done\n")
        self.assertNotIn("ended", self.claim())
        self.assertIn("muster show %s --events" % TASK, said)
        self.assertNotIn("no longer", said)
        # Not "couldn't", which would say the task stays in progress.
        self.assertFalse(said.startswith("couldn't"), said)


if __name__ == "__main__":
    unittest.main()
