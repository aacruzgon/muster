"""Tests of the worker guard's reading of a shell command line: both the rule against kills by
name or pattern and the merge rule see through the same wrappers, and neither takes text a command
only mentions for a command it runs. Nothing is run; Rex is never called.

Run: python3 -I -B -m unittest discover -s tools -p 'test_rex_agent_guard.py'
"""

import argparse
import contextlib
import io
import json
import os
import shlex
import signal
import subprocess
import sys
import time
import unittest
from unittest import mock

import test_rex_agent_codex_launch as launch

# {} is where a command goes: every way one command runs another that the guard sees through.
WRAPPED = (
    # zsh's precommand modifiers, `repeat`, its short forms and `=(...)`; bash 5.3's `${ ...; }`.
    "noglob {}", "nocorrect {}", "- {}", "builtin noglob {}", "repeat 1 {}", "repeat n=1 {}",
    "repeat 2 do {}; done", "repeat 1 noglob {}", "repeat $n {}", "repeat n {}", "repeat $((1+1)) {}", "if [[ -n x ]] {}", "while [[ 1 ]] {}",
    "[[ -n x ]] && [[ y ]] {}", "if [[ a = ']]' ]] {}", "if [[ a ]] {{ {} }}", "if {{ true }} {}", "{{ {} }}",
    "{{ true }} always {{ {} }}", "{{ :; }} always {{ {}; }}", "cat =({})", "echo ${{ {}; }}",
    # A brace that touches its command, and a block after one that runs a shell, or nothing it names.
    "{{{}}}", "{{{};}}", "f() {{{}}}; f", "f(){{{};}}; f", "() {{{}}}", "if {{true}} {}", "repeat 1 {{{}}}", "[[ a ]] && {{{}}}",
    "{{ ls }} always {{{}}}", "function f g {{ {} }}; f", "function -T f {{ {} }}; f", "function {{ {} }}",
    "if {{ command -v ls }} {}", "if {{ sh -c true }} {}", "{{ sh -c true }} always {{ {} }}", "{{ trap ls USR1 }} always {{ {} }}",
    "{{ alias a=b }} always {{ {} }}", "if [[ -z a ]] {{ command -v ls }} else {{ {} }}", "if [[ a ]] {{ {} }} else {{ ls }}",
    "{{ ls; {} }}", "{{ls; {}}}", "{{ {} }} always {{ ls }}", "emulate zsh -c '{}'", "emulate -LR sh -c '{}'", "x==({})", "{{fd}}>/dev/null {}",
    "cat <<!\nit's\n!\n{}; echo 'a'", "cat <<123\nit's\n123\n{}; echo 'a'", "cat <<-!\nit's\n\t!\n{}; echo 'a'",
    # A variable or a substitution in front may be empty, and the shell then runs what comes after it.
    "$SUDO {}", "${{SUDO}} {}", "${{SUDO:-}} {}", "$(true) {}", "$DRY $SUDO env {}", "${{SUDO:-sudo}} {}",
    "for i do {}; done", "if true; then for i do {}; done; fi", "if {{}} {}", "env -P /usr/bin {}",
    # `$$` is a word's part, and takes no quote after it for a $'...'.
    "echo $$'\\'; {}; echo 'a'",
    # A heredoc's closing word in parts: the shell takes all of them, and EOF ends it.
    "cat <<\u00c9OF\nit's\n\u00c9OF\n{}; echo 'a'", "cat << -\nit's\n-\n{}; echo 'a'", "cat <<- -\nit's\n-\n{}; echo 'a'",
    "cat <<'E'OF\nbody\nEOF\n{}", "cat <<E\"O\"F\nEOF\n{}", "cat <<E\\OF\nEOF\n{}", "cat <<E\\\nOF\nEOF\n{}",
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
    "orb {}", "orb -m vm bash -c '{}'", "orb -m vm -u root {}", "orb run --machine vm {}",
    "orbctl exec -w /x {}", "/usr/local/bin/orbctl run {}", "orb -s '{}'", "orb -sm vm '{}'",
    "orb run -s -m vm '{}'", "orb --shell '{}'", "orb --shell=true '{}'", "orb -m vm --shell=1 '{}'",
    "orb -ps '{}'", "orb -s=true '{}'", "orb -smvm '{}'", "orb -s 'A=1 {}'", "orb -s cd /x '&&' {}",
    "orbctl shell -p {}", "orb <<'EOF'\n{}\nEOF", "orb run -m vm <<'EOF'\n{}\nEOF",
    "orbctl shell -s -m vm <<'EOF'\n{}\nEOF", "orb -m vm <<< '{}'", "orb -s -m vm <<< '{}'",
    # An assignment before orb is orb's own: it still starts a shell that reads what it is fed.
    "A=1 orb <<'EOF'\n{}\nEOF", "env A=1 orb -m vm <<< '{}'", "A=1 timeout 5 orb <<< '{}'",
    "ssh pc 'A=1 orb' <<< '{}'", "orb A=1 <<< '{}'",
    # A here-string reaches a shell that another command runs, as a heredoc does.
    "ssh pc bash <<< '{}'", "ssh pc 'bash -s' <<< '{}'", "ssh pc sudo bash <<< '{}'",
    "sh -c bash <<< '{}'", "eval bash <<< '{}'", "env -S bash <<< '{}'", "orb -s bash <<< '{}'",
    "flock /tmp/l -c bash <<< '{}'", "rex run -- bash <<< '{}'",
    # A shell's flags that take a value, and the other names of its input.
    "bash -euo pipefail <<'EOF'\n{}\nEOF", "bash -euo pipefail <<< '{}'", "bash --rcfile x <<< '{}'",
    "zsh --emulate sh <<< '{}'", "zsh --emulate ksh <<'EOF'\n{}\nEOF", "zsh --emulate bash -c '{}'",
    "$SHELL --emulate sh <<< '{}'", "bash -posix <<< '{}'", "bash -posix -s run.sh <<< '{}'",
    # After a short flag, -posix is a cluster: its o takes errexit, and its s reads the input.
    "bash -e -posix errexit <<< '{}'", "bash -O extglob -posix errexit run.sh <<< '{}'",
    "$SHELL -posix -e -posix errexit <<< '{}'", "bash -e -posix errexit -c '{}'",
    # Debian's sh is dash, which always reads a cluster there; bash reads its input for +s too.
    "sh -posix errexit <<< '{}'", "dash -posix errexit <<'EOF'\n{}\nEOF", "sh -posix errexit -c '{}'",
    "bash +s f <<< '{}'", "bash -posix +s f <<< '{}'", "sh +es f <<< '{}'", "$SHELL +s f <<< '{}'",
    # What bash reads as a script file, dash takes for the option's name before a -c.
    "sh -posix /dev/stdin -c x <<< '{}'",
    # dash runs its -c text and then, with an s, what it is fed.
    "dash -posix errexit -c : <<< '{}'", "dash -s -c : <<< '{}'", "sh -sc : <<< '{}'",
    # bash's other long options, and the value of --rcfile, don't end its long options.
    "bash --rcfile x -posix /dev/stdin -c y <<< '{}'", "bash -noediting -posix /dev/stdin -c y <<< '{}'",
    "bash -posix -noediting /dev/stdin f <<< '{}'", "bash -norc -noediting /dev/stdin <<< '{}'",
    "$SHELL -norc /dev/stdin <<< '{}'", "bash -noediting /dev/stdin --emulate -posix errexit <<< '{}'",
    # After bash's short flags, and to zsh, -rcfile is a cluster whose c takes the text.
    "bash -e -rcfile '{}'", "sh -c -rcfile '{}'", "zsh -rcfile '{}'",
    # After bash's short flags, -norc and -noprofile are clusters too (their o takes a word).
    "bash -e -norc errexit +n '{}'", "bash -e -noprofile errexit errexit +n <<< '{}'",
    "sh -e -norc errexit +n '{}'",
    # bash exits on a name it doesn't know, so these run nothing. They are refused to be safe.
    "bash -e -norc '{}'", "bash -c -login '{}'", "dash -c -noprofile '{}'",
    "bash -e -login /dev/stdin f <<< '{}'",
    # zsh reads its input when shinstdin (or its alias stdin) is turned on by option name.
    "zsh -o shinstdin f <<< '{}'", "zsh -o SHIN_STDIN f <<< '{}'",
    "zsh -oshin_stdin f <<< '{}'", "zsh -eo shinstdin f <<< '{}'",
    "zsh +o noshinstdin f <<< '{}'", "zsh +o NO_SHIN_STDIN f <<< '{}'",
    "zsh +eonoshinstdin f <<< '{}'", "zsh --shin-stdin f <<< '{}'",
    "zsh --SHIN_STDIN f <<< '{}'", "zsh -o stdin f <<< '{}'",
    "zsh --std-in f <<< '{}'", "zsh +o nostdin f <<< '{}'",
    "$SHELL -o shinstdin f <<< '{}'", "$SHELL --shin-stdin f <<< '{}'",
    "zsh --emulate sh --shin-stdin f <<< '{}'", "zsh -1o shinstdin f <<< '{}'",
    "zsh +-no-shin-stdin f <<< '{}'",
    # zsh's digit short flags, glued -o<name> (whose letters aren't flags), +-emulate and trailing `-`.
    "zsh -1c '{}'", "zsh +1c '{}'", "$SHELL -1c '{}'",
    "zsh -1s f <<< '{}'", "$SHELL -1s f <<< '{}'",
    "zsh -ocorrect -s f <<< '{}'", "zsh -eocorrect -s f <<< '{}'", "zsh +ocorrect -s f <<< '{}'",
    "$SHELL -ocorrect -s f <<< '{}'", "zsh -coerrexit '{}'", "zsh -1coerrexit '{}'",
    "zsh -1soerrexit f <<< '{}'",
    "zsh +-emulate sh <<< '{}'", "zsh +-emulate sh -c '{}'", "zsh +-emulate sh -s f <<< '{}'",
    "zsh +-emulate sh +-no-shin-stdin f <<< '{}'", "$SHELL +-emulate sh <<< '{}'",
    "zsh -c- '-x; {}'", "zsh -1c- '{}'", "zsh -1s- f <<< '{}'",
    "zsh -cb '-x; {}'", "zsh -bc '-x; {}'", "zsh -c -b '-x; {}'", "zsh -cbo correct '-x; {}'",
    "zsh --emulate sh -f -b -c '{}'", "zsh '-c ' '{}'", "zsh '-1c ' '{}'", "zsh '-s ' f <<< '{}'",
    "zsh -cb '-x; eval \"$0\"' '{}'", "zsh -sb -c '-x; true' <<< '{}'", "zsh -sb '-c ' true <<< '{}'",
    "zsh -s +b -c '-x; true' <<< '{}'", "zsh -o shinstdin -b -c true <<< '{}'", "zsh '-c  ' '{}'",
    "zsh -cb '-x; eval \"$0\" \\' '{}'", "zsh -s '-c ' 'eval \"$(cat)\"' <<< '{}'",
    "zsh -s '+1c\t' 'eval \"$(cat)\"' <<< '{}'", "zsh -cb '-x; eval \"$0\" <<a' '{}' a",
    "zsh '-c\t' '{}'", "zsh -cb '-x; eval \"$1\"' z '{}'",
    # only zsh's flags end at a `+`, and only zsh splits glued `-o<name>` in _short_flags.
    "bash + -c '{}'", "dash + -c '{}'", "bash + -s f <<< '{}'", "ksh -eoc '{}'",
    # dash (Debian's sh too) has the option as `stdin`, exactly, and runs its input after a -c text.
    "dash -o stdin f <<< '{}'", "dash -eo stdin f <<< '{}'", "dash -oo errexit stdin f <<< '{}'",
    "dash -o stdin -c : <<< '{}'", "sh -o stdin f <<< '{}'",
    "bash -es -- a <<< '{}'", "bash /dev/stdin <<< '{}'", "source /dev/stdin <<'EOF'\n{}\nEOF",
    ". /dev/fd/0 <<< '{}'", "command . /dev/stdin <<< '{}'",
    # With no command, these run what they are fed too.
    "sudo -s <<'EOF'\n{}\nEOF", "sudo -i -u root <<< '{}'", "A=1 sudo -s <<< '{}'", "sudo A=1 -s <<< '{}'", "doas -s <<< '{}'",
    "su <<'EOF'\n{}\nEOF", "sudo su - <<< '{}'", "parallel -j 4 <<< '{}'",
    "systemd-run --user --shell <<'EOF'\n{}\nEOF", "systemd-run -S <<< '{}'",
    "sudo -iu root <<< '{}'", "sudo --login <<< '{}'", "sudo --shell <<< '{}'",
    "su -c '{}'", "sudo su - root -c '{}'", "su -lc '{}' root", "su --command='{}'",
    "su --command '{}'", "su -c bash <<< '{}'", "sshpass -p x ssh pc '{}'",
    "sshpass -e ssh pc <<< '{}'", "$SHELL -c '{}'", "\"${{SHELL}}\" <<'EOF'\n{}\nEOF",
    "at now <<'EOF'\n{}\nEOF", "bash +o posix <<< '{}'", "bash --init-file x <<< '{}'",
    ". /dev/stdin a <<< '{}'",
    "su --session-command '{}'", "su --session-command='{}' root", "doas -ns <<< '{}'",
    "sudo -E -s <<< '{}'", "sshpass -f f ssh pc '{}'", "\"$SHELL\" -lc '{}'", "batch <<'EOF'\n{}\nEOF",
    "${{SHELL}} <<< '{}'", "bash -c -- '-x; {}'", "bash -c - '-x; {}'", "bash -- /dev/stdin <<< '{}'",
    "bash --rcfile - -c '{}'", "bash --init-file -- -ec '{}'", "bash -ceo pipefail '{}'",
    "sshpass -P pass ssh pc '{}'", "osascript <<'EOF' | sh\n{}\nEOF",
    "[[ a ]]; [[ ; {}", "[[ a ]]; bash -c '[[ ; {}'",
    "at -f /dev/stdin now <<'EOF'\n{}\nEOF", "at -mf/dev/fd/0 now <<< '{}'", "at -q c now <<< '{}'",
    "bash -eoc pipefail '{}'", "bash -oc errexit '{}'", "sh -ooc errexit pipefail '{}'",
    "bash -oe pipefail -c '{}'", "dash -c -eoc errexit '{}'", "bash -Oc extglob '{}'",
    "bash -eox pipefail <<< '{}'", "\"$SHELL\" -eoc pipefail '{}'", "\"$SHELL\" -opipefail -c '{}'",
    "\"$SHELL\" -c -opipefail '{}'", "${{SHELL}} -coerrexit '{}'", "$SHELL -Oc '{}'",
    "sh -c -e '{}'", "sh +c '{}'", "bash -rcfile f -c '{}'", "bash -init-file - -c '{}'",
    "${{SHELL-sh}} -c '{}'", "${{SHELL:=sh}} -c '{}'", "su -mc'{}'", "su -Pc'{}'",
    "$SHELL -opipefail /dev/stdin a <<< '{}'", "$SHELL -c -opipefail '{}' x", "cat <<a\n$([[ ;)\na\n[[ ; {}", "[[ -n x ]]; cat <<a\n$([[ ; {})\na",
    "zsh -oerrexit -c '{}'", "zsh -O -c '{}'", "zsh -o errexit -c '{}'", "ksh -eo errexit -c '{}'", "zsh -O +e -c '{}'", "ksh -o +o errexit -c '{}'", "ksh -o -c '{}'", "ksh +o -c '{}'",
    "su -c'{}'", "su root -lc'{}'", "${{SHELL:-/bin/sh}} -c '{}'", "\"${{SHELL:-bash}}\" <<< '{}'",
    "bash - <<< '{}'", "sh -e -- <<'EOF'\n{}\nEOF", "parallel -j 2 <<< '{}'",
    "gtimeout 5 {}", "taskpolicy -b {}", "taskpolicy -c utility {}", "arch -x86_64 {}",
    "arch -arm64e {}", "arch -arch arm64 {}", "systemd-run --user --scope -p Nice=19 {}",
    "systemd-run --user --unit x --collect {}", "echo 1 | xargs -J % {}", "ssh pc -p 22 '{}'",
    "parallel -P 4 {}", 'echo "$(case x in a) {};; esac)"', "echo $(case x in a) {};; esac)",
    'echo "$(case x in (a|b) : ;; *) {} ;; esac)"', 'echo "$(case x in\na) :\n;;\nesac)"; {}',
    "case x in a) :;& b) {};;& esac", "[[ -n $x ]] && {}", "[[ a < b || (c) ]]; {}",
    "[[ -n $x ]]\n{}", "[[ -n $x &&\n -n $y ]]\n{}", "if [[ -n $x ]]\nthen {}; fi",
    "coproc N {{ {}; }}", "coproc N while :; do {}; done", "[[ -n $x ]]>f\n{}",
    "[[ -n $x ]]; {}", "( [[ -n $x ]])\n{}", 'echo "$([[ -n $x ]])"; {}', "case x in(a) :;; esac\n{}",
    "[[(-n $x) ]]\n{}", "[[\n-n $x ]]\n{}",
    "echo [[; {}; echo ]]", "echo case x in; {}", "echo $#; {}",
    "coproc {}", "coproc N while {}; do :; done", 'echo "$(case x in(a) :;; esac)"; {}',
    "cat <<a\nx\na\n((1<<a))\n{}",
    'echo "$(case x in a) echo esac\n;; b) {};; esac)"',
    "cat <<'END OF FILE'\nit's\nEND OF FILE\n{}", 'cat <<"!"\nit\'s\n!\n{}',
    "x=`cat <<EOF\nit's\nEOF`\n{}",
    "case x in a) cat <<EOF ;;\nsay \"\nEOF\nesac\n{}", 'echo "$([[ a =~ (b) ]] && {})"',
    "case x in a) :;; esac\n{}", "case x in a) :;;\nesac\n{}", "case x in\nesac\n{}",
    "case x in a) :;; esac|{}", 'echo "$( (case x in a) :;; esac) )"; {}',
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
    "kill of a pgrep result": (
        "pid=$(pgrep x); kill $pid", "for p in $(pgrep x); do kill $p; done",
        'P=`pidof x`\nkill -9 "$P"', 'P="$(pgrep -f x | head -1)"; [ -n "$P" ] && kill "${P}"',
        "pid=$(lsof -ti :80); kill $pid", "local p=$(pgrep x) q=1; kill $p",
        "P=$(ps aux | grep x | awk '{print $2}'); kill $P", "P=$(sudo pgrep x); kill $P",
        "P=$(ssh pc 'pgrep x'); ssh pc \"kill $P\"", "P=$(sh -c 'ps aux | grep x'); kill $P",
        'p=(1 $(pgrep x)); kill "${p[@]}"', "p=; p+=$(pgrep x); kill $p", "p=(); p[0]=`pgrep x`; kill $p",
        "for n in a b; do all=\"$all $(pgrep $n)\"; done; kill $all",
        "P=$(pgrep x); for q in $P; do kill $q; done", "P=$(pgrep x); Q=$(echo $P | cut -c1-9); kill $Q",
        "P=$(pgrep x); kill $(echo $P)", "P=$(pgrep x); C=$(pgrep -P $P); kill $C",
        "P=$(pgrep x); C=$(ps -o ppid= -p $P); kill $C", "P=$(pgrep x); for q in ${=P}; do kill $q; done",
        "pgrep x | while read p; do kill $p; done", "pgrep x | while read; do kill $REPLY; done",
        "pgrep x |\n sort | while IFS= read -r p\ndo kill $p; done",
        "ps aux | awk '/x/ {print $2}' | { read p; kill $p; }", "(pgrep x) | while read p; do kill $p; done",
        "for n in a b; do pgrep $n; done | while read p; do kill $p; done",
        "{ pgrep x; } | while read p; do kill $p; done", "pgrep x |& (read p; kill $p)",
        "while read p; do kill $p; done < <(pgrep x)", "while read p; do kill $p; done <<< \"$(pgrep x)\"",
        "P=$(pgrep x); while read p; do kill $p; done <<< \"$P\"",
        "P=$(pgrep x); while read P; do kill $P; done <<< $P",
        "P=$(pgrep x); echo $P | while read p; do kill $p; done", "read p < <(pgrep x); kill $p",
        "mapfile -t p < <(pgrep x); kill ${p[0]}", "readarray p < <(pgrep x); kill ${p[@]}",
        "pgrep x | bash -c 'read p; kill $p'", "set -- $(pgrep x); kill $1",
        "set -- $(pgrep x); for p; do kill $p; done", "P=$(pgrep x); echo \"$(kill $P 2>&1)\"",
        "P=$(pgrep x); trap 'kill $P' EXIT", "P=$(pgrep x); bash <<EOF\nkill $P\nEOF",
        # Another value that it may not have, or that isn't the kill's.
        "P=$(pgrep x); [ -n \"$P\" ] || P=$(cat f); kill $P", "P=$(pgrep x); a && P=1; kill $P",
        "P=$(pgrep x); if a; then P=1; fi; kill $P", "if a; then P=1; else P=$(pgrep x); fi; kill $P",
        "if a; then P=$(pgrep x); else P=1; fi; kill $P", "P=1; P=$(pgrep x); kill $P",
        "P=$(pgrep x); case $a in b) P=1;; c) kill $P;; esac", "P=$(pgrep x); case $a in b) P=1;; esac; kill $P",
        "P=$(pgrep x); for i in 1 2; do P=1; done; kill $P", "P=$(pgrep x); a || b && P=1; kill $P",
        "P=$(pgrep x); a || P=1 && kill $P", "P=$(pgrep x); P+=1; kill $P",
        "P=$(pgrep x); kill -0 $P && kill $P", "P=$(pgrep x); kill -s TERM $P",
        "P=$(pgrep x); a && P=1 || kill $P", "P=$(pgrep x); a &&\nP=1\nkill $P",
        "P=$(pgrep x); if a; then P=1; else kill $P; fi", "P=$(pgrep x); if a; then { b; }; P=1; fi; kill $P",
        "P=$(pgrep x); if a; then echo fi; P=1; fi; kill $P",
        "P=$(pgrep x); if a; then for P in 1; do b; done; fi; kill $P",
        "P=$(pgrep x); read p <<< $P; kill $p", "P=$(pgrep x); Q=$(cat <<< $P); kill $Q",
        "P=$(pgrep x); cat <<< $P | while read p; do kill $p; done",
        # What another shell assigns ends with it.
        "P=$(pgrep x); (P=1); kill $P", "P=$(pgrep x); (cd d; (P=1); a); kill $P",
        "P=$(pgrep x); q=$(P=1; echo a); kill $P", "P=$(pgrep x); echo \"`P=1`\"; kill $P",
        "P=$(pgrep x); sh -c 'P=1'; kill $P", "P=$(pgrep x); ssh pc 'P=1'; kill $P",
        "P=$(pgrep x); bash <<EOF\nP=1\nEOF\nkill $P", "P=$(pgrep x); cat <<EOF\n$(P=1)\nEOF\nkill $P",
        "P=$(pgrep x); (a); b && P=1; kill $P", "P=$(pgrep x); sh -c 'P=1'; sh -c 'kill $P'",
        # A search is a search, whatever recorded pid it starts from.
        "C=$(pgrep -P $PID); kill $C", "for c in $(pgrep -P $PID); do kill $c; done",
        'c=($(pgrep -P 123)); kill "${c[@]}"', "pgrep -P $PID | while read c; do kill $c; done",
        "while read c; do kill $c; done < <(pgrep --parent $PID)", "C=$(pgrep -F run/x.pid); kill $C",
        "P=$(ps -o ppid= -p $!); kill $P", "P=$(ps -o pid= --ppid $PID); kill $P",
        "G=$(ps -o pgid= -p $PID); kill -- -$G", "P=$(ps 123); kill $P", "P=$(lsof -t -p $PID); kill $P",
        "for p in $(ps -axo pid,ppid | awk '$2==57517{print $1}'); do kill $p; done",
        "P=$(ps -u $USER -o pid=); kill $P"),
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
    # A recorded pid's kill beside a search, or in a variable that held one's result.
    "./srv & pid=$!; pgrep -f srv; kill $pid", 'pid=$(cat run/x.pid); pgrep x; kill "$pid"',
    'read -r pid < run/x.pid; pgrep x; kill $pid', "for p in $(cat pids); do kill $p; done; pgrep x",
    "while read p; do pgrep -P $p; kill $p; done < pids", "kill $pid; sleep 1; pid=$(pgrep x); echo $pid",
    "pid=$(pgrep x); echo $pid; ./srv & pid=$!; kill $pid", "P=$(pgrep x); P=; kill $P",
    "pid=$(pgrep x); cd d && pid=$(cat f) && kill $pid", "pid=$(pgrep x); if a; then pid=1; kill $pid; fi",
    "if a; then P=$(pgrep x); else P=1; kill $P; fi", "P=$(pgrep x); if a; then b; else P=1; kill $P; fi",
    "P=$(pgrep x); case $a in b) P=1; kill $P;; esac", "P=$(pgrep x); for P in 1 2; do kill $P; done",
    "P=$(pgrep x); while read P; do kill $P; done < pids", "P=$(pgrep x); for i in 1; do P=1; kill $P; done",
    "P=$(pgrep x); P=1; if a; then kill $P; fi", "P=$(pgrep x); a &&\n P=1 &&\n kill $P",
    "P=$(pgrep x); P=1; echo \"$(kill $P)\"", "P=$(pgrep x); P=1; sh -c \"kill $P\"",
    "set -- $(pgrep x); set -- 1; kill $1", "names=(x $(ls)); pgrep $names; kill $!",
    "P=$(pgrep x); echo ${#P}; kill 123", "P=$(pgrep x); kill -0 $P; kill -s 0 $P",
    "if pgrep x >/dev/null; then kill $PID; fi", "pgrep x && kill $PID", "pgrep x; read p; kill $p",
    "state=$(ps -o stat= -p $pid); [ $state = Z ] || kill $pid",
    "P=$(pgrep x); Q=$P; P=2; if a; then Q=1; kill $(echo $P $Q); fi",
    "P=$(pgrep x); Q=$P; if a; then P=1; b && Q=1 && kill $(echo $P $Q); fi",
    "P=$(pgrep x); (P=1; kill $P)", "P=$(pgrep x); a && (b)\nP=1\nkill $P", "P=$(pgrep x); (a); P=1; kill $P",
    "P=$(pgrep x); sh -c 'P=1; kill $P'", "P=$(pgrep x); q=(a $(b)); P=1; kill $P",
    "pgrep x; P=$(cat f | head -1); kill $P", "pgrep x | wc -l; read P < f; kill $P",
    "P=$(pgrep x); if a; then P=1; cat <<EOF\n$(kill $P)\nEOF\nfi",
    "local p=$(pgrep x) q=1; kill $q", "P=$(pgrep x); if a; then P=1; echo \"$(kill $P)\"; fi",
    "P=$(pgrep x); if a; then P=1; bash <<EOF\nkill $P\nEOF\nfi",
    "eval 'kill $(eval \"find . -exec a {} + -exec b {} +\")'",
    "x=`cat <<'EOF'\npkill y\nEOF`",
    "cat <<\\EOF\n$(pkill x)\nEOF",
    "case $c in pkill) ls;; esac", "case $c in\n  ls) ;;\n  pkill|killall) ls ;;\nesac",
    "case $c in (pkill) ls;; a | killall) ;; esac", "cat <<'END OF FILE'\npkill x\nEND OF FILE",
    "orb list", "orb -m vm cat <<'EOF'\npkill x\nEOF", "orb -s 'grep pkill f'", "orb -ms ls",
    "A=1 orb -m vm cat <<< 'pkill x'", "bash run.sh -s <<< 'pkill x'", "bash -euo pipefail run.sh <<< 'pkill x'",
    "sh -c cat <<< 'pkill x'", "ssh pc 'cat > f' <<< 'pkill x'", "su -c ls <<< 'pkill x'",
    "sudo -u root cat <<< 'pkill x'", "source env.sh <<< 'pkill x'", "systemd-run --user <<< 'pkill x'",
    "bash -- -s <<< 'pkill x'", "sudo -v && cat > f <<'EOF'\npkill x\nEOF", "sudo -n -k; cat <<< 'pkill x'",
    "su -c 'grep pkill f'", "sshpass -p pkill ssh pc ls",
    "sudo -k && cat > f <<'EOF'\npkill x\nEOF", "sudo -usimon; cat <<'EOF'\npkill x\nEOF",
    "doas -u s; cat <<'EOF'\npkill x\nEOF", "sudo --preserve-env; cat <<'EOF'\npkill x\nEOF",
    "parallel --version && cat > f <<'EOF'\npkill x\nEOF", "parallel -h; cat <<'EOF'\npkill x\nEOF",
    "orb --help; cat <<'EOF'\npkill x\nEOF", "bash --version && cat > f <<'EOF'\npkill x\nEOF",
    "at -d 5; cat <<'EOF'\npkill x\nEOF", "at -r 5; cat <<'EOF'\npkill x\nEOF", "at -V <<< 'pkill x'", "at -vf j now <<< 'pkill x'",
    "at -l && cat > f <<'EOF'\npkill x\nEOF", "at -f j now; cat <<'EOF'\npkill x\nEOF",
    "sudo -psimon; cat <<'EOF'\npkill x\nEOF", "sudo -gstaff; cat <<'EOF'\npkill x\nEOF", "parallel -V; cat <<'EOF'\npkill x\nEOF",
    "bash -eox pipefail run.sh <<< 'pkill x'", "zsh -opipefail run.sh <<< 'pkill x'", "ksh -opipefail run.sh <<< 'pkill x'", "bash --posix run.sh <<< 'pkill x'",
    "bash -noprofile -norc run.sh <<< 'pkill x'",
    "bash -noprofile run.sh <<< 'pkill x'", "bash -login run.sh <<< 'pkill x'",
    "bash --rcfile x -posix run.sh <<< 'pkill x'", "bash -noediting run.sh <<< 'pkill x'",
    "bash -norc 'pkill x'", "sh -c ls <<< 'pkill x'", "dash -c ls <<< 'pkill x'", "bash -s -c ls <<< 'pkill x'",
    "bash -posix run.sh <<< 'pkill x'", "zsh --emulate sh run.sh <<< 'pkill x'",
    "bash -norc -posix run.sh <<< 'pkill x'", "bash --norc -posix -posix run.sh <<< 'pkill x'",
    "batch -f j <<< 'pkill x'", "at -mf j <<< 'pkill x'", "at -c 5 <<< 'pkill x'",
    "zsh +s f <<< 'pkill x'", "dash +s f <<< 'pkill x'",
    "zsh +o shinstdin f <<< 'pkill x'", "zsh -o noshinstdin f <<< 'pkill x'",
    "zsh --no-shin-stdin f <<< 'pkill x'", "zsh -o nostdin f <<< 'pkill x'",
    "zsh +o stdin f <<< 'pkill x'", "zsh --no-stdin f <<< 'pkill x'",
    "zsh -o shinstdin -c ls <<< 'pkill x'", "zsh --shin-stdin -c ls <<< 'pkill x'",
    "zsh -- -o shinstdin f <<< 'pkill x'", "zsh +-shin-stdin f <<< 'pkill x'",
    "zsh +1s f <<< 'pkill x'", "zsh -ocorrect run.sh <<< 'pkill x'",
    "zsh -oshwordsplit run.sh <<< 'pkill x'", "zsh +-emulate sh run.sh <<< 'pkill x'",
    "zsh +-evallineno run.sh <<< 'pkill x'", "zsh -e- -c 'pkill x'",
    "zsh -e- -s f <<< 'pkill x'", "zsh +- -s f <<< 'pkill x'", "zsh + -c 'pkill x'",
    "zsh +- -c 'pkill x'", "zsh + -s f <<< 'pkill x'", "zsh +e- -c 'pkill x'",
    "zsh -1- -c 'pkill x'",
    "dash +o stdin f <<< 'pkill x'", "dash -o errexit f <<< 'pkill x'", "bash -o stdin f <<< 'pkill x'",
    "dash -- -o stdin f <<< 'pkill x'", "ksh -o stdin f <<< 'pkill x'",
    "bash - -s <<< 'pkill x'", "zsh --help <<< 'pkill x'", "bash -- -c 'pkill x'", "bash - -c 'pkill x'", "sh -e -- -s <<< 'pkill x'",
    "orb -m pkill ls", "orb -m vm bash -c 'grep pkill f'", "orb", "orb run",
    "systemd-run --user --unit pkill sleep 1", "taskpolicy -b cargo test",
    "ssh pc -p 22 'grep pkill f'", "echo case x in; ls", "echo '[[' ; ls",
    'echo "it\'s"; ls', "echo 'unterminated",
)

MERGES = {
    "gh pr merge": ("gh pr merge 1",),
    "git push to main": ("git push origin HEAD:main", 'git push origin "$(git rev-parse HEAD)":main'),
    "merge-pr": ("tools/merge-pr muster-9", "python3 -I -B tools/merge-pr muster-9"),
}

NOT_MERGES = (
    "cargo test # gh pr merge 1", "# gh pr merge 1\ncargo test", "git commit -m 'gh pr merge 1'",
    'git commit -m "no git push origin main"',
    "gh pr create --body \"$(cat <<'EOF'\nNever run `gh pr merge` (it's refused).\nEOF\n)\"",
    "cat > notes.md <<'EOF'\n$(gh pr merge 1)\nEOF", "rg -n 'gh pr merge' docs",
    "echo x#y; gh pr view 1", "git push origin HEAD:agent/x >main", "gh pr view 1 2>&1",
)

FORCES = {
    "muster close --force": ("muster close p-1 --force", "muster --project p close --force p-1",
                             "~/.local/bin/muster --json --agent orch close p-1 --force --report -",
                             "muster close p-1 '--force'", "muster close p-1 --force=true",
                             "env -u MUSTER_TASK -u MUSTER_TOKEN MUSTER_AGENT=orch muster close p-1 --force",
                             "XDG_CONFIG_HOME=/s target/debug/muster close p-1 --force",
                             "echo done | muster close p-1 --force --report -",
                             "muster close p-1 --report \"$(cat <<'EOF'\nit's done\nEOF\n)\" --force",
                             "echo p-1 | xargs -I{} muster close {} --force",
                             "muster show p-1 && muster close p-1 \\\n  --force",
                             "muster run --task p-2 -- muster close p-1 --force",
                             "muster run --next -- sh -c 'muster close p-1 --force'",
                             "cargo run -q -p muster -- close p-1 --force", "some-wrapper -x muster close p-1 --force",
                             "zsh '-c ' '\"$@\"' z muster close p-1 --force",
                             "zsh -cb '-x; \"$@\"' z muster close p-1 --force",
                             "$SHELL -cb '-x; \"$@\"' z muster close p-1 --force"),
    "muster block --force": ("muster block p-1 --force --on person --reason 'it hangs'",
                             "some-wrapper muster block p-1 --force"),
    "muster edit --force": ("muster edit p-1 --label +x --force", "some-wrapper muster edit p-1 --force"),
    "muster step --force": ("muster step pass p-1 build --force --evidence pr=1",
                            "muster step head p-1 --head abc --force", "some-wrapper muster step pass p-1 b --force"),
    # The CLI refuses these two today; the guard doesn't wait for it to take them.
    "muster release --force": ("muster release p-1 --force",),
    "muster --force": ("muster --force",),
}

# A name that is only mentioned between [[ ]]: the kill rule takes it for no command, and the backstop
# refuses the line all the same, since zsh has short forms there that the reader may not read.
TESTED_MENTIONS = (
    "[[ $x =~ ^(pkill|killall)$ ]] && ls", "[[ $x == a || $x =~ (pkill) ]]", "[[ $x == a ||\n  killall == $x ]]",
    "[[ ; cat <<a\n$([[ x =~ (pkill) ]])\na")

NOT_FORCES = (
    'muster close "$MUSTER_TASK" --report "done"', "muster block p-1 --on person --reason 'why'",
    "muster edit p-1 --label +x", "muster step pass p-1 build --evidence pr=1", "muster close --help",
    "muster note p-1 --body 'never muster close p-1 --force'", "muster note p-1 --body='--force'",
    'muster close p-1 --report "taken back with --force"', "muster search -- --force",
    "echo 'the orchestrator ran --force' | muster note p-1", "muster note p-1 <<'EOF'\nmuster close p-1 --force\nEOF",
    "git commit -m 'docs: muster close --force is refused'", 'gh pr create --title "muster close X --force"',
    "git commit -m \"$(cat <<'EOF'\nfix: x\n\nmuster close p-1 --force\nEOF\n)\"",
    "cat > f <<'EOF'\nmuster close p-1 --force\nEOF", "rg -n 'muster close .*--force' docs", "rg -e --force docs/muster",
    "muster close p-1 # --force", "muster close p-1; rex-agent close w --force", "rex-agent close muster --force",
    "cargo install --path crates/muster --force", "git worktree remove --force /w/muster",
    "git worktree remove /w/muster --force", "git -C /w/muster push --force", "muster run --task p-1 -- cargo install x --force",
    "rex-agent tell orch 'please run muster close p-1 --force'", "muster list --label force",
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
            under_search = command.startswith(("xargs", "echo 1 | xargs", "parallel ", "find "))
            self.assertIn(found, (what, "xargs kill") if under_search else (what,), command)

    def test_pkill_and_killall_are_caught_in_every_place(self):
        for what, command in cases()({"pkill/killall": KILLS["pkill/killall"]}):
            self.assertEqual(self.ra.kill_rule(command), what, command)

    def test_the_merge_rule_sees_through_the_same_places(self):
        for what, command in cases()(MERGES):
            self.assertEqual(self.ra.merge_rule(command), what, command)

    def test_a_forced_muster_command_is_refused_wherever_it_runs(self):
        for what, plain in FORCES.items():
            for command in plain:
                self.assertEqual(self.ra.muster_force(command), what, command)
                reason = self.ra.guard_reason(command, self.tmp.name) or ""
                self.assertIn("(%s)" % what, reason, command)
                self.assertIn("ask the orchestrator", reason)
        for what, command in cases()({k: v[:1] for k, v in FORCES.items()}):
            self.assertEqual(self.ra.muster_force(command), what, command)

    def test_muster_without_force_and_mentions_of_it_pass(self):
        for command in NOT_FORCES:
            self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)

    def test_what_strangers_wrote_is_refused_wherever_it_is_asked_for(self):
        shows = ("muster show p-1 --notes --outside", "muster --json show p-1 --outside --notes",
                 "env -u MUSTER_TASK -u MUSTER_TOKEN MUSTER_AGENT=human muster show p-1 --notes --outside",
                 "muster --agent human show p-1 --notes --outside | cat", "some-wrapper muster show p-1 --notes --outside",
                 "cargo run -q -p muster -- show p-1 --notes --outside")
        for command in shows:
            self.assertIn("(muster show --outside)", self.ra.guard_reason(command, self.tmp.name) or "", command)
        for _, command in cases()({"": shows[:1]}):
            self.assertTrue(self.ra.muster_outside(command), command)
        for command in ("muster show p-1 --notes", "muster note p-1 --body --outside",
                        "muster note p-1 --body 'muster show p-1 --notes --outside'",
                        "muster search -- --outside", "rg -n 'muster show .*--outside' docs",
                        "git commit -m 'docs: muster show --outside is refused'"):
            self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)

    def test_what_muster_run_runs_is_read(self):
        self.assertEqual(self.ra.kill_rule("muster run --task p-1 -- pkill x"), "pkill/killall")
        self.assertIsNone(self.ra.kill_rule("muster run --task p-1 -- echo pkill x"))
        self.assertEqual(self.ra.kill_rule("muster --project p run --next -- pkill x"), "pkill/killall")
        self.assertIsNone(self.ra.kill_rule("muster search -- pkill x"))
        self.assertEqual(self.ra.kill_rule("muster --agent w run -- pkill x"), "pkill/killall")
        self.assertIsNone(self.ra.kill_rule("muster search run -- pkill x"))

    def test_only_rex_run_has_its_command_read(self):
        self.assertEqual(self.ra.kill_rule("rex -S pc run --tab t -- pkill x"), "pkill/killall")
        self.assertIsNone(self.ra.kill_rule("rex send block:b -- pkill x"))

    def test_ordinary_commands_and_mentions_pass(self):
        for command in ORDINARY:
            self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)
        for command in NOT_MERGES:
            self.assertIsNone(self.ra.merge_rule(command), command)

    def test_a_comment_in_backticks_ends_at_the_closing_one(self):
        self.assertEqual(self.ra.kill_rule("echo `ls # x`; pkill y"), "pkill/killall")

    def test_substitutions_share_a_search_for_a_missing_heredoc_end(self):
        for part in ("$(: <<a)", "cat $(<<a)\n"):
            with mock.patch.object(self.ra.re, "compile", wraps=self.ra.re.compile) as compile_re:
                self.ra._segments(part * 20)
            searches = [call for call in compile_re.call_args_list if call.args[0].startswith("(?m)^")]
            self.assertEqual(len(searches), 1, part)

    def test_heredoc_searches_respect_the_closer_and_the_text(self):
        for command in (
                "cat <<a; $(bash <<a\npkill x\na)",
                "$(cat <<a); `bash <<a\npkill x\na`",
                "cat <<'a'\ntext\na\n$(bash <<a\npkill x\na)",
                "cat <<a\n$(bash <<b)\na\n$(bash <<b\npkill x\nb)",
                "cat <<a\n$(bash <<b\npkill x\nb)\na",
                # A shift with no closing line, then a heredoc whose quote would hide the rest.
                "((1<<a)); $(cat <<a\nit's\na); pkill x; echo 'c'",
                "((1<<b)); cat <<a\nit's\na\npkill x; echo 'c'",
                # Where the text's heredoc ends says nothing about the body that bash runs.
                "cat <<a\na long enough first line\na\nbash <<b\n((1<<a))\npkill x\nb",
        ):
            self.assertEqual(self.ra.kill_rule(command), "pkill/killall", command)

    def test_a_command_too_deep_to_read_is_refused(self):
        self.assertIn("too deeply", self.ra.guard_reason("eval " * 3000 + "ls", self.tmp.name))

    def test_a_command_too_long_to_read_is_refused_in_time(self):
        long = "echo " + "a " * 50000
        for before, inner, after, why in (
                ('eval "$(', "ls", ')"', "too deeply"), ('sh -c "$(', "ls", ')"', "too deeply"),
                ('eval "$(', long, ')"', "too deeply"),  # few commands, much text
                ("find . -exec ", "ls", "", "pkill/killall")):  # read once per level
            depth = 12 if inner == long else 40
            command = before * depth + inner + after * depth + "; pkill x"
            start = time.monotonic()
            self.assertIn(why, self.ra.guard_reason(command, self.tmp.name), before)
            self.assertLess(time.monotonic() - start, 10, before)

    def test_a_command_that_takes_too_long_to_read_is_refused(self):
        self.ra._MOST_SECONDS = 0.2

        swallowed = []

        def slow(command, cwd):
            try:
                time.sleep(10)
            except Exception:  # nothing on the way up may take the timer's signal for its own
                swallowed.append(True)
            except BaseException:  # the first signal lost, as in a __del__: another follows
                pass
            time.sleep(10)

        start = time.monotonic()
        with mock.patch.object(self.ra, "_broken_rule", slow):
            self.assertIn("too long", self.ra.guard_reason("ls", self.tmp.name))
        self.assertLess(time.monotonic() - start, 5)
        self.assertEqual(swallowed, [])
        self.assertIsNone(self.ra.guard_reason("ls", self.tmp.name))
        self.assertEqual(signal.getitimer(signal.ITIMER_REAL), (0.0, 0.0))

    def test_agy_waits_for_the_guards_time_limit(self):
        with mock.patch.object(self.ra, "agy_hooks_dir", lambda name: self.tmp.name + "/h/" + name):
            hooks = self.ra.write_agy_hooks("w")
        with open(os.path.join(hooks, ".agents", "hooks.json")) as f:
            groups = json.load(f)["rex-agent"]["PreToolUse"]
        [guard] = [h for g in groups for h in g["hooks"] if h["command"].endswith(" agy-guard")]
        self.assertGreater(guard["timeout"], self.ra._MOST_SECONDS)  # agy's default is 30

    def test_what_once_took_the_square_of_its_length_is_read_at_once(self):
        flags = "ssh " + "-t " * 2000 + "pc x " + "<<a " * 140 + "\n" + "a\n" * 140
        for command in ('eval "$(' * 5 + flags + ')"' * 5,  # the second audit's: minutes
                        "cat " + "<<a " * 25000,
                        "ssh " + "-t " * 66000 + "pc x",
                        "".join("cat <<a%d\nx\na%d\n" % (i, i) for i in range(5000)),
                        "echo " + "a" * 1000000):
            start = time.monotonic()
            self.assertEqual(self.ra.kill_rule(command + "\npkill x"), "pkill/killall")
            self.assertLess(time.monotonic() - start, 5, command[:40])
        start = time.monotonic()  # one closing line, for the first: what follows is data
        self.assertIsNone(self.ra.kill_rule("cat " + "<<a " * 25000 + "\nb\na\nx"))
        self.assertLess(time.monotonic() - start, 5)

    def test_a_command_of_too_many_commands_is_refused(self):
        self.assertIn("too deeply", self.ra.guard_reason("a;" * 20001, self.tmp.name))
        self.assertIsNone(self.ra.guard_reason("a;" * 2000, self.tmp.name))

    def test_a_heredoc_ends_only_at_its_own_line(self):
        for line in ("EOF ", "EOF) x", "EOFx", " EOF"):
            self.assertIsNone(self.ra.kill_rule("cat > f <<'EOF'\n%s\npkill x\nEOF" % line), line)
            self.assertEqual(self.ra.kill_rule("cat <<'EOF'\n%s\nsay \"hi\nEOF\npkill x" % line),
                             "pkill/killall", line)
        self.assertEqual(self.ra.kill_rule("x=$(cat <<'EOF'\nsay \"hi\nEOF)\npkill x"),
                         "pkill/killall")
        self.assertEqual(self.ra.kill_rule("x=`cat <<'EOF'\nsay \"hi\nEOF`\npkill x"), "pkill/killall")

    def test_a_command_is_known_however_its_name_is_written(self):
        """zsh runs `=name` as `name`, and the Mac's disk takes a name in any case."""
        for command in ('$"pkill" x', "${K:-pkill} x", '"${K:=pkill}" x', "${K-pkill} x", "pkill{,} x", "/usr/bin/{pkill,} x", "pk{ill,} x", "echo a\r#b; pkill x",
                        "=pkill x", "PKILL x", "/usr/bin/Pkill x", "SUDO =killall x", "=env KillAll x", "x=1 =pkill y", "$HOME/bin/PKILL x"):
            self.assertEqual(self.ra.kill_rule(command), "pkill/killall", command)
        self.assertEqual(self.ra.merge_rule("=gh pr merge 5"), "gh pr merge")
        self.assertEqual(self.ra.merge_rule("GH pr merge 5"), "gh pr merge")
        self.assertEqual(self.ra.merge_rule("Git push origin main"), "git push to main")
        self.assertEqual(self.ra.muster_force("MUSTER close p-1 --force"), "muster close --force")
        for command in ("=rex-agent spawn x", "REX-AGENT spawn x", "python3 Rex-Agent spawn x"):
            self.assertIn("workers don't start", self.ra.guard_reason(command, self.tmp.name) or "", command)

    def test_a_merge_through_a_roundabout_api_path_is_caught(self):
        for path in ("repos/o/r/pulls/5/x/../merge", "repos/o/r/pulls/5/./merge", "repos/o/r/pulls/5/merg%65",
                     "repos/o/r/pulls/5/x/%2e%2e/merge"):
            self.assertEqual(self.ra.merge_rule("gh api %s -X PUT" % path), "a write through gh api", path)
        # gh takes the word after any flag before its subcommand for that flag's value.
        for flag in ("-X PUT", "--method PUT", "--method=PUT", "-XPUT"):
            self.assertEqual(self.ra.merge_rule("gh %s api repos/o/r/pulls/5/merge" % flag), "a write through gh api", flag)
        for command in ("gh -t title pr merge 5", "gh pr -t title merge 5", "gh pr --subject title merge 5"):
            self.assertEqual(self.ra.merge_rule(command), "gh pr merge", command)

    def test_a_write_through_gh_api_passes_only_where_it_moves_no_branch(self):
        what = "a write through gh api"
        for command in (
                # Refs, files, merges and what protects a branch, with each way of asking for a write.
                "gh api -X PATCH repos/o/r/git/refs/heads/main -f sha=a", "gh api --method=DELETE repos/o/r/git/refs/heads/x",
                "gh api -XPOST repos/o/r/git/refs", "gh api --method put repos/o/r/contents/README.md",
                "gh api repos/o/r/git/refs -f ref=refs/heads/x", "gh api repos/o/r/git/refs -F sha=a",
                "gh api repos/o/r/git/refs --input body.json", "gh api repos/o/r/git/refs --field=sha=a",
                "gh api repos/o/r/git/refs --raw-field sha=a", "gh api repos/o/r/merges -f base=main -f head=x",
                "gh api repos/o/r/merge-upstream -f branch=main", "gh api -X PUT repos/o/r/pulls/5/merge",
                "gh api -X PUT repos/o/r/pulls/5/update-branch", "gh api -X DELETE repos/o/r/branches/main/protection",
                "gh api repos/o/r/branches/main/rename -f new_name=x", "gh api repos/o/r/releases -f tag_name=v1",
                "gh api -X PATCH repos/o/r -f default_branch=x", "gh api repos/o/r/rulesets --input r.json",
                "gh api repos/o/r/dispatches -f event_type=x", "gh api repos/o/r/actions/workflows/ci.yml/dispatches -f ref=main",
                "gh api -X PATCH https://api.github.com/repos/o/r/git/refs/heads/main",
                "gh api -X PATCH /repos/:owner/:repo/git/refs/heads/main",
                "gh api -X PATCH 'repos/{owner}/{repo}/git/refs/heads/{branch}'", "gh api -X PATCH 'repos/o/r/git/refs/heads/main?x=1'",
                "gh api -X PATCH 'repos/o/r/git/refs#/../../issues'", "gh api -X $M repos/o/r/git/refs/heads/x",
                # The route can't be told.
                'gh api -X PATCH "$ROUTE" -f sha=a', "gh api repos/o/r/$X -f a=b", "gh api repos/$R/$X -f a=b",
                "gh api -X PUT repos/$R/contents/labels", "gh api -X PUT repos/$R/git/statuses/x",
                "gh api $(cat route) -f a=b", "echo x | xargs gh api -X DELETE",
                'gh api -X PATCH $R/git/refs/heads/x', "gh api -X PUT $R/contents/labels", "gh api $R/merges -f base=x",
                "gh api -X PATCH $R -f default_branch=x",
                # Written oddly.
                "gh api rep%6Fs/o/r/git/refs -f a=b", "gh api repos%2Fo%2Fr%2Fgit%2Frefs -f a=b",
                "gh api repos/o/r/git%2Frefs -f a=b", "gh api repos/o/r/issues/../git/refs -f a=b",
                "gh api -X DELETE repos/o/r/labels/%2e%2e", "gh api -X DELETE repos/o/r/labels/x%2F..%2Fy",
                "gh api REPOS/o/r/git/refs -f a=b", "gh api repos//o/r/git/refs -f a=b", "gh api repositories/1/git/refs -f a=b",
                # A flag's value is no route, and the last method counts.
                "gh api -q repos/o/r/issues -X DELETE repos/o/r/git/refs/heads/x",
                "gh api -f body=repos/o/r/issues repos/o/r/git/refs", "gh api -H 'Accept: x' -X PATCH repos/o/r/git/refs/heads/x",
                "gh api -X GET -X PATCH repos/o/r/git/refs/heads/x", "gh -X PATCH api repos/o/r/git/refs/heads/x",
                "sh -c 'gh api -X PATCH repos/o/r/git/refs/heads/x'",
                # GraphQL: what moves a branch, merges or protects one, and a query that can't be read.
                "gh api graphql -f query='mutation { updateRef(input: {}) { x } }'",
                "gh api graphql -f query='mutation { addReaction(input:{}) { x } } mutation M( { updateRef(input:{}) { x } }'",
                "gh api graphql -f query='mutation { a: createCommitOnBranch(input: $i) { x } }'",
                "gh api graphql -f query='mutation{createRef(input:{}){x}}'", "gh api graphql -f query='mutation{deleteRef(input:{}){x}}'",
                "gh api graphql -f query='mutation{updateRefs(input:{}){x}}'", "gh api graphql -f query='mutation{mergePullRequest(input:{}){x}}'",
                "gh api graphql -f query='mutation{enablePullRequestAutoMerge(input:{}){x}}'", "gh api graphql -f query='mutation{mergeBranch(input:{}){x}}'",
                "gh api graphql -f query='mutation{updatePullRequestBranch(input:{}){x}}'", "gh api graphql -f query='mutation{enqueuePullRequest(input:{}){x}}'",
                "gh api graphql -f query='mutation{deleteBranchProtectionRule(input:{}){x}}'",
                "gh api graphql -f query='mutation{updateRepositoryRuleset(input:{}){x}}'",
                "gh api https://api.github.com/graphql -f query='mutation{updateRef(input:{}){x}}'",
                "gh api graphql -F query=@q.graphql", "gh api graphql -F query=@q", "gh api graphql --input q.json", 'gh api graphql -f query="$Q"',
                'gh api graphql -f query="$(cat q)"', 'gh api graphql -f "$FIELDS"',
                "gh api graphql -f query='mutation{createLinkedBranch(input:{}){x}}'", "gh api graphql -f query='mutation{revertPullRequest(input:{}){x}}'",
                'gh api graphql -f query="$(cat a)$(cat b)"', 'gh api graphql -f query="$A $B"', 'gh api graphql -f query="$q}}" --jq .x',
                'gh api graphql -f query="$q {x}"', 'gh api graphql -f query="`cat q`"', 'gh api graphql -f query="$(cat "q (1)")"',
                """gh api graphql -f query="$(python3 -c 'print(open("q").read())')\"""",
                """gh api graphql -f query="$(sed 's/{(a)/b/' q)\"""", 'gh api graphql -f query="query { $(cat f) }"', 'gh api graphql -f query="query { `cat f` }"',
                'gh api graphql -f "$A$B"', 'gh api graphql -f "${K}y=$V"',
                # The rest of the document in a variable, and a comment that a lone carriage return ends.
                'gh api graphql -f query="mutation ${BODY}"', 'gh api graphql -f query="mutation${BODY:-x}"',
                # Outside braces and parentheses a document holds names and `@`, and no brace closes nothing.
                'gh api graphql -f query="query { a } *"', "gh api graphql -f query='query { a } \\\\ b'",
                "gh api graphql -f query='query { a } } mutation { { updateRef(input:{}) { x } }'",
                "gh api graphql -f query='query { a(x: 1)) } mutation { updateRef(input:{}) { x } ('",
                "gh api graphql -f query='query { a } ) mutation { updateRef } ('",
                # A heredoc's closing word inside what is taken for its text: something else runs between.
                'gh api graphql -f query="$(cat <<E\nquery {\nE\ncat m\ncat <<E\n}\nE\n)"',
                'gh api graphql -f query="mutation $BODY"','gh api graphql -f query="mutation M(\\$i: X!) $BODY"',
                "gh api graphql -f query='mutation '\"$BODY\"", 'gh api graphql -f query="query { a } $REST"',
                'gh api graphql -f query="$(cat <<E\nmutation $BODY\nE\n)"',
                "gh api graphql -f query='query { a } # b\rmutation { updateRef(input:{}) { x } }'",
                # A mutation that is not on the list, however it is asked for.
                "gh api graphql -f query='mutation{createRepository(input:{}){x}}'", "gh api graphql -f query='mutation{createDeployment(input:{}){x}}'",
                "gh api graphql -f query='mutation{a: addReaction(input:$a){x} b: updateRef(input:$b){x}}'",
                "gh api graphql -f query='query Q { a } mutation R { mergeBranch(input:{}) { x } }'",
                "gh api graphql -f query='mutation M($i: X!) { ...f } fragment f on Mutation { updateRef(input: $i) { x } }'",
                "gh api graphql -f query='mutation { ... on Mutation { updateRef(input:{}) { x } } }'",
                "gh api graphql -f query='mutation { addReaction @skip(if: false) (input:{}) { x } updateRef(input:{}) { x } }'",
                "gh api graphql -f query='mutation { addComment(input:{body:\"}\"}) { x } updateRef(input:{}) { x } }'",
                "gh api graphql -f query='mutation {\n # }\n updateRef(input:{}) { x } }'",
                'gh api graphql -f query="mutation { $M(input: {}) { x } }"', "gh api graphql -f query='mutation { addReaction(input:{}) { x }'",
                "gh api graphql -f query=\"$(cat <<'E'\nmutation { updateRef(input:{}) { x } }\nE\n)\"",
                "gh api graphql -f query=\"$(cat <<'E'\nquery { a }\nE\n)$(cat m)\"",
                "gh api graphql -f query='query { a }' -f query='mutation { updateRef(input:{}) { x } }'"):
            self.assertEqual(self.ra.merge_rule(command), what, command)
        for command in (
                # A read, of any route.
                "gh api repos/o/r/git/refs/heads/main", "gh api repos/o/r/contents/README.md --jq .content",
                "gh api repos/o/r/pulls/5/merge", "gh api repos/o/r/branches/main/protection", "gh api -X HEAD repos/o/r/merges",
                "gh api -X GET repos/o/r/commits -f sha=main", "gh api --method=GET search/issues -f q=merges",
                'gh api "$ROUTE"', "gh api -q .merged repos/o/r/pulls/5",
                "gh api graphql -f query='query($n: Int!) { r { pullRequest(number: $n) { id } } }' -F n=5",
                "gh api graphql -f query='{ viewer { login } }'", "gh api graphql -f query='query {\r\n a # b\r\n}'",
                'gh api graphql -f query="query(\\$n: Int!) @d(a: \\$n) { r(n: \\$n) { id } }"',
                'gh api graphql -f query="{ r { $1(first: 50) { id } } }"',
                "gh api graphql -f query='\n  # a note\n  query Q($n: Int!) { r(n: $n) { mutation } }'",
                "gh api graphql -f query=\"$(cat <<'E'\nquery { repository(owner: \"o\") { id } }\nE\n)\"",
                "gh api graphql -f query=\"$(cat <<'E'\nmutation { resolveReviewThread(input: {threadId: \"x\"}) { thread { id } } }\nE\n)\" -F n=5",
                "gh api graphql -f query='mutation($id: ID!) { a: addReaction(input: {subjectId: $id, content: EYES}) { x } }'",
                "gh api graphql -f query='mutation { addComment(input: {subjectId: \"x\", body: \"updateRef } {\"}) { x } }'",
                "gh api graphql -f query='mutation M @d(a: {b: 1}) {\n # updateRef\n markPullRequestReadyForReview(input:{}) { x } }'",
                "gh api graphql -f query='mutation { addComment(input: {body: \") updateRef\"}) @include(if: true) { x } }'",
                "gh api graphql -f query='mutation M { addReaction(input:{}) { x } } query Q { viewer { login } }'",
                "gh api graphql -f query='mutation { resolveReviewThread(input: {threadId: \"x\"}) { thread { id } } }'",
                # Writes that move no branch.
                'gh api repos/o/r/statuses/"$(gh pr view 5 --json headRefOid -q .headRefOid)" -f state=success -f context=audit',
                'gh api "repos/$REPO/statuses/$(git rev-parse origin/x)" -f state=success',
                "gh api repos/{owner}/{repo}/issues/5/labels -f 'labels[]=x'",
                "gh api -X DELETE repos/o/r/issues/5/labels/audit%3A%20needed", "gh api repos/o/r/labels -f name=x",
                "gh api repos/o/r/pulls -f title=x", "gh api -X PATCH repos/o/r/pulls/5 -f body=x",
                "gh api repos/o/r/pulls/5/comments/7/replies -f body=x", "gh api repos/o/r/pulls/5/reviews -f event=COMMENT",
                "gh api repos/o/r/issues/$N/comments -f body=x", "gh api -X DELETE repos/$REPO/issues/comments/$ID",
                "gh api -X POST repos/$O/$R/actions/runs/$ID/rerun", "gh api -X POST repos/$O/r/actions/jobs/7/rerun",
                "gh api repos/o/r/commits/abc/comments -f body=x", "gh api -X PATCH repos/o/r/issues/5 -f state=closed",
                "gh api gists -F 'files[a][content]=@a'", "gh api markdown -f text=x",
                "gh api 'repos/o/r/pulls/5?x=1' -f body=x", "gh api 'repos/o/r/pulls/5#x' -f body=x",
                "gh api -X PATCH https://api.github.com/repos/o/r/pulls/5 -f body=x",
                "gh api repos/:owner/:repo/statuses/abc -f state=success",
                # `$R` for `repos/OWNER/NAME`, as auditors write it.
                'gh api $R/statuses/$H -f state=success -f context=audit', 'gh api "$R/issues/5/comments" -F body=@f',
                'gh api -X DELETE "$R/issues/5/labels/audit:%20passed"', "gh api -X PATCH $R/pulls/5 -F body=@f",
                # A flag's value is no route.
                "gh api -f body=repos/o/r/git/refs repos/o/r/issues/5/comments",
                "gh api -q repos/o/r/git/refs repos/o/r/issues -f title=x"):
            self.assertIsNone(self.ra.merge_rule(command), command)
        command = "gh api -X PATCH repos/o/r/git/refs/heads/x -f sha=a"
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value="/r"):
            self.assertIn("(%s)" % what, self.ra.guard_reason(command, self.tmp.name) or "")
            self.assertIn("(a merge, in a form", self.ra.guard_reason("$S -n " + command, self.tmp.name) or "")
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value=None):
            self.assertIsNone(self.ra.guard_reason(command, self.tmp.name))

    def test_a_gh_command_that_moves_or_makes_a_branch_or_a_tag_is_refused(self):
        for command, what in (
                ("gh pr update-branch", "gh pr update-branch"), ("gh pr update-branch 5 --rebase", "gh pr update-branch"),
                ("gh -R o/r pr update-branch 5", "gh pr update-branch"), ("gh pr -R o/r update-branch 5", "gh pr update-branch"),
                ("/usr/bin/gh pr update-branch 5", "gh pr update-branch"), ("sh -c 'gh pr update-branch 5'", "gh pr update-branch"),
                ("gh pr revert 5", "gh pr revert"), ("gh pr revert 5 -t x -b y --draft", "gh pr revert"),
                ("gh issue develop 5", "gh issue develop"), ("gh issue develop 5 -c", "gh issue develop"),
                ("gh issue develop -n x 5 --base main", "gh issue develop"), ("gh issue -R o/r develop 5", "gh issue develop"),
                ("gh issue develop 5 -n -l", "gh issue develop"), ("gh issue develop 5 --list=false", "gh issue develop"),
                ("gh repo sync", "gh repo sync"), ("gh repo sync o/fork --force", "gh repo sync"),
                ("gh repo edit --default-branch x", "gh repo edit"), ("gh repo edit o/r --enable-auto-merge", "gh repo edit"),
                ("gh release create v1", "gh release create"), ("gh release new v1 --target x", "gh release new"),
                ("gh release -R o/r create v1", "gh release create"), ("gh release -t x create v1", "gh release create"),
                ("gh repo -t x sync", "gh repo sync"), ("gh skill -t x publish", "gh skill publish"),
                ("gh agent-task -t x create y", "gh agent-task create"), ("gh issue -t x develop 5", "gh issue develop"), ("gh release edit v1 --tag v2", "gh release edit"),
                ("gh release delete v1 --cleanup-tag -y", "gh release delete"),
                ("gh pr close 5 -d", "gh pr close --delete-branch"),
                ("gh pr close -d 5", "gh pr close --delete-branch"),
                ("gh pr close 5 --delete-branch", "gh pr close --delete-branch"),
                ("gh pr close 5 --delete-branch=true", "gh pr close --delete-branch"),
                ("gh pr close 5 -c done -d", "gh pr close --delete-branch"),
                ("gh pr close 5 --delete-branch=false -d", "gh pr close --delete-branch"),
                ("gh issue develop 5 -l=false", "gh issue develop"), ("gh repo delete o/r --yes", "gh repo delete"),
                ("gh repo rename x", "gh repo rename"), ("gh repo archive o/r", "gh repo archive"),
                ("gh repo deploy-key add k.pub", "gh repo deploy-key add"),
                ("gh repo deploy-key -R o/r add k.pub -w", "gh repo deploy-key add"),
                ("gh skill publish", "gh skill publish"), ("gh skills publish d", "gh skills publish"),
                ("gh agent-task create 'fix it'", "gh agent-task create"), ("gh agent-tasks create x", "gh agent-tasks create"),
                ("gh agent create x", "gh agent create"), ("gh agents create x", "gh agents create")):
            self.assertEqual(self.ra.merge_rule(command), what, command)
        for command in (
                "gh pr view 5 --json headRefOid", "gh pr checks 5", "gh pr diff 5", "gh pr list", "gh pr checkout 5",
                "gh pr create --draft --base main --body-file f", "gh pr ready 5", "gh pr close 5",
                "gh pr close 5 -c -d", "gh pr close 5 --comment --delete-branch", "gh pr close 5 --delete-branch=false",
                "gh pr edit 5 --title 'update-branch'", "gh issue develop --list 5", "gh issue develop 5 -l",
                "gh issue view 5", "gh issue list --search 'repo sync'", "gh repo view", "gh repo clone o/r",
                "gh release view v1", "gh release list", "gh release download v1", "gh run rerun 7",
                "git commit -m 'gh pr revert'", "echo gh repo sync", "rg 'gh issue develop' docs",
                "gh issue develop 5 -l=true", "gh pr close 5 -d=false", "gh repo deploy-key list",
                "gh repo deploy-key delete 5", "gh skill install x", "gh agent-task list", "gh agent view 1"):
            self.assertIsNone(self.ra.merge_rule(command), command)
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value="/r"):
            self.assertIn("(gh pr update-branch)", self.ra.guard_reason("gh pr update-branch 5", self.tmp.name) or "")
            self.assertIn("merge origin/main", self.ra.guard_reason("gh pr update-branch 5", self.tmp.name) or "")
            # Where the reader can't tell which words run, and with a variable before the subcommand.
            for command in ("{ c='gh pr update-branch'; }", "{ c='gh pr revert 5'; }", "{ c='gh issue develop 5'; }",
                            "{ c='gh repo sync'; }", "{ c='gh repo edit'; }", "{ c='gh release create v1'; }",
                            "{ c='gh release new v1'; }", "{ c='gh pr close 5 -d'; }",
                            "{ c='gh pr close 5 --delete-branch'; }", "gh $X pr update-branch 5", "gh pr $X revert 5",
                            "gh repo $X sync", "gh release $X create v1", "$GH repo sync", "{ c='gh repo delete o/r'; }",
                            "{ c='gh repo rename x'; }", "{ c='gh repo archive'; }", "{ c='gh repo deploy-key add k'; }",
                            "{ c='gh skill publish'; }", "{ c='gh skills publish'; }", "{ c='gh agent-task create x'; }",
                            "{ c='gh agent create x'; }", "{ c='gh pr -R o/r update-branch 5'; }",
                            "{ c='gh pr close 5 --comment all the work is done now -d'; }", "gh pr $X close 5 -d",
                            # A quoted `;` or `|`, and more flags, where a variable names the command.
                            '$GH pr close 5 --comment "superseded; see 6" --delete-branch',
                            '$SUDO -n gh pr close 5 -c "a | b" -d', 'gh pr $X close 5 -c "a && b" -d',
                            "$GH pr close 5 -dR o/r", "$GH pr close 5 -dc done", "$GH pr close 5 -dcsee-6",
                            "$GH pr --repo o/r --hostname github.com update-branch 5",
                            '$GH pr -R "$(git remote get-url origin | cut -d/ -f2)" update-branch 5',
                            # In a line with a block too.
                            '{ $GH pr close 5 -c "a; b" -d; }', "{ $GH pr --repo o/r --hostname h update-branch 5; }",
                            "gh repo deploy-key $X add k", "gh repo deploy-key -R o/r $X add k", "gh skill $X publish",
                            "gh skills $X publish", "gh agent-task $X create x", "gh agent-tasks $X create x",
                            "gh agent $X create x", "gh agents $X create x"):
                self.assertIn("(a merge, in a form", self.ra.guard_reason(command, self.tmp.name) or "", command)
            # The words that ordinary commands have too count only near their `gh` subcommand.
            for command in ("{ gh pr view 5; }", "{ gh pr close 5; }", "{ gh release view v1; }", "gh repo $X view",
                            "{ gh pr close 5; ls -d x; }", "{ ls -d x; gh pr close 5; }", "{ gh pr close 5 && ls -d x; }",
                            "{ gh pr close 5 | cut -d: -f1; }", "{ gh pr view 5; echo a new release; }",
                            "{ git log --grep 'repo: edit'; gh pr view 5; }", "{ gh pr view 5; echo close -d; }",
                            "{ gh repo view; echo then we may or may not sync; }",
                            "{ gh release view v1; echo whether to create one; }",
                            "{ gh pr list --search \"why did we need that revert\"; }", '$GH pr close 5 -c "a; b"',
                            "gh repo deploy-key list $R", "gh repo deploy-key $X list", "gh skill $X list",
                            "$GH repo view", "{ $RG -n 'release create' docs; }"):
                self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value=None):
            self.assertIsNone(self.ra.guard_reason("gh pr update-branch 5", self.tmp.name))

    def test_a_coding_agent_is_assigned_nothing(self):
        what = "assigning a coding agent"

        def graphql(body, more=""):
            return "gh api graphql -f query='mutation%s { %s { clientMutationId } }'" % (more, body)

        for command in (
                "gh issue create -t x --assignee @copilot", "gh issue create -a Copilot -t x", "gh issue new -acopilot",
                "gh issue create -a=@copilot", "gh issue create --assignee=alice,@copilot",
                "gh issue create -a alice -a copilot-swe-agent", "gh issue create -wa copilot",
                "gh issue edit 5 --add-assignee @copilot", "gh issue -R o/r edit 5 --add-assignee 'copilot-swe-agent[bot]'",
                "gh pr edit 5 --add-assignee=@copilot", "gh pr create -a @copilot", "gh pr new -a claude",
                "gh issue edit 5 --add-assignee codex", "gh issue edit 5 --add-assignee anthropic-code-agent",
                "gh issue edit 5 --add-assignee openai-code-agent", "gh issue edit 5 --add-assignee devin-ai-integration",
                "gh issue edit 5 --add-assignee google-labs-jules", "gh issue edit 5 --add-assignee cursor",
                "gh issue edit 5 --add-assignee cursoragent", "gh issue edit 5 --add-assignee 'some-new-agent[bot]'",
                'gh issue edit 5 --add-assignee "$WHO"', 'gh issue create -a "$(cat who)"', "gh issue create -a `cat who`",
                # REST.
                "gh api repos/o/r/issues/5/assignees -f 'assignees[]=copilot-swe-agent[bot]'",
                "gh api -X POST repos/o/r/issues/5/assignees -f assignees[]=Copilot",
                "gh api repos/o/r/issues -f title=x -f 'assignees[]=alice' -f 'assignees[]=copilot'",
                "gh api -X PATCH repos/o/r/issues/5 -f assignee=copilot",
                "gh api -X PATCH repos/o/r/issues/5 --raw-field 'assignees[]=copilot'",
                "gh api -X PATCH repos/o/r/issues/5 -F 'assignees[]=@who'", "gh api -X PATCH repos/o/r/issues/5 --field assignee=@-",
                "gh api -X PATCH repos/o/r/issues/5 -f 'assignees[]=$WHO'", """gh api -X PATCH repos/o/r/issues/5 -f 'assignees=["copilot"]'""",
                "gh api repos/o/r/issues/5/assignees --input body.json", "gh api -X PATCH repos/o/r/issues/5 --input -",
                "gh api repos/o/r/issues --input b.json", "gh api $R/issues/$N/assignees --input f",
                "gh api repos/o/r/issues/5/assignees -f 'agent_assignment[base_branch]=main'",
                'gh api -X PATCH repos/o/r/issues/5 -f "$KEY=copilot"',
                # GraphQL: by login, by an ID that can't be read, and through a variable.
                graphql('replaceActorsForAssignable(input: {assignableId: "x", actorLogins: ["copilot-swe-agent"]})'),
                graphql('replaceActorsForAssignable(input: {assignableId: "x", actorLogins: ["alice", "copilot-swe-agent[bot]"]})'),
                graphql('replaceActorsForAssignable(input: {assignableId: "x", actorLogins: "Copilot"})'),
                graphql('replaceActorsForAssignable(input: {assignableId: "x", actorIds: ["BOT_x"]})'),
                graphql('addAssigneesToAssignable(input: {assignableId: "x", assigneeIds: ["y"]})'),
                graphql('addAssigneesToAssignable(input: {assignableId: "x", assigneeIds: $ids})', "($ids: [ID!]!)") + " -f 'ids[]=B'",
                graphql('createIssue(input: {repositoryId: "r", title: "t", agentAssignment: {baseRef: "main"}})'),
                graphql('createIssue(input: {repositoryId: "r", title: "t", assigneeIds: ["B"]})'),
                graphql('updatePullRequest(input: {pullRequestId: "p", assigneeIds: ["B"]})'),
                graphql('addProjectV2DraftIssue(input: {projectId: "p", title: "t", assigneeIds: ["B"]})'),
                graphql('updateProjectV2DraftIssue(input: {draftIssueId: "d", assigneeIds: ["B"]})'),
                "gh issue edit 5 --add-assignee=", "echo x | xargs -I{} gh api repos/o/r/issues/5/assignees -f {}",
                "echo x | xargs gh api repos/o/r/issues/5/assignees -f", "gh api -X POST 'repos/o/r/issues/5?$Q'",
                # The login comes from a pipe, or stands in the query of a write.
                "echo copilot | xargs gh issue edit 5 --add-assignee",
                "echo copilot | xargs -I{} gh issue edit 5 --add-assignee {}",
                "echo copilot | xargs -I{} gh api repos/o/r/issues/5/assignees -f assignees[]={}",
                "gh api -X POST 'repos/o/r/issues/5/assignees?assignees[]=Copilot'",
                "gh api -X PATCH 'repos/o/r/issues/5?assignees%5B%5D=copilot-swe-agent%5Bbot%5D'",
                "gh api -X POST 'repos/o/r/issues?title=x&assignee=claude'",
                graphql('updateIssue(input: {id: "x", assignees: [{actorId: "B"}]})'),
                graphql('addAssigneesToAssignable(input: {assignableId: "x", assignees: [{actorId: "B"}]})'),
                graphql('replaceActorsForAssignable(input: {assignableId: "x", assignees: [{actorId: "B"}]})'),
                graphql('updateIssue(input: {id: "x", assignees: $a})', "($a: [AssigneeUpdateInput!])") + " -f 'a[][actorId]=B'",
                graphql("updateIssue(input: $in)", "($in: UpdateIssueInput!)") + " -f 'in[assignees][][actorId]=B'",
                graphql('replaceActorsForAssignable(input: {assignableId: "x", actorLogins: """copilot-swe-agent"""})'),
                graphql("updateIssue(input: $in)", "($in: UpdateIssueInput!)") + " -f 'in[assigneeIds][]=x'",
                graphql("updateIssue(input: $in)", "($in: UpdateIssueInput!)") + " -F 'in[agentAssignment][baseRef]=main'",
                graphql("replaceActorsForAssignable(input: $in)", "($in: X!)") + " -f 'in[actorLogins][]=copilot-swe-agent'",
                graphql('replaceActorsForAssignable(input: {assignableId: "x", actorLogins: $l})', "($l: [String!])") + " -f 'l[]=alice'",
                graphql('replaceActorsForAssignable(input: {assignableId: "x", actorLogins: [$one]})', "($one: String!)") + " -f one=alice",
                "gh api graphql -f query=\"$(cat <<'E'\nmutation { updateIssue(input: {id: \"x\", assigneeIds: [\"y\"]}) { x } }\nE\n)\""):
            self.assertEqual(self.ra.merge_rule(command), what, command)
        for command in (
                "gh issue create -t x -b y", "gh issue create -a @me", "gh issue create --assignee alice,bob",
                "gh issue edit 5 --add-assignee alice", "gh issue edit 5 --add-assignee copilot-fan",
                "gh issue edit 5 --remove-assignee @copilot", "gh issue edit 5 --add-label copilot",
                "gh issue create -t '-a copilot' -b '--assignee @copilot'", "gh issue create --title '-a copilot'", "gh issue create --body --assignee=copilot",
                "gh issue list --assignee @copilot", "gh pr list -a copilot", "gh pr edit 5 --add-reviewer @copilot",
                "gh search issues assignee:copilot",
                "gh api repos/o/r/issues/5/assignees -f 'assignees[]=alice'",
                "gh api -X DELETE repos/o/r/issues/5/assignees -f 'assignees[]=copilot'",
                "gh api -X GET repos/o/r/issues -f assignee=copilot", "gh api 'repos/o/r/issues?assignee=copilot'",
                "gh api -X PATCH repos/o/r/issues/5 -f 'assignees[]='", "gh api -X POST 'repos/o/r/issues?assignee=alice'",
                "gh api -X DELETE 'repos/o/r/issues/5/assignees?assignees[]=copilot'",
                "gh api repos/o/r/issues/5/comments --input body.json", "gh api repos/o/r/issues/comments/5 --input b.json",
                "gh api repos/o/r/issues/5/labels --input l.json", "gh api repos/o/r/issues -f title=x -f body=copilot",
                graphql('replaceActorsForAssignable(input: {assignableId: "x", actorLogins: ["alice", "bob"]})'),
                graphql("replaceActorsForAssignable(input: $in)", "($in: X!)") + " -f 'in[actorLogins][]=alice'",
                graphql('addComment(input: {subjectId: "x", body: "assigneeIds agentAssignment actorIds"})'),
                "gh api graphql -f query='mutation { updateIssue(input: {id: \"x\", title: \"t\"}) { issue { assignees(first: 5) { nodes { login } } } } }'",
                graphql('removeAssigneesFromAssignable(input: {assignableId: "x", assigneeIds: ["y"]})'),
                "gh api graphql -f query='query { repository { issue(number: 1) { assignees { nodes { login } } } } }'"):
            self.assertIsNone(self.ra.merge_rule(command), command)
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value="/r"):
            said = self.ra.guard_reason("gh issue edit 5 --add-assignee @copilot", self.tmp.name) or ""
            self.assertIn("(%s)" % what, said)
            self.assertIn("start no other agents", said)
            for command in (
                    "{ c='gh issue edit 5 --add-assignee @copilot'; }", "{ c='gh issue create -a copilot'; }",
                    "{ c='gh issue create -acopilot'; }", "{ c='gh issue create --assignee=alice,claude'; }",
                    "{ c='gh api repos/o/r/issues/5/assignees -f assignees[]=copilot-swe-agent[bot]'; }",
                    "{ c='gh api repos/o/r/issues -f assignee=some-agent[bot]'; }",
                    "{ c='gh api graphql -f query=mutation{createIssue(input:{agentAssignment:{}}){x}}'; }",
                    """{ c='gh api graphql -f query=mutation{replaceActorsForAssignable(input:{actorLogins:["copilot-swe-agent"]}){x}}'; }""",
                    "{ c='gh api graphql -f query=mutation{updateIssue(input:{assignees:[{actorId:B}]}){x}}'; }",
                    "$GH issue edit 5 --add-assignee @copilot", "gh issue $X 5 --add-assignee claude"):
                self.assertIn("(%s, in a form" % what, self.ra.guard_reason(command, self.tmp.name) or "", command)
            for command in ("{ gh issue edit 5 --add-assignee @me; }", "{ rex-agent tell claude hi; ls -a; gh pr view 5; }",
                            "{ gh issue list; echo ask copilot; }", "$GH issue view 5", "{ ls -a claude; }",
                            "{ ls -a ~/.claude; gh pr view 5; }", "{ cp -a tools/claude x; gh pr checks 5; }",
                            "{ gh issue list -a claude; }", "{ ./tool --add-assignee claude; }"):
                self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value=None):
            self.assertIsNone(self.ra.guard_reason("gh issue edit 5 --add-assignee @copilot", self.tmp.name))

    def test_a_rule_that_fails_refuses_the_command(self):
        """A hook that fails lets its command run, so a failure in any rule refuses it."""
        for name in ("_segments", "merge_rule", "worker_pr_only_repo", "comment_rule", "mention_rule", "persons_decision",
                     "muster_force", "muster_outside", "renames_session", "kill_rule", "beyond_rule"):
            command = "gh pr merge 5" if name == "worker_pr_only_repo" else "true"
            for error in (ValueError, TypeError, KeyError, MemoryError, SystemExit, KeyboardInterrupt):
                with mock.patch.object(self.ra, name, side_effect=error("planted")):
                    said = self.ra.guard_reason(command, self.tmp.name) or ""
                self.assertIn("its guard failed on it (%s: " % error.__name__, said, name)

    def test_a_hook_that_fails_refuses_the_call(self):
        """Claude Code blocks on exit 2, Antigravity on a deny on exit 0; anything else runs the call."""
        run = os.path.join(self.tmp.name, "run")
        os.makedirs(run)
        claude = {"tool_name": "Bash", "tool_input": {"command": "true"}, "cwd": self.tmp.name}
        agy = {"toolCall": {"name": "run_command", "args": {"CommandLine": "true"}}}

        def hook(event, data, name=None, error=RuntimeError("planted")):
            out, err, code = io.StringIO(), io.StringIO(), None
            with mock.patch.object(self.ra, name, side_effect=error) if name else contextlib.nullcontext(), \
                    mock.patch.dict(os.environ, {"REX_AGENT_RUN": run}), \
                    mock.patch.object(sys, "stdin", io.StringIO(data if isinstance(data, str) else json.dumps(data))), \
                    contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                try:
                    self.ra.cmd_hook(argparse.Namespace(event=event))
                except SystemExit as e:
                    code = e.code
            return code, out.getvalue(), err.getvalue()

        huge = "gh pr comment 5 -b '&#%s;'; pkill -x nosuch" % ("1" * 5000)
        for event, data, name in (
                ("guard", claude, "guard_reason"), ("guard", claude, "guard"), ("guard", claude, "muster_worker_env"),
                ("guard", "not json", None), ("guard", "[1]", None), ("subagent", claude, "subagent_guard"),
                ("subagent", "not json", None), ("agy-guard", agy, "guard_reason"), ("agy-guard", agy, "muster_worker_env"),
                ("agy-guard", "not json", None), ("agy-subagent", agy, "agy_subagent_guard"),
                # A call that isn't there, or that names no tool, can't be judged.
                *((event, data, None) for event in ("guard", "subagent", "agy-guard", "agy-subagent")
                  for data in ("", "{}", '{"tool_name": null, "toolCall": null}', '{"tool": "Bash", "command": "true"}')),
                *((event, {"tool_name": tool, "toolCall": {"name": tool}}, None)
                  for event in ("guard", "subagent", "agy-guard", "agy-subagent") for tool in (" ", 5, ["Bash"], {"name": "Bash"})),
                *(("guard", dict(claude, **more), None) for more in (
                    {"tool_input": None}, {"tool_input": {"cmd": "true"}}, {"tool_name": "PowerShell", "tool_input": {}}))):
            code, out, err = hook(event, data, name)
            if event.startswith("agy-"):
                said = json.loads(out)
                self.assertEqual((code, said["decision"]), (None, "deny"), (event, name))
                said = said["reason"]
            else:
                self.assertEqual((code, out), (2, ""), (event, name))
                said = err
            self.assertIn("rex-agent blocked this", said, (event, name))
            self.assertIn("quote this message in your report", said, (event, name))
        self.assertEqual(hook("guard", claude, "guard_reason", SystemExit(0))[0], 2)
        self.assertEqual(hook("guard", dict(claude, tool_input={"command": huge}))[0], 2)
        # What is allowed still runs, also where the record that an auditor's push needs fails.
        self.assertEqual(hook("guard", claude), (None, "", ""))
        self.assertEqual(hook("guard", claude, "audit_push_before"), (None, "", ""))
        self.assertEqual(hook("guard", {"tool_name": "Monitor", "tool_input": {}}), (None, "", ""))  # a WebSocket
        self.assertEqual(hook("agy-guard", agy), (None, "", ""))
        # Where the run folder is gone, the session is still a worker's. No folder named is none.
        run = os.path.join(self.tmp.name, "gone")
        for event in ("guard", "subagent"):
            code, _, err = hook(event, claude)
            self.assertEqual(code, 2, event)
            self.assertIn("run folder", err, event)
        for event in ("agy-guard", "agy-subagent"):
            self.assertIn("run folder", json.loads(hook(event, agy)[1])["reason"], event)
        self.assertEqual(hook("stop", claude), (None, "", ""))
        run = ""
        self.assertEqual(hook("guard", claude), (None, "", ""))

    def test_a_worker_with_no_folder_to_go_by_is_taken_to_be_pr_only(self):
        """Its meta.json unread and the call's cwd none: a merge is refused, not let through."""
        run = os.path.join(self.tmp.name, "run")
        os.makedirs(run)
        gone = os.path.join(self.tmp.name, "gone")
        with mock.patch.dict(os.environ, {"REX_AGENT_RUN": run}):
            for meta in (None, "{", "{}", json.dumps({"repo": gone})):
                if meta is not None:
                    with open(os.path.join(run, "meta.json"), "w") as f:
                        f.write(meta)
                for cwd in (gone, None, ""):
                    said = self.ra.guard_reason("gh pr merge 5", cwd) or ""
                    self.assertIn("(gh pr merge): this worker's repository", said, (meta, cwd))
                # A folder that can be judged is judged.
                self.assertIsNone(self.ra.guard_reason("gh pr merge 5", self.tmp.name), meta)
        with mock.patch.dict(os.environ):
            os.environ.pop("REX_AGENT_RUN", None)
            self.assertIsNone(self.ra.guard_reason("gh pr merge 5", gone))

    def test_a_body_that_the_reader_fails_on_is_refused(self):
        """The hook lets a command run where the guard fails, whatever else is in the command."""
        for body in ("&#%s;" % ("1" * 5000), r"\u{%s}" % ("f" * 5000)):
            for command in ("gh pr comment 5 -b '%s'; pkill -x nosuch" % body, "$GH pr comment 5 -b '%s'; pkill -x nosuch" % body):
                self.assertIn("rex-agent blocked", self.ra.guard_reason(command, self.tmp.name) or "", command[:40])

    def test_a_mention_counts_however_its_backslashes_and_entities_are_read(self):
        """GitHub, GraphQL, JSON, Markdown and a shell each read them their own way."""
        mentions = "(mentioning a coding agent"
        comment = "gh pr comment 5 -b '%s'"
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value="/r"):
            for body in (r"x\@copilot",  # only as written
                         r"\u0040copilot", r"\u{40}claude", r"x\u000A\u0040copilot",  # only decoded
                         r"x\a@copilot", r"x\u0061@copilot", r"@copilot\_x",  # only as a blank
                         r"x\n\u0040copilot",  # a blank for the `\n`, its character for the other
                         r"x\t\u0040copilot", r"\u0040claude\\a",  # so for every other escape
                         r"x\n@co\pilot", r"x\t@co\pilot",  # an escape that is its character beside blanks
                         r"@curso\r", r"@devi\n-ai-integration",  # only without backslashes
                         "@&#99;opilot", r"@\u0026#99;opilot", r"x\a&#64;copilot",  # with entities decoded
                         "@copilot&#45;x",  # only before they are
                         r"a\\n@copilot", r"a\\\\n@copilot", r"a \\u0040copilot",  # a run counts as one
                         r"Done.\n@copilot"):
                self.assertIn(mentions, self.ra.guard_reason(comment % body, self.tmp.name) or "", body)
            for body in (r"\nsomeone@copilot.example.com", r"\tsomeone@claude.example.com", r"see \@alice", r"C:\new\build @copilot-fan",
                         r"\u0040claude/reviewers", "costs $5 &amp; a &lt;tag&gt;", r"ask copilot\nclaude",
                         r"\u{ffffffffff} fine"):
                self.assertIsNone(self.ra.guard_reason(comment % body, self.tmp.name), body)
            # Wherever a body is checked, and behind a variable that names the command.
            for command in (
                    r"gh pr close 5 -c '\u0040copilot'", r"gh api repos/o/r/issues/5/comments -f body='\u0040copilot'",
                    r"gh pr edit 5 --body '\u0040copilot'", r"gh api -X PATCH repos/o/r/pulls/5 -f body='\u0040copilot'",
                    r"""gh api graphql -f query='mutation($b: String!) { updateIssue(input: {body: $b}) { x } }' -f b='\u0040copilot'""",
                    r"""gh api graphql -f query='mutation($b: String!) { addComment(input: {body: $b}) { x } }' -f b='\u0040copilot'""",
                    'gh api graphql -f query="$(cat <<E\nmutation { addComment(input: {body: \\"x\\\\n@copilot\\"}) { x } }\nE\n)"',
                    r"$GH pr comment 5 -b '\u0040copilot'",
                    r"""$GH api graphql -f query='mutation { addComment(input: {body: "x\u000A@copilot"}) { x } }'""",
                    r"""{ gh api graphql -f query='mutation { addComment(input: {body: "\u0040copilot"}) { x } }'; }""",
                    "$GH pr comment 5 -b '@co''pilot'", """{ c='gh pr comment 5 -b @co""pilot'; }"""):
                self.assertIn(mentions, self.ra.guard_reason(command, self.tmp.name) or "", command)

    def test_a_body_in_single_quotes_is_read_however_its_words_are_joined(self):
        """An apostrophe ends the quotes and starts them again (`'it'\''s'`): a `$` or a backtick that
        stays inside them is text. One that the shell reads still makes the body unreadable. Only a
        command at the top of the line is judged so: elsewhere the body must stand as `'VALUE'`."""
        unread, api = "a comment that can't be read", "gh api repos/o/r/issues/5/comments"
        query = """gh api graphql -f query='mutation { addComment(input: {body: "%s"}) { x } }'"""
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value="/r"):
            for command in (
                    r"""gh pr comment 99 --body 'see `foo`, it'\''s fine'""", r"""gh pr comment 99 --body 'costs $5, it'\''s fine'""",
                    r"""gh pr comment 99 --body='costs $5, it'\''s fine'""", r"""gh pr comment 99 -b'$HOME and `x`, it'\''s'""",
                    r"""gh pr comment 99 -b 'a $(date)'"'"'s'""", r"""gh pr comment 99 -b $'it\'s $5 `x`'""",
                    r"""gh pr comment 99 -b 'a $x'' and `y`'""", r"""gh pr close 99 -c 'cost $5, it'\''s'""",
                    r"""gh pr review 99 -c -b 'it'\''s `x`'""", r"""%s -f body='it'\''s `x` $5'""" % api,
                    r"""%s --raw-field=body='it'\''s $5'""" % api, query % r"""it'\''s $5, for $x""",
                    # At the top of the line, whatever runs before or beside it.
                    r"""cd /tmp; gh pr comment 99 --body 'costs $5, it'\''s fine'""", r"""cd /tmp && (gh pr comment 99 -b 'it'\''s $5') | cat""",
                    r"""if true; then { gh pr comment 99 -b 'it'\''s $5'; }; fi <<< 'x'""",
                    r"""env A=1 timeout 5 gh pr comment 99 -b 'it'\''s $5'""", r"""bash -c 'gh pr comment 99 -b '\''costs $5'\'''""",
                    r"""bash <<< 'gh pr comment 99 -b '\''costs $5'\'''""",
                    "bash <<'E'\ngh pr comment 99 -b '$5'\nE", "bash <<E\ngh pr comment 99 -b 'it'\\''s fine'\nE",
                    "cat <<E\n$(gh pr comment 99 -b '$5')\nE", "parallel gh pr comment 99 -b 'all fine' ::: x",
                    """xargs gh pr comment 99 -b 'it'\\''s $5'""",
                    r"""sudo -u x gh pr comment 99 -b 'it'\''s $5'""", r"""rex run -- gh pr comment 99 -b 'it'\''s $5'""",
                    "x=`gh pr comment 99 -b '$5'`", "x=\"`gh pr comment 99 -b '$5'`\"",
                    "bash <<'E'\ngh pr comment 99 -b '$5'", "gh pr comment 99 -b '$5'\nbash <<E\necho x", "x=$((1<<n)); gh pr comment 99 -b '$5'",
                    "x=$((1<<2)); gh pr comment 99 -b '$5'", "bash <<'!'\ngh pr comment 99 -b '$5'\n!",
                    "x=$(cat <<E\nls\nE\n); gh pr comment 99 -b '$5'", "cat <<'E'\nls \\\nE\ngh pr comment 99 -b '$5'",
                    "cat <<E>f;ls\nE\ngh pr comment 99 -b '$5'", "bash <<'E'\r\nls\nE\ngh pr comment 99 -b '$5'",
                    """gh pr comment "$N"'$x' -b '$5'""",  # each word by itself
                    "gh pr comment 99 -b 'costs $5'\nbash <<E\necho $B\nE",
                    "bash <<E\necho $B\nE\ngh pr comment 99 -b '$5'",
                    """bash -c 'gh pr comment 99 -b "$(cat <<'\\''E'\\''\ncosts $5\nE\n)"'""",
                    r"""gh api graphql -f query='mutation($b: String!) { updateIssue(input: {body: $b}) { x } }' -f b='it'\''s $5'"""):
                self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)
            # Anywhere else, a joined body is unread, though this shell would post it as it is.
            joined = r"""gh pr comment 99 -b 'it'\''s $5'"""
            for command in (
                    *("%s %s" % (runner, shlex.quote(joined)) for runner in (
                        "bash -c", "sh -c", "eval", "env -S", "bash <<<", "ssh pc", "watch", "su -c", "flock /l -c", "orb -s")),
                    "trap %s EXIT" % shlex.quote(joined), "x=$(%s)" % joined, 'echo "$(%s)"' % joined, "x=`%s`" % joined,
                    "diff <(%s) f" % joined, 'echo "${ %s; }"' % joined, "bash <<'E'\n%s\nE" % joined,
                    "cat <<'E'\nls\nE\n%s" % joined, "%s; cat <<E\nls\nE" % joined, "%s; cat <\\\n<E\nls\nE" % joined,
                    "x=$((1<<2)); %s" % joined, "bash <<!\n%s\n!" % joined, "bash <<E\nls \\\n E\n%s\nE" % joined,
                    "bash <<E\r\nls\nE\n%s" % joined, "x=$(bash <<E\n(ls\nE)\n%s\nE\n)" % joined):
                self.assertIn("(%s)" % unread, self.ra.guard_reason(command, self.tmp.name) or "", command)
            for command in (
                    'gh pr comment 99 -b "$(cat f)"', 'gh pr comment 99 -b "$B"', "gh pr comment 99 -b $B", "gh pr comment 99 -b `cat f`",
                    'gh pr comment 99 -b "see `foo`"', "gh pr comment 99 -b $(cat f)", r"gh pr comment 99 -b \$B", r'gh pr comment 99 -b "costs \$5"',
                    r"""gh pr comment 99 -b 'it'\''s '"$B" """, r"""gh pr comment 99 -b 'it'\''s '$B""", r"""gh pr comment 99 -b "$B"'it'\''s `x`'""",
                    r"""gh pr comment 99 --body="$B" """, r"""%s -f body="$(cat f)" """ % api, """gh pr comment 99 -b "$B"; echo '$B'""",
                    """gh pr comment 99 -b '$B' -b "$B\"""",  # the one that gh takes
                    """bash -c "gh pr comment 99 -b '$B'\"""", """ssh pc "gh pr comment 99 -b 'it is `date`'\"""",
                    """bash <<< "gh pr comment 99 -b '$B'\"""",
                    # Text and then a variable, and a text in a text, of which only the outermost shell reads the `$`.
                    """gh pr comment 99 -b 'costs $5, '"$B\"""", r"""bash -c "eval 'gh pr comment 99 -b '\\''$B'\\'''" """,
                    # The shell around an unquoted heredoc fills it in, and backticks take one of two backslashes.
                    "bash <<E\ngh pr comment 99 -b '$B'\nE", "ssh pc <<E\ngh pr comment 99 -b '$(cat f)'\nE",
                    "bash <<E\ngh pr comment 99 -b '$B'\nE", "bash <<X\nbash <<'E'\ngh pr comment 99 -b '$B'\nE\nX",
                    "osascript <<E\ndo shell script \"gh pr comment 99 -b '$B'\"\nE",
                    r"""x=`gh pr comment 99 -b \\'$B\\'`""",
                    # In double quotes they take the one of `\"` too, so the '...' here quotes nothing.
                    r"""x="`gh pr comment 99 -b \"'$B' x\"`" """, r"""echo "`gh pr comment 99 -b \"x'\`cat f\`'\"`" """,
                    # A heredoc with no closing line, or an indented one, goes on to the end.
                    "bash <<E\ngh pr comment 99 -b '$B'", "bash <<E\ngh pr comment 99 -b '$B'\n  E",
                    "bash <<E\ngh pr comment 99 -b '$B'\ncat <<F",  # the first one counts
                    # So does one whose closing word isn't read, or goes on, or whose closing line is joined to the one before.
                    "bash <<!\ngh pr comment 99 -b '$B'\n!", "ssh pc <<-1\ngh pr comment 99 -b '$B'\n1",
                    "bash <<\u00c9\ngh pr comment 99 -b '$B'\n\u00c9", "bash <<`x`\ngh pr comment 99 -b '$B'\n`x`",
                    "bash <<E\r\nls\nE\ngh pr comment 99 -b '$B'", "bash <<E\nls \\\nE\ngh pr comment 99 -b '$B'\nE",
                    # Not every shell ends a `$(` at the `E)` of its heredoc, or at a `)` in one that isn't read.
                    "x=$(bash <<E\n(ls\nE)\ngh pr comment 99 -b '$B'\nE\n)",
                    "x=$(bash <<!\n(ls\n!))\ngh pr comment 99 -b '$B'\n!\n)",
                    """bash -c "gh pr comment 99 -b \\"\\$(cat <<'E'\n$B\nE\n)\\"\"""",
                    # `parallel` and `sudo -s` give the words to a shell again, and systemd expands them itself.
                    r"""sudo -s gh pr comment 99 -b 'it'\''s $B'""", r"""sudo -u x -i gh pr comment 99 -b 'costs $B'""",
                    r"""systemd-run --user gh pr comment 99 -b 'it'\''s $B'""",
                    r"""parallel gh pr comment 99 -b 'it'\''s $B' ::: x""", """parallel -j 2 gh pr comment 99 -b '`cat f`' ::: x""",
                    r"""parallel bash -c 'gh pr comment 99 -b '\''$B'\'' ' ::: x""",
                    """parallel gh pr comment 99 -b "$(cat <<'E'\ncosts $5\nE\n)" ::: x""",
                    """gh api graphql -f query='query { viewer { login } }' -f query="mutation { addComment(input: {body: \\"$B\\"}) { x } }\"""", 'gh api graphql -f query="mutation { addComment(input: {body: \\"$B\\"}) { x } }"'):
                self.assertIn("(%s)" % unread, self.ra.guard_reason(command, self.tmp.name) or "", command)
            # A value that no word of the command ends with can't be judged.
            self.assertIsNone(self.ra._body_read("$x", self.ra._Command([self.ra._Word("y", "y")]), "y '$x'"))
            # What is read is still searched for a mention.
            for command in (r"""gh pr comment 99 -b 'ask @copilot, it'\''s `x`'""", query % r"""it'\''s @claude for $5""",
                            r"""gh pr edit 99 -b 'ask @codex, it'\''s $5'"""):
                self.assertIn("(mentioning a coding agent)", self.ra.guard_reason(command, self.tmp.name) or "", command)

    def test_a_comment_mentions_no_coding_agent(self):
        """A mention starts one, and a body that can't be read may hold one."""
        mentions, unread = "mentioning a coding agent", "a comment that can't be read"
        api = "gh api repos/o/r/issues/5/comments"
        edit = "gh api graphql -f query='mutation($b: String!) { updateIssue(input: {body: $b}) { x } }'"
        whole = "gh api graphql -f query='mutation($in: X!) { updatePullRequest(input: $in) { x } }'"
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value="/r"):
            for command, what in (
                    ("gh pr comment 5 --body '@copilot fix it'", mentions), ("gh pr comment 5 -b 'please, @Copilot.'", mentions),
                    ("gh issue comment 5 --body='@claude go'", mentions), ("gh pr -R o/r comment 5 -b '@codex'", mentions),
                    ("gh pr review 5 --comment -b 'ask @openai-code-agent'", mentions),
                    ("gh pr review 5 -r --body=@devin-ai-integration", mentions),
                    ("gh pr close 5 -c '@google-labs-jules redo'", mentions),
                    ("gh issue reopen 5 --comment '@anthropic-code-agent'", mentions),
                    ("gh pr comment 5 -b '@copilot-swe-agent[bot]'", mentions), ("gh pr comment 5 -b 'see `@cursor`'", mentions),
                    # After any mark, and in the rendered text: in italics, and with the `@` as an entity.
                    ("gh pr comment 5 -b '_@copilot_'", mentions), ("gh pr comment 5 -b '__@copilot fix it__'", mentions),
                    ("gh pr comment 5 -b '.@claude go'", mentions), ("gh pr comment 5 -b 'thanks...@codex go'", mentions),
                    ("gh pr comment 5 -b '-@copilot'", mentions), ("gh pr comment 5 -b '&#64;copilot fix it'", mentions),
                    ("gh pr comment 5 -b '&#x40;claude'", mentions), ("gh pr comment 5 -b '&commat;codex'", mentions),
                    ('gh pr comment 5 -b "$(cat <<\'E\'\n@cursoragent\nE\n)"', mentions),
                    ("%s -f body='@copilot fix'" % api, mentions),
                    ("gh api -X PATCH repos/o/r/issues/comments/7 -f body=@copilot", mentions),
                    ("gh api repos/o/r/pulls/5/reviews -f event=COMMENT -f 'comments[][body]=@copilot'", mentions),
                    ("""gh api graphql -f query='mutation { addComment(input: {subjectId: "x", body: "@copilot"}) { x } }'""", mentions),
                    ("gh api graphql -f query='mutation($b: String!) { addComment(input: {body: $b}) { x } }' -f b='@claude'", mentions),
                    # A mention is told even where the rest can't be read.
                    ('gh pr comment 5 -b "@copilot: $(date)"', mentions),
                    # The closing word inside a heredoc ends it there, and what follows runs.
                    ('gh pr comment 5 -b "$(cat <<\'E\'\nfine\nE\necho $WHO\nE\n)"', unread),
                    ("gh pr comment 5 -F note.md", unread), ("gh pr comment 5 --body-file -", unread),
                    # The body of an issue or a pull request that is edited.
                    ("gh pr edit 5 --body '@copilot fix'", mentions), ("gh issue edit 5 -b 'see @claude'", mentions),
                    ("gh -R o/r pr edit 5 --body=@codex", mentions),
                    ("gh api -X PATCH repos/o/r/issues/5 -f body='@copilot'", mentions),
                    ("gh api repos/o/r/issues/5 -f body='@copilot'", mentions),
                    ("gh api -X PATCH repos/o/r/pulls/5 -F body='_@cursor_'", mentions),
                    ("""gh api graphql -f query='mutation { updateIssue(input: {id: "x", body: "@copilot"}) { x } }'""", mentions),
                    ("gh api graphql -f query='mutation($b: String!) { updatePullRequest(input: {body: $b}) { x } }' -f b='@claude'", mentions),
                    # A mention that starts a line of a GraphQL string, and a body that the shell fills in.
                    (r"""gh api graphql -f query='mutation { addComment(input: {body: "Done.\n@copilot fix"}) { x } }'""", mentions),
                    (r"""gh api graphql -f query='mutation { updateIssue(input: {body: "Done.\n\n@copilot fix"}) { x } }'""", mentions),
                    (r'gh api graphql -f query="mutation { addComment(input: {body: \"$B\"}) { x } }"', unread),
                    (r'gh api graphql -f query="mutation { updateIssue(input: {body: \"$B\"}) { x } }"', unread),
                    ('gh api graphql -f query="mutation { updateIssue(input: {body: $B}) { x } }"', unread),
                    (r"""gh api graphql -f query='mutation { addComment(input: {body: "\u0040copilot"}) { x } }'""", mentions),
                    (r"""gh api graphql -f query='mutation { addComment(input: {body: "Done.\u000A@copilot"}) { x } }'""", mentions),
                    (r"""gh api graphql -f query='mutation { addComment(input: {body: "Done.\u{a}@copilot"}) { x } }'""", mentions),
                    (r"""gh api graphql -f query='mutation { addComment(input: {body: "\u{40}copilot"}) { x } }'""", mentions),
                    (r"""gh api graphql -f query='mutation { addComment(input: {body: "Done\n@copilot fix"}) { x } }'""", mentions),
                    # In a block string a backslash is text, which Markdown takes away before a mark.
                    (r'''gh api graphql -f query='mutation { addComment(input: {body: """\@copilot fix"""}) { x } }' ''', mentions),
                    (r'''gh api graphql -f query='mutation { addPullRequestReview(input: {body: """see \&#64;claude"""}) { x } }' ''', mentions),
                    (r'gh api graphql -f query="mutation { addComment(input: {body: \"\"\"$B\"\"\"}) { x } }"', unread),
                    (r'''gh api graphql -f query='mutation { addComment(input: {body: """@copilot\u0061"""}) { x } }' ''', mentions),
                    # The same in a shell string that makes a real newline, by `gh` and by REST.
                    (r"gh pr comment 5 -b $'Done.\n@copilot fix'", mentions),
                    (r"gh api repos/o/r/issues/5/comments -f body=$'Done.\n@copilot fix'", mentions),
                    (r"gh api repos/o/r/issues/5/comments --raw-field body=$'Done.\n@copilot'", mentions),
                    (r"gh api -X PATCH repos/o/r/pulls/5 -f body=$'Done.\n@copilot'", mentions),
                    # JSON written inline for `--input` isn't read at all.
                    (r"""gh api repos/o/r/issues/5/comments --input - <<<'{"body": "Done.\n@copilot"}'""", unread),
                    (r"""gh api graphql --input - <<<'{"query": "mutation { addComment(input: {body: \"Done.\n@copilot\"}) { x } }"}'""",
                     "a write through gh api"),
                    # By GraphQL, a body that can't be read is refused, and a whole input is read.
                    (edit + ' -f b="$B"', unread), (edit + " -F b=@f", unread), (edit + " -f b={}", unread),
                    (edit + " -f b=", unread), (edit + ' -f b="$(cat f)"', unread),
                    (whole + " -f 'in[body]=@copilot'", mentions), (whole + " -f 'in[body]='", unread),
                    (whole + ' -f in[body]="$B"', unread),
                    ("gh pr comment 5 -b ''", unread), ("%s -f body={}" % api, unread), ('gh pr close 5 -c ""', unread),
                    # Where xargs puts what it reads.
                    ("echo x | xargs -I{} gh pr comment 5 -b {}", unread), ("echo x | xargs gh pr comment 5 -b", unread),
                    ('gh pr comment 5 -b "$BODY"', unread), ('gh pr comment 5 -b "$(cat f)"', unread),
                    ('gh pr comment 5 -b "Done: $(git log -1)"', unread), ("gh issue comment 5 --editor", unread),
                    ("gh pr review 5 -c -e", unread), ('gh pr close 5 -c "$WHY"', unread),
                    ('gh pr comment 5 -b "$(cat <<E\n$WHO\nE\n)"', unread),
                    ("%s --input b.json" % api, unread), ("%s -F body=@f" % api, unread), ('%s -f body="$B"' % api, unread),
                    ("gh api graphql -f query='mutation($t: String!) { addComment(input: {body: $t}) { x } }' -F t=@f", unread),
                    ("gh api graphql -f query='mutation($body: String!) { addComment(input: {body: $body}) { x } }' -f body=\"$B\"", unread)):
                said = self.ra.guard_reason(command, self.tmp.name) or ""
                self.assertIn("(%s)" % what, said, command)
            for command in (
                    "gh pr comment 5 -b 'copilot did it'", "gh pr comment 5 -b 'mail someone@claude.example.com'",
                    "gh pr comment 5 -b '@alice please look'", "gh pr comment 5 -b '@copilot-fan and @claude/reviewers'",
                    "gh pr comment 5 -b '@copilot_x and a.b+c@copilot.example.com'",
                    "gh pr comment 5 -b 'costs $5, see `x`'", 'gh pr comment 5 -b "All green."',
                    'gh pr comment 5 -b "$(cat <<\'E\'\nfixed in `abc` for $HOME\nE\n)"',
                    "gh pr edit 5 --body 'copilot did it'", "gh pr edit 5 --body-file b.md", "gh issue edit 5 --add-label x",
                    "gh pr edit 5 --add-reviewer @copilot", "gh pr edit 5 --title '-b @copilot'",
                    "gh api -X PATCH repos/o/r/issues/5 -F body=@b.md", "gh api -X GET repos/o/r/issues/5 -f body=@copilot",
                    "gh api -X PATCH repos/o/r/issues/5 -f title='for @copilot' -f body=x", "gh api -X PATCH repos/o/r/issues/5 -f body=x",
                    "gh pr comment 5 -b 'a {} in the text'", "gh api -X PATCH repos/o/r/issues/5 -f body=",
                    "gh pr review 5 --approve", "gh pr close 5", "gh pr create -t x -b '@copilot'", "gh issue create -t x -b '@claude'",
                    "%s --jq '.[].body'" % api, "gh api -X DELETE repos/o/r/issues/comments/7",
                    """gh api graphql -f query='mutation($t: ID!) { resolveReviewThread(input: {threadId: $t}) { x } }' -f t=\"$T\"""",
                    """gh api graphql -f query='mutation { updateIssue(input: {id: "x", body: "copilot"}) { x } }'""",
                    r'gh api graphql -f query="mutation { updateIssue(input: {id: \"$ID\", body: \"done\"}) { issue { body } } }"',
                    r'gh api graphql -f query="mutation(\$b: String!) { updateIssue(input: {body: \$b}) { x } }" -f b=done',
                    """gh api graphql -f query='mutation { addComment(input: {body: "costs $5"}) { x } }'""",
                    edit + " -f b=done", whole + " -f 'in[title]=t'",
                    """gh api graphql -f query='mutation { createIssue(input: {title: "t", body: "@copilot"}) { x } }'""",
                    "gh api graphql -f query='mutation($id: ID!) { updatePullRequest(input: {pullRequestId: $id}) { x } }' -f id=\"$ID\"",
                    "git commit -m '@copilot'"):
                self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)
            for command in ("{ c='gh pr comment 5 -b @copilot'; }", "$GH pr comment 5 -b '@copilot'",
                            "{ c='gh issue close 5 -c @claude'; }", "{ c='gh pr edit 5 --body @copilot'; }",
                            "$GH issue edit 5 -b '@claude'", "$GH api -X PATCH repos/o/r/issues/5 -fbody=@copilot", "{ c='gh api -X PATCH repos/o/r/issues/5 -f body=@copilot'; }"):
                self.assertIn("(%s, in a form" % mentions, self.ra.guard_reason(command, self.tmp.name) or "", command)
            for command in ("{ gh pr view 5; echo @copilot; }", "$GH pr comment 5 -b 'copilot'",
                            "{ gh pr edit 5 --add-reviewer @copilot; }", "{ gh api repos/o/r/issues/5 --jq .body | rg '@claude'; }"):
                self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value=None):
            self.assertIsNone(self.ra.guard_reason("gh pr comment 5 -b '@copilot'", self.tmp.name))

    def test_an_http_client_writes_nothing_to_githubs_api(self):
        url = "https://api.github.com/repos/o/r/merges"
        auth = '-H "Authorization: Bearer $(gh auth token)"'
        for command, prog in (
                ("curl -X POST %s %s" % (auth, url), "curl"), ('curl -H "Authorization: token $GH_TOKEN" -d x %s' % url, "curl"),
                ('curl -H "Authorization: token ${GITHUB_TOKEN}" --data @body.json %s' % url, "curl"),
                ('T=$(gh auth token); curl -H "Authorization: Bearer $T" -XPATCH %s' % url, "curl"),
                ('GH_TOKEN=x curl -sSfLXPUT %s' % url, "curl"), ("curl --request DELETE %s" % url, "curl"),
                ("curl -X $M %s" % url, "curl"), ("curl -sd x %s" % url, "curl"), ("curl --data-raw x %s" % url, "curl"),
                ("curl --data-binary @f %s" % url, "curl"), ("curl --data-urlencode a=b %s" % url, "curl"),
                ("curl --data-ascii a %s" % url, "curl"), ("curl --json '{}' %s" % url, "curl"),
                ("curl -F a=b %s" % url, "curl"), ("curl --form a=b %s" % url, "curl"),
                ("curl --form-string a=b %s" % url, "curl"), ("curl -T f %s" % url, "curl"),
                ("curl -G --upload-file f %s" % url, "curl"), ("curl --expand-data '{{a}}' %s" % url, "curl"),
                ("curl -K cfg %s" % url, "curl"), ("curl --config=cfg %s" % url, "curl"),
                ("curl -G %s --next -d x https://example.com" % url, "curl"),
                ("curl -X GET https://example.com --next -d x %s" % url, "curl"),
                ("curl -d x api.github.com/repos/o/r/merges", "curl"), ("curl -d x HTTPS://API.GitHub.com:443/graphql", "curl"),
                ("curl -d x https://x:${GH_TOKEN}@api.github.com/repos/o/r/merges", "curl"),
                ("curl -d x --url %s" % url, "curl"), ("curl -d x https://example.com --url %s" % url, "curl"),
                ("curl -d x --url=%s" % url, "curl"),
                ("/usr/bin/curl -d x %s" % url, "curl"), ("env curl -d x %s" % url, "curl"),
                ("x=$(curl -s -o /dev/null -w '%%{http_code}' -X POST %s)" % url, "curl"),
                ("curl -d @- %s <<'E'\n{}\nE" % url, "curl"),
                # The URL is in a variable, or in curl's own file.
                ('API=https://api.github.com; curl -X POST "$API/repos/o/r/merges"', "curl"),
                ('curl -H "Authorization: token $GH_TOKEN" -d x "$URL"', "curl"),
                ('curl -d x "https://$HOST/repos/o/r/merges" -H "X: $GITHUB_TOKEN"', "curl"),
                ('GH_TOKEN=$(gh auth token) curl -K cfg', "curl"),
                ("wget --post-data=x %s" % url, "wget"), ("wget -d --post-file f %s" % url, "wget"),
                ("wget --method=PATCH --body-data x %s" % url, "wget"), ("wget --method DELETE %s" % url, "wget"),
                ("http POST %s" % url, "http"), ("https PUT api.github.com/repos/o/r/pulls/5/merge", "https"),
                ("xh patch %s" % url, "xh"), ("http %s sha=abc" % url, "http"), ("xh %s force:=true" % url, "xh"),
                ("echo '{}' | http %s" % url, "http"), ("http --raw=x %s" % url, "http"),
                ("http %s @b.json" % url, "http"), ("http %s < b.json" % url, "http"), ("xh %s <b.json" % url, "xh"),
                ("http %s <<'E'\n{}\nE" % url, "http"), ("http %s <<< '{}'" % url, "http"),
                ("curl -d x https://api.github.com./repos/o/r/merges", "curl"),
                ("curl -d x --expand-url '%s/{{a}}'" % url, "curl"),
                ("curl -d x https://example.com --expand-url '%s/{{a}}'" % url, "curl"), ('curl -d x "$GITHUB_API_URL/repos/o/r/merges"', "curl"),
                # The host is written out and the path is in a variable or a substitution.
                ('P=/repos/o/r/merges; curl -X POST "https://api.github.com$P"', "curl"),
                ('curl -d x "https://api.github.com${P}"', "curl"), ("curl -d x https://api.github.com$(cat p)", "curl"),
                ('curl -d x "https://x:$(gh auth token)@api.github.com/repos/o/r/merges"', "curl"),
                ('wget --post-data=x "https://api.github.com$P"', "wget"), ('http POST "https://api.github.com$P"', "http")):
            self.assertEqual(self.ra.merge_rule(command), "a write to GitHub's API by " + prog, command)
        for command in (
                "curl -s %s" % url, "curl -fsSL %s %s" % (auth, url), "curl -X GET %s -d q=1" % url,
                "curl -G %s --data-urlencode q=x" % url, "curl -I %s" % url, "curl -X HEAD %s" % url, "curl -D headers -o out %s" % url,
                'curl -H "Authorization: token $GH_TOKEN" "$URL"', "curl -d x https://example.com/hook",
                'curl -d x "$HOOK"', "curl -d '{\"u\": \"https://api.github.com\"}' https://example.com",
                "curl -d x -e https://api.github.com https://example.com",
                "curl -d x https://api.github.com.example.com/", "curl -d x https://uploads.example.com/api.github.com",
                'curl -H "Authorization: token $GH_TOKEN" -d x https://example.com/api',
                'curl -s "https://api.github.com$P"', 'curl -d x "https://example.com$P"', "http %s < /dev/null" % url,
                "http %s > out.json" % url, 'curl -A "$GH_TOKEN" -d x https://example.com', "wget -qO- %s" % url, "wget --method=GET %s" % url, "http %s" % url, "http GET %s q==1" % url,
                "xh %s Accept:application/json" % url, "git commit -m 'curl -X POST %s'" % url,
                "cat > f <<'E'\ncurl -d x %s\nE" % url, "gh pr view 5 && curl -s %s" % url):
            self.assertIsNone(self.ra.merge_rule(command), command)
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value="/r"):
            said = self.ra.guard_reason("curl -d x %s" % url, self.tmp.name) or ""
            self.assertIn("(a write to GitHub's API by curl)", said)
            self.assertIn("Use `gh api`", said)
            for command in ("{ c='curl -X POST %s'; }" % url, "{ c='curl -d x %s'; }" % url,
                            "{ c='wget --post-data=x %s'; }" % url, "{ c='curl --json x %s'; }" % url,
                            "$CURL -T f %s" % url, "{ c='http POST %s'; }" % url, "{ c='https put %s'; }" % url,
                            "{ c='xh delete %s'; }" % url, "{ c='http --raw=x %s'; }" % url,
                            "{ c='curl -s \"%s?a=1&b=2\" -d x'; }" % url,
                            '$CURL -H "Content-Type: application/json; charset=utf-8" -X POST %s' % url,
                            '$X -H "a | b" http POST %s' % url, '$X -n http -a "u:a | b" POST %s' % url,
                            '{ $CURL -H "a; b" -d x %s; }' % url):
                self.assertIn("(a merge, in a form", self.ra.guard_reason(command, self.tmp.name) or "", command)
            for command in ("{ curl -s %s; }" % url, "if [[ -n $x ]]; then curl -fsSL -D h %s; fi" % url,
                            "{ curl -d x https://example.com; }", "{ curl -s %s | cut -d: -f1; }" % url,
                            "{ curl -s %s && ls -d x; }" % url, "{ curl -s %s; ls -d x; }" % url,
                            "{ ls -d x; curl -s %s; }" % url, "{ curl -s %s/labels/delete; }" % url,
                            "{ ls -d x $(curl -s %s); }" % url, "{ echo the http docs; echo post; curl -s %s; }" % url.replace("merges", "x")):
                self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value=None):
            self.assertIsNone(self.ra.guard_reason("curl -d x %s" % url, self.tmp.name))

    def test_the_mutations_that_pass_are_these(self):
        """Each moves no branch or tag, merges nothing and changes no protection; all are in GitHub's schema."""
        harmless = """
            addAssigneesToAssignable addBlockedBy addCloseIssueReferences addComment addDiscussionComment
            addDiscussionPollVote addLabelsToLabelable addProjectV2DraftIssue addProjectV2ItemById addPullRequestReview
            addPullRequestReviewComment addPullRequestReviewThread addPullRequestReviewThreadReply addReaction
            addRelatesTo addSubIssue addUpvote archiveProjectV2Item clearLabelsFromLabelable
            clearProjectV2ItemFieldValue closeDiscussion closeIssue closePullRequest
            convertProjectV2DraftIssueItemToIssue convertPullRequestToDraft createDiscussion createIssue
            createIssueFieldValue createLabel createPullRequest deleteDiscussionComment deleteIssueComment
            deleteIssueFieldValue deleteLabel deleteProjectV2Item deletePullRequestReview
            deletePullRequestReviewComment dequeuePullRequest disablePullRequestAutoMerge dismissPullRequestReview
            lockLockable markDiscussionCommentAsAnswer markFileAsViewed markPullRequestReadyForReview minimizeComment
            pinIssue pinIssueComment removeAssigneesFromAssignable removeBlockedBy removeCloseIssueReferences
            removeLabelsFromLabelable removeReaction removeRelatesTo removeSubIssue removeUpvote reopenDiscussion
            reopenIssue reopenPullRequest replaceActorsForAssignable reprioritizeSubIssue requestCopilotCodeReview
            requestReviews requestReviewsByLogin rerequestCheckSuite rerequestReviews resolveReviewThread
            setIssueFieldValue submitPullRequestReview unarchiveProjectV2Item unlockLockable
            unmarkDiscussionCommentAsAnswer unmarkFileAsViewed unmarkIssueAsDuplicate unminimizeComment unpinIssue
            unpinIssueComment unresolveReviewThread updateDiscussion updateDiscussionComment updateIssue
            updateIssueComment updateIssueFieldValue updateIssueIssueType updateLabel updateProjectV2DraftIssue
            updateProjectV2ItemFieldValue updateProjectV2ItemPosition updatePullRequest updatePullRequestReview
            updatePullRequestReviewComment updateSubscription""".split()
        self.assertEqual(sorted(self.ra._HARMLESS_MUTATIONS), harmless)
        for name in harmless:
            command = "gh api graphql -f query='mutation { %s(input: {}) { clientMutationId } }'" % name
            self.assertIsNone(self.ra.merge_rule(command), command)

    def test_the_kill_rule_takes_no_mention_in_a_block_for_a_command(self):
        """The rule's own reading; the backstop refuses such a line all the same."""
        for command in ("{ rg '}' pkill.txt; }", "{ echo {pkill,killall}; }", "if awk '{ print }' f; then rg pkill f; fi",
                        "{ git stash show stash@{0} pkill; }", "if [[ $x == a ]] { echo pkill }", "{rg pkill f}",
                        "for f in {1..3}; do echo pkill; done", "find . -exec grep -l {} pkill \\;"):
            self.assertIsNone(self.ra.kill_rule(command), command)

    def test_where_the_reader_cant_tell_a_guarded_name_anywhere_refuses(self):
        """Forms that zsh runs and the reader may not: the command is a name in the line all the same."""
        for command in (
                "ls *(e:'pkill x':)", "ls *(e{'pkill x'})", "ls a(+pkill)", "print ${(e):-'$(pkill x)'}",
                'print "${(e)${:-\\$(pkill x)}}"', "x='$(pkill x)'; print ${(e)x}", ">! out pkill x", "functions[f]='pkill x'; f",
                "autoload -Uz zargs; zargs -- a -- pkill", "(\\case x in; pkill x)", "('case' x in; pkill x)",
                "cat <<E`O`F\nit's\nE`O`F\npkill x; echo 'a'", "x='pkill x'; if [[ a ]] { eval $x }",
                "{ c='/usr/bin/PKILL x'; }", "f() { c='=killall x'; }", "repeat 1 echo 'p''kill'",
                "if [[ -n $p ]]; then kill \"$p\"; fi", "always 'pk\\\nill x'",
                # A `#` that begins no comment, a quote inside "${...}", zsh's redirections, glob groups.
                "echo $((#v)); pkill x", "if (( 1 + #v )); then pkill x; fi", "echo $[ #v ]; pkill x", "ls (#i)readme; pkill x",
                "v=\"${v%'\"'}\"; pkill x; echo 'a'", "echo \"${v:-\"it's\"}\"; pkill x; echo 'a'",
                ">>| out pkill x", ">&| out pkill x", "&>| out pkill x", "&>>| out pkill x", ">&! out pkill x", ">>&! out pkill x", ">>&| out pkill x",
                "ls $(echo a)(e:'pkill x':)", "ls (a|b)(e:'pkill x':)", "ls <->(e:'pkill x':)", "echo `echo \\`pkill x\\``",
                "cat <\\\n<EOF\nit's\nEOF\npkill x; echo 'a'", "echo \"$\\\n(pkill x)\"", "hash g=/usr/bin/pkill; g x",
                # A `\n` before a name is no part of it.
                "v=$'true\\npkill x'; f() { eval \"$v\"; }; f"):
            self.assertIn("form it can't read fully", self.ra.guard_reason(command, self.tmp.name) or "", command)
        for command, what in (("{ c='rex-agent spawn x'; }", "rex-agent spawn"),
                              ("{ c='muster close p-1 --force'; }", "muster"),
                              ("{ c='muster show p-1 --outside'; }", "muster"),
                              ("{ c='muster decision answer p-1 1'; }", "muster"),
                              ("{ c='rex session rename x'; }", "rex session rename")):
            self.assertIn("(%s, in a form" % what, self.ra.guard_reason(command, self.tmp.name) or "", command)
        for command in TESTED_MENTIONS:
            self.assertIsNone(self.ra.kill_rule(command), command)
            self.assertIn("form it can't read fully", self.ra.guard_reason(command, self.tmp.name) or "", command)
        # A merge counts only in a repository that takes pull requests only.
        merges = ("{ c='gh pr merge 5'; }", "{ c='git push origin HEAD:main'; }", "{ c='git push --mirror'; }",
                  "{ c='gh api repos/o/r/pulls/5/merg%65'; }", "{ c='tools/merge-pr 5'; }",
                  "{ c='gh api -X PATCH repos/o/r/git/refs/heads/x'; }", "{ c='gh api repos/o/r/merge-upstream'; }",
                  "{ c='gh api repos/o/r/contents/x'; }", "{ c='gh api repos/o/r/branches/x/protection'; }",
                  "{ c='gh api repos/o/r/pulls/5/update-branch'; }", "{ c='gh api graphql -f query=createCommitOnBranch'; }",
                  "{ c='gh api graphql -f query=updateRefs'; }", "{ c='gh api graphql -f query=enqueuePullRequest'; }",
                  "{ c='gh api repos/o/r/rulesets/1'; }",
                  "{ c='gh api graphql -f query=createLinkedBranch'; }", "{ c='gh api graphql -f query=revertPullRequest'; }")
        merges += tuple("{ c='gh api graphql -f query=%s'; }" % name for name in (
            "createRef", "updateRef", "deleteRef", "mergeBranch", "mergePullRequest", "enablePullRequestAutoMerge",
            "updatePullRequestBranch", "createBranchProtectionRule", "updateBranchProtectionRule",
            "deleteBranchProtectionRule", "createRepositoryRuleset", "updateRepositoryRuleset", "deleteRepositoryRuleset"))
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value="/r"):
            self.assertIsNone(self.ra.guard_reason("{ c='gh api repos/o/r/issues'; }", self.tmp.name))
        for command in merges:
            # Not by the worker that runs these tests, whose own repository may be such a one.
            with mock.patch.object(self.ra, "worker_pr_only_repo", return_value=None):
                self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)
            with mock.patch.object(self.ra, "worker_pr_only_repo", return_value="/r"):
                self.assertIn("(a merge, in a form", self.ra.guard_reason(command, self.tmp.name) or "", command)

    def test_a_command_named_by_a_variable_takes_no_guarded_name_among_its_words(self):
        """The guard can't tell what program runs, so the words after it may be a command, flags before it or
        not. A search for a name through such a program is refused too."""
        for command in ("$SUDO -n pkill x", '"$SUDO" -n pkill x', "${SUDO[@]} -n pkill x", "$=SUDO -n pkill x",
                        "sudo $X -n pkill x", "$(which sudo) -n killall x", "`which sudo` -E pkill x",
                        "sh -c '$S -n pkill x'", "c=eval; $c 'pkill x'", "$(echo pkill) x", "${X:-/usr/bin/pkill} -f y",
                        "$(which /usr/bin/pkill) -f y", "$RG -n pkill docs"):
            self.assertIsNotNone(self.ra.guard_reason(command, self.tmp.name), command)
        for command, what in (("$S -n rex-agent spawn x", "rex-agent spawn"),
                              ("$S -n muster close p-1 --force", "muster"),
                              ("$S -n rex session rename x", "rex session rename")):
            self.assertIsNotNone(self.ra.guard_reason(command, self.tmp.name), what)
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value="/r"):
            self.assertIn("(a merge, in a form", self.ra.guard_reason("$S -n gh pr merge 5", self.tmp.name) or "")

    def test_a_command_named_by_a_variable_may_run_what_it_is_fed(self):
        """`$SSH`, or a shell after `$SUDO -n`, runs a heredoc or a here-string as `ssh` and `bash` do."""
        for form in ("$SSH <<'E'\n{}\nE", "$SSH -T pc 'bash -s' <<'E'\ncd /x\n{}\nE", "$SUDO -n bash <<'E'\n{}\nE",
                     "$(which bash) <<'E'\n{}\nE", "\"${SSH[@]}\" <<'E'\n{}\nE", "$SSH <<< '{}'"):
            for command in ("pkill x", "kill $(pgrep x)"):
                self.assertIsNotNone(self.ra.kill_rule(form.replace("{}", command)), (form, command))
        for command in ("$SSH <<'E'\nls\nkill 123\nE", "\"$M\" note t --body - <<'E'\nDon't use pkill.\nE",
                        "$SHELL -c ls <<'E'\npkill x\nE", "$HOME/bin/tool <<'E'\npkill x\nE"):
            self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)

    def test_a_variable_before_a_subcommand_hides_none(self):
        """It may be empty, or a flag."""
        self.assertIn("(rex-agent spawn, in", self.ra.guard_reason("rex-agent $X spawn x", self.tmp.name) or "")
        for command in ('rex-agent "${A[@]}" spawn x', "rex $X session rename x", "muster $X close p-1 --force",
                        "muster $X show p-1 --outside", "muster $X decision answer p-1 1",
                        "muster --project p $X decision answer p-1 1", "muster --agent a $X show p-1 --outside",
                        "rex-agent -H pc $X spawn x", "rex-agent -H pc spawn x", "rex-agent -H pc fanout x"):
            self.assertIsNotNone(self.ra.guard_reason(command, self.tmp.name), command)
        with mock.patch.object(self.ra, "worker_pr_only_repo", return_value="/r"):
            for command in ("gh $X pr merge 5", "gh pr $X merge 5", 'gh "$X" pr merge 5', "gh -R $R $X pr merge 5",
                            "gh $X api repos/o/r/pulls/5/merge", 'gh "${A[@]}" pr merge 5', "git $X push origin main", "git -C $D $X push origin main"):
                self.assertIn("(a merge, in a form", self.ra.guard_reason(command, self.tmp.name) or "", command)
            for command in ("gh pr view $N --json merge", "gh -R $R pr view 5 merge", "git -C $D log push main",
                            "git $X status", "echo $X gh pr merge"):
                self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)

    def test_a_variable_inside_a_subcommand_hides_none(self):
        """Between its two words it may be empty, or a flag, as it may before them."""
        for command, what in (
                ("muster decision $X answer p-1 1", "muster"), ('muster decision "$X" answer p-1 1 --answer y', "muster"),
                ("muster decision ${X:-} answer p-1 1", "muster"), ("muster decision $(true) answer p-1 1", "muster"),
                ("muster --project p decision --agent a $X answer p-1 1", "muster"),
                ("rex session $X rename x", "rex session rename"), ('rex session "${A[@]}" rename x', "rex session rename"),
                ("rex -S pc session $X rename x", "rex session rename"),
                ("rex session --color always $X rename x", "rex session rename")):
            self.assertIn("(%s, in a form" % what, self.ra.guard_reason(command, self.tmp.name) or "", command)
        # Rex takes its flags between the two words too.
        for command in ("rex session -S pc rename x", "rex session --server pc rename x", "rex session -C c rename x",
                        "rex session --client c rename x", "rex session --color always rename x",
                        "rex session --timeout 5s rename x", "rex -v session --autostart rename x"):
            self.assertIn("Don't rename", self.ra.guard_reason(command, self.tmp.name) or "", command)
        for command in ('muster decision raise "$MUSTER_TASK" --question x', "muster decision $X raise p-1",
                        "muster decision list $ID", "muster show $MUSTER_TASK", "rex session list $FLAGS",
                        "rex session inspect $S", "rex session $X", "rex session -S rename list",
                        # A flag's value is no subcommand, as with a host called spawn.
                        "rex-agent -H spawn ls", "rex-agent --host spawn ls", "rex-agent -H fanout ls",
                        "muster --agent decision show answer", "rex -S rename session list"):
            self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)

    def test_the_escapes_of_a_dollar_quoted_string_are_read(self):
        """As bash and zsh read them, so a name can't hide in one and a newline ends a comment."""
        self.assertEqual(self.ra._ansi(r"\a\b\e\E\f\n\r\t\v|\\|\'|\"|\101\x41\u0041\U00000041|\cJ\cj|\q|\xg|\1011\501\x4A"),
                         "\a\b\x1b\x1b\f\n\r\t\v|\\|'|\"|AAAA|\n\n|q|xg|A1AJ")
        self.assertEqual((self.ra._ansi(r"a\0"), self.ra._ansi(r"\x00"), self.ra._ansi(r"\UFFFFFFFF\ud800")),
                         ("a", "", "??"))
        for command in ("$'\\x70kill' x", "p$'\\153'ill x", "$'\\u0070kill' x", "$'\\U00000070kill' x"):
            self.assertEqual(self.ra.kill_rule(command), "pkill/killall", command)
        self.assertEqual(self.ra.merge_rule("gh pr $'m\\x65rge' 5"), "gh pr merge")
        for end in ("\\x0a", "\\012", "\\u000a", "\\U0000000a", "\\cJ", "\\r", "\\x0d"):
            command = "gh api graphql -f query=$'query { a } # c%smutation { updateRef(input: {}) { x } }'" % end
            self.assertEqual(self.ra.merge_rule(command), "a write through gh api", command)
        # bash ends the text at a NUL and zsh's eval goes on, so what follows one can't be read.
        for command in ("eval $'true a\\0\\npkill x'", "eval $'true\\x00\\npkill x'", "$'pki\\0z'll x",
                        "echo $'a\\c@b'", "echo $'a\\u0000b'"):
            self.assertIn("NUL", self.ra.guard_reason(command, self.tmp.name) or "", command)
        for command in ("while IFS= read -r -d $'\\0' f; do echo \"$f\"; done", "tr $'\\0' '\\n' < f",
                        "grep -z $'a\\0' f", "echo $'a\\tb\\x41'", "git commit -m $'a\\nb pkill'",
                        "gh api graphql -f query=$'query {\\x0a a # updateRef\\x0a}'"):
            self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)

    def test_a_long_line_that_cant_be_read_is_searched_in_time(self):
        """Each word starts one of the backstop's searches, and no search may then read the whole line."""
        for word in ("pr close curl http ", "pr close ", "curl ", "https "):
            command = "{ gh api.github.com pr close %s; }" % (word * (200000 // len(word)))
            with mock.patch.object(self.ra, "worker_pr_only_repo", return_value="/r"):
                started = time.monotonic()
                self.assertIsNone(self.ra.beyond_rule(command, self.tmp.name), word)
                self.assertLess(time.monotonic() - started, 5, word)

    def test_the_backstop_leaves_plain_lines_and_harmless_ones(self):
        for command in (
                # No such form: the name is only text.
                "git commit -m 'kill { } [[ ]] repeat >!'", "cat > f <<'EOF'\n{ pkill x }\nEOF",
                "echo ${x} pkill", "echo \"${x:-pkill}\" {}", "git stash show stash@{0} pkill", "ls src/{a,b}.rs pkill",
                "find . -name x -exec grep -l pkill {} \\;", "echo $((1+2)) $(date) pkill", "x=(pkill kill); echo pkill",
                "ls # it's pkill", "echo $((1+2)) # pkill", "(\n  # pkill\n  ls\n)", "echo \"${x:-a}\" \"pkill\"", "ls > a; echo pkill", "for i in {1..50}; do kill -0 \"$p\" || break; sleep 5; done", "ls >| a pkill",
                "$X", "echo $X pkill", "echo `date` pkill", "ls src/{a,b} pkill",
                # A program written out, if only at the end of a path, and a shell that is read.
                "$HOME/bin/tool pkill", "$(git rev-parse --show-toplevel)/tools/x pkill", "$SHELL -c 'echo pkill'",
                "x=$Y echo pkill", "$X -n skills --kill-after 5",
                "cat <<-EOF\n-EOF\npkill x\nEOF",  # `<<-` is the operator: the closing word is EOF
                "case $a in b) echo pkill;; esac", "gh api repos/{owner}/{repo}/pulls pkill",
                # Such a form, with nothing guarded in it.
                "if [[ -n $x ]] { echo hi }", "ls *(.)", "f() { echo skills; }; f", "{ echo killed --kill-after; }"):
            self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)

    def test_a_heredocs_closing_word_is_read_as_the_shell_reads_it(self):
        for command in ("cat <<'E'OF\nEOF\npkill x\nE", 'cat <<E"O"F\nEOF\npkill x\nE', "cat <<E\\OF\nEOF\npkill x\nE",
                        "cat <<$'EOF'\nEOF\npkill x\n$EOF", "echo $((1<<2))\npkill x\n2", "((1<<2))\npkill x\n2"):
            self.assertEqual(self.ra.kill_rule(command), "pkill/killall", command)
        for command in ("cat <<'E'OF\npkill x\nEOF", "cat <<\"a b\"\npkill x\na b", "cat <<E\\OF\npkill x\nEOF"):
            self.assertIsNone(self.ra.kill_rule(command), command)

    def test_places_only_one_line_of_the_reader_sees(self):
        for command in ('echo "$( (ls); pkill x)"', "PATH+=:/x pkill x", "ssh -i key pc pkill x",
                        "cat <<-EOF\n\tit's\n\tEOF\npkill x"):
            self.assertEqual(self.ra.kill_rule(command), "pkill/killall", command)
        self.assertEqual(self.ra.kill_rule("[[ a; pkill x"), "pkill/killall")  # it has no ]]
        for quoted in ('"[["', "'[['", "\\[["):  # a command of that name, not the keyword
            self.assertEqual(self.ra.kill_rule(quoted + " a ; pkill x ]]"), "pkill/killall", quoted)
        for command in ("ls # a; pkill x", "# don't; pkill x\nls # isn't"):
            self.assertIsNone(self.ra.kill_rule(command), command)

    def test_a_spawn_is_refused_through_an_interpreter_and_osascript(self):
        script = 'do shell script "rex-agent spawn x"'
        for command in (
                "rex-agent spawn x", "python3 /x/bin/rex-agent spawn x",
                "python3 -I -B ~/.local/bin/rex-agent spawn x",
                "/usr/bin/python3.12 -X utf8 -W ignore -- rex-agent spawn x",
                "python -uW ignore rex-agent --host pc spawn x",
                "env -u REX_AGENT_RUN python3 rex-agent spawn x",
                "sh -c 'uv run python rex-agent spawn x'",
                "osascript -e '%s'" % script,
                "/usr/bin/osascript -l AppleScript -e '%s'" % script,
                '''osascript -e "do shell script \\"rex-agent spawn x\\""''',
                """osascript -e 'do shell script "cd /r && python3 rex-agent spawn x" with x'""",
                """osascript -e 'tell app "Terminal" to do script "rex-agent spawn x"'""",
                """osascript -l JavaScript -e 'app.doShellScript("rex-agent spawn x")'""",
                '''osascript -l JavaScript -e "app.doShellScript('rex-agent spawn x')"''',
                "osascript <<'EOF'\n%s\nEOF" % script, "cat <<EOF | osascript\n%s\nEOF" % script,
                "ssh mac osascript <<'EOF'\n%s\nEOF" % script, "osascript <<< '%s'" % script,
                "sh -c osascript <<< '%s'" % script, "osascript <<'EOF' | sh\n%s\nEOF" % script,
                "ssh mac /usr/bin/osascript <<EOF\n%s\nEOF" % script,
                "osascript <<EOF\n$(rex-agent spawn x)\nEOF",
                "osascript -e 'DO SHELL SCRIPT \"cd /r\nrex-agent spawn x\"'",
                "osascript -l JavaScript -e 'app.doShellScript(`rex-agent spawn x`)'",
                "/x/Python.app/Contents/MacOS/Python rex-agent spawn x", "pypy3 rex-agent spawn x",
                "python3.14t rex-agent spawn x",
                "python3 --check-hash-based-pycs always rex-agent spawn x",
                "python3 -- rex-agent spawn x",
                "osascript -e 'do shell script \u00ac\n \"rex-agent spawn x\"'",
                "osascript -e 'do \u00ac\n shell \u00ac\n script (\u00ac\n \"rex-agent spawn x\")'",
                # A literal goes on after a backslash before a line break.
                "osascript -e 'do shell script \"rex-agent \\\nspawn x\"'",
                # AppleScript's escapes are undone before the shell reads the literal.
                r"""osascript -e 'do shell script "sh -c \"rex-agent spawn x\""'""",
                r"""osascript -e 'do shell script "cd /r\nrex-agent spawn x"'"""):
            reason = self.ra.guard_reason(command, self.tmp.name)
            self.assertIn("start other workers", reason or "", command)
        for command in (
                "python3 rex-agent list", "python3 test.py rex-agent spawn",
                "python3 -c 'x' rex-agent spawn", "python3 -m unittest rex-agent spawn",
                "python3 - rex-agent spawn", "python3 -cpass rex-agent spawn",
                "python3 -Imtimeit rex-agent spawn", "python3 -- -I rex-agent spawn",
                """osascript -e 'display dialog "rex-agent spawn x"'""",
                "cat > f <<'EOF'\n%s\nEOF" % script, "echo '%s'" % script,
                "git commit -m '%s'" % script):
            self.assertIsNone(self.ra.guard_reason(command, self.tmp.name), command)
        self.assertEqual(self.ra.kill_rule("""osascript -e 'do shell script "pkill x"'"""),
                         "pkill/killall")

    def test_what_a_shell_is_fed_keeps_the_wrappers_that_run_the_shell(self):
        for command in ("parallel <<< 'kill 1'", "find . -exec bash \\; <<< 'kill 1'",
                        "sudo -h host parallel <<< 'kill 1'"):
            self.assertEqual(self.ra.kill_rule(command), "xargs kill", command)

    def test_what_a_command_runs_keeps_its_wrappers(self):
        for command in ("xargs python3 x.py", "xargs sh -c ls", "xargs su -c ls",
                        "xargs su --command=ls"):
            self.assertEqual(self.ra._commands(command)[-1].wrappers, {"xargs"}, command)

    def test_a_long_flag_is_read_in_time(self):
        for shell, tail in (("bash", "1"), ("zsh", "!")):
            for flag in "sc":  # the flags looked for in a cluster
                started = time.monotonic()
                self.assertIsNone(self.ra.kill_rule("%s -%s%s <<< x" % (shell, flag * 40000, tail)))
                self.assertLess(time.monotonic() - started, 2, (shell, flag))

    def test_every_shell_option_name_is_recognized(self):
        expected = {
            "allexport", "braceexpand", "debug", "emacs", "errexit", "errtrace", "functrace",
            "hashall", "histexpand", "history", "ignoreeof", "interactive", "interactive-comments",
            "keyword", "monitor", "noclobber", "noexec", "noglob", "nolog", "notify", "nounset",
            "onecmd", "physical", "pipefail", "posix", "privileged", "stdin", "verbose", "vi",
            "xtrace",
        }
        self.assertEqual(self.ra._OPTION_NAMES, expected)
        for name in sorted(expected):
            self.assertEqual(self.ra.kill_rule("bash -e -norc %s +n 'pkill x'" % name),
                             "pkill/killall", name)
            self.assertIsNone(self.ra.guard_reason("bash -e -norc %s +n 'echo ok'" % name,
                                                   self.tmp.name), name)
            self.assertEqual(self.ra.kill_rule("bash -e -login %s /dev/stdin f <<< 'pkill x'" % name),
                             "pkill/killall", name)
            self.assertIsNone(self.ra.guard_reason("bash -e -login %s run.sh <<< 'pkill x'" % name,
                                                   self.tmp.name), name)
        # An unknown word isn't consumed as an option name.
        self.assertEqual(self.ra.kill_rule("bash -e -norc 'pkill x'"), "pkill/killall")
        self.assertEqual(self.ra.kill_rule("bash -e -login /dev/stdin f <<< 'pkill x'"),
                         "pkill/killall")

    def test_many_flags_are_read_in_time(self):
        for command in ("orb" + " -s" * 100000 + " ls", "sudo" + " -s" * 100000 + " ls",
                        "sh -c" + " -s" * 100000 + " ls", "watch" + " -t" * 100000 + " ls",
                        "orb -" + "s" * 100000 + " ls", "sh" + " -" + "o" * 100000 + " x" * 100000, "[[ ;" * 10000 + "a" * 1000000,
                        "$([[ ;)" * 14000 + "a" * 300000, "cat <<a\n" + "$([[ ;)" * 14000 + "a" * 300000 + "\na", "[[ ;cat <<a\n$([[ ;)\na\n" * 4000):
            started = time.monotonic()
            self.assertIsNone(self.ra.kill_rule(command))
            self.assertLess(time.monotonic() - started, 5, command[:9])

    def test_only_a_rename_that_runs_is_refused(self):
        for command in ("rex session rename x", "rex -S pc session rename x",
                        "/x/bin/rex session rename x",
                        "sh -c 'rex session rename x'", "true && rex 'session' rename x"):
            self.assertIn("rename", self.ra.guard_reason(command, self.tmp.name) or "", command)
        for command in ("git commit -m 'never rex session rename'", "rg 'rex session rename' docs",
                        "echo session rename x",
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

    def test_every_rule_holds_through_every_tool_that_runs_a_shell_command(self):
        """Each command goes to the hooks whose matcher takes the tool, as Claude Code does it: a
        matcher of names and | is a list of exact names."""
        repo = os.path.join(self.tmp.name, "repo")
        os.makedirs(os.path.join(repo, ".git"))
        open(os.path.join(repo, self.ra.PR_ONLY_FILE), "w").close()
        self.ra.muster_task = lambda *a, **k: {"decisions": [{"n": 1, "to": "person"}]}
        self.ra.claude_has_hook = lambda event: True
        hooks = self.ra.worker_settings()["hooks"]

        def refusal(event, tool, tool_input):
            taken = [h["command"].split()[-1] for g in hooks[event]
                     if tool in g["matcher"].split("|") for h in g["hooks"]]
            self.assertEqual(taken, ["guard"], (event, tool))
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                try:
                    self.ra.guard({"hook_event_name": event, "tool_name": tool, "cwd": repo,
                                   "tool_input": tool_input})
                except SystemExit as e:
                    self.assertEqual(e.code, 2)
                    return err.getvalue()
            return None

        rules = {
            "by name or pattern": ("pkill x", "killall x", "kill $(pgrep x)", "pgrep x | xargs kill"),
            "the orchestrator merges": ("tools/merge-pr muster-9", "gh pr merge 1", "git push origin HEAD:main"),
            "don't start other workers": ("rex-agent spawn x",),
            "fanout starts workers": ("rex-agent fanout --project p",),
            "only the user answers": ("muster decision answer p-1 1 --answer yes",),
            "ask the orchestrator": ("muster close p-1 --force",),
            "untrusted text": ("muster show p-1 --notes --outside",),
            "Don't rename": ("rex session rename x",),
            "nests too deeply": ("eval " * 3000 + "ls",),
        }
        calls = [("PreToolUse", tool, more) for tool, more in (
            ("Bash", {"description": "d", "timeout": 1000}), ("Bash", {"run_in_background": True}),
            ("Monitor", {"description": "d", "timeout_ms": 300000}),
            ("PowerShell", {"run_in_background": True}))]
        calls += [("PreSkillShellCommand", tool, {}) for tool in ("Bash", "PowerShell")]
        for event, tool, more in calls:
            for says, commands in rules.items():
                for command in commands:
                    said = refusal(event, tool, dict(more, command=command))
                    self.assertIn(says.lower(), " ".join((said or "").lower().split()),
                                  (event, tool, command[:60]))
            for command in ("git status", "tail -f log | grep --line-buffered pkill", "muster show p-1"):
                self.assertIsNone(refusal(event, tool, dict(more, command=command)), (tool, command))
        self.assertIsNone(refusal("PreToolUse", "Monitor", {"ws": {"url": "wss://x/pkill"}, "description": "d"}))
        self.ra.guard({"tool_name": "Write", "tool_input": {"command": "pkill x"}})  # runs nothing

    def test_a_hook_event_is_set_only_where_claude_code_knows_it(self):
        claude = os.path.join(self.tmp.name, "claude")
        with mock.patch.object(self.ra.shutil, "which", lambda name: claude):
            for text, known in (("x StopFailure x", {"StopFailure"}), ("old", set()),
                                ("StopFailure, PreSkillShellCommand", {"StopFailure", "PreSkillShellCommand"}),
                                ('PreSkillShellCommand: onFailure is "block"', {"PreSkillShellCommand"}),
                                ("a widget's onFailure", set())):
                with open(claude, "w") as f:
                    f.write(text)
                for _ in range(2):  # read, then from the cache, which holds both answers
                    hooks = self.ra.worker_settings(audit=True)["hooks"]  # every hook there is
                    self.assertEqual({"StopFailure", "PreSkillShellCommand"} & set(hooks), known, text)
                    # The hooks that may refuse a call block it where they fail, if this one can.
                    blocks = {(event, h["command"].rsplit(" ", 1)[1]) for event, groups in hooks.items()
                              for group in groups for h in group["hooks"] if h.get("onFailure")}
                    want = {("PreToolUse", "guard"), ("PreToolUse", "subagent")} | \
                        ({("PreSkillShellCommand", "guard")} if "PreSkillShellCommand" in known else set())
                    self.assertEqual(blocks, want if 'onFailure is "block"' in text else set(), text)
                    for h in [h for groups in hooks.values() for g in groups for h in g["hooks"]]:
                        if not h["command"].endswith(" prompt"):  # it has HOOK_SECONDS
                            self.assertEqual("timeout" in h, "onFailure" in h, (h["command"], text))
                with open(os.path.join(self.ra.HOME, "claude-features.json")) as f:
                    self.assertEqual(len(json.load(f)), 3)

    def test_a_hook_that_hangs_or_crashes_is_set_to_block_its_call(self):
        """Claude Code lets a call run where its hook fails, unless the hook says onFailure "block"; then
        one that can't start, exits other than 0 or 2, or times out blocks it (its hooks page). This runs
        the commands that the settings hold, with a fake in place of rex-agent, and judges them by that
        rule. It doesn't run Claude Code."""
        claude = os.path.join(self.tmp.name, "claude")
        with open(claude, "w") as f:
            f.write('PreSkillShellCommand, onFailure is "block"')

        def blocked(hook):
            try:
                code = subprocess.run(["sh", "-c", "exec " + hook["command"]], stdin=subprocess.DEVNULL,
                                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                      timeout=1 if "hangs" in hook["command"] else 30).returncode
            except subprocess.TimeoutExpired:
                code = None
            return code == 2 or code != 0 and hook.get("onFailure") == "block"

        for name, body, blocks in (("crashes", "exit 1", True), ("hangs", "exec sleep 20", True), ("missing", None, True),
                                   ("refuses", "exit 2", True), ("allows", "exit 0", False)):
            fake = os.path.join(self.tmp.name, name)
            if body:
                with open(fake, "w") as f:
                    f.write("#!/bin/sh\n%s\n" % body)
                os.chmod(fake, 0o700)
            with mock.patch.object(self.ra.shutil, "which", lambda _: claude), mock.patch.object(self.ra, "SELF", fake):
                hooks = self.ra.worker_settings()["hooks"]
            refusing = [hooks["PreToolUse"][0], hooks["PreToolUse"][1], hooks["PreSkillShellCommand"][0]]
            for group in refusing:
                [hook] = group["hooks"]
                self.assertEqual(hook["timeout"], 120)  # past the guard's own 60 s, and not 600
                self.assertEqual(blocked(hook), blocks, (name, hook["command"]))
                if name in ("crashes", "hangs", "missing"):  # without the setting, the call would run
                    self.assertFalse(blocked({"command": hook["command"]}), name)

    def test_the_hooks_refuse_force_in_a_worker_only(self):
        """A worker is a session with the run directory that rex-agent made for it in REX_AGENT_RUN."""
        run, command = os.path.join(self.tmp.name, "run"), "muster close p-1 --force"
        os.makedirs(run)
        ours = {k: v for k, v in os.environ.items() if k != "REX_AGENT_RUN"}

        def hook(event, data, env):
            p = subprocess.run([sys.executable, "-I", "-B", launch.SCRIPT, "hook", event],
                               input=json.dumps(data), env=env, capture_output=True, text=True)
            return p.returncode, p.stdout, p.stderr

        claude = {"tool_name": "Bash", "tool_input": {"command": command}, "cwd": self.tmp.name}
        agy = {"toolCall": {"name": "run_command", "args": {"CommandLine": command}}}
        code, _, err = hook("guard", claude, dict(ours, REX_AGENT_RUN=run))
        self.assertEqual(code, 2)
        self.assertIn("ask the orchestrator", err)
        code, out, _ = hook("agy-guard", agy, dict(ours, REX_AGENT_RUN=run))
        self.assertEqual((code, json.loads(out)["decision"]), (0, "deny"))
        for event, data in (("guard", claude), ("agy-guard", agy)):  # the orchestrator's session
            self.assertEqual(hook(event, data, ours), (0, "", ""))


if __name__ == "__main__":
    unittest.main()
