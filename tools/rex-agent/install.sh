#!/bin/sh
# Installs rex-agent from this checkout: the launcher to ~/.local/bin/rex-agent, its module
# (with cached bytecode) to ~/.local/lib/rex-agent/rex_agent.py, and its skill to
# ~/.claude/skills/rex-agent/SKILL.md. A file that is already there and differs is kept beside
# it as <file>.bak-<date>. Your settings (~/.config/rex-agent/config.toml) and local notes
# (~/.config/rex-agent/SKILL.local.md) are yours: this never writes them.
#
#   tools/rex-agent/install.sh [--link] [--rex] [--notify] [--dry-run]
#
#   --link     symlink the script and the skill to this checkout instead of copying them (they
#              then change with the checkout, and break if it moves or checks out a commit
#              without them)
#   --rex      also copy the optional Rex pieces to ~/.config/rex/: agents.lua (agent shortcuts
#              and the resume rule), agent-notify.lua and deploy/rex/muster.lua. init.lua is
#              never edited: it prints the lines to add
#   --notify   macOS: also write the launch agent that keeps agent-notify.lua running,
#              ~/Library/LaunchAgents/local.rex-agent-notify.plist, and print the command that
#              loads it
#   --dry-run  say what it would do, change nothing
set -eu

HERE=$(cd "$(dirname "$0")" && pwd -P)
REPO=$(cd "$HERE/../.." && pwd -P)
LINK=0 REXCFG=0 NOTIFY=0 DRY=0
for arg in "$@"; do
  case "$arg" in
    --link) LINK=1 ;;
    --rex) REXCFG=1 ;;
    --notify) NOTIFY=1 ;;
    --dry-run|-n) DRY=1 ;;
    -h|--help) sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "install.sh: unknown option $arg (see --help)" >&2; exit 2 ;;
  esac
done

STAMP=$(date +%Y%m%d-%H%M%S)
say() { printf '%s\n' "$*"; }
# bak DEST: a backup name for DEST that no file has yet, so a second run in the same second
# (copy, then --link) never overwrites the first run's backup.
bak() {
  b="$1.bak-$STAMP" i=1
  while [ -e "$b" ] || [ -L "$b" ]; do b="$1.bak-$STAMP.$i"; i=$((i + 1)); done
  printf '%s' "$b"
}
run() { if [ "$DRY" = 1 ]; then say "would run: $*"; else "$@"; fi; }

# put SRC DEST MODE: copy (or link) SRC to DEST, keeping a differing DEST as a backup.
# Sets PUT_CHANGED=1 when DEST was created or replaced, else 0.
put() {
  src=$1 dest=$2 mode=$3
  PUT_CHANGED=0
  run mkdir -p "$(dirname "$dest")"
  if [ "$LINK" = 1 ] && [ "$mode" != copy-only ]; then
    if [ -L "$dest" ] && [ "$(readlink "$dest")" = "$src" ]; then say "unchanged: $dest -> $src"; return; fi
    if [ -e "$dest" ] || [ -L "$dest" ]; then b=$(bak "$dest"); run cp -pP "$dest" "$b"; say "kept the old one as $b"; fi
    tmp="$dest.tmp.$$"
    run ln -s "$src" "$tmp"
    run mv -f "$tmp" "$dest"
    PUT_CHANGED=1; say "linked: $dest -> $src"; return
  fi
  if [ -f "$dest" ] && [ ! -L "$dest" ] && cmp -s "$src" "$dest"; then say "unchanged: $dest"; return; fi
  if [ -e "$dest" ] || [ -L "$dest" ]; then b=$(bak "$dest"); run cp -pP "$dest" "$b"; say "kept the old one as $b"; fi
  tmp="$dest.tmp.$$"
  run cp "$src" "$tmp"
  case "$mode" in exec) run chmod 755 "$tmp" ;; *) run chmod 644 "$tmp" ;; esac
  run mv -f "$tmp" "$dest"
  PUT_CHANGED=1
  say "installed: $dest"
}

# compile_pyc TARGET CHANGED: pre-compile TARGET to hash-checked bytecode so rex-agent starts
# without parsing the module (even when its cache folder is read-only, e.g. musterd.service),
# and remove stale rex_agent.*.pyc files from other Python versions.
compile_pyc() {
  target=$1 changed=$2
  if [ "$DRY" = 1 ]; then
    say "would run: python3 -m py_compile $target"
    return
  fi
  if ! python3 - "$target" "$changed" <<'PY'
import sys
sys.path[:] = [p for p in sys.path if p]  # `python3 -` puts the current folder first
import importlib.util, os, py_compile

target = os.path.realpath(sys.argv[1])
changed = sys.argv[2] == "1"
try:
    with open(target, "rb") as f:
        src_hash = importlib.util.source_hash(f.read())
    st = os.stat(target)
    pyc = importlib.util.cache_from_source(target)
    need = True
    if not changed and os.path.isfile(pyc):
        with open(pyc, "rb") as f:
            hdr = f.read(16)
        if (len(hdr) == 16 and hdr[:4] == importlib.util.MAGIC_NUMBER
                and int.from_bytes(hdr[4:8], "little") == 3 and hdr[8:16] == src_hash):
            need = False
    if need:
        py_compile.compile(target, cfile=pyc, doraise=True,
                           invalidation_mode=py_compile.PycInvalidationMode.CHECKED_HASH)
    stem = os.path.splitext(os.path.basename(target))[0] + "."
    keep = os.path.realpath(pyc)
    dirs = {
        os.path.dirname(pyc),
        os.path.join(os.path.dirname(target), "__pycache__"),
        os.path.join(os.path.expanduser("~"), "Library", "Caches", "com.apple.python",
                     os.path.dirname(target).lstrip(os.sep)),
    }
    for d in dirs:
        if not os.path.isdir(d):
            continue
        for name in os.listdir(d):
            if not (name.startswith(stem) and name.endswith(".pyc")):
                continue
            p = os.path.join(d, name)
            if os.path.realpath(p) == keep:
                continue
            stale = changed
            if not stale:
                try:
                    with open(p, "rb") as f:
                        hdr = f.read(16)
                    if len(hdr) < 16:
                        stale = True
                    else:
                        flags = int.from_bytes(hdr[4:8], "little")
                        if flags & 1:
                            stale = hdr[8:16] != src_hash
                        else:
                            stale = (
                                int.from_bytes(hdr[8:12], "little") != (int(st.st_mtime) & 0xFFFFFFFF)
                                or int.from_bytes(hdr[12:16], "little") != (st.st_size & 0xFFFFFFFF)
                            )
                except OSError:
                    stale = True
            if stale:
                try:
                    os.unlink(p)
                except OSError:
                    pass
except OSError as e:
    sys.stderr.write("install.sh: warning: couldn't cache bytecode for %s: %s\n" % (target, e))
PY
  then
    say "install.sh: warning: couldn't cache bytecode for $target" >&2
  fi
}

# python3 runs rex-agent (#!/usr/bin/env python3). TOML settings need 3.11+ (tomllib).
if ! command -v python3 >/dev/null 2>&1; then
  say "install.sh: python3 isn't on PATH; rex-agent needs it" >&2; exit 1
fi
PYV=$(python3 -I -c 'import sys; print("%d.%d" % sys.version_info[:2])')
if ! python3 -I -c 'import sys; sys.exit(sys.version_info < (3, 9))'; then
  say "install.sh: python3 is $PYV; rex-agent needs 3.9 or later" >&2; exit 1
fi

put "$HERE/rex_agent.py" "$HOME/.local/lib/rex-agent/rex_agent.py" file
if [ "$LINK" = 1 ]; then
  compile_pyc "$HERE/rex_agent.py" "$PUT_CHANGED"
else
  compile_pyc "$HOME/.local/lib/rex-agent/rex_agent.py" "$PUT_CHANGED"
fi
put "$HERE/rex-agent" "$HOME/.local/bin/rex-agent" exec
put "$HERE/SKILL.md" "$HOME/.claude/skills/rex-agent/SKILL.md" file

if [ "$REXCFG" = 1 ]; then
  put "$HERE/rex/agents.lua" "$HOME/.config/rex/agents.lua" copy-only
  put "$HERE/rex/agent-notify.lua" "$HOME/.config/rex/agent-notify.lua" copy-only
  put "$REPO/deploy/rex/muster.lua" "$HOME/.config/rex/muster.lua" copy-only
  say ""
  say "Add to ~/.config/rex/init.lua (back it up first), then: rex config check && rex config reload"
  say '  local muster = require("muster")   -- only if you use Muster'
  say '  local agents = require("agents")'
  say '  rex.bind("ctrl+cmd+a", "agents_go")'
  say '  rex.bind("ctrl+cmd+j", "agents_next")'
  say '  rex.bind("ctrl+cmd+n", "agents_spawn")'
fi

if [ "$NOTIFY" = 1 ]; then
  if [ "$(uname -s)" != Darwin ]; then say "install.sh: --notify is for macOS" >&2; exit 2; fi
  REX="$HOME/Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex"
  [ -x "$REX" ] || REX=$(command -v rex || true)
  if [ -z "$REX" ]; then say "install.sh: can't find rex (is Rex for Mac installed?)" >&2; exit 1; fi
  PLIST="$HOME/Library/LaunchAgents/local.rex-agent-notify.plist"
  TMP=$(mktemp)
  # @REX@ and @HOME@ hold paths with spaces and slashes: replace them with awk, not sed.
  awk -v rex="$REX" -v home="$HOME" '{ gsub(/@REX@/, rex); gsub(/@HOME@/, home); print }' \
    "$HERE/rex/rex-agent-notify.plist.in" > "$TMP"
  put "$TMP" "$PLIST" copy-only
  rm -f "$TMP"
  say ""
  say "Load it (and after a change, bootout first):"
  say "  launchctl bootstrap gui/$(id -u) \"$PLIST\""
  say "  launchctl bootout gui/$(id -u)/local.rex-agent-notify   # to stop it"
fi

say ""
CFG=
for f in "$HOME/.config/rex-agent/config.toml" "$HOME/.config/rex-agent/config.json"; do
  [ -z "$CFG" ] && [ -e "$f" ] && CFG=$f
done
if [ -n "$CFG" ]; then
  say "Settings: $CFG (rex-agent config shows them)"
elif python3 -I -c 'import tomllib' 2>/dev/null; then
  say "Settings: none yet, so the defaults apply. To change them:"
  say "  mkdir -p ~/.config/rex-agent && cp \"$HERE/config.example.toml\" ~/.config/rex-agent/config.toml"
else
  say "Settings: none yet, so the defaults apply. python3 is $PYV, which can't read TOML: write"
  say "  the keys of $HERE/config.example.toml as JSON in ~/.config/rex-agent/config.json."
fi
case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) say "Add ~/.local/bin to your PATH." ;; esac
