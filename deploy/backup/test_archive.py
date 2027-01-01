#!/usr/bin/env python3
"""Tests for deploy/backup/archive-events and deploy/systemd/muster-archive.* (roadmap B3)."""

from __future__ import annotations

import contextlib
from collections.abc import Iterator
from datetime import datetime, timezone
import fcntl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import json
import os
from pathlib import Path
import random
import resource
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock
import urllib.request

BACKUP_DIR = Path(__file__).resolve().parent
REPO_ROOT = BACKUP_DIR.parent.parent
SCRIPT_PATH = BACKUP_DIR / "archive-events"
SERVICE_UNIT = REPO_ROOT / "deploy" / "systemd" / "muster-archive.service"
TIMER_UNIT = REPO_ROOT / "deploy" / "systemd" / "muster-archive.timer"


def load_archive_module():
    loader = SourceFileLoader("muster_archive_events", str(SCRIPT_PATH))
    spec = spec_from_loader(loader.name, loader)
    assert spec is not None
    mod = module_from_spec(spec)
    sys.modules[loader.name] = mod
    loader.exec_module(mod)
    return mod


ma = load_archive_module()

FAKE_RECIPIENT = "age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p"


@contextlib.contextmanager
def gone_reader() -> Iterator[int]:
    """A pipe nobody reads any more: a write to it fails, as one to a closed terminal does."""
    read, write = os.pipe()
    os.close(read)
    try:
        yield write
    finally:
        os.close(write)


def write_executable(path: Path, body: str) -> Path:
    path.write_text(body, encoding="utf-8")
    os.chmod(path, 0o755)
    return path


def make_fake_age(directory: Path) -> str:
    """Deterministic reversible 'age' stub so crash tests run even without `age` installed."""
    script = write_executable(
        directory / "fake-age",
        """#!/usr/bin/env python3
import sys
args = sys.argv[1:]
if "-d" in args:
    out_path = args[args.index("-o") + 1] if "-o" in args else None
    in_path = args[-1]
    data = open(in_path, "rb").read()
    assert data.startswith(b"FAKEAGE:"), "bad fake age header"
    plain = data[len(b"FAKEAGE:"):]
    if out_path:
        open(out_path, "wb").write(plain)
    else:
        sys.stdout.buffer.write(plain)
else:
    r_idx = args.index("-r")
    recipient = args[r_idx + 1]
    assert recipient.startswith("age1"), f"bad recipient: {recipient}"
    o_idx = args.index("-o")
    out_path = args[o_idx + 1]
    data = sys.stdin.buffer.read()
    with open(out_path, "wb") as fh:
        fh.write(b"FAKEAGE:" + data)
""",
    )
    return str(script)


def make_fake_zstd(directory: Path) -> str:
    real = shutil.which("zstd")
    if real:
        return real
    script = write_executable(
        directory / "fake-zstd",
        """#!/usr/bin/env python3
import sys, zlib
args = sys.argv[1:]
if "-d" in args:
    sys.stdout.buffer.write(zlib.decompress(sys.stdin.buffer.read()))
else:
    src = args[-1]
    sys.stdout.buffer.write(zlib.compress(open(src, "rb").read()))
""",
    )
    return str(script)


def decode_fake_archive(path: Path, *, zstd_bin: str, fake_age: bool = True) -> list[dict[str, object]]:
    raw = path.read_bytes()
    if fake_age:
        assert raw.startswith(b"FAKEAGE:")
        compressed = raw[len(b"FAKEAGE:") :]
    else:
        compressed = raw
    proc = subprocess.run(
        [zstd_bin, "-d", "-c"],
        input=compressed,
        capture_output=True,
        check=True,
    )
    text = proc.stdout.decode("utf-8")
    return [json.loads(line) for line in text.splitlines() if line.strip()]


def make_fake_musterd(
    directory: Path,
    db_path: Path,
    *,
    kill_parent_on_delete_flag: Path | None = None,
    names_next: bool = True,
) -> str:
    """Fake `musterd` implementing `admin archive-events select/delete` against a JSON DB file.

    It writes down the `--from` of each `select` beside the database, in `.starts`. Without
    `names_next` its summary has no `next`, as an older `musterd`'s."""
    flag_literal = repr(str(kill_parent_on_delete_flag)) if kill_parent_on_delete_flag else "None"
    script = write_executable(
        directory / "fake-musterd",
        f"""#!/usr/bin/env python3
import json, os, signal, sys
from pathlib import Path

DB_PATH = Path({str(db_path)!r})
KILL_FLAG = {flag_literal}

args = sys.argv[1:]
if args[:1] == ["--config"]:
    args = args[2:]
assert args[:2] == ["admin", "archive-events"], f"unexpected args: {{args}}"
sub = args[2]
rest = args[3:]

def load_db():
    return json.loads(DB_PATH.read_text(encoding="utf-8"))

def save_db(db):
    tmp = DB_PATH.with_suffix(".tmp")
    tmp.write_text(json.dumps(db), encoding="utf-8")
    os.replace(tmp, DB_PATH)

def newest_by_task(events):
    newest = {{}}
    for ev in events:
        t = ev.get("task")
        if not t:
            continue
        tid = t["id"]
        pos = (t["position"]["task_rev"], t["position"]["seq"])
        if tid not in newest or pos > newest[tid]:
            newest[tid] = pos
    return newest

if sub == "select":
    out_path = Path(rest[rest.index("--out") + 1])
    limit = int(rest[rest.index("--limit") + 1]) if "--limit" in rest else None
    start = rest[rest.index("--from") + 1] if "--from" in rest else None
    with open(DB_PATH.with_suffix(".starts"), "a", encoding="utf-8") as fh:
        fh.write(json.dumps(start) + "\\n")
    db = load_db()
    cutoff = db["cutoff"]
    events = db["events"]
    newest = newest_by_task(events)
    archivable = []
    for ev in events:
        if ev["at"] < cutoff:
            t = ev.get("task")
            if t is None:
                archivable.append(ev)
            else:
                pos = (t["position"]["task_rev"], t["position"]["seq"])
                if pos < newest[t["id"]]:
                    archivable.append(ev)
    # Task by task from the one asked for, those of no task first; a batch is in time's order.
    def task_of(ev):
        t = ev.get("task")
        if t is None:
            return ("", 0)
        project, number = t["id"].rsplit("-", 1)
        return (project, int(number))
    if start is not None:
        project, number = start.rsplit("-", 1)
        archivable = [e for e in archivable if task_of(e) >= (project, int(number))]
    archivable.sort(key=lambda e: (task_of(e), e["at"], e["id"]))
    more = {{"has_more": False}}
    if limit is not None and len(archivable) > limit:
        left = archivable[limit].get("task")
        more = {{"has_more": True}}
        if left is not None and {names_next!r}:
            more["next"] = left["id"]
        archivable = archivable[:limit]
    archivable.sort(key=lambda e: (e["at"], e["id"]))
    with open(out_path, "w", encoding="utf-8") as fh:
        for ev in archivable:
            fh.write(json.dumps(ev, separators=(",", ":")) + "\\n")
    os.chmod(out_path, 0o600)
    print(json.dumps({{"cutoff": cutoff, "count": len(archivable), **more}}))
elif sub == "delete":
    if KILL_FLAG and Path(KILL_FLAG).exists():
        Path(KILL_FLAG).unlink()
        os.kill(os.getppid(), signal.SIGKILL)
        sys.exit(99)
    ids_path = Path(rest[rest.index("--ids-file") + 1])
    ids = set(json.loads(ids_path.read_text(encoding="utf-8")))
    db = load_db()
    cutoff = db["cutoff"]
    events = db["events"]
    newest = newest_by_task(events)
    # As the store does: one retained id refuses the whole delete; a missing id is skipped.
    for ev in events:
        if ev["id"] not in ids:
            continue
        t = ev.get("task")
        is_newest = t is not None and (
            (t["position"]["task_rev"], t["position"]["seq"]) == newest[t["id"]]
        )
        if ev["at"] >= cutoff or is_newest:
            print(f"event {{ev['id']}} is kept by the 365-day retention", file=sys.stderr)
            sys.exit(2)
    kept = [ev for ev in events if ev["id"] not in ids]
    deleted = len(events) - len(kept)
    db["events"] = kept
    save_db(db)
    print(json.dumps({{"deleted": deleted}}))
else:
    sys.exit(2)
""",
    )
    return str(script)


def sample_events() -> dict[str, object]:
    return {
        "cutoff": "2025-12-09T02:00:00Z",
        "events": [
            {
                "id": "ev_old_1",
                "task": {"id": "uwb-1", "position": {"task_rev": 1, "seq": 0}},
                "actor": {"agent": "mac:orch"},
                "verb": "created",
                "before": None,
                "after": {"title": "a"},
                "at": "2025-01-01T00:00:00Z",
            },
            {
                "id": "ev_old_2",
                "task": {"id": "uwb-1", "position": {"task_rev": 2, "seq": 0}},
                "actor": {"agent": "mac:orch"},
                "verb": "edited",
                "before": {"body": ""},
                "after": {"body": "v2"},
                "at": "2025-02-01T00:00:00Z",
            },
            {
                # uwb-1's newest event (still old, must stay!)
                "id": "ev_newest_old",
                "task": {"id": "uwb-1", "position": {"task_rev": 3, "seq": 0}},
                "actor": {"agent": "mac:orch"},
                "verb": "closed",
                "before": {"status": "open"},
                "after": {"status": "closed"},
                "at": "2025-03-01T00:00:00Z",
            },
            {
                "id": "ev_old_3",
                "task": {"id": "uwb-2", "position": {"task_rev": 1, "seq": 0}},
                "actor": {"agent": "mac:orch"},
                "verb": "created",
                "before": None,
                "after": {"title": "b"},
                "at": "2025-04-01T00:00:00Z",
            },
            {
                # uwb-2's newest event (young)
                "id": "ev_young",
                "task": {"id": "uwb-2", "position": {"task_rev": 2, "seq": 0}},
                "actor": {"agent": "mac:orch"},
                "verb": "edited",
                "before": {},
                "after": {},
                "at": "2026-12-01T00:00:00Z",
            },
        ],
    }


def collect_all_archived_events(export_dir: Path, *, zstd_bin: str) -> list[dict[str, object]]:
    """Reads every published archive manifest, verifies SHA-256, and returns all events."""
    manifests = sorted(export_dir.glob("archive-*.manifest.json"))
    all_events: list[dict[str, object]] = []
    for m_path in manifests:
        m = json.loads(m_path.read_text(encoding="utf-8"))
        a_path = export_dir / m["file"]
        assert a_path.is_file(), f"missing archive {a_path}"
        assert ma.sha256_file(a_path) == m["sha256"], "sha256 mismatch"
        assert stat.S_IMODE(a_path.stat().st_mode) == 0o600
        assert stat.S_IMODE(m_path.stat().st_mode) == 0o600
        evs = decode_fake_archive(a_path, zstd_bin=zstd_bin)
        assert len(evs) == m["events"]
        all_events.extend(evs)
    return all_events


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


# Runs the script, and sends it the second argument's signal as it prints the line that starts
# with the third, or, with none, as Python exits.
SIGNAL_AFTER_THE_RUN = """
import atexit, builtins, runpy, signal, sys
script, signum, line = sys.argv[1:4]
sys.argv = [script]
real_print = builtins.print
def stop():
    signal.raise_signal(int(signum))
def printing(*args, **kwargs):
    if str(args[0]).startswith(line):
        stop()
    real_print(*args, **kwargs)
if line:
    builtins.print = printing
else:
    atexit.register(stop)
runpy.run_path(script, run_name="__main__")
"""

# Runs the script, and sends it the second argument's signal once `os.open` or `os.mkdir`, the
# third, has made something in TMPDIR: Python's probe of the directory, or the work directory.
SIGNAL_IN_MKDTEMP = """
import os, runpy, signal, sys
script, signum, call = sys.argv[1:4]
sys.argv = [script]
real = getattr(os, call)
def interrupted(path, *args, **kwargs):
    made = real(path, *args, **kwargs)
    if os.path.dirname(path) == os.environ["TMPDIR"]:
        setattr(os, call, real)
        signal.raise_signal(int(signum))
    return made
setattr(os, call, interrupted)
runpy.run_path(script, run_name="__main__")
"""


class EndChildrenTests(unittest.TestCase):
    def setUp(self) -> None:
        self.addCleanup(ma._children.clear)

    def _end(self) -> bool:
        """Whether `end_children` returns."""
        ending = threading.Thread(target=ma.end_children, daemon=True)
        ending.start()
        ending.join(timeout=20)
        return not ending.is_alive()

    def test_a_lock_a_signal_left_held_doesnt_hang_it(self) -> None:
        """A handler that raises inside `Popen.wait(timeout=...)` can leave its lock held for
        good, and any later `wait` on it never returns."""
        proc = ma.start(["sleep", "300"])
        proc._waitpid_lock.acquire()
        self.assertTrue(self._end(), "end_children hangs")
        self.assertEqual(proc.returncode, -signal.SIGTERM)

    def test_a_command_that_ignores_sigterm_is_killed_after_the_grace(self) -> None:
        proc = ma.start(
            ["sh", "-c", "trap '' TERM; echo ready; exec sleep 300"], stdout=subprocess.PIPE
        )
        self.addCleanup(proc.stdout.close)
        self.assertEqual(proc.stdout.readline(), b"ready\n")
        with mock.patch.object(ma, "STOP_GRACE_SECONDS", 0.2):
            self.assertTrue(self._end())
        self.assertEqual(proc.returncode, -signal.SIGKILL)


class ConfigAndUnitTests(unittest.TestCase):
    def test_rejects_secret_key_and_bad_batch_size(self) -> None:
        base = {"MUSTER_AGE_RECIPIENT": FAKE_RECIPIENT}
        cfg = ma.load_config(base)
        self.assertEqual(cfg.batch_size, ma.DEFAULT_BATCH_SIZE)

        with self.assertRaises(ma.ArchiveError):
            ma.load_config({"MUSTER_AGE_RECIPIENT": "AGE-SECRET-KEY-1QQQQQQQQQQQQQQQQQQQQQ"})
        with self.assertRaises(ma.ArchiveError):
            ma.load_config({"MUSTER_AGE_RECIPIENT": ""})
        with self.assertRaises(ma.ArchiveError):
            ma.load_config({**base, "MUSTER_ARCHIVE_BATCH_SIZE": "0"})

    def test_systemd_units_follow_hardening_and_monthly_schedule(self) -> None:
        service_lines = [
            line.strip()
            for line in SERVICE_UNIT.read_text(encoding="utf-8").splitlines()
            if line.strip() and not line.strip().startswith("#")
        ]
        timer_lines = [
            line.strip()
            for line in TIMER_UNIT.read_text(encoding="utf-8").splitlines()
            if line.strip() and not line.strip().startswith("#")
        ]
        self.assertIn("Type=oneshot", service_lines)
        self.assertIn("TimeoutStartSec=2h", service_lines)
        self.assertIn("KillMode=mixed", service_lines)
        self.assertIn(
            "LoadCredential=musterd.pass:%h/.config/muster/musterd.pass", service_lines
        )
        self.assertIn("ProtectSystem=strict", service_lines)
        self.assertIn("ProtectHome=read-only", service_lines)
        self.assertNotIn("ProtectHome=yes", service_lines)
        self.assertIn("PrivateTmp=yes", service_lines)
        self.assertIn(
            "ReadWritePaths=-%h/.local/share/muster/exports -%t/musterd", service_lines
        )
        self.assertIn("ExecStart=%h/.local/bin/archive-events", service_lines)
        self.assertIn("OnCalendar=monthly", timer_lines)
        self.assertIn("Persistent=true", timer_lines)

    def test_muster_backup_retention_leaves_event_archives_untouched(self) -> None:
        loader = SourceFileLoader("muster_backup_for_archive_test", str(BACKUP_DIR / "muster-backup"))
        spec = spec_from_loader(loader.name, loader)
        assert spec is not None
        mb = module_from_spec(spec)
        sys.modules[loader.name] = mb
        loader.exec_module(mb)

        with tempfile.TemporaryDirectory() as tmp:
            export_dir = Path(tmp)
            archive = export_dir / "archive-20240101T000000Z.jsonl.zst.age"
            manifest = export_dir / "archive-20240101T000000Z.manifest.json"
            compaction = export_dir / ma.COMPACT_RECEIPT_FILENAME
            backup_lock = export_dir / ma.BACKUP_LOCK_FILENAME
            archive.write_bytes(b"ciphertext")
            manifest.write_text('{"kind": "event_archive"}\n', encoding="utf-8")
            compaction.write_text('{"time": "2024-01-01T00:00:00Z"}\n', encoding="utf-8")
            backup_lock.write_text("", encoding="utf-8")
            removed = mb.prune_retention(
                export_dir,
                datetime(2026, 12, 9, 2, 0, 0, tzinfo=timezone.utc),
                hourly_hours=48,
                daily_days=30,
            )
            self.assertEqual(removed, [])
            self.assertTrue(archive.is_file())
            self.assertTrue(manifest.is_file())
            self.assertTrue(compaction.is_file())
            self.assertTrue(backup_lock.is_file())


class CrashSafetyTests(unittest.TestCase):
    def test_injected_failure_at_every_stage_loses_nothing_and_duplicates_nothing(self) -> None:
        """Tests failure injection at every stage boundary between select, write and delete."""
        for fail_stage in ("after_pending", "after_archive", "after_manifest", "after_delete"):
            with self.subTest(fail_stage=fail_stage):
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    export_dir = root / "exports"
                    db_path = root / "db.json"
                    db_path.write_text(json.dumps(sample_events()), encoding="utf-8")

                    zstd_bin = make_fake_zstd(root)
                    age_bin = make_fake_age(root)
                    musterd_bin = make_fake_musterd(root, db_path)

                    cfg = ma.Config(
                        export_dir=export_dir,
                        age_recipient=FAKE_RECIPIENT,
                        musterd_bin=musterd_bin,
                        age_bin=age_bin,
                        zstd_bin=zstd_bin,
                        batch_size=5000,
                        musterd_config=None,
                        direct=False,
                        compact=False,
                    )
                    t1 = datetime(2026, 12, 9, 2, 0, 0, tzinfo=timezone.utc)

                    class InjectedCrash(RuntimeError):
                        pass

                    def boom(stage: str) -> None:
                        if stage == fail_stage:
                            raise InjectedCrash(stage)

                    with self.assertRaises(InjectedCrash):
                        ma.run_archive(cfg, now=t1, on_stage=boom)

                    # Checkpoint must still exist after the simulated crash.
                    self.assertTrue((export_dir / ma.PENDING_FILENAME).is_file())

                    # If the crash happened BEFORE delete, all 5 events are still in the DB!
                    db_mid = json.loads(db_path.read_text(encoding="utf-8"))
                    if fail_stage in ("after_pending", "after_archive", "after_manifest"):
                        self.assertEqual(len(db_mid["events"]), 5)
                    else:
                        self.assertEqual(len(db_mid["events"]), 2)

                    # Now run again normally (recovery + completion).
                    t2 = datetime(2026, 12, 9, 2, 5, 0, tzinfo=timezone.utc)
                    ma.run_archive(cfg, now=t2)

                    # Checkpoint cleared; exactly 1 archive + 1 manifest; no orphan files.
                    self.assertFalse((export_dir / ma.PENDING_FILENAME).exists())
                    archives = sorted(export_dir.glob("archive-*.jsonl.zst.age"))
                    manifests = sorted(export_dir.glob("archive-*.manifest.json"))
                    self.assertEqual(len(archives), 1, f"unexpected archives: {archives}")
                    self.assertEqual(len(manifests), 1, f"unexpected manifests: {manifests}")

                    # Exactly the 3 archivable events archived once each (no loss, no dup).
                    archived = collect_all_archived_events(export_dir, zstd_bin=zstd_bin)
                    archived_ids = [ev["id"] for ev in archived]
                    self.assertEqual(archived_ids, ["ev_old_1", "ev_old_2", "ev_old_3"])

                    # DB keeps exactly the 2 non-archivable events (each task's newest).
                    db_after = json.loads(db_path.read_text(encoding="utf-8"))
                    remaining_ids = sorted(ev["id"] for ev in db_after["events"])
                    self.assertEqual(remaining_ids, ["ev_newest_old", "ev_young"])

                    # A third run is a no-op (writes no empty archive).
                    res3 = ma.run_archive(cfg, now=datetime(2026, 12, 9, 2, 10, 0, tzinfo=timezone.utc))
                    self.assertEqual(res3["archived_events"], 0)
                    self.assertEqual(len(list(export_dir.glob("archive-*.manifest.json"))), 1)

    def test_sigkill_between_write_and_delete_loses_nothing_and_duplicates_nothing(self) -> None:
        """Runs the real `archive-events` script as a subprocess and SIGKILLs it right before
        DB delete, then re-runs it (even with a new archivable event added meanwhile)."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            export_dir = root / "exports"
            db_path = root / "db.json"
            db_path.write_text(json.dumps(sample_events()), encoding="utf-8")
            kill_flag = root / "kill-once"
            kill_flag.write_text("1", encoding="utf-8")

            zstd_bin = make_fake_zstd(root)
            age_bin = make_fake_age(root)
            musterd_bin = make_fake_musterd(root, db_path, kill_parent_on_delete_flag=kill_flag)
            # The killed run can't delete its plaintext: keep it where the test's clean-up does.
            work = root / "work"
            work.mkdir()

            env = {
                **os.environ,
                "HOME": str(root),
                "TMPDIR": str(work),
                "MUSTER_EXPORT_DIR": str(export_dir),
                "MUSTER_AGE_RECIPIENT": FAKE_RECIPIENT,
                "MUSTER_MUSTERD_BIN": musterd_bin,
                "MUSTER_AGE_BIN": age_bin,
                "MUSTER_ZSTD_BIN": zstd_bin,
                "MUSTER_COMPACT": "0",
            }

            # Run 1: killed with SIGKILL right as delete starts (after archive+manifest published).
            proc1 = subprocess.run(
                [sys.executable, "-I", str(SCRIPT_PATH)],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc1.returncode, -signal.SIGKILL, proc1.stderr)
            self.assertEqual(len(list(work.glob("muster-archive-*"))), 1)
            self.assertTrue((export_dir / ma.PENDING_FILENAME).is_file())
            self.assertEqual(len(list(export_dir.glob("archive-*.manifest.json"))), 1)
            # Nothing was deleted yet from DB.
            self.assertEqual(len(json.loads(db_path.read_text(encoding="utf-8"))["events"]), 5)

            # Add one MORE old non-newest event between crash and recovery run to prove
            # recovery finishes deleting the first 3 and then archives only the 4th.
            db_mid = json.loads(db_path.read_text(encoding="utf-8"))
            db_mid["events"].append(
                {
                    "id": "ev_old_4",
                    "task": {"id": "uwb-2", "position": {"task_rev": 1, "seq": 1}},
                    "actor": {"agent": "mac:orch"},
                    "verb": "note_added",
                    "before": None,
                    "after": {},
                    "at": "2025-05-01T00:00:00Z",
                }
            )
            db_path.write_text(json.dumps(db_mid), encoding="utf-8")

            # Run 2: recovers pending delete, then archives only `ev_old_4`.
            proc2 = subprocess.run(
                [sys.executable, "-I", str(SCRIPT_PATH)],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc2.returncode, 0, proc2.stderr)
            self.assertFalse((export_dir / ma.PENDING_FILENAME).exists())

            archived = collect_all_archived_events(export_dir, zstd_bin=zstd_bin)
            archived_ids = [ev["id"] for ev in archived]
            # Every old non-newest event appears EXACTLY once across all archive files.
            self.assertEqual(len(archived_ids), 4)
            self.assertEqual(
                sorted(archived_ids),
                ["ev_old_1", "ev_old_2", "ev_old_3", "ev_old_4"],
            )
            # DB keeps only the two newest events.
            remaining_ids = sorted(
                ev["id"] for ev in json.loads(db_path.read_text(encoding="utf-8"))["events"]
            )
            self.assertEqual(remaining_ids, ["ev_newest_old", "ev_young"])

    def test_a_stopped_run_leaves_no_plaintext_and_the_next_one_archives_the_events(self) -> None:
        """Each signal, while the selected events are being compressed, sent to the script alone
        and to its process group, as a terminal sends Ctrl-C, Ctrl-\\ and its hangup."""
        for signum in ma.STOP_SIGNALS:
            # On a Mac a process that SIGQUIT ends raises a crash dialog.
            if signum == signal.SIGQUIT and sys.platform != "linux":
                continue
            for send in (os.kill, os.killpg):
                with self.subTest(
                    signal=signum.name, by=send.__name__
                ), tempfile.TemporaryDirectory() as tmp:
                    self._stopped_run(Path(tmp), signum, send)

    def test_a_stop_as_the_work_directory_is_made_leaves_nothing_in_tmpdir(self) -> None:
        for call in ("open", "mkdir"):
            for signum in ma.STOP_SIGNALS:
                if signum == signal.SIGQUIT and sys.platform != "linux":
                    continue
                with self.subTest(
                    call=call, signal=signum.name
                ), tempfile.TemporaryDirectory() as tmp:
                    proc = self._signalled_run(Path(tmp), SIGNAL_IN_MKDTEMP, signum, call)
                    self.assertEqual(proc.returncode, 128 + signum, proc.stderr)
                    self.assertIn(f"archive-events: stopped by {signum.name}", proc.stderr)
                    self.assertNotIn("Traceback", proc.stderr)
                    self.assertEqual(list((Path(tmp) / "work").iterdir()), [])

    def test_a_stop_once_the_run_is_over_changes_nothing(self) -> None:
        for fails, status in ((False, 0), (True, 1)):
            # As it prints how it ended, and as Python exits.
            for line in ("archive-events: ", ""):
                for signum in ma.STOP_SIGNALS:
                    if signum == signal.SIGQUIT and sys.platform != "linux":
                        continue
                    with self.subTest(
                        fails=fails, line=line, signal=signum.name
                    ), tempfile.TemporaryDirectory() as tmp:
                        env = {"MUSTER_ZSTD_BIN": shutil.which("false")} if fails else {}
                        proc = self._signalled_run(
                            Path(tmp), SIGNAL_AFTER_THE_RUN, signum, line, env=env
                        )
                        self.assertEqual(proc.returncode, status, proc.stderr)
                        self.assertNotIn("Traceback", proc.stderr)
                        self.assertNotIn("stopped by", proc.stderr)
                        if fails:
                            self.assertRegex(proc.stderr, r"\Aarchive-events: zstd .*failed")
                        else:
                            self.assertEqual(proc.stderr, "")
                            self.assertIn("archive-events: archived 3 event(s)", proc.stdout)

    def test_a_run_whose_output_cant_be_written_keeps_its_status(self) -> None:
        """Its terminal closes, say, just as it says how it ended: SIGHUP, and writes that fail."""
        for case, wrapper, at, status in (
            ("passed", SIGNAL_AFTER_THE_RUN, "archive-events: ", 0),
            ("failed", SIGNAL_AFTER_THE_RUN, "archive-events: ", 1),
            ("stopped", SIGNAL_IN_MKDTEMP, "mkdir", 128 + signal.SIGHUP),
        ):
            env = {"MUSTER_ZSTD_BIN": shutil.which("false")} if case == "failed" else {}
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                with gone_reader() as gone:
                    proc = self._signalled_run(
                        Path(tmp), wrapper, signal.SIGHUP, at, env=env, stdout=gone, stderr=gone
                    )
                self.assertEqual(proc.returncode, status)
                self.assertEqual(list((Path(tmp) / "work").iterdir()), [])
        # Only the result's reader is gone: nothing is said of it on stderr either.
        with tempfile.TemporaryDirectory() as tmp, gone_reader() as gone:
            proc = self._signalled_run(
                Path(tmp), SIGNAL_AFTER_THE_RUN, signal.SIGHUP, "archive-events: ", stdout=gone
            )
            self.assertEqual((proc.returncode, proc.stderr), (0, ""))

    def test_a_failed_run_started_with_stderr_closed_keeps_its_status(self) -> None:
        """`2>&-`, with stdout's reader gone: `sys.stderr` is None, which `print` takes for stdout."""
        with tempfile.TemporaryDirectory() as tmp, gone_reader() as gone:
            proc = subprocess.run(
                ["/bin/sh", "-c", 'exec "$@" 2>&-', "sh", sys.executable, "-I", str(SCRIPT_PATH)],
                env={**self._env(Path(tmp)), "MUSTER_ZSTD_BIN": shutil.which("false")},
                stdout=gone,
                timeout=60,
                check=False,
            )
        self.assertEqual(proc.returncode, 1)

    def test_an_uncaught_error_exits_1_though_stderr_is_gone(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, gone_reader() as gone:
            env = self._env(Path(tmp))
            # The export directory is a file, which nothing expects.
            Path(env["MUSTER_EXPORT_DIR"]).write_text("", encoding="utf-8")
            argv = [sys.executable, "-I", str(SCRIPT_PATH)]
            done = subprocess.run(argv, env=env, capture_output=True, text=True, timeout=60)
            self.assertEqual(done.returncode, 1, done.stderr)
            self.assertIn("Traceback", done.stderr)
            self.assertIn("FileExistsError", done.stderr)
            done = subprocess.run(argv, env=env, stderr=gone, timeout=60)
            self.assertEqual(done.returncode, 1)

    def _signalled_run(
        self,
        root: Path,
        wrapper: str,
        signum: signal.Signals,
        at: str,
        *,
        env: dict[str, str] | None = None,
        stdout: int = subprocess.PIPE,
        stderr: int = subprocess.PIPE,
    ) -> subprocess.CompletedProcess:
        """A run of the script under `wrapper`, which sends it `signum` at `at`."""
        work = root / "work"
        work.mkdir()
        env = {**self._env(root), "TMPDIR": str(work), **(env or {})}
        previous = {each: signal.signal(each, signal.SIG_DFL) for each in ma.STOP_SIGNALS}
        try:
            return subprocess.run(
                [sys.executable, "-I", "-c", wrapper, str(SCRIPT_PATH), str(int(signum)), at],
                env=env,
                stdout=stdout,
                stderr=stderr,
                text=True,
                timeout=60,
                check=False,
            )
        finally:
            for each, handler in previous.items():
                signal.signal(each, handler)

    @unittest.skipUnless(sys.platform == "linux", "a Mac's crash dialog for SIGQUIT")
    def test_a_run_that_ignores_sigquit_archives_and_its_command_cant_dump_core(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            seen = root / "seen"
            # The work directory of a run that is killed goes with the rest.
            env = {**self._env(root), "TMPDIR": tmp}
            (root / "takes-sigquit").write_text(TAKES_SIGQUIT, encoding="utf-8")
            env["MUSTER_AGE_BIN"] = str(
                write_executable(
                    root / "slow-age",
                    f'#!/bin/sh\nexec "{sys.executable}" -I "{root}/takes-sigquit" '
                    f'"{seen}" "{env["MUSTER_AGE_BIN"]}" "$@"\n',
                )
            )
            proc = start_ignoring_sigquit([sys.executable, "-I", str(SCRIPT_PATH)], env)
            try:
                # The limit that stops a dump to a pipe as well as to a file.
                self.assertEqual(quit_the_group_at(proc, seen), "1")
                _, stderr = proc.communicate(timeout=60)
            finally:
                end_run(proc, seen)
            self.assertEqual(proc.returncode, 0, stderr)
            archived = collect_all_archived_events(
                root / "exports", zstd_bin=env["MUSTER_ZSTD_BIN"]
            )
            self.assertEqual(len(archived), 3)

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

            test = CrashSafetyTests(
                "test_a_run_that_ignores_sigquit_archives_and_its_command_cant_dump_core"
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

    def test_a_failed_encryption_deletes_nothing_though_sigchld_was_ignored(self) -> None:
        """Inherited as ignored, SIGCHLD makes the kernel reap every child itself, which
        `subprocess` takes for exit 0."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = self._env(root)
            env["MUSTER_AGE_BIN"] = str(
                write_executable(root / "no-age", "#!/bin/sh\ncat > /dev/null\nexit 1\n")
            )
            previous = signal.signal(signal.SIGCHLD, signal.SIG_IGN)
            try:
                proc = subprocess.Popen(
                    [sys.executable, "-I", str(SCRIPT_PATH)],
                    env=env,
                    stderr=subprocess.PIPE,
                    text=True,
                )
            finally:
                signal.signal(signal.SIGCHLD, previous)
            _, stderr = proc.communicate(timeout=60)
            events = json.loads((root / "db.json").read_text(encoding="utf-8"))["events"]
            self.assertEqual(len(events), 5, "events deleted with no archive of them")
            self.assertEqual(proc.returncode, 1, stderr)

    def _env(self, root: Path) -> dict[str, str]:
        """The script's environment, with stand-in tools and `sample_events` as the database."""
        db_path = root / "db.json"
        db_path.write_text(json.dumps(sample_events()), encoding="utf-8")
        return {
            **os.environ,
            "HOME": str(root),
            "MUSTER_EXPORT_DIR": str(root / "exports"),
            "MUSTER_AGE_RECIPIENT": FAKE_RECIPIENT,
            "MUSTER_MUSTERD_BIN": make_fake_musterd(root, db_path),
            "MUSTER_AGE_BIN": make_fake_age(root),
            "MUSTER_ZSTD_BIN": make_fake_zstd(root),
            "MUSTER_COMPACT": "0",
        }

    def _stopped_run(self, root: Path, signum: signal.Signals, send) -> None:
        export_dir = root / "exports"
        work = root / "work"
        work.mkdir()
        db_path = root / "db.json"
        running = root / "running.pid"
        stuck = write_executable(
            root / "stuck", f'#!/bin/sh\necho $$ > "{running}"\nexec sleep 300\n'
        )
        env = {**self._env(root), "TMPDIR": str(work)}
        zstd_bin = env["MUSTER_ZSTD_BIN"]
        env["MUSTER_ZSTD_BIN"] = str(stuck)
        # A shell's background job, say, starts with some of the signals ignored.
        previous = {each: signal.signal(each, signal.SIG_DFL) for each in ma.STOP_SIGNALS}
        try:
            proc = subprocess.Popen(
                [sys.executable, "-I", str(SCRIPT_PATH)],
                env=env,
                stderr=subprocess.PIPE,
                text=True,
                start_new_session=True,
            )
        finally:
            for each, handler in previous.items():
                signal.signal(each, handler)
        self.addCleanup(proc.communicate)
        self.addCleanup(proc.kill)
        deadline = time.monotonic() + 30.0
        while not (running.is_file() and running.read_text().endswith("\n")):
            self.assertLess(time.monotonic(), deadline, "zstd never started")
            time.sleep(0.02)
        self.assertEqual(len(list(work.glob("*/selected.jsonl"))), 1)
        send(proc.pid, signum)
        _, stderr = proc.communicate(timeout=60)
        self.assertEqual(list(work.iterdir()), [], "plaintext left behind")
        self.assertEqual(proc.returncode, 128 + signum, stderr)
        self.assertIn(f"archive-events: stopped by {signum.name}", stderr)
        self.assertNotIn("Traceback", stderr)
        with self.assertRaises(ProcessLookupError):
            os.kill(int(running.read_text()), 0)

        # Nothing was archived or deleted, and nothing is in the next run's way.
        self.assertEqual(collect_all_archived_events(export_dir, zstd_bin=zstd_bin), [])
        self.assertEqual(len(json.loads(db_path.read_text(encoding="utf-8"))["events"]), 5)
        again = subprocess.run(
            [sys.executable, "-I", str(SCRIPT_PATH)],
            env={**env, "MUSTER_ZSTD_BIN": zstd_bin},
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertEqual(len(collect_all_archived_events(export_dir, zstd_bin=zstd_bin)), 3)

    def test_batches_multiple_pages_without_collision(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            export_dir = root / "exports"
            db_path = root / "db.json"
            db_path.write_text(json.dumps(sample_events()), encoding="utf-8")

            zstd_bin = make_fake_zstd(root)
            age_bin = make_fake_age(root)
            musterd_bin = make_fake_musterd(root, db_path)

            cfg = ma.Config(
                export_dir=export_dir,
                age_recipient=FAKE_RECIPIENT,
                musterd_bin=musterd_bin,
                age_bin=age_bin,
                zstd_bin=zstd_bin,
                batch_size=2,
                musterd_config=None,
                direct=False,
                compact=False,
            )
            res = ma.run_archive(cfg, now=datetime(2026, 12, 9, 2, 0, 0, tzinfo=timezone.utc))
            self.assertEqual(res["archived_events"], 3)
            self.assertEqual(res["deleted_events"], 3)
            self.assertEqual(len(res["archives"]), 2)
            archived = collect_all_archived_events(export_dir, zstd_bin=zstd_bin)
            self.assertEqual([ev["id"] for ev in archived], ["ev_old_1", "ev_old_2", "ev_old_3"])

    def test_each_batch_goes_on_from_where_the_last_one_ended(self) -> None:
        # An older musterd's summary names no task, and then each batch starts over.
        for names_next, starts in ((True, [None, "uwb-1", "uwb-2"]), (False, [None] * 3)):
            with self.subTest(names_next=names_next), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                db_path = root / "db.json"
                db_path.write_text(json.dumps(sample_events()), encoding="utf-8")
                zstd_bin = make_fake_zstd(root)
                cfg = ma.Config(
                    export_dir=root / "exports",
                    age_recipient=FAKE_RECIPIENT,
                    musterd_bin=make_fake_musterd(root, db_path, names_next=names_next),
                    age_bin=make_fake_age(root),
                    zstd_bin=zstd_bin,
                    batch_size=1,
                    musterd_config=None,
                    direct=False,
                    compact=False,
                )
                res = ma.run_archive(cfg, now=datetime(2026, 12, 9, 2, 0, 0, tzinfo=timezone.utc))
                self.assertEqual((res["archived_events"], res["deleted_events"]), (3, 3))
                asked = db_path.with_suffix(".starts").read_text(encoding="utf-8").splitlines()
                self.assertEqual([json.loads(line) for line in asked], starts)
                archived = collect_all_archived_events(root / "exports", zstd_bin=zstd_bin)
                ids = [ev["id"] for ev in archived]
                self.assertEqual(ids, ["ev_old_1", "ev_old_2", "ev_old_3"])

    def test_a_refused_delete_keeps_the_checkpoint_and_fails_until_it_passes(self) -> None:
        """If `musterd` refuses the delete (an id the retention keeps, say after its clock
        stepped back), the run fails, the archive and checkpoint stay, nothing is deleted,
        and a later run finishes that delete without writing a second archive."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            export_dir = root / "exports"
            db_path = root / "db.json"
            db_path.write_text(json.dumps(sample_events()), encoding="utf-8")
            cfg = ma.Config(
                export_dir=export_dir,
                age_recipient=FAKE_RECIPIENT,
                musterd_bin=make_fake_musterd(root, db_path),
                age_bin=make_fake_age(root),
                zstd_bin=make_fake_zstd(root),
                batch_size=5000,
                musterd_config=None,
                direct=False,
                compact=False,
            )

            def step_back(stage: str) -> None:
                # Between select and delete, `musterd`'s cut-off moves before every event.
                if stage == "after_manifest":
                    db = json.loads(db_path.read_text(encoding="utf-8"))
                    db["cutoff"] = "2024-01-01T00:00:00Z"
                    db_path.write_text(json.dumps(db), encoding="utf-8")

            t1 = datetime(2026, 12, 9, 2, 0, 0, tzinfo=timezone.utc)
            with self.assertRaisesRegex(ma.ArchiveError, "kept by the 365-day retention"):
                ma.run_archive(cfg, now=t1, on_stage=step_back)
            self.assertTrue((export_dir / ma.PENDING_FILENAME).is_file())
            self.assertEqual(len(json.loads(db_path.read_text(encoding="utf-8"))["events"]), 5)
            with self.assertRaises(ma.ArchiveError):
                ma.run_archive(cfg, now=t1)

            db = json.loads(db_path.read_text(encoding="utf-8"))
            db["cutoff"] = sample_events()["cutoff"]
            db_path.write_text(json.dumps(db), encoding="utf-8")
            res = ma.run_archive(cfg, now=t1)
            self.assertEqual((res["recovered_deleted"], res["archived_events"]), (3, 0))
            self.assertFalse((export_dir / ma.PENDING_FILENAME).exists())
            archived = collect_all_archived_events(export_dir, zstd_bin=cfg.zstd_bin)
            self.assertEqual([ev["id"] for ev in archived], ["ev_old_1", "ev_old_2", "ev_old_3"])

    def test_corrupted_published_archive_fails_loudly_without_deleting_db(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            export_dir = root / "exports"
            db_path = root / "db.json"
            db_path.write_text(json.dumps(sample_events()), encoding="utf-8")

            zstd_bin = make_fake_zstd(root)
            age_bin = make_fake_age(root)
            musterd_bin = make_fake_musterd(root, db_path)

            cfg = ma.Config(
                export_dir=export_dir,
                age_recipient=FAKE_RECIPIENT,
                musterd_bin=musterd_bin,
                age_bin=age_bin,
                zstd_bin=zstd_bin,
                batch_size=5000,
                musterd_config=None,
                direct=False,
                compact=False,
            )

            class Boom(RuntimeError):
                pass

            def stop_after_manifest(stage: str) -> None:
                if stage == "after_manifest":
                    raise Boom()

            with self.assertRaises(Boom):
                ma.run_archive(
                    cfg,
                    now=datetime(2026, 12, 9, 2, 0, 0, tzinfo=timezone.utc),
                    on_stage=stop_after_manifest,
                )

            # Corrupt the published archive file on disk.
            archive_path = next(export_dir.glob("archive-*.jsonl.zst.age"))
            archive_path.write_bytes(b"corrupted")

            with self.assertRaises(ma.ArchiveError):
                ma.run_archive(cfg, now=datetime(2026, 12, 9, 2, 5, 0, tzinfo=timezone.utc))

            # Neither the DB events nor the pending checkpoint nor the files were deleted.
            self.assertEqual(len(json.loads(db_path.read_text(encoding="utf-8"))["events"]), 5)
            self.assertTrue((export_dir / ma.PENDING_FILENAME).is_file())
            self.assertTrue(archive_path.is_file())

    def test_real_age_and_zstd_round_trip(self) -> None:
        age_bin = os.environ.get("MUSTER_AGE_BIN") or shutil.which("age")
        keygen_bin = os.environ.get("MUSTER_AGE_KEYGEN_BIN") or shutil.which("age-keygen")
        zstd_bin = os.environ.get("MUSTER_ZSTD_BIN") or shutil.which("zstd")
        if not (age_bin and keygen_bin and zstd_bin):
            if os.environ.get("MUSTER_REQUIRE_AGE") == "1":
                self.fail("MUSTER_REQUIRE_AGE=1 but age / age-keygen / zstd not found")
            self.skipTest("age / age-keygen / zstd not installed (set MUSTER_REQUIRE_AGE=1 to fail)")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            key_path = root / "backup.key"
            subprocess.run([keygen_bin, "-o", str(key_path)], capture_output=True, check=True)
            recipient = next(
                line.split(": ", 1)[1].strip()
                for line in key_path.read_text(encoding="utf-8").splitlines()
                if line.startswith("# public key: ")
            )
            export_dir = root / "exports"
            db_path = root / "db.json"
            db_path.write_text(json.dumps(sample_events()), encoding="utf-8")
            musterd_bin = make_fake_musterd(root, db_path)

            cfg = ma.Config(
                export_dir=export_dir,
                age_recipient=recipient,
                musterd_bin=musterd_bin,
                age_bin=age_bin,
                zstd_bin=zstd_bin,
                batch_size=5000,
                musterd_config=None,
                direct=False,
                compact=False,
            )
            res = ma.run_archive(cfg, now=datetime(2026, 12, 9, 2, 0, 0, tzinfo=timezone.utc))
            self.assertEqual(res["archived_events"], 3)
            self.assertEqual(res["deleted_events"], 3)

            manifest = res["archives"][0]
            archive_path = export_dir / manifest["file"]
            dec = subprocess.run(
                [age_bin, "-d", "-i", str(key_path), str(archive_path)],
                capture_output=True,
                check=True,
            )
            unpacked = subprocess.run(
                [zstd_bin, "-d", "-c"],
                input=dec.stdout,
                capture_output=True,
                check=True,
            )
            lines = [json.loads(l) for l in unpacked.stdout.decode("utf-8").splitlines() if l.strip()]
            self.assertEqual([ev["id"] for ev in lines], ["ev_old_1", "ev_old_2", "ev_old_3"])


def _start_fake_surreal_http(
    test: unittest.TestCase,
    *,
    expected_user: str = "musterd",
    expected_pass: str = "editor-pass-123",
    fail_table: str | None = None,
    signin_status: int = 200,
    delay_seconds: float = 0.0,
    on_sql: threading.Event | None = None,
    release_sql: threading.Event | None = None,
) -> tuple[str, list[dict[str, object]]]:
    """Starts a loopback fake SurrealDB HTTP `/signin` + `/sql` server and records requests."""
    recorded: list[dict[str, object]] = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:  # noqa: A002
            pass

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            if self.path == "/signin":
                body = json.loads(raw.decode("utf-8"))
                recorded.append({"path": "/signin", "body": body})
                if (
                    signin_status != 200
                    or body.get("user") != expected_user
                    or body.get("pass") != expected_pass
                    or body.get("ns") != "muster"
                    or body.get("db") != "main"
                ):
                    code = signin_status if signin_status != 200 else 403
                    self.send_response(code)
                    self.end_headers()
                    self.wfile.write(b'{"details":"Authentication failed"}')
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(json.dumps({"token": "tok-editor-123"}).encode("utf-8"))
                return

            if self.path == "/sql":
                query = raw.decode("utf-8")
                recorded.append(
                    {
                        "path": "/sql",
                        "auth": self.headers.get("Authorization"),
                        "ns": self.headers.get("Surreal-NS"),
                        "db": self.headers.get("Surreal-DB"),
                        "query": query,
                    }
                )
                if on_sql is not None:
                    on_sql.set()
                if release_sql is not None:
                    release_sql.wait(timeout=30.0)
                if delay_seconds > 0:
                    time.sleep(delay_seconds)
                if self.headers.get("Authorization") != "Bearer tok-editor-123":
                    self.send_response(403)
                    self.end_headers()
                    return
                if fail_table and f"ALTER TABLE {fail_table} COMPACT" in query:
                    resp = [{"status": "ERR", "result": f"simulated failure on {fail_table}"}]
                else:
                    resp = [{"status": "OK", "result": None}]
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                with contextlib.suppress(BrokenPipeError, ConnectionResetError):
                    self.wfile.write(json.dumps(resp).encode("utf-8"))
                return

            self.send_response(404)
            self.end_headers()

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()

    def stop() -> None:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)

    test.addCleanup(stop)
    return f"http://127.0.0.1:{port}", recorded


def _start_raw_tcp_server(test: unittest.TestCase, payload: bytes) -> str:
    """Starts a raw loopback TCP server that sends `payload` and closes on each connection."""
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("127.0.0.1", 0))
    sock.listen(5)
    port = sock.getsockname()[1]
    stop_ev = threading.Event()

    def serve() -> None:
        sock.settimeout(0.1)
        while not stop_ev.is_set():
            try:
                conn, _ = sock.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            with conn:
                conn.settimeout(1.0)
                with contextlib.suppress(OSError):
                    conn.recv(4096)
                with contextlib.suppress(OSError):
                    conn.sendall(payload)

    thread = threading.Thread(target=serve, daemon=True)
    thread.start()

    def stop() -> None:
        stop_ev.set()
        sock.close()
        thread.join(timeout=5)

    test.addCleanup(stop)
    return f"http://127.0.0.1:{port}"


def _resolve_surreal_bin() -> str | None:
    explicit = os.environ.get("MUSTER_SURREAL_BIN", "").strip()
    if explicit:
        return explicit if Path(explicit).is_file() else None
    for path in (
        Path("/opt/muster/surreal-4.0.1"),
        Path.home() / ".local" / "opt" / "surreal-4.0.1" / "surreal",
    ):
        if path.is_file():
            return str(path)
    return shutil.which("surreal")


def _free_muster_port() -> int:
    for _ in range(100):
        port = random.randint(23000, 24499)
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                sock.bind(("127.0.0.1", port))
                return port
            except OSError:
                continue
    raise AssertionError("no free loopback port in 23000..24499")


class CompactionTests(unittest.TestCase):
    def _base_env(self, root: Path, *, events: dict[str, object] | None = None) -> dict[str, str]:
        db_path = root / "db.json"
        db_path.write_text(json.dumps(events or sample_events()), encoding="utf-8")
        pass_file = root / "musterd.pass"
        pass_file.write_text("editor-pass-123\n", encoding="utf-8")
        os.chmod(pass_file, 0o600)
        return {
            **os.environ,
            "HOME": str(root),
            "MUSTER_EXPORT_DIR": str(root / "exports"),
            "MUSTER_AGE_RECIPIENT": FAKE_RECIPIENT,
            "MUSTER_MUSTERD_BIN": make_fake_musterd(root, db_path),
            "MUSTER_AGE_BIN": make_fake_age(root),
            "MUSTER_ZSTD_BIN": make_fake_zstd(root),
            "MUSTER_COMPACT_PASS_FILE": str(pass_file),
        }

    def test_compacts_task_and_note_logs_duration_and_writes_receipt(self) -> None:
        """Runs after archiving (even when 0 events are archived), logs duration, and writes
        mode-0600 `compaction.json` for `muster doctor`."""
        for label, events in (
            ("with_events", sample_events()),
            ("zero_events", {"cutoff": "2025-12-09T02:00:00Z", "events": []}),
        ):
            with self.subTest(case=label), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                endpoint, recorded = _start_fake_surreal_http(self, delay_seconds=0.02)
                env = {**self._base_env(root, events=events), "MUSTER_SURREAL_ENDPOINT": endpoint}
                proc = subprocess.run(
                    [sys.executable, "-I", str(SCRIPT_PATH)],
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=30,
                    check=False,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(proc.stderr, "")
                self.assertRegex(
                    proc.stdout, r"archive-events: compacted task, note in \d+\.\d{2}s"
                )

                sql_queries = [r["query"] for r in recorded if r["path"] == "/sql"]
                self.assertEqual(
                    sql_queries,
                    ["ALTER TABLE task COMPACT;", "ALTER TABLE note COMPACT;"],
                )

                receipt_path = root / "exports" / ma.COMPACT_RECEIPT_FILENAME
                self.assertTrue(receipt_path.is_file())
                self.assertEqual(stat.S_IMODE(receipt_path.stat().st_mode), 0o600)
                receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
                self.assertEqual(receipt["tables"], ["task", "note"])
                self.assertGreaterEqual(receipt["duration_seconds"], 0.03)
                self.assertRegex(receipt["time"], r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$")

    def test_compaction_skipped_while_hourly_export_holds_lock(self) -> None:
        """If `muster-backup` holds `.backup.lock` past the lock-wait budget, compaction is
        skipped with a warning, archiving still succeeds, no SQL is sent, and `compaction.json`
        keeps the prior success timestamp while recording the skipped `last_attempt`."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            export_dir = root / "exports"
            export_dir.mkdir(mode=0o700)
            prior_receipt = {
                "time": "2026-11-01T00:05:00Z",
                "duration_seconds": 12.3,
                "tables": ["task", "note"],
            }
            receipt_path = export_dir / ma.COMPACT_RECEIPT_FILENAME
            receipt_path.write_text(json.dumps(prior_receipt) + "\n", encoding="utf-8")

            endpoint, recorded = _start_fake_surreal_http(self)
            env = {
                **self._base_env(root),
                "MUSTER_SURREAL_ENDPOINT": endpoint,
                "MUSTER_COMPACT_LOCK_WAIT": "0.1",
            }

            lock_path = export_dir / ma.BACKUP_LOCK_FILENAME
            lock_fd = os.open(lock_path, os.O_WRONLY | os.O_CREAT, 0o600)
            self.addCleanup(os.close, lock_fd)
            fcntl.flock(lock_fd, fcntl.LOCK_EX)
            try:
                proc = subprocess.run(
                    [sys.executable, "-I", str(SCRIPT_PATH)],
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=30,
                    check=False,
                )
            finally:
                fcntl.flock(lock_fd, fcntl.LOCK_UN)

            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("archive-events: archived 3 event(s)", proc.stdout)
            self.assertIn("warning: skipped table compaction: hourly export held", proc.stderr)
            self.assertEqual(recorded, [])
            saved = json.loads(receipt_path.read_text(encoding="utf-8"))
            self.assertEqual(saved["time"], prior_receipt["time"])
            self.assertEqual(saved["duration_seconds"], prior_receipt["duration_seconds"])
            self.assertEqual(saved["tables"], prior_receipt["tables"])
            self.assertEqual(saved["last_attempt"]["status"], "skipped")
            self.assertIn("hourly export held", saved["last_attempt"]["detail"])

    def test_compaction_retries_lock_and_succeeds_when_export_finishes(self) -> None:
        """If `muster-backup` releases `.backup.lock` within the wait budget, compaction
        acquires the lock on retry and runs instead of losing the month."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            export_dir = root / "exports"
            export_dir.mkdir(mode=0o700)
            endpoint, recorded = _start_fake_surreal_http(self)
            pass_file = root / "musterd.pass"
            pass_file.write_text("editor-pass-123\n", encoding="utf-8")
            os.chmod(pass_file, 0o600)

            lock_path = export_dir / ma.BACKUP_LOCK_FILENAME
            lock_fd = os.open(lock_path, os.O_WRONLY | os.O_CREAT, 0o600)
            self.addCleanup(os.close, lock_fd)
            fcntl.flock(lock_fd, fcntl.LOCK_EX)

            def release_soon() -> None:
                time.sleep(0.12)
                fcntl.flock(lock_fd, fcntl.LOCK_UN)

            releaser = threading.Thread(target=release_soon, daemon=True)
            releaser.start()

            cfg = ma.Config(
                export_dir=export_dir,
                age_recipient=FAKE_RECIPIENT,
                musterd_bin="unused",
                age_bin="unused",
                zstd_bin="unused",
                batch_size=100,
                musterd_config=None,
                direct=False,
                compact=True,
                surreal_endpoint=endpoint,
                compact_pass_file=pass_file,
                compact_lock_wait=2.0,
            )
            result = ma.run_compaction(cfg, lock_retry_interval=0.05)
            releaser.join(timeout=5.0)
            self.assertEqual(result["status"], "ok")
            sql_queries = [r["query"] for r in recorded if r["path"] == "/sql"]
            self.assertEqual(
                sql_queries,
                ["ALTER TABLE task COMPACT;", "ALTER TABLE note COMPACT;"],
            )
            saved = json.loads(
                (export_dir / ma.COMPACT_RECEIPT_FILENAME).read_text(encoding="utf-8")
            )
            self.assertIsInstance(saved["time"], str)
            self.assertNotIn("last_attempt", saved)

    def test_first_compaction_failure_writes_receipt_and_later_success_clears_it(self) -> None:
        """When the very first compaction attempt fails, `compaction.json` records `time: null`
        and `last_attempt` so `muster doctor` warns instead of staying silent; a subsequent
        successful archive run clears `last_attempt`."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = self._base_env(root, events={"cutoff": "2025-12-09T02:00:00Z", "events": []})
            env["MUSTER_SURREAL_ENDPOINT"] = "http://127.0.0.1:1"
            failed = subprocess.run(
                [sys.executable, "-I", str(SCRIPT_PATH)],
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(failed.returncode, 0, failed.stderr)
            self.assertIn("archive-events: warning: table compaction failed:", failed.stderr)
            receipt_path = root / "exports" / ma.COMPACT_RECEIPT_FILENAME
            first_receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
            self.assertIsNone(first_receipt["time"])
            self.assertEqual(first_receipt["last_attempt"]["status"], "failed")
            self.assertIn("cannot reach SurrealDB", first_receipt["last_attempt"]["detail"])

            endpoint, _ = _start_fake_surreal_http(self)
            env["MUSTER_SURREAL_ENDPOINT"] = endpoint
            recovered = subprocess.run(
                [sys.executable, "-I", str(SCRIPT_PATH)],
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(recovered.returncode, 0, recovered.stderr)
            self.assertEqual(recovered.stderr, "")
            second_receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
            self.assertIsInstance(second_receipt["time"], str)
            self.assertEqual(second_receipt["tables"], ["task", "note"])
            self.assertNotIn("last_attempt", second_receipt)

    def test_hourly_backup_waits_while_compaction_holds_lock(self) -> None:
        """Compaction and `muster-backup` share `.backup.lock`: a backup started while
        compaction is running waits for compaction to finish rather than overlapping it."""
        loader = SourceFileLoader("muster_backup_lock_test", str(BACKUP_DIR / "muster-backup"))
        spec = spec_from_loader(loader.name, loader)
        assert spec is not None
        mb = module_from_spec(spec)
        sys.modules[loader.name] = mb
        loader.exec_module(mb)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            export_dir = root / "exports"
            export_dir.mkdir(mode=0o700)
            started = threading.Event()
            release = threading.Event()
            self.addCleanup(release.set)
            endpoint, _ = _start_fake_surreal_http(self, on_sql=started, release_sql=release)
            pass_file = root / "musterd.pass"
            pass_file.write_text("editor-pass-123\n", encoding="utf-8")
            os.chmod(pass_file, 0o600)

            cfg = ma.Config(
                export_dir=export_dir,
                age_recipient=FAKE_RECIPIENT,
                musterd_bin="unused",
                age_bin="unused",
                zstd_bin="unused",
                batch_size=100,
                musterd_config=None,
                direct=False,
                compact=True,
                surreal_endpoint=endpoint,
                compact_pass_file=pass_file,
            )

            compact_result: list[dict[str, object]] = []

            def run_c() -> None:
                compact_result.append(ma.run_compaction(cfg))

            c_thread = threading.Thread(target=run_c, daemon=True)
            c_thread.start()
            self.assertTrue(started.wait(timeout=10.0), "compaction never reached /sql")

            backup_entered = threading.Event()
            receipt = export_dir / ma.COMPACT_RECEIPT_FILENAME
            backup_saw_receipt: list[bool] = []
            backup_cfg = mb.Config(
                export_dir=export_dir,
                age_recipient="",
                retention_hourly=48,
                retention_daily=30,
                surreal_endpoint=endpoint,
                surreal_bin="unused",
                musterd_bin="unused",
                muster_bin="unused",
                age_bin="unused",
                zstd_bin="unused",
                pass_file=pass_file,
                daily_jsonl=False,
                encrypt=False,
            )

            def fake_locked(*_args: object, **_kwargs: object) -> dict[str, object]:
                # The receipt is the last thing compaction does under the lock. That its thread has
                # returned proves nothing: it lets go of the lock first, and a backup may start then.
                backup_saw_receipt.append(receipt.exists())
                backup_entered.set()
                return {"file": "ok"}

            with mock.patch.object(mb, "_back_up_locked", side_effect=fake_locked):
                b_thread = threading.Thread(
                    target=mb.run_backup, args=(backup_cfg,), daemon=True
                )
                b_thread.start()
                # Backup must stay blocked while compaction still holds `.backup.lock`.
                self.assertFalse(backup_entered.wait(timeout=0.2))
                self.assertFalse(receipt.exists(), "compaction ended before it was let go")
                release.set()
                c_thread.join(timeout=10.0)
                b_thread.join(timeout=10.0)

            self.assertEqual(compact_result[0]["status"], "ok")
            self.assertEqual(backup_saw_receipt, [True])

    def test_compaction_failure_warns_without_failing_archive_run(self) -> None:
        """Every compaction failure (including unopenable `.backup.lock` and non-OSError
        `http.client` faults) logs a warning with no traceback and never leaks the password,
        keeps any earlier successful timestamp in `compaction.json` alongside `last_attempt`,
        and still exits 0 once archiving succeeded."""
        cases: list[tuple[str, dict[str, object] | None, object, str]] = [
            ("sql_error", {"fail_table": "note"}, None, "ALTER TABLE note COMPACT failed"),
            ("auth_error", {"signin_status": 403}, None, "failed with HTTP 403"),
            ("unreachable", None, "http://127.0.0.1:1", "cannot reach SurrealDB"),
            ("missing_pass", {}, "missing_pass", "cannot open password file"),
            ("bad_pass_mode", {}, "bad_pass_mode", "has mode 0644"),
            ("ws_endpoint", {}, "ws://127.0.0.1:8000", "must use http://"),
            (
                "http_userinfo",
                None,
                "http://musterd:url-secret-789@127.0.0.1:8000",
                "http://<redacted>@127.0.0.1:8000",
            ),
            (
                "https_userinfo",
                None,
                "https://musterd:url-secret-789@127.0.0.1:8000",
                "https://<redacted>@127.0.0.1:8000",
            ),
            (
                "userinfo_at_in_pass",
                None,
                "http://musterd:p@ss-secret-789@127.0.0.1:8000",
                "http://<redacted>@127.0.0.1:8000",
            ),
            (
                "userinfo_space_in_pass",
                None,
                "http://musterd:url secret 789@127.0.0.1:8000",
                "http://<redacted>@127.0.0.1:8000",
            ),
            (
                "userinfo_slash_in_pass",
                None,
                "http://musterd:p/url-secret-789@127.0.0.1:8000",
                "http://<redacted>@127.0.0.1:8000",
            ),
            (
                "userinfo_question_in_pass",
                None,
                "http://musterd:p?url-secret-789@127.0.0.1:8000",
                "http://<redacted>@127.0.0.1:8000",
            ),
            (
                "userinfo_hash_in_pass",
                None,
                "http://musterd:p#url-secret-789@127.0.0.1:8000",
                "http://<redacted>@127.0.0.1:8000",
            ),
            ("lock_is_dir", {}, "lock_is_dir", "IsADirectoryError"),
            ("host_space", None, "http://127.0.0.1 :8000", "InvalidURL"),
            (
                "truncated_reply",
                None,
                ("raw_tcp", b"HTTP/1.1 200 OK\r\nContent-Length: 200\r\nConnection: close\r\n\r\n{\"tok"),
                "IncompleteRead",
            ),
            (
                "bad_status_line",
                None,
                ("raw_tcp", b"NOT-HTTP\r\n\r\n"),
                "BadStatusLine",
            ),
        ]
        if os.geteuid() != 0:
            cases.append(("lock_unwritable", {}, "lock_unwritable", "PermissionError"))

        for name, server_kw, override, expected_msg in cases:
            with self.subTest(case=name), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                export_dir = root / "exports"
                export_dir.mkdir(mode=0o700)
                prior = {
                    "time": "2026-11-01T00:05:00Z",
                    "duration_seconds": 9.5,
                    "tables": ["task", "note"],
                }
                receipt_path = export_dir / ma.COMPACT_RECEIPT_FILENAME
                receipt_path.write_text(json.dumps(prior) + "\n", encoding="utf-8")

                env = self._base_env(root)
                if server_kw is not None:
                    endpoint, _ = _start_fake_surreal_http(self, **server_kw)
                    env["MUSTER_SURREAL_ENDPOINT"] = endpoint
                if override == "missing_pass":
                    Path(env["MUSTER_COMPACT_PASS_FILE"]).unlink()
                elif override == "bad_pass_mode":
                    os.chmod(env["MUSTER_COMPACT_PASS_FILE"], 0o644)
                elif override == "lock_is_dir":
                    (export_dir / ma.BACKUP_LOCK_FILENAME).mkdir()
                elif override == "lock_unwritable":
                    lock_path = export_dir / ma.BACKUP_LOCK_FILENAME
                    lock_path.write_text("", encoding="utf-8")
                    os.chmod(lock_path, 0o000)
                elif isinstance(override, tuple) and override[0] == "raw_tcp":
                    env["MUSTER_SURREAL_ENDPOINT"] = _start_raw_tcp_server(self, override[1])
                elif isinstance(override, str):
                    env["MUSTER_SURREAL_ENDPOINT"] = override

                try:
                    proc = subprocess.run(
                        [sys.executable, "-I", str(SCRIPT_PATH)],
                        env=env,
                        capture_output=True,
                        text=True,
                        timeout=30,
                        check=False,
                    )
                finally:
                    if override == "lock_unwritable":
                        os.chmod(export_dir / ma.BACKUP_LOCK_FILENAME, 0o600)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertNotIn("Traceback", proc.stderr)
                self.assertIn("archive-events: archived 3 event(s)", proc.stdout)
                self.assertIn("archive-events: warning: table compaction failed:", proc.stderr)
                self.assertIn(expected_msg, proc.stderr)
                for secret in (
                    "editor-pass-123",
                    "url-secret-789",
                    "p@ss-secret-789",
                    "url secret 789",
                ):
                    self.assertNotIn(secret, proc.stderr)
                receipt_text = receipt_path.read_text(encoding="utf-8")
                for secret in (
                    "editor-pass-123",
                    "url-secret-789",
                    "p@ss-secret-789",
                    "url secret 789",
                ):
                    self.assertNotIn(secret, receipt_text)
                saved = json.loads(receipt_text)
                self.assertEqual(saved["time"], prior["time"])
                self.assertEqual(saved["duration_seconds"], prior["duration_seconds"])
                self.assertEqual(saved["tables"], prior["tables"])
                self.assertEqual(saved["last_attempt"]["status"], "failed")
                self.assertIn(expected_msg, saved["last_attempt"]["detail"])

    def test_compaction_timeout_warns_skips_second_table_and_releases_lock(self) -> None:
        """`MUSTER_COMPACT_TIMEOUT` bounds each table's `/sql` call: a hung server times out
        promptly, warns without failing the archive run, skips the remaining table, records
        `last_attempt` in `compaction.json`, and releases `.backup.lock`."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            started = threading.Event()
            release = threading.Event()
            self.addCleanup(release.set)
            endpoint, recorded = _start_fake_surreal_http(
                self, on_sql=started, release_sql=release
            )
            env = {
                **self._base_env(root),
                "MUSTER_SURREAL_ENDPOINT": endpoint,
                "MUSTER_COMPACT_TIMEOUT": "0.25",
            }
            t0 = time.monotonic()
            proc = subprocess.run(
                [sys.executable, "-I", str(SCRIPT_PATH)],
                env=env,
                capture_output=True,
                text=True,
                timeout=10,
                check=False,
            )
            elapsed = time.monotonic() - t0
            self.assertTrue(started.is_set(), "compaction never reached /sql")
            self.assertLess(elapsed, 5.0, "MUSTER_COMPACT_TIMEOUT was not enforced")
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertNotIn("Traceback", proc.stderr)
            self.assertIn("archive-events: archived 3 event(s)", proc.stdout)
            self.assertIn("did not answer within 0.25s", proc.stderr)
            sql_queries = [r["query"] for r in recorded if r["path"] == "/sql"]
            self.assertEqual(sql_queries, ["ALTER TABLE task COMPACT;"])

            receipt = json.loads(
                (root / "exports" / ma.COMPACT_RECEIPT_FILENAME).read_text(encoding="utf-8")
            )
            self.assertIsNone(receipt["time"])
            self.assertEqual(receipt["last_attempt"]["status"], "failed")
            self.assertIn("did not answer within 0.25s", receipt["last_attempt"]["detail"])

            lock_fd = os.open(root / "exports" / ma.BACKUP_LOCK_FILENAME, os.O_WRONLY)
            try:
                fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                fcntl.flock(lock_fd, fcntl.LOCK_UN)
            finally:
                os.close(lock_fd)

    def test_credentials_directory_and_config_flags(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cred_dir = root / "creds"
            cred_dir.mkdir(mode=0o700)
            cred_pass = cred_dir / "musterd.pass"
            cred_pass.write_text("cred-secret-456\n", encoding="utf-8")
            os.chmod(cred_pass, 0o400)

            cfg = ma.load_config(
                {
                    "HOME": str(root),
                    "MUSTER_AGE_RECIPIENT": FAKE_RECIPIENT,
                    "CREDENTIALS_DIRECTORY": str(cred_dir),
                }
            )
            self.assertTrue(cfg.compact)
            self.assertIsNone(cfg.compact_config_error)
            self.assertEqual(cfg.compact_pass_file, cred_pass)
            self.assertEqual(ma.read_password_file(cred_pass), "cred-secret-456")

            # Bad compaction settings warn and skip compaction only; they never stop archiving.
            bad_cases = (
                ("compact_on", {"MUSTER_COMPACT": "on"}, "MUSTER_COMPACT must be 0 or 1"),
                ("compact_empty", {"MUSTER_COMPACT": ""}, "MUSTER_COMPACT must be 0 or 1"),
                (
                    "timeout_suffix",
                    {"MUSTER_COMPACT_TIMEOUT": "10m"},
                    "MUSTER_COMPACT_TIMEOUT must be a positive number",
                ),
                (
                    "timeout_empty",
                    {"MUSTER_COMPACT_TIMEOUT": ""},
                    "MUSTER_COMPACT_TIMEOUT must be a positive number",
                ),
                (
                    "timeout_zero",
                    {"MUSTER_COMPACT_TIMEOUT": "0"},
                    "MUSTER_COMPACT_TIMEOUT must be > 0",
                ),
                (
                    "lock_wait_negative",
                    {"MUSTER_COMPACT_LOCK_WAIT": "-1"},
                    "MUSTER_COMPACT_LOCK_WAIT must be >= 0",
                ),
            )
            for label, bad_env, expected_msg in bad_cases:
                with self.subTest(case=label), tempfile.TemporaryDirectory() as case_tmp:
                    case_root = Path(case_tmp)
                    endpoint, recorded = _start_fake_surreal_http(self)
                    env = {
                        **self._base_env(case_root),
                        "MUSTER_SURREAL_ENDPOINT": endpoint,
                        **bad_env,
                    }
                    proc = subprocess.run(
                        [sys.executable, "-I", str(SCRIPT_PATH)],
                        env=env,
                        capture_output=True,
                        text=True,
                        timeout=30,
                        check=False,
                    )
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    self.assertNotIn("Traceback", proc.stderr)
                    self.assertIn("archive-events: archived 3 event(s)", proc.stdout)
                    self.assertIn("archive-events: warning: table compaction failed:", proc.stderr)
                    self.assertIn(expected_msg, proc.stderr)
                    self.assertEqual(recorded, [])
                    receipt = json.loads(
                        (case_root / "exports" / ma.COMPACT_RECEIPT_FILENAME).read_text(
                            encoding="utf-8"
                        )
                    )
                    self.assertIsNone(receipt["time"])
                    self.assertEqual(receipt["last_attempt"]["status"], "failed")
                    self.assertIn(expected_msg, receipt["last_attempt"]["detail"])

            # --no-compact disables compaction cleanly even with invalid compaction env vars.
            endpoint, recorded = _start_fake_surreal_http(self)
            env = {
                **self._base_env(root),
                "MUSTER_SURREAL_ENDPOINT": endpoint,
                "MUSTER_COMPACT": "on",
                "MUSTER_COMPACT_TIMEOUT": "10m",
            }
            proc = subprocess.run(
                [sys.executable, "-I", str(SCRIPT_PATH), "--no-compact"],
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(proc.stderr, "")
            self.assertEqual(recorded, [])
            self.assertFalse((root / "exports" / ma.COMPACT_RECEIPT_FILENAME).exists())

    def test_sigterm_during_compaction_stops_cleanly_and_releases_lock(self) -> None:
        for case, prior in (
            ("first_run", None),
            (
                "after_prior_success",
                {
                    "time": "2026-11-01T00:05:00Z",
                    "duration_seconds": 11.2,
                    "tables": ["task", "note"],
                },
            ),
        ):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                export_dir = root / "exports"
                export_dir.mkdir(mode=0o700)
                receipt_path = export_dir / ma.COMPACT_RECEIPT_FILENAME
                if prior is not None:
                    receipt_path.write_text(json.dumps(prior) + "\n", encoding="utf-8")

                started = threading.Event()
                release = threading.Event()
                self.addCleanup(release.set)
                endpoint, _ = _start_fake_surreal_http(self, on_sql=started, release_sql=release)
                env = {
                    **self._base_env(
                        root, events={"cutoff": "2025-12-09T02:00:00Z", "events": []}
                    ),
                    "MUSTER_SURREAL_ENDPOINT": endpoint,
                }
                proc = subprocess.Popen(
                    [sys.executable, "-I", str(SCRIPT_PATH)],
                    env=env,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                )
                self.addCleanup(proc.kill)
                self.assertTrue(started.wait(timeout=15.0), "compaction never reached /sql")
                proc.send_signal(signal.SIGTERM)
                _, stderr = proc.communicate(timeout=15.0)
                self.assertEqual(proc.returncode, 128 + signal.SIGTERM, stderr)
                self.assertIn("archive-events: stopped by SIGTERM", stderr)
                self.assertTrue(receipt_path.is_file())
                self.assertEqual(stat.S_IMODE(receipt_path.stat().st_mode), 0o600)
                saved = json.loads(receipt_path.read_text(encoding="utf-8"))
                if prior is None:
                    self.assertIsNone(saved["time"])
                else:
                    self.assertEqual(saved["time"], prior["time"])
                    self.assertEqual(saved["duration_seconds"], prior["duration_seconds"])
                    self.assertEqual(saved["tables"], prior["tables"])
                self.assertEqual(saved["last_attempt"]["status"], "stopped")
                self.assertEqual(saved["last_attempt"]["detail"], "signal SIGTERM")

                # `.backup.lock` must be released so the next hourly backup is not blocked.
                lock_fd = os.open(export_dir / ma.BACKUP_LOCK_FILENAME, os.O_WRONLY)
                try:
                    fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    fcntl.flock(lock_fd, fcntl.LOCK_UN)
                finally:
                    os.close(lock_fd)

    def test_real_surreal_compact_leaves_schema_and_change_feeds_unchanged(self) -> None:
        """Runs real SurrealDB 4.0.1 with production's SurrealKV flags and checks that
        `archive-events`'s compaction as `musterd` succeeds, logs duration, leaves
        `INFO FOR DB/TABLE` unchanged, and writes nothing to the `task` or `event` feeds."""
        surreal_bin = _resolve_surreal_bin()
        if not surreal_bin:
            if os.environ.get("MUSTER_REQUIRE_SURREAL") == "1":
                self.fail("MUSTER_REQUIRE_SURREAL=1 but surreal binary not found")
            self.skipTest("surreal binary not found (set MUSTER_REQUIRE_SURREAL=1 to fail)")

        with tempfile.TemporaryDirectory(prefix="muster-compact-live-") as tmp:
            root = Path(tmp)
            data_dir = root / "surreal"
            port = _free_muster_port()
            endpoint = f"http://127.0.0.1:{port}"
            env = {k: v for k, v in os.environ.items() if not k.startswith("SURREAL_")}
            env["SURREAL_USER"] = "root"
            env["SURREAL_PASS"] = "root-compact-pass"
            server = subprocess.Popen(
                [
                    surreal_bin,
                    "start",
                    "--bind",
                    f"127.0.0.1:{port}",
                    "--log",
                    "warn",
                    "--no-defaults",
                    "--deny-net",
                    "--deny-scripting",
                    "--deny-arbitrary-query=guest,record",
                    "--deny-http=mcp,graphql,gql,key,signup,api,bucket",
                    f"surrealkv://{data_dir}?sync=every&block_cache_capacity=134217728&max_memtable_size=67108864",
                ],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )

            def stop_server() -> None:
                if server.poll() is None:
                    server.terminate()
                    try:
                        server.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        server.kill()
                        server.wait()

            self.addCleanup(stop_server)

            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            deadline = time.monotonic() + 30.0
            while True:
                try:
                    with opener.open(f"{endpoint}/health", timeout=1.0):
                        break
                except Exception:
                    if time.monotonic() >= deadline:
                        self.fail("scratch SurrealDB did not become healthy")
                    time.sleep(0.1)

            def raw_sql(token: str, query: str, ns: str | None = None, db: str | None = None):
                headers = {
                    "Accept": "application/json",
                    "Content-Type": "text/plain",
                    "Authorization": f"Bearer {token}",
                }
                if ns:
                    headers["Surreal-NS"] = ns
                if db:
                    headers["Surreal-DB"] = db
                req = urllib.request.Request(
                    f"{endpoint}/sql", data=query.encode("utf-8"), headers=headers, method="POST"
                )
                with opener.open(req, timeout=30.0) as resp:
                    return json.loads(resp.read().decode("utf-8"))

            root_tok = json.loads(
                ma._http_request(
                    f"{endpoint}/signin",
                    headers={"Accept": "application/json", "Content-Type": "application/json"},
                    body=json.dumps({"user": "root", "pass": "root-compact-pass"}).encode("utf-8"),
                ).decode("utf-8")
            )["token"]
            setup = raw_sql(
                root_tok,
                """
                DEFINE NAMESPACE muster;
                USE NS muster;
                DEFINE DATABASE main STRICT;
                USE DB main;
                DEFINE USER musterd ON DATABASE PASSWORD 'editor-pass-123' ROLES EDITOR DURATION FOR TOKEN 1h, FOR SESSION NONE;
                DEFINE USER muster_backup ON DATABASE PASSWORD 'viewer-pass-123' ROLES VIEWER DURATION FOR TOKEN 1h, FOR SESSION NONE;
                DEFINE ANALYZER words TOKENIZERS blank, class FILTERS lowercase, snowball(english);
                DEFINE TABLE task TYPE NORMAL SCHEMAFULL CHANGEFEED 4w2d PERMISSIONS NONE;
                DEFINE FIELD title ON task TYPE string PERMISSIONS FULL;
                DEFINE INDEX task_title ON task FIELDS title FULLTEXT ANALYZER words BM25;
                DEFINE TABLE note TYPE NORMAL SCHEMAFULL PERMISSIONS NONE;
                DEFINE FIELD body ON note TYPE string PERMISSIONS FULL;
                DEFINE INDEX note_text ON note FIELDS body FULLTEXT ANALYZER words BM25;
                DEFINE TABLE event TYPE NORMAL SCHEMAFULL CHANGEFEED 4w2d PERMISSIONS NONE;
                CREATE task:['p', 1] SET title = 'compactable title';
                CREATE note:1 SET body = 'compactable note';
                """,
            )
            self.assertTrue(all(s.get("status") == "OK" for s in setup), setup)

            ed_tok = ma._signin_editor(endpoint, "musterd", "editor-pass-123")
            vw_tok = ma._signin_editor(endpoint, "muster_backup", "viewer-pass-123")

            info_before = raw_sql(
                ed_tok,
                "INFO FOR DB; INFO FOR TABLE task; INFO FOR TABLE note;",
                "muster",
                "main",
            )
            feed_before = raw_sql(
                vw_tok,
                "SHOW CHANGES FOR TABLE task SINCE 0 LIMIT 1000; SHOW CHANGES FOR TABLE event SINCE 0 LIMIT 1000;",
                "muster",
                "main",
            )

            proc_env = {
                **self._base_env(root, events={"cutoff": "2025-12-09T02:00:00Z", "events": []}),
                "MUSTER_SURREAL_ENDPOINT": endpoint,
            }
            proc = subprocess.run(
                [sys.executable, "-I", str(SCRIPT_PATH)],
                env=proc_env,
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(proc.stderr, "")
            self.assertRegex(proc.stdout, r"archive-events: compacted task, note in \d+\.\d{2}s")

            receipt = json.loads(
                (root / "exports" / ma.COMPACT_RECEIPT_FILENAME).read_text(encoding="utf-8")
            )
            self.assertEqual(receipt["tables"], ["task", "note"])
            self.assertGreaterEqual(receipt["duration_seconds"], 0.0)

            info_after = raw_sql(
                ed_tok,
                "INFO FOR DB; INFO FOR TABLE task; INFO FOR TABLE note;",
                "muster",
                "main",
            )
            feed_after = raw_sql(
                vw_tok,
                "SHOW CHANGES FOR TABLE task SINCE 0 LIMIT 1000; SHOW CHANGES FOR TABLE event SINCE 0 LIMIT 1000;",
                "muster",
                "main",
            )
            self.assertEqual(
                [s["result"] for s in info_before], [s["result"] for s in info_after]
            )
            self.assertEqual(
                [s["result"] for s in feed_before], [s["result"] for s in feed_after]
            )


if __name__ == "__main__":
    unittest.main()
