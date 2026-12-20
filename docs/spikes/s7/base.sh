#!/bin/sh
# base.sh DATASET LABEL: today's method through the scratch musterd, lone searches, 3 each,
# every project then lt01.
D=$1; L=$2; case "$D" in n4) PM=21972;; k100) PM=21974;; esac
for scope in "" "--project lt01"; do
  python3 lone.py --port $PM --token $D/pc.token --label $L --reps 3 $scope \
    "relay outage" "relay in the outage" "watchdog" "outage radio" "radio" "radio anchor" "lease claim" "zebra"
done
