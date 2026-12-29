#!/usr/bin/env bash
# Installs Muster's server on the Debian PC: every privileged step of docs/operations.md,
# "Install and update", in order, and the checks roadmap task O1 runs under the units.
#
#   sudo bash deploy/install-pc.sh [--dry-run] [--user NAME] [--skip-runners]
#   bash deploy/install-pc.sh --watchdog [--dry-run] [--interval SECONDS] [--uninstall]
#
# --watchdog does none of the server's steps below and runs without sudo: it installs only
# the watchdog, for a Linux machine that watches a Muster server elsewhere with
# `muster doctor` (deploy/watchdog/install-watchdog.sh; docs/operations.md, "The watchdog").
#
# Run it from a checkout of the repository on the PC: it installs the files under deploy/
# that sit beside it. --dry-run prints every change and makes none; it runs without sudo
# too, and then says which checks it couldn't make.
#
# What it does, each step skipped when already done, so it can be run again:
#   1. the system user `muster`, /opt/muster, /var/lib/muster and /etc/muster;
#   2. the root password, /etc/muster/root.pass (mode 600, root's), before SurrealDB first
#      starts, since it creates the root user from it;
#   3. the user's ~/.config/muster (mode 700): musterd.pass, admin.pass and backup.pass
#      (mode 600) and musterd.toml, each only if missing. A new musterd.toml needs
#      MUSTER_ALLOWED_PEERS, the tailnet names of the nodes allowed to connect
#      (Node.ComputedName, as WhoIs answers it), this one among them:
#      sudo MUSTER_ALLOWED_PEERS="host-a host-b" bash deploy/install-pc.sh;
#   4. SurrealDB 4.0.1 at /opt/muster/surreal-4.0.1 (the release's tarball, checked against
#      its SHA-256), the wrapper /opt/muster/muster-surreal-start, and
#      muster-surreal.service, enabled with systemd-time-wait-sync.service, and started;
#   5. age 1.4.0 at /opt/muster/age-1.4.0/age (the release's tarball, checked against its
#      SHA-256), which the link /opt/muster/age points at: the backup job's `age`, since
#      Debian's package is too old for its post-quantum key; and /opt/muster/p7-gate, all
#      that the SSH key of the Mac's P7 copy job can run (docs/runbook.md adds the key);
#   6. lingering for the user (loginctl enable-linger), and ~/.claude/rex-agent;
#   7. `musterd admin define-users`, as root, then `musterd admin migrate`, as the user,
#      unless musterd is running;
#   8. musterd.service in ~/.config/systemd/user, enabled and started, or restarted if it
#      was running, since define-users signed it out (issue #131);
#   9. the checks under the unit: musterd reaches Tailscale's LocalAPI socket for WhoIs
#      (/healthz from the PC's own tailnet address answers 200, not 503), and
#      `musterd admin token rotate` writes ~/.local/state/musterd/machine-tokens.toml
#      (mode 600): the PC's token, into ~/.config/muster/token, and the Mac's, into
#      ~/.config/muster/mac.token for you to move to the Mac, each only if missing.
#      Write the PC's client config pointing to the listener if it is missing;
#  10. deploy/ci-runner/setup-runner.sh again for each of the retired CI runners 1 to 4 that is
#      still set up, now that /var/lib/muster and /etc/muster exist, so CI's jobs can't see them
#      (issue #9).
#
# What it leaves to you is printed at the end: the Mac's token, and the Tailscale admin
# console's key expiry for both nodes.
set -euo pipefail

SURREAL_VERSION="4.0.1"
# GitHub's asset digest of surreal-v4.0.1.linux-amd64.tgz, as .github/scripts/install-tools.sh pins it.
SURREAL_SHA256="9d9d26313bf3f1aeffd066def9493932c79053fc9bca8f1b39f83d511f65577d"
SURREAL_URL="https://github.com/surrealdb/surrealdb/releases/download/v$SURREAL_VERSION/surreal-v$SURREAL_VERSION.linux-amd64.tgz"
# The age that encrypts the backups. Their post-quantum key (age1pq1...) needs 1.3.0 or later,
# and Debian 13's package is 1.2.1. To change it: docs/operations.md, "Bumping age".
AGE_VERSION="1.4.0"
# GitHub's asset digest of age-v1.4.0-linux-amd64.tar.gz.
AGE_SHA256="63d2f666efd5456eff86c956449ecb322f2b6eb6c5a5af4714ebb318650867cd"
AGE_URL="https://github.com/FiloSottile/age/releases/download/v$AGE_VERSION/age-v$AGE_VERSION-linux-amd64.tar.gz"
SURREAL_PORT=8000
MUSTERD_PORT=7070

if [[ "${1:-}" == --watchdog ]]; then
  shift
  exec bash "$(dirname "${BASH_SOURCE[0]}")/watchdog/install-watchdog.sh" "$@"
fi

usage() {
  echo "usage: sudo bash $0 [--dry-run] [--user NAME] [--skip-runners]" >&2
  echo "       bash $0 --watchdog [--dry-run] [--interval SECONDS] [--uninstall]" >&2
  exit 2
}
DRY_RUN=0
TARGET_USER="${SUDO_USER:-}"
SKIP_RUNNERS=0
while (($#)); do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --user)
      (($# >= 2)) || usage
      TARGET_USER="$2"
      shift
      ;;
    --skip-runners) SKIP_RUNNERS=1 ;;
    *) usage ;;
  esac
  shift
done

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
say() { printf '\n== %s\n' "$*"; }
note() { printf '   %s\n' "$*"; }
die() {
  printf 'install-pc: %s\n' "$*" >&2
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
# Runs a command that changes something, or prints it in a dry run.
change() {
  if ((DRY_RUN)); then
    printf '   [dry run] %s\n' "$*"
  else
    printf '   + %s\n' "$*"
    "$@"
  fi
}

IS_ROOT=0
[[ "$(id -u)" == 0 ]] && IS_ROOT=1
if ((!IS_ROOT && !DRY_RUN)); then die "run it with sudo (or with --dry-run to see what it would do)"; fi
[[ -n "$TARGET_USER" ]] || TARGET_USER="$(id -un)"
[[ "$TARGET_USER" != root ]] || die "name the user musterd runs as with --user (sudo sets it from SUDO_USER)"
id "$TARGET_USER" >/dev/null 2>&1 || die "no user $TARGET_USER"
UHOME="$(getent passwd "$TARGET_USER" | cut -d: -f6)"
UID_N="$(id -u "$TARGET_USER")"
GID_N="$(id -g "$TARGET_USER")"
RUNTIME="/run/user/$UID_N"
CONF="$UHOME/.config/muster"
MUSTERD="$UHOME/.local/bin/musterd"
STATE="$UHOME/.local/state/musterd"
TOKENS="$STATE/machine-tokens.toml"

# Runs a command as the user, with the user's home and runtime directory.
as_user() {
  runuser -u "$TARGET_USER" -- env HOME="$UHOME" XDG_RUNTIME_DIR="$RUNTIME" \
    PATH="$UHOME/.local/bin:$UHOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin" "$@"
}
# systemctl --user for the user's manager.
user_systemctl() { systemctl --user --machine="$TARGET_USER@" "$@"; }

# A random single-line password with no control characters (docs/security.md, "Password
# file format").
new_password() { od -An -tx1 -N24 /dev/urandom | tr -d ' \n'; }

# Writes a password file at $1 with owner $2 and group $3, mode 600, unless it exists.
password_file() {
  local path="$1" owner="$2" group="$3"
  if [[ -e "$path" ]]; then
    note "$path exists: kept"
    if ((IS_ROOT)); then
      change chown "$owner:$group" "$path"
      change chmod 600 "$path"
    fi
    return
  fi
  if ((DRY_RUN)); then
    printf '   [dry run] write a random password to %s (mode 600, %s)\n' "$path" "$owner"
    return
  fi
  local tmp
  tmp="$(mktemp)"
  new_password >"$tmp"
  install -o "$owner" -g "$group" -m 600 "$tmp" "$path"
  rm -f "$tmp"
  printf '   + wrote %s (mode 600, %s)\n' "$path" "$owner"
}

# Installs $1 as $2 with mode $3, owner $4, group $5; says whether it changed, through the
# variable named $6.
install_file() {
  local from="$1" to="$2" mode="$3" owner="$4" group="$5" changed_var="$6"
  if [[ -f "$to" ]] && cmp -s "$from" "$to"; then
    note "$to is up to date"
    printf -v "$changed_var" 0
  else
    change install -o "$owner" -g "$group" -m "$mode" "$from" "$to"
    printf -v "$changed_var" 1
  fi
}

[[ -f "$REPO/deploy/systemd/muster-surreal.service" ]] || die "run it from a checkout of the repository"
command -v tailscale >/dev/null || die "tailscale isn't installed"
TAILNET_IP="$(tailscale ip -4 2>/dev/null | head -n 1)"
[[ -n "$TAILNET_IP" ]] || die "tailscale ip -4 gave no address: is Tailscale up?"
MUSTERD_ADDR="$TAILNET_IP:$MUSTERD_PORT"
# Checked here, before anything is changed: step 3 writes a new musterd.toml with it.
[[ -e "$CONF/musterd.toml" ]] || allowed_peers="$(peers_toml)"
echo "Installing Muster's server for $TARGET_USER (home $UHOME, uid $UID_N) on $TAILNET_IP"
if ((DRY_RUN)); then
  echo "Dry run: nothing is changed."
  ((IS_ROOT)) || echo "Not root: what only root can read (/etc/muster, the user manager) shows as missing or stopped."
fi

say "0. musterd and muster in ~/.local/bin"
if [[ -x "$MUSTERD" && -x "$UHOME/.local/bin/muster" ]]; then
  note "$MUSTERD exists: kept (cargo xtask deploy replaces it)"
else
  note "building them from $REPO as $TARGET_USER (cargo build --release --locked)"
  change as_user env -C "$REPO" CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}" \
    cargo build --release --locked -p muster -p musterd
  change as_user mkdir -p "$UHOME/.local/bin"
  change as_user install -m 755 "$REPO/target/release/musterd" "$REPO/target/release/muster" "$UHOME/.local/bin/"
fi

say "1. the system user muster, /opt/muster, /var/lib/muster and /etc/muster"
if getent passwd muster >/dev/null; then
  note "user muster exists"
else
  change useradd --system --user-group --home-dir /var/lib/muster --no-create-home \
    --shell /usr/sbin/nologin --comment "Muster's SurrealDB" muster
fi
change install -d -o root -g root -m 755 /opt/muster
# StateDirectory=muster/surreal creates /var/lib/muster/surreal, owned by muster, mode 700.
change install -d -o root -g root -m 755 /var/lib/muster
change install -d -o root -g root -m 700 /etc/muster

say "2. the root password, /etc/muster/root.pass"
password_file /etc/muster/root.pass root root

say "3. ~/.config/muster: the database users' passwords and musterd.toml"
change as_user mkdir -p "$UHOME/.config"
change install -d -o "$UID_N" -g "$GID_N" -m 700 "$CONF"
for name in musterd admin backup; do
  password_file "$CONF/$name.pass" "$UID_N" "$GID_N"
done
if [[ -e "$CONF/musterd.toml" ]]; then
  note "$CONF/musterd.toml exists: kept"
else
  tmp="$(mktemp)"
  cat >"$tmp" <<EOF
# musterd's configuration (docs/operations.md, "Configuration"); written by install-pc.sh.
bind = "$MUSTERD_ADDR"
allowed_peers = $allowed_peers
database_url = "ws://127.0.0.1:$SURREAL_PORT"
database_user = "musterd"
EOF
  change install -o "$UID_N" -g "$GID_N" -m 600 "$tmp" "$CONF/musterd.toml"
  ((DRY_RUN)) && sed 's/^/     | /' "$tmp"
  rm -f "$tmp"
fi
# musterd listens on musterd.toml's bind, so step 9's checks and the client config use it
# too, as cargo xtask deploy does: a file kept from an earlier run may name another address.
if [[ -r "$CONF/musterd.toml" ]]; then
  bind="$(sed -n 's/^[[:space:]]*bind[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$CONF/musterd.toml" | head -n 1)"
  [[ "$bind" =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}:[0-9]{1,5}$ ]] ||
    die "$CONF/musterd.toml has no bind = \"<IPv4 address>:<port>\" line (found \"$bind\")"
  [[ "$bind" != 0.0.0.0:* ]] || die "$CONF/musterd.toml binds $bind: musterd listens only on the tailnet address"
  if [[ "$bind" != "$MUSTERD_ADDR" ]]; then
    note "musterd.toml binds $bind, not $MUSTERD_ADDR (tailscale ip -4): the checks and the client config use $bind"
  fi
  MUSTERD_ADDR="$bind"
elif [[ -e "$CONF/musterd.toml" ]]; then
  note "can't read $CONF/musterd.toml: assuming it binds $MUSTERD_ADDR"
fi

say "4. SurrealDB $SURREAL_VERSION, its wrapper and muster-surreal.service"
SURREAL_BIN="/opt/muster/surreal-$SURREAL_VERSION"
if [[ -x "$SURREAL_BIN" ]] && grep -q "^$SURREAL_VERSION " <<<"$("$SURREAL_BIN" version 2>/dev/null)"; then
  note "$SURREAL_BIN is $SURREAL_VERSION"
elif ((DRY_RUN)); then
  printf '   [dry run] download %s, check its SHA-256 %s and install its surreal as %s\n' \
    "$SURREAL_URL" "$SURREAL_SHA256" "$SURREAL_BIN"
else
  work="$(mktemp -d)"
  curl -fsSL --retry 5 -o "$work/surreal.tgz" "$SURREAL_URL"
  echo "$SURREAL_SHA256  $work/surreal.tgz" | sha256sum --check --strict
  tar -xzf "$work/surreal.tgz" -C "$work" --no-same-owner surreal
  change install -o root -g root -m 755 "$work/surreal" "$SURREAL_BIN"
  rm -rf "$work"
fi
wrapper_changed=0 unit_changed=0 musterd_unit_changed=0
install_file "$REPO/deploy/systemd/muster-surreal-start" /opt/muster/muster-surreal-start 755 root root wrapper_changed
install_file "$REPO/deploy/systemd/muster-surreal.service" /etc/systemd/system/muster-surreal.service 644 root root unit_changed
((unit_changed)) && change systemctl daemon-reload
# The target alone doesn't wait for a sync; this unit does (docs/operations.md).
change systemctl enable systemd-time-wait-sync.service
if systemctl is-active --quiet muster-surreal.service; then
  if ((wrapper_changed || unit_changed)); then
    note "muster-surreal runs an older unit or wrapper: restarting it (musterd reconnects by itself)"
    change systemctl restart muster-surreal.service
  else
    note "muster-surreal is running"
  fi
fi
change systemctl enable --now muster-surreal.service
if ((!DRY_RUN)); then
  for _ in $(seq 60); do
    curl -fsS -o /dev/null -m 2 "http://127.0.0.1:$SURREAL_PORT/health" && break
    sleep 1
  done
  curl -fsS -o /dev/null -m 2 "http://127.0.0.1:$SURREAL_PORT/health" ||
    die "SurrealDB doesn't answer on 127.0.0.1:$SURREAL_PORT: see journalctl -u muster-surreal"
  note "SurrealDB answers on 127.0.0.1:$SURREAL_PORT"
fi

say "5. age $AGE_VERSION, for the backups' post-quantum key, and the P7 copy job's p7-gate"
AGE_BIN="/opt/muster/age-$AGE_VERSION/age"
if [[ -x "$AGE_BIN" && "$("$AGE_BIN" --version 2>/dev/null)" == "v$AGE_VERSION" ]]; then
  note "$AGE_BIN is $AGE_VERSION"
elif ((DRY_RUN)); then
  printf '   [dry run] download %s, check its SHA-256 %s and install its age as %s\n' \
    "$AGE_URL" "$AGE_SHA256" "$AGE_BIN"
else
  work="$(mktemp -d)"
  curl -fsSL --retry 5 -o "$work/age.tar.gz" "$AGE_URL"
  echo "$AGE_SHA256  $work/age.tar.gz" | sha256sum --check --strict
  tar -xzf "$work/age.tar.gz" -C "$work" --no-same-owner age/age
  change install -d -o root -g root -m 755 "${AGE_BIN%/age}"
  change install -o root -g root -m 755 "$work/age/age" "$AGE_BIN"
  rm -rf "$work"
fi
# muster-backup.service's PATH has /opt/muster before /usr/bin, so this link is the `age` the
# backup job runs, with or without Debian's package, and a new version needs no new unit.
if [[ "$(readlink /opt/muster/age)" == "age-$AGE_VERSION/age" ]]; then
  note "/opt/muster/age points at it"
else
  change ln -sfn "age-$AGE_VERSION/age" /opt/muster/age
fi
# The forced command of the P7 copy job's SSH key: root's, so changing what it allows takes
# sudo. (The key's line in ~/.ssh/authorized_keys is still the user's to change.)
install_file "$REPO/deploy/backup/p7-gate" /opt/muster/p7-gate 755 root root gate_changed

say "6. lingering for $TARGET_USER, and ~/.claude/rex-agent"
if [[ "$(loginctl show-user "$TARGET_USER" -p Linger --value 2>/dev/null)" == yes ]]; then
  note "lingering is on"
else
  change loginctl enable-linger "$TARGET_USER"
fi
# musterd.service's ReadWritePaths=-%h/.claude/rex-agent must find it at the first start.
change as_user mkdir -p "$UHOME/.claude/rex-agent"

say "7. define-users (as root) and migrate (as $TARGET_USER)"
change "$MUSTERD" --config "$CONF/musterd.toml" admin define-users
musterd_active=0
if ((IS_ROOT)) && user_systemctl is-active --quiet musterd.service 2>/dev/null; then musterd_active=1; fi
if ((musterd_active)); then
  note "musterd is running: migrate is cargo xtask deploy's, which stops it first"
else
  change as_user "$MUSTERD" --config "$CONF/musterd.toml" admin migrate
fi

say "8. musterd.service"
change as_user mkdir -p "$UHOME/.config/systemd/user"
install_file "$REPO/deploy/systemd/musterd.service" "$UHOME/.config/systemd/user/musterd.service" 644 "$UID_N" "$GID_N" musterd_unit_changed
((musterd_unit_changed)) && change user_systemctl daemon-reload
change user_systemctl enable musterd.service
# define-users gave every user a new token-signing key, which signs out a running musterd
# (it signs in again on its next call), and may have set a password it doesn't have yet:
# restart it on the password files as they are now (issue #131).
if ((musterd_active)); then
  change user_systemctl restart musterd.service
else
  change user_systemctl start musterd.service
fi

say "9. the checks under musterd.service: WhoIs over the LocalAPI socket, and token rotate"
if ((DRY_RUN)); then
  note "[dry run] would wait for http://$MUSTERD_ADDR/readyz and check /healthz answers 200"
  note "[dry run] would run 'musterd admin token rotate pc' if $CONF/token is missing, and 'mac' if $TOKENS has no mac"
else
  ready=""
  for _ in $(seq 60); do
    ready="$(curl -s -o /dev/null -w '%{http_code}' -m 3 "http://$MUSTERD_ADDR/readyz" || true)"
    [[ "$ready" == 200 ]] && break
    state="$(user_systemctl show -p ActiveState --value musterd.service)"
    if [[ "$state" == failed ]]; then
      journalctl _UID="$UID_N" --user-unit=musterd.service -n 30 --no-pager || true
      die "musterd.service failed (status $(user_systemctl show -p ExecMainStatus --value musterd.service))"
    fi
    sleep 1
  done
  health="$(curl -s -m 3 "http://$MUSTERD_ADDR/healthz" || true)"
  # /healthz answers 200 only once WhoIs said who the PC is; 503 is "can't ask Tailscale".
  [[ "$health" == ok ]] || die "WhoIs check failed: /healthz from $TAILNET_IP answered: $health"
  note "WhoIs: musterd.service reached /var/run/tailscale/tailscaled.sock (/healthz answered ok)"
  [[ "$ready" == 200 ]] || die "musterd isn't ready: /readyz answered HTTP $ready"
  note "/readyz answered 200"

  if [[ -s "$CONF/token" ]]; then
    note "$CONF/token exists: the PC's token is kept"
  else
    tmp="$(mktemp)"
    as_user "$MUSTERD" admin token rotate pc >"$tmp"
    install -o "$UID_N" -g "$GID_N" -m 600 "$tmp" "$CONF/token"
    rm -f "$tmp"
    note "+ musterd admin token rotate pc: the PC's token is in $CONF/token"
  fi
  if grep -q '^mac[[:space:]]*=' "$TOKENS" 2>/dev/null; then
    note "the Mac has a token: kept"
  else
    tmp="$(mktemp)"
    as_user "$MUSTERD" admin token rotate mac >"$tmp"
    install -o "$UID_N" -g "$GID_N" -m 600 "$tmp" "$CONF/mac.token"
    rm -f "$tmp"
    note "+ musterd admin token rotate mac: the Mac's token is in $CONF/mac.token"
  fi
  mode="$(stat -c '%a %U' "$TOKENS")"
  [[ "$mode" == "600 $TARGET_USER" ]] || die "$TOKENS is $mode, not 600 $TARGET_USER"
  grep -q '^pc[[:space:]]*=' "$TOKENS" || die "$TOKENS has no pc"
  note "token rotate wrote $TOKENS (mode 600, $TARGET_USER)"
fi
if [[ -e "$CONF/config.toml" ]]; then
  note "$CONF/config.toml exists: kept"
  if [[ -r "$CONF/config.toml" ]] &&
    ! grep -qE "^[[:space:]]*server[[:space:]]*=[[:space:]]*\"http://${MUSTERD_ADDR//./\\.}/?\"" "$CONF/config.toml"; then
    note "warning: its server isn't \"http://$MUSTERD_ADDR\", where musterd listens, so muster on the PC may not reach it"
  fi
else
  tmp="$(mktemp)"
  printf 'server = "http://%s"\nmachine = "pc"\n' "$MUSTERD_ADDR" >"$tmp"
  change install -o "$UID_N" -g "$GID_N" -m 600 "$tmp" "$CONF/config.toml"
  ((DRY_RUN)) && sed 's/^/     | /' "$tmp"
  rm -f "$tmp"
fi

say "10. the CI runners again, so their jobs can't see /var/lib/muster and /etc/muster (issue #9)"
if ((SKIP_RUNNERS)); then
  note "skipped (--skip-runners)"
else
  for instance in 1 2 3 4; do
    # The runners are retired (deploy/ci-runner/README.md): only one still set up is set up again,
    # and none is registered.
    if ((instance == 1)); then suffix=""; else suffix="-$instance"; fi
    if [ ! -e "/etc/systemd/system/actions.runner.aacruzgon-muster.debian-muster-ci$suffix.service" ]; then
      note "instance $instance isn't set up: skipped"
      continue
    fi
    change bash "$REPO/deploy/ci-runner/setup-runner.sh" --instance "$instance"
  done
fi

say "Done. Left to you:"
if [[ -e "$CONF/mac.token" ]] || ((DRY_RUN)); then
  note "- move the Mac's token: on the Mac,"
  note "    mkdir -p -m 700 ~/.config/muster && scp $TARGET_USER@$(hostname -s):.config/muster/mac.token ~/.config/muster/token && chmod 600 ~/.config/muster/token"
  note "  then delete it here: rm $CONF/mac.token"
fi
note "- in the Tailscale admin console, disable key expiry for each node in allowed_peers"
note "  (docs/operations.md, \"Install and update\")"
note "- later builds: cargo xtask deploy, from the Mac"
