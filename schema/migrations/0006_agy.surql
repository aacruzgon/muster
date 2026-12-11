-- The Antigravity agent kind (GitHub #205; docs/data-model.md, "The agy kind"): an agent's
-- kind may be agy, for an Antigravity session or worker, which rex-agent recorded as other
-- before.
--
-- Checked on 4.0.1 with rows in agent: kind only widens, as in 0005_agents.surql, so the
-- ALTER's check of the stored kinds finishes with no failure, lists kind as guaranteed, and
-- needs no named migration; a second run of the file changes nothing.

ALTER FIELD kind ON agent TYPE 'claude' | 'codex' | 'agy' | 'human' | 'other';
