-- The notices (roadmap R4; ADR 0006; docs/notices.md; docs/data-model.md, "The notices
-- migration"): an agent's push target and read position, a subscription's agent in place of
-- its address, the subscriber kinds claimed and health, and the notice table, the inboxes.
--
-- Checked on 4.0.1 with rows in agent and subscription:
-- - a new required field on a table with rows needs MIGRATE EXISTING ROWS (inbox_read: 0);
-- - a transform reads only $value, so a subscription's agent is copied from its address with
--   an UPDATE while agent is optional, and made required after the address is gone;
-- - REMOVE FIELD leaves an entry in the table's migrations that is never guaranteed, since
--   its field no longer exists: the runner doesn't wait for it, and it comes before the
--   ALTER, which 4.0.1 would otherwise no longer list as guaranteed;
-- - the stored address is unset on every row, not only undeclared, so an export holds no
--   undeclared key, which an import refuses.

-- agent: its push target and its inbox's read position
DEFINE FIELD IF NOT EXISTS push       ON agent TYPE option<string>  -- 'rex' or 'webhook:<name>'; none: inbox only
  ASSERT $value = NONE OR $value = 'rex' OR string::starts_with($value, 'webhook:');
DEFINE FIELD IF NOT EXISTS inbox_read ON agent TYPE int DEFAULT 0
  MIGRATE EXISTING ROWS AS agent_inbox_read USING 0 FALLBACK 0;     -- the last notice it read; only moves forward

-- subscription:['mac:alancruz-ad', project:uwb], or [agent, NONE] for every project; address
-- gives way to agent, holding the same agent id
DEFINE FIELD IF NOT EXISTS agent ON subscription TYPE option<string>;
UPDATE subscription SET agent = address WHERE agent = NONE RETURN NONE;
-- muster: next request
REMOVE FIELD IF EXISTS address ON subscription;
-- muster: next request
UPDATE subscription UNSET address RETURN NONE;
ALTER FIELD agent ON subscription TYPE string
  MIGRATE EXISTING ROWS AS subscription_agent USING $value FALLBACK '';  -- 'mac:alancruz-ad', the agent that subscribed
ALTER FIELD notices ON subscription
  TYPE set<'ready' | 'blocked' | 'closed' | 'expired' | 'claimed' | 'health'>;

-- notice:['mac:w-build-3', 1843]: one agent's inbox is one key range, in number order; kept
-- 30 days. No change feed: the notifier writes it and nothing reads its changes.
DEFINE TABLE IF NOT EXISTS notice SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS agent      ON notice TYPE string;   -- the recipient, 'mac:w-build-3'
DEFINE FIELD IF NOT EXISTS kind       ON notice TYPE 'lease_expiring' | 'taken_back' | 'expired'
  | 'note_added' | 'ready' | 'blocked' | 'closed' | 'claimed' | 'health';
DEFINE FIELD IF NOT EXISTS task       ON notice TYPE option<record<task>>;   -- none only for health
DEFINE FIELD IF NOT EXISTS event      ON notice TYPE option<record<event>>;  -- none for lease_expiring, a deferral's or a no-cursor start's ready, and health
DEFINE FIELD IF NOT EXISTS source     ON notice TYPE string;   -- what it is about, which makes it written once
DEFINE FIELD IF NOT EXISTS health        ON notice TYPE option<object>;  -- health only
DEFINE FIELD IF NOT EXISTS health.check  ON notice TYPE string;   -- a DoctorCheck, 'notifier_lag'
DEFINE FIELD IF NOT EXISTS health.level  ON notice TYPE 'ok' | 'warn' | 'fail';
DEFINE FIELD IF NOT EXISTS health.was    ON notice TYPE 'ok' | 'warn' | 'fail';
DEFINE FIELD IF NOT EXISTS health.detail ON notice TYPE string;
DEFINE FIELD IF NOT EXISTS created_at ON notice TYPE datetime;  -- musterd's clock
-- the push it is owed (docs/notices.md, "Delivery guarantees"): set when it is written for an
-- agent with a push target, cleared once it is pushed or filtered out; a notifier that starts
-- retries every one still set, and gives up after 5 tries or 24 hours
DEFINE FIELD IF NOT EXISTS push_pending ON notice TYPE bool DEFAULT false;
DEFINE FIELD IF NOT EXISTS push_tries   ON notice TYPE int DEFAULT 0;            -- pushes of it that failed, timed out or were paused
DEFINE FIELD IF NOT EXISTS push_gave_up ON notice TYPE option<datetime>;         -- when the notifier gave up its push
-- muster: next request
DEFINE INDEX IF NOT EXISTS notice_once ON notice FIELDS agent, kind, task, source UNIQUE;  -- a repeated read writes no second notice
DEFINE INDEX IF NOT EXISTS notice_age  ON notice FIELDS created_at;
DEFINE INDEX IF NOT EXISTS notice_push ON notice FIELDS push_pending;   -- the pushes a starting notifier retries
DEFINE INDEX IF NOT EXISTS notice_gave_up ON notice FIELDS push_gave_up; -- muster doctor's pending_pushes

-- counter:notices, the next notice number, is written by the notifier alone: its first
-- write creates it.
