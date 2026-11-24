-- readonly: BEGIN READ ONLY refuses every write; a plain transaction is the control
USE NS muster; USE DB main;
UPSERT task:['uwb', 1] SET project = project:uwb, title = 'first task';
BEGIN READ ONLY;
SELECT count() AS n FROM task GROUP ALL;
COMMIT;
BEGIN READ ONLY;
CREATE task:['uwb', 40] SET project = project:uwb, title = 'ro write';
COMMIT;
SELECT * FROM task:['uwb', 40];
BEGIN READ ONLY;
UPDATE task:['uwb', 1] SET title = 'changed under read only';
COMMIT;
BEGIN READ ONLY;
DELETE task:['uwb', 1];
COMMIT;
SELECT id, title FROM task:['uwb', 1];
BEGIN READ ONLY;
RELATE task:['uwb', 1]->relates_to->task:['uwb', 1];
COMMIT;
-- control: the same write in an ordinary transaction
BEGIN;
CREATE task:['uwb', 41] SET project = project:uwb, title = 'rw write';
COMMIT;
SELECT id, title FROM task:['uwb', 41];
