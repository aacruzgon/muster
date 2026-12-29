#!/bin/bash
# Prepares the Mac to be Muster's fallback host (docs/operations.md, "Fallback on the
# Mac"): SurrealDB and musterd as LaunchAgents of the user, installed but not loaded. The
# fallback is started by hand, only while the PC is out of service.
#
#   bash deploy/install-mac.sh [--dry-run]
#   bash deploy/install-mac.sh --watchdog [--dry-run] [--interval SECONDS] [--uninstall]
#
# --watchdog does none of the fallback steps below: it installs only the watchdog, which
# runs `muster doctor` against the server from this Mac and tells you when it fails
# (deploy/watchdog/install-watchdog.sh; docs/operations.md, "The watchdog"). No sudo.
#
# Run it as yourself from a checkout of the repository, after `cargo xtask deploy` has put
# musterd in ~/.local/bin. It asks for sudo once, for /etc/muster/root.pass, the root
# password `musterd admin define-users` reads. --dry-run prints every change and makes none.
#
# Each step is skipped when already done, so it can be run again:
#   1. SurrealDB 4.0.1 at ~/.local/opt/muster/surreal-4.0.1 (the release's tarball, checked
#      against its SHA-256), and the shims launchd-run and muster-surreal-start in
#      ~/.local/libexec/muster;
#   2. ~/.config/muster (mode 700) with musterd.pass, admin.pass and backup.pass, and
#      musterd.toml bound to the Mac's tailnet address, each only if missing. A new
#      musterd.toml needs MUSTER_ALLOWED_PEERS, the tailnet names of the nodes allowed to
#      connect, this one among them: MUSTER_ALLOWED_PEERS="host-a host-b";
#   3. the root password: /etc/muster/root.pass (mode 600, root's, for define-users), and
#      the copy SurrealDB's LaunchAgent reads, ~/.config/muster/surreal-credentials/root.pass
#      (mode 600, in a mode 700 directory: launchd has no LoadCredential=);
#   4. ~/.local/run (mode 700), the XDG_RUNTIME_DIR the plist gives musterd;
#   5. the two plists in ~/Library/LaunchAgents, with __HOME__ replaced, checked with
#      plutil, and not loaded: they carry Disabled, so launchd doesn't load them at login
#      either until `launchctl enable` (printed at the end);
#   6. a check that launchd's PATH for musterd finds `tailscale` (issue #27).
set -euo pipefail

SURREAL_VERSION="4.0.1"
# GitHub's asset digest of surreal-v4.0.1.darwin-arm64.tgz, as
# deploy/macos-nightly/provision-base.sh pins it.
SURREAL_SHA256="82ef9da958ccccbf13a7d8574208dbeec2ebf4f8732a510246c8d73ef6e3947d"
SURREAL_URL="https://github.com/surrealdb/surrealdb/releases/download/v$SURREAL_VERSION/surreal-v$SURREAL_VERSION.darwin-arm64.tgz"
LABELS="com.alancruz.muster-surreal com.alancruz.musterd"

if [[ "${1:-}" == --watchdog ]]; then
  shift
  exec bash "$(dirname "${BASH_SOURCE[0]}")/watchdog/install-watchdog.sh" "$@"
fi

DRY_RUN=0
case "${1:-}" in
  "") ;;
  --dry-run) DRY_RUN=1 ;;
  *)
    echo "usage: bash $0 [--dry-run] | --watchdog [...]" >&2
    exit 2
    ;;
esac

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CONF="$HOME/.config/muster"
CREDS="$CONF/surreal-credentials"
LIBEXEC="$HOME/.local/libexec/muster"
AGENTS="$HOME/Library/LaunchAgents"
SURREAL_BIN="$HOME/.local/opt/muster/surreal-$SURREAL_VERSION"
say() { printf '\n== %s\n' "$*"; }
note() { printf '   %s\n' "$*"; }
die() {
  printf 'install-mac: %s\n' "$*" >&2
  exit 1
}
# "host-a host-b" as TOML's ["host-a", "host-b"]. The names of the nodes allowed to connect are
# the user's own, so they aren't in the repository.
peers_toml() {
  local name names=() list=""
  read -r -a names <<<"${MUSTER_ALLOWED_PEERS:-}"
  ((${#names[@]})) ||
    die "set MUSTER_ALLOWED_PEERS to the tailnet names of the nodes allowed to connect, such as MUSTER_ALLOWED_PEERS=\"host-a host-b\""
  for name in "${names[@]}"; do
    [[ "$name" =~ ^[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?$ ]] || die "MUSTER_ALLOWED_PEERS: \"$name\" isn't a node's name"
    list+="${list:+, }\"$name\""
  done
  printf '[%s]' "$list"
}
change() {
  if ((DRY_RUN)); then
    printf '   [dry run] %s\n' "$*"
  else
    printf '   + %s\n' "$*"
    "$@"
  fi
}
new_password() { od -An -tx1 -N24 /dev/urandom | tr -d ' \n'; }
# Writes a random password to $1, mode 600, unless it exists.
password_file() {
  if [[ -e "$1" ]]; then
    note "$1 exists: kept"
    change chmod 600 "$1"
  elif ((DRY_RUN)); then
    printf '   [dry run] write a random password to %s (mode 600)\n' "$1"
  else
    (umask 077 && new_password >"$1")
    printf '   + wrote %s (mode 600)\n' "$1"
  fi
}

[[ "$(uname -s)" == Darwin ]] || die "this is the Mac's install; the PC's is install-pc.sh"
[[ "$(id -u)" != 0 ]] || die "run it as yourself, not with sudo: it asks for sudo where it needs it"
[[ -f "$REPO/deploy/launchd/com.alancruz.musterd.plist" ]] || die "run it from a checkout of the repository"
# Checked here, before anything is changed: step 2 writes a new musterd.toml with it.
[[ -e "$CONF/musterd.toml" ]] || allowed_peers="$(peers_toml)"
((DRY_RUN)) && echo "Dry run: nothing is changed."

say "1. SurrealDB $SURREAL_VERSION and the shims"
if [[ -x "$SURREAL_BIN" ]] && grep -q "^$SURREAL_VERSION " <<<"$("$SURREAL_BIN" version 2>/dev/null)"; then
  note "$SURREAL_BIN is $SURREAL_VERSION"
elif ((DRY_RUN)); then
  printf '   [dry run] download %s, check its SHA-256 %s and install its surreal as %s\n' \
    "$SURREAL_URL" "$SURREAL_SHA256" "$SURREAL_BIN"
else
  work="$(mktemp -d)"
  curl -fsSL --retry 5 -o "$work/surreal.tgz" "$SURREAL_URL"
  echo "$SURREAL_SHA256  $work/surreal.tgz" | shasum -a 256 -c -
  tar -xzf "$work/surreal.tgz" -C "$work" surreal
  change mkdir -p "$(dirname "$SURREAL_BIN")"
  change install -m 755 "$work/surreal" "$SURREAL_BIN"
  rm -rf "$work"
fi
change mkdir -p "$LIBEXEC"
change install -m 755 "$REPO/deploy/launchd/launchd-run" "$LIBEXEC/launchd-run"
change install -m 755 "$REPO/deploy/systemd/muster-surreal-start" "$LIBEXEC/muster-surreal-start"

say "2. ~/.config/muster: the database users' passwords and musterd.toml"
change mkdir -p "$CONF"
change chmod 700 "$CONF"
for name in musterd admin backup; do password_file "$CONF/$name.pass"; done
if [[ -e "$CONF/musterd.toml" ]]; then
  note "$CONF/musterd.toml exists: kept"
else
  ip="$(PATH="$HOME/.local/bin:/usr/local/bin:$PATH" tailscale ip -4 2>/dev/null | head -n 1 || true)"
  [[ -n "$ip" ]] || die "tailscale ip -4 gave no address: is Tailscale up?"
  if ((DRY_RUN)); then
    printf '   [dry run] write %s:\n' "$CONF/musterd.toml"
  fi
  toml="# musterd's configuration on the fallback host (docs/operations.md); written by install-mac.sh.
bind = \"$ip:7070\"
allowed_peers = $allowed_peers
database_url = \"ws://127.0.0.1:8000\"
database_user = \"musterd\""
  if ((DRY_RUN)); then
    printf '%s\n' "$toml" | sed 's/^/     | /'
  else
    (umask 077 && printf '%s\n' "$toml" >"$CONF/musterd.toml")
    note "+ wrote $CONF/musterd.toml"
  fi
fi

say "3. the root password"
change mkdir -p "$CREDS"
change chmod 700 "$CREDS"
if [[ -e "$CREDS/root.pass" ]]; then
  note "$CREDS/root.pass exists: kept"
else
  password_file "$CREDS/root.pass"
fi
# define-users reads root's copy; it must hold the same password as SurrealDB's.
if ((DRY_RUN)); then
  printf '   [dry run] sudo: install -d -m 700 /etc/muster, and copy %s to /etc/muster/root.pass (mode 600, root) unless it matches\n' "$CREDS/root.pass"
elif sudo test -e /etc/muster/root.pass && sudo cmp -s "$CREDS/root.pass" /etc/muster/root.pass; then
  note "/etc/muster/root.pass matches"
else
  sudo test ! -e /etc/muster/root.pass ||
    die "/etc/muster/root.pass holds another password than $CREDS/root.pass: make them the same, or remove one"
  sudo install -d -o root -g wheel -m 700 /etc/muster
  sudo install -o root -g wheel -m 600 "$CREDS/root.pass" /etc/muster/root.pass
  note "+ wrote /etc/muster/root.pass (mode 600, root)"
fi

say "4. ~/.local/run, musterd's XDG_RUNTIME_DIR"
change mkdir -p "$HOME/.local/run"
change chmod 700 "$HOME/.local/run"
change mkdir -p "$HOME/.local/share/muster" "$HOME/Library/Logs"

say "5. the LaunchAgents, installed but not loaded"
change mkdir -p "$AGENTS"
for label in $LABELS; do
  from="$REPO/deploy/launchd/$label.plist"
  to="$AGENTS/$label.plist"
  tmp="$(mktemp)"
  sed "s|__HOME__|$HOME|g" "$from" >"$tmp"
  plutil -lint "$tmp" >/dev/null || die "$from isn't a valid plist"
  if [[ -f "$to" ]] && cmp -s "$tmp" "$to"; then
    note "$to is up to date"
  else
    change install -m 644 "$tmp" "$to"
  fi
  rm -f "$tmp"
done

say "6. the plist's PATH finds tailscale (issue #27)"
plist_path="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
if found="$(env -i PATH="$plist_path" /bin/sh -c 'command -v tailscale')"; then
  note "launchd's musterd finds tailscale at $found"
else
  die "no tailscale on $plist_path: choose \"Install CLI\" in the Tailscale app's settings"
fi
[[ -x "$HOME/.local/bin/musterd" ]] || note "WARNING: no ~/.local/bin/musterd yet: cargo xtask deploy installs it"

say "Done. The fallback is installed, not running. To run it while the PC is out of service:"
note "launchctl enable gui/$(id -u)/com.alancruz.muster-surreal"
note "launchctl bootstrap gui/$(id -u) $AGENTS/com.alancruz.muster-surreal.plist"
note "sudo $HOME/.local/bin/musterd --config $CONF/musterd.toml admin define-users"
note "restore the last export (docs/backup-and-recovery.md), then:"
note "XDG_RUNTIME_DIR=$HOME/.local/run $HOME/.local/bin/musterd --config $CONF/musterd.toml admin migrate"
note "launchctl enable gui/$(id -u)/com.alancruz.musterd"
note "launchctl bootstrap gui/$(id -u) $AGENTS/com.alancruz.musterd.plist"
note "and point each client's config.toml server at the Mac's address."
note "When the PC is back: launchctl bootout gui/$(id -u)/<label>, then launchctl disable gui/$(id -u)/<label>,"
note "for com.alancruz.musterd and com.alancruz.muster-surreal (the plists' Disabled keeps them from loading at login)."
