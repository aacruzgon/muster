#!/usr/bin/env bash
# Reproduces the P0.4 spike. Needs python3 (3.11+, standard library only) and the
# checksummed SurrealDB 4.0.1 binary at ~/.local/opt/surreal-4.0.1/surreal.
# Each scenario starts its own scratch server on 127.0.0.1:18004 with data in
# /tmp/muster-p0-4/db and stops it by pid when it finishes. Takes about 11 minutes.
set -euo pipefail
cd "$(dirname "$0")"
out="${OUT:-/tmp/muster-p0-4-results}"
mkdir -p "$out"

~/.local/opt/surreal-4.0.1/surreal version | tee "$out/env.txt"
uname -r | tee -a "$out/env.txt"
python3 --version | tee -a "$out/env.txt"

for s in basic probe restart longtxn; do
  python3 -I p04.py "$s" 2>&1 | tee "$out/$s.txt"
done

# 8 writers for 60 s, the notifier's saved-cursor loop as ADR 0004 describes it
# (no settle window), three times: the race is rare, so one run can miss it
for seed in 1 2 3; do
  python3 -I p04.py load --seconds 60 --writers 8 --seed "$seed" 2>&1 | tee "$out/load-8w-h0-seed$seed.txt"
done
# the same with a 1 s settle window: the follower does not consume change sets younger than 1 s
for seed in 1 2 3; do
  python3 -I p04.py load --seconds 60 --writers 8 --seed "$seed" --horizon-ms 1000 2>&1 | tee "$out/load-8w-h1000-seed$seed.txt"
done
# 32 writers, with and without the window
python3 -I p04.py load --seconds 60 --writers 32 --seed 4 2>&1 | tee "$out/load-32w-h0.txt"
python3 -I p04.py load --seconds 60 --writers 32 --seed 4 --horizon-ms 1000 2>&1 | tee "$out/load-32w-h1000.txt"
# SIGKILL the server 8 s into a 20 s load, restart it on the same data; writers and followers carry on
python3 -I p04.py load --seconds 20 --writers 8 --kill9-at 8 --seed 5 --horizon-ms 1000 2>&1 | tee "$out/kill9-h1000.txt"
python3 -I p04.py load --seconds 20 --writers 8 --kill9-at 8 --seed 6 2>&1 | tee "$out/kill9-h0.txt"

for f in env basic probe restart longtxn load-8w-h0-seed1 load-8w-h0-seed2 load-8w-h0-seed3 load-8w-h1000-seed1 load-8w-h1000-seed2 load-8w-h1000-seed3 load-32w-h0 load-32w-h1000 kill9-h1000 kill9-h0; do
  printf '\n######## %s\n' "$f"; cat "$out/$f.txt"
done > "$out/results.txt"

rm -rf /tmp/muster-p0-4
