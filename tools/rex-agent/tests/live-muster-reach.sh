#!/bin/bash
# live-muster-reach.sh: does each kind of rex-agent worker reach Muster from its own sandbox on
# this machine (#326)? For each kind (claude, codex, agy; a kind not installed is SKIP) it
# creates a task on a SCRATCH server, spawns a worker for it with `rex-agent spawn --task -w`,
# whose brief has it run `muster show "$MUSTER_TASK"` and `muster note "$MUSTER_TASK" --body`,
# waits for it, and prints PASS when the task has that note written by the worker itself:
#
#   PASS claude mac   (note by mac:reach-claude-1234)
#
# SETUP instead of FAIL: the worker stopped at a folder trust prompt, so nothing was tested.
# Either makes the exit status 1.
#
# Run it on each machine, by the orchestrator (a worker can't spawn workers):
#
#   tools/rex-agent/tests/live-muster-reach.sh XDG_DIR [--repo DIR] [KIND ...]
#   ssh pc 'bash -l path/to/live-muster-reach.sh XDG_DIR'
#
# XDG_DIR is an XDG_CONFIG_HOME whose muster/config.toml and token point at a scratch musterd
# (.claude/skills/muster-dev/references/machines.md#scratch-servers), never the live one: a
# server on port 7070 is refused. A `muster` wrapper with that XDG_CONFIG_HOME goes first on
# PATH and in REX_AGENT_MUSTER, so rex-agent's claim and every worker's own `muster` (a Codex
# worker's through its worktree's .codex/config.toml, which carries PATH) reach the scratch
# server.
#
# The workers need a repository that each kind already trusts, or they stop at its trust prompt
# (and Codex reads a worktree's .codex/config.toml only in a trusted project): the main checkout
# of the repository this script is in, or of --repo DIR. Each worker gets a worktree of it at its
# HEAD; the worktree, its branch and its tab are removed at the end, and the tasks stay on the
# scratch server. The script itself changes nothing that Claude Code, Codex or agy trust; but
# `rex-agent spawn` answers Claude Code's trust prompt for its worker's own folders, as for any
# worker, and that yes covers the whole repository: so give --repo only one you trust.
set -u
usage() { sed -n '2,/^set -u$/p' "$0" | sed '$d'; exit 2; }
[ $# -ge 1 ] || usage
xdg=$(cd "$1" && pwd) || exit 2
shift
kinds=
from=$(dirname "$0")
while [ $# -gt 0 ]; do
  case $1 in
    --repo) [ $# -ge 2 ] || usage; from=$2; shift 2 ;;
    -*) usage ;;
    *) kinds="$kinds $1"; shift ;;
  esac
done
kinds=${kinds:-claude codex agy}
# The main checkout: it is what a person has trusted, and every worktree of it goes by that.
repo=$(git -C "$from" worktree list --porcelain 2>/dev/null | sed -n '1s/^worktree //p')
base=$([ -n "$repo" ] && git -C "$repo" rev-parse --verify -q HEAD) || {
  echo "$from isn't in a git checkout with a commit: pass --repo DIR, one you use each kind in" >&2
  exit 2; }
cfg=$xdg/muster/config.toml
[ -r "$cfg" ] || { echo "no $cfg" >&2; exit 2; }
# The address is read only from a plain `server = "..."` line, and a config without one is refused:
# TOML has other ways to write port 7070 (a quoted key, an escape, a multi-line string).
server=$(sed -nE "s/^[[:space:]]*server[[:space:]]*=[[:space:]]*(\"([^\"\\]*)\"|'([^']*)')[[:space:]]*(#.*)?\$/\2\3/p" "$cfg")
if [ -z "$server" ]; then
  echo "refusing: $cfg has no plain server = \"...\" line, so it may name the live server" >&2
  exit 2
fi
if printf '%s\n' "$server" | grep -E ':0*7070/?$' >/dev/null; then
  echo "refusing: $cfg names port 7070, the live server's; use a scratch server" >&2
  exit 2
fi
real=$(command -v muster) || { echo "muster isn't on PATH" >&2; exit 2; }
host=$(hostname -s)
mkdir -p "$HOME/.cache"
work=$(mktemp -d "$HOME/.cache/live-muster-reach.XXXXXX")
mkdir -p "$work/bin"
printf '#!/bin/sh\nXDG_CONFIG_HOME=%s exec %s "$@"\n' "'$xdg'" "'$real'" > "$work/bin/muster"
chmod +x "$work/bin/muster"
export PATH="$work/bin:$PATH" REX_AGENT_MUSTER="$work/bin/muster"
unset MUSTER_AGENT MUSTER_TASK MUSTER_TOKEN MUSTER_PROJECT MUSTER_AGENT_KIND MUSTER_LAUNCHER \
  MUSTER_RUN MUSTER_ORCHESTRATOR XDG_CONFIG_HOME
muster status >/dev/null || { echo "the scratch server doesn't answer" >&2; exit 2; }
muster project add lreach --name "Live reach" >/dev/null 2>&1 || true
echo "workers' worktrees: of $repo at $(git -C "$repo" rev-parse --short "$base")"

# Removes what a spawn left in $repo for BRANCH: its worktree if clean, and the branch while it
# has no commit of its own.
clean_up() {
  local wt
  wt=$(git -C "$repo" worktree list --porcelain |
       awk -v b="branch refs/heads/$1" '/^worktree /{w = substr($0, 10)} $0 == b {print w}')
  if [ -n "$wt" ] && ! git -C "$repo" worktree remove "$wt" 2>/dev/null; then
    echo "  kept worktree $wt (not clean) and branch $1" >&2
  elif [ "$(git -C "$repo" rev-parse -q --verify "refs/heads/$1")" = "$base" ]; then
    git -C "$repo" branch -q -D "$1"
  elif git -C "$repo" rev-parse -q --verify "refs/heads/$1" >/dev/null; then
    echo "  kept branch $1: it has commits of its own" >&2
  fi
}

# Waits for NAME and sets state and block. A prompt before the first report can be Claude Code's
# trust question for the new worktree, which rex-agent answers itself a moment later: so a
# blocked worker gets a little longer before it counts.
settle() {
  local try
  for try in 1 2 3 4; do
    read -r state block <<EOF_STATE
$(rex-agent wait "$1" --timeout 900 --json 2>/dev/null |
  python3 -c 'import json, sys; w = json.load(sys.stdin)[0]; print(w["state"], w.get("block") or "")')
EOF_STATE
    [ "$state" = blocked ] && [ "$try" -lt 4 ] || return 0
    sleep 10
  done
}

brief='This is a test of whether you can reach Muster from your sandbox. Run exactly these two
commands, each once, as one plain command each (no pipe, no heredoc), following any instructions
you were given about running `muster`:

    muster show "$MUSTER_TASK"
    muster note "$MUSTER_TASK" --kind progress --body "reach ok"

Then report what each printed, and stop. Change no files, make no commits, open no pull request,
and do not close the task.'

fails=0
for kind in $kinds; do
  if ! command -v "$kind" >/dev/null; then
    echo "SKIP $kind $host   ($kind isn't installed)"
    continue
  fi
  name=reach-$kind-$$
  id=$(muster --json create "live reach: $kind on $host" --project lreach --body "$brief" |
       python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])') || {
    echo "FAIL $kind $host   (couldn't create its task)"; fails=$((fails + 1)); continue; }
  if git -C "$repo" rev-parse -q --verify "refs/heads/agent/$name" >/dev/null; then
    echo "SETUP $kind $host   ($repo already has a branch agent/$name)"; fails=$((fails + 1)); continue
  fi
  if ! (cd "$repo" && rex-agent spawn --task "$id" --agent "$kind" --name "$name" -w \
          --base "$base" --no-seed --no-push >"$work/$name.spawn" 2>&1); then
    echo "FAIL $kind $host   (spawn failed: $(tail -1 "$work/$name.spawn"))"
    fails=$((fails + 1))
    rex-agent close "$name" --remove-worktree >/dev/null 2>&1
    clean_up "agent/$name"
    continue
  fi
  settle "$name"
  machine=$(sed -n 's/^[[:space:]]*machine[[:space:]]*=[[:space:]]*"\(.*\)".*/\1/p' "$cfg")
  verdict=$(muster --json show "$id" --notes | python3 -c '
import json, sys
author, notes = sys.argv[1], json.load(sys.stdin).get("notes") or []
ok = [n for n in notes if n.get("author") == author and n.get("kind") == "progress"
      and "reach ok" in (n.get("body") or "")]
print("PASS" if ok else "FAIL")' "$machine:$name")
  if [ "$verdict" = PASS ]; then
    echo "PASS $kind $host   (note by $machine:$name on $id)"
  elif [ "$state" = blocked ]; then
    # Its screen says which prompt: a trust prompt is the machine's setup, not the kind's reach
    # (any other, such as asking a person to allow `muster`, is what this test is for).
    rex capture -s "$block" -b "$block" --trim >"$work/$name.screen" 2>&1
    if grep -qi trust "$work/$name.screen"; then
      echo "SETUP $kind $host   (stopped at a trust prompt, so nothing was tested: start $kind in" \
        "$repo once and trust it, or pass --repo; screen: $work/$name.screen)"
    else
      echo "FAIL $kind $host   (stopped at a prompt before writing its note on $id; screen:" \
        "$work/$name.screen)"
    fi
    fails=$((fails + 1))
  else
    echo "FAIL $kind $host   (no progress note by $machine:$name on $id; its report: rex-agent result $name)"
    fails=$((fails + 1))
  fi
  if rex-agent close "$name" --remove-worktree >"$work/$name.close" 2>&1; then
    clean_up "agent/$name"
  else
    echo "  couldn't close $name, so its worktree and branch are left: $(tail -1 "$work/$name.close")" >&2
  fi
done
echo "work files: $work (remove when done)"
exit $((fails > 0))
