"""Tests of notifier.py's audit rules, which decide whether a load run lost, invented or
repeated a notice. Run: python3 -I -B -m unittest discover -s tests/latency -p 'test_*.py' -v"""

import http.server
import importlib.util
import json
import os
import threading
import time
import unittest
import unittest.mock
from datetime import datetime, timezone

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("notifier", os.path.join(HERE, "notifier.py"))
n = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(n)


class FakeLoad:
    writers = ["pc:r-w00", "pc:r-w01"]
    watchers = ["pc:r-o00", "pc:r-o01"]
    held = {"p-1": "pc:r-w00"}


def event(verb, task, actor, stamp_s):
    return {"verb": verb, "task": task, "actor": actor, "stamp_s": stamp_s,
            "stamp": int(stamp_s * 1000) << 16}


class ExpectedNotices(unittest.TestCase):
    def test_subscriber_kinds_go_to_every_watcher(self):
        events = {"e1": event("claimed", "p-2", "pc:r-w01", 10.0),
                  "e2": event("closed", "p-2", "pc:r-w01", 11.0),
                  "e3": event("blocked", "p-3", "pc:r-w01", 12.0)}
        want, ready = n.expected_notices(events, FakeLoad)
        self.assertEqual(ready, {})
        self.assertEqual(want, {(w, k, e) for w in FakeLoad.watchers
                                for e, k in (("e1", "claimed"), ("e2", "closed"), ("e3", "blocked"))})

    def test_a_note_tells_the_holder_unless_it_wrote_it(self):
        events = {"e1": event("note_added", "p-1", "pc:r-w01", 10.0),
                  "e2": event("note_added", "p-1", "pc:r-w00", 11.0),
                  "e3": event("note_added", "p-9", "pc:r-w01", 12.0)}
        want, _ = n.expected_notices(events, FakeLoad)
        self.assertEqual(want, {("pc:r-w00", "note_added", "e1")})

    def test_creates_and_unblocks_are_ready_groups(self):
        events = {"e1": event("created", "p-2", "pc:r-w01", 10.0),
                  "e2": event("unblocked", "p-2", "pc:r-w01", 11.0),
                  "e3": event("note_added", "p-2", "pc:r-w01", 12.0)}
        want, ready = n.expected_notices(events, FakeLoad)
        self.assertEqual(want, set())
        self.assertEqual(set(ready), {"e1", "e2"})
        self.assertEqual(ready["e1"], {(w, "ready", "e1") for w in FakeLoad.watchers})

    def test_other_agents_events_are_left_out(self):
        events = {"e1": event("closed", "p-2", "pc:someone", 10.0)}
        self.assertEqual(n.expected_notices(events, FakeLoad), (set(), {}))

    def test_an_expiry_by_the_reaper_goes_to_every_watcher(self):
        events = {"e1": event("expired", "p-2", None, 10.0)}
        want, _ = n.expected_notices(events, FakeLoad)
        self.assertEqual(want, {(w, "expired", "e1") for w in FakeLoad.watchers})


class JudgeReady(unittest.TestCase):
    def setUp(self):
        self.events = {"c": event("created", "p-2", "pc:r-w01", 10.0),
                       "k": event("claimed", "p-2", "pc:r-w01", 11.0)}
        _, self.ready = n.expected_notices(self.events, FakeLoad)

    def test_whole_group_is_sent(self):
        self.assertEqual(n.judge_ready(self.ready, set(self.ready["c"]), self.events, 3.0),
                         (1, 0, [], []))

    def test_absent_is_allowed_when_the_task_moved_on_within_grace(self):
        self.assertEqual(n.judge_ready(self.ready, set(), self.events, 3.0), (0, 1, [], []))

    def test_absent_is_missing_past_the_grace(self):
        self.assertEqual(n.judge_ready(self.ready, set(), self.events, 0.5), (0, 0, ["c"], []))

    def test_absent_with_no_later_event_is_missing(self):
        events = {"c": self.events["c"]}
        self.assertEqual(n.judge_ready(self.ready, set(), events, 3.0), (0, 0, ["c"], []))

    def test_some_watchers_and_not_others_is_partial(self):
        one = {("pc:r-o00", "ready", "c")}
        self.assertEqual(n.judge_ready(self.ready, one, self.events, 3.0), (0, 0, [], ["c"]))


class BeforeTheSubscriptions(unittest.TestCase):
    def test_events_before_the_subscriptions_are_optional(self):
        events = {"x": event("expired", "p-9", None, 5.0),
                  "c": event("created", "p-2", "pc:r-w01", 6.0),
                  "k": event("claimed", "p-2", "pc:r-w01", 11.0)}
        want, ready = n.expected_notices(events, FakeLoad)
        required, ready, optional = n.split_by_time(want, ready, events, 10.0)
        self.assertEqual(required, {(w, "claimed", "k") for w in FakeLoad.watchers})
        self.assertEqual(ready, {})
        self.assertEqual(optional, {(w, kind, e) for w in FakeLoad.watchers
                                    for e, kind in (("x", "expired"), ("c", "ready"))})


class Figures(unittest.TestCase):
    def test_bucket_quantile_reads_prometheus_labels(self):
        b = {"1": 90.0, "2.5": 96.0, "5": 99.0, "7.5": 100.0, "+Inf": 100.0}
        self.assertEqual([n.bucket_quantile(b, q) for q in (0.5, 0.95, 0.99)], [1, 2.5, 5])
        self.assertIsNone(n.bucket_quantile({"+Inf": 0}, 0.5))

    def test_bucket_counts_are_cumulative(self):
        c = n.bucket_counts([0.2, 1.0, 1.5, 400.0])
        self.assertEqual((c["1"], c["2.5"], c["300"], c["+Inf"]), (2, 3, 3, 4))

    def test_timestamps_keep_their_nanoseconds_to_a_microsecond(self):
        whole = datetime(2026, 12, 11, 19, 19, 31, tzinfo=timezone.utc).timestamp()
        self.assertAlmostEqual(n.parse_ts("2026-12-11T19:19:31.001565123Z"), whole + 0.001565, places=5)
        self.assertEqual(n.parse_ts("2026-12-11T19:19:31Z"), whole)

    def test_a_stream_cursor_is_its_stamp(self):
        stamp = (1_796_930_371_001 << 16) + 7
        secs, raw = n.stamp_seconds(f"{stamp}.3")
        self.assertEqual(raw, stamp)
        self.assertAlmostEqual(secs, 1_796_930_371.001)


class AuditCatches(unittest.TestCase):
    """`audit` end to end on a made-up run, with the stream and the inboxes faked: a complete
    run passes, and each kind of failure planted in it is counted."""

    W, O = FakeLoad.writers, FakeLoad.watchers

    def setUp(self):
        w00, w01 = self.W
        self.feed = {"c": event("created", "p-2", w01, 10.0), "k": event("claimed", "p-2", w01, 20.0),
                     "n": event("note_added", "p-1", w01, 21.0), "x": event("closed", "p-2", w01, 22.0)}
        self.inbox = {w: [] for w in self.W + self.O}
        for o in self.O:
            for kind, eid in (("ready", "c"), ("claimed", "k"), ("closed", "x")):
                self.notice(o, kind, eid)
        self.notice(w00, "note_added", "n")
        self.log = [{"agent": w01, "op": op, "code": 0, "sent": t - 0.01, "answered": t}
                    for op, t in (("create", 10.0), ("claim", 20.0), ("note", 21.0), ("close", 22.0))]
        self._saved = n.StreamReader, n.read_inbox

    def tearDown(self):
        n.StreamReader, n.read_inbox = self._saved

    def notice(self, agent, kind, eid):
        box = self.inbox[agent]
        stamp_s = self.feed[eid]["stamp_s"] if eid in self.feed else 1.0
        box.append({"number": len(box) + 1, "agent": agent, "kind": kind, "event": eid,
                    "created_at": datetime.fromtimestamp(stamp_s + 0.5, timezone.utc)
                    .strftime("%Y-%m-%dT%H:%M:%S.%fZ")})

    def audit(self):
        feed = {k: dict(v, seen=v["stamp_s"] + 0.5) for k, v in self.feed.items()}

        class Reader:
            def __init__(self, *_a, **_k):
                self.events, self.started, self.late = feed, 0.0, []
                self.stop = n.threading.Event()
                self.thread = n.threading.Thread(target=lambda: None)

            def start(self):
                self.thread.start()
                return self

        n.StreamReader = Reader
        n.read_inbox = lambda c: list(self.inbox[c.agent])
        load = type("Load", (FakeLoad,), {"log": self.log, "push": {}, "subscribed_at": 0.0,
                                          "renew_failures": []})()
        stubs = type("Stubs", (), {"batches": [], "bad_signatures": 0})()
        client = n.Client("http://127.0.0.1:9", "t", "pc:r-admin")
        r = n.audit(load, client, Reader(), 0, stubs, None, None, 3.0)
        return {k: r[k] for k in ("missing", "invented", "repeated", "lost_writes")}

    def test_a_complete_run_passes(self):
        self.assertEqual(self.audit(), {"missing": 0, "invented": 0, "repeated": 0, "lost_writes": {}})

    def test_a_dropped_notice_is_missing(self):
        self.inbox[self.O[1]] = [x for x in self.inbox[self.O[1]] if x["event"] != "k"]
        self.assertEqual(self.audit()["missing"], 1)

    def test_a_dropped_holder_notice_is_missing(self):
        self.inbox[self.W[0]] = []
        self.assertEqual(self.audit()["missing"], 1)

    def test_a_ready_one_watcher_lacks_is_missing(self):
        self.inbox[self.O[0]] = [x for x in self.inbox[self.O[0]] if x["kind"] != "ready"]
        self.assertEqual(self.audit()["missing"], 1)

    def test_a_ready_every_watcher_lacks_past_the_grace_is_missing(self):
        for o in self.O:
            self.inbox[o] = [x for x in self.inbox[o] if x["kind"] != "ready"]
        self.assertEqual(self.audit()["missing"], len(self.O))

    def test_a_duplicate_is_repeated(self):
        self.notice(self.O[0], "claimed", "k")
        self.assertEqual(self.audit(), {"missing": 0, "invented": 0, "repeated": 1, "lost_writes": {}})

    def test_a_duplicate_of_an_event_before_the_run_is_repeated(self):
        self.notice(self.O[0], "expired", "older")
        self.notice(self.O[0], "expired", "older")
        self.assertEqual(self.audit()["repeated"], 1)

    def test_a_notice_no_event_calls_for_is_invented(self):
        self.notice(self.O[0], "blocked", "k")
        self.notice(self.W[1], "note_added", "n")
        self.assertEqual(self.audit()["invented"], 2)

    def test_an_answered_write_with_no_event_is_lost(self):
        del self.feed["n"]
        self.inbox[self.W[0]] = []
        self.assertEqual(self.audit()["lost_writes"], {f"{self.W[1]} note_added": 1})


class StreamResumes(unittest.TestCase):
    def test_a_broken_stream_resumes_from_its_last_item(self):
        asked, stamp = [], 1_796_930_371_001 << 16

        class H(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_GET(self):
                asked.append(self.headers.get("Last-Event-ID"))
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                if len(asked) == 1:  # two items, then the connection breaks
                    for i in range(2):
                        cursor = f"{stamp + i}.0"
                        item = {"cursor": cursor, "entry": {"id": f"e{i}", "verb": "created",
                                                            "task": "p-1", "actor": {"agent": "pc:x"}}}
                        self.wfile.write(f"id: {cursor}\ndata: {json.dumps(item)}\n\n".encode())

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        reader = n.StreamReader(n.Client(f"http://127.0.0.1:{server.server_address[1]}", "t", "pc:r"))
        reader.start()
        deadline = time.time() + 10
        while len(asked) < 2 and time.time() < deadline:
            time.sleep(0.05)
        reader.stop.set()
        server.shutdown()
        self.assertEqual(set(reader.events), {"e0", "e1"})
        self.assertEqual(asked[:2], [None, f"{stamp + 1}.0"])


class StackMatchesTheUnit(unittest.TestCase):
    def test_musterd_runs_with_the_deployments_allocator_setting_and_limit(self):
        """Without the unit's `MALLOC_ARENA_MAX`, a scratch `musterd` at N4 ran out of its 368M
        reading a feed backlog, and an export of it exited 6 (GitHub #506)."""
        with open(os.path.join(n.REPO, "deploy", "systemd", "musterd.service")) as f:
            unit = f.read().splitlines()
        arenas = [line for line in unit if line.startswith("Environment=MALLOC_")]
        self.assertEqual(len(arenas), 1)
        stack = n.Stack.__new__(n.Stack)
        stack.dir = "/scratch"
        stack.m = {"unit": "u", "musterd": "musterd", "musterd_max": "368M"}
        with unittest.mock.patch.object(n.subprocess, "run") as run:
            stack.start_musterd()
        command = run.call_args.args[0]
        self.assertIn("--setenv=" + arenas[0].removeprefix("Environment="), command)
        self.assertIn("MemoryMax=368M", unit)
        self.assertIn("MemoryMax=368M", command)


if __name__ == "__main__":
    unittest.main()
