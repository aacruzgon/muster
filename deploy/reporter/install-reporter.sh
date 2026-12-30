#!/bin/bash
# Installs the CI reporter, `muster report github` (docs/ci-events.md), for this user, with no
# sudo: a systemd user unit on Linux, a LaunchAgent on macOS (docs/operations.md, "The CI
# reporter"). Opt-in, run as yourself from a checkout on the machine that runs musterd, through
# deploy/install-pc.sh --reporter or deploy/install-local-mac.sh --reporter.
#
#   bash deploy/reporter/install-reporter.sh [--dry-run] [--project KEY] [--new-token]
#   bash deploy/reporter/install-reporter.sh --uninstall [--dry-run]
#
# Each step is skipped when it is already done, so it can be run again:
#   1. checks that this machine's muster reaches the server and knows `report github`, and that
#      the job will find `gh`;
#   2. asks for the GitHub token, without showing it (docs/ci-events.md, "Its GitHub token"), if
#      ~/.config/muster/github.token is missing or --new-token is given. It is never an argument;
#   3. tries the token: one `muster report github --once --dry-run`, which writes nothing, one
#      read of each kind, and an event stream for a few seconds. A new token is kept only if
#      GitHub takes it. Without streams the reporter still works, by reading every 2 minutes;
#   4. installs the job for the project KEY, and starts it. Without --project that is the installed
#      job's project, or `muster` at the first install.
#
# The job is muster-report-github.service (Linux) or dev.muster.report-github (macOS, where
# MUSTER_LABEL_PREFIX changes `dev.muster`, for a second instance in a scratch HOME). --uninstall
# stops and removes it with the token file and its state. The token itself is revoked on GitHub.
set -euo pipefail

usage() {
  echo "usage: bash $0 [--dry-run] [--project KEY] [--new-token]" >&2
  echo "       bash $0 --uninstall [--dry-run]" >&2
  exit 2
}
DRY_RUN=0 UNINSTALL=0 NEW_TOKEN=0 PROJECT=""
while (($#)); do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --uninstall) UNINSTALL=1 ;;
    --new-token) NEW_TOKEN=1 ;;
    --project)
      (($# >= 2)) && [[ -n "$2" ]] || usage
      PROJECT="$2"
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
  printf 'install-reporter: %s\n' "$*" >&2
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
# HOME and the project go into the plist (sed, XML) or the unit (sed).
[[ "$HOME" == /* ]] || die "HOME must be an absolute path"
if [[ "$HOME" =~ [\'\"\\\$\`\|\&\<\>\%] || "$HOME" == *$'\n'* ]]; then
  die "HOME ($HOME) holds a character this install can't write into its files: one of ' \" \\ \$ \` | & < > %"
fi

OS="$(uname -s)"
CONF="$HOME/.config/muster"
TOKEN="$CONF/github.token"
STATE="$HOME/.local/state/muster/report-github"
MUSTER="$HOME/.local/bin/muster"
case "$OS" in
  Darwin)
    LABEL="${MUSTER_LABEL_PREFIX:-dev.muster}.report-github"
    DOMAIN="gui/$(id -u)"
    AGENTS="$HOME/Library/LaunchAgents"
    PLIST="$AGENTS/$LABEL.plist"
    LOG="$HOME/Library/Logs/muster-report-github.log"
    # The PATH in the plist.
    JOB_PATH="$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
    ;;
  Linux)
    UNIT="muster-report-github.service"
    UNITS="$HOME/.config/systemd/user"
    LOG="journalctl --user -u $UNIT"
    # The PATH in the unit.
    JOB_PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin"
    ;;
  *) die "the reporter's job runs on macOS or Linux, not $OS" ;;
esac

# Runs a command with the job's environment and none of this shell's.
as_job() { env -i HOME="$HOME" PATH="$JOB_PATH" "$@"; }
# `gh` with the token in the file $1, as the reporter runs it: in its environment, never in an
# argument.
gh_with() {
  local file="$1"
  shift
  # In a subshell, so that only this `gh` has it. `env -i` would need it as an argument.
  (
    unset GITHUB_TOKEN GH_HOST GH_REPO GH_DEBUG GH_ENTERPRISE_TOKEN GH_FORCE_TTY
    GH_TOKEN="$(<"$file")"
    export GH_TOKEN GH_CONFIG_DIR="$STATE/gh" GH_PROMPT_DISABLED=1 GH_NO_UPDATE_NOTIFIER=1
    PATH="$JOB_PATH" exec gh "$@"
  )
}

# Unloads the LaunchAgent and waits for it to be gone: bootout returns while the job may still be
# stopping.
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
  say "Removing the CI reporter"
  if [[ "$OS" == Darwin ]]; then
    unload
    if [[ -e "$PLIST" ]]; then change rm -f "$PLIST"; fi
    if [[ -e "$LOG" ]]; then change rm -f "$LOG"; fi
  elif [[ -e "$UNITS/$UNIT" ]]; then
    change systemctl --user disable --now "$UNIT"
    change rm -f "$UNITS/$UNIT"
    change systemctl --user daemon-reload
  fi
  if [[ -e "$TOKEN" ]]; then change rm -f "$TOKEN"; fi
  if [[ -d "$STATE" ]]; then change rm -rf "$STATE"; fi
  say "Done. Left to you:"
  note "- revoke the token on GitHub: Settings > Developer settings > Fine-grained tokens"
  note "- take the reporter out of [health] reporters in $CONF/musterd.toml and restart musterd,"
  note "  or muster doctor goes on asking for it"
  exit 0
fi

# The project of the job in $1, which `sed -n` finds with $2. An installed job is never moved to
# another project unless --project says so.
installed_project() {
  [[ -f "$1" ]] || return 0
  PROJECT="$(sed -n "$2" "$1")"
  [[ -n "$PROJECT" ]] || die "can't tell which project $1 is for: name it with --project"
}
if [[ -z "$PROJECT" ]]; then
  if [[ "$OS" == Darwin ]]; then
    installed_project "$PLIST" '/<string>--project</{n;s|.*<string>\(.*\)</string>.*|\1|p;}'
  else
    installed_project "$UNITS/$UNIT" 's/^ExecStart=.* --project \([^ ]*\) .*/\1/p'
  fi
  PROJECT="${PROJECT:-muster}"
fi
[[ "$PROJECT" =~ ^[a-z][a-z0-9-]*$ ]] || die "--project takes a project's key, such as muster"

say "1. muster and gh"
[[ -x "$MUSTER" ]] || die "no $MUSTER: install the muster CLI on this machine first"
as_job "$MUSTER" status >/dev/null ||
  die "muster status failed (above): the reporter needs what the CLI needs, $CONF/config.toml and the token"
as_job "$MUSTER" report github --help >/dev/null 2>&1 ||
  die "$MUSTER is too old for the reporter: deploy this version first"
note "muster reaches the server"
GH="$(PATH="$JOB_PATH" command -v gh)" ||
  die "no gh in $JOB_PATH, which is the job's PATH: install GitHub's CLI (https://cli.github.com)"
gh_version="$(as_job "$GH" --version | sed -n 's/^gh version \([0-9][0-9.]*\).*/\1/p' | head -n 1)"
IFS=. read -r major minor _ <<<"$gh_version"
streams=1
if ((${major:-0} < 2 || (${major:-0} == 2 && ${minor:-0} < 105))); then
  streams=0
  note "$GH is ${gh_version:-of an unknown version}, older than 2.105.0, which has no event streams: results will come up to 2 minutes later"
else
  note "$GH is $gh_version"
fi

say "2. the GitHub token, $TOKEN"
ask=$NEW_TOKEN
if [[ -s "$TOKEN" ]] && ((!NEW_TOKEN)); then
  note "it exists: kept (--new-token replaces it)"
  if ((!DRY_RUN)); then chmod 600 "$TOKEN"; fi
else
  ask=1
  if ((DRY_RUN)); then
    note "[dry run] ask for it, and write it there with mode 600 once GitHub has taken it"
  fi
fi
trying="$TOKEN"
if ((ask && !DRY_RUN)); then
  note "Make it on GitHub: Settings > Developer settings > Fine-grained tokens. Only the project's"
  note "repository, and of its permissions only Pull requests: read and Actions: read."
  if [[ -t 0 ]]; then
    # Before the prompt: `read -s` turns the echo off only after it, and a quick paste would show.
    terminal="$(stty -g)"
    trap 'stty "$terminal"' EXIT
    stty -echo
    printf '   Paste it here (it is not shown): ' >&2
  fi
  IFS= read -rs token || [[ -n "$token" ]] || die "no token given"
  if [[ -t 0 ]]; then
    stty "$terminal"
    trap - EXIT
    echo >&2
  fi
  [[ "$token" =~ ^[A-Za-z0-9_]+$ ]] || die "that isn't a token: nothing was changed"
  [[ "$token" == github_pat_* ]] ||
    die "that isn't a fine-grained token, which starts with github_pat_: any other kind can do far more than read this repository. Nothing was changed"
  trying="$TOKEN.new"
  trap 'rm -f "$trying"' EXIT
  rm -f "$trying"
  (umask 077 && printf '%s\n' "$token" >"$trying")
  unset token
fi

say "3. what GitHub says to it"
if ((DRY_RUN)); then
  note "[dry run] muster --project $PROJECT report github --once --dry-run, a read of each kind, and an event stream for 5 seconds"
else
  found="$(as_job MUSTER_AGENT=ci-reporter "$MUSTER" --json --project "$PROJECT" \
    report github --once --dry-run --token-file "$trying")" ||
    die "the reporter can't work like this (the error is above), so nothing was installed"
  repository="$(sed -n 's/.*"repository": *"\([A-Za-z0-9._-]*\/[A-Za-z0-9._-]*\)".*/\1/p' <<<"$found" | head -n 1)"
  [[ -n "$repository" ]] || die "muster report github named no repository"
  gh_with "$trying" api "repos/$repository/actions/runs?per_page=1" --silent ||
    die "GitHub won't show $repository's workflow runs: the token needs Actions: read"
  pull="$(gh_with "$trying" api "repos/$repository/pulls?state=all&per_page=1" --jq '.[0].number // empty')" ||
    die "GitHub won't show $repository's pull requests: the token needs Pull requests: read"
  note "it can read $repository"
  if ((streams)) && [[ -n "$pull" ]]; then
    # Its own three events, so that this is the subscription the reporter would use. It ends by
    # itself after a day. `gh` exits 8 when the time is over, 0 if an event came.
    events=com.github.pull_request
    events="$events.check_suite.status.changed.v1,$events.head.changed.v1,$events.state.changed.v1"
    code=0
    said="$(gh_with "$trying" event listen --timeout 5s --event "$events" \
      --resource "https://github.com/$repository/pull/$pull" 2>&1 >/dev/null)" || code=$?
    if ((code == 0 || code == 8)); then
      note "GitHub gives it event streams"
    else
      note "GitHub gives it no event streams, so results will come up to 2 minutes later. It said:"
      head -n 3 <<<"$said" | sed 's/^/     | /'
    fi
  fi
  if [[ "$trying" != "$TOKEN" ]]; then
    change mv -f "$trying" "$TOKEN"
  fi
fi

say "4. the job, for the project $PROJECT"
# Writes the template $1, filled in, to $2 unless it already says that; sets `wrote`.
wrote=0
fill() {
  local tmp
  tmp="$(mktemp)"
  sed -e "s|__HOME__|$HOME|g" -e "s|__LABEL__|${LABEL:-}|g" -e "s|__PROJECT__|$PROJECT|g" \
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
# A new token counts too: the job reads it when it starts.
if [[ "$OS" == Darwin ]]; then
  change mkdir -p "$AGENTS" "$HOME/Library/Logs"
  fill deploy/launchd/muster-report-github.plist "$PLIST"
  if ((wrote || ask)); then unload; fi
  if ((!wrote && !ask)) && launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1; then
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
  fill deploy/systemd/muster-report-github.service "$UNITS/$UNIT"
  if ((wrote)); then change systemctl --user daemon-reload; fi
  change systemctl --user enable "$UNIT"
  if ((wrote || ask)); then
    change systemctl --user restart "$UNIT"
  else
    change systemctl --user start "$UNIT"
  fi
fi

machine="$(sed -n 's/^[[:space:]]*machine[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$CONF/config.toml" 2>/dev/null | head -n 1)" || machine=""
say "Done. Its log: $LOG. Left to you, once:"
note "- in $CONF/musterd.toml, so that muster doctor says when the reporter is away:"
note "    [health]"
note "    reporters = [\"${machine:-<machine>}:ci-reporter\"]"
note "  and restart musterd"
note "- the reporter reports only to steps that name \`checks\`: define the procedure with them"
note "  (docs/procedures.md, \"External checks\")"
note "- for the orchestrator to hear of each step: muster watch --project $PROJECT --add --notice step"
