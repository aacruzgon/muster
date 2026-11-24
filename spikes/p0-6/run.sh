#!/bin/sh
# P0.6: load the schema sketch into SurrealDB 4.0.1 and run the checks in docs/spikes/P0.6.md.
# Starts its own scratch server on 127.0.0.1 (SPIKE_PORT, default 18006), with data under
# SPIKE_DIR (default /tmp/muster-P0.6), and stops that server and deletes the directory on exit.
# Needs the 4.0.1 binary (SURREAL, default ~/.local/opt/surreal-4.0.1/surreal), curl and python3.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
surreal=${SURREAL:-$HOME/.local/opt/surreal-4.0.1/surreal}
port=${SPIKE_PORT:-18006}
dir=${SPIKE_DIR:-/tmp/muster-P0.6}
export SPIKE_PORT=$port SPIKE_PASS=root-P0.6

# Refuse to run over something that is already there: a server on the port, or a directory of
# data. Nothing here removes a directory it did not create.
if curl -fsS "http://127.0.0.1:$port/health" >/dev/null 2>&1; then
  echo "something already answers on 127.0.0.1:$port; set SPIKE_PORT to a free port"; exit 1
fi
if [ -e "$dir" ]; then
  echo "$dir already exists; move it aside or set SPIKE_DIR"; exit 1
fi
mkdir "$dir"
"$surreal" start --user root --pass root-P0.6 --bind "127.0.0.1:$port" "surrealkv:$dir/db" >"$dir/server.log" 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; rm -rf "$dir"' EXIT   # only the directory this run created

tries=0
until curl -fsS "http://127.0.0.1:$port/health" >/dev/null 2>&1; do
  tries=$((tries + 1))
  if [ "$tries" -gt 100 ]; then echo "the scratch server did not start; see $dir/server.log"; exit 1; fi
  sleep 0.2
done

run() { python3 -I "$here/run-sql.py" "$@"; }

echo "== environment"
"$surreal" version
uname -r
echo "sha256 $(sha256sum "$surreal" | cut -d' ' -f1)"

echo; echo "== 1. the sketch as written, first load"
run "$here/as-written.surql"

echo; echo "== 2. the sketch as written, second load"
run "$here/as-written.surql"

echo; echo "== 3. probes on the sketch as written (then the probe rows are deleted)"
run --max 1500 "$here/gaps.surql"

echo; echo "== 4. schema.surql applied over the sketch"
run "$here/schema.surql"

echo; echo "== 5. tables after applying schema.surql"
run --max 1500 "$here/after-apply.surql"

echo; echo "== 6. schema.surql, second load"
run "$here/schema.surql"

echo; echo "== 7. write checks on the fixed schema"
run "$here/writes.surql"

echo; echo "== 8. BEGIN READ ONLY"
run "$here/readonly.surql"

echo; echo "== 9. migrations: scratch database migr, from schema.surql"
{ echo "USE NS muster; DEFINE DATABASE IF NOT EXISTS migr; USE DB migr;"; sed -n '/^-- P0.6 F1 (task)/,$p' "$here/schema.surql"; } >"$dir/migr-setup.surql"
run "$dir/migr-setup.surql"
run --max 1200 "$here/migrations.surql"

echo; echo "== 10. the surreal CLI: import schema.surql into the running database"
{ echo "OPTION IMPORT;"; cat "$here/schema.surql"; } >"$dir/schema-import.surql"
if "$surreal" import --endpoint "http://127.0.0.1:$port" --username root --password root-P0.6 \
  --namespace muster --database main "$here/schema.surql"; then
  echo "UNEXPECTED: the file as written was imported"
else
  echo "import of the file as written: refused, as expected"
fi
"$surreal" import --endpoint "http://127.0.0.1:$port" --username root --password root-P0.6 \
  --namespace muster --database main "$dir/schema-import.surql"
echo "import with OPTION IMPORT first: exit 0"
"$surreal" import --endpoint "http://127.0.0.1:$port" --username root --password root-P0.6 \
  --namespace muster --database main "$here/import.surql"
echo "import of priority 5 under OPTION IMPORT: exit 0"
run "$here/after-import.surql"
