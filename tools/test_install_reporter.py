"""Tests of deploy/reporter/install-reporter.sh, which installs the CI reporter's job on Linux and
on macOS (docs/ci-events.md, "Installing it"). Both are tried on either system: `uname`, `systemctl`,
`launchctl`, `plutil`, `muster` and `gh` are stand-ins that log how they were called, and HOME is a
temporary folder. Nothing asks GitHub, a Muster server or this machine's service manager.

The one exception is RealUnitTest, which CI's `scripts` job runs under its own user's systemd
(MUSTER_REQUIRE_SYSTEMD_USER=1): it installs the unit there, with a stand-in `muster`, and looks at
what that one was given.

Run: python3 -I -B -m unittest discover -s tools -p 'test_install_reporter.py'
"""

import json
import os
import plistlib
import pty
import select
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
import unittest

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
INSTALLER = os.path.join(REPO, "deploy", "reporter", "install-reporter.sh")
UNIT = "muster-report-github.service"
LABEL = "dev.muster.report-github"
OLD = "github_pat_old0123456789"
NEW = "github_pat_new0123456789"

# Each stand-in logs its name and arguments; a file named after a call makes it fail.
LOG = 'printf \'%s\\n\' "$(basename "$0") $*" >> "$HOME/calls"\n'
STUBS = {
    "uname": 'cat "$HOME/os"\n',
    "systemctl": LOG,
    "plutil": LOG,
    "launchctl": LOG + """case "$1" in
  print) [ -e "$HOME/loaded" ] ;;
  bootstrap) touch "$HOME/loaded" ;;
  bootout) rm -f "$HOME/loaded" ;;
esac
""",
}
MUSTER = LOG + """env >> "$HOME/muster-env"
case "$*" in
  status) [ ! -e "$HOME/no-server" ] ;;
  "report github --help")
    [ -e "$HOME/no-comments" ] || echo "--comments-since <TIME>"
    [ ! -e "$HOME/old-muster" ] ;;
  *"report github "*"--once --dry-run --token-file "*)
    for file; do :; done
    cat "$file" >> "$HOME/tried"
    if [ -e "$HOME/refused" ]; then echo "GitHub refused the token (401)" >&2; exit 8; fi
    printf '{\\n  "dry_run": true,\\n  "repository": "someone/project",\\n  "runs": []\\n}\\n' ;;
  *) exit 2 ;;
esac
"""
GH = LOG + """echo "$GH_TOKEN $GH_CONFIG_DIR ${GITHUB_TOKEN-none} ${GH_HOST-none}" >> "$HOME/gh-env"
case "$*" in
  --version) cat "$HOME/gh-version" ;;
  *"/actions/runs?"*) [ ! -e "$HOME/no-actions" ] ;;
  *"/pulls?"*) echo 17 ;;
  "api user --jq .login") echo owner ;;
  *"/collaborators/owner/permission "*) [ ! -e "$HOME/no-metadata" ] ;;
  "event listen "*)
    if [ -e "$HOME/no-streams" ]; then echo "HTTP 422: not enabled" >&2; exit 1; fi
    exit 8 ;;
esac
"""


def script(path, body):
    with open(path, "w") as f:
        f.write("#!/bin/sh\n" + body)
    os.chmod(path, 0o755)


class Base(unittest.TestCase):
    system = "Linux"

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = os.path.join(os.path.realpath(tmp.name), "home")
        self.stubs = os.path.join(os.path.realpath(tmp.name), "stubs")
        for folder in (self.stubs, self.path(".local/bin"), self.path(".config/muster")):
            os.makedirs(folder)
        for name, body in STUBS.items():
            script(os.path.join(self.stubs, name), body)
        script(self.path(".local/bin/muster"), MUSTER)
        script(self.path(".local/bin/gh"), GH)
        self.write("os", self.system)
        self.write("gh-version", "gh version 2.107.0 (2026-12-10)\n")
        self.write(".config/muster/config.toml",
                   'server = "http://100.64.0.1:7070"\nmachine = "pc"\n')

    def path(self, *parts):
        return os.path.join(self.home, *parts)

    def write(self, name, text=""):
        with open(self.path(name), "w") as f:
            f.write(text)

    def read(self, name):
        try:
            with open(self.path(name)) as f:
                return f.read()
        except FileNotFoundError:
            return ""

    @property
    def token(self):
        return self.read(".config/muster/github.token").strip()

    def environment(self):
        return {"HOME": self.home, "PATH": self.stubs + ":/usr/bin:/bin",
                # What the caller's shell may have, and the job hasn't.
                "MUSTER_TASK": "uwb-1", "MUSTER_TOKEN": "claim", "XDG_CONFIG_HOME": "/elsewhere",
                "GITHUB_TOKEN": "another", "GH_HOST": "example.com"}

    def install(self, *args, token=None, installer=INSTALLER, fails=False):
        """Runs the installer, with TOKEN on its standard input; its output and the calls."""
        self.write("calls")
        done = subprocess.run(["/bin/bash", installer, *args], env=self.environment(), text=True,
                              input="" if token is None else token + "\n", capture_output=True,
                              timeout=60)
        said = done.stdout + done.stderr
        self.assertEqual(done.returncode != 0, fails, said)
        calls = self.read("calls").splitlines()
        for secret in (OLD, NEW):
            self.assertNotIn(secret, said)
            self.assertFalse([c for c in calls if secret in c])
        return said, calls

    def stays_with_its_project(self, job, restart):
        """An install for `demo` is still for `demo` after a rerun, which restarts nothing, and after
        a new token, whose trial is `demo`'s too. JOB is the file, RESTART one call that starts it
        again."""
        self.install("--project", "demo", token=OLD)
        installed = self.read(job)
        for args, token, restarts in ((("--dry-run",), None, False), ((), None, False),
                                      (("--new-token",), NEW, True)):
            said, calls = self.install(*args, token=token)
            self.assertEqual(self.read(job), installed, args)
            self.assertIn("the job, for the project demo", said, args)
            self.assertEqual(restart in calls, restarts, args)
            tried = [c for c in calls if "--once --dry-run" in c]
            self.assertEqual(["--project demo " in c for c in tried],
                             [] if args == ("--dry-run",) else [True], args)
        self.assertEqual(self.token, NEW)
        # Only --project moves it, and never an empty one.
        self.install("--project", "", fails=True)
        self.assertEqual(self.read(job), installed)
        self.install("--project", "uwb")
        self.assertEqual(self.read(job), installed.replace("demo", "uwb"))
        # One that somebody rewrote isn't guessed at, and can still be removed.
        self.write(job, "rewritten\n")
        said, calls = self.install(fails=True)
        self.assertIn("name it with --project", said)
        self.assertEqual((self.read(job), self.jobs(calls)), ("rewritten\n", []))
        self.install("--uninstall")
        self.assertEqual(self.read(job), "")

    def relays_comments(self, job, options):
        """Comments are off until an option turns them on, and stay as they are after that. JOB is the
        file, and OPTIONS reads the reporter's options from it, but for the token's."""
        bot = "muster-agent[bot]"
        said, _ = self.install(token=NEW)
        self.assertIn("not relayed", said)
        off = self.read(job)
        self.assertNotIn("--comments-since", options(off))
        self.assertNotIn("__", "".join(options(off)))
        # The time at which they were turned on, in UTC.
        before = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        _, calls = self.install("--comments", "--agent-login", bot, "--agent-login", "ci-helper")
        after = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        on = self.read(job)
        flag, since, *logins = options(on)
        self.assertEqual(flag, "--comments-since")
        self.assertTrue(before <= since <= after, since)
        self.assertEqual(logins, ["--agent-login", bot, "--agent-login", "ci-helper"])
        # It is tried as it is installed, and with the events that it would ask for.
        tried = [c for c in calls if "--once --dry-run" in c]
        self.assertIn(" report github --comments-since %s --agent-login %s " % (since, bot), tried[0])
        self.assertTrue([c for c in calls if "review.submitted.v1" in c])
        # A rerun, a new token and a dry run change neither the time nor the logins. The time is set
        # back first, since a rerun within the same second would write the same one.
        on, since = on.replace(since, "2026-12-01T00:00:00Z"), "2026-12-01T00:00:00Z"
        self.write(job, on)
        for args, token in (((), None), (("--new-token",), OLD), (("--dry-run",), None),
                            (("--comments",), None)):
            self.install(*args, token=token)
            self.assertEqual(self.read(job), on, args)
        self.install("--comments", "--agent-login", bot)
        self.assertEqual(options(self.read(job)), ["--comments-since", since, "--agent-login", bot])
        said, calls = self.install("--no-comments")
        self.assertEqual(self.read(job), off)
        self.assertFalse([c for c in calls if "comments-since" in c or "review.submitted" in c])
        # Nothing that isn't a login gets into a job, and logins alone turn nothing on.
        for args in (("--comments", "--agent-login", "a b"), ("--comments", "--agent-login", "x|y"),
                     ("--comments", "--agent-login", "[bot]"), ("--comments", "--agent-login"),
                     ("--agent-login", bot), ("--no-comments", "--agent-login", bot)):
            self.install(*args, fails=True)
            self.assertEqual(self.read(job), off, args)

    def jobs(self, calls):
        """The calls that change the service manager's jobs."""
        reads = ("launchctl print", "launchctl print-disabled")
        return [c for c in calls if c.startswith(("systemctl", "launchctl"))
                and not c.startswith(reads)]


class LinuxTest(Base):
    def unit(self):
        return self.read(".config/systemd/user/" + UNIT)

    def test_an_install_tries_the_token_keeps_it_and_starts_the_unit(self):
        said, calls = self.install(token=NEW)
        self.assertEqual(self.token, NEW)
        mode = os.stat(self.path(".config/muster/github.token")).st_mode
        self.assertEqual(stat.S_IMODE(mode), 0o600)
        self.assertEqual(self.jobs(calls), [
            "systemctl --user daemon-reload", "systemctl --user enable " + UNIT,
            "systemctl --user restart " + UNIT])
        self.assertIn("muster --project muster report github --token-file "
                      "${CREDENTIALS_DIRECTORY}/github.token\n", self.unit())
        self.assertNotRegex(self.unit(), "ExecStart=.*__")
        # What it tried is what it keeps, and it tried it before it installed anything.
        self.assertEqual(self.read("tried").strip(), NEW)
        self.assertLess(max(i for i, c in enumerate(calls) if c.startswith("gh ")),
                        min(i for i, c in enumerate(calls) if c.startswith("systemctl ")))
        self.assertIn("GitHub gives it event streams", said)
        self.assertIn('reporters = ["pc:ci-reporter"]', said)

    def test_only_gh_gets_the_token_and_the_callers_settings_reach_nobody(self):
        self.install(token=NEW)
        given = self.read("gh-env").splitlines()
        config = self.path(".local/state/muster/report-github/gh")
        self.assertEqual(set(given[1:]), {"%s %s none none" % (NEW, config)})
        env = self.read("muster-env")
        for word in (NEW, "MUSTER_TASK", "MUSTER_TOKEN", "XDG_CONFIG_HOME", "GITHUB_TOKEN"):
            self.assertNotIn(word, env)

    def test_the_reads_check_dont_make_the_reporter_look_alive(self):
        # `muster status` is an ordinary read, so it is made under another name; `report github
        # --dry-run` leaves no trace.
        self.install(token=NEW)
        env = self.read("muster-env").split("PATH=")
        self.assertEqual(self.read("muster-env").count("MUSTER_AGENT=ci-reporter"), 1, env)

    def test_a_second_run_changes_nothing_and_asks_nothing(self):
        self.install(token=NEW)
        said, calls = self.install()
        self.assertEqual(self.jobs(calls), [
            "systemctl --user enable " + UNIT, "systemctl --user start " + UNIT])
        self.assertIn("kept", said)
        self.assertEqual(self.token, NEW)

    def test_another_project_changes_the_unit_and_restarts_it(self):
        self.install(token=NEW)
        _, calls = self.install("--project", "uwb")
        self.assertIn("systemctl --user restart " + UNIT, calls)
        self.assertIn("--project uwb report github", self.unit())
        self.install("--project", "u|wb", fails=True)

    def test_a_rerun_and_a_new_token_keep_the_installed_project(self):
        self.stays_with_its_project(".config/systemd/user/" + UNIT,
                                    "systemctl --user restart " + UNIT)

    def test_a_refused_token_is_not_kept_and_nothing_is_installed(self):
        for refusal in ("refused", "no-actions"):
            self.write(refusal)
            _, calls = self.install(token=NEW, fails=True)
            os.remove(self.path(refusal))
            self.assertEqual(os.listdir(self.path(".config/muster")), ["config.toml"], refusal)
            self.assertEqual(self.jobs(calls), [])
            self.assertEqual(self.unit(), "")

    def test_a_new_token_replaces_the_old_one_only_if_github_takes_it(self):
        self.install(token=OLD)
        self.write("refused")
        self.install("--new-token", token=NEW, fails=True)
        self.assertEqual(self.token, OLD)
        os.remove(self.path("refused"))
        _, calls = self.install("--new-token", token=NEW)
        self.assertEqual(self.token, NEW)
        # systemd copies the credential when the unit starts.
        self.assertIn("systemctl --user restart " + UNIT, calls)

    def test_what_isnt_a_fine_grained_token_is_never_tried(self):
        for given in ("ghp_classic0123456789", "github_pat_a b", "github_pat_$(x)", ""):
            _, calls = self.install(token=given, fails=True)
            self.assertEqual(self.token, "", given)
            self.assertEqual(self.read("tried"), "", given)
            self.assertEqual(self.jobs(calls), [])

    # The installer at a terminal of its own, whose settings are printed before and after it. The
    # shell around it outlives a Ctrl-C, which reaches both.
    TERMINAL = """trap : INT
echo "before: $(stty -g)"
/bin/bash "$0" "$@" && code=0 || code=$?
printf '\\nafter: %s\\n' "$(stty -g)"
echo "code: $code"
"""

    # Sourced by the installer's bash (BASH_ENV): it stays at the prompt for a second, so that what
    # is typed there at once always comes before its next command. It waits in a builtin, on a pipe
    # that never says anything, and must not start a program: bash drops a Ctrl-C that reaches it
    # while it waits for a child that doesn't die of it, as one caught between fork and exec can,
    # and then reads for good. The pipe is on fd 9, not on stdin: a Ctrl-C in a builtin runs the
    # installer's EXIT trap with that command's redirections, and its `stty` needs the terminal.
    # (Bash 3.2 takes only whole seconds.)
    SLOW_PROMPT = """printf() {
  builtin printf "$@"
  case "$1" in *"Paste it here"*) read -r -t 1 -u 9 9<>"$HOME/never" || : ;; esac
}
"""

    def at_a_terminal(self, typed, pause=0, answers=None):
        """Types TYPED when the installer asks for the token, PAUSE seconds later; what the terminal
        showed, and the installer's exit code. ANSWERS are what is typed at the questions before
        that, each after a part of its prompt; without them the installer is told not to ask."""
        args = [] if answers else ["--no-comments"]
        asked = [(prompt, answer, 0) for prompt, answer in answers or ()]
        asked.append((b"Paste it here", typed, pause))
        self.write("slow-prompt", self.SLOW_PROMPT)
        if not os.path.exists(self.path("never")):
            os.mkfifo(self.path("never"))
        env = {**self.environment(), "BASH_ENV": self.path("slow-prompt")}
        pid, ours = pty.fork()
        if pid == 0:
            # A caller that ignores Ctrl-C, as CI's may, would pass that on.
            signal.signal(signal.SIGINT, signal.SIG_DFL)
            os.execve("/bin/sh", ["/bin/sh", "-c", self.TERMINAL, INSTALLER, *args], env)
        shown, since = b"", 0
        try:
            while True:
                if not select.select([ours], [], [], 30)[0]:
                    os.kill(pid, signal.SIGKILL)
                    self.fail("nothing for 30 s after %r: %r" % (typed, shown))
                try:
                    more = os.read(ours, 4096)
                except OSError:  # Linux says so at the end.
                    break
                if not more:
                    break
                shown += more
                while asked and asked[0][0] in shown[since:]:
                    prompt, answer, pause = asked.pop(0)
                    since = shown.index(prompt, since) + len(prompt)
                    time.sleep(pause)
                    os.write(ours, answer)
        finally:
            os.close(ours)
            os.waitpid(pid, 0)
        said = dict(l.split(": ", 1) for l in shown.decode().splitlines()
                    if l.startswith(("before: ", "after: ", "code: ")))
        self.assertEqual(said["after"], said["before"], shown)
        return shown, int(said["code"])

    def test_a_token_that_is_pasted_isnt_shown(self):
        shown, code = self.at_a_terminal(NEW.encode() + b"\n")
        self.assertEqual((code, self.token), (0, NEW), shown)
        self.assertNotIn(NEW.encode(), shown)

    def test_the_terminal_shows_what_is_typed_again_when_no_token_is_taken(self):
        # Ctrl-C at the prompt and in the read after it, which starts after SLOW_PROMPT's second,
        # and Ctrl-D.
        for typed, pause in ((b"ghp_classic0123456789\n", 0), (b"\x03", 0), (b"\x03", 1.5),
                             (b"\x04", 0)):
            shown, code = self.at_a_terminal(typed, pause)
            self.assertIn(b"Paste it here", shown)
            self.assertNotEqual(code, 0, shown)
            self.assertNotIn(b"ghp_classic", shown)
            self.assertEqual((self.token, self.read("tried"), self.unit()), ("", "", ""), typed)

    def test_a_terminal_is_asked_about_comments_and_whom_agents_post_as(self):
        relay, login = b"Relay them?", b"agents post from, such as"
        answers = [(relay, b"y\n"), (login, b"no login\n"), (login, b"muster-agent[bot]\n"),
                   (login, b"\n")]
        shown, code = self.at_a_terminal(NEW.encode() + b"\n", answers=answers)
        self.assertEqual((code, self.token), (0, NEW), shown)
        self.assertIn(b"that isn't a login", shown)
        self.assertRegex(self.unit(), r"report github --comments-since \S+Z --agent-login "
                                      r"muster-agent\[bot\] --token-file")
        # Nothing but a yes turns them on.
        self.install("--uninstall")
        shown, code = self.at_a_terminal(NEW.encode() + b"\n", answers=[(relay, b"\n")])
        self.assertEqual(code, 0, shown)
        self.assertNotIn("--comments-since", self.unit())

    def test_comments_are_relayed_only_if_an_option_says_so_and_then_stay_so(self):
        def options(unit):
            line, = [l for l in unit.splitlines() if l.startswith("ExecStart=")]
            return line.split(" report github")[1].split(" --token-file")[0].split()
        self.relays_comments(".config/systemd/user/" + UNIT, options)

    def test_comments_need_a_muster_that_knows_them_and_a_token_that_may_ask(self):
        for missing in ("no-comments", "no-metadata"):
            self.write(missing)
            _, calls = self.install("--comments", token=NEW, fails=True)
            self.assertEqual((self.unit(), self.jobs(calls)), ("", []), missing)
            self.install(token=NEW)
            self.install("--uninstall")
            os.remove(self.path(missing))

    def test_a_dry_run_changes_nothing_and_asks_nothing(self):
        before = self.tree()
        said, calls = self.install("--dry-run")
        self.assertEqual(self.jobs(calls), [])
        self.assertIn("[dry run] systemctl --user restart " + UNIT, said)
        self.install(token=NEW)
        installed = self.tree()
        self.install("--uninstall", "--dry-run")
        self.assertEqual(self.tree(), installed)
        self.install("--uninstall")
        self.assertEqual(self.tree(), before)

    def tree(self):
        """Every file under the home but the stand-ins' own."""
        ours = (".config", ".local", "Library")
        return sorted(os.path.join(folder, name) for top in ours
                      for folder, _, names in os.walk(self.path(top)) for name in names)

    def test_an_uninstall_stops_the_unit_and_removes_it_and_the_token(self):
        self.install(token=NEW)
        said, calls = self.install("--uninstall")
        self.assertEqual(self.jobs(calls), [
            "systemctl --user disable --now " + UNIT, "systemctl --user daemon-reload"])
        self.assertEqual((self.unit(), self.token), ("", ""))
        self.assertFalse(os.path.exists(self.path(".local/state/muster/report-github")))
        self.assertTrue(os.path.exists(self.path(".config/muster/config.toml")))
        self.assertIn("revoke the token on GitHub", said)
        self.assertEqual(self.jobs(self.install("--uninstall")[1]), [])

    def test_without_event_streams_it_is_installed_all_the_same(self):
        self.write("no-streams")
        said, _ = self.install(token=NEW)
        self.assertIn("HTTP 422: not enabled", said)
        self.assertNotEqual(self.unit(), "")
        # An older `gh` has none, and isn't asked.
        for version, streams in (("2.104.9", False), ("2.105.0", True), ("3.0.0", True),
                                 ("1.200.0", False)):
            self.write("gh-version", "gh version %s (2026-01-01)\n" % version)
            _, calls = self.install()
            self.assertEqual(any("event listen" in c for c in calls), streams, version)

    def test_an_unnamed_machine_is_left_to_the_user_to_fill_in(self):
        os.remove(self.path(".config/muster/config.toml"))
        said, _ = self.install(token=NEW)
        self.assertIn('reporters = ["<machine>:ci-reporter"]', said)

    def test_what_is_missing_is_said_before_anything_is_asked(self):
        for name in ("no-server", "old-muster"):
            self.write(name)
            self.install(token=NEW, fails=True)
            os.remove(self.path(name))
        self.assertEqual(self.read("tried"), "")

    def test_the_installers_take_it_as_an_option(self):
        for name in ("install-pc.sh", "install-local-mac.sh"):
            installer = os.path.join(REPO, "deploy", name)
            said, _ = self.install("--reporter", "--dry-run", "--project", "uwb",
                                   installer=installer)
            self.assertIn("the job, for the project uwb", said, name)

    def test_gh_is_looked_for_where_the_job_looks(self):
        with open(INSTALLER) as f:
            paths = [l.split("=", 1)[1].strip().strip('"').replace("$HOME", "~")
                     for l in f if l.strip().startswith("JOB_PATH=")]
        with open(os.path.join(REPO, "deploy/launchd/muster-report-github.plist"), "rb") as f:
            agent = plistlib.load(f)["EnvironmentVariables"]["PATH"].replace("__HOME__", "~")
        with open(os.path.join(REPO, "deploy/systemd", UNIT)) as f:
            unit = [l.split("PATH=", 1)[1].strip().replace("%h", "~")
                    for l in f if l.startswith("Environment=PATH=")]
        self.assertEqual(paths, [agent] + unit)


class MacTest(Base):
    system = "Darwin"
    PLIST = "Library/LaunchAgents/%s.plist" % LABEL

    def test_an_install_loads_the_agent_once(self):
        domain = "gui/%d" % os.getuid()
        _, calls = self.install(token=NEW)
        load = "launchctl bootstrap %s %s" % (domain, self.path(self.PLIST))
        self.assertEqual(self.jobs(calls), [load])
        with open(self.path(self.PLIST), "rb") as f:
            agent = plistlib.load(f)
        self.assertEqual(agent["Label"], LABEL)
        self.assertEqual(agent["ProgramArguments"], [
            self.path(".local/bin/muster"), "--project", "muster", "report", "github",
            "--token-file", self.path(".config/muster/github.token")])
        self.assertEqual(agent["EnvironmentVariables"]["MUSTER_AGENT"], "ci-reporter")
        self.assertIs(agent["KeepAlive"], True)
        # No placeholder is left unfilled. A `__` alone is no sign of one: the temporary HOME's
        # random name can hold it.
        self.assertNotRegex(json.dumps(agent), r"__[A-Z][A-Z0-9_]*__")

        self.assertEqual(self.jobs(self.install()[1]), [])
        # It reads the token when it starts.
        unload = "launchctl bootout %s/%s" % (domain, LABEL)
        self.assertEqual(self.jobs(self.install("--new-token", token=OLD)[1]), [unload, load])

        self.assertEqual(self.jobs(self.install("--uninstall")[1]), [unload])
        self.assertFalse(os.path.exists(self.path(self.PLIST)))
        self.assertEqual(self.token, "")

    def test_a_rerun_and_a_new_token_keep_the_installed_project(self):
        self.stays_with_its_project(
            self.PLIST, "launchctl bootstrap gui/%d %s" % (os.getuid(), self.path(self.PLIST)))

    def test_comments_are_relayed_only_if_an_option_says_so_and_then_stay_so(self):
        self.relays_comments(self.PLIST, lambda plist: plistlib.loads(
            plist.encode())["ProgramArguments"][5:-2])

    def test_a_second_instance_keeps_its_own_project(self):
        self.install("--project", "uwb", token=OLD)
        second = {**self.environment(), "MUSTER_LABEL_PREFIX": "scratch.muster"}
        self.environment = lambda: second
        self.install("--project", "demo")
        self.assertIn("the job, for the project demo", self.install()[0])


class ProcedureTest(unittest.TestCase):
    def test_the_checks_of_the_pr_procedure_are_jobs_of_the_pull_request_workflows(self):
        import tomllib
        with open(os.path.join(REPO, "procedures/pr.toml"), "rb") as f:
            steps = {s["name"]: s for s in tomllib.load(f)["step"]}
        jobs = set()
        for name in ("ci.yml", "macos.yml"):
            with open(os.path.join(REPO, ".github/workflows", name)) as f:
                text = f.read().split("\njobs:\n", 1)[1]
            jobs |= {l.strip()[:-1] for l in text.splitlines()
                     if l.startswith("  ") and l[2:3].isalnum() and l.endswith(":")}
        self.assertEqual(set(steps["ci"]["checks"]) - jobs, set())


@unittest.skipUnless(sys.platform == "linux" and shutil.which("systemd-analyze"),
                     "needs systemd")
class VerifyTest(Base):
    def test_systemd_finds_nothing_wrong_with_the_unit(self):
        self.install(token=NEW)
        done = subprocess.run(
            ["systemd-analyze", "--user", "--man=no", "--recursive-errors=no", "verify",
             self.path(".config/systemd/user", UNIT)],
            env={"HOME": self.home, "PATH": os.environ["PATH"], "XDG_RUNTIME_DIR": self.home},
            capture_output=True, text=True, timeout=60)
        self.assertEqual((done.returncode, done.stdout + done.stderr), (0, ""))


@unittest.skipUnless(os.environ.get("MUSTER_REQUIRE_SYSTEMD_USER") == "1",
                     "installs a unit for this user: CI's `scripts` job only")
class RealUnitTest(unittest.TestCase):
    """The unit under a real systemd, in the home of CI's own user."""

    JOB = """case "$*" in
  *--help*) echo "--comments-since"; exit 0 ;;
  *--once*) mkdir -p "$HOME/.local/state/muster/report-github/gh"
    echo '{"repository": "someone/project"}'; exit 0 ;;
  *--token-file*) ;;
  *) exit 0 ;;
esac
for file; do :; done
state="$HOME/.local/state/muster/report-github"
{
  echo "args: $*"
  echo "token: $(cat "$file")"
  echo "agent: $MUSTER_AGENT"
  if touch "$HOME/written" 2>/dev/null; then echo "home: writable"; else echo "home: read-only"; fi
  echo "gh: $(command -v gh)"
} > "$state/seen.new"
mv "$state/seen.new" "$state/seen"
exec sleep 600
"""

    def test_the_job_gets_its_token_and_its_state_and_nothing_else_to_write(self):
        home = os.path.expanduser("~")
        folder = os.path.join(home, ".local/bin")
        os.makedirs(folder, exist_ok=True)
        for name in ("muster", "gh"):
            self.assertFalse(os.path.exists(os.path.join(folder, name)))
            self.addCleanup(os.remove, os.path.join(folder, name))
        script(os.path.join(folder, "muster"), self.JOB)
        script(os.path.join(folder, "gh"), """case "$*" in
  --version) echo "gh version 2.0.0" ;;
  "api user"*) echo owner ;;
esac
""")
        os.makedirs(os.path.join(home, ".config/muster"), exist_ok=True)

        def run(*args, **kw):
            return subprocess.run(args, text=True, capture_output=True, timeout=120, **kw)

        def journal():
            return run("systemctl", "--user", "status", "--no-pager", UNIT).stdout

        installed = run("/bin/bash", INSTALLER, "--comments", "--agent-login", "muster-agent[bot]",
                        input=NEW + "\n")
        self.addCleanup(run, "/bin/bash", INSTALLER, "--uninstall")
        self.assertEqual(installed.returncode, 0, installed.stdout + installed.stderr)
        seen = os.path.join(home, ".local/state/muster/report-github/seen")
        deadline = time.time() + 60
        while not os.path.exists(seen):
            self.assertLess(time.time(), deadline, journal())
            time.sleep(0.2)
        with open(seen) as f:
            said = dict(l.rstrip("\n").split(": ", 1) for l in f)
        self.assertRegex(said.pop("args"),
                         r"^--project muster report github --comments-since \S+Z --agent-login "
                         r"muster-agent\[bot\] --token-file /run/.*/github\.token$")
        self.assertEqual(said, {"token": NEW, "agent": "ci-reporter", "home": "read-only",
                                "gh": os.path.join(folder, "gh")})
        limit = run("systemctl", "--user", "show", "-p", "MemoryMax", "--value", UNIT).stdout
        self.assertEqual(int(limit), 192 * 1024 * 1024)
        gone = run("/bin/bash", INSTALLER, "--uninstall")
        self.assertEqual(gone.returncode, 0, gone.stdout + gone.stderr)
        self.assertEqual(run("systemctl", "--user", "is-active", UNIT).stdout.strip(), "inactive")
        self.assertFalse(os.path.exists(seen))


if __name__ == "__main__":
    unittest.main()
