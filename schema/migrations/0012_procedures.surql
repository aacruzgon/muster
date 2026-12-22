-- Procedures (ADR 0010). Define decisions first: existing task rows need no backfill.
DEFINE FIELD IF NOT EXISTS decisions ON task TYPE option<array<{
  n: int, question: string, options: array<string>, to: string, by: string, at: datetime,
  answer: option<string>, answered_by: option<string>, answered_at: option<datetime>
}>> ASSERT $value = NONE OR array::len($value) <= 20;

DEFINE TABLE IF NOT EXISTS procedure SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS project ON procedure TYPE record<project>;
DEFINE FIELD IF NOT EXISTS name ON procedure TYPE string;
DEFINE FIELD IF NOT EXISTS version ON procedure TYPE int ASSERT $value >= 1;
DEFINE FIELD IF NOT EXISTS definition ON procedure TYPE object FLEXIBLE;
DEFINE FIELD IF NOT EXISTS defined_by ON procedure TYPE string;
DEFINE FIELD IF NOT EXISTS defined_at ON procedure TYPE datetime;
DEFINE EVENT IF NOT EXISTS procedure_immutable ON procedure
  WHEN $event = 'UPDATE' OR $event = 'DELETE' THEN { THROW 'procedures are never changed' };

DEFINE FIELD IF NOT EXISTS procedure ON task TYPE option<object> FLEXIBLE;
DEFINE FIELD IF NOT EXISTS serves ON task TYPE option<{ task: record<task>, step: string, round: int }>;

-- muster: next request
ALTER FIELD verb ON event TYPE 'created' | 'edited' | 'claimed' | 'revived' | 'released'
  | 'expired' | 'closed' | 'blocked' | 'unblocked' | 'reopened' | 'deferred' | 'linked'
  | 'unlinked' | 'note_added' | 'procedure_started' | 'step_reported' | 'step_passed'
  | 'step_failed' | 'step_reset' | 'step_breached' | 'procedure_detached' | 'procedure_ended'
  | 'decision_raised' | 'decision_answered';
ALTER FIELD kind ON notice TYPE 'lease_expiring' | 'taken_back' | 'expired' | 'note_added'
  | 'ready' | 'blocked' | 'closed' | 'claimed' | 'health' | 'step' | 'decision' | 'answered' | 'sent_back';
ALTER FIELD notices ON subscription TYPE set<'ready' | 'blocked' | 'closed' | 'expired'
  | 'claimed' | 'health' | 'step' | 'decision'>;

-- Keep the newest event in each set used by verify, as well as the two events kept by 0003.
DEFINE EVENT OVERWRITE append_only ON event
  WHEN $event = 'UPDATE' OR ($event = 'DELETE' AND !(
    $before.at < event_archive:run.cutoff
    AND event_archive:run.cutoff <= time::now() - 365d
    AND event_archive:run.cutoff > time::now() - 365d - 1m
    AND ($before.task = NONE OR (
      (SELECT VALUE id FROM event WHERE task = $before.task
        AND (task_rev > $before.task_rev
          OR (task_rev = $before.task_rev AND task_seq > $before.task_seq)) LIMIT 1) != []
      AND ($before.verb NOT IN ['created', 'claimed', 'revived', 'released', 'expired',
          'closed', 'blocked', 'unblocked', 'reopened']
        OR (SELECT VALUE id FROM event WHERE task = $before.task
          AND verb IN ['created', 'claimed', 'revived', 'released', 'expired', 'closed',
            'blocked', 'unblocked', 'reopened']
          AND (task_rev > $before.task_rev
            OR (task_rev = $before.task_rev AND task_seq > $before.task_seq)) LIMIT 1) != [])
      AND ($before.verb NOT IN ['procedure_started', 'step_reported', 'step_passed', 'step_failed', 'step_reset', 'step_breached', 'procedure_detached', 'procedure_ended']
        OR (SELECT VALUE id FROM event WHERE task = $before.task
          AND verb IN ['procedure_started', 'step_reported', 'step_passed', 'step_failed', 'step_reset', 'step_breached', 'procedure_detached', 'procedure_ended']
          AND (task_rev > $before.task_rev
            OR (task_rev = $before.task_rev AND task_seq > $before.task_seq)) LIMIT 1) != [])
      AND ($before.verb NOT IN ['decision_raised', 'decision_answered']
        OR (SELECT VALUE id FROM event WHERE task = $before.task
          AND verb IN ['decision_raised', 'decision_answered']
          AND (task_rev > $before.task_rev
            OR (task_rev = $before.task_rev AND task_seq > $before.task_seq)) LIMIT 1) != [])
    ))
  ))
  THEN { THROW 'events are append-only' };

-- muster: next request
DEFINE INDEX IF NOT EXISTS task_run ON task FIELDS project, procedure.name, procedure.step;

-- A claim ending on the old round must conflict with the write that voids it.
DEFINE INDEX IF NOT EXISTS task_serves ON task FIELDS serves.task, serves.step, serves.round;
DEFINE EVENT IF NOT EXISTS void_spawn_round ON task
  WHEN $event = 'UPDATE' AND $before.procedure.awaits != NONE AND $before.procedure.ended = NONE
    AND ($after.procedure.awaits != $before.procedure.awaits OR $after.procedure.ended != NONE
      OR $after.procedure.step != $before.procedure.step OR $after.procedure.round != $before.procedure.round)
  THEN {
    UPDATE task SET rev += 1 WHERE serves.task = $before.id
      AND serves.step = $before.procedure.step AND serves.round = $before.procedure.round RETURN NONE
  };
