"""Tests of the restart records of deploy/install-local-mac.sh (docs/quickstart-macos.md,
"Upgrade"): before it replaces what the SurrealDB or the backup agent runs, the script records that
the agent has to be restarted, so that after a run that stopped in between, the next run restarts
it, once.

The script runs for real, on Linux and on macOS, but HOME is a temporary folder, and what would
reach outside it (`uname`, `launchctl`, `plutil`, `mktemp`, `nc`, `curl`, `shasum`, `tar`,
SurrealDB and the binaries it installs) is a stand-in, as is `install`, which can stop a run.
Nothing asks this machine's launchd or a server, and each test checks that no rendered plist or
unpacked SurrealDB of its own is left in this machine's temporary folder.

Run: python3 -I -B -m unittest discover -s tools -p 'test_install_local_mac.py'
"""

import glob
import os
import shutil
import subprocess
import tempfile
import unittest

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
INSTALLER = os.path.join(REPO, "deploy", "install-local-mac.sh")
PREFIX = "test.muster"

# $HOME/stop says where the next run stops: the name of a file, once installed, `migrate`, or
# `bootstrap LABEL`.
LOG = 'printf \'%s\\n\' "$(basename "$0") $*" >> "$HOME/calls"\n'
STUBS = {
    "uname": 'case "$1" in -s) echo Darwin ;; -m) echo arm64 ;; esac\n',
    "launchctl": LOG + """case "$1" in
  print) [ -e "$HOME/jobs/${2##*/}" ] ;;
  bootstrap)
    name=$(basename "$3" .plist)
    [ "$(cat "$HOME/stop" 2>/dev/null)" != "bootstrap $name" ] || exit 5
    touch "$HOME/jobs/$name" ;;
  bootout) rm "$HOME/jobs/${2##*/}" ;;
esac
""",
    "plutil": "",
    # macOS's own ignores TMPDIR, and a stopped run leaves its files behind.
    "mktemp": '/usr/bin/mktemp "$@" "$HOME/tmp.XXXXXX"\n',
    "nc": "exit 1\n",  # nothing listens on the ports
    "curl": 'while [ $# -gt 1 ]; do if [ "$1" = -o ]; then : >"$2"; fi; shift; done\n',
    "shasum": "cat >/dev/null\n",
    "tar": 'cp "$HOME/release-surreal" "$4/surreal"\n',
    "install": """/usr/bin/install "$@" || exit
for to; do :; done
[ "$(cat "$HOME/stop" 2>/dev/null)" != "$(basename "$to")" ]
""",
}
BINARIES = {
    "muster": LOG,
    "muster-ui": LOG,
    "musterd": LOG + """case "$*" in
  *"admin migrate") [ "$(cat "$HOME/stop" 2>/dev/null)" != migrate ] ;;
  *"admin token rotate "*) echo a-token ;;
esac
""",
}


def system_temp():
    """Where `mktemp` puts its files unless told otherwise; macOS's ignores TMPDIR."""
    if os.uname().sysname == "Darwin":
        return subprocess.check_output(["/usr/bin/getconf", "DARWIN_USER_TEMP_DIR"],
                                       text=True).strip()
    return "/tmp"


def script(path, body):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write("#!/bin/sh\n" + body)
    os.chmod(path, 0o755)


class RestartRecords(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = os.path.realpath(tmp.name)
        self.home = os.path.join(root, "home")
        self.stubs = os.path.join(root, "stubs")
        self.built = os.path.join(root, "built")
        for name, body in STUBS.items():
            script(os.path.join(self.stubs, name), body)
        for name, body in BINARIES.items():
            script(os.path.join(self.built, name), body)
        # It names HOME, so that a copy left outside can be told to be this test's.
        script(self.path("release-surreal"), '# %s\necho "4.0.1 for macos"\n' % self.home)
        script(self.path(".local/opt/muster/surreal-4.0.1"), 'echo "4.0.1 for macos"\n')
        os.makedirs(self.path("jobs"))
        # The first backup's manifest, which the script would otherwise wait for.
        self.write(".local/share/muster/exports/muster-20270101T000000Z.manifest.json", "{}")
        self.environment = {"HOME": self.home, "PATH": self.stubs + ":/usr/bin:/bin",
                            "TMPDIR": self.home, "MUSTER_LABEL_PREFIX": PREFIX}
        # Never this machine's launchd, nor anything else that reaches outside HOME. Named here, not
        # read from STUBS, so that taking a stand-in out fails before the script runs.
        for name in ("uname", "launchctl", "plutil", "mktemp", "nc", "curl", "shasum", "tar",
                     "install"):
            self.assertEqual(shutil.which(name, path=self.environment["PATH"]),
                             os.path.join(self.stubs, name))
        self.addCleanup(self.assert_nothing_left_outside)
        self.first = self.install()

    def path(self, name):
        return os.path.join(self.home, name)

    def write(self, name, text):
        os.makedirs(os.path.dirname(self.path(name)), exist_ok=True)
        with open(self.path(name), "w") as f:
            f.write(text)

    def read(self, name):
        with open(self.path(name)) as f:
            return f.read()

    def assert_nothing_left_outside(self):
        """No rendered plist or unpacked SurrealDB of this test's is left in the system's temporary
        folder: both name HOME, in a `tmp.*` file or in the `surreal` of a `tmp.*` folder."""
        left = []
        for entry in glob.glob(os.path.join(system_temp(), "tmp.*")):
            item = os.path.join(entry, "surreal") if os.path.isdir(entry) else entry
            try:
                if os.path.isfile(item):
                    with open(item, "rb") as f:
                        if os.fsencode(self.home) in f.read(1 << 16):
                            left.append(entry)
            except OSError:
                pass  # gone meanwhile, or another user's
        self.assertEqual(left, [], "left outside the test's folder")

    def install(self, *args, fails=False):
        """Runs the installer; the calls it made."""
        self.write("calls", "")
        done = subprocess.run(["/bin/bash", INSTALLER, "--bin-dir", self.built, *args],
                              env=self.environment, text=True, capture_output=True,
                              stdin=subprocess.DEVNULL, timeout=60)
        self.assertEqual(done.returncode != 0, fails, done.stdout + done.stderr)
        return self.read("calls").splitlines()

    def changes(self, calls, kind):
        """What the calls did to the agent KIND's job."""
        label = "%s.%s" % (PREFIX, kind)
        return [words[1] for words in map(str.split, calls)
                if words[0] == "launchctl" and words[1] not in ("print", "print-disabled")
                and os.path.basename(words[-1]) in (label, label + ".plist")]

    def records(self):
        return sorted(name for name in os.listdir(self.path(".local/libexec/muster"))
                      if name.endswith("-restart-pending"))

    def stopped_run_then_two_more(self, kind, name, stop, old="old\n"):
        """NAME holds OLD, and the run that replaces it stops at STOP. The next run restarts the
        agent KIND and removes the record, and the one after leaves it alone."""
        record = ".%s-restart-pending" % kind
        self.write(name, old)
        self.write("stop", stop)
        calls = self.install(fails=True)
        self.assertNotEqual(self.read(name), old)
        self.assertEqual(self.changes(calls, kind), [])
        self.assertEqual(self.records(), [record])
        self.write("stop", "")
        calls = self.install("--dry-run")
        self.assertEqual((self.changes(calls, kind), self.records()), ([], [record]))
        calls = self.install()
        self.assertEqual((self.changes(calls, kind), self.records()), (["bootout", "bootstrap"], []))
        calls = self.install()
        self.assertEqual((self.changes(calls, kind), self.records()), ([], []))

    def test_a_first_install_loads_the_agents_and_leaves_no_record(self):
        for kind in ("surreal", "musterd", "backup"):
            self.assertEqual(self.changes(self.first, kind), ["bootstrap"], kind)
        self.assertEqual(self.records(), [])

    def test_surrealdb_is_restarted_after_a_run_that_stopped_after_replacing_what_it_runs(self):
        for name in (".local/libexec/muster/launchd-run",
                     ".local/libexec/muster/muster-surreal-start",
                     "Library/LaunchAgents/%s.surreal.plist" % PREFIX):
            with self.subTest(name):
                self.stopped_run_then_two_more("surreal", name, os.path.basename(name))
        with self.subTest("SurrealDB itself"):
            self.stopped_run_then_two_more("surreal", ".local/opt/muster/surreal-4.0.1",
                                           "surreal-4.0.1", '#!/bin/sh\necho "3.0.0 for macos"\n')

    def test_the_backup_agent_is_reloaded_after_a_run_that_stopped_before_reloading_it(self):
        plist = "Library/LaunchAgents/%s.backup.plist" % PREFIX
        for where, stop in (("right after its plist", os.path.basename(plist)),
                            ("at the migration, in step 5", "migrate")):
            with self.subTest(where):
                self.stopped_run_then_two_more("backup", plist, stop)

    def test_a_record_stays_until_the_agent_is_loaded_again(self):
        for kind in ("surreal", "backup"):
            with self.subTest(kind):
                label = "%s.%s" % (PREFIX, kind)
                self.write("Library/LaunchAgents/%s.plist" % label, "old\n")
                self.write("stop", "bootstrap " + label)
                calls = self.install(fails=True)
                self.assertEqual((self.changes(calls, kind), self.records()),
                                 (["bootout", "bootstrap"], [".%s-restart-pending" % kind]))
                self.write("stop", "")
                calls = self.install()
                self.assertEqual((self.changes(calls, kind), self.records()), (["bootstrap"], []))


if __name__ == "__main__":
    unittest.main()
