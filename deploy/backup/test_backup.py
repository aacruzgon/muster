#!/usr/bin/env python3
"""Tests for deploy/backup/muster-backup and deploy/systemd/muster-backup.* (roadmap B1)."""

from __future__ import annotations

from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import json
import os
from pathlib import Path
import random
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
import urllib.error
import urllib.request

BACKUP_DIR = Path(__file__).resolve().parent
REPO_ROOT = BACKUP_DIR.parent.parent
SCRIPT_PATH = BACKUP_DIR / "muster-backup"
SERVICE_UNIT = REPO_ROOT / "deploy" / "systemd" / "muster-backup.service"
TIMER_UNIT = REPO_ROOT / "deploy" / "systemd" / "muster-backup.timer"


def load_backup_module():
    loader = SourceFileLoader("muster_backup", str(SCRIPT_PATH))
    spec = spec_from_loader(loader.name, loader)
    assert spec is not None
    mod = module_from_spec(spec)
    sys.modules[loader.name] = mod
    loader.exec_module(mod)
    return mod


mb = load_backup_module()

FAKE_RECIPIENT = "age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p"


def resolve_tool(env_var: str, default_name: str, extra_paths: list[Path] | None = None) -> str | None:
    explicit = os.environ.get(env_var, "").strip()
    if explicit:
        return explicit if Path(explicit).is_file() else None
    for path in extra_paths or []:
        if path.is_file():
            return str(path)
    return shutil.which(default_name)


def resolve_age_tools() -> tuple[str, str] | None:
    age = resolve_tool("MUSTER_AGE_BIN", "age")
    keygen = resolve_tool("MUSTER_AGE_KEYGEN_BIN", "age-keygen")
    if age and keygen:
        return age, keygen
    if os.environ.get("MUSTER_REQUIRE_AGE") == "1":
        raise AssertionError("MUSTER_REQUIRE_AGE=1 but age / age-keygen not found")
    return None


def resolve_surreal_and_musterd() -> tuple[str, str] | None:
    surreal = resolve_tool(
        "MUSTER_SURREAL_BIN",
        "surreal",
        [
            Path("/opt/muster/surreal-4.0.1"),
            Path.home() / ".local" / "opt" / "surreal-4.0.1" / "surreal",
        ],
    )
    musterd = resolve_tool(
        "MUSTER_MUSTERD_BIN",
        "musterd",
        [
            REPO_ROOT / "target" / "debug" / "musterd",
            REPO_ROOT / "target" / "release" / "musterd",
        ],
    )
    if surreal and musterd:
        return surreal, musterd
    if os.environ.get("MUSTER_REQUIRE_SURREAL") == "1":
        raise AssertionError(
            f"MUSTER_REQUIRE_SURREAL=1 but missing binaries: surreal={surreal!r}, musterd={musterd!r}"
        )
    return None


def make_age_keypair(keygen_bin: str, dest: Path) -> tuple[Path, str]:
    proc = subprocess.run(
        [keygen_bin, "-o", str(dest)],
        capture_output=True,
        text=True,
        check=True,
    )
    os.chmod(dest, 0o600)
    recipient = ""
    for line in dest.read_text(encoding="utf-8").splitlines():
        if line.startswith("# public key: "):
            recipient = line.split(": ", 1)[1].strip()
            break
    if not recipient:
        for line in (proc.stderr or "").splitlines():
            if line.startswith("Public key: "):
                recipient = line.split(": ", 1)[1].strip()
                break
    # age-keygen's default is a post-quantum key from 1.4.0 on, and backups use one.
    assert recipient.startswith("age1pq1"), (
        f"expected a post-quantum key, which age-keygen 1.4.0 or later makes: {recipient[:20]!r}"
    )
    return dest, recipient


def decrypt_and_decompress(
    ciphertext: Path,
    *,
    identity: Path,
    age_bin: str,
    zstd_bin: str,
) -> subprocess.CompletedProcess[bytes]:
    age_proc = subprocess.run(
        [age_bin, "-d", "-i", str(identity), str(ciphertext)],
        capture_output=True,
        check=False,
    )
    if age_proc.returncode != 0:
        return age_proc
    return subprocess.run(
        [zstd_bin, "-d", "-q", "-c"],
        input=age_proc.stdout,
        capture_output=True,
        check=False,
    )


class PasswordAndConfigTests(unittest.TestCase):
    def test_password_file_rules(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "backup.pass"
            # Valid with single LF or CRLF or no newline.
            for raw, want in [
                (b"s3cret-pass", "s3cret-pass"),
                (b"s3cret-pass\n", "s3cret-pass"),
                (b"s3cret-pass\r\n", "s3cret-pass"),
            ]:
                p.write_bytes(raw)
                os.chmod(p, 0o600)
                self.assertEqual(mb.read_password_file(p), want)

            # Mode 0400 (as systemd LoadCredential provides) is accepted.
            os.chmod(p, 0o400)
            self.assertEqual(mb.read_password_file(p), "s3cret-pass")

            # Group-readable or world-readable is refused.
            os.chmod(p, 0o640)
            with self.assertRaises(mb.BackupError):
                mb.read_password_file(p)
            os.chmod(p, 0o600)

            # Empty, double newline, bare CR, tab, NUL, non-UTF8 are all refused.
            for bad in [
                b"",
                b"\n",
                b"secret\n\n",
                b"sec\rret\n",
                b"sec\tret\n",
                b"sec\x00ret\n",
                b"\xff\xfe",
            ]:
                p.write_bytes(bad)
                with self.assertRaises(mb.BackupError, msg=f"accepted {bad!r}"):
                    mb.read_password_file(p)

    def test_config_validation(self) -> None:
        base_env = {
            "HOME": "/tmp/fakehome",
            "MUSTER_AGE_RECIPIENT": FAKE_RECIPIENT,
            "CREDENTIALS_DIRECTORY": "/run/user/1000/credentials/muster-backup.service",
        }
        cfg = mb.load_config(base_env)
        self.assertEqual(cfg.retention_hourly, 48)
        self.assertEqual(cfg.retention_daily, 30)
        self.assertEqual(cfg.surreal_endpoint, "http://127.0.0.1:8000")
        self.assertEqual(
            cfg.pass_file,
            Path("/run/user/1000/credentials/muster-backup.service/backup.pass"),
        )

        # ws:// endpoint is refused (P0.3).
        with self.assertRaises(mb.BackupError):
            mb.load_config({**base_env, "MUSTER_SURREAL_ENDPOINT": "ws://127.0.0.1:8000"})

        # Private key in recipient is refused.
        with self.assertRaises(mb.BackupError):
            mb.load_config({**base_env, "MUSTER_AGE_RECIPIENT": "AGE-SECRET-KEY-1QQQQQQQQ"})

        # Non-positive retention is refused.
        with self.assertRaises(mb.BackupError):
            mb.load_config({**base_env, "MUSTER_RETENTION_HOURLY": "0"})
        with self.assertRaises(mb.BackupError):
            mb.load_config({**base_env, "MUSTER_RETENTION_DAILY": "-5"})

    def test_token_redaction(self) -> None:
        tok = "a1b2c3d4" * 8
        self.assertEqual(
            mb.redact_tokens(f"token '{tok}' leaked"),
            "token '<redacted>' leaked",
        )
        self.assertEqual(mb.redact_tokens("short deadbeef"), "short deadbeef")


class EncryptionTests(unittest.TestCase):
    def test_zstd_and_age_round_trip_and_wrong_key_failure(self) -> None:
        tools = resolve_age_tools()
        if tools is None:
            self.skipTest("age / age-keygen not installed (set MUSTER_REQUIRE_AGE=1 to fail)")
        age_bin, keygen_bin = tools
        zstd_bin = resolve_tool("MUSTER_ZSTD_BIN", "zstd")
        assert zstd_bin is not None, "zstd must be installed"

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            right_key, recipient = make_age_keypair(keygen_bin, tmp_path / "right.key")
            wrong_key, _ = make_age_keypair(keygen_bin, tmp_path / "wrong.key")

            self.assertEqual(mb.validate_recipient(recipient), recipient)
            mb.check_age_can_encrypt(age_bin, recipient)

            plaintext = tmp_path / "export.surql"
            sample = (
                "OPTION IMPORT;\n"
                "DEFINE DATABASE OVERWRITE $session.db STRICT COMPATIBILITY 4;\n"
                "CREATE task:['uwb', 1] SET title = 'Encrypt me';\n"
            ).encode("utf-8")
            plaintext.write_bytes(sample)

            encrypted = tmp_path / "export.surql.zst.age"
            digest = mb.compress_and_encrypt(
                plaintext,
                encrypted,
                recipient=recipient,
                zstd_bin=zstd_bin,
                age_bin=age_bin,
            )
            self.assertEqual(digest, mb.sha256_file(encrypted))
            self.assertEqual(stat.S_IMODE(encrypted.stat().st_mode), 0o600)
            self.assertNotIn(b"Encrypt me", encrypted.read_bytes())
            self.assertIn(b"\n-> mlkem768x25519 ", encrypted.read_bytes())

            # Right key round-trips byte for byte.
            ok = decrypt_and_decompress(
                encrypted, identity=right_key, age_bin=age_bin, zstd_bin=zstd_bin
            )
            self.assertEqual(ok.returncode, 0, ok.stderr.decode("utf-8", errors="replace"))
            self.assertEqual(ok.stdout, sample)

            # Wrong key fails loudly.
            bad = decrypt_and_decompress(
                encrypted, identity=wrong_key, age_bin=age_bin, zstd_bin=zstd_bin
            )
            self.assertNotEqual(bad.returncode, 0)
            self.assertEqual(bad.stdout, b"")

    def test_encrypt_pipeline_propagates_tool_failure(self) -> None:
        zstd_bin = resolve_tool("MUSTER_ZSTD_BIN", "zstd")
        assert zstd_bin is not None, "zstd must be installed"
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            src = tmp_path / "in.surql"
            src.write_text("OPTION IMPORT;\n", encoding="utf-8")
            dest = tmp_path / "out.surql.zst.age"
            with self.assertRaises(mb.BackupError):
                mb.compress_and_encrypt(
                    src,
                    dest,
                    recipient=FAKE_RECIPIENT,
                    zstd_bin=zstd_bin,
                    age_bin="false",
                )
            with self.assertRaises(mb.BackupError):
                mb.compress_and_encrypt(
                    src,
                    dest,
                    recipient=FAKE_RECIPIENT,
                    zstd_bin="false",
                    age_bin="true",
                )


class RetentionTests(unittest.TestCase):
    def _write_hourly(
        self,
        export_dir: Path,
        ts: datetime,
        *,
        passed: bool = True,
    ) -> str:
        stamp = mb.format_stamp(ts)
        manifest_path = export_dir / f"muster-{stamp}.manifest.json"
        if passed:
            archive_name = f"muster-{stamp}.surql.zst.age"
            (export_dir / archive_name).write_bytes(b"ciphertext-" + stamp.encode())
            mb.atomic_write_json(
                manifest_path,
                {
                    "kind": "surql",
                    "time": mb.format_rfc3339(ts),
                    "surrealdb_version": "4.0.1",
                    "schema_version": 2,
                    "tasks": 10,
                    "events": 20,
                    "restore_test": "passed",
                    "file": archive_name,
                    "sha256": "0" * 64,
                },
            )
        else:
            mb.atomic_write_json(
                manifest_path,
                {
                    "kind": "surql",
                    "time": mb.format_rfc3339(ts),
                    "surrealdb_version": "4.0.1",
                    "schema_version": 2,
                    "tasks": 10,
                    "events": 20,
                    "restore_test": "failed",
                    "file": None,
                    "sha256": None,
                },
            )
        return stamp

    def _write_daily_jsonl(self, export_dir: Path, day_str: str) -> None:
        archive = f"muster-daily-{day_str}.jsonl.zst.age"
        (export_dir / archive).write_bytes(b"jsonl-" + day_str.encode())
        mb.atomic_write_json(
            export_dir / f"muster-daily-{day_str}.manifest.json",
            {
                "kind": "jsonl",
                "date": f"{day_str[:4]}-{day_str[4:6]}-{day_str[6:8]}",
                "time": f"{day_str[:4]}-{day_str[4:6]}-{day_str[6:8]}T00:00:00Z",
                "file": archive,
                "records": 5,
                "sha256": "1" * 64,
            },
        )

    def test_retention_by_age_on_fixed_clock(self) -> None:
        now = datetime(2026, 12, 10, 12, 0, 0, tzinfo=timezone.utc)
        with tempfile.TemporaryDirectory() as tmp:
            export_dir = Path(tmp)

            # Within 48h hourly window (kept: now, -1h, exact -48h boundary).
            s_now = self._write_hourly(export_dir, now)
            s_1h = self._write_hourly(export_dir, now - timedelta(hours=1))
            s_48h = self._write_hourly(export_dir, now - timedelta(hours=48))  # 2026-12-08 12:00Z
            # A newer export the same UTC day, so only the 48h rule keeps s_48h.
            s_47h = self._write_hourly(export_dir, now - timedelta(hours=47))  # 2026-12-08 13:00Z

            # 49h old on the SAME day as s_48h -> pruned because s_47h is newer on 2026-12-08.
            s_49h = self._write_hourly(export_dir, now - timedelta(hours=49))  # 2026-12-08 11:00Z

            # 5 days ago: two passed exports + one newer FAILED manifest.
            # Newest passed (22:00Z) must be kept; earlier passed (04:00Z) pruned;
            # failed manifest (23:00Z) must be pruned and must NOT displace 22:00Z!
            d5_early = self._write_hourly(
                export_dir, datetime(2026, 12, 5, 4, 0, 0, tzinfo=timezone.utc)
            )
            d5_late = self._write_hourly(
                export_dir, datetime(2026, 12, 5, 22, 0, 0, tzinfo=timezone.utc)
            )
            d5_failed = self._write_hourly(
                export_dir, datetime(2026, 12, 5, 23, 0, 0, tzinfo=timezone.utc), passed=False
            )

            # Recent failed manifest (3h old, inside 48h window) -> kept for doctor visibility.
            s_recent_fail = self._write_hourly(
                export_dir, now - timedelta(hours=3), passed=False
            )

            # Exact 30d boundary (2026-11-10 12:00Z) -> kept; 30d + 1s ago -> pruned.
            s_30d_exact = self._write_hourly(export_dir, now - timedelta(days=30))
            s_30d_past = self._write_hourly(
                export_dir, now - timedelta(days=30, seconds=1)
            )

            # Daily JSONL copies: exact 30d kept, 31d pruned.
            self._write_daily_jsonl(export_dir, "20261210")
            self._write_daily_jsonl(export_dir, "20261110")  # 30 days ago -> kept
            self._write_daily_jsonl(export_dir, "20261109")  # 31 days ago -> pruned

            # Unmanaged entries that must NEVER be touched.
            pre_migrate = export_dir / "pre-migrate-20250101T000000.000Z.surql"
            pre_migrate.write_text("OPTION IMPORT;\n", encoding="utf-8")
            archive_file = export_dir / "archive-202501.surql.zst.age"
            archive_file.write_bytes(b"archive")
            subdir = export_dir / "muster-20250101T000000Z.surql.zst.age"
            subdir.mkdir()
            symlink = export_dir / "muster-20250102T000000Z.manifest.json"
            symlink.symlink_to(pre_migrate)

            removed = mb.prune_retention(
                export_dir,
                now,
                hourly_hours=48,
                daily_days=30,
                protect_stamp=s_now,
            )

            expected_removed = sorted(
                [
                    f"muster-{s_49h}.surql.zst.age",
                    f"muster-{s_49h}.manifest.json",
                    f"muster-{d5_early}.surql.zst.age",
                    f"muster-{d5_early}.manifest.json",
                    f"muster-{d5_failed}.manifest.json",
                    f"muster-{s_30d_past}.surql.zst.age",
                    f"muster-{s_30d_past}.manifest.json",
                    "muster-daily-20261109.jsonl.zst.age",
                    "muster-daily-20261109.manifest.json",
                ]
            )
            self.assertEqual(removed, expected_removed)

            for kept_stamp in (s_now, s_1h, s_47h, s_48h, d5_late, s_30d_exact):
                self.assertTrue((export_dir / f"muster-{kept_stamp}.surql.zst.age").is_file())
                self.assertTrue((export_dir / f"muster-{kept_stamp}.manifest.json").is_file())
            self.assertTrue((export_dir / f"muster-{s_recent_fail}.manifest.json").is_file())
            self.assertTrue((export_dir / "muster-daily-20261210.jsonl.zst.age").is_file())
            self.assertTrue((export_dir / "muster-daily-20261110.jsonl.zst.age").is_file())
            self.assertTrue(pre_migrate.is_file())
            self.assertTrue(archive_file.is_file())
            self.assertTrue(subdir.is_dir())
            self.assertTrue(symlink.is_symlink())

    def test_newest_passed_export_is_never_pruned_even_when_stale(self) -> None:
        now = datetime(2026, 12, 10, 12, 0, 0, tzinfo=timezone.utc)
        with tempfile.TemporaryDirectory() as tmp:
            export_dir = Path(tmp)
            older = self._write_hourly(export_dir, now - timedelta(days=90))
            newest = self._write_hourly(export_dir, now - timedelta(days=60))
            removed = mb.prune_retention(export_dir, now, hourly_hours=48, daily_days=30)
            self.assertEqual(
                removed,
                sorted([f"muster-{older}.surql.zst.age", f"muster-{older}.manifest.json"]),
            )
            self.assertTrue((export_dir / f"muster-{newest}.surql.zst.age").is_file())
            self.assertTrue((export_dir / f"muster-{newest}.manifest.json").is_file())

    def test_a_failed_daily_copy_still_prunes_and_fails_the_run(self) -> None:
        now = datetime(2026, 12, 10, 12, 0, 0, tzinfo=timezone.utc)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            export_dir = tmp_path / "exports"
            export_dir.mkdir()
            stale = self._write_hourly(
                export_dir, datetime(2026, 12, 5, 4, 0, 0, tzinfo=timezone.utc)
            )
            self._write_hourly(export_dir, datetime(2026, 12, 5, 22, 0, 0, tzinfo=timezone.utc))
            # `muster export` fails, as it does while `musterd` is down.
            failing_muster = tmp_path / "failing-muster"
            failing_muster.write_text("#!/bin/sh\necho 'cannot reach musterd' >&2\nexit 6\n")
            os.chmod(failing_muster, 0o755)
            cfg = mb.Config(
                export_dir=export_dir,
                age_recipient=FAKE_RECIPIENT,
                retention_hourly=48,
                retention_daily=30,
                surreal_endpoint="http://127.0.0.1:1",
                surreal_bin="surreal",
                musterd_bin="musterd",
                muster_bin=str(failing_muster),
                age_bin="age",
                zstd_bin="zstd",
                pass_file=tmp_path / "backup.pass",
                daily_jsonl=True,
            )

            def fake_export(_cfg: object, _password: str, dest: Path) -> None:
                dest.write_text("DEFINE DATABASE OVERWRITE main STRICT;\n", encoding="utf-8")

            def fake_encrypt(src: Path, dest: Path, **_kwargs: object) -> str:
                shutil.copyfile(src, dest)
                return mb.sha256_file(dest)

            with mock.patch.multiple(
                mb,
                check_age_can_encrypt=mock.Mock(),
                read_password_file=mock.Mock(return_value="pw"),
                fetch_surreal_version=mock.Mock(return_value="4.0.1"),
                signin_viewer=mock.Mock(return_value="token"),
                query_counts=mock.Mock(return_value=(2, 10, 20)),
                run_surreal_export=fake_export,
                run_restore_test=mock.Mock(return_value=(True, "verify passed")),
                compress_and_encrypt=fake_encrypt,
            ):
                with self.assertRaises(mb.BackupError) as ctx:
                    mb.run_backup(cfg, now=now)

            self.assertIn("daily JSONL copy failed", str(ctx.exception))
            stamp = mb.format_stamp(now)
            manifest = json.loads(
                (export_dir / f"muster-{stamp}.manifest.json").read_text(encoding="utf-8")
            )
            self.assertEqual(manifest["restore_test"], "passed")
            # Retention ran despite the failed daily copy.
            self.assertFalse((export_dir / f"muster-{stale}.manifest.json").exists())
            self.assertFalse((export_dir / f"muster-{stale}.surql.zst.age").exists())


class StubSurreal(ThreadingHTTPServer):
    """The three HTTP routes the script uses. With `busy`, every count finds one more event."""

    def __init__(self, *, busy: bool) -> None:
        super().__init__(("127.0.0.1", 0), StubSurrealHandler)
        self.busy = busy
        self.events = 20


class StubSurrealHandler(BaseHTTPRequestHandler):
    server: StubSurreal

    def do_GET(self) -> None:
        self._answer(b"surrealdb-4.0.1")

    def do_POST(self) -> None:
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        if self.path == "/signin":
            self._answer(json.dumps({"token": "stub-token"}).encode())
            return
        if self.server.busy:
            self.server.events += 1
        results = [[2], [{"n": 10}], [{"n": self.server.events}]]
        self._answer(json.dumps([{"status": "OK", "result": r} for r in results]).encode())

    def _answer(self, body: bytes) -> None:
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: object) -> None:
        pass


class UnfinishedRunTests(unittest.TestCase):
    """Runs that take no export, or are stopped, with the script run as the unit runs it.

    SurrealDB and every tool are stubs, so these run everywhere.
    """

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.export_dir = self.tmp / "exports"
        self.work = self.tmp / "work"
        self.work.mkdir()
        self.manifest = self.export_dir / "muster-20261209T180000Z.manifest.json"
        self.exports = self.tmp / "exports.log"
        self.restore_tests = self.tmp / "restore-tests.log"
        pass_file = self.tmp / "backup.pass"
        pass_file.write_text("stub-pass\n", encoding="utf-8")
        os.chmod(pass_file, 0o600)
        self.env = {
            "PATH": os.environ["PATH"],
            "HOME": str(self.tmp),
            "TMPDIR": str(self.work),
            "MUSTER_EXPORT_DIR": str(self.export_dir),
            "MUSTER_BACKUP_PASS_FILE": str(pass_file),
            "MUSTER_AGE_RECIPIENT": FAKE_RECIPIENT,
            "MUSTER_DAILY_JSONL": "0",
            # `surreal export ... DEST`: logs its process id, then writes DEST.
            "MUSTER_SURREAL_BIN": self._tool(
                "surreal", f'echo $$ >> "{self.exports}"; for a; do d=$a; done; echo x > "$d"'
            ),
            "MUSTER_MUSTERD_BIN": self._tool("musterd", f'echo run >> "{self.restore_tests}"'),
            # `zstd -q -c SRC` and `age -r KEY -o DEST`.
            "MUSTER_ZSTD_BIN": self._tool("zstd", 'cat "$3"'),
            "MUSTER_AGE_BIN": self._tool("age", 'cat > "$4"'),
        }

    def _tool(self, name: str, body: str) -> str:
        path = self.tmp / name
        path.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
        os.chmod(path, 0o755)
        return str(path)

    def _start(self, *, busy: bool = False) -> subprocess.Popen[str]:
        server = StubSurreal(busy=busy)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.env["MUSTER_SURREAL_ENDPOINT"] = f"http://127.0.0.1:{server.server_port}"
        proc = subprocess.Popen(
            [sys.executable, "-I", str(SCRIPT_PATH), "--now", "2026-12-09T18:00:00Z"],
            env=self.env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self.addCleanup(proc.communicate)
        self.addCleanup(proc.kill)
        return proc

    def _pid_once_written(self, path: Path) -> int:
        deadline = time.monotonic() + 30.0
        while time.monotonic() < deadline:
            if path.is_file() and path.read_text().endswith("\n"):
                return int(path.read_text().split()[-1])
            time.sleep(0.02)
        self.fail(f"{path.name} was never written")

    def _assert_no_export(self, error_start: str) -> None:
        manifest = json.loads(self.manifest.read_text(encoding="utf-8"))
        self.assertEqual(manifest["kind"], "surql")
        self.assertEqual(manifest["time"], "2026-12-09T18:00:00Z")
        self.assertEqual(manifest["restore_test"], "not_run")
        self.assertIsNone(manifest["file"])
        self.assertIsNone(manifest["sha256"])
        self.assertTrue(manifest["error"].startswith(error_start), manifest["error"])
        self.assertEqual([p.name for p in self.export_dir.iterdir()], [self.manifest.name])
        # No plaintext is left behind.
        self.assertEqual(list(self.work.iterdir()), [])

    def test_counts_that_never_settle_are_database_busy_not_a_failed_restore_test(self) -> None:
        proc = self._start(busy=True)
        _, stderr = proc.communicate(timeout=60)
        self.assertEqual(proc.returncode, 5, stderr)
        self.assertIn("muster-backup: database busy, export not taken", stderr)
        self.assertNotIn("restore-test", stderr)
        self.assertEqual(len(self.exports.read_text().split()), 3)
        self.assertFalse(self.restore_tests.exists())
        self._assert_no_export("database busy, export not taken")

    def test_an_age_too_old_for_a_post_quantum_key_stops_the_run_and_says_so(self) -> None:
        # What age 1.2.1, Debian 13's, answers, with the key it was given in place of `$2`.
        self._tool(
            "age",
            'if [ "$1" = --version ]; then echo 1.2.1; exit 0; fi\n'
            'echo "age: error: failed to wrap key for recipient $2: pq plugin: couldn\'t start '
            'plugin: exec: \\"age-plugin-pq\\": executable file not found in \\$PATH" >&2\n'
            "exit 1",
        )
        # The `age` found on PATH, as in production.
        del self.env["MUSTER_AGE_BIN"]
        self.env["PATH"] = f"{self.tmp}:{self.env['PATH']}"
        recipient = "age1pq1" + "q" * 1952
        self.env["MUSTER_AGE_RECIPIENT"] = recipient
        proc = self._start()
        _, stderr = proc.communicate(timeout=60)
        self.assertEqual(proc.returncode, 1, stderr)
        self.assertIn(f"age at {self.tmp}/age (version 1.2.1) can't encrypt", stderr)
        self.assertIn("a post-quantum key (age1pq1...), which needs age 1.3.0 or later", stderr)
        self.assertIn("age-plugin-pq", stderr)
        self.assertNotIn(recipient, stderr)
        # Nothing was exported.
        self.assertFalse(self.exports.exists())
        self.assertEqual(list(self.export_dir.iterdir()), [])
        self.assertEqual(list(self.work.iterdir()), [])

    def test_a_run_stopped_during_the_export_records_the_missed_hour(self) -> None:
        # An export that never ends, as the one `TimeoutStartSec=` is there for.
        self.env["MUSTER_SURREAL_BIN"] = self._tool(
            "surreal", f'echo $$ >> "{self.exports}"; exec sleep 300'
        )
        proc = self._start()
        child = self._pid_once_written(self.exports)
        proc.send_signal(signal.SIGTERM)
        _, stderr = proc.communicate(timeout=60)
        self.assertEqual(proc.returncode, 1, stderr)
        self.assertIn("stopped by SIGTERM", stderr)
        self._assert_no_export("stopped by SIGTERM")
        # The script ended the export it was waiting on.
        with self.assertRaises(ProcessLookupError):
            os.kill(child, 0)

    def test_a_run_stopped_after_the_hourly_export_keeps_its_passed_manifest(self) -> None:
        started = self.tmp / "daily.pid"
        self.env["MUSTER_DAILY_JSONL"] = "1"
        self.env["MUSTER_MUSTER_BIN"] = self._tool(
            "muster", f'echo $$ >> "{started}"; exec sleep 300'
        )
        proc = self._start()
        self._pid_once_written(started)
        proc.send_signal(signal.SIGTERM)
        _, stderr = proc.communicate(timeout=60)
        self.assertEqual(proc.returncode, 1, stderr)
        manifest = json.loads(self.manifest.read_text(encoding="utf-8"))
        self.assertEqual(manifest["restore_test"], "passed")
        self.assertTrue((self.export_dir / manifest["file"]).is_file())


class SystemdUnitTests(unittest.TestCase):
    def test_unit_files_follow_hardening_and_p07_rules(self) -> None:
        service_lines = [
            line.strip()
            for line in SERVICE_UNIT.read_text(encoding="utf-8").splitlines()
            if line.strip() and not line.lstrip().startswith("#")
        ]
        timer_lines = [
            line.strip()
            for line in TIMER_UNIT.read_text(encoding="utf-8").splitlines()
            if line.strip() and not line.lstrip().startswith("#")
        ]

        self.assertIn("Type=oneshot", service_lines)
        self.assertIn("TimeoutStartSec=30min", service_lines)
        self.assertIn("KillMode=mixed", service_lines)
        self.assertIn("EnvironmentFile=%h/.config/muster/backup.env", service_lines)
        self.assertIn(
            "LoadCredential=backup.pass:%h/.config/muster/backup.pass", service_lines
        )
        self.assertIn("NoNewPrivileges=yes", service_lines)
        self.assertIn("ProtectSystem=strict", service_lines)
        self.assertIn("ProtectHome=read-only", service_lines)
        self.assertNotIn("ProtectHome=yes", service_lines)
        self.assertIn("PrivateTmp=yes", service_lines)
        self.assertIn("ReadWritePaths=-%h/.local/share/muster/exports", service_lines)

        self.assertIn("OnCalendar=hourly", timer_lines)
        self.assertIn("Persistent=true", timer_lines)
        self.assertIn("WantedBy=timers.target", timer_lines)


class EndToEndSurrealBackupTests(unittest.TestCase):
    """Full pipeline test against a real scratch SurrealDB 4.0.1, musterd restore-test, zstd & age."""

    def _free_port(self) -> int:
        for _ in range(64):
            port = random.randint(23000, 24499)
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
                try:
                    s.bind(("127.0.0.1", port))
                    return port
                except OSError:
                    continue
        raise RuntimeError("no free port in 23000..24499")

    def _wait_ready(self, endpoint: str, root_pass: str) -> None:
        deadline = time.monotonic() + 30.0
        while time.monotonic() < deadline:
            try:
                payload = json.dumps({"user": "root", "pass": root_pass}).encode("utf-8")
                req = urllib.request.Request(
                    f"{endpoint}/signin",
                    data=payload,
                    headers={"Accept": "application/json", "Content-Type": "application/json"},
                    method="POST",
                )
                opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
                with opener.open(req, timeout=2.0) as resp:
                    if resp.status == 200:
                        return
            except Exception:
                time.sleep(0.05)
        raise RuntimeError(f"scratch SurrealDB at {endpoint} did not become ready")

    def _sql(
        self,
        endpoint: str,
        token: str,
        query: str,
        *,
        ns: str | None = None,
        db: str | None = None,
    ) -> list[dict[str, object]]:
        headers = {
            "Accept": "application/json",
            "Content-Type": "text/plain",
            "Authorization": f"Bearer {token}",
        }
        if ns:
            headers["Surreal-NS"] = ns
        if db:
            headers["Surreal-DB"] = db
        raw = mb._http_request(
            f"{endpoint}/sql", method="POST", headers=headers, body=query.encode("utf-8")
        )
        stmts = json.loads(raw.decode("utf-8"))
        for idx, stmt in enumerate(stmts):
            if stmt.get("status") != "OK":
                raise AssertionError(f"statement {idx} failed: {stmt!r}")
        return stmts

    def test_full_backup_restore_test_encryption_and_bad_export_failure(self) -> None:
        surreal_pair = resolve_surreal_and_musterd()
        if surreal_pair is None:
            self.skipTest(
                "surreal 4.0.1 or musterd binary not available "
                "(set MUSTER_REQUIRE_SURREAL=1 to fail)"
            )
        age_tools = resolve_age_tools()
        if age_tools is None:
            self.skipTest("age / age-keygen not installed (set MUSTER_REQUIRE_AGE=1 to fail)")

        surreal_bin, musterd_bin = surreal_pair
        age_bin, keygen_bin = age_tools
        zstd_bin = resolve_tool("MUSTER_ZSTD_BIN", "zstd")
        assert zstd_bin is not None, "zstd must be installed"

        port = self._free_port()
        endpoint = f"http://127.0.0.1:{port}"
        root_pass = "root-scratch-pass-98765"
        backup_pass = "viewer-scratch-pass-54321"
        admin_pass = "admin-scratch-pass-12345"

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            env = {k: v for k, v in os.environ.items() if not k.startswith("SURREAL_")}
            env["SURREAL_USER"] = "root"
            env["SURREAL_PASS"] = root_pass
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
                    "memory",
                ],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            try:
                self._wait_ready(endpoint, root_pass)
                # Sign in as root, define STRICT database + users, apply all schema migrations,
                # and seed a project, task, and event.
                root_tok = json.loads(
                    mb._http_request(
                        f"{endpoint}/signin",
                        method="POST",
                        headers={"Accept": "application/json", "Content-Type": "application/json"},
                        body=json.dumps({"user": "root", "pass": root_pass}).encode("utf-8"),
                    ).decode("utf-8")
                )["token"]
                self._sql(
                    endpoint,
                    root_tok,
                    (
                        "DEFINE NAMESPACE IF NOT EXISTS muster; USE NS muster; "
                        "DEFINE DATABASE IF NOT EXISTS main STRICT; USE DB main; "
                        f"DEFINE USER muster_admin ON DATABASE PASSWORD '{admin_pass}' ROLES OWNER "
                        "DURATION FOR TOKEN 1h, FOR SESSION NONE; "
                        f"DEFINE USER muster_backup ON DATABASE PASSWORD '{backup_pass}' ROLES VIEWER "
                        "DURATION FOR TOKEN 1h, FOR SESSION NONE;"
                    ),
                )
                migrations_dir = REPO_ROOT / "schema" / "migrations"
                migration_files = sorted(migrations_dir.glob("*.surql"))
                self.assertGreaterEqual(len(migration_files), 1)
                for idx, mig in enumerate(migration_files, start=1):
                    self._sql(
                        endpoint,
                        root_tok,
                        mig.read_text(encoding="utf-8"),
                        ns="muster",
                        db="main",
                    )
                    self._sql(
                        endpoint,
                        root_tok,
                        f"CREATE schema_migration:{idx} SET name = '{mig.stem}', "
                        "applied_at = d'2026-12-09T00:00:00Z';",
                        ns="muster",
                        db="main",
                    )
                self._sql(
                    endpoint,
                    root_tok,
                    (
                        "CREATE project:uwb SET name = 'UWB', next_number = 2; "
                        "CREATE task:['uwb', 1] SET project = project:uwb, title = 'Ship B1', "
                        "body = 'Hourly backups', kind = 'task', priority = 1, status = 'open', "
                        "labels = ['backup'], acceptance = [], files = [], claim_epoch = 0, rev = 1; "
                        "CREATE event:e01 SET task = task:['uwb', 1], task_rev = 1, task_seq = 0, "
                        "actor = 'mac:orch', machine = 'mac', verb = 'created', "
                        "at = d'2026-12-09T12:00:00Z';"
                    ),
                    ns="muster",
                    db="main",
                )

                # Generate real age keypairs (right + wrong).
                right_key, recipient = make_age_keypair(keygen_bin, tmp_path / "right.key")
                wrong_key, _ = make_age_keypair(keygen_bin, tmp_path / "wrong.key")

                pass_file = tmp_path / "backup.pass"
                pass_file.write_text(f"{backup_pass}\n", encoding="utf-8")
                os.chmod(pass_file, 0o600)

                # Create a stub `muster` binary that emits a valid JSONL export line.
                fake_muster = tmp_path / "fake-muster"
                fake_muster.write_text(
                    "#!/bin/sh\n"
                    'if [ "$1" = "export" ]; then\n'
                    '  printf \'{"record":"project","key":"uwb","name":"UWB","repos":[],"next_number":2,"created_at":"2026-12-09T00:00:00Z"}\\n\'\n'
                    "  exit 0\n"
                    "fi\n"
                    "exit 1\n",
                    encoding="utf-8",
                )
                os.chmod(fake_muster, 0o755)

                export_dir = tmp_path / "exports"
                cfg = mb.Config(
                    export_dir=export_dir,
                    age_recipient=recipient,
                    retention_hourly=48,
                    retention_daily=30,
                    surreal_endpoint=endpoint,
                    surreal_bin=surreal_bin,
                    musterd_bin=musterd_bin,
                    muster_bin=str(fake_muster),
                    age_bin=age_bin,
                    zstd_bin=zstd_bin,
                    pass_file=pass_file,
                    daily_jsonl=True,
                )

                t1 = datetime(2026, 12, 9, 18, 0, 0, tzinfo=timezone.utc)
                manifest = mb.run_backup(cfg, now=t1)
                self.assertEqual(manifest["kind"], "surql")
                self.assertEqual(manifest["restore_test"], "passed")
                self.assertEqual(manifest["schema_version"], len(migration_files))
                self.assertEqual(manifest["tasks"], 1)
                self.assertEqual(manifest["events"], 1)
                self.assertEqual(manifest["surrealdb_version"], "4.0.1")

                archive = export_dir / str(manifest["file"])
                self.assertTrue(archive.is_file())
                self.assertEqual(mb.sha256_file(archive), manifest["sha256"])

                # Decrypt & decompress with right key: verify STRICT line present and users absent.
                dec = decrypt_and_decompress(
                    archive, identity=right_key, age_bin=age_bin, zstd_bin=zstd_bin
                )
                self.assertEqual(dec.returncode, 0, dec.stderr.decode("utf-8", errors="replace"))
                surql = dec.stdout.decode("utf-8")
                self.assertIn("DEFINE DATABASE OVERWRITE", surql)
                self.assertIn("STRICT", surql)
                self.assertNotIn("DEFINE USER", surql)
                self.assertNotIn("PASSHASH", surql)
                self.assertNotIn("PASSSCRAM", surql)
                self.assertIn("Ship B1", surql)

                # Wrong key fails loudly.
                wrong_dec = decrypt_and_decompress(
                    archive, identity=wrong_key, age_bin=age_bin, zstd_bin=zstd_bin
                )
                self.assertNotEqual(wrong_dec.returncode, 0)

                # Daily JSONL copy was created and decrypts cleanly.
                daily_archive = export_dir / "muster-daily-20261209.jsonl.zst.age"
                daily_manifest = json.loads(
                    (export_dir / "muster-daily-20261209.manifest.json").read_text(
                        encoding="utf-8"
                    )
                )
                self.assertEqual(daily_manifest["kind"], "jsonl")
                self.assertEqual(daily_manifest["records"], 1)
                self.assertEqual(mb.sha256_file(daily_archive), daily_manifest["sha256"])
                dec_jsonl = decrypt_and_decompress(
                    daily_archive, identity=right_key, age_bin=age_bin, zstd_bin=zstd_bin
                )
                self.assertEqual(dec_jsonl.returncode, 0)
                self.assertIn(b'"record":"project"', dec_jsonl.stdout)

                # Corrupt a record in the DB so restore-test fails loudly (in_progress without claim).
                self._sql(
                    endpoint,
                    root_tok,
                    "UPDATE task:['uwb', 1] SET status = 'in_progress';",
                    ns="muster",
                    db="main",
                )
                t2 = datetime(2026, 12, 9, 19, 0, 0, tzinfo=timezone.utc)
                with self.assertRaises(mb.BackupError) as ctx:
                    mb.run_backup(cfg, now=t2)
                self.assertIn("restore-test failed", str(ctx.exception))

                # Previous good export is STILL intact, and a failed manifest was written for t2.
                self.assertTrue(archive.is_file())
                failed_manifest = json.loads(
                    (export_dir / "muster-20261209T190000Z.manifest.json").read_text(
                        encoding="utf-8"
                    )
                )
                self.assertEqual(failed_manifest["restore_test"], "failed")
                self.assertIsNone(failed_manifest["file"])
                self.assertIsNone(failed_manifest["sha256"])
                self.assertFalse((export_dir / "muster-20261209T190000Z.surql.zst.age").exists())
            finally:
                server.terminate()
                try:
                    server.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait()


if __name__ == "__main__":
    unittest.main()
