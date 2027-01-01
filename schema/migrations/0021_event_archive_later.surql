-- What the archive's delete of events may take, checked without reading the event table
-- (docs/data-model.md, "Database guards"; docs/backup-and-recovery.md, "Event retention").
--
-- append_only asked, for each deleted event, whether its task has a later one. 4.0.1 answers that
-- by reading the table: its planner seeks no index for a value it learns only as the event runs.
-- With 2,000,000 events, a delete of three took 10 seconds, and the archive deletes 500 at once.
-- So the archive names, in the record event_archive:[project, number] of each task, the events of
-- it that stay, and the guard reads those by their ids. It trusts none of them: each counts only
-- if it is there, is the task's, is later and is of the kind asked for. Like event_archive:run,
-- these records are written and removed in the delete's own transaction.
--
-- It filters the list, [WHERE ...], and doesn't SELECT from it: with a SELECT from a list in a
-- table's event, a large transaction on 4.0.1 keeps memory reserved for each of its statements, a
-- create too, until it ends: about 13.6 MiB each, the least its source reserves for a query that
-- needs any (4 MiB, and nine spill buffers of 1 MiB and 64 KiB). That it keeps it so long was
-- seen and not explained. An import at its limits then passed the 2 GiB that all queries share,
-- and waited a second at each statement after. Without the record the list is NONE, which a
-- filter would leave NONE, so it is read as empty.
DEFINE FIELD IF NOT EXISTS later ON event_archive TYPE option<array<record<event>>>;

-- never updated; deleted only by the archive, and only an event older than its cut-off, which is
-- itself past the 365-day retention by SurrealDB's clock, by less than a minute (0003). Never a
-- task's newest event (highest task_rev, then task_seq), nor its newest event of a verb that
-- records its status, its procedure run, its decisions or, new here, its place in the plan
-- (muster_core::EventVerb::records_status, records_run, records_decisions and records_place).
-- The retention must equal the archive's (muster_store::EVENT_RETENTION): a change to one changes
-- both, in one migration.
DEFINE EVENT OVERWRITE append_only ON event
  WHEN $event = 'UPDATE' OR ($event = 'DELETE' AND !(
    $before.at < event_archive:run.cutoff
    AND event_archive:run.cutoff <= time::now() - 365d
    AND event_archive:run.cutoff > time::now() - 365d - 1m
    AND ($before.task = NONE OR (
      (type::record('event_archive', record::id($before.task)).later ?? [])
        [WHERE task = $before.task
        AND (task_rev > $before.task_rev
          OR (task_rev = $before.task_rev AND task_seq > $before.task_seq))] != []
      AND ($before.verb NOT IN ['created', 'claimed', 'revived', 'released', 'expired',
          'closed', 'blocked', 'unblocked', 'reopened']
        OR (type::record('event_archive', record::id($before.task)).later ?? [])
          [WHERE task = $before.task
          AND verb IN ['created', 'claimed', 'revived', 'released', 'expired', 'closed',
            'blocked', 'unblocked', 'reopened']
          AND (task_rev > $before.task_rev
            OR (task_rev = $before.task_rev AND task_seq > $before.task_seq))] != [])
      AND ($before.verb NOT IN ['procedure_started', 'step_reported', 'step_passed',
          'step_failed', 'step_reset', 'step_breached', 'procedure_detached', 'procedure_ended']
        OR (type::record('event_archive', record::id($before.task)).later ?? [])
          [WHERE task = $before.task
          AND verb IN ['procedure_started', 'step_reported', 'step_passed', 'step_failed',
            'step_reset', 'step_breached', 'procedure_detached', 'procedure_ended']
          AND (task_rev > $before.task_rev
            OR (task_rev = $before.task_rev AND task_seq > $before.task_seq))] != [])
      AND ($before.verb NOT IN ['decision_raised', 'decision_answered']
        OR (type::record('event_archive', record::id($before.task)).later ?? [])
          [WHERE task = $before.task
          AND verb IN ['decision_raised', 'decision_answered']
          AND (task_rev > $before.task_rev
            OR (task_rev = $before.task_rev AND task_seq > $before.task_seq))] != [])
      AND ($before.verb NOT IN ['placed']
        OR (type::record('event_archive', record::id($before.task)).later ?? [])
          [WHERE task = $before.task
          AND verb IN ['placed']
          AND (task_rev > $before.task_rev
            OR (task_rev = $before.task_rev AND task_seq > $before.task_seq))] != [])
    ))
  ))
  THEN { THROW 'events are append-only' };
