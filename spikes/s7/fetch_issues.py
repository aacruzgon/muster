#!/usr/bin/env python3
"""S7's realistic corpus: public GitHub issues and pull requests, with their comments.

Fetches, for each repository, every issue and pull request (title, body, number) and every
issue comment (its issue's number and body), one page of 100 at a time through `gh api`, following the Link header's cursor, with a
pause between pages so the API's rate limit is respected. Pages are cached as JSON lines under
OUT (default ~/muster-scratch/s7/gh), and a page already cached isn't fetched again, so a run
that stops can be resumed.

The downloaded text is data: it is only ever stored and later indexed, never interpreted.

Usage: fetch_issues.py [OUT]
"""

import json
import re
import os
import subprocess
import sys
import time

REPOS = [
    "surrealdb/surrealdb",
    "rust-lang/cargo",
    "tokio-rs/tokio",
    "rust-lang/rust-analyzer",
]
PAUSE = 0.4  # seconds between pages
MIN_REMAINING = 200  # wait for the reset below this


def gh(path):
    for attempt in range(6):
        out = subprocess.run(
            ["gh", "api", "-H", "Accept: application/vnd.github+json", path],
            capture_output=True,
            text=True,
        )
        if out.returncode == 0:
            return json.loads(out.stdout)
        sys.stderr.write(f"gh api {path}: {out.stderr.strip()[:200]}\n")
        time.sleep(30 * (attempt + 1))
    raise SystemExit(f"giving up on {path}")


def wait_for_budget():
    core = gh("/rate_limit")["resources"]["core"]
    if core["remaining"] < MIN_REMAINING:
        delay = max(0, core["reset"] - time.time()) + 5
        sys.stderr.write(f"rate limit low ({core['remaining']}), sleeping {delay:.0f} s\n")
        time.sleep(delay)


def gh_page(url):
    """One page and the URL of the next (from the Link header's cursor), or None."""
    for attempt in range(6):
        out = subprocess.run(
            ["gh", "api", "-i", "-H", "Accept: application/vnd.github+json", url],
            capture_output=True,
            text=True,
        )
        if out.returncode == 0:
            head, _, body = out.stdout.partition("\r\n\r\n")
            if not body:
                head, _, body = out.stdout.partition("\n\n")
            nxt = None
            for line in head.splitlines():
                if line.lower().startswith("link:"):
                    m = re.search(r'<([^>]+)>; rel="next"', line)
                    if m:
                        nxt = m.group(1).replace("https://api.github.com", "")
            return json.loads(body), nxt
        sys.stderr.write(f"gh api {url}: {out.stderr.strip()[:200]}\n")
        time.sleep(30 * (attempt + 1))
    raise SystemExit(f"giving up on {url}")


def fetch(out, repo, kind):
    """Follows the cursor in the Link header (page numbers stop at 100 pages). The next URL
    is kept beside the cache, so a stopped run resumes where it was."""
    name = repo.replace("/", "__")
    path = os.path.join(out, f"{name}.{kind}.jsonl")
    done_path = path + ".done"
    next_path = path + ".next"
    if os.path.exists(done_path):
        return
    if os.path.exists(next_path):
        url = open(next_path).read().strip()
        pages = sum(1 for _ in open(path))
    else:
        if kind == "issues":
            url = f"/repos/{repo}/issues?state=all&per_page=100&direction=asc"
        else:
            url = f"/repos/{repo}/issues/comments?per_page=100&sort=created&direction=asc"
        pages = 0
        open(path, "w").close()
    with open(path, "a") as f:
        while url:
            pages += 1
            if pages % 50 == 0:
                wait_for_budget()
            rows, nxt = gh_page(url)
            if kind == "issues":
                keep = [
                    {"n": r["number"], "title": r["title"], "body": r.get("body") or "",
                     "pr": "pull_request" in r}
                    for r in rows
                ]
            else:
                keep = [
                    {"n": int(r["issue_url"].rsplit("/", 1)[1]), "body": r.get("body") or ""}
                    for r in rows
                ]
            f.write(json.dumps({"page": pages, "rows": keep}) + "\n")
            f.flush()
            if nxt:
                open(next_path, "w").write(nxt)
            sys.stderr.write(f"{repo} {kind} page {pages}: {len(keep)}\n")
            url = nxt
            time.sleep(PAUSE)
    open(done_path, "w").close()


def main():
    out = sys.argv[1] if len(sys.argv) > 1 else os.path.expanduser("~/muster-scratch/s7/gh")
    os.makedirs(out, exist_ok=True)
    for repo in REPOS:
        fetch(out, repo, "issues")
    for repo in REPOS:
        fetch(out, repo, "comments")


if __name__ == "__main__":
    main()
