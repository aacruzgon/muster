"""Tests of notifier.py's audit rules, which decide whether a load run lost, invented or
repeated a notice. Run: python3 -I -B -m unittest discover -s tests/latency -p 'test_*.py' -v"""

import importlib.util
import os
import unittest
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


if __name__ == "__main__":
    unittest.main()
