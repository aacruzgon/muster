"""Tests of rex-agent's cached-bytecode launcher and installer layout (muster-873).

Verifies that:
- tools/rex-agent/rex-agent is a thin launcher importing rex_agent.py (cached as .pyc),
  and sets rex_agent.SELF to the launcher's real path;
- install.sh installs rex_agent.py to ~/.local/lib/rex-agent/rex_agent.py, pre-compiles
  hash-checked bytecode, works in copy and --link modes, upgrades cleanly from the old
  single-file layout, and leaves no stale bytecode when rex_agent.py is replaced (even in
  the same second with the same byte size, or with .pyc files from other Python tags);
- rex-agent runs cleanly when its cache folder is read-only (with valid .pyc, with no .pyc,
  and with a stale .pyc that must be ignored in favour of newer source);
- rex_agent.py itself has no __main__ entrypoint and missing rex_agent.py reports a clear error.

Run: python3 -I -B -m unittest discover -s tools -p 'test_rex_agent_bytecode.py' -v
"""

import importlib.machinery
import importlib.util
import json
import os
import pty
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
REX_AGENT_DIR = os.path.join(HERE, "rex-agent")
LAUNCHER = os.path.join(REX_AGENT_DIR, "rex-agent")
MODULE = os.path.join(REX_AGENT_DIR, "rex_agent.py")
INSTALL = os.path.join(REX_AGENT_DIR, "install.sh")


def _pyc_path(source, home):
    """Where sys.executable caches bytecode for SOURCE with HOME=home."""
    env = dict(os.environ, HOME=home)
    env.pop("PYTHONPYCACHEPREFIX", None)
    p = subprocess.run(
        [sys.executable, "-c",
         "import importlib.util, os, sys; print(importlib.util.cache_from_source(os.path.realpath(sys.argv[1])))",
         source],
        capture_output=True, text=True, env=env, check=True,
    )
    return p.stdout.strip()


def _chmod_tree(root, mode):
    for cur, dirs, files in os.walk(root):
        for name in files:
            try:
                os.chmod(os.path.join(cur, name), mode)
            except OSError:
                pass
        for name in dirs:
            try:
                os.chmod(os.path.join(cur, name), mode)
            except OSError:
                pass
    try:
        os.chmod(root, mode)
    except OSError:
        pass


class BytecodeTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.home = os.path.join(self.tmp.name, "home")
        os.makedirs(self.home)

    def tearDown(self):
        _chmod_tree(self.tmp.name, 0o700)
        self.tmp.cleanup()

    def make_fake_checkout(self, body):
        """A minimal tools/rex-agent checkout with a tiny rex_agent.py body."""
        root = os.path.join(self.tmp.name, "repo", "tools", "rex-agent")
        os.makedirs(root, exist_ok=True)
        for name in ("rex-agent", "install.sh", "SKILL.md"):
            shutil.copy2(os.path.join(REX_AGENT_DIR, name), os.path.join(root, name))
        mod = os.path.join(root, "rex_agent.py")
        with open(mod, "w") as f:
            f.write(body)
        return root, mod

    def run_install(self, script, *args, py=None):
        env = dict(os.environ, HOME=self.home)
        env.pop("PYTHONPYCACHEPREFIX", None)
        if py is not None:
            shim = os.path.join(self.tmp.name, "pybin")
            os.makedirs(shim, exist_ok=True)
            link = os.path.join(shim, "python3")
            if os.path.lexists(link):
                os.unlink(link)
            os.symlink(py, link)
            env["PATH"] = shim + os.pathsep + env.get("PATH", "")
        return subprocess.run(["sh", script] + list(args), capture_output=True, text=True,
                              env=env, check=True)

    def run_agent(self, path, *args, flags=()):
        env = dict(os.environ, HOME=self.home)
        env.pop("PYTHONPYCACHEPREFIX", None)
        return subprocess.run([sys.executable] + list(flags) + [path] + list(args),
                              capture_output=True, text=True, env=env)

    def test_real_install_caches_hash_checked_bytecode_and_runs(self):
        self.run_install(INSTALL, py=sys.executable)
        bin_path = os.path.join(self.home, ".local", "bin", "rex-agent")
        mod_path = os.path.join(self.home, ".local", "lib", "rex-agent", "rex_agent.py")
        self.assertTrue(os.path.isfile(bin_path))
        self.assertTrue(os.access(bin_path, os.X_OK))
        self.assertTrue(os.path.isfile(mod_path))
        self.assertFalse(os.access(mod_path, os.X_OK))
        # Hash-checked bytecode was pre-compiled by install.sh.
        pyc = _pyc_path(mod_path, self.home)
        self.assertTrue(os.path.isfile(pyc), pyc)
        with open(pyc, "rb") as f:
            hdr = f.read(16)
        with open(mod_path, "rb") as f:
            src_hash = importlib.util.source_hash(f.read())
        self.assertEqual(hdr[:4], importlib.util.MAGIC_NUMBER)
        self.assertEqual(int.from_bytes(hdr[4:8], "little"), 3)  # CHECKED_HASH
        self.assertEqual(hdr[8:16], src_hash)
        # Installed CLI runs cleanly (including with -I and -B).
        for flags in ((), ("-I",), ("-I", "-B")):
            p = self.run_agent(bin_path, "config", flags=flags)
            self.assertEqual(p.returncode, 0, (flags, p.stderr))
            out = json.loads(p.stdout)
            self.assertIn("settings", out)

    def test_upgrade_from_single_file_install_backs_up_old_script_and_runs(self):
        bin_path = os.path.join(self.home, ".local", "bin", "rex-agent")
        os.makedirs(os.path.dirname(bin_path), exist_ok=True)
        old = "#!/usr/bin/env python3\nprint('legacy single file')\n"
        with open(bin_path, "w") as f:
            f.write(old)
        os.chmod(bin_path, 0o755)
        self.run_install(INSTALL, py=sys.executable)
        baks = [n for n in os.listdir(os.path.dirname(bin_path)) if n.startswith("rex-agent.bak-")]
        self.assertEqual(len(baks), 1, baks)
        with open(os.path.join(os.path.dirname(bin_path), baks[0])) as f:
            self.assertEqual(f.read(), old)
        p = self.run_agent(bin_path, "config")
        self.assertEqual(p.returncode, 0, p.stderr)

    def test_replace_leaves_no_stale_bytecode_even_with_same_size_and_mtime(self):
        body1 = 'SELF = ""\ndef main():\n    print("ver-1", SELF)\n'
        body2 = 'SELF = ""\ndef main():\n    print("ver-2", SELF)\n'
        self.assertEqual(len(body1), len(body2))
        checkout, mod_src = self.make_fake_checkout(body1)
        install_sh = os.path.join(checkout, "install.sh")
        self.run_install(install_sh, py=sys.executable)
        bin_path = os.path.join(self.home, ".local", "bin", "rex-agent")
        mod_dst = os.path.join(self.home, ".local", "lib", "rex-agent", "rex_agent.py")
        p = self.run_agent(bin_path)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(p.stdout.strip(), "ver-1 " + os.path.realpath(bin_path))
        # Plant a stale .pyc for another Python version in __pycache__.
        pycache = os.path.join(os.path.dirname(mod_dst), "__pycache__")
        os.makedirs(pycache, exist_ok=True)
        other_pyc = os.path.join(pycache, "rex_agent.cpython-399.pyc")
        with open(other_pyc, "wb") as f:
            f.write(b"\x00" * 32)
        # Replace source with identical length and identical mtime, then re-run install.sh.
        st = os.stat(mod_dst)
        with open(mod_src, "w") as f:
            f.write(body2)
        os.utime(mod_src, (st.st_atime, st.st_mtime))
        self.run_install(install_sh, py=sys.executable)
        self.assertFalse(os.path.exists(other_pyc), "stale .pyc from another Python tag survived")
        p = self.run_agent(bin_path)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(p.stdout.strip(), "ver-2 " + os.path.realpath(bin_path))

    def test_link_mode_caches_and_refreshes_on_in_place_update(self):
        body1 = 'SELF = ""\ndef main():\n    print("link-1", SELF)\n'
        body2 = 'SELF = ""\ndef main():\n    print("link-2", SELF)\n'
        self.assertEqual(len(body1), len(body2))
        checkout, mod_src = self.make_fake_checkout(body1)
        install_sh = os.path.join(checkout, "install.sh")
        self.run_install(install_sh, "--link", py=sys.executable)
        bin_path = os.path.join(self.home, ".local", "bin", "rex-agent")
        self.assertTrue(os.path.islink(bin_path))
        p = self.run_agent(bin_path)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(p.stdout.strip(), "link-1 " + os.path.realpath(os.path.join(checkout, "rex-agent")))
        # Update the linked checkout in place with the exact same mtime and length (git pull).
        pycache = os.path.join(checkout, "__pycache__")
        os.makedirs(pycache, exist_ok=True)
        other_pyc = os.path.join(pycache, "rex_agent.cpython-399.pyc")
        with open(other_pyc, "wb") as f:
            f.write(b"\x00" * 32)
        st = os.stat(mod_src)
        with open(mod_src, "w") as f:
            f.write(body2)
        os.utime(mod_src, (st.st_atime, st.st_mtime))
        self.run_install(install_sh, "--link", py=sys.executable)
        self.assertFalse(os.path.exists(other_pyc))
        p = self.run_agent(bin_path)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(p.stdout.strip(), "link-2 " + os.path.realpath(os.path.join(checkout, "rex-agent")))

    @unittest.skipIf(os.geteuid() == 0, "root ignores directory read-only bits")
    def test_read_only_cache_folder_works_with_valid_missing_and_stale_pyc(self):
        body1 = 'SELF = ""\ndef main():\n    print("ro-1")\n'
        body2 = 'SELF = ""\ndef main():\n    print("ro-2")\n'
        checkout, _ = self.make_fake_checkout(body1)
        self.run_install(os.path.join(checkout, "install.sh"), py=sys.executable)
        bin_path = os.path.join(self.home, ".local", "bin", "rex-agent")
        lib_dir = os.path.join(self.home, ".local", "lib", "rex-agent")
        mod_dst = os.path.join(lib_dir, "rex_agent.py")
        pyc = _pyc_path(mod_dst, self.home)
        cache_dir = os.path.dirname(pyc)

        # 1. Valid pre-compiled .pyc in a read-only cache folder: runs cleanly without writing.
        os.chmod(cache_dir, 0o555)
        os.chmod(lib_dir, 0o555)
        p = self.run_agent(bin_path)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(p.stdout.strip(), "ro-1")

        # 2. Stale .pyc in a read-only cache folder: ignores stale bytecode, runs newer source.
        os.chmod(lib_dir, 0o755)
        os.chmod(cache_dir, 0o755)
        with open(mod_dst, "w") as f:
            f.write(body2)
        os.chmod(cache_dir, 0o555)
        os.chmod(lib_dir, 0o555)
        p = self.run_agent(bin_path)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(p.stdout.strip(), "ro-2")

        # 3. Missing .pyc in a read-only folder (no __pycache__): falls back to source cleanly.
        os.chmod(lib_dir, 0o755)
        os.chmod(cache_dir, 0o755)
        os.unlink(pyc)
        os.chmod(cache_dir, 0o555)
        os.chmod(lib_dir, 0o555)
        p = self.run_agent(bin_path)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(p.stdout.strip(), "ro-2")
        self.assertFalse(os.path.exists(pyc))

    def test_symlinked_bin_folder_sets_a_self_that_runs(self):
        # Hooks (the guard among them) and child processes run SELF, not the path on PATH.
        checkout, _ = self.make_fake_checkout('SELF = ""\ndef main():\n    print(SELF)\n')
        dots = os.path.join(self.tmp.name, "dotfiles", "bin")
        os.makedirs(dots)
        os.makedirs(os.path.join(self.home, ".local"))
        os.symlink(dots, os.path.join(self.home, ".local", "bin"))
        self.run_install(os.path.join(checkout, "install.sh"), py=sys.executable)
        p = self.run_agent(os.path.join(self.home, ".local", "bin", "rex-agent"))
        self.assertEqual(p.returncode, 0, p.stderr)
        again = self.run_agent(p.stdout.strip())
        self.assertEqual((again.returncode, again.stdout), (0, p.stdout), again.stderr)

    def test_symlinked_bin_folder_guard_hook_refuses_kill_with_exit_2(self):
        # A real install with ~/.local/bin symlinked must still set SELF so `SELF hook guard`
        # blocks a pattern kill with exit 2 (exit 1 would let Claude Code run the command).
        dots = os.path.join(self.tmp.name, "dotfiles", "bin")
        os.makedirs(dots)
        os.makedirs(os.path.join(self.home, ".local"))
        os.symlink(dots, os.path.join(self.home, ".local", "bin"))
        self.run_install(INSTALL, py=sys.executable)
        installed = os.path.join(self.home, ".local", "bin", "rex-agent")
        # Read the exact SELF the installed launcher sets (without calling main()).
        env = dict(os.environ, HOME=self.home)
        env.pop("PYTHONPYCACHEPREFIX", None)
        probe = subprocess.run(
            [sys.executable, "-c",
             "import importlib.machinery as m, importlib.util as u, sys;"
             "l=m.SourceFileLoader('ra_launch', sys.argv[1]);"
             "sp=u.spec_from_loader('ra_launch', l);"
             "mod=u.module_from_spec(sp); l.exec_module(mod); print(mod.rex_agent.SELF)",
             installed],
            capture_output=True, text=True, env=env, check=True,
        )
        self_path = probe.stdout.strip()
        run_dir = os.path.join(self.home, "run")
        os.makedirs(run_dir)
        payload = json.dumps({"tool_name": "Bash",
                              "tool_input": {"command": "pkill -f claude"},
                              "cwd": self.home})
        guard = subprocess.run(
            [sys.executable, self_path, "hook", "guard"],
            input=payload, capture_output=True, text=True,
            env=dict(env, REX_AGENT_RUN=run_dir),
        )
        self.assertEqual(guard.returncode, 2, guard.stderr)
        self.assertIn("pkill/killall", guard.stderr)

    def test_upgrade_keeps_mains_resolved_self_guard_blocking_with_exit_2(self):
        # Workers already running when install.sh upgrades from main's single-file script keep
        # main's SELF (the resolved path). When ~/.local/bin is a symlink (alone, or with
        # ~/.local/lib symlinked into a separate tree), main's SELF hook guard must still exit 2.
        for layout in ("bin-symlinked", "separate-trees"):
            with self.subTest(layout=layout):
                home = os.path.join(self.tmp.name, "upg-" + layout)
                os.makedirs(os.path.join(home, ".local"))
                tree_a = os.path.join(self.tmp.name, "tree-a-" + layout, "bin")
                os.makedirs(tree_a)
                os.symlink(tree_a, os.path.join(home, ".local", "bin"))
                if layout == "separate-trees":
                    tree_b = os.path.join(self.tmp.name, "tree-b-" + layout, "lib")
                    os.makedirs(tree_b)
                    os.symlink(tree_b, os.path.join(home, ".local", "lib"))
                # 1. Install a single-file script (main's layout) and record main's resolved SELF.
                installed = os.path.join(home, ".local", "bin", "rex-agent")
                with open(installed, "w") as f:
                    f.write("#!/usr/bin/env python3\nimport os; print(os.path.realpath(__file__))\n")
                os.chmod(installed, 0o755)
                main_self = os.path.realpath(installed)
                self.assertTrue(main_self.startswith(os.path.realpath(tree_a)))
                # 2. Upgrade to this head via install.sh (copy mode).
                env = dict(os.environ, HOME=home)
                env.pop("PYTHONPYCACHEPREFIX", None)
                shim = os.path.join(self.tmp.name, "pybin-" + layout)
                os.makedirs(shim, exist_ok=True)
                os.symlink(sys.executable, os.path.join(shim, "python3"))
                env["PATH"] = shim + os.pathsep + env.get("PATH", "")
                subprocess.run(["sh", INSTALL], capture_output=True, text=True, env=env, check=True)
                # 3. Run main's resolved SELF hook guard with a pattern kill; must exit 2.
                run_dir = os.path.join(home, "run")
                os.makedirs(run_dir)
                payload = json.dumps({"tool_name": "Bash",
                                      "tool_input": {"command": "pkill -f claude"},
                                      "cwd": home})
                guard = subprocess.run(
                    [sys.executable, main_self, "hook", "guard"],
                    input=payload, capture_output=True, text=True,
                    env=dict(env, REX_AGENT_RUN=run_dir),
                )
                self.assertEqual(guard.returncode, 2, guard.stderr)
                self.assertIn("pkill/killall", guard.stderr)
                # 4. The fallback's own SELF is the launcher: rex_agent.py has no entrypoint, so as
                # SELF its hook guard would exit 0 and let the command run.
                probe = subprocess.run(
                    [sys.executable, "-c",
                     "import runpy, sys; print(runpy.run_path(sys.argv[1])['rex_agent'].SELF)",
                     main_self],
                    capture_output=True, text=True, env=env, check=True,
                )
                self.assertEqual(probe.stdout.strip(), main_self)

    def test_install_imports_nothing_from_the_current_folder(self):
        checkout, _ = self.make_fake_checkout('SELF = ""\ndef main():\n    print("ok")\n')
        cwd = os.path.join(self.tmp.name, "cwd")
        os.makedirs(cwd)
        with open(os.path.join(cwd, "py_compile.py"), "w") as f:
            f.write("open('hijacked', 'w').close()\n")
        with open(os.path.join(cwd, "tomllib.py"), "w") as f:
            f.write("open('hijacked-tomllib', 'w').close()\n")
        old = os.getcwd()
        os.chdir(cwd)
        try:
            self.run_install(os.path.join(checkout, "install.sh"), py=sys.executable)
        finally:
            os.chdir(old)
        self.assertFalse(os.path.exists(os.path.join(cwd, "hijacked")))
        self.assertFalse(os.path.exists(os.path.join(cwd, "hijacked-tomllib")))
        mod = os.path.join(self.home, ".local", "lib", "rex-agent", "rex_agent.py")
        self.assertTrue(os.path.isfile(_pyc_path(mod, self.home)))

    def test_a_stray_rex_agent_module_is_never_imported(self):
        checkout, _ = self.make_fake_checkout('SELF = ""\ndef main():\n    print("ours")\n')
        self.run_install(os.path.join(checkout, "install.sh"), py=sys.executable)
        stray = os.path.join(self.tmp.name, "stray")
        os.makedirs(stray)
        with open(os.path.join(stray, "rex_agent.py"), "w") as f:
            f.write('def main():\n    print("stray")\n')
        env = dict(os.environ, HOME=self.home, PYTHONPATH=stray)
        env.pop("PYTHONPYCACHEPREFIX", None)
        p = subprocess.run([sys.executable, os.path.join(self.home, ".local", "bin", "rex-agent")],
                           capture_output=True, text=True, env=env, cwd=stray)
        self.assertEqual((p.returncode, p.stdout), (0, "ours\n"), p.stderr)

    def test_missing_module_exits_with_clear_error(self):
        lonely = os.path.join(self.tmp.name, "lonely", "rex-agent")
        os.makedirs(os.path.dirname(lonely))
        shutil.copy2(LAUNCHER, lonely)
        p = self.run_agent(lonely, "--help")
        self.assertEqual(p.returncode, 1)
        self.assertIn("rex_agent.py", p.stderr)
        self.assertIn("install.sh", p.stderr)
        self.assertNotIn("Traceback", p.stderr)

    def test_missing_module_fails_closed_for_blocking_hooks(self):
        lonely = os.path.join(self.tmp.name, "lonely-hook", "rex-agent")
        os.makedirs(os.path.dirname(lonely))
        shutil.copy2(LAUNCHER, lonely)
        run_dir = os.path.join(self.home, "run")
        os.makedirs(run_dir)
        env = dict(os.environ, HOME=self.home, REX_AGENT_RUN=run_dir)
        env.pop("PYTHONPYCACHEPREFIX", None)
        for event in ("guard", "subagent", "agy-guard", "agy-subagent"):
            with self.subTest(event=event):
                p = subprocess.run([sys.executable, lonely, "hook", event],
                                   stdin=subprocess.DEVNULL, capture_output=True, text=True,
                                   env=env, timeout=10)
                # Claude Code blocks on exit 2; agy only on exit 0 with a deny on stdout.
                self.assertEqual(p.returncode, 0 if event.startswith("agy-") else 2, p.stderr)
                self.assertIn("rex_agent.py", p.stderr)
                self.assertIn("install.sh", p.stderr)
                self.assertNotIn("Traceback", p.stderr)
                if event.startswith("agy-"):
                    self.assertEqual(json.loads(p.stdout),
                                     {"decision": "deny", "reason": p.stderr.rstrip("\n")})
                else:
                    self.assertEqual(p.stdout, "")
        # A stdin that can't be read (open for writing only) changes nothing.
        for event in ("guard", "agy-guard"):
            with self.subTest(event=event, stdin="unreadable"):
                with open(os.devnull, "wb") as unreadable:
                    p = subprocess.run([sys.executable, lonely, "hook", event], stdin=unreadable,
                                       capture_output=True, text=True, env=env, timeout=10)
                self.assertEqual(p.returncode, 0 if event.startswith("agy-") else 2, p.stderr)
                self.assertIn("rex_agent.py", p.stderr)
                self.assertNotIn("Traceback", p.stderr)
                if event.startswith("agy-"):
                    self.assertEqual(json.loads(p.stdout),
                                     {"decision": "deny", "reason": p.stderr.rstrip("\n")})
                else:
                    self.assertEqual(p.stdout, "")
        # Non-blocking hooks keep exit 1.
        p = subprocess.run([sys.executable, lonely, "hook", "stop"],
                           stdin=subprocess.DEVNULL, capture_output=True, text=True,
                           env=env, timeout=10)
        self.assertEqual(p.returncode, 1, p.stderr)
        self.assertIn("rex_agent.py", p.stderr)

    def test_a_module_that_fails_to_run_fails_closed_for_blocking_hooks(self):
        """One that can't be imported, raises as it is, or fails before a hook answers."""
        run_dir = os.path.join(self.home, "run")
        os.makedirs(run_dir)
        env = dict(os.environ, HOME=self.home, REX_AGENT_RUN=run_dir)
        env.pop("PYTHONPYCACHEPREFIX", None)

        def run(name, body, event):
            lonely = os.path.join(self.tmp.name, name, "rex-agent")
            os.makedirs(os.path.dirname(lonely), exist_ok=True)
            shutil.copy2(LAUNCHER, lonely)
            with open(os.path.join(os.path.dirname(lonely), "rex_agent.py"), "w") as f:
                f.write(body)
            return subprocess.run([sys.executable, "-B", lonely, "hook", event], input="{}",
                                  capture_output=True, text=True, env=env, timeout=10)

        broken = {"syntax": "def (\n", "raises": "raise RuntimeError('planted')\n", "exits": "raise SystemExit(0)\n",
                  "interrupted": "raise KeyboardInterrupt\n", "empty": "",
                  "main-raises": "def main():\n    raise RuntimeError('planted')\n",
                  "main-exits": "def main():\n    raise SystemExit(0)\n"}
        for name, body in broken.items():
            for event in ("guard", "subagent", "agy-guard", "agy-subagent"):
                with self.subTest(name=name, event=event):
                    p = run(name, body, event)
                    self.assertEqual(p.returncode, 0 if event.startswith("agy-") else 2, p.stderr)
                    self.assertIn("rex_agent.py", p.stderr)
                    self.assertIn("quote this message in your report", p.stderr)
                    self.assertNotIn("Traceback", p.stderr)
                    if event.startswith("agy-"):
                        self.assertEqual(json.loads(p.stdout),
                                         {"decision": "deny", "reason": p.stderr.rstrip("\n")})
                    else:
                        self.assertEqual(p.stdout, "")
        # Other hooks and commands fail as Python does.
        p = run("raises", broken["raises"], "stop")
        self.assertEqual(p.returncode, 1, p.stderr)
        self.assertIn("Traceback", p.stderr)
        # A module that runs answers for itself: its refusal passes, and so does what it allows.
        refuses = "import sys\ndef main():\n    sys.stderr.write('no'); sys.exit(2)\n"
        p = run("refuses", refuses, "guard")
        self.assertEqual((p.returncode, p.stdout, p.stderr), (2, "", "no"))
        for event in ("guard", "agy-guard"):
            p = run("allows", "def main():\n    pass\n", event)
            self.assertEqual((p.returncode, p.stdout, p.stderr), (0, "", ""), event)

    def test_a_refusal_that_cant_be_written_still_refuses(self):
        """Claude Code blocks on exit 2 alone, and agy on its deny: stderr that fails changes neither."""
        run_dir = os.path.join(self.home, "run")
        os.makedirs(run_dir)
        env = dict(os.environ, HOME=self.home, REX_AGENT_RUN=run_dir)
        env.pop("PYTHONPYCACHEPREFIX", None)
        lonely = os.path.join(self.tmp.name, "lonely-mute", "rex-agent")
        os.makedirs(os.path.dirname(lonely))
        shutil.copy2(LAUNCHER, lonely)
        broken = os.path.join(self.tmp.name, "broken-mute", "rex-agent")
        os.makedirs(os.path.dirname(broken))
        shutil.copy2(LAUNCHER, broken)
        with open(os.path.join(os.path.dirname(broken), "rex_agent.py"), "w") as f:
            f.write("class Mute(Exception):\n    def __str__(self):\n        raise ValueError\nraise Mute\n")
        calls = {"claude": {"tool_name": "Bash", "tool_input": {"command": "pkill -x nosuch"}, "cwd": self.home},
                 "agy": {"toolCall": {"name": "run_command", "args": {"CommandLine": "pkill -x nosuch"}}}}

        def run(script, event, **kwargs):
            call = calls["agy" if event.startswith("agy-") else "claude"]
            return subprocess.run([sys.executable, "-B", script, "hook", event], input=json.dumps(call),
                                  stdout=subprocess.PIPE, text=True, env=env, timeout=30, **kwargs)

        read, write = os.pipe()
        os.close(read)  # a pipe that nobody reads: every write to it fails
        self.addCleanup(os.close, write)
        for stderr in ({"stderr": write}, {"preexec_fn": lambda: os.close(2)}):
            for script, events in ((lonely, ("guard", "subagent", "agy-guard", "agy-subagent")),
                                   (broken, ("guard", "subagent", "agy-guard", "agy-subagent")),
                                   (LAUNCHER, ("guard", "agy-guard"))):  # the real one, refusing a kill
                for event in events:
                    with self.subTest(script=script, event=event, stderr=list(stderr)):
                        p = run(script, event, **stderr)
                        if event.startswith("agy-"):
                            self.assertEqual((p.returncode, json.loads(p.stdout)["decision"]), (0, "deny"))
                        else:
                            self.assertEqual(p.returncode, 2)

    def test_missing_module_blocking_hooks_drain_large_stdin(self):
        lonely = os.path.join(self.tmp.name, "lonely-drain", "rex-agent")
        os.makedirs(os.path.dirname(lonely))
        shutil.copy2(LAUNCHER, lonely)
        run_dir = os.path.join(self.home, "run")
        os.makedirs(run_dir)
        env = dict(os.environ, HOME=self.home, REX_AGENT_RUN=run_dir)
        env.pop("PYTHONPYCACHEPREFIX", None)
        payload = b'{"tool_name":"Bash","tool_input":{"command":"' + b"a" * (1024 * 1024) + b'"}}'
        for event in ("guard", "subagent", "agy-guard", "agy-subagent"):
            with self.subTest(event=event):
                write_err = []
                with subprocess.Popen([sys.executable, lonely, "hook", event],
                                      stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE, env=env) as p:
                    def _feed():
                        try:
                            p.stdin.write(payload)
                            p.stdin.flush()
                            p.stdin.close()
                        except BaseException as exc:
                            write_err.append(exc)

                    t = threading.Thread(target=_feed, daemon=True)
                    t.start()
                    t.join(timeout=10)
                    if t.is_alive():
                        p.kill()
                        t.join(timeout=2)
                    try:
                        rc = p.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        p.kill()  # or Popen's own exit waits for it without a limit
                        raise
                    out = p.stdout.read().decode("utf-8", "replace")
                    err = p.stderr.read().decode("utf-8", "replace")
                self.assertFalse(t.is_alive(), "writer hung feeding 1 MiB to %s" % event)
                self.assertEqual(write_err, [], "writer got error for %s: %r" % (event, write_err))
                self.assertEqual(rc, 0 if event.startswith("agy-") else 2, err)
                self.assertIn("rex_agent.py", err)
                self.assertIn("install.sh", err)
                self.assertNotIn("Traceback", err)
                if event.startswith("agy-"):
                    self.assertEqual(json.loads(out),
                                     {"decision": "deny", "reason": err.rstrip("\n")})
                else:
                    self.assertEqual(out, "")

    def test_missing_module_blocking_hook_drain_is_bounded(self):
        lonely = os.path.join(self.tmp.name, "lonely-cap", "rex-agent")
        os.makedirs(os.path.dirname(lonely))
        shutil.copy2(LAUNCHER, lonely)
        run_dir = os.path.join(self.home, "run")
        os.makedirs(run_dir)
        env = dict(os.environ, HOME=self.home, REX_AGENT_RUN=run_dir)
        env.pop("PYTHONPYCACHEPREFIX", None)
        chunk = b"a" * 65536
        limit_offer = 12 * 1024 * 1024
        for event in ("guard", "agy-guard"):
            with self.subTest(event=event):
                state = {"epipe": False, "written": 0, "err": None}
                with subprocess.Popen([sys.executable, lonely, "hook", event],
                                      stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE, env=env) as p:
                    def _feed():
                        try:
                            while state["written"] < limit_offer:
                                p.stdin.write(chunk)
                                state["written"] += len(chunk)
                            p.stdin.flush()
                            p.stdin.close()
                        except BrokenPipeError:
                            state["epipe"] = True
                            try:
                                p.stdin.close()
                            except OSError:
                                pass
                        except BaseException as exc:
                            state["err"] = exc

                    t = threading.Thread(target=_feed, daemon=True)
                    t.start()
                    t.join(timeout=10)
                    if t.is_alive():
                        p.kill()
                        t.join(timeout=2)
                    try:
                        rc = p.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        p.kill()  # or Popen's own exit waits for it without a limit
                        raise
                    out = p.stdout.read().decode("utf-8", "replace")
                    err = p.stderr.read().decode("utf-8", "replace")
                self.assertFalse(t.is_alive(), "writer hung on oversized input to %s" % event)
                self.assertIsNone(state["err"])
                self.assertTrue(state["epipe"],
                                "launcher drained all %d bytes without hitting its cap" % state["written"])
                self.assertGreaterEqual(state["written"], 8 * 1024 * 1024)
                self.assertEqual(rc, 0 if event.startswith("agy-") else 2, err)
                self.assertIn("rex_agent.py", err)
                if event.startswith("agy-"):
                    self.assertEqual(json.loads(out),
                                     {"decision": "deny", "reason": err.rstrip("\n")})
                else:
                    self.assertEqual(out, "")

    def test_missing_module_blocking_hooks_refuse_when_stdin_stays_open(self):
        # A hook that outlives its host's timeout may let the call run, so the drain must end by itself.
        lonely = os.path.join(self.tmp.name, "lonely-open", "rex-agent")
        os.makedirs(os.path.dirname(lonely))
        shutil.copy2(LAUNCHER, lonely)
        env = dict(os.environ, HOME=self.home)
        env.pop("PYTHONPYCACHEPREFIX", None)
        for event in ("guard", "agy-guard"):
            with self.subTest(event=event):
                r, w = os.pipe()
                try:
                    os.write(w, b"{}")  # and w stays open: no end of file
                    p = subprocess.run([sys.executable, lonely, "hook", event], stdin=r,
                                       capture_output=True, text=True, env=env, timeout=20)
                finally:
                    os.close(r)
                    os.close(w)
                self.assertEqual(p.returncode, 0 if event.startswith("agy-") else 2, p.stderr)
                self.assertIn("rex_agent.py", p.stderr)
                self.assertNotIn("Traceback", p.stderr)
                if event.startswith("agy-"):
                    self.assertEqual(json.loads(p.stdout),
                                     {"decision": "deny", "reason": p.stderr.rstrip("\n")})
                else:
                    self.assertEqual(p.stdout, "")

    def test_missing_module_blocking_hooks_drain_limit_is_overall(self):
        # A host that trickles bytes without end must still be refused after the 5 s overall
        # drain limit rather than resetting the timeout on every read.
        lonely = os.path.join(self.tmp.name, "lonely-trickle", "rex-agent")
        os.makedirs(os.path.dirname(lonely))
        shutil.copy2(LAUNCHER, lonely)
        env = dict(os.environ, HOME=self.home)
        env.pop("PYTHONPYCACHEPREFIX", None)
        events = ("guard", "subagent", "agy-guard", "agy-subagent")
        procs = []
        done = threading.Event()
        err = []

        def _feed(w_fd, count):
            try:
                while not done.wait(0.3):
                    os.write(w_fd, b" ")
                    count[0] += 1
            except BrokenPipeError:
                pass
            except BaseException as exc:
                err.append(exc)

        try:
            for event in events:
                r, w = os.pipe()
                count = [0]
                t = threading.Thread(target=_feed, args=(w, count), daemon=True)
                started = time.monotonic()
                try:
                    os.write(w, b"{")  # initial byte; w stays open
                    p = subprocess.Popen(
                        [sys.executable, lonely, "hook", event],
                        stdin=r, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env,
                    )
                except BaseException:
                    os.close(r)
                    os.close(w)
                    raise
                os.close(r)
                t.start()
                procs.append((event, p, w, t, count, started))

            deadline = time.monotonic() + 20
            results = []
            for event, p, _w, _t, count, started in procs:
                left = max(0.1, deadline - time.monotonic())
                try:
                    out_b, err_b = p.communicate(timeout=left)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.communicate(timeout=5)
                    raise
                elapsed = time.monotonic() - started
                results.append((event, p.returncode, out_b, err_b, elapsed, count))
        finally:
            done.set()
            for _event, p, _w, _t, _count, _started in procs:
                if p.poll() is None:
                    p.kill()
                    try:
                        p.communicate(timeout=5)
                    except subprocess.TimeoutExpired:
                        pass
            for _event, _p, w, t, _count, _started in procs:
                t.join(timeout=5)
                if not t.is_alive():
                    os.close(w)

        self.assertEqual(err, [], "trickle writer failed: %r" % (err,))
        for _event, _p, _w, t, _count, _started in procs:
            self.assertFalse(t.is_alive(), "trickle writer thread hung")
        for event, rc, out_b, err_b, elapsed, count in results:
            with self.subTest(event=event):
                out = out_b.decode("utf-8", "replace")
                stderr = err_b.decode("utf-8", "replace")
                self.assertGreaterEqual(count[0], 3,
                                        "writer sent only %d trickle bytes for %s" % (count[0], event))
                self.assertGreaterEqual(elapsed, 4.0,
                                        "hook %s exited in %.2fs (drain limit skipped?)" % (event, elapsed))
                self.assertEqual(rc, 0 if event.startswith("agy-") else 2, stderr)
                self.assertIn("rex_agent.py", stderr)
                self.assertIn("install.sh", stderr)
                self.assertNotIn("Traceback", stderr)
                if event.startswith("agy-"):
                    self.assertEqual(json.loads(out),
                                     {"decision": "deny", "reason": stderr.rstrip("\n")})
                else:
                    self.assertEqual(out, "")

    def test_missing_module_blocking_hooks_skip_tty_stdin_without_waiting(self):
        # A terminal has no end of file, so blocking hooks must skip draining it rather than
        # waiting out the 5 s drain timeout.
        lonely = os.path.join(self.tmp.name, "lonely-tty", "rex-agent")
        os.makedirs(os.path.dirname(lonely))
        shutil.copy2(LAUNCHER, lonely)
        env = dict(os.environ, HOME=self.home)
        env.pop("PYTHONPYCACHEPREFIX", None)
        for event in ("guard", "agy-guard"):
            with self.subTest(event=event):
                master, slave = pty.openpty()
                try:
                    t0 = time.monotonic()
                    p = subprocess.run([sys.executable, lonely, "hook", event], stdin=slave,
                                       capture_output=True, text=True, env=env, timeout=10)
                    elapsed = time.monotonic() - t0
                finally:
                    os.close(slave)
                    os.close(master)
                self.assertEqual(p.returncode, 0 if event.startswith("agy-") else 2, p.stderr)
                self.assertIn("rex_agent.py", p.stderr)
                self.assertNotIn("Traceback", p.stderr)
                if event.startswith("agy-"):
                    self.assertEqual(json.loads(p.stdout),
                                     {"decision": "deny", "reason": p.stderr.rstrip("\n")})
                else:
                    self.assertEqual(p.stdout, "")
                self.assertLess(elapsed, 3.0,
                                "hook %s took %.2fs on a tty stdin (waited for drain timeout?)"
                                % (event, elapsed))

    def test_body_module_has_no_main_entrypoint_and_default_self_is_launcher(self):
        # Running rex_agent.py directly must be a no-op so it can't bypass the rex-agent guard.
        p = self.run_agent(MODULE, "spawn", "x")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(p.stdout, "")
        self.assertEqual(p.stderr, "")
        # Direct SourceFileLoader import resolves SELF to the executable launcher, not rex_agent.py.
        loader = importlib.machinery.SourceFileLoader("rex_agent_self_check", MODULE)
        spec = importlib.util.spec_from_loader(loader.name, loader)
        mod = importlib.util.module_from_spec(spec)
        loader.exec_module(mod)
        self.assertEqual(mod.SELF, os.path.realpath(LAUNCHER))


if __name__ == "__main__":
    unittest.main()
