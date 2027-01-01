-- What people write on a task's pull request, kept as notes (docs/data-model.md, "The note
-- source migration"; docs/ci-events.md, "Phase 1b: comments from people"): two note kinds, and
-- one opt-in notice kind. Every set only widens, so every stored row still fits.
--
-- A note's `source` is what it was made from, such as the comment's link and the time of its
-- last edit. A note from before this migration has none, and none is guessed for it.
DEFINE FIELD IF NOT EXISTS source ON note TYPE option<string>
  ASSERT $value = NONE OR (string::len($value) >= 1 AND string::len($value) <= 300);
ALTER FIELD kind ON note TYPE 'progress' | 'finding' | 'question' | 'report' | 'comment' | 'outside';
ALTER FIELD kind ON notice TYPE 'lease_expiring' | 'taken_back' | 'expired' | 'note_added'
  | 'ready' | 'blocked' | 'closed' | 'claimed' | 'health' | 'step' | 'decision' | 'answered'
  | 'sent_back' | 'plan' | 'comment';
ALTER FIELD notices ON subscription TYPE set<'ready' | 'blocked' | 'closed' | 'expired'
  | 'claimed' | 'health' | 'step' | 'decision' | 'plan' | 'comment'>;

-- muster: next request
-- One note of each source on a task. A UNIQUE index doesn't compare NONE, so the notes with no
-- source are as many as before. `source` comes first so that this index never serves a read of
-- a task's notes, which note_task gives in commit order.
DEFINE INDEX IF NOT EXISTS note_source ON note FIELDS source, task UNIQUE CONCURRENTLY;
