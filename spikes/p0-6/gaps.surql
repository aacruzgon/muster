-- gaps: probes run against the sketch as written, before schema.surql is applied
USE NS muster; USE DB main;
CREATE task:['uwb', 1] SET project = project:uwb, title = 'first task';
CREATE task:['uwb', 2] SET project = project:uwb, title = 'second task';
-- event: SCHEMAFULL, and the sketch declares no fields for it
CREATE event SET verb = 'create';
-- note: the sketch never declares the table; DEFINE INDEX note_text creates it
CREATE note SET task = task:['uwb', 1], kind = 'progress', body = 'a note the sketch does not type';
-- relates_to and duplicates: never declared; RELATE creates them
RELATE task:['uwb', 1]->relates_to->task:['uwb', 2];
RELATE task:['uwb', 1]->duplicates->task:['uwb', 2];
-- IF NOT EXISTS does not convert a table the sketch created schemaless (OVERWRITE does, in schema.surql)
DEFINE TABLE IF NOT EXISTS note SCHEMAFULL;
-- the table kinds
INFO FOR DB;
-- remove the probe rows, so the fixed schema starts from the same state as a fresh database
DELETE relates_to; DELETE duplicates; DELETE note; DELETE event;
DELETE task:['uwb', 1]; DELETE task:['uwb', 2];
