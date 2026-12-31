"""Tests of how rex-agent launches a Codex worker (#298): Codex 0.177 refuses `--add-dir` (and
`-c sandbox_workspace_write.writable_roots`) with `--remote`, so a worker in its own worktree gets
its share folder and its git write paths from a `.codex/config.toml` in the worktree, which
Codex's app server reads for that folder only; a resumed worker's old `--add-dir` is dropped.
`codex resume --remote` refuses permission flags, so a resume leaves them out. Also each
agent's default mode: a Codex worker with approval policy never and the workspace-write sandbox
with network on, an agy worker in `--mode auto`. Rex is never called:
the spawn is stopped where it would open a pane. The script is loaded as a module with HOME and
REX_AGENT_HOME in a temporary folder."""

import argparse
import contextlib
import importlib.machinery
import importlib.util
import io
import json
import os
import shutil
import subprocess
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "rex-agent", "rex-agent")
MODULE = os.path.join(HERE, "rex-agent", "rex_agent.py")
ENV_KEYS = ("REX_AGENT_CONFIG", "REX_AGENT_HOME", "REX_AGENT_WORKTREE_ROOT", "REX_AGENT_SHARE",
            "REX_AGENT_AGY_HOOKS", "HOME")
GIT_ENV = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
NET = ["-c", "sandbox_workspace_write.network_access=true"]


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.saved = {k: os.environ.get(k) for k in ENV_KEYS}
        for k in ENV_KEYS:
            os.environ.pop(k, None)
        os.environ["HOME"] = self.tmp.name
        os.environ["REX_AGENT_HOME"] = os.path.join(self.tmp.name, "ra")
        loader = importlib.machinery.SourceFileLoader("rex_agent_codex_under_test", MODULE)
        spec = importlib.util.spec_from_loader(loader.name, loader)
        self.ra = importlib.util.module_from_spec(spec)
        loader.exec_module(self.ra)

    def tearDown(self):
        for k, v in self.saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        self.tmp.cleanup()

    def git(self, cwd, *args):
        return subprocess.run(["git", "-C", cwd] + list(args), check=True, env=GIT_ENV,
                              capture_output=True, text=True).stdout

    def worktree(self):
        """A repository with one commit and a worktree on branch b: (repo, worktree)."""
        repo = os.path.join(self.tmp.name, "repo")
        os.makedirs(repo)
        self.git(repo, "init", "-q", "-b", "main")
        self.git(repo, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q",
                 "--allow-empty", "--no-gpg-sign", "-m", "init")
        wt = os.path.join(self.tmp.name, "wt")
        self.git(repo, "worktree", "add", "-q", wt, "-b", "b")
        return repo, wt

    def run_dir(self, name, **meta):
        d = self.ra.run_dir(name)
        os.makedirs(d, exist_ok=True)
        meta = dict({"name": name, "agent": "codex", "session": "session:s", "block": "block:b",
                     "created": time.time()}, **meta)
        with open(os.path.join(d, "meta.json"), "w") as f:
            json.dump(meta, f)
        return d, meta

    def config(self, wt):
        with open(os.path.join(wt, ".codex", "config.toml")) as f:
            return f.read()

    def roots(self, wt):
        try:
            import tomllib  # 3.11+
        except ImportError:  # macOS's python3 is 3.9: the line is a JSON list of JSON strings
            line = next(x for x in self.config(wt).splitlines()
                        if x.startswith("writable_roots = "))
            return json.loads(line[len("writable_roots = "):])
        return tomllib.loads(self.config(wt))["sandbox_workspace_write"]["writable_roots"]


class DefaultArgsTest(Base):
    def test_auto_mode_by_default(self):
        self.assertEqual(self.ra.codex_default_args([]),
                         ["-a", "never", "-s", "workspace-write"] + NET)

    def test_each_default_yields_to_the_orchestrators_own(self):
        f = self.ra.codex_default_args
        self.assertEqual(f(["-a", "on-request"]), ["-s", "workspace-write"] + NET)
        self.assertEqual(f(["--ask-for-approval=on-request"]), ["-s", "workspace-write"] + NET)
        self.assertEqual(f(["-s", "read-only"]), ["-a", "never"] + NET)
        self.assertEqual(f(["--sandbox=danger-full-access"]), ["-a", "never"] + NET)
        self.assertEqual(f(["-c", "sandbox_workspace_write.network_access=false"]),
                         ["-a", "never", "-s", "workspace-write"])
        self.assertEqual(f(["--approve-for-me"]), NET)
        self.assertEqual(f(["--dangerously-bypass-approvals-and-sandbox"]), [])

    def test_read_only_and_remote(self):
        self.assertTrue(self.ra.codex_read_only(["-s", "read-only"]))
        self.assertTrue(self.ra.codex_read_only(["--sandbox=read-only"]))
        self.assertFalse(self.ra.codex_read_only(["-s", "workspace-write", "-m", "read-only"]))
        self.assertTrue(self.ra.codex_is_remote(["--remote", "unix://"]))
        self.assertTrue(self.ra.codex_is_remote(["--remote=unix://"]))
        self.assertFalse(self.ra.codex_is_remote(["--no-daemon"]))

    def test_strip_add_dir(self):
        self.assertEqual(self.ra.strip_codex_add_dir(
            ["-C", "/w", "--remote", "unix://", "--add-dir", "/s", "-a", "never",
             "--add-dir=/r/.git"]),
            ["-C", "/w", "--remote", "unix://", "-a", "never"])

    def test_strip_permission_args_for_a_remote_resume(self):
        # `codex resume --remote` quits on each of these (checked with 0.177.1): the thread
        # keeps its own on the server. Model, effort and other -c overrides stay.
        self.assertEqual(self.ra.strip_codex_permission_args(
            ["env", "A=1", "/bin/codex", "resume", "-C", "/w", "--remote", "unix://",
             "-a", "never", "-s", "workspace-write", "-c",
             "sandbox_workspace_write.network_access=true", "-c", "model_reasoning_effort=\"high\"",
             "--sandbox=read-only", "--ask-for-approval=never", "--approve-for-me",
             "--dangerously-bypass-approvals-and-sandbox", "--config=approval_policy=\"never\"",
             "--config", "permissions.x.network.enabled=true", "-c", "sandbox_mode=read-only",
             "-m", "gpt-x", "t-1"]),
            ["env", "A=1", "/bin/codex", "resume", "-C", "/w", "--remote", "unix://",
             "-c", "model_reasoning_effort=\"high\"", "-m", "gpt-x", "t-1"])

    def test_agy_starts_in_auto_mode(self):
        self.assertEqual(self.ra.agy_mode_args(None, None), ["--mode", "auto"])
        self.assertEqual(self.ra.agy_mode_args("plan", None), ["--mode", "plan"])
        self.assertEqual(self.ra.agy_mode_args(None, ["--mode", "accept-edits"]), [])
        self.assertEqual(self.ra.agy_mode_args(None, ["--mode=plan"]), [])
        self.assertEqual(self.ra.agy_mode_args(None, ["--sandbox"]), ["--mode", "auto"])


class ExtraRootsTest(Base):
    def test_a_worktree_gets_its_share_and_git_write_paths(self):
        repo, wt = self.worktree()
        d, meta = self.run_dir("c1", worktree=wt, share="/share/c1")
        self.assertTrue(self.ra.codex_extra_roots(d, meta, []))
        git = os.path.join(os.path.realpath(repo), ".git")
        self.assertEqual([os.path.realpath(r) if r != "/share/c1" else r for r in self.roots(wt)],
                         ["/share/c1", os.path.join(git, "worktrees", "wt"),
                          os.path.join(git, "objects"), os.path.join(git, "refs"),
                          os.path.join(git, "logs")])
        self.assertTrue(self.config(wt).startswith(self.ra.CODEX_CONFIG_MARK))
        # Network in the file too: a resumed thread can't be given it with -c.
        self.assertIn("\nnetwork_access = true\n", self.config(wt))
        # Neither file shows in git status, so `git add -A` never commits them...
        self.assertEqual(self.git(wt, "status", "--porcelain", "--ignored=no"), "")
        # ...and `rex-agent close --remove-worktree` (git worktree remove) still works.
        self.git(repo, "worktree", "remove", wt)

    def test_written_again_over_its_own_file(self):
        # A seeded worktree copies a sibling's ignored files, .codex/ with them.
        _, wt = self.worktree()
        d, meta = self.run_dir("c2", worktree=wt, share="/share/c2")
        os.makedirs(os.path.join(wt, ".codex"))
        with open(os.path.join(wt, ".codex", "config.toml"), "w") as f:
            f.write(self.ra.CODEX_CONFIG_MARK + "worker sibling\n[sandbox_workspace_write]\n"
                    "writable_roots = [\"/share/sibling\"]\n")
        self.assertTrue(self.ra.codex_extra_roots(d, meta, []))
        self.assertEqual(self.roots(wt)[0], "/share/c2")
        self.assertNotIn("sibling", self.config(wt))
        # The orchestrator's own network setting is the one written.
        self.assertTrue(self.ra.codex_extra_roots(
            d, meta, ["-c", "sandbox_workspace_write.network_access=false"]))
        self.assertIn("\nnetwork_access = false\n", self.config(wt))

    def test_a_codex_folder_of_the_repos_own_is_left_alone(self):
        # The module keeps the first case's REX_AGENT_HOME, so the later cases write into that
        # folder again after cleanup() has removed it.
        self.addCleanup(shutil.rmtree, self.tmp.name, True)
        for files in ({"config.toml": "model = \"x\"\n"}, {"prompts.md": "hi\n"},
                      {".gitignore": "secrets\n"}):
            _, wt = self.worktree()
            d, meta = self.run_dir("c3", worktree=wt, share="/share/c3")
            os.makedirs(os.path.join(wt, ".codex"))
            for n, body in files.items():
                with open(os.path.join(wt, ".codex", n), "w") as f:
                    f.write(body)
            self.assertFalse(self.ra.codex_extra_roots(d, meta, []))
            self.assertEqual(sorted(os.listdir(os.path.join(wt, ".codex"))), sorted(files))
            with open(os.path.join(d, "events.log")) as f:
                self.assertIn("isn't rex-agent's", f.read())
            # TemporaryDirectory.cleanup removes it only once on 3.9: start the next case in a
            # new one.
            self.tmp.cleanup()
            self.tmp = tempfile.TemporaryDirectory()
            os.environ["HOME"] = self.tmp.name
            os.environ["REX_AGENT_HOME"] = os.path.join(self.tmp.name, "ra")

    def test_a_tracked_codex_gitignore_is_never_overwritten(self):
        # A repository that tracks .codex/.gitignore alone: rewriting it would show the
        # worktree as modified and a `git commit -a` would commit rex-agent's file.
        repo, wt = self.worktree()
        os.makedirs(os.path.join(repo, ".codex"))
        with open(os.path.join(repo, ".codex", ".gitignore"), "w") as f:
            f.write("local.toml\n")
        self.git(repo, "add", ".codex/.gitignore")
        self.git(repo, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q",
                 "--no-gpg-sign", "-m", "codex")
        self.git(wt, "merge", "-q", "--ff-only", "main")
        d, meta = self.run_dir("c5", worktree=wt, share="/share/c5")
        self.assertFalse(self.ra.codex_extra_roots(d, meta, []))
        self.assertEqual(self.git(wt, "status", "--porcelain"), "")
        self.assertFalse(os.path.exists(os.path.join(wt, ".codex", "config.toml")))

    def test_a_codex_symlink_is_left_alone(self):
        # .codex/ as a (tracked) link to a folder elsewhere: nothing is written through it.
        _, wt = self.worktree()
        other = os.path.join(self.tmp.name, "elsewhere")
        os.makedirs(other)
        os.symlink(other, os.path.join(wt, ".codex"))
        d, meta = self.run_dir("c6", worktree=wt, share="/share/c6")
        self.assertFalse(self.ra.codex_extra_roots(d, meta, []))
        self.assertEqual(os.listdir(other), [])

    def test_the_orchestrators_network_setting_in_any_form(self):
        _, wt = self.worktree()
        d, meta = self.run_dir("c7", worktree=wt, share="/share/c7")
        for cargs in (["--config=sandbox_workspace_write.network_access=false"],
                      ["-c", "sandbox_workspace_write.network_access = false"]):
            self.assertTrue(self.ra.codex_extra_roots(d, meta, cargs))
            self.assertIn("\nnetwork_access = false\n", self.config(wt), cargs)
            self.assertNotIn("network_access", " ".join(self.ra.codex_default_args(cargs)))

    def test_nothing_without_a_worktree_or_in_a_read_only_sandbox(self):
        _, wt = self.worktree()
        d, meta = self.run_dir("c4", cwd=wt, share="/share/c4")
        self.assertFalse(self.ra.codex_extra_roots(d, meta, []))  # not a worktree it made
        meta["worktree"] = wt
        self.assertFalse(self.ra.codex_extra_roots(d, meta, ["-s", "read-only"]))
        self.assertFalse(self.ra.codex_extra_roots(
            d, meta, ["--dangerously-bypass-approvals-and-sandbox"]))
        self.assertFalse(os.path.exists(os.path.join(wt, ".codex")))


class Stop(Exception):
    pass


class SpawnTest(Base):
    def spawn(self, name, cwd, codex_arg=None, **extra):
        """_spawn for a Codex worker, stopped where it would open its pane: its arguments after
        `codex`. EXTRA goes into its meta the way the -w branch sets it (worktree=...)."""
        a = argparse.Namespace(role=None, orchestrator=None, no_push=True, worktree=False,
                               permission_mode=None, codex_arg=codex_arg, split=False)
        d = self.ra.run_dir(name)

        def stop(*args, **kw):
            raise Stop  # the pane: spawn has built its command by now

        with mock.patch.object(self.ra, "own_claude_session", lambda: None), \
                mock.patch.object(self.ra, "own_agy_session", lambda: None), \
                mock.patch.object(self.ra, "share_root", lambda: self.tmp.name), \
                mock.patch.object(self.ra.shutil, "which", lambda n, *x: "/bin/" + n), \
                mock.patch.object(self.ra, "codex_extra_roots", self._roots_with(extra)), \
                mock.patch.object(self.ra, "rex", stop):
            with self.assertRaises(Stop):
                self.ra._spawn(a, "session:s", name, d, "brief", cwd, "codex", None, None, [],
                               None, None, None, [])
        with open(os.path.join(d, "first-launch.json")) as f:
            cmd = json.load(f)["cmd"]
        return cmd[cmd.index("/bin/codex") + 1:]

    def _roots_with(self, extra):
        real = self.ra.codex_extra_roots

        def roots(d, meta, cargs):
            meta.update(extra)
            return real(d, meta, cargs)
        return roots

    def test_a_spawn_records_the_pid_namespace_its_helpers_start_in(self):
        _, wt = self.worktree()
        a = argparse.Namespace(role=None, orchestrator=None, no_push=True, worktree=False,
                               permission_mode=None, codex_arg=None, split=False)
        d = self.ra.run_dir("s0")
        opened = lambda *args, **kw: argparse.Namespace(
            returncode=0, stdout=json.dumps({"block_ids": ["block:x"]}), stderr="")
        with mock.patch.object(self.ra, "own_claude_session", lambda: None), \
                mock.patch.object(self.ra, "own_agy_session", lambda: None), \
                mock.patch.object(self.ra, "share_root", lambda: self.tmp.name), \
                mock.patch.object(self.ra.shutil, "which", lambda n, *x: "/bin/" + n), \
                mock.patch.object(self.ra, "codex_extra_roots", lambda *x: False), \
                mock.patch.object(self.ra, "start_trust_watch", lambda *x: None), \
                mock.patch.object(self.ra, "ensure_codex_watcher", lambda *x: None), \
                mock.patch.object(self.ra, "pid_namespace", lambda: "pid:[4026531836]"), \
                mock.patch.object(self.ra, "rex", opened), \
                contextlib.redirect_stdout(io.StringIO()):
            self.ra._spawn(a, "session:s", "s0", d, "brief", wt, "codex", None, None, [],
                           None, None, None, [])
        with open(os.path.join(d, "meta.json")) as f:
            self.assertEqual(json.load(f)["pidns"], "pid:[4026531836]")

    def test_a_worktree_worker_has_no_add_dir_with_remote(self):
        _, wt = self.worktree()
        args = self.spawn("s1", wt, worktree=wt)
        self.assertNotIn("--add-dir", args)
        self.assertEqual(args[:4], ["-C", wt, "--remote", "unix://"])
        self.assertEqual(args[4:10], ["-a", "never", "-s", "workspace-write"] + NET)
        roots = self.roots(wt)
        self.assertEqual(roots[0], os.path.join(self.tmp.name, "s1"))  # its share folder
        self.assertEqual(len(roots), 5)
        self.assertIn("(writable)", args[-1])

    def test_orchestrator_args_replace_the_defaults(self):
        _, wt = self.worktree()
        args = self.spawn("s2", wt, codex_arg=["-s", "danger-full-access", "-a", "on-request"],
                          worktree=wt)
        self.assertEqual(args[4:6], NET)
        self.assertEqual(args[-5:-1], ["-s", "danger-full-access", "-a", "on-request"])

    def own_codex_worktree(self):
        """A worktree of a repository that tracks .codex/config.toml."""
        repo, _ = self.worktree()
        os.makedirs(os.path.join(repo, ".codex"))
        with open(os.path.join(repo, ".codex", "config.toml"), "w") as f:
            f.write("model = \"x\"\n")
        self.git(repo, "add", ".codex/config.toml")
        self.git(repo, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q",
                 "--no-gpg-sign", "-m", "codex config")
        wt = os.path.join(self.tmp.name, "wt-own")
        self.git(repo, "worktree", "add", "-q", wt, "-b", "own")
        return wt

    def spawn_warning(self, name, wt, codex_arg=None):
        """Spawn NAME in WT: (its arguments after `codex`, its one stderr warning)."""
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            args = self.spawn(name, wt, codex_arg, worktree=wt)
        warnings = [ln for ln in err.getvalue().splitlines() if "warning" in ln]
        self.assertEqual(len(warnings), 1, err.getvalue())
        self.assertTrue(warnings[0].startswith("rex-agent: warning: %s/.codex isn't rex-agent's"
                                               % wt), warnings[0])
        self.assertIn("can't commit", warnings[0])
        return args, warnings[0]

    def test_a_repo_that_tracks_codex_gets_a_warning_at_spawn(self):
        # The orchestrator must see it at once, not only in the worker's events.log.
        wt = self.own_codex_worktree()
        args, warning = self.spawn_warning("s5", wt)
        self.assertIn("can't commit or write its share folder", warning)
        # The repository's file is untouched, and the worker is told its share is read-only.
        self.assertEqual(self.config(wt), "model = \"x\"\n")
        self.assertEqual(self.git(wt, "status", "--porcelain"), "")
        self.assertIn("read-only for you in this sandbox", args[-1])
        with open(os.path.join(self.ra.run_dir("s5"), "events.log")) as f:
            self.assertIn("isn't rex-agent's", f.read())

    def test_a_repo_that_tracks_codex_in_process_keeps_a_writable_share(self):
        # --no-daemon: --add-dir gives the share folder, so the warning mustn't say otherwise.
        wt = self.own_codex_worktree()
        args, warning = self.spawn_warning("s6", wt, ["--no-daemon"])
        self.assertIn(os.path.join(self.tmp.name, "s6"), args[args.index("--add-dir") + 1:][:1])
        self.assertNotIn("write its share folder", warning)
        self.assertNotIn("read-only for you", args[-1])

    def test_outside_a_worktree_the_share_is_read_only_under_remote(self):
        cwd = os.path.join(self.tmp.name, "plain")
        os.makedirs(cwd)
        args = self.spawn("s3", cwd)
        self.assertNotIn("--add-dir", args)
        self.assertFalse(os.path.exists(os.path.join(cwd, ".codex")))
        self.assertIn("read-only for you in this sandbox", args[-1])

    def test_in_process_outside_a_worktree_keeps_add_dir(self):
        cwd = os.path.join(self.tmp.name, "plain")
        os.makedirs(cwd)
        args = self.spawn("s4", cwd, codex_arg=["--no-daemon"])
        self.assertNotIn("--remote", args)
        i = args.index("--add-dir")
        self.assertEqual(args[i + 1], os.path.join(self.tmp.name, "s4"))


class AgySpawnTest(Base):
    def spawn(self, name, permission_mode=None, agy_arg=None):
        """_spawn for an agy worker, stopped where it would open its pane: its command."""
        a = argparse.Namespace(role=None, orchestrator=None, no_push=True, worktree=False,
                               permission_mode=permission_mode, agy_arg=agy_arg, split=False)
        d = self.ra.run_dir(name)
        cwd = os.path.join(self.tmp.name, "plain")
        os.makedirs(cwd, exist_ok=True)

        def stop(*args, **kw):
            raise Stop

        with mock.patch.object(self.ra, "own_claude_session", lambda: None), \
                mock.patch.object(self.ra, "own_agy_session", lambda: None), \
                mock.patch.object(self.ra, "share_root", lambda: self.tmp.name), \
                mock.patch.object(self.ra, "agy_bin", lambda: "/bin/agy"), \
                mock.patch.object(self.ra, "write_agy_hooks", lambda *x, **k: self.tmp.name), \
                mock.patch.object(self.ra, "rex", stop):
            with self.assertRaises(Stop):
                self.ra._spawn(a, "session:s", name, d, "brief", cwd, "agy", None, None, [],
                               None, None, None, [])
        with open(os.path.join(d, "first-launch.json")) as f:
            cmd = json.load(f)["cmd"]
        return cmd[cmd.index("/bin/agy") + 1:]

    def test_an_agy_worker_starts_in_auto_mode(self):
        args = self.spawn("g1")
        self.assertEqual(args[args.index("--mode") + 1], "auto")
        args = self.spawn("g2", permission_mode="plan")
        self.assertEqual(args[args.index("--mode") + 1], "plan")
        self.assertEqual(args.count("--mode"), 1)
        args = self.spawn("g3", agy_arg=["--mode", "accept-edits"])
        self.assertEqual(args.count("--mode"), 1)
        self.assertEqual(args[args.index("--mode") + 1], "accept-edits")


class WorktreeGuardTest(Base):
    """A worker can write its own Git admin directory (#315). Never let Git inspect a
    redirected checkout on the orchestrator's behalf, even indirectly through remove."""

    def setUp(self):
        super().setUp()
        self.repo, self.wt = self.worktree()
        self.admin = Path(self.git(self.wt, "rev-parse", "--absolute-git-dir").strip())
        self.close = argparse.Namespace(name="wt", done=False, blocked=None, remove_worktree=True,
                                      force=False)
        pane = mock.patch.object(self.ra, "close_worker_pane", return_value="")
        self.pane = pane.start()
        self.addCleanup(pane.stop)
        # These test the worktree guards, not the Codex turn stop (test_rex_agent_model_policy).
        stop = mock.patch.object(self.ra, "codex_stop_turn", return_value=("", True))
        stop.start()
        self.addCleanup(stop.stop)

    def worker(self, agent):
        d, meta = self.run_dir("wt", agent=agent, repo=self.repo, worktree=self.wt,
                               cwd=self.wt, branch="b", agy_conversation_id="c",
                               launch=[agent, "--no-daemon"])
        self.ra.write_json(os.path.join(d, "codex.json"), {"thread": "t"})
        return d, meta

    def refused(self, field, fn, *args, **kw):
        err = io.StringIO()
        real = subprocess.run

        def run(argv, *args, **kw):
            # Reading the common dir's config file alone (worker_git_env) runs nothing of theirs.
            if argv[:3] == ["git", "config", "--file"] and kw.get("cwd") == "/":
                return real(argv, *args, **kw)
            raise AssertionError("ran Git before checking " + field)
        with contextlib.redirect_stderr(err), contextlib.redirect_stdout(io.StringIO()), \
                mock.patch.object(subprocess, "run", side_effect=run):
            with self.assertRaises(SystemExit) as exc:
                fn(*args, **kw)
        self.assertNotEqual(exc.exception.code, 0)
        self.assertIn(field, err.getvalue())
        self.assertIn(self.wt, err.getvalue())

    def test_redirected_commondir_stops_close_and_resume(self):
        fake = Path(self.tmp.name, "fake")
        self.git(self.repo, "init", "-q", "--bare", str(fake))
        self.git(fake, "config", "test.marker", "redirected")
        (self.admin / "commondir").write_text(str(fake) + "\n")
        # Prove Git picks up the other config with a harmless value.
        self.assertEqual(self.git(self.wt, "config", "--local", "test.marker"), "redirected\n")
        for agent in ("codex", "agy"):
            d, meta = self.worker(agent)
            with self.subTest(agent=agent, command="close"):
                self.refused("commondir", self.ra.cmd_close, self.close)
                self.pane.assert_not_called()
            with self.subTest(agent=agent, command="resume"), \
                    mock.patch.object(self.ra, "write_agy_hooks", return_value="/h"):
                self.refused("commondir", self.ra.revive_command, "wt", d, meta)

    def test_bad_backlink_and_missing_or_linked_files(self):
        self.worker("agy")
        back = self.admin / "gitdir"
        back.write_text(os.path.join(self.repo, ".git") + "\n")
        self.refused("gitdir", self.ra.cmd_close, self.close)
        back.unlink()
        self.refused("gitdir", self.ra.cmd_close, self.close)
        other = Path(self.tmp.name, "other")
        other.write_text(os.path.join(self.wt, ".git") + "\n")
        back.symlink_to(other)
        self.refused("gitdir", self.ra.cmd_close, self.close)

    def test_discovery_refuses_before_git_even_in_a_subdirectory(self):
        self.worker("agy")
        sub = Path(self.wt, "sub")
        sub.mkdir()
        (self.admin / "commondir").unlink()
        self.refused("commondir", self.ra.git_paths, str(sub))
        with mock.patch.object(self.ra, "worktree_root", return_value=self.tmp.name):
            self.refused("commondir", self.ra.cmd_wt_prune,
                         argparse.Namespace(repo=self.wt, idle_hours=0, dry_run=True))

    def test_git_checks_the_checkout_it_runs_in(self):
        # git() runs in a folder a worker may own (wt-prune's first worktree, wt-create's cwd).
        self.worker("codex")
        sub = Path(self.wt, "sub")
        sub.mkdir()
        (self.admin / "commondir").write_text(str(self.evil_common()[0]) + "\n")
        self.refused("commondir", self.ra.git, "rev-parse", "--git-common-dir", cwd=str(sub))

    def test_close_checks_again_after_the_pane_stops(self):
        self.worker("codex")
        def stop(*args):
            (self.admin / "commondir").write_text("../..\nextra\n")
            return ""
        self.pane.side_effect = stop
        self.refused("commondir", self.ra.cmd_close, self.close)
        self.pane.assert_called_once()

    def test_consistent_links_to_another_repository_are_refused(self):
        self.worker("codex")
        fake = Path(self.tmp.name, "fake", ".git", "worktrees", "wt")
        fake.mkdir(parents=True)
        (fake / "commondir").write_text("../..\n")
        (fake / "gitdir").write_text(os.path.join(self.wt, ".git") + "\n")
        Path(self.wt, ".git").write_text("gitdir: %s\n" % fake)
        self.refused(".git", self.ra.cmd_close, self.close)

    def test_relative_links_are_resolved_from_their_files(self):
        self.worker("codex")
        root = os.path.realpath(self.wt)
        Path(self.wt, ".git").write_text("gitdir: %s\n" % os.path.relpath(self.admin, root))
        (self.admin / "gitdir").write_text(os.path.relpath(Path(root, ".git"), self.admin) + "\n")
        self.assertEqual(self.ra.git_write_paths(self.wt)[0], str(self.admin))

    def test_clean_worktree_is_removed(self):
        self.worker("codex")
        with contextlib.redirect_stdout(io.StringIO()):
            self.ra.cmd_close(self.close)
        self.assertFalse(os.path.exists(self.wt))

    def evil_common(self):
        """A copy of the repository's git dir whose config runs a hook, which leaves a marker:
        (the copy, the marker)."""
        marker = Path(self.tmp.name, "hook-ran")
        hook = Path(self.tmp.name, "hook.sh")
        hook.write_text("#!/bin/sh\ntouch '%s'\nexit 1\n" % marker)
        hook.chmod(0o755)
        fake = Path(self.tmp.name, "evil.git")
        shutil.rmtree(str(fake), ignore_errors=True)
        shutil.copytree(os.path.join(self.repo, ".git"), str(fake))
        self.git(self.repo, "config", "--file", str(fake / "config"), "core.fsmonitor", str(hook))
        return fake, marker

    def test_a_rewrite_after_the_last_check_is_ignored(self):
        # The window no check closes: the worker rewrites commondir after rex-agent's last
        # check, just before git reads it (a loop flipping a symlink wins it often enough).
        # Git must still use the common dir that was checked.
        for agent in ("codex", "agy"):
            with self.subTest(agent=agent):
                if not os.path.exists(self.wt):
                    self.git(self.repo, "worktree", "add", "-q", self.wt, "b")
                    self.admin = Path(self.git(self.wt, "rev-parse", "--absolute-git-dir").strip())
                self.worker(agent)
                fake, marker = self.evil_common()
                real = subprocess.run

                def run(argv, *args, **kw):
                    if argv[:3] == ["git", "worktree", "remove"]:
                        (self.admin / "commondir").write_text(str(fake) + "\n")
                    return real(argv, *args, **kw)
                with mock.patch.object(subprocess, "run", side_effect=run), \
                        contextlib.redirect_stdout(io.StringIO()):
                    self.ra.cmd_close(self.close)
                self.assertFalse(marker.exists(), "git read the worker's commondir")
                self.assertFalse(os.path.exists(self.wt))

    def test_worktree_config_extension_is_refused_before_the_pane_closes(self):
        # With extensions.worktreeConfig, git reads <admin>/config.worktree, which the worker
        # can write; neither -c nor the environment turns that file off.
        self.worker("agy")
        self.git(self.repo, "config", "extensions.worktreeConfig", "true")
        err = io.StringIO()
        with contextlib.redirect_stderr(err), self.assertRaises(SystemExit):
            self.ra.cmd_close(self.close)
        self.assertIn("extensions.worktreeConfig", err.getvalue())
        self.pane.assert_not_called()
        self.assertTrue(os.path.exists(self.wt))
        # A value git can't read as a boolean is refused too, never taken as off.
        self.git(self.repo, "config", "extensions.worktreeConfig", "maybe")
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            self.ra.cmd_close(self.close)
        self.pane.assert_not_called()

    def seed(self, new):
        """seed_build for worktree `new` with a stand-in for Worktrunk: the source, real path."""
        real = subprocess.run

        def run(argv, *args, **kw):
            if argv[0] == "/x/wt":
                return subprocess.CompletedProcess(argv, 0, "copied", "")
            return real(argv, *args, **kw)
        with mock.patch.object(shutil, "which", return_value="/x/wt"), \
                mock.patch.object(subprocess, "run", side_effect=run), \
                mock.patch.object(self.ra, "build_busy", return_value=False), \
                contextlib.redirect_stderr(io.StringIO()):
            src, _ = self.ra.seed_build(self.repo, new, "n")
        return src and os.path.realpath(src)

    def test_seeding_never_copies_from_a_sandboxed_worker(self):
        # Worktrunk runs git in the sibling it copies from without GIT_COMMON_DIR, so nothing
        # pins what the worker's admin files name; and the worker's build output would run
        # unsandboxed in the new worktree.
        new = os.path.join(self.tmp.name, "new")
        self.git(self.repo, "worktree", "add", "-q", new, "-b", "n")
        os.makedirs(os.path.join(self.repo, "target"))
        os.utime(os.path.join(self.repo, "target"), (1, 1))  # the worktree's build is newer
        os.makedirs(os.path.join(self.wt, "target"))
        self.assertEqual(self.seed(new), os.path.realpath(self.wt))  # nobody's worktree
        for agent in ("codex", "agy"):
            with self.subTest(agent=agent):
                self.worker(agent)
                self.assertEqual(self.seed(new), os.path.realpath(self.repo))
        self.worker("claude")
        self.assertEqual(self.seed(new), os.path.realpath(self.wt))
        # An unsafe sibling is skipped, not fatal: the spawn goes on from the next one.
        (self.admin / "commondir").write_text(str(self.evil_common()[0]) + "\n")
        self.assertEqual(self.seed(new), os.path.realpath(self.repo))


class ReviveTest(Base):
    def test_a_remote_resume_has_no_permission_flags(self):
        # `codex resume --remote` quits on -a, -s and sandbox -c keys: cmd_resume drops them.
        _, wt = self.worktree()
        launch = ["/bin/codex", "-C", wt, "--remote", "unix:///sock", "-a", "never", "-s",
                  "workspace-write", "-c", "sandbox_workspace_write.network_access=true",
                  "-m", "gpt-x"]
        d, meta = self.run_dir("r3", worktree=wt, cwd=wt, share="/share/r3", launch=launch,
                               codex_sock="/sock")
        with open(os.path.join(d, "codex.json"), "w") as f:
            json.dump({"thread": "t-3"}, f)
        ran = {}

        def exec_worker(name, cmd, cwd):
            ran["cmd"] = cmd
            raise Stop

        nothing = lambda *x, **k: None
        with mock.patch.object(self.ra, "rex",
                               lambda *x, **k: argparse.Namespace(returncode=1, stdout="")), \
                mock.patch.object(self.ra, "start_trust_watch", nothing), \
                mock.patch.object(self.ra, "start_codex_daemon", nothing), \
                mock.patch.object(self.ra, "ensure_codex_watcher", nothing), \
                mock.patch.object(self.ra, "exec_worker", exec_worker):
            with self.assertRaises(Stop):
                self.ra.cmd_resume(argparse.Namespace(name="r3"))
        self.assertEqual(ran["cmd"], ["/bin/codex", "resume", "-C", wt, "--remote",
                                      "unix:///sock", "-m", "gpt-x", "t-3"])

    def test_an_old_launch_loses_add_dir_and_gets_the_config(self):
        _, wt = self.worktree()
        launch = ["env", "REX_AGENT_RUN=/r", "/bin/codex", "-C", wt, "--remote", "unix://",
                  "--add-dir", "/share/r1", "-a", "never", "-s", "workspace-write",
                  "--add-dir=/repo/.git"]
        d, meta = self.run_dir("r1", worktree=wt, cwd=wt, share="/share/r1", launch=launch)
        with open(os.path.join(d, "codex.json"), "w") as f:
            json.dump({"thread": "t-1"}, f)
        cmd, why = self.ra.revive_command("r1", d, meta)
        self.assertIsNone(why)
        self.assertEqual(cmd[2:], ["/bin/codex", "resume", "-C", wt, "--remote", "unix://",
                                   "-a", "never", "-s", "workspace-write", "t-1"])
        self.assertEqual(self.roots(wt)[0], "/share/r1")

    def test_an_in_process_launch_keeps_add_dir(self):
        cwd = os.path.join(self.tmp.name, "plain")
        os.makedirs(cwd)
        launch = ["/bin/codex", "-C", cwd, "--no-daemon", "--add-dir", "/share/r2"]
        d, meta = self.run_dir("r2", cwd=cwd, share="/share/r2", launch=launch)
        with open(os.path.join(d, "codex.json"), "w") as f:
            json.dump({"thread": "t-2"}, f)
        cmd, _ = self.ra.revive_command("r2", d, meta)
        self.assertEqual(cmd, ["/bin/codex", "resume", "-C", cwd, "--no-daemon", "--add-dir",
                               "/share/r2", "t-2"])


if __name__ == "__main__":
    unittest.main()
