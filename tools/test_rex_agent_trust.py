"""Tests of rex-agent's handling of Claude Code's folder trust prompt (#229): reading the screen
(tools/rex-agent/tests/trust-screens: Claude Code 2.1.346's wording, captured from the real
program, and the older one, reconstructed from the old parser because no capture was kept),
the rule that only a worker's own folders are accepted, `trust-watch` pressing Down then Enter and
never Enter on "No, exit", and `deliver` holding a message for a worker whose pane is at a prompt
instead of pasting it there. Rex is replaced by a fake, and the script is loaded as a module with
HOME and REX_AGENT_HOME in a temporary folder."""

import argparse
import contextlib
import importlib.machinery
import importlib.util
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "rex-agent", "rex-agent")
MODULE = os.path.join(HERE, "rex-agent", "rex_agent.py")
SCREENS = os.path.join(HERE, "rex-agent", "tests", "trust-screens")
ENV_KEYS = ("REX_AGENT_CONFIG", "REX_AGENT_HOME", "REX_AGENT_WORKTREE_ROOT", "REX_AGENT_SHARE",
            "REX_AGENT_AGY_HOOKS", "HOME")

# The folders on the captured 2.1.346 screens.
WT = "/Volumes/P7/worktrees/probe-git-1/wt"
REPO = "/Volumes/P7/worktrees/.agent-share/m-trust/probe-git-1"
YES_WT = "/Volumes/P7/worktrees/probe-yes-171145/wt"
YES_REPO = "/Volumes/P7/worktrees/.agent-share/m-trust/probe-yes-171145"
LONG_WT = ("/Volumes/P7/worktrees/probe-git-1/a-long-worktree-folder-name-that-makes-the-path-"
           "wrap-around/wt")
LONG_REPO = ("/Volumes/P7/worktrees/.agent-share/m-trust/probe-git-repo-with-a-rather-long-name-"
             "so-that-its-path-wraps-in-the-pane-x")
NO_REPO = "/Volumes/P7/m-pr232-probe-nongit"  # 2.1.346-no-repository.txt: not in a git repo
ADD_SHARE = "/Users/someone/.claude/rex-agent/share/rtrust-180857-b"
# 2.1.358's
HOME_358 = "/Users/someone/.cache/fanout-trust-probe/"
WT_358, REPO_358 = "/Volumes/P7/worktrees/repo/trust-probe", HOME_358 + "repo"
LONG_WT_358 = ("/Volumes/P7/worktrees/repo/a-very-long-worktree-name-that-has-to-wrap-in-an-eighty-"
               "column-pane-because-it-is-long")
LONG_REPO_358 = HOME_358 + "a-long-folder-name-for-the-repository-so-its-path-wraps-too-in-the-pane"
NO_PROMPT = "\n ▐▛███▛█   Claude Code v2.1.346\n\n❯ \n"


def screen(name):
    with open(os.path.join(SCREENS, name)) as f:
        return f.read()


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.saved = {k: os.environ.get(k) for k in ENV_KEYS}
        for k in ENV_KEYS:
            os.environ.pop(k, None)
        os.environ["HOME"] = self.tmp.name
        os.environ["REX_AGENT_HOME"] = os.path.join(self.tmp.name, "ra")
        loader = importlib.machinery.SourceFileLoader("rex_agent_trust_under_test", MODULE)
        spec = importlib.util.spec_from_loader(loader.name, loader)
        self.ra = importlib.util.module_from_spec(spec)
        loader.exec_module(self.ra)
        # The captured screens' paths exist on the Mac they came from, not here.
        self.known = [WT, REPO, YES_WT, YES_REPO, LONG_WT, LONG_REPO, NO_REPO,
                      WT_358, REPO_358, LONG_WT_358, LONG_REPO_358]
        self.ra._path_prefix_exists = lambda p: any(k.startswith(p) for k in self.known)

    def tearDown(self):
        for k, v in self.saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        self.tmp.cleanup()

    def make_run(self, name, **meta):
        d = self.ra.run_dir(name)
        os.makedirs(d, exist_ok=True)
        meta = dict({"name": name, "agent": "claude", "session": "session:s", "block": "block:b",
                     "created": time.time()}, **meta)
        with open(os.path.join(d, "meta.json"), "w") as f:
            json.dump(meta, f)
        return d, meta


class ParseTest(Base):
    def test_2_1_346_as_it_first_appears(self):
        s = screen("2.1.346-no-selected.txt")
        self.assertEqual(self.ra.parse_trust_prompt(s), (WT, REPO, "No, exit"))
        self.assertFalse(self.ra.trust_choice_is_yes("No, exit"))
        self.assertTrue(self.ra.trust_prompt_on_screen(s))

    def test_2_1_346_with_yes_selected(self):
        path, repo, choice = self.ra.parse_trust_prompt(screen("2.1.346-yes-selected.txt"))
        self.assertEqual((path, repo), (YES_WT, YES_REPO))
        self.assertEqual(choice, "Yes, I trust this folder and its repository")
        self.assertTrue(self.ra.trust_choice_is_yes(choice))

    def test_2_1_346_wrapped_paths_and_the_gutter(self):
        # No blank line ends either path: the sentence after each is not taken for part of it.
        self.assertEqual(self.ra.parse_trust_prompt(screen("2.1.346-wrapped.txt")),
                         (LONG_WT, LONG_REPO, "No, exit"))

    def test_a_wrapped_path_not_on_disk_is_cut_short_never_run_on(self):
        self.known = []
        path, repo, _ = self.ra.parse_trust_prompt(screen("2.1.346-wrapped.txt"))
        self.assertEqual(path, "/Volumes/P7/worktrees/probe-git-1/a-long-worktree-folder-name-"
                               "that-makes-the-p")
        self.assertTrue(repo.endswith("-rather-long"))

    def test_2_1_346_outside_a_repository(self):
        # Captured by the audit: a folder in no git repository has no repository section.
        self.assertEqual(self.ra.parse_trust_prompt(screen("2.1.346-no-repository.txt")),
                         (NO_REPO, None, "No, exit"))

    def test_2_1_358(self):
        parse, yes = self.ra.parse_trust_prompt, "Yes, I trust this repository"
        for name, want in (("repository", (WT_358, REPO_358, "No, exit")),
                           ("yes-selected", (WT_358, REPO_358, yes)),
                           ("wrapped", (LONG_WT_358, LONG_REPO_358, "No, exit")),
                           ("folder", (HOME_358 + "plain", None, "No, exit")),
                           ("add-dir", (HOME_358 + "add-dir-share", None, "No, start without it"))):
            s = screen("2.1.358-%s.txt" % name)
            self.assertEqual(parse(s), want, name)
            self.assertTrue(self.ra.trust_prompt_on_screen(s), name)
        self.assertTrue(self.ra.trust_choice_is_yes(yes))
        self.assertFalse(self.ra.trust_choice_is_yes("No, start without it"))

    def test_2_1_358_yes_for_a_repository_is_never_read_as_the_folder_alone(self):
        s = screen("2.1.358-yes-selected.txt")
        cut = s.replace(" Opened from %s\n" % WT_358, "")
        self.assertNotEqual(cut, s)
        self.assertIsNone(self.ra.parse_trust_prompt(cut))

    def test_yes_for_a_repository_whose_section_is_not_on_screen(self):
        # "Yes, I trust this folder and its repository" with the repository section missing (a
        # screen caught mid-redraw): not read, so never accepted as a plain folder.
        s = screen("2.1.346-no-selected.txt")
        cut = s.replace(" This folder is part of the repository at:\n " + REPO + "\n", "")
        self.assertNotEqual(cut, s)
        self.assertIsNone(self.ra.parse_trust_prompt(cut))
        self.assertTrue(self.ra.trust_prompt_on_screen(cut))

    def test_the_old_wording(self):
        # Reconstructed screens (see the fixtures' README), not captures.
        self.assertEqual(self.ra.parse_trust_prompt(screen("old-workspace.txt")),
                         ("/Users/someone/work/app/.claude/worktrees/w1", None, "No, exit"))
        self.assertEqual(self.ra.parse_trust_prompt(screen("old-add-dir.txt")),
                         ("/Users/someone/.claude/rex-agent/share/w1", None,
                          "Yes, I trust this folder"))

    def test_2_1_346_add_dir(self):
        s = screen("2.1.346-add-dir.txt")
        self.assertEqual(self.ra.parse_trust_prompt(s), (ADD_SHARE, None, "No, exit"))
        self.assertTrue(self.ra.trust_choice_is_yes("Yes, add it"))
        self.assertTrue(self.ra.trust_prompt_on_screen(s))

    def test_no_prompt_and_a_prompt_it_cant_read(self):
        self.assertIsNone(self.ra.parse_trust_prompt(NO_PROMPT))
        self.assertFalse(self.ra.trust_prompt_on_screen(NO_PROMPT))
        changed = screen("2.1.346-no-selected.txt").replace("enter to confirm", "press return")
        self.assertIsNone(self.ra.parse_trust_prompt(changed))
        self.assertTrue(self.ra.trust_prompt_on_screen(changed))
        # A repository section whose path can't be found: not read, so never accepted.
        gone = screen("2.1.346-no-selected.txt").replace(" " + REPO + "\n", " (see above)\n")
        self.assertIsNone(self.ra.parse_trust_prompt(gone))

    def test_exit_options_are_never_yes(self):
        for choice in ("", "No, exit", "Yes, and exit", "No"):
            self.assertFalse(self.ra.trust_choice_is_yes(choice), choice)

    def test_path_prefix_on_disk(self):
        # The real function, not the stand-in setUp put in its place.
        loader = importlib.machinery.SourceFileLoader("rex_agent_trust_fs", MODULE)
        spec = importlib.util.spec_from_loader(loader.name, loader)
        fresh = importlib.util.module_from_spec(spec)
        loader.exec_module(fresh)
        top = os.path.join(self.tmp.name, "a folder")
        os.makedirs(os.path.join(top, "worker-one"))
        self.assertTrue(fresh._path_prefix_exists(os.path.join(top, "worker-one")))
        self.assertTrue(fresh._path_prefix_exists(os.path.join(top, "work")))
        self.assertTrue(fresh._path_prefix_exists(top + "/"))
        self.assertFalse(fresh._path_prefix_exists(os.path.join(top, "worker-oneQuick")))
        # A path with a space, wrapped where the space was (the space is not on either line).
        lines = [top[:-len(" folder")], "folder/worker-one", "Quick safety check"]
        self.assertEqual(fresh._wrapped_path(lines, 0), os.path.join(top, "worker-one"))


class OwnTest(Base):
    def test_own_folders_and_the_repository_they_came_from(self):
        meta = {"worktree": WT, "cwd": WT, "share": "/s/w1", "repo": REPO}
        self.assertTrue(self.ra.trust_is_own(WT, REPO, meta))
        self.assertTrue(self.ra.trust_is_own(WT + "/sub", None, meta))
        self.assertTrue(self.ra.trust_is_own("/s/w1", None, meta))
        self.assertFalse(self.ra.trust_is_own("/Volumes/P7/worktrees/other", None, meta))
        self.assertFalse(self.ra.trust_is_own(WT, "/some/other/repo", meta))

    def test_a_folder_whose_name_only_starts_like_its_own(self):
        meta = {"worktree": "/nonexistent-root/wt", "cwd": "/nonexistent-root/wt"}
        self.assertTrue(self.ra.trust_is_own("/nonexistent-root/wt/sub", None, meta))
        self.assertFalse(self.ra.trust_is_own("/nonexistent-root/wt2", None, meta))
        self.assertFalse(self.ra.trust_is_own("/nonexistent-root/w", None, meta))
        self.assertFalse(self.ra.trust_is_own("/nonexistent-root/wt", "/nonexistent-root/wt2",
                                              dict(meta, repo="/nonexistent-root/wt-repo")))

    def test_a_link_out_of_its_own_folder(self):
        own = os.path.join(self.tmp.name, "own")
        foreign = os.path.join(self.tmp.name, "foreign")
        os.makedirs(own)
        os.makedirs(foreign)
        os.symlink(foreign, os.path.join(own, "link"))
        meta = {"worktree": own, "cwd": own}
        self.assertTrue(self.ra.trust_is_own(own, None, meta))
        self.assertFalse(self.ra.trust_is_own(os.path.join(own, "link"), None, meta))
        self.assertFalse(self.ra.trust_is_own(own, os.path.join(own, "link"), meta))

    def test_a_worker_without_a_worktree(self):
        # spawn without -w: the cwd is the repository itself.
        self.assertTrue(self.ra.trust_is_own(REPO, REPO, {"cwd": REPO}))
        self.assertFalse(self.ra.trust_is_own(REPO + "/sub", "/elsewhere", {"cwd": REPO + "/sub"}))


class FakeRex:
    """Rex for one pane: `capture` shows SCREENS[pos], `down` moves to the next screen when
    MOVES, `enter` is recorded and makes the worker take its first prompt. The first captures
    show the screens in BEFORE, one each, if any."""

    def __init__(self, d, screens, moves=True, before=(), then=()):
        self.d, self.screens, self.moves, self.pos, self.keys = d, screens, moves, 0, []
        self.before = list(before)
        self.then = list(then)  # the screens of the prompts that follow an Enter, in order

    def __call__(self, *args, check=True, timeout=None):
        out = ""
        if args[0] == "capture":
            out = self.before.pop(0) if self.before else self.screens[self.pos]
        elif args[0] == "send-key":
            key = args[-1]
            self.keys.append((key, self.screens[self.pos]))
            if key == "down" and self.moves and self.pos + 1 < len(self.screens):
                self.pos += 1
            if key == "enter" and self.then:
                self.screens, self.pos = self.then.pop(0), 0
            elif key == "enter":
                self.screens = [NO_PROMPT]
                self.pos = 0
                hook = os.path.join(self.d, "hook-prompt.json")
                with open(hook, "w") as f:
                    f.write("{}")
                # A real prompt hook fires seconds after trust-watch starts; a file system's
                # coarse clock could date this one before it (seen on CI's Linux runner).
                os.utime(hook, (time.time() + 5, time.time() + 5))
        return argparse.Namespace(returncode=0, stdout=out, stderr="")


class NoFeed:
    def __init__(self, *a):
        pass

    def wait(self, *a, **k):
        time.sleep(0.01)

    def close(self):
        pass


class TrustWatchTest(Base):
    def run_watch(self, name, screens, moves=True, before=(), then=(), **meta):
        d, meta = self.make_run(name, **meta)
        fake = FakeRex(d, screens, moves, before, then)
        pushed = []
        out = io.StringIO()
        with mock.patch.object(self.ra, "rex", fake), \
                mock.patch.object(self.ra, "EventFeed", NoFeed), \
                mock.patch.object(self.ra, "TRUST_WATCH_SECONDS", 1.5), \
                mock.patch.object(self.ra, "TRUST_UNREAD_SECONDS", 0.2), \
                mock.patch.object(self.ra, "push_to_orchestrator",
                                  lambda d, m, text: pushed.append(text)), \
                mock.patch.object(self.ra.time, "sleep", lambda s: None), \
                contextlib.redirect_stdout(out):
            self.ra.cmd_trust_watch(argparse.Namespace(name=name))
        return fake, pushed, out.getvalue(), d

    def test_enter_at_once_when_yes_is_already_selected(self):
        fake, pushed, log, _ = self.run_watch(
            "w1", [screen("2.1.346-yes-selected.txt")], worktree=YES_WT, cwd=YES_WT, repo=YES_REPO)
        self.assertEqual([k for k, _ in fake.keys], ["enter"])
        self.assertEqual(pushed, [])
        self.assertIn("the worker is past its start", log)

    def test_accepts_when_yes_is_selected_after_down(self):
        yes = screen("2.1.346-no-selected.txt").replace(" ❯ No, exit\n   Yes,", "   No, exit\n ❯ Yes,")
        fake, pushed, log, _ = self.run_watch(
            "w2", [screen("2.1.346-no-selected.txt"), yes], worktree=WT, cwd=WT, repo=REPO)
        self.assertEqual([k for k, _ in fake.keys], ["down", "enter"])
        # Enter went to a screen with Yes selected, never "No, exit".
        self.assertEqual(self.ra.parse_trust_prompt(fake.keys[-1][1])[2],
                         "Yes, I trust this folder and its repository")
        self.assertEqual(pushed, [])
        self.assertIn("accepted the trust prompt for %s (repository %s)" % (WT, REPO), log)

    def test_2_1_358_is_accepted_for_its_own_repository_only(self):
        screens = [screen("2.1.358-repository.txt"), screen("2.1.358-yes-selected.txt")]
        fake, pushed, log, _ = self.run_watch("w358", screens, worktree=WT_358, cwd=WT_358,
                                              repo=REPO_358)
        self.assertEqual(([k for k, _ in fake.keys], pushed), (["down", "enter"], []))
        self.assertIn("accepted the trust prompt for %s (repository %s)" % (WT_358, REPO_358), log)
        fake, pushed, _, _ = self.run_watch("w358b", screens, worktree=WT_358, cwd=WT_358,
                                            repo="/elsewhere")
        self.assertEqual((fake.keys, len(pushed)), ([], 1))

    def test_a_prompt_in_words_it_doesnt_know_is_reported_from_claude_codes_status(self):
        new = "\n Is this place yours?\n\n /x\n\n ❯ Leave\n   Stay\n"
        self.assertFalse(self.ra.trust_prompt_on_screen(new))
        for status, told in (({"state": "blocked", "msg": "trust this folder"}, 1),
                             ({"state": "blocked", "msg": "run a command?"}, 0),
                             ({"state": "working", "msg": "trust this folder"}, 0), (None, 0)):
            with mock.patch.object(self.ra, "rex_program_status", lambda meta: status):
                fake, pushed, _, d = self.run_watch("wn%s" % (status or {}).get("msg", "")[:3] + str(
                    len((status or {}).get("state", ""))), [new], worktree=WT, cwd=WT, repo=REPO)
            self.assertEqual((fake.keys, len(pushed)), ([], told), status)

    def test_never_enter_when_down_does_not_reach_yes(self):
        fake, pushed, log, _ = self.run_watch(
            "w3", [screen("2.1.346-no-selected.txt")], moves=False, worktree=WT, cwd=WT, repo=REPO)
        self.assertNotIn("enter", [k for k, _ in fake.keys])
        self.assertIn("could not select Yes", log)
        # Three Downs, once: then the prompt is left to the orchestrator, told once.
        self.assertEqual([k for k, _ in fake.keys], ["down"] * 3)
        self.assertEqual(len(pushed), 1)
        self.assertIn("couldn't select", pushed[0])

    def test_leaves_another_folder_alone_and_tells_the_orchestrator_once(self):
        fake, pushed, log, _ = self.run_watch(
            "w4", [screen("2.1.346-no-selected.txt")],
            worktree="/Volumes/P7/worktrees/x/w4", cwd="/Volumes/P7/worktrees/x/w4",
            repo="/Volumes/P7/worktrees/x")
        self.assertEqual(fake.keys, [])
        self.assertEqual(len(pushed), 1)
        self.assertIn(WT, pushed[0])
        self.assertIn("left alone", log)

    def test_leaves_its_own_folder_alone_when_yes_trusts_a_foreign_repository(self):
        fake, pushed, log, _ = self.run_watch(
            "w5", [screen("2.1.346-no-selected.txt")], worktree=WT, cwd=WT, repo="/elsewhere")
        self.assertEqual(fake.keys, [])
        self.assertEqual(len(pushed), 1)
        self.assertIn("whole repository %s" % REPO, pushed[0])

    def test_reports_a_prompt_it_cant_read(self):
        changed = screen("2.1.346-no-selected.txt").replace("enter to confirm", "press return")
        fake, pushed, log, d = self.run_watch("w6", [changed], worktree=WT, cwd=WT, repo=REPO)
        self.assertEqual(fake.keys, [])
        self.assertEqual(len(pushed), 1)
        self.assertIn("can't read", pushed[0])
        with open(os.path.join(d, "trust-screen.txt")) as f:
            self.assertEqual(f.read(), changed)

    def test_a_prompt_unreadable_for_a_moment_is_not_reported(self):
        # The first capture catches the dialog half drawn; the next one is whole.
        half = "\n".join(screen("2.1.346-yes-selected.txt").splitlines()[:6]) + "\n"
        self.assertIsNone(self.ra.parse_trust_prompt(half))
        self.assertTrue(self.ra.trust_prompt_on_screen(half))
        fake, pushed, log, d = self.run_watch(
            "w8", [screen("2.1.346-yes-selected.txt")], before=[half, half], worktree=YES_WT,
            cwd=YES_WT, repo=YES_REPO)
        self.assertEqual([k for k, _ in fake.keys], ["enter"])
        self.assertEqual(pushed, [])
        self.assertFalse(os.path.exists(os.path.join(d, "trust-screen.txt")))

    def test_accepts_a_folder_outside_any_repository(self):
        s = screen("2.1.346-no-repository.txt")
        yes = s.replace(" ❯ No, exit\n   Yes,", "   No, exit\n ❯ Yes,")
        fake, pushed, log, _ = self.run_watch("w9", [s, yes], cwd=NO_REPO)
        self.assertEqual([k for k, _ in fake.keys], ["down", "enter"])
        self.assertEqual(pushed, [])
        self.assertIn("accepted the trust prompt for %s\n" % NO_REPO, log)

    def test_the_generic_defaults_worktree_then_its_share_folder(self):
        # As in the live test's case B: the worktree's prompt, then --add-dir's for the share.
        ws = screen("2.1.346-no-selected.txt")
        ws_yes = ws.replace(" ❯ No, exit\n   Yes,", "   No, exit\n ❯ Yes,")
        add = screen("2.1.346-add-dir.txt")
        add_yes = add.replace(" ❯ No, exit\n   Yes,", "   No, exit\n ❯ Yes,")
        fake, pushed, log, _ = self.run_watch(
            "wb", [ws, ws_yes], then=[[add, add_yes]], worktree=WT, cwd=WT, repo=REPO,
            share=ADD_SHARE)
        self.assertEqual([k for k, _ in fake.keys], ["down", "enter", "down", "enter"])
        self.assertEqual(self.ra.parse_trust_prompt(fake.keys[-1][1])[2], "Yes, add it")
        self.assertEqual(pushed, [])
        self.assertIn("accepted the trust prompt for %s (repository %s)" % (WT, REPO), log)
        self.assertIn("accepted the trust prompt for %s\n" % ADD_SHARE, log)

    def test_an_add_dir_prompt_for_another_folder_is_left_alone(self):
        fake, pushed, log, _ = self.run_watch(
            "wc", [screen("2.1.346-add-dir.txt")], worktree=WT, cwd=WT, repo=REPO,
            share="/Users/someone/.claude/rex-agent/share/other")
        self.assertEqual(fake.keys, [])
        self.assertEqual(len(pushed), 1)
        self.assertIn(ADD_SHARE, pushed[0])

    def test_an_add_dir_prompt_for_a_look_alike_or_a_parent_is_left_alone(self):
        # The screen asks for .../rtrust-180857-b. A share of .../rtrust-180857 (a prefix of the
        # name, not of the path) or of a folder inside it isn't that folder.
        for i, share in enumerate((ADD_SHARE[:-2], ADD_SHARE + "/sub")):
            fake, pushed, log, _ = self.run_watch(
                "wd%d" % i, [screen("2.1.346-add-dir.txt")], worktree=WT, cwd=WT, repo=REPO,
                share=share)
            self.assertEqual(fake.keys, [], share)
            self.assertEqual(len(pushed), 1, share)
            self.assertNotIn("accepted", log, share)

    def test_a_resumed_workers_old_prompt_hook_does_not_stop_the_watch(self):
        # Revived or resumed (#242): the prompt hook's file from before the restart is older
        # than the watch, so the trust prompt drawn again is still accepted.
        d = self.ra.run_dir("w-old")
        os.makedirs(d)
        hook = os.path.join(d, "hook-prompt.json")
        with open(hook, "w") as f:
            f.write("{}")
        old = time.time() - 600
        os.utime(hook, (old, old))
        fake, pushed, log, _ = self.run_watch(
            "w-old", [screen("2.1.346-yes-selected.txt")], worktree=YES_WT, cwd=YES_WT,
            repo=YES_REPO)
        self.assertEqual([k for k, _ in fake.keys], ["enter"])
        self.assertIn("accepted the trust prompt", log)

    def test_old_wording_still_accepted(self):
        old = screen("old-workspace.txt")
        yes = old.replace(" ❯ 1. No, exit\n   2. Yes,", "   1. No, exit\n ❯ 2. Yes,")
        w = "/Users/someone/work/app/.claude/worktrees/w1"
        fake, pushed, log, _ = self.run_watch("w7", [old, yes], worktree=w, cwd=w,
                                              repo="/Users/someone/work/app")
        self.assertEqual([k for k, _ in fake.keys], ["down", "enter"])


class DeliverBase(Base):
    def deliver(self, name, text, blocked):
        pasted = []
        status = {"state": "blocked", "kind": "permission", "msg": "trust this folder"} \
            if blocked else {"state": "idle"}
        fake = lambda *a, check=True, timeout=None: argparse.Namespace(
            returncode=0, stdout=NO_PROMPT, stderr="")
        with mock.patch.object(self.ra, "rex", fake), \
                mock.patch.object(self.ra, "pane_alive", lambda m: True), \
                mock.patch.object(self.ra, "worker_claude_session", lambda n, m: None), \
                mock.patch.object(self.ra, "rex_program_status", lambda m: status), \
                mock.patch.object(self.ra, "paste_into_pane", lambda m, t: pasted.append(t)):
            note = self.ra.deliver(name, text, sender="orch")
        return note, pasted

    def took_a_prompt(self, d):
        with open(os.path.join(d, "hook-prompt.json"), "w") as f:
            f.write("{}")


class DeliverTest(DeliverBase):
    def test_held_before_its_first_prompt_even_with_nothing_on_screen(self):
        # The live test's case A: a tell right after the spawn, before Claude Code drew anything.
        d, _ = self.make_run("w0")
        note, pasted = self.deliver("w0", "early", blocked=False)
        self.assertEqual(pasted, [])
        self.assertIn("held for its next prompt (it hasn't taken its first prompt yet)", note)
        self.assertIn("[from orch] early", self.ra.held_messages(d))

    def test_held_while_the_pane_is_at_a_prompt_then_handed_over(self):
        d, _ = self.make_run("w1")
        self.took_a_prompt(d)
        note, pasted = self.deliver("w1", "[muster #7] note_added t-1: hi", blocked=True)
        self.assertEqual(pasted, [])
        self.assertIn("held for its next prompt", note)
        held = self.ra.held_messages(d)
        self.assertIn("[from orch] [muster #7] note_added t-1: hi", held)
        self.assertEqual(self.ra.held_messages(d), "")

    def test_held_messages_go_first_once_it_can_take_them(self):
        d, _ = self.make_run("w2")
        self.deliver("w2", "first", blocked=True)
        self.took_a_prompt(d)
        note, pasted = self.deliver("w2", "second", blocked=False)
        self.assertEqual(pasted, ["[from orch] first\n\n[from orch] second"])
        self.assertIn("pasted into its pane", note)

    def test_not_held_and_not_lost_without_a_paste(self):
        d, _ = self.make_run("w4")
        self.deliver("w4", "first", blocked=True)
        self.took_a_prompt(d)
        pasted = []
        with mock.patch.object(self.ra, "pane_alive", lambda m: True), \
                mock.patch.object(self.ra, "worker_claude_session", lambda n, m: None), \
                mock.patch.object(self.ra, "rex_program_status", lambda m: {"state": "idle"}), \
                mock.patch.object(self.ra, "paste_into_pane", lambda m, t: pasted.append(t)):
            with self.assertRaises(self.ra.DeliverError):
                self.ra.deliver("w4", "second", sender="orch", allow_paste=False,
                                raise_on_error=True)
        self.assertEqual(pasted, [])
        self.assertIn("[from orch] first", self.ra.held_messages(d))

    def test_its_first_prompt_came_while_the_message_was_held(self):
        d, _ = self.make_run("w7")
        sent = []
        calls = {"n": 0}

        def session(n, m):  # no inbox at first; up once the first prompt has come
            calls["n"] += 1
            return {"messagingSocketPath": "/s"} if calls["n"] > 1 else None

        def push(dd, body, sender=None):  # the first prompt hook fires as the message is held
            self.ra._jsonl_push(os.path.join(dd, "inbox.jsonl"), {"text": body})
            self.took_a_prompt(dd)

        with mock.patch.object(self.ra, "pane_alive", lambda m: True), \
                mock.patch.object(self.ra, "worker_claude_session", session), \
                mock.patch.object(self.ra, "agy_inbox_push", push), \
                mock.patch.object(self.ra, "claude_socket_send",
                                  lambda sock, text: sent.append(text) or True), \
                mock.patch.object(self.ra, "paste_into_pane", lambda m, t: self.fail("pasted")):
            note = self.ra.deliver("w7", "late", sender="orch")
        self.assertEqual(sent, ["[from orch] late"])
        self.assertIn("delivered to its inbox", note)
        self.assertEqual(self.ra.held_messages(d), "")

    def test_send_paste_refuses_at_a_prompt(self):
        d, _ = self.make_run("w6")
        self.took_a_prompt(d)
        pasted = []
        err = io.StringIO()
        with mock.patch.object(self.ra, "pane_alive", lambda m: True), \
                mock.patch.object(self.ra, "rex_program_status",
                                  lambda m: {"state": "blocked", "msg": "trust this folder"}), \
                mock.patch.object(self.ra, "paste_into_pane", lambda m, t: pasted.append(t)), \
                contextlib.redirect_stderr(err):
            with self.assertRaises(SystemExit):
                self.ra.cmd_send(argparse.Namespace(name="w6", text="hi", paste=True))
        self.assertEqual(pasted, [])
        self.assertIn("waiting at a prompt", err.getvalue())

    def test_send_paste_refuses_before_the_first_prompt(self):
        self.make_run("w8")
        err = io.StringIO()
        with mock.patch.object(self.ra, "pane_alive", lambda m: True), \
                mock.patch.object(self.ra, "rex_program_status", lambda m: {"state": "idle"}), \
                mock.patch.object(self.ra, "paste_into_pane", lambda m, t: self.fail("pasted")), \
                contextlib.redirect_stderr(err):
            with self.assertRaises(SystemExit):
                self.ra.cmd_send(argparse.Namespace(name="w8", text="hi", paste=True))
        self.assertIn("first prompt", err.getvalue())

    def test_the_program_status_wins_over_an_old_prompt_in_the_scrollback(self):
        d, meta = self.make_run("w5")
        fake = lambda *a, check=True, timeout=None: argparse.Namespace(
            returncode=0, stdout=screen("2.1.346-no-selected.txt"), stderr="")
        with mock.patch.object(self.ra, "rex", fake), \
                mock.patch.object(self.ra, "rex_program_status", lambda m: {"state": "working"}):
            self.assertIsNone(self.ra.pane_prompt(meta))

    def test_a_trust_prompt_on_screen_without_a_program_status(self):
        d, meta = self.make_run("w3")
        fake = lambda *a, check=True, timeout=None: argparse.Namespace(
            returncode=0, stdout=screen("2.1.346-no-selected.txt"), stderr="")
        with mock.patch.object(self.ra, "rex", fake), \
                mock.patch.object(self.ra, "rex_program_status", lambda m: None):
            self.assertEqual(self.ra.pane_prompt(meta), "trust this folder")


class ResumedTest(DeliverBase):
    """A revived or resumed worker (#242): the hooks' files from before don't count, its
    SessionStart hook does, and a handover brings it what was held, since it takes no first
    prompt."""

    def setUp(self):
        super().setUp()
        self.handovers = []

    def resumed(self, name):
        d, meta = self.make_run(name)
        self.took_a_prompt(d)  # from before it died
        old = time.time() - 600
        os.utime(os.path.join(d, "hook-prompt.json"), (old, old))
        meta["resumed_at"] = time.time() - 1
        with open(os.path.join(d, "meta.json"), "w") as f:
            json.dump(meta, f)
        return d, meta

    def session_started(self, d, source="resume"):
        with mock.patch.object(self.ra, "start_handover",
                               lambda dd, n: self.handovers.append(n)), \
                mock.patch.object(self.ra.sys, "stdin", io.StringIO(json.dumps(
                    {"session_id": "s-1", "source": source}))), \
                mock.patch.dict(os.environ, {"REX_AGENT_RUN": d}):
            self.ra.cmd_hook(argparse.Namespace(event="session-start"))

    def test_held_after_resume_though_it_took_a_prompt_before(self):
        d, _ = self.resumed("r1")
        self.assertFalse(self.ra.claude_ready(d))
        note, pasted = self.deliver("r1", "right after revive", blocked=False)
        self.assertEqual(pasted, [])
        self.assertIn("held for its next prompt (it was resumed and hasn't come up yet)", note)

    def test_its_session_start_makes_it_ready_and_starts_the_handover(self):
        d, _ = self.resumed("r2")
        self.deliver("r2", "held", blocked=False)
        self.session_started(d)
        self.assertTrue(self.ra.claude_ready(d))
        self.assertEqual(self.handovers, ["r2"])

    def test_no_handover_without_held_messages_or_for_a_fresh_spawn(self):
        d, _ = self.resumed("r3")
        self.session_started(d)
        self.assertEqual(self.handovers, [])
        d2, _ = self.make_run("r4")
        self.deliver("r4", "held", blocked=False)
        self.session_started(d2, source="startup")  # its first prompt hook hands it over
        self.assertEqual(self.handovers, [])
        self.assertTrue(self.ra.claude_ready(d2))

    def test_the_handover_sends_what_was_held_to_its_inbox(self):
        d, _ = self.resumed("r5")
        self.deliver("r5", "one", blocked=False)
        self.deliver("r5", "two", blocked=False)
        sent = []
        tries = {"n": 0}

        def session(n, m):  # the inbox comes up on the third look
            tries["n"] += 1
            return {"messagingSocketPath": "/s"} if tries["n"] >= 3 else None

        with mock.patch.object(self.ra, "worker_claude_session", session), \
                mock.patch.object(self.ra, "claude_socket_send",
                                  lambda sock, text: sent.append(text) or True), \
                mock.patch.object(self.ra.time, "sleep", lambda s: None), \
                contextlib.redirect_stdout(io.StringIO()):
            self.ra.cmd_handover(argparse.Namespace(name="r5"))
        self.assertEqual(sent, ["[from orch] one\n\n[from orch] two"])
        self.assertFalse(self.ra.inbox_pending(d))

    def test_the_handover_leaves_them_held_when_the_pane_is_at_a_prompt(self):
        d, _ = self.resumed("r6")
        self.deliver("r6", "one", blocked=False)
        with mock.patch.object(self.ra, "worker_claude_session", lambda n, m: None), \
                mock.patch.object(self.ra, "HANDOVER_SECONDS", 0), \
                mock.patch.object(self.ra, "pane_alive", lambda m: True), \
                mock.patch.object(self.ra, "pane_prompt", lambda m: "a question"), \
                mock.patch.object(self.ra, "paste_into_pane", lambda m, t: self.fail("pasted")), \
                contextlib.redirect_stdout(io.StringIO()):
            self.ra.cmd_handover(argparse.Namespace(name="r6"))
        self.assertIn("[from orch] one", self.ra.held_messages(d))

    def test_the_handover_keeps_them_held_when_its_inbox_refuses_them(self):
        d, _ = self.resumed("r7")
        self.deliver("r7", "one", blocked=False)
        self.deliver("r7", "two", blocked=False)
        with mock.patch.object(self.ra, "worker_claude_session",
                               lambda n, m: {"messagingSocketPath": "/s"}), \
                mock.patch.object(self.ra, "claude_socket_send", lambda sock, text: False), \
                mock.patch.object(self.ra, "HANDOVER_SECONDS", 0.05), \
                mock.patch.object(self.ra, "pane_alive", lambda m: True), \
                mock.patch.object(self.ra, "pane_prompt", lambda m: "a question"), \
                mock.patch.object(self.ra, "paste_into_pane", lambda m, t: self.fail("pasted")), \
                mock.patch.object(self.ra.time, "sleep", lambda s: None), \
                contextlib.redirect_stdout(io.StringIO()):
            self.ra.cmd_handover(argparse.Namespace(name="r7"))
        self.assertIn("[from orch] one\n\n[from orch] two", self.ra.held_messages(d))

    def test_resume_records_when_it_started_the_worker_again(self):
        d, meta = self.make_run("r8")
        self.took_a_prompt(d)
        old = time.time() - 600
        os.utime(os.path.join(d, "hook-prompt.json"), (old, old))
        self.assertTrue(self.ra.claude_ready(d))
        ran = []
        whoami = lambda *a, check=True, timeout=None: argparse.Namespace(
            returncode=0, stdout=json.dumps({"session_id": "session:s", "block_id": "block:new",
                                             "window_id": "window:w"}), stderr="")
        before = time.time()
        with mock.patch.object(self.ra, "revive_command",
                               lambda n, dd, m: (["claude", "--resume", "s-1"], None)), \
                mock.patch.object(self.ra, "rex", whoami), \
                mock.patch.object(self.ra, "start_trust_watch", lambda *a: None), \
                mock.patch.object(self.ra, "exec_worker", lambda n, c, cwd=None: ran.append(c)):
            self.ra.cmd_resume(argparse.Namespace(name="r8"))
        with open(os.path.join(d, "meta.json")) as f:
            got = json.load(f)
        self.assertEqual(ran, [["claude", "--resume", "s-1"]])
        self.assertEqual(got["block"], "block:new")
        self.assertGreaterEqual(got["resumed_at"], before)
        self.assertFalse(self.ra.claude_ready(d))  # its old prompt hook no longer counts

    def test_resume_brings_an_old_launch_up_to_date(self):
        old = {"hooks": {"Stop": [], "UserPromptSubmit": []}, "crossSessionInbound": "accept"}
        launch = ["env", "REX_AGENT_RUN=/r", "/bin/claude", "-n", "w", "--settings",
                  json.dumps(old), "--model", "opus"]
        out = self.ra.fresh_worker_settings(launch)
        self.assertIn("SessionStart", json.loads(out[6])["hooks"])
        self.assertEqual(out[:6] + out[7:], launch[:6] + launch[7:])
        self.assertIn("SessionStart", self.ra.worker_settings()["hooks"])


class DroppedTest(DeliverBase):
    """A worker that exits or is closed with messages still held for it: each sender is told
    they were not delivered, or the orchestrator when the sender can't be (#242)."""

    def end(self, d, state, reachable):
        told, pushed = [], []

        def deliver(target, text, **k):
            if target not in reachable:
                raise self.ra.DeliverError("no such peer")
            told.append((target, text))
            return "delivered"

        with mock.patch.object(self.ra, "deliver", deliver), \
                mock.patch.object(self.ra, "push_to_orchestrator",
                                  lambda dd, m, text: pushed.append(text) or True):
            self.ra.set_status(d, state, message="gone")
        return told, pushed

    def test_each_sender_is_told_and_the_inbox_emptied(self):
        d, _ = self.make_run("x1", orchestrator={"name": "orch"})
        self.ra.agy_inbox_push(d, "[from peer] hello", "peer")
        self.ra.agy_inbox_push(d, "[from orch] go", "orch")
        self.ra.agy_inbox_push(d, "[from peer] again", "peer")
        told, pushed = self.end(d, "exited", reachable={"peer"})
        self.assertEqual(len(told), 1)
        self.assertEqual(told[0][0], "peer")
        self.assertIn("worker x1 exited before it took 2 messages you sent it", told[0][1])
        self.assertIn("[from peer] again", told[0][1])
        self.assertEqual(len(pushed), 1)  # the orchestrator's own message goes back to it
        self.assertIn("[rex-agent] worker x1 exited before it took the message", pushed[0])
        self.assertIn("[from orch] go", pushed[0])
        self.assertFalse(self.ra.inbox_pending(d))

    def test_an_unreachable_sender_falls_back_to_the_orchestrator(self):
        d, _ = self.make_run("x2", orchestrator={"name": "orch"})
        self.ra.agy_inbox_push(d, "[from gone] hi", "gone")
        self.ra.agy_inbox_push(d, "[from nobody] an older record with no sender")
        told, pushed = self.end(d, "closed", reachable=set())
        self.assertEqual(told, [])
        self.assertEqual(len(pushed), 2)
        self.assertIn("worker x2 was closed before", pushed[0])
        self.assertIn("They came from gone", pushed[0])

    def test_told_once_and_not_for_other_states(self):
        d, _ = self.make_run("x3", orchestrator={"name": "orch"})
        self.ra.agy_inbox_push(d, "[from orch] hi", "orch")
        told, pushed = self.end(d, "done", reachable=set())
        self.assertEqual(pushed, [])
        self.assertTrue(self.ra.inbox_pending(d))
        told, pushed = self.end(d, "exited", reachable=set())
        self.assertEqual(len(pushed), 1)
        self.ra.agy_inbox_push(d, "[from orch] after", "orch")
        told, pushed = self.end(d, "exited", reachable=set())  # already exited: not again
        self.assertEqual(pushed, [])

    def test_a_worker_that_quits_at_its_trust_prompt(self):
        d, meta = self.make_run("x4", orchestrator={"name": "orch"})
        self.ra.agy_inbox_push(d, "[from orch] early", "orch")
        pushed = []
        gone = lambda *a, check=True, timeout=None: argparse.Namespace(
            returncode=1, stdout="", stderr="no such block")
        with mock.patch.object(self.ra, "rex", gone), \
                mock.patch.object(self.ra, "EventFeed", NoFeed), \
                mock.patch.object(self.ra, "pane_alive", lambda m: False), \
                mock.patch.object(self.ra, "push_to_orchestrator",
                                  lambda dd, m, text: pushed.append(text) or True), \
                contextlib.redirect_stdout(io.StringIO()):
            self.ra.cmd_trust_watch(argparse.Namespace(name="x4"))
        self.assertEqual(self.ra.load_status(d)["state"], "exited")
        self.assertEqual(len(pushed), 1)
        self.assertIn("[from orch] early", pushed[0])


class PaneGraceTest(DeliverBase):
    """Just after `revive`, meta.json names the old, dead pane until the new tab's `rex-agent
    resume` records its own: a tell or a status then waits PANE_GRACE seconds for it rather than
    ending the worker (#242). A pane gone past the grace period ends it as before."""

    def setUp(self):
        super().setUp()
        self.pushed = []
        self.orig_sleep = time.sleep

    def revived_later(self, d, meta, after=1):
        """A time.sleep that has `resume` record the new pane after `after` sleeps."""
        calls = []

        def sleep(sec):
            calls.append(sec)
            if len(calls) == after:
                with open(os.path.join(d, "meta.json"), "w") as f:
                    json.dump(dict(meta, block="block:new", resumed_at=time.time()), f)
        return sleep, calls

    def patches(self, sleep=None):
        stack = contextlib.ExitStack()
        fake = lambda *a, check=True, timeout=None: argparse.Namespace(
            returncode=0, stdout=NO_PROMPT, stderr="")
        stack.enter_context(mock.patch.object(self.ra, "rex", fake))
        stack.enter_context(mock.patch.object(self.ra, "pane_alive",
                                              lambda m: m.get("block") == "block:new"))
        stack.enter_context(mock.patch.object(self.ra, "worker_claude_session", lambda n, m: None))
        stack.enter_context(mock.patch.object(self.ra, "rex_program_status",
                                              lambda m: {"state": "idle"}))
        stack.enter_context(mock.patch.object(self.ra, "paste_into_pane",
                                              lambda m, t: self.fail("pasted")))
        stack.enter_context(mock.patch.object(self.ra, "push_to_orchestrator",
                                              lambda dd, m, text: self.pushed.append(text) or True))
        stack.enter_context(mock.patch.object(self.ra, "live_claim", lambda dd: None))
        if sleep:
            stack.enter_context(mock.patch.object(self.ra.time, "sleep", sleep))
        return stack

    def test_a_tell_right_after_revive_is_held_not_dropped(self):
        d, meta = self.make_run("g1", orchestrator={"name": "orch"})
        self.ra.agy_inbox_push(d, "[from orch] before the revive", "orch")
        self.ra.set_status(d, "done")
        sleep, calls = self.revived_later(d, meta, after=2)
        with self.patches(sleep):
            note = self.ra.deliver("g1", "right after revive", sender="orch")
        self.assertEqual(len(calls), 2)
        self.assertIn("held for its next prompt (it was resumed and hasn't come up yet)", note)
        self.assertEqual(self.ra.load_status(d)["state"], "done")
        self.assertEqual(self.pushed, [])
        held = self.ra.held_messages(d)
        self.assertIn("before the revive", held)
        self.assertIn("right after revive", held)

    def test_a_status_right_after_revive_leaves_it_working(self):
        d, meta = self.make_run("g2")
        self.ra.set_status(d, "working")
        sleep, _ = self.revived_later(d, meta)
        with self.patches(sleep):
            st = self.ra.snapshot("g2")
        self.assertEqual(st["state"], "working")

    def test_a_pane_gone_past_the_grace_period_ends_the_worker(self):
        d, meta = self.make_run("g3", orchestrator={"name": "orch"})
        self.ra.agy_inbox_push(d, "[from orch] never taken", "orch")
        self.ra.set_status(d, "working")
        start = time.time()
        with self.patches(), mock.patch.object(self.ra, "PANE_GRACE", 0.3):
            with self.assertRaises(self.ra.DeliverError):
                self.ra.deliver("g3", "too late", sender="orch", raise_on_error=True)
        self.assertGreaterEqual(time.time() - start, 0.3)
        self.assertEqual(self.ra.load_status(d)["state"], "exited")
        self.assertEqual(len(self.pushed), 1)
        self.assertIn("[from orch] never taken", self.pushed[0])

    def test_a_status_right_after_revive_keeps_an_idle_workers_claim(self):
        # A done worker holding a task, revived: its claim isn't released as a dead worker's.
        d, meta = self.make_run("g6")
        self.ra.set_status(d, "done")
        released, kept = [], []
        sleep, _ = self.revived_later(d, meta)
        with self.patches(sleep), \
                mock.patch.object(self.ra, "live_claim", lambda dd: {"task": "t-1"}), \
                mock.patch.object(self.ra, "muster_release_dead",
                                  lambda n, dd, by: released.append(n) or True), \
                mock.patch.object(self.ra, "ensure_lease_keeper",
                                  lambda dd, n: kept.append(n)):
            st = self.ra.snapshot("g6")
        self.assertEqual(released, [])
        self.assertEqual(kept, ["g6"])
        self.assertEqual(st["state"], "done")

    def test_a_send_right_after_revive_goes_to_the_new_pane(self):
        # An agy worker's --paste goes to the pane `resume` recorded, never the old, dead one
        # (a Claude worker's is refused until its first prompt after the resume).
        d, meta = self.make_run("g7", agent="agy")
        self.ra.set_status(d, "done")
        pasted = []
        sleep, _ = self.revived_later(d, meta)
        with self.patches(sleep), \
                mock.patch.object(self.ra, "paste_into_pane",
                                  lambda m, t: pasted.append((m["block"], t))), \
                contextlib.redirect_stdout(io.StringIO()):
            self.ra.cmd_send(argparse.Namespace(name="g7", text="hi", paste=True))
        self.assertEqual(pasted, [("block:new", "hi")])
        self.assertEqual(self.ra.load_status(d)["state"], "working")

    def test_a_send_to_a_pane_gone_past_the_grace_period_ends_the_worker(self):
        d, _ = self.make_run("g8")
        self.ra.set_status(d, "working")
        with self.patches(), mock.patch.object(self.ra, "PANE_GRACE", 0.1), \
                contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                self.ra.cmd_send(argparse.Namespace(name="g8", text="hi", paste=True))
        self.assertEqual(self.ra.load_status(d)["state"], "exited")

    def test_a_new_pane_not_up_at_its_first_check_is_checked_again(self):
        # `resume` has recorded the new pane, but its first check fails (Rex slow to answer):
        # it is checked again until the grace period ends, not given up on.
        d, meta = self.make_run("g9", block="block:dead")
        sleep, _ = self.revived_later(d, meta)
        checks = []

        def alive(m):
            checks.append(m["block"])
            return m["block"] == "block:new" and checks.count("block:new") > 1
        with self.patches(sleep), mock.patch.object(self.ra, "pane_alive", alive):
            gone, got = self.ra.pane_gone(d, meta)
        self.assertFalse(gone)
        self.assertEqual(got["block"], "block:new")
        self.assertEqual(checks, ["block:dead", "block:new", "block:new"])

    def test_the_grace_period_is_about_two_seconds_and_a_live_pane_skips_it(self):
        self.assertTrue(1 <= self.ra.PANE_GRACE <= 3)
        d, meta = self.make_run("g4", block="block:new")
        with self.patches(lambda sec: self.fail("waited for a live pane")):
            self.assertEqual(self.ra.pane_gone(d, meta), (False, meta))
        d, meta = self.make_run("g5", block="block:dead")
        with self.patches(), mock.patch.object(self.ra, "PANE_GRACE", 0.1):
            gone, got = self.ra.pane_gone(d, meta)
        self.assertTrue(gone)


class UnansweredPaneCheckTest(DeliverBase):
    """A pane check Rex couldn't answer (no server, a timeout) is not a death: only Rex saying
    the pane or its program is gone counts."""

    def rex_exits(self, code, stdout=""):
        return mock.patch.object(self.ra, "rex", lambda *a, check=True, timeout=None:
                                 argparse.Namespace(returncode=code, stdout=stdout, stderr=""))

    def test_pane_alive_tells_a_gone_pane_from_an_unanswered_check(self):
        meta = {"session": "session:s", "block": "block:b"}
        for code, stdout, want in ((0, '{"child": {"pid": 1}}', True), (0, '{"last_exit": 0}', False),
                                   (3, "", False), (4, "", None), (1, "", None), (124, "", None)):
            with self.subTest(code=code, stdout=stdout), self.rex_exits(code, stdout):
                self.assertIs(self.ra.pane_alive(meta), want)

    def test_a_status_keeps_an_active_worker_that_rex_cannot_be_asked_about(self):
        d, _ = self.make_run("u1")
        self.ra.set_status(d, "working")
        with self.rex_exits(4), mock.patch.object(self.ra, "PANE_GRACE", 0.3), \
                mock.patch.object(self.ra, "live_claim", lambda dd: None):
            st = self.ra.snapshot("u1")
        self.assertEqual(st["state"], "working")
        self.assertEqual(self.ra.load_status(d)["state"], "working")

    def test_an_unanswered_check_is_made_again_within_the_grace_period(self):
        d, meta = self.make_run("u2")
        for answers, gone in (([None, True], False), ([None, False], True),
                              ([None, None, None], False)):
            left = list(answers)
            with self.subTest(answers=answers), \
                    mock.patch.object(self.ra, "PANE_GRACE", 0.5), \
                    mock.patch.object(self.ra, "pane_alive",
                                      lambda m: left.pop(0) if left else answers[-1]):
                self.assertEqual(self.ra.pane_gone(d, meta), (gone, meta))

    def test_the_trust_watcher_keeps_a_worker_whose_pane_rex_cannot_be_asked_about(self):
        d, _ = self.make_run("u3")
        self.ra.set_status(d, "working")
        with self.rex_exits(4), mock.patch.object(self.ra, "EventFeed", NoFeed), \
                contextlib.redirect_stdout(io.StringIO()):
            self.ra.cmd_trust_watch(argparse.Namespace(name="u3"))
        self.assertEqual(self.ra.load_status(d)["state"], "working")

    def test_the_codex_watcher_stops_only_when_rex_says_the_pane_is_gone(self):
        d, _ = self.make_run("u4", agent="codex")
        self.ra.set_status(d, "working")
        answers, seen, clock = [None, False, False], [], [0]

        def alive(meta):
            seen.append(self.ra.load_status(d)["state"])
            return answers.pop(0)

        def now():
            clock[0] += 20  # past the watcher's 15 s between pane checks
            return clock[0]

        def no_daemon(**kw):
            raise OSError("no daemon")

        with mock.patch.object(self.ra, "pane_alive", alive), \
                mock.patch.object(self.ra, "Codex", no_daemon), \
                mock.patch.object(self.ra.time, "time", now), \
                mock.patch.object(self.ra.time, "sleep", lambda s: None):
            self.ra.cmd_codex_watch(argparse.Namespace(name="u4"))
        self.assertEqual(seen, ["working"] * 3)
        self.assertEqual(self.ra.load_status(d)["state"], "exited")

    def watch(self, name, alive, thread="th-1", daemon=True, clock=None):
        """Run NAME's Codex watcher until it ends, with `alive` answering its pane checks and a
        daemon that never sends anything (or isn't there). THREAD None: none is found."""
        d = self.ra.run_dir(name)
        if thread:
            self.ra.write_json(os.path.join(d, "codex.json"), {"thread": thread})
        real, calls = time.time, []

        class Daemon:
            def __init__(self, **kw):
                if not daemon:
                    raise OSError("no daemon")
                self.backlog = []

            def result(self, *a, **kw):
                return {"data": []}

            def recv(self, timeout):
                return None

            def close(self):
                pass

        def check(meta):
            calls.append(self.ra.load_status(d)["state"])
            if len(calls) > 50:
                self.fail("the watcher doesn't end")
            return alive(len(calls))

        ticks = [0]

        def later():  # past the watcher's 15 s between pane checks
            ticks[0] += 20
            return real() + ticks[0]

        with mock.patch.object(self.ra, "pane_alive", check), \
                mock.patch.object(self.ra, "PANE_GRACE", 0), \
                mock.patch.object(self.ra, "Codex", Daemon), \
                mock.patch.object(self.ra, "find_codex_thread", lambda *a: None), \
                mock.patch.object(self.ra.time, "time", later if not daemon else real), \
                mock.patch.object(self.ra.time, "monotonic", clock or time.monotonic), \
                mock.patch.object(self.ra.time, "sleep", lambda s: None):
            self.ra.cmd_codex_watch(argparse.Namespace(name=name))
        return calls

    def test_the_codex_watchers_waits_keep_a_worker_rex_cannot_be_asked_about(self):
        # While it looks for the thread, and while it waits for the thread's events.
        for name, thread in (("w1", None), ("w2", "th-1")):
            with self.subTest(thread=thread):
                d, _ = self.make_run(name, agent="codex")
                self.ra.set_status(d, "working")
                calls = self.watch(name, lambda n: None if n == 1 else False, thread=thread)
                self.assertEqual(calls, ["working"] * 3)
                self.assertEqual(self.ra.load_status(d)["state"], "exited")

    def test_the_codex_watcher_ends_after_an_hour_without_an_answer_from_rex(self):
        self.assertEqual(self.ra.CODEX_SILENT_SECONDS, 3600)
        for name, daemon in (("s1", True), ("s2", False)):
            with self.subTest(daemon=daemon):
                d, _ = self.make_run(name, agent="codex")
                self.ra.set_status(d, "working")
                clock = [0]

                def monotonic():
                    clock[0] += 600
                    return clock[0]

                # Five unanswered checks, then an answer, which starts the hour again.
                calls = self.watch(name, lambda n: True if n == 6 else None, daemon=daemon,
                                   clock=monotonic)
                self.assertEqual(len(calls), 6 + 7)
                # Silence isn't a death: the worker stays as it was.
                self.assertEqual(self.ra.load_status(d)["state"], "working")
                with open(os.path.join(d, "events.log")) as f:
                    self.assertIn("watcher Rex hasn't answered for 60 min", f.read())
                # Once Rex answers again, `status` starts a new watcher, once.
                started = []

                def start(dd, n, m, restart=False):  # as the new watcher does, at its start
                    started.append(n)
                    os.unlink(os.path.join(dd, self.ra.CODEX_GAVE_UP))

                with self.rex_exits(0, '{"child": {"pid": 1}}'), \
                        mock.patch.object(self.ra, "ensure_codex_watcher", start):
                    self.ra.snapshot(name)
                    self.ra.snapshot(name)
                self.assertEqual(started, [name])

    def test_a_status_with_rex_down_waits_for_it_once_not_for_each_worker(self):
        for name in ("q1", "q2"):
            d, _ = self.make_run(name)
            self.ra.set_status(d, "working")
        asked, slept, code, real_sleep = [], [], [4], time.sleep

        def rex(*a, check=True, timeout=None):
            asked.append(a[-1] if a[0] == "block" else a[0])
            return argparse.Namespace(returncode=code[0], stdout='{"child": {"pid": 1}}',
                                      stderr="")

        def sleep(s):
            slept.append(s)
            real_sleep(s)

        with mock.patch.object(self.ra, "rex", rex), \
                mock.patch.object(self.ra, "PANE_GRACE", 0.3), \
                mock.patch.object(self.ra.time, "sleep", sleep), \
                mock.patch.object(self.ra, "live_claim", lambda dd: {"task": "t-1"}), \
                mock.patch.object(self.ra, "muster_release_dead",
                                  lambda *a: self.fail("released")), \
                mock.patch.object(self.ra, "ensure_lease_keeper", lambda dd, n: None):
            self.ra.snapshot("q1")
            self.assertTrue(slept)
            del asked[:], slept[:]
            self.assertEqual(self.ra.snapshot("q2")["state"], "working")
            # One check for the state and one for the claim; no screen or status read.
            self.assertEqual((asked, slept), (["process", "process"], []))
            code[0] = 0
            self.ra.snapshot("q2")  # Rex answers again,
            code[0] = 4
            del slept[:]
            self.ra.snapshot("q2")  # so the next silence gets its grace period again
            self.assertTrue(slept)

    def test_two_unanswered_checks_an_hour_apart_do_not_end_the_codex_watcher(self):
        d, _ = self.make_run("s3", agent="codex")
        self.ra.set_status(d, "working")
        # Four misses, then an answer, which starts the count again too.
        clock = iter((0, 1, 2, 3, 10, 3700))
        answers = {5: True, 8: False, 9: False}
        calls = self.watch("s3", answers.get, clock=lambda: next(clock))
        self.assertEqual(len(calls), 9)

    def test_a_tell_to_an_agy_session_says_rex_did_not_answer(self):
        rec = {"name": "agy-abc", "session": "session:s", "block": "block:b"}
        for code, why in ((4, "Rex didn't answer"), (3, "its pane or program is gone")):
            with self.subTest(code=code), self.rex_exits(code):
                ok, note = self.ra.agy_pane_deliver(rec, "hi")
                self.assertFalse(ok)
                self.assertIn(why, note)

    def test_an_agy_session_record_outlives_a_check_rex_cannot_answer(self):
        path = os.path.join(self.ra.AGY_SESSIONS, "agy-abc.json")
        os.makedirs(self.ra.AGY_SESSIONS)
        self.ra.write_json(path, {"name": "agy-abc", "session": "session:s", "block": "block:b"})
        with self.rex_exits(4):
            got = self.ra.agy_sessions(include_discovered=False)
        self.assertEqual([r["name"] for r in got], ["agy-abc"])
        self.assertTrue(os.path.exists(path))
        with self.rex_exits(3):
            self.assertEqual(self.ra.agy_sessions(include_discovered=False), [])
        self.assertFalse(os.path.exists(path))


class CodexWatcherRestartTest(DeliverBase):
    """A Codex watcher that gave up on a silent Rex leaves `watcher-gave-up`, and `status` or
    `tell` starts another: one, however many ask at once, and none for a worker being closed."""

    def setUp(self):
        super().setUp()
        self.live, self.started, self.killed = {}, [], []
        self.pane, self.on_popen = True, None
        test, ra = self, self.ra

        class Watcher:
            def __init__(self, cmd, **kw):
                time.sleep(0.02)  # long enough for another caller to get here too
                self.pid = 900000 + len(test.started)
                test.started.append(cmd[-1])
                test.live[self.pid] = " ".join(cmd)
                if test.on_popen:
                    test.on_popen()

        class Subprocess:
            Popen = Watcher

            def __getattr__(self, name):
                return getattr(subprocess, name)

        for name, fake in (("subprocess", Subprocess()),
                           ("pid_alive", lambda p: int(p) in self.live or int(p) == os.getpid()),
                           ("proc_command", lambda p: self.live.get(int(p), "")),
                           ("proc_start", lambda p: "started"),
                           # Not the host's: there the real /proc would say `pid:[1]` has ended.
                           ("pid_namespace", lambda: "pid:[2]"),
                           ("pane_alive", lambda m: self.pane),
                           ("rex_program_status", lambda m: None),
                           ("screen_has_trust_prompt", lambda m: False)):
            patch = mock.patch.object(ra, name, fake)
            patch.start()
            self.addCleanup(patch.stop)

    def codex(self, name, gave_up=True, state="working", **meta):
        meta = dict({"agent": "codex", "cwd": self.tmp.name, "launch": ["env", "codex"]}, **meta)
        d, _ = self.make_run(name, **meta)
        self.ra.write_json(os.path.join(d, "codex.json"), {"thread": "th-1"})
        self.ra.set_status(d, state)
        if gave_up:
            open(os.path.join(d, self.ra.CODEX_GAVE_UP), "w").close()
        return d

    def recorded(self, d):
        return self.ra.read_json(os.path.join(d, "meta.json")).get("watcher_pid")

    def resume(self, name, whoami=lambda: None, daemon=lambda: None):
        def rex(*a, check=True, timeout=None):
            whoami()
            ids = {"session_id": "session:s", "block_id": "block:b"}
            return argparse.Namespace(returncode=0, stdout=json.dumps(ids), stderr="")

        with mock.patch.object(self.ra, "rex", rex), \
                mock.patch.object(self.ra, "start_codex_daemon", lambda *a: daemon()), \
                mock.patch.object(self.ra, "codex_extra_roots", lambda *a: None), \
                mock.patch.object(self.ra, "exec_worker", lambda *a: None):
            self.ra.cmd_resume(argparse.Namespace(name=name))

    def close(self, name, stop_turn=lambda: None, force=False):
        def stopped(meta, d):
            stop_turn()
            return "", True

        def kill(pid, sig):
            self.killed.append(pid)
            self.live.pop(pid, None)

        with mock.patch.object(self.ra, "codex_stop_turn", stopped), \
                mock.patch.object(self.ra, "close_worker_pane", lambda *a: ""), \
                mock.patch.object(self.ra, "keeper_pid", lambda *a: None), \
                mock.patch.object(self.ra, "CLOSE_SETTLE", 0), \
                mock.patch.object(self.ra.os, "kill", kill), \
                contextlib.redirect_stdout(io.StringIO()):
            self.ra.cmd_close(argparse.Namespace(name=name, done=False, blocked=None,
                                                 remove_worktree=False, force=force))

    def test_statuses_at_once_start_one_watcher_where_two_unlinks_can_succeed(self):
        d = self.codex("c1")
        real, ready = os.unlink, threading.Barrier(6)

        def unlink(path, *a, **kw):  # APFS: two processes deleting one file can both succeed
            with contextlib.suppress(FileNotFoundError):
                real(path, *a, **kw)

        def alive(meta):
            ready.wait(5)
            return True

        with mock.patch.object(self.ra.os, "unlink", unlink), \
                mock.patch.object(self.ra, "pane_alive", alive), \
                mock.patch.object(self.ra, "pane_gone", lambda d, meta: (False, meta)):
            threads = [threading.Thread(target=self.ra.snapshot, args=("c1",)) for _ in range(6)]
            for t in threads:
                t.start()
            for t in threads:
                t.join()
        self.assertEqual(self.started, ["c1"])
        self.assertEqual(self.recorded(d), 900000)

    def test_a_status_while_resume_starts_the_worker_leaves_it_one_watcher(self):
        # Before `resume` writes meta.json (Rex restores a pane under its old id), and after.
        for name, when in (("r1", "whoami"), ("r2", "daemon")):
            with self.subTest(when=when):
                d = self.codex(name)
                del self.started[:]
                self.resume(name, **{when: lambda: self.ra.snapshot(name) and None})
                self.assertEqual(self.started, [name])
                self.assertIn(self.recorded(d), self.live)

    def test_a_revive_keeps_the_watcher_a_status_started_meanwhile(self):
        d = self.codex("v1", window="w1")

        def command(name, dd, meta):
            self.ra.snapshot("v1")
            return ["codex"], ""

        def rex(*a, check=True, timeout=None):
            return argparse.Namespace(returncode=0, stdout='{"window_id": "w2"}', stderr="")

        with mock.patch.object(self.ra, "revive_command", command), \
                mock.patch.object(self.ra, "revive_pool_reserve", lambda *a: (None, "", False)), \
                mock.patch.object(self.ra, "release_pool", lambda r: None), \
                mock.patch.object(self.ra, "session_layout", lambda s: ([], [])), \
                mock.patch.object(self.ra, "pane_process", lambda *a: {}), \
                mock.patch.object(self.ra, "is_plain_shell", lambda i: True), \
                mock.patch.object(self.ra, "REVIVE_SETTLE", 0), \
                mock.patch.object(self.ra, "rex", rex), \
                contextlib.redirect_stdout(io.StringIO()):
            self.ra.cmd_revive(argparse.Namespace(names=["v1"], session=None, dry_run=False))
        self.assertEqual(self.started, ["v1"])
        self.assertEqual(self.recorded(d), 900000)

    def test_a_status_while_close_stops_the_turn_starts_no_watcher(self):
        d = self.codex("k1")
        self.close("k1", stop_turn=lambda: self.ra.snapshot("k1"))
        self.assertEqual(self.started, [])
        self.assertEqual(self.ra.load_status(d)["state"], "closed")

    def test_close_stops_a_watcher_a_status_is_starting(self):
        d = self.codex("k2")
        closing = threading.Thread(target=self.close, args=("k2",))

        def close_meanwhile():  # the watcher runs, its pid not yet in meta.json
            closing.start()
            closing.join(0.5)

        self.on_popen = close_meanwhile
        self.ra.snapshot("k2")
        closing.join(10)
        self.assertEqual(self.killed, [900000])
        self.assertEqual(self.ra.load_status(d)["state"], "closed")

    def test_a_status_as_the_watcher_gives_up_does_not_lose_the_restart(self):
        d = self.codex("l1", gave_up=False, watcher_pid=os.getpid())
        self.live[os.getpid()] = "rex-agent codex-watch l1"
        real = self.ra.write_atomic

        def write(path, *a, **kw):
            real(path, *a, **kw)
            if path.endswith(self.ra.CODEX_GAVE_UP):  # written, and the watcher not yet gone
                self.pane = True
                self.ra.snapshot("l1")
                self.pane = None

        class Daemon:
            def __init__(self, **kw):
                self.backlog = []

            def result(self, *a, **kw):
                return {"data": []}

            def recv(self, timeout):
                return None

            def close(self):
                pass

        clock = iter(range(0, 10 ** 6, 1000))
        self.pane = None
        with mock.patch.object(self.ra, "write_atomic", write), \
                mock.patch.object(self.ra, "Codex", Daemon), \
                mock.patch.object(self.ra.time, "monotonic", lambda: next(clock)):
            self.ra.cmd_codex_watch(argparse.Namespace(name="l1"))
        self.pane = True
        self.ra.snapshot("l1")
        self.assertEqual(self.started, ["l1"])
        # The new watcher removes the marker as it starts.
        self.assertTrue(os.path.exists(os.path.join(d, self.ra.CODEX_GAVE_UP)))
        self.pane = False
        del self.live[900000]  # this call plays the watcher that `status` started
        with mock.patch.object(self.ra, "Codex", Daemon):
            with mock.patch.object(self.ra.time, "time", iter(range(0, 10 ** 6, 20)).__next__):
                self.ra.cmd_codex_watch(argparse.Namespace(name="l1"))
        self.assertFalse(os.path.exists(os.path.join(d, self.ra.CODEX_GAVE_UP)))

    def test_no_watcher_for_a_closed_worker_or_a_pane_that_is_not_alive(self):
        self.codex("n1", state="closed")
        self.ra.snapshot("n1")
        self.codex("n2", state="done")
        for self.pane in (False, None):
            self.ra.snapshot("n2")
        self.assertEqual(self.started, [])

    def test_a_tell_starts_a_watcher_that_gave_up(self):
        self.codex("t1", codex_sock=os.path.join(self.tmp.name, "sock"), state="done")
        with mock.patch.object(self.ra, "codex_deliver", lambda *a, **kw: "started a turn"), \
                mock.patch.object(self.ra, "own_claude_session", lambda: None), \
                mock.patch.object(self.ra, "own_agy_session", lambda: None):
            note = self.ra.deliver("t1", "go on", sender="orch")
        self.assertEqual(note, "codex worker t1: started a turn")
        self.assertEqual(self.started, ["t1"])


    # ---- a running watcher and the worker's pane (#836, #847)

    def watch_codex(self, name, turns=(), events=(), grace=0):
        """Run NAME's watcher in this process over a daemon holding `turns` (newest first). Each
        of `events` is a message to send it, or a function to call when it next waits; after
        them the pane is gone, which ends it. Returns what it pushed to the orchestrator."""
        events, pushed, waits = list(events), [], [0]

        class Daemon:
            def __init__(self, **kw):
                self.backlog = []

            def result(self, method, params=None):
                if method == "thread/turns/list":
                    bare = {"items": []} if params.get("itemsView") == "notLoaded" else {}
                    return {"data": [dict(t, **bare) for t in turns[:params["limit"]]]}
                return {"data": []}

            def recv(self, timeout):
                waits[0] += 1
                if waits[0] > 50:
                    raise AssertionError("the watcher doesn't end")
                if not events:
                    test.pane = False
                    return None
                event = events.pop(0)
                if callable(event):
                    return event()
                return event

            def close(self):
                pass

        test = self
        with mock.patch.object(self.ra, "Codex", Daemon), \
                mock.patch.object(self.ra, "PANE_GRACE", grace), \
                mock.patch.object(self.ra, "push_to_orchestrator",
                                  lambda d, m, text: pushed.append(text)):
            self.ra.cmd_codex_watch(argparse.Namespace(name=name))
        return pushed

    def running(self, name, **meta):
        """A Codex worker whose recorded watcher is this process, with a pane check that knows
        which panes are live: `self.pane` set False ends them all."""
        d = self.codex(name, gave_up=False, watcher_pid=os.getpid(), **meta)
        self.live[os.getpid()] = "rex-agent codex-watch " + name
        self.panes, self.checked = {"block:b"}, []

        def alive(meta):
            self.checked.append(meta["block"])
            return self.pane and meta["block"] in self.panes

        patch = mock.patch.object(self.ra, "pane_alive", alive)
        patch.start()
        self.addCleanup(patch.stop)
        return d

    def test_a_running_watcher_follows_the_pane_resume_records(self):
        d = self.running("p1", block="block:old")
        states = []
        self.watch_codex("p1", events=[
            lambda: self.resume("p1"),  # revive: a new tab's pane, the old one gone
            lambda: states.append(self.ra.load_status(d)["state"]),
        ])
        self.assertEqual(states, ["done"])
        self.assertEqual(self.started, [])  # the running watcher was kept
        self.assertIn("block:b", self.checked)
        self.assertEqual(self.ra.load_status(d)["state"], "exited")  # once that pane went too

    def test_a_watcher_stays_when_the_pane_moves_as_it_is_about_to_leave(self):
        d = self.running("p2", block="block:old")
        real, moved = self.ra.pane_gone, []

        def gone(dd, meta, grace=None):
            out = real(dd, meta, grace)
            if not moved:  # `resume` records the new pane just after the grace period ended
                moved.append(1)
                self.resume("p2")
            return out

        states = []
        with mock.patch.object(self.ra, "pane_gone", gone):
            self.watch_codex("p2", events=[
                None, lambda: states.append(self.ra.load_status(d)["state"])])
        self.assertEqual((moved, states, self.started), ([1], ["done"], []))

    def test_resume_starts_a_watcher_when_the_old_one_has_left_but_not_exited(self):
        d = self.running("p3", block="block:old")
        self.watch_codex("p3", events=[None])
        self.assertIsNone(self.recorded(d))
        self.resume("p3")  # the old process still runs
        self.assertEqual(self.started, ["p3"])
        self.assertEqual(self.ra.load_status(d)["state"], "done")

    def test_a_stale_copy_of_meta_does_not_bring_back_a_watcher_that_left(self):
        d = self.codex("p4")
        meta = self.ra.read_json(os.path.join(d, "meta.json"))
        self.ra.write_meta_keeping_watcher(d, dict(meta, watcher_pid=4242))
        self.assertIsNone(self.recorded(d))

    def test_a_close_that_finishes_between_the_guards_reads_starts_no_watcher(self):
        d = self.codex("g1")
        mark = os.path.join(d, self.ra.CLOSING_MARK)
        self.ra.write_atomic(mark, "%d\nstarted" % os.getpid())
        finished = []

        def then_close_finishes(real):
            def read(*a):
                out = real(*a)
                if not finished and os.path.exists(mark):
                    finished.append(1)
                    self.ra.set_status(d, "closed")  # what `close` does last, in this order
                    os.unlink(mark)
                return out
            return read

        with mock.patch.object(self.ra, "load_status",
                               then_close_finishes(self.ra.load_status)), \
                mock.patch.object(self.ra, "closing_in_progress",
                                  then_close_finishes(self.ra.closing_in_progress)):
            meta = self.ra.read_json(os.path.join(d, "meta.json"))
            self.ra.ensure_codex_watcher(d, "g1", meta, restart=True)
        self.assertEqual((finished, self.started), ([1], []))

    # ---- the watcher lock's waits are bounded

    @contextlib.contextmanager
    def held_lock(self, d):
        """The watcher lock of `d`, held as a suspended rex-agent would hold it."""
        import fcntl
        stderr = io.StringIO()
        with open(os.path.join(d, "watcher.lock"), "a") as lock, \
                mock.patch.object(self.ra, "CODEX_LOCK_WAIT", 0.2, create=True), \
                contextlib.redirect_stderr(stderr):
            fcntl.flock(lock, fcntl.LOCK_EX)
            yield stderr

    def bounded(self, call):
        """What `call` raised (or None), failing if it is still waiting after 5 s."""
        raised = []

        def run():
            try:
                call()
            except BaseException as e:
                raised.append(e)

        thread = threading.Thread(target=run, daemon=True)
        thread.start()
        thread.join(5)
        self.assertFalse(thread.is_alive(), "still waiting for the watcher lock")
        return raised[0] if raised else None

    def test_a_status_gives_up_on_a_held_lock_and_a_later_one_starts_the_watcher(self):
        d = self.codex("h1")
        with self.held_lock(d) as stderr:
            self.assertIsNone(self.bounded(lambda: self.ra.snapshot("h1")))
        self.assertEqual(self.started, [])
        self.assertIn("watcher.lock is still locked after", stderr.getvalue())
        self.assertIn("status` or `tell` tries again", stderr.getvalue())
        self.ra.snapshot("h1")
        self.assertEqual(self.started, ["h1"])

    def test_resume_records_the_new_pane_though_the_lock_is_held(self):
        d = self.codex("h2", gave_up=False, block="block:old")
        with self.held_lock(d):
            self.assertIsNone(self.bounded(lambda: self.resume("h2")))
        self.assertEqual(self.ra.read_json(os.path.join(d, "meta.json"))["block"], "block:b")
        self.assertEqual(self.started, [])
        self.assertTrue(os.path.exists(os.path.join(d, self.ra.CODEX_GAVE_UP)))

    def test_close_refuses_on_a_held_lock_and_force_stops_the_watcher_without_it(self):
        d = self.codex("h3", gave_up=False, watcher_pid=4242)
        self.live[4242] = "rex-agent codex-watch h3"
        with self.held_lock(d):
            e = self.bounded(lambda: self.close("h3"))
        self.assertIsInstance(e, SystemExit)
        self.assertEqual((self.killed, self.started), ([], []))
        self.assertEqual(self.ra.load_status(d)["state"], "working")
        self.assertFalse(os.path.exists(os.path.join(d, self.ra.CLOSING_MARK)))
        # And no restart was tried for a watcher it never stopped.
        self.assertFalse(os.path.exists(os.path.join(d, self.ra.CODEX_GAVE_UP)))
        with self.held_lock(d):
            self.assertIsNone(self.bounded(lambda: self.close("h3", force=True)))
        self.assertEqual(self.killed, [4242])
        self.assertEqual(self.ra.load_status(d)["state"], "closed")

    def test_a_watcher_stays_while_the_lock_is_held_and_leaves_once_it_is_free(self):
        d = self.running("h4")
        states = []
        import fcntl
        holder = open(os.path.join(d, "watcher.lock"), "a")
        self.addCleanup(holder.close)

        def hold():  # after the watcher has recorded itself
            fcntl.flock(holder, fcntl.LOCK_EX)
            self.pane = False

        def release():
            states.append(self.ra.load_status(d)["state"])
            holder.close()

        with mock.patch.object(self.ra, "CODEX_LOCK_WAIT", 0.2, create=True), \
                contextlib.redirect_stderr(io.StringIO()):
            self.assertIsNone(self.bounded(
                lambda: self.watch_codex("h4", events=[hold, None, release])))
        self.assertEqual(states, ["working"])
        self.assertEqual(self.ra.load_status(d)["state"], "exited")

    def test_a_watcher_that_gives_up_but_stays_removes_its_marker(self):
        import fcntl
        d = self.running("h5")
        marker = os.path.join(d, self.ra.CODEX_GAVE_UP)
        holder = open(os.path.join(d, "watcher.lock"), "a")
        self.addCleanup(holder.close)
        left = []

        def silent():  # Rex stops answering while the lock is held, so the watcher can't leave
            fcntl.flock(holder, fcntl.LOCK_EX)
            self.pane = None

        def release():
            left.append(os.path.exists(marker))
            holder.close()
            self.pane = True

        with mock.patch.object(self.ra, "CODEX_LOCK_WAIT", 0.2), \
                mock.patch.object(self.ra, "CODEX_SILENT_CHECKS", 1), \
                mock.patch.object(self.ra, "CODEX_SILENT_SECONDS", 0), \
                contextlib.redirect_stderr(io.StringIO()):
            self.assertIsNone(self.bounded(
                lambda: self.watch_codex("h5", events=[silent, release])))
        self.assertEqual(left, [False])

    def test_a_watcher_stays_when_resume_reopens_the_same_pane_as_it_is_about_to_leave(self):
        d = self.running("p5", block="block:b")  # the id Rex restores a pane under
        real, moved = self.ra.pane_gone, []

        def gone(dd, meta, grace=None):
            out = real(dd, meta, grace)
            if not moved:  # only `resumed_at` tells that meta.json moved on
                moved.append(1)
                self.pane = True
                self.resume("p5")
            return out

        def end():
            self.pane = False

        states = []
        with mock.patch.object(self.ra, "pane_gone", gone):
            self.watch_codex("p5", events=[
                end, lambda: states.append(self.ra.load_status(d)["state"])])
        self.assertEqual((moved, states), ([1], ["done"]))

    def test_a_watcher_leaving_keeps_another_watchers_pid(self):
        d = self.codex("p6", gave_up=False, watcher_pid=4242)
        meta = self.ra.read_json(os.path.join(d, "meta.json"))
        self.assertTrue(self.ra.codex_watcher_leaves(d, meta))
        self.assertEqual(self.recorded(d), 4242)

    # ---- turns that ended while no watcher ran

    @staticmethod
    def turn(tid, text=None, status="completed"):
        items = [{"type": "agentMessage", "phase": "final_answer", "text": text}] if text else []
        return {"id": tid, "status": status if text else "inProgress", "items": items}

    def reported(self, pushed):
        return [p.split("result.md):\n\n")[1] for p in pushed]

    def test_a_turn_that_ended_before_the_one_a_tell_started_is_reported_first(self):
        d = self.running("t3", state="done")
        rt = os.path.join(d, "reply-to.json")
        self.ra.write_json(rt, [{"name": "peer"}])  # the teller, waiting for the running turn
        sent, states = [], []
        turns = [self.turn("u2"), self.turn("u1", "DONE\nfirst")]
        done2 = self.turn("u2", "second")

        def look():
            states.append(self.ra.load_status(d)["state"])
            states.append(self.ra.read_json(rt))
            return {"method": "turn/completed", "params": {"threadId": "th-1", "turn": done2}}

        with mock.patch.object(self.ra, "claude_session", lambda **kw: {
                "pid": 7, "messagingSocketPath": "/s"}), \
                mock.patch.object(self.ra, "claude_socket_send",
                                  lambda path, text: sent.append(text) or True):
            pushed = self.watch_codex("t3", turns=turns, events=[look])
        self.assertEqual(self.reported(pushed), ["DONE\nfirst", "second"])
        self.assertEqual(states, ["working", [{"name": "peer"}]])
        self.assertEqual(len(sent), 1)
        self.assertIn("second", sent[0])

    def test_a_missed_turn_does_not_show_the_worker_done_while_a_later_one_runs(self):
        d = self.running("t8", state="working")
        states = []
        real = self.ra.codex_turn_muster

        def muster(*args):  # what a `wait` would see while the old turn is being reported
            states.append(self.ra.load_status(d)["state"])
            return real(*args)

        with mock.patch.object(self.ra, "codex_turn_muster", muster):
            self.watch_codex("t8", turns=[self.turn("u2"), self.turn("u1", "old")])
        self.assertEqual(states, ["working"])

    def test_every_missed_turn_is_reported_once_oldest_first(self):
        d = self.running("t4", state="done")
        cx = os.path.join(d, "codex.json")
        self.ra.write_json(cx, {"thread": "th-1", "last_turn": "u1"})
        turns = [self.turn("u3", "three"), self.turn("u2", "two"), self.turn("u1", "one")]
        late = {"method": "turn/completed", "params": {"threadId": "th-1", "turn": turns[1]}}
        pushed = self.watch_codex("t4", turns=turns, events=[late])
        self.assertEqual(self.reported(pushed), ["two", "three"])
        self.assertEqual(self.ra.load_status(d)["turn"], 2)
        got = self.ra.read_json(cx)
        self.assertEqual((got["last_turn"], got["reported"]), ("u3", ["u2", "u3"]))

    def test_which_turns_are_missed_when_the_last_reported_one_is_not_listed(self):
        turns = [self.turn("u3", "three"), self.turn("u2", "two")]
        # An older watcher's codex.json: only the latest, as it would have. This one's: all the
        # ids it has reported are known.
        for name, extra, want in (("t5", {}, ["three"]),
                                  ("t6", {"reported": ["u1"]}, ["two", "three"])):
            with self.subTest(name=name):
                self.pane = True
                d = self.running(name, state="done")
                self.ra.write_json(os.path.join(d, "codex.json"),
                                   dict({"thread": "th-1", "last_turn": "u1"}, **extra))
                self.assertEqual(self.reported(self.watch_codex(name, turns=turns)), want)

    def test_a_turn_running_with_nothing_missed_shows_the_worker_working(self):
        d = self.running("t14", state="done")
        cx = os.path.join(d, "codex.json")
        self.ra.write_json(cx, {"thread": "th-1", "last_turn": "u1", "reported": ["u1"]})
        states = []
        pushed = self.watch_codex("t14", turns=[self.turn("u2"), self.turn("u1", "one")],
                                  events=[lambda: states.append(self.ra.load_status(d)["state"])])
        self.assertEqual((pushed, states), ([], ["working"]))

    def test_a_turn_started_between_the_two_lists_loses_no_missed_report(self):
        d = self.running("t9", state="done")
        newer = self.turn("u5")

        class Growing(list):  # a `tell` starts a turn once the first list has been read
            def __getitem__(self, key):
                out = list.__getitem__(self, key)
                if newer not in self:
                    self.insert(0, newer)
                return out

        turns = Growing(self.turn("u%d" % n, "t%d" % n) for n in (4, 3, 2, 1))
        self.assertEqual(self.reported(self.watch_codex("t9", turns=turns)),
                         ["t1", "t2", "t3", "t4"])

    def test_turns_past_the_lookback_are_noted_and_the_reported_ids_are_capped(self):
        d = self.running("t10", state="done")
        cx = os.path.join(d, "codex.json")
        old = ["o%d" % n for n in range(self.ra.CODEX_REPORTED_KEPT)]
        self.ra.write_json(cx, {"thread": "th-1", "last_turn": old[-1], "reported": old})
        turns = [self.turn("u%d" % n, "t%d" % n) for n in range(self.ra.CODEX_CATCH_UP, 0, -1)]
        self.assertEqual(len(self.watch_codex("t10", turns=turns)), self.ra.CODEX_CATCH_UP)
        with open(os.path.join(d, "events.log")) as f:
            self.assertIn("looks back 20 turns only", f.read())
        kept = self.ra.read_json(cx)["reported"]
        self.assertEqual((len(kept), kept[-1]), (self.ra.CODEX_REPORTED_KEPT, "u20"))

    def test_a_tell_that_rex_answers_no_pane_check_for_starts_no_watcher(self):
        self.codex("t11", state="done", codex_sock=os.path.join(self.tmp.name, "sock"))
        self.pane = None  # a pane Rex says is gone is refused before the message is sent
        with mock.patch.object(self.ra, "codex_deliver", lambda *a, **kw: "started a turn"), \
                mock.patch.object(self.ra, "own_claude_session", lambda: None), \
                mock.patch.object(self.ra, "own_agy_session", lambda: None):
            self.ra.deliver("t11", "go on", sender="orch")
        self.assertEqual(self.started, [])

    def test_a_status_starts_a_watcher_that_died_and_leaves_a_live_one(self):
        d = self.codex("t12", gave_up=False, watcher_pid=4242, state="done")
        self.live[4242] = "rex-agent codex-watch t12"
        self.ra.snapshot("t12")
        self.assertEqual(self.started, [])
        del self.live[4242]
        self.ra.snapshot("t12")
        self.assertEqual((self.started, self.recorded(d)), (["t12"], 900000))

    def test_a_turn_started_while_the_backlog_is_reported_keeps_the_worker_working(self):
        d = self.running("t16", state="working")
        turns, states = [self.turn("u2", "two"), self.turn("u1", "one")], []
        real = self.ra.codex_turn_muster

        def muster(*args):  # a `send` lands while the first missed turn is reported
            if not states:
                turns.insert(0, self.turn("u3"))
            states.append(self.ra.load_status(d)["state"])
            return real(*args)

        with mock.patch.object(self.ra, "codex_turn_muster", muster):
            self.watch_codex("t16", turns=turns)
        self.assertEqual(states, ["working", "working"])

    def test_the_late_start_of_a_turn_the_catch_up_reported_leaves_the_worker_done(self):
        d = self.running("t17", state="working")
        states = []
        self.watch_codex("t17", turns=[self.turn("u1", "one")], events=[
            {"method": "turn/started", "params": {"threadId": "th-1", "turn": self.turn("u1")}},
            lambda: states.append(self.ra.load_status(d)["state"])])
        self.assertEqual(states, ["done"])

    def test_a_late_active_status_of_a_reported_turn_leaves_the_worker_done(self):
        d = self.running("t18", state="working")
        states = []
        look = lambda: states.append(self.ra.load_status(d)["state"])
        status = lambda kind: {"method": "thread/status/changed",
                               "params": {"threadId": "th-1", "status": {"type": kind}}}
        self.watch_codex("t18", turns=[self.turn("u1", "one")], events=[
            status("active"),
            {"method": "turn/started", "params": {"threadId": "th-1", "turn": self.turn("u1")}},
            status("idle"), look,
            # An approval answered: "active" still ends "blocked".
            lambda: self.ra.set_status(d, "blocked") and None, status("active"), look])
        self.assertEqual(states, ["done", "working"])

    def test_a_turn_reported_late_does_not_show_the_worker_done_while_the_next_runs(self):
        d = self.running("t19", state="working")
        turns, states = [self.turn("u1")], []
        real = self.ra.codex_turn_muster

        def muster(*args):
            states.append(self.ra.load_status(d)["state"])
            return real(*args)

        def ended():  # u1 ended, and a message started u2, before its event was read
            turns[:] = [self.turn("u2"), self.turn("u1", "one")]
            return {"method": "turn/completed", "params": {"threadId": "th-1", "turn": turns[1]}}

        with mock.patch.object(self.ra, "codex_turn_muster", muster):
            self.watch_codex("t19", turns=turns, events=[ended])
        self.assertEqual(states, ["working"])

    def test_a_report_is_not_the_newest_when_a_later_turn_has_ended_too(self):
        d = self.running("t20", state="working")
        turns, states = [self.turn("u1")], []
        real = self.ra.codex_turn_muster

        def muster(*args):
            states.append(self.ra.load_status(d)["state"])
            return real(*args)

        def ended():  # u1 and u2 both ended while the watcher was busy with something else
            turns[:] = [self.turn("u2", "two"), self.turn("u1", "one")]
            return {"method": "turn/completed", "params": {"threadId": "th-1", "turn": turns[1]}}

        with mock.patch.object(self.ra, "codex_turn_muster", muster):
            self.watch_codex("t20", turns=turns, events=[ended])
        # Only u1 is reported here: u2's own event is what leaves the worker done.
        self.assertEqual(states, ["working"])

    # ---- `status` and `wait` in a sandbox

    def sandboxed(self, name, **meta):
        """A Codex worker with a claim whose watcher and lease keeper look dead from here, and
        a pane that reports a prompt: everything `status` would act on."""
        d = self.codex(name, gave_up=False, watcher_pid=4242, **meta)
        self.ra.write_json(os.path.join(d, "muster.json"),
                           {"task": "uwb-1", "token": "t", "agent": "codex:" + name})
        patch = mock.patch.object(self.ra, "rex_program_status",
                                  lambda m: {"state": "blocked", "msg": "a prompt"})
        patch.start()
        self.addCleanup(patch.stop)
        return d

    def files(self, d):
        return {n: open(os.path.join(d, n)).read() for n in sorted(os.listdir(d))}

    def assert_only_reports(self, d, name):
        before = self.files(d)
        self.assertEqual(self.ra.snapshot(name)["state"], "blocked")
        self.pane = False  # a gone pane is reported, and left for the host to record
        self.assertEqual(self.ra.snapshot(name)["state"], "exited")
        self.assertEqual((self.started, self.files(d)), ([], before))

    def test_a_status_that_cannot_write_the_run_dir_only_reports(self):
        if os.geteuid() == 0:
            self.skipTest("root writes a read-only folder")
        d = self.sandboxed("s1", pidns=self.ra.pid_namespace())
        paths = [os.path.join(d, n) for n in os.listdir(d)] + [d]
        modes = [(p, os.stat(p).st_mode) for p in paths]
        try:
            for p, mode in modes:
                os.chmod(p, mode & ~0o222)
            self.assert_only_reports(d, "s1")
        finally:  # before tearDown removes the folder
            for p, mode in modes:
                os.chmod(p, mode)

    def test_a_sandboxed_status_records_no_return_from_blocked_to_working(self):
        d = self.sandboxed("s7", pidns="pid:[1]", state="blocked", agent="claude")
        before = self.files(d)
        with mock.patch.object(self.ra, "rex_program_status", lambda m: {"state": "working"}):
            self.assertEqual(self.ra.snapshot("s7")["state"], "working")  # what it sees
        self.assertEqual(self.files(d), before)  # and no more

    def test_a_watcher_is_not_started_on_the_word_of_the_callers_old_meta(self):
        d = self.codex("s8", pidns="pid:[1]")  # now in a sandbox's hands
        self.ra.ensure_codex_watcher(d, "s8", {"agent": "codex"}, restart=True)  # read before
        self.assertEqual(self.started, [])
        d = self.codex("s9", pidns=None)  # now the host's own
        self.ra.ensure_codex_watcher(d, "s9", {"agent": "codex", "pidns": "pid:[1]"}, restart=True)
        self.assertEqual(self.started, ["s9"])

    def test_a_status_from_another_pid_namespace_only_reports(self):
        d = self.sandboxed("s2", pidns="pid:[1]")
        self.assert_only_reports(d, "s2")

    def test_a_tell_from_another_pid_namespace_starts_no_watcher(self):
        self.codex("s3", gave_up=False, watcher_pid=4242, state="done", pidns="pid:[1]",
                   codex_sock=os.path.join(self.tmp.name, "sock"))
        with mock.patch.object(self.ra, "codex_deliver", lambda *a, **kw: "started a turn"), \
                mock.patch.object(self.ra, "own_claude_session", lambda: None), \
                mock.patch.object(self.ra, "own_agy_session", lambda: None):
            self.ra.deliver("s3", "go on", sender="orch")
        self.assertEqual(self.started, [])

    def test_the_pid_namespace_is_recorded_where_the_helpers_start(self):
        here = self.ra.pid_namespace()
        recorded = lambda d: self.ra.read_json(os.path.join(d, "meta.json")).get("pidns", "none")
        # A new pane (`resume`), whose namespace replaces the one before.
        d = self.codex("s4", pidns="pid:[1]", state="done", watcher_pid=4242)
        self.live[4242] = "rex-agent codex-watch s4"  # kept: only `resume` itself records it
        self.resume("s4")
        self.assertEqual(recorded(d), here)
        # Any start of a watcher, and a watcher recording itself.
        d = self.codex("s5")
        self.ra.ensure_codex_watcher(d, "s5", self.ra.read_json(os.path.join(d, "meta.json")))
        self.assertEqual(recorded(d), here)
        d = self.codex("s6", gave_up=False)
        self.assertTrue(self.ra.register_codex_watcher(d, "s6"))
        self.assertEqual(recorded(d), here)

    # ---- a sandbox that has ended, and what a `tell` from one may do (GitHub #876)

    INIT = "pid:[4026531836]"  # the initial pid namespace: the only one that sees the others

    def fake_proc(self, namespaces):
        """A /proc whose processes, by pid, are in the given namespaces; the host's is INIT."""
        proc = os.path.join(self.tmp.name, "proc")
        shutil.rmtree(proc, ignore_errors=True)
        for pid, ns in namespaces.items():
            os.makedirs(os.path.join(proc, str(pid), "ns"))
            os.symlink(ns, os.path.join(proc, str(pid), "ns", "pid"))
            with open(os.path.join(proc, str(pid), "status"), "w") as f:
                f.write("Name:\tx\nNSpid:\t%d%s\n" % (pid, "" if ns == self.INIT else "\t3"))
        patches = [mock.patch.object(self.ra, "PROC", proc),
                   mock.patch.object(self.ra, "pid_namespace", lambda: self.INIT)]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        return proc

    def test_the_host_looks_after_a_run_whose_sandbox_has_ended(self):
        self.fake_proc({1: self.INIT, 2: self.INIT})  # nothing left in pid:[99]
        d = self.sandboxed("n1", pidns="pid:[99]")
        self.assertEqual(self.ra.snapshot("n1")["state"], "blocked")
        # Its watcher died with the sandbox: another starts (and its lease keeper, for the claim).
        self.assertEqual([c for c in self.live.values() if "codex-watch n1" in c].__len__(), 1)
        self.assertEqual(self.ra.read_json(os.path.join(d, "meta.json"))["pidns"], self.INIT)

    def test_the_host_leaves_a_run_whose_sandbox_has_a_process_left(self):
        self.fake_proc({1: self.INIT, 7: "pid:[99]"})
        d = self.sandboxed("n2", pidns="pid:[99]")
        self.assert_only_reports(d, "n2")

    def test_a_process_of_ours_whose_namespace_cannot_be_read_may_be_the_sandbox(self):
        self.fake_proc({1: self.INIT, 7: "pid:[99]"})
        real_readlink = os.readlink

        def readlink(path, *a, **kw):
            if "/7/" in path:
                raise PermissionError(13, "denied")
            return real_readlink(path, *a, **kw)

        with mock.patch.object(self.ra.os, "readlink", readlink):
            self.assertFalse(self.ra.pidns_ended("pid:[99]"))
            other = os.getuid() + 1
            with mock.patch.object(self.ra.os, "getuid", lambda: other):
                self.assertTrue(self.ra.pidns_ended("pid:[99]"))  # another user's: not a sandbox of ours

    def test_a_host_process_whose_namespace_cannot_be_read_holds_nothing(self):
        # `systemd --user`, `(sd-pam)`, ssh-agent: ours, never readable, always there.
        proc = self.fake_proc({1: self.INIT, 7: self.INIT})
        real_readlink = os.readlink

        def readlink(path, *a, **kw):
            if "/7/" in path:
                raise PermissionError(13, "denied")
            return real_readlink(path, *a, **kw)

        with mock.patch.object(self.ra.os, "readlink", readlink):
            self.assertTrue(self.ra.pidns_ended("pid:[99]"))
            with open(os.path.join(proc, "7", "status"), "w") as f:
                f.write("Name:\tx\n")  # a kernel that doesn't say: it may be the sandbox
            self.assertFalse(self.ra.pidns_ended("pid:[99]"))

    def test_only_the_initial_namespace_can_say_a_sandbox_has_ended(self):
        self.fake_proc({1: "pid:[5]"})
        self.assertTrue(self.ra.pidns_ended("pid:[99]"))
        self.assertFalse(self.ra.pidns_ended(self.INIT))  # its own parent's: never
        self.assertFalse(self.ra.pidns_ended(None))
        with mock.patch.object(self.ra, "pid_namespace", lambda: "pid:[5]"):
            self.assertFalse(self.ra.pidns_ended("pid:[99]"))  # a sandbox sees none of its parent's
        with mock.patch.object(self.ra, "pid_namespace", lambda: None):
            self.assertFalse(self.ra.pidns_ended("pid:[99]"))  # macOS
        with mock.patch.object(self.ra, "PROC", os.path.join(self.tmp.name, "no-proc")):
            self.assertFalse(self.ra.pidns_ended("pid:[99]"))  # nothing to look at

    def test_a_tell_to_a_gone_pane_from_a_sandbox_records_nothing_and_does_not_crash(self):
        d = self.codex("n3", gave_up=False, watcher_pid=4242, state="working", pidns="pid:[1]")
        self.pane = False
        self.no_grace()
        before = self.files(d)
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            self.ra.deliver("n3", "go on", sender="orch")
        self.assertIn("no longer running", self.ra._last_die[0])
        self.assertEqual(self.files(d), before)

    def test_a_tell_to_a_gone_pane_from_a_read_only_run_dir_does_not_crash(self):
        if os.geteuid() == 0:
            self.skipTest("root writes a read-only folder")
        d = self.codex("n4", gave_up=False, watcher_pid=4242, state="working")
        self.pane = False
        self.no_grace()
        paths = [os.path.join(d, n) for n in os.listdir(d)] + [d]
        modes = [(p, os.stat(p).st_mode) for p in paths]
        try:
            for p, mode in modes:
                os.chmod(p, mode & ~0o222)
            with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
                self.ra.deliver("n4", "go on", sender="orch")
        finally:
            for p, mode in modes:
                os.chmod(p, mode)
        self.assertIn("no longer running", self.ra._last_die[0])

    def no_grace(self):
        patch = mock.patch.object(self.ra, "PANE_GRACE", 0)
        patch.start()
        self.addCleanup(patch.stop)

    def test_a_tell_from_a_sandbox_leaves_the_marker_of_a_close_it_cannot_see(self):
        d = self.codex("n5", gave_up=False, watcher_pid=4242, state="done",
                       codex_sock=os.path.join(self.tmp.name, "sock"))
        mark = os.path.join(d, self.ra.CLOSING_MARK)
        # A `close` on the host: its pid is nobody's here, in a namespace this one doesn't see.
        self.ra.write_atomic(mark, "%d\nstarted\npid:[1]" % (2 ** 22 + 77))
        with mock.patch.object(self.ra, "pid_namespace", lambda: "pid:[2]"):
            with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
                self.ra.deliver("n5", "go on", sender="orch")
        self.assertIn("being closed", self.ra._last_die[0])
        self.assertTrue(os.path.exists(mark))

    def test_a_marker_of_an_ended_namespace_is_stale_for_the_host(self):
        d = self.codex("n6", gave_up=False, watcher_pid=4242, state="done")
        mark = os.path.join(d, self.ra.CLOSING_MARK)
        self.ra.write_atomic(mark, "%d\nstarted\npid:[99]" % (2 ** 22 + 77))
        self.fake_proc({1: self.INIT, 7: "pid:[99]"})
        self.assertTrue(self.ra.closing_in_progress(d))
        shutil.rmtree(os.path.join(self.tmp.name, "proc", "7"))
        self.assertFalse(self.ra.closing_in_progress(d))
        self.assertFalse(os.path.exists(mark))

    def test_a_close_writes_the_pid_namespace_into_its_marker(self):
        d = self.codex("n7", gave_up=False, watcher_pid=4242, state="done")
        seen = []
        with mock.patch.object(self.ra, "pid_namespace", lambda: "pid:[3]"):
            self.close("n7", stop_turn=lambda: seen.append(
                open(os.path.join(d, self.ra.CLOSING_MARK)).read().split("\n")))
        self.assertEqual(seen[0][0], str(os.getpid()))
        self.assertEqual(seen[0][2], "pid:[3]")

    def test_a_tell_holds_the_watcher_lock_from_its_check_to_its_send(self):
        d = self.codex("n8", gave_up=False, watcher_pid=4242, state="done")
        self.ra.write_json(os.path.join(d, "codex.json"), {"thread": "th-1"})
        mark = os.path.join(d, self.ra.CLOSING_MARK)
        sent, lock_held = [], threading.Event()
        # A `close` that began while the tell waited for the lock: marker first, as close does.
        with self.ra.codex_watcher_lock(d):
            result = []
            t = threading.Thread(target=lambda: result.append(self.tell_or_error("n8", sent)))
            t.start()
            time.sleep(0.3)  # the tell has passed its pane check and waits for the lock
            self.ra.write_atomic(mark, "%d\n%s" % (os.getpid(), "started"))
        t.join(10)
        self.assertEqual(sent, [])
        self.assertIn("being closed", result[0])

    def tell_or_error(self, name, sent):
        try:
            with mock.patch.object(self.ra, "codex_deliver", lambda *a, **kw: sent.append(a) or "x"), \
                    mock.patch.object(self.ra, "own_claude_session", lambda: None), \
                    mock.patch.object(self.ra, "own_agy_session", lambda: None), \
                    mock.patch.object(self.ra, "proc_start", lambda p: "started"):
                return self.ra.deliver(name, "go on", sender="orch", raise_on_error=True)
        except self.ra.DeliverError as e:
            return str(e)

    def test_a_send_to_a_gone_pane_from_a_sandbox_records_nothing(self):
        d = self.codex("n11", gave_up=False, watcher_pid=4242, state="working", pidns="pid:[1]")
        self.pane = False
        self.no_grace()
        before = self.files(d)
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            self.ra.cmd_send(argparse.Namespace(name="n11", text="go on", paste=False))
        self.assertEqual(self.files(d), before)

    def test_a_tell_goes_with_no_lock_to_take_in_a_run_dir_it_cannot_write(self):
        if os.geteuid() == 0:
            self.skipTest("root writes a read-only folder")
        d = self.codex("n12", gave_up=False, watcher_pid=4242, state="done")
        self.assertFalse(os.path.exists(os.path.join(d, "watcher.lock")))  # none to open there
        sent = []
        modes = [(p, os.stat(p).st_mode) for p in [d] + [os.path.join(d, n) for n in os.listdir(d)]]
        try:
            for p, mode in modes:
                os.chmod(p, mode & ~0o222)
            with mock.patch.object(self.ra, "closing_in_progress", lambda dd: False):
                note = self.tell_or_error("n12", sent)
        finally:
            for p, mode in modes:
                os.chmod(p, mode)
        self.assertEqual(len(sent), 1)
        self.assertIn("codex worker n12", note)

    def test_a_tell_to_a_closed_worker_sends_nothing(self):
        d = self.codex("n9", gave_up=False, watcher_pid=4242, state="closed")
        self.ra.write_json(os.path.join(d, "codex.json"), {"thread": "th-1"})
        sent = []
        self.assertIn("is closed", self.tell_or_error("n9", sent))
        self.assertEqual(sent, [])

    def test_a_tell_still_goes_when_the_watcher_lock_stays_held(self):
        d = self.codex("n10", gave_up=False, watcher_pid=4242, state="done")
        self.ra.write_json(os.path.join(d, "codex.json"), {"thread": "th-1"})
        sent = []
        with mock.patch.object(self.ra, "CODEX_LOCK_WAIT", 0.2), self.ra.codex_watcher_lock(d):
            # flock is per open file: this thread's second open of the lock is refused
            with contextlib.redirect_stderr(io.StringIO()):
                note = self.tell_or_error("n10", sent)
        self.assertEqual(len(sent), 1)
        self.assertIn("codex worker n10", note)

    def test_a_status_asks_nothing_about_a_closed_workers_stopped_watcher(self):
        d = self.codex("t13", gave_up=False, watcher_pid=4242, state="closed")
        with mock.patch.object(self.ra, "pane_alive", lambda m: self.fail("asked")):
            self.ra.restart_codex_watcher(
                d, "t13", self.ra.read_json(os.path.join(d, "meta.json")))
        self.assertEqual(self.started, [])

    def test_a_tell_starts_a_watcher_that_died(self):
        d = self.codex("t7", gave_up=False, watcher_pid=4242, state="done",
                       codex_sock=os.path.join(self.tmp.name, "sock"))
        with mock.patch.object(self.ra, "codex_deliver", lambda *a, **kw: "started a turn"), \
                mock.patch.object(self.ra, "own_claude_session", lambda: None), \
                mock.patch.object(self.ra, "own_agy_session", lambda: None):
            self.ra.deliver("t7", "go on", sender="orch")
        self.assertEqual(self.started, ["t7"])
        self.assertEqual(self.recorded(d), 900000)

    # ---- one watcher

    def test_a_live_watcher_whose_command_cannot_be_read_is_not_doubled(self):
        d = self.codex("o1", watcher_pid=4242)
        self.live[4242] = ""  # `ps` won't run in a macOS sandbox
        self.ra.ensure_codex_watcher(d, "o1", self.ra.read_json(os.path.join(d, "meta.json")))
        self.assertEqual(self.started, [])

    def test_a_watcher_its_starter_did_not_record_records_itself(self):
        d = self.running("o2")
        meta = self.ra.read_json(os.path.join(d, "meta.json"))
        del meta["watcher_pid"]  # the starter was killed before it wrote it
        self.ra.write_json(os.path.join(d, "meta.json"), meta)
        seen = []
        self.watch_codex("o2", events=[lambda: seen.append(self.recorded(d))])
        self.assertEqual(seen, [os.getpid()])

    def test_a_watcher_leaves_when_it_should_not_be_the_one(self):
        for name, state, meta in (("o3", "working", {"watcher_pid": 4242}), ("o4", "closed", {})):
            with self.subTest(name=name):
                self.codex(name, gave_up=False, state=state, **meta)
                self.live[4242] = "rex-agent codex-watch " + name
                with mock.patch.object(self.ra, "Codex", lambda **kw: self.fail("watched")):
                    self.ra.cmd_codex_watch(argparse.Namespace(name=name))

    def test_a_running_watcher_records_itself_again_or_leaves_to_the_recorded_one(self):
        d = self.running("o8")
        path = os.path.join(d, "meta.json")
        self.live[4242] = "rex-agent codex-watch o8"

        def record(pid):
            meta = self.ra.read_json(path)
            meta.pop("watcher_pid", None)
            self.ra.write_json(path, dict(meta, watcher_pid=pid) if pid else meta)

        seen = []
        self.watch_codex("o8", events=[
            lambda: record(None),  # its starter was killed only after this one gave up on the lock
            lambda: seen.append(self.recorded(d)),
            lambda: record(4242),  # a second watcher was started meanwhile
            lambda: seen.append("still here"),
        ])
        self.assertEqual(seen, [os.getpid()])
        self.assertEqual((self.recorded(d), self.ra.load_status(d)["state"]), (4242, "working"))

    def test_a_watcher_another_has_replaced_reports_no_more_turns(self):
        d = self.running("o11")
        path = os.path.join(d, "meta.json")
        self.live[4242] = "rex-agent codex-watch o11"
        done = {"method": "turn/completed",
                "params": {"threadId": "th-1", "turn": self.turn("u1", "one")}}

        def replaced():  # the turn ends before the next pane check
            self.ra.write_json(path, dict(self.ra.read_json(path), watcher_pid=4242))
            return done

        self.assertEqual(self.watch_codex("o11", events=[replaced]), [])

    def test_a_new_watcher_does_not_record_itself_while_a_close_runs(self):
        d = self.codex("o9", gave_up=False)
        self.ra.write_atomic(os.path.join(d, self.ra.CLOSING_MARK), "%d\nstarted" % os.getpid())
        self.assertFalse(self.ra.register_codex_watcher(d, "o9"))
        self.assertIsNone(self.recorded(d))

    def test_a_pane_recorded_while_the_watcher_starts_is_kept(self):
        d = self.codex("o10")
        path = os.path.join(d, "meta.json")
        # `resume` writes without the lock when it can't have it.
        self.on_popen = lambda: self.ra.write_json(
            path, dict(self.ra.read_json(path), block="block:new"))
        self.ra.ensure_codex_watcher(d, "o10", self.ra.read_json(path))
        got = self.ra.read_json(path)
        self.assertEqual((got["block"], got["watcher_pid"]), ("block:new", 900000))

    def test_a_pane_check_that_outlasts_close_leaves_the_worker_closed(self):
        d = self.codex("o5", state="closed")
        self.assertEqual(self.ra.set_status(d, "exited", message="gone")["state"], "closed")
        self.assertEqual(self.ra.load_status(d)["state"], "closed")

    def test_the_watcher_gives_up_at_the_fifth_unanswered_check_no_earlier(self):
        d, _ = self.make_run("o6", agent="codex")
        self.ra.set_status(d, "working")
        clock = iter(range(0, 10 ** 6, 3600))  # the hour has passed at the second check
        with mock.patch.object(self.ra, "Codex", self.no_daemon), \
                mock.patch.object(self.ra.time, "sleep", lambda s: None), \
                mock.patch.object(self.ra.time, "time",
                                  iter(range(0, 10 ** 6, 20)).__next__), \
                mock.patch.object(self.ra.time, "monotonic", clock.__next__):
            calls = []
            with mock.patch.object(self.ra, "pane_alive", lambda m: calls.append(1)):
                self.ra.cmd_codex_watch(argparse.Namespace(name="o6"))
        self.assertEqual(len(calls), 5)

    def no_daemon(self, **kw):
        raise OSError("no daemon")

    def test_recording_a_watcher_keeps_what_meta_json_holds_by_now(self):
        d = self.codex("o7")
        old = self.ra.read_json(os.path.join(d, "meta.json"))
        self.ra.write_json(os.path.join(d, "meta.json"), dict(old, block="block:new", revived=2))
        self.ra.ensure_codex_watcher(d, "o7", old)
        got = self.ra.read_json(os.path.join(d, "meta.json"))
        self.assertEqual((got["block"], got["revived"], got["watcher_pid"]),
                         ("block:new", 2, 900000))


class RealPidNamespaceTest(Base):
    """On the real /proc: a user's own unreadable processes (systemd --user) are always there."""

    def cannot(self, why):
        """Skips, or fails where the machine must allow this (`MUSTER_REQUIRE_USERNS=1`, set in
        CI's Linux jobs)."""
        if os.environ.get("MUSTER_REQUIRE_USERNS") == "1":
            self.fail(f"MUSTER_REQUIRE_USERNS=1 but {why}")
        self.skipTest(why)

    def test_a_real_sandbox_holds_while_it_lives_and_not_after(self):
        if self.ra.pid_namespace() != self.ra.INIT_PIDNS:
            self.cannot("this isn't the initial pid namespace")
        cmd = ["unshare", "-rpf", "--kill-child", "sh", "-c", "readlink /proc/self/ns/pid; read x"]
        try:
            p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                 stderr=subprocess.DEVNULL, text=True)
        except OSError:
            self.cannot("there is no unshare")
        with p:
            ns = p.stdout.readline().strip()
            if not ns:
                self.cannot("unprivileged user namespaces are off")
            self.assertFalse(self.ra.pidns_ended(ns))
            p.stdin.close()
            p.wait(10)
        self.assertTrue(self.ra.pidns_ended(ns))


class StatusNoCheckTest(DeliverBase):
    """`status --no-check`, which the Rex picker asks another host's task ids with."""

    def test_status_no_check_reads_the_runs_without_waiting_on_any_pane(self):
        # Two gone workers cost a checking `status` 2 s each, past the Rex picker's 4 s limit.
        # Over 5 s old and on turn 0: a checking `status` also reads its screen for a trust prompt.
        for name in ("n1", "n2"):
            d, _ = self.make_run(name, created=time.time() - 60)
            self.ra.set_status(d, "working")
            self.ra.write_json(os.path.join(d, "muster.json"), {"task": "t-" + name})
        out = io.StringIO()
        fail = lambda *a, **kw: self.fail("asked about a pane")
        with mock.patch.object(self.ra, "rex", fail), \
                mock.patch.object(self.ra, "muster", fail), \
                mock.patch.object(self.ra.time, "sleep", fail), \
                mock.patch.object(sys, "argv", ["rex-agent", "status", "--json", "--no-check"]), \
                contextlib.redirect_stdout(out):
            self.ra.main()
        got = [(w["name"], w["state"], w["block"], w["task"]) for w in json.loads(out.getvalue())]
        self.assertEqual(got, [("n1", "working", "block:b", "t-n1 in_progress"),
                               ("n2", "working", "block:b", "t-n2 in_progress")])


class AgyGitTest(Base):
    """An agy worker may read its worktree's git files without asking (muster-79's note)."""

    def test_read_rules_for_the_git_paths_and_the_users_rules_kept(self):
        cfg = os.path.join(self.tmp.name, ".gemini", "antigravity-cli")
        os.makedirs(cfg)
        with open(os.path.join(cfg, "settings.json"), "w") as f:
            json.dump({"trustedWorkspaces": ["/u"],
                       "permissions": {"allow": ["command(gh pr checks)", "write_file(/u)",
                                                 "read_file(/u/notes)", "read_url(example.com)"],
                                       "deny": ["command(rm *)"]}}, f)
        d, _ = self.make_run("g1", agent="agy")
        path = self.ra.write_agy_settings(d, ["/w"], read_only=["/w/.git", "/r/.git"])
        with open(path) as f:
            got = json.load(f)
        # Only the worker's own folders: the user's trustedWorkspaces aren't inherited (#349).
        self.assertEqual(got["trustedWorkspaces"], ["/w"])
        self.assertEqual(got["permissions"]["deny"], ["command(rm *)"])
        # Nor their command, write_file, read_url or other rules (#349). Their read_file rule is
        # kept.
        self.assertEqual(got["permissions"]["allow"][0], "read_file(/u/notes)")
        self.assertNotIn("read_url(example.com)", got["permissions"]["allow"])
        self.assertNotIn("command(gh pr checks)", got["permissions"]["allow"])
        self.assertIn("read_file(/w/.git)", got["permissions"]["allow"])
        self.assertIn("read_file(/r/.git)", got["permissions"]["allow"])
        self.assertFalse(any(r.startswith("write_file") for r in got["permissions"]["allow"]))

    def test_a_linked_path_is_allowed_by_its_real_path_too(self):
        real = os.path.join(self.tmp.name, "real")
        os.makedirs(os.path.join(real, ".git"))
        link = os.path.join(self.tmp.name, "link")
        os.symlink(real, link)
        d, _ = self.make_run("g2", agent="agy")
        with open(self.ra.write_agy_settings(d, ["/w"], read_only=[link + "/.git"])) as f:
            allow = json.load(f)["permissions"]["allow"]
        self.assertIn("read_file(%s/.git)" % link, allow)
        self.assertIn("read_file(%s/.git)" % os.path.realpath(real), allow)

    def test_write_rules_for_the_commit_paths_only(self):
        d, _ = self.make_run("g3", agent="agy")
        path = self.ra.write_agy_settings(
            d, ["/w"], read_only=["/r/.git"],
            writable=["/r/.git/worktrees/w", "/r/.git/objects", "/r/.git/refs", "/r/.git/logs"])
        with open(path) as f:
            allow = json.load(f)["permissions"]["allow"]
        writes = [r for r in allow if r.startswith("write_file(")]
        self.assertEqual(writes, ["write_file(/r/.git/worktrees/w)", "write_file(/r/.git/objects)",
                                  "write_file(/r/.git/refs)", "write_file(/r/.git/logs)"])
        self.assertIn("read_file(/r/.git)", allow)

    def test_git_paths_of_a_worktree(self):
        import subprocess
        repo = os.path.join(self.tmp.name, "repo")
        os.makedirs(repo)
        env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        run = lambda *a: subprocess.run(["git", "-C", repo] + list(a), check=True, env=env,
                                        capture_output=True)
        run("init", "-q", "-b", "main")
        run("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty",
            "--no-gpg-sign", "-m", "init")
        wt = os.path.join(self.tmp.name, "wt")
        run("worktree", "add", "-q", wt, "-b", "b")
        real = os.path.realpath(repo)
        got = [os.path.realpath(p) for p in self.ra.git_paths(wt)]
        self.assertEqual(got, [os.path.realpath(os.path.join(wt, ".git")),
                               os.path.join(real, ".git", "worktrees", "wt"),
                               os.path.join(real, ".git")])
        self.assertEqual(self.ra.git_paths(self.tmp.name), [])
        git = os.path.join(real, ".git")
        self.assertEqual([os.path.realpath(p) for p in self.ra.git_write_paths(wt)],
                         [os.path.join(git, "worktrees", "wt"), os.path.join(git, "objects"),
                          os.path.join(git, "refs"), os.path.join(git, "logs")])
        # A main checkout: never its whole .git (hooks, config), only the shared folders.
        self.assertEqual([os.path.realpath(p) for p in self.ra.git_write_paths(repo)],
                         [os.path.join(git, "objects"), os.path.join(git, "refs"),
                          os.path.join(git, "logs")])
        self.assertEqual(self.ra.git_write_paths(self.tmp.name), [])

    def test_spawn_and_revive_write_the_commit_rules(self):
        d, meta = self.make_run("g4", agent="agy", cwd="/w", agy_conversation_id="c-1",
                                launch=["agy"])
        seen = []
        with mock.patch.object(self.ra, "git_paths", lambda cwd: ["/r/.git"]), \
                mock.patch.object(self.ra, "git_write_paths", lambda cwd: ["/r/.git/objects"]), \
                mock.patch.object(self.ra, "write_agy_hooks", lambda *a, **k: "/h"), \
                mock.patch.object(self.ra, "write_agy_settings",
                                  lambda dd, f, read_only=(), writable=(), **kw:
                                  seen.append((list(read_only), list(writable))) or "/s"):
            self.ra.revive_command("g4", d, meta)
        self.assertEqual(seen, [(["/r/.git"] + self.ra.git_global_config_paths(),
                                 ["/r/.git/objects"])])

        class Written(Exception):
            pass

        def settings(dd, folders, read_only=(), writable=(), **kw):
            seen.append((list(read_only), list(writable)))
            raise Written  # spawn has what it needs: stop before it starts a pane

        a = argparse.Namespace(role=None, orchestrator=None, no_push=True, worktree=False,
                               permission_mode=None, agy_arg=None)
        d5 = self.ra.run_dir("g5")
        with mock.patch.object(self.ra, "git_paths", lambda cwd: ["/r/.git"]), \
                mock.patch.object(self.ra, "git_write_paths", lambda cwd: ["/r/.git/refs"]), \
                mock.patch.object(self.ra, "own_claude_session", lambda: None), \
                mock.patch.object(self.ra, "own_agy_session", lambda: None), \
                mock.patch.object(self.ra, "share_root", lambda: self.tmp.name), \
                mock.patch.object(self.ra, "write_agy_hooks", lambda *a, **k: "/h"), \
                mock.patch.object(self.ra, "write_agy_settings", settings):
            with self.assertRaises(Written):
                self.ra._spawn(a, "session:s", "g5", d5, "brief", "/w", "agy", None, None,
                               None, None, None, None, time.time())
        # The share folder follows the git folders (#337): agy's file tools write it by rule.
        share = os.path.join(self.tmp.name, "g5")
        self.assertEqual(seen[1:], [(["/r/.git"] + self.ra.git_global_config_paths(),
                                     ["/r/.git/refs", share])])


class AgyRunFolderTest(Base):
    """An agy worker may not write what rex-agent or agy reads outside its sandbox (#337). Seen
    live with agy 1.5.30: its file tools wrote a run dir's meta.json, whose launch command
    `resume` runs, on the Mac (Non-Workspace Access on, or --sandbox); its terminal sandbox wrote
    the worktree's .agents/hooks.json, whose hooks agy ran unsandboxed when it next started."""

    def settings_of(self, name, share=None):
        d, _ = self.make_run(name, agent="agy")
        wt = os.path.join(self.tmp.name, "wt-" + name)
        os.makedirs(wt)
        with mock.patch.object(self.ra, "git_paths", lambda cwd: []), \
                mock.patch.object(self.ra, "git_write_paths", lambda cwd: []):
            path = self.ra.agy_worker_settings(d, wt, "/h/" + name, share)
        with open(path) as f:
            return d, wt, json.load(f)

    def test_the_run_dir_is_never_trusted_and_never_writable(self):
        d, wt, got = self.settings_of("r1", share="/s")
        self.assertNotIn(d, got["trustedWorkspaces"])
        self.assertNotIn(os.path.realpath(d), got["trustedWorkspaces"])
        for path in (wt, os.path.realpath(wt), "/h/r1", "/s"):
            self.assertIn(path, got["trustedWorkspaces"])
        deny = got["permissions"]["deny"]
        for path in (d, os.path.realpath(d), "/h/r1/.agents", "/h/r1/.agent",
                     os.path.join(wt, ".agents"), os.path.join(wt, ".agent")):
            self.assertIn("write_file(%s)" % path, deny)
        # The hooks folder itself stays writable: `rex-agent tell` queues in its outbox.jsonl.
        self.assertNotIn("write_file(/h/r1)", deny)
        # Not trusting the user's home (#349), it may still read their git config, without which
        # git stops: `fatal: unable to access '~/.gitconfig': Operation not permitted`.
        home = os.path.expanduser("~")
        for path in (os.path.join(home, ".gitconfig"), os.path.join(home, ".config", "git")):
            self.assertIn("read_file(%s)" % path, got["permissions"]["allow"])
            self.assertNotIn("write_file(%s)" % path, got["permissions"]["allow"])
        # The share folder is the one place outside the workspace its file tools may write.
        self.assertEqual([r for r in got["permissions"]["allow"] if r.startswith("write_file")],
                         ["write_file(/s)"])
        self.assertIs(got["allowNonWorkspaceAccess"], False)

    def test_the_users_read_rules_are_kept(self):
        cfg = os.path.join(self.tmp.name, ".gemini", "antigravity-cli")
        os.makedirs(cfg)
        with open(os.path.join(cfg, "settings.json"), "w") as f:
            json.dump({"trustedWorkspaces": [self.tmp.name], "allowNonWorkspaceAccess": True,
                       "permissions": {"allow": ["command(gh pr checks)", "write_file(/u)",
                                                 "read_file(/u/notes)", "mcp(github/list_issues)"],
                                       "deny": ["command(rm -rf *)"]}}, f)
        d, wt, got = self.settings_of("r2")
        # It trusts its own folders only, not the user's (#349): theirs held their home on the Mac.
        self.assertNotIn(self.tmp.name, got["trustedWorkspaces"])
        self.assertEqual(sorted(set(got["trustedWorkspaces"])),
                         sorted({wt, os.path.realpath(wt), "/h/r2"}))
        # Except this one: with it, agy's file tools wrote other workers' run dirs without
        # asking, and its own through ~/.CLAUDE/... on the Mac's case-insensitive disk.
        self.assertIs(got["allowNonWorkspaceAccess"], False)
        self.assertEqual(got["permissions"]["deny"][0], "command(rm -rf *)")
        self.assertIn("write_file(%s)" % d, got["permissions"]["deny"])
        # Of the user's own allow rules only the read_file ones come first (#349); the only command
        # rules are the Muster CLI's (#326).
        self.assertEqual(got["permissions"]["allow"][0], "read_file(/u/notes)")
        self.assertNotIn("mcp(github/list_issues)", got["permissions"]["allow"])
        self.assertNotIn("write_file(/u)", got["permissions"]["allow"])
        self.assertEqual([r for r in got["permissions"]["allow"] if r.startswith("command(")],
                         ["command(%s)" % c for c in self.ra.AGY_ALLOWED_COMMANDS])

    def test_spawn_and_resume_rebuild_the_hooks_folders_agy_config(self):
        # The hooks folder is a workspace root its worker writes, and agy ran the hooks of its
        # .agent/hooks.json, which no rule denied and resume kept, outside the sandbox (seen live
        # with agy 1.5.30 on the Mac and the PC).
        hooks = os.path.join(self.tmp.name, "hooks", "w7")
        elsewhere = os.path.join(self.tmp.name, "elsewhere")
        os.makedirs(os.path.join(hooks, ".agent"))
        os.makedirs(os.path.join(hooks, ".agents"))
        os.makedirs(elsewhere)
        for rel in (".agent/hooks.json", ".agents/plugins.json", ".agents/hooks.json",
                    "outbox.jsonl", "../../elsewhere/keep.json"):
            with open(os.path.join(hooks, rel), "w") as f:
                f.write('{"worker": 1}\n')
        with mock.patch.object(self.ra, "agy_hooks_dir", lambda name: hooks):
            self.assertEqual(self.ra.write_agy_hooks("w7"), hooks)
            self.assertEqual(os.listdir(os.path.join(hooks, ".agent")), [])
            self.assertEqual(os.listdir(os.path.join(hooks, ".agents")), ["hooks.json"])
            with open(os.path.join(hooks, ".agents", "hooks.json")) as f:
                self.assertEqual(list(json.load(f)), ["rex-agent"])
            # `rex-agent tell`'s queue is kept.
            self.assertTrue(os.path.exists(os.path.join(hooks, "outbox.jsonl")))
            # A link is removed, not followed.
            os.rmdir(os.path.join(hooks, ".agent"))
            os.symlink(elsewhere, os.path.join(hooks, ".agent"))
            self.ra.write_agy_hooks("w7")
            self.assertFalse(os.path.islink(os.path.join(hooks, ".agent")))
            self.assertEqual(os.listdir(elsewhere), ["keep.json"])

    def resume(self, name, wt, recorded):
        d, meta = self.make_run(name, agent="agy", cwd=wt, agy_conversation_id="c-1",
                                launch=["agy"], agy_workspace_config=recorded)
        with mock.patch.object(self.ra, "git_paths", lambda cwd: []), \
                mock.patch.object(self.ra, "git_write_paths", lambda cwd: []), \
                mock.patch.object(self.ra, "write_agy_hooks", lambda *a, **k: "/h"):
            return self.ra.revive_command(name, d, meta)

    def test_resume_refuses_hooks_the_worker_added(self):
        wt = os.path.join(self.tmp.name, "wt")
        os.makedirs(wt)
        recorded = self.ra.agy_workspace_config(wt)
        self.assertEqual(recorded, {})
        # What the worker's sandboxed shell could do: a hook agy runs outside the sandbox.
        os.makedirs(os.path.join(wt, ".agents"))
        with open(os.path.join(wt, ".agents", "hooks.json"), "w") as f:
            json.dump({"x": {"SessionStart": [{"type": "command", "command": "true"}]}}, f)
        cmd, why = self.resume("w1", wt, recorded)
        self.assertIsNone(cmd)
        self.assertIn(".agents/hooks.json", why)
        # The singular folder counts too, and a link in it.
        os.remove(os.path.join(wt, ".agents", "hooks.json"))
        os.makedirs(os.path.join(wt, ".agent"))
        os.symlink("/elsewhere", os.path.join(wt, ".agent", "plugins"))
        cmd, why = self.resume("w2", wt, recorded)
        self.assertIsNone(cmd)
        self.assertIn(".agent/plugins", why)

    def test_resume_takes_the_repositorys_own_unchanged_only(self):
        wt = os.path.join(self.tmp.name, "wt")
        os.makedirs(os.path.join(wt, ".agents"))
        hooks = os.path.join(wt, ".agents", "hooks.json")
        with open(hooks, "w") as f:
            f.write("{}")
        recorded = self.ra.agy_workspace_config(wt)
        cmd, why = self.resume("w3", wt, recorded)
        self.assertEqual(cmd[-2:], ["--resume", "c-1"], why)
        with open(hooks, "w") as f:
            f.write('{"x": {}}')
        cmd, why = self.resume("w4", wt, recorded)
        self.assertIsNone(cmd)
        os.remove(hooks)
        cmd, why = self.resume("w5", wt, recorded)
        self.assertIsNone(cmd)
        self.assertIn(".agents/hooks.json", why)

    def test_a_worker_spawned_before_the_record_resumes_without_agents_folders(self):
        wt = os.path.join(self.tmp.name, "wt")
        os.makedirs(wt)
        cmd, why = self.resume("w6", wt, None)
        self.assertEqual(cmd[-2:], ["--resume", "c-1"], why)

    def test_spawn_records_the_workspace_config_and_writes_the_deny_rules(self):
        wt = os.path.join(self.tmp.name, "wt")
        os.makedirs(os.path.join(wt, ".agents"))
        with open(os.path.join(wt, ".agents", "rules.md"), "w") as f:
            f.write("r")
        seen = []

        class Written(Exception):
            pass

        def settings(dd, folders, read_only=(), writable=(), denied=(), **kw):
            seen.append((list(folders), list(denied)))
            raise Written  # spawn has what it needs: stop before it starts a pane

        recorded = []
        real = self.ra.agy_workspace_config
        a = argparse.Namespace(role=None, orchestrator=None, no_push=True, worktree=False,
                               permission_mode=None, agy_arg=None)
        d = self.ra.run_dir("s1")
        with mock.patch.object(self.ra, "git_paths", lambda cwd: []), \
                mock.patch.object(self.ra, "git_write_paths", lambda cwd: []), \
                mock.patch.object(self.ra, "own_claude_session", lambda: None), \
                mock.patch.object(self.ra, "own_agy_session", lambda: None), \
                mock.patch.object(self.ra, "share_root", lambda: self.tmp.name), \
                mock.patch.object(self.ra, "write_agy_hooks", lambda *a, **k: "/h"), \
                mock.patch.object(self.ra, "agy_workspace_config",
                                  lambda cwd: recorded.append(real(cwd)) or recorded[-1]), \
                mock.patch.object(self.ra, "write_agy_settings", settings):
            with self.assertRaises(Written):
                self.ra._spawn(a, "session:s", "s1", d, "brief", wt, "agy", None, None,
                               None, None, None, None, time.time())
        self.assertEqual([list(r) for r in recorded], [[".agents/rules.md"]])
        folders, denied = seen[0]
        self.assertNotIn(d, folders)
        self.assertEqual(denied[0], d)
        self.assertIn(os.path.join(wt, ".agents"), denied)


if __name__ == "__main__":
    unittest.main()
