-- writes: constraint checks on the fixed schema. Each ERR is a refusal the schema must make.
USE NS muster; USE DB main;
-- title bounds (string::len, 1 to 200)
CREATE task:['uwb', 1] SET project = project:uwb, title = 'first task';
CREATE task:['uwb', 2] SET project = project:uwb, title = '';
CREATE task:['uwb', 3] SET project = project:uwb, title = string::repeat('x', 201);
CREATE task:['uwb', 4] SET project = project:uwb, title = string::repeat('x', 200);
-- enums
CREATE task:['uwb', 5] SET project = project:uwb, title = 't', kind = 'feature';
CREATE task:['uwb', 6] SET project = project:uwb, title = 't', status = 'closed';
CREATE task:['uwb', 7] SET project = project:uwb, title = 't', status = 'done';
-- u8 priority: 0 to 255 by type, at most 4 by ASSERT
CREATE task:['uwb', 8] SET project = project:uwb, title = 't', priority = 4;
CREATE task:['uwb', 9] SET project = project:uwb, title = 't', priority = 5;
CREATE task:['uwb', 10] SET project = project:uwb, title = 't', priority = 256;
CREATE task:['uwb', 11] SET project = project:uwb, title = 't', priority = -1;
CREATE task:['uwb', 12] SET project = project:uwb, title = 't', priority = 2.5;
CREATE task:['uwb', 13] SET project = project:uwb, title = 't', priority = '2';
-- claim: u32 epoch, a 64-character token, required sub-fields, no unknown keys
CREATE task:['uwb', 14] SET project = project:uwb, title = 't', status = 'in_progress', claim = { agent: 'mac:w-build-3', token: string::repeat('a', 64), epoch: 1, claimed_at: time::now(), lease_until: time::now() + 15m }, claim_epoch = 1;
CREATE task:['uwb', 15] SET project = project:uwb, title = 't', claim = { agent: 'a', token: string::repeat('a', 64), epoch: -1, claimed_at: time::now(), lease_until: time::now() };
CREATE task:['uwb', 16] SET project = project:uwb, title = 't', claim = { agent: 'a', token: string::repeat('a', 64), epoch: 4294967296, claimed_at: time::now(), lease_until: time::now() };
CREATE task:['uwb', 17] SET project = project:uwb, title = 't', claim = { agent: 'a', token: string::repeat('a', 64), epoch: 4294967295, claimed_at: time::now(), lease_until: time::now() };
CREATE task:['uwb', 18] SET project = project:uwb, title = 't', claim = { agent: 'a', token: string::repeat('a', 63), epoch: 1, claimed_at: time::now(), lease_until: time::now() };
CREATE task:['uwb', 19] SET project = project:uwb, title = 't', claim = { agent: 'a', token: string::repeat('a', 64), epoch: 1, claimed_at: time::now(), lease_until: time::now(), extra: 1 };
CREATE task:['uwb', 20] SET project = project:uwb, title = 't', claim = { agent: 'a', token: string::repeat('a', 64), epoch: 1, claimed_at: time::now() };
CREATE task:['uwb', 30] SET project = project:uwb, title = 't', last_claim = { agent: 'a', token: string::repeat('a', 64), epoch: 1, ended: 'stolen' };
CREATE task:['uwb', 31] SET project = project:uwb, title = 't', last_claim = { agent: 'a', token: string::repeat('a', 64), epoch: 1, ended: 'expired' };
-- set<string> dedupes, array<string> keeps duplicates
CREATE task:['uwb', 21] SET project = project:uwb, title = 't', labels = ['a', 'b', 'a'], acceptance = ['x', 'x'];
CREATE task:['uwb', 22] SET project = project:uwb, title = 't', labels = ['a', 1];
-- enums inside option objects
CREATE task:['uwb', 24] SET project = project:uwb, title = 't', blocked = { reason: 'r', on: 'robot', since: time::now() };
CREATE task:['uwb', 25] SET project = project:uwb, title = 't', outcome = 'closed';
CREATE task:['uwb', 26] SET project = project:uwb, title = 't', status = 'blocked', blocked = { reason: 'r', on: 'person', since: time::now() };
-- defaults; VALUE overrides the client's timestamps; READONLY refuses a change
CREATE task:['uwb', 27] SET project = project:uwb, title = 't', created_at = d'2000-01-01T00:00:00Z', updated_at = d'2000-01-01T00:00:00Z';
SELECT rev, claim_epoch, priority, labels, body, kind, status, created_at, updated_at FROM task:['uwb', 27];
UPDATE task:['uwb', 27] SET created_at = time::now();
UPDATE task:['uwb', 27] SET rev = 2;
-- record<project>
CREATE task:['uwb', 28] SET title = 't';
CREATE task:['uwb', 29] SET project = agent:['mac', 'x'], title = 't';
-- edges: UNIQUE pairs, one parent, ENFORCED endpoints, and FROM/TO task
RELATE task:['uwb', 1]->blocks->task:['uwb', 8];
RELATE task:['uwb', 1]->blocks->task:['uwb', 8];
RELATE task:['uwb', 1]->blocks->task:['uwb', 999];
RELATE project:uwb->blocks->task:['uwb', 8];
RELATE task:['uwb', 4]->blocks->task:['uwb', 4];
RELATE task:['uwb', 8]->parent_of->task:['uwb', 1];
RELATE task:['uwb', 6]->parent_of->task:['uwb', 1];
-- F4: relates_to and duplicates behave like blocks
RELATE task:['uwb', 6]->relates_to->task:['uwb', 1];
RELATE task:['uwb', 6]->relates_to->task:['uwb', 1];
RELATE task:['uwb', 1]->duplicates->task:['uwb', 8];
RELATE task:['uwb', 1]->duplicates->task:['uwb', 999];
-- F2: event takes the named fields; a missing required field or a non-object before is refused
CREATE event SET actor = 'mac:alancruz-ad', machine = 'mac', verb = 'claim', before = NONE, after = { id: "task:['uwb', 1]", status: 'in_progress', claim: { agent: 'mac:alancruz-ad', epoch: 1 } };
CREATE event SET verb = 'create';
CREATE event SET actor = 'mac:alancruz-ad', machine = 'mac', verb = 'x', before = 5;
-- F3: note takes task, kind and body; the full-text index reads body
CREATE note SET task = task:['uwb', 1], kind = 'progress', body = 'first progress note';
CREATE note SET task = task:['uwb', 1], kind = 'gossip', body = 'x';
SELECT id, kind FROM note WHERE body @1@ 'progress';
-- F2 reason: a plain object in a SCHEMAFULL table refuses every key inside it; FLEXIBLE accepts them
DEFINE TABLE objtest SCHEMAFULL;
DEFINE FIELD plain ON objtest TYPE option<object>;
DEFINE FIELD flex ON objtest TYPE option<object> FLEXIBLE;
CREATE objtest:1 SET plain = { a: 1 };
CREATE objtest:2 SET flex = { a: 1, b: { deep: [1, 2] } };
-- full-text on title and body, and the composite index
SELECT id FROM task WHERE title @1@ 'first' OR body @2@ 'first';
EXPLAIN SELECT id FROM task WHERE project = project:uwb AND status = 'open' ORDER BY priority;
