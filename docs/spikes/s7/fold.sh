#!/bin/sh
# fold.sh DATASET PORT: the S7 single-statement candidate's schema on a scratch copy: each
# task's notes copied into `task.notes` (change feed off for the copy, restored after), then a
# full-text index on it, with the time of each step.
set -eu
D=$1; PORT=$2; P=$D/cfg/root.pass; cd $HOME/scratch/s7
q() { echo "$1" | ./q.sh $PORT $P; }
q "DEFINE TABLE OVERWRITE task TYPE NORMAL SCHEMAFULL PERMISSIONS NONE; DEFINE FIELD OVERWRITE notes ON task TYPE option<array<string>>; DEFINE FIELD OVERWRITE notes.* ON task TYPE string;"
s=$(date +%s.%N)
for p in $(echo "SELECT VALUE record::id(id) FROM project;" | ./sq.sh $PORT $P | python3 -c 'import json,sys; print(" ".join(json.load(sys.stdin)[0]["result"]))'); do
  q "FOR \$n IN (SELECT task, body FROM note WHERE task > task:['$p', 0] AND task < task:['$p', 4294967296]) { UPDATE \$n.task SET notes = array::append(notes ?? [], \$n.body) RETURN NONE; };" | grep -v "^OK" || true
done
e=$(date +%s.%N); echo "notes copied: $(echo "$e - $s" | bc) s"
q "DEFINE TABLE OVERWRITE task TYPE NORMAL SCHEMAFULL CHANGEFEED 30d PERMISSIONS NONE;"
q "SELECT math::sum(array::len(notes ?? [])) AS n FROM task GROUP ALL; SELECT count() FROM note GROUP ALL;"
s=$(date +%s.%N)
q "DEFINE INDEX task_notes ON task FIELDS notes FULLTEXT ANALYZER words BM25;"
e=$(date +%s.%N); echo "task_notes built: $(echo "$e - $s" | bc) s"
