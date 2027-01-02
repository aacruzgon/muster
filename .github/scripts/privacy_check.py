#!/usr/bin/env python3
"""Fails when a change adds a real detail of someone's setup: an address, a name, a home path.

The rule and the placeholders to use instead are in docs/development/privacy.md. ci.yml's `links`
job runs it on a pull request, after a checkout with `fetch-depth: 0`:

    python3 -I -B .github/scripts/privacy_check.py

There it reads the lines the pull request adds, the paths it creates, the messages of its commits,
and its title and body, the last two from the file GITHUB_EVENT_PATH names. On any other event it
checks nothing. By hand:

    python3 -I -B .github/scripts/privacy_check.py --base origin/main   # before a push
    python3 -I -B .github/scripts/privacy_check.py --text body.md       # before posting a text

`--base` reads what the working tree adds since the branch left that ref, uncommitted changes to
tracked files included, and the messages of the branch's commits.

This repository can't list the names it must not contain, so the patterns here are generic, and the
names come from outside, one per line: the variable PRIVACY_NAMES (in CI, a repository secret) and
the file ~/.config/muster/privacy-names, or the one PRIVACY_NAMES_FILE names. Neither is needed.

It never prints what it matched, only where and which kind, with each part of a path that holds a
match replaced by its kind: CI's logs are as public as the repository. It exits 1 if it found
something, and 2 if it couldn't check.
"""

import argparse
import ipaddress
import json
import os
import re
import subprocess
import sys
from pathlib import Path

ALLOW_FILE = ".github/privacy-allow.txt"
NAMES_FILE = "~/.config/muster/privacy-names"

HINTS = {
    "tailnet-ip": "a tailnet address; use 192.0.2.x, or 100.64.0.x where the code needs one",
    "tailnet-name": "a tailnet's name; use host-a.tailnet.example",
    "private-ip": "a private address; use 192.0.2.x",
    "home-path": "a home directory; use ~/..., /Users/me/... or /home/me/...",
    "agent-name": "a session's name with its user in it; use mac:worker",
    "email": "an email address; use someone@example.com",
    "name": "a name on the private list; use a placeholder",
}

IPV4 = re.compile(r"(?<![\d.])\d{1,3}(?:\.\d{1,3}){3}(?!\d|\.\d)")
TAILNET = ipaddress.ip_network("100.64.0.0/10")
# The first and last /24 of the range, for code that needs an address in it or at its ends, and
# the address every tailnet's own resolver has.
TAILNET_ALLOWED = [
    ipaddress.ip_network(n) for n in ("100.64.0.0/24", "100.127.255.0/24", "100.100.100.100/32")
]
PRIVATE = [ipaddress.ip_network(n) for n in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")]

# Tailscale's IPv6 range. Its bare prefix, the range itself and ::1 to ::f are placeholders.
TAILNET_V6 = re.compile(r"(?<![0-9a-f:])fd7a:115c:a1e0:[0-9a-f:]*", re.IGNORECASE)
TAILNET_V6_ALLOWED = re.compile(r"fd7a:115c:a1e0:(?::[0-9a-f]?:?)?", re.IGNORECASE)

TAILNET_NAME = re.compile(r"(?<![\w-])([a-z0-9][a-z0-9-]*)\.ts\.net(?![\w-])", re.IGNORECASE)
TAILNET_LABELS = {"example", "tail", "tailnet"}

# /Users/<name>, and -Users-<name>, as Claude Code names a project's folder. There a hyphen may
# stand for the next slash, so it ends the name.
HOME = re.compile(
    r"(?<![\w.~-])/(?:Users|home)/([A-Za-z0-9][\w.-]*)|(?<![\w-])-(?:Users|home)-([A-Za-z0-9][\w.]*)"
)
# A single letter is a placeholder too. `runner` and `linuxbrew` are GitHub's and Homebrew's.
HOME_ALLOWED = {"me", "someone", "user", "you", "name", "runner", "linuxbrew", "Shared"}

# <host>:<user>-<two hex digits>, the name a Claude Code session gets from its user. Two decimal
# digits may as well be a number (mac:build-12), so those are left to the private list.
AGENT = re.compile(r"(?<![\w:.-])[A-Za-z][A-Za-z0-9-]*:([A-Za-z][\w.-]*)-(?!\d\d)[0-9a-f]{2}(?![\w-])")
AGENT_ALLOWED = {"agent", "audit", "auditor", "author", "codex", "me", "orch", "someone", "user", "worker"}

EMAIL = re.compile(r"(?<![\w.%+-])([\w.%+-]+)@((?:[a-z0-9-]+\.)+([a-z]{2,}))(?![\w-])", re.IGNORECASE)
EMAIL_LOCAL_ALLOWED = {"git", "noreply", "no-reply"}
EMAIL_ALLOWED = {"support@github.com"}  # Dependabot signs its commits off with it.
EMAIL_DOMAIN_ALLOWED = re.compile(
    r"(?:.*\.)?(?:example\.(?:com|net|org)|example|invalid|test|localhost)|users\.noreply\.github\.com"
)
# What follows the @ in a systemd unit (user@1000.service) or an image (icon@2x.png).
NOT_A_DOMAIN = {
    "service", "socket", "timer", "slice", "scope", "target", "mount", "path", "png", "jpg", "svg", "webp",
}

# A character that Markdown shows without the backslash before it.
ESCAPED = re.compile(r"\\([!-/:-@\[-`{-~])")

MIN_NAME = 3

# Every setting of the user's git that would change what `git diff` prints is overridden here.
DIFF_OPTIONS = (
    "--no-color", "--no-ext-diff", "--no-textconv", "--no-relative", "--submodule=short", "-M",
    "--src-prefix=a/", "--dst-prefix=b/", "--unified=0", "--inter-hunk-context=0",
)


def matches(text, prose):
    """The generic patterns' matches in one line, as (kind, matched text). `prose` is Markdown and
    what goes to GitHub as text; there a private address describes a network, and in code it is
    often a constant or a test's value."""
    for m in IPV4.finditer(text):
        try:
            ip = ipaddress.ip_address(m[0])
        except ValueError:  # 300.1.2.3, or a version with leading zeros
            continue
        if ip in TAILNET:
            if not any(ip in net for net in TAILNET_ALLOWED):
                yield "tailnet-ip", m[0]
        elif prose and any(ip in net and ip != net.network_address for net in PRIVATE):
            yield "private-ip", m[0]
    for m in TAILNET_V6.finditer(text):
        if not TAILNET_V6_ALLOWED.fullmatch(m[0]):
            yield "tailnet-ip", m[0]
    for m in TAILNET_NAME.finditer(text):
        if m[1].lower() not in TAILNET_LABELS:
            yield "tailnet-name", m[0]
    for m in HOME.finditer(text):
        name = (m[1] or m[2]).rstrip(".-")
        if len(name) > 1 and name not in HOME_ALLOWED:
            yield "home-path", m[0]
    for m in AGENT.finditer(text):
        if m[1] not in AGENT_ALLOWED:
            yield "agent-name", m[0]
    for m in EMAIL.finditer(text):
        local, domain, last = (g.lower() for g in m.groups())
        if local in EMAIL_LOCAL_ALLOWED or m[0].lower() in EMAIL_ALLOWED:
            continue
        if last not in NOT_A_DOMAIN and not EMAIL_DOMAIN_ALLOWED.fullmatch(domain):
            yield "email", m[0]


class Checker:
    """Collects findings as (where, line number or None, kind)."""

    def __init__(self, names=(), slug="", allowed=frozenset()):
        self.names = names_pattern(names)
        self.spanning = names_pattern([name for name in names if "/" in name])
        # This repository's own owner/name is public with it, whoever the owner is.
        self.slug = re.compile(rf"(?<![\w-]){re.escape(slug)}(?![\w-])", re.IGNORECASE) if slug else None
        self.allowed = allowed
        self.findings = []

    def line(self, where, number, text, prose, path=None):
        """Reads prose as it is written and as Markdown shows it: `host\\_a` names host_a."""
        kinds = []
        for text in dict.fromkeys([text, ESCAPED.sub(r"\1", text)] if prose else [text]):
            for kind, match in matches(text, prose):
                if (kind, path, match) in self.allowed:
                    continue
                # The allow file's own entries name what they allow.
                if path == ALLOW_FILE and any(match == entry[2] for entry in self.allowed):
                    continue
                kinds.append(kind)
            if self.names and self.names.search(self.slug.sub(" ", text) if self.slug else text):
                kinds.append("name")
        self.findings += [(where, number, kind) for kind in dict.fromkeys(kinds)]

    def redact(self, path):
        """A path with each part that holds a match replaced whole by its kind: what stands around a
        match can be a detail too, such as the host before a tailnet's name."""
        if self.spanning and self.spanning.search(path):  # before a part of it is replaced
            return "[name]"
        return self.mask("/".join(self.mask(part) for part in path.split("/")))  # one can span parts

    def mask(self, text):
        kinds = [kind for kind, _ in matches(text, prose=True)]
        if self.names and self.names.search(text):
            kinds.append("name")
        return f"[{kinds[0]}]" if kinds else text

    def text(self, where, text, path=None):
        """A text for GitHub, such as a pull request's body."""
        for number, line in enumerate(text.split("\n"), 1):
            self.line(where, number, line, prose=True, path=path)

    def messages(self, revisions):
        """The messages of the commits in a range. A pushed message can't be edited, so the allow
        file can name one: its path is `commit` and the hash as it is printed. A sign-off by the
        commit's own author or committer (CONTRIBUTING.md) says no more than the commit's own fields,
        so it isn't read."""
        form = "%h%n%an <%ae>%n%cn <%ce>%n%B"
        log = git("log", "-z", "--no-show-signature", "--encoding=UTF-8", "--abbrev=12", f"--format={form}", revisions)
        for entry in filter(None, log.split("\0")):
            commit, author, committer, message = entry.split("\n", 3)
            own = {f"signed-off-by: {who}".casefold() for who in (author, committer)}
            lines = ["" if line.strip().casefold() in own else line for line in message.split("\n")]
            self.text(f"the message of commit {commit}", "\n".join(lines), path=f"commit {commit}")

    def diff(self, *revisions):
        """The lines a diff adds and the paths it creates. Returns the files git calls binary."""
        new = git("diff", *DIFF_OPTIONS, "--name-only", "--diff-filter=AR", "-z", *revisions)
        for path in filter(None, new.split("\0")):
            self.line(f"the path {self.redact(path)}", None, path, prose=False, path=path)
        patch = git("diff", *DIFF_OPTIONS, *revisions)
        binary = []
        for path, number, line in added_lines(patch, binary):
            self.line(self.redact(path), number, line, prose=path.endswith(".md"), path=path)
        return binary


def names_pattern(names):
    """Matches any of the names as a whole word, whatever its case; `-`, `_` and `.` end a word, so
    a name is found in a longer host or session name too."""
    if not names:
        return None
    either = "|".join(re.escape(n) for n in sorted(names, key=len, reverse=True))
    return re.compile(rf"(?<![^\W_])(?:{either})(?![^\W_])", re.IGNORECASE)


def private_names(environ):
    """The private list: PRIVACY_NAMES and the local file, less blank lines and comments, which start
    at a `#` that begins a line or follows a space."""
    texts = [environ.get("PRIVACY_NAMES", "")]
    path = Path(environ.get("PRIVACY_NAMES_FILE") or NAMES_FILE).expanduser()
    if path.is_file():
        texts.append(path.read_text(encoding="utf-8"))
    lines = [re.sub(r"(?:^|\s)#.*", "", line).strip() for text in texts for line in text.splitlines()]
    lines = [line for line in lines if line]
    names = {line for line in lines if len(line) >= MIN_NAME}
    if len(names) < len(set(lines)):
        print(f"warning: the private list has names under {MIN_NAME} characters, which are ignored")
    return names


def allow_entries(text):
    """The allow file's entries, as (kind, path, text). An entry that isn't exact is an error."""
    entries = set()
    for number, line in enumerate(text.split("\n"), 1):
        if not line.strip() or line.startswith("#"):
            continue
        fields = [field.strip() for field in line.split("\t")]
        if len(fields) != 4 or not all(fields):
            raise ValueError(f"{ALLOW_FILE}:{number}: not kind, path, text and reason, separated by tabs")
        if fields[0] not in HINTS or fields[0] == "name":
            raise ValueError(f"{ALLOW_FILE}:{number}: no such kind, or one that can't be allowed")
        entries.add(tuple(fields[:3]))
    return entries


def git(*args):
    out = subprocess.run(["git", *args], check=True, capture_output=True).stdout
    return out.decode("utf-8", "replace")


def unquote(name):
    """A path as git's patch prints it: quoted, with octal bytes, if it has special characters, and
    followed by a tab if it has a space."""
    name = name.removesuffix("\t")
    if name.startswith('"'):
        name = name[1:-1].encode("latin-1").decode("unicode_escape").encode("latin-1").decode("utf-8", "replace")
    return name


def added_lines(patch, binary):
    """Every line a patch without context adds, as (path, line number, text). Appends to `binary` the files the
    patch has no lines for."""
    path, number, left = None, 0, 0
    for line in patch.split("\n"):
        if left and line.startswith("+"):
            yield path, number, line[1:]
            number, left = number + 1, left - 1
        elif left:
            continue  # a removed line, or "\ No newline at end of file" after one
        elif line.startswith("+++ "):
            path = unquote(line[4:]).removeprefix("b/")
        elif line.startswith("Binary files ") and not line.endswith(" and /dev/null differ"):
            new = re.split(r' and (?="?b/)', line[: -len(" differ")], maxsplit=1)[-1]
            binary.append(unquote(new).removeprefix("b/"))
        else:
            hunk = re.match(r"@@ -\S+ \+(\d+)(?:,(\d+))? @@", line)
            if hunk:
                number, left = int(hunk[1]), int(hunk[2] or 1)


def repository_slug(environ):
    """This repository's owner/name on GitHub, or nothing."""
    if environ.get("GITHUB_REPOSITORY"):
        return environ["GITHUB_REPOSITORY"]
    remote = subprocess.run(["git", "remote", "get-url", "origin"], capture_output=True, text=True).stdout
    match = re.search(r"[:/]([^/:]+/[^/]+?)(?:\.git)?/?$", remote.strip())
    return match[1] if match else ""


def check_pull_request(checker, event):
    """The merge commit GitHub checks out against its first parent, the base branch's head, and the
    pull request's own text and commits."""
    if git("rev-parse", "--is-shallow-repository").strip() != "false":
        raise ValueError("a shallow checkout doesn't hold the pull request's commits: use fetch-depth: 0")
    checker.messages("HEAD^1..HEAD^2")  # fails unless HEAD is a merge commit
    pull = event["pull_request"]
    # Dependabot writes its bodies from the dependencies' public changelogs, names and all.
    if pull["user"]["login"] != "dependabot[bot]":
        checker.text("the pull request's title", pull["title"])
        checker.text("the pull request's body", pull["body"] or "")
    return checker.diff("HEAD^1", "HEAD")


def check_branch(checker, base):
    """What the working tree adds since the branch left `base`, and the branch's commit messages."""
    checker.messages(f"{base}..HEAD")
    return checker.diff(git("merge-base", base, "HEAD").strip())


def printable(text):
    """Text on one line, so a path can't write a workflow command into CI's log."""
    return "".join(c if c.isprintable() else "?" for c in text)


def report(checker, binary, in_ci):
    if binary:
        print(f"Not checked, so look at them (images, databases): {printable(', '.join(map(checker.redact, binary)))}")
    for where, number, kind in checker.findings:
        place = printable(where) + (f":{number}" if number else "")
        print(f"{'::error title=Personal detail::' if in_ci else ''}{place}: {kind}: {HINTS[kind]}")
    if checker.findings:
        print(f"{len(checker.findings)} found. The matches aren't printed. What to do: docs/development/privacy.md")
        return 1
    print("No personal or setup details found.")
    return 0


def main(argv=None, environ=os.environ):
    parser = argparse.ArgumentParser(description="Finds real details of someone's setup in a change.")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--base", metavar="REF", help="check what the branch adds to this ref")
    mode.add_argument("--text", metavar="FILE", nargs="+", help="check texts meant for GitHub; - is standard input")
    args = parser.parse_args(argv)
    event_name = environ.get("GITHUB_EVENT_NAME", "")
    by_hand = bool(args.base or args.text)
    if not by_hand and not event_name:
        parser.error("outside CI, pass --base REF or --text FILE")
    if not by_hand and event_name != "pull_request":
        print(f"Nothing to check: the event is {event_name}, not pull_request.")
        return 0
    try:
        names = private_names(environ)
        print(f"Private list: {len(names)} names." if names else "Private list: none, so only the generic patterns.")
        binary = []
        if args.text:
            checker = Checker(names, repository_slug(environ))
            for name in args.text:
                text = sys.stdin.read() if name == "-" else Path(name).read_text(encoding="utf-8")
                checker.text("standard input" if name == "-" else checker.redact(name), text)
            return report(checker, binary, in_ci=False)
        allow = Path(git("rev-parse", "--show-toplevel").strip(), ALLOW_FILE)
        allowed = allow_entries(allow.read_text(encoding="utf-8")) if allow.is_file() else set()
        checker = Checker(names, repository_slug(environ), allowed)
        if args.base:
            binary = check_branch(checker, args.base)
        else:
            event = json.loads(Path(environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8"))
            binary = check_pull_request(checker, event)
        return report(checker, binary, in_ci=not by_hand)
    except subprocess.CalledProcessError as error:
        print(f"git {error.cmd[1]} failed: {error.stderr.decode('utf-8', 'replace').strip()}", file=sys.stderr)
    except (OSError, ValueError) as error:
        print(error, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
