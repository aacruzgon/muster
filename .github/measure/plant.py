import re, sys
mistake, path = sys.argv[1], "schema/migrations/0021_event_archive_later.surql"
text = open(path).read()
at = text.index("DEFINE EVENT OVERWRITE append_only")
head, guard = text[:at], text[at:]
listed = "(type::record('event_archive', record::id($before.task)).later ?? [])"
if mistake == "no-place":
    cut = guard.index("      AND ($before.verb NOT IN ['placed']")
    planted = guard[:cut] + guard[guard.index("    ))\n  ))", cut):]
elif mistake == "any-task":
    planted = guard.replace("[WHERE task = $before.task", "[WHERE task != NONE")
elif mistake == "none-is-later":
    planted = guard.replace(listed, listed.replace(" ?? []", ""))
elif mistake == "selects":
    planted, n = re.subn(re.escape(listed) + r"\s*\[(WHERE .*?)\] != \[\]", lambda m: "(SELECT VALUE id FROM " + listed[1:-7] + " " + m[1] + ") != []", guard, flags=re.S)
    assert n == 5, n
else:
    raise SystemExit(mistake)
assert planted != guard
open(path, "w").write(head + planted)
