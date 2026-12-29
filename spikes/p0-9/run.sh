#!/usr/bin/env bash
# P0.9 reproduction. Parts 1 and 2 run as a normal user; part 2 runs entirely inside a
# network namespace this script creates (unshare --user --map-root-user --net), so the host's
# addresses and Tailscale are never touched. Part 3 (real tailnet address) is run with
# `MAC_SSH=me@host-b ./run.sh tailnet`, which needs the Mac reachable at that SSH name.
set -euo pipefail
cd "$(dirname "$0")"
cargo build --release --locked 2>&1 | tail -1
BIN=$PWD/target/release/p0-9-freebind
ADDR=100.127.255.254 PORT=17079

if [ "${1:-}" = tailnet ]; then
  : "${MAC_SSH:?set it to the SSH name of the Mac, such as me@host-b}"
  IP=$(tailscale ip -4)
  "$BIN" listen "$IP" "$PORT" freebind 1 > /tmp/p0-9-tailnet.out & PID=$!
  sleep 1; cat /tmp/p0-9-tailnet.out
  ssh "$MAC_SSH" "nc -vz $IP $PORT" 2>&1 || true
  wait $PID; cat /tmp/p0-9-tailnet.out; rm -f /tmp/p0-9-tailnet.out
  exit
fi

echo "== 1. on the host: the address $ADDR is not ours"
ip -br addr | grep -c "$ADDR" || true
"$BIN" bind "$ADDR" "$PORT" plain   || true
"$BIN" bind "$ADDR" "$PORT" freebind

echo; echo "== 2. inside a network namespace I own"
unshare --user --map-root-user --net env BIN="$BIN" ADDR="$ADDR" PORT="$PORT" bash -s <<'NS'
set -u
ip link set lo up
echo "-- namespace addresses before:"; ip -br addr
echo "-- plain bind, address absent:"; "$BIN" bind "$ADDR" "$PORT" plain
"$BIN" listen "$ADDR" "$PORT" freebind 1 > /tmp/p0-9-ns.out & PID=$!
sleep 0.5; cat /tmp/p0-9-ns.out
echo "-- connect before the address exists:"
nc -vz -w 2 "$ADDR" "$PORT" 2>&1 || true
echo "-- ip addr add $ADDR/32 dev lo"
ip addr add "$ADDR/32" dev lo
ip -br addr
echo "-- connect after:"
nc -vz -w 2 "$ADDR" "$PORT" 2>&1 || true
wait $PID
echo "-- listener output:"; cat /tmp/p0-9-ns.out
rm -f /tmp/p0-9-ns.out

echo; echo "-- 2b. the address goes away and comes back (a Tailscale restart)"
"$BIN" listen "$ADDR" "$PORT" freebind 2 > /tmp/p0-9-ns2.out & PID=$!
sleep 0.5
nc -vz -w 2 "$ADDR" "$PORT" 2>&1 | tail -1
ip addr del "$ADDR/32" dev lo; echo "address removed:"; nc -vz -w 2 "$ADDR" "$PORT" 2>&1 | tail -1
ip addr add "$ADDR/32" dev lo; echo "address back:";   nc -vz -w 2 "$ADDR" "$PORT" 2>&1 | tail -1
wait $PID; cat /tmp/p0-9-ns2.out; rm -f /tmp/p0-9-ns2.out
NS
