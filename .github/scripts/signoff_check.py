#!/usr/bin/env python3
"""Fails when a commit of a pull request isn't signed, or isn't signed off by its author.

The rules are in CONTRIBUTING.md. ci.yml's `links` job runs it on a pull request, after a checkout
with `fetch-depth: 0` and with the job's read-only GITHUB_TOKEN:

    python3 -I -B .github/scripts/signoff_check.py

It reads the commits from git, who opened the pull request from the file GITHUB_EVENT_PATH names,
and asks GitHub which commits it shows as Verified and whose accounts wrote them. The token needs
only `contents: read`, which a pull request from a fork has too. On any event but pull_request it
checks nothing. By hand, before a push:

    python3 -I -B .github/scripts/signoff_check.py --base origin/main
    python3 -I -B .github/scripts/signoff_check.py --base origin/main --owner   # the owner's agents

There it asks GitHub nothing, so it sees only that a commit has a signature, not whether GitHub
will verify it.

A sign-off is a `Signed-off-by: NAME <EMAIL>` trailer with the author's name and email address,
whatever their case and spacing. The author's own noreply address at GitHub counts as theirs. If
another account signed the commit, that account signs it off too. If GitHub signed it, the author must
be who opened the pull request. Every signature must belong to an account.

In a pull request that the repository's owner opened, the owner's commits need no sign-off, only the
signature, and in one that Dependabot opened, neither do Dependabot's. In anyone else's pull request
both need one, a commit GitHub signed included: "Update branch" pressed by the owner fails there. A
commit is theirs only if GitHub verified its signature and links it to their account as its author
and, unless GitHub itself made the commit, as its committer: anyone can write another's address into
a commit.

A pull request runs its own copy of this script and of ci.yml, so one that changes them can switch
the check off. Reading the change before CI is approved covers that (docs/development/audit.md).

It exits 1 if a commit fails, and 2 if it couldn't check.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import time
import unicodedata
import urllib.error
import urllib.request
from typing import NamedTuple

DEPENDABOT = "dependabot[bot]"
GITHUB_ITSELF = "web-flow"  # the committer of what is done on github.com, which GitHub signs
NOREPLY = re.compile(r"(?:\d+\+)?([^@+]+)@users\.noreply\.github\.com")
SIGN_OFF = re.compile(r"(.*?)\s*<([^<>]*)>")
PER_PAGE = 100
RETRY_DELAYS = (1, 2, 4, 8, 16)  # seconds, through the runners' short DNS outages


class Commit(NamedTuple):
    sha: str
    name: str
    email: str
    committer_name: str
    committer_email: str
    sign_offs: list


class Verdict(NamedTuple):
    """What GitHub says of a commit. A login is empty where it links no account."""

    verified: bool
    reason: str
    author: str
    committer: str


def git(*args):
    out = subprocess.run(["git", *args], check=True, capture_output=True).stdout
    return out.decode("utf-8", "replace")


def commits(revisions):
    """The commits of a range, merges included."""
    form = "%H%n%an%n%ae%n%cn%n%ce%n%(trailers:key=Signed-off-by,valueonly,unfold)"
    log = git("log", "-z", "--no-show-signature", "--encoding=UTF-8", f"--format={form}", revisions)
    found = []
    for entry in filter(None, log.split("\0")):
        *fields, trailers = entry.split("\n", 5)
        found.append(Commit(*fields, [line for line in trailers.split("\n") if line.strip()]))
    return found


def folded(text):
    return " ".join(unicodedata.normalize("NFC", text).split()).casefold()


def signed_off(commit, login=""):
    """Whether the commit's author signed it off. `login` is their account, if GitHub said. A name
    without a letter or a digit, such as an empty one, names nobody."""
    if not any(c.isalnum() and "FILLER" not in unicodedata.name(c, "") for c in commit.name):  # U+3164 is a blank letter
        return False
    author = folded(commit.email)
    noreply = NOREPLY.fullmatch(author)
    logins = {login.casefold(), noreply[1] if noreply else ""} - {""}
    for value in commit.sign_offs:
        match = SIGN_OFF.fullmatch(value.strip())
        if not match or folded(match[1]) != folded(commit.name):
            continue
        email = folded(match[2])
        noreply = NOREPLY.fullmatch(email)
        if email == author or (noreply and noreply[1] in logins):
            return True
    return False


def needs_sign_off(verdict, owner, opener):
    """Whether the commit is anyone's but the opener's own, where that is the owner or Dependabot. A
    squash merge in someone else's repository can put that person's changes into a commit that GitHub
    signs and that names another as its author, so in anyone else's pull request nobody is exempt."""
    author, committer = verdict.author.casefold(), verdict.committer.casefold()
    exempt = opener == DEPENDABOT or (opener and opener.casefold() == owner.casefold())
    own = author == opener.casefold() and committer in (author, GITHUB_ITSELF)
    return not (verdict.verified and exempt and own)


def signer_signed_off(commit, verdict, opener):
    """Whether the account that signed the commit is its author's, or signed it off too: anyone can write
    another's name into both the author and the sign-off. GitHub's own signature names no account, so
    then the author must be who opened the pull request."""
    signer = opener if verdict.committer == GITHUB_ITSELF else verdict.committer
    if verdict.author.casefold() == signer.casefold():
        return True
    committer = commit._replace(name=commit.committer_name, email=commit.committer_email)
    return verdict.committer != GITHUB_ITSELF and signed_off(committer, verdict.committer)


def fetch(url, token):
    """GitHub's answer to one GET, tried again when the network or GitHub fails for a moment."""
    request = urllib.request.Request(url, headers={"Accept": "application/vnd.github+json"})
    if token:
        request.add_unredirected_header("Authorization", f"Bearer {token}")
    for delay in (*RETRY_DELAYS, None):
        try:
            with urllib.request.urlopen(request, timeout=30) as answer:
                return json.load(answer)
        except urllib.error.HTTPError as error:
            if delay is None or (error.code < 500 and error.code != 429):
                raise
        except OSError:  # URLError, a timeout, a reset
            if delay is None:
                raise
        time.sleep(delay)


def verdicts(api, slug, token, base, head, wanted):
    """GitHub's verdict on each wanted commit of base...head, by hash."""
    found = {}
    page = 1
    while not wanted <= found.keys():
        answer = fetch(f"{api}/repos/{slug}/compare/{base}...{head}?per_page={PER_PAGE}&page={page}", token)
        if not answer["commits"]:
            raise ValueError(f"GitHub doesn't list {len(wanted - found.keys())} of the pull request's commits")
        for entry in answer["commits"]:
            verification = entry["commit"]["verification"]
            found[entry["sha"]] = Verdict(
                verification["verified"],
                verification["reason"],
                (entry["author"] or {}).get("login", ""),
                (entry["committer"] or {}).get("login", ""),
            )
        page += 1
    return found


def has_signature(sha):
    """Whether the commit object holds a signature, good or bad."""
    headers = git("cat-file", "commit", sha).split("\n\n", 1)[0]
    return re.search(r"^gpgsig(?:-sha256)? ", headers, re.MULTILINE) is not None


def check_pull_request(environ):
    """The problems of the commits that the merge commit GitHub checks out brings to the base branch,
    and how many commits there are."""
    if git("rev-parse", "--is-shallow-repository").strip() != "false":
        raise ValueError("a shallow checkout doesn't hold the pull request's commits: use fetch-depth: 0")
    base, head = git("rev-parse", "HEAD^1", "HEAD^2").split()  # fails unless HEAD is a merge
    listed = commits(f"{base}..{head}")
    slug = environ["GITHUB_REPOSITORY"]
    with open(environ["GITHUB_EVENT_PATH"], encoding="utf-8") as file:
        opener = json.load(file)["pull_request"]["user"]["login"]
    api = environ.get("GITHUB_API_URL") or "https://api.github.com"
    said = verdicts(api, slug, environ.get("GITHUB_TOKEN", ""), base, head, {c.sha for c in listed})
    problems = []
    for commit in listed:
        verdict = said[commit.sha]
        if not verdict.verified:
            problems.append((commit.sha, f"not signed, or GitHub can't verify it (reason: {verdict.reason})"))
        elif not verdict.committer:
            problems.append((commit.sha, "GitHub links who signed it to no account"))
        if not needs_sign_off(verdict, slug.split("/")[0], opener):
            continue
        if not signed_off(commit, verdict.author):
            problems.append((commit.sha, "no Signed-off-by line with its author's name and email address"))
        elif not signer_signed_off(commit, verdict, opener):
            problems.append((commit.sha, "its author isn't who signed it, and who signed it didn't sign it off"))
    return problems, len(listed)


def check_branch(base, owner):
    """The problems of the branch's commits that show without GitHub, and how many commits there are."""
    listed = commits(f"{base}..HEAD")
    problems = []
    for commit in listed:
        if not has_signature(commit.sha):
            problems.append((commit.sha, "not signed"))
        if not owner and not signed_off(commit):
            problems.append((commit.sha, "no Signed-off-by line with its author's name and email address"))
    return problems, len(listed)


def main(argv=None, environ=os.environ):
    parser = argparse.ArgumentParser(description="Checks that a change's commits are signed and signed off.")
    parser.add_argument("--base", metavar="REF", help="check the branch's commits that this ref doesn't have")
    parser.add_argument("--owner", action="store_true", help="with --base: they are the owner's, who needs no sign-off")
    args = parser.parse_args(argv)
    event_name = environ.get("GITHUB_EVENT_NAME", "")
    if args.owner and not args.base:
        parser.error("--owner goes with --base")
    if not args.base and not event_name:
        parser.error("outside CI, pass --base REF")
    if not args.base and event_name != "pull_request":
        print(f"Nothing to check: the event is {event_name}, not pull_request.")
        return 0
    try:
        problems, count = check_branch(args.base, args.owner) if args.base else check_pull_request(environ)
    except subprocess.CalledProcessError as error:
        print(f"git {error.cmd[1]} failed: {error.stderr.decode('utf-8', 'replace').strip()}", file=sys.stderr)
        return 2
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"couldn't check: {error!r}", file=sys.stderr)
        return 2
    for sha, problem in problems:
        print(f"{'' if args.base else '::error title=Commit rules::'}commit {sha[:12]}: {problem}")
    if problems:
        print("How to sign and sign off, and how to fix commits already made: CONTRIBUTING.md")
        return 1
    print(f"Commits checked: {count}. No problem found.")
    if args.base:
        print("Only GitHub can say whether it will show their signatures as Verified.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
