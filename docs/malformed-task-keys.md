# Malformed task keys

A task's record is `task:[project, number]`, and Muster writes no other: only SQL run by hand can make a record with another key. `ready` and `claim --next` pass such records over, but across every project they read a page at a time (200 and 50) and go on from the last task on it, so a whole page of bad records, one after another in `ready`'s order, ends the call in exit 6. The `detail` says how many the page held and names the first five by their ids, such as `task:['uwb', 'x']`, and `musterd` logs the same (`journalctl --user -u musterd`), for the notifier's start scan too, which then retries without end. `ready` and `claim` inside one project still work.

To remove them, start a backup first (`systemctl --user start muster-backup.service`), then open a root SQL shell on the PC, which needs `sudo` for root's password. The shell keeps a history of its lines in the directory it starts in, so this one starts in `/root`:

```sh
sudo sh -c 'cd /root && SURREAL_USER=root SURREAL_PASS="$(cat /etc/muster/root.pass)" /opt/muster/surreal-4.0.1 sql --endpoint http://127.0.0.1:8000 --auth-level root --namespace muster --database main'
```

Find every one of them, not just those the error named:

```sql
SELECT id FROM task WHERE !type::is_array(record::id(id)) OR array::len(record::id(id)) != 2 OR !type::is_string(record::id(id)[0]) OR !type::is_int(record::id(id)[1]);
```

Look at what it lists (`SELECT * FROM <id>;`): a record holding something worth keeping is made again with `muster create`. Then delete them, with the pointer the change feed keeps for one that was ever updated. The schema refuses every delete of a task (the event `no_task_delete`), so the guard comes off and goes back on in the same transaction, and no other session ever sees the table without it.

**Paste the whole line at once, from `BEGIN` to `COMMIT`.** The shell sends each line as a request of its own, so `BEGIN` on its own line does nothing, and the guard would come off for every session and stay off if you stopped there.

```sql
BEGIN; REMOVE EVENT no_task_delete ON task; DELETE task WHERE !type::is_array(record::id(id)) OR array::len(record::id(id)) != 2 OR !type::is_string(record::id(id)[0]) OR !type::is_int(record::id(id)[1]); DELETE background_change:['task']..['task', ..] WHERE (!type::is_array(record::id(id)[1]) OR array::len(record::id(id)[1]) != 2 OR !type::is_string(record::id(id)[1][0]) OR !type::is_int(record::id(id)[1][1])); DEFINE EVENT no_task_delete ON task WHEN $event = 'DELETE' THEN { THROW 'tasks are never deleted' }; COMMIT;
```

Keep the range on the pointer's delete, `['task']..['task', ..]`: `background_change` also holds 30 days of whole event copies, and a delete over the whole table loads them all into memory, enough to take SurrealDB past its limit.

Deleting a record deletes its links with it. Run the first query again, which must list nothing, and `muster doctor`, whose schema definitions check fails if the guard didn't come back as it was. If it reports `no_task_delete` missing, because the statements were run one by one and stopped part way, put the guard back:

```surql
DEFINE EVENT OVERWRITE no_task_delete ON task WHEN $event = 'DELETE' THEN { THROW 'tasks are never deleted' };
```

`crates/muster-store/tests/claim.rs` runs this page's `sql` and `surql` blocks against a real server, so CI runs the Rust tests when this page changes.
