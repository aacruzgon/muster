-- task_status_first in ready's order (GitHub #102; docs/data-model.md, "The task status
-- index"): status, then priority, then created_at, so that a status's prefix is read in the
-- order `ready` and `claim --next` sort by, with the record id last as the index's own tie-break.
-- Across every project, SurrealDB 4.0.1 then stops reading a status after the page instead of
-- reading and sorting every live task. No query read the old definition's project column:
-- every use of task_status_first seeks a status's prefix alone.
--
-- OVERWRITE rebuilds the index, so a second run of the file rebuilds it to the same definition.
-- musterd is stopped while a migration runs, so the build holds no writer up.
DEFINE INDEX OVERWRITE task_status_first ON task FIELDS status, priority, created_at CONCURRENTLY;
