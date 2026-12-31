#!/bin/bash
# live-fanout.sh: does `rex-agent fanout` (#264) work for real? It starts its own scratch SurrealDB
# and musterd on loopback, with throwaway tasks, a throwaway git repository and the rex-agent
# beside it (not the installed one), and prints a PASS or FAIL line for each check:
#
#   live-fanout.sh                 the whole test: Haiku workers (--role quick), --max 2, about ten
#                                  minutes. Only an orchestrator can run it, from inside Rex: a
#                                  worker can't start workers. Each worker's report is pushed to
#                                  the session that runs it, as for any worker.
#   live-fanout.sh --no-workers    only what fanout reads from a real server: which task it would
#                                  hand out, and that it leaves a task a restore took from a
#                                  worker. Starts no worker and needs no Rex.
#
# Options: --port N (musterd's; SurrealDB gets N+1; default 21870).
# --bin DIR: the musterd and muster to test, which must have this checkout's schema; default this
# checkout's target/debug (`cargo build -p musterd -p muster`), never the installed ones.
# --work DIR: where the scratch folder goes, default the config's worktree_root, else ~/.cache.
# With one Claude Code doesn't trust yet (`--work ~/.cache`), each worker also meets its trust
# prompt, which rex-agent answers; Claude Code then remembers the throwaway repository as trusted.
# SurrealDB 4.0.1 comes from MUSTER_SURREAL_BIN, else ~/.local/opt/muster/surreal-4.0.1.
#
# It never touches another server: the CLI's config, musterd's HOME and its runtime directory are in
# the scratch folder, and ports 7070 and 8000 are refused. At the end, and when interrupted, it
# stops the fanout, closes the workers this run started by their recorded names, and stops its two
# servers by the pids it started. Run folders stay in ~/.claude/rex-agent/runs, as for any worker.
set -u
usage() { sed -n '2,/^set -u$/p' "$0" | sed '$d'; exit 2; }
port=21870 workers=1 parent= bin=
while [ $# -gt 0 ]; do
  case $1 in
    --no-workers) workers=; shift ;;
    --port) [ $# -ge 2 ] || usage; port=$2; shift 2 ;;
    --bin) [ $# -ge 2 ] || usage; bin=$2; shift 2 ;;
    --work) [ $# -ge 2 ] || usage; parent=$2; shift 2 ;;
    *) usage ;;
  esac
done
say() { printf '%s %s\n' "$(date +%H:%M:%S)" "$*"; }
stop_here() { echo "live-fanout: $*" >&2; exit 2; }
[ -z "$workers" ] || [ -z "${REX_AGENT_RUN:-}" ] || stop_here "a worker can't start workers"
case $port in *[!0-9]*|'') usage ;; esac
for p in "$port" $((port + 1)); do
  case $p in 7070|8000) stop_here "port $p is a live server's" ;; esac
  ! nc -z 127.0.0.1 "$p" 2>/dev/null || stop_here "port $p is in use: pass --port"
done
here=$(cd "$(dirname "$0")" && pwd)
ra=$here/../rex-agent
surreal=${MUSTER_SURREAL_BIN:-$HOME/.local/opt/muster/surreal-4.0.1}
[ -x "$surreal" ] || stop_here "no SurrealDB 4.0.1 at $surreal: set MUSTER_SURREAL_BIN"
root=$(cd "$here/../../.." && pwd)
bin=${bin:-$root/target/debug}
[ -x "$bin/musterd" ] && [ -x "$bin/muster" ] && bin=$(cd "$bin" && pwd) ||
  stop_here "no musterd and muster in $bin: run \`cargo build -p musterd -p muster\` in $root, or pass --bin DIR"
muster=$bin/muster musterd=$bin/musterd
[ -n "$parent" ] || parent=$("$ra" config | python3 -c '
import json, os, sys
root = (json.load(sys.stdin).get("settings") or {}).get("worktree_root") or ""
print(os.environ.get("REX_AGENT_WORKTREE_ROOT", root))')
free=$(df -Pk "$HOME" | awk 'NR == 2 {print int($4 / 1048576)}')
[ "$free" -ge 2 ] || stop_here "only $free GiB free on the disk of $HOME, where the run folders and Claude Code's files go: free some first"
[ -d "$parent" ] || { parent=$HOME/.cache; mkdir -p "$parent"; }
umask 077
work=$(mktemp -d "$parent/live-fanout.XXXXXX") && work=$(cd "$work" && pwd -P) || exit 2
key=fl$$
fails=0
pids=
check() {  # check "what" CONDITION...: PASS when the test command succeeds
  local what=$1; shift
  if "$@"; then echo "PASS $what"; else echo "FAIL $what"; fails=$((fails + 1)); fi
}

runs=${REX_AGENT_HOME:-$HOME/.claude/rex-agent}/runs
# The workers this run started: their run folders' tasks are of this run's project. No heredoc here:
# bash writes one to a temporary file, and a full disk would then hide workers left to close.
mine() {
  python3 -c '
import json, os, sys
runs, key = sys.argv[1:3]
for n in sorted(os.listdir(runs)) if os.path.isdir(runs) else []:
    try:
        task = json.load(open(os.path.join(runs, n, "meta.json")))["muster"]["task"]
        state = json.load(open(os.path.join(runs, n, "status.json")))["state"]
    except (OSError, ValueError, KeyError, TypeError):
        continue
    if task.rsplit("-", 1)[0] == key and not (sys.argv[3:] == ["--open"] and state == "closed"):
        print(n)' "$runs" "$key" "$@"
}

clean_up() {
  trap - EXIT INT TERM
  local n left=
  if [ -n "$workers" ]; then
    "$ra" fanout --stop --name "$key" 2>&1 | sed 's/^/  /'
    for n in $(mine --open); do
      "$ra" close "$n" --remove-worktree 2>&1 | sed 's/^/  /'
    done
    for n in $(mine); do  # those fanout closed itself still have their worktrees
      git -C "$work/$key" worktree list --porcelain | sed -n 's/^worktree //p' | grep "/$n\$" |
        while read -r wt; do
          git -C "$work/$key" worktree remove "$wt" || echo "  kept $wt"
          rmdir "$(dirname "$wt")" 2>/dev/null
        done
    done
    left=$(mine --open) || left="unknown, since the run folders can't be read"
  fi
  for n in $pids; do kill "$n" 2>/dev/null; wait "$n" 2>/dev/null; done
  if [ -n "$left" ]; then
    echo "still open: $left; the scratch folder stays: $work"
    fails=$((fails + 1))
  elif [ "$fails" -gt 0 ]; then
    echo "the scratch folder stays, for its logs: $work"
  else
    rm -rf "$work"
  fi
  exit $((fails > 0))
}
trap clean_up EXIT
trap 'echo interrupted; fails=$((fails + 1)); clean_up' INT TERM

# ---- the scratch server (docs/without-rex.md, "A quick start on one machine")
mkdir -p "$work"/{home/.config/muster,home/.local/state/musterd,run,xdg/muster,bin,data}
conf=$work/home/.config/muster
for p in root musterd admin backup; do openssl rand -hex 24 | tr -d '\n' > "$conf/$p.pass"; done
openssl rand -hex 32 | tr -d '\n' > "$work/xdg/muster/token"
machine=$(sed -n 's/^[[:space:]]*machine[[:space:]]*=[[:space:]]*"\(.*\)".*/\1/p' "$HOME/.config/muster/config.toml" 2>/dev/null)
machine=${machine:-mac}
printf '[machines]\n%s = "%s"\n' "$machine" "$(shasum -a 256 < "$work/xdg/muster/token" | cut -d' ' -f1)" \
  > "$work/home/.local/state/musterd/machine-tokens.toml"
printf 'peer_check = "local"\nbind = "127.0.0.1:%s"\ndatabase_url = "ws://127.0.0.1:%s"\ndatabase_user = "musterd"\n' \
  "$port" $((port + 1)) > "$conf/musterd.toml"
printf 'server = "http://127.0.0.1:%s"\nmachine = "%s"\n' "$port" "$machine" > "$work/xdg/muster/config.toml"
server() {
  env -u XDG_CONFIG_HOME HOME="$work/home" XDG_RUNTIME_DIR="$work/run" CREDENTIALS_DIRECTORY="$conf" \
    MUSTER_SURREAL_BIN="$surreal" "$musterd" --config "$conf/musterd.toml" "$@"
}
SURREAL_USER=root SURREAL_PASS=$(cat "$conf/root.pass") "$surreal" start --bind "127.0.0.1:$((port + 1))" \
  --no-defaults --deny-net --deny-scripting --deny-arbitrary-query=guest,record \
  --deny-http=mcp,graphql,gql,key,signup,api,bucket \
  "surrealkv://$work/data/surreal?block_cache_capacity=134217728&max_memtable_size=67108864" \
  > "$work/surreal.log" 2>&1 &
pids=$!
for _ in $(seq 60); do nc -z 127.0.0.1 $((port + 1)) 2>/dev/null && break; sleep 0.5; done
server admin define-users --root-password-file "$conf/root.pass" > "$work/setup.log" 2>&1 &&
  server admin migrate >> "$work/setup.log" 2>&1 || { tail -5 "$work/setup.log"; fails=1; exit; }
env -u XDG_CONFIG_HOME HOME="$work/home" XDG_RUNTIME_DIR="$work/run" CREDENTIALS_DIRECTORY="$conf" \
  "$musterd" --config "$conf/musterd.toml" serve > "$work/musterd.log" 2>&1 &
pids="$! $pids"
printf '#!/bin/sh\nXDG_CONFIG_HOME=%s exec %s "$@"\n' "'$work/xdg'" "'$muster'" > "$work/bin/muster"
chmod 700 "$work/bin/muster"
export PATH="$work/bin:$PATH" REX_AGENT_MUSTER="$work/bin/muster"
unset MUSTER_TASK MUSTER_TOKEN MUSTER_PROJECT XDG_CONFIG_HOME  # its MUSTER_AGENT stays: who it is
for _ in $(seq 60); do muster status > "$work/status" 2>&1 && break; sleep 0.5; done
echo "using $musterd and $muster"
muster status || { tail -5 "$work/musterd.log"; fails=1; exit; }
want=$(ls "$root/schema/migrations" | sed -n 's/^0*\([0-9]*\)_.*/\1/p' | sort -n | tail -1)
grep -q "schema $want," "$work/status" || {
  echo "this checkout is at schema $want: build its musterd and muster"; fails=1; exit; }
muster project add "$key" --name "Live fanout" > /dev/null || { fails=1; exit; }

new() {  # new TITLE BODY [create's options]: the new task's id
  local title=$1 body=$2; shift 2
  muster --json create "$title" --project "$key" --body "$body" "$@" |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])'
}
status_of() {
  muster --json show "$1" | python3 -c 'import json, sys; print(json.load(sys.stdin)["task"]["status"])'
}
is() { [ "$1" = "$2" ] || { echo "  got $1, not $2"; return 1; }; }

# ---- without workers: what fanout reads
if [ -z "$workers" ]; then
  decision=$(new "Waits for a decision" x --label decision -p 0)
  restored=$(new "Taken by a restore" x -p 1)
  lapsed=$(new "Its lease ran out" x -p 1)
  plain=$(new "An ordinary task" x)
  picks() {  # picks [TASK=NAME]: every task fanout would hand out now, in order; first it gives
    # back TASK if NAME, whose spawn failed, holds it
    REX_AGENT_HOME=$work/ra python3 -I -B - "$here/../rex_agent.py" "$key" "$@" 2>> "$work/picks.log" <<'PY'
import importlib.machinery, importlib.util, os, sys
loader = importlib.machinery.SourceFileLoader("ra", sys.argv[1])
ra = importlib.util.module_from_spec(importlib.util.spec_from_loader("ra", loader))
loader.exec_module(ra)
f = {"name": "t", "project": sys.argv[2], "workers": [], "skip": {}, "failed": {},
     "options": {"label": [], "skip_label": list(ra.FANOUT_SKIP_LABELS), "spawn": [],
                 "agent": "claude"},
     "unsure": dict(x.split("=") for x in sys.argv[3:])}
if f["unsure"]:
    os.makedirs(ra.fanout_dir("t"), exist_ok=True)
    ra.fanout_give_back(f)
    assert not f["unsure"], f["unsure"]
got = []
while True:
    task, why = ra.fanout_next(f, got)
    if not task:
        break
    got.append(task["id"])
print(" ".join(got + ["(%s)" % why]))
PY
  }
  check "all but the decision are handed out, in Muster's order" \
    is "$(picks)" "$restored $lapsed $plain (empty)"
  muster --agent holder claim "$lapsed" --lease 1s > /dev/null
  muster --agent holder claim "$plain" > /dev/null
  say "waiting for the reaper to end $lapsed's one-second lease"
  for _ in $(seq 90); do [ "$(status_of "$lapsed")" = open ] && break; sleep 1; done
  muster --agent holder claim "$restored" --lease 20s > /dev/null
  held_until=$(($(date +%s) + 20))
  server admin expire-all > "$work/expire.log" 2>&1 || cat "$work/expire.log"
  check "expire-all reopened the held task" is "$(status_of "$restored")" open
  check "a task a restore took is left, one whose lease ran out isn't" is "$(picks)" "$lapsed (empty)"
  while [ "$(date +%s)" -le $((held_until + 1)) ]; do sleep 1; done
  check "it is handed out once its lease would have ended ($plain's still runs)" \
    is "$(picks)" "$restored $lapsed (empty)"
  muster --agent "fan-$lapsed" claim "$lapsed" > /dev/null
  check "a claim a failed spawn left is given back" \
    is "$(picks "$lapsed=fan-$lapsed")" "$restored $lapsed (empty)"
  check "another agent's claim is left alone" is "$(picks "$plain=fan-$plain")" "$restored $lapsed (empty)"
  check "a claim on a task there is none of is forgotten" \
    is "$(picks "$key-999=fan-$key-999")" "$restored $lapsed (empty)"
  check "the decision was never handed out" is "$(status_of "$decision")" open
  exit
fi

# ---- with workers
git init -q -b main "$work/$key" &&
  git -C "$work/$key" commit -q --allow-empty -m init < /dev/null || { fails=1; exit; }
brief='This is a test of the launcher that started you, on a scratch server. Do only what the task says, with plain `muster` commands. Change no files and make no commits.'
finish='Run `muster note "$MUSTER_TASK" --kind progress --body "seen"`, then `muster close "$MUSTER_TASK" --report "done"`, and stop.'
one=$(new "Close this task" "$finish" -p 0)
blocks=$(new "Block this task" 'Run `muster block "$MUSTER_TASK" --on person --reason "a test question"`, and stop. Do not close the task.' -p 0)
decision=$(new "Waits for a decision" "$finish" --label decision -p 0)
gives=$(new "Give this task back" 'Run `muster release "$MUSTER_TASK"`, and stop. Do not close the task.' -p 1)
two=$(new "Close this task too" "$finish")
three=$(new "Close this one as well" "$finish")

start() { (cd "$work/$key" && "$ra" fanout --project "$key" --name "$key" --max 2 --role quick -w --no-seed --lean "$@" "$brief"); }
running() { "$ra" fanout --status --name "$key" --json | python3 -c 'import json, sys; sys.exit(not json.load(sys.stdin)[0]["running"])'; }
worker_on() {  # the fanout's worker on task $1
  "$ra" fanout --status --name "$key" --json |
    python3 -c 'import json, sys; print(" ".join(w["name"] for w in json.load(sys.stdin)[0]["workers"] if w["task"] == sys.argv[1]))' "$1"
}
stuck() {  # the workers of this run that have waited at a prompt for three minutes
  for n in $(mine --open); do
    python3 -c '
import json, os, sys, time
d = os.path.join(sys.argv[1], sys.argv[2])
s = json.load(open(d + "/status.json"))
if s["state"] == "blocked" and time.time() - s["updated"] > 180:
    print("%s waits at a prompt: %s" % (sys.argv[2], s.get("message")))' "$runs" "$n"
  done
}
state_of() { "$ra" status "$1" --json --no-check | python3 -c 'import json, sys; print(json.load(sys.stdin)[0]["state"])'; }

say "first run: two workers at a time, until nothing is ready"
start --until-empty || { fails=1; exit; }
orch=$(python3 -c 'import json, sys; print((json.load(open(sys.argv[1])).get("orchestrator") or {}).get("name") or "nobody")' \
  "$(dirname "$runs")/fanouts/$key/state.json")
echo "reports go to the session $orch"
end=$(($(date +%s) + 1200))
while running; do
  [ "$(date +%s)" -lt "$end" ] || { echo "it still runs after 20 minutes"; fails=1; exit; }
  at_prompt=$(stuck)
  [ -z "$at_prompt" ] || { echo "$at_prompt"; fails=1; exit; }
  sleep 2
done
"$ra" fanout --status --name "$key"
peak=$(for t in $(muster --json list --project "$key" | python3 -c 'import json, sys; print(*[t["id"] for t in json.load(sys.stdin)["tasks"]])'); do
  muster --json show "$t" --events; done | python3 -c '
import json, sys  # the most claims Muster had at once, from each one'"'"'s start and end
text, at, marks = sys.stdin.read(), 0, []
while text[at:].strip():
    at += len(text[at:]) - len(text[at:].lstrip())
    task, at = json.JSONDecoder().raw_decode(text, at)
    for e in task["events"]:
        if e["verb"] in ("claimed", "released", "closed", "blocked", "expired"):
            marks.append((e["at"], 1 if e["verb"] == "claimed" else -1))
held = most = 0
for _, change in sorted(marks):
    held += change
    most = max(most, held)
print(most)')
check "two tasks at a time, never more" is "$peak" 2
for t in "$one" "$two" "$three"; do check "$t was closed" is "$(status_of "$t")" closed; done
check "$blocks is blocked" is "$(status_of "$blocks")" blocked
check "$gives came back, and was handed out once" is "$(status_of "$gives") $(mine | grep -c "^fan-$gives\(\.[0-9]*\)\{0,1\}\$")" "open 1"
check "$decision was never handed out" is "$(status_of "$decision") $(mine | grep -c "^fan-$decision\$")" "open 0"
check "the tab of every worker that finished is closed" \
  is "$(state_of "fan-$one") $(state_of "fan-$two") $(state_of "fan-$three")" "closed closed closed"
check "the blocked worker's tab is open" is "$(state_of "fan-$blocks")" "done"
for n in $(mine); do  # each finished turn's report, as its own hook logs the push
  check "$n's report reached $orch, which started the fanout" \
    grep -q "push to $orch: delivered" "$runs/$n/events.log"
  sed -n "s/^/  $n: /; /trust prompt/p" "$runs/$n/trust.log" 2>/dev/null
done
echo "the workers and who started them, as Muster has it:"
muster agents | sed 's/^/  /'

say "second run: the blocked task is answered, and the fanout stopped under its new worker"
muster --agent tester close "$gives" --force --report "test over" > /dev/null
muster --agent tester edit "$blocks" --body "Run \`sleep 60\` in the foreground. Then: $finish" > /dev/null
muster --agent tester unblock "$blocks" > /dev/null
start || { fails=1; exit; }
for _ in $(seq 90); do case " $(worker_on "$blocks") " in *" fan-$blocks.2 "*) break ;; esac; sleep 2; done
"$ra" fanout --stop --name "$key"
check "a new worker has the answered task" is "$(worker_on "$blocks")" "fan-$blocks.2"
check "the old worker's tab is closed" is "$(state_of "fan-$blocks")" closed
check "the fanout stopped" is "$(running && echo running || echo stopped)" stopped
"$ra" wait "fan-$blocks.2" --timeout 600 > "$work/wait.log" 2>&1 || cat "$work/wait.log"
check "its worker went on without it and closed the task" is "$(status_of "$blocks")" closed
