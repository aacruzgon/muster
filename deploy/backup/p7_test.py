#!/usr/bin/env python3
"""Tests of p7-backup and of p7-gate, its key's forced command on the PC. The PC is a local
directory behind a stand-in `ssh` that runs the real p7-gate, the keychain a stand-in
`security`, and `musterd` a script that records what restore-test was given; `age` and `zstd`
are the real ones.

  python3 -I -m unittest discover -s deploy/backup -p 'p7_test.py' -v

MUSTER_AGE_BIN, MUSTER_AGE_KEYGEN_BIN and MUSTER_ZSTD_BIN name the tools if they aren't on
PATH. Without them the cases that need them are skipped, or fail with MUSTER_REQUIRE_AGE=1.
"""

from __future__ import annotations

from datetime import datetime, timedelta, timezone
import hashlib
import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import plistlib
import re
import resource
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "p7-backup"
GATE = HERE / "p7-gate"
LAUNCHER = HERE.parent / "macos-launcher" / "launcher.c"
PLIST = HERE.parent / "launchd" / "com.alancruz.muster-backup.plist"


def load_script():
    loader = importlib.machinery.SourceFileLoader("p7_backup", str(SCRIPT))
    spec = importlib.util.spec_from_loader("p7_backup", loader)
    module = importlib.util.module_from_spec(spec)
    sys.modules["p7_backup"] = module
    loader.exec_module(module)
    return module


p7 = load_script()


def tool(variable: str, name: str) -> str | None:
    return os.environ.get(variable) or shutil.which(name)


AGE = tool("MUSTER_AGE_BIN", "age")
AGE_KEYGEN = tool("MUSTER_AGE_KEYGEN_BIN", "age-keygen")
ZSTD = tool("MUSTER_ZSTD_BIN", "zstd")


def script(path: Path, body: str) -> Path:
    path.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
    path.chmod(0o755)
    return path


def at(text: str) -> datetime:
    """A local time, since the daily slot and the drill's days are local."""
    return datetime.fromisoformat(text).astimezone()


# Runs the script, argv[1], with an error that it doesn't expect where it takes its lock. The
# arguments after that are the script's.
RAISES_AT_THE_LOCK = """
import fcntl, runpy, sys
def fail(*args):
    raise RuntimeError("nothing catches this")
fcntl.flock = fail
sys.argv = sys.argv[1:]
runpy.run_path(sys.argv[0], run_name="__main__")
"""


# Runs its arguments with the stop signals at their default.
RUN_WITH_DEFAULT_SIGNALS = """
import os, signal, sys
for signum in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP, signal.SIGQUIT):
    signal.signal(signum, signal.SIG_DFL)
os.execv(sys.argv[1], sys.argv[1:])
"""


def once_written(path: Path) -> int:
    """The process id in `path`, once it is there."""
    deadline = time.monotonic() + 30.0
    while time.monotonic() < deadline:
        if path.is_file() and path.read_text().endswith("\n"):
            return int(path.read_text())
        time.sleep(0.02)
    raise AssertionError(f"{path.name} was never written")


# A command that takes SIGQUIT over even when started ignoring it, as `age` and `musterd` do.
# It writes its core file size limit and its process id to argv[1], waits for argv[1].go, and
# then becomes the rest of its arguments. The run starts it in a session of its own, which a
# test's signals don't reach, so it also gives up by itself: once its parent is gone, or the
# directory of argv[1], or STAND_IN_SECONDS have passed.
TAKES_SIGQUIT = """
import os, resource, signal, sys, time
signal.signal(signal.SIGQUIT, lambda *_: sys.exit(3))
parent = os.getppid()
deadline = time.monotonic() + float(os.environ.get("STAND_IN_SECONDS", "120"))
with open(sys.argv[1] + ".part", "w") as out:
    out.write(f"{resource.getrlimit(resource.RLIMIT_CORE)[0]} {os.getpid()}")
os.rename(sys.argv[1] + ".part", sys.argv[1])
while not os.path.exists(sys.argv[1] + ".go"):
    orphaned = os.getppid() != parent or not os.path.isdir(os.path.dirname(sys.argv[1]))
    if orphaned or time.monotonic() > deadline:
        sys.exit(4)
    time.sleep(0.02)
os.execv(sys.argv[2], sys.argv[2:])
"""

# Starts its arguments as a command in a session of its own, and stays as its parent.
PARENT = """
import subprocess, sys, time
subprocess.Popen(sys.argv[1:], start_new_session=True)
time.sleep(60)
"""


def runs_stand_in(pid: int, seen: Path) -> bool:
    """Whether `pid` still runs the stand-in that wrote `seen` (Linux)."""
    try:
        return os.fsencode(seen) in Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
    except (FileNotFoundError, ProcessLookupError):
        return False


def stand_in_pid(seen: Path) -> int:
    """The stand-in's process id, once it has written `seen`."""
    deadline = time.monotonic() + 30.0
    while not seen.is_file():
        if time.monotonic() > deadline:
            raise AssertionError("the command never started")
        time.sleep(0.02)
    return int(seen.read_text().split()[1])


def wait_for_stand_in_to_end(pid: int, seen: Path) -> None:
    deadline = time.monotonic() + 30.0
    while runs_stand_in(pid, seen):
        if time.monotonic() > deadline:
            os.kill(pid, signal.SIGKILL)
            raise AssertionError("the stand-in didn't end")
        time.sleep(0.02)


def end_run(proc: subprocess.Popen, seen: Path) -> None:
    """Ends the run and its stand-in, however far a test got: ending the run alone doesn't
    reach the stand-in."""
    proc.kill()
    proc.wait()
    proc.stderr.close()
    if seen.is_file():
        pid = stand_in_pid(seen)
        if runs_stand_in(pid, seen):
            os.kill(pid, signal.SIGKILL)
        wait_for_stand_in_to_end(pid, seen)


# Runs the script, argv[1], with the signal argv[2] sent to it as the ssh that asks p7-gate for
# argv[3] starts: the ssh is there, and `Popen` hasn't returned it. Its process id goes to
# argv[4], and the arguments after that are the script's.
SIGNAL_AS_SSH_STARTS = """
import os, runpy, signal, subprocess, sys
for signum in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP, signal.SIGQUIT):
    signal.signal(signum, signal.SIG_DFL)
script, signum, request, started = sys.argv[1:5]
init = subprocess.Popen.__init__

def init_and_signal(self, argv, *args, **kwargs):
    init(self, argv, *args, **kwargs)
    if argv[-1] == request:
        with open(started, "w") as out:
            out.write(f"{self.pid}\\n")
        os.kill(os.getpid(), int(signum))

subprocess.Popen.__init__ = init_and_signal
sys.argv = [script] + sys.argv[5:]
runpy.run_path(script, run_name="__main__")
"""


def start_ignoring_sigquit(argv: list[str], env: dict[str, str]) -> subprocess.Popen:
    """`argv` in a process group of its own, as a shell script's background job starts it, and
    with core dumps allowed as far as they can be."""
    soft, hard = resource.getrlimit(resource.RLIMIT_CORE)
    previous = signal.signal(signal.SIGQUIT, signal.SIG_IGN)
    resource.setrlimit(resource.RLIMIT_CORE, (hard, hard))
    try:
        return subprocess.Popen(
            argv, env=env, stderr=subprocess.PIPE, text=True, start_new_session=True
        )
    finally:
        resource.setrlimit(resource.RLIMIT_CORE, (soft, hard))
        signal.signal(signal.SIGQUIT, previous)


def quit_the_group_at(proc: subprocess.Popen, seen: Path) -> str:
    """Sends `proc`'s group SIGQUIT, as Ctrl-\\ does, once its command has written `seen`, lets
    the command go on, and returns the command's core file size limit."""
    deadline = time.monotonic() + 30.0
    while not seen.is_file():
        if time.monotonic() > deadline:
            raise AssertionError("the command never started")
        time.sleep(0.02)
    os.killpg(proc.pid, signal.SIGQUIT)
    # Long enough for a command that got it to have ended.
    time.sleep(0.3)
    Path(f"{seen}.go").touch()
    return seen.read_text().split()[0]


class EndChildrenTests(unittest.TestCase):
    def setUp(self) -> None:
        self.addCleanup(p7._children.clear)

    def _end(self) -> bool:
        """Whether `end_children` returns."""
        ending = threading.Thread(target=p7.end_children, daemon=True)
        ending.start()
        ending.join(timeout=20)
        return not ending.is_alive()

    def test_a_lock_a_signal_left_held_doesnt_hang_it(self) -> None:
        """A handler that raises inside `Popen.wait(timeout=...)` can leave its lock held for
        good, and any later `wait` on it never returns."""
        proc = p7.start(["sleep", "300"])
        proc._waitpid_lock.acquire()
        self.assertTrue(self._end(), "end_children hangs")
        self.assertEqual(proc.returncode, -signal.SIGTERM)

    def test_a_command_that_ignores_sigterm_is_killed_after_the_grace(self) -> None:
        proc = p7.start(
            ["sh", "-c", "trap '' TERM; echo ready; exec sleep 300"], stdout=subprocess.PIPE
        )
        self.addCleanup(proc.stdout.close)
        self.assertEqual(proc.stdout.readline(), b"ready\n")
        with mock.patch.object(p7, "STOP_GRACE_SECONDS", 0.2):
            self.assertTrue(self._end())
        self.assertEqual(proc.returncode, -signal.SIGKILL)


class Rig(unittest.TestCase):
    """A scratch PC, P7 and Mac."""

    def setUp(self) -> None:
        if not (AGE and AGE_KEYGEN and ZSTD):
            if os.environ.get("MUSTER_REQUIRE_AGE") == "1":
                self.fail("age, age-keygen and zstd are required")
            self.skipTest("age, age-keygen or zstd not found")
        temp = tempfile.TemporaryDirectory(prefix="p7-test-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.pc = self.root / "pc"
        self.exports = self.pc / ".local" / "share" / "muster" / "exports"
        self.exports.mkdir(parents=True)
        (self.root / "volume").mkdir()
        self.dest = self.root / "volume" / "muster"

        key = self.root / "key.txt"
        subprocess.run([AGE_KEYGEN, "-o", str(key)], check=True, capture_output=True)
        lines = key.read_text().splitlines()
        self.secret = next(line for line in lines if line.startswith("AGE-SECRET-KEY-"))
        self.recipient = next(line for line in lines if "public key:" in line).split()[-1]

        # `ssh [options] host request`: as sshd does for the job's key, runs p7-gate in the
        # PC's home with the request in SSH_ORIGINAL_COMMAND, unless the PC is down.
        ssh = script(
            self.root / "ssh",
            f'printf "%s\\n" "$@" > "{self.root}/ssh-args"\n'
            'for last; do :; done\n'
            f'[ -e "{self.root}/pc-down" ] && {{ echo "connect timed out" >&2; exit 255; }}\n'
            f'HOME="{self.pc}" SSH_ORIGINAL_COMMAND="$last" exec "{sys.executable}" -I "{GATE}"',
        )
        key_file = self.root / "ssh-key"
        key_file.touch()
        security = script(self.root / "security", f'cat "{self.root}/keychain"')
        (self.root / "keychain").write_text(self.secret + "\n")
        # restore-test: keeps what it was given, and exits with the code in musterd-exit.
        musterd = script(
            self.root / "musterd",
            f'cp "$3" "{self.root}/restore-test-input"\n'
            f'echo "$MUSTER_SURREAL_BIN" > "{self.root}/restore-test-surreal"\n'
            f'code=$(cat "{self.root}/musterd-exit" 2>/dev/null || echo 0)\n'
            'echo "restore-test says $code"\nexit "$code"',
        )
        self.env = {
            "HOME": str(self.root / "mac"),
            "MUSTER_P7_DIR": str(self.dest),
            "MUSTER_P7_STATE_DIR": str(self.root / "state"),
            "MUSTER_P7_SSH": "me@host-a",
            "MUSTER_P7_SSH_BIN": str(ssh),
            "MUSTER_P7_SSH_KEY": str(key_file),
            "MUSTER_P7_SECURITY_BIN": str(security),
            "MUSTER_MUSTERD_BIN": str(musterd),
            "MUSTER_SURREAL_BIN": "/opt/surreal-under-test",
            "MUSTER_AGE_BIN": AGE,
            "MUSTER_ZSTD_BIN": ZSTD,
        }
        self.cfg = p7.load_config(self.env)
        self.cfg.state_dir.mkdir()

    def encrypt(self, name: str, plaintext: bytes) -> str:
        """Writes `plaintext`, compressed and encrypted, to the PC. Returns its hash."""
        compressed = subprocess.run(
            [ZSTD, "-q", "-c"], input=plaintext, check=True, capture_output=True
        ).stdout
        dest = self.exports / name
        subprocess.run(
            [AGE, "-r", self.recipient, "-o", str(dest)], input=compressed, check=True
        )
        return hashlib.sha256(dest.read_bytes()).hexdigest()

    def hourly(self, stamp: str, plaintext: bytes = b"-- export\n", passed: bool = True) -> str:
        name = f"muster-{stamp}.surql.zst.age"
        digest = self.encrypt(name, plaintext) if passed else None
        manifest = {
            "kind": "surql",
            "time": f"{stamp[:4]}-{stamp[4:6]}-{stamp[6:8]}T{stamp[9:11]}:00:00Z",
            "restore_test": "passed" if passed else "failed",
            "file": name if passed else None,
            "sha256": digest,
            "schema_version": 2,
            "tasks": 1,
            "events": 1,
        }
        (self.exports / f"muster-{stamp}.manifest.json").write_text(json.dumps(manifest))
        return name

    def other(self, stem: str, suffix: str) -> str:
        name = f"{stem}{suffix}"
        digest = self.encrypt(name, stem.encode())
        (self.exports / f"{stem}.manifest.json").write_text(
            json.dumps({"file": name, "sha256": digest})
        )
        return name

    def run_cli(self, *args: str) -> subprocess.CompletedProcess:
        env = dict(os.environ, **self.env)
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), *args],
            env=env,
            capture_output=True,
            text=True,
        )

    def receipt(self) -> dict:
        return p7.load_receipt(self.cfg)

    def pc_receipt(self) -> dict:
        path = self.pc / ".local" / "state" / "musterd" / "p7-receipt.json"
        return json.loads(path.read_text())


class CopyTests(Rig):
    def test_copies_the_newest_passed_export_the_daily_copy_and_every_archive(self) -> None:
        self.hourly("20261208T060000Z")
        newest = self.hourly("20261209T060000Z")
        self.hourly("20261209T070000Z", passed=False)
        self.other("muster-daily-20261208", ".jsonl.zst.age")
        daily = self.other("muster-daily-20261209", ".jsonl.zst.age")
        archives = [
            self.other("archive-2025-10", ".jsonl.zst.age"),
            self.other("archive-2025-11", ".jsonl.zst.age"),
            # An event too large for the archive job, saved by hand
            # (docs/backup-and-recovery.md, "Event retention").
            self.other("archive-event-0b2c9x7k", ".json.age"),
        ]

        done = self.run_cli("copy")

        self.assertEqual(done.returncode, 0, done.stderr)
        files = sorted(p.name for p in self.dest.iterdir() if p.name.endswith(".age"))
        self.assertEqual(files, sorted([newest, daily, *archives]))
        for name in files:
            self.assertEqual((self.dest / name).read_bytes(), (self.exports / name).read_bytes())
        copy = self.receipt()["copy"]
        self.assertEqual(copy["file"], newest)
        self.assertEqual(copy["export_time"], "2026-12-09T06:00:00Z")
        self.assertEqual(copy["sha256"], p7.sha256_file(self.dest / newest))
        self.assertEqual(self.pc_receipt(), self.receipt())
        mode = (self.pc / ".local" / "state" / "musterd" / "p7-receipt.json").stat().st_mode
        self.assertEqual(stat.S_IMODE(mode), 0o600)

    def test_a_hash_that_does_not_match_keeps_nothing_and_writes_no_receipt(self) -> None:
        name = self.hourly("20261209T060000Z")
        (self.exports / name).write_bytes(b"damaged")
        archive = self.other("archive-2025-11", ".jsonl.zst.age")

        done = self.run_cli("copy")

        self.assertEqual(done.returncode, 1)
        self.assertIn("not kept", done.stderr)
        self.assertFalse((self.dest / name).exists())
        self.assertFalse((self.dest / "muster-20261209T060000Z.manifest.json").exists())
        self.assertEqual(list(self.dest.glob(".*.partial")), [])
        self.assertTrue((self.dest / archive).exists(), "one bad file doesn't stop the others")
        self.assertNotIn("copy", self.receipt())

    def test_a_damaged_manifest_fails_the_copy_but_not_the_other_files(self) -> None:
        name = self.hourly("20261209T060000Z")
        (self.exports / "archive-2025-11.manifest.json").write_text("{half")

        done = self.run_cli("copy")

        self.assertEqual(done.returncode, 1)
        self.assertIn("isn't valid JSON", done.stderr)
        self.assertTrue((self.dest / name).exists())
        self.assertNotIn("copy", self.receipt())

    def test_a_damaged_copy_on_the_p7_is_fetched_again(self) -> None:
        name = self.hourly("20261209T060000Z")
        self.assertEqual(self.run_cli("copy").returncode, 0)
        (self.dest / name).write_bytes(b"bit rot")

        self.assertEqual(self.run_cli("copy").returncode, 0)

        self.assertEqual((self.dest / name).read_bytes(), (self.exports / name).read_bytes())

    def test_a_manifest_naming_another_path_is_refused(self) -> None:
        self.hourly("20261209T060000Z")
        manifest = self.exports / "muster-20261209T060000Z.manifest.json"
        data = json.loads(manifest.read_text())
        data["file"] = "../../.ssh/authorized_keys"
        manifest.write_text(json.dumps(data))

        done = self.run_cli("copy")

        self.assertEqual(done.returncode, 1)
        self.assertIn("unexpected file", done.stderr)

    def test_signs_in_with_its_own_key_and_no_other(self) -> None:
        self.hourly("20261209T060000Z")

        self.assertEqual(self.run_cli("copy").returncode, 0)

        args = (self.root / "ssh-args").read_text().splitlines()
        self.assertEqual(args[args.index("-i") + 1], self.env["MUSTER_P7_SSH_KEY"])
        for option in ("IdentitiesOnly=yes", "IdentityAgent=none", "ControlPath=none"):
            self.assertIn(option, args)

    def test_without_its_key_it_does_not_try_ssh(self) -> None:
        self.hourly("20261209T060000Z")
        Path(self.env["MUSTER_P7_SSH_KEY"]).unlink()

        done = self.run_cli("copy")

        self.assertEqual(done.returncode, 1)
        self.assertIn("SSH key isn't at", done.stderr)
        self.assertFalse((self.root / "ssh-args").exists())

    def test_no_passed_export_is_a_failure(self) -> None:
        self.hourly("20261209T060000Z", passed=False)

        done = self.run_cli("copy")

        self.assertEqual(done.returncode, 1)
        self.assertIn("no hourly export that passed", done.stderr)


class RunTests(Rig):
    def test_copies_once_a_day_and_drills_once_a_week(self) -> None:
        self.hourly("20261209T060000Z", b"first")
        first = at("2026-12-09T09:00:00")
        self.assertEqual(self.run_cli("run", "--now", first.isoformat()).returncode, 0)
        self.assertEqual(self.receipt()["drill"]["result"], "passed")

        # Later the same day, and before the next 03:00: nothing, and nothing logged.
        self.hourly("20261209T100000Z", b"second")
        for later in ("2026-12-09T10:00:00", "2026-12-10T02:59:00"):
            done = self.run_cli("run", "--now", at(later).isoformat())
            self.assertEqual((done.returncode, done.stderr), (0, ""))
        self.assertIn("060000Z", self.receipt()["copy"]["file"])

        done = self.run_cli("run", "--now", at("2026-12-10T03:00:00").isoformat())
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("100000Z", self.receipt()["copy"]["file"])
        self.assertEqual(self.receipt()["drill"]["time"], p7.format_time(first))

        self.assertFalse(p7.drill_due(self.cfg, at("2026-12-15T23:00:00")))
        self.assertTrue(p7.drill_due(self.cfg, at("2026-12-16T03:00:00")))

    def test_an_unplugged_p7_is_not_a_failure_and_nothing_is_created(self) -> None:
        self.hourly("20261209T060000Z")
        self.env["MUSTER_P7_DIR"] = "/Volumes/muster-test-not-mounted/backups/muster"

        done = self.run_cli("run")

        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("isn't mounted", done.stderr)
        self.assertFalse(Path("/Volumes/muster-test-not-mounted").exists())
        self.assertEqual(self.receipt(), {})
        for command in ("copy", "drill"):
            self.assertEqual(self.run_cli(command).returncode, 1)

    def test_an_unreachable_pc_is_retried_and_does_not_stop_the_drill(self) -> None:
        self.hourly("20261209T060000Z")
        self.assertEqual(self.run_cli("copy", "--now", "2026-12-01T12:00:00Z").returncode, 0)
        (self.root / "pc-down").touch()

        done = self.run_cli("run", "--now", "2026-12-09T12:00:00Z")

        self.assertEqual(done.returncode, 1)
        self.assertIn("can't reach the PC", done.stderr)
        self.assertEqual(self.receipt()["drill"]["result"], "passed")
        self.assertEqual(self.receipt()["copy"]["time"], "2026-12-01T12:00:00Z")
        self.assertNotIn("drill", self.pc_receipt())

        (self.root / "pc-down").unlink()
        done = self.run_cli("run", "--now", "2026-12-09T13:00:00Z")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(self.pc_receipt(), self.receipt())
        self.assertEqual(self.receipt()["copy"]["time"], "2026-12-09T13:00:00Z")

    def test_an_unsent_receipt_is_sent_by_a_run_with_nothing_due(self) -> None:
        self.hourly("20261209T060000Z")
        self.assertEqual(self.run_cli("run", "--now", "2026-12-09T12:00:00Z").returncode, 0)
        sent = self.pc / ".local" / "state" / "musterd" / "p7-receipt.json"
        sent.unlink()
        p7.sent_marker(self.cfg).unlink()

        self.assertEqual(self.run_cli("run", "--now", "2026-12-09T13:00:00Z").returncode, 0)

        self.assertEqual(self.pc_receipt(), self.receipt())

    def test_a_second_run_at_the_same_time_leaves_it_to_the_first(self) -> None:
        with p7.only_one(self.cfg) as alone:
            self.assertTrue(alone)
            done = self.run_cli("run")
        self.assertEqual(done.returncode, 0)
        self.assertIn("another p7-backup is running", done.stderr)


class DrillTests(Rig):
    def setUp(self) -> None:
        super().setUp()
        self.name = self.hourly("20261209T060000Z", b"-- the plaintext export\n")
        self.assertEqual(self.run_cli("copy", "--now", "2026-12-09T07:00:00Z").returncode, 0)

    def drill(self, now: str, exit_code: int) -> subprocess.CompletedProcess:
        (self.root / "musterd-exit").write_text(str(exit_code))
        return self.run_cli("drill", "--now", now)

    def test_decrypts_the_newest_copy_runs_restore_test_and_deletes_the_plaintext(self) -> None:
        done = self.drill("2026-12-09T08:00:00Z", 0)

        self.assertEqual(done.returncode, 0, done.stderr)
        given = (self.root / "restore-test-input").read_bytes()
        self.assertEqual(given, b"-- the plaintext export\n")
        surreal = (self.root / "restore-test-surreal").read_text().strip()
        self.assertEqual(surreal, "/opt/surreal-under-test")
        self.assertFalse((self.cfg.state_dir / "drill-work").exists())
        self.assertEqual(
            self.receipt()["drill"],
            {
                "time": "2026-12-09T08:00:00Z",
                "passed_time": "2026-12-09T08:00:00Z",
                "result": "passed",
                "file": self.name,
            },
        )
        self.assertEqual(self.pc_receipt(), self.receipt())
        self.assertIn("copy", self.pc_receipt())
        self.assertNotIn(self.secret, done.stderr + done.stdout)

    def test_a_skip_and_a_failure_leave_the_last_pass_where_it_was(self) -> None:
        self.assertEqual(self.drill("2026-12-01T08:00:00Z", 0).returncode, 0)
        for now, code, result, status in (
            ("2026-12-09T08:00:00Z", 7, "not_verified", 7),
            ("2026-12-10T08:00:00Z", 9, "failed", 1),
        ):
            done = self.drill(now, code)
            self.assertEqual(done.returncode, status, done.stderr)
            entry = self.pc_receipt()["drill"]
            self.assertEqual((entry["result"], entry["time"]), (result, now))
            self.assertEqual(entry["passed_time"], "2026-12-01T08:00:00Z")
            self.assertIn(f"restore-test says {code}", entry["detail"])
            self.assertFalse((self.cfg.state_dir / "drill-work").exists())

    def test_a_skip_is_not_a_failure_of_the_run_and_is_tried_once_a_day(self) -> None:
        (self.root / "musterd-exit").write_text("7")
        done = self.run_cli("run", "--now", at("2026-12-09T09:00:00").isoformat())

        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("not verified", done.stderr)
        self.assertNotIn("passed_time", self.receipt()["drill"])
        self.assertFalse(p7.drill_due(self.cfg, at("2026-12-09T23:00:00")))
        self.assertTrue(p7.drill_due(self.cfg, at("2026-12-10T03:00:00")))

    def test_a_damaged_copy_fails_the_drill_before_the_key_is_read(self) -> None:
        (self.dest / self.name).write_bytes(b"bit rot")
        (self.root / "keychain").unlink()

        done = self.drill("2026-12-09T08:00:00Z", 0)

        self.assertEqual(done.returncode, 1)
        self.assertIn("on the P7 has SHA-256", self.receipt()["drill"]["detail"])
        self.assertFalse((self.root / "restore-test-input").exists())

    def test_the_wrong_key_fails_the_drill(self) -> None:
        other = self.root / "other.txt"
        subprocess.run([AGE_KEYGEN, "-o", str(other)], check=True, capture_output=True)
        (self.root / "keychain").write_text(other.read_text().splitlines()[-1] + "\n")

        done = self.drill("2026-12-09T08:00:00Z", 0)

        self.assertEqual(done.returncode, 1)
        self.assertEqual(self.receipt()["drill"]["result"], "failed")
        self.assertIn("decrypting failed", self.receipt()["drill"]["detail"])
        self.assertNotIn("AGE-SECRET-KEY-1", done.stderr)

    def test_a_stopped_drill_leaves_no_plaintext_and_no_result(self) -> None:
        """Each signal, during restore-test and during the decompression, sent to the script
        alone and to its process group, as a terminal sends Ctrl-C, Ctrl-\\ and its hangup."""
        before = self.receipt()
        work = self.cfg.state_dir / "drill-work"
        running = self.root / "running.pid"
        stuck = script(
            self.root / "stuck",
            f'[ "$1" = -d ] && echo plaintext > "$5"\necho $$ > "{running}"\nexec sleep 300',
        )
        env = dict(os.environ, **self.env)
        for step in ("MUSTER_MUSTERD_BIN", "MUSTER_ZSTD_BIN"):
            for signum in p7.STOP_SIGNALS:
                # On a Mac a process that SIGQUIT ends raises a crash dialog.
                if signum == signal.SIGQUIT and sys.platform != "linux":
                    continue
                for send in (os.kill, os.killpg):
                    with self.subTest(step=step, signal=signum.name, by=send.__name__):
                        running.unlink(missing_ok=True)
                        proc = subprocess.Popen(
                            # A shell's background job, say, starts with some of them ignored.
                            [sys.executable, "-I", "-c", RUN_WITH_DEFAULT_SIGNALS]
                            + [sys.executable, "-I", str(SCRIPT), "drill"],
                            env={**env, step: str(stuck)},
                            stderr=subprocess.PIPE,
                            text=True,
                            start_new_session=True,
                        )
                        self.addCleanup(proc.communicate)
                        self.addCleanup(proc.kill)
                        child = once_written(running)
                        self.assertTrue((work / "export.surql").is_file())
                        send(proc.pid, signum)
                        _, stderr = proc.communicate(timeout=60)
                        self.assertFalse(work.exists(), "plaintext left behind")
                        self.assertEqual(proc.returncode, 128 + signum, stderr)
                        self.assertIn(f"stopped by {signum.name}", stderr)
                        self.assertNotIn("Traceback", stderr)
                        with self.assertRaises(ProcessLookupError):
                            os.kill(child, 0)
                        # So the next run tries again.
                        self.assertEqual(self.receipt(), before)

    def test_a_drill_whose_log_cant_be_written_keeps_its_status(self) -> None:
        """Its terminal has closed, or the pipe's reader has left: the drill that passes, and
        the one that SIGHUP then stops."""
        running = self.root / "running.pid"
        stuck = script(self.root / "stuck", f'echo $$ > "{running}"\nexec sleep 300')
        env = dict(os.environ, **self.env)
        for step, status in ((None, 0), ("MUSTER_MUSTERD_BIN", 128 + signal.SIGHUP)):
            read, gone = os.pipe()
            os.close(read)
            with self.subTest(step=step):
                proc = subprocess.Popen(
                    [sys.executable, "-I", "-c", RUN_WITH_DEFAULT_SIGNALS]
                    + [sys.executable, "-I", str(SCRIPT), "drill"],
                    env={**env, step: str(stuck)} if step else env,
                    stderr=gone,
                )
                os.close(gone)
                self.addCleanup(proc.wait)
                self.addCleanup(proc.kill)
                if step:
                    once_written(running)
                    proc.send_signal(signal.SIGHUP)
                self.assertEqual(proc.wait(timeout=60), status)
                self.assertFalse((self.cfg.state_dir / "drill-work").exists())

    def test_a_drill_started_with_stderr_closed_keeps_its_status(self) -> None:
        """`2>&-`, with stdout's reader gone: `sys.stderr` is None, which `print` takes for stdout."""
        read, gone = os.pipe()
        os.close(read)
        self.addCleanup(os.close, gone)
        proc = subprocess.run(
            ["/bin/sh", "-c", 'exec "$@" 2>&-', "sh", sys.executable, "-I", str(SCRIPT), "drill"],
            env=dict(os.environ, **self.env),
            stdout=gone,
            timeout=60,
            check=False,
        )
        self.assertEqual(proc.returncode, 0)

    def test_an_uncaught_error_exits_1_though_stderr_is_gone(self) -> None:
        argv = [sys.executable, "-I", "-c", RAISES_AT_THE_LOCK, str(SCRIPT), "drill"]
        env = dict(os.environ, **self.env)
        done = subprocess.run(argv, env=env, capture_output=True, text=True, timeout=60)
        self.assertEqual(done.returncode, 1, done.stderr)
        self.assertIn("Traceback", done.stderr)
        self.assertIn("RuntimeError: nothing catches this", done.stderr)
        read, gone = os.pipe()
        os.close(read)
        self.addCleanup(os.close, gone)
        self.assertEqual(subprocess.run(argv, env=env, stderr=gone, timeout=60).returncode, 1)

    @unittest.skipUnless(sys.platform == "linux", "a Mac's crash dialog for SIGQUIT")
    def test_a_drill_that_ignores_sigquit_passes_and_its_command_cant_dump_core(self) -> None:
        seen = self.root / "seen"
        python = f'exec "{sys.executable}" -I "{self.root}/takes-sigquit"'
        (self.root / "takes-sigquit").write_text(TAKES_SIGQUIT)
        musterd = script(
            self.root / "slow-musterd",
            f'{python} "{seen}" "{self.env["MUSTER_MUSTERD_BIN"]}" "$@"',
        )
        proc = start_ignoring_sigquit(
            [sys.executable, "-I", str(SCRIPT), "drill"],
            {**os.environ, **self.env, "MUSTER_MUSTERD_BIN": str(musterd)},
        )
        try:
            # The limit that stops a dump to a pipe as well as to a file.
            self.assertEqual(quit_the_group_at(proc, seen), "1")
            _, stderr = proc.communicate(timeout=60)
        finally:
            end_run(proc, seen)
        self.assertEqual(proc.returncode, 0, stderr)
        self.assertEqual(self.receipt()["drill"]["result"], "passed")

    @unittest.skipUnless(sys.platform == "linux", "reads /proc")
    def test_the_sigquit_stand_in_gives_up_by_itself(self) -> None:
        """Without argv[1].go: its parent is gone, its directory is, or its time is up."""
        for way in ("parent", "directory", "time"):
            with self.subTest(way=way), tempfile.TemporaryDirectory() as tmp:
                seen = Path(tmp) / "run" / "seen"
                seen.parent.mkdir()
                (Path(tmp) / "takes-sigquit").write_text(TAKES_SIGQUIT)
                argv = [sys.executable, "-I", f"{tmp}/takes-sigquit", str(seen), "/bin/false"]
                if way == "parent":
                    argv = [sys.executable, "-I", "-c", PARENT, *argv]
                env = dict(os.environ)
                if way == "time":
                    env["STAND_IN_SECONDS"] = "0.5"
                proc = subprocess.Popen(argv, env=env)
                self.addCleanup(proc.wait)
                self.addCleanup(proc.kill)
                pid = stand_in_pid(seen)
                if way == "parent":
                    proc.kill()
                    proc.wait()
                elif way == "directory":
                    shutil.rmtree(seen.parent)
                wait_for_stand_in_to_end(pid, seen)
                if way != "parent":
                    self.assertEqual(proc.wait(timeout=30), 4)

    @unittest.skipUnless(sys.platform == "linux", "reads /proc")
    def test_a_failed_or_interrupted_sigquit_test_leaves_no_stand_in(self) -> None:
        for failure in (AssertionError, KeyboardInterrupt):
            stand_ins = []

            def fail(proc: subprocess.Popen, seen: Path) -> str:
                pid = stand_in_pid(seen)
                stand_ins.append((pid, seen))
                # Stopped, it can't give up by itself: only the test's clean-up ends it.
                os.kill(pid, signal.SIGSTOP)
                raise failure("as the test goes on")

            test = DrillTests(
                "test_a_drill_that_ignores_sigquit_passes_and_its_command_cant_dump_core"
            )
            result = unittest.TestResult()
            with self.subTest(failure=failure.__name__):
                with mock.patch.object(sys.modules[__name__], "quit_the_group_at", fail):
                    if failure is KeyboardInterrupt:
                        with self.assertRaises(KeyboardInterrupt):
                            test.run(result)
                    else:
                        test.run(result)
                        self.assertEqual(len(result.failures), 1, result.errors)
                # An interrupted test never got to its own.
                test.doCleanups()
                [(pid, seen)] = stand_ins
                left = runs_stand_in(pid, seen)
                if left:
                    os.kill(pid, signal.SIGKILL)
                self.assertFalse(left, "the stand-in outlived the test")

    def test_a_failed_drill_fails_though_sigchld_was_inherited_as_ignored(self) -> None:
        """The kernel then reaps every child itself, and `subprocess` takes that for exit 0."""
        (self.root / "musterd-exit").write_text("9")
        previous = signal.signal(signal.SIGCHLD, signal.SIG_IGN)
        try:
            proc = subprocess.Popen(
                [sys.executable, "-I", str(SCRIPT), "drill"],
                env={**os.environ, **self.env},
                stderr=subprocess.PIPE,
                text=True,
            )
        finally:
            signal.signal(signal.SIGCHLD, previous)
        _, stderr = proc.communicate(timeout=60)
        self.assertEqual(proc.returncode, 1, stderr)
        self.assertEqual(self.receipt()["drill"]["result"], "failed")

    def test_a_missing_keychain_item_fails_the_drill(self) -> None:
        (self.root / "keychain").unlink()

        done = self.drill("2026-12-09T08:00:00Z", 0)

        self.assertEqual(done.returncode, 1)
        self.assertIn("can't read the keychain item", self.receipt()["drill"]["detail"])


class StoppedSshTests(Rig):
    def test_a_stop_as_an_ssh_starts_ends_it_with_the_run(self) -> None:
        """The receipt's `ssh`, in each command that sends one, and the copy's first."""
        self.hourly("20261209T060000Z")
        self.assertEqual(self.run_cli("copy", "--now", "2026-12-09T07:00:00Z").returncode, 0)
        cases = (("copy", "list"), ("copy", "put-receipt"), ("run", "put-receipt"))
        cases += (("drill", "put-receipt"),)
        started = self.root / "ssh.pid"
        day = 10
        for command, request in cases:
            # An `ssh` that never ends at that request.
            stuck = script(
                self.root / "stuck-ssh",
                'for last; do :; done\n'
                f'[ "$last" = {request} ] && exec sleep 3583\n'
                f'exec "{self.env["MUSTER_P7_SSH_BIN"]}" "$@"',
            )
            for signum in p7.STOP_SIGNALS:
                # On a Mac a process that SIGQUIT ends raises a crash dialog.
                if signum == signal.SIGQUIT and sys.platform != "linux":
                    continue
                with self.subTest(command=command, request=request, signal=signum.name):
                    started.unlink(missing_ok=True)
                    # A day later each time, so `run` has a copy and a drill due.
                    day += 1
                    done = subprocess.run(
                        [sys.executable, "-I", "-c", SIGNAL_AS_SSH_STARTS, str(SCRIPT)]
                        + [str(int(signum)), request, str(started)]
                        + [command, "--now", f"2026-12-{day}T12:00:00Z"],
                        env={**os.environ, **self.env, "MUSTER_P7_SSH_BIN": str(stuck)},
                        capture_output=True,
                        text=True,
                        timeout=60,
                    )
                    pid = once_written(started)
                    left = subprocess.run(
                        ["ps", "-o", "command=", "-p", str(pid)], capture_output=True, text=True
                    ).stdout
                    if "sleep 3583" in left or str(stuck) in left:
                        os.kill(pid, signal.SIGKILL)
                        self.fail(f"the ssh outlived the run: {done.stderr}")
                    self.assertEqual(done.returncode, 128 + signum, done.stderr)
                    self.assertIn(f"stopped by {signum.name}", done.stderr)
                    self.assertNotIn("Traceback", done.stderr)
                    self.assertFalse((self.cfg.state_dir / "drill-work").exists())


class GateTests(unittest.TestCase):
    """p7-gate as sshd runs it: whatever the client asked for is in SSH_ORIGINAL_COMMAND."""

    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory(prefix="p7-gate-")
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.exports = self.home / ".local" / "share" / "muster" / "exports"
        self.exports.mkdir(parents=True)
        self.receipt = self.home / ".local" / "state" / "musterd" / "p7-receipt.json"

    def gate(self, request: str | None, *args: str, stdin: bytes = b""):
        env = {"HOME": str(self.home), "PATH": os.environ.get("PATH", "")}
        if request is not None:
            env["SSH_ORIGINAL_COMMAND"] = request
        return subprocess.run(
            [sys.executable, "-I", str(GATE), *args],
            env=env,
            cwd=self.home,
            input=stdin,
            capture_output=True,
        )

    def tree(self) -> dict[str, bytes]:
        return {
            str(p.relative_to(self.home)): p.read_bytes()
            for p in self.home.rglob("*")
            if p.is_file() and not p.is_symlink()
        }

    BACKUPS = [
        "archive-20261201T020000Z.jsonl.zst.age",
        "archive-20261201T020000Z.manifest.json",
        "muster-20261209T060000Z.manifest.json",
        "muster-20261209T060000Z.surql.zst.age",
        "muster-daily-20261209.jsonl.zst.age",
        "muster-daily-20261209.manifest.json",
    ]
    # The export directory's other files. The pre-migrate exports are plaintext.
    OTHERS = [
        "pre-migrate-20261210T025635.855Z.surql",
        "muster-20261209T060000Z.surql",
        "archive-20261201T020000Z.jsonl",
        ".muster-20261209T060000Z.surql.zst.age.partial",
        ".archive-pending.json",
        ".backup.lock",
        "compaction.json",
    ]

    def fill(self) -> None:
        for name in self.BACKUPS + self.OTHERS:
            (self.exports / name).write_text(f"contents of {name}")

    def test_lists_and_sends_only_encrypted_backups_and_their_manifests(self) -> None:
        self.fill()

        listed = self.gate("list")

        self.assertEqual(listed.returncode, 0, listed.stderr)
        self.assertEqual(listed.stdout.decode().split(), self.BACKUPS)
        for name in self.BACKUPS:
            got = self.gate(f"get {name}")
            self.assertEqual((got.returncode, got.stdout), (0, f"contents of {name}".encode()))
        for name in self.OTHERS:
            got = self.gate(f"get {name}")
            self.assertEqual((got.returncode, got.stdout), (126, b""), name)

    def test_an_argument_names_another_export_directory(self) -> None:
        other = self.home / "elsewhere"
        other.mkdir()
        (other / "muster-daily-20261209.manifest.json").write_text("{}")

        listed = self.gate("list", str(other))

        self.assertEqual(listed.stdout.decode().split(), ["muster-daily-20261209.manifest.json"])

    def test_refuses_a_shell_a_write_a_delete_and_every_other_path(self) -> None:
        self.fill()
        secret = self.home / ".ssh" / "id_ed25519"
        secret.parent.mkdir()
        secret.write_text("a private key")
        before = self.tree()
        name = "muster-20261209T060000Z.surql.zst.age"
        for request in (
            None,  # a login with no command: a shell
            "",
            "sh",
            "bash -i",
            "ls -1 -- .local/share/muster/exports",
            f"cat -- .local/share/muster/exports/{name}",
            f"rm -f -- .local/share/muster/exports/{name}",
            "cat > .ssh/authorized_keys",
            "rsync --server --sender -logDtpr . .local/share/muster/exports/",
            "scp -t .ssh/authorized_keys",
            "/usr/lib/openssh/sftp-server",
            "list; rm -f canary",
            "list .ssh",
            f"get {name}; rm -f canary",
            f"get {name} .ssh/id_ed25519",
            "get .ssh/id_ed25519",
            "get ../../../../.ssh/id_ed25519",
            f"get {secret}",
            "get archive-x/../../../../../.ssh/id_ed25519.age",
            f"get {name}\nrm -f canary",
            "put-receipt .ssh/authorized_keys",
        ):
            done = self.gate(request, stdin=b'{"copy": {}}')
            self.assertEqual((done.returncode, done.stdout), (126, b""), request)
            self.assertIn(b"p7-gate: refused", done.stderr)
        self.assertEqual(self.tree(), before)

    def test_does_not_follow_a_link_with_a_backups_name(self) -> None:
        secret = self.home / "secret"
        secret.write_text("a private key")
        (self.exports / "archive-link.age").symlink_to(secret)
        os.mkfifo(self.exports / "archive-fifo.age")

        for name in ("archive-link.age", "archive-fifo.age"):
            done = self.gate(f"get {name}")
            self.assertNotEqual(done.returncode, 0, name)
            self.assertEqual(done.stdout, b"", name)

    def test_writes_the_receipt_and_nothing_but_a_whole_one(self) -> None:
        first = b'{"copy": {"time": "2026-12-09T07:00:00Z"}}\n'
        done = self.gate("put-receipt", stdin=first)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(self.receipt.read_bytes(), first)
        self.assertEqual(stat.S_IMODE(self.receipt.stat().st_mode), 0o600)

        too_big = json.dumps({"detail": "x" * (64 * 1024)}).encode()
        for refused in (b"", first[:20], b"[1]", b"\xff", too_big):
            done = self.gate("put-receipt", stdin=refused)
            self.assertEqual(done.returncode, 126, refused[:20])
            self.assertEqual(self.receipt.read_bytes(), first)
        self.assertEqual(list(self.receipt.parent.iterdir()), [self.receipt])


class PruneTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory(prefix="p7-prune-")
        self.addCleanup(temp.cleanup)
        self.dir = Path(temp.name)

    def pair(self, day: datetime, hour: int = 3) -> str:
        stem = f"muster-{day:%Y%m%d}T{hour:02}0000Z"
        (self.dir / f"{stem}.surql.zst.age").touch()
        (self.dir / f"{stem}.manifest.json").touch()
        return f"{stem}.surql.zst.age"

    def left(self) -> set[str]:
        return {p.name for p in self.dir.iterdir() if p.name.endswith(".surql.zst.age")}

    def test_keeps_90_days_and_the_newest_of_each_of_12_months(self) -> None:
        now = datetime(2026, 12, 9, 12, tzinfo=timezone.utc)
        every_day = {n: self.pair(now - timedelta(days=n)) for n in range(500)}

        p7.prune_p7(self.dir, now)

        expected = {every_day[n] for n in range(90)}
        # The last day of each month from January to September 2026 (and the months the 90
        # days already cover); December 2025 is the 13th month, so it goes.
        for month in range(1, 13):
            days = [
                n
                for n in range(500)
                if (now - timedelta(days=n)).year == 2026
                and (now - timedelta(days=n)).month == month
            ]
            expected.add(every_day[min(days)])
        self.assertEqual(self.left(), expected)
        self.assertIn(every_day[89], self.left())
        self.assertNotIn(every_day[90], self.left())

    def test_keeps_the_newest_of_a_day_and_always_the_newest_of_all(self) -> None:
        now = datetime(2026, 12, 9, 12, tzinfo=timezone.utc)
        self.pair(now, 3)
        late = self.pair(now, 9)

        p7.prune_p7(self.dir, now)
        self.assertEqual(self.left(), {late})

        p7.prune_p7(self.dir, now + timedelta(days=2000))
        self.assertEqual(self.left(), {late})

    def test_leaves_archives_lone_files_links_and_strangers(self) -> None:
        now = datetime(2029, 1, 1, tzinfo=timezone.utc)
        self.pair(datetime(2028, 12, 31))
        kept = [
            "archive-2025-11.jsonl.zst.age",
            "archive-2025-11.manifest.json",
            "muster-20200101T000000Z.surql.zst.age",  # no manifest
            "muster-20200101T000000Z.surql",
            "notes.txt",
        ]
        for name in kept:
            (self.dir / name).touch()
        (self.dir / "muster-20200202T000000Z.surql.zst.age").symlink_to(self.dir / "notes.txt")
        (self.dir / "muster-20200202T000000Z.manifest.json").touch()
        (self.dir / "muster-daily-20200101.jsonl.zst.age").touch()
        (self.dir / "muster-daily-20200101.manifest.json").touch()
        (self.dir / "muster-daily-20281231.jsonl.zst.age").touch()
        (self.dir / "muster-daily-20281231.manifest.json").touch()

        removed = p7.prune_p7(self.dir, now)

        self.assertEqual(
            removed,
            ["muster-daily-20200101.jsonl.zst.age", "muster-daily-20200101.manifest.json"],
        )
        for name in kept + ["muster-20200202T000000Z.surql.zst.age"]:
            self.assertTrue(os.path.lexists(self.dir / name), name)


class SshHostTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.env = {"HOME": tmp.name}
        self.file = Path(tmp.name) / ".config" / "muster" / "p7-ssh"
        self.file.parent.mkdir(parents=True)

    def test_the_file_names_the_pc_when_the_environment_does_not(self) -> None:
        self.file.write_text("me@host-a\n")
        self.assertEqual(p7.load_config(self.env).ssh_host, "me@host-a")
        self.env["MUSTER_P7_SSH"] = " "
        self.assertEqual(p7.load_config(self.env).ssh_host, "me@host-a")
        self.env["MUSTER_P7_SSH"] = "me@host-b"
        self.assertEqual(p7.load_config(self.env).ssh_host, "me@host-b")

    def test_with_neither_it_says_where_to_write_the_name(self) -> None:
        for make in (lambda: None, lambda: self.file.write_text("\n")):
            make()
            with self.assertRaises(p7.P7Error) as caught:
                p7.load_config(self.env)
            self.assertIn(str(self.file), str(caught.exception))
            self.assertIn("MUSTER_P7_SSH", str(caught.exception))

    def test_a_file_that_is_not_one_name_is_refused(self) -> None:
        for text in ("me@host-a me@host-b", "me@host-a\n# the PC\n", "-oProxyCommand=x"):
            with self.subTest(text=text):
                self.file.write_text(text)
                with self.assertRaises(p7.P7Error):
                    p7.load_config(self.env)
        self.file.write_bytes(b"\xff\xfe")
        with self.assertRaises(p7.P7Error):
            p7.load_config(self.env)


class PlistTests(unittest.TestCase):
    def test_runs_at_3_and_every_hour(self) -> None:
        plist = plistlib.loads(PLIST.read_bytes())
        self.assertEqual(plist["Label"], "com.alancruz.muster-backup")
        self.assertEqual(plist["StartCalendarInterval"], {"Hour": p7.COPY_HOUR, "Minute": 0})
        self.assertEqual(plist["StartInterval"], 3600)
        self.assertEqual(
            plist["ProgramArguments"],
            ["__HOME__/.local/libexec/muster/Muster Backup.app/Contents/MacOS/muster-p7-backup"],
        )
        self.assertNotIn("KeepAlive", plist)

    def test_a_stop_leaves_time_to_delete_the_plaintext(self) -> None:
        plist = plistlib.loads(PLIST.read_bytes())
        # The command's grace, and as much again and more for the rest.
        self.assertGreaterEqual(plist["ExitTimeOut"], 4 * p7.STOP_GRACE_SECONDS)

    @unittest.skipUnless(shutil.which("plutil"), "plutil is macOS's")
    def test_plutil_accepts_it(self) -> None:
        subprocess.run(["plutil", "-lint", str(PLIST)], check=True, capture_output=True)


@unittest.skipUnless(shutil.which("cc") and os.path.exists("/usr/bin/python3"), "needs cc")
class LauncherTests(unittest.TestCase):
    def test_runs_its_script_with_its_argument_and_returns_its_status(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            stub = Path(temp) / "stub"
            stub.write_text("import sys\nprint(sys.flags.isolated, sys.argv[1:])\nsys.exit(7)\n")
            binary = Path(temp) / "launcher"
            subprocess.run(
                [
                    "cc",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    '-DLAUNCHER_NAME="test"',
                    '-DLAUNCHER_INTERPRETER="/usr/bin/python3"',
                    '-DLAUNCHER_OPTION="-I"',
                    f'-DLAUNCHER_SCRIPT="{stub}"',
                    '-DLAUNCHER_ARGUMENT="run"',
                    "-o",
                    str(binary),
                    str(LAUNCHER),
                ],
                check=True,
            )
            # Its own arguments reach nothing.
            done = subprocess.run([str(binary), "drill"], capture_output=True, text=True)
        self.assertEqual((done.returncode, done.stdout), (7, "1 ['run']\n"), done.stderr)

    def test_the_build_runs_the_installed_script_as_p7_backup_run(self) -> None:
        # build-launcher.sh's own defines, with a stub in the script's place: the app must run
        # `/usr/bin/python3 -I ~/.local/libexec/muster/p7-backup run` and nothing else.
        build = (HERE / "build-launcher.sh").read_text(encoding="utf-8")
        flags = dict(re.findall(r"'-D(LAUNCHER_\w+)=(.*?)'", build))
        self.assertEqual(flags.get("LAUNCHER_SCRIPT"), '".local/libexec/muster/p7-backup"')
        with tempfile.TemporaryDirectory() as temp:
            stub = Path(temp) / "stub"
            stub.write_text("import sys\nprint(sys.flags.isolated, sys.argv[1:])\nsys.exit(7)\n")
            flags["LAUNCHER_SCRIPT"] = f'"{stub}"'
            binary = Path(temp) / "launcher"
            subprocess.run(
                ["cc", "-Wall", "-Wextra", "-Werror"]
                + [f"-D{name}={value}" for name, value in flags.items()]
                + ["-o", str(binary), str(LAUNCHER)],
                check=True,
            )
            done = subprocess.run([str(binary), "copy"], capture_output=True, text=True)
        self.assertEqual(flags["LAUNCHER_INTERPRETER"], '"/usr/bin/python3"')
        self.assertEqual((done.returncode, done.stdout), (7, "1 ['run']\n"), done.stderr)

    @unittest.skipUnless(shutil.which("codesign"), "codesign is macOS's")
    def test_the_build_makes_what_the_plist_starts(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            subprocess.run(
                ["bash", str(HERE / "build-launcher.sh"), temp],
                env=dict(os.environ, MUSTER_SIGN_IDENTITY="-"),
                check=True,
                capture_output=True,
            )
            plist = plistlib.loads(PLIST.read_bytes())
            program = plist["ProgramArguments"][0].replace("__HOME__/.local/libexec/muster", temp)
            self.assertTrue(os.access(program, os.X_OK), program)
            info = plistlib.loads((Path(program).parents[1] / "Info.plist").read_bytes())
        self.assertEqual(info["CFBundleIdentifier"], plist["AssociatedBundleIdentifiers"])
        self.assertEqual(info["CFBundleExecutable"], Path(program).name)


if __name__ == "__main__":
    unittest.main()
