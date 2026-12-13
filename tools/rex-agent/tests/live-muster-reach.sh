#!/bin/bash
# live-muster-reach.sh: does each kind of rex-agent worker reach Muster from its own sandbox on
# this machine (#326)? For each kind (claude, codex, agy; a kind not installed is SKIP) it
# creates a task on a SCRATCH server, spawns a worker for it with `rex-agent spawn --task -w`,
# whose brief has it run `muster show "$MUSTER_TASK"` and `muster note "$MUSTER_TASK" --body`,
# waits for it, and prints PASS when the task has that note written by the worker itself:
#
#   PASS claude mac   (note by mac:reach-claude-1234)
#
# Run it on each machine, by the orchestrator (a worker can't spawn workers):
#
#   tools/rex-agent/tests/live-muster-reach.sh XDG_DIR [KIND ...]
#   ssh pc 'bash -l path/to/live-muster-reach.sh XDG_DIR'
#
# XDG_DIR is an XDG_CONFIG_HOME whose muster/config.toml and token point at a scratch musterd
# (.claude/skills/muster-dev/references/machines.md#scratch-servers), never the live one: a
# server on port 7070 is refused. A `muster` wrapper with that XDG_CONFIG_HOME goes first on
# PATH and in REX_AGENT_MUSTER, so rex-agent's claim and every worker's own `muster` (a Codex
# worker's through its worktree's .codex/config.toml, which carries PATH) reach the scratch
# server. The workers' worktrees are of a throwaway repository under ~/.cache (Codex reads a
# worktree's .codex/config.toml only in a trusted project: one under a trusted folder such as
# your home), removed at the end with their tabs; the tasks stay on the scratch server.
set -u
[ $# -ge 1 ] || { sed -n 2,24p "$0"; exit 2; }
xdg=$(cd "$1" && pwd) || exit 2
shift
kinds=${*:-claude codex agy}
cfg=$xdg/muster/config.toml
[ -r "$cfg" ] || { echo "no $cfg" >&2; exit 2; }
if grep -E '^[[:space:]]*server[[:space:]]*=.*:7070' "$cfg" >/dev/null; then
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
  MUSTER_RUN XDG_CONFIG_HOME
muster status >/dev/null || { echo "the scratch server doesn't answer" >&2; exit 2; }
muster project add lreach --name "Live reach" >/dev/null 2>&1 || true
repo=$work/live-muster-reach
git init -q -b main "$repo" && git -C "$repo" commit -q --allow-empty --no-gpg-sign -m "live-muster-reach" \
  || { echo "couldn't make the throwaway repository" >&2; exit 2; }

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
  if ! (cd "$repo" && rex-agent spawn --task "$id" --agent "$kind" --name "$name" -w \
          --no-push >"$work/$name.spawn" 2>&1); then
    echo "FAIL $kind $host   (spawn failed: $(tail -1 "$work/$name.spawn"))"
    fails=$((fails + 1))
    continue
  fi
  rex-agent wait "$name" --timeout 900 >/dev/null 2>&1
  machine=$(sed -n 's/^[[:space:]]*machine[[:space:]]*=[[:space:]]*"\(.*\)".*/\1/p' "$cfg")
  verdict=$(muster --json show "$id" --notes | python3 -c '
import json, sys
author, notes = sys.argv[1], json.load(sys.stdin).get("notes") or []
ok = [n for n in notes if n.get("author") == author and n.get("kind") == "progress"
      and "reach ok" in (n.get("body") or "")]
print("PASS" if ok else "FAIL")' "$machine:$name")
  if [ "$verdict" = PASS ]; then
    echo "PASS $kind $host   (note by $machine:$name on $id)"
  else
    echo "FAIL $kind $host   (no progress note by $machine:$name on $id; its report: rex-agent result $name)"
    fails=$((fails + 1))
  fi
  rex-agent close "$name" --remove-worktree >/dev/null 2>&1
done
echo "work files: $work (remove when done)"
exit $((fails > 0))
