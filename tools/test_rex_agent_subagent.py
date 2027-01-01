"""Tests of the worker-only guard that lets a Claude worker run one subagent at a time
(GitHub #555): a call that has returned, and a background subagent that has finished, no longer
count, whatever the other subagents do, and no marker blocks for ever. The hooks are run through
`cmd_hook` with payloads in the shapes Claude Code 2.1.348 sends; Rex and Muster are never
called. The script is loaded as a module with HOME and REX_AGENT_HOME in a temporary folder
(test_rex_agent_codex_launch.Base)."""

import argparse
import contextlib
import io
import json
import os
import threading
import time
import unittest
from unittest import mock

import test_rex_agent_codex_launch as launch

NAME = "w-sub"


class Base(launch.Base):
    def setUp(self):
        super().setUp()
        self.d, _ = self.run_dir(NAME, agent="claude")
        self.marker = os.path.join(self.d, "subagent.json")
        self.transcript = os.path.join(self.tmp.name, "transcript.jsonl")

    def hook(self, event, **data):
        """One `rex-agent hook EVENT`: (its exit code, what it wrote to stderr)."""
        data.setdefault("transcript_path", self.transcript)
        err = io.StringIO()
        with mock.patch.dict(os.environ, {"REX_AGENT_RUN": self.d}), \
                mock.patch("sys.stdin", io.StringIO(json.dumps(data))), \
                contextlib.redirect_stderr(err), contextlib.redirect_stdout(io.StringIO()):
            try:
                self.ra.cmd_hook(argparse.Namespace(event=event))
            except SystemExit as e:
                return e.code, err.getvalue()
        return 0, err.getvalue()

    def call(self, use_id, **data):
        """PreToolUse of an Agent call: the guard's exit code (0 allows, 2 blocks)."""
        return self.hook("subagent", tool_name="Agent", tool_use_id=use_id,
                         tool_input={"description": "job " + use_id}, **data)[0]

    def returned(self, use_id, response):
        self.hook("subagent-done", tool_name="Agent", tool_use_id=use_id, tool_response=response)

    def completed(self, use_id, agent_id):
        self.returned(use_id, {"status": "completed", "agentId": agent_id})

    def launched(self, use_id, agent_id):
        self.returned(use_id, {"status": "async_launched", "isAsync": True, "agentId": agent_id})

    def record(self, use_id, result):
        """A call's result, as Claude Code's transcript records it: the user's row, then an
        api-request-blob row that repeats the tool_result block without toolUseResult."""
        message = {"content": [{"type": "tool_result", "tool_use_id": use_id, "content": "..."}]}
        with open(self.transcript, "a") as f:
            f.write(json.dumps({"type": "user", "toolUseResult": result, "message": message})
                    + "\n")
            f.write(json.dumps({"type": "api-request-blob", "hash": "h", "message": message})
                    + "\n")


class ForegroundTest(Base):
    def test_two_calls_one_after_the_other_both_pass(self):
        # A web-fetch subagent fires no SubagentStart and no SubagentStop: only its hand-back
        # and the call's result.
        self.assertEqual(self.call("toolu_1"), 0)
        self.hook("subagent-done", tool_name="SubagentHandback", tool_use_id="toolu_h",
                  agent_id="a1")
        self.completed("toolu_1", "a1")
        self.assertEqual(self.call("toolu_2"), 0)

    def test_a_second_call_while_the_first_runs_is_refused(self):
        self.assertEqual(self.call("toolu_1"), 0)
        code, err = self.hook("subagent", tool_name="Agent", tool_use_id="toolu_2", tool_input={})
        self.assertEqual(code, 2)
        self.assertIn("job toolu_1", err)
        # The refused call leaves the first one's entry as it was.
        self.completed("toolu_2", "a2")
        self.assertEqual(self.call("toolu_3"), 2)

    def test_a_failed_call_clears(self):
        self.assertEqual(self.call("toolu_1"), 0)
        self.hook("subagent-done", tool_name="Agent", tool_use_id="toolu_1",
                  error="Agent type 'x' not found")
        self.assertEqual(self.call("toolu_2"), 0)

    def test_a_call_no_hook_reported_clears_from_the_transcript(self):
        # Interrupted by the user, or blocked by another hook.
        self.assertEqual(self.call("toolu_1"), 0)
        self.record("toolu_1", "User rejected tool use")
        self.assertEqual(self.call("toolu_2"), 0)

    def test_another_subagents_stop_does_not_clear_it(self):
        # Claude Code's internal agents (prompt suggestions) fire SubagentStop too.
        self.assertEqual(self.call("toolu_1"), 0)
        self.hook("subagent-stop", agent_id="internal", agent_type="")
        self.assertEqual(self.call("toolu_2"), 2)


class BackgroundTest(Base):
    def start(self):
        self.assertEqual(self.call("toolu_1"), 0)
        self.launched("toolu_1", "a1")

    def test_it_is_tracked_and_cleared_by_its_id(self):
        self.start()
        self.hook("subagent-stop", agent_id="other", agent_type="general-purpose")
        self.hook("subagent-done", tool_name="SubagentHandback", agent_id="other")
        self.hook("subagent-done", tool_name="TaskStop", tool_input={"task_id": "other"})
        self.assertEqual(self.call("toolu_2"), 2)
        self.hook("subagent-stop", agent_id="a1", agent_type="general-purpose")
        self.assertFalse(os.path.exists(self.marker))
        self.assertEqual(self.call("toolu_3"), 0)

    def test_its_hand_back_clears_it(self):
        self.start()
        self.hook("subagent-done", tool_name="SubagentHandback", agent_id="a1")
        self.assertEqual(self.call("toolu_2"), 0)

    def test_task_stop_clears_it(self):
        self.start()
        self.hook("subagent-done", tool_name="TaskStop", tool_input={"task_id": "a1"})
        self.assertEqual(self.call("toolu_2"), 0)

    def test_the_turns_end_keeps_it_only_while_it_is_listed(self):
        self.start()
        self.ra.subagent_update(self.d, "stop", {"background_tasks": [
            {"id": "a1", "type": "subagent", "status": "running"}]})
        self.assertEqual(self.call("toolu_2"), 2)
        self.ra.subagent_update(self.d, "stop", {"background_tasks": []})
        self.assertEqual(self.call("toolu_3"), 0)

    def test_a_worker_without_the_post_tool_use_hook_learns_the_id_from_the_transcript(self):
        # A worker spawned by an earlier rex-agent keeps that one's settings.
        self.assertEqual(self.call("toolu_1"), 0)
        self.record("toolu_1", {"status": "async_launched", "isAsync": True, "agentId": "a1"})
        self.assertEqual(self.call("toolu_2"), 2)
        self.hook("subagent-stop", agent_id="a1", agent_type="general-purpose")
        self.assertEqual(self.call("toolu_3"), 0)


class StaleTest(Base):
    def test_an_old_marker_clears(self):
        since = time.time() - self.ra.SUBAGENT_STALE_SECONDS - 1
        with open(self.marker, "w") as f:
            json.dump({"toolu_0": {"since": since, "description": "lost", "agent_id": "a0"}}, f)
        self.assertEqual(self.call("toolu_1"), 0)

    def test_an_earlier_rex_agents_marker_counts_until_the_turn_ends(self):
        with open(self.marker, "w") as f:
            json.dump({"since": time.time(), "description": "old shape"}, f)
        self.assertEqual(self.call("toolu_1"), 2)
        self.ra.subagent_update(self.d, "stop", {"background_tasks": []})
        self.assertEqual(self.call("toolu_2"), 0)

    def test_a_new_process_starts_with_none_and_a_compact_keeps_them(self):
        self.assertEqual(self.call("toolu_1"), 0)
        self.launched("toolu_1", "a1")
        self.hook("session-start", source="compact")
        self.assertEqual(self.call("toolu_2"), 2)
        self.hook("session-start", source="resume")
        self.assertEqual(self.call("toolu_3"), 0)


class FailOpenTest(Base):
    """The marker's upkeep never stops the worker's own Stop and SessionStart hooks."""

    def setUp(self):
        super().setUp()
        self.assertEqual(self.call("toolu_1"), 0)

    def end_turn(self, **data):
        """The worker's Stop hook: the reports it pushed to the orchestrator."""
        pushed = []
        with mock.patch.object(self.ra, "push_to_orchestrator",
                               lambda d, meta, text: pushed.append(text)), \
                mock.patch.object(self.ra, "muster_turn_report", lambda d, text, held: None):
            code, _ = self.hook("stop", last_assistant_message="the report", **data)
        self.assertEqual(code, 0)
        return pushed

    def assert_delivered(self, pushed):
        self.assertEqual(len(pushed), 1)
        self.assertIn("the report", pushed[0])
        with open(os.path.join(self.d, "result.md")) as f:
            self.assertEqual(f.read(), "the report\n")

    def assert_session_recorded(self):
        code, _ = self.hook("session-start", source="resume", session_id="sid-1")
        self.assertEqual(code, 0)
        self.assertEqual(self.ra.read_json(os.path.join(self.d, "meta.json"))
                         ["claude_session_id"], "sid-1")

    def break_the_lock(self):
        os.remove(self.marker + ".lock")
        os.mkdir(self.marker + ".lock")

    def test_the_turns_end_drops_a_call_left_without_a_result(self):
        self.assert_delivered(self.end_turn(background_tasks=[]))
        self.assertFalse(os.path.exists(self.marker))

    def test_a_malformed_list_of_running_subagents_does_not_stop_the_report(self):
        self.assert_delivered(self.end_turn(background_tasks=["a1"]))

    def test_a_file_error_does_not_stop_the_report(self):
        self.break_the_lock()
        self.assert_delivered(self.end_turn(background_tasks=[]))

    def test_a_file_error_does_not_stop_the_session_being_recorded(self):
        self.break_the_lock()
        self.assert_session_recorded()

    def test_a_malformed_marker_does_not_stop_the_session_being_recorded(self):
        with open(self.marker, "w") as f:
            json.dump({"toolu_1": "a1"}, f)
        self.assert_session_recorded()


class LockTest(Base):
    def test_a_guard_waits_for_the_lock_before_it_reads_the_marker(self):
        import fcntl
        codes = []

        def guard():
            try:
                self.ra.subagent_guard(self.d, {"tool_name": "Agent", "tool_use_id": "toolu_2"})
                codes.append(0)
            except SystemExit as e:
                codes.append(e.code)

        thread = threading.Thread(target=guard)
        with contextlib.redirect_stderr(io.StringIO()):
            with open(self.marker + ".lock", "a") as lock:  # another hook, mid-update
                fcntl.flock(lock, fcntl.LOCK_EX)
                thread.start()
                thread.join(0.3)
                self.assertTrue(thread.is_alive(), "the guard did not wait")
                with open(self.marker, "w") as f:
                    json.dump({"toolu_1": {"since": time.time(), "description": "first"}}, f)
            thread.join(10)
        self.assertEqual(codes, [2])


class SettingsTest(Base):
    def test_a_worker_runs_the_hooks_that_end_a_subagent(self):
        hooks = self.ra.worker_settings()["hooks"]
        for event, matcher, verb in (
                ("PostToolUse", "Agent|Task|SubagentHandback|TaskStop", "subagent-done"),
                ("PostToolUseFailure", "Agent|Task", "subagent-done"),
                ("SubagentStop", None, "subagent-stop")):
            [entry] = hooks[event]
            self.assertEqual(entry.get("matcher"), matcher, event)
            self.assertTrue(entry["hooks"][0]["command"].endswith(" hook " + verb), event)


if __name__ == "__main__":
    unittest.main()
