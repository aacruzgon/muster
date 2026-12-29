#!/usr/bin/env bash
# RETIRED: Muster's CI runs on GitHub-hosted runners (README.md). It refuses a public repository.
#
# Sets up the four self-hosted runners that ran Muster's CI
# (.github/workflows/ci.yml) for aacruzgon/muster on the Debian PC, the machine
# that also runs musterd and SurrealDB; see docs/development/pull-requests.md.
#
#   sudo bash setup-runner.sh [--instance 1|2|3|4] [TOKEN_FILE]
#   bash setup-runner.sh --dry-run [--instance 1|2|3|4]  # preview DNS files
#
# TOKEN_FILE holds the runner registration token. The script deletes it as soon
# as it has read it. Without TOKEN_FILE the script asks for the token, hidden.
# The token comes from a repository admin, expires after one hour, and
# registers one instance (each instance needs its own):
#   gh api -X POST repos/aacruzgon/muster/actions/runners/registration-token --jq .token
#
# A runner takes one job at a time, so there are four, all as the same user
# and with the label muster-ci. --instance 1 (the default) is debian-muster-ci
# in ~/actions-runner; --instance N (2 to 4) is debian-muster-ci-N in
# ~/actions-runner-N. Instances 1 and 2 also carry the label heavy, which
# ci.yml's check job requires, so at most two builds of the workspace run at
# once. Instance 4 carries light instead: it never takes a check, so the short
# jobs (scope, deny, links and openapi) always have a runner that isn't an hour
# into one. Each has its own systemd unit,
# network namespace, /tmp, cargo home and rustup home, and all run in one
# slice, ci-muster.slice, whose caps hold for them together. That slice is a
# child of ci.slice, the budget that every project's CI on this host shares
# (HOST-CI-BUDGET.md).
#
# The runners run code from every branch and every pull request, so the job
# itself is not trusted, and the machine is protected around it:
#   - a dedicated user, muster-ci, in no group but its own: no sudo, no
#     Docker, no other runner's files, and not the muster user that owns the
#     live database
#   - the runner and every job in a network namespace of their own
#     (ci-netns.sh): 127.0.0.1 is the job's own loopback, so a job can test a
#     SurrealDB or musterd it starts but cannot reach the live SurrealDB on
#     this server's loopback (port 8000)
#   - a firewall rule that stops the CI user from reaching this server's own
#     addresses, the home network, the tailnet (so not musterd on 7070) and all
#     IPv6; the namespace's traffic leaves as that user, so the rule covers jobs
#   - systemd sandboxing: /home shows only the CI user's own home, Muster's
#     state and configuration (/var/lib/muster, /etc/muster) and the host's
#     tailscaled socket (/run/tailscale) are inaccessible, no privilege gain,
#     a private /tmp, read-only system folders, other users' processes hidden,
#     and memory caps and CPU and I/O weights, for each runner and for all
#     three together, so that the user's own work comes first (for the disk it
#     doesn't: the I/O weights have no effect on this PC's NVMe today,
#     HOST-CI-BUDGET.md "Disk priority")
#   - a pre-job hook (job-started.sh) that logs every job and refuses other
#     workflows and events; it is a tripwire, not the boundary
#
# It does not change the Docker daemon, the other projects' runners, or
# Tailscale on this server.
#
# Root never runs files from the runner's folder: the CI user, and so any job,
# can write there. Root writes the systemd unit itself.
#
# The script can be run again: finished steps are skipped, and the hook, the
# wrapper and the systemd settings are reinstalled. A running runner is
# restarted when its unit or wrapper changed, its DNS mount is stale, or its
# sandbox no longer hides the tailscaled socket, once its current job has
# finished. ci.slice is installed only if it is missing, and never rewritten.
set -euo pipefail

usage() {
  echo "usage: sudo bash setup-runner.sh [--instance 1|2|3|4] [TOKEN_FILE]" >&2
  echo "       bash setup-runner.sh --dry-run [--instance 1|2|3|4]" >&2
  exit 2
}
INSTANCE="1"
DRY_RUN=false
while (( $# )); do
  case "$1" in
    --dry-run) DRY_RUN=true; shift ;;
    --instance) (( $# >= 2 )) || usage; INSTANCE="$2"; shift 2 ;;
    --) shift; break ;;
    -*) usage ;;
    *) break ;;
  esac
done
(( $# <= 1 )) || usage
TOKEN_FILE="${1:-}"
if "$DRY_RUN" && (( $# )); then usage; fi
# Instance 1 keeps the names it had before there were two.
case "$INSTANCE" in
  1) SUFFIX="" ;;
  2) SUFFIX="-2" ;;
  3) SUFFIX="-3" ;;
  4) SUFFIX="-4" ;;
  *) usage ;;
esac
# ci.yml's check job, the workspace's build and tests, runs only on a runner
# labelled heavy; the short jobs run on any. Two heavy runners keep the
# number of Muster builds at once, and so its share of the host's CI budget,
# at two (HOST-CI-BUDGET.md). The light runner must never be heavy: that is
# what keeps it free for the short jobs. ci.yml asks for its label only once
# the repository variable CI_LIGHT_RUNS_ON names it (README.md, "Heavy and
# light runners").
HEAVY_INSTANCES=(1 2)
LIGHT_INSTANCE=4

REPO="aacruzgon/muster"
RUNNER_USER="muster-ci"
RUNNER_NAME="debian-muster-ci$SUFFIX"
RUNNER_LABELS="muster-ci"
for heavy in "${HEAVY_INSTANCES[@]}"; do
  if [[ "$INSTANCE" == "$heavy" ]]; then RUNNER_LABELS="muster-ci,heavy"; fi
done
if [[ "$INSTANCE" == "$LIGHT_INSTANCE" ]]; then RUNNER_LABELS="muster-ci,light"; fi
RUNNER_VERSION="2.338.2"
RUNNER_SHA256="baebf204307bac6193480852732f0aba2ae97b6c5597c244f4d5558390147c40"
# rustup for the CI user. Jobs install the toolchain that rust-toolchain.toml
# names (rustup toolchain install), as on a GitHub-hosted runner.
RUSTUP_VERSION="1.29.3"
RUSTUP_SHA256="b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55"
UNIT="actions.runner.${REPO//\//-}.$RUNNER_NAME.service"
LIBEXEC_DIR="/usr/local/libexec/muster-ci"
HOOK_PATH="$LIBEXEC_DIR/job-started.sh"
NETNS_PATH="$LIBEXEC_DIR/ci-netns.sh"
EGRESS_RULES="/etc/muster-ci/egress.nft"
EGRESS_UNIT="muster-ci-egress.service"
NFT_TABLE="muster_ci"
# These paths and the generated files match the PC's runner-dns.sh exactly.
DNS_DIR="/etc/runner-dns"
DNS_RESOLVE_DIR="$DNS_DIR/resolve"
DNS_DROPIN="/etc/systemd/system/$UNIT.d/75-runner-dns.conf"
DNS_BIND="BindReadOnlyPaths=$DNS_RESOLVE_DIR:/run/systemd/resolve"
DNS_HIDE_AVAHI="-/run/avahi-daemon"
# The host's own Tailscale daemon (InaccessiblePaths= in step 8 hides it).
TAILSCALED_DIR="/run/tailscale"
TAILSCALED_SOCKET="$TAILSCALED_DIR/tailscaled.sock"
# The server has 62 GB and 16 threads. A cargo build of the workspace stays
# under this; a job that needs more fails instead of slowing the user's work.
# 14G since 2026-12-08, when ci.yml went from 4 build jobs to 8: a cold check
# peaked at 9.9 GiB with its page cache at 4 (HOST-CI-BUDGET.md), and 8 adds
# about 4 more linkers or small rustc processes at once, so 12G would leave it
# no room. Two heavy jobs at 14G fit under the slice's MemoryHigh below.
RUNNER_MEMORY_MAX="14G"
# Weights, not limits: CI uses idle CPU freely, but yields to the user. The I/O
# weight is set too, but has no effect on this PC's NVMe today (the none
# scheduler and no io.cost model), so CI's use of the disk is not
# de-prioritised: follow-up CI5 (HOST-CI-BUDGET.md, "Disk priority").
RUNNER_CPU_WEIGHT="20"
RUNNER_IO_WEIGHT="20"
# The host's CI budget: one slice for every project's CI runners on this PC,
# with a child slice per project. A dash in a slice name is a level of the
# tree (systemd.slice(5)), so ci-muster.slice is a child of ci.slice, and its
# memory counts in ci.slice's too. GitHub schedules each repository's jobs on
# its own, so without a shared parent the projects' caps only add up.
#
# ci.slice is shared, so this script installs it only if it is missing and
# never rewrites it: the budget is changed on the host with
# "systemctl edit ci.slice", and the other projects' setups use the same
# parent. MemoryHigh= is where the kernel starts reclaiming and throttling the
# slice's processes; MemoryMax= is the hard cap, where it kills one. The gap
# lets a burst slow CI down instead of failing a job (HOST-CI-BUDGET.md).
PARENT_SLICE="ci.slice"
PARENT_MEMORY_HIGH="40G"
PARENT_MEMORY_MAX="44G"
PARENT_CPU_WEIGHT="20"
PARENT_IO_WEIGHT="20"
# Muster's runners, all four, in their own child of ci.slice. Its caps hold
# for them together: four jobs at once get 32 GB between them, not 56. A cold
# check peaks at 6.8 GiB of anonymous memory, 9.9 GiB with the page cache its
# linkers read (measured on the PC with 4 build jobs, 2026-11-24), and two run
# at once on the heavy runners. ci.yml sets CARGO_BUILD_JOBS=8 since
# 2026-12-08: 16 rustc and linker processes between the two heavy jobs, the
# PC's 16 threads. That is an
# estimated 13 GiB a job with its page cache, so 32G holds two of them and the
# light jobs, where 20G was sized for 4 build jobs. At 16 processes per job,
# three jobs filled the old 16G slice on 2026-11-24, and the links stalled while
# the page cache was evicted under them (HOST-CI-BUDGET.md). MemoryHigh keeps
# ci.slice's ratio (40G of 44G): from 29G the kernel reclaims and slows the
# jobs down before the cap kills one.
SLICE="ci-muster.slice"
SLICE_MEMORY_HIGH="29G"
SLICE_MEMORY_MAX="32G"
SLICE_TASKS_MAX="8192"
# Where the runners ran before ci.slice: in system.slice, on their own. A rerun
# moves each runner out of it, and stops and deletes it once it is empty.
OLD_SLICE="system-musterci.slice"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

step() { printf '\n==> %s\n' "$*"; }
die() { printf 'Error: %s\n' "$*" >&2; exit 1; }

DNS_RESOLV_CONF="# runner-dns: public resolvers only
# The GitHub Actions runners' resolv.conf, bound over /run/systemd/resolve in
# their units. No search domains: the LAN's and the tailnet's are not theirs.
nameserver 1.1.1.1
nameserver 9.9.9.9
nameserver 8.8.8.8
options edns0 timeout:2"

check_resolv_conf_path() {
  case "$(readlink -m /etc/resolv.conf)" in
    /run/systemd/resolve/stub-resolv.conf|/run/systemd/resolve/resolv.conf) ;;
    *) die "/etc/resolv.conf must link to systemd-resolved's stub-resolv.conf or resolv.conf in /run/systemd/resolve" ;;
  esac
}

# Running units see updates through the directory bind. Rename complete
# files into place so their processes never see a partially written file.
write_dns_file() {
  local path="$1" contents="$2" temp
  if [[ -f "$path" && ! -L "$path" ]] &&
      [[ "$(stat -c '%u:%g:%a' "$path")" == 0:0:644 ]] &&
      cmp -s "$path" <(printf '%s\n' "$contents"); then
    echo "unchanged: $path"
    return
  fi
  if "$DRY_RUN"; then
    printf 'would write %s (root:root 0644):\n%s\n' "$path" "$contents"
    return
  fi
  temp="$(mktemp "$path.XXXXXX")"
  if ! printf '%s\n' "$contents" > "$temp" ||
      ! chown root:root "$temp" ||
      ! chmod 0644 "$temp" ||
      ! mv -fT "$temp" "$path"; then
    rm -f "$temp"
    die "could not write $path"
  fi
  echo "wrote $path"
}

install_runner_dns() {
  if "$DRY_RUN"; then
    step "Runner DNS preview for $UNIT"
  else
    step "Runner DNS for $UNIT"
    install -d -o root -g root -m 0755 "$DNS_DIR" "$DNS_RESOLVE_DIR" "$(dirname "$DNS_DROPIN")"
  fi
  write_dns_file "$DNS_RESOLVE_DIR/stub-resolv.conf" "$DNS_RESOLV_CONF"
  write_dns_file "$DNS_RESOLVE_DIR/resolv.conf" "$DNS_RESOLV_CONF"
  write_dns_file "$DNS_DROPIN" "# Written by runner-dns.sh or a runner's setup-runner.sh, the same file.
# Public resolvers only: see $DNS_DIR.
# The folder, not the files in it: resolved keeps the folder across restarts
# but replaces the files, which would drop a bind mount on a file.
[Service]
$DNS_BIND
InaccessiblePaths=$DNS_HIDE_AVAHI"
}

if "$DRY_RUN"; then
  check_resolv_conf_path
  install_runner_dns
  exit 0
fi

[[ $EUID -eq 0 ]] || die "run this script with sudo"
# Anyone's pull request to a public repository could run its own code on a runner registered for it
# (README.md). Asked with no credentials, GitHub answers 404 for a private one.
visible="$(curl -sS -o /dev/null -w '%{http_code}' --max-time 15 "https://api.github.com/repos/$REPO")" || visible=""
[[ "$visible" == 404 ]] \
  || die "$REPO is public, or GitHub didn't say (${visible:-no answer}): never run a CI runner for a public repository"
for file in job-started.sh ci-netns.sh; do
  [[ -f "$SCRIPT_DIR/$file" ]] || die "$file not found next to this script"
done
for program in slirp4netns unshare nsenter nft curl git gcc python3 jq systemd-run ss ps; do
  command -v "$program" >/dev/null || die "$program is not installed"
done
[[ -c /dev/net/tun ]] || die "/dev/net/tun is missing (needed by slirp4netns)"
# wait -n -p in ci-netns.sh needs Bash 5.1.
(( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )) \
  || die "Bash 5.1 or later is needed"
check_resolv_conf_path
# This server's own addresses in its tailnet, which the checks below must find
# blocked. Without both there is nothing to check, so the setup stops.
HOST_TAILNET_IP="$(tailscale ip -4 | sed -n 1p)" || HOST_TAILNET_IP=""
HOST_TAILNET_IP6="$(tailscale ip -6 | sed -n 1p)" || HOST_TAILNET_IP6=""
[[ "$HOST_TAILNET_IP" =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ && "$HOST_TAILNET_IP6" =~ ^[0-9a-f:]+:[0-9a-f:]+$ ]] \
  || die "tailscale ip gave no IPv4 or no IPv6 address: is Tailscale up?"

# 1. Dedicated user -----------------------------------------------------------
step "User $RUNNER_USER"
if ! id "$RUNNER_USER" &>/dev/null; then
  useradd --create-home --user-group --shell /bin/bash --comment "GitHub CI runner for $REPO" "$RUNNER_USER"
fi
# Not even the groups that other runners may be in: its own group only.
other_groups="$(id -nG "$RUNNER_USER" | tr ' ' '\n' | grep -vxF "$RUNNER_USER" | paste -sd ' ' || true)"
[[ -z "$other_groups" ]] \
  || die "$RUNNER_USER is in other groups ($other_groups); remove it with: gpasswd -d $RUNNER_USER GROUP"
RUNNER_UID="$(id -u "$RUNNER_USER")"
RUNNER_HOME="$(getent passwd "$RUNNER_USER" | cut -d: -f6)"
RUNNER_DIR="$RUNNER_HOME/actions-runner$SUFFIX"
# Each runner has its own cargo and rustup homes. Cargo's locks would make a
# shared cargo home safe for cargo itself, but not for Swatinem/rust-cache:
# after a job whose cache key missed, it deletes the unpacked sources in
# registry/src and prunes registry/cache, while the other runner's job may be
# compiling from them. A shared rustup home would also have two jobs install a
# new toolchain into the same folder at once. Instance 1 keeps ~/.cargo and
# ~/.rustup, rustup's defaults.
CARGO_DIR="$RUNNER_HOME/.cargo$SUFFIX"
RUSTUP_DIR="$RUNNER_HOME/.rustup$SUFFIX"
chmod 700 "$RUNNER_HOME"
echo "instance $INSTANCE: runner $RUNNER_NAME in $RUNNER_DIR, unit $UNIT"
echo "uid $RUNNER_UID, home $RUNNER_HOME"

# Runs a command as the CI user, in the host's network namespace. Only for
# setup steps that this script controls; jobs never run this way.
as_user() {
  runuser -u "$RUNNER_USER" -- env -C "$RUNNER_HOME" HOME="$RUNNER_HOME" \
    CARGO_HOME="$CARGO_DIR" RUSTUP_HOME="$RUSTUP_DIR" "$@"
}

# 2. Egress firewall ----------------------------------------------------------
# First, so that the downloads below already run under it. The namespace's
# connections are opened on the host by slirp4netns, which runs as the CI user,
# so the rule's skuid match covers them.
step "Egress firewall for $RUNNER_USER"
install -d -m 0755 "$(dirname "$EGRESS_RULES")"
cat > "$EGRESS_RULES" <<EOF
#!/usr/sbin/nft -f
# Written by muster deploy/ci-runner/setup-runner.sh
table inet $NFT_TABLE
delete table inet $NFT_TABLE

table inet $NFT_TABLE {
  counter blocked {
  }

  set blocked_ipv4 {
    type ipv4_addr
    flags interval
    # this network, private, tailnet and other shared, loopback, link-local,
    # IETF, benchmarking, multicast and reserved ranges
    elements = { 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8,
                 169.254.0.0/16, 172.16.0.0/12, 192.0.0.0/24, 192.168.0.0/16,
                 198.18.0.0/15, 224.0.0.0/3 }
  }

  chain output {
    type filter hook output priority filter; policy accept;
    meta skuid $RUNNER_UID jump ci
  }

  chain ci {
    # replies on connections that something else opened to the CI user
    ct state established,related accept
    # the local resolver, for setup steps in the host's namespace
    ip daddr 127.0.0.53 udp dport 53 accept
    ip daddr 127.0.0.53 tcp dport 53 accept
    meta nfproto ipv6 counter name "blocked" reject with icmpx admin-prohibited
    ip daddr @blocked_ipv4 counter name "blocked" reject with icmpx admin-prohibited
  }
}
EOF
chmod 0644 "$EGRESS_RULES"

cat > "/etc/systemd/system/$EGRESS_UNIT" <<EOF
# Written by muster deploy/ci-runner/setup-runner.sh
[Unit]
Description=Firewall rule for the CI runner user ($RUNNER_USER)
DefaultDependencies=no
After=local-fs.target
Before=network-pre.target shutdown.target
Wants=network-pre.target
Conflicts=shutdown.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/sbin/nft -f $EGRESS_RULES

[Install]
WantedBy=multi-user.target
EOF
systemctl daemon-reload
systemctl enable "$EGRESS_UNIT" >/dev/null
# Not a restart: the runners' units have Requires= on this one, so restarting
# it restarts them too (systemd.unit(5)) and stops their jobs. The rule file
# replaces the table in one transaction, so loading it again is enough.
if systemctl is-active --quiet "$EGRESS_UNIT"; then
  nft -f "$EGRESS_RULES"
else
  systemctl start "$EGRESS_UNIT"
fi

blocked_count() {
  nft list counter inet "$NFT_TABLE" blocked | awk '/packets/ { print $2 }'
}
# The single quotes are intended: the inner bash expands $1 and $2.
# shellcheck disable=SC2016
can_connect() {
  as_user timeout 5 bash -c 'exec 3<>"/dev/tcp/$1/$2"' _ "$1" "$2" 2>/dev/null
}
check_blocked() {
  local before after
  before="$(blocked_count)"
  if can_connect "$1" "$2"; then
    die "the CI user can reach $1:$2"
  fi
  after="$(blocked_count)"
  (( after > before )) || die "$1:$2 failed, but not because of the egress rule"
  echo "blocked: $1:$2"
}
gateway="$(ip -4 route show default | awk '{ print $3; exit }')"
lan_ip="$(ip -4 -o route get 1.1.1.1 | sed -n 's/.* src \([0-9.]*\).*/\1/p')"
: "${lan_ip:?could not find the LAN address}" "${gateway:?could not find the default gateway}"
check_blocked 127.0.0.1 22
check_blocked ::1 22
check_blocked "$lan_ip" 22
check_blocked "$gateway" 80
check_blocked "$HOST_TAILNET_IP" 443
check_blocked "$HOST_TAILNET_IP6" 443
can_connect github.com 443 || die "the CI user cannot reach github.com:443"
echo "allowed: github.com:443"

# 3. rustup -------------------------------------------------------------------
step "rustup $RUSTUP_VERSION in $CARGO_DIR and $RUSTUP_DIR"
if [[ ! -x "$CARGO_DIR/bin/rustup" ]]; then
  # rustup-init acts by its file name, so the download keeps that name.
  rustup_dir="$(as_user mktemp -d)"
  rustup_init="$rustup_dir/rustup-init"
  as_user curl -fsSL -o "$rustup_init" \
    "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/x86_64-unknown-linux-gnu/rustup-init"
  echo "$RUSTUP_SHA256  $rustup_init" | sha256sum --check --strict
  chmod 0755 "$rustup_init"
  as_user "$rustup_init" -y --no-modify-path --profile minimal --default-toolchain none
  rm -rf "$rustup_dir"
else
  echo "already installed"
fi

# 4. Runner application -------------------------------------------------------
step "Runner $RUNNER_VERSION in $RUNNER_DIR"
if [[ ! -x "$RUNNER_DIR/config.sh" ]]; then
  tarball="actions-runner-linux-x64-$RUNNER_VERSION.tar.gz"
  as_user mkdir -p "$RUNNER_DIR"
  as_user curl -fsSL -o "$RUNNER_DIR/$tarball" \
    "https://github.com/actions/runner/releases/download/v$RUNNER_VERSION/$tarball"
  echo "$RUNNER_SHA256  $RUNNER_DIR/$tarball" | as_user sha256sum --check --strict
  as_user tar -xzf "$RUNNER_DIR/$tarball" -C "$RUNNER_DIR"
  as_user rm -f "$RUNNER_DIR/$tarball"
else
  echo "already installed"
fi

# 5. Registration -------------------------------------------------------------
step "Registration with $REPO"
if [[ ! -f "$RUNNER_DIR/.runner" ]]; then
  token=""
  if [[ -n "$TOKEN_FILE" ]]; then
    [[ -f "$TOKEN_FILE" && ! -L "$TOKEN_FILE" ]] || die "$TOKEN_FILE is not a regular file"
    token="$(<"$TOKEN_FILE")"
    rm -f "$TOKEN_FILE"
  else
    read -rsp "Registration token: " token
    echo
  fi
  [[ -n "$token" ]] || die "no registration token given"
  # The runner reads ACTIONS_RUNNER_INPUT_TOKEN, so the token does not show
  # in the process list the way --token would.
  ACTIONS_RUNNER_INPUT_TOKEN="$token" runuser -u "$RUNNER_USER" -- env -C "$RUNNER_DIR" HOME="$RUNNER_HOME" \
    ./config.sh --unattended --replace \
      --url "https://github.com/$REPO" \
      --name "$RUNNER_NAME" \
      --labels "$RUNNER_LABELS" \
      --work _work
  unset token
else
  echo "already registered"
  if [[ -n "$TOKEN_FILE" ]]; then rm -f "$TOKEN_FILE"; fi
  # A runner gets its labels when it registers. One registered before the
  # heavy label existed gets it from a repository admin instead (README.md,
  # Heavy and light runners).
  if [[ "$RUNNER_LABELS" == *heavy* ]]; then
    echo "it should carry the labels $RUNNER_LABELS: if heavy is missing, add it (README.md)"
  fi
fi
# runsvc.sh sets PATH from .path. The cargo folder comes first, as on a
# GitHub-hosted runner, so rustup's cargo and rustc win over any system copy.
RUNNER_PATH="$CARGO_DIR/bin:/usr/local/bin:/usr/bin:/bin"
printf '%s\n' "$RUNNER_PATH" | as_user tee "$RUNNER_DIR/.path" >/dev/null

# 6. Hook and network wrapper -------------------------------------------------
# Root owns the installed copies, so jobs running as the CI user cannot edit them.
# Every runner uses them. Each copy is written next to its place and renamed
# over it: bash reads a script while it runs it, so another runner's
# ci-netns.sh, and a hook that a job is running, keep reading the old file
# instead of a half-written one.
step "Pre-job hook and network wrapper in $LIBEXEC_DIR"
install -d -o root -g root -m 0755 "$LIBEXEC_DIR"
for path in "$HOOK_PATH" "$NETNS_PATH"; do
  install -o root -g root -m 0755 "$SCRIPT_DIR/$(basename "$path")" "$path.new"
  mv -f "$path.new" "$path"
done

# 7. Slices -------------------------------------------------------------------
# A unit's MemoryMax= holds inside its slice's, and a slice's inside its
# parent's: cgroup v2 counts a unit's memory in every slice above it, and
# systemd reports the lowest cap as the unit's EffectiveMemoryMax=
# (systemd.resource-control(5)).
step "Slice $PARENT_SLICE for the host's CI, and $SLICE for Muster's runners"
parent_file="/etc/systemd/system/$PARENT_SLICE"
if [[ -e "$parent_file" ]]; then
  echo "$PARENT_SLICE: already installed, left as it is"
else
  cat > "$parent_file.new" <<EOF
# The CI budget of this whole host, shared by every project's CI runners.
# Each project's runners run in a child slice, ci-<project>.slice, which may
# have caps of its own; together they stay inside these.
#
# Installed once by aacruzgon/muster's deploy/ci-runner/setup-runner.sh, which
# never rewrites it, and no other project's setup should either. Change the
# budget on the host with:   sudo systemctl edit ci.slice
# See deploy/ci-runner/HOST-CI-BUDGET.md in aacruzgon/muster.
[Unit]
Description=CI runners of every project on this host
Before=slices.target

[Slice]
# The kernel reclaims and throttles from MemoryHigh, so a burst slows CI
# down; it kills a process only at MemoryMax.
MemoryHigh=$PARENT_MEMORY_HIGH
MemoryMax=$PARENT_MEMORY_MAX
CPUWeight=$PARENT_CPU_WEIGHT
IOWeight=$PARENT_IO_WEIGHT
EOF
  chmod 0644 "$parent_file.new"
  mv -f "$parent_file.new" "$parent_file"
  echo "$PARENT_SLICE: installed"
fi

cat > "/etc/systemd/system/$SLICE" <<EOF
# Written by muster deploy/ci-runner/setup-runner.sh
# A child of $PARENT_SLICE, the host's CI budget (HOST-CI-BUDGET.md).
[Unit]
Description=CI runners for $REPO ($RUNNER_USER)
Before=slices.target

[Slice]
MemoryHigh=$SLICE_MEMORY_HIGH
MemoryMax=$SLICE_MEMORY_MAX
MemorySwapMax=0
TasksMax=$SLICE_TASKS_MAX
CPUWeight=$RUNNER_CPU_WEIGHT
IOWeight=$RUNNER_IO_WEIGHT
EOF
chmod 0644 "/etc/systemd/system/$SLICE"
systemctl daemon-reload
systemctl start "$SLICE"
SLICE_CGROUP="/sys/fs/cgroup/$PARENT_SLICE/$SLICE"
slice_memory_max="$(numfmt --from=iec "$SLICE_MEMORY_MAX")"
slice_memory_high="$(numfmt --from=iec "$SLICE_MEMORY_HIGH")"
# The caps the kernel applies. Until a unit runs in the slice, it may have no
# cgroup yet; it then gets the file's caps when the first runner starts.
slice_capped() {
  [[ -r "$SLICE_CGROUP/memory.max" && "$(<"$SLICE_CGROUP/memory.max")" == "$slice_memory_max" ]] \
    && [[ -r "$SLICE_CGROUP/memory.high" && "$(<"$SLICE_CGROUP/memory.high")" == "$slice_memory_high" ]]
}
# If a reload left the running slice on older caps, apply the file's values
# now; --runtime writes nothing that outlives a reboot. Only Muster's own
# slice: ci.slice's values are the host's, whatever they are now.
if [[ -d "$SLICE_CGROUP" ]] && ! slice_capped; then
  systemctl set-property --runtime "$SLICE" "MemoryHigh=$SLICE_MEMORY_HIGH" "MemoryMax=$SLICE_MEMORY_MAX" \
    MemorySwapMax=0 "TasksMax=$SLICE_TASKS_MAX" "CPUWeight=$RUNNER_CPU_WEIGHT" "IOWeight=$RUNNER_IO_WEIGHT"
  slice_capped || die "$SLICE is not capped at $SLICE_MEMORY_HIGH/$SLICE_MEMORY_MAX"
fi
[[ "$(systemctl show -p Slice --value "$SLICE")" == "$PARENT_SLICE" ]] \
  || die "$SLICE is not a child of $PARENT_SLICE"
echo "$SLICE: reclaims from $SLICE_MEMORY_HIGH, capped at $SLICE_MEMORY_MAX for all runners together, CPU and I/O weight $RUNNER_CPU_WEIGHT"
echo "$PARENT_SLICE: $(systemctl show -p MemoryHigh -p MemoryMax -p CPUWeight -p IOWeight "$PARENT_SLICE" | paste -sd ' ')"

# 8. Sandbox ------------------------------------------------------------------
install_runner_dns

# /srv may hold another project's files, world-readable ones too. Muster's
# system paths (MUSTER_PATHS below) hold SurrealDB's data and root password.
# ProtectHome= also hides musterd's own state, configuration and admin socket.
# /run/tailscale holds the host's tailscaled socket, which is world-writable.
# Since 1.100, its LocalAPI makes connections as root to addresses it routes,
# past the egress rule. The PC also closes the folder to other users outside
# this script (README.md, "What a job can't reach").
INACCESSIBLE_PATHS="-/srv -/run/docker.sock -/run/rex -/var/lib/docker -/var/lib/muster -/etc/muster -/run/tailscale"

# The unit and its checks use the same settings. The unit gets the DNS
# settings from its drop-in. The transient check unit gets them in in_sandbox.
#
# There is no rootless Docker and no user session: jobs need
# neither, and without them a job has no way to start a process outside these
# limits. The bounding set is empty in the host's user namespace; inside the
# job's own namespace (ci-netns.sh) the job runs as the CI user with no
# capabilities.
SANDBOX=(
  "User=$RUNNER_USER"
  "Group=$RUNNER_USER"
  "Environment=PATH=$RUNNER_PATH"
  "Environment=CARGO_HOME=$CARGO_DIR"
  "Environment=RUSTUP_HOME=$RUSTUP_DIR"
  # Outside the job's checkout, which actions/checkout cleans with git clean -ffdx,
  # so each runner's builds stay incremental from one job to the next.
  "Environment=CARGO_TARGET_DIR=$RUNNER_HOME/target$SUFFIX"
  "Environment=ACTIONS_RUNNER_HOOK_JOB_STARTED=$HOOK_PATH"
  # Jobs cannot gain privileges through sudo, su or setuid programs.
  "NoNewPrivileges=yes"
  "RestrictSUIDSGID=yes"
  "CapabilityBoundingSet="
  # A private /tmp, a read-only /usr, /boot and /etc, and no kernel settings.
  "PrivateTmp=yes"
  "ProtectSystem=full"
  "ProtectKernelTunables=yes"
  "ProtectKernelModules=yes"
  "ProtectKernelLogs=yes"
  "ProtectControlGroups=yes"
  "ProtectClock=yes"
  "ProtectHostname=yes"
  "LockPersonality=yes"
  "RestrictRealtime=yes"
  "SystemCallArchitectures=native"
  "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK"
  # slirp4netns needs /dev/net/tun; otherwise only /dev/null and the like.
  "DevicePolicy=closed"
  "DeviceAllow=/dev/net/tun rw"
  # /home, /root and /run/user are empty except for the CI user's own home,
  # so jobs cannot even list the user's or the other runners' homes.
  "ProtectHome=tmpfs"
  "BindPaths=$RUNNER_HOME"
  # Only the job's own processes are visible in /proc.
  "ProtectProc=invisible"
  # A memory spike fails the job instead of pushing the user's work into swap.
  # The slice caps all runners together; this caps each one.
  "Slice=$SLICE"
  "MemoryMax=$RUNNER_MEMORY_MAX"
  "MemorySwapMax=0"
  "TasksMax=4096"
  "CPUWeight=$RUNNER_CPU_WEIGHT"
  "IOWeight=$RUNNER_IO_WEIGHT"
  "Nice=10"
)
# Muster's paths in InaccessiblePaths= (docs/operations.md, docs/security.md).
# They exist only once Muster is installed on the PC (docs/risks.md), and
# InaccessiblePaths= skips a path that is missing when a runner starts: a runner
# started before they were created sees them with their own permissions. The
# unit names the ones that exist (step 9), so running this script again after
# creating them restarts each runner onto them.
MUSTER_PATHS=(/var/lib/muster /etc/muster)
muster_paths_present=()
for path in "${MUSTER_PATHS[@]}"; do
  if [[ -e "$path" ]]; then muster_paths_present+=("$path"); fi
done

# Runs a command as a job would: same user, same settings, same namespace.
# stderr (slirp4netns's messages and any error) goes to SANDBOX_LOG.
SANDBOX_LOG="$(mktemp --tmpdir muster-ci-checks.XXXXXX)"
in_sandbox() {
  local properties=() setting
  for setting in "${SANDBOX[@]}"; do properties+=(--property "$setting"); done
  systemd-run --quiet --wait --pipe --collect "${properties[@]}" \
    --property "$DNS_BIND" --property "InaccessiblePaths=$INACCESSIBLE_PATHS $DNS_HIDE_AVAHI" \
    --working-directory="$RUNNER_HOME" -- "$NETNS_PATH" "$@" 2>>"$SANDBOX_LOG"
}

# Check the resolver file and sockets in either sandbox's mount namespace.
# The expected file goes in as an argument, not on stdin: ci-netns.sh starts
# its command in the background, and Bash gives a background command
# /dev/null as stdin, so a check of a job's view would never see it.
# shellcheck disable=SC2016 # the inner sh expands $1
dns_view_matches() {
  "$@" sh -c '
    test ! -e /run/systemd/resolve/io.systemd.Resolve &&
    test ! -e /run/avahi-daemon/socket &&
    printf "%s\n" "$1" | cmp -s - /etc/resolv.conf' _ "$DNS_RESOLV_CONF"
}
# shellcheck disable=SC2016 # the inner bash expands $1 and $2
sandbox_connect() {
  in_sandbox timeout 5 bash -c 'exec 3<>"/dev/tcp/$1/$2"' _ "$1" "$2"
}

step "Sandbox checks (details in $SANDBOX_LOG)"
[[ "$(in_sandbox id -un)" == "$RUNNER_USER" ]] || die "a job does not run as $RUNNER_USER"
echo "runs as: $RUNNER_USER"
# shellcheck disable=SC2016 # awk expands $2
[[ "$(in_sandbox awk '/^CapEff/ { print $2 }' /proc/self/status)" == 0000000000000000 ]] \
  || die "a job has capabilities"
echo "capabilities: none"

# The job's loopback is its own. Every TCP port that listens on this server's
# loopback, tried from inside, through 127.0.0.1 and through slirp4netns's
# host address (10.0.2.2, closed by --disable-host-loopback).
mapfile -t loopback_ports < <(ss -ltnH | awk '{ print $4 }' \
  | sed -n 's/^\(127\.[0-9.]*\|\[::1\]\)\(%[a-z0-9]*\)\{0,1\}:\([0-9]*\)$/\3/p' | sort -un)
for port in "${loopback_ports[@]}"; do
  for host in 127.0.0.1 10.0.2.2; do
    if sandbox_connect "$host" "$port"; then die "a job can reach $host:$port, this server's loopback"; fi
  done
done
echo "unreachable from a job: this server's loopback ports ${loopback_ports[*]}"
# shellcheck disable=SC2016
in_sandbox python3 -I -c '
import socket
s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen()
socket.create_connection(s.getsockname(), timeout=5).close()' \
  || die "a job cannot connect to a server it starts on its own loopback"
echo "allowed in a job: its own loopback"

check_sandbox_blocked() {
  local before after
  before="$(blocked_count)"
  if sandbox_connect "$1" "$2"; then die "a job can reach $1:$2"; fi
  after="$(blocked_count)"
  (( after > before )) || die "$1:$2 failed in a job, but not because of the egress rule"
  echo "blocked in a job: $1:$2"
}
check_sandbox_blocked "$lan_ip" 22
check_sandbox_blocked "$gateway" 80
check_sandbox_blocked "$HOST_TAILNET_IP" 443
check_sandbox_blocked "$HOST_TAILNET_IP" 7070  # musterd

# DNS and HTTPS both use the public resolvers through the same mount and
# network wrapper as jobs. Retry to ride out brief link drops (README.md, DNS).
dns_view_matches in_sandbox || die "a job does not see the public DNS configuration (see $SANDBOX_LOG)"
resolves=""
for delay in 1 2 4 8 16 0; do
  if in_sandbox getent ahostsv4 github.com >/dev/null; then resolves=1; break; fi
  (( delay > 0 )) || break
  echo "a job cannot resolve github.com; trying again in ${delay}s"
  sleep "$delay"
done
[[ -n "$resolves" ]] || die "a job cannot resolve github.com using the public resolvers (see $SANDBOX_LOG)"
in_sandbox curl -fsS -o /dev/null --max-time 15 --retry 5 --retry-all-errors https://github.com/ \
  || die "a job cannot fetch https://github.com/"
echo "allowed in a job: DNS and https://github.com/"

# ProtectHome=tmpfs puts empty folders over /home and /root, with only the
# CI user's own home bound back in.
[[ "$(in_sandbox ls -A /home)" == "$(basename "$RUNNER_HOME")" ]] \
  || die "a job sees more than its own home in /home"
[[ -z "$(in_sandbox ls -A /root)" ]] || die "a job can see files in /root"
echo "not there for a job: the other homes, including the user's, and /root"
# InaccessiblePaths= leaves the path in place with no permissions at all.
if in_sandbox ls /srv >/dev/null; then die "a job can list /srv"; fi
echo "unreadable for a job: /srv"
# Mode 0 is the inaccessible node itself: the muster user's own permissions
# would also refuse an ls, so that would not show that the setting holds.
for path in "${MUSTER_PATHS[@]}"; do
  if [[ -e "$path" ]]; then
    [[ "$(in_sandbox stat -c %a "$path")" == 0 ]] || die "$path is not hidden from a job"
    echo "unreadable for a job: $path"
  else
    echo "not created yet: $path; run this script again once it exists"
  fi
done
# tailscaled's socket (InaccessiblePaths= above). The folder's mode shows that
# the setting holds, as for Muster's paths: on the PC the folder's own
# permissions keep the CI user out as well, so the socket test alone would
# pass without it.
if [[ -e "$TAILSCALED_DIR" ]]; then
  [[ "$(in_sandbox stat -c %a "$TAILSCALED_DIR")" == 0 ]] \
    || die "$TAILSCALED_DIR is not hidden from a job"
  echo "unreadable for a job: $TAILSCALED_DIR"
fi
in_sandbox test ! -e "$TAILSCALED_SOCKET" \
  || die "a job can see $TAILSCALED_SOCKET, which gets it past the egress rule"
echo "not there for a job: $TAILSCALED_SOCKET"
# The system daemon's, and every rootless daemon's that is running.
docker_sockets=(/var/run/docker.sock)
for path in /run/user/*/docker.sock; do
  if [[ -S "$path" ]]; then docker_sockets+=("$path"); fi
done
for path in "${docker_sockets[@]}"; do
  if in_sandbox curl -fsS --max-time 5 --unix-socket "$path" http://docker/_ping >/dev/null; then
    die "a job can use the Docker daemon at $path"
  fi
done
echo "unusable for a job: the Docker sockets ${docker_sockets[*]}"
if in_sandbox sudo -n true; then die "a job can use sudo"; fi
echo "denied in a job: sudo"
if in_sandbox sh -c 'ps -e -o user= | grep -qvxF '"$RUNNER_USER"; then
  die "a job can see other users' processes"
fi
echo "hidden from a job: other users' processes"
rm -f "$SANDBOX_LOG"

# 9. systemd service ----------------------------------------------------------
step "systemd service $UNIT"
# The launcher is a copy of bin/runsvc.sh, as svc.sh would make, but copied by
# the CI user. It runs as that user, inside ci-netns.sh.
if [[ ! -f "$RUNNER_DIR/runsvc.sh" ]]; then
  as_user cp "$RUNNER_DIR/bin/runsvc.sh" "$RUNNER_DIR/runsvc.sh"
fi

# The hook is set in the unit, which only root can change. The runner also
# reads .env in its folder, which a job can edit, so a job can turn the hook
# off for later jobs. That is why the hook is not the boundary (job-started.sh).
#
# The unit names the wrapper's checksum, so that a new ci-netns.sh changes the
# unit and the runner is restarted onto it below. ci-netns.sh is read only
# when the runner starts. It names Muster's paths that exist for the same
# reason: InaccessiblePaths= applies only to paths there at the start. That is
# also why the runner starts after tailscaled, which creates /run/tailscale as
# it starts (ordering only: the unit doesn't require tailscaled).
unit_file="/etc/systemd/system/$UNIT"
new_unit="$(mktemp --tmpdir muster-ci-unit.XXXXXX)"
{
  cat <<EOF
# Written by muster deploy/ci-runner/setup-runner.sh
# ci-netns.sh sha256 $(sha256sum < "$NETNS_PATH" | cut -d' ' -f1)
# Muster paths present: ${muster_paths_present[*]:-none}
[Unit]
Description=GitHub Actions CI runner for $REPO ($RUNNER_NAME)
Wants=network-online.target
After=network-online.target tailscaled.service $EGRESS_UNIT
Requires=$EGRESS_UNIT

[Service]
ExecStart=$NETNS_PATH $RUNNER_DIR/runsvc.sh
WorkingDirectory=$RUNNER_DIR
# SIGTERM goes to ci-netns.sh, which passes it on to the runner and keeps the
# network up while the runner finishes.
KillMode=mixed
KillSignal=SIGTERM
TimeoutStopSec=5min
Restart=on-failure
RestartSec=10s
OOMPolicy=continue
EOF
  printf '%s\n' "${SANDBOX[@]}"
  printf '%s\n' "InaccessiblePaths=$INACCESSIBLE_PATHS"
  cat <<EOF

[Install]
WantedBy=multi-user.target
EOF
} > "$new_unit"

# A job in progress runs in Runner.Worker, in the unit's own cgroup.
job_running() {
  local cgroup pid
  cgroup="$(systemctl show -p ControlGroup --value "$UNIT")"
  [[ -n "$cgroup" && -r "/sys/fs/cgroup$cgroup/cgroup.procs" ]] || return 1
  while read -r pid; do
    if [[ "$(cat "/proc/$pid/comm" 2>/dev/null)" == "Runner.Worker" ]]; then return 0; fi
  done < "/sys/fs/cgroup$cgroup/cgroup.procs"
  return 1
}

restart_runner() {
  local replacement_unit="${1:-}" waited
  # Stopping the runner cancels its job, so wait for the job to finish. The
  # runner can still take a queued job in the seconds before the restart;
  # that job is cancelled and has to be run again.
  if systemctl is-active --quiet "$UNIT" && job_running; then
    echo "waiting up to 30 minutes for the job that $RUNNER_NAME is running"
    for (( waited = 0; waited < 1800; waited += 5 )); do
      job_running || break
      sleep 5
    done
    if job_running; then
      if [[ -n "$replacement_unit" ]]; then rm -f "$replacement_unit"; fi
      die "$RUNNER_NAME is still running a job; run this script again later"
    fi
  fi
  if [[ -n "$replacement_unit" ]]; then
    install -o root -g root -m 0644 "$replacement_unit" "$unit_file"
    rm -f "$replacement_unit"
    systemctl daemon-reload
    systemctl enable "$UNIT" >/dev/null
  fi
  systemctl restart "$UNIT"
  sleep 5
}

# The running unit's mount namespace, which its jobs share. A check of a
# fresh transient unit cannot tell whether the running unit has stale mounts.
in_runner_mount() {
  local main_pid
  main_pid="$(systemctl show -p MainPID --value "$UNIT")" && [[ "$main_pid" =~ ^[1-9][0-9]*$ ]] \
    && nsenter --target "$main_pid" --mount -- "$@"
}

restarted=false
if systemctl is-active --quiet "$UNIT" && cmp -s "$new_unit" "$unit_file" &&
    dns_view_matches in_runner_mount; then
  rm -f "$new_unit"
  # Load the DNS drop-in even if the main unit file is unchanged.
  systemctl daemon-reload
  systemctl enable "$UNIT" >/dev/null
  echo "unchanged and running"
else
  restart_runner "$new_unit"
  restarted=true
fi
systemctl --no-pager --lines=5 status "$UNIT" || true
systemctl is-active --quiet "$UNIT" \
  || die "the runner service did not start; see: journalctl -u $UNIT"
[[ "$(systemctl show -p Slice --value "$UNIT")" == "$SLICE" ]] || die "$UNIT is not in $SLICE"
slice_capped || die "$SLICE is not capped at $SLICE_MEMORY_HIGH/$SLICE_MEMORY_MAX"
echo "in $SLICE (all runners: $SLICE_MEMORY_HIGH/$SLICE_MEMORY_MAX), this runner capped at $RUNNER_MEMORY_MAX"
# A restart of tailscaled can replace the folder the runner started with and
# leave the socket visible. Read MainPID again after restarting the runner.
if [[ -e "$TAILSCALED_SOCKET" ]]; then
  if ! in_runner_mount test ! -e "$TAILSCALED_SOCKET"; then
    socket_error="could not confirm that $TAILSCALED_SOCKET is hidden inside $UNIT after this script already restarted it."
    socket_error+=" tailscaled may have restarted again, or the unit's InaccessiblePaths= setting may not be in effect."
    socket_error+=" Run 'systemctl show -p InaccessiblePaths $UNIT' and inspect the unit's drop-ins."
    if "$restarted"; then die "$socket_error"; fi
    echo "could not confirm that $TAILSCALED_SOCKET is hidden; restarting $UNIT"
    restart_runner
    in_runner_mount test ! -e "$TAILSCALED_SOCKET" || die "$socket_error"
  fi
  echo "hidden inside the running unit: $TAILSCALED_SOCKET"
else
  echo "not there now: $TAILSCALED_SOCKET; run this script again once tailscaled runs"
fi
dns_view_matches in_runner_mount \
  || die "$UNIT does not see the public DNS configuration; inspect $DNS_DROPIN and the unit's other drop-ins"
echo "public DNS configuration visible inside the running unit"

# 10. The slice before ci.slice ----------------------------------------------
# An install from before ci.slice ran the runners in $OLD_SLICE. Each runner
# leaves it when step 9 restarts it onto the new unit. Stopping a slice stops
# every unit in it, so it is stopped and deleted only once no process is left
# in it and no runner's unit names it: after this script has run for the last
# of the instances.
old_cgroup="/sys/fs/cgroup/system.slice/$OLD_SLICE"
if [[ -e "/etc/systemd/system/$OLD_SLICE" || -d "$old_cgroup" ]]; then
  step "Old slice $OLD_SLICE"
  old_procs=""
  if [[ -d "$old_cgroup" ]]; then
    old_procs="$(find "$old_cgroup" -name cgroup.procs -exec cat {} + 2>/dev/null || true)"
  fi
  # A runner unit still set to the old slice counts even while it isn't
  # running (stopped, failed, or waiting to restart): started after the
  # slice's file is gone, it would run in an implicit slice with no caps.
  # list-unit-files lists units that aren't loaded too.
  still_there=()
  for unit in $(systemctl list-unit-files --no-legend --plain --type=service \
      "actions.runner.${REPO//\//-}.*" | awk '{ print $1 }'); do
    if [[ "$(systemctl show -p Slice --value "$unit")" == "$OLD_SLICE" ]]; then still_there+=("$unit"); fi
  done
  if [[ -n "$old_procs" || ${#still_there[@]} -gt 0 ]]; then
    echo "still in use by: ${still_there[*]:-processes outside the runner units}"
    echo "run this script for the other instances; the last run stops and deletes it"
  else
    systemctl stop "$OLD_SLICE" 2>/dev/null || true
    rm -f "/etc/systemd/system/$OLD_SLICE"
    systemctl daemon-reload
    echo "empty: stopped and deleted"
  fi
fi

step "Done"
cat <<EOF
Runner "$RUNNER_NAME" (instance $INSTANCE) runs as $RUNNER_USER with the labels $RUNNER_LABELS.
Check it at https://github.com/$REPO/settings/actions/runners (admin only).

Service log:      journalctl -u $UNIT -f
Hook decisions:   journalctl -t muster-ci
Egress rule:      nft list table inet $NFT_TABLE
All runners:      systemctl status $SLICE
Host CI budget:   systemctl status $PARENT_SLICE    (change it: systemctl edit $PARENT_SLICE)
EOF
