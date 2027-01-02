"""Tests for privacy_check.py. Every detail here is made up, and put together from parts, so that
the check passes on this file too."""

import contextlib
import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
SCRIPT = HERE / "privacy_check.py"

spec = importlib.util.spec_from_file_location("privacy_check", SCRIPT)
privacy_check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(privacy_check)

TAILNET_IP = "100." + "77.1.2"
LAN_IP = "192." + "168.7.8"
HOME = "/home/" + "zaphod"
SESSION = "mac:" + "zaphod-5e"
EMAIL = "zaphod@" + "heartofgold.com"
SLUG = "zaphod/muster"


def kinds(text, prose=True):
    return [kind for kind, _ in privacy_check.matches(text, prose)]


class Patterns(unittest.TestCase):
    def test_each_kind_is_caught(self):
        v6 = "fd7a:115c:" + "a1e0"
        for kind, texts in {
            "tailnet-ip": (
                TAILNET_IP, f"http://{TAILNET_IP}:7070/v1", f"({TAILNET_IP}).", f"{TAILNET_IP}/32",
                "100." + "64.1.0", "100." + "127.254.9", f"[{v6}::12:34]:80", f"{v6}:ab12::1", v6.upper() + "::12",
            ),
            "tailnet-name": ("host-a.tail1a2b." + "ts.net", "tail1a2b." + "ts.net.", "tail1a2b." + "TS.net"),
            "private-ip": (LAN_IP, "10." + "1.2.3:80", "172." + "31.0.9", "me@" + LAN_IP),
            "home-path": (
                HOME, f"{HOME}/x", f"`{HOME}`", f"file://{HOME}/x", "/Users/" + "zaphod.b/src",
                "~/.claude/projects/-Users-" + "zaphod-src", "PATH=/bin:" + HOME,
                "/home/" + "zb", "/home/" + "user-zaphod/x", "/Users/" + "j-zaphod",
            ),
            "agent-name": (SESSION, f"`{SESSION}`", "host-a:" + "zaphod-b-ad,", "/v1/agents/" + SESSION, "Mac:" + "Zaphod-5e"),
            "email": (EMAIL, f"<{EMAIL}>", "mailto:" + EMAIL, "z.b+x@" + "mail.heartofgold.co.uk", "support@" + "heartofgold.com", "zaphod@" + "github.com"),
        }.items():
            for text in texts:
                self.assertEqual(kinds(f"see {text} there"), [kind], text)
                self.assertEqual(kinds(text), [kind], text)

    def test_the_placeholders_and_lookalikes_pass(self):
        for text in (
            "musterd.example:7070", "https://musterd.example/v1", "host-a host-b", "host-a.tailnet.example",
            "192.0.2.10", "198.51.100.7", "203.0.113.9", "[2001:db8::1]:7070", "127.0.0.1:8000", "0.0.0.0", "::1",
            "100.64.0.0/10", "100.64.0.1", "100.127.255.254/32", "100.100.100.100", "100.63.1.1", "100.128.1.1",
            "fd7a:115c:a1e0::/48", "[fd7a:115c:a1e0::1]:7070", "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16",
            "172.32.0.1", "1.100.77.1.2", "100.77.1", "100.777.1.2", "*.ts.net", "<tailnet>.ts.net",
            "pc.tailnet.ts.net", "~/src", "$HOME/src", "/Users/me/src", "/home/me", "/home/someone.", "/Users/<name>/",
            "/home/<name>/", "/home/a/x", "/home/me-", "-Users-me-src", "/Users/Shared", "https://site.example/home/page", "docs/home/page",
            "--home-dir", "mac:worker", "mac:orch-5e", "host-b:codex-c4", "mac:build-12", "sha256:ab-cd1",
            "someone@example.com", "x@mail.example.org", "t@example.invalid", "git@github.com:a/b.git",
            "12+x@users.noreply.github.com", "support@github.com", "noreply@github.com", "user@1000.service", "icon@2x.png",
            "actions/checkout@v7.0.1", "cargo-deny@0.22.0", "secret@127.0.0.1", "@types/node",
        ):
            self.assertEqual(kinds(text), [], text)

    def test_a_private_address_counts_only_in_prose(self):
        self.assertEqual(kinds(LAN_IP, prose=False), [])
        self.assertEqual(kinds(TAILNET_IP, prose=False), ["tailnet-ip"])

    def test_two_details_in_one_line_are_both_found(self):
        self.assertEqual(kinds(f"{HOME} on {TAILNET_IP}"), ["tailnet-ip", "home-path"])


class PrivateList(unittest.TestCase):
    def names(self, text, names=("Zaphod", "heart-of-gold"), slug=SLUG):
        checker = privacy_check.Checker(names, slug)
        checker.text("text", text)
        return [kind for _, _, kind in checker.findings]

    def test_a_name_is_found_as_a_word_in_any_case(self):
        for text in ("on zaphod.", "ZAPHOD-5e", "x_zaphod_y", "zaphod@host-a", "the heart-of-gold:", "zaphod/other"):
            self.assertEqual(self.names(text), ["name"], text)

    def test_a_part_of_another_word_is_not(self):
        for text in ("zaphodesque", "2zaphod", "heart of gold", "heart-of-golden"):
            self.assertEqual(self.names(text), [], text)

    def test_a_name_is_plain_text_not_a_pattern(self):
        self.assertEqual(self.names("host.x", names=["host.x"]), ["name"])
        self.assertEqual(self.names("hostax", names=["host.x"]), [])

    def test_a_backslash_that_markdown_hides_hides_no_name(self):
        for text in (r"zed\_probe", r"\[zed\_probe\]", r"**zed\_probe-5e**", "zed_probe"):
            self.assertEqual(self.names(text, names=["zed_probe"]), ["name"], text)
        self.assertEqual(self.names(r"_\zed", names=["_zed"]), [])  # no escape: both are shown
        self.assertEqual(self.names(SESSION.replace("-", r"\_b-"), names=[]), ["agent-name"])
        checker = privacy_check.Checker(["zed_probe"])
        checker.line("a.rs", 1, r"zed\_probe", prose=False, path="a.rs")  # code means its backslash
        self.assertEqual(checker.findings, [])

    def test_the_repositorys_own_name_on_github_is_public(self):
        for text in (f"https://github.com/{SLUG}/issues/1", f"git@github.com:{SLUG}.git", f"repos/{SLUG.title()}"):
            self.assertEqual(self.names(text), [], text)
        for text in (f"{SLUG}-private", f"{SLUG} is zaphod's"):
            self.assertEqual(self.names(text), ["name"], text)
        self.assertEqual(self.names(SLUG, slug=""), ["name"])

    def test_the_list_comes_from_the_variable_and_the_file(self):
        with tempfile.TemporaryDirectory() as folder:
            file = Path(folder, "names")
            environ = {"PRIVACY_NAMES": "# hosts\n\n zaphod \r\nford # a laptop\nc#sharp\t#x\nxy\n", "PRIVACY_NAMES_FILE": str(file)}
            with contextlib.redirect_stdout(io.StringIO()) as out:
                self.assertEqual(privacy_check.private_names(environ), {"zaphod", "ford", "c#sharp"})
            self.assertIn("under 3 characters", out.getvalue())
            self.assertNotIn("xy", out.getvalue())
            file.write_text("trillian\n", encoding="utf-8")
            environ["PRIVACY_NAMES"] = ""  # what an unset secret is in a workflow
            self.assertEqual(privacy_check.private_names(environ), {"trillian"})
            self.assertEqual(privacy_check.private_names({"PRIVACY_NAMES_FILE": folder + "/none"}), set())


class AllowFile(unittest.TestCase):
    def test_an_entry_allows_its_text_and_kind_in_its_file_only(self):
        allowed = privacy_check.allow_entries(f"# why\n\ntailnet-ip\ta.rs\t{TAILNET_IP}\ta reason\n")
        checker = privacy_check.Checker(allowed=allowed)
        checker.line("a.rs", 1, TAILNET_IP, prose=False, path="a.rs")
        checker.line("list", 1, f"tailnet-ip\ta.rs\t{TAILNET_IP}\tx", prose=False, path=privacy_check.ALLOW_FILE)
        self.assertEqual(checker.findings, [])
        checker.line("a.rs", 2, TAILNET_IP + "3", prose=False, path="a.rs")
        checker.line("b.rs", 3, TAILNET_IP, prose=False, path="b.rs")
        checker.line("list", 4, HOME, prose=False, path=privacy_check.ALLOW_FILE)
        checker.allowed = privacy_check.allow_entries(f"email\ta.rs\t{TAILNET_IP}\tanother kind\n")
        checker.line("a.rs", 5, TAILNET_IP, prose=False, path="a.rs")
        checker.text("the pull request's body", TAILNET_IP)
        self.assertEqual([kind for _, _, kind in checker.findings], ["tailnet-ip", "tailnet-ip", "home-path", "tailnet-ip", "tailnet-ip"])

    def test_an_entry_never_allows_a_private_name(self):
        checker = privacy_check.Checker(["zaphod"], allowed=frozenset({("home-path", "a.rs", HOME)}))
        checker.line("a.rs", 1, HOME, prose=False, path="a.rs")
        self.assertEqual(checker.findings, [("a.rs", 1, "name")])

    def test_an_inexact_entry_is_refused(self):
        for entry in ("tailnet-ip\ta.rs\tx", "tailnet-ip\ta.rs\tx\t ", "name\ta.rs\tx\twhy", "all\ta.rs\tx\twhy"):
            with self.assertRaisesRegex(ValueError, "privacy-allow.txt:1"):
                privacy_check.allow_entries(entry)

    def test_the_repositorys_file_is_valid(self):
        privacy_check.allow_entries((ROOT / privacy_check.ALLOW_FILE).read_text(encoding="utf-8"))


class Repository(unittest.TestCase):
    """Runs the script in a repository with `old.md` on main, which has a detail already."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.repo = Path(folder.name, "repo")
        self.repo.mkdir()
        self.environ = {
            "PATH": os.environ["PATH"], "HOME": folder.name, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "a", "GIT_AUTHOR_EMAIL": "a@example.com",
            "GIT_COMMITTER_NAME": "a", "GIT_COMMITTER_EMAIL": "a@example.com",
        }
        self.git("init", "-q", "-b", "main")
        self.write("old.md", f"one\n{HOME}\nthree\nfour\nfive\nsix\n")
        self.commit("first")
        self.git("checkout", "-q", "-b", "work")

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.repo, env=self.environ, check=True, capture_output=True)

    def write(self, path, data):
        path = self.repo / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data if isinstance(data, bytes) else data.encode())

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "-q", "-m", message)

    def head(self):
        out = subprocess.run(["git", "rev-parse", "--short=12", "HEAD"], cwd=self.repo, capture_output=True, text=True)
        return out.stdout.strip()

    def run_script(self, *args, stdin="", cwd=".", **environ):
        done = subprocess.run(
            [sys.executable, "-I", "-B", SCRIPT, *args], cwd=self.repo / cwd, env={**self.environ, **environ},
            input=stdin, capture_output=True, text=True,
        )
        for detail in (TAILNET_IP, HOME, SESSION, EMAIL, "trillian"):
            self.assertNotIn(detail, done.stdout + done.stderr)
        return done

    def pull_request(self, title="a title", body="a body", login="zaphod", **environ):
        """Runs it as CI does: on the merge commit of `work` into main, with the event's file."""
        self.git("checkout", "-q", "main")
        self.git("merge", "-q", "--no-ff", "-m", "merge", "work")
        return self.on_event(title, body, login, **environ)

    def on_event(self, title="a title", body="a body", login="zaphod", **environ):
        event = self.repo.parent / "event.json"
        event.write_text(json.dumps({"pull_request": {"title": title, "body": body, "user": {"login": login}}}))
        return self.run_script(GITHUB_EVENT_NAME="pull_request", GITHUB_EVENT_PATH=str(event), **environ)

    def assert_found(self, done, *places):
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        found = [line.removeprefix("::error title=Personal detail::") for line in done.stdout.split("\n") if ": use" in line or "; use" in line]
        self.assertEqual([": ".join(line.split(": ")[:2]) for line in found], list(places))

    def test_only_added_lines_count(self):
        self.write("old.md", f"one, changed\n{HOME}\nthree\n")
        self.commit("change the lines around it")
        done = self.pull_request()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("only the generic patterns", done.stdout)

    def test_an_added_line_is_found_at_its_number(self):
        self.write("old.md", f"one\n{HOME}\nthree\n++ {TAILNET_IP}\nfour\nfive\nnew\n{SESSION}")
        self.write("a dir/é.rs", f"\n{TAILNET_IP}\n{LAN_IP}\n")
        self.commit("add")
        self.assert_found(
            self.pull_request(), "a dir/é.rs:2: tailnet-ip", "old.md:4: tailnet-ip", "old.md:8: agent-name",
        )

    def test_a_moved_file_adds_only_its_path(self):
        self.git("mv", "old.md", "host-zaphod.md")
        self.commit("move")
        self.assertEqual(self.pull_request().returncode, 0)
        self.assert_found(self.run_script("--base", "main~1", PRIVACY_NAMES="zaphod"), "the path [name]: name")

    def test_a_path_is_printed_without_what_it_matched(self):
        self.write("fx/-Users-" + f"zaphod-src/{EMAIL}", "x\n")
        self.write("host-Trillian.md", "on trillian\n")
        self.write("Trillian.png", b"\0")
        self.commit("add")
        done = self.pull_request(PRIVACY_NAMES="trillian")
        self.assertEqual(done.returncode, 1)
        self.assertIn("the path [name]: name", done.stdout)
        self.assertIn("databases): [name]\n", done.stdout)
        for detail in ("zaphod", "trillian"):
            self.assertNotIn(detail, (done.stdout + done.stderr).lower())

    def test_what_stands_around_a_match_in_a_path_is_not_printed(self):
        folder = "-Users-"
        for part in (
            "zaphod.tail1a2b." + "ts.net.crt", folder + EMAIL, folder + "zaphod-beeblebrox", folder + "heart-of-gold", LAN_IP, "guide/vogon",
        ):
            self.write(f"fx/{part}/a.md", HOME)
            self.write(f"fx/{part}/a.png", b"\0")
        self.commit("add")
        done = self.pull_request(PRIVACY_NAMES="heart-of-gold\nguide/vogon")
        self.assertIn("the path fx/[tailnet-name]/a.md: tailnet-name", done.stdout)
        self.assertIn("fx/[private-ip]/a.md:1: home-path", done.stdout)
        for rest in ("zaphod", "heartofgold", "beeblebrox", "of-gold", "vogon", LAN_IP):
            self.assertNotIn(rest, done.stdout + done.stderr)
        done = self.run_script("--text", f"fx/{folder}{EMAIL}/a.md")
        self.assert_found(done, "fx/[home-path]/a.md:1: home-path")

    def test_a_listed_name_that_spans_parts_is_hidden_whole(self):
        names = "magrathea/heart-of-gold\nheart-of-gold"
        for part in ("magrathea/heart-of-gold", "magrathea/heart-of-gold-" + EMAIL):
            self.write(f"fx/{part}/a.md", HOME)
            self.write(f"fx/{part}/a.png", b"\0")
        self.commit("add")
        done = self.pull_request(PRIVACY_NAMES=names)
        self.assertIn("[name]:1: home-path", done.stdout)
        self.assertNotIn("magrathea", done.stdout + done.stderr)

    def test_a_path_cannot_write_a_line_of_its_own(self):
        self.write("a\n::warning::b.md", TAILNET_IP)
        self.write("a\n::warning::b.png", b"\0")
        self.commit("add")
        done = self.pull_request()
        self.assertIn("::error title=Personal detail::a?::warning::b.md:1: tailnet-ip: ", done.stdout)
        self.assertNotIn("\n::warning", done.stdout)

    def test_the_users_git_settings_change_nothing(self):
        config = self.repo.parent / "gitconfig"
        config.write_text(
            "[diff]\nmnemonicPrefix = true\ninterHunkContext = 50\ncontext = 9\nrelative = true\n"
            "renames = false\nexternal = true\n[diff \"hide\"]\ntextconv = echo\n[color]\nui = always\n"
            "[log]\nshowSignature = true\n"
        )
        self.write(".gitattributes", "*.md diff=hide\n")
        self.write("old.md", f"one\n{HOME}\nthree, changed\nfour\nfive\n{TAILNET_IP}\n")
        self.write("sub/x", "fine\n")
        self.git("mv", "old.md", "moved.md")
        self.commit("change")
        for done in (
            self.run_script("--base", "main", cwd="sub", GIT_CONFIG_GLOBAL=str(config)),
            self.pull_request(GIT_CONFIG_GLOBAL=str(config)),
        ):
            self.assert_found(done, "moved.md:6: tailnet-ip")

    def test_a_submodules_own_lines_do_not_count(self):
        self.git("clone", "-q", ".", "submodule")  # with an old.md of its own
        self.commit("add")
        config = self.repo.parent / "gitconfig"
        config.write_text("[diff]\nsubmodule = diff\n")
        done = self.run_script("--base", "main", GIT_CONFIG_GLOBAL=str(config))
        self.assertEqual(done.returncode, 0, done.stdout)

    def test_a_removed_detail_and_a_removed_file_pass(self):
        self.git("checkout", "-q", "main")
        self.write("shot.png", b"\0")
        self.commit("image")
        self.git("checkout", "-q", "work")
        self.git("merge", "-q", "main")
        self.git("rm", "-q", "old.md", "shot.png")
        self.commit("remove")
        done = self.pull_request()
        self.assertEqual(done.returncode, 0, done.stdout)
        self.assertNotIn("Not checked", done.stdout)

    def test_what_main_added_since_does_not_count(self):
        self.write("new.md", "fine\n")
        self.commit("add")
        self.git("checkout", "-q", "main")
        self.write("other.md", TAILNET_IP)
        self.commit(f"on main, {TAILNET_IP}")
        done = self.pull_request()
        self.assertEqual(done.returncode, 0, done.stdout)

    def test_every_commits_message_is_read(self):
        self.write("new.md", "fine\n")
        self.commit(f"add\n\nran in {HOME}")
        first = self.head()
        self.write("new.md", "fine too\n")
        self.commit("fix")
        self.assert_found(self.pull_request(), f"the message of commit {first}:3: home-path")
        self.git("reset", "-q", "--hard", "HEAD^1")
        self.git("checkout", "-q", "work")
        self.write(privacy_check.ALLOW_FILE, f"home-path\tcommit {first}\t{HOME}\tpushed, and nobody's\n")
        self.commit("allow it")
        self.assertEqual(self.pull_request().returncode, 0)

    def test_a_commits_author_name_exempts_nothing(self):
        self.write("new.md", "fine\n")
        self.git("add", "-A")
        author = "dependabot[bot] <49699333+dependabot[bot]@users.noreply.github.com>"
        self.git("commit", "-q", "-m", "bump\n\nSigned-off-by: dependabot[bot] <support@github.com>", "--author", author)
        self.assertEqual(self.pull_request().returncode, 0)
        self.git("checkout", "-q", "work")
        self.git("commit", "-q", "--amend", "-m", f"bump, tested in {HOME}")  # keeps the author
        self.assert_found(self.run_script("--base", "main~1"), f"the message of commit {self.head()}:1: home-path")

    def test_only_the_authors_or_committers_own_sign_off_is_skipped(self):
        other = "ford@" + "heartofgold.com"
        self.environ |= {"GIT_AUTHOR_NAME": "Zaphod", "GIT_AUTHOR_EMAIL": EMAIL}
        self.environ |= {"GIT_COMMITTER_NAME": "Ford", "GIT_COMMITTER_EMAIL": other}
        self.git("commit", "-q", "--allow-empty", "-m", f"add\n\nSigned-off-by: Zaphod <{EMAIL}>\nSigned-off-by: Ford <{other}>")
        self.assertEqual(self.run_script("--base", "main", PRIVACY_NAMES="zaphod\nford").returncode, 0)
        self.environ |= {"GIT_COMMITTER_NAME": "a", "GIT_COMMITTER_EMAIL": "a@example.com"}
        self.git("commit", "-q", "--allow-empty", "-m", (
            f"add\n\nSigned-off-by: Zaphod <{EMAIL}> {HOME}\nSigned-off-by: Ford <{other}>\nAcked-by: Zaphod <{EMAIL}>"
        ))
        where = f"the message of commit {self.head()}"
        done = self.run_script("--base", "main")
        self.assert_found(done, f"{where}:3: home-path", f"{where}:3: email", f"{where}:4: email", f"{where}:5: email")

    def test_a_message_is_read_whatever_encoding_git_prints(self):
        self.git("commit", "-q", "--allow-empty", "-m", "by zaphöd")
        config = self.repo.parent / "gitconfig"
        config.write_text("[i18n]\nlogOutputEncoding = ISO-8859-1\n")
        done = self.run_script("--base", "main", GIT_CONFIG_GLOBAL=str(config), PRIVACY_NAMES="zaphöd")
        self.assert_found(done, f"the message of commit {self.head()}:1: name")

    def test_the_messages_read_are_those_the_merge_adds(self):
        self.git("checkout", "-q", "main")
        self.write("other.md", "fine\n")
        self.commit(f"on main, {TAILNET_IP}")
        self.git("checkout", "-q", "work")
        self.git("merge", "-q", "--no-ff", "-m", f"catch up in {HOME}", "main")
        merge = self.head()
        self.git("checkout", "-q", "-b", "side", "HEAD^1")
        self.write("side.md", "fine\n")
        self.commit(f"by {SESSION}")
        side = self.head()
        self.git("checkout", "-q", "work")
        self.git("merge", "-q", "--no-ff", "-m", "merge side", "side")
        done = self.pull_request()
        self.assertEqual(done.stdout.count("the message of commit"), 2, done.stdout)
        self.assertIn(f"the message of commit {merge}:1: home-path", done.stdout)
        self.assertIn(f"the message of commit {side}:1: agent-name", done.stdout)

    def test_a_shallow_checkout_is_refused(self):
        self.write("new.md", "fine\n")
        self.commit(f"add {HOME}")
        self.write("new.md", "fine too\n")
        self.commit("fix")
        self.pull_request()
        clone = self.repo.parent / "clone"
        self.git("clone", "-q", "--depth", "2", f"file://{self.repo}", str(clone))
        self.repo = clone
        done = self.on_event()
        self.assertEqual(done.returncode, 2, done.stdout)
        self.assertIn("fetch-depth: 0", done.stderr)

    def test_a_binary_file_is_named_not_read(self):
        self.write("shot.png", b"\0" + HOME.encode())
        self.commit("image")
        done = self.pull_request()
        self.assertEqual(done.returncode, 0, done.stdout)
        self.assertIn("Not checked, so look at them (images, databases): shot.png\n", done.stdout)

    def test_a_binary_files_path_is_listed_whole(self):
        for path in ("salt and pepper.png", "-Users-" + "zaphod and co/é.png"):
            self.write(path, b"\0")
        self.commit("images")
        self.assertIn("databases): [home-path]/é.png, salt and pepper.png\n", self.pull_request().stdout)

    def test_the_title_and_body_come_from_the_event_file(self):
        self.write("new.md", "fine\n")
        self.commit("add")
        self.assert_found(
            self.pull_request(title=f"fix: {SESSION}", body=f"fine\r\nran on {LAN_IP}\r\n"),
            "the pull request's title:1: agent-name", "the pull request's body:2: private-ip",
        )

    def test_a_pull_request_without_a_body_passes(self):
        self.write("new.md", "fine\n")
        self.commit("add")
        self.assertEqual(self.pull_request(body=None).returncode, 0)

    def test_dependabots_text_is_skipped_and_its_diff_is_not(self):
        self.write("new.md", TAILNET_IP)
        self.commit("add")
        self.assert_found(self.pull_request(body=EMAIL, login="dependabot[bot]"), "new.md:1: tailnet-ip")

    def test_the_private_list_applies_when_set(self):
        self.write("new.md", "on trillian\n")
        self.commit("add")
        self.assert_found(self.pull_request(PRIVACY_NAMES="trillian\n"), "new.md:1: name")
        self.assertEqual(self.pull_request(PRIVACY_NAMES="").returncode, 0)
        local = self.repo.parent / ".config/muster/privacy-names"
        local.parent.mkdir(parents=True)
        local.write_text("Trillian\n")
        self.assert_found(self.pull_request(), "new.md:1: name")

    def test_by_hand_it_reads_uncommitted_changes_and_messages(self):
        self.write("new.md", "fine\n")
        self.commit(f"add\n\nran in {HOME}")
        self.write("new.md", f"fine\n{EMAIL}\n")
        done = self.run_script("--base", "main")
        self.assert_found(done, f"the message of commit {self.head()}:3: home-path", "new.md:2: email")

    def test_by_hand_what_main_changed_since_does_not_count(self):
        self.write("new.md", "fine\n")
        self.commit("add")
        self.git("checkout", "-q", "main")
        self.write("old.md", "cleaned up\n")  # against main's head, the branch would add it back
        self.write("other.md", TAILNET_IP)
        self.commit(f"on main, {TAILNET_IP}")
        self.git("checkout", "-q", "work")
        self.assertEqual(self.run_script("--base", "main").returncode, 0)

    def test_a_text_can_be_checked_before_it_is_posted(self):
        self.write("body.md", f"a\n{LAN_IP}\n")
        self.assert_found(self.run_script("--text", "body.md"), "body.md:2: private-ip")
        self.assert_found(self.run_script("--text", "-", stdin=HOME), "standard input:1: home-path")
        self.assertEqual(self.run_script("--text", "-", stdin="fine").returncode, 0)

    def test_the_allow_file_is_read(self):
        self.write("a.rs", f"{TAILNET_IP}\n")
        self.write(privacy_check.ALLOW_FILE, f"tailnet-ip\ta.rs\t{TAILNET_IP}\ta test of the range\n")
        self.commit("add")
        self.assertEqual(self.pull_request().returncode, 0)
        self.write(privacy_check.ALLOW_FILE, "tailnet-ip\n")
        self.assertEqual(self.run_script("--base", "main~1").returncode, 2)

    def test_it_never_passes_when_it_could_not_check(self):
        for args, environ in (
            ((), {}),
            (("--base", "no-such-ref"), {}),
            (("--text", "no-such-file"), {}),
            ((), {"GITHUB_EVENT_NAME": "pull_request", "GITHUB_EVENT_PATH": os.devnull}),
        ):
            self.assertEqual(self.run_script(*args, **environ).returncode, 2, args)
        self.assertEqual(self.on_event().returncode, 2)  # HEAD isn't a merge commit

    def test_a_push_has_nothing_to_check(self):
        done = self.run_script(GITHUB_EVENT_NAME="push")
        self.assertEqual(done.returncode, 0)
        self.assertIn("Nothing to check", done.stdout)


if __name__ == "__main__":
    unittest.main()
