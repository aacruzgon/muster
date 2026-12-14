#!/bin/sh
# sq.sh PORT PASSFILE_OR_PASS: SurrealQL from stdin over HTTP /sql, ns muster db main.
P=$1; PASS=$2; [ -f "$PASS" ] && PASS=$(cat $PASS)
curl -s -X POST -u "root:$PASS" -H "surreal-ns: muster" -H "surreal-db: main" -H "Accept: application/json" --data-binary @- http://127.0.0.1:$P/sql
