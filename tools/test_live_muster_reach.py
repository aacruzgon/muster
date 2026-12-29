"""Tests of tools/rex-agent/tests/live-muster-reach.sh against stand-ins: `muster`, `rex-agent`,
`rex` and the agents are small programs in a temporary folder, the script is run from a copy in a
temporary repository, and HOME is temporary too, so no worker starts and no server is called."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).parent / "rex-agent" / "tests" / "live-muster-reach.sh"

# One program for `muster`, `rex-agent` and `rex`: what it does comes from $SCENARIO, and every
# call is logged to $CALLS.
STAND_IN = r'''
import json, os, subprocess, sys
prog = os.path.basename(sys.argv[0])
args = [a for a in sys.argv[1:] if a != "--json"]
root = os.environ["STAND_IN_DIR"]
sc = json.load(open(os.path.join(root, "scenario.json")))
with open(os.path.join(root, "calls"), "a") as f:
    f.write(json.dumps([prog] + sys.argv[1:]) + "\n")
with open(os.path.join(root, "env"), "a") as f:
    keep = ("XDG_CONFIG_HOME", "REX_AGENT_MUSTER", "MUSTER_AGENT", "MUSTER_TASK", "MUSTER_TOKEN")
    f.write(json.dumps([prog, {k: os.environ[k] for k in keep if k in os.environ}]) + "\n")
state_file = os.path.join(root, "state.json")
state = json.load(open(state_file)) if os.path.exists(state_file) else {}
def save():
    json.dump(state, open(state_file, "w"))
def git(*a, cwd):
    return subprocess.run(["git"] + list(a), cwd=cwd, capture_output=True, text=True)
def opt(name):
    return args[args.index(name) + 1]

if prog == "muster":
    if args[0] == "create":
        print(json.dumps({"id": "lreach-1"}))
    elif args[0] == "show":
        note = {"author": "box:" + state.get("name", ""), "kind": "progress", "body": "reach ok"}
        print(json.dumps({"notes": [note] if sc.get("note") else []}))
elif prog == "rex-agent" and args[0] == "spawn":
    name = opt("--name")
    wt = os.path.join(root, "worktrees", name)
    state.update(name=name, wt=wt, repo=os.getcwd(), waits=0)
    save()
    git("worktree", "add", "-b", "agent/" + name, wt, opt("--base"), cwd=os.getcwd())
    if sc.get("commit"):
        git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty",
            "-m", "work", cwd=wt)
    if sc.get("dirty"):
        open(os.path.join(wt, "scratch"), "w").write("x")
    sys.exit(1 if sc.get("spawn_fails") else 0)
elif prog == "rex-agent" and args[0] == "wait":
    states = sc.get("states", ["done"])
    now = states[min(state["waits"], len(states) - 1)]
    state["waits"] += 1
    save()
    print(json.dumps([{"state": now, "block": "block:1"}]))
elif prog == "rex-agent" and args[0] == "close":
    git("worktree", "remove", state["wt"], cwd=state["repo"])
elif prog == "rex":
    print(sc.get("screen", ""))
'''


class LiveMusterReach(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(os.path.realpath(tmp.name))
        bin_ = self.root / "bin"
        bin_.mkdir()
        for name in ("muster", "rex-agent", "rex"):
            self.program(bin_ / name, "#!%s\n%s" % (sys.executable, STAND_IN))
        for name in ("claude", "sleep"):
            self.program(bin_ / name, "#!/bin/sh\nexit 0\n")
        home = self.root / "home"
        home.mkdir()
        dirs = [str(bin_)] + [os.path.dirname(shutil.which(p)) for p in ("git", "python3")]
        self.env = {"PATH": os.pathsep.join(dict.fromkeys(dirs + ["/usr/bin", "/bin"])),
                    "HOME": str(home), "STAND_IN_DIR": str(self.root),
                    "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
        self.repo = self.root / "repo"
        self.script = self.repo / "tools" / "live-muster-reach.sh"
        self.script.parent.mkdir(parents=True)
        shutil.copy(SCRIPT, self.script)
        self.git("init", "-q", "-b", "main")
        self.git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty",
                 "-m", "one")
        self.xdg = self.root / "xdg"
        (self.xdg / "muster").mkdir(parents=True)
        self.config('server = "http://127.0.0.1:7171"')

    @staticmethod
    def program(path, text):
        path.write_text(text)
        path.chmod(0o755)

    def git(self, *args, cwd=None):
        return subprocess.run(["git"] + list(args), cwd=cwd or self.repo, env=self.env,
                              capture_output=True, text=True, check=True).stdout

    def config(self, server_line):
        (self.xdg / "muster" / "config.toml").write_text(server_line + '\nmachine = "box"\n')

    def run_script(self, *args, cwd=None, **scenario):
        (self.root / "scenario.json").write_text(json.dumps(scenario))
        for f in ("calls", "env", "state.json"):
            (self.root / f).unlink(missing_ok=True)
        args = args or (str(self.xdg), "claude")
        return subprocess.run(["/bin/bash", str(self.script)] + list(args), env=self.env,
                              cwd=cwd or self.root, capture_output=True, text=True, timeout=120)

    def calls(self, prog=None):
        path = self.root / "calls"
        lines = path.read_text().splitlines() if path.exists() else []
        return [c for c in map(json.loads, lines) if prog in (None, c[0])]

    def branches(self):
        return self.git("for-each-ref", "--format=%(refname:short)", "refs/heads").split()

    def worktrees(self):
        return self.git("worktree", "list", "--porcelain").count("worktree ")

    def assert_left_nothing(self):
        self.assertEqual(self.branches(), ["main"])
        self.assertEqual(self.worktrees(), 1)

    # The live server.

    def test_a_config_on_the_live_port_is_refused_before_any_call(self):
        for line in ('server = "http://musterd.example:7070"',
                     "server='http://musterd.example:7070/' # live",
                     '"server" = "http://musterd.example:7070"',
                     'server = "http://100.64.0.1:07070"',
                     'server = "http://100.64.0.1:\\u0037070"',
                     'server = """\nhttp://musterd.example:7070"""',
                     ""):
            with self.subTest(line=line):
                self.config(line)
                r = self.run_script()
                self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
                self.assertIn("refusing", r.stderr)
                self.assertEqual(self.calls(), [])

    def test_a_scratch_server_is_accepted_however_it_is_quoted(self):
        for line in ("server = 'http://127.0.0.1:7171'", 'server="http://box:7171/"  # scratch\r'):
            with self.subTest(line=line):
                self.config(line)
                r = self.run_script(note=True)
                self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_every_call_goes_to_the_scratch_config_with_no_claim_of_the_callers(self):
        self.env.update(XDG_CONFIG_HOME=str(self.root / "live"), MUSTER_AGENT="orchestrator",
                        MUSTER_TASK="muster-1", MUSTER_TOKEN="not-a-token")
        r = self.run_script(note=True)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        seen = [json.loads(x) for x in (self.root / "env").read_text().splitlines()]
        for prog, env in seen:
            if prog == "muster":
                self.assertEqual(env.pop("XDG_CONFIG_HOME"), str(self.xdg))
            else:
                self.assertNotIn("XDG_CONFIG_HOME", env)
            wrapper = env.pop("REX_AGENT_MUSTER")
            self.assertIn("/.cache/live-muster-reach.", wrapper)
            self.assertTrue(wrapper.endswith("/bin/muster"))
            self.assertEqual(env, {}, prog)

    # The verdicts and exit codes.

    def test_the_note_is_a_pass_and_nothing_is_left(self):
        r = self.run_script(note=True)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("PASS claude", r.stdout)
        self.assert_left_nothing()

    def test_no_note_is_a_fail(self):
        r = self.run_script()
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("FAIL claude", r.stdout)
        self.assert_left_nothing()

    def test_a_trust_prompt_that_stays_is_setup(self):
        r = self.run_script(states=["blocked"], screen="Yes, I trust this folder")
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("SETUP claude", r.stdout)
        self.assertEqual(sum(c[1] == "wait" for c in self.calls("rex-agent")), 4)
        self.assert_left_nothing()

    def test_another_prompt_that_stays_is_a_fail(self):
        r = self.run_script(states=["blocked"], screen="Do you want to run muster show?")
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("FAIL claude", r.stdout)
        self.assertIn("stopped at a prompt", r.stdout)

    def test_a_prompt_that_clears_is_waited_out(self):
        r = self.run_script(states=["blocked", "blocked", "done"], note=True)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual(sum(c[1] == "wait" for c in self.calls("rex-agent")), 3)

    def test_a_note_then_a_prompt_is_a_pass(self):
        r = self.run_script(states=["blocked"], note=True, screen="trust this folder")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("PASS claude", r.stdout)

    def test_a_kind_that_is_not_installed_is_skipped(self):
        r = self.run_script(str(self.xdg), "no-such-agent")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("SKIP no-such-agent", r.stdout)

    # The repository, and what is removed from it.

    def test_the_default_repository_is_the_scripts_main_checkout(self):
        linked = self.root / "linked"
        self.git("worktree", "add", "-q", "--detach", str(linked))
        script = linked / "tools" / "live-muster-reach.sh"
        script.parent.mkdir(parents=True)
        shutil.copy(SCRIPT, script)
        self.script = script
        r = self.run_script(note=True)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("of %s at" % self.repo, r.stdout)

    def test_a_directory_outside_git_is_refused(self):
        outside = self.root / "outside"
        outside.mkdir()
        r = self.run_script(str(self.xdg), "--repo", str(outside), "claude")
        self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
        self.assertEqual(self.calls("rex-agent"), [])

    def test_a_failed_spawn_is_cleaned_up(self):
        r = self.run_script(spawn_fails=True)
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("spawn failed", r.stdout)
        self.assert_left_nothing()

    def test_a_branch_with_a_commit_is_kept(self):
        r = self.run_script(note=True, commit=True)
        self.assertIn("it has commits of its own", r.stderr)
        self.assertEqual(len(self.branches()), 2)
        self.assertEqual(self.worktrees(), 1)

    def test_a_dirty_worktree_and_its_branch_are_kept(self):
        r = self.run_script(note=True, dirty=True)
        self.assertIn("kept worktree", r.stderr)
        self.assertEqual(len(self.branches()), 2)
        self.assertEqual(self.worktrees(), 2)

    def test_a_branch_that_already_has_the_workers_name_is_left_alone(self):
        (self.root / "scenario.json").write_text(json.dumps({"note": True}))
        # `exec` keeps the shell's pid, which is in the worker's name.
        r = subprocess.run(["/bin/bash", "-c", 'git -C "$1" branch "agent/reach-claude-$$" && '
                            'exec /bin/bash "$2" "$3" claude', "-", str(self.repo),
                            str(self.script), str(self.xdg)],
                           env=self.env, capture_output=True, text=True, timeout=120)
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("SETUP claude", r.stdout)
        self.assertEqual(self.calls("rex-agent"), [])
        self.assertEqual(len(self.branches()), 2)

    def test_other_reach_branches_are_left_alone(self):
        self.git("branch", "agent/reach-claude-1")
        r = self.run_script(note=True)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual(self.branches(), ["agent/reach-claude-1", "main"])


if __name__ == "__main__":
    unittest.main()
