-- Background readers need normal events and import boundaries, never quiet history or
-- whole task records. These writes share the original commit's versionstamp. An
-- import's marker names its new projects; an event's mirror is removed on archive.
DEFINE TABLE IF NOT EXISTS background_change SCHEMAFULL CHANGEFEED 30d;
DEFINE FIELD IF NOT EXISTS projects ON background_change TYPE array<string> DEFAULT [];
DEFINE FIELD IF NOT EXISTS entry ON background_change TYPE option<object> FLEXIBLE;
DEFINE FIELD IF NOT EXISTS legacy ON background_change TYPE option<bool>;
DEFINE FIELD IF NOT EXISTS prefix_end ON background_change TYPE option<int>;
DEFINE FIELD IF NOT EXISTS task ON background_change TYPE option<record<task>>;
DEFINE FIELD IF NOT EXISTS revision ON background_change TYPE option<u32>;
DEFINE FIELD IF NOT EXISTS lease_until ON background_change TYPE option<datetime>;

-- The migration runner fills this finite prefix from the original event feed, retaining
-- commit stamps. Legacy imports become project markers too; task-only legacy commits need
-- no recovery work. The live reader enforces the original feed's 30-day retention.
DEFINE TABLE IF NOT EXISTS background_legacy SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS stamp ON background_legacy TYPE int;
DEFINE FIELD IF NOT EXISTS changes ON background_legacy TYPE array<object> FLEXIBLE;
DEFINE FIELD IF NOT EXISTS projects ON background_legacy TYPE array<string>;
DEFINE INDEX IF NOT EXISTS legacy_stamp ON background_legacy FIELDS stamp UNIQUE;

-- Renewing a lease writes no event. Keep a small pointer per updated task, so even those
-- commits advance the notifier's cursor and its lag accounting. Imported tasks are created,
-- not updated, so the import's task records do not become thousands of feed pointers.
DEFINE EVENT IF NOT EXISTS background_task ON task
  WHEN $event = 'UPDATE'
  THEN { UPSERT type::record('background_change', ['task', record::id($after.id)])
    SET task = $after.id, revision = $after.rev, lease_until = $after.claim.lease_until
    RETURN NONE; };

DEFINE EVENT IF NOT EXISTS background_event ON event
  WHEN $event = 'CREATE' AND $after.after.imported != true
  THEN { CREATE type::record('background_change', ['event', record::id($after.id)])
    SET entry = $after RETURN NONE; };

DEFINE EVENT IF NOT EXISTS background_archive ON event
  WHEN $event = 'DELETE'
  THEN { DELETE type::record('background_change', ['event', record::id($before.id)]) RETURN NONE; };
