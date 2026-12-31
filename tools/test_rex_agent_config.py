"""Tests of rex-agent's local config (tools/rex-agent/rex-agent): the generic defaults, a config
file in TOML and in JSON, the fallbacks to hosts.json and to the hostname, and the refusals of a
broken file. The script is loaded as a module with HOME in a temporary folder, so nothing of the
machine's own setup is read."""

import contextlib
import importlib.machinery
import io
import importlib.util
import json
import os
import socket
import subprocess
import sys
import tempfile
import unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "rex-agent", "rex-agent")
MODULE = os.path.join(os.path.dirname(SCRIPT), "rex_agent.py")
EXAMPLE = os.path.join(os.path.dirname(SCRIPT), "config.example.toml")
ENV_KEYS = ("REX_AGENT_CONFIG", "REX_AGENT_HOME", "REX_AGENT_WORKTREE_ROOT", "REX_AGENT_SHARE")

try:
    import tomllib  # noqa: F401
    HAVE_TOML = True
except ImportError:
    HAVE_TOML = False


class ConfigTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.home = self.tmp.name
        self.saved = {k: os.environ.get(k) for k in ENV_KEYS + ("HOME",)}
        for k in ENV_KEYS:
            os.environ.pop(k, None)
        os.environ["HOME"] = self.home
        os.makedirs(os.path.join(self.home, ".config", "rex-agent"))
        self.ra = self.load()

    def tearDown(self):
        for k, v in self.saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        self.tmp.cleanup()

    def load(self):
        loader = importlib.machinery.SourceFileLoader("rex_agent_under_test", MODULE)
        spec = importlib.util.spec_from_loader(loader.name, loader)
        mod = importlib.util.module_from_spec(spec)
        loader.exec_module(mod)
        return mod

    def write(self, name, text):
        path = os.path.join(self.home, ".config", "rex-agent", name)
        with open(path, "w") as f:
            f.write(text)
        self.ra._CONFIG.clear()
        return path

    def refused(self):
        self.ra._CONFIG.clear()
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            self.ra.config()
        return self.ra._last_die[0]

    def test_defaults_without_a_file(self):
        ra = self.ra
        self.assertIsNone(ra.config_file())
        self.assertIsNone(ra.worktree_root())
        self.assertEqual(ra.share_root(), os.path.join(self.home, ".claude", "rex-agent", "share"))
        self.assertEqual(ra.hosts_config(), (socket.gethostname().split(".")[0], {}))
        self.assertIsNone(ra.default_effort("claude-haiku-5-5"))
        self.assertEqual(ra.roles(), ra.DEFAULT_ROLES)
        self.assertFalse(ra.config()["seed_builds"])
        self.assertEqual(ra.config()["agents_session"], "agents")

    @unittest.skipUnless(HAVE_TOML, "needs Python 3.11+ (tomllib)")
    def test_the_example_file_gives_the_defaults(self):
        with open(EXAMPLE) as f:
            self.write("config.toml", f.read())
        self.assertEqual(self.ra.config(), self.ra.CONFIG_DEFAULTS | {"model_effort": {}, "roles": {}})

    @unittest.skipUnless(HAVE_TOML, "needs Python 3.11+ (tomllib)")
    def test_a_toml_file(self):
        root = os.path.join(self.home, "wt")
        path = self.write("config.toml", """
worktree_root = "%s"
seed_builds = true
self = "mac"
unknown_key = 1
[model_effort]
haiku = "xhigh"
sonnet = "high"
[hosts.pc]
ssh = "me@pc"
[roles.build]
effort = "medium"
[roles.review]
model = "opus"
effort = "max"
""" % root)
        ra = self.ra
        self.assertEqual(ra.config_file(), path)
        self.assertEqual(ra.worktree_root(), root)
        self.assertEqual(ra.share_root(), os.path.join(root, ".agent-share"))
        self.assertEqual(ra.default_effort("claude-haiku-5-5"), "xhigh")
        self.assertEqual(ra.default_effort("Sonnet"), "high")
        self.assertIsNone(ra.default_effort("opus"))
        self.assertEqual(ra.hosts_config(), ("mac", {"pc": {"ssh": "me@pc"}}))
        self.assertEqual(ra.hosts_file(), path)
        r = ra.roles()
        self.assertEqual((r["build"]["model"], r["build"]["effort"]), ("sonnet", "medium"))
        self.assertEqual((r["review"]["model"], r["review"]["effort"]), ("opus", "max"))
        self.assertNotIn("unknown_key", ra.config())

    def test_a_json_file_and_the_environment_over_it(self):
        self.write("config.json", json.dumps({"worktree_root": "~/wt", "share_root": "~/share",
                                              "model_effort": {"opus": "high"}}))
        ra = self.ra
        self.assertEqual(ra.worktree_root(), os.path.join(self.home, "wt"))
        self.assertEqual(ra.share_root(), os.path.join(self.home, "share"))
        self.assertEqual(ra.default_effort("claude-opus-5-5"), "high")
        os.environ["REX_AGENT_WORKTREE_ROOT"] = ""
        os.environ["REX_AGENT_SHARE"] = "/elsewhere"
        self.assertIsNone(ra.worktree_root())
        self.assertEqual(ra.share_root(), "/elsewhere")

    def uid_map(self, text):
        path = os.path.join(self.home, "uid_map")
        with open(path, "w") as f:
            f.write(text)
        self.ra.UID_MAP = path

    def test_root_is_hidden_only_in_a_namespace_that_doesnt_map_it_to_root(self):
        ra = self.ra
        ra.UID_MAP = os.path.join(self.home, "missing")
        self.assertFalse(ra.root_hidden())  # no /proc (macOS)
        self.uid_map("         0          0 4294967295\n")
        self.assertFalse(ra.root_hidden())  # the initial namespace
        self.uid_map("      1000       1000          1\n")
        self.assertTrue(ra.root_hidden())  # musterd's user unit with ProtectSystem= (#354)
        self.uid_map("         0       1000          1\n")
        self.assertTrue(ra.root_hidden())  # root inside is the user outside
        self.uid_map("         0          0          1\n      1000       1000          1\n")
        self.assertFalse(ra.root_hidden())

    def test_ssh_reads_only_the_users_config_where_roots_files_are_hidden(self):
        # musterd's `rex` push runs `rex-agent tell mac:NAME` from a namespace where root's
        # /etc/ssh/ssh_config.d/* show as uid 65534, and ssh refused them (#354).
        self.write("hosts.json", json.dumps({"self": "debian", "hosts": {"mac": {"ssh": "me@mac"}}}))
        ra = self.ra
        self.uid_map("         0          0 4294967295\n")
        argv = ra.ssh_argv("mac", ["tell", "w1", "-"])
        self.assertEqual(argv[:3], ["ssh", "-o", "BatchMode=yes"])
        self.assertNotIn("-F", argv)
        self.uid_map("      1000       1000          1\n")
        argv = ra.ssh_argv("mac", ["tell", "w1", "-"])
        self.assertEqual(argv[:5], ["ssh", "-F", "/dev/null", "-o", "BatchMode=yes"])
        self.assertEqual(argv[-2], "me@mac")
        own = os.path.join(self.home, ".ssh", "config")
        os.makedirs(os.path.dirname(own))
        with open(own, "w") as f:
            f.write("Host mac\n")
        self.assertEqual(ra.ssh_argv("mac", ["peers"])[:3], ["ssh", "-F", own])

    def test_an_unmounted_volume_is_not_used(self):
        self.write("config.json", json.dumps({"worktree_root": "/Volumes/no-such-volume-ra/wt"}))
        self.assertIsNone(self.ra.worktree_root())
        self.assertEqual(self.ra.share_root(),
                         os.path.join(self.home, ".claude", "rex-agent", "share"))

    def test_hosts_json_when_the_config_names_no_hosts(self):
        self.write("hosts.json", json.dumps({"self": "mac", "hosts": {"debian": {"ssh": "d"}}}))
        self.write("config.json", json.dumps({"worktree_root": ""}))
        self.assertEqual(self.ra.hosts_config(), ("mac", {"debian": {"ssh": "d"}}))
        self.assertTrue(self.ra.hosts_file().endswith("hosts.json"))
        # The config's self wins over hosts.json's; its hosts too, even an empty table.
        self.write("config.json", json.dumps({"self": "laptop", "hosts": {}}))
        self.assertEqual(self.ra.hosts_config(), ("laptop", {}))

    def test_a_broken_file_is_refused(self):
        cases = [
            ({"seed_builds": "yes"}, "seed_builds must be a boolean"),
            ({"worktree_root": 3}, "worktree_root must be a string"),
            ({"max_windows": 0}, "max_windows must be a number"),
            ({"max_windows": "64"}, "max_windows must be a number"),
            ({"max_windows": True}, "max_windows must be a number"),
            ({"build_dir_roots": "~/src"}, "build_dir_roots must be a list"),
            ({"model_effort": {"haiku": "extreme"}}, "model_effort"),
            ({"roles": {"fast": {"model": "haiku"}}}, "roles.fast is a new preset"),
            ({"roles": {"build": {"effort": "huge"}}}, "roles.build"),
            ({"hosts": {"pc": {"host": "x"}}}, "hosts maps"),
            ([1, 2], "must hold a table"),
        ]
        for raw, want in cases:
            self.write("config.json", json.dumps(raw))
            self.assertIn(want, self.refused(), raw)
        self.write("config.json", "{not json")
        self.assertIn("config.json", self.refused())

    def test_a_named_file_that_is_missing_is_refused(self):
        os.environ["REX_AGENT_CONFIG"] = os.path.join(self.home, "nope.toml")
        self.assertIn("doesn't exist", self.refused())

    def test_the_config_command(self):
        self.write("config.json", json.dumps({"self": "box", "seed_builds": True}))
        env = dict(os.environ, PYTHONDONTWRITEBYTECODE="1")
        p = subprocess.run([sys.executable, SCRIPT, "config"], capture_output=True, text=True,
                           env=env, check=True)
        out = json.loads(p.stdout)
        self.assertTrue(out["file"].endswith("config.json"))
        self.assertTrue(out["settings"]["seed_builds"])
        self.assertEqual(out["in_force"]["self"], "box")
        self.assertEqual(out["in_force"]["worktrees"], "<repo>/.claude/worktrees/<name>")
        self.assertEqual(sorted(out["in_force"]["roles"]), ["build", "deep", "quick"])

    def run_script(self, *args, stdin="", **env):
        e = dict(os.environ, PYTHONDONTWRITEBYTECODE="1", **env)
        return subprocess.run([sys.executable, SCRIPT] + list(args), input=stdin,
                              capture_output=True, text=True, env=e)

    def test_the_worker_guard_blocks_even_with_a_broken_config(self):
        # Exit 2 blocks a tool call; exit 1 is a hook error, and Claude Code runs the command
        # anyway. A broken or missing config must not turn the guard off.
        run = os.path.join(self.home, "run")
        os.makedirs(run)
        kill = json.dumps({"tool_name": "Bash", "tool_input": {"command": "pkill -f claude"},
                           "cwd": self.home})
        self.write("config.toml", 'seed_builds = "yes"\n')
        p = self.run_script("hook", "guard", stdin=kill, REX_AGENT_RUN=run)
        self.assertEqual(p.returncode, 2, p.stderr)
        p = self.run_script("hook", "guard", stdin=kill, REX_AGENT_RUN=run,
                            REX_AGENT_CONFIG=os.path.join(self.home, "missing.toml"))
        self.assertEqual(p.returncode, 2, p.stderr)

    def test_an_unknown_role_is_refused_before_anything_is_started(self):
        runs = os.path.join(self.home, "runs-home")
        p = self.run_script("spawn", "--role", "nope", "-", REX_AGENT_HOME=runs)
        self.assertEqual(p.returncode, 1)
        self.assertIn("--role must be one of build, deep, quick", p.stderr)
        self.assertFalse(os.path.exists(os.path.join(runs, "runs")))

    def test_a_named_config_is_passed_on_as_an_absolute_path(self):
        self.assertEqual(self.ra.config_env(), [])
        path = self.write("config.json", "{}")
        os.environ["REX_AGENT_CONFIG"] = "~/.config/rex-agent/config.json"
        self.assertEqual(self.ra.config_env(), ["REX_AGENT_CONFIG=" + path])

    def test_the_config_command_lists_unknown_keys(self):
        self.write("config.json", json.dumps({"worktree-root": "/x", "seed_builds": False}))
        out = json.loads(self.run_script("config").stdout)
        self.assertEqual(out["ignored"], ["worktree-root"])
        self.assertEqual(out["settings"]["worktree_root"], "")


class InstallTest(unittest.TestCase):
    """install.sh in a temporary HOME: idempotent, and a replaced file is always kept."""

    INSTALL = os.path.join(os.path.dirname(SCRIPT), "install.sh")

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.home = self.tmp.name
        self.skill = os.path.join(self.home, ".claude", "skills", "rex-agent", "SKILL.md")

    def tearDown(self):
        self.tmp.cleanup()

    def install(self, *args):
        env = dict(os.environ, HOME=self.home)
        return subprocess.run(["sh", self.INSTALL] + list(args), capture_output=True, text=True,
                              env=env, check=True).stdout

    def test_dry_run_changes_nothing(self):
        self.install("--dry-run", "--rex")
        self.assertEqual(os.listdir(self.home), [])

    def test_a_rerun_is_unchanged_and_backups_never_overwrite_each_other(self):
        os.makedirs(os.path.dirname(self.skill))
        with open(self.skill, "w") as f:
            f.write("the user's own skill\n")
        self.install()
        self.assertIn("unchanged: " + self.skill, self.install())
        # Copy, link, copy again, all within a second or two: the first backup must survive.
        self.install("--link")
        self.assertIn("unchanged: " + self.skill, self.install("--link"))
        self.install()
        folder = os.path.dirname(self.skill)
        kept = [n for n in os.listdir(folder) if n.startswith("SKILL.md.bak-")]
        originals = []
        for n in kept:
            p = os.path.join(folder, n)
            if not os.path.islink(p):
                with open(p) as f:
                    if f.read() == "the user's own skill\n":
                        originals.append(n)
        self.assertEqual(len(originals), 1, kept)
        self.assertFalse(os.path.islink(self.skill))


if __name__ == "__main__":
    unittest.main()
