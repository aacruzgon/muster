"""Tests for required_jobs.py, and that the workflows hand it every job they run."""

import json
import re
import subprocess
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "required_jobs.py"
WORKFLOWS = HERE.parent / "workflows"
SKIPPABLE = ("lint=rust", "test=rust", "backup=backup")


def needs(rust_changed="true", backup_changed="true", **results):
    jobs = {name: {"result": "success", "outputs": {}} for name in ("scope", "lint", "test", "backup", "scripts")}
    jobs["scope"]["outputs"] = {"rust": rust_changed, "backup": backup_changed}
    for name, result in results.items():
        jobs[name]["result"] = result
    return jobs


class RequiredJobs(unittest.TestCase):
    def code(self, jobs):
        return subprocess.run(
            [sys.executable, "-I", "-B", str(SCRIPT), *SKIPPABLE], env={"NEEDS": json.dumps(jobs)},
            capture_output=True, text=True,
        ).returncode

    def test_what_passes(self):
        self.assertEqual(self.code(needs()), 0)
        docs = needs("false", "false", lint="skipped", test="skipped", backup="skipped")
        self.assertEqual(self.code(docs), 0)
        self.assertEqual(self.code(needs("false", "true", lint="skipped", test="skipped")), 0)

    def test_what_fails(self):
        failed_scope = needs(lint="skipped", test="skipped", backup="skipped", scope="failure")
        # Even if it said that nothing had to run before it failed.
        said_false = needs("false", "false", lint="skipped", test="skipped", backup="skipped", scope="failure")
        no_outputs = needs(lint="skipped")
        no_outputs["scope"]["outputs"] = {}
        for name, jobs in {
            "a failure": needs(test="failure"),
            "a cancelled job": needs(lint="cancelled"),
            "a skip though Rust changed": needs(test="skipped"),
            "a skip though the backup jobs changed": needs("false", "true", backup="skipped"),
            "a skip of a job that always runs": needs("false", "false", scripts="skipped"),
            "a failure in a pull request without Rust": needs("false", "false", scripts="failure"),
            "a failed scope": failed_scope,
            "a failed scope with outputs": said_false,
            "a scope with no outputs": no_outputs,
            "no jobs": {},
            "only scope": {"scope": {"result": "success", "outputs": {}}},
        }.items():
            with self.subTest(name):
                self.assertNotEqual(self.code(jobs), 0)


class Workflows(unittest.TestCase):
    """The checks wait for every job, less the ones that are required checks of their own and the
    build of the Mac's musterd, which no pull request runs."""

    def jobs(self, workflow):
        text = (WORKFLOWS / workflow).read_text(encoding="utf-8").split("\njobs:\n")[1]
        return dict(re.findall(r"^  ([a-z-]+):\n((?:(?:    .*)?\n)+)", text, re.M))

    def test_a_job_added_to_a_workflow_is_added_to_its_check(self):
        for workflow, check, others in (
            ("ci.yml", "check", {"deny", "links", "openapi"}), ("macos.yml", "check-macos", {"musterd"}),
        ):
            with self.subTest(workflow):
                jobs = self.jobs(workflow)
                waits_for = re.search(r"^    needs: \[(.+)\]$", jobs[check], re.M)[1].split(", ")
                self.assertEqual(set(waits_for), set(jobs) - {check} - others)
                self.assertIn("always()", jobs[check])

    def test_only_a_push_to_main_builds_the_macs_musterd(self):
        """`cargo xtask deploy` installs what this job uploads."""
        job = self.jobs("macos.yml")["musterd"]
        condition = "    if: ${{ github.event_name == 'push' && github.ref == 'refs/heads/main' }}\n"
        self.assertEqual(re.findall(r"^    if: .*\n", job, re.M), [condition])
        self.assertIn("name: musterd-aarch64-apple-darwin-${{ github.sha }}\n", job)


if __name__ == "__main__":
    unittest.main()
