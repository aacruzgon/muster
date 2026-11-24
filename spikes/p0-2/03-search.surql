-- Stemming: what the analyzer produces, then what each query finds.
RETURN search::analyze('words', 'running runs ran runner deploy deployed deployment relay');
LET $q = 'run'; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
LET $q = 'runs'; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
LET $q = 'ran'; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
LET $q = 'runners'; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
LET $q = 'deployment'; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
-- A term in both fields (relay: task 1 has it in title and body, task 3 in title only).
LET $q = 'relay'; SELECT id, title, body FROM task WHERE title @1@ $q OR body @2@ $q;
-- A term in one field each (deploy: task 1 title, task 2 body).
LET $q = 'deploy'; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
-- Empty and blank queries.
LET $q = ''; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
LET $q = '   '; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
LET $q = 'the'; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
-- The note index, and a note reaching its task.
LET $q = 'packets'; SELECT id, task, body FROM note WHERE body @1@ $q;
LET $q = 'packets'; SELECT VALUE task FROM note WHERE body @1@ $q;
-- The plan: both task indexes are used.
LET $q = 'relay'; EXPLAIN SELECT id FROM task WHERE title @1@ $q OR body @2@ $q;
