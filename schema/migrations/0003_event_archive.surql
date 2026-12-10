-- The event archive's delete (roadmap B3; docs/backup-and-recovery.md, "Event retention";
-- docs/data-model.md, "Database guards").
--
-- event_archive:run holds the cut-off of the archive delete under way: the store's archive
-- writes it, deletes the archived events and removes it, all in one transaction, so it is
-- never committed. The cut-off is musterd's clock less the 365-day retention, taken once
-- before the delete.
DEFINE TABLE IF NOT EXISTS event_archive SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS cutoff ON event_archive TYPE datetime;  -- musterd's clock - 365d

-- never updated; deleted only by the archive, and only an event older than its cut-off, which
-- is itself older than the 365-day retention by SurrealDB's clock, and never a task's newest
-- event (highest task_rev, then task_seq). The retention below must equal the archive's
-- (muster_store::EVENT_RETENTION): a change to one changes both, in one migration.
DEFINE EVENT OVERWRITE append_only ON event
  WHEN $event = 'UPDATE' OR ($event = 'DELETE' AND !(
    $before.at < event_archive:run.cutoff
    AND event_archive:run.cutoff <= time::now() - 365d
    AND ($before.task = NONE OR (SELECT VALUE id FROM event WHERE task = $before.task
      AND (task_rev > $before.task_rev
        OR (task_rev = $before.task_rev AND task_seq > $before.task_seq)) LIMIT 1) != [])
  ))
  THEN { THROW 'events are append-only' };
