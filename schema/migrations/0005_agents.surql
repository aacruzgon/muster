-- Neutral agent names (roadmap K12; ADR 0007; docs/data-model.md, "The agents migration"): an
-- agent records the launcher that started it and its run there, in place of its
-- rex_agent_run, and its kind may be other.
--
-- Checked on 4.0.1 with rows in agent:
-- - widening kind's literal type needs no named migration: the ALTER starts a verification
--   of the stored kinds, which finishes with no failure and lists kind as guaranteed;
-- - a row's rex_agent_run is copied while the field is still defined, so the run of every
--   worker rex-agent spawned is kept, with rex-agent as its launcher; a row that has a run
--   already keeps it, so a second run of the file changes nothing;
-- - once the field is removed, 4.0.1 already leaves a stored rex_agent_run out of reads and
--   exports; it is unset on every row as well, as 0004_notices.surql does for address, so no
--   row keeps an undeclared key for a later export to carry and an import to refuse.

-- agent: what runs behind the id, and what started it
DEFINE FIELD IF NOT EXISTS launcher ON agent TYPE option<string>;  -- 'rex-agent', 'muster-run', or another launcher's own name
DEFINE FIELD IF NOT EXISTS run      ON agent TYPE option<string>;  -- the launcher's id for the run, such as a rex-agent run's name
UPDATE agent SET launcher = 'rex-agent', run = rex_agent_run
  WHERE rex_agent_run != NONE AND run = NONE RETURN NONE;
-- muster: next request
REMOVE FIELD IF EXISTS rex_agent_run ON agent;
-- muster: next request
UPDATE agent UNSET rex_agent_run RETURN NONE;
ALTER FIELD kind ON agent TYPE 'claude' | 'codex' | 'human' | 'other';
