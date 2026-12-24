"""Tests for ci_scope.py: which paths skip the Rust build, and that no Rust source reads one."""

import importlib.util
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
SCRIPT = HERE / "ci_scope.py"

spec = importlib.util.spec_from_file_location("ci_scope", SCRIPT)
ci_scope = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ci_scope)

FULL = {"rust": True, "backup": True}
LIGHT = {"rust": False, "backup": False}


def tracked():
    out = subprocess.run(["git", "ls-files", "-z"], cwd=ROOT, check=True, capture_output=True, text=True)
    return [p for p in out.stdout.split("\0") if p]


class Scope(unittest.TestCase):
    def test_paths_that_skip_rust(self):
        for path in (
            "tools/rex-agent/rex-agent", "tools/test_load_backlog.py", "tools/README.md",
            "tools/rex-agent/config.example.toml", "docs/roadmap.md", "docs/ui/README.md",
            "docs/spikes/s7/cmp.py", "deploy/ci-runner/setup-runner.sh", "deploy/install-pc.sh",
            "deploy/rex/muster.lua", "README.md", "AGENTS.md", ".claude/skills/muster-dev/SKILL.md",
        ):
            self.assertEqual(ci_scope.scope([path]), LIGHT, path)

    def test_paths_that_run_everything(self):
        for path in (
            "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "clippy.toml", "deny.toml",
            ".cargo/config.toml", ".config/nextest.toml", ".github/workflows/ci.yml",
            ".github/scripts/ci_scope.py", ".github/pull_request_template.md", "openapi.yaml",
            "schema/expected.json", "schema/migrations/0001_init.surql", "schema/README.md",
            "tests/golden/show.json", "tests/latency/notifier.py", "crates/muster/src/main.rs",
            "crates/muster-core/README.md", "crates/muster-ui/tests/fixtures/agents.json",
            "xtask/src/main.rs", "spikes/p0-1/run.sh", "docs/data-model.md", "docs/versioning.md",
            "deploy/launchd/launchd-run", "deploy/watchdog/muster-watchdog",
            ".claude/skills/muster/SKILL.md", "docs/spikes/s7/s7bench.rs", "tools/x/Cargo.toml",
            "tools/x/Cargo.lock", "a-new-file", "toolsmith/x.py", "docs",
        ):
            self.assertEqual(ci_scope.scope([path]), FULL, path)

    def test_one_rust_path_among_light_ones_runs_everything(self):
        self.assertEqual(ci_scope.scope(["docs/roadmap.md", "crates/muster/src/main.rs"]), FULL)

    def test_no_paths_run_everything(self):
        self.assertEqual(ci_scope.scope([]), FULL)

    def test_the_backup_jobs_run_their_tests_without_the_rust_suite(self):
        for path in (
            "deploy/backup/muster-backup", "deploy/systemd/muster-backup.timer",
            "deploy/macos-launcher/launcher.c",
        ):
            self.assertEqual(ci_scope.scope([path, "README.md"]), {"rust": False, "backup": True})


class NoRustSourceReadsALightFile(unittest.TestCase):
    def test_the_listed_files_exist(self):
        paths = tracked()
        for entry in ci_scope.READ_BY_RUST + ci_scope.BACKUP:
            self.assertTrue(any(ci_scope.under(p, (entry,)) for p in paths), entry)

    def test_no_string_in_a_rust_source_names_a_light_file(self):
        """Looks for each light file's path, or the end of it, in the string literals of every
        crate's sources, comments left out."""
        paths = set(tracked())
        ends = {}
        for path in filter(ci_scope.is_light, paths):
            parts = path.split("/")
            for n in range(len(parts)):
                ends.setdefault("/".join(parts[n:]), path)
        found = set()
        for source in paths:
            if not source.endswith(".rs") or not source.startswith(("crates/", "xtask/")):
                continue
            crate = source.split("/src/")[0].split("/tests/")[0]
            for line in (ROOT / source).read_text(encoding="utf-8").splitlines():
                if line.lstrip().startswith("//"):
                    continue
                for literal in re.findall(r'"([^"\\\s]+)"', line):
                    if (source, literal) in NOT_READ or literal in PROGRAMS:
                        continue
                    # include_str! starts at the source's folder, CARGO_MANIFEST_DIR at the crate's.
                    near = {
                        os.path.normpath(os.path.join(start, literal.lstrip("/")))
                        for start in (os.path.dirname(source), crate)
                    } & paths
                    if any(map(ci_scope.is_light, near)) or (
                        not near and re.sub(r"^(\.\./)+", "", literal) in ends
                    ):
                        found.add((source, literal))
        self.assertEqual(found, set(), "a file named here belongs in READ_BY_RUST, or in NOT_READ")


class BackupTestsReadOnlyWhatRunsThem(unittest.TestCase):
    def test_every_path_the_backup_tests_build_is_in_backup(self):
        """Looks for each `folder / "a" / "b"` in deploy/backup/'s Python tests that ends as a
        light file's path does: a change to that file must run them."""
        paths = [p for p in tracked() if ci_scope.is_light(p) and not ci_scope.under(p, ci_scope.BACKUP)]
        found = set()
        for test in (ROOT / "deploy" / "backup").glob("*test*.py"):
            for chain in re.findall(r'((?:\s*/\s*"[^"]+")+)', test.read_text(encoding="utf-8")):
                end = "/".join(re.findall(r'"([^"]+)"', chain))
                if "/" in end:
                    found |= {(test.name, p) for p in paths if p == end or p.endswith("/" + end)}
        self.assertEqual(found, set(), "a file named here belongs in BACKUP")


# Commands whose name is also a light file's.
PROGRAMS = {"rex-agent"}
# (Rust source, string): a light file's path that the source doesn't read.
NOT_READ = {("crates/muster-ui/src/markdown.rs", "docs/ui/README.md")}


class Main(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.env = {
            "PATH": os.environ["PATH"], "HOME": self.dir.name, "GIT_CONFIG_NOSYSTEM": "1",
            "GITHUB_OUTPUT": os.path.join(self.dir.name, "output"),
        }
        self.repo = os.path.join(self.dir.name, "repo")
        os.mkdir(self.repo)
        self.git("init", "-q", "-b", "main")
        self.commit("docs/a.md", "crates/x.rs")

    def git(self, *args):
        subprocess.run(
            ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", *args],
            cwd=self.repo, env=self.env, check=True, capture_output=True,
        )

    def commit(self, *paths):
        for path in paths:
            file = Path(self.repo, path)
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(f"{path} {os.urandom(8).hex()}\n", encoding="utf-8")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "x")

    def merge_of(self, change):
        """Leaves HEAD at the merge commit GitHub makes: main's head first, the branch second."""
        self.git("checkout", "-q", "-b", "branch")
        change()
        self.git("checkout", "-q", "main")
        self.commit("gained-on-main")
        self.git("merge", "-q", "--no-ff", "-m", "merge", "branch")

    def run_script(self, event="pull_request"):
        done = subprocess.run(
            [sys.executable, "-I", "-B", str(SCRIPT)], cwd=self.repo,
            env={**self.env, "GITHUB_EVENT_NAME": event}, capture_output=True, text=True,
        )
        output = Path(self.env["GITHUB_OUTPUT"])
        return done.returncode, output.read_text(encoding="utf-8") if output.exists() else ""

    def test_a_docs_pull_request_skips_rust_whatever_main_gained(self):
        self.merge_of(lambda: self.commit("docs/a.md"))
        self.assertEqual(self.run_script(), (0, "rust=false\nbackup=false\n"))

    def test_a_push_or_a_manual_run_runs_everything(self):
        self.merge_of(lambda: self.commit("docs/a.md"))
        for event in ("push", "workflow_dispatch", ""):
            Path(self.env["GITHUB_OUTPUT"]).unlink(missing_ok=True)
            self.assertEqual(self.run_script(event), (0, "rust=true\nbackup=true\n"), event)

    def test_moving_a_source_into_docs_runs_everything(self):
        def move():
            self.git("mv", "crates/x.rs", "docs/x.md")
            self.git("commit", "-q", "-m", "move")

        self.merge_of(move)
        self.assertEqual(self.run_script(), (0, "rust=true\nbackup=true\n"))

    def test_a_head_that_is_no_merge_fails_with_no_output(self):
        code, output = self.run_script()
        self.assertNotEqual(code, 0)
        self.assertEqual(output, "")


if __name__ == "__main__":
    unittest.main()
