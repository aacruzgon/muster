import re, sys
variant, path = sys.argv[1], "schema/migrations/0021_event_archive_later.surql"
text = open(path).read()
at = text.index("DEFINE EVENT OVERWRITE append_only")
field, guard = text[:at], text[at:]
if variant == "field-only":
    text = field
elif variant == "guard-only":
    text = guard
elif variant == "skips-creates":
    head, tail = "WHEN $event = 'UPDATE' OR ($event = 'DELETE' AND !(", "  ))\n  THEN { THROW 'events are append-only' };"
    assert head in guard and tail in guard
    guard = guard.replace(head, "WHEN $event != 'CREATE'\n  THEN { IF $event = 'UPDATE' OR !(")
    text = field + guard.replace(tail, "  ) { THROW 'events are append-only' } };")
elif variant != "head":
    raise SystemExit(variant)
open(path, "w").write(text)
print(text)
