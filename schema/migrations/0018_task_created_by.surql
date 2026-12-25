-- Who created a task: the agent whose create it was, or whose report made a procedure step
-- create it (docs/data-model.md, "The task creator migration"). A task created before this
-- migration has none, and none is guessed for it.
DEFINE FIELD IF NOT EXISTS created_by ON task TYPE option<string> READONLY;
