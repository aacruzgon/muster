"""Tests that rex-agent keeps the claims a worker makes by hand (muster-1064), as it keeps the
worker's own: its lease keeper finds them, renews them while the worker lives and gives them back
after two "dead" looks, and `close` gives them back too. One that the worker released is never
renewed or claimed again. Muster is a fake server in memory and Rex is never called. The script is
loaded as a module with HOME and REX_AGENT_HOME in a temporary folder
(test_rex_agent_codex_launch.Base)."""

import argparse
import contextlib
import io
import json
import os
import stat
import time
import unittest
from unittest import mock

import test_rex_agent_codex_launch as launch
import test_rex_agent_retask as retask

NAME = "w-hand"


def rfc3339(seconds):
    return time.strftime("%Y-%m-%dT%H:%M:%S.123456789Z", time.gmtime(seconds))


class Muster(retask.Muster):
    """retask's fake musterd, with `muster list --mine` and each claim's epoch."""

    def __init__(self, clock):
        super().__init__()
        self.clock = clock
        self.tasks = {"p-1": self.task("in_progress", NAME, "token-one"), "p-2": self.task("open"),
                      "q-3": self.task("open")}
        self.tasks["p-1"].update(epoch=1, claimed_at=rfc3339(clock()))
        self.leases = []           # the --lease of each claim and renewal
        self.after_list = None     # run once a list is read, as the worker would meanwhile
        self.slow = set()          # verbs that use up the time they are given, and get no answer
        self.waited = []           # the time each of those was given

    def __call__(self, args, agent=None, **kw):
        kw.pop("cwd", None)
        a = [x for x in args if x != "--json"]
        if a[0] == "--project":
            a = a[2:]
        if a[0] in self.slow:  # as `muster` is killed once its time is up
            self.waited.append(kw.get("timeout", 0))
            time.sleep(min(kw.get("timeout", 0), 1))
            return retask.subprocess.CompletedProcess(args, 6, "", "timed out")
        if "--lease" in a:
            self.leases.append((a[0], a[1], a[a.index("--lease") + 1]))
        if a[0] != "list" or "list" in self.down:
            got = super().__call__(a, agent=agent, **kw)
            t = self.tasks.get(a[1]) if len(a) > 1 else None
            if a[0] == "claim" and got.returncode == 0:
                answer = json.loads(got.stdout)
                if answer["repeat"] == "new":
                    t.update(epoch=t.get("epoch", 0) + 1, claimed_at=rfc3339(self.clock()),
                             token="%s-%d" % (t["token"], t.get("epoch", 0) + 1))
                got.stdout = json.dumps(dict(answer, token=t["token"], epoch=t["epoch"]))
            return got
        self.calls.append(("list", None, agent, None, None))
        mine = [{"id": tid, "status": t["status"],
                 "claim": {"agent": "mac:" + agent, "epoch": t["epoch"],
                           "claimed_at": t["claimed_at"]}}
                for tid, t in self.tasks.items() if t["holder"] == agent]
        if self.after_list:
            after, self.after_list = self.after_list, None
            after()
        return retask.subprocess.CompletedProcess(args, 0, json.dumps({"tasks": mine}), "")

    def of(self, verb, tid):
        return [c for c in self.calls if c[:2] == (verb, tid)]


class Base(launch.Base):
    def setUp(self):
        super().setUp()
        self.now = time.time()
        self.muster = Muster(lambda: self.now)
        self.liveness = "alive"
        self.told, self.started = [], []
        self.d, self.meta = self.run_dir(NAME, agent="claude")
        self.ra.write_claim(self.d, {"agent": NAME, "task": "p-1", "token": "token-one",
                                     "project": "p", "epoch": 1, "lease": "15m",
                                     "lease_until": "2027-01-01T00:00:00Z",
                                     "muster_bin": "/bin/muster"})
        self.ra.set_status(self.d, "working")
        self.keeper = os.getpid()
        for target, name, value in (
                (self.ra, "muster", self.muster),
                (self.ra, "muster_bin", lambda: "/bin/muster"),
                (self.ra.time, "time", lambda: self.now),
                (self.ra, "worker_liveness", lambda name, meta: self.liveness),
                (self.ra, "pane_gone",
                 lambda d, meta, grace=None: (self.liveness == "dead", meta)),
                (self.ra, "start_lease_keeper", lambda d, name: self.started.append(name)),
                (self.ra, "keeper_pid", lambda d, name: self.keeper),
                (self.ra, "push_to_orchestrator", lambda d, meta, text: self.told.append(text))):
            patch = mock.patch.object(target, name, value)
            patch.start()
            self.addCleanup(patch.stop)
        env = mock.patch.dict(os.environ)  # hooks set MUSTER_*
        env.start()
        self.addCleanup(env.stop)

    def worker(self, verb, tid, token=None):
        """The worker's own `muster VERB TID`, which rex-agent doesn't see: its answer. Not among
        the calls the tests look at."""
        calls, self.muster.calls = self.muster.calls, []
        p = self.muster([verb, tid], agent=NAME, token=token or self.muster.tasks[tid]["token"])
        self.muster.calls = calls
        self.assertEqual(p.returncode, 0, p.stderr)
        return json.loads(p.stdout)

    def turn(self, seconds=300):
        """The keeper's next turn, SECONDS later: whether it leaves. What it did is in CALLS."""
        self.now += seconds
        self.muster.calls, self.muster.leases, self.logged = [], [], []
        return self.ra.lease_keep_once(self.d, NAME, self.logged.append)

    def kept(self):
        return sorted(self.ra.kept_claims(self.d))

    def holder(self, tid):
        return self.muster.tasks[tid]["holder"]

    def end_own_task(self):
        self.muster.close("p-1")
        self.ra.end_claim(self.d, self.ra.live_claim(self.d), "closed")

    def hook(self, event, **data):
        os.environ["REX_AGENT_RUN"] = self.d
        out = io.StringIO()
        with mock.patch.object(self.ra.sys, "stdin", io.StringIO(json.dumps(data))), \
                contextlib.redirect_stdout(out):
            self.ra.cmd_hook(argparse.Namespace(event=event))
        return out.getvalue()


class LiveWorkerTest(Base):
    def test_a_claim_made_by_hand_is_renewed_every_turn_beside_the_workers_own(self):
        token = self.worker("claim", "p-2")["token"]
        self.assertFalse(self.turn())
        self.assertEqual(self.kept(), ["p-2"])
        # Taken up by a claim that renews it: the same token, so the worker's stays good.
        self.assertEqual(self.muster.leases, [("renew", "p-1", "15m"), ("claim", "p-2", "15m")])
        self.assertEqual(self.muster.tasks["p-2"]["token"], token)
        for _ in range(2):
            self.assertFalse(self.turn())
            self.assertEqual(self.muster.leases, [("renew", "p-1", "15m"), ("renew", "p-2", "15m")])
            self.assertEqual(self.muster.of("renew", "p-2"), [("renew", "p-2", NAME, token, None)])
        self.assertEqual(self.ra.read_json(os.path.join(self.d, "muster.json"))["task"], "p-1")
        mode = os.stat(os.path.join(self.d, self.ra.KEPT_CLAIMS)).st_mode
        self.assertEqual(stat.S_IMODE(mode), 0o600, "it holds tokens")
        self.assertNotIn(token, "\n".join(self.logged))

    def test_a_claim_made_after_the_workers_own_task_ended_is_kept_too(self):
        self.end_own_task()
        self.assertFalse(self.turn(), "the worker is in a turn, in which it may claim a task")
        self.worker("claim", "q-3")
        self.ra.set_status(self.d, "done")
        self.assertFalse(self.turn(), "the worker holds a task")
        self.assertFalse(self.turn())
        self.assertEqual(len(self.muster.of("renew", "q-3")), 1)

    def test_the_keeper_leaves_an_idle_worker_that_holds_nothing(self):
        self.end_own_task()
        self.ra.set_status(self.d, "done")
        self.muster.down = {"list"}
        self.assertFalse(self.turn(), "Muster didn't say what the worker holds")
        self.muster.down = set()
        self.assertTrue(self.turn())
        self.keeper = None
        self.assertFalse(self.ra.ensure_lease_keeper(self.d, NAME))
        # Its next turn has one again, from the prompt's hook.
        self.hook("prompt")
        self.assertEqual(self.started, [NAME])

    def test_a_turn_that_begins_as_the_keeper_leaves_keeps_it(self):
        self.end_own_task()
        self.ra.set_status(self.d, "done")
        pid_file = os.path.join(self.d, "lease-keeper.pid")
        self.ra.write_atomic(pid_file, "1\n")
        unlink = os.unlink

        def begins(path, *a, **k):
            unlink(path, *a, **k)
            if path == pid_file:
                self.ra.set_status(self.d, "working")

        with mock.patch.object(self.ra.os, "unlink", begins):
            self.assertFalse(self.turn())
        with open(pid_file) as f:
            self.assertEqual(f.read(), "%d\n" % os.getpid())

    def test_a_keeper_that_died_is_started_again_for_a_claim_made_by_hand(self):
        self.worker("claim", "p-2")
        self.turn()
        self.end_own_task()
        self.ra.set_status(self.d, "done")
        self.keeper = None
        self.assertTrue(self.ra.ensure_lease_keeper(self.d, NAME))
        self.ra.set_status(self.d, "exited")
        self.assertFalse(self.ra.ensure_lease_keeper(self.d, NAME))

    def test_known_claims_are_renewed_when_muster_gives_no_list(self):
        self.worker("claim", "p-2")
        self.turn()
        self.muster.down = {"list"}
        self.assertFalse(self.turn())
        self.assertEqual(len(self.muster.of("renew", "p-2")), 1)
        self.assertEqual(self.kept(), ["p-2"])

    def test_a_renewal_without_an_answer_is_tried_again(self):
        self.worker("claim", "p-2")
        self.turn()
        self.muster.down = {"renew"}
        self.turn()
        self.muster.down = set()
        self.turn()
        self.assertEqual(len(self.muster.of("renew", "p-2")), 1)

    def test_a_claim_from_before_the_worker_was_spawned_isnt_kept(self):
        # An earlier worker of the same name made it: its lease has to run out.
        self.worker("claim", "p-2")
        self.muster.tasks["p-2"]["claimed_at"] = rfc3339(self.now - 3600)
        self.turn()
        self.assertEqual(self.muster.leases, [("renew", "p-1", "15m")])
        self.assertEqual(self.kept(), [])

    def test_a_task_the_worker_is_retasked_to_is_renewed_as_its_own_only(self):
        claim = self.worker("claim", "p-2")
        self.turn()
        self.muster.close("p-1")
        self.ra.write_claim(self.d, self.ra.claim_record(claim, NAME, "15m"))
        self.turn()
        self.assertEqual(len(self.muster.of("renew", "p-2")), 1)
        self.assertEqual(self.kept(), [])


class EndedByTheWorkerTest(Base):
    def test_a_claim_the_worker_released_is_not_renewed_or_taken_again(self):
        self.worker("claim", "p-2")
        self.turn()
        self.worker("release", "p-2")
        self.assertFalse(self.turn())  # exit 4: forgotten
        self.assertEqual(self.kept(), [])
        for _ in range(2):
            self.turn()
            self.assertEqual(self.muster.leases, [("renew", "p-1", "15m")])
        self.assertEqual((self.muster.tasks["p-2"]["status"], self.told), ("open", []))

    def test_one_released_while_the_keeper_looks_is_given_back_at_once(self):
        # Between the list and the claim that would take it up, which then makes a new claim.
        self.worker("claim", "p-2")
        self.muster.after_list = lambda: self.worker("release", "p-2")
        self.turn()
        self.assertEqual((self.holder("p-2"), self.muster.tasks["p-2"]["status"]), (None, "open"))
        self.assertEqual(self.kept(), [])

    def lost_answer(self):
        """The keeper's next turn, in which the answers to its claims are lost."""
        real = self.muster

        def lost(args, **kw):
            p = real(args, **kw)
            return retask.subprocess.CompletedProcess(args, 6, "", "no answer") if "claim" in args \
                else p

        with mock.patch.object(self.ra, "muster", lost):
            self.turn()

    def test_one_released_while_the_keeper_looks_is_given_up_though_its_answer_was_lost(self):
        self.worker("claim", "p-2")
        self.muster.after_list = lambda: self.worker("release", "p-2")
        self.lost_answer()
        self.assertEqual(self.holder("p-2"), NAME, "the keeper's own claim")
        for _ in range(2):
            self.turn()
            self.assertEqual(self.muster.of("renew", "p-2"), [])
        self.assertEqual(self.holder("p-2"), None)
        self.assertFalse(any(self.ra.read_kept(self.d).values()))

    def test_one_still_held_is_kept_though_the_answer_was_lost(self):
        self.worker("claim", "p-2")
        self.lost_answer()
        self.turn()
        self.turn()
        self.assertEqual((len(self.muster.of("renew", "p-2")), self.holder("p-2")), (1, NAME))

    def test_one_given_back_and_claimed_anew_later_is_kept_though_an_answer_was_lost(self):
        self.worker("claim", "p-2")
        self.lost_answer()
        self.worker("release", "p-2")
        self.turn()  # it isn't held: what was lost no longer matters
        self.worker("claim", "p-2")
        self.turn()
        self.turn()
        self.assertEqual((len(self.muster.of("renew", "p-2")), self.holder("p-2")), (1, NAME))

    def test_one_claimed_again_is_kept_with_its_new_token(self):
        first = self.worker("claim", "p-2")["token"]
        self.turn()
        self.worker("release", "p-2")
        again = self.worker("claim", "p-2")["token"]
        self.assertNotEqual(first, again)
        self.turn()
        self.turn()
        self.assertEqual([c[3] for c in self.muster.of("renew", "p-2")], [again])


class GivenUpTest(Base):
    """A claim that nobody works on, whose release got no answer: released again at each turn of the
    keeper, and never renewed, or it would be held until the worker ends."""

    def test_one_given_up_as_the_keeper_looks_is_released_later(self):
        self.worker("claim", "p-2")

        def meanwhile():
            self.worker("release", "p-2")
            self.muster.down = {"release"}

        self.muster.after_list = meanwhile
        self.turn()
        self.assertEqual(self.holder("p-2"), NAME)
        self.assertFalse(self.turn())
        self.assertEqual(self.muster.leases, [("renew", "p-1", "15m")])
        self.assertEqual(self.holder("p-2"), NAME)
        self.muster.down = set()
        self.assertFalse(self.turn())
        self.assertEqual(self.muster.leases, [("renew", "p-1", "15m")])
        self.assertEqual((self.holder("p-2"), self.kept()), (None, []))

    def test_it_isnt_told_to_the_worker_as_one_it_claimed(self):
        self.muster.down = {"release"}
        self.worker_gives_up("p-2")
        self.end_own_task()
        self.liveness = "dead"
        self.turn()
        self.muster.down = set()
        self.assertTrue(self.turn())
        self.assertEqual(self.holder("p-2"), None)
        self.assertEqual(self.hook("prompt"), "")

    def test_it_stays_given_up_when_the_keeper_was_taking_it_up_meanwhile(self):
        # A retask fails after the keeper has claimed the task, before it writes that down.
        self.worker("claim", "p-2")
        record = self.ra.claim_record

        def given_up_first(*a):
            claim = record(*a)
            self.muster.down = {"release"}
            self.ra.give_up_claim(self.d, "p-2", claim)
            return claim

        with mock.patch.object(self.ra, "claim_record", given_up_first):
            self.turn()
        self.muster.down = set()
        self.turn()
        self.assertEqual(self.muster.leases, [("renew", "p-1", "15m")])
        self.assertEqual(self.holder("p-2"), None)

    def test_a_new_claim_by_the_worker_isnt_taken_for_the_one_given_up(self):
        self.muster.down = {"release"}
        self.worker_gives_up("p-2")
        self.muster.down = set()
        self.worker("release", "p-2")  # as when it had gone through, and only its answer was lost
        self.worker("claim", "p-2")
        self.turn()
        self.turn()
        self.assertEqual(len(self.muster.of("renew", "p-2")), 1)
        self.assertEqual(self.holder("p-2"), NAME)

    def worker_gives_up(self, tid):
        claim = self.ra.claim_record(self.worker("claim", tid), NAME, "15m")
        self.assertEqual(self.ra.give_up_claim(self.d, tid, claim).returncode, 6)


class RetaskTest(retask.Base):
    def setUp(self):
        super().setUp()
        self.fake = Muster(time.time)
        del self.fake.tasks["q-3"]
        self.fake.tasks["p-1"]["holder"] = retask.NAME
        patch = mock.patch.object(self.ra, "muster", self.fake)
        patch.start()
        self.addCleanup(patch.stop)

    def turns(self, n):
        self.keeper = os.getpid()
        self.fake.leases = []
        for _ in range(n):
            self.assertFalse(self.ra.lease_keep_once(self.d, retask.NAME, lambda text: None))
        return [x for x in self.fake.leases if x[1] == "p-1"]

    def test_the_old_task_isnt_kept_when_its_release_got_no_answer(self):
        self.fake.down = {"release"}
        got, code, err = self.retask(release=True)
        self.assertEqual(code, 0, err)
        self.assertIn("couldn't release", got["previous"]["claim"])
        self.assertEqual(self.turns(2), [])
        self.assertEqual(self.fake.tasks["p-1"]["holder"], retask.NAME)
        self.fake.down = set()
        self.assertEqual(self.turns(1), [])
        self.assertEqual(self.fake.tasks["p-1"]["holder"], None)

    def test_nor_when_the_retask_was_cut_off_before_the_release(self):
        with mock.patch.object(self.ra, "deliver", side_effect=KeyboardInterrupt), \
                self.assertRaises(KeyboardInterrupt):
            self.retask(release=True)
        self.assertEqual(self.turns(1), [])
        self.assertEqual(self.fake.tasks["p-1"]["holder"], None)
        self.assertEqual(self.fake.tasks["p-2"]["holder"], retask.NAME)

    def test_nor_is_the_new_task_when_the_retask_failed_and_its_release_got_no_answer(self):
        # One outage stops both the brief and the release of the claim just made.
        fake = self.fake

        def muster(args, **kw):
            p = fake(args, **kw)
            if "claim" in args:
                fake.down = {"show", "release"}
            return p

        with mock.patch.object(self.ra, "muster", muster):
            self.assertNotEqual(self.retask(release=True)[1], 0)
        self.assertEqual(fake.tasks["p-2"]["holder"], retask.NAME)
        fake.down = set()
        self.turns(2)
        self.assertEqual([x for x in fake.leases if x[1] == "p-2"], [])
        self.assertEqual(fake.tasks["p-2"]["holder"], None)
        self.assertEqual(fake.tasks["p-1"]["holder"], retask.NAME)

    def retask_with(self, lose=0, then=None, **kw):
        """A retask the first LOSE answers to whose claim are lost, and THEN done once it is answered:
        its exit code and what it said."""
        fake, left = self.fake, [lose]

        def muster(args, **k):
            p = fake(args, **k)
            if "claim" in args:
                if left[0]:
                    left[0] -= 1
                    return retask.subprocess.CompletedProcess(args, 6, "", "no answer")
                if then:
                    then()
            return p

        with mock.patch.object(self.ra, "muster", muster), \
                mock.patch.object(self.ra.time, "sleep", lambda s: None):
            return self.retask(release=True, **kw)[1:]

    def nobodys(self, tid="p-2"):
        """TID, which rex-agent claimed and nobody works on, is released and never renewed."""
        self.fake.down = set()
        self.turns(2)
        self.assertEqual([x for x in self.fake.leases if x[:2] == ("renew", tid)], [])
        self.assertEqual(self.fake.tasks[tid]["holder"], None)
        self.assertFalse(self.ra.read_kept(self.d)["claiming"])

    def test_nor_when_the_first_answer_to_its_claim_was_lost(self):
        for why, then in (("no brief", lambda: self.fake.down.add("show")),
                          ("a turn began", lambda: self.ra.set_status(self.d, "working"))):
            with self.subTest(why):
                self.assertNotEqual(self.retask_with(1, then)[0], 0)
                self.nobodys()
                self.assertEqual(self.fake.tasks["p-1"]["holder"], retask.NAME)
                self.ra.set_status(self.d, "done")

    def test_nor_when_every_answer_was_lost(self):
        code, _ = self.retask_with(9)
        self.assertEqual((code, self.fake.tasks["p-2"]["holder"]), (6, retask.NAME))
        self.nobodys()

    def test_nor_when_it_failed_twice(self):
        def down():
            self.fake.down = {"show", "release"}

        for lose in (0, 9):  # given up, or only written down, as it is tried again
            with self.subTest(lose=lose):
                for then in (down, lambda: self.ra.set_status(self.d, "working")):
                    self.fake.down = set()
                    self.ra.set_status(self.d, "done")
                    self.assertNotEqual(self.retask_with(lose, then)[0], 0)
                    lose = 0
                self.nobodys()

    def test_nor_when_the_retask_was_killed_after_its_claim(self):
        # Killed: nothing of it runs any more, not even what undoes a failure.
        class Killed(BaseException):
            pass

        def killed():
            raise Killed

        with mock.patch.object(self.ra, "claim_record", lambda *a: killed()), \
                self.assertRaises(Killed):
            self.retask(release=True)
        self.assertEqual(self.fake.tasks["p-2"]["holder"], retask.NAME)
        self.fake.down = {"release"}
        self.turns(2)
        self.assertEqual([x for x in self.fake.leases if x[1] == "p-2"], [("claim", "p-2", "15m")],
                         "taken up once, for its token")
        self.nobodys()

    def test_a_claim_the_worker_made_by_hand_stays_when_the_retask_fails(self):
        for lose in (0, 1):
            with self.subTest(lose=lose):
                self.fake(["claim", "p-2"], agent=retask.NAME)
                self.assertNotEqual(self.retask_with(lose, lambda: self.fake.down.add("show"))[0], 0)
                self.fake.down = set()
                self.turns(2)
                self.assertEqual(self.fake.tasks["p-2"]["holder"], retask.NAME)

    def test_it_claims_nothing_when_muster_doesnt_say_what_the_worker_holds(self):
        self.fake.down = {"list"}
        _, code, err = self.retask(release=True)
        self.assertEqual(code, 6)
        self.assertIn("nothing changed", err)
        self.assertEqual(self.fake.tasks["p-2"]["holder"], None)
        self.assertEqual(self.ra.read_kept(self.d)["claiming"], [])

    def test_a_keeper_turn_while_it_runs_leaves_what_it_claims_alone(self):
        # Tried again after a failure whose release got no answer, too.
        def down():
            self.fake.down = {"show", "release"}

        for first in (None, down):
            with self.subTest(first=bool(first)):
                if first:
                    self.assertNotEqual(self.retask_with(0, first)[0], 0)
                    self.fake.down = set()
                code, err = self.retask_with(0, lambda: self.turns(1))
                self.assertEqual(code, 0, err)
                self.assertEqual(self.fake.tasks["p-2"]["holder"], retask.NAME)
                self.turns(2)
                self.assertEqual(self.fake.tasks["p-2"]["holder"], retask.NAME)
                self.assertFalse(any(self.ra.read_kept(self.d).values()))
                # Back to p-1, for the next round.
                self.ra.set_status(self.d, "done")
                self.assertEqual(self.retask("p-1", release=True)[1], 0)
                self.ra.set_status(self.d, "done")

    def test_a_refused_claim_leaves_nothing_written_down(self):
        self.fake.tasks["p-2"].update(status="in_progress", holder="another", token="theirs",
                                      epoch=1, claimed_at=rfc3339(time.time()))
        self.assertEqual(self.retask(release=True)[1], 3)
        self.assertEqual(self.ra.read_kept(self.d)["claiming"], [])

    def test_the_failure_says_who_releases_it(self):
        def down():
            self.fake.down = {"show", "release"}

        self.assertIn("couldn't release p-2 (unreachable); the lease keeper tries again, and its "
                      "lease ends at", self.retask_with(0, down)[1])

    def test_a_failed_retask_whose_release_went_through_leaves_nothing_to_do(self):
        self.fake.down = {"show"}
        self.assertNotEqual(self.retask(release=True)[1], 0)
        self.assertEqual(self.fake.tasks["p-2"]["holder"], None)
        self.assertEqual(self.ra.read_kept(self.d)["claims"], {})

    def test_a_task_given_back_that_it_is_retasked_to_isnt_said_to_be_lost(self):
        self.ra.change_kept(self.d, "p-2", given_back=True)
        self.assertEqual(self.retask(release=True)[1], 0)
        self.assertEqual(self.ra.claim_news(self.d), "")

    def test_a_release_that_went_through_leaves_nothing_to_do(self):
        self.assertEqual(self.retask(release=True)[1], 0)
        self.assertEqual(self.ra.read_kept(self.d)["claims"], {})


class DeadWorkerTest(Base):
    def test_it_gives_back_every_claim_after_two_looks(self):
        self.worker("claim", "p-2")
        self.turn()
        self.worker("claim", "q-3")  # which the keeper hasn't seen
        self.liveness = "dead"
        self.assertFalse(self.turn())
        self.assertEqual((self.holder("p-1"), self.holder("p-2"), self.holder("q-3")), (NAME,) * 3)
        self.assertEqual(self.muster.of("renew", "p-2"), [])
        self.assertTrue(self.turn())
        for tid in ("p-1", "p-2", "q-3"):
            self.assertEqual(self.muster.tasks[tid]["status"], "open", tid)
            [(_, _, _, _, note)] = self.muster.of("release", tid)
            self.assertIn("worker w-hand died", note)
        [told] = self.told
        for tid in ("p-1", "p-2", "q-3"):
            self.assertIn("released Muster task " + tid, told)
        self.assertEqual(self.ra.load_status(self.d)["state"], "exited")

    def test_it_gives_back_what_it_claimed_after_its_own_task_ended(self):
        self.end_own_task()
        self.worker("claim", "p-2")
        self.liveness = "dead"
        self.assertFalse(self.turn())
        self.assertEqual(self.holder("p-2"), NAME)
        self.assertTrue(self.turn())
        self.assertEqual(self.holder("p-2"), None)

    def test_an_alive_look_between_two_dead_ones_starts_over(self):
        self.end_own_task()
        self.worker("claim", "p-2")
        for self.liveness in ("dead", "alive", "dead"):
            self.assertFalse(self.turn())
        self.assertEqual(self.holder("p-2"), NAME)
        self.assertTrue(self.turn())

    def test_an_alive_look_by_status_between_two_dead_ones_starts_over(self):
        # It looks a second time before it gives anything back, and may then find the worker back.
        self.worker("claim", "p-2")
        self.turn()
        for self.liveness in ("dead", "alive", "dead"):
            self.now += 100
            self.assertFalse(self.ra.muster_release_dead(NAME, self.d, "a test"))
        self.assertEqual((self.holder("p-1"), self.holder("p-2")), (NAME, NAME))

    def test_a_resume_prompt_or_turns_end_between_two_dead_looks_starts_over(self):
        self.end_own_task()
        self.worker("claim", "p-2")
        for alive in (lambda: self.ra.muster_renew(self.d, "resume", even_ended=True),
                      lambda: self.hook("prompt"),
                      lambda: self.ra.muster_turn_report(self.d, "done")):
            self.liveness = "dead"
            self.assertFalse(self.turn())
            alive()
            self.assertFalse(self.turn(120), "given back on the first dead look since")
            self.assertEqual(self.holder("p-2"), NAME)
            alive()

    def test_a_worker_in_a_turn_that_holds_nothing_is_gone_after_two_looks(self):
        self.end_own_task()
        self.liveness = "dead"
        self.assertFalse(self.turn())
        self.assertEqual(self.ra.load_status(self.d)["state"], "working")
        self.assertTrue(self.turn())
        self.assertEqual(self.ra.load_status(self.d)["state"], "exited")

    def test_a_second_give_back_at_the_same_moment_leaves_the_worker_told(self):
        # `status` and the keeper each read the claim before either gave it back.
        self.worker("claim", "p-2")
        self.turn()
        both = self.ra.kept_claims(self.d)
        with mock.patch.object(self.ra, "kept_claims", lambda d: dict(both)):
            self.assertEqual(len(self.ra.release_hand_claims(self.d, "note", dead=True)[0]), 1)
            self.assertEqual(self.ra.release_hand_claims(self.d, "note", dead=True), ([], []))
        self.assertIn("You no longer hold p-2", self.ra.claim_news(self.d))

    def test_nothing_is_renewed_or_given_back_while_rex_cant_be_asked(self):
        self.worker("claim", "p-2")
        self.turn()
        self.liveness = "unknown"
        self.assertFalse(self.turn())
        self.assertEqual((self.muster.calls, self.holder("p-2")), ([], NAME))

    def test_one_that_cant_be_released_is_tried_again(self):
        self.worker("claim", "p-2")
        self.turn()
        self.end_own_task()
        self.liveness = "dead"
        self.turn()
        self.muster.down = {"release"}
        self.assertFalse(self.turn())
        self.assertEqual((self.kept(), self.told), (["p-2"], []))
        self.muster.down = set()
        self.assertTrue(self.turn())
        self.assertEqual((self.holder("p-2"), len(self.told)), (None, 1))

    def test_status_and_revive_give_it_back_too(self):
        self.worker("claim", "p-2")
        self.turn()
        self.end_own_task()
        self.liveness = "dead"
        self.ra.snapshot(NAME)
        self.now += 30
        self.ra.snapshot(NAME)
        self.assertEqual(self.holder("p-2"), NAME, "the looks are at least 90 seconds apart")
        self.now += 70
        said = self.ra.revive_release(NAME, self.d, argparse.Namespace(dry_run=False))
        self.assertEqual(said, "; its Muster task p-2 is given back")
        self.assertEqual(self.holder("p-2"), None)
        self.worker("claim", "q-3")
        self.ra.find_hand_claims(self.d, self.logged.append)
        self.now += 2000
        self.ra.snapshot(NAME)
        self.now += 100
        self.ra.snapshot(NAME)
        self.assertEqual(self.holder("q-3"), None)

    def test_a_worker_that_comes_back_is_told_once(self):
        self.worker("claim", "p-2")
        self.end_own_task()
        self.liveness = "dead"
        self.turn()
        self.turn()
        self.liveness = "alive"
        self.assertIn("You no longer hold p-2, which you had claimed by hand", self.hook("prompt"))
        self.assertNotIn("p-2", self.hook("prompt"))
        self.assertEqual(self.ra.read_json(os.path.join(self.d, self.ra.TOLD_LOST), {}), {},
                         "nothing was said of its own task")


class CloseTest(Base):
    def close(self, **kw):
        out = io.StringIO()
        a = argparse.Namespace(**dict(dict(name=NAME, done=False, blocked=None, force=False,
                                           remove_worktree=False), **kw))
        self.keeper = None
        with mock.patch.object(self.ra, "close_worker_pane", lambda meta, name: ""), \
                contextlib.redirect_stdout(out):
            self.ra.cmd_close(a)
        return out.getvalue()

    def test_close_gives_back_what_the_worker_claimed_by_hand(self):
        self.worker("claim", "p-2")
        self.turn()
        self.worker("claim", "q-3")  # which the keeper hasn't seen
        said = self.close()
        self.assertEqual([self.holder(t) for t in ("p-1", "p-2", "q-3")], [None] * 3)
        for tid in ("p-1", "p-2", "q-3"):
            self.assertIn("released Muster task " + tid, said)

    def test_a_token_claimed_in_the_last_turn_is_cut_out_of_the_report_it_leaves(self):
        self.worker("claim", "p-2")
        token = self.muster.tasks["p-2"]["token"] = "4c" * 32
        self.ra.write_atomic(os.path.join(self.d, "result.md"), "I hold %s.\n" % token)
        self.close()
        self.assertEqual(self.muster.of("release", "p-1")[0][4], "I hold [MUSTER_TOKEN].\n")

    def test_close_gives_up_what_a_retask_left(self):
        self.ra.set_claiming(self.d, "p-2")
        self.worker("claim", "p-2")
        self.assertNotIn("couldn't tell", self.close())
        self.assertEqual(self.holder("p-2"), None)
        self.ra.set_claiming(self.d, "q-3")
        self.muster.down = {"list"}
        self.assertIn("couldn't tell whether it still holds", self.close())

    def test_close_done_closes_only_the_workers_own_task(self):
        self.worker("claim", "p-2")
        self.close(done=True)
        self.assertEqual((len(self.muster.of("close", "p-1")), self.muster.of("close", "p-2")),
                         (1, []))
        self.assertEqual(self.holder("p-2"), None)

    def test_close_says_what_it_couldnt_give_back(self):
        self.worker("claim", "p-2")
        self.turn()
        self.end_own_task()
        self.muster.down = {"release"}
        self.assertIn("couldn't release Muster task p-2", self.close())


class SettleTest(Base):
    """The name's spawn_lock, which the keeper needs to give up what a retask left."""

    def left_over(self, tid="p-2"):
        """As a retask that was killed leaves it: written down, claimed, and its lock free."""
        self.ra.set_claiming(self.d, tid)
        self.worker("claim", tid)

    def test_a_new_keeper_goes_on_where_the_last_one_stopped(self):
        # All there is to go by is in the run's files.
        self.left_over()
        for down in ({"claim"}, {"release"}, {"list", "release"}):
            self.muster.down = down
            self.turn()
            self.assertEqual(self.holder("p-2"), NAME)
            self.assertEqual(self.muster.of("renew", "p-2"), [])
        self.muster.down = set()
        self.turn()
        self.assertEqual((self.holder("p-2"), self.muster.of("claim", "p-2")), (None, []))
        self.turn()
        self.assertEqual((self.muster.of("claim", "p-2"), self.muster.of("release", "p-2")), ([], []))

    def test_what_was_never_claimed_is_done_with(self):
        self.ra.set_claiming(self.d, "p-2")
        self.turn()
        self.assertEqual(self.ra.read_kept(self.d)["claiming"], [])
        self.worker("claim", "p-2")  # the worker's own doing
        self.turn()
        self.turn()
        self.assertEqual(len(self.muster.of("renew", "p-2")), 1)

    def test_an_idle_worker_keeps_its_keeper_until_it_is_given_up(self):
        self.end_own_task()
        self.ra.set_status(self.d, "done")
        self.left_over()
        self.muster.down = {"claim"}
        self.assertFalse(self.turn())
        self.muster.down = set()
        self.assertTrue(self.turn())
        self.assertEqual(self.holder("p-2"), None)

    def test_a_dead_workers_is_given_up_too(self):
        self.end_own_task()
        self.left_over()
        self.liveness = "dead"
        self.assertFalse(self.turn())
        self.assertTrue(self.turn())
        self.assertEqual(self.holder("p-2"), None)

    def test_the_keeper_never_waits_for_the_lock(self):
        self.left_over()
        with self.ra.spawn_lock(NAME) as mine:
            self.assertTrue(mine)
            began = time.monotonic()
            self.turn()
            self.assertLess(time.monotonic() - began, 1)
            self.assertEqual(self.holder("p-2"), NAME)
        self.turn()
        self.assertEqual(self.holder("p-2"), None)

    def test_a_server_that_never_answers_doesnt_hold_the_lock_past_its_limit(self):
        # The others wait SPAWN_NAME_SECONDS for it.
        self.assertLess(self.ra.SETTLE_SECONDS, self.ra.SPAWN_NAME_SECONDS - 2)
        for tid in ("p-2", "q-3"):
            self.ra.change_kept(self.d, tid, dict(
                self.ra.claim_record(self.worker("claim", tid), NAME, "15m"), over=True))
        self.ra.set_claiming(self.d, "p-9")
        for slow in ({"list"}, {"release"}):
            with self.subTest(slow=slow), mock.patch.object(self.ra, "SETTLE_SECONDS", 0.4):
                self.muster.slow, self.muster.waited = slow, []
                began = time.monotonic()
                self.ra.settle_claims(self.d)
                self.assertLess(time.monotonic() - began, 1)
                self.assertTrue(self.muster.waited)
                self.assertLessEqual(max(self.muster.waited), 0.4)
                with self.ra.spawn_lock(NAME) as mine:
                    self.assertTrue(mine, "given back")

    def test_a_retask_or_close_waits_for_it_and_then_says_so(self):
        self.keeper = None  # else a close that went on would stop this very process
        for command, holders, a in (
                (self.ra.cmd_retask, "another spawn, retask or close of %s is under way" % NAME,
                 dict(task_id="p-2", brief=None, lease=None, release=True)),
                (self.ra.cmd_close, "a spawn or retask of it is under way",
                 dict(done=False, blocked=None, force=False, remove_worktree=False))):
            err = io.StringIO()
            with self.ra.spawn_lock(NAME), contextlib.redirect_stderr(err), \
                    mock.patch.object(self.ra, "SPAWN_NAME_SECONDS", 0.2), \
                    self.assertRaises(SystemExit) as e:
                command(argparse.Namespace(name=NAME, **a))
            self.assertEqual(e.exception.code, 3)
            self.assertIn(holders, err.getvalue())
            self.assertEqual((self.holder("p-1"), self.muster.calls), (NAME, []))


class SpawnTest(Base):
    """A spawn's claim: `_claim_and_spawn`, with what follows the claim faked."""
    OTHER = "w-new"

    def spawn(self, task="p-2", then=None):
        """A spawn of OTHER on TASK (None: --next), its worker started, or THEN raised: its exit code
        or exception."""
        d = self.ra.run_dir(self.OTHER)
        a = argparse.Namespace(task_id=task, next_task=task is None, project="p", lease=None)

        def start(a, session, name, d, task, cwd, agent, label, acct, env, model, effort, claim,
                  started):
            if then:
                raise then
            self.ra.write_claim(d, claim)
            self.ra.write_json(os.path.join(d, "meta.json"), {"name": name, "created": self.now})
            started.append(True)
            self.ra.claim_is_own(d, claim["task"])

        with mock.patch.object(self.ra, "_spawn", start), \
                mock.patch.object(self.ra, "orchestrator_id", lambda a: None), \
                mock.patch.object(self.ra.time, "sleep", lambda s: None), \
                contextlib.redirect_stderr(io.StringIO()), self.ra.spawn_lock(self.OTHER):
            try:
                self.ra._claim_and_spawn(a, "s", self.OTHER, d, "", "/", "claude", "default", None,
                                         [], None, None)
            except BaseException as e:
                return e.code if isinstance(e, SystemExit) else e
        return 0

    def keeper_turns(self, n):
        d = self.ra.run_dir(self.OTHER)
        for _ in range(n):
            self.now += 20  # within KEPT_SLACK of the spawn that failed
            self.ra.lease_keep_once(d, self.OTHER, lambda text: None)

    def test_what_a_failed_spawn_left_isnt_kept_by_the_next_worker_of_that_name(self):
        # Killed, or its release got no answer, or every answer to its claim was lost.
        for how in ("killed", "release", "answers"):
            with self.subTest(how):
                self.muster.tasks["p-2"] = self.muster.task("open")
                self.muster.tasks["q-3"] = self.muster.task("open")
                if how == "killed":
                    with mock.patch.object(self.ra, "release_unused", lambda *a: None), \
                            mock.patch.object(self.ra, "drop_unused_run", lambda d: None):
                        self.spawn(then=RuntimeError())
                elif how == "release":
                    self.muster.down = {"release"}
                    self.spawn(then=RuntimeError())
                else:
                    real = self.muster
                    lost = lambda args, **k: (real(args, **k), retask.subprocess.CompletedProcess(
                        args, 6, "", "no answer"))["claim" in args]
                    with mock.patch.object(self.ra, "muster", lost):
                        self.assertEqual(self.spawn(), 6)
                self.muster.down = set()
                self.assertEqual(self.holder("p-2"), self.OTHER)
                self.assertEqual(self.spawn("q-3"), 0)
                self.muster.leases = []
                self.keeper_turns(2)
                self.assertEqual((self.holder("p-2"), self.holder("q-3")), (None, self.OTHER))
                self.assertNotIn(("renew", "p-2", "15m"), self.muster.leases)
                retask.launch.shutil.rmtree(self.ra.run_dir(self.OTHER))

    def test_what_spawn_next_got_without_an_answer_isnt_kept_either(self):
        self.ra.set_claiming(self.ra.run_dir(self.OTHER), self.ra.ANY_TASK)
        self.muster(["claim", "p-2"], agent=self.OTHER)  # as it was killed before it heard which
        self.now += 5
        self.assertEqual(self.spawn("q-3"), 0)
        self.keeper_turns(1)
        self.assertEqual((self.holder("p-2"), self.holder("q-3")), (None, self.OTHER))
        self.assertEqual(self.ra.read_kept(self.ra.run_dir(self.OTHER))["claiming"], [])

    def answers(self, answer):
        """The fake, with ANSWER(n, ask) in place of the Nth claim, whose own answer is ASK()."""
        real, n = self.muster, [0]

        def muster(args, **kw):
            args = list(args)
            if "claim" not in args:
                return real(args, **kw)
            if args[args.index("claim") + 1] == "--lease":  # of --next: the top ready one
                args.insert(args.index("claim") + 1, "p-2")
            n[0] += 1
            return answer(n[0], lambda: real(args, **kw))

        return mock.patch.object(self.ra, "muster", muster)

    def not_kept(self):
        """What is left on p-2 isn't kept by the next worker of that name."""
        self.assertEqual(self.holder("p-2"), self.OTHER)
        self.assertEqual(self.spawn("q-3"), 0)
        self.muster.leases = []
        self.keeper_turns(2)
        self.assertEqual((self.holder("p-2"), self.holder("q-3")), (None, self.OTHER))
        self.assertNotIn(("renew", "p-2", "15m"), self.muster.leases)

    def test_one_refused_after_a_try_without_an_answer_isnt_kept(self):
        # The first try made the claim, whatever the second says.
        answer = lambda code: retask.subprocess.CompletedProcess([], code, "", "x")
        with self.answers(lambda n, ask: (ask(), answer(6))[1] if n == 1 else answer(3)):
            self.assertEqual(self.spawn(), 3)
        self.not_kept()

    def test_what_spawn_next_left_isnt_kept_after_another_spawn_next(self):
        lost = lambda n, ask: (ask(), retask.subprocess.CompletedProcess([], 6, "", "x"))[1]
        with self.answers(lost):
            self.assertEqual(self.spawn(None), 6)
        self.assertEqual(self.spawn(None), 1)  # it "already holds" p-2
        self.not_kept()

    def test_nor_after_one_that_claims_in_another_project(self):
        # --next lists the tasks held in its own project, so what the first one left doesn't stop it.
        self.ra.set_claiming(self.ra.run_dir(self.OTHER), self.ra.ANY_TASK)
        self.muster(["claim", "q-3"], agent=self.OTHER)
        self.now += 5
        with mock.patch.object(self.ra, "muster_held", lambda name, base: []), \
                self.answers(lambda n, ask: ask()):
            self.assertEqual(self.spawn(None), 0)
        self.keeper_turns(2)
        self.assertEqual((self.holder("p-2"), self.holder("q-3")), (self.OTHER, None))

    def test_a_worker_with_no_task_doesnt_take_over_a_failed_spawns(self):
        d = self.ra.run_dir(self.OTHER)
        claim = self.ra.claim_record(json.loads(
            self.muster(["claim", "p-2"], agent=self.OTHER).stdout), self.OTHER, "15m")
        os.makedirs(d)
        self.ra.write_claim(d, claim)  # and then it was killed
        a = argparse.Namespace(task_id=None, next_task=False)
        # While a spawn of that name from Muster runs, they are that one's.
        for lock, left in ((self.ra.spawn_lock(self.OTHER), True), (contextlib.nullcontext(), False)):
            with lock, mock.patch.object(self.ra, "_spawn", lambda *a: None), \
                    mock.patch.object(self.ra, "orchestrator_id", lambda a: None):
                self.ra._claim_and_spawn(a, "s", self.OTHER, d, "a brief", "/", "claude", "default",
                                         None, [], None, None)
            self.assertEqual([os.path.exists(os.path.join(d, file))
                              for file in ("muster.json", self.ra.CLAIM_ENV)], [left, left])

    def test_a_spawn_that_fails_cleanly_leaves_no_folder(self):
        d = self.ra.run_dir(self.OTHER)
        self.spawn(then=RuntimeError())
        self.assertEqual((self.holder("p-2"), os.path.exists(d)), (None, False))
        self.assertEqual(self.spawn("p-1"), 3)
        self.assertFalse(os.path.exists(d))

    def test_one_that_leaves_something_isnt_taken_for_a_worker(self):
        self.ra.set_claiming(self.ra.run_dir(self.OTHER), "p-2")
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.ra.cmd_status(argparse.Namespace(names=[], all=True, json=True, no_check=True))
            with mock.patch.object(self.ra, "pane_alive", lambda meta: True), \
                    mock.patch.object(self.ra, "pane_process", lambda *a: {"child": {"name": "x"}}):
                self.ra.cmd_revive(argparse.Namespace(names=[], dry_run=True, session=None))
        self.assertNotIn(self.OTHER, out.getvalue())


class LeaseNoticeTest(Base):
    def tell(self, *lines):
        """`rex-agent tell` of a push from musterd: the text that reached the worker."""
        sent = []
        self.ra.tell_notices(NAME, "\n".join("[muster #%d] %s" % (i + 1, l)
                                             for i, l in enumerate(lines)),
                             lambda text: sent.append(text) or "sent")
        return "\n".join(sent)

    def setUp(self):
        super().setUp()
        self.worker("claim", "p-2")
        self.turn()
        self.muster.calls = []

    def test_one_about_a_claim_made_by_hand_is_answered_by_renewing_it(self):
        self.assertEqual(self.tell("p-2: the claim expired"), "")
        self.assertEqual((len(self.muster.of("renew", "p-2")), self.muster.of("renew", "p-1")),
                         (1, []))

    def test_the_look_it_takes_starts_the_dead_looks_over(self):
        self.liveness = "dead"
        self.turn()
        self.liveness = "alive"
        self.tell("p-2: the claim expired")
        self.liveness = "dead"
        self.assertFalse(self.turn(120))
        self.assertEqual(self.holder("p-2"), NAME)

    def test_each_task_of_one_push_is_renewed(self):
        self.assertEqual(self.tell("p-1: the lease ends in 4m", "p-2: the lease ends in 4m"), "")
        self.assertEqual([len(self.muster.of("renew", t)) for t in ("p-1", "p-2")], [1, 1])

    def test_only_what_was_renewed_is_answered(self):
        self.muster.tasks["p-2"].update(holder="another", token="theirs")
        said = self.tell("p-1: the lease ends in 4m", "p-2: the claim expired")
        self.assertEqual(said, "[muster #2] p-2: the claim expired")
        self.liveness = "dead"
        self.assertIn("p-1", self.tell(*["p-9: the lease ends in 4m"] * 2,
                                       "p-1: the lease ends in 4m"))

    def test_a_claim_nobody_works_on_isnt_renewed_for_a_notice(self):
        claim = self.ra.kept_claims(self.d)["p-2"]
        self.muster.down = {"release"}
        self.ra.give_up_claim(self.d, "p-2", claim)
        self.tell("p-2: the lease ends in 4m")
        self.assertEqual(self.muster.of("renew", "p-2"), [])


class FanoutTest(Base):
    def next(self):
        f = {"options": {"skip_label": [], "label": [], "spawn": []}, "workers": [], "skip": [],
             "failed": {}}
        with mock.patch.object(self.ra, "fanout_ready", lambda f: [{"id": "p-2"}, {"id": "q-3"}]), \
                mock.patch.object(self.ra, "fanout_restored", lambda f, t: 0):
            return self.ra.fanout_next(f)[0]["id"]

    def test_a_task_a_worker_claimed_by_hand_isnt_handed_out_while_its_lease_lapsed(self):
        self.worker("claim", "p-2")
        self.turn()
        self.assertEqual(self.next(), "q-3")
        self.muster.down = {"release"}
        self.ra.give_up_claim(self.d, "p-2", self.ra.kept_claims(self.d)["p-2"])
        self.assertEqual(self.next(), "p-2", "nobody works on it")


class TokenTest(Base):
    def test_a_kept_claims_token_is_one_that_no_comment_may_hold(self):
        self.worker("claim", "p-2")
        token = self.muster.tasks["p-2"]["token"] = "4c" * 32  # a real one's length
        self.turn()
        # Never the user's own token files, nor this process's own claim.
        with mock.patch.object(self.ra, "_real_home", lambda: self.tmp.name), \
                mock.patch.dict(os.environ, {"XDG_CONFIG_HOME": self.tmp.name}):
            os.environ.pop("MUSTER_TOKEN", None)
            self.assertTrue(any(t == token for _, t in self.ra.muster_tokens()))
            self.ra.write_atomic(os.path.join(self.d, self.ra.KEPT_CLAIMS), "{")
            with self.assertRaises(self.ra.CommentError):
                self.ra.muster_tokens()


    def test_one_the_keeper_hasnt_seen_is_known_too(self):
        # Claimed in the very turn that quotes it.
        self.worker("claim", "p-2")
        token = self.muster.tasks["p-2"]["token"] = "4c" * 32
        self.ra.muster_turn_report(self.d, "I hold %s." % token)
        [(_, _, _, _, note)] = self.muster.of("note", "p-1")
        self.assertEqual(note, "I hold [MUSTER_TOKEN].\n")
        self.worker("claim", "q-3")
        token = self.muster.tasks["q-3"]["token"] = "5d" * 32
        os.environ["REX_AGENT_RUN"] = self.d
        self.ra.know_hand_claims()
        self.assertEqual(self.ra.read_kept(self.d)["claims"]["q-3"]["token"], token)

    def codex_says(self, text):
        self.worker("claim", "p-2")
        token = self.muster.tasks["p-2"]["token"] = "4c" * 32
        self.ra.codex_turn_muster(self.d, "completed", text % token)
        sent = [c[4] for c in self.muster.calls if c[4]]
        self.assertTrue(sent)
        self.assertNotIn(token, "".join(sent))

    def test_one_in_a_codex_workers_done_message_is_cut_out(self):
        self.codex_says("DONE\nI hold %s.")

    def test_one_in_a_codex_workers_blocked_message_is_cut_out(self):
        self.codex_says("BLOCKED: no key\nI hold %s.")

    def test_no_comment_is_posted_while_muster_doesnt_say_what_the_worker_holds(self):
        self.worker("claim", "p-2")
        os.environ["REX_AGENT_RUN"] = self.d
        for down in ("list", "claim"):
            self.muster.down = {down}
            with self.subTest(down), self.assertRaises(self.ra.CommentError):
                self.ra.know_hand_claims()
        os.environ["REX_AGENT_RUN"] = ""
        self.ra.know_hand_claims()  # not a worker: nothing to ask

    def test_it_is_cut_out_of_a_report(self):
        self.worker("claim", "p-2")
        token = self.muster.tasks["p-2"]["token"] = "4c" * 32
        self.turn()
        self.ra.muster_turn_report(self.d, "I hold token-one and %s." % token)
        [(_, _, _, _, note)] = self.muster.of("note", "p-1")
        self.assertEqual(note, "I hold [MUSTER_TOKEN] and [MUSTER_TOKEN].\n")


class FailedRetaskTest(retask.Base):
    """Retasks that get no brief, and can't release what they claimed unless DOWN says otherwise, with
    the fake that gives each claim its epoch."""

    def setUp(self):
        super().setUp()
        self.fake = Muster(time.time)
        self.fake.tasks["p-1"]["holder"] = retask.NAME
        self.down = {"show", "release"}  # from the claim on

        def muster(args, **kw):
            p = self.fake(args, **kw)
            if "claim" in args:
                self.fake.down = self.down
            return p

        patch = mock.patch.object(self.ra, "muster", muster)
        patch.start()
        self.addCleanup(patch.stop)

    def given_back_after_the_list(self):
        """A retask to p-2, which the worker gives back once the retask has read that it holds it."""
        self.fake(["claim", "p-2"], agent=retask.NAME)
        self.fake.after_list = lambda: self.fake.tasks["p-2"].update(status="open", holder=None)
        self.assertEqual(self.retask(release=True)[1], 6)

    def test_one_the_worker_gave_back_after_the_list_isnt_kept(self):
        def killed(*a):  # as nothing of the retask runs any more, not even what undoes a failure
            pass

        for undo in (self.ra.release_unused, killed):
            with self.subTest(undo=undo.__name__):
                with mock.patch.object(self.ra, "release_unused", undo):
                    self.given_back_after_the_list()
                self.assertEqual(self.fake.tasks["p-2"]["holder"], retask.NAME)
                self.keeper, self.down, self.fake.down, self.fake.leases = os.getpid(), set(), set(), []
                for _ in range(2):
                    self.ra.lease_keep_once(self.d, retask.NAME, lambda text: None)
                self.assertIsNone(self.fake.tasks["p-2"]["holder"])
                self.assertNotIn(("renew", "p-2", "15m"), self.fake.leases)
                self.keeper, self.down = None, {"show", "release"}

    def test_and_is_released_at_once_if_muster_answers(self):
        self.down = {"show"}
        self.given_back_after_the_list()
        self.assertIsNone(self.fake.tasks["p-2"]["holder"])

    def test_no_keeper_is_promised_to_a_worker_that_has_none(self):
        os.unlink(os.path.join(self.d, "muster.json"))  # spawned with no Muster task
        _, code, err = self.retask()
        self.assertEqual(code, 6)
        self.assertIn("its lease ends at", err)
        self.assertNotIn("keeper", err)
        self.assertFalse(self.ra.keeper_wanted(self.d, "done"))


class ListCallTest(launch.Base):
    def test_the_list_names_no_project_and_runs_outside_the_workers_repository(self):
        # Else the keeper of a worker in one project's repository never saw its claims in another.
        program = os.path.join(self.tmp.name, "muster")
        with open(program, "w") as f:
            f.write('#!/bin/sh\necho "$MUSTER_AGENT|$MUSTER_PROJECT|$(pwd -P)"\n')
        os.chmod(program, 0o755)
        d, _ = self.run_dir(NAME, agent="claude")
        with mock.patch.dict(os.environ, {"MUSTER_PROJECT": "p"}):
            there = self.ra.muster(["list"], agent=NAME, bin=program, cwd=d).stdout.strip()
            here = self.ra.muster(["list"], agent=NAME, bin=program).stdout.strip()
        self.assertEqual(there, "%s||%s" % (NAME, os.path.realpath(d)))
        self.assertEqual(here, "%s|p|%s" % (NAME, os.path.realpath(os.getcwd())))


if __name__ == "__main__":
    unittest.main()
