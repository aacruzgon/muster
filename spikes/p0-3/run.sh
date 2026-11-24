#!/usr/bin/env bash
# P0.3: `surreal export --users false` as a database viewer, and a restore as root,
# against SurrealDB 4.0.1. Every server is a scratch server on 127.0.0.1:$PORT with its
# data under $SCRATCH. Nothing else is touched. The finding is in docs/spikes/p0-3.md.
#
#   bash spikes/p0-3/run.sh            # runs everything, deletes $SCRATCH at the end
#   KEEP=1 bash spikes/p0-3/run.sh     # keeps $SCRATCH (exports, logs, password files)
set -u

SURREAL=${SURREAL:-$HOME/.local/opt/surreal-4.0.1/surreal}
PORT=${PORT:-18003}
SCRATCH=${SCRATCH:-/tmp/muster-p0-3}
KEEP=${KEEP:-0}
EP=http://127.0.0.1:$PORT
ROOT_PASS=root-p0-3
PW=$SCRATCH/pw
SERVER_PID=

say()  { printf '\n== %s\n' "$*"; }
note() { printf '%s\n' "$*"; }
die()  { printf 'FATAL: %s\n' "$*" >&2; exit 1; }

# --- scratch space -----------------------------------------------------------------
# Refuse to reuse an existing directory: the cleanup below deletes $SCRATCH.
[ -e "$SCRATCH" ] && die "$SCRATCH exists; remove it first (this spike's own scratch dir)"
mkdir -p "$SCRATCH/pw" && chmod 700 "$SCRATCH" "$PW"
# surreal sql keeps its history in the working directory: keep that file in the scratch dir
cd "$SCRATCH" || exit 1

cleanup() {
  stop_server
  if [ "$KEEP" != 1 ]; then rm -rf "$SCRATCH"; fi
}
trap cleanup EXIT

stop_server() {
  [ -n "$SERVER_PID" ] || return 0
  kill "$SERVER_PID" 2>/dev/null
  wait "$SERVER_PID" 2>/dev/null
  note "stopped server pid $SERVER_PID"
  SERVER_PID=
  local i
  for i in $(seq 1 80); do ss -ltn "sport = :$PORT" | grep -q LISTEN || break; sleep 0.25; done
}

# start_server DATA_DIR [server flags...]: a scratch server, pid recorded in $SCRATCH/server.pid
start_server() {
  local dir=$1; shift
  ss -ltn "sport = :$PORT" | grep -q LISTEN && die "port $PORT is already in use"
  "$SURREAL" start "surrealkv:$dir" --username root --password "$ROOT_PASS" \
    --bind 127.0.0.1:"$PORT" "$@" >"$dir.log" 2>&1 </dev/null &
  SERVER_PID=$!
  echo "$SERVER_PID" > "$SCRATCH/server.pid"
  local i
  for i in $(seq 1 80); do "$SURREAL" is-ready --endpoint "$EP" >/dev/null 2>&1 && break; sleep 0.25; done
  "$SURREAL" is-ready --endpoint "$EP" >/dev/null 2>&1 || die "server did not start; see $dir.log"
  note "server pid $SERVER_PID, data $dir, $*"
}

# sql WHO NS DB [json]: SurrealQL on stdin. WHO is root or a database user (password from $PW).
# NS or DB may be "-" to select nothing. Passwords go through the environment, not argv.
sql() {
  local who=$1 ns=$2 db=$3 fmt=${4:-}
  (
    local -a args=(sql --endpoint "$EP" --hide-welcome)
    if [ "$who" = root ]; then
      export SURREAL_USER=root SURREAL_PASS=$ROOT_PASS
      args+=(--auth-level root)
    else
      export SURREAL_USER=$who SURREAL_PASS=$(cat "$PW/$who.pass")
      args+=(--auth-level database)
    fi
    [ "$ns" != - ] && args+=(--ns "$ns")
    [ "$db" != - ] && args+=(--db "$db")
    [ "$fmt" = json ] && args+=(--json)
    exec "$SURREAL" "${args[@]}"
  )
}

# dump WHO NS DB USERS FILE [ENDPOINT]: surreal export as WHO
dump() {
  local who=$1 ns=$2 db=$3 users=$4 file=$5 ep=${6:-$EP}
  (
    local level=database pass
    if [ "$who" = root ]; then level=root; pass=$ROOT_PASS; else pass=$(cat "$PW/$who.pass"); fi
    export SURREAL_USER=$who SURREAL_PASS=$pass
    exec "$SURREAL" export --endpoint "$ep" --auth-level "$level" \
      --namespace "$ns" --database "$db" --users "$users" "$file"
  )
}

# load WHO NS DB FILE [ENDPOINT]: surreal import as WHO
load() {
  local who=$1 ns=$2 db=$3 file=$4 ep=${5:-$EP}
  (
    local level=database pass
    if [ "$who" = root ]; then level=root; pass=$ROOT_PASS; else pass=$(cat "$PW/$who.pass"); fi
    export SURREAL_USER=$who SURREAL_PASS=$pass
    exec "$SURREAL" import --endpoint "$ep" --auth-level "$level" \
      --namespace "$ns" --database "$db" "$file"
  )
}

# content: every record of muster/main as sorted JSON, to compare databases
content() { printf '%s\n' "SELECT * FROM project ORDER BY id;" "SELECT * FROM task ORDER BY id;" \
  "SELECT * FROM blocks ORDER BY id;" | sql root muster main json; }
counts() { printf '%s\n' "SELECT count() AS projects FROM project GROUP ALL;" \
  "SELECT count() AS tasks FROM task GROUP ALL;" "SELECT count() AS blocks FROM blocks GROUP ALL;" \
  "SELECT status, count() AS n FROM task GROUP BY status ORDER BY status;" | sql root muster main; }

# --- 0. environment ----------------------------------------------------------------------
say "0. Environment"
"$SURREAL" version
uname -r
sha256sum "$SURREAL"
"$SURREAL" version | grep -qx '4.0.1 for linux on x86_64' || die "not the 4.0.1 binary"

for u in musterd muster_admin muster_backup; do
  umask 077; openssl rand -hex 24 > "$PW/$u.pass"
done
note "password files written: $PW/{musterd,muster_admin,muster_backup}.pass (mode 600)"

# SurrealQL the spike runs: the schema and seed data (40 tasks, 2 projects, 10 blocks)
cat > "$SCRATCH/schema.surql" <<'EOF'
DEFINE TABLE project SCHEMAFULL;
DEFINE FIELD name ON project TYPE string;
DEFINE TABLE task SCHEMAFULL CHANGEFEED 30d;
DEFINE FIELD project ON task TYPE record<project>;
DEFINE FIELD title ON task TYPE string ASSERT string::len($value) >= 1 AND string::len($value) <= 200;
DEFINE FIELD status ON task TYPE 'open' | 'in_progress' | 'blocked' | 'closed' DEFAULT 'open';
DEFINE FIELD priority ON task TYPE u8 ASSERT $value <= 4 DEFAULT 2;
DEFINE FIELD labels ON task TYPE set<string> DEFAULT [];
DEFINE INDEX task_status ON task FIELDS status;
DEFINE TABLE blocks TYPE RELATION FROM task TO task;
EOF
{
  echo "CREATE project:uwb SET name = 'uwb-positioning';"
  echo "CREATE project:muster SET name = 'muster';"
  statuses=(open in_progress blocked closed)
  for i in $(seq 1 40); do
    p=uwb; if (( i % 2 == 0 )); then p=muster; fi
    echo "CREATE task:t$i SET project = project:$p, title = 'seed task $i', status = '${statuses[$((i % 4))]}', priority = $((i % 5)), labels = ['seed', 'n$((i % 3))'];"
  done
  for i in $(seq 1 10); do echo "RELATE task:t$i->blocks->task:t$((i + 20));"; done
} > "$SCRATCH/seed.surql"

# The users, exactly as docs/security.md names them: DEFINE USER ... ON DATABASE ... ROLES
cat > "$SCRATCH/define-users.surql" <<EOF
DEFINE USER musterd ON DATABASE PASSWORD '$(cat "$PW/musterd.pass")' ROLES EDITOR;
DEFINE USER muster_admin ON DATABASE PASSWORD '$(cat "$PW/muster_admin.pass")' ROLES OWNER;
DEFINE USER muster_backup ON DATABASE PASSWORD '$(cat "$PW/muster_backup.pass")' ROLES VIEWER;
EOF

# --- A. source server ----------------------------------------------------------------------
say "A. Source server, with the capability flags docs/security.md gives"
start_server "$SCRATCH/src" --deny-net --deny-scripting --deny-arbitrary-query=guest,record

say "A1. Namespace and database, written as docs/data-model.md writes them: one line, so one request"
rc=0; printf '%s\n' 'DEFINE NAMESPACE muster; USE NS muster; DEFINE DATABASE main; USE DB main;' \
  | sql root - - || rc=$?
note "exit=$rc"

say "A1b. The same four statements sent one per request, as surreal sql sends lines (a second namespace)"
rc=0; printf '%s\n' 'DEFINE NAMESPACE muster_split;' 'USE NS muster_split;' 'DEFINE DATABASE main;' 'USE DB main;' \
  | sql root - - || rc=$?
note "exit=$rc"

say "A2. The three database users, defined as root"
sql root muster main < "$SCRATCH/define-users.surql" >/dev/null
printf '%s\n' "INFO FOR DATABASE;" | sql root muster main | grep -o "users: {.*" | sed -E "s/PASSHASH '[^']*'/PASSHASH '…'/g; s/PASSSCRAM '[^']*'/PASSSCRAM '…'/g" | cut -c1-400

say "A3. Schema and seed data, written as muster_admin (OWNER)"
cat "$SCRATCH/schema.surql" "$SCRATCH/seed.surql" | sql muster_admin muster main >/dev/null
note "exit=$?"

say "A4. Counts and content at the source"
counts
content > "$SCRATCH/content-src.json"; sha256sum "$SCRATCH/content-src.json"

# --- 1. viewer export without users ---------------------------------------------------------
say "1. surreal export --users false as muster_backup (VIEWER), over http://"
rc=0; dump muster_backup muster main false "$SCRATCH/viewer-nousers.surql" || rc=$?
note "exit=$rc"
F=$SCRATCH/viewer-nousers.surql
note "lines: $(wc -l < "$F")   bytes: $(wc -c < "$F")"
note "statement starts:"; grep -o -E '^(DEFINE [A-Z]+|INSERT( RELATION)?|OPTION [A-Z]+)' "$F" | sort | uniq -c
note "lines mentioning PASS, argon or SCRAM: $(grep -c -i -E 'pass|argon|scram' "$F")"
note "first 14 lines:"; head -14 "$F" | cut -c1-150

say "1b. The same export over ws://"
rc=0; dump muster_backup muster main false "$SCRATCH/viewer-ws.surql" "ws://127.0.0.1:$PORT" || rc=$?
note "exit=$rc"; rm -f "$SCRATCH/viewer-ws.surql"

say "1c. Can the viewer write? Its writes, then the content as root (must be unchanged)"
printf '%s\n' "CREATE task:zz SET project = project:uwb, title = 'viewer write', status = 'open';" \
  "UPDATE project:uwb SET name = 'hacked';" "DELETE task:t1;" | sql muster_backup muster main
content > "$SCRATCH/content-after-viewer-writes.json"
cmp -s "$SCRATCH/content-src.json" "$SCRATCH/content-after-viewer-writes.json" \
  && note "content unchanged by the viewer's writes" || note "CONTENT CHANGED"

# --- 2. exports with users ------------------------------------------------------------------
say "2. surreal export --users true as muster_backup (VIEWER)"
rc=0; dump muster_backup muster main true "$SCRATCH/viewer-users.surql" || rc=$?
note "exit=$rc"
grep -E '^DEFINE USER' "$SCRATCH/viewer-users.surql" | cut -c1-200

say "2b. surreal export --users true as muster_admin (OWNER)"
rc=0; dump muster_admin muster main true "$SCRATCH/owner-users.surql" || rc=$?
note "exit=$rc"
grep -E '^DEFINE USER' "$SCRATCH/owner-users.surql" \
  | sed -E "s/(PASSHASH '.{0,22})[^']*'/\1…'/; s/(PASSSCRAM '.{0,22})[^']*'/\1…'/" | cut -c1-200

stop_server

# --- 2c. importing the viewer's export with users, into a fresh server ----------------------
say "2c. Import the VIEWER's export that includes users, as root, into a fresh server"
start_server "$SCRATCH/fresh-viewer-users"
rc=0; load root muster main "$SCRATCH/viewer-users.surql" || rc=$?
note "exit=$rc"
printf '%s\n' "INFO FOR DATABASE;" "SELECT count() AS n FROM task GROUP ALL;" | sql root muster main | grep -o -E "(tables|users): \{[^}]*\}|The table.*|\[\[.*"
stop_server

# --- 2d. importing the OWNER's export with users, into a fresh server ------------------------
say "2d. Import the OWNER's export that includes users, as root, into a fresh server"
start_server "$SCRATCH/fresh-owner-users"
rc=0; load root muster main "$SCRATCH/owner-users.surql" || rc=$?
note "exit=$rc"
for u in musterd muster_admin muster_backup; do
  note "sign in as $u with the password from its file:"
  printf '%s\n' "SELECT count() AS tasks FROM task GROUP ALL;" | sql "$u" muster main
done
note "sign in as musterd with a wrong password:"
rc=0; (export SURREAL_USER=musterd SURREAL_PASS=wrong; exec "$SURREAL" sql --endpoint "$EP" \
  --auth-level database --ns muster --db main --hide-welcome) <<<"SELECT 1;" || rc=$?
note "exit=$rc"
content > "$SCRATCH/content-owner.json"; cmp -s "$SCRATCH/content-src.json" "$SCRATCH/content-owner.json" \
  && note "content matches the source" || note "CONTENT DIFFERS"
stop_server

# --- 3. restore: --users false export, imported as root, then users defined again --------------
say "3. Restore: import the --users false export as root into an empty server"
start_server "$SCRATCH/restore"
printf '%s\n' "INFO FOR ROOT;" | sql root - - | grep -o "namespaces: {[^}]*}" | cut -c1-200
rc=0; load root muster main "$SCRATCH/viewer-nousers.surql" || rc=$?
note "exit=$rc"
counts
content > "$SCRATCH/content-restored-1.json"; cmp -s "$SCRATCH/content-src.json" "$SCRATCH/content-restored-1.json" \
  && note "content matches the source (before the users are defined)" || note "CONTENT DIFFERS"
note "sign in as musterd before the users are defined (expected to fail):"
rc=0; printf '%s\n' "SELECT count() FROM task GROUP ALL;" | sql musterd muster main || rc=$?
note "exit=$rc"

say "3b. Define the three users again as root, from their password files"
sql root muster main < "$SCRATCH/define-users.surql" >/dev/null; note "exit=$?"
for u in musterd muster_admin muster_backup; do
  note "sign in as $u:"
  printf '%s\n' "SELECT count() AS tasks FROM task GROUP ALL;" | sql "$u" muster main
done
content > "$SCRATCH/content-restored.json"; cmp -s "$SCRATCH/content-src.json" "$SCRATCH/content-restored.json" \
  && note "content matches the source" || note "CONTENT DIFFERS"

say "3c. After the restore: writes and refusals as the roles should behave"
note "musterd (EDITOR) tries to define a user (expected: refused):"
rc=0; printf '%s\n' "DEFINE USER x ON DATABASE PASSWORD 'x' ROLES VIEWER;" | sql musterd muster main || rc=$?
note "exit=$rc"
note "muster_backup exports again (the hourly job resumes):"
rc=0; dump muster_backup muster main false "$SCRATCH/restored-viewer-nousers.surql" || rc=$?
note "exit=$rc"
cmp -s "$SCRATCH/viewer-nousers.surql" "$SCRATCH/restored-viewer-nousers.surql" \
  && note "the restored database exports byte for byte the same file" || note "EXPORT DIFFERS"
stop_server

# --- 4. which role surreal import needs ------------------------------------------------------
say "4. Which role surreal import needs: one database per role, the same users in each"
start_server "$SCRATCH/roles"
for d in role_root role_owner role_editor role_viewer role_editor_sql role_viewer_sql; do
  printf '%s\n' "DEFINE DATABASE $d;" | sql root muster - >/dev/null
  sql root muster "$d" < "$SCRATCH/define-users.surql" >/dev/null
done
note "import --users false as root:"
rc=0; load root muster role_root "$SCRATCH/viewer-nousers.surql" || rc=$?; note "exit=$rc"
note "import --users false as muster_admin (OWNER):"
rc=0; load muster_admin muster role_owner "$SCRATCH/viewer-nousers.surql" || rc=$?; note "exit=$rc"
note "import --users false as musterd (EDITOR):"
rc=0; load musterd muster role_editor "$SCRATCH/viewer-nousers.surql" || rc=$?; note "exit=$rc"
note "import --users false as muster_backup (VIEWER):"
rc=0; load muster_backup muster role_viewer "$SCRATCH/viewer-nousers.surql" || rc=$?; note "exit=$rc"
note "rows in the databases that imported (root):"
for d in role_root role_owner; do
  printf '%s\n' "SELECT count() AS tasks FROM task GROUP ALL;" | sql root muster "$d"
done
note "the same file run statement by statement as musterd, through surreal sql (no /import route):"
rc=0; sql musterd muster role_editor_sql < "$SCRATCH/viewer-nousers.surql" >"$SCRATCH/editor-sql.out" 2>&1 || rc=$?
note "exit=$rc; errors in output: $(grep -c -i 'error' "$SCRATCH/editor-sql.out")"
printf '%s\n' "SELECT count() AS tasks FROM task GROUP ALL;" | sql root muster role_editor_sql
note "the same file as muster_backup, through surreal sql:"
rc=0; sql muster_backup muster role_viewer_sql < "$SCRATCH/viewer-nousers.surql" >"$SCRATCH/viewer-sql.out" 2>&1 || rc=$?
note "exit=$rc; IAM errors in output: $(grep -c 'IAM error' "$SCRATCH/viewer-sql.out")"
stop_server

# --- 5. the sketch's setup line, and ws:// on a plain server (no capability flags) ---------------
say "5. data-model.md's setup line: as one request, one statement per request, and two variants, on a plain server"
start_server "$SCRATCH/plain"
note "as written, one request (the whole line):"
rc=0; printf '%s\n' 'DEFINE NAMESPACE sketch_a; USE NS sketch_a; DEFINE DATABASE main; USE DB main;' | sql root - - >/dev/null 2>&1 || rc=$?
note "exit=$rc"
note "one statement per request: the session's default database main is created by the request after USE NS, so DEFINE DATABASE main is refused"
rc=0; printf '%s\n' 'DEFINE NAMESPACE sketch_a2;' 'USE NS sketch_a2;' 'DEFINE DATABASE main;' | sql root - - >/dev/null 2>&1 || rc=$?
note "exit=$rc"
note "variant 1: one statement per request, DEFINE DATABASE IF NOT EXISTS main:"
rc=0; printf '%s\n' 'DEFINE NAMESPACE sketch_b;' 'USE NS sketch_b;' 'DEFINE DATABASE IF NOT EXISTS main;' \
  | sql root - - || rc=$?
note "exit=$rc"
note "variant 2: no USE NS, the namespace given on the command line:"
rc=0; printf '%s\n' 'DEFINE NAMESPACE sketch_c;' | sql root - - >/dev/null || rc=$?
rc2=0; printf '%s\n' 'DEFINE DATABASE main;' | sql root sketch_c - || rc2=$?
note "DEFINE DATABASE main after DEFINE NAMESPACE alone: exit=$rc2 (DEFINE NAMESPACE exit=$rc)"

say "6. ws:// export and import on the plain server, as root"
load root muster main "$SCRATCH/viewer-nousers.surql" >/dev/null 2>&1; note "http import exit=$?"
rc=0; dump root muster main false "$SCRATCH/plain-ws.surql" "ws://127.0.0.1:$PORT" || rc=$?
note "ws export exit=$rc"; rm -f "$SCRATCH/plain-ws.surql"
rc=0; load root muster wsimport "$SCRATCH/viewer-nousers.surql" "ws://127.0.0.1:$PORT" || rc=$?
note "ws import exit=$rc"
stop_server

say "done"
