#!/bin/bash
# Installs the watchdog for this user, with no sudo, on the machine that watches a Muster
# server: a LaunchAgent on macOS, a systemd user timer on Linux (docs/operations.md, "The
# watchdog"). Opt-in, run as yourself from a checkout; deploy/install-mac.sh --watchdog
# and deploy/install-pc.sh --watchdog run it too.
#
#   bash deploy/watchdog/install-watchdog.sh [--dry-run] [--interval SECONDS]
#   bash deploy/watchdog/install-watchdog.sh --uninstall [--dry-run]
#
# It needs what `muster doctor` needs here: ~/.local/bin/muster and ~/.config/muster with
# config.toml and the token. It installs ~/.local/libexec/muster/muster-watchdog, sends a
# test notification, and loads a job that runs it every 300 seconds (--interval changes
# that). Run again, it updates what differs. --uninstall removes the job, the script and
# what it remembers; watchdog.env stays.
#
# The job is dev.muster.watchdog (macOS) or muster-watchdog.timer (Linux).
# MUSTER_LABEL_PREFIX and MUSTER_UNIT_PREFIX change `dev.muster` and `muster`. One HOME
# has one watchdog: its script, state and log are per HOME, not per label. On macOS
# MUSTER_LABEL_PREFIX serves a test in a scratch HOME; on Linux a scratch HOME can't be
# tested this way, since the user's systemd reads units only from the real home.
set -euo pipefail

INTERVAL=300
DRY_RUN=0
UNINSTALL=0
usage() {
  echo "usage: bash $0 [--dry-run] [--interval SECONDS]" >&2
  echo "       bash $0 --uninstall [--dry-run]" >&2
  exit 2
}
while (($#)); do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --uninstall) UNINSTALL=1 ;;
    --interval)
      (($# >= 2)) || usage
      INTERVAL="$2"
      shift
      ;;
    *) usage ;;
  esac
  shift
done

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
say() { printf '\n== %s\n' "$*"; }
note() { printf '   %s\n' "$*"; }
die() {
  printf 'install-watchdog: %s\n' "$*" >&2
  exit 1
}
change() {
  if ((DRY_RUN)); then
    printf '   [dry run] %s\n' "$*"
  else
    printf '   + %s\n' "$*"
    "$@"
  fi
}

[[ "$(id -u)" != 0 ]] || die "run it as yourself, not with sudo: it needs no root"
if [[ ! "$INTERVAL" =~ ^[1-9][0-9]{1,5}$ ]]; then
  die "--interval takes a whole number of seconds, 10 or more"
fi
# HOME goes into the plist (sed, XML) or the units (sed, quoted strings).
[[ "$HOME" == /* ]] || die "HOME must be an absolute path"
if [[ "$HOME" =~ [\'\"\\\$\`\|\&\<\>\%] || "$HOME" == *$'\n'* ]]; then
  die "HOME ($HOME) holds a character this install can't write into its files: one of ' \" \\ \$ \` | & < > %"
fi

OS="$(uname -s)"
LIBEXEC="$HOME/.local/libexec/muster"
SCRIPT="$LIBEXEC/muster-watchdog"
STATE_DIR="$HOME/.local/state/muster-watchdog"
case "$OS" in
  Darwin)
    LABEL="${MUSTER_LABEL_PREFIX:-dev.muster}.watchdog"
    DOMAIN="gui/$(id -u)"
    AGENTS="$HOME/Library/LaunchAgents"
    PLIST="$AGENTS/$LABEL.plist"
    LOG="$HOME/Library/Logs/muster-watchdog.log"
    ;;
  Linux)
    UNIT="${MUSTER_UNIT_PREFIX:-muster}-watchdog"
    UNITS="$HOME/.config/systemd/user"
    LOG="journalctl --user -u $UNIT"
    ;;
  *) die "the watchdog runs on macOS or Linux, not $OS" ;;
esac

# Writes the template $1, filled in, to $2 unless it already says that; sets `wrote`.
wrote=0
fill() {
  local tmp
  tmp="$(mktemp)"
  sed -e "s|__HOME__|$HOME|g" -e "s|__LABEL__|${LABEL:-}|g" -e "s|__INTERVAL__|$INTERVAL|g" \
    "$REPO/$1" >"$tmp"
  if [[ "$2" == *.plist ]]; then
    plutil -lint "$tmp" >/dev/null || die "$1 isn't a valid plist"
  fi
  if [[ -f "$2" ]] && cmp -s "$tmp" "$2"; then
    note "$2 is up to date"
  else
    change install -m 644 "$tmp" "$2"
    wrote=1
  fi
  rm -f "$tmp"
}

# Unloads the LaunchAgent and waits for it to be gone: bootout returns while the job may
# still be stopping.
unload() {
  if launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1; then
    change launchctl bootout "$DOMAIN/$LABEL"
    local deadline=$((SECONDS + 45))
    while ((!DRY_RUN)) && launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1; do
      ((SECONDS < deadline)) || die "$LABEL is still loaded 45 s after launchctl bootout"
      sleep 1
    done
  fi
}

((DRY_RUN)) && echo "Dry run: nothing is changed."

if ((UNINSTALL)); then
  say "Removing the watchdog"
  if [[ "$OS" == Darwin ]]; then
    unload
    if [[ -e "$PLIST" ]]; then change rm -f "$PLIST"; fi
    if [[ -e "$LOG" ]]; then change rm -f "$LOG"; fi
  elif [[ -e "$UNITS/$UNIT.timer" || -e "$UNITS/$UNIT.service" ]]; then
    change systemctl --user disable --now "$UNIT.timer"
    change systemctl --user stop "$UNIT.service"
    change rm -f "$UNITS/$UNIT.timer" "$UNITS/$UNIT.service"
    change systemctl --user daemon-reload
  fi
  if [[ -e "$SCRIPT" ]]; then change rm -f "$SCRIPT"; fi
  if [[ -d "$STATE_DIR" ]]; then change rm -rf "$STATE_DIR"; fi
  say "Done."
  exit 0
fi

# The job gets no XDG_CONFIG_HOME, so it reads ~/.config/muster.
[[ -f "$HOME/.config/muster/config.toml" ]] ||
  die "no $HOME/.config/muster/config.toml: set up the muster CLI on this machine first"
if [[ ! -x "$HOME/.local/bin/muster" ]] &&
  ! grep -q '^MUSTER_WATCHDOG_MUSTER=' "$HOME/.config/muster/watchdog.env" 2>/dev/null; then
  die "no $HOME/.local/bin/muster: install the muster CLI on this machine first"
fi
if [[ "$OS" == Linux ]] && ! command -v notify-send >/dev/null &&
  ! grep -q '^MUSTER_WATCHDOG_NOTIFY=' "$HOME/.config/muster/watchdog.env" 2>/dev/null; then
  die "no notify-send: install it (Debian's libnotify-bin), or set MUSTER_WATCHDOG_NOTIFY in $HOME/.config/muster/watchdog.env (docs/operations.md, \"The watchdog\")"
fi

say "1. the script"
change mkdir -p "$LIBEXEC"
if [[ -f "$SCRIPT" ]] && cmp -s "$REPO/deploy/watchdog/muster-watchdog" "$SCRIPT"; then
  note "$SCRIPT is up to date"
else
  change install -m 755 "$REPO/deploy/watchdog/muster-watchdog" "$SCRIPT"
fi

say "2. a test notification"
if ((DRY_RUN)); then
  note "[dry run] $SCRIPT --test"
else
  "$SCRIPT" --test || die "the test notification failed: the watchdog isn't loaded"
  note "sent: if you don't see it, allow notifications for it (docs/operations.md, \"The watchdog\")"
fi

say "3. the job, every $INTERVAL s"
if [[ "$OS" == Darwin ]]; then
  change mkdir -p "$AGENTS" "$HOME/Library/Logs"
  fill deploy/launchd/muster-watchdog.plist "$PLIST"
  if ((wrote)); then unload; fi
  if launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1 && ((!wrote)); then
    note "$LABEL is loaded"
  else
    # Only an agent someone disabled needs enabling; enabling writes a lasting override.
    if grep -Eq "\"$LABEL\" => (disabled|true)" <<<"$(launchctl print-disabled "$DOMAIN")"; then
      change launchctl enable "$DOMAIN/$LABEL"
    fi
    change launchctl bootstrap "$DOMAIN" "$PLIST"
  fi
else
  change mkdir -p "$UNITS"
  fill deploy/systemd/muster-watchdog.service "$UNITS/$UNIT.service"
  fill deploy/systemd/muster-watchdog.timer "$UNITS/$UNIT.timer"
  change systemctl --user daemon-reload
  change systemctl --user enable "$UNIT.timer"
  change systemctl --user restart "$UNIT.timer"
fi

say "Done. The watchdog checks the server every $INTERVAL s; its log: $LOG"
