#!/bin/sh
# m1.sh DATASET PORT LABEL [m1.py options]: the eight queries, every project then lt01.
D=$1; PORT=$2; L=$3; shift 3
for scope in "" "--project lt01"; do
  python3 m1.py $D $PORT $L $scope "$@" "relay outage" "relay in the outage" "watchdog" "outage radio" "radio" "radio anchor" "lease claim" "zebra"
done
