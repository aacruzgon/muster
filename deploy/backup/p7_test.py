#!/usr/bin/env python3
"""Tests of p7-backup. The PC is a local directory behind a stand-in `ssh`, the keychain a
stand-in `security`, and `musterd` a script that records what restore-test was given; `age`
and `zstd` are the real ones.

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
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "p7-backup"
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

        # `ssh [options] host command`: the command runs in the PC's home, unless it's down.
        ssh = script(
            self.root / "ssh",
            f'for last; do :; done\n[ -e "{self.root}/pc-down" ] && '
            '{ echo "connect timed out" >&2; exit 255; }\n'
            f'cd "{self.pc}" && exec sh -c "$last"',
        )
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
            "MUSTER_P7_SSH_BIN": str(ssh),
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

    def test_a_missing_keychain_item_fails_the_drill(self) -> None:
        (self.root / "keychain").unlink()

        done = self.drill("2026-12-09T08:00:00Z", 0)

        self.assertEqual(done.returncode, 1)
        self.assertIn("can't read the keychain item", self.receipt()["drill"]["detail"])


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


class PlistTests(unittest.TestCase):
    def test_runs_at_3_and_every_hour(self) -> None:
        plist = plistlib.loads(PLIST.read_bytes())
        self.assertEqual(plist["Label"], "com.alancruz.muster-backup")
        self.assertEqual(plist["StartCalendarInterval"], {"Hour": p7.COPY_HOUR, "Minute": 0})
        self.assertEqual(plist["StartInterval"], 3600)
        self.assertEqual(plist["ProgramArguments"][-1], "run")
        self.assertNotIn("KeepAlive", plist)

    @unittest.skipUnless(shutil.which("plutil"), "plutil is macOS's")
    def test_plutil_accepts_it(self) -> None:
        subprocess.run(["plutil", "-lint", str(PLIST)], check=True, capture_output=True)


if __name__ == "__main__":
    unittest.main()
