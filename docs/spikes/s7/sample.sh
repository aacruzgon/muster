#!/bin/sh
# sample.sh UNIT OUT: a unit's memory every 0.5 s while it runs: time, memory.current (page
# cache included), anon.
CG=/sys/fs/cgroup$(systemctl --user show $1 -p ControlGroup --value)
while systemctl --user is-active -q $1; do
  echo "$(date -u +%H:%M:%S.%N | cut -c1-12) $(cat $CG/memory.current) $(awk '$1=="anon"{print $2}' $CG/memory.stat)"
  sleep 0.5
done > "$2"
