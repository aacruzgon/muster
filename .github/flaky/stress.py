"""TEMPORARY, not for the merge (muster-833). stress.py TOOLS_DIR MODE N: repeats the terminal tests
of test_install_reporter.py beside one busy process per CPU.

MODE old: the wrapper that ran `sleep 0.3`, per case. MODE late: the same, Ctrl-C sent 0.1 s after
the prompt, when sleep surely runs. MODE real: the two tests as they are now."""

import os
import select
import subprocess
import sys
import time
import unittest

sys.path.insert(0, sys.argv[1])
import test_install_reporter as t  # noqa: E402

real = select.select
t.select.select = lambda r, w, x, _: real(r, w, x, 8)  # a hang shows after 8 s, not 30
MODE, N = sys.argv[2], int(sys.argv[3])
OLD = """printf() {
  builtin printf "$@"
  case "$1" in *"Paste it here"*) sleep 0.3 ;; esac
}
"""


def per_case(cases):
    for typed, pause in cases:
        failed, first, began = 0, None, time.time()
        for _ in range(N):
            case = t.LinuxTest("test_a_dry_run_changes_nothing_and_asks_nothing")
            case.setUp()
            try:
                shown, code = case.at_a_terminal(typed, pause)
                case.assertNotEqual(code, 0, shown)
            except AssertionError as error:
                failed, first = failed + 1, first or str(error)[-200:]
            finally:
                case.doCleanups()
        print("%s %r pause %s: %d of %d failed, %.0f s%s" % (
            MODE, typed, pause, failed, N, time.time() - began,
            "\n  " + first if first else ""), flush=True)
    return 0


def whole():
    names = ("test_the_terminal_shows_what_is_typed_again_when_no_token_is_taken",
             "test_a_token_that_is_pasted_isnt_shown")
    failed = dict.fromkeys(names, 0)
    began = time.time()
    for i in range(N):
        for name in names:
            result = unittest.TestResult()
            t.LinuxTest(name).run(result)
            if not result.wasSuccessful():
                failed[name] += 1
                print((result.failures + result.errors)[0][1][-600:], flush=True)
        if (i + 1) % 25 == 0:
            print("%d of %d, %.0f s, failed: %s" % (i + 1, N, time.time() - began, failed),
                  flush=True)
    return sum(failed.values())


spin = "import time\nt = time.time() + 3000\nwhile time.time() < t: pass"
busy = [subprocess.Popen([sys.executable, "-I", "-c", spin]) for _ in range(os.cpu_count())]
try:
    print("load: %d busy processes" % len(busy), flush=True)
    if MODE == "real":
        sys.exit(1 if whole() else 0)
    if MODE == "old":
        t.LinuxTest.SLOW_PROMPT = OLD
        per_case(((b"ghp_classic0123456789\n", 0), (b"\x03", 0), (b"\x03", 0.6), (b"\x04", 0)))
    else:
        t.LinuxTest.SLOW_PROMPT = OLD
        per_case(((b"\x03", 0.1),))
finally:
    for one in busy:
        one.kill()
        one.wait()
