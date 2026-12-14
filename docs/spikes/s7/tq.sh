#!/bin/sh
# tq.sh DATASET [s7bench query options]: the eight queries against the tantivy index, in a unit.
D=$1; shift; B=$HOME/scratch/s7/bench/target/release/s7bench
systemd-run --user --wait --pipe --collect --quiet --unit=s7-tantivy-q -p Nice=10 ${MEMMAX:+-p MemoryMax=$MEMMAX} \
  $B query $HOME/scratch/s7/idx-$D "$@" "relay outage" "relay in the outage" "watchdog" "outage radio" "radio" "radio anchor" "lease claim" "zebra"
