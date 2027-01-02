"""Tests of `rex-agent comment` (tools/rex-agent/rex_agent.py), which posts on GitHub as the owner's
GitHub App, and of the worker guard's rule that goes with it (docs/ci-events.md, "How our agents
post"). Nothing talks to GitHub: a local server stands in for its API and a script for `gh`. The key
is made for the test, and the real `openssl` signs with it. HOME is a temporary folder.

Run: python3 -I -B -m unittest discover -s tools -p 'test_rex_agent_comment.py'
"""

import argparse
import base64
import contextlib
import http.server
import io
import json
import os
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import test_rex_agent_codex_launch as launch  # noqa: E402

try:
    import tomllib  # noqa: F401
    HAVE_TOML = True
except ImportError:
    HAVE_TOML = False

REPO = "acme/widgets"
STOPS = (signal.SIGTERM, signal.SIGHUP, signal.SIGINT, signal.SIGQUIT)
LINK = "https://github.com/acme/widgets/pull/5#issuecomment-77"
PR, ISSUES = {"pull_requests": "write"}, {"issues": "write"}
# Made up, and put together here so that no scanner takes this file for one that holds a secret.
GITHUB_TOKEN = "ghp" + "_" + "a1B2" * 9
CLAIM = "0123456789abcdef" * 4
MACHINE = "fedcba9876543210" * 4

# Stands in for gh: notes what it was given, then answers as its `answers` file says, in turn.
GH = """#!%s -IB
import json, os, sys, time
here = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(here, "calls"), "a") as f:
    f.write(json.dumps({"argv": sys.argv[1:], "env": dict(os.environ), "cwd": os.getcwd(),
                        "body": json.loads(sys.stdin.read()),
                        "config": os.listdir(os.environ.get("GH_CONFIG_DIR", "/"))}) + "\\n")
with open(os.path.join(here, "answers")) as f:
    answers = json.load(f)
with open(os.path.join(here, "answers"), "w") as f:
    json.dump(answers[1:] or answers, f)
status, body = answers[0]
if "signal" in body:  # to the command that waits for this answer
    os.kill(os.getppid(), body["signal"])
    time.sleep(body["sleep"])
if status:
    print("HTTP/2.0 %%d Words\\r\\nX-Any: header\\r\\n\\r" %% status)
print(json.dumps(body))
sys.stderr.write("gh: words of GitHub's own\\n")
sys.exit(0 if status in (200, 201) else 1)
"""


class GitHub(http.server.BaseHTTPRequestHandler):
    """The few calls of GitHub's API that rex-agent makes itself."""

    def answer(self):
        hub, size = self.server.hub, int(self.headers.get("Content-Length") or 0)
        body = json.loads(self.rfile.read(size) or b"null")
        bearer = (self.headers.get("Authorization") or "").partition("Bearer ")[2]
        hub.calls.append((self.command, self.path, bearer, body))
        status, out = hub.answer(self.command, self.path, body)
        data = b"" if out is None else json.dumps(out).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_GET = do_POST = do_DELETE = answer

    def log_message(self, *_):
        pass


class Hub:
    def __init__(self):
        self.calls, self.tokens, self.refuse = [], [], {}
        self.signal = {}  # {method: a signal that reaches the command while it waits for the answer}
        self.granted = {"pull_requests": "write", "issues": "write", "metadata": "read"}
        self.repositories = [REPO]
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), GitHub)
        self.server.hub = self
        threading.Thread(target=self.server.serve_forever, args=(0.02,), daemon=True).start()
        self.url = "http://127.0.0.1:%d" % self.server.server_address[1]

    def answer(self, method, path, body):
        if method in self.signal:
            os.kill(os.getpid(), self.signal[method])
            time.sleep(0.05)
        for (m, part), status in self.refuse.items():
            if m == method and part in path:
                return status, {"message": "words of GitHub's own"}
        if method == "DELETE":
            return 204, None
        if method == "POST":
            self.tokens.append("ghs" + "_" + "%dtoken" % len(self.tokens) + "x" * 30)
            return 201, {"token": self.tokens[-1]}
        if path == "/app":
            return 200, {"name": "Example Agent", "slug": "example-agent"}
        if path.endswith("/installation"):
            return 200, {"id": 42}
        if path.startswith("/app/installations/"):
            return 200, {"id": 42, "permissions": self.granted}
        return 200, {"total_count": len(self.repositories),
                     "repositories": [{"full_name": r} for r in self.repositories]}

    def made(self, method):
        return [c for c in self.calls if c[0] == method]

    def close(self):
        self.server.shutdown()
        self.server.server_close()


@unittest.skipUnless(HAVE_TOML, "app.toml needs Python 3.11+ (tomllib)")
class CommentBase(launch.Base):
    @classmethod
    def setUpClass(cls):
        cls.keys = tempfile.TemporaryDirectory()
        cls.key, cls.public = (os.path.join(cls.keys.name, n) for n in ("key", "public"))
        openssl = next(p for p in ("/usr/bin/openssl", "/opt/homebrew/bin/openssl") if os.path.exists(p))
        cls.openssl = openssl
        subprocess.run([openssl, "genrsa", "-out", cls.key, "2048"], check=True, capture_output=True)
        subprocess.run([openssl, "rsa", "-in", cls.key, "-pubout", "-out", cls.public], check=True,
                       capture_output=True)

    @classmethod
    def tearDownClass(cls):
        cls.keys.cleanup()

    def setUp(self):
        super().setUp()
        self.env = mock.patch.dict(os.environ)
        self.env.start()
        for k in ("REX_AGENT_HOME", "REX_AGENT_RUN", "REX_AGENT_SHARE_DIR", "MUSTER_TOKEN", "MUSTER_TASK",
                  "GH_REPO", "XDG_CONFIG_HOME"):
            os.environ.pop(k, None)
        self.cwd = os.getcwd()
        self.home = os.path.realpath(self.tmp.name)
        os.environ["HOME"] = self.home
        ra = self.ra
        ra._real_home = lambda: self.home
        ra.HOME = os.path.join(self.home, ".claude", "rex-agent")
        ra.RUNS = os.path.join(ra.HOME, "runs")
        ra.CONFIG_DIR = os.path.join(self.home, ".config", "rex-agent")
        self.hub = Hub()
        ra.GITHUB_API = self.hub.url
        self.app = os.path.join(self.home, ".config", "muster-agent")
        self.bin = os.path.join(self.home, "bin")
        for d in (ra.RUNS, ra.CONFIG_DIR, self.app, self.bin):
            os.makedirs(d)
        os.chmod(self.app, 0o700)
        shutil.copy(self.key, self.app_file("app.pem"))
        os.chmod(self.app_file("app.pem"), 0o600)
        self.app_toml()
        self.write(os.path.join(self.bin, "gh"), GH % sys.executable, 0o755)
        self.gh_answers([201, {"html_url": LINK}])
        self.settings('app = "~/.config/muster-agent"\ngh = "%s/gh"\n' % self.bin)
        self.write(os.path.join(self.home, ".config", "muster", "token"), MACHINE + "\n", 0o600)
        # The worker: a worktree, a share folder and rex-agent's record of them.
        self.wt, self.share = (os.path.join(self.home, "work", n) for n in ("wt", "share"))
        self.checkout(self.wt)
        os.makedirs(self.share)
        self.run_folder = self.ra.run_dir("w1")
        os.makedirs(self.run_folder)
        self.write(os.path.join(self.run_folder, "meta.json"), json.dumps(
            {"name": "w1", "worktree": self.wt, "repo": self.wt, "cwd": self.wt, "share": self.share}))
        os.environ["REX_AGENT_RUN"] = self.run_folder
        self.body = self.write(os.path.join(self.wt, "body.md"), "All checks pass.\n")
        os.chdir(self.wt)

    def tearDown(self):
        os.chdir(self.cwd)
        self.hub.close()
        self.env.stop()
        super().tearDown()

    def write(self, path, text, mode=0o644):
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "wb" if isinstance(text, bytes) else "w") as f:
            f.write(text)
        os.chmod(path, mode)
        return path

    def app_file(self, name):
        return os.path.join(self.app, name)

    def app_toml(self, text='app_id = 1234\nrepositories = ["Acme/Widgets"]\n'):
        self.write(self.app_file("app.toml"), text)

    def settings(self, comments):
        self.ra._CONFIG.clear()
        self.write(os.path.join(self.ra.CONFIG_DIR, "config.toml"), "[comments]\n" + comments)

    def gh_answers(self, *answers):
        self.write(os.path.join(self.bin, "answers"), json.dumps(answers))

    def gh_calls(self):
        try:
            with open(os.path.join(self.bin, "calls")) as f:
                return [json.loads(line) for line in f]
        except FileNotFoundError:
            return []

    def checkout(self, path, origin="git@github.com:acme/widgets.git"):
        os.makedirs(path)
        self.git(path, "init", "-q")
        if origin:
            self.git(path, "remote", "add", "origin", origin)
        return path

    def comment(self, *args):
        """(exit status, stdout, stderr) of `rex-agent comment ARGS`, run in this process."""
        out, err, code = io.StringIO(), io.StringIO(), 0
        before = [(s, signal.getsignal(s)) for s in STOPS]
        try:
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err), \
                    mock.patch.object(sys, "argv", ["rex-agent", "comment", *args]):
                self.ra.main()
        except SystemExit as e:
            code = e.code or 0
        finally:
            for s, handler in before:
                signal.signal(s, handler)
        return code, out.getvalue(), err.getvalue()

    def refused(self, says, *args):
        """Checks that `rex-agent comment ARGS` posts nothing and says why, and returns what it said."""
        code, out, err = self.comment(*args)
        self.assertEqual((code, out), (1, ""), err)
        self.assertIn(says, err)
        self.assertEqual(self.gh_calls(), [])
        return err


class PostTest(CommentBase):
    def test_a_comment_on_a_pull_request(self):
        code, out, err = self.comment("5", "--body-file", "body.md")
        self.assertEqual((code, out), (0, LINK + "\n"), err)
        self.assertIn("Pull requests: write was enough", err)
        # Which installation, one token, and the token's end.
        self.assertEqual([c[:2] for c in self.hub.calls], [
            ("GET", "/repos/Acme/Widgets/installation"),
            ("POST", "/app/installations/42/access_tokens"), ("DELETE", "/installation/token")])
        self.assertEqual(self.hub.calls[1][3], {"permissions": PR, "repositories": ["Widgets"]})
        self.assertEqual(self.hub.calls[2][2], self.hub.tokens[0])
        call, = self.gh_calls()
        self.assertEqual(call["argv"], [
            "api", "--include", "--hostname", "github.com", "--method", "POST",
            "repos/Acme/Widgets/issues/5/comments", "--input", "-"])
        self.assertEqual(call["body"], {"body": "All checks pass.\n"})

    def test_the_signed_token_proves_the_key_for_five_minutes(self):
        self.comment("5", "--body-file", "body.md")
        jwt = self.hub.calls[0][2]
        self.assertEqual(self.hub.calls[1][2], jwt)
        head, claims, signature = (base64.urlsafe_b64decode(x + "=" * (-len(x) % 4)) for x in jwt.split("."))
        self.assertEqual(json.loads(head), {"alg": "RS256", "typ": "JWT"})
        claims = json.loads(claims)
        self.assertEqual(claims["iss"], "1234")
        self.assertEqual(claims["exp"] - claims["iat"], 300)
        self.assertLessEqual(abs(claims["iat"] + 60 - time.time()), 30)
        sig = self.write(os.path.join(self.home, "sig"), signature)
        p = subprocess.run([self.openssl, "dgst", "-sha256", "-verify", self.public, "-signature", sig],
                           input=jwt.rpartition(".")[0].encode(), capture_output=True)
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)

    def test_no_secret_is_in_an_argument_a_file_or_the_output(self):
        for status in (201, 403, 500):
            for refuse in ({}, {("POST", "access_tokens"): 401}, {("DELETE", "/"): 500}):
                self.hub.refuse = refuse
                self.gh_answers([status, {"html_url": LINK, "message": "words of GitHub's own"}])
                _, out, err = self.comment("5", "--body-file", "body.md")
                self.assertNotIn("words of GitHub's own", out + err)
                secrets = {c[2] for c in self.hub.calls} | set(self.hub.tokens)
                self.assertGreater(len(secrets), 0)
                calls = self.gh_calls()
                self.assertFalse([s for s in secrets if s in out + err + json.dumps([c["argv"] for c in calls])])
                for c in calls:  # where the stand-in notes its environment, which does hold it
                    self.assertIn(c["env"].pop("GH_TOKEN"), secrets)
                self.assertFalse([s for s in secrets if s in json.dumps(calls)])
                for top, _, files in os.walk(self.home):
                    for name in files:
                        if (top, name) != (self.bin, "calls"):
                            with open(os.path.join(top, name), errors="replace") as f:
                                text = f.read()
                            self.assertFalse([s for s in secrets if s in text], name)

    def test_the_callers_environment_reaches_neither_program(self):
        false, marker = os.path.join(self.home, "false"), os.path.join(self.home, "ran")
        for name in ("gh", "openssl", "git"):
            self.write(os.path.join(false, name), "#!/bin/sh\necho $0 >> '%s'\nexit 1\n" % marker, 0o755)
        bad = self.write(os.path.join(self.home, "bad.cnf"), "not a configuration [[[\n")
        keys = os.path.join(self.home, "tls-keys")
        os.environ.update(
            PATH=false, OPENSSL_CONF=bad, GH_HOST="ghe.example", GH_DEBUG="api", GH_TOKEN="owners",
            GITHUB_TOKEN="owners", HTTPS_PROXY="http://127.0.0.1:9", http_proxy="http://127.0.0.1:9",
            ALL_PROXY="http://127.0.0.1:9", SSLKEYLOGFILE=keys, SSL_CERT_FILE=bad, GH_CONFIG_DIR=self.home)
        code, out, err = self.comment("5", "--body-file", "body.md")
        self.assertEqual((code, out), (0, LINK + "\n"), err)
        self.assertFalse(os.path.exists(marker))
        self.assertFalse({"SSLKEYLOGFILE", "SSL_CERT_FILE", "OPENSSL_CONF"} & set(os.environ))
        call, = self.gh_calls()
        env = {k: v for k, v in call["env"].items()
               if k not in ("__CF_USER_TEXT_ENCODING", "LC_CTYPE")}  # set by macOS, and by Python
        self.assertEqual(set(env), {
            "GH_TOKEN", "GH_CONFIG_DIR", "HOME", "LC_ALL", "GH_PROMPT_DISABLED", "GH_NO_UPDATE_NOTIFIER",
            "GH_TELEMETRY", "NO_COLOR"})
        self.assertEqual((env["GH_TOKEN"], call["config"]), (self.hub.tokens[0], []))
        self.assertFalse(os.path.exists(env["GH_CONFIG_DIR"]))

    def test_openssl_gets_a_clean_environment_and_only_the_keys_path(self):
        real, seen = subprocess.run, []

        def run(argv, **kw):
            if os.path.basename(argv[0]) == "openssl":
                seen.append((argv, kw["env"]))
            return real(argv, **kw)

        os.environ["OPENSSL_CONF"] = "/nowhere"
        with mock.patch.object(self.ra.subprocess, "run", run):
            self.assertEqual(self.comment("5", "--body-file", "body.md")[0], 0)
        (argv, env), = seen
        self.assertTrue(os.path.isabs(argv[0]))
        self.assertEqual(argv[1:], ["dgst", "-sha256", "-sign", self.app_file("app.pem")])
        self.assertEqual(env, {"LC_ALL": "C"})

    def test_a_refused_comment_is_tried_once_more_with_issues_too(self):
        self.gh_answers([403, {}], [201, {"html_url": LINK}])
        code, out, err = self.comment("5", "--body-file", "body.md")
        self.assertEqual((code, out), (0, LINK + "\n"), err)
        self.assertIn("it took Issues: write as well", err)
        self.assertEqual([c[3]["permissions"] for c in self.hub.made("POST")], [PR, {**PR, **ISSUES}])
        # The first token ends before the second is asked for, and both are revoked.
        self.assertEqual([c[0] for c in self.hub.calls], ["GET", "POST", "DELETE", "POST", "DELETE"])
        self.assertEqual([c[2] for c in self.hub.made("DELETE")], self.hub.tokens)
        self.assertEqual([c["env"]["GH_TOKEN"] for c in self.gh_calls()], self.hub.tokens)

    def test_only_a_refusal_is_tried_again_and_only_once(self):
        for status, tries in ((403, 2), (404, 1), (422, 1), (500, 1)):
            self.gh_answers([status, {}])
            before = len(self.gh_calls())
            code, out, err = self.comment("5", "--body-file", "body.md")
            self.assertEqual((code, out), (1, ""))
            self.assertIn("HTTP %d" % status, err)
            self.assertIn("Nothing was posted", err)
            self.assertEqual(len(self.gh_calls()) - before, tries)
            self.assertEqual([c[2] for c in self.hub.made("DELETE")], self.hub.tokens)

    def test_a_text_that_mentions_a_coding_agent_is_not_posted(self):
        """The mention would start it: also in code, and in any part of a review."""
        for text in ("@copilot fix it", "ask @Claude.", "see `@codex`", "```\n@cursor\n```", "@copilot-swe-agent[bot]",
                     "_@copilot_", "done...@copilot fix it", "&#64;copilot",
                     r"\u0040copilot", "@&#99;opilot", r"x\n@claude"):
            self.write(os.path.join(self.wt, "body.md"), text)
            self.refused("coding agent", "5", "--body-file", "body.md")
        for review in ({"body": "@copilot"}, {"body": "ok", "comments": [{"path": "a", "line": 1, "body": "@claude"}]}):
            self.write(os.path.join(self.wt, "review.json"), json.dumps(review).replace("@c", "\\u0040c"))
            self.refused("coding agent", "5", "--review", "review.json")
        # A backslash that JSON spells as `\u005c` shows only in the part that JSON reads.
        self.write(os.path.join(self.wt, "review.json"), r'{"body": "@\u005cu0063opilot"}')
        self.refused("coding agent", "5", "--review", "review.json")
        self.write(os.path.join(self.wt, "body.md"), "copilot said so; mail someone@claude.example.com, @claude/reviewers and @copilot-fan.\n"
                   r"It costs $5 in C:\new\build." "\n")
        code, _, err = self.comment("5", "--body-file", "body.md")
        self.assertEqual(code, 0, err)

    def test_an_issue_an_answer_and_a_review(self):
        review = {"body": "Two findings.", "commit_id": "a" * 40,
                  "comments": [{"path": "src/a.rs", "line": 3, "side": "RIGHT", "body": "This one."}]}
        self.write(os.path.join(self.wt, "review.json"), json.dumps(review))
        for args, route, body, permissions in (
                (("--issue", "7", "--body-file", "body.md"), "issues/7/comments",
                 {"body": "All checks pass.\n"}, ISSUES),
                (("5", "--reply-to", "88", "--body-file", "body.md"), "pulls/5/comments/88/replies",
                 {"body": "All checks pass.\n"}, PR),
                (("5", "--review", "review.json"), "pulls/5/reviews", dict(review, event="COMMENT"), PR)):
            code, _, err = self.comment(*args)
            self.assertEqual(code, 0, err)
            call = self.gh_calls()[-1]
            self.assertIn("repos/Acme/Widgets/" + route, call["argv"])
            self.assertEqual(call["body"], body)
            self.assertEqual(self.hub.made("POST")[-1][3]["permissions"], permissions)
            self.gh_answers([403, {}])  # no other permission is tried for these
            before = len(self.hub.tokens)
            self.assertEqual(self.comment(*args)[0], 1)
            self.assertEqual(len(self.hub.tokens), before + 1)
            self.gh_answers([201, {"html_url": LINK}])

    def test_no_answer_from_gh_says_that_the_comment_may_be_there(self):
        self.gh_answers([0, {}])
        code, _, err = self.comment("5", "--body-file", "body.md")
        self.assertEqual(code, 1)
        self.assertIn("look before you post it again", err)
        self.assertNotIn("Nothing was posted", err)
        self.assertEqual([c[2] for c in self.hub.made("DELETE")], self.hub.tokens)

    def test_a_link_that_is_not_githubs_is_not_printed(self):
        self.gh_answers([201, {"html_url": "https://elsewhere.example/\x1b[2J"}])
        code, out, _ = self.comment("5", "--body-file", "body.md")
        self.assertEqual((code, out), (0, "posted, but GitHub's answer has no link\n"))

    def test_the_token_is_revoked_whenever_a_signal_comes(self):
        """While the token is asked for, while gh posts, while it is revoked, and a second signal
        while the first is dealt with."""
        term, hup, intr = signal.SIGTERM, signal.SIGHUP, signal.SIGINT
        for posting, calls, code, says in (
                (None, {"POST": term}, 128 + term, "Nothing was posted"),
                (None, {"POST": term, "DELETE": hup}, 128 + term, "Nothing was posted"),
                (term, {}, 128 + term, "look before you post it again"),
                (intr, {"DELETE": hup}, 128 + intr, "look before you post it again"),
                (None, {"DELETE": term}, 0, "")):  # it was posted, and the link says where
            self.hub.calls, self.hub.tokens, self.hub.signal = [], [], calls
            self.gh_answers([201, {"html_url": LINK, **({"signal": posting, "sleep": 20} if posting else {})}])
            began = time.monotonic()
            got, out, err = self.comment("5", "--body-file", "body.md")
            self.assertEqual((got, out), (code, "" if code else LINK + "\n"), (posting, calls, err))
            self.assertIn(says, err)
            self.assertNotIn("Traceback", err)
            self.assertLess(time.monotonic() - began, 10)
            self.assertEqual(len(self.hub.tokens), 1)
            self.assertEqual([c[2] for c in self.hub.made("DELETE")], self.hub.tokens, (posting, calls))

    def test_every_signal_that_people_stop_a_command_with_is_only_noted(self):
        for stop in STOPS:
            ends = signal.getsignal(stop)
            with mock.patch.object(self.ra, "comment", lambda _: self.assertIsNot(
                    signal.getsignal(stop), ends) or os.kill(os.getpid(), stop) or True):
                self.assertEqual(self.comment("--check")[0], 0, stop)
            self.assertEqual(self.ra._stopped, [stop])

    def test_a_stopped_command_does_not_try_again(self):
        self.gh_answers([403, {"signal": signal.SIGTERM, "sleep": 0}])
        code, _, err = self.comment("5", "--body-file", "body.md")
        self.assertEqual(code, 128 + signal.SIGTERM)
        self.assertIn("Nothing was posted", err)
        self.assertEqual(len(self.hub.tokens), 1)
        self.assertEqual([c[2] for c in self.hub.made("DELETE")], self.hub.tokens)

    def test_gh_gets_no_more_than_its_time(self):
        self.gh_answers([201, {"html_url": LINK, "signal": 0, "sleep": 20}])
        with mock.patch.object(self.ra, "COMMENT_CALL_SECONDS", 1):
            code, _, err = self.comment("5", "--body-file", "body.md")
        self.assertEqual(code, 1)
        self.assertIn("look before you post it again", err)
        self.assertEqual([c[2] for c in self.hub.made("DELETE")], self.hub.tokens)

    def test_an_installation_id_in_app_toml_saves_the_lookup(self):
        self.app_toml('app_id = "Iv1.abc"\ninstallation_id = 9\nrepositories = ["acme/widgets"]\n')
        self.assertEqual(self.comment("5", "--body-file", "body.md")[0], 0)
        self.assertEqual(self.hub.calls[0][:2], ("POST", "/app/installations/9/access_tokens"))

    def test_a_worker_posts_only_on_its_own_checkouts_repository(self):
        self.app_toml('app_id = 1\nrepositories = ["acme/widgets", "acme/other"]\n')
        meta = {"worktree": self.wt, "share": self.share}
        for recorded in ({}, {"origin": "acme/widgets"}):
            self.write(os.path.join(self.run_folder, "meta.json"), json.dumps(dict(meta, **recorded)))
            for more in ((), ("--issue", "5"), ("5", "--reply-to", "1")):
                args = more or ("5",)
                self.refused("it posts only on the repository of your checkout (acme/widgets), not "
                             "on acme/other", *args, "--repo", "acme/other", "--body-file", "body.md")
            self.assertEqual(self.comment("5", "--repo", "ACME/Widgets", "--body-file", "body.md")[0], 0)
            os.unlink(os.path.join(self.bin, "calls"))
        # What was recorded at the spawn counts, whatever the worker has made of its checkout since.
        self.git(self.wt, "remote", "set-url", "origin", "git@github.com:acme/other.git")
        self.refused("your checkout (acme/widgets)", "5", "--repo", "acme/other", "--body-file", "body.md")
        self.assertEqual(self.comment("5", "--body-file", "body.md")[0], 0)
        self.assertIn("repos/acme/widgets/issues/5/comments", self.gh_calls()[0]["argv"])
        os.unlink(os.path.join(self.bin, "calls"))
        self.write(os.path.join(self.run_folder, "meta.json"), json.dumps(dict(meta, origin=None)))
        self.refused("can't tell the repository", "5", "--repo", "acme/widgets", "--body-file", "body.md")

    def test_any_other_caller_too_posts_only_on_the_repository_of_the_checkout_it_runs_in(self):
        """The orchestrator, and a Codex worker, whose commands may not get REX_AGENT_RUN."""
        self.app_toml('app_id = 1\nrepositories = ["acme/widgets", "acme/other"]\n')
        other = self.checkout(os.path.join(self.home, "work", "other"), "https://github.com/acme/other.git")
        self.write(os.path.join(other, "body.md"), "For the other one.\n")
        for run in (None, ""):
            os.environ.pop("REX_AGENT_RUN", None)
            if run is not None:
                os.environ["REX_AGENT_RUN"] = run
            for here, its, not_its in ((self.wt, "acme/widgets", "acme/other"),
                                       (other, "acme/other", "acme/widgets")):
                os.chdir(here)
                for named in (not_its, "acme/secret", its.partition("/")[2]):
                    self.refused("only on the repository of your checkout (%s), not on %s" % (its, named),
                                 "5", "--repo", named, "--body-file", "body.md")
                for more in ((), ("--repo", its.upper())):
                    self.assertEqual(self.comment("5", "--body-file", "body.md", *more)[0], 0)
                    self.assertIn("repos/%s/issues/5/comments" % its, self.gh_calls()[0]["argv"])
                    os.unlink(os.path.join(self.bin, "calls"))
        os.chdir(self.wt)
        self.git(self.wt, "remote", "set-url", "origin", "https://github.com/acme/fork.git")
        self.refused("acme/fork isn't among the repositories", "5", "--body-file", "body.md")
        self.git(self.wt, "remote", "remove", "origin")
        for more in ((), ("--repo", "acme/widgets")):
            self.refused("can't tell the repository", "5", "--body-file", "body.md", *more)
        os.chdir(self.home)
        self.refused("in a git checkout", "5", "--repo", "acme/widgets", "--body-file", self.body)

    def test_of_two_urls_of_origin_the_one_that_git_fetches_from_counts(self):
        self.git(self.wt, "remote", "set-url", "--add", "origin", "https://github.com/acme/other.git")
        self.app_toml('app_id = 1\nrepositories = ["acme/widgets", "acme/other"]\n')
        self.assertEqual(self.comment("5", "--body-file", "body.md")[0], 0)
        self.assertIn("repos/acme/widgets/issues/5/comments", self.gh_calls()[0]["argv"])

    def test_an_empty_url_of_origin_names_no_repository(self):
        """git 2.54 drops the URLs before it and fetches from those after; older gits don't."""
        self.app_toml('app_id = 1\nrepositories = ["acme/widgets", "acme/other"]\n')
        for urls in (("", "https://github.com/acme/other.git"), ("",)):
            self.git(self.wt, "config", "--replace-all", "remote.origin.url", "https://github.com/acme/widgets")
            for url in urls:
                self.git(self.wt, "config", "--add", "remote.origin.url", url)
            self.refused("has no github.com URL", "5", "--body-file", "body.md")

    def test_the_guard_looks_at_every_url_of_a_remote(self):
        """gh takes a push URL where the fetch URL is a local path, say."""
        ours, command = "https://github.com/acme/widgets", "gh pr comment 5 --body hi"
        self.git(self.wt, "remote", "set-url", "origin", "/srv/mirror")
        for add in (("remote", "set-url", "--add", "origin", ours),
                    ("config", "remote.origin.pushurl", ours),
                    ("config", "url.%s.insteadOf" % ours, "/srv/mirror")):
            self.assertIsNone(self.ra.comment_rule(command, self.wt), add)
            self.git(self.wt, *add)
            self.assertIn("gh pr comment", self.ra.comment_rule(command, self.wt) or "", add)
            key = add[1] if add[0] == "config" else "remote.origin.url"
            self.git(self.wt, "config", "--unset-all", key)
            if add[0] == "remote":
                self.git(self.wt, "config", "remote.origin.url", "/srv/mirror")

    def test_the_guard_refuses_a_url_that_it_cant_read_for_sure(self):
        command = "gh pr comment 5 -b hi"
        self.git(self.wt, "remote", "set-url", "origin", "https://github.com/acme/other")
        self.assertIsNone(self.ra.comment_rule(command, self.wt))
        for url in ("/srv/x https://github.com/acme/widgets", "/srv/x\thttps://github.com/acme/widgets",
                    "/srv/x\nhttps://github.com/acme/widgets", "/srv/my mirror",
                    "git@github.com:acme/other#x", "git@github.com:acme/other?x",
                    "https://github.com/acme/wid%2567ets"):
            self.git(self.wt, "config", "remote.odd.url", url)
            self.assertIn("can't read for sure", self.ra.comment_rule(command, self.wt) or "", repr(url))
        self.git(self.wt, "config", "--unset", "remote.odd.url")
        with open(os.path.join(self.repo_config(), "config"), "ab") as f:
            f.write(b'[remote "odd"]\n\turl = https://github.com/acme/\xff\n')
        self.assertIn("can't read for sure", self.ra.comment_rule(command, self.wt) or "")

    def repo_config(self):
        """The folder that holds the config of `self.wt`, which may be a linked worktree."""
        return os.path.join(self.wt, self.git(self.wt, "rev-parse", "--git-common-dir").strip())

    def test_the_guard_reads_a_partial_clones_remote(self):
        self.git(self.wt, "remote", "set-url", "origin", "https://github.com/acme/other")
        self.git(self.wt, "config", "remote.origin.promisor", "true")
        self.git(self.wt, "config", "remote.origin.partialclonefilter", "blob:none")
        self.assertIsNone(self.ra.comment_rule("gh pr comment 5 -b hi", self.wt))

    def test_the_guard_refuses_where_git_cant_be_run(self):
        real = subprocess.run

        def run(argv, *a, **kw):
            if argv[-2:] == ["remote", "-v"]:
                raise subprocess.TimeoutExpired(argv, 10)
            return real(argv, *a, **kw)

        with mock.patch.object(self.ra.subprocess, "run", run):
            self.assertIn("git can't list", self.ra.comment_rule("gh pr comment 5 -b hi", self.wt) or "")

    def test_the_guard_refuses_a_checkout_without_a_remote(self):
        self.git(self.wt, "remote", "remove", "origin")
        self.assertIsNotNone(self.ra.comment_rule("gh pr comment 5 -b hi", self.wt))

    def test_the_guard_refuses_a_checkout_whose_config_git_cant_read(self):
        self.write(os.path.join(self.repo_config(), "config"), "[broken\n")
        self.assertIn("git can't read", self.ra.comment_rule("gh pr comment 5 -b hi", self.wt) or "")

    def test_the_guard_reads_what_gh_repo_set_default_recorded(self):
        command, key = "gh pr comment 5 --body hi", "remote.origin.gh-resolved"
        self.git(self.wt, "remote", "set-url", "origin", "https://github.com/acme/other")
        self.assertIsNone(self.ra.comment_rule(command, self.wt))
        for value, refused in (("base", False), ("acme/other", False), ("acme/widgets", True),
                               ("github.com/Acme/Widgets", True), ("ghe/acme/widgets", True),
                               ("widgets", True), ("https://github.com/acme/other", True), ("", True)):
            self.git(self.wt, "config", key, value)
            why = self.ra.comment_rule(command, self.wt)
            if refused:
                self.assertIn("on the remote `origin`", why or "", value)
            else:
                self.assertIsNone(why, value)
        self.git(self.wt, "config", key, "acme/widgets")
        self.assertIsNone(self.ra.comment_rule(command + " -R acme/other", self.wt))  # -R comes first

    def test_the_guard_takes_any_host_for_an_ssh_alias(self):
        command = "gh pr comment 5 --body hi"
        for url in ("git@gh.work:acme/widgets.git", "ssh://git@gh.work/Acme/Widgets",
                    "work.example:acme/widgets", "https://example.org/acme/widgets"):
            self.git(self.wt, "remote", "set-url", "origin", url)
            self.assertIn("The remote `origin`", self.ra.comment_rule(command, self.wt) or "", url)
            self.assertIsNone(self.ra.github_origin(self.wt), url)  # the poster takes no alias
        self.git(self.wt, "remote", "set-url", "origin", "git@gh.work:acme/other.git")
        self.assertIsNone(self.ra.comment_rule(command, self.wt))

    def test_a_percent_encoded_path(self):
        """gh decodes it, so the guard does too; the poster refuses it."""
        command = "gh pr comment 5 --body hi"
        for url in ("https://github.com/acme/wid%67ets", "git@gh.work:%61cme/widgets.git",
                    "https://example.org/acme%2Fwidgets"):
            self.git(self.wt, "remote", "set-url", "origin", url)
            self.assertIn("The remote `origin`", self.ra.comment_rule(command, self.wt) or "", url)
            self.assertIsNone(self.ra.github_origin(self.wt), url)
        self.git(self.wt, "remote", "set-url", "origin", "https://github.com/acme/wid%67ets")
        self.refused("has no github.com URL", "5", "--body-file", "body.md")
        self.git(self.wt, "remote", "set-url", "origin", "https://github.com/acme/other")
        self.git(self.wt, "config", "remote.origin.gh-resolved", "acme/wid%67ets")
        self.assertIn("on the remote `origin`", self.ra.comment_rule(command, self.wt) or "")

    def test_only_a_github_url_names_the_repository(self):
        for url, good in (("https://github.com/acme/widgets", 1), ("https://git@GitHub.com/Acme/Widgets.git", 1),
                          ("https://x%40y:git@github.com/acme/widgets", 1),
                          ("ssh://git@ssh.github.com:443/acme/widgets.git", 1), ("github.com:acme/widgets", 1),
                          ("/acme/widgets", 0), ("../acme/widgets", 0), ("file:///acme/widgets", 0),
                          ("github.com/acme/widgets", 0), ("file://github.com/acme/widgets", 0),
                          ("work:acme/widgets.git", 0), ("git@work:acme/widgets.git", 0),
                          ("https://github.com.example.org/acme/widgets", 0), ("https://github/acme/widgets", 0),
                          ("https://github.com@example.org/acme/widgets", 0), ("git@example.org:acme/widgets", 0)):
            self.git(self.wt, "remote", "set-url", "origin", url)
            self.assertEqual(self.ra.github_origin(self.wt), "acme/widgets" if good else None, url)
        self.refused("has no github.com URL", "5", "--body-file", "body.md")

    def test_arguments_that_do_not_go_together(self):
        for args in ((), ("5",), ("5", "--issue", "6", "--body-file", "body.md"),
                     ("5", "--review", "body.md", "--body-file", "body.md"),
                     ("5", "--review", "body.md", "--reply-to", "1"),
                     ("--issue", "5", "--reply-to", "1", "--body-file", "body.md"), ("--check", "5")):
            self.assertEqual(self.comment(*args)[0], 1, args)
        for args in (("0", "--body-file", "x"), ("5/../6", "--body-file", "x"), ("-5", "--body-file", "x")):
            self.assertEqual(self.comment(*args)[0], 2, args)
        self.assertEqual((self.hub.calls, self.gh_calls()), ([], []))


class SetupTest(CommentBase):
    def test_without_the_whole_setup_nothing_runs(self):
        key = self.app_file("app.pem")
        post = ("5", "--body-file", "body.md")
        os.chmod(key, 0o640)
        self.refused("mode 600", *post)
        os.chmod(key, 0o600)
        os.chmod(self.app, 0o750)
        self.refused("mode 700", *post)
        os.chmod(self.app, 0o700)
        os.rename(key, key + ".away")
        self.refused("can't find the App's key", *post)
        os.symlink(key + ".away", key)
        self.refused("regular file", *post)
        os.unlink(key)
        self.write(key, "no key at all\n", 0o600)
        self.refused("openssl couldn't sign", *post)
        for text, says in (("app_id = [", "isn't valid TOML"), ('repositories = ["a/b"]', "needs app_id"),
                           ("app_id = 1", "needs repositories"),
                           ('app_id = 1\nrepositories = ["a/.."]', "needs repositories"),
                           ('app_id = 1\nrepositories = ["a/b/c"]', "needs repositories")):
            self.app_toml(text)
            self.refused(says, *post)
        os.unlink(self.app_file("app.toml"))
        self.refused("can't read", *post)
        self.ra._CONFIG.clear()
        os.unlink(os.path.join(self.ra.CONFIG_DIR, "config.toml"))
        self.refused("isn't set up", *post)
        self.assertEqual(self.hub.calls, [])

    def test_what_github_refuses_is_told_and_gh_never_runs(self):
        for refuse, says in ((("GET", "/installation"), "HTTP 401"), (("POST", "access_tokens"), "HTTP 401")):
            self.hub.refuse = {refuse: 401}
            self.refused(says, "5", "--body-file", "body.md")
        self.hub.refuse = {("POST", "access_tokens"): 422}
        self.refused("has the App these permissions", "5", "--body-file", "body.md")
        self.ra.GITHUB_API = "http://127.0.0.1:1"
        self.refused("couldn't reach GitHub", "5", "--body-file", "body.md")

    def test_a_program_is_taken_from_the_settings_or_a_system_folder_only(self):
        self.settings('app = "%s"\nopenssl = "/nowhere/openssl"\n' % self.app)
        self.refused("no openssl at /nowhere/openssl", "5", "--body-file", "body.md")
        self.settings('app = "%s"\n' % self.app)
        os.environ["PATH"] = self.bin
        with mock.patch.object(self.ra, "COMMENT_PROGRAM_DIRS", ("/nowhere",)):
            self.refused("no git at /nowhere", "5", "--body-file", "body.md")
            self.write(os.path.join(self.run_folder, "meta.json"), json.dumps(
                {"worktree": self.wt, "origin": "acme/widgets"}))  # with the origin recorded it needs no git
            self.refused("under [comments]", "5", "--body-file", "body.md")

    def test_check_tries_the_setup_and_posts_nothing(self):
        code, out, err = self.comment("--check")
        self.assertEqual(code, 0, err)
        self.assertIn("example-agent[bot]", out)
        self.assertIn("issues: write, metadata: read, pull_requests: write", out)
        self.assertIn("repositories: acme/widgets", out)
        self.assertIn("installation_id = 42", out)
        self.assertNotIn("warning", out)
        self.assertEqual(self.gh_calls(), [])
        self.assertEqual(self.hub.made("POST")[0][3], {"permissions": {"metadata": "read"}})
        self.assertEqual([c[2] for c in self.hub.made("DELETE")], self.hub.tokens)
        for secret in [c[2] for c in self.hub.calls]:
            self.assertNotIn(secret, out + err)

    def test_check_warns_of_what_is_missing_and_what_is_too_much(self):
        self.hub.granted = dict(self.hub.granted, contents="write")
        code, out, _ = self.comment("--check")
        self.assertEqual(code, 0)
        self.assertIn("more permissions than it needs: contents", out)
        self.hub.granted = {"pull_requests": "write", "issues": "read"}
        code, out, _ = self.comment("--check")
        self.assertEqual(code, 1)
        self.assertIn("the App has no issues: write", out)
        self.hub.granted = {"pull_requests": "write", "issues": "write"}
        self.hub.repositories = ["acme/other"]
        code, out, _ = self.comment("--check")
        self.assertEqual(code, 1)
        self.assertIn("isn't installed on Acme/Widgets", out)


class WhatMayBePublishedTest(CommentBase):
    """Every refusal comes before the key or its folder is looked at."""

    def setUp(self):
        super().setUp()
        self.touched = []
        for name in ("read_app", "check_app_key", "app_jwt"):
            real = getattr(self.ra, name)
            setattr(self.ra, name, lambda *a, real=real, name=name: self.touched.append(name) or real(*a))

    def refused(self, says, *args):
        err = super().refused(says, *args)
        self.assertEqual((self.touched, self.hub.calls), ([], []), args)
        return err

    def test_a_file_of_the_task_is_taken(self):
        shared = self.write(os.path.join(self.share, "report.md"), "From the share folder.\n")
        os.symlink(shared, os.path.join(self.wt, "link.md"))  # leads to a folder of the task's own
        os.makedirs(os.path.join(self.wt, "docs", ".github"))
        for path in (self.body, shared, os.path.join(self.wt, "link.md"), "./docs/../body.md",
                     self.write(os.path.join(self.wt, "docs", ".github", "x.md"), "Not .git.\n")):
            code, _, err = self.comment("5", "--body-file", path)
            self.assertEqual(code, 0, (path, err))

    def test_any_other_file_is_refused(self):
        outside = self.write(os.path.join(self.home, "work", "outside.md"), "Private words.\n")
        beside = self.write(self.wt + "-2/x.md", "The name only begins the same.\n")
        os.symlink(outside, os.path.join(self.wt, "link.md"))
        os.symlink(os.path.dirname(outside), os.path.join(self.wt, "up"))
        os.link(outside, os.path.join(self.wt, "hard.md"))
        os.mkfifo(os.path.join(self.wt, "pipe"))
        for path, says in (
                (outside, "second hard link"), (beside, "is outside the folders"),
                ("../wt-2/x.md", "is outside the folders"), ("hard.md", "second hard link"),
                ("pipe", "isn't a regular file"), (self.wt, "isn't a regular file"),
                ("/dev/null", "isn't a regular file"), (".git/config", "is in a .git folder"),
                ("missing.md", "can't open"), ("-", "can't open")):
            self.refused(says, "5", "--body-file=" + path)
            self.refused(says, "5", "--review=" + path)
        os.unlink(os.path.join(self.wt, "hard.md"))
        for path in ("link.md", "up/outside.md", outside):
            self.assertNotIn("Private", self.refused("is outside the folders", "5", "--body-file", path))

    def test_a_link_in_place_of_a_folder_is_never_followed(self):
        """In place of the share folder, the worktree, or a folder on the way to either."""
        private = os.path.join(self.home, "private")
        for path in ("x.md", "wt/x.md", "share/x.md"):
            self.write(os.path.join(private, path), "Private words.\n")
        os.chdir(self.home)
        for folder, inside in ((self.share, "x.md"), (self.wt, "x.md"),
                               (os.path.dirname(self.wt), "wt/x.md"), (os.path.dirname(self.wt), "share/x.md")):
            os.rename(folder, folder + ".away")
            os.symlink(private, folder)
            for path in (os.path.join(folder, inside), os.path.join(private, inside)):
                err = self.refused("without following a symbolic link", "5", "--body-file", path)
                self.assertNotIn("Private words", err)
            os.unlink(folder)
            os.rename(folder + ".away", folder)

    def test_a_link_in_place_of_the_folder_a_worker_was_started_in(self):
        sub, other = os.path.join(self.wt, "sub"), self.checkout(os.path.join(self.home, "private"))
        self.write(os.path.join(other, "x.md"), "Private words.\n")
        self.write(os.path.join(self.run_folder, "meta.json"), json.dumps({"cwd": sub, "share": self.share}))
        os.makedirs(sub)
        self.assertEqual(self.comment("5", "--body-file", "body.md")[0], 0)  # its checkout's files
        os.unlink(os.path.join(self.bin, "calls"))
        self.touched, self.hub.calls = [], []
        os.rmdir(sub)
        os.symlink(other, sub)
        for path in ("sub/x.md", os.path.join(other, "x.md")):
            self.refused("without following a symbolic link", "5", "--body-file", path)

    def test_a_file_of_another_checkout_inside_the_folder(self):
        for top in (self.wt, self.share):
            inner = self.checkout(os.path.join(top, "sub", "inner"), "https://github.com/acme/other.git")
            linked = os.path.join(top, "linked")  # a submodule and a linked worktree have a .git file
            self.write(os.path.join(linked, ".git"), "gitdir: %s/.git\n" % inner)
            for path in (os.path.join(inner, "deep", "x.md"), os.path.join(linked, "x.md")):
                self.write(path, "Another project's words.\n")
                self.refused("in another git checkout", "5", "--body-file", path)
        self.write(os.path.join(self.wt, "sub", "y.md"), "Our words.\n")
        self.assertEqual(self.comment("5", "--body-file", "sub/y.md")[0], 0)
        os.unlink(os.path.join(self.bin, "calls"))
        self.touched, self.hub.calls = [], []
        os.environ["REX_AGENT_RUN"] = ""
        self.refused("in another git checkout", "5", "--body-file", "sub/inner/deep/x.md")
        os.environ["REX_AGENT_RUN"] = self.run_folder
        own = self.write(os.path.join(self.share, "z.md"), "Of the clone that the share folder is.\n")
        self.git(self.share, "init", "-q")
        self.refused("in another git checkout", "5", "--body-file", own)

    def test_a_hard_link_made_while_the_file_is_opened(self):
        """The system may then give the new name as the file's path, and a name that is gone again, or
        another file's by now, proves nothing either."""
        private = self.write(os.path.join(self.home, "private", "n.md"), "Private words.\n")
        link, real = os.path.join(self.share, "n.md"), self.ra.fd_path
        for made, left, says in ((lambda: os.link(private, link), True, "changed while it was opened"),
                                 (lambda: None, False, "can't read"),
                                 (lambda: self.write(link, "Another file.\n"), True, "changed while it was")):
            def path_of(fd):
                path = real(fd)
                if path not in (private, link):
                    return path
                made()
                return link

            with mock.patch.object(self.ra, "fd_path", path_of):
                self.assertNotIn("Private", self.refused(says, "5", "--body-file", private))
            self.assertEqual(os.path.exists(link), left)
            if left:
                os.unlink(link)

    def test_the_size_and_the_form(self):
        path = os.path.join(self.wt, "long.md")
        self.write(path, "é" * 30000)
        self.assertEqual(self.comment("5", "--body-file", path)[0], 0)
        self.touched, self.hub.calls = [], []
        os.unlink(os.path.join(self.bin, "calls"))
        self.write(path, "é" * 30000 + "x")
        self.refused("more than 60000 bytes", "5", "--body-file", path)
        self.write(path, b"\xff\xfe")
        self.refused("isn't UTF-8", "5", "--body-file", path)
        self.write(path, " \n")
        self.refused("is empty", "5", "--body-file", path)

    def test_a_text_with_a_secret_is_refused_without_quoting_it(self):
        self.write(os.path.join(self.ra.run_dir("other"), "muster.json"), json.dumps({"token": "9e" * 32}))
        self.write(os.path.join(self.ra.run_dir("retasked"), "meta.json"),
                   json.dumps({"muster": {"token": "7c" * 32}}))  # the claim it had before
        os.environ["MUSTER_TOKEN"] = CLAIM
        for what, secret in (
                ("a private key", "-----BEGIN RSA " + "PRIVATE KEY-----"),
                ("a private key", "-----BEGIN " + "PRIVATE KEY-----"),
                ("a GitHub token", GITHUB_TOKEN), ("a GitHub token", "github" + "_pat_" + "1A" * 20),
                ("a GitHub token", "ghs" + "_" + "z" * 36), ("an API key", "sk" + "-ant-" + "b3" * 12),
                ("an AWS key", "AKIA" + "ABCDEFGH" * 2), ("a claim token", CLAIM),
                ("a claim token", CLAIM.upper()), ("a claim token", CLAIM[:30] + "\n  " + CLAIM[30:]),
                ("a claim token", "9e" * 32), ("a claim token", "7c" * 32), ("this machine's Muster token", "x" + MACHINE + "y")):
            self.write(self.body, "Fine.\n\nIt is %s here.\n" % secret)
            err = self.refused(what, "5", "--body-file", "body.md")
            self.assertIn("line 3 of", err)
            self.assertNotIn(secret[:24], err)
            # Deep in a review, and spelled with JSON's escapes, which the file's own text hides.
            hidden = "".join("\\u%04x" % ord(c) for c in secret)
            for text in ('{"body": "b", "comments": [{"path": "p", "line": 1, "body": "%s"}]}' % hidden,
                         '{"body": "b", "comments": [{"path": "%s", "line": 1, "body": "b"}]}' % hidden,
                         '{"body": "%s"}' % hidden):
                self.write(os.path.join(self.wt, "review.json"), text)
                self.assertNotIn(secret[:24], self.refused(what, "5", "--review", "review.json"))

    def test_a_claim_made_by_hand_a_moment_ago_counts_too(self):
        # The worker's lease keeper hasn't seen it, so Muster is asked; without an answer, no post.
        self.write(os.path.join(self.run_folder, "muster.json"),
                   json.dumps({"agent": "w1", "task": "p-1", "token": "9e" * 32}), 0o600)
        self.write(self.body, "I hold %s.\n" % ("4c" * 32))
        answers = {"list": {"tasks": [{"id": "p-2", "claim": {
            "epoch": 1, "claimed_at": "2099-01-01T00:00:00Z"}}]}, "claim": {
            "task": "p-2", "token": "4c" * 32, "epoch": 1, "repeat": "already_yours"}}
        up = False

        def muster(args, **kw):
            return subprocess.CompletedProcess(args, 0 if up else 6,
                                               json.dumps(answers[args[1]]) if up else "", "")

        with mock.patch.object(self.ra, "muster", muster):
            self.refused("Muster didn't say which tasks you hold", "5", "--body-file", "body.md")
            up = True
            self.assertNotIn("4c4c", self.refused("a claim token", "5", "--body-file", "body.md"))
            self.write(self.body, "All checks pass.\n")
            self.assertEqual(self.comment("5", "--body-file", "body.md")[0], 0)

    def test_prose_about_secrets_passes(self):
        self.write(self.body, "It refuses `ghp_`, `github_pat_`, `sk-` and `ghs_abc`, a task-list-of-many-"
                              "words-with-dashes, " + "a" * 64 + " and commit " + "0123456789" * 4 + ".\n")
        code, _, err = self.comment("5", "--body-file", "body.md")
        self.assertEqual(code, 0, err)

    def test_the_machine_token_is_found_where_the_cli_reads_it(self):
        muster = os.path.join(self.home, ".config", "muster")
        os.unlink(os.path.join(muster, "token"))
        self.write(self.body, "It is %s.\n" % MACHINE)
        for named, path in (("~/secret/t", os.path.join(self.home, "secret", "t")),
                            ("sub/t", os.path.join(muster, "sub", "t"))):
            self.write(os.path.join(muster, "config.toml"), 'token_path = "%s"\n' % named)
            self.write(path, MACHINE, 0o600)
            self.refused("this machine's Muster token", "5", "--body-file", "body.md")
        self.write(os.path.join(muster, "config.toml"), "token_path = [")  # where it is can't be read
        self.refused("can't read the Muster token", "5", "--body-file", "body.md")
        # Another XDG_CONFIG_HOME adds a place, and takes none away.
        self.write(os.path.join(muster, "config.toml"), 'token_path = "sub/t"\n')
        os.environ["XDG_CONFIG_HOME"] = os.path.join(self.home, "elsewhere")
        self.refused("this machine's Muster token", "5", "--body-file", "body.md")

    def test_a_claim_that_cannot_be_read_is_an_error(self):
        for name in ("muster.json", "meta.json"):
            path = self.write(os.path.join(self.ra.run_dir("other"), name), "{")
            self.refused("can't read %s" % path, "5", "--body-file", "body.md")
            os.unlink(path)

    def test_a_review_only_comments(self):
        good = {"path": "a", "line": 1, "body": "b"}
        for review, says in (
                ("[]", "a review is an object"), ("{", "isn't valid JSON"), ("{}", "needs a body"),
                ({"body": "b", "event": "APPROVE"}, "never to approve"),
                ({"body": "b", "event": "REQUEST_CHANGES"}, "never to approve"),
                ({"body": "b", "state": "x"}, "a review is an object"),
                ({"body": "b", "commit_id": "HEAD"}, "full hash"), ({"body": "b", "comments": {}}, "a list"),
                ({"body": "b", "comments": [good, {"path": "a", "body": "b"}]}, "comments[1]"),
                ({"body": "b", "comments": [dict(good, side="BOTH")]}, "comments[0]"),
                ({"body": "b", "comments": [dict(good, line=True)]}, "comments[0]")):
            text = review if isinstance(review, str) else json.dumps(review)
            self.write(os.path.join(self.wt, "review.json"), text)
            self.refused(says, "5", "--review", "review.json")

    def test_a_run_folder_counts_only_under_rex_agents_own_root(self):
        wide = json.dumps({"worktree": os.path.join(self.home, "work")})
        private = self.write(os.path.join(self.home, "work", "private.md"), "Private.\n")
        fake = os.path.join(self.home, "work", "runs", "w1")
        self.write(os.path.join(fake, "meta.json"), wide)
        os.symlink(fake, os.path.join(self.ra.RUNS, "linked"))
        self.write(os.path.join(self.run_folder, "deeper", "meta.json"), wide)
        for run in (fake, os.path.join(self.ra.RUNS, "linked"), os.path.join(self.run_folder, "deeper"),
                    self.ra.RUNS, os.path.join(self.ra.RUNS, "gone"), "/nowhere"):
            os.environ["REX_AGENT_RUN"] = run
            self.refused("rex-agent's own runs", "5", "--body-file", private)

    def test_the_callers_environment_does_not_say_which_runs_and_settings_count(self):
        elsewhere = os.path.join(self.home, "elsewhere")
        os.makedirs(elsewhere)
        with mock.patch.object(self.ra, "HOME", elsewhere):
            self.refused("REX_AGENT_HOME", "5", "--body-file", "body.md")
        with mock.patch.dict(os.environ, REX_AGENT_CONFIG=os.path.join(elsewhere, "config.toml")):
            self.refused("REX_AGENT_CONFIG", "5", "--body-file", "body.md")
        with mock.patch.dict(os.environ, HOME=elsewhere):
            self.refused("HOME isn't", "5", "--body-file", "body.md")

    def test_another_caller_may_post_from_the_checkout_it_runs_in(self):
        del os.environ["REX_AGENT_RUN"]
        main = self.checkout(os.path.join(self.home, "work", "main"))
        os.makedirs(os.path.join(main, "docs"))
        mine = self.write(os.path.join(main, "report.md"), "Merged.\n")
        os.chdir(os.path.join(main, "docs"))
        self.refused("is outside the folders", "5", "--body-file", self.body)
        self.assertEqual(self.comment("5", "--body-file", mine)[0], 0)
        os.unlink(os.path.join(self.bin, "calls"))
        self.touched, self.hub.calls = [], []
        os.chdir(self.home)
        self.refused("in a git checkout", "5", "--body-file", mine)
        self.git(self.home, "init", "-q")  # dotfiles kept in git don't make the whole home the task's
        self.refused("in a git checkout", "5", "--body-file", mine)
        meta = {"cwd": self.home, "share": None}
        self.write(os.path.join(self.run_folder, "meta.json"), json.dumps(meta))
        os.environ["REX_AGENT_RUN"] = self.run_folder
        self.refused("in a git checkout", "5", "--body-file", mine)


class GuardTest(CommentBase):
    def setUp(self):
        super().setUp()
        self.other = self.checkout(os.path.join(self.home, "work", "other"), "https://github.com/acme/other")

    def blocked(self, command, cwd=None):
        return self.ra.guard_reason(command, cwd or self.wt)

    def test_posting_as_the_owner_is_refused_and_the_command_is_named(self):
        api = "repos/acme/widgets/"
        for command in (
                "gh pr comment 5 --body-file x", "gh pr comment 5 -b hi", "gh issue comment 5 -F x",
                "gh pr review 5 --approve", "gh pr review --comment -b hi", "gh pr comment 5 --edit-last -b x",
                "gh pr close 5 --comment bye", "gh pr close 5 -dc bye", "gh pr close 5 -cbye",
                "gh issue close 5 -r completed --comment=bye", "gh issue reopen 5 -c again",
                "gh pr reopen 5 --comment again", "gh -R acme/widgets pr comment 5 -b hi",
                "gh pr -R Acme/Widgets comment 5 -b hi", "gh pr comment 5 -b hi --repo=acme/widgets",
                "gh pr comment 5 -b hi -Racme/widgets", "gh pr comment 5 -R github.com/acme/widgets -b hi",
                "gh pr comment https://github.com/acme/widgets/pull/5 -b hi", "gh pr comment 5 -R $R -b hi",
                "gh pr comment ssh://github.com/acme/other -b hi",  # a branch to gh, not a URL
                "gh pr comment 5 -b= -R acme/widgets",  # pflag takes the `=`, and then reads the -R
                "=gh pr comment 5 -b hi", "GH pr comment 5 -b hi", "noglob gh pr comment 5 -b hi",
                "repeat 1 gh pr comment 5 -b hi -R acme/widgets",
                "gh -X POST api repos/acme/widgets/issues/5/comments", "gh pr --zz x comment 5 -b hi -R acme/widgets",
                "$X gh pr comment 5 -b hi -R acme/widgets",
                "gh api repos/acme/other/../widgets/issues/5/comments -f body=x",
                "gh api repos/acme/other/%2e%2e/widgets/issues/5/comments -f body=x",
                "gh api 'repos/{owner}/{repo}/../widgets/issues/5/comments' -f body=x",
                "gh api repos/acme/widgets/issues/5/comment%73 -f body=x",
                "GH_REPO=acme/widgets gh pr comment 5 -b hi",
                "gh api " + api + "issues/5/comments -f body=hi",
                "gh api -X POST " + api + "issues/5/comments --input x",
                "gh api --method=PATCH /" + api + "issues/comments/77 -f body=x",
                "gh api -XDELETE " + api + "issues/comments/77", "gh api " + api + "pulls/comments/7 -X delete",
                "gh api " + api + "pulls/5/comments/7/replies -F body=@x",
                "gh api " + api + "pulls/5/reviews -f event=COMMENT",
                "gh api -X PUT " + api + "pulls/5/reviews/9/dismissals -f message=x",
                "gh api -X POST " + api + "pulls/5/reviews/9/events -f event=APPROVE",
                "gh api https://api.github.com/" + api + "issues/5/comments -f body=x",
                "gh api 'repos/{owner}/{repo}/issues/5/comments' -f body=x",
                "gh api repos/:owner/:repo/issues/5/comments -f body=x",
                "gh api repos/:owner/widgets/issues/5/comments -f body=x",
                "gh pr --body hi comment 5", "gh pr -b hi comment 5", "gh issue -F x comment 5",
                "gh pr comment 5 -b 'set GH_REPO=acme/other first'", "gh pr comment 5 -b GH_REPO=acme/other",
                "gh api repos/$R/issues/5/comments -f body=x", "gh api -X $M " + api + "issues/5/comments",
                "gh api repositories/99/issues/5/comments -f body=x",
                "gh api graphql -f query='mutation{addComment(input:{subjectId:\"x\",body:\"y\"}){clientMutationId}}'",
                "gh api graphql -f query='mutation { m: addPullRequestReviewThreadReply(input: $i) { id } }'",
                "gh api graphql -f query='mutation{deleteIssueComment(input:{id:\"x\"}){clientMutationId}}'"):
            for wrapped in ("%s", "cd x && %s", "env A=1 %s", "timeout 5 %s"):
                said = self.blocked(wrapped % command)
                self.assertIn("rex-agent comment N --body-file", said or "", wrapped % command)
        for command in ("sh -c 'gh pr comment 5 -b hi'", 'bash -lc "gh issue comment 5 -F x"',
                        "GH_REPO=acme/other true; gh pr comment 5 -b hi",
                        "sh -c 'GH_REPO=acme/other true; gh pr comment 5 -b hi'",
                        "echo x | xargs gh pr comment 5 -b", 'echo "$(gh pr comment 5 -b hi)"'):
            self.assertIn("(gh ", self.blocked(command) or "", command)

    def test_reading_and_other_work_passes(self):
        api = "repos/acme/widgets/"
        for command in (
                "gh pr view 5 --comments", "gh pr checks 5", "gh pr create --draft --body-file x",
                "gh pr edit 5 --add-label x", "gh pr close 5", "gh pr close 5 -d", "gh issue reopen 5",
                "gh pr ready 5", "gh api " + api + "issues/5/comments", "gh api --paginate " + api + "pulls/5/reviews",
                "gh api -X GET " + api + "issues/5/comments -f per_page=5",
                "gh api " + api + "statuses/abc -f state=success -f context=audit",
                "gh api -X POST " + api + "pulls/5/requested_reviewers -f 'reviewers[]=x'",
                "gh api gists/1/comments -f body=x",
                "gh api graphql -f query='{repository(owner:\"a\",name:\"b\"){issue(number:5){comments(first:5){nodes{body}}}}}'",
                "rex-agent comment 5 --body-file body.md", 'rex-agent comment 5 --body-file "$REX_AGENT_SHARE_DIR/x.md"',
                "rex-agent comment --check", "git commit -m 'docs: say why gh pr comment 5 is refused'",
                "rg 'gh pr comment' docs"):
            self.assertIsNone(self.blocked(command), command)

    def test_another_repository_passes(self):
        for command in ("gh pr comment 5 -R acme/other -b hi", "gh issue comment 5 -b x --repo acme/other",
                        "gh pr comment https://github.com/acme/other/pull/5 -b hi",
                        "gh pr comment 5 -R ghe.example.com/acme/widgets -b hi",
                        "gh api repos/acme/other/issues/5/comments -f body=x",
                        "gh api --hostname ghe.example.com repos/acme/widgets/issues/5/comments -f body=x",
                        "GH_REPO=acme/other gh pr comment 5 -b hi", "env GH_REPO='acme/other' gh pr comment 5 -b hi",
                        "sh -c 'GH_REPO=acme/other gh pr comment 5 -b hi'",
                        "GH_REPO=acme/other gh api repos/:owner/:repo/issues/5/comments -f body=x",
                        "gh api 'repos/acme/other/issues/5/comments?x=a/../b' -f body=x"):
            self.assertIsNone(self.blocked(command), command)
        # Without a name, every checkout that is the worker's counts, since a `cd` may come first.
        self.assertIn("-R OWNER/NAME", self.blocked("gh pr comment 5 -b hi", self.other))
        self.write(os.path.join(self.run_folder, "meta.json"), json.dumps({"worktree": self.other}))
        self.assertIsNone(self.blocked("gh pr comment 5 -b hi", self.other))
        self.git(self.other, "remote", "add", "upstream", "git@github.com:acme/widgets.git")
        self.assertIsNotNone(self.blocked("gh pr comment 5 -b hi", self.other))

    def test_only_a_command_by_itself_is_judged_by_its_checkout(self):
        """A worker of an unlisted repository: what stands beside `gh` may take it to a listed one."""
        self.write(os.path.join(self.run_folder, "meta.json"), json.dumps({"worktree": self.other}))
        gh = "gh pr comment 5 -b hi"
        for command in (gh, gh + "\n", "gh pr comment 5 --body='two words'",
                        "gh pr comment 5 -b 'see src/*.rs, why [this]? $5 `x` {a,b} ~ # ! > \\ \" &\ncd x'",
                        "gh api 'repos/{owner}/{repo}/issues/5/comments?x=1' -f body=x"):
            self.assertIsNone(self.blocked(command, self.other), command)
        # Refused beside the command, and let by once it names its repository.
        for before in ("cd %s && " % self.wt, "cd ../wt; ", "cd ../wt\n", "pushd %s; " % self.wt, "cd $X && ",
                       "cd - && ", "GIT_DIR=%s/.git " % self.wt, "env -C %s " % self.wt,
                       "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=a.b GIT_CONFIG_VALUE_0=c ",
                       "export GIT_DIR=%s/.git; " % self.wt, "export GH_REPO=acme/widgets; ", "GH_REPO=acme/widgets; ",
                       "git remote set-url origin https://github.com/acme/widgets && ",
                       "git config remote.origin.gh-resolved acme/widgets && ", "gh repo set-default acme/widgets; ",
                       "echo hi | ", "-; "):
            self.assertIn("(gh pr comment)", self.blocked(before + gh, self.other) or "", before)
            self.assertIsNone(self.blocked(before + gh + " -R acme/other", self.other), before)
        for command in ("sh -c 'cd %s && %s'" % (self.wt, gh), "sh -c '%s'" % gh, "find . -execdir %s \\;" % gh,
                        "command\n" + gh, "env\n" + gh, "exec 3> x\n" + gh, "alias -g hi=-Racme/widgets\n" + gh + " hi",
                        "cd %s && gh api repos/{owner}/{repo}/issues/5/comments -f body=x" % self.wt):
            self.assertIn("(gh ", self.blocked(command, self.other) or "", command)
        # What a shell may expand, and every character that isn't on the short list, harmless or not.
        for command in (
                'gh pr comment "$(<url.txt)" -b hi', "gh pr comment $(<args.txt)", "gh pr comment `<u` -b hi",
                'gh pr comment "`<u`" -b hi', "gh pr comment ` <u` -b hi", "gh pr comment $URL -b hi",
                "gh pr comment ${N} -b hi", gh + ' "$X"', gh + " $'x'", 'gh pr comment 5 -b "$HOME"',
                gh + " {-R,acme/widgets}", gh + " acme/{a,b}", gh + " {owner}", gh + " x{repo}", gh + " a,{owner}",
                "gh api repos/{owner}/{repo}/issues/5/comments -f body=x",
                "gh pr comment {https,}://github.com/acme/widgets/pull/5 -b hi",
                "gh pr comment 5 -b {owner} > out -F -R acme/widgets",  # zsh drops the {owner}
                "gh pr comment 5 -b {owner} \\\n> out -F -R acme/widgets",
                'gh pr comment 5 -b "${ cd %s; echo hi; }"' % self.wt, gh + ' > "${ cd %s; }"' % self.wt,
                "gh pr comment =(git remote set-url origin x) -b hi", gh + " =ls", gh + " ''=ls", gh + " ~", gh + " *",
                gh + " acme/widget?", gh + " acme/[w]idgets", "( %s )" % gh, gh + ' "hi"', gh + " > out",
                gh + " 2>&1", gh + " < in", gh + " &", gh + " # done", gh + "#x", gh + "# $X", gh + r" x\*",
                gh + " \\\n-b hi", gh + " !", gh + " é", gh + "\r", gh + r" a\ b", gh + " -b '<<\"E\"' $X",
                "gh pr comment 5 -F - <<< text", "gh pr comment 5 -F - <<'EOF'\ntext\nEOF",
                "gh pr comment 5 -F - <<EOF\n${ cd x; }\nEOF",
                "gh pr comment 5 -F - <<'EOF'x\nEOFx\ncd ../wt; %s\nEOF" % gh,
                "gh pr comment 5 -F - <<'E'OF\nEOF\ncd ../wt; %s\nE" % gh):
            self.assertIn("It names no repository", self.blocked(command, self.other) or "", command)
        self.assertIsNone(self.blocked('gh pr comment $N -R acme/other -b "hi" > out', self.other))
        # It names a listed repository after `-b=`, which an unlisted checkout wouldn't save.
        self.assertIsNotNone(self.blocked("gh pr comment 5 -b= -R acme/widgets", self.other))
        for command in (
                "{gh pr comment 5 -b hi -R acme/widgets}",  # its -R ends in a } that zsh takes off
                "if { command -v gh } gh pr comment 5 -b hi -R acme/widgets",
                # Each block's own -R, not the last one's.
                "if [[ a ]] { gh pr comment 5 -b hi -R acme/widgets } else { gh pr view 5 -R acme/other }"):
            self.assertIsNotNone(self.blocked(command, self.other), command)
        # Where the reader can't tell which words run, a named unlisted repository doesn't help.
        for command in ("ls *(e:'gh pr comment 5 -b hi':)", "{ c='gh pr close 5 -dc bye'; }",
                        "alias g=gh\ng pr comment 5 -b hi -R acme/widgets", "$SUDO -n gh pr comment 5 -b hi -R acme/widgets",
                        "{ c='gh api repos/acme/other/issues/5/comments -f body=x'; }",
                        "{ c='rex-agent comment 5 --body-file x'; }"):
            self.assertIn("(a comment on GitHub, in a form", self.blocked(command, self.other) or "", command)
        for command in ("if [[ a ]]; then gh pr view 5 --comments; fi", "{ gh pr checks 5; }"):
            self.assertIsNone(self.blocked(command, self.other), command)
        self.assertIsNotNone(self.blocked(gh, os.path.join(self.home, "gone")))  # no folder to judge
        # The hook's own GH_REPO says nothing where the line may take it away again.
        os.environ["GH_REPO"] = "acme/other"
        self.assertIsNone(self.blocked(gh))
        for before in ("unset GH_REPO; ", "env -u GH_REPO ", "GH_REPO=acme/other env -u GH_REPO "):
            self.assertIsNotNone(self.blocked(before + gh), before)

    def test_what_the_guard_takes_as_written_the_shells_pass_unchanged(self):
        """Each shell runs in a folder with files for a glob to find, and prints what it was passed."""
        for name in ("a", "b"):
            self.write(os.path.join(self.wt, "glob", name), "")
        cases = (("'$5 `x` $(y) {a,b} * ~ ? # \\ ! \"'", ["$5 `x` $(y) {a,b} * ~ ? # \\ ! \""]),
                 ("a=b,c:d@e%f+g -x./y --body='h i' x==y x'=y'", ["a=b,c:d@e%f+g", "-x./y", "--body=h i", "x==y", "x=y"]),
                 ("'two\nlines'", ["two", "lines"]),
                 # Every ordinary character at the start of a word, after '' and by itself.
                 (" ".join("{0}ls ''{0}ls x{0} {0}".format(c) for c in "_./:,@%+-"),
                  [w for c in "_./:,@%+-" for w in (c + "ls", c + "ls", "x" + c, c)]))
        for c in map(chr, range(1, 128)):  # the whole list, so that nothing joins it unseen
            self.assertEqual(bool(self.ra._AS_WRITTEN.fullmatch("gh x%sy" % c)), c.isalnum() or c in " \t_./:,@%+-=", repr(c))
        shells = [x for x in ("bash", "zsh", "sh", "dash") if shutil.which(x)]
        for args, passed in cases:
            command = "printf '%s\\n' " + args  # the format is single-quoted
            self.assertTrue(self.ra._as_written(command), command)
            for shell in shells:
                out = subprocess.run([shutil.which(shell), "-c", command], cwd=os.path.join(self.wt, "glob"),
                                     capture_output=True, text=True, check=True).stdout
                self.assertEqual(out.splitlines(), passed, (shell, command))

    def test_an_agy_command_is_judged_by_the_folder_that_its_call_names(self):
        self.write(os.path.join(self.run_folder, "meta.json"), json.dumps({"worktree": self.other}))
        for folder, denied in (({}, False), ({"Cwd": self.other}, False), ({"Cwd": self.wt}, True),
                               ({"Cwd": "../wt"}, True), ({"Cwd": "."}, False),
                               ({"Cwd": "../gone"}, True), ({"Cwd": ["x"]}, True),
                               ({"Cwd": ""}, False)):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.ra.agy_guard({"cwd": self.other, "toolCall": {
                    "name": "run_command", "args": dict(folder, CommandLine="gh pr comment 5 -b hi")}})
            self.assertEqual("deny" in out.getvalue(), denied, folder)

    def test_an_unreadable_app_toml_refuses_for_every_repository(self):
        for text in ("app_id = [", "app_id = 1", None):
            if text is None:
                os.unlink(self.app_file("app.toml"))
            else:
                self.app_toml(text)
            self.assertIsNotNone(self.blocked("gh pr comment 5 -R acme/other -b hi"), text)
            self.assertIsNone(self.blocked("gh pr view 5 --comments"))

    def test_without_the_setting_nothing_changes(self):
        path = os.path.join(self.ra.CONFIG_DIR, "config.toml")
        for text, off in (("", True), ("[comments]\n", True), ("max_windows = 9\n", True),
                          ("max_windows = 'x'\n", True), ("[comments]\napp = 3\n", False),
                          ("[comments\napp = 'x'\n", False)):
            self.ra._CONFIG.clear()
            self.write(path, text)
            for command in ("gh pr comment 5 -b hi", "cat ~/.config/muster-agent/app.toml"):
                self.assertEqual(self.blocked(command) is None, off, (text, command))

    def test_a_command_that_names_the_apps_folder_is_refused(self):
        for command in (
                "cat ~/.config/muster-agent/app.pem", "ls $HOME/.config/muster-agent", "cat %s/app.toml" % self.app,
                "cp '%s/app.pem' ." % self.app, "cat ~/.config/muster-\"agent\"/app.pem", "cat ~/.config//muster-agent/app.pem",
                "cat ~/.config/./muster-agent/app.pem", "cat ~/.config/MUSTER-AGENT/app.pem",
                "cd ~/.config && cat muster-agent/app.pem", "cd ~/.config; cat muster-agent/*",
                "python3 -c 'open(\"%s/app.pem\")'" % self.app, "tar c ${HOME}/.config/muster-agent"):
            self.assertIn("holds the key", self.blocked(command) or "", command)
        for command in ("ls ~/.config/muster", "cat ~/.config/muster-agents/x", "git log --grep muster-agent"):
            self.assertIsNone(self.blocked(command), command)

    def test_the_command_runs_in_the_workers_own_environment(self):
        for command in ("REX_AGENT_RUN=/tmp/x rex-agent comment 5 --body-file y",
                        "env -u REX_AGENT_RUN rex-agent comment 5 --body-file y",
                        "unset REX_AGENT_RUN; rex-agent comment 5 --body-file y",
                        "env -i rex-agent comment 5 --body-file y", "HOME=/tmp/x rex-agent comment 5 --body-file y",
                        "rex-agent --host pc comment 5 --body-file y",
                        "PYTHONPATH=x rex-agent comment 5 --body-file y", "env PYTHONPATH=x rex-agent comment --check",
                        "PATH=x:$PATH rex-agent comment 5 --body-file y", "ANY=x rex-agent comment 5 --body-file y",
                        "PATH+=:x; rex-agent comment --check", "export PYTHONPATH=x; rex-agent comment --check",
                        "export ANY=x && rex-agent comment --check", "declare -x ANY=x; rex-agent comment --check",
                        "set -a; ANY=x; rex-agent comment --check", ". ./env; rex-agent comment --check",
                        "DYLD_INSERT_LIBRARIES=x rex-agent comment --check", "OPENSSL_CONF=x rex-agent comment --check",
                        "PYTHONPATH=x sh -c 'rex-agent comment --check'", "timeout 5 rex-agent comment --check"):
            self.assertIn("with no variable set for it", self.blocked(command) or "", command)
        for command, why in (("set -euo pipefail; rex-agent comment --check", "it uses `set`, which"),
                             ("source ./env; rex-agent comment --check", "it uses `source`, which"),
                             ("{ rex-agent comment --check; }", "something in front of"),
                             ("if true; then rex-agent comment --check; fi", "something in front of"),
                             ("rex-agent --host pc comment --check", "an option before `comment`"),
                             ("PATH=x; rex-agent comment --check", "names a variable that")):
            self.assertIn(why, self.blocked(command) or "", command)
        for command in ("cd x && rex-agent comment 5 --body-file y", "F=x; rex-agent comment 5 --body-file $F",
                        "rex-agent comment --check; echo PATH"):
            self.assertIsNone(self.blocked(command), command)


class WorkerSettingsTest(CommentBase):
    def test_a_claude_workers_file_tools_cannot_open_the_folder(self):
        got = self.ra.worker_settings()
        self.assertEqual(got["permissions"], {"deny": ["Read(/%s/**)" % self.app, "Edit(/%s/**)" % self.app]})
        self.assertTrue(got["permissions"]["deny"][0].startswith("Read(//"))
        self.assertIn("rex-agent comment *", got["sandbox"]["excludedCommands"])
        old = ["claude", "--settings", json.dumps({"hooks": {}})]  # a resumed worker gets them too
        self.assertEqual(json.loads(self.ra.fresh_worker_settings(old)[2])["permissions"], got["permissions"])

    def test_an_agy_workers_tools_cannot_open_the_folder(self):
        with open(self.ra.agy_worker_settings(self.run_folder, self.wt, "/h", self.share)) as f:
            got = json.load(f)["permissions"]
        for kind in ("read_file", "write_file"):
            self.assertIn("%s(%s)" % (kind, self.app), got["deny"])
        self.assertIn("command(rex-agent comment)", got["allow"])
        self.assertFalse([r for r in got["allow"] if self.app in r])

    def test_without_the_setting_neither_changes(self):
        self.settings("")
        got = self.ra.worker_settings()
        self.assertNotIn("permissions", got)
        self.assertEqual(got["sandbox"], {"excludedCommands": list(self.ra.CLAUDE_UNSANDBOXED)})
        with open(self.ra.agy_worker_settings(self.run_folder, self.wt, "/h", self.share)) as f:
            self.assertNotIn("rex-agent comment", f.read())

    def test_a_wrong_setting_is_refused(self):
        for text in ('gh = "/usr/bin/gh"', 'app = "relative"', "app = 3", 'apps = "/x"', 'app = "/x"\ngh = "gh"'):
            self.settings(text + "\n")
            err = io.StringIO()
            with contextlib.redirect_stderr(err), self.assertRaises(SystemExit):
                self.ra.config()
            self.assertIn("comments is a table", err.getvalue())


class SpawnTest(CommentBase):
    def spawned(self, name):
        """The record that _spawn writes of a worker started in the worktree; nothing is started."""
        a = argparse.Namespace(role=None, orchestrator=None, no_push=True, worktree=False, permission_mode=None,
                               codex_arg=None, split=False)
        opened = argparse.Namespace(returncode=0, stdout=json.dumps({"block_ids": ["block:x"]}), stderr="")
        d = self.ra.run_dir(name)
        with contextlib.ExitStack() as stack:
            for what, stand_in in (
                    ("own_claude_session", None), ("own_agy_session", None), ("share_root", self.share),
                    ("codex_extra_roots", False), ("start_trust_watch", None), ("ensure_codex_watcher", None),
                    ("rex", opened)):
                stack.enter_context(mock.patch.object(self.ra, what, lambda *_, got=stand_in, **__: got))
            stack.enter_context(mock.patch.object(self.ra.shutil, "which", lambda n, *_: "/bin/" + n))
            stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
            self.ra._spawn(a, "session:s", name, d, "brief", self.wt, "codex", None, None, [], None, None,
                           None, [])
        with open(os.path.join(d, "meta.json")) as f:
            return json.load(f)

    def test_a_spawn_records_the_repository_where_the_setting_is_on(self):
        self.assertEqual(self.spawned("s1")["origin"], "acme/widgets")
        other = self.checkout(os.path.join(self.home, "other"), "https://github.com/acme/other.git")
        with mock.patch.dict(os.environ, GIT_DIR=os.path.join(other, ".git")):  # the spawner's own
            self.assertEqual(self.spawned("s3")["origin"], "acme/widgets")
        self.settings("")
        self.assertNotIn("origin", self.spawned("s2"))


class RealPathTest(CommentBase):
    def test_the_path_is_the_opened_files_own(self):
        link = os.path.join(self.wt, "link.md")
        os.symlink(self.body, link)
        fd = os.open(link, os.O_RDONLY)
        try:
            self.assertEqual(self.ra.fd_path(fd), os.path.realpath(self.body))
            self.assertTrue(stat.S_ISREG(os.fstat(fd).st_mode))
        finally:
            os.close(fd)


if __name__ == "__main__":
    unittest.main()
