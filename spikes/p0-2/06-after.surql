-- Read in a new session, after the transactions above have finished.
LET $q = 'relay'; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
LET $q = 'retire'; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
LET $q = 'deploy'; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
LET $q = 'recovered'; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
LET $q = 'restored'; SELECT id, title FROM task WHERE title @1@ $q OR body @2@ $q;
