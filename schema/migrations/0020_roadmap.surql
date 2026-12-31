-- A project's roadmap (docs/data-model.md, "The roadmap migration"; ADR 0013): the root epic
-- each project names, and a task's place among those under the same epic. A project and a task
-- from before this migration have neither, and none is guessed for them. musterd keeps the rules
-- a field can't: the root is one of the project's epics and has no parent, and a task with a
-- rank has one.
DEFINE FIELD IF NOT EXISTS roadmap ON project TYPE option<record<task>>;
DEFINE FIELD IF NOT EXISTS rank ON task TYPE option<string>
  ASSERT $value = NONE OR (string::len($value) >= 1 AND string::len($value) <= 128);

-- A change to the plan is an event, and one opt-in notice for each write.
ALTER FIELD verb ON event TYPE 'created' | 'edited' | 'claimed' | 'revived' | 'released'
  | 'expired' | 'closed' | 'blocked' | 'unblocked' | 'reopened' | 'deferred' | 'linked'
  | 'unlinked' | 'note_added' | 'procedure_started' | 'step_reported' | 'step_passed'
  | 'step_failed' | 'step_reset' | 'step_breached' | 'procedure_detached' | 'procedure_ended'
  | 'decision_raised' | 'decision_answered' | 'placed';
ALTER FIELD kind ON notice TYPE 'lease_expiring' | 'taken_back' | 'expired' | 'note_added'
  | 'ready' | 'blocked' | 'closed' | 'claimed' | 'health' | 'step' | 'decision' | 'answered'
  | 'sent_back' | 'plan';
ALTER FIELD notices ON subscription TYPE set<'ready' | 'blocked' | 'closed' | 'expired'
  | 'claimed' | 'health' | 'step' | 'decision' | 'plan'>;
