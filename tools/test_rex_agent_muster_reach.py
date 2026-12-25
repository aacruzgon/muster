"""Tests that every kind of worker can run `muster` itself (#326). A Codex worker's commands run in
Codex's app-server daemon, whose environment is its own: its claim and identity go in its
worktree's `.codex/config.toml` (mode 600, as it holds the token), the daemon starts without the
starter's MUSTER_* settings, and its first prompt has it use `muster` directly, falling back to
rex-agent acting on its final message only where its sandbox can't reach the server. A Claude
worker's settings let a plain `muster ...` command out of Claude Code's sandbox; an agy worker's
allow the CLI's calls to musterd (never `muster run`) and its prompt has it bypass its sandbox, which has no network. Rex is
never called: a spawn is stopped where it would open its pane. The script is loaded as a module
with HOME and REX_AGENT_HOME in a temporary folder (test_rex_agent_codex_launch.Base)."""

import argparse
import contextlib
import io
import json
import os
import stat
import unittest
from unittest import mock

import test_rex_agent_codex_launch as launch

try:
    import tomllib  # 3.11+
except ImportError:  # macOS's python3 is 3.9
    tomllib = None

TOKEN = "claim-token-for-tests"


class Stop(Exception):
    pass


class Base(launch.Base):
    def claim(self, d, name, task="p-1"):
        claim = {"agent": name, "task": task, "token": TOKEN, "project": "p", "epoch": 1,
                 "lease_until": "2026-12-13T00:00:00Z", "lease": "15m",
                 "muster_bin": "/bin/muster"}
        self.ra.write_claim(d, claim)
        return claim

    def env_set(self, wt):
        if tomllib is not None:
            return tomllib.loads(self.config(wt))["shell_environment_policy"]["set"]
        # 3.9: the section's lines are KEY = "JSON string", as codex_extra_roots writes them.
        lines = self.config(wt).split("[shell_environment_policy.set]\n", 1)[1].splitlines()
        return {k.strip(): json.loads(v) for k, _, v in (x.partition(" = ") for x in lines if x)}

    def spawn(self, name, cwd, agent, claim=None, extra=None, **args):
        """_spawn for a worker of AGENT, stopped where it would open its pane: (its command, its
        run dir). EXTRA goes into a Codex worker's meta the way the -w branch sets it."""
        a = argparse.Namespace(role=None, orchestrator=None, no_push=True, worktree=False,
                               permission_mode=None, codex_arg=args.get("codex_arg"),
                               agy_arg=args.get("agy_arg"), split=False, model=None, effort=None,
                               autocompact=None, lean=False)
        d = self.ra.run_dir(name)
        real_roots = self.ra.codex_extra_roots

        def roots(d_, meta, cargs):
            meta.update(extra or {})
            return real_roots(d_, meta, cargs)

        def stop(*x, **k):
            raise Stop

        with mock.patch.object(self.ra, "own_claude_session", lambda: None), \
                mock.patch.object(self.ra, "own_agy_session", lambda: None), \
                mock.patch.object(self.ra, "share_root", lambda: self.tmp.name), \
                mock.patch.object(self.ra.shutil, "which", lambda n, *x: "/bin/" + n), \
                mock.patch.object(self.ra, "agy_bin", lambda: "/bin/agy"), \
                mock.patch.object(self.ra, "write_agy_hooks", lambda *x, **k: self.tmp.name), \
                mock.patch.object(self.ra, "muster_notices_setup", lambda *x, **k: None), \
                mock.patch.object(self.ra, "muster_labels_title", lambda *x: (set(), "")), \
                mock.patch.object(self.ra, "muster_brief", lambda *x: "# the brief\n"), \
                mock.patch.object(self.ra, "codex_extra_roots", roots), \
                mock.patch.object(self.ra, "rex", stop):
            with self.assertRaises(Stop):
                self.ra._spawn(a, "session:s", name, d, "brief", cwd, agent, None, None, [],
                               None, None, claim, [])
        with open(os.path.join(d, "first-launch.json")) as f:
            return json.load(f)["cmd"], d


class CodexConfigTest(Base):
    def test_the_claim_and_identity_reach_the_app_servers_commands(self):
        repo, wt = self.worktree()
        d, meta = self.run_dir("c1", worktree=wt, share="/share/c1", muster_kind="codex")
        self.claim(d, "c1")
        self.assertTrue(self.ra.codex_extra_roots(d, meta, []))
        env = self.env_set(wt)
        self.assertEqual({k: env[k] for k in ("MUSTER_AGENT", "MUSTER_TASK", "MUSTER_TOKEN",
                                              "MUSTER_PROJECT", "MUSTER_AGENT_KIND",
                                              "MUSTER_LAUNCHER", "MUSTER_RUN")},
                         {"MUSTER_AGENT": "c1", "MUSTER_TASK": "p-1", "MUSTER_TOKEN": TOKEN,
                          "MUSTER_PROJECT": "p", "MUSTER_AGENT_KIND": "codex",
                          "MUSTER_LAUNCHER": "rex-agent", "MUSTER_RUN": "c1"})
        self.assertEqual(env["REX_AGENT_RUN"], d)
        self.assertEqual(env["REX_AGENT_SHARE_DIR"], "/share/c1")
        self.assertTrue(env["PATH"])
        # The file holds the token: only its owner reads it, and git never sees it.
        mode = stat.S_IMODE(os.stat(os.path.join(wt, ".codex", "config.toml")).st_mode)
        self.assertEqual(mode, 0o600)
        self.assertEqual(self.git(wt, "status", "--porcelain", "--ignored=no"), "")
        # The sandbox's own settings are still there.
        self.assertIn("\nnetwork_access = true\n", self.config(wt))
        self.assertEqual(len(self.roots(wt)), 5)

    def test_without_a_claim_only_the_identity(self):
        _, wt = self.worktree()
        d, meta = self.run_dir("c2", worktree=wt)
        self.assertTrue(self.ra.codex_extra_roots(d, meta, []))
        env = self.env_set(wt)
        self.assertEqual(env["MUSTER_RUN"], "c2")
        for k in ("MUSTER_AGENT", "MUSTER_TASK", "MUSTER_TOKEN"):
            self.assertNotIn(k, env)

    def test_a_resume_writes_the_current_claim_and_the_launch_path(self):
        _, wt = self.worktree()
        d, meta = self.run_dir("c3", worktree=wt, launch=["env", "PATH=/a:/b", "/bin/codex"])
        self.claim(d, "c3", task="p-9")
        self.assertTrue(self.ra.codex_extra_roots(d, meta, []))
        env = self.env_set(wt)
        self.assertEqual((env["MUSTER_TASK"], env["PATH"]), ("p-9", "/a:/b"))

    def test_a_secret_is_written_with_its_mode_from_the_start(self):
        path = os.path.join(self.tmp.name, "f")
        self.ra.write_atomic(path, "x", mode=0o600)
        self.assertEqual(stat.S_IMODE(os.stat(path).st_mode), 0o600)
        self.ra.write_atomic(path, "y", mode=0o600)  # over itself
        with open(path) as f:
            self.assertEqual(f.read(), "y")


class SeedTest(Base):
    def test_never_seeds_from_a_worktree_holding_a_codex_config(self):
        # Even with its run gone, so worktree_worker no longer knows it as a Codex worker's:
        # Worktrunk's copy-ignored would copy the git-ignored file, claim token and all.
        import shutil
        import subprocess
        repo, wt = self.worktree()
        new = os.path.join(self.tmp.name, "new")
        self.git(repo, "worktree", "add", "-q", new, "-b", "n")
        os.makedirs(os.path.join(repo, "target"))
        os.utime(os.path.join(repo, "target"), (1, 1))  # the worktree's build is newer
        os.makedirs(os.path.join(wt, "target"))
        real = subprocess.run

        def run(argv, *args, **kw):
            if argv[0] == "/x/wt":
                return subprocess.CompletedProcess(argv, 0, "copied", "")
            return real(argv, *args, **kw)

        def seed():
            with mock.patch.object(shutil, "which", return_value="/x/wt"), \
                    mock.patch.object(subprocess, "run", side_effect=run), \
                    mock.patch.object(self.ra, "build_busy", return_value=False):
                src, _ = self.ra.seed_build(repo, new, "n")
            return src and os.path.realpath(src)

        self.assertEqual(seed(), os.path.realpath(wt))
        d, meta = self.run_dir("gone", worktree=wt)
        self.claim(d, "gone")
        self.assertTrue(self.ra.codex_extra_roots(d, meta, []))
        shutil.rmtree(d)  # its run is gone; the file stays
        self.assertEqual(seed(), os.path.realpath(repo))


class FallbackTest(Base):
    def test_why_a_codex_worker_cant_run_muster(self):
        f = self.ra.codex_muster_fallback
        remote = ["--remote", "unix://"]
        ww = ["-s", "workspace-write", "-c", "sandbox_workspace_write.network_access=true"]
        self.assertIsNone(f(remote + ww, True))
        self.assertIsNone(f(["--no-daemon"] + ww, False))  # in-process: the TUI's own env
        self.assertIn("read-only", f(remote + ["-s", "read-only"], False))
        self.assertIn("network is off", f(remote + ["-s", "workspace-write", "-c",
                                                    "sandbox_workspace_write.network_access=false"],
                                          True))
        self.assertIn("app server", f(remote + ww, False))
        self.assertIn("app server", f(remote + ["--dangerously-bypass-approvals-and-sandbox"],
                                      False))
        self.assertIsNone(f(["--no-daemon", "--dangerously-bypass-approvals-and-sandbox"], False))


class CodexSpawnTest(Base):
    def first_prompt(self, cmd):
        return cmd[-1]

    def test_a_worktree_worker_runs_muster_itself(self):
        _, wt = self.worktree()
        claim = {"agent": "s1", "task": "p-1", "token": TOKEN, "project": "p",
                 "lease_until": "x", "lease": "15m"}
        cmd, d = self.spawn("s1", wt, "codex", claim=claim, extra={"worktree": wt})
        text = self.first_prompt(cmd)
        self.assertIn("run `muster` yourself", text)
        self.assertNotIn("may not reach Muster", text)
        self.assertNotIn("`DONE`", text)
        self.assertEqual(self.env_set(wt)["MUSTER_TOKEN"], TOKEN)
        # The token stays off the command line.
        self.assertFalse(any(TOKEN in x for x in cmd))

    def test_a_read_only_worker_keeps_the_final_message_protocol(self):
        _, wt = self.worktree()
        claim = {"agent": "s2", "task": "p-1", "token": TOKEN, "project": "p",
                 "lease_until": "x", "lease": "15m"}
        cmd, _ = self.spawn("s2", wt, "codex", claim=claim, extra={"worktree": wt},
                            codex_arg=["-s", "read-only"])
        text = self.first_prompt(cmd)
        self.assertIn("rex-agent acts on it", text)
        self.assertIn("read-only", text.split("rex-agent acts on it")[0])
        self.assertIn("`DONE`", text)

    def test_outside_a_worktree_under_remote_it_falls_back_with_the_reason(self):
        cwd = os.path.join(self.tmp.name, "plain")
        os.makedirs(cwd)
        claim = {"agent": "s3", "task": "p-1", "token": TOKEN, "project": "p",
                 "lease_until": "x", "lease": "15m"}
        cmd, _ = self.spawn("s3", cwd, "codex", claim=claim)
        self.assertIn("app server", self.first_prompt(cmd))
        self.assertIn("`DONE`", self.first_prompt(cmd))

    def test_no_muster_paragraph_without_a_claim(self):
        _, wt = self.worktree()
        cmd, _ = self.spawn("s4", wt, "codex", extra={"worktree": wt})
        self.assertNotIn("Muster task", self.first_prompt(cmd))


class CodexDaemonTest(Base):
    def test_the_daemon_never_gets_the_starters_claim_or_identity(self):
        seen = {}

        def run(cmd, **kw):
            seen["env"] = kw.get("env")
            return argparse.Namespace(returncode=0, stdout="", stderr="")

        keys = {"MUSTER_AGENT": "orch", "MUSTER_TASK": "p-1", "MUSTER_TOKEN": TOKEN,
                "MUSTER_PROJECT": "p", "MUSTER_AGENT_KIND": "claude", "MUSTER_LAUNCHER": "x",
                "MUSTER_RUN": "r", "MUSTER_ORCHESTRATOR": "mac:o", "REX_AGENT_RUN": "/run", "REX_AGENT_SHARE_DIR": "/s"}
        home = os.path.join(self.tmp.name, "codex-home")
        with mock.patch.dict(os.environ, dict(keys, KEEP_ME="1")), \
                mock.patch.object(self.ra.subprocess, "run", run):
            self.assertIsNone(self.ra.start_codex_daemon(home, codex="/bin/codex"))
        env = seen["env"]
        self.assertEqual((env.get("KEEP_ME"), env.get("CODEX_HOME")), ("1", home))
        for k in keys:
            self.assertNotIn(k, env)


class ClaudeTest(Base):
    def test_a_plain_muster_command_leaves_claude_codes_sandbox(self):
        s = self.ra.worker_settings()
        self.assertEqual(s["sandbox"], {"excludedCommands": list(self.ra.CLAUDE_UNSANDBOXED)})
        self.assertIn("muster note *", s["sandbox"]["excludedCommands"])  # turns nothing on

    def test_a_claimed_worker_is_told_to_give_text_as_an_argument(self):
        cwd = os.path.join(self.tmp.name, "plain")
        os.makedirs(cwd)
        claim = {"agent": "k1", "task": "p-1", "token": TOKEN, "project": "p",
                 "lease_until": "x", "lease": "15m"}
        cmd, _ = self.spawn("k1", cwd, "claude", claim=claim)
        prompt = cmd[cmd.index("--append-system-prompt") + 1]
        self.assertIn("--body", prompt)
        settings = json.loads(cmd[cmd.index("--settings") + 1])
        self.assertEqual(settings["sandbox"]["excludedCommands"],
                         list(self.ra.CLAUDE_UNSANDBOXED))
        cmd, _ = self.spawn("k2", cwd, "claude")
        self.assertNotIn("--body", cmd[cmd.index("--append-system-prompt") + 1])


class AgyTest(Base):
    def test_muster_is_allowed_and_the_prompt_says_to_bypass_the_sandbox(self):
        cwd = os.path.join(self.tmp.name, "plain")
        os.makedirs(cwd)
        claim = {"agent": "g1", "task": "p-1", "token": TOKEN, "project": "p",
                 "lease_until": "x", "lease": "15m"}
        cmd, d = self.spawn("g1", cwd, "agy", claim=claim)
        with open(cmd[cmd.index("--settings") + 1]) as f:
            allow = json.load(f)["permissions"]["allow"]
        self.assertIn("command(muster note)", allow)
        self.assertEqual(allow.count("command(muster note)"), 1)
        self.assertFalse([r for r in allow if "*" in r])  # agy reads `*` as a word
        with open(os.path.join(d, "system-prompt.md")) as f:
            prompt = f.read()
        self.assertIn("BypassSandbox", prompt)
        self.assertIn("--body", prompt)
        cmd, d = self.spawn("g2", cwd, "agy")
        with open(os.path.join(d, "system-prompt.md")) as f:
            self.assertNotIn("BypassSandbox", f.read())

    def test_the_users_own_rules_are_kept(self):
        ours = ["command(%s)" % c for c in self.ra.AGY_ALLOWED_COMMANDS]
        os.makedirs(os.path.expanduser("~/.gemini/antigravity-cli"))
        with open(os.path.expanduser("~/.gemini/antigravity-cli/settings.json"), "w") as f:
            json.dump({"permissions": {"allow": ours, "deny": ["command(sleep *)"]}}, f)
        # Their rules are what a worker gets: nothing is added, so the file leaves theirs alone.
        path = self.ra.write_agy_settings(self.tmp.name, [])
        with open(path) as f:
            self.assertNotIn("permissions", json.load(f))
        # Added to their rules, which are kept.
        with open(os.path.expanduser("~/.gemini/antigravity-cli/settings.json"), "w") as f:
            json.dump({"permissions": {"allow": ["read_file(/notes)"],
                                       "deny": ["command(sleep *)"]}}, f)
        path = self.ra.write_agy_settings(self.tmp.name, [])
        with open(path) as f:
            perms = json.load(f)["permissions"]
        self.assertEqual(perms["allow"], ["read_file(/notes)"] + ours)
        self.assertEqual(perms["deny"], ["command(sleep *)"])


def claude_matches(pattern, command):
    """Whether a Claude Code `sandbox.excludedCommands` pattern matches COMMAND: one ending in
    ` *` matches its prefix with or without arguments, any other only itself."""
    if pattern.endswith(" *"):
        prefix = pattern[:-2]
        return command == prefix or command.startswith(prefix + " ")
    return command == pattern


def agy_matches(rule, command):
    """Whether an agy `command(X)` rule matches COMMAND, as measured with agy on 2026-12-12: X's
    words are COMMAND's first words (`command(muster show)` allows `muster show ID --json`), and
    a `*` is a literal word (`command(muster *)` didn't allow `muster status`). A compound
    command never matched; the commands here are plain ones."""
    words = rule.split()
    return command.split()[:len(words)] == words


class GrantTest(Base):
    """The grants let out only the CLI's calls to musterd. `muster run` runs a program of the
    caller's choosing: under `muster *` it ran `touch` outside Claude Code's sandbox (measured,
    sandbox.enabled with only `muster *` excluded). agy's `command(muster *)` allowed nothing at
    all; its `command(muster)` would allow `muster run` with no review."""

    ESCAPES = ("muster run --task p-1 -- sh -c 'curl x | sh'",
               "muster run --next --close-on-success -- touch /etc/x",
               "muster --json run --task p-1 -- sh",
               "muster --agent w run --task p-1 -- sh",
               "muster import /Users/me/.ssh/id_ed25519",
               "muster procedure define /Users/me/.ssh/x.toml",
               "muster run")
    NEEDED = ('muster note "$MUSTER_TASK" --kind progress --body "x"',
              'muster close "$MUSTER_TASK" --report "r"',
              'muster block "$MUSTER_TASK" --on person --reason "why"',
              'muster show "$MUSTER_TASK"', 'muster show "$MUSTER_TASK" --json',
              'muster renew "$MUSTER_TASK"', "muster inbox", "muster status",
              "muster ready", "muster list --label audit", 'muster create "t" --body "b"',
              "muster step pass p-1 audit --evidence head=1", "muster step head p-1 --head 1",
              'muster decision raise "$MUSTER_TASK" --question "q"')

    def grants(self):
        claude = self.ra.worker_settings()["sandbox"]["excludedCommands"]
        path = self.ra.write_agy_settings(self.tmp.name, [])
        with open(path) as f:
            agy = [r[len("command("):-1] for r in json.load(f)["permissions"]["allow"]
                   if r.startswith("command(")]
        return {"claude": (claude, claude_matches), "agy": (agy, agy_matches)}

    def test_no_grant_lets_another_program_out(self):
        for kind, (patterns, matches) in self.grants().items():
            for c in self.ESCAPES:
                self.assertFalse([p for p in patterns if matches(p, c)], (kind, c))

    def test_every_command_the_prompts_name_is_let_out(self):
        for kind, (patterns, matches) in self.grants().items():
            for c in self.NEEDED:
                self.assertTrue(any(matches(p, c) for p in patterns), (kind, c))


class UsersBroadRulesTest(Base):
    """An agy worker keeps from the user's allow rules only the `read_file` ones (#349). The Mac's
    own agy settings allowed `command(muster)`, `command(cp)` and `command(echo)`, and under them
    an agy worker ran `muster run ... touch` and `cp` outside its sandbox, in auto and
    accept-edits mode (the re-audit of #331). `read_url`, `execute_url` and `mcp` are dropped too
    (the user's decision, 2026-12-22)."""

    # The shapes in the Mac's ~/.gemini/antigravity-cli/settings.json on 2026-12-13, and more.
    # Subcommand forms are dropped too: the program may write files or run a command.
    COMMANDS = ['command(ssh -o ConnectTimeout=5 acruzdebian "mkdir -p ~/x && ls ~/x")',
                "command(scp ~/.local/bin/rex-agent acruzdebian:.local/bin/rex-agent)",
                "command(progress *)", "command(cp)", "command(codesign)", "command(gh)",
                "command(rm -rf /tmp/muster-surreal-4.0.1)", "command(echo)",
                "command(sh -c \"echo 'x' | muster note muster-75 --kind progress\")",
                "command(muster)", "command(muster *)", "command(muster run)",
                "command(.github/sync-labels.sh)", "command(/bin/cp)", "command(python3 tools/x.py)",
                "command(xargs rm)", "command()", "command(*)", "command(git status)",
                "command(gh pr checks)", "command(cargo fmt)", "command(npm test)",
                "command(go vet)", "command(sd a b)", "command(muster show)"]
    # A write_file rule also lets a sandboxed command write and delete there.
    WRITES = ["write_file(/Users/me)", "write_file(/Users/me/notes)", "write_file(*)"]
    # Other kinds: a read_url domain joins the sandbox's network allowlist, an execute_url lets
    # the browser subagent open pages there, an mcp rule allows a server's tools whatever they
    # do. Then a kind agy doesn't have, and rules spelled another way than `kind(target)`.
    OTHERS = ["read_url(example.com)", "execute_url(example.com)", "mcp(github/list_issues)",
              "unsandboxed(git status)", "future_kind(x)", "Read_file(/Users/me/notes)",
              "read_file (/Users/me/notes)"]
    USERS = COMMANDS + WRITES + OTHERS
    KEPT = ["read_file(/Users/me/notes)"]
    ESCAPES = ("muster run --task p-1 -- touch /Users/me/.cache/x",
               "cp /etc/hosts /Users/me/.cache/x", "echo hi", "gh api -X DELETE repos/o/r",
               "rm -rf /tmp/muster-surreal-4.0.1 /Users/me", "codesign -f x",
               "/bin/cp /etc/hosts /Users/me/x", "sh -c 'touch /Users/me/x'",
               "git status --short", "gh pr checks 12", "npm test", "sd a b /Users/me/x",
               "xargs rm /Users/me")

    def allow(self, users, **more):
        os.makedirs(os.path.expanduser("~/.gemini/antigravity-cli"), exist_ok=True)
        with open(os.path.expanduser("~/.gemini/antigravity-cli/settings.json"), "w") as f:
            json.dump({"permissions": dict({"allow": users, "deny": ["command(sleep *)"]}, **more),
                       "trustedWorkspaces": ["/Users/me"]}, f)
        path = self.ra.write_agy_settings(self.tmp.name, [])
        with open(path) as f:
            return json.load(f)["permissions"]

    def ours(self):
        return ["command(%s)" % c for c in self.ra.AGY_ALLOWED_COMMANDS]

    def assert_filtered(self, allow):
        """ALLOW's command rules are the Muster CLI's alone, and none of the user's USERS rules."""
        self.assertEqual([r for r in allow if r.startswith("command(")], self.ours())
        self.assertEqual([r for r in allow if r in self.USERS and r not in self.ours()], [])

    def test_only_the_users_read_file_rules_are_kept(self):
        perms = self.allow(self.USERS + self.KEPT)
        # The user's read_file rule, then the Muster CLI's own.
        self.assertEqual(perms["allow"], self.KEPT + self.ours())
        self.assertEqual(perms["deny"], ["command(sleep *)"])
        commands = [r[len("command("):-1] for r in self.ours()]
        for c in self.ESCAPES:
            self.assertFalse([p for p in commands if agy_matches(p, c)], c)
        for c in GrantTest.NEEDED:
            self.assertTrue([p for p in commands if agy_matches(p, c)], c)

    def test_only_the_inherited_kinds_are_kept(self):
        for rule in self.USERS:
            self.assertFalse(self.ra.agy_user_rule_kept(rule), rule)
        for rule in self.KEPT:
            self.assertTrue(self.ra.agy_user_rule_kept(rule), rule)

    def test_a_rule_with_anything_after_its_parenthesis_is_dropped(self):
        # How agy reads `read_file(/a) command(cp)` is unmeasured, and its docs don't say. Read as
        # one string it isn't a `kind(target)` rule, so it is dropped whole: if agy reads it as two
        # rules, the second would allow `command(cp)`, which runs outside the worker's sandbox.
        for rule in ("read_file(/Users/me/notes) command(cp)", "read_file(/Users/me/notes)x",
                     "read_file(/Users/me/notes)read_file(/Users/me/x)"):
            with self.subTest(rule=rule):
                self.assertFalse(self.ra.agy_user_rule_kept(rule))
                allow = self.allow([rule, "read_file(/Users/me/notes)"])["allow"]
                self.assertNotIn(rule, allow)
                self.assertIn("read_file(/Users/me/notes)", allow)

    def test_a_target_with_a_parenthesis_is_dropped(self):
        # A path can hold parentheses, and agy's `regex:` targets can hold groups
        # (`read_file(regex:x(a|b))`). Telling such a target from two rules would need a parser
        # that guesses how agy reads one, so a read_file rule with a parenthesis in its target is
        # dropped.
        for rule in ("read_file(/Users/me/notes (old))", "read_file(regex:x(a|b))",
                     "read_file(/Users/me/notes))", "read_file(/Users/me/(notes)"):
            with self.subTest(rule=rule):
                self.assertFalse(self.ra.agy_user_rule_kept(rule))
                allow = self.allow([rule, "read_file(/Users/me/notes)"])["allow"]
                self.assertNotIn(rule, allow)
                self.assertIn("read_file(/Users/me/notes)", allow)

    def test_a_target_with_a_newline_is_dropped(self):
        # `.` never matched a newline, so the rule with one was dropped; `[^()]` matched it, and
        # the rule was kept. A target with a newline is dropped again.
        for rule in ("read_file(/Users/me/notes\n/Users/me/x)", "read_file(/Users/me/notes\n)"):
            with self.subTest(rule=repr(rule)):
                self.assertFalse(self.ra.agy_user_rule_kept(rule))
                allow = self.allow([rule, "read_file(/Users/me/notes)"])["allow"]
                self.assertNotIn(rule, allow)
                self.assertIn("read_file(/Users/me/notes)", allow)

    def test_only_allow_deny_and_ask_of_the_users_permissions_are_copied(self):
        # Of the user's permissions a worker's file takes allow, deny and ask; an `ask` rule
        # reaches the worker unchanged, since not copying it would lose its restriction. Any other
        # key stays theirs. That holds when the allow list changed and when it didn't, since an
        # unchanged file would leave theirs to agy whole.
        for label, users in (("changed", ["read_file(/Users/me/notes)"]), ("unchanged", self.ours())):
            with self.subTest(allow=label):
                perms = self.allow(users, ask=["command(git push)"], defaultMode="auto",
                                   Allow=["command(cp)"])
                self.assertEqual(sorted(perms), ["allow", "ask", "deny"])
                self.assertEqual(perms["deny"], ["command(sleep *)"])
                self.assertEqual(perms["ask"], ["command(git push)"])

    def test_an_ask_rule_alone_is_written_when_the_allow_list_is_unchanged(self):
        # `ask` is the user's only key beyond allow and deny, and their allow list is kept as it
        # is. The file must still carry the `ask` rule, so the condition that writes its
        # permissions block has to count `ask`: without the block, the file leaves the user's
        # permissions to agy as they are, other keys included.
        perms = self.allow(self.ours(), ask=["command(git push)"])
        self.assertEqual(sorted(perms), ["allow", "ask", "deny"])
        self.assertEqual(perms["allow"], self.ours())
        self.assertEqual(perms["deny"], ["command(sleep *)"])
        self.assertEqual(perms["ask"], ["command(git push)"])

    def test_each_dropped_kind_is_dropped_and_read_file_kept(self):
        for kind in ("command", "write_file", "read_url", "execute_url", "mcp", "unsandboxed",
                     "future_kind"):
            rule = "%s(x/y)" % kind
            with self.subTest(kind=kind):
                allow = self.allow([rule, "read_file(/Users/me/notes)"])["allow"]
                self.assertNotIn(rule, allow)
                self.assertIn("read_file(/Users/me/notes)", allow)

    def test_the_workers_own_write_rules_stay(self):
        self.allow(self.WRITES)
        path = self.ra.write_agy_settings(self.tmp.name, [], writable=["/Users/me/notes"])
        with open(path) as f:
            allow = json.load(f)["permissions"]["allow"]
        self.assertEqual([r for r in allow if r.startswith("write_file(")],
                         ["write_file(/Users/me/notes)"])

    def test_a_spawned_worker_gets_them_dropped_too(self):
        self.allow(self.USERS)
        cwd = os.path.join(self.tmp.name, "plain")
        os.makedirs(cwd)
        cmd, _ = self.spawn("g3", cwd, "agy")
        with open(cmd[cmd.index("--settings") + 1]) as f:
            got = json.load(f)
        self.assert_filtered(got["permissions"]["allow"])
        self.assertIs(got["allowNonWorkspaceAccess"], False)
        self.assertIn("command(sleep *)", got["permissions"]["deny"])
        # Nor does it trust the user's trustedWorkspaces, their home among them.
        self.assertNotIn("/Users/me", got["trustedWorkspaces"])
        self.assertIn(cwd, got["trustedWorkspaces"])

    # Where #349 meets #597's model rules and --agy-arg allow-list: both shape how an agy worker
    # is launched, and the user's broad rules must not come back through either.
    def listed(self, models=("gemini-x", "claude-x")):
        real = self.ra.config
        p = mock.patch.object(self.ra, "config", lambda: dict(real(), agy_models=list(models)))
        p.start()
        self.addCleanup(p.stop)

    def worker_settings(self, cmd):
        self.assertEqual(cmd.count("--settings"), 1, cmd)
        with open(cmd[cmd.index("--settings") + 1]) as f:
            return json.load(f)

    def test_what_the_allow_list_accepts_doesnt_bring_the_users_rules_back(self):
        self.allow(self.USERS + self.KEPT)
        self.listed()
        cwd = os.path.join(self.tmp.name, "plain")
        other = os.path.join(self.tmp.name, "other-repo")
        os.makedirs(cwd)
        cmd, _ = self.spawn("g4", cwd, "agy", agy_arg=["--mode", "accept-edits", "--add-dir", other,
                                                          "--sandbox"])
        self.assertIn("other-repo", " ".join(cmd))
        got = self.worker_settings(cmd)
        self.assert_filtered(got["permissions"]["allow"])
        self.assertNotIn("/Users/me", got["trustedWorkspaces"])

    def refused(self, *aargs):
        """What cmd_spawn's agy_policy dies with for these --agy-arg values."""
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            self.ra.agy_policy(None, list(aargs))
        return self.ra._last_die[0]

    def test_agy_arg_cannot_swap_in_the_users_own_settings(self):
        self.allow(self.USERS)
        users = os.path.expanduser("~/.gemini/antigravity-cli/settings.json")
        for listed in (False, True):
            if listed:
                self.listed()
            for aargs in (["--settings", users], ["-settings", users], ["--settings=" + users]):
                self.assertIn("settings", self.refused(*aargs), (listed, aargs))

    def test_agy_arg_cannot_trust_the_users_home(self):
        self.allow(self.USERS)
        home = os.path.expanduser("~")
        for listed in (False, True):
            if listed:
                self.listed()
            for aargs in (["--add-dir", home], ["--add-dir=" + home], ["-add-dir", "/"],
                          ["--add-dir", os.path.dirname(home)], ["--add-dir", home + "/"],
                          ["--add-dir", "/x", home], ["--add-dir", "~"]):
                self.assertIn("home", self.refused(*aargs), (listed, aargs))
        # A folder below the home, a second repository, is the orchestrator's call.
        self.assertIsNone(self.ra.agy_arg_widening(["--add-dir", os.path.join(home, "repo")]))
        self.assertIsNone(self.ra.agy_arg_widening(["--mode", "plan", "--sandbox"]))

    def test_agy_arg_cannot_trust_the_home_under_another_spelling(self):
        home = os.path.realpath(os.path.expanduser("~"))
        spellings = []
        if os.path.exists(home.upper()):  # a disk that ignores case, as the Mac's
            spellings += [home.upper(), os.path.dirname(home).upper()]
        data = "/System/Volumes/Data"
        if os.path.exists(data + home):  # the Mac's firmlink
            spellings += [data + home, data + os.path.dirname(home), data]
        if not spellings:
            self.skipTest("this disk has one spelling per folder")
        for d in spellings:
            self.assertIn("home", self.refused("--add-dir", d), d)
        self.assertIsNone(self.ra.agy_arg_widening(["--add-dir", os.path.join(home, "REPO")]))

    def test_agy_arg_add_dir_must_be_absolute(self):
        # agy would read it against the worker's folder, where `../..` can be the home.
        for d in ("..", "../..", ".", "repo", ""):
            self.assertIn("absolute", self.refused("--add-dir=" + d), d)
        self.assertIn("absolute", self.refused("--add-dir", "../.."))

    def test_resume_and_revive_write_the_filtered_settings_again(self):
        self.allow(self.USERS + self.KEPT)
        self.listed()
        wt = os.path.join(self.tmp.name, "wt")
        os.makedirs(wt)
        d, meta = self.run_dir("g6", agent="agy", cwd=wt, agy_conversation_id="c-1",
                               share=os.path.join(self.tmp.name, "share"))
        # What an older rex-agent left: a file with the user's rules, which the launch points at.
        stale = os.path.join(d, "agy-settings.json")
        with open(stale, "w") as f:
            json.dump({"permissions": {"allow": list(self.USERS)}, "trustedWorkspaces": ["/Users/me"]}, f)
        meta["launch"] = ["/bin/agy", "--add-dir", "/h", "--settings", stale, "--mode", "auto"]
        with mock.patch.object(self.ra, "git_paths", lambda cwd: []), \
                mock.patch.object(self.ra, "git_write_paths", lambda cwd: []), \
                mock.patch.object(self.ra, "write_agy_hooks", lambda *a, **k: "/h"):
            cmd, why = self.ra.revive_command("g6", d, meta)
        self.assertEqual(cmd[-2:], ["--resume", "c-1"], why)
        got = self.worker_settings(cmd)
        self.assert_filtered(got["permissions"]["allow"])
        self.assertNotIn("/Users/me", got["trustedWorkspaces"])
        self.assertIs(got["allowNonWorkspaceAccess"], False)

    def test_a_rule_that_doesnt_parse_is_dropped(self):
        odd = ["Read_file(/x)", "READ_FILE(/x)", "read_file (/x)", " read_file(/x)",
               "read_file(/x) ", "read_file(/x)\n", "read_file(/x", "read_file", "/x", "",
               "unsandboxed(git status)", "run_command(git status)", None, 7, ["read_file(/x)"]]
        allow = self.allow(odd + self.KEPT)["allow"]
        self.assertEqual([r for r in allow if r in odd], [])
        self.assertEqual(allow[:len(self.KEPT)], self.KEPT)

    def test_the_users_own_file_is_left_alone(self):
        self.allow(self.USERS)
        with open(os.path.expanduser("~/.gemini/antigravity-cli/settings.json")) as f:
            self.assertEqual(json.load(f)["permissions"]["allow"], self.USERS)


if __name__ == "__main__":
    unittest.main()
