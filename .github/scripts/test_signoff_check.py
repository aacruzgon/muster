"""Tests for signoff_check.py, against a git repository and a stand-in for GitHub's API."""

import http.server
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
import urllib.parse
from pathlib import Path
from unittest import mock

SCRIPT = Path(__file__).resolve().parent / "signoff_check.py"

spec = importlib.util.spec_from_file_location("signoff_check", SCRIPT)
signoff_check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(signoff_check)

OWNER = "zaphod"
TOKEN = "not-a-real-token"
NAME, EMAIL = "Ford Prefect", "ford@example.com"
NOREPLY = "42+ford@users.noreply.github.com"
SIGN_OFF = f"Signed-off-by: {NAME} <{EMAIL}>"
NO_SIGN_OFF = "no Signed-off-by line"
NOT_THE_SIGNER = "its author isn't who signed it"


class SignOff(unittest.TestCase):
    def check(self, *sign_offs, email=EMAIL, login=""):
        return signoff_check.signed_off(signoff_check.Commit("", NAME, email, NAME, email, list(sign_offs)), login)

    def test_the_authors_name_and_address_match_whatever_their_case_and_spacing(self):
        for value in (f"{NAME} <{EMAIL}>", f"ford  PREFECT  < Ford@Example.COM > ", f"{NAME}<{EMAIL}>"):
            self.assertTrue(self.check(value), value)
        self.assertTrue(self.check("Arthur Dent <arthur@example.com>", f"{NAME} <{EMAIL}>"))

    def test_a_name_matches_however_its_accents_are_encoded(self):
        commit = signoff_check.Commit("", "Zo\u00eb", EMAIL, "", "", [f"Zoe\u0308 <{EMAIL}>"])
        self.assertTrue(signoff_check.signed_off(commit))

    def test_anything_else_does_not(self):
        for value in (
            "", NAME, EMAIL, f"<{EMAIL}>", f"Arthur Dent <{EMAIL}>", f"{NAME} <arthur@example.com>",
            f"{NAME} <{EMAIL}> and more", f"{NAME} <x{EMAIL}>",
        ):
            self.assertFalse(self.check(value), value)
        self.assertFalse(self.check())

    def test_a_name_that_names_nobody_signs_nothing_off(self):
        for name in ("", " ", "\t\u00a0", "\u200b", "-", "\u3164", "\uffa0\u115f\u1160"):
            for value in (f"<{EMAIL}>", f"{name}<{EMAIL}>", f"{name} <{EMAIL}>"):
                commit = signoff_check.Commit("", name, EMAIL, name, EMAIL, [value])
                self.assertFalse(signoff_check.signed_off(commit, "ford"), (name, value))

    def test_the_noreply_address_counts_only_for_its_own_account(self):
        for address in (NOREPLY, "ford@users.noreply.github.com", "42+Ford@users.noreply.github.com"):
            value = f"{NAME} <{address}>"
            self.assertTrue(self.check(value, login="Ford"), address)
            self.assertTrue(self.check(value, email=NOREPLY), address)
            self.assertFalse(self.check(value), address)  # no account known
            self.assertFalse(self.check(value, login="arthur"), address)
        self.assertFalse(self.check(f"{NAME} <ford@users.noreply.github.com.example.com>", login="ford"))


class Exemption(unittest.TestCase):
    def needs(self, author, committer, opener, verified=True, owner=OWNER):
        return signoff_check.needs_sign_off(signoff_check.Verdict(verified, "", author, committer), owner, opener)

    def test_the_owner_and_dependabot_are_exempt_in_their_own_pull_requests_only(self):
        for author, committer in (
            (OWNER, OWNER), ("Zaphod", "zaphod"), (OWNER, "web-flow"),
            ("dependabot[bot]", "web-flow"), ("dependabot[bot]", "dependabot[bot]"),
        ):
            self.assertFalse(self.needs(author, committer, opener=author), (author, committer))
            for opener in ("ford", "", "Dependabot[bot]", "dependabot[bot]" if author.casefold() == OWNER else OWNER):
                self.assertTrue(self.needs(author, committer, opener=opener), (author, committer, opener))

    def test_a_commit_that_only_names_them_is_not(self):
        for author, committer in (
            ("ford", "ford"), (OWNER, "ford"), ("ford", OWNER), (OWNER, ""), ("", ""), ("", "web-flow"),
            ("ford", "web-flow"), ("dependabot[bot]", "ford"), (OWNER, "dependabot[bot]"), ("dependabot", "web-flow"),
        ):
            for opener in (OWNER, "dependabot[bot]", "ford"):
                self.assertTrue(self.needs(author, committer, opener), (author, committer, opener))
        self.assertTrue(self.needs(OWNER, OWNER, OWNER, verified=False))
        self.assertTrue(self.needs("", "", "", owner=""))


class GitHub(http.server.BaseHTTPRequestHandler):
    """Answers `compare` from the server's `entries`, a page at a time, after its `failures`."""

    def do_GET(self):
        self.server.requests.append((self.path, self.headers.get("Authorization")))
        if self.server.failures:
            self.send_response(self.server.failures.pop(0))
            self.end_headers()
            return
        query = urllib.parse.parse_qs(urllib.parse.urlsplit(self.path).query)
        page, size = int(query["page"][0]), min(int(query["per_page"][0]), self.server.page_size)
        body = json.dumps({"commits": self.server.entries[(page - 1) * size : page * size]}).encode()
        self.send_response(200)
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


class Repository(unittest.TestCase):
    """Runs the script in a repository with one commit on main and the branch `work`."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.repo = Path(folder.name, "repo")
        self.repo.mkdir()
        self.environ = {
            "PATH": os.environ["PATH"], "HOME": folder.name, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": NAME, "GIT_AUTHOR_EMAIL": EMAIL, "GIT_COMMITTER_NAME": NAME, "GIT_COMMITTER_EMAIL": EMAIL,
        }
        self.git("init", "-q", "-b", "main")
        self.commit("first")
        self.git("checkout", "-q", "-b", "work")
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), GitHub)
        self.server.entries, self.server.failures, self.server.requests = [], [], []
        self.server.page_size = 100
        thread = threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.01})
        thread.start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(self.server.shutdown)

    def git(self, *args, stdin=None):
        done = subprocess.run(["git", *args], cwd=self.repo, env=self.environ, input=stdin, check=True, capture_output=True, text=True)
        return done.stdout.strip()

    def commit(self, message, *options):
        self.git("commit", "-q", "--allow-empty", "-m", message, *options)
        return self.git("rev-parse", "HEAD")

    def says(self, sha, author="ford", committer="ford", verified=True, reason="valid"):
        """Sets what GitHub answers about a commit."""
        self.server.entries.append({
            "sha": sha, "commit": {"verification": {"verified": verified, "reason": reason}},
            "author": {"login": author} if author else None, "committer": {"login": committer} if committer else None,
        })

    def run_script(self, *args, **environ):
        return subprocess.run(
            [sys.executable, "-I", "-B", SCRIPT, *args], cwd=self.repo, env={**self.environ, **environ},
            capture_output=True, text=True,
        )

    def on_event(self, event="pull_request", opener="ford"):
        path = self.repo.parent / "event.json"
        path.write_text(json.dumps({"pull_request": {"user": {"login": opener} if opener else None}}))
        return self.run_script(
            GITHUB_EVENT_PATH=str(path), GITHUB_EVENT_NAME=event, GITHUB_REPOSITORY=f"{OWNER}/muster", GITHUB_TOKEN=TOKEN,
            GITHUB_API_URL=f"http://127.0.0.1:{self.server.server_port}",
        )

    def pull_request(self, opener="ford"):
        """Runs it as CI does: on the merge commit of `work` into main."""
        self.git("checkout", "-q", "main")
        self.git("merge", "-q", "--no-ff", "-m", "merge", "work")
        done = self.on_event(opener=opener)
        self.assertNotIn(TOKEN, done.stdout + done.stderr)
        return done

    def assert_found(self, done, *problems):
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        lines = [line.removeprefix("::error title=Commit rules::") for line in done.stdout.split("\n")]
        found = [line for line in lines if line.startswith("commit ")]
        self.assertEqual(len(found), len(problems), done.stdout)
        for sha, problem in problems:
            self.assertTrue(any(line.startswith(f"commit {sha[:12]}: {problem}") for line in found), done.stdout)

    def test_signed_and_signed_off_passes(self):
        self.says(self.commit(f"add\n\n{SIGN_OFF}"))
        self.says(self.commit("add more", "-s"))
        done = self.pull_request()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("Commits checked: 2.", done.stdout)
        base, head = self.git("rev-parse", "HEAD^1", "HEAD^2").split()
        path, authorization = self.server.requests[0]
        self.assertTrue(path.startswith(f"/repos/{OWNER}/muster/compare/{base}...{head}?"), path)
        self.assertEqual(authorization, f"Bearer {TOKEN}")

    def test_each_failing_commit_is_named(self):
        self.says(self.commit("add", "-s"))
        bare = self.commit("add more")
        self.says(bare)
        unsigned = self.commit("and more", "-s")
        self.says(unsigned, verified=False, reason="unsigned")
        self.assert_found(self.pull_request(), (bare, NO_SIGN_OFF), (unsigned, "not signed, or GitHub can't verify it (reason: unsigned)"))

    def test_a_line_that_is_not_a_trailer_is_no_sign_off(self):
        sha = self.commit(f"add\n\n{SIGN_OFF}\n\nMore text, which ends the message.")
        self.says(sha)
        self.assert_found(self.pull_request(), (sha, NO_SIGN_OFF))

    def test_the_owner_needs_only_the_signature(self):
        self.says(self.commit("add"), OWNER, OWNER)
        self.assertEqual(self.pull_request(opener=OWNER).returncode, 0)
        self.server.entries.clear()
        self.git("checkout", "-q", "work")
        unsigned = self.commit("add more")
        self.says(self.git("rev-parse", "HEAD^"), OWNER, OWNER)
        self.says(unsigned, OWNER, OWNER, verified=False, reason="unsigned")
        self.assert_found(self.pull_request(opener=OWNER), (unsigned, "not signed"), (unsigned, NO_SIGN_OFF))

    def test_the_owners_commit_in_anothers_pull_request_needs_a_sign_off(self):
        by_key = self.commit("add")
        self.says(by_key, OWNER, OWNER)
        on_github = self.commit("squashed in someone's repository, or by Update branch")
        self.says(on_github, OWNER, "web-flow")
        self.assert_found(self.pull_request(), (by_key, NO_SIGN_OFF), (on_github, NO_SIGN_OFF))
        self.assertEqual(self.on_event(opener=OWNER).returncode, 0)

    def test_the_owners_address_on_anothers_commit_exempts_nothing(self):
        sha = self.commit("add", "--author", "Zaphod <zaphod@example.com>")
        self.says(sha, OWNER, "ford")  # signed with the committer's key
        self.assert_found(self.pull_request(), (sha, NO_SIGN_OFF))

    def test_a_sign_off_in_anothers_name_needs_the_signers_own_too(self):
        zaphod = "Zaphod <zaphod@example.com>"
        sha = self.commit(f"add\n\nSigned-off-by: {zaphod}", "--author", zaphod)
        self.says(sha, OWNER, "ford")
        self.assert_found(self.pull_request(), (sha, NOT_THE_SIGNER))
        self.git("checkout", "-q", "work")
        self.server.entries.clear()
        self.says(self.commit(f"add\n\nSigned-off-by: {zaphod}\n{SIGN_OFF}", "--amend"), OWNER, "ford")
        self.git("checkout", "-q", "main")
        self.git("reset", "-q", "--hard", "HEAD^1")
        self.assertEqual(self.pull_request().returncode, 0)

    def test_a_commit_github_signed_must_be_by_who_opened_the_pull_request(self):
        bot = "dependabot[bot] <1+dependabot[bot]@users.noreply.github.com>"
        sha = self.commit(f"bump\n\nSigned-off-by: {bot}", "--author", bot)
        self.says(sha, "dependabot[bot]", "web-flow")  # as a squash merge in a fork makes it
        self.assert_found(self.pull_request(), (sha, NOT_THE_SIGNER))
        self.assertEqual(self.on_event(opener="dependabot[bot]").returncode, 0)

    def test_a_signer_without_an_account_fails(self):
        trillian = "Trillian <trillian@example.com>"
        sha = self.commit(f"add\n\nSigned-off-by: {trillian}", "--author", trillian)
        self.says(sha, "", "")
        self.assert_found(self.pull_request(), (sha, "GitHub links who signed it to no account"))

    def test_a_commit_made_on_github_by_who_opened_the_pull_request_passes(self):
        self.environ |= {"GIT_COMMITTER_NAME": "GitHub", "GIT_COMMITTER_EMAIL": "noreply@github.com"}
        self.says(self.commit(f"add\n\n{SIGN_OFF}"), "ford", "web-flow")
        done = self.pull_request()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assert_found(self.on_event(opener="arthur"), (self.git("rev-parse", "HEAD^2"), NOT_THE_SIGNER))

    def test_a_sign_off_as_github_itself_certifies_nothing(self):
        self.environ |= {"GIT_COMMITTER_NAME": "GitHub", "GIT_COMMITTER_EMAIL": "noreply@github.com"}
        trillian = "Trillian <trillian@example.com>"
        message = f"add\n\nSigned-off-by: {trillian}\nSigned-off-by: GitHub <noreply@github.com>"
        sha = self.commit(message, "--author", trillian)
        self.says(sha, "trillian", "web-flow")
        self.assert_found(self.pull_request(), (sha, NOT_THE_SIGNER))

    def test_an_event_that_names_no_opener_is_an_error(self):
        self.says(self.commit("add", "-s"))
        self.assertEqual(self.pull_request().returncode, 0)
        done = self.on_event(opener=None)
        self.assertEqual(done.returncode, 2, done.stdout + done.stderr)
        self.assertIn("couldn't check: TypeError", done.stderr)

    def test_a_merge_in_the_branch_counts_and_what_it_brought_from_main_does_not(self):
        self.says(self.commit("add", "-s"))
        self.git("checkout", "-q", "main")
        self.commit("on main, unsigned")
        self.git("checkout", "-q", "work")
        self.git("merge", "-q", "--no-ff", "-m", "catch up", "main")
        merge = self.git("rev-parse", "HEAD")
        self.says(merge)
        self.assert_found(self.pull_request(), (merge, NO_SIGN_OFF))

    def test_every_page_is_read(self):
        self.server.page_size = 2
        for number in range(5):
            last = self.commit(f"add {number}", *(["-s"] if number < 4 else []))
            self.says(last)
        self.assert_found(self.pull_request(), (last, NO_SIGN_OFF))
        self.assertEqual(len(self.server.requests), 3)

    def test_a_commit_github_does_not_list_is_an_error(self):
        self.says(self.commit("add", "-s"))
        self.commit("add more", "-s")
        done = self.pull_request()
        self.assertEqual(done.returncode, 2, done.stdout)
        self.assertIn("doesn't list 1 ", done.stderr)

    def test_a_refusal_is_an_error_and_a_brief_failure_is_not(self):
        self.says(self.commit("add", "-s"))
        self.server.failures = [502]
        self.assertEqual(self.pull_request().returncode, 0)
        self.assertEqual(len(self.server.requests), 2)
        self.server.failures = [403]
        self.assertEqual(self.on_event().returncode, 2)
        self.assertEqual(len(self.server.requests), 3)

    def test_a_network_that_stays_down_is_an_error(self):
        down = urllib.error.URLError("no name servers")
        with mock.patch.object(signoff_check.urllib.request, "urlopen", side_effect=down) as opened, \
                mock.patch.object(signoff_check.time, "sleep") as slept:
            with self.assertRaises(OSError):
                signoff_check.fetch("http://api.example/", "")
        self.assertEqual(opened.call_count, len(signoff_check.RETRY_DELAYS) + 1)
        self.assertEqual([call.args[0] for call in slept.call_args_list], list(signoff_check.RETRY_DELAYS))

    def test_a_checkout_without_the_commits_is_an_error(self):
        self.assertEqual(self.on_event().returncode, 2)  # HEAD isn't a merge commit
        self.commit("add")
        self.commit("add more")
        self.pull_request()
        clone = self.repo.parent / "clone"
        self.git("clone", "-q", "--depth", "2", f"file://{self.repo}", str(clone))
        self.repo = clone
        done = self.on_event()
        self.assertEqual(done.returncode, 2, done.stdout)
        self.assertIn("fetch-depth: 0", done.stderr)

    def test_a_push_has_nothing_to_check(self):
        done = self.on_event("push")
        self.assertEqual(done.returncode, 0)
        self.assertIn("Nothing to check", done.stdout)
        self.assertEqual(self.server.requests, [])

    def test_by_hand_it_looks_for_a_signature_and_asks_nobody(self):
        bare = self.commit("add\n\ngpgsig in the text is no signature")
        self.assert_found(self.run_script("--base", "main"), (bare, "not signed"), (bare, NO_SIGN_OFF))
        self.assert_found(self.run_script("--base", "main", "--owner"), (bare, "not signed"))
        headers, message = self.git("cat-file", "commit", "HEAD").split("\n\n", 1)
        signature = "gpgsig -----BEGIN SSH SIGNATURE-----\n made up\n -----END SSH SIGNATURE-----"
        signed = self.git("hash-object", "-t", "commit", "-w", "--stdin", stdin=f"{headers}\n{signature}\n\n{message}\n\n{SIGN_OFF}\n")
        self.git("reset", "-q", "--hard", signed)
        done = self.run_script("--base", "main")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("Only GitHub can say", done.stdout)

    def test_it_never_passes_when_it_could_not_check(self):
        for args in ((), ("--owner",), ("--base", "no-such-ref")):
            self.assertEqual(self.run_script(*args).returncode, 2, args)


if __name__ == "__main__":
    unittest.main()
