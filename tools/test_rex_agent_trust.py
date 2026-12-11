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
import tempfile
import time
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "rex-agent", "rex-agent")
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
        loader = importlib.machinery.SourceFileLoader("rex_agent_trust_under_test", SCRIPT)
        spec = importlib.util.spec_from_loader(loader.name, loader)
        self.ra = importlib.util.module_from_spec(spec)
        loader.exec_module(self.ra)
        # The captured screens' paths exist on the Mac they came from, not here.
        self.known = [WT, REPO, YES_WT, YES_REPO, LONG_WT, LONG_REPO, NO_REPO]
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
        loader = importlib.machinery.SourceFileLoader("rex_agent_trust_fs", SCRIPT)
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

    def __init__(self, d, screens, moves=True, before=()):
        self.d, self.screens, self.moves, self.pos, self.keys = d, screens, moves, 0, []
        self.before = list(before)

    def __call__(self, *args, check=True, timeout=None):
        out = ""
        if args[0] == "capture":
            out = self.before.pop(0) if self.before else self.screens[self.pos]
        elif args[0] == "send-key":
            key = args[-1]
            self.keys.append((key, self.screens[self.pos]))
            if key == "down" and self.moves and self.pos + 1 < len(self.screens):
                self.pos += 1
            if key == "enter":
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
    def run_watch(self, name, screens, moves=True, before=(), **meta):
        d, meta = self.make_run(name, **meta)
        fake = FakeRex(d, screens, moves, before)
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
        self.assertIn("the worker took its first prompt", log)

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

    def test_old_wording_still_accepted(self):
        old = screen("old-workspace.txt")
        yes = old.replace(" ❯ 1. No, exit\n   2. Yes,", "   1. No, exit\n ❯ 2. Yes,")
        w = "/Users/someone/work/app/.claude/worktrees/w1"
        fake, pushed, log, _ = self.run_watch("w7", [old, yes], worktree=w, cwd=w,
                                              repo="/Users/someone/work/app")
        self.assertEqual([k for k, _ in fake.keys], ["down", "enter"])


class DeliverTest(Base):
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

    def test_held_while_the_pane_is_at_a_prompt_then_handed_over(self):
        d, _ = self.make_run("w1")
        note, pasted = self.deliver("w1", "[muster #7] note_added t-1: hi", blocked=True)
        self.assertEqual(pasted, [])
        self.assertIn("held for its next prompt", note)
        held = self.ra.held_messages(d)
        self.assertIn("[from orch] [muster #7] note_added t-1: hi", held)
        self.assertEqual(self.ra.held_messages(d), "")

    def test_held_messages_go_first_once_it_can_take_them(self):
        self.make_run("w2")
        self.deliver("w2", "first", blocked=True)
        note, pasted = self.deliver("w2", "second", blocked=False)
        self.assertEqual(pasted, ["[from orch] first\n\n[from orch] second"])
        self.assertIn("pasted into its pane", note)

    def test_not_held_and_not_lost_without_a_paste(self):
        d, _ = self.make_run("w4")
        self.deliver("w4", "first", blocked=True)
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

    def test_send_paste_refuses_at_a_prompt(self):
        d, _ = self.make_run("w6")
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


if __name__ == "__main__":
    unittest.main()
