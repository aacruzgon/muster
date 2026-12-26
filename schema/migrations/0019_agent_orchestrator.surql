-- Which agent orchestrates a worker: the Muster id (machine:name) of the agent that started it,
-- as the worker's launcher reports it (docs/data-model.md, "The agent orchestrator migration").
-- An agent recorded before this migration has none until it reports one, and none is guessed.
DEFINE FIELD IF NOT EXISTS orchestrator ON agent TYPE option<string>;
