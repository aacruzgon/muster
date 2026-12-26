"""Tests of the worker guard's reading of a shell command line: both the rule against kills by
name or pattern and the merge rule see through the same wrappers, and neither takes text a command
only mentions for a command it runs. Nothing is run; Rex is never called.

Run: python3 -I -B -m unittest discover -s tools -p 'test_rex_agent_guard.py'
"""

import json
import os
import subprocess
import sys
import unittest

import test_rex_agent_codex_launch as launch

# {} is where a command goes: every way one command runs another that the guard sees through.
WRAPPED = (
    "{}", "cd /tmp && {}", "true; {}", "true || {}", "echo x | {}", "sleep 1 & {}", "({})",
    "sh -c '{}'", 'bash -lc "{}"', "zsh -c 'cd /tmp && {}'", "bash -cl '{}'", "bash -c -- '{}'",
    "bash -euo pipefail -c '{}'", "/bin/sh -c '{}'", "bash -c $'{}'", "sh -c \"sh -c '{}'\"",
    "eval '{}'", "trap '{}' EXIT", "alias k='{}'",
    "timeout 5 {}", "timeout -s KILL 5s {}", "timeout --signal=KILL 5 {}", 'timeout "$T" {}',
    "env {}", "env A=1 {}", "env -i PATH=$PATH:/x {}", "env -u HOME {}", "env -S '{}'",
    "env --split-string='{}'", "env --split-string '{}'", "A=$B {}", "A=$(date) {}",
    "nice {}", "nice -n 19 {}", "ionice -c 3 {}", "nohup {} &", "setsid {}", "sudo {}",
    "sudo -u root {}", "command {}", "builtin {}", "exec {}", "exec -a x {}", "time {}",
    "stdbuf -oL {}", "stdbuf -o L {}", "flock /tmp/l {}", "flock /tmp/l -c '{}'",
    "watch -n 5 '{}'", "caffeinate -t 5 {}", "uv run {}", "uv run --with x {}",
    "xargs {}", "xargs -0 -n1 {}", "echo 1 | xargs -I {{}} {}", "echo 1 | xargs -rI {{}} {}",
    "xargs sh -c '{}'", "find . -name x -exec {} \\;",
    "if true; then {}; fi", "for i in 1; do {}; done", "while {}; do :; done", "! {}",
    "{{ {}; }}", "f() {{ {}; }}; f", "function f {{ {}; }}; f", "case $x in a) {};; esac",
    'echo "$({})"', 'echo "`{}`"', "A=$({})", "echo `{}`", "cat <({})", "x=(a $({}) b)",
    "cat <<EOF\n$({})\nEOF",
    "bash <<'EOF'\n{}\nEOF", "cat <<EOF | sh -s\n{}\nEOF", "bash <<-EOF\n\t{}\n\tEOF",
    "bash <<< '{}'", "ssh pc '{}'", 'ssh -i key pc "cd /r; {}"', "ssh pc <<'EOF'\n{}\nEOF",
    "rex run --focus=false -- {}",
    "cargo test # it's done\n{}", "echo a#b; {}", ">log {}", "2>/dev/null {}", "{} 2>&1 | tail",
    "git status && \\\n{}", "echo $((1<<2))\n{}", "cat <<EOF\ntext\nEOF\n{}",
    "cat <<EOF && {}\ntext\nEOF", 'git commit -m "$(cat <<\'EOF\'\n)"\nEOF\n)"; {}',
)

KILLS = {
    "pkill/killall": ("pkill x", "killall node", "/usr/bin/pkill x"),
    "xargs kill": ("pgrep x | xargs kill", "pgrep x | xargs -r kill -9",
                   "cat pids | xargs -n1 /bin/kill", "pgrep x | xargs sh -c 'kill \"$@\"'",
                   "pgrep x | parallel kill", "find /tmp -name x -exec kill {} +"),
    "kill $(pgrep ...)": ("kill $(pgrep x)", "kill -9 `pidof x`", 'kill "$(lsof -t -i :80)"',
                          "kill $(ps aux | grep x | awk '{print $2}')",
                          "kill $(sudo lsof -t x)", "kill $(echo $(pgrep x))"),
    "kill -1 / kill 0": ("kill -1", "kill 0", "kill -9 -1", "kill -- -1",
                         "kill -TERM 0 2>/dev/null", "trap 'kill 0' EXIT"),
}

ORDINARY = (
    "git status --short", "git log --oneline -5 | head", "git push origin HEAD:agent/x",
    "cargo test -p muster 2>&1 | tail -30", "timeout 600 cargo test", "env A=1 cargo build",
    "~/.local/bin/debian-cargo-lock cargo clippy --all-targets -- -D warnings",
    "gh pr view 17 --json body", "gh pr list --state open", "gh pr checks 17",
    "grep pkill tools/rex-agent/rex-agent", "grep -n 'pkill\\|killall' AGENTS.md",
    "rg -n 'pkill|killall' docs", 'rg -n "x; pkill|(killall)" docs', "grep -E '(pkill)' f",
    "git commit -m 'fix: the guard refuses pkill'",
    'git commit -S -m "docs: never pkill; never killall"',
    "git commit -m 'fix: x\n\npkill and killall are refused'",
    "git commit -F - <<'EOF'\npkill x\nEOF",
    "git commit -m \"$(cat <<'EOF'\nfix: x\n\npkill (and `killall`) it's\nEOF\n)\"",
    "cat > notes.md <<'EOF'\npkill x\n$(pkill x)\nEOF",
    "cat <<EOF > notes.md\npkill x\nEOF",
    'gh pr create --draft --title "no pkill" --body "never pkill (or killall)"',
    "muster note p-1 --body 'ran sh -c \"pkill x\"'", "git log --grep='sh -c \"pkill\"'",
    "echo pkill", 'echo "(pkill x)"', "echo a # pkill x", "# pkill x\nls",
    "command -v pkill", "which pkill killall", "type killall", "man pkill",
    "names=(pkill killall)", "for p in pkill killall; do echo $p; done",
    "sh -c 'echo pkill'", "bash -c 'grep pkill f'", "bash run.sh pkill", "bash run.sh -c pkill",
    "find . -name pkill", "find . -exec grep -l pkill {} +", "ssh pc 'grep pkill f'",
    "kill 12345", "kill -9 $!", 'kill "$(cat /tmp/x.pid)"', 'kill -TERM "$pid"', "kill -0 $pid",
    "kill -1 1234", "kill %1", "sleep 5 & kill $!", "ps -p 123 -o command=", "pgrep -af x",
    "pgrep x | xargs -r ps -o pid=", "lsof -t -i :80 | xargs ls", "echo $((1<<2))",
    "cat <<EOF > f\n$(pgrep x)\nEOF\nkill 123",
    'echo "it\'s"; ls', "echo 'unterminated",
)

MERGES = {
    "gh pr merge": ("gh pr merge 1",),
    "git push to main": ("git push origin HEAD:main", 'git push origin "$(git rev-parse HEAD)":main'),
    "merge-pr": ("tools/merge-pr muster-9",),
}

NOT_MERGES = (
    "cargo test # gh pr merge 1", "# gh pr merge 1\ncargo test", "git commit -m 'gh pr merge 1'",
    'git commit -m "no git push origin main"',
    "gh pr create --body \"$(cat <<'EOF'\nNever run `gh pr merge` (it's refused).\nEOF\n)\"",
    "cat > notes.md <<'EOF'\n$(gh pr merge 1)\nEOF", "rg -n 'gh pr merge' docs",
    "echo x#y; gh pr view 1", "git push origin HEAD:agent/x >main", "gh pr view 1 2>&1",
)


def cases():
    """Each command once in each place. A $'...' or a '...' wrapper can't hold a command with a
    quote of its own, so those are left out for it."""
    def fill(commands):
        for what, plain in commands.items():
            for command in plain:
                for place in WRAPPED:
                    before = place.partition("{}")[0]
                    if any(q in command and before.count(q) % 2 for q in "'\""):
                        continue
                    if "`{}`" in place and "`" in command:
                        continue
                    if "$'" in before and "\\" in command:
                        continue
                    yield what, place.format(command)
    return fill


class GuardShellTest(launch.Base):
    def test_every_kill_by_pattern_is_caught_wherever_it_runs(self):
        for what, plain in KILLS.items():
            for command in plain:
                self.assertEqual(self.ra.kill_rule(command), what, command)
        # One of each rule, in every place. Under xargs or find, any kill is "xargs kill".
        for what, command in cases()({k: v[:1] for k, v in KILLS.items()}):
            found = self.ra.kill_rule(command)
            under_search = command.startswith(("xargs", "echo 1 | xargs", "find "))
            self.assertIn(found, (what, "xargs kill") if under_search else (what,), command)

    def test_pkill_and_killall_are_caught_in_every_place(self):
        for what, command in cases()({"pkill/killall": KILLS["pkill/killall"]}):
            self.assertEqual(self.ra.kill_rule(command), what, command)

    def test_the_merge_rule_sees_through_the_same_places(self):
        for what, command in cases()(MERGES):
            self.assertEqual(self.ra.merge_rule(command), what, command)

    def test_ordinary_commands_and_mentions_pass(self):
        for command in ORDINARY:
            self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)
        for command in NOT_MERGES:
            self.assertIsNone(self.ra.merge_rule(command), command)

    def test_a_comment_in_backticks_ends_at_the_closing_one(self):
        self.assertEqual(self.ra.kill_rule("echo `ls # x`; pkill y"), "pkill/killall")

    def test_a_command_too_deep_to_read_is_refused(self):
        self.assertIn("too deeply", self.ra.guard_reason("eval " * 3000 + "ls", self.tmp.name))

    def test_only_a_rename_that_runs_is_refused(self):
        for command in ("rex session rename x", "rex -S pc session rename x",
                        "sh -c 'rex session rename x'", "true && rex 'session' rename x"):
            self.assertIn("rename", self.ra.guard_reason(command, self.tmp.name) or "", command)
        for command in ("git commit -m 'never rex session rename'", "rg 'rex session rename' docs",
                        "cat > f <<'EOF'\nrex session rename x\nEOF", "rex session list"):
            self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)

    def test_the_hook_blocks_a_wrapped_pattern_kill(self):
        run = os.path.join(self.tmp.name, "run")
        os.makedirs(run)
        for command, code in (("timeout 5 sh -c 'pkill -f x'", 2), ("rg -n 'a|pkill' f", 0)):
            data = {"tool_name": "Bash", "tool_input": {"command": command}, "cwd": self.tmp.name}
            p = subprocess.run([sys.executable, "-I", "-B", launch.SCRIPT, "hook", "guard"],
                               input=json.dumps(data), env=dict(os.environ, REX_AGENT_RUN=run),
                               capture_output=True, text=True)
            self.assertEqual(p.returncode, code, (command, p.stderr))


if __name__ == "__main__":
    unittest.main()
