#!/usr/bin/env python3
"""Decides which jobs of ci.yml and macos.yml have something to do, from the paths a pull request
changes.

The `scope` job of each runs it after a checkout with `fetch-depth: 2`:

    python3 -I -B .github/scripts/ci_scope.py

It writes two outputs to GITHUB_OUTPUT, each `true` or `false`:

  rust    run everything: fmt, clippy, the workspace's tests, the backup tests, cargo doc.
  backup  the backup jobs changed: build `musterd` and run their tests, even if rust is false.

`rust` is false only when every changed path is on the short list below: tools/, docs/, deploy/,
and Markdown at the root and in .claude/, without the files there that Rust reads. Any path the
list doesn't know, an empty diff, a checkout that isn't a pull request's merge commit, and every
event but pull_request run everything, so a mistake here costs time and not a missed test. Both
workflows also read a missing output, from a scope job that failed, as `true`.

test_ci_scope.py checks the list, and fails when a Rust source names a file the list calls light:
such a file belongs in READ_BY_RUST.
"""

import os
import subprocess
import sys

# Folders with nothing cargo builds or tests, less READ_BY_RUST.
LIGHT_FOLDERS = ("tools/", "docs/", "deploy/")

# In a light folder all the same, these run everything: a manifest, a lock file or a source.
RUST_SUFFIXES = (".rs", ".toml", ".lock", ".surql")

# Files and folders (ending in "/") outside the crates that a Rust test or source reads.
READ_BY_RUST = (
    ".claude/skills/muster/SKILL.md",  # crates/muster-ui/tests/agents.rs
    "deploy/launchd/",  # xtask/tests/launchd_run.rs
    "deploy/watchdog/",  # xtask/tests/watchdog.rs
    "docs/data-model.md",  # crates/muster-store/src/schema.rs
    "docs/malformed-task-keys.md",  # crates/muster-store/tests/claim.rs
    "docs/versioning.md",  # crates/muster-api/src/tests.rs
)

# What the tests in deploy/backup/ read: their own folder, the units they check and the launcher
# that p7_test.py compiles.
BACKUP = ("deploy/backup/", "deploy/macos-launcher/", "deploy/systemd/")


def under(path, entries):
    """Whether `path` is one of `entries`, or in one that is a folder."""
    return any(path.startswith(e) if e.endswith("/") else path == e for e in entries)


def is_light(path):
    """Whether a change to `path` can't change what cargo builds, or what a Rust test sees."""
    if under(path, READ_BY_RUST):
        return False
    if under(path, LIGHT_FOLDERS):
        # The tools' own config example isn't cargo's.
        return not path.endswith(RUST_SUFFIXES) or path == "tools/rex-agent/config.example.toml"
    # Markdown at the root (README.md, AGENTS.md) and the skills. A crate's README is its rustdoc.
    return path.endswith(".md") and ("/" not in path or path.startswith(".claude/"))


def scope(paths):
    """The outputs for a pull request that changes `paths`."""
    rust = not paths or not all(is_light(p) for p in paths)
    return {"rust": rust, "backup": rust or any(under(p, BACKUP) for p in paths)}


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout


def changed_paths():
    """The paths that differ between main and the merge commit GitHub checks out for a pull
    request, whose first parent is main's head. A rename counts as both of its paths."""
    git("rev-parse", "--verify", "--quiet", "HEAD^2")  # fails unless HEAD is a merge commit
    out = git("diff", "--name-only", "--no-renames", "-z", "HEAD^1", "HEAD")
    return [p for p in out.split("\0") if p]


def main():
    event = os.environ.get("GITHUB_EVENT_NAME", "")
    if event != "pull_request":
        outputs, why = scope([]), f"the event is {event or 'unknown'}, not pull_request"
    else:
        paths = changed_paths()
        outputs = scope(paths)
        heavy = [p for p in paths if not is_light(p)]
        why = f"{len(paths)} changed paths"
        if heavy:
            why += f", {len(heavy)} of them Rust's or unknown, such as {heavy[0]!r}"
    lines = [f"{name}={str(value).lower()}" for name, value in outputs.items()]
    print(f"{' '.join(lines)} ({why})")
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
        out.write("\n".join(lines) + "\n")


if __name__ == "__main__":
    sys.exit(main())
