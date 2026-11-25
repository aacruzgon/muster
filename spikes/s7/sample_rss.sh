#!/usr/bin/env bash
# Appends "unix_time rss_kib cgroup_bytes anon_bytes peak_bytes io_pressure_avg10" for the running S7 server to
# $1 every ${2:-10} seconds until the server's pid is gone.
set -u
out=$1; every=${2:-10}
here=$(dirname "$0")
pid=$(cat "${S7_DATA:-$HOME/muster-scratch/s7}/server.pid")
while kill -0 "$pid" 2>/dev/null; do
  io=$(awk '/^some/ {sub("avg10=","",$2); print $2}' /proc/pressure/io)
  echo "$(date +%s) $("$here/server.sh" rss) $io" >>"$out"
  sleep "$every"
done
