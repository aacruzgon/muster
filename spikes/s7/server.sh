#!/usr/bin/env bash
# S7's SurrealDB server: production's flags, engine and sizes (docs/operations.md, "Services on
# the PC"), in a user scope capped at 768 MiB, one at a time.
#
#   server.sh start NAME [ENV=VALUE ...]   start on data dir $S7_DATA/NAME, port $S7_PORT
#   server.sh stop                         stop the running server, by its recorded pid
#   server.sh rss                          print "rss_kib cgroup_bytes" of the running server
#
# The root password is in $S7_DATA/root.pass, given through the environment, never on the
# command line. The pid goes to $S7_DATA/server.pid and the scope's name to server.scope.
set -euo pipefail

S7_DATA=${S7_DATA:-$HOME/muster-scratch/s7}
S7_PORT=${S7_PORT:-18777}
BIN=${MUSTER_SURREAL_BIN:-$HOME/.local/opt/surreal-4.0.1/surreal}
PIDFILE=$S7_DATA/server.pid
SCOPEFILE=$S7_DATA/server.scope

cmd=${1:?start, stop or rss}
shift || true

case "$cmd" in
start)
  name=${1:?a data directory name}
  shift
  if [[ -f $PIDFILE ]] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; then
    echo "a server is already running: pid $(cat "$PIDFILE")" >&2
    exit 1
  fi
  mkdir -p "$S7_DATA/$name"
  [[ -f $S7_DATA/root.pass ]] || head -c 24 /dev/urandom | base64 | tr -dc 'A-Za-z0-9' >"$S7_DATA/root.pass"
  chmod 600 "$S7_DATA/root.pass"
  scope="s7-surreal-$(date +%s)"
  # S7_LOAD=1 is for bulk loading only: no memory cap and a larger memtable and cache, so the
  # load isn't held up by write stalls or by a commit's fsync on a busy disk (sync=never: the OS
  # flushes). Every measurement runs without it, on production's settings.
  max=768M
  sizes="block_cache_capacity=134217728&max_memtable_size=67108864"
  if [[ ${S7_LOAD:-0} == 1 ]]; then
    max=8G
    sizes="block_cache_capacity=1073741824&max_memtable_size=268435456&sync=never"
  fi
  log=$S7_DATA/$name.log
  # SURREAL_* overrides (the full-text cache size, the compaction interval) come as arguments.
  SURREAL_USER=root SURREAL_PASS=$(cat "$S7_DATA/root.pass") \
    setsid systemd-run --user --scope --quiet -p MemoryMax=$max --unit="$scope" \
    env "$@" "$BIN" start --bind "127.0.0.1:$S7_PORT" --log info \
    --no-defaults --deny-net --deny-scripting --deny-arbitrary-query=guest,record \
    --deny-http=mcp,graphql,gql,key,signup,api,bucket \
    "surrealkv://$S7_DATA/$name/db?$sizes" \
    >>"$log" 2>&1 </dev/null &
  # The scope's process is the server: `env` execs it.
  for _ in $(seq 1 100); do
    pid=$(systemctl --user show -p MainPID --value "$scope.scope" 2>/dev/null || true)
    [[ -n ${pid:-} && $pid != 0 ]] && break
    sleep 0.1
  done
  pid=$(pgrep -f -n -- "--bind 127.0.0.1:$S7_PORT")
  echo "$pid" >"$PIDFILE"
  echo "$scope" >"$SCOPEFILE"
  for _ in $(seq 1 300); do
    if curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$S7_PORT/health" | grep -q 200; then
      echo "started $name: pid $pid, scope $scope, port $S7_PORT, MemoryMax=$max, $sizes"
      exit 0
    fi
    sleep 0.2
  done
  echo "not ready; see $log" >&2
  exit 1
  ;;
stop)
  pid=$(cat "$PIDFILE")
  kill "$pid" 2>/dev/null || true
  for _ in $(seq 1 150); do
    kill -0 "$pid" 2>/dev/null || { echo "stopped pid $pid"; rm -f "$PIDFILE"; exit 0; }
    sleep 0.2
  done
  # docs/operations.md: a graceful stop of 4.0.1 can hang; the unit's deadline then kills it.
  kill -9 "$pid" 2>/dev/null || true
  # Until it is gone: a new server on the same data would find SurrealKV's lock still held.
  while kill -0 "$pid" 2>/dev/null; do sleep 0.2; done
  sleep 1
  echo "killed pid $pid after 30 s"
  rm -f "$PIDFILE"
  ;;
rss)
  pid=$(cat "$PIDFILE")
  scope=$(cat "$SCOPEFILE")
  rss=$(awk '/^VmRSS/ {print $2}' "/proc/$pid/status")
  cg=$(systemctl --user show -p ControlGroup --value "$scope.scope")
  cur=$(cat "/sys/fs/cgroup$cg/memory.current" 2>/dev/null || echo 0)
  anon=$(awk '/^anon / {print $2}' "/sys/fs/cgroup$cg/memory.stat" 2>/dev/null || echo 0)
  peak=$(cat "/sys/fs/cgroup$cg/memory.peak" 2>/dev/null || echo 0)
  echo "$rss $cur $anon $peak"
  ;;
*)
  echo "unknown command $cmd" >&2
  exit 2
  ;;
esac
