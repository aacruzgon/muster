#!/usr/bin/env python3
"""Fails unless every job a required check stands for passed.

ci.yml's `check` and macos.yml's `check-macos` run it, under `if: always()`, after the jobs they
stand for. A ruleset counts a skipped job as passed, and GitHub skips a job whose dependency
failed, so the check reads the results itself:

    NEEDS='${{ toJSON(needs) }}' python3 -I -B .github/scripts/required_jobs.py lint=rust test=rust

A job that was skipped is accepted only if an argument names it with the output of `scope` that
lets it be skipped, `scope` itself succeeded, and that output is exactly `false`. A failed or
cancelled job, any other skip and no jobs at all fail.
"""

import json
import os
import sys


def not_passed(needs, skippable):
    """The jobs in `needs` that didn't pass, as `name: result`. `skippable` maps a job to the
    output of `scope` that must be `false` for its skip to count."""
    scope = needs.get("scope", {})
    outputs = scope.get("outputs", {}) if scope.get("result") == "success" else {}
    return [
        f"{name}: {job['result']}"
        for name, job in needs.items()
        if job["result"] != "success"
        and not (job["result"] == "skipped" and outputs.get(skippable.get(name)) == "false")
    ]


def main(argv, environ):
    needs = json.loads(environ["NEEDS"])
    if "scope" not in needs or len(needs) < 2:
        print("::error::NEEDS holds no jobs to check")
        return 1
    failed = not_passed(needs, dict(arg.split("=", 1) for arg in argv))
    for name, job in needs.items():
        print(f"{name}: {job['result']}")
    if failed:
        print(f"::error::not passed: {', '.join(failed)}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
