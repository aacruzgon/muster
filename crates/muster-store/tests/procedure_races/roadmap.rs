//! The rules of a roadmap that the schema can't express (docs/living-roadmap.md, "Contract and
//! schema"), each raced beside a control without the write, or the lock, that keeps it.
use super::runs::{at, create, fresh, new_task, record, response, verbs};
use super::{Act, ORCH, Serial, SurrealStore, TaskId, WORKER, event, guarded, race, rule};
use crate::runtime::run;
use crate::{Judge, Ring};
use muster_core::{
    Adopt, Destination, Link, LinkKind, Outcome, PlanReason, RoadmapChange, RoadmapRequest,
    RootEpic, TaskKind,
};
use muster_store::{NewTask, RoadmapWrite, Store};

fn change(changes: Vec<RoadmapChange>) -> Act {
    Act::Change(RoadmapWrite {
        project: "uwb".parse().unwrap(),
        request: RoadmapRequest {
            reason: PlanReason::new("raced").unwrap(),
            changes,
        },
        dry_run: false,
        launcher: None,
    })
}

fn place(task: &TaskId, to: Destination) -> Act {
    let task = task.clone();
    change(vec![RoadmapChange::Place { task, to }])
}

fn replace(old: &TaskId, with: &TaskId) -> Act {
    change(vec![RoadmapChange::Replace {
        old: vec![old.clone()],
        with: vec![with.clone()],
    }])
}

fn link(kind: LinkKind, from: &TaskId, to: &TaskId) -> Link {
    Link::new(kind, from.clone(), to.clone()).unwrap()
}

async fn under(store: &SurrealStore, parent: Option<&TaskId>, kind: TaskKind) -> TaskId {
    let task = NewTask {
        kind,
        parent: parent.cloned(),
        ..new_task("planned")
    };
    let made = store.create_task(&at(ORCH), task, &response).await;
    fresh(made.unwrap()).id
}

async fn epic(store: &SurrealStore, parent: Option<&TaskId>) -> TaskId {
    under(store, parent, TaskKind::Epic).await
}

/// How many edges of `table` go from `from` to `to`, as an expression.
fn edges(table: &str, from: &TaskId, to: &TaskId) -> String {
    let (from, to) = (record(from), record(to));
    format!("array::len(SELECT VALUE id FROM {table} WHERE in = {from} AND out = {to})")
}

async fn number(ring: &Ring, expression: &str) -> u64 {
    let query = format!("RETURN {expression};");
    ring.server.sql(&query).await.unwrap()[0].as_u64().unwrap()
}

async fn rank(ring: &Ring, task: &TaskId) -> Option<String> {
    let query = format!("SELECT VALUE rank FROM ONLY {};", record(task));
    let found = ring.server.sql(&query).await.unwrap().swap_remove(0);
    found.as_str().map(str::to_owned)
}

async fn is_closed(ring: &Ring, task: &TaskId) -> bool {
    let query = format!("SELECT VALUE status FROM ONLY {};", record(task));
    ring.server.sql(&query).await.unwrap()[0] == "closed"
}

/// "The root is an epic of the project, with no parent": an epic is named as the root while it is
/// linked under another. The second is refused, since both write the epic.
#[test]
fn a_root_named_while_it_is_linked_under_another_has_no_parent() {
    run(|| async {
        race(
            "a root and a link over it",
            async |store, _| (epic(store, None).await, epic(store, None).await),
            |(root, over)| {
                let name = RoadmapChange::Root {
                    epic: RootEpic::Existing(root.clone()),
                    adopt: Adopt::These(Vec::new()),
                };
                let link = link(LinkKind::ParentOf, over, root);
                (change(vec![name]), Act::Link(link))
            },
            // The one writes the project and the other the edge, and neither the epic.
            |(root, over)| {
                let (root, over) = (record(root), record(over));
                let name = guarded(
                    &format!("count({root}<-parent_of) > 0"),
                    "it has a parent",
                    &format!("UPDATE project:uwb SET roadmap = {root};"),
                );
                let link = guarded(
                    &format!("(SELECT VALUE roadmap FROM ONLY project:uwb) = {root}"),
                    "it is the root",
                    &format!("RELATE {over}->parent_of->{root};"),
                );
                (name, link)
            },
            async |ring, (root, over), _| {
                let of = ring.store.project(&root.project).await.unwrap();
                let is_root = of.roadmap.as_ref() == Some(root);
                let parents = number(ring, &edges("parent_of", over, root)).await;
                rule(!(is_root && parents > 0), || {
                    format!("{root} is the root, under {over}")
                })
            },
            Serial::BOTH,
        )
        .await;
    });
}

/// Two epics, each with another under it: what closes a ring of four only together.
async fn two_chains(store: &SurrealStore, _: u32) -> [TaskId; 4] {
    let a = epic(store, None).await;
    let b = epic(store, Some(&a)).await;
    let c = epic(store, None).await;
    let d = epic(store, Some(&c)).await;
    [a, b, c, d]
}

/// An edge from `over` to `task`, unless `task`'s child is over `over` already: the walk, by hand
/// and with no lock.
fn move_alone(over: &TaskId, task: &TaskId, end: &TaskId, top: &TaskId) -> Act {
    let write = format!("RELATE {}->parent_of->{};", record(over), record(task));
    let closes = format!("{} > 0", edges("parent_of", end, top));
    guarded(&closes, "a cycle", &write)
}

async fn no_ring(ring: &Ring, [a, b, c, d]: &[TaskId; 4]) -> Result<(), String> {
    let first = number(ring, &edges("parent_of", d, a)).await;
    let second = number(ring, &edges("parent_of", b, c)).await;
    rule(first + second < 2, || format!("{a}, {b}, {c}, {d}, {a}"))
}

/// "No cycle": `a` over `b` goes under `d`, while `c` over `d` goes under `b`. The two moves write
/// no task in common, only each other's way up, which the walks lock.
#[test]
fn two_moves_never_close_a_ring_together() {
    run(|| async {
        race(
            "two moves",
            two_chains,
            |[a, b, c, d]| {
                (
                    place(a, Destination::Under(d.clone())),
                    place(c, Destination::Under(b.clone())),
                )
            },
            |[a, b, c, d]| (move_alone(d, a, b, c), move_alone(b, c, d, a)),
            async |ring, tasks, _| no_ring(ring, tasks).await,
            Serial::BOTH,
        )
        .await;
    });
}

/// The same, the second by `link`, whose walk goes down where a move's goes up.
#[test]
fn a_move_and_a_link_never_close_a_ring_together() {
    run(|| async {
        race(
            "a move and a link",
            two_chains,
            |[a, b, c, d]| {
                (
                    place(a, Destination::Under(d.clone())),
                    Act::Link(link(LinkKind::ParentOf, b, c)),
                )
            },
            |[a, b, c, d]| (move_alone(d, a, b, c), move_alone(b, c, d, a)),
            async |ring, tasks, _| no_ring(ring, tasks).await,
            Serial::BOTH,
        )
        .await;
    });
}

/// "Two siblings never get one rank by accident": two tasks move to the end of one epic. Both
/// write the epic, so the second is decided again and goes after the first.
#[test]
fn two_moves_into_one_gap_get_two_ranks() {
    run(|| async {
        race(
            "two moves into one gap",
            async |store, _| {
                let over = epic(store, None).await;
                (over, create(store, "one").await, create(store, "two").await)
            },
            |(over, one, two)| {
                let to = || Destination::Under(over.clone());
                (place(one, to()), place(two, to()))
            },
            |(over, one, two)| {
                let last = |task: &TaskId| {
                    let (over, task) = (record(over), record(task));
                    Act::Hand(format!(
                        "LET $n = count({over}->parent_of); RELATE {over}->parent_of->{task}; \
                         UPDATE {task} SET rank = 'r' + <string> ($n + 1), rev += 1;"
                    ))
                };
                (last(one), last(two))
            },
            async |ring, (_, one, two), _| {
                let ranks = (rank(ring, one).await, rank(ring, two).await);
                rule(ranks.0.is_some() && ranks.0 != ranks.1, || {
                    format!("{ranks:?}")
                })
            },
            Serial::BOTH,
        )
        .await;
    });
}

/// "A rank has a parent": a task is unlinked from its epic while it is moved there, which gives it
/// a rank. Both write the task.
#[test]
fn an_unlinked_task_keeps_no_rank() {
    run(|| async {
        race(
            "a move and an unlink",
            async |store, _| {
                let over = epic(store, None).await;
                let first = under(store, Some(&over), TaskKind::Task).await;
                let task = under(store, Some(&over), TaskKind::Task).await;
                (over, first, task)
            },
            |(over, first, task)| {
                (
                    place(task, Destination::Before(first.clone())),
                    Act::Unlink(link(LinkKind::ParentOf, over, task)),
                )
            },
            // The unlink takes the rank it sees, and doesn't write a task that has none.
            |(_, _, task)| {
                let task = record(task);
                let ranks = guarded(
                    &format!("count({task}<-parent_of) = 0"),
                    "it is under nothing",
                    &format!("UPDATE {task} SET rank = 'c', rev += 1;"),
                );
                let unlink = format!(
                    "IF (SELECT VALUE rank FROM ONLY {task}) IS NOT NONE \
                     {{ UPDATE {task} SET rank = NONE, rev += 1; }}; DELETE {task}<-parent_of;"
                );
                (ranks, Act::Hand(unlink))
            },
            async |ring, (over, _, task), _| {
                let parents = number(ring, &edges("parent_of", over, task)).await;
                let rank = rank(ring, task).await;
                rule(rank.is_none() || parents == 1, || {
                    format!("{rank:?} under nothing")
                })
            },
            Serial::BOTH,
        )
        .await;
    });
}

/// "A replaced task's dependants still wait": a link is added from a task to one that waits for
/// it, while it is replaced. A link that is first is carried over; one that is second is of a
/// closed task, and its writer sees that.
#[test]
fn what_starts_to_wait_for_a_replaced_task_waits_for_the_new_one() {
    run(|| async {
        race(
            "a replace and a new dependant",
            async |store, _| {
                let old = create(store, "old").await;
                (
                    old,
                    create(store, "new").await,
                    create(store, "after").await,
                )
            },
            |(old, new, after)| {
                (
                    replace(old, new),
                    Act::Link(link(LinkKind::Blocks, old, after)),
                )
            },
            // The link writes the edge alone; the replace carries over the edges it sees.
            |(old, new, after)| {
                let (of, new, after) = (record(old), record(new), record(after));
                let replace = format!(
                    "FOR $waits IN (SELECT VALUE out FROM blocks WHERE in = {of}) \
                     {{ RELATE {new}->blocks->$waits; }}; \
                     UPDATE {of} SET status = 'closed', outcome = 'superseded', rev += 1;"
                );
                let link = guarded(
                    &format!("(SELECT VALUE status FROM ONLY {of}) = 'closed'"),
                    "it is closed",
                    &format!("RELATE {of}->blocks->{after};"),
                );
                (Act::Hand(replace), link)
            },
            async |ring, (old, new, after), judge| {
                let linked = number(ring, &edges("blocks", old, after)).await == 1;
                let carried = number(ring, &edges("blocks", new, after)).await == 1;
                let told = super::events(&ring.server, old).await;
                let verbs = verbs(&told);
                let is_blocks = |e: &serde_json::Value| e["after"]["kind"] == "blocks";
                let link = told.iter().position(is_blocks);
                let close = verbs.iter().position(|v| *v == "closed");
                // By hand there are no events, and a link to a closed task is refused.
                let was_first = judge == Judge::Hand || link < close;
                rule(!(linked && was_first) || carried, || {
                    format!("{after} waits for {old} alone: {verbs:?}")
                })
            },
            Serial::BOTH,
        )
        .await;
    });
}

/// "No cycle", of `blocks`: a replace gives `new` the link from `old` to `x`, while a link closes
/// the way from `x` back to `new` further on, between two tasks that the replace doesn't write. It
/// locks those it reaches, so it sees the link and is refused.
#[test]
fn a_replace_and_a_link_never_close_a_ring_of_blocks() {
    run(|| async {
        race(
            "a replace and a link of blocks",
            async |store, _| {
                let old = create(store, "old").await;
                let new = create(store, "new").await;
                let x = create(store, "x").await;
                let z = create(store, "z").await;
                let y = create(store, "y").await;
                for (from, to) in [(&old, &x), (&x, &z), (&y, &new)] {
                    let blocks = link(LinkKind::Blocks, from, to);
                    let _ = fresh(store.link(&at(ORCH), blocks, &response).await.unwrap());
                }
                [old, new, x, z, y]
            },
            |[old, new, _, z, y]| {
                let closes = link(LinkKind::Blocks, z, y);
                (replace(old, new), Act::LinkMeanwhile(closes))
            },
            // Each looks for the other's link before it writes its own.
            |[_, new, x, z, y]| {
                let alone = |from: &TaskId, to: &TaskId, other: (&TaskId, &TaskId)| {
                    let write = format!("RELATE {}->blocks->{};", record(from), record(to));
                    let closes = format!("{} > 0", edges("blocks", other.0, other.1));
                    guarded(&closes, "a cycle", &write)
                };
                (alone(new, x, (z, y)), alone(z, y, (new, x)))
            },
            async |ring, [_, new, x, z, y], _| {
                let carried = number(ring, &edges("blocks", new, x)).await;
                let closed = number(ring, &edges("blocks", z, y)).await;
                rule(carried + closed < 2, || {
                    format!("{new}, {x}, {z}, {y}, {new}")
                })
            },
            Serial::BOTH,
        )
        .await;
    });
}

/// "Nobody works on a replaced task": a task is claimed while it is replaced. The second is
/// refused, as held or as closed.
#[test]
fn a_replaced_task_is_held_by_nobody() {
    run(|| async {
        race(
            "a replace and a claim",
            async |store, _| (create(store, "old").await, create(store, "new").await),
            |(old, new)| (replace(old, new), Act::Claim(WORKER, old.clone())),
            // The claim writes its event and not the task.
            |(old, _)| {
                let of = record(old);
                let claimed = format!(
                    "array::len(SELECT VALUE id FROM event WHERE task = {of} \
                     AND verb = 'claimed') > 0"
                );
                let close =
                    format!("UPDATE {of} SET status = 'closed', outcome = 'superseded', rev += 1;");
                let told = "{ status: 'in_progress' }";
                (
                    guarded(&claimed, "it is held", &close),
                    guarded(
                        &format!("(SELECT VALUE status FROM ONLY {of}) = 'closed'"),
                        "it is closed",
                        &event(old, "claimed", told),
                    ),
                )
            },
            async |ring, (old, _), _| {
                let told = super::events(&ring.server, old).await;
                let claimed = verbs(&told).contains(&"claimed");
                let closed = is_closed(ring, old).await;
                rule(claimed != closed, || {
                    format!("claimed: {claimed}, closed: {closed}")
                })
            },
            Serial::BOTH,
        )
        .await;
    });
}

/// "Refused if an old task still has open tasks under it", however deep: work is put under a
/// closed task of an epic while the epic is replaced. The two write no task in common, but the
/// replace locks what is under the epic, so it sees the work and is refused. The link gives way to
/// nothing: once the epic is closed, it may put work there, and a plan shows that as drift.
#[test]
fn a_replaced_epic_closes_over_no_work_put_far_under_it() {
    run(|| async {
        race(
            "a replace and work far under it",
            async |store, _| {
                let old = epic(store, None).await;
                let done = under(store, Some(&old), TaskKind::Task).await;
                let close = super::close(&done, Outcome::Wontfix, muster_core::Credential::NoToken);
                let _ = fresh(store.close(&at(ORCH), close, &response).await.unwrap());
                let work = create(store, "work").await;
                [old, done, work, create(store, "new").await]
            },
            |[old, done, work, new]| {
                (
                    replace(old, new),
                    Act::LinkMeanwhile(link(LinkKind::ParentOf, done, work)),
                )
            },
            |[old, done, work, _]| {
                let of = record(old);
                let close = guarded(
                    &format!("{} > 0", edges("parent_of", done, work)),
                    "it has open tasks",
                    &format!(
                        "UPDATE {of} SET status = 'closed', outcome = 'superseded', rev += 1;"
                    ),
                );
                let link = guarded(
                    &format!("(SELECT VALUE status FROM ONLY {of}) = 'closed'"),
                    "it is closed",
                    &format!("RELATE {}->parent_of->{};", record(done), record(work)),
                );
                (close, link)
            },
            async |ring, [old, done, work, _], judge| {
                // That the store's replace didn't miss the link is what the order says.
                let linked = number(ring, &edges("parent_of", done, work)).await == 1;
                let closed = is_closed(ring, old).await;
                rule(judge == Judge::Store || !(linked && closed), || {
                    format!("{old} is closed over {work}")
                })
            },
            Serial::BOTH,
        )
        .await;
    });
}
