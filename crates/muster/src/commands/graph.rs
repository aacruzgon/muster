//! `muster graph`: what blocks a task and what it blocks.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Write};

use muster_api::{Graph, GraphTask};
use muster_core::{LinkKind, TaskId};

use super::Context;
use super::shared::format::one_line;
use super::shared::{self, Host};
use crate::cli::GraphArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with, including exit 2 for an unknown task.
pub fn run(ctx: &Context, args: &GraphArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &GraphArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let path = format!("/tasks/{}/graph", args.id);
    let graph: Graph = shared::get(ctx, &path, &[("depth", args.depth.to_string())])?;
    host.emit(ctx.output, &graph, |out| tree(out, &graph))
}

struct Branch<'a> {
    label: &'static str,
    task: &'a TaskId,
    /// Which walk it belongs to: up (what blocks the root) or down (what the root blocks).
    up: bool,
    expand: bool,
}

/// The branches under each task, per walk.
type Branches<'a> = BTreeMap<(bool, &'a TaskId), Vec<Branch<'a>>>;

/// Lays one walk's links out as a tree, breadth first, so a shared task is expanded on a
/// shortest path from the root and only referred to elsewhere. Up lists each link under the
/// task it arrives at, down under the task it leaves, as the server walked them.
fn walk<'a>(graph: &'a Graph, up: bool, branches: &mut Branches<'a>) {
    let mut adjacent: BTreeMap<&TaskId, Vec<(&'static str, &TaskId)>> = BTreeMap::new();
    for link in &graph.links {
        let (under, task) = if up {
            (&link.to, &link.from)
        } else {
            (&link.from, &link.to)
        };
        let label = match (link.kind.known(), up) {
            (Some(LinkKind::Blocks), true) => "blocked by",
            (Some(LinkKind::Blocks), false) => "blocks",
            (Some(LinkKind::ParentOf), true) => "parent",
            (Some(LinkKind::ParentOf), false) => "child",
            // A future kind has no label in this build. Keep its direction.
            (_, true) => "←",
            (_, false) => "→",
        };
        adjacent.entry(under).or_default().push((label, task));
    }
    let mut seen = BTreeSet::from([&graph.root]);
    let mut queue = VecDeque::from([&graph.root]);
    while let Some(parent) = queue.pop_front() {
        for (label, task) in adjacent.remove(parent).unwrap_or_default() {
            let expand = seen.insert(task);
            if expand {
                queue.push_back(task);
            }
            branches.entry((up, parent)).or_default().push(Branch {
                label,
                task,
                up,
                expand,
            });
        }
    }
}

/// `uwb-17 [in_progress mac:w-1] Title`: the id, the status with who holds the task or what
/// it waits on, and the title on one line.
fn node(id: &TaskId, tasks: &BTreeMap<&TaskId, &GraphTask>) -> String {
    let Some(task) = tasks.get(id) else {
        return id.to_string();
    };
    let mut state = task.status.to_string();
    if let Some(agent) = &task.claimed_by {
        state = format!("{state} {agent}");
    }
    if let Some(on) = &task.blocked_on {
        state = format!("{state} on {on}");
    }
    let title = one_line(task.title.as_str());
    format!("{id} [{state}] {title}")
}

fn tree(out: &mut dyn Write, graph: &Graph) -> io::Result<()> {
    let tasks: BTreeMap<_, _> = graph.tasks.iter().map(|t| (&t.id, t)).collect();
    writeln!(out, "{}", node(&graph.root, &tasks))?;
    let mut branches = Branches::new();
    walk(graph, true, &mut branches);
    walk(graph, false, &mut branches);
    // What blocks the task first, then what it blocks.
    let mut root = branches.remove(&(true, &graph.root)).unwrap_or_default();
    root.extend(branches.remove(&(false, &graph.root)).unwrap_or_default());
    let mut stack = vec![(0, root.into_iter())];
    let mut prefix = String::new();
    while let Some((indent, siblings)) = stack.last_mut() {
        let Some(branch) = siblings.next() else {
            prefix.truncate(*indent);
            stack.pop();
            continue;
        };
        let last = siblings.len() == 0;
        let fork = if last { "└─" } else { "├─" };
        let task = if branch.expand {
            node(branch.task, &tasks)
        } else {
            format!("{} (reference)", branch.task)
        };
        writeln!(out, "{prefix}{fork} {} {task}", branch.label)?;
        if branch.expand
            && let Some(next) = branches.remove(&(branch.up, branch.task))
        {
            stack.push((prefix.len(), next.into_iter()));
            prefix.push_str(if last { "   " } else { "│  " });
        }
    }
    if graph.truncated {
        writeln!(out, "Graph truncated at the server's size limit.")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::shared::testing::Rig;
    use muster_core::ExitCode;

    #[test]
    fn graph_shows_what_blocks_the_task_and_what_it_blocks_and_marks_shared_tasks() {
        let rig = Rig::new();
        rig.add_project("uwb");
        for title in ["root", "next", "shared", "blocker", "last", "co-blocker"] {
            rig.create("uwb", title);
        }
        // uwb-6 blocks what the root blocks: it neither blocks the root nor is blocked by it.
        for (from, to) in [(1, 2), (1, 3), (2, 3), (4, 1), (3, 5), (6, 2)] {
            rig.run(&[
                "link",
                &format!("uwb-{from}"),
                "blocks",
                &format!("uwb-{to}"),
            ])
            .out();
        }
        assert_eq!(
            rig.run(&["graph", "uwb-1"]).out(),
            concat!(
                "uwb-1 [open] root\n",
                "├─ blocked by uwb-4 [open] blocker\n",
                "├─ blocks uwb-2 [open] next\n",
                "│  └─ blocks uwb-3 (reference)\n",
                "└─ blocks uwb-3 [open] shared\n",
                "   └─ blocks uwb-5 [open] last\n",
            )
        );
        let graph: Graph = rig
            .run(&["--json", "graph", "uwb-1", "--depth", "1"])
            .json();
        assert_eq!(graph.root.to_string(), "uwb-1");
        assert_eq!(graph.links.len(), 3);
        assert_eq!(graph.tasks.len(), 4);
        assert!(!graph.truncated);
        assert_eq!(rig.run(&["graph", "uwb-9"]).code(), ExitCode::NotFound);
    }

    #[test]
    fn graph_shows_parents_children_holders_waits_and_truncation() {
        let graph: Graph = serde_json::from_value(serde_json::json!({
            "root":"p-2", "truncated":true,
            "tasks":[
                {"id":"p-1","title":"Epic","kind":"epic","status":"open"},
                {"id":"p-2","title":"Two\nlines","kind":"task","status":"in_progress",
                 "claimed_by":"mac:w-1"},
                {"id":"p-3","title":"Ask","kind":"question","status":"blocked",
                 "blocked_on":"person"}
            ],
            "links":[
                {"kind":"parent_of","from":"p-1","to":"p-2"},
                {"kind":"parent_of","from":"p-2","to":"p-3"}
            ]
        }))
        .unwrap();
        let mut out = Vec::new();
        tree(&mut out, &graph).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                "p-2 [in_progress mac:w-1] Two lines\n",
                "├─ parent p-1 [open] Epic\n",
                "└─ child p-3 [blocked on person] Ask\n",
                "Graph truncated at the server's size limit.\n",
            )
        );
    }

    #[test]
    fn graph_expands_a_shared_task_on_a_shortest_path() {
        // p-4 is two hops down through p-2 and three through p-3 and p-5.
        let link = |from, to| serde_json::json!({"kind":"blocks","from":from,"to":to});
        let graph: Graph = serde_json::from_value(serde_json::json!({
            "root":"p-1", "tasks":[],
            "links":[
                link("p-1","p-2"), link("p-1","p-3"), link("p-2","p-4"),
                link("p-3","p-5"), link("p-4","p-6"), link("p-5","p-4")
            ]
        }))
        .unwrap();
        let mut out = Vec::new();
        tree(&mut out, &graph).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                "p-1\n",
                "├─ blocks p-2\n",
                "│  └─ blocks p-4\n",
                "│     └─ blocks p-6\n",
                "└─ blocks p-3\n",
                "   └─ blocks p-5\n",
                "      └─ blocks p-4 (reference)\n",
            )
        );
    }
}
