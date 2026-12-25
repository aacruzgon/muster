-- The compact feed's copy of an event goes under the event's time, ['event', at, id], so the
-- hourly purge seeks the copies past 30 days by their ids alone, instead of reading every copy
-- whole for its age (GitHub #983; docs/data-model.md, "The background change feed"). No index
-- does that: 4.0.1 reads whole every record an index scan finds, before its LIMIT, and a copy
-- holds its event.
--
-- A copy made before this keeps its id, ['event', id], and is purged at 30 days as before:
-- rewriting it would show the feed's readers its event again. So the archive deletes both.
DEFINE EVENT OVERWRITE background_event ON event
  WHEN $event = 'CREATE' AND $after.after.imported != true
  THEN { CREATE type::record('background_change', ['event', $after.at, record::id($after.id)])
    SET entry = $after RETURN NONE; };

DEFINE EVENT OVERWRITE background_archive ON event
  WHEN $event = 'DELETE'
  THEN {
    DELETE type::record('background_change', ['event', $before.at, record::id($before.id)]) RETURN NONE;
    DELETE type::record('background_change', ['event', record::id($before.id)]) RETURN NONE;
  };
