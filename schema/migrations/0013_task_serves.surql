-- The tasks a run's steps spawned, sought by the task they serve. A run names only the one it
-- awaits, so once a round is void nothing else leads to its task: an auditor's late report,
-- which presents that task's claim token, has to find it (docs/procedures.md, "Heads and
-- authors").
DEFINE INDEX IF NOT EXISTS task_serves ON task FIELDS serves.task;
