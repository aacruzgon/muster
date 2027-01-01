p='crates/muster-store/src/archive.rs'; s=open(p).read()
o="    Stmt::new(HISTORIES).bind(TASKS, tasks.to_vec())\n"; assert s.count(o)==1
open(p,'w').write(s.replace(o,'''    if tasks.len() == 1 {
        let one = concat!(brief!(), "event WHERE $tasks CONTAINS task");
        return Stmt::new(one).bind(TASKS, tasks.to_vec());
    }
'''+o))
