"""Tests that a slow `muster`, or a slow delivery, never costs a worker its held messages or the
orchestrator its report (GitHub #1071). Claude Code and agy stop a hook at its time limit: here a
hook runs against a stand-in `muster` that doesn't answer, and is stopped while it waits. Rex, the
real `muster` and other machines are never called.

Run: python3 -I -B -m unittest discover -s tools -p 'test_rex_agent_slow_hooks.py'
"""

import argparse
import contextlib
import fcntl
import io
import json
import os
import subprocess
import sys
import threading
import time
import unittest
from unittest import mock

import test_rex_agent_codex_launch as launch

# Waits at the call that $WAIT_AT names, once it has said so in $WAIT_AT.reached.
MUSTER = """#!/bin/sh
case " $* " in *" $WAIT_AT "*) : > "$0.reached"; exec sleep 60;; esac
echo '{}'
"""


class Base(launch.Base):
    def setUp(self):
        super().setUp()
        self.muster = os.path.join(self.tmp.name, "muster-stand-in")
        with open(self.muster, "w") as f:
            f.write(MUSTER)
        os.chmod(self.muster, 0o755)

    def worker(self, agent):
        d, _ = self.run_dir("w-slow", agent=agent, orchestrator={"name": "nobody"})
        self.ra.write_claim(d, {"agent": "w-slow", "task": "p-1", "token": "t",
                                "muster_bin": self.muster})
        return d

    def stopped_at(self, d, event, call, **data):
        """Runs the hook until its `muster CALL` waits, then stops it: what it had printed."""
        home = os.path.join(self.tmp.name, "home")
        env = {k: v for k, v in os.environ.items() if not k.startswith(("MUSTER_", "REX_"))}
        env.update(HOME=home, REX_AGENT_HOME=os.path.dirname(os.path.dirname(d)), REX_AGENT_RUN=d,
                   WAIT_AT=call)
        p = subprocess.Popen([sys.executable, "-I", "-B", launch.SCRIPT, "hook", event], env=env,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.DEVNULL, text=True)
        try:
            p.stdin.write(json.dumps(data))
            p.stdin.close()
            until = time.monotonic() + 20
            while not os.path.exists(self.muster + ".reached") and p.poll() is None:
                self.assertLess(time.monotonic(), until, "the hook never called muster " + call)
                time.sleep(0.02)
            self.assertIsNone(p.poll(), "the hook ended without calling muster " + call)
        finally:
            p.kill()
            p.wait()
        with p.stdout:
            return p.stdout.read()


class StoppedHookTest(Base):
    def keeper(self, d):
        """A process that looks like the worker's lease keeper, so that the hook starts none."""
        p = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)", "lease-keep",
                              os.path.basename(d)])
        self.addCleanup(p.wait)
        self.addCleanup(p.kill)
        with open(os.path.join(d, "lease-keeper.pid"), "w") as f:
            f.write(str(p.pid))

    def test_a_prompt_hook_stopped_at_any_muster_call_keeps_the_held_messages(self):
        for agent, event in (("claude", "prompt"), ("agy", "agy-pre-invocation")):
            for call in ("renew", "inbox"):
                with self.subTest(event=event, call=call):
                    d = self.worker(agent)
                    self.keeper(d)
                    self.ra.agy_inbox_push(d, "[from orch] held", "orch")
                    with contextlib.suppress(FileNotFoundError):
                        os.remove(self.muster + ".reached")
                    said = self.stopped_at(d, event, call)
                    self.assertNotIn("held", said)
                    self.assertEqual(self.ra.agy_inbox_drain(d), ["[from orch] held"])

    def test_agys_report_is_pushed_before_muster_is_asked(self):
        d = self.worker("agy")
        transcript = os.path.join(self.tmp.name, "transcript.jsonl")
        with open(transcript, "w") as f:
            f.write(json.dumps({"type": "PLANNER_RESPONSE", "content": "my report"}) + "\n")
        self.stopped_at(d, "agy-stop", "renew", transcriptPath=transcript)
        with open(os.path.join(d, "events.log")) as f:
            self.assertIn("push to nobody", f.read())


class HookTest(Base):
    def hook(self, d, event, **data):
        out = io.StringIO()
        with mock.patch.dict(os.environ, {"REX_AGENT_RUN": d}), \
                mock.patch.object(sys, "stdin", io.StringIO(json.dumps(data))), \
                contextlib.redirect_stdout(out):
            self.ra.cmd_hook(argparse.Namespace(event=event))
        return out.getvalue()

    def test_a_message_that_came_while_agys_stop_hook_waited_goes_on_with_the_turn(self):
        d = self.worker("agy")
        slow = lambda d, text, held: self.ra.agy_inbox_push(d, "[from orch] late", "orch")
        with mock.patch.object(self.ra, "muster_turn_report", slow), \
                mock.patch.object(self.ra, "push_to_orchestrator", lambda *a: True):
            said = json.loads(self.hook(d, "agy-stop"))
        self.assertEqual(said, {"decision": "continue", "reason": "[from orch] late"})
        self.assertEqual(self.ra.load_status(d)["state"], "working")

    def test_the_prompt_hooks_say_all_they_have(self):
        for agent, event in (("claude", "prompt"), ("agy", "agy-pre-invocation")):
            d = self.worker(agent)
            self.ra.agy_inbox_push(d, "[from orch] held", "orch")
            with mock.patch.object(self.ra, "muster_renew", lambda *a: 0), \
                    mock.patch.object(self.ra, "ensure_lease_keeper", lambda *a: False), \
                    mock.patch.object(self.ra, "lost_notice", lambda d: "LOST"), \
                    mock.patch.object(self.ra, "muster_inbox", lambda *a: ["#7 NOTICE"]):
                said = self.hook(d, event)
            for text in ("[from orch] held", "LOST", "#7 NOTICE"):
                self.assertIn(text, said, event)
            self.assertLess(said.index("held"), said.index("#7 NOTICE"), event)
            self.assertFalse(self.ra.inbox_pending(d))

    def test_the_hooks_that_wait_have_time_for_their_slowest_calls(self):
        ra = self.ra
        with mock.patch.object(ra, "agy_hooks_dir", lambda name: self.tmp.name + "/h/" + name):
            hooks = ra.write_agy_hooks("w")
        with open(os.path.join(hooks, ".agents", "hooks.json")) as f:
            agy = json.load(f)["rex-agent"]
        claude = ra.worker_settings()["hooks"]["UserPromptSubmit"][0]["hooks"]
        # The outbox and a last delivery, the report's push, and a renewal that finds the claim
        # lost: it asks for the task's history (each read 30 s) and tells the orchestrator.
        slowest = ra.OUTBOX_SECONDS + 60 + 30 + 30 + ra.MUSTER_HISTORY_TRIES * 30 + 30
        for hook in agy["PreInvocation"] + agy["Stop"] + agy["PostToolUse"][0]["hooks"] + claude:
            self.assertGreater(hook.get("timeout", 30), slowest + 30, hook)


class OutboxTest(Base):
    def setUp(self):
        super().setUp()
        self.d = self.worker("agy")
        self.hooks = os.path.join(self.tmp.name, "hooks")
        for text in ("one", "two", "three"):
            self.ra.agy_outbox_push(self.hooks, "peer", text, "w-slow")

    def left(self):
        return [r["text"] for r in self.ra._jsonl_drain(self.ra.agy_outbox_path(self.hooks))]

    def flush(self, deliver):
        class TooMany(BaseException):  # not an Exception, which the flush would log and go on from
            pass

        calls = []

        def capped(*args, **kwargs):
            """Each delivery writes a line to events.log: a flush that never ends must not fill the disk."""
            calls.append(None)
            if len(calls) > 10:
                raise TooMany("more than 10 deliveries of 3 messages")
            return deliver(*args, **kwargs)

        with mock.patch.object(self.ra, "deliver", capped):
            return self.ra.agy_flush_outbox(self.d, self.hooks)

    def test_a_hook_stopped_in_a_delivery_leaves_it_and_the_rest_queued(self):
        class Stopped(BaseException):
            pass

        def deliver(target, text, **_):
            if text == "two":
                raise Stopped()
            return "ok"

        with self.assertRaises(Stopped):
            self.flush(deliver)
        self.assertEqual(self.left(), ["two", "three"])

    def test_what_is_left_after_the_time_limit_waits_for_the_next_hook(self):
        self.ra.OUTBOX_SECONDS = 0.05
        self.assertEqual(self.flush(lambda *a, **k: time.sleep(0.1) or "ok"), [("peer", True, "ok")])
        self.ra.OUTBOX_SECONDS = 60
        self.assertEqual(len(self.flush(lambda *a, **k: "ok")), 2)
        self.assertEqual(self.left(), [])

    def test_a_hook_stopped_while_it_takes_a_message_out_loses_none_of_the_rest(self):
        path = self.ra.agy_outbox_path(self.hooks)
        replace, seen = os.replace, []

        def replacing(new, old):
            with open(old) as f, open(new) as g:
                seen.append((len(f.readlines()), len(g.readlines())))
            return replace(new, old)

        with mock.patch.object(self.ra.os, "replace", replacing):
            self.assertEqual([r["text"] for r in self.ra._jsonl_drain(path, 1)], ["one"])
        self.assertEqual(seen, [(3, 2)])  # whole until the rest, whole too, takes its place
        with mock.patch.object(self.ra.os, "replace", side_effect=OSError("disk full")):
            self.assertEqual(self.ra._jsonl_drain(path, 1), [])  # none taken, so none lost
        self.assertEqual(os.listdir(self.hooks), ["outbox.jsonl"])
        self.assertEqual(self.left(), ["two", "three"])

    def test_a_flush_that_finds_another_delivering_leaves_its_file_alone(self):
        left = os.path.join(self.hooks, ".outbox-left")
        open(left, "w").close()
        with open(os.path.join(self.d, "outbox.lock"), "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)  # the other hook, in its _jsonl_drain
            self.assertEqual(self.flush(lambda *a, **k: "ok"), [])
        self.assertTrue(os.path.exists(left))

    def test_the_file_a_stopped_hook_left_half_way_goes_with_the_next_flush(self):
        for name in (".outbox-left", "other"):
            with open(os.path.join(self.hooks, name), "w") as f:
                f.write("{}\n")
        self.assertEqual(len(self.flush(lambda *a, **k: "ok")), 3)
        self.assertEqual(sorted(os.listdir(self.hooks)), ["other", "outbox.jsonl"])

    def test_a_message_sent_while_one_is_taken_out_is_kept(self):
        path = self.ra.agy_outbox_path(self.hooks)
        replace, senders = os.replace, []

        def replacing(new, old):
            sender = threading.Thread(target=self.ra.agy_outbox_push,
                                      args=(self.hooks, "peer", "four", "w-slow"))
            sender.start()  # it opens the file that is about to go, and waits for its lock
            senders.append(sender)
            time.sleep(0.3)
            self.assertTrue(sender.is_alive())
            return replace(new, old)

        with mock.patch.object(self.ra.os, "replace", replacing):
            self.ra._jsonl_drain(path, 1)
        senders[0].join(10)
        self.assertEqual(self.left(), ["two", "three", "four"])

    def test_a_refused_message_is_reported_once_and_the_next_still_goes(self):
        def deliver(target, text, **_):
            if text == "one":
                raise SystemExit("rex failed")  # a die() on the way
            if text == "two":
                raise self.ra.DeliverError("no such peer")
            return "ok"

        self.assertEqual(self.flush(deliver), [("peer", False, "rex failed"),
                                               ("peer", False, "no such peer"), ("peer", True, "ok")])
        self.assertEqual(self.left(), [])

    def test_two_hooks_at_once_deliver_a_message_once(self):
        sent, second = [], []

        def deliver(target, text, **_):
            sent.append(text)
            if len(sent) == 1:  # once: without the lock, the second hook's deliveries come here too
                second.extend(self.ra.agy_flush_outbox(self.d, self.hooks))
            return "ok"

        self.flush(deliver)
        self.assertEqual(second, [])
        self.assertEqual(sent, ["one", "two", "three"])

    def test_an_outbox_it_cannot_change_is_not_sent_over_and_over(self):
        sent = []
        with mock.patch.object(self.ra, "_jsonl_drain", lambda path, most=None: []):
            self.flush(lambda target, text, **_: sent.append(text) or "ok")
        self.assertEqual(sent, ["one"])


if __name__ == "__main__":
    unittest.main()
