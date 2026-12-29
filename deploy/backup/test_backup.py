#!/usr/bin/env python3
"""Tests for deploy/backup/muster-backup and deploy/systemd/muster-backup.* (roadmap B1)."""

from __future__ import annotations

from collections.abc import Callable
import contextlib
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import io
import json
import os
from pathlib import Path
import random
import re
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
from typing import NamedTuple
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

            # Any group or other bit is refused, and the message says how to fix it.
            for mode in (0o640, 0o644, 0o604, 0o620, 0o602, 0o610, 0o601, 0o660, 0o666):
                os.chmod(p, mode)
                with self.assertRaises(mb.BackupError) as ctx:
                    mb.read_password_file(p)
                self.assertIn(f"mode {mode:04o}", str(ctx.exception))
                self.assertIn(f"chmod 600 {p}", str(ctx.exception))
                self.assertNotIn("s3cret", str(ctx.exception))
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

    def test_a_fifo_at_the_password_path_is_refused_without_blocking(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "backup.pass"
            os.mkfifo(p, 0o600)
            # Without O_NONBLOCK the open waits for a writer forever; fail the test instead.
            previous = signal.signal(signal.SIGALRM, lambda *_: self.fail("open blocked"))
            signal.alarm(5)
            try:
                with self.assertRaisesRegex(mb.BackupError, "not a regular file"):
                    mb.read_password_file(p)
            finally:
                signal.alarm(0)
                signal.signal(signal.SIGALRM, previous)

    def test_a_password_file_must_be_the_reader_s_or_root_s_unless_root_reads_it(self) -> None:
        p = Path("/home/me/.config/muster/backup.pass")
        mb.check_password_file(p, 0o100600, 1000, 1000)
        mb.check_password_file(p, 0o100400, 0, 1000)
        mb.check_password_file(p, 0o100600, 1000, 0)
        with self.assertRaises(mb.BackupError) as ctx:
            mb.check_password_file(p, 0o100600, 1001, 1000)
        self.assertIn(f"chown 1000 {p}", str(ctx.exception))
        for owner, user in ((1000, 1000), (0, 0), (1000, 0)):
            with self.assertRaises(mb.BackupError):
                mb.check_password_file(p, 0o100640, owner, user)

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

        # A password written into the endpoint is refused and never repeated.
        for scheme in ("http", "ws"):
            for secret in ("url-secret-789", "p@url-secret-789", "p/url-secret-789", "p?url-secret-789"):
                with self.subTest(scheme=scheme, secret=secret):
                    endpoint = f"{scheme}://backup:{secret}@127.0.0.1:8000"
                    with self.assertRaises(mb.BackupError) as refused:
                        mb.load_config({**base_env, "MUSTER_SURREAL_ENDPOINT": endpoint})
                    self.assertNotIn("url-secret-789", str(refused.exception))
                    self.assertIn(f"{scheme}://<redacted>@127.0.0.1:8000", str(refused.exception))

        # Private key in recipient is refused.
        with self.assertRaises(mb.BackupError):
            mb.load_config({**base_env, "MUSTER_AGE_RECIPIENT": "AGE-SECRET-KEY-1QQQQQQQQ"})

        # Non-positive retention is refused.
        with self.assertRaises(mb.BackupError):
            mb.load_config({**base_env, "MUSTER_RETENTION_HOURLY": "0"})
        with self.assertRaises(mb.BackupError):
            mb.load_config({**base_env, "MUSTER_RETENTION_DAILY": "-5"})

    def test_encryption_off_needs_no_recipient_and_refuses_one(self) -> None:
        base_env = {"HOME": "/tmp/fakehome", "MUSTER_ENCRYPT": "0"}
        cfg = mb.load_config(base_env)
        self.assertFalse(cfg.encrypt)
        self.assertEqual(cfg.age_recipient, "")
        self.assertEqual(cfg.archive_suffix, ".gz")
        self.assertEqual(cfg.pass_file, Path("/tmp/fakehome/.config/muster/backup.pass"))
        # Encryption stays the default, and still needs a recipient.
        self.assertTrue(mb.load_config({"HOME": "/tmp/h", "MUSTER_AGE_RECIPIENT": FAKE_RECIPIENT}).encrypt)
        with self.assertRaises(mb.BackupError):
            mb.load_config({"HOME": "/tmp/h"})
        # A recipient with encryption off is a mistake either way round.
        with self.assertRaises(mb.BackupError):
            mb.load_config({**base_env, "MUSTER_AGE_RECIPIENT": FAKE_RECIPIENT})
        with self.assertRaises(mb.BackupError):
            mb.load_config({**base_env, "MUSTER_ENCRYPT": "maybe"})

    def test_both_archive_kinds_are_managed(self) -> None:
        for name in ("muster-20261209T180000Z.surql.zst.age", "muster-20261209T180000Z.surql.gz"):
            self.assertIsNotNone(mb.HOURLY_ARCHIVE_RE.match(name), name)
        for name in ("muster-daily-20261209.jsonl.zst.age", "muster-daily-20261209.jsonl.gz"):
            self.assertIsNotNone(mb.DAILY_ARCHIVE_RE.match(name), name)
        self.assertIsNone(mb.HOURLY_ARCHIVE_RE.match("muster-20261209T180000Z.surql"))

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

    def test_compress_only_round_trips_at_mode_600(self) -> None:
        import gzip

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            src = tmp_path / "export.surql"
            sample = b"OPTION IMPORT;\nCREATE task:['uwb', 1] SET title = 'Keep me';\n" * 1000
            src.write_bytes(sample)
            dest = tmp_path / "export.surql.gz"
            digest = mb.compress_only(src, dest)
            self.assertEqual(digest, mb.sha256_file(dest))
            self.assertEqual(stat.S_IMODE(dest.stat().st_mode), 0o600)
            self.assertLess(dest.stat().st_size, len(sample))
            self.assertEqual(gzip.decompress(dest.read_bytes()), sample)
            # The same input gives the same bytes: no time in the header.
            again = tmp_path / "again.surql.gz"
            self.assertEqual(mb.compress_only(src, again), digest)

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
                read_feed=mock.Mock(return_value={118_000_000_000_000_000}),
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
    """The three HTTP routes the script uses. With `busy`, every count finds one more event;
    with `feed_busy`, every read of a change feed finds one more commit."""

    def __init__(self, *, busy: bool, feed_busy: bool = False) -> None:
        super().__init__(("127.0.0.1", 0), StubSurrealHandler)
        self.busy = busy
        self.feed_busy = feed_busy
        self.events = 20
        self.stamps = [118_000_000_000_000_000]
        self.feed_reads: list[str] = []


class StubSurrealHandler(BaseHTTPRequestHandler):
    server: StubSurreal

    def do_GET(self) -> None:
        self._answer(b"surrealdb-4.0.1")

    def do_POST(self) -> None:
        body = self.rfile.read(int(self.headers.get("Content-Length", "0"))).decode()
        if self.path == "/signin":
            self._answer(json.dumps({"token": "stub-token"}).encode())
            return
        if body.startswith("SHOW CHANGES"):
            self.server.feed_reads.append(body)
            if self.server.feed_busy:
                self.server.stamps.append(self.server.stamps[-1] + (1 << 16))
            page = [{"versionstamp": v, "changes": [{"update": {}}]} for v in self.server.stamps]
            self._answer(json.dumps([{"status": "OK", "result": page}]).encode())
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


# The stop signals a test sends. SIGQUIT on Linux only: on a Mac, a process it ends raises a
# crash dialog, and a test that fails ends one.
SENT_SIGNALS = tuple(
    signum
    for signum in mb.STOP_SIGNALS
    if signum != signal.SIGQUIT or sys.platform == "linux"
)


# Runs the rest of its arguments with the first as its core file size limits, soft and hard.
RUN_WITH_CORE_LIMIT = """
import os, resource, sys
resource.setrlimit(resource.RLIMIT_CORE, (int(sys.argv[1]),) * 2)
os.execv(sys.argv[2], sys.argv[2:])
"""


# Runs the script, argv[1], with the signal argv[2] sent to it, twice, at argv[3] while it reads
# its configuration. The arguments after that are the script's.
SIGNAL_WHILE_CONFIGURING = """
import importlib.machinery, importlib.util, os, sys
from pathlib import Path
script, signum, point = sys.argv[1:4]
loader = importlib.machinery.SourceFileLoader("muster_backup", script)
spec = importlib.util.spec_from_loader("muster_backup", loader)
module = sys.modules["muster_backup"] = importlib.util.module_from_spec(spec)
loader.exec_module(module)
owner, name, after = {
    "before load_config": (module, "load_config", False),
    "after load_config": (module, "load_config", True),
    "after --now is read": (module, "parse_utc_timestamp", True),
    "after the export directory is made": (Path, "mkdir", True),
}[point]
call = getattr(owner, name)

def signal_twice():
    for _ in range(2):
        os.kill(os.getpid(), int(signum))

def signalled(*args, **kwargs):
    setattr(owner, name, call)
    if not after:
        signal_twice()
    result = call(*args, **kwargs)
    if after:
        signal_twice()
    return result

setattr(owner, name, signalled)
sys.exit(module.main(sys.argv[4:]))
"""


@contextlib.contextmanager
def gone_reader() -> Iterator[int]:
    """A pipe nobody reads any more: a write to it fails, as one to a closed terminal does."""
    read, write = os.pipe()
    os.close(read)
    try:
        yield write
    finally:
        os.close(write)


@contextlib.contextmanager
def stop_signals_at_default():
    """Gives the stop signals their default actions, which a shell's background job, say,
    inherits as ignored: the script leaves an ignored one alone, and so do its children."""
    previous = {signum: signal.signal(signum, signal.SIG_DFL) for signum in mb.STOP_SIGNALS}
    # `main` leaves them blocked, for the process is about to exit.
    mask = signal.pthread_sigmask(signal.SIG_BLOCK, [])
    try:
        yield
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, mask)
        for signum, handler in previous.items():
            signal.signal(signum, handler)


@contextlib.contextmanager
def installed_stop_signals():
    """The script's handlers, as `main` installs them, for a test that calls into it."""
    with stop_signals_at_default():
        # What a fresh Python has for SIGINT: it raises `KeyboardInterrupt`.
        signal.signal(signal.SIGINT, signal.default_int_handler)
        mb._install_signal_handlers()
        yield


def reap_if_alive(pids: list[int]) -> None:
    """Kills and reaps those of the test's own children `pids` that nobody has reaped.

    A reaped pid may be another process's by now, so it gets no signal.
    """
    for pid in pids:
        try:
            reaped, _ = os.waitpid(pid, os.WNOHANG)
        except ChildProcessError:
            continue
        if reaped == 0:
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)


def spawn_path(executable: str) -> str:
    """How this platform's `Popen` starts `executable`: by `posix_spawn` only for a path, and
    only where that can close the other descriptors (Linux with 3.13, not macOS or 3.9)."""
    if (
        os.path.dirname(executable)
        and subprocess._USE_POSIX_SPAWN
        and getattr(subprocess, "_HAVE_POSIX_SPAWN_CLOSEFROM", False)
    ):
        return "posix_spawn"
    return "fork_exec"


class SignalHandlingTests(unittest.TestCase):
    def test_stop_signals_after_the_first_are_ignored(self) -> None:
        """A second one, of the same kind or another, mustn't interrupt writing the manifest."""
        with installed_stop_signals():
            with self.assertRaises(mb.Terminated):
                os.kill(os.getpid(), signal.SIGTERM)
            for signum in SENT_SIGNALS:
                os.kill(os.getpid(), signum)
                self.assertEqual(signal.getsignal(signum), signal.SIG_IGN, signum.name)

    def test_sigterm_is_taken_over_even_when_inherited_as_ignored(self) -> None:
        with stop_signals_at_default():
            for signum in mb.STOP_SIGNALS:
                signal.signal(signum, signal.SIG_IGN)
            mb._install_signal_handlers()
            for signum in (signal.SIGHUP, signal.SIGINT, signal.SIGQUIT):
                self.assertEqual(signal.getsignal(signum), signal.SIG_IGN, signum.name)
            with self.assertRaises(mb.Terminated):
                os.kill(os.getpid(), signal.SIGTERM)

    def test_a_stopped_run_exits_1_though_its_terminal_is_gone(self) -> None:
        class GoneTerminal(io.StringIO):
            def write(self, text: str) -> int:
                raise OSError(5, "Input/output error")

        stopped = mb.Terminated(signal.SIGHUP)
        with stop_signals_at_default(), mock.patch.object(mb, "load_config"), mock.patch.object(
            mb, "run_backup", side_effect=stopped
        ), contextlib.redirect_stderr(GoneTerminal()):
            self.assertEqual(mb.main([]), mb.EXIT_FAILED)

    def test_a_signal_at_any_instruction_of_the_deferral_is_raised_not_lost(self) -> None:
        """Sends SIGTERM before each bytecode instruction of an empty deferral in turn."""

        def defer_nothing() -> None:
            with mb._defer_stop_signals():
                pass

        # The tracer saw the deferral's instructions, not only the `with` statement's.
        self.assertGreater(self._signal_at_every_instruction(defer_nothing), 30)

    def test_a_signal_at_any_instruction_of_the_hold_s_release_is_raised_not_lost(self) -> None:
        sent = self._signal_at_every_instruction(mb._release_stop_signals, hold=True)
        self.assertGreater(sent, 30)

    def _signal_at_every_instruction(
        self, step: Callable[[], None], *, hold: bool = False
    ) -> int:
        """Runs `step` once for each of its bytecode instructions, with SIGTERM sent before
        that one, and returns how many there were."""

        def run(at: int) -> bool:
            seen = 0

            def trace(frame, event: str, _arg: object):
                nonlocal seen
                frame.f_trace_opcodes = True
                if event == "opcode":
                    seen += 1
                    if seen == at:
                        os.kill(os.getpid(), signal.SIGTERM)
                return trace

            with installed_stop_signals():
                mb._install_signal_handlers(hold=hold)
                previous = sys.gettrace()
                raised = False
                # Python 3.12 reports instructions only if a frame asked for them before the
                # tracer is set: the first run saw none there.
                sys._getframe().f_trace_opcodes = True
                try:
                    sys.settrace(trace)
                    step()
                except mb.Terminated:
                    raised = True
                finally:
                    sys.settrace(previous)
                sent = seen >= at
                self.assertEqual(raised, sent, f"at instruction {at}")
                self.assertEqual(mb._stop_deferred, 0, f"at instruction {at}")
                self.assertIsNone(mb._stop_pending, f"at instruction {at}")
            return sent

        at = 1
        while run(at):
            at += 1
        return at

    def test_cleanup_of_a_test_never_signals_a_reaped_pid(self) -> None:
        reaped = subprocess.Popen(["true"])
        reaped.wait()
        running = subprocess.Popen(["sleep", "300"])
        self.addCleanup(running.wait)
        self.addCleanup(running.kill)
        with mock.patch.object(os, "kill", wraps=os.kill) as kill:
            reap_if_alive([reaped.pid, running.pid])
        kill.assert_called_once_with(running.pid, signal.SIGKILL)

    def test_a_child_that_ignores_sigterm_is_killed_after_the_grace(self) -> None:
        with stop_signals_at_default():
            proc = subprocess.Popen(
                ["sh", "-c", "trap '' TERM; echo ready; exec sleep 300"],
                stdout=subprocess.PIPE,
                text=True,
            )
        self.addCleanup(proc.wait)
        self.addCleanup(proc.kill)
        assert proc.stdout is not None
        self.assertEqual(proc.stdout.readline(), "ready\n")
        with mock.patch.object(mb, "STOP_GRACE_SECONDS", 0.2):
            mb._stop_procs(proc)
        self.assertEqual(proc.returncode, -signal.SIGKILL)


class RunSubprocessTests(unittest.TestCase):
    def test_input_reaches_the_child_and_both_outputs_come_back(self) -> None:
        proc = mb._run_subprocess(
            ["sh", "-c", "cat; echo problem >&2; exit 3"], input=b"fed", capture_output=True
        )
        self.assertEqual((proc.returncode, proc.stdout, proc.stderr), (3, b"fed", b"problem\n"))

    def test_a_stream_given_twice_is_refused_before_anything_starts(self) -> None:
        for given in (
            {"input": b"", "stdin": subprocess.DEVNULL},
            {"capture_output": True, "stdout": subprocess.DEVNULL},
            {"capture_output": True, "stderr": subprocess.DEVNULL},
        ):
            with self.subTest(given=sorted(given)), mock.patch.object(
                mb.subprocess, "Popen"
            ) as popen:
                with self.assertRaises(TypeError):
                    mb._run_subprocess(["true"], **given)
                popen.assert_not_called()


# Runs the script, and sends it the second argument's signal as it prints the line that starts
# with the third, or, with none, as Python exits.
SIGNAL_AFTER_THE_RUN = """
import atexit, builtins, runpy, signal, sys
script, signum, line = sys.argv[1:4]
sys.argv = [script, *sys.argv[4:]]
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
sys.argv = [script, *sys.argv[4:]]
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

    def _start(
        self,
        *,
        busy: bool = False,
        feed_busy: bool = False,
        ignored: tuple[signal.Signals, ...] = (),
        prefix: tuple[str, ...] = (),
        script: tuple[str, ...] = (str(SCRIPT_PATH),),
        stdout: int = subprocess.PIPE,
        stderr: int = subprocess.PIPE,
    ) -> subprocess.Popen[str]:
        server = StubSurreal(busy=busy, feed_busy=feed_busy)
        self.server = server
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.env["MUSTER_SURREAL_ENDPOINT"] = f"http://127.0.0.1:{server.server_port}"
        with stop_signals_at_default() if not ignored else contextlib.nullcontext():
            previous = {signum: signal.signal(signum, signal.SIG_IGN) for signum in ignored}
            try:
                proc = subprocess.Popen(
                    [*prefix, sys.executable, "-I", *script]
                    + ["--now", "2026-12-09T18:00:00Z"],
                    env=self.env,
                    stdin=subprocess.DEVNULL,
                    stdout=stdout,
                    stderr=stderr,
                    text=True,
                    # A process group of its own, as a shell gives a job at a terminal.
                    start_new_session=True,
                )
            finally:
                for signum, handler in previous.items():
                    signal.signal(signum, handler)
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
        self.assertEqual(
            [p.name for p in self.export_dir.iterdir() if p.name != mb.BACKUP_LOCK_FILENAME],
            [self.manifest.name],
        )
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

    def test_a_change_feed_that_moves_is_database_busy_though_the_counts_stay(self) -> None:
        proc = self._start(feed_busy=True)
        _, stderr = proc.communicate(timeout=60)
        self.assertEqual(proc.returncode, 5, stderr)
        self.assertIn("commit(s) to task or event in the change feed", stderr)
        self.assertNotIn("counts moved", stderr)
        self.assertEqual(len(self.exports.read_text().split()), 3)
        self.assertFalse(self.restore_tests.exists())
        self._assert_no_export("database busy, export not taken")
        # Both feeds, before and after each of the 3 exports, from the overlap before the clock.
        self.assertEqual(len(self.server.feed_reads), 12)
        tables = {read.split()[4] for read in self.server.feed_reads}
        self.assertEqual(tables, {"task", "event"})
        since = int(self.server.feed_reads[0].split()[6])
        now_ms = time.time_ns() // 1_000_000
        self.assertLess(since >> 16, now_ms - mb.FEED_OVERLAP_MS + 1)
        self.assertGreater(since >> 16, now_ms - mb.FEED_OVERLAP_MS - 120_000)

    def test_a_quiet_feed_and_steady_counts_take_the_export(self) -> None:
        proc = self._start()
        _, stderr = proc.communicate(timeout=60)
        self.assertEqual(proc.returncode, 0, stderr)
        self.assertEqual(len(self.exports.read_text().split()), 1)
        manifest = json.loads(self.manifest.read_text(encoding="utf-8"))
        self.assertEqual(manifest["restore_test"], "passed")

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
        self.assertEqual(
            [p.name for p in self.export_dir.iterdir() if p.name != mb.BACKUP_LOCK_FILENAME],
            [],
        )
        self.assertEqual(list(self.work.iterdir()), [])

    def test_every_stop_signal_at_every_step_records_the_hour_and_leaves_no_plaintext(self) -> None:
        """Each signal, during each command that reads or writes the export, sent to the script
        alone and to its process group, as a terminal sends Ctrl-C, Ctrl-\\ and its hangup."""
        running = self.tmp / "running.pid"
        # Each never ends, as the export `TimeoutStartSec=` is there for.
        hang = f'echo $$ > "{running}"; exec sleep 300'
        steps = {
            "MUSTER_SURREAL_BIN": f'for a; do d=$a; done; echo plaintext > "$d"; {hang}',
            "MUSTER_MUSTERD_BIN": hang,
            "MUSTER_ZSTD_BIN": hang,
            # Not the check before the export, which writes to /dev/null.
            "MUSTER_AGE_BIN": f'[ "$4" = /dev/null ] && exit; {hang}',
        }
        working = dict(self.env)
        for step, body in steps.items():
            stuck = self._tool("stuck", body)
            for signum in SENT_SIGNALS:
                for send in (os.kill, os.killpg):
                    with self.subTest(step=step, signal=signum.name, by=send.__name__):
                        running.unlink(missing_ok=True)
                        shutil.rmtree(self.export_dir, ignore_errors=True)
                        # What a failed case left mustn't fail the next.
                        shutil.rmtree(self.work)
                        self.work.mkdir()
                        self.env = {**working, step: stuck}
                        proc = self._start()
                        child = self._pid_once_written(running)
                        plaintext = [p.read_text() for p in self.work.glob("*/export.surql")]
                        self.assertEqual(len(plaintext), 1, "the export is there to be deleted")
                        send(proc.pid, signum)
                        _, stderr = proc.communicate(timeout=60)
                        self.assertEqual(proc.returncode, 1, stderr)
                        self.assertIn(f"muster-backup: stopped by {signum.name}", stderr)
                        self.assertNotIn("Traceback", stderr)
                        self._assert_no_export(f"stopped by {signum.name}")
                        # The script ended the command it was waiting on.
                        with self.assertRaises(ProcessLookupError):
                            os.kill(child, 0)

    def test_a_stop_while_the_configuration_is_read_records_the_hour(self) -> None:
        for point in (
            "before load_config",
            "after load_config",
            "after --now is read",
            "after the export directory is made",
        ):
            for signum in SENT_SIGNALS:
                with self.subTest(point=point, signal=signum.name):
                    shutil.rmtree(self.export_dir, ignore_errors=True)
                    wrapper = ("-c", SIGNAL_WHILE_CONFIGURING, str(SCRIPT_PATH))
                    proc = self._start(script=(*wrapper, str(int(signum)), point))
                    _, stderr = proc.communicate(timeout=60)
                    self.assertEqual(proc.returncode, 1, stderr)
                    self.assertIn(f"muster-backup: stopped by {signum.name}", stderr)
                    self.assertNotIn("Traceback", stderr)
                    self._assert_no_export(f"stopped by {signum.name}")
                    # It ran nothing.
                    self.assertFalse(self.exports.exists())

    def test_a_stop_as_the_work_directory_is_made_leaves_nothing_in_tmpdir(self) -> None:
        for call in ("open", "mkdir"):
            for signum in SENT_SIGNALS:
                with self.subTest(call=call, signal=signum.name):
                    shutil.rmtree(self.export_dir, ignore_errors=True)
                    shutil.rmtree(self.work)
                    self.work.mkdir()
                    wrapper = ("-c", SIGNAL_IN_MKDTEMP, str(SCRIPT_PATH))
                    proc = self._start(script=(*wrapper, str(int(signum)), call))
                    _, stderr = proc.communicate(timeout=60)
                    self.assertEqual(proc.returncode, 1, stderr)
                    self.assertIn(f"muster-backup: stopped by {signum.name}", stderr)
                    self.assertNotIn("Traceback", stderr)
                    # That TMPDIR is empty included.
                    self._assert_no_export(f"stopped by {signum.name}")

    def test_a_stop_once_the_run_is_over_changes_nothing(self) -> None:
        for busy, line, status in (
            (False, "muster-backup: ok ", 0),
            (False, "", 0),
            (True, "muster-backup: database busy", 5),
        ):
            for signum in SENT_SIGNALS:
                with self.subTest(line=line, signal=signum.name):
                    shutil.rmtree(self.export_dir, ignore_errors=True)
                    wrapper = ("-c", SIGNAL_AFTER_THE_RUN, str(SCRIPT_PATH))
                    proc = self._start(busy=busy, script=(*wrapper, str(int(signum)), line))
                    stdout, stderr = proc.communicate(timeout=60)
                    self.assertEqual(proc.returncode, status, stderr)
                    self.assertNotIn("Traceback", stderr)
                    self.assertNotIn("stopped by", stderr)
                    self.assertIn(line, stdout + stderr)

    def test_a_run_whose_output_cant_be_written_keeps_its_status(self) -> None:
        """Its terminal closes, say, just as it says how it ended: SIGHUP, and writes that fail.
        A busy run writes while it is still going too, as it tries again."""
        passes = self.env["MUSTER_MUSTERD_BIN"]
        for case, at, status in (
            ("passed", "muster-backup: ok ", 0),
            ("busy", "muster-backup: database busy", 5),
            ("failed", "muster-backup: restore-test failed", 1),
            ("stopped", "mkdir", 1),
        ):
            wrapper = SIGNAL_IN_MKDTEMP if case == "stopped" else SIGNAL_AFTER_THE_RUN
            self.env["MUSTER_MUSTERD_BIN"] = shutil.which("false") if case == "failed" else passes
            with self.subTest(case=case), gone_reader() as gone:
                shutil.rmtree(self.export_dir, ignore_errors=True)
                proc = self._start(
                    busy=case == "busy",
                    script=("-c", wrapper, str(SCRIPT_PATH), str(int(signal.SIGHUP)), at),
                    stdout=gone,
                    stderr=gone,
                )
                self.assertEqual(proc.wait(timeout=60), status)
                self.assertEqual(list(self.work.iterdir()), [])
        # Only the result's reader is gone: nothing is said of it on stderr either.
        self.env["MUSTER_MUSTERD_BIN"] = passes
        shutil.rmtree(self.export_dir, ignore_errors=True)
        with gone_reader() as gone:
            proc = self._start(stdout=gone)
            _, stderr = proc.communicate(timeout=60)
        self.assertEqual((proc.returncode, stderr), (0, ""))

    def test_a_busy_run_started_with_stderr_closed_records_the_hour(self) -> None:
        """`2>&-`, with stdout's reader gone: `sys.stderr` is None, which `print` takes for stdout."""
        with gone_reader() as gone:
            proc = self._start(
                busy=True, prefix=("/bin/sh", "-c", 'exec "$@" 2>&-', "sh"), stdout=gone
            )
            self.assertEqual(proc.wait(timeout=60), 5)
        self._assert_no_export("database busy, export not taken")

    def test_an_uncaught_error_exits_1_though_stderr_is_gone(self) -> None:
        # The export directory is a file, which nothing expects.
        self.export_dir.write_text("", encoding="utf-8")
        proc = self._start()
        _, stderr = proc.communicate(timeout=60)
        self.assertEqual(proc.returncode, 1, stderr)
        self.assertIn("Traceback", stderr)
        self.assertIn("FileExistsError", stderr)
        with gone_reader() as gone:
            self.assertEqual(self._start(stderr=gone).wait(timeout=60), 1)

    def test_a_run_started_with_its_signals_ignored_goes_on(self) -> None:
        """As under `nohup`, or as a shell script's background job: whatever the terminal sends
        the group while the export and then `restore-test` run, the hour is a passed one."""
        ignored = tuple(signum for signum in SENT_SIGNALS if signum != signal.SIGTERM)
        finish = self.tmp / "finish"
        # The commands are in sessions of their own, which a failed test's clean-up doesn't
        # reach, so each gives up by itself: once the run is gone, or the test's directory, or
        # after two minutes (2400 times 50 ms).
        wait = (
            f'n=0; while [ ! -e "{finish}" ]; do kill -0 $PPID 2>/dev/null && [ -d "{self.tmp}" ]'
            ' && [ $n -lt 2400 ] || exit 4; sleep 0.05; n=$((n+1)); done'
        )
        started = self.tmp / "restore-test.pid"
        self.env["MUSTER_SURREAL_BIN"] = self._tool(
            "surreal", f'echo $$ >> "{self.exports}"; for a; do d=$a; done\n{wait}; echo x > "$d"'
        )
        # Like musterd's and age, it takes SIGQUIT over even when started ignoring it.
        self.env["MUSTER_MUSTERD_BIN"] = self._tool(
            "musterd",
            f'exec "{sys.executable}" -I -c \'\n'
            "import os, signal, sys, time\n"
            "signal.signal(signal.SIGQUIT, lambda *_: sys.exit(1))\n"
            "parent, deadline = os.getppid(), time.monotonic() + 120\n"
            f'open("{started}", "w").write(f"{{os.getpid()}}\\n")\n'
            f'while not os.path.exists("{finish}2"):\n'
            f'    orphaned = os.getppid() != parent or not os.path.isdir("{self.tmp}")\n'
            "    if orphaned or time.monotonic() > deadline: sys.exit(4)\n"
            "    time.sleep(0.05)\n"
            "'",
        )
        proc = self._start(ignored=ignored)
        for running, done in ((self.exports, finish), (started, Path(f"{finish}2"))):
            self._pid_once_written(running)
            for signum in ignored:
                os.killpg(proc.pid, signum)
            done.touch()
        _, stderr = proc.communicate(timeout=60)
        self.assertEqual(proc.returncode, 0, stderr)
        manifest = json.loads(self.manifest.read_text(encoding="utf-8"))
        self.assertEqual(manifest["restore_test"], "passed")

    def test_a_failed_ignored_signals_test_leaves_no_stand_in(self) -> None:
        once_written = UnfinishedRunTests._pid_once_written
        # Failed while the export's command waits, and while `restore-test` does.
        for stage in (1, 2):
            pids: list[int] = []

            def fail(case: UnfinishedRunTests, path: Path) -> int:
                pids.append(once_written(case, path))
                if len(pids) == stage:
                    raise AssertionError("as the test goes on")
                return pids[-1]

            test = UnfinishedRunTests("test_a_run_started_with_its_signals_ignored_goes_on")
            result = unittest.TestResult()
            with self.subTest(stage=stage):
                with mock.patch.object(UnfinishedRunTests, "_pid_once_written", fail):
                    test.run(result)
                self.assertEqual(len(result.failures), 1, result.errors)
                deadline = time.monotonic() + 30.0
                while True:
                    try:
                        os.kill(pids[-1], 0)
                    except ProcessLookupError:
                        break
                    if time.monotonic() > deadline:
                        os.kill(pids[-1], signal.SIGKILL)
                        self.fail("the stand-in outlived the test")
                    time.sleep(0.02)

    def test_no_command_can_dump_core(self) -> None:
        """Ctrl-\\ ends them as well, and a core of one would hold the export."""
        seen = self.tmp / "core-limit"
        self.env["MUSTER_MUSTERD_BIN"] = self._tool(
            "musterd",
            f'exec "{sys.executable}" -I -c \'import resource; '
            f'print(*resource.getrlimit(resource.RLIMIT_CORE), file=open("{seen}", "w"))\'',
        )
        # On Linux 1 stops a dump to a pipe as well, which 0 doesn't. Elsewhere only 0 is sure.
        low = "1" if sys.platform == "linux" else "0"
        for hard, soft in (("4096", low), ("0", "0")):
            with self.subTest(hard_limit=hard):
                # In a process of its own: a hard limit can't be raised again.
                lower = (sys.executable, "-I", "-c", RUN_WITH_CORE_LIMIT, hard)
                proc = self._start(prefix=lower)
                _, stderr = proc.communicate(timeout=60)
                self.assertEqual(proc.returncode, 0, stderr)
                self.assertEqual(seen.read_text().split(), [soft, hard])

    def test_a_failed_restore_test_fails_though_sigchld_was_inherited_as_ignored(self) -> None:
        """The kernel then reaps every child itself, and `subprocess` takes that for exit 0."""
        self.env["MUSTER_MUSTERD_BIN"] = self._tool("musterd", "echo torn; exit 9")
        previous = signal.signal(signal.SIGCHLD, signal.SIG_IGN)
        try:
            proc = self._start()
        finally:
            signal.signal(signal.SIGCHLD, previous)
        _, stderr = proc.communicate(timeout=60)
        self.assertEqual(proc.returncode, 1, stderr)
        manifest = json.loads(self.manifest.read_text(encoding="utf-8"))
        self.assertEqual(manifest["restore_test"], "failed")

    def test_a_stopped_run_lets_restore_test_stop_its_server(self) -> None:
        # A `restore-test` that, like musterd's, ends its own server when asked to stop.
        started = self.tmp / "server.pid"
        self.env["MUSTER_MUSTERD_BIN"] = self._tool(
            "musterd",
            "sleep 3571 </dev/null >/dev/null 2>&1 &\n"
            "server=$!\n"
            "trap 'kill $server; wait $server; exit 1' TERM\n"
            f'echo $server > "{started}"\n'
            "wait",
        )
        proc = self._start()
        server = self._pid_once_written(started)
        proc.send_signal(signal.SIGTERM)
        _, stderr = proc.communicate(timeout=60)
        self.assertEqual(proc.returncode, 1, stderr)
        self._assert_no_export("stopped by SIGTERM")
        command = subprocess.run(
            ["ps", "-o", "command=", "-p", str(server)], capture_output=True, text=True
        ).stdout
        if "sleep 3571" in command:
            os.kill(server, signal.SIGKILL)
            self.fail("restore-test's server outlived the run")

    def _config(self, server: StubSurreal, export_dir: Path, **overrides: str) -> object:
        tools = {
            "surreal_bin": self.env["MUSTER_SURREAL_BIN"],
            "musterd_bin": self.env["MUSTER_MUSTERD_BIN"],
            "muster_bin": "muster",
            "age_bin": self.env["MUSTER_AGE_BIN"],
            "zstd_bin": self.env["MUSTER_ZSTD_BIN"],
            **overrides,
        }
        return mb.Config(
            export_dir=export_dir,
            age_recipient=FAKE_RECIPIENT,
            retention_hourly=48,
            retention_daily=30,
            surreal_endpoint=f"http://127.0.0.1:{server.server_port}",
            pass_file=Path(self.env["MUSTER_BACKUP_PASS_FILE"]),
            daily_jsonl=False,
            **tools,
        )

    def _stub_server(self) -> StubSurreal:
        server = StubSurreal(busy=False)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return server

    def test_a_signal_while_another_error_unwinds_still_cleans_up(self) -> None:
        """The age that passed the startup check is gone when `zstd | age` starts, so that
        error is unwinding when SIGTERM lands, first just before `zstd` is stopped, then just
        before the plaintext is removed."""
        server = self._stub_server()
        now = datetime(2026, 12, 9, 18, 0, 0, tzinfo=timezone.utc)
        for hooked in ("stop_procs", "rmtree"):
            with self.subTest(signal_before=hooked):
                export_dir = self.tmp / f"exports-{hooked}"
                work_dir = self.tmp / f"work-{hooked}"
                work_dir.mkdir()
                cfg = self._config(
                    server,
                    export_dir,
                    age_bin=self._tool("once-age", 'cat > "$4"; rm "$0"'),
                    zstd_bin=self._tool("slow-zstd", "exec sleep 300"),
                )
                spawned: list[int] = []
                self.addCleanup(reap_if_alive, spawned)
                orig_popen = mb._popen

                def popen(cmd: list[str], **kwargs: object) -> object:
                    proc = orig_popen(cmd, **kwargs)
                    spawned.append(proc.pid)
                    return proc

                owner, name = (mb, "_stop_procs") if hooked == "stop_procs" else (shutil, "rmtree")
                orig = getattr(owner, name)
                calls: list[None] = []

                def signal_first(*args: object, **kwargs: object) -> None:
                    calls.append(None)
                    if len(calls) == 1:
                        os.kill(os.getpid(), signal.SIGTERM)
                    orig(*args, **kwargs)

                with installed_stop_signals(), mock.patch.object(
                    tempfile, "tempdir", str(work_dir)
                ), mock.patch.object(mb, "_popen", popen), mock.patch.object(
                    owner, name, signal_first
                ):
                    with self.assertRaises(mb.Terminated) as stopped:
                        mb.run_backup(cfg, now=now)

                # The error that was unwinding, which the signal replaced.
                self.assertIsInstance(stopped.exception.__context__, BaseException)
                # The age check, the export, restore-test and zstd.
                self.assertEqual(len(spawned), 4)
                for pid in spawned:
                    with self.assertRaises(ProcessLookupError):
                        os.kill(pid, 0)
                manifest_path = export_dir / "muster-20261209T180000Z.manifest.json"
                manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
                self.assertEqual(manifest["restore_test"], "not_run")
                self.assertEqual(
                    [p.name for p in export_dir.iterdir() if p.name != mb.BACKUP_LOCK_FILENAME],
                    [manifest_path.name],
                )
                self.assertEqual(list(work_dir.iterdir()), [])

    def test_a_run_stopped_after_the_hourly_export_keeps_its_passed_manifest(self) -> None:
        started = self.tmp / "daily.pid"
        self.env["MUSTER_DAILY_JSONL"] = "1"
        self.env["MUSTER_MUSTER_BIN"] = self._tool(
            "muster", f'echo $$ >> "{started}"; exec sleep 300'
        )
        proc = self._start()
        child = self._pid_once_written(started)
        proc.send_signal(signal.SIGTERM)
        _, stderr = proc.communicate(timeout=60)
        self.assertEqual(proc.returncode, 1, stderr)
        manifest = json.loads(self.manifest.read_text(encoding="utf-8"))
        self.assertEqual(manifest["restore_test"], "passed")
        self.assertTrue((self.export_dir / manifest["file"]).is_file())
        with self.assertRaises(ProcessLookupError):
            os.kill(child, 0)

    def test_a_signal_during_export_start_stops_the_child_and_records_the_missed_hour(self) -> None:
        """Hits the window between child creation and communicate() deterministically.

        For each stop signal, with the binary given as an absolute path and looked up on
        PATH (which start the child differently where `posix_spawn` is used), the signal is
        sent inside `Popen._close_pipe_fds` (before `Popen.__init__` returns) and right
        after `Popen.__init__` returns (before `communicate()` starts).
        """
        surreal_abs = self._tool("surreal", "exec sleep 300")
        server = self._stub_server()
        now = datetime(2026, 12, 9, 18, 0, 0, tzinfo=timezone.utc)

        cases = [
            (signum, surreal_bin, hook_point)
            for signum in SENT_SIGNALS
            for surreal_bin in (surreal_abs, "surreal")
            for hook_point in ("close_pipe_fds", "after_init")
        ]
        for signum, surreal_bin, hook_point in cases:
            how = spawn_path(surreal_bin)
            found = "absolute" if os.path.dirname(surreal_bin) else "on_path"
            label = f"{signum.name}_{found}_{how}_{hook_point}"
            with self.subTest(case=label):
                export_dir = self.tmp / f"exports-{label}"
                work_dir = self.tmp / f"work-{label}"
                work_dir.mkdir()
                cfg = self._config(server, export_dir, surreal_bin=surreal_bin)
                spawned: list[int] = []
                self.addCleanup(reap_if_alive, spawned)

                def is_surreal(popen: subprocess.Popen[object]) -> bool:
                    args = popen.args
                    first = args[0] if isinstance(args, (list, tuple)) and args else str(args)
                    return os.path.basename(str(first)) == "surreal"

                if hook_point == "close_pipe_fds":
                    orig = subprocess.Popen._close_pipe_fds

                    def hooked(popen: subprocess.Popen[object], *a: object, **kw: object) -> object:
                        if is_surreal(popen) and popen.pid is not None:
                            spawned.append(popen.pid)
                            os.kill(os.getpid(), signum)
                        return orig(popen, *a, **kw)

                    patch_target = mock.patch.object(subprocess.Popen, "_close_pipe_fds", hooked)
                else:
                    orig_init = subprocess.Popen.__init__

                    def hooked_init(
                        popen: subprocess.Popen[object], *a: object, **kw: object
                    ) -> None:
                        orig_init(popen, *a, **kw)
                        if is_surreal(popen) and popen.pid is not None:
                            spawned.append(popen.pid)
                            os.kill(os.getpid(), signum)

                    patch_target = mock.patch.object(subprocess.Popen, "__init__", hooked_init)

                by_posix_spawn: list[bool] = []
                orig_posix_spawn = subprocess.Popen._posix_spawn

                def spy(popen: subprocess.Popen[object], *a: object, **kw: object) -> object:
                    if is_surreal(popen):
                        by_posix_spawn.append(True)
                    return orig_posix_spawn(popen, *a, **kw)

                with installed_stop_signals(), contextlib.ExitStack() as stack:
                    stack.enter_context(
                        mock.patch.dict(os.environ, {"PATH": f"{self.tmp}:{self.env['PATH']}"})
                    )
                    stack.enter_context(mock.patch.object(tempfile, "tempdir", str(work_dir)))
                    stack.enter_context(patch_target)
                    stack.enter_context(mock.patch.object(subprocess.Popen, "_posix_spawn", spy))
                    with self.assertRaises(mb.Terminated):
                        mb.run_backup(cfg, now=now)

                # The label says how the child was really started.
                self.assertEqual(bool(by_posix_spawn), how == "posix_spawn")
                self.assertEqual(len(spawned), 1, f"expected one surreal spawn in {label}")
                child = spawned[0]
                with self.assertRaises(ProcessLookupError):
                    os.kill(child, 0)
                manifest_path = export_dir / "muster-20261209T180000Z.manifest.json"
                manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
                self.assertEqual(manifest["restore_test"], "not_run")
                self.assertIsNone(manifest["file"])
                self.assertIsNone(manifest["sha256"])
                self.assertTrue(manifest["error"].startswith(f"stopped by {signum.name}"))
                self.assertEqual(
                    [p.name for p in export_dir.iterdir() if p.name != mb.BACKUP_LOCK_FILENAME],
                    [manifest_path.name],
                )
                self.assertEqual(list(work_dir.iterdir()), [])
                self.assertEqual(mb._stop_deferred, 0)
                self.assertIsNone(mb._stop_pending)

    def test_sigterm_during_compress_and_encrypt_stops_both_children(self) -> None:
        """SIGTERM during startup or execution of `zstd | age` stops and reaps both children."""
        src = self.tmp / "plain.surql"
        src.write_text("OPTION IMPORT;\n", encoding="utf-8")
        zstd_bin = self._tool("slow-zstd", "exec sleep 300")
        age_bin = self._tool("slow-age", "exec sleep 300")

        for hook_point in ("zstd_start", "age_start", "communicate"):
            with self.subTest(hook=hook_point):
                dest = self.tmp / f"out-{hook_point}.surql.zst.age"
                spawned: list[int] = []
                self.addCleanup(reap_if_alive, spawned)
                orig_close = subprocess.Popen._close_pipe_fds
                orig_comm = subprocess.Popen.communicate

                def hooked_close(popen: subprocess.Popen[object], *a: object, **kw: object) -> object:
                    if popen.pid is not None:
                        spawned.append(popen.pid)
                        args = popen.args
                        first = os.path.basename(str(args[0] if isinstance(args, (list, tuple)) else args))
                        if (hook_point == "zstd_start" and first == "slow-zstd") or (
                            hook_point == "age_start" and first == "slow-age"
                        ):
                            os.kill(os.getpid(), signal.SIGTERM)
                    return orig_close(popen, *a, **kw)

                def hooked_comm(popen: subprocess.Popen[object], *a: object, **kw: object) -> object:
                    if hook_point == "communicate":
                        os.kill(os.getpid(), signal.SIGTERM)
                    return orig_comm(popen, *a, **kw)

                with installed_stop_signals(), contextlib.ExitStack() as stack:
                    stack.enter_context(
                        mock.patch.object(subprocess.Popen, "_close_pipe_fds", hooked_close)
                    )
                    stack.enter_context(
                        mock.patch.object(subprocess.Popen, "communicate", hooked_comm)
                    )
                    with self.assertRaises(mb.Terminated):
                        mb.compress_and_encrypt(
                            src,
                            dest,
                            recipient=FAKE_RECIPIENT,
                            zstd_bin=zstd_bin,
                            age_bin=age_bin,
                        )

                expected_spawns = 1 if hook_point == "zstd_start" else 2
                self.assertEqual(len(spawned), expected_spawns)
                for pid in spawned:
                    with self.assertRaises(ProcessLookupError):
                        os.kill(pid, 0)
                self.assertEqual(mb._stop_deferred, 0)
                self.assertIsNone(mb._stop_pending)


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


class ScratchSurreal:
    """A throwaway SurrealDB 4.0.1 with Muster's database, users and schema, as on the PC.

    Seeded with a project, an open task and a claimed one, each with the events the store
    would have written. Stopped by the test's cleanup.
    """

    ROOT_PASS = "root-scratch-pass-98765"
    BACKUP_PASS = "viewer-scratch-pass-54321"
    ADMIN_PASS = "admin-scratch-pass-12345"

    def __init__(self, test: unittest.TestCase, surreal_bin: str) -> None:
        self.port = self._free_port()
        self.endpoint = f"http://127.0.0.1:{self.port}"
        env = {k: v for k, v in os.environ.items() if not k.startswith("SURREAL_")}
        env["SURREAL_USER"] = "root"
        env["SURREAL_PASS"] = self.ROOT_PASS
        server = subprocess.Popen(
            [
                surreal_bin,
                "start",
                "--bind",
                f"127.0.0.1:{self.port}",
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
        test.addCleanup(self._stop, server)
        self._wait_ready()
        self.root_tok = json.loads(
            mb._http_request(
                f"{self.endpoint}/signin",
                method="POST",
                headers={"Accept": "application/json", "Content-Type": "application/json"},
                body=json.dumps({"user": "root", "pass": self.ROOT_PASS}).encode("utf-8"),
            ).decode("utf-8")
        )["token"]
        self.sql(
            "DEFINE NAMESPACE IF NOT EXISTS muster; USE NS muster; "
            "DEFINE DATABASE IF NOT EXISTS main STRICT; USE DB main; "
            f"DEFINE USER muster_admin ON DATABASE PASSWORD '{self.ADMIN_PASS}' ROLES OWNER "
            "DURATION FOR TOKEN 1h, FOR SESSION NONE; "
            f"DEFINE USER muster_backup ON DATABASE PASSWORD '{self.BACKUP_PASS}' ROLES VIEWER "
            "DURATION FOR TOKEN 1h, FOR SESSION NONE;",
            in_db=False,
        )
        migrations_dir = REPO_ROOT / "schema" / "migrations"
        self.migrations = sorted(migrations_dir.glob("*.surql"))
        for idx, mig in enumerate(self.migrations, start=1):
            self.sql(mig.read_text(encoding="utf-8"))
            self.sql(
                f"CREATE schema_migration:{idx} SET name = '{mig.stem}', "
                "applied_at = d'2026-12-09T00:00:00Z';"
            )
        token = "c" * 64
        self.sql(
            "CREATE project:uwb SET name = 'UWB', next_number = 3; "
            "CREATE task:['uwb', 1] SET project = project:uwb, title = 'Ship B1', "
            "body = 'Hourly backups', kind = 'task', priority = 1, status = 'open', "
            "labels = ['backup'], acceptance = [], files = [], claim_epoch = 0, rev = 1; "
            "CREATE event:e01 SET task = task:['uwb', 1], task_rev = 1, task_seq = 0, "
            "actor = 'mac:orch', machine = 'mac', verb = 'created', "
            "after = { status: 'open' }, at = d'2026-12-09T12:00:00Z'; "
            "CREATE task:['uwb', 2] SET project = project:uwb, title = 'Held', "
            "kind = 'task', priority = 2, status = 'in_progress', labels = [], acceptance = [], "
            "files = [], claim_epoch = 1, rev = 2, claim = { agent: 'mac:w1', "
            f"token: '{token}', epoch: 1, claimed_at: d'2026-12-09T12:00:00Z', "
            "lease_until: time::now() + 1h }; "
            "CREATE event:e02 SET task = task:['uwb', 2], task_rev = 1, task_seq = 0, "
            "actor = 'mac:orch', machine = 'mac', verb = 'created', "
            "after = { status: 'open' }, at = d'2026-12-09T12:00:00Z'; "
            "CREATE event:e03 SET task = task:['uwb', 2], task_rev = 2, task_seq = 0, "
            "actor = 'mac:w1', machine = 'mac', verb = 'claimed', before = { status: 'open' }, "
            "after = { status: 'in_progress', claim: { agent: 'mac:w1', epoch: 1 } }, "
            "at = d'2026-12-09T12:00:00Z';"
        )

    @staticmethod
    def _free_port() -> int:
        for _ in range(64):
            port = random.randint(23000, 24499)
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
                try:
                    s.bind(("127.0.0.1", port))
                    return port
                except OSError:
                    continue
        raise RuntimeError("no free port in 23000..24499")

    @staticmethod
    def _stop(server: subprocess.Popen[bytes]) -> None:
        server.terminate()
        try:
            server.wait(timeout=10)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait()

    def _wait_ready(self) -> None:
        deadline = time.monotonic() + 30.0
        while time.monotonic() < deadline:
            try:
                payload = json.dumps({"user": "root", "pass": self.ROOT_PASS}).encode("utf-8")
                req = urllib.request.Request(
                    f"{self.endpoint}/signin",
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
        raise RuntimeError(f"scratch SurrealDB at {self.endpoint} did not become ready")

    def sql(self, query: str, *, in_db: bool = True) -> list[dict[str, object]]:
        """Runs `query` as root, in muster/main unless `in_db` is false; every statement must pass."""
        headers = {
            "Accept": "application/json",
            "Content-Type": "text/plain",
            "Authorization": f"Bearer {self.root_tok}",
        }
        if in_db:
            headers["Surreal-NS"] = "muster"
            headers["Surreal-DB"] = "main"
        raw = mb._http_request(
            f"{self.endpoint}/sql", method="POST", headers=headers, body=query.encode("utf-8")
        )
        stmts = json.loads(raw.decode("utf-8"))
        for idx, stmt in enumerate(stmts):
            if stmt.get("status") != "OK":
                raise AssertionError(f"statement {idx} failed: {stmt!r}")
        return stmts


def require_surreal_and_musterd(test: unittest.TestCase) -> tuple[str, str]:
    """The two real binaries, with the test's environment sandboxed for `musterd`."""
    pair = resolve_surreal_and_musterd()
    if pair is None:
        test.skipTest(
            "surreal 4.0.1 or musterd binary not available (set MUSTER_REQUIRE_SURREAL=1 to fail)"
        )
    sandbox_musterd(test)
    return pair


def sandbox_musterd(test: unittest.TestCase) -> None:
    """Gives the processes `test` starts a home and a runtime directory of their own, so its
    `musterd` can't reach the one this user runs (GitHub #181). As `muster-testkit`'s
    `Sandbox`: a `musterd` built for tests, as CI's is, refuses to run outside one."""
    tmp = tempfile.TemporaryDirectory()
    test.addCleanup(tmp.cleanup)
    root = Path(tmp.name)
    home = root / "home"
    runtime = root / "run"
    for directory in (home, runtime):
        directory.mkdir(mode=0o700)
    env = mock.patch.dict(
        os.environ,
        {
            "MUSTER_TEST_ROOT": str(root),
            "HOME": str(home),
            "XDG_RUNTIME_DIR": str(runtime),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_DATA_HOME": str(home / ".local" / "share"),
            "XDG_STATE_HOME": str(home / ".local" / "state"),
            "XDG_CACHE_HOME": str(home / ".cache"),
        },
    )
    env.start()
    test.addCleanup(env.stop)


class Race(NamedTuple):
    """What `ExportGuardTests._race` saw."""

    taken: int  # exports taken
    torn: int  # of those, torn
    refused: int  # attempts refused
    overlapped: int  # attempts made to overlap a writer commit
    overlapped_taken: int  # of those, taken


class ExportGuardTests(unittest.TestCase):
    """The export guard against a real SurrealDB 4.0.1: a commit to `task` or `event` between
    its reads refuses the export, whether or not it moves the counts."""

    def setUp(self) -> None:
        surreal_bin, musterd_bin = require_surreal_and_musterd(self)
        self.db = ScratchSurreal(self, surreal_bin)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        pass_file = self.tmp / "backup.pass"
        pass_file.write_text(f"{ScratchSurreal.BACKUP_PASS}\n", encoding="utf-8")
        os.chmod(pass_file, 0o600)
        self.cfg = mb.Config(
            export_dir=self.tmp / "exports",
            age_recipient=FAKE_RECIPIENT,
            retention_hourly=48,
            retention_daily=30,
            surreal_endpoint=self.db.endpoint,
            surreal_bin=surreal_bin,
            musterd_bin=musterd_bin,
            muster_bin="muster",
            # Encryption isn't what these test: `zstd -q -c SRC` and `age -r KEY -o DEST`.
            age_bin=self._tool("age", 'if [ "$3" = -o ]; then cat > "$4"; else cat >/dev/null; fi'),
            zstd_bin=self._tool("zstd", 'cat "$3"'),
            pass_file=pass_file,
            daily_jsonl=False,
        )
        self.now = datetime(2026, 12, 9, 18, 0, 0, tzinfo=timezone.utc)
        self.manifest = self.cfg.export_dir / "muster-20261209T180000Z.manifest.json"
        self.exports = 0

    def _tool(self, name: str, body: str) -> str:
        path = self.tmp / name
        path.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
        os.chmod(path, 0o755)
        return str(path)

    def _back_up_writing(self, write: str | None) -> dict[str, object]:
        """Runs a backup that commits `write` as root after each export, before the guard's
        second read: the window in which a torn export's write would land."""
        export = mb.run_surreal_export

        def export_then_write(cfg: object, password: str, dest: Path) -> None:
            export(cfg, password, dest)
            self.exports += 1
            if write is not None:
                self.db.sql(write)

        with mock.patch.object(mb, "run_surreal_export", export_then_write):
            return mb.run_backup(self.cfg, now=self.now)

    def _counts(self) -> list[object]:
        return [
            stmt["result"]
            for stmt in self.db.sql(
                "SELECT count() AS n FROM task GROUP ALL; SELECT count() AS n FROM event GROUP ALL;"
            )
        ]

    def _assert_busy(self, write: str) -> str:
        with self.assertRaises(mb.DatabaseBusy) as ctx:
            self._back_up_writing(write)
        self.assertEqual(self.exports, mb.MAX_EXPORT_ATTEMPTS)
        manifest = json.loads(self.manifest.read_text(encoding="utf-8"))
        self.assertEqual(manifest["restore_test"], "not_run")
        self.assertIsNone(manifest["file"])
        self.assertEqual(manifest["error"], str(ctx.exception))
        self.assertIn("commit(s) to task or event in the change feed", manifest["error"])
        return manifest["error"]

    def test_a_quiet_export_is_taken(self) -> None:
        manifest = self._back_up_writing(None)
        self.assertEqual(self.exports, 1)
        self.assertEqual(manifest["restore_test"], "passed")
        self.assertEqual((manifest["tasks"], manifest["events"]), (2, 3))

    def test_a_write_that_records_an_event_during_the_export_is_refused(self) -> None:
        error = self._assert_busy(
            "LET $t = (UPDATE ONLY task:['uwb', 1] SET title = 'Ship B1 now', rev += 1 "
            "RETURN AFTER); "
            "CREATE event SET task = $t.id, task_rev = $t.rev, task_seq = 0, actor = 'mac:orch', "
            "machine = 'mac', verb = 'edited', at = time::now();"
        )
        # The event count moved as well.
        self.assertIn("counts moved", error)

    def test_a_renewal_during_the_export_is_refused_though_no_count_moves(self) -> None:
        before = self._counts()
        error = self._assert_busy(
            "UPDATE task:['uwb', 2] SET claim.lease_until = time::now() + 1h, rev += 1;"
        )
        self.assertEqual(self._counts(), before)
        self.assertNotIn("counts moved", error)

    def test_an_event_deleted_for_one_added_during_the_export_is_refused(self) -> None:
        # The archive job's delete in the same window as a write: the counts stay level.
        self.db.sql("REMOVE EVENT append_only ON event;")
        before = self._counts()
        error = self._assert_busy(
            "DELETE (SELECT VALUE id FROM event WHERE task = task:['uwb', 1] "
            "ORDER BY task_rev LIMIT 1)[0]; "
            "LET $t = (UPDATE ONLY task:['uwb', 1] SET title = 'Ship B1 now', rev += 1 "
            "RETURN AFTER); "
            "CREATE event SET task = $t.id, task_rev = $t.rev, task_seq = 0, actor = 'mac:orch', "
            "machine = 'mac', verb = 'edited', at = time::now();"
        )
        self.assertEqual(self._counts()[0], before[0])
        self.assertNotIn("counts moved", error)

    # An edit as the store commits it: the task's `rev` and its event's `task_rev` move
    # together, in one transaction.
    EDIT = (
        "BEGIN; "
        "LET $t = (UPDATE ONLY task:['uwb', 1] SET rev += 1 RETURN AFTER); "
        "CREATE event SET task = $t.id, task_rev = $t.rev, task_seq = 0, actor = 'mac:orch', "
        "machine = 'mac', verb = 'edited', at = time::now(); "
        "COMMIT;"
    )

    # The same edit with an old event deleted in its commit, as B3's archive may do in the
    # same window: the task and event counts stay level, so only the change feed shows it.
    EDIT_LEVEL = EDIT.replace(
        "BEGIN; ", "BEGIN; DELETE (SELECT VALUE id FROM event WHERE task = NONE LIMIT 1)[0]; "
    )

    def _torn(self, manifest: dict[str, object]) -> bool:
        """Whether a taken export holds task 1 at another `rev` than its newest event's.

        The stubbed zstd and age leave the export as plain text."""
        text = (self.cfg.export_dir / str(manifest["file"])).read_text(encoding="utf-8")
        task = re.search(r"id: task:\['uwb', 1\], .*?, rev: (\d+)u32", text)
        events = re.findall(r"task: task:\['uwb', 1\], task_rev: (\d+)u32", text)
        assert task is not None and events, "the export lacks task 1 or its events"
        return int(task.group(1)) != max(int(rev) for rev in events)

    def test_a_commit_between_the_first_read_and_the_export_is_refused(self) -> None:
        # The commit lands after the guard's first read, before `surreal export` starts: the
        # export holds it in full, but the guard can't tell, so it refuses.
        snapshot = mb.take_snapshot
        reads = 0

        def write_after_first_read(endpoint: str, token: str, since: int) -> object:
            nonlocal reads
            reads += 1
            taken = snapshot(endpoint, token, since)
            if reads % 2 == 1:
                self.db.sql(self.EDIT)
            return taken

        with mock.patch.object(mb, "take_snapshot", write_after_first_read):
            with self.assertRaises(mb.DatabaseBusy):
                mb.run_backup(self.cfg, now=self.now)
        self.assertEqual(reads, 2 * mb.MAX_EXPORT_ATTEMPTS)

    # Every this-many attempts, from the first, `_race` makes the writer commit between the
    # guard's two reads, whatever the timing.
    OVERLAP_EVERY = 5

    def _race(self, *, guard: bool, gaps: tuple[float, ...], runs: int) -> Race:
        """Runs `runs` backups while a writer commits edits that keep the counts level, with
        `gaps` between them, and counts what happened.

        4.0.1's export is one snapshot (docs/reviews/surrealdb-docs.md, N1), so the export
        here is made to tear as one that isn't would: everything up to `task` from one
        export, then `task` from a second taken a moment later.

        Most attempts race the writer freely, and whether a commit lands in one is timing:
        on a quiet or a fast machine ten runs may have none. So every `OVERLAP_EVERY`-th
        attempt waits, after its first export, for a writer commit that began after the
        guard's first read: the guard must refuse that attempt, and without the guard its
        export is torn."""
        export = mb.run_surreal_export
        rng = random.Random(130)
        attempts = 0
        commits = 0
        committed = threading.Condition()
        overlapped: set[int] = set()

        def tearing_export(cfg: object, password: str, dest: Path) -> None:
            nonlocal attempts
            attempts += 1
            # The guard's first read is done: `run_backup` takes it before the export.
            with committed:
                started = commits
            export(cfg, password, dest)
            if attempts % self.OVERLAP_EVERY == 1:
                # Commit `started + 1` may have landed before the first read, its answer
                # still on the way; commit `started + 2` began after it was counted, so after
                # that read, and it has landed once it is counted.
                with committed:
                    self.assertTrue(
                        committed.wait_for(lambda: commits >= started + 2, timeout=30),
                        "the writer stopped committing",
                    )
                overlapped.add(attempts)
            time.sleep(rng.choice((0.0, 0.05, 0.2)))
            later = dest.with_name("later.surql")
            export(cfg, password, later)
            marker = "-- TABLE DATA: task\n"
            head = dest.read_text(encoding="utf-8").split(marker)[0]
            tail = later.read_text(encoding="utf-8").split(marker)[1]
            later.unlink()
            dest.write_text(head + marker + tail, encoding="utf-8")

        self.db.sql(
            "REMOVE EVENT append_only ON event; FOR $i IN 1..3000 { CREATE event SET "
            "actor = 'admin', machine = 'musterd', verb = 'edited', at = d'2025-01-01T00:00:00Z' };"
        )
        stop = threading.Event()

        def writer() -> None:
            nonlocal commits
            gap = random.Random(1306)
            while not stop.is_set():
                self.db.sql(self.EDIT_LEVEL)
                with committed:
                    commits += 1
                    committed.notify_all()
                stop.wait(gap.choice(gaps))

        thread = threading.Thread(target=writer)
        thread.start()
        taken = torn = overlapped_taken = 0
        try:
            with contextlib.ExitStack() as stack:
                stack.enter_context(mock.patch.object(mb, "run_surreal_export", tearing_export))
                if not guard:
                    # Without the guard the manifest's counts, read after the export, may
                    # not be the export's, so the restore test is skipped too.
                    stack.enter_context(
                        mock.patch.object(mb, "changed_during", lambda before, after: None)
                    )
                    stack.enter_context(
                        mock.patch.object(mb, "run_restore_test", lambda *args: (True, ""))
                    )
                for run in range(runs):
                    try:
                        manifest = mb.run_backup(self.cfg, now=self.now + timedelta(hours=run))
                    except mb.DatabaseBusy:
                        continue
                    taken += 1
                    torn += self._torn(manifest)
                    # A taken export is its run's last attempt.
                    overlapped_taken += attempts in overlapped
        finally:
            stop.set()
            thread.join()
        return Race(taken, torn, attempts - taken, len(overlapped), overlapped_taken)

    def test_no_export_taken_under_a_writer_loop_is_torn(self) -> None:
        # Gaps from none to longer than an attempt, so some exports are taken; the attempts
        # made to overlap the writer are refused, and so may some of the others be.
        race = self._race(guard=True, gaps=(0.0, 0.05, 0.3, 2.0), runs=10)
        self.assertEqual(race.torn, 0, f"{race.torn} of {race.taken} exports taken were torn")
        self.assertGreater(race.taken, 0)
        self.assertGreater(race.overlapped, 0)
        self.assertEqual(race.overlapped_taken, 0, f"{race}")
        self.assertGreaterEqual(race.refused, race.overlapped)

    def test_the_writer_loop_tears_an_export_the_guard_does_not_watch(self) -> None:
        # The control for the test above (rule 17): without the guard the same writer tears
        # an export, so the race the guard refuses does happen; it tears every export made
        # to overlap it.
        race = self._race(guard=False, gaps=(0.0, 0.01), runs=6)
        self.assertEqual(race.taken, 6)
        self.assertEqual(race.overlapped_taken, race.overlapped)
        self.assertGreater(race.overlapped, 0)
        self.assertGreaterEqual(race.torn, race.overlapped)


class EndToEndSurrealBackupTests(unittest.TestCase):
    """Full pipeline test against a real scratch SurrealDB 4.0.1, musterd restore-test, zstd & age."""

    def test_full_backup_restore_test_encryption_and_bad_export_failure(self) -> None:
        surreal_bin, musterd_bin = require_surreal_and_musterd(self)
        age_tools = resolve_age_tools()
        if age_tools is None:
            self.skipTest("age / age-keygen not installed (set MUSTER_REQUIRE_AGE=1 to fail)")

        age_bin, keygen_bin = age_tools
        zstd_bin = resolve_tool("MUSTER_ZSTD_BIN", "zstd")
        assert zstd_bin is not None, "zstd must be installed"
        db = ScratchSurreal(self, surreal_bin)
        endpoint = db.endpoint
        backup_pass = ScratchSurreal.BACKUP_PASS
        migration_files = db.migrations
        self.assertGreaterEqual(len(migration_files), 1)

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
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
            self.assertEqual(manifest["tasks"], 2)
            self.assertEqual(manifest["events"], 3)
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
            db.sql("UPDATE task:['uwb', 1] SET status = 'in_progress';")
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


class UnencryptedEndToEndTests(unittest.TestCase):
    """`MUSTER_ENCRYPT=0` against a real scratch SurrealDB 4.0.1 and `musterd restore-test`,
    with neither `age` nor `zstd` on the run's path."""

    def test_an_unencrypted_run_writes_gzip_archives_that_restore(self) -> None:
        import gzip

        surreal_bin, musterd_bin = require_surreal_and_musterd(self)
        db = ScratchSurreal(self, surreal_bin)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            pass_file = tmp_path / "backup.pass"
            pass_file.write_text(f"{ScratchSurreal.BACKUP_PASS}\n", encoding="utf-8")
            os.chmod(pass_file, 0o600)
            fake_muster = tmp_path / "fake-muster"
            fake_muster.write_text(
                "#!/bin/sh\n"
                '[ "$1" = "export" ] && printf \'{"record":"project","key":"uwb"}\\n\' && exit 0\n'
                "exit 1\n",
                encoding="utf-8",
            )
            os.chmod(fake_muster, 0o755)
            export_dir = tmp_path / "exports"
            cfg = mb.Config(
                export_dir=export_dir,
                age_recipient="",
                retention_hourly=48,
                retention_daily=30,
                surreal_endpoint=db.endpoint,
                surreal_bin=surreal_bin,
                musterd_bin=musterd_bin,
                muster_bin=str(fake_muster),
                # Neither tool may run: a run that tried would fail.
                age_bin="/nonexistent/age",
                zstd_bin="/nonexistent/zstd",
                pass_file=pass_file,
                daily_jsonl=True,
                encrypt=False,
            )
            t1 = datetime(2026, 12, 9, 18, 0, 0, tzinfo=timezone.utc)
            manifest = mb.run_backup(cfg, now=t1)
            self.assertEqual(manifest["restore_test"], "passed")
            self.assertEqual(manifest["file"], "muster-20261209T180000Z.surql.gz")
            archive = export_dir / str(manifest["file"])
            self.assertEqual(stat.S_IMODE(archive.stat().st_mode), 0o600)
            self.assertEqual(mb.sha256_file(archive), manifest["sha256"])
            surql = gzip.decompress(archive.read_bytes()).decode("utf-8")
            self.assertIn("STRICT", surql)
            self.assertIn("Ship B1", surql)
            self.assertNotIn("DEFINE USER", surql)

            # The plaintext restores: restore-test on the decompressed export passes.
            plain = tmp_path / "restored.surql"
            plain.write_text(surql, encoding="utf-8")
            manifest_copy = tmp_path / "restored.manifest.json"
            manifest_copy.write_text(json.dumps(manifest), encoding="utf-8")
            passed, output = mb.run_restore_test(cfg, plain, manifest_copy)
            self.assertTrue(passed, output)

            daily = export_dir / "muster-daily-20261209.jsonl.gz"
            self.assertIn(b'"record":"project"', gzip.decompress(daily.read_bytes()))

            # Retention manages the .gz archives: past 48 hours, the first export goes, since
            # a later one is its day's newest; that one stays as the day's.
            mb.run_backup(cfg, now=t1 + timedelta(hours=1))
            mb.run_backup(cfg, now=t1 + timedelta(hours=49))
            self.assertFalse(archive.exists())
            self.assertTrue((export_dir / "muster-20261209T190000Z.surql.gz").is_file())
            self.assertTrue((export_dir / "muster-20261211T190000Z.surql.gz").is_file())

    def test_a_run_with_procedures_passes_and_one_that_lost_part_of_them_fails(self) -> None:
        """Definitions, runs and decisions go through the backup as every other row does, and
        its restore test is what says that they came back whole."""
        import gzip

        surreal_bin, musterd_bin = require_surreal_and_musterd(self)
        db = ScratchSurreal(self, surreal_bin)
        at = "d'2026-12-13T12:00:00Z'"
        by = f"actor = 'mac:orch', machine = 'mac', at = {at}"
        db.sql(
            "CREATE procedure:['uwb', 'pr', 1] SET project = project:uwb, name = 'pr', "
            f"version = 1, defined_by = 'mac:orch', defined_at = {at}, definition = {{ "
            "name: 'pr', step: [{ name: 'build', kind: 'work', next: 'audit' }, "
            "{ name: 'audit', kind: 'task', task: { title: 'Audit', body: '' } }] }; "
            "UPDATE project:uwb SET next_number = 5; "
            "CREATE task:['uwb', 3] SET project = project:uwb, title = 'Follows', kind = 'task', "
            "priority = 2, status = 'open', labels = [], acceptance = [], files = [], "
            "claim_epoch = 0, rev = 3, procedure = { name: 'pr', version: 1, step: 'audit', "
            "since: '2026-12-13T12:00:00Z', round: 1, rounds: { build: 1, audit: 1 }, heads: [], "
            "start: {}, evidence: { build: { fields: {}, by: 'mac:w', "
            "at: '2026-12-13T12:00:00Z', round: 1 } }, report: 'built', authors: ['mac:w'], "
            "awaits: 'uwb-4', breaches: 0 }, decisions = [{ n: 1, question: 'Which name?', "
            f"options: [], to: 'person', by: 'mac:w', at: {at} }}]; "
            "CREATE task:['uwb', 4] SET project = project:uwb, title = 'Audit', kind = 'task', "
            "priority = 2, status = 'open', labels = [], acceptance = [], files = [], "
            "claim_epoch = 0, rev = 1, "
            "serves = { task: task:['uwb', 3], step: 'audit', round: 1 }; "
            f"CREATE event:p1 SET task = task:['uwb', 3], task_rev = 1, task_seq = 0, {by}, "
            "verb = 'created', after = { status: 'open' }; "
            f"CREATE event:p2 SET task = task:['uwb', 3], task_rev = 1, task_seq = 1, {by}, "
            "verb = 'procedure_started', after = { step: 'build', round: 1, ended: NULL }; "
            f"CREATE event:p3 SET task = task:['uwb', 3], task_rev = 2, task_seq = 0, {by}, "
            "verb = 'step_passed', after = { step: 'audit', round: 1, ended: NULL }; "
            f"CREATE event:p4 SET task = task:['uwb', 3], task_rev = 3, task_seq = 0, {by}, "
            "verb = 'decision_raised', after = { decisions: [{ n: 1, answered: false }] }; "
            f"CREATE event:p5 SET task = task:['uwb', 4], task_rev = 1, task_seq = 0, {by}, "
            "verb = 'created', after = { status: 'open' };"
        )
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            pass_file = tmp_path / "backup.pass"
            pass_file.write_text(f"{ScratchSurreal.BACKUP_PASS}\n", encoding="utf-8")
            os.chmod(pass_file, 0o600)
            export_dir = tmp_path / "exports"
            cfg = mb.Config(
                export_dir=export_dir,
                age_recipient="",
                retention_hourly=48,
                retention_daily=30,
                surreal_endpoint=db.endpoint,
                surreal_bin=surreal_bin,
                musterd_bin=musterd_bin,
                muster_bin="/nonexistent/muster",
                age_bin="/nonexistent/age",
                zstd_bin="/nonexistent/zstd",
                pass_file=pass_file,
                daily_jsonl=False,
                encrypt=False,
            )
            hour = datetime(2026, 12, 13, 18, 0, 0, tzinfo=timezone.utc)
            manifest = mb.run_backup(cfg, now=hour)
            self.assertEqual(manifest["restore_test"], "passed")
            self.assertEqual((manifest["tasks"], manifest["events"]), (4, 8))
            archive = export_dir / str(manifest["file"])
            surql = gzip.decompress(archive.read_bytes()).decode("utf-8")
            for held in ["procedure:['uwb', 'pr', 1]", "awaits: 'uwb-4'", "Which name?"]:
                self.assertIn(held, surql)

            # What a restore must not lose: each fails the run and keeps the last good export.
            db.sql("REMOVE EVENT procedure_immutable ON procedure;")
            for hours, damage, says in [
                (
                    1,
                    "UPDATE task:['uwb', 3] SET decisions = NONE;",
                    "decisions other than its newest decision event records",
                ),
                (
                    2,
                    "UPDATE task:['uwb', 4] SET serves = NONE;",
                    "awaits a task that doesn't exist or doesn't serve its run",
                ),
                (3, "DELETE procedure:['uwb', 'pr', 1];", "whose definition is missing"),
            ]:
                db.sql(damage)
                with self.assertRaises(mb.BackupError) as ctx:
                    mb.run_backup(cfg, now=hour + timedelta(hours=hours))
                self.assertIn("restore-test failed", str(ctx.exception))
                self.assertIn(says, str(ctx.exception))
                self.assertTrue(archive.is_file())



if __name__ == "__main__":
    unittest.main()
