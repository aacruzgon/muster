-- Transaction 2: update task 3 and read in the same transaction, then cancel.
BEGIN TRANSACTION; UPDATE task:['uwb', 3] SET title = 'Recovered', body = 'Service restored.'; LET $q = 'recovered'; SELECT id FROM task WHERE title @1@ $q OR body @2@ $q; LET $q = 'relay'; SELECT id FROM task WHERE title @1@ $q OR body @2@ $q; CANCEL TRANSACTION;
