# Names each statement of the import, each attempt and their times on stderr.
import re
path = "crates/muster-store/src/import.rs"
text = open(path).read()
text, n = re.subn(
    r'tx\.run\(Stmt::new\("INSERT INTO (\w+) \$rows RETURN NONE"\)\.bind\(ROWS, (\w+)\)\)\s*\.await\?;',
    r'{ let held = \2.len(); let at = std::time::Instant::now(); tx.run(Stmt::new("INSERT INTO \1 $rows RETURN NONE").bind(ROWS, \2)).await?; eprintln!("TIMED \1 {held} {}", at.elapsed().as_millis()); }',
    text)
assert n == 5, n
mark = "    let mut outside = BTreeSet::new();\n"
assert text.count(mark) == 1
text = text.replace(mark, '    eprintln!("TIMED attempt");\n' + mark)
open(path, "w").write(text)
