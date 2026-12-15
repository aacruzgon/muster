-- Background readers need normal events and import boundaries, never quiet history or
-- whole task records. These writes share the original commit's versionstamp. An
-- import's marker names its new projects; an event's mirror is removed on archive.
DEFINE TABLE IF NOT EXISTS background_change SCHEMAFULL CHANGEFEED 30d;
DEFINE FIELD IF NOT EXISTS projects ON background_change TYPE array<string> DEFAULT [];
DEFINE FIELD IF NOT EXISTS entry ON background_change TYPE option<object> FLEXIBLE;
DEFINE FIELD IF NOT EXISTS legacy ON background_change TYPE option<bool>;

-- Don't read the original feed on a fresh database: it may already contain new imports
-- when a follower begins at zero. Preserve this answer if a migration is resumed.
INSERT IGNORE INTO background_change {
  id: background_change:legacy,
  legacy: array::len((SELECT VALUE id FROM event LIMIT 1)) > 0
};

DEFINE EVENT IF NOT EXISTS background_event ON event
  WHEN $event = 'CREATE' AND $after.after.imported != true
  THEN { CREATE type::record('background_change', ['event', record::id($after.id)])
    SET entry = $after RETURN NONE; };

DEFINE EVENT IF NOT EXISTS background_archive ON event
  WHEN $event = 'DELETE'
  THEN { DELETE type::record('background_change', ['event', record::id($before.id)]) RETURN NONE; };
