"""Tests of rex-agent's quota bookkeeping that concern an agy account's pools (GitHub #633): the
Gemini and the Claude+GPT groups have separate quotas, so one running out is recorded, warned
about, cleared and announced as available again for that pool alone. Provider tooling, Rex and
the orchestrator are never called: the quota readers and the push are faked. The script is
loaded as a module with HOME and REX_AGENT_HOME in a temporary folder
(test_rex_agent_codex_launch.Base)."""

import argparse
import contextlib
import io
import json
import os
import time
import unittest
from unittest import mock

import test_rex_agent_codex_launch as launch

GEMINI, CLAUDE_GPT = "gemini", "claude+gpt"


class Base(launch.Base):
    def setUp(self):
        super().setUp()
        self.now = time.time()
        self.acct = {"provider": "agy", "label": "default", "home": self.tmp.name}
        self.windows = [
            {"name": "gemini 5h", "group": GEMINI, "used": 49, "resets_at": self.now + 3600},
            {"name": "claude+gpt 5h", "group": CLAUDE_GPT, "used": 100,
             "resets_at": self.now + 7200}]
        for patch in (mock.patch.dict(self.ra.QUOTA_READERS, {"agy": lambda acct, now: {
                          "status": "ok", "windows": self.windows}}),
                      mock.patch.object(self.ra, "find_account", lambda p, label: self.acct),
                      mock.patch.object(self.ra, "start_quota_watch", lambda: None)):
            patch.start()
            self.addCleanup(patch.stop)

    def mark(self, scope, hours=2, **kw):
        return self.ra.mark_exhausted("agy", "default", "ResourceExhausted (HTTP 429): quota",
                                      self.now + hours * 3600, scope=scope, now=self.now, **kw)

    def guard(self, model):
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            self.ra.quota_guard("agy", self.acct, model, False)
        return err.getvalue()

    def state(self):
        return json.loads(open(self.ra.QUOTA_STATE).read())


class PoolExhaustionTest(Base):
    def test_a_pools_exhaustion_is_kept_apart_from_the_accounts_and_the_other_pools(self):
        self.mark(CLAUDE_GPT)
        self.assertEqual(list(self.state()), ["agy/default#claude+gpt"])
        self.mark(GEMINI, hours=1)
        self.assertEqual(sorted(self.state()), ["agy/default#claude+gpt", "agy/default#gemini"])
        self.mark(None)
        self.assertEqual(len(self.state()), 3)

    def test_an_older_rex_agents_entry_is_replaced_and_who_waits_for_it_is_kept(self):
        old = {"provider": "agy", "account": "default", "scope": CLAUDE_GPT, "since": self.now,
               "exhausted_until": self.now + 60, "notify": [{"name": "first"}]}
        os.makedirs(os.path.dirname(self.ra.QUOTA_STATE), exist_ok=True)
        self.ra.write_json(self.ra.QUOTA_STATE, {"agy/default": old})
        self.mark(GEMINI)  # the other pool's: the old entry stays
        self.assertEqual(sorted(self.state()), ["agy/default", "agy/default#gemini"])
        self.mark(CLAUDE_GPT, orchestrator={"name": "second"})
        self.assertEqual(sorted(self.state()), ["agy/default#claude+gpt", "agy/default#gemini"])
        self.assertEqual([o["name"] for o in self.state()["agy/default#claude+gpt"]["notify"]],
                         ["first", "second"])

    def test_a_pool_with_an_old_and_a_new_entry_keeps_the_waiters_of_both(self):
        base = {"provider": "agy", "account": "default", "scope": CLAUDE_GPT, "since": self.now,
                "exhausted_until": self.now + 60}
        os.makedirs(os.path.dirname(self.ra.QUOTA_STATE), exist_ok=True)
        self.ra.write_json(self.ra.QUOTA_STATE, {
            "agy/default": dict(base, notify=[{"name": "old"}, {"name": "both"}]),
            "agy/default#claude+gpt": dict(base, notify=[{"name": "new"}, {"name": "both"}])})
        self.mark(CLAUDE_GPT, orchestrator={"name": "latest"})
        self.assertEqual(list(self.state()), ["agy/default#claude+gpt"])
        self.assertEqual([o["name"] for o in self.state()["agy/default#claude+gpt"]["notify"]],
                         ["new", "both", "old", "latest"])

    def test_quota_says_which_pool_is_exhausted_and_not_the_account(self):
        self.mark(CLAUDE_GPT)
        rec = self.ra.quota_for(self.acct, now=self.now)
        self.assertNotIn("exhausted_until", rec)
        self.assertEqual(list(rec["pools_exhausted"]), [CLAUDE_GPT])

    def test_a_gemini_spawn_is_not_warned_about_the_claude_and_gpt_pool(self):
        self.windows[1]["used"] = 10  # the window's own percentage says nothing either
        self.mark(CLAUDE_GPT)
        self.assertEqual(self.guard("gemini-3-pro"), "")
        said = self.guard("claude-sonnet-4-6")
        self.assertIn("claude+gpt pool is marked exhausted", said)
        self.assertNotIn("gemini pool", said)

    def test_a_spawn_that_could_be_in_any_pool_is_told_of_each_exhausted_one(self):
        self.windows[1]["used"] = 10
        self.mark(CLAUDE_GPT)
        self.assertIn("claude+gpt pool is marked exhausted", self.guard("some-new-model"))

    def test_the_whole_account_exhausted_warns_every_spawn(self):
        self.mark(None)
        self.assertIn("marked exhausted until", self.guard("gemini-3-pro"))

    def test_a_pool_is_announced_as_available_by_its_own_name(self):
        entry = self.mark(CLAUDE_GPT)
        self.windows[1]["used"] = 3
        verdict, text = self.ra.quota_recheck(entry, now=self.now + 8000)
        self.assertEqual(verdict, "available")
        self.assertIn("agy account default (claude+gpt pool) is available again", text)

    def test_a_pool_that_is_back_is_not_held_by_the_other_pools_full_window(self):
        entry = self.mark(GEMINI, hours=1)
        # claude+gpt is at 100%: it must not keep gemini "exhausted" at the reset.
        verdict, text = self.ra.quota_recheck(entry, now=self.now + 4000)
        self.assertEqual(verdict, "available")
        self.assertIn("(gemini pool)", text)

    def test_the_note_for_the_orchestrator_names_the_pool(self):
        self.assertIn("agy account default (claude+gpt pool) exhausted until",
                      self.ra.exhaustion_note(self.mark(CLAUDE_GPT), now=self.now))

    def test_a_worker_turn_that_ends_on_the_error_marks_its_model_s_pool(self):
        d, meta = self.run_dir("w1", agent="agy", model="claude-sonnet-4-6")
        note = self.ra.record_worker_quota_error(
            d, meta, "agy", "RESOURCE_EXHAUSTED (code 429): quota reached. Resets in 2h",
            scope=self.ra.agy_scope(meta["model"]))
        self.assertEqual(list(self.state()), ["agy/default#claude+gpt"])
        self.assertIn("(claude+gpt pool)", note)

    def test_a_pool_whose_reset_has_passed_warns_no_spawn(self):
        self.windows[1]["used"] = 10
        entry = self.mark(CLAUDE_GPT)
        entry["exhausted_until"] = self.now - 60  # its reset passed, the recheck is pending
        self.ra.write_json(self.ra.QUOTA_STATE, {"agy/default#claude+gpt": entry})
        self.assertEqual(self.guard("claude-sonnet-4-6"), "")

    def mark_by_hand(self, mark, pool):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), mock.patch.object(self.ra, "own_claude_session",
                                                                lambda: None), \
                mock.patch.object(self.ra, "own_agy_session", lambda: None):
            self.ra.cmd_quota(argparse.Namespace(clear=None, pool=pool, mark=mark, until="2h",
                                                 json=False, provider=None, account=None,
                                                 refresh=False, no_watch=True))
        return out.getvalue()

    def test_marking_by_hand_takes_a_pool_and_only_agys_two(self):
        self.assertIn("(gemini pool)", self.mark_by_hand("agy/default", GEMINI))
        self.assertEqual(list(self.state()), ["agy/default#gemini"])
        for mark, pool in (("agy/default", "Gemini"), ("codex/default", GEMINI),
                           ("agy/default", "other")):
            with self.subTest(mark=mark, pool=pool), self.assertRaises(SystemExit), \
                    contextlib.redirect_stderr(io.StringIO()):
                self.mark_by_hand(mark, pool)
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            self.ra.cmd_quota(argparse.Namespace(clear="agy/default", pool="Gemini", mark=None))
        self.assertEqual(list(self.state()), ["agy/default#gemini"])

    def test_the_text_listing_shows_each_pool(self):
        self.mark(CLAUDE_GPT)
        out = io.StringIO()
        with mock.patch.object(self.ra, "load_accounts", lambda **kw: [self.acct]), \
                contextlib.redirect_stdout(out):
            self.ra.cmd_quota(argparse.Namespace(clear=None, mark=None, pool=None, json=False,
                                                 provider=None, account=None, refresh=False))
        self.assertIn("claude+gpt pool exhausted until", out.getvalue())

    def clear(self, pool=None):
        with contextlib.redirect_stdout(io.StringIO()):
            self.ra.cmd_quota(argparse.Namespace(clear="agy/default", pool=pool, mark=None,
                                                 json=False, provider=None, account=None,
                                                 refresh=False))

    def test_clearing_a_pool_leaves_the_others_and_clearing_the_account_takes_all(self):
        self.mark(CLAUDE_GPT)
        self.mark(GEMINI)
        self.mark(None)
        self.clear(pool=GEMINI)
        self.assertEqual(sorted(self.state()), ["agy/default", "agy/default#claude+gpt"])
        self.clear()
        self.assertEqual(self.state(), {})

    def listed(self, accounts):
        out = io.StringIO()
        with mock.patch.object(self.ra, "load_accounts", lambda **kw: accounts), \
                contextlib.redirect_stdout(out):
            self.ra.cmd_quota(argparse.Namespace(clear=None, mark=None, pool=None, json=True,
                                                 provider=None, account=None, refresh=False))
        return json.loads(out.getvalue())

    def test_quota_lists_each_pool_under_its_account_once(self):
        self.mark(CLAUDE_GPT)
        self.mark(GEMINI)
        rows = self.listed([self.acct])
        self.assertEqual([r["account"] for r in rows], ["default"])
        self.assertEqual(sorted(rows[0]["pools_exhausted"]), [CLAUDE_GPT, GEMINI])

    def test_an_account_no_longer_configured_is_listed_once_with_its_pools(self):
        self.mark(CLAUDE_GPT)
        self.mark(GEMINI)
        rows = self.listed([])
        self.assertEqual([(r["provider"], r["account"]) for r in rows], [("agy", "default")])
        self.assertEqual(sorted(rows[0]["pools_exhausted"]), [CLAUDE_GPT, GEMINI])


if __name__ == "__main__":
    unittest.main()
