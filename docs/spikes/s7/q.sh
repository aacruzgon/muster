#!/bin/sh
# q.sh PORT PASS: SurrealQL from stdin, one line per statement: status, time, result (cut).
"$(dirname "$0")/sq.sh" "$1" "$2" | python3 -c '
import json,sys
d=json.load(sys.stdin)
if not isinstance(d,list): print(d); sys.exit()
for r in d: print(r["status"], r.get("time"), json.dumps(r["result"])[:400])'
