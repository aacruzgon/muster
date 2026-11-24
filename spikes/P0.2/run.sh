#!/usr/bin/env bash
# P0.2: full-text search over title and body, and over notes, on SurrealDB 4.0.1.
# Starts a scratch server on 127.0.0.1, runs the SurrealQL in this directory, stops it.
# Env overrides: SURREAL (binary), PORT (default 18002), DATA (scratch dir, deleted at the end).
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
SURREAL="${SURREAL:-$HOME/.local/opt/surreal-4.0.1/surreal}"
PORT="${PORT:-18002}"
DATA="${DATA:-/tmp/muster-P0.2/run}"
PASS="root-P0.2"
EP="ws://127.0.0.1:$PORT"
pid=""
"$SURREAL" version
cleanup() {
  if [ -n "$pid" ]; then kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; fi
  rm -rf "$DATA"
}
trap cleanup EXIT

mkdir -p "$DATA"
cd "$DATA" || exit 1  # the sql REPL keeps history.txt in the working directory
"$SURREAL" start --user root --pass "$PASS" --bind "127.0.0.1:$PORT" "surrealkv:$DATA/db" >"$DATA/server.log" 2>&1 &
pid=$!
echo "server pid $pid on 127.0.0.1:$PORT"
for _ in $(seq 1 50); do
  "$SURREAL" is-ready --endpoint "$EP" >/dev/null 2>&1 && break
  sleep 0.2
done

# sql FILE [NS/DB flags]: one request per line, as the REPL sends it.
sql() { "$SURREAL" sql --endpoint "$EP" --user root --pass "$PASS" --hide-welcome --pretty "$@"; }
in_db() { sql --ns muster --db main "$@"; }

echo "== schema"
sql < "$here/01-schema.surql"
echo "== data"
in_db < "$here/02-data.surql"

echo "== two fields in one FULLTEXT index (refused)"
printf '%s\n' "DEFINE INDEX task_both ON task FIELDS title, body FULLTEXT ANALYZER words BM25;" | in_db
echo "exit status: $?"

echo "== search"
in_db < "$here/03-search.surql"
echo "== transaction 1: update, read, commit"
in_db < "$here/04-update-tx.surql"
echo "exit status: $?"
echo "== new session after commit"
in_db < "$here/06-after.surql"
echo "== transaction 2: update, read, cancel"
in_db < "$here/05-cancel-tx.surql"
echo "exit status: $?"
echo "== new session after cancel"
in_db < "$here/06-after.surql"
echo "== control: a RETURN inside a cancelled transaction"
printf '%s\n' "BEGIN TRANSACTION; RETURN 1; CANCEL TRANSACTION;" | in_db
echo "exit status: $?"

# The sketch's note index with no DEFINE TABLE note, in a scratch namespace of its own.
echo "== control: the sketch's note index, with no DEFINE TABLE note"
printf '%s\n' "DEFINE NAMESPACE ctl; USE NS ctl; DEFINE DATABASE main; USE DB main; DEFINE ANALYZER words TOKENIZERS blank, class FILTERS lowercase, snowball(english);" | sql >/dev/null
printf '%s\n' "DEFINE INDEX note_text ON note FIELDS body FULLTEXT ANALYZER words BM25;" | sql --ns ctl --db main
echo "exit status: $?"
printf '%s\n' "INFO FOR DB;" | sql --ns ctl --db main | grep "note:"
printf '%s\n' "DEFINE TABLE note SCHEMAFULL;" | sql --ns ctl --db main
echo "exit status: $?"
