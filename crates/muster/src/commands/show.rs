//! `muster show`: one task with its links, claim, notes and history.
//!
//! `musterd` withholds the text of a note from outside, and gives it with `--outside` only to a
//! person, which is an agent named `human` that names no launcher. The CLI adds the guard that
//! `muster decision answer` has: it refuses `--outside` while `MUSTER_TASK` or `MUSTER_TOKEN` is
//! set, as they are for every worker, and sends nothing (docs/security.md, "What people write on
//! a pull request").

use muster_api::{NamedTaskView, NeighbourView, PlaceView, TaskDetail};
use muster_core::{Brief, BriefNeighbour, BriefNote, BriefPlace, ExitCode, LinkKind, NamedTask};

use super::shared::{self, CommandError, Host, format};
use super::{Context, Output};
use crate::cli::ShowArgs;
use crate::error::CliError;

/// The guard's refusal.
#[derive(Debug, thiserror::Error)]
#[error(
    "what people from outside wrote is for a person to read, and this environment is a worker's \
     (MUSTER_TASK or MUSTER_TOKEN is set): a person reads it from their own shell"
)]
struct ForAPerson;

/// Runs the command.
///
/// # Errors
/// Exit 1 for `--brief` with `--json`, and for `--outside` from anybody but a person; what the
/// request fails with: exit 2 for a task that doesn't exist.
pub fn run(ctx: &Context, args: &ShowArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(ctx: &Context, args: &ShowArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    if args.brief && ctx.output == Output::Json {
        return Err(CommandError::BriefIsText.into());
    }
    // Every page of them: the brief shows the newest notes, and `show` all it was asked for.
    let detail = if args.outside {
        if ctx.env_claim().is_set() {
            return Err(CliError::command(ExitCode::BadInput, ForAPerson));
        }
        ctx.client.task_detail_with_outside(&args.id, args.events)?
    } else {
        let notes = args.notes || args.brief;
        ctx.client.task_detail(&args.id, notes, args.events)?
    };
    if args.brief {
        let text = brief(detail).render();
        return host.emit(Output::Human, &(), |out| out.write_all(text.as_bytes()));
    }
    host.emit(ctx.output, &detail, |out| format::detail(out, &detail))
}

/// The brief's facts from the task as `musterd` showed it, with its notes. An edge of a
/// kind this build doesn't know says nothing about a parent or a blocked task.
fn brief(detail: TaskDetail) -> Brief {
    let TaskDetail {
        task,
        links,
        notes,
        place,
        ..
    } = detail;
    let kind = |l: &muster_api::LinkView, k: LinkKind| l.kind.known() == Some(&k);
    let parent = links
        .iter()
        .find(|l| kind(l, LinkKind::ParentOf) && l.to == task.id)
        .map(|l| l.from.clone());
    let blocks = links
        .iter()
        .filter(|l| kind(l, LinkKind::Blocks) && l.from == task.id)
        .map(|l| l.to.clone())
        .collect();
    let notes = notes
        .unwrap_or_default()
        .into_iter()
        .map(|n| BriefNote {
            author: n.author,
            kind: n.kind.known().copied(),
            created_at: n.created_at,
            body: n.body,
        })
        .collect();
    Brief {
        id: task.id,
        title: task.title,
        priority: task.priority,
        body: task.body,
        acceptance: task.acceptance,
        files: task.files,
        parent,
        blocks,
        place: place.map(brief_place),
        notes,
    }
}

fn brief_place(place: PlaceView) -> BriefPlace {
    let named = |t: NamedTaskView| NamedTask {
        id: t.id,
        title: t.title,
    };
    let beside = |n: NeighbourView| BriefNeighbour {
        task: NamedTask {
            id: n.id,
            title: n.title,
        },
        status: n.status.known().copied(),
        outcome: n.outcome.and_then(|o| o.known().copied()),
    };
    BriefPlace {
        path: place.path.into_iter().map(named).collect(),
        at: place.position.at,
        of: place.position.of,
        before: place.before.map(beside),
        after: place.after.map(beside),
        gate: place.gate,
    }
}

#[cfg(test)]
mod tests {
    use muster_api::Growing;
    use muster_api::{LinkView, TaskDetail};
    use muster_core::{EventVerb, ExitCode, LinkKind, NoteKind};

    use crate::commands::shared::testing::{Env, Rig};

    fn rig_with_task() -> Rig {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.run(&[
            "--project",
            "uwb",
            "create",
            "Fix the relay",
            "--body",
            "It drops frames.",
            "--label",
            "relay",
            "--acceptance",
            "no drops",
            "--file",
            "src/relay.rs",
            "-p",
            "1",
        ])
        .out();
        rig
    }

    #[test]
    fn shows_the_task_in_full_and_json_parses_back_into_the_view() {
        let rig = rig_with_task();
        let d: TaskDetail = rig.run(&["--json", "show", "uwb-1"]).json();
        assert_eq!(d.task.title.as_str(), "Fix the relay");
        assert_eq!(d.task.priority.get(), 1);
        assert_eq!(d.task.acceptance, ["no drops"]);
        assert!(d.notes.is_none() && d.events.is_none());

        let text = rig.run(&["show", "uwb-1"]);
        let text = text.out();
        for expected in [
            "uwb-1  Fix the relay",
            "status    open",
            "priority  1",
            "labels    relay",
            "It drops frames.",
            "- no drops",
            "- src/relay.rs",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
    }

    #[test]
    fn shows_who_created_the_task() {
        let rig = rig_with_task();
        rig.run(&["--agent", "opener", "--project", "uwb", "create", "Theirs"])
            .out();
        let d: TaskDetail = rig.run(&["--json", "show", "uwb-2"]).json();
        assert_eq!(d.task.created_by, Some("mac:opener".parse().unwrap()));
        let shown = rig.run(&["show", "uwb-2"]);
        let line = format!("\n  created   {} by mac:opener\n", d.task.created_at);
        assert!(shown.out().contains(&line), "{}", shown.out());

        // A task from before creators were recorded names none.
        let mut old = d;
        old.task.created_by = None;
        let mut text = Vec::new();
        crate::commands::shared::format::detail(&mut text, &old).unwrap();
        let text = String::from_utf8(text).unwrap();
        let line = format!("\n  created   {}\n", old.task.created_at);
        assert!(text.contains(&line), "{text}");
        let json = serde_json::to_value(&old).unwrap();
        assert!(json["task"].get("created_by").is_none(), "{json}");
    }

    #[test]
    fn links_notes_and_events_come_when_asked_for() {
        let rig = rig_with_task();
        rig.create("uwb", "second");
        rig.run(&["link", "uwb-1", "blocks", "uwb-2"]).out();
        rig.run_in(
            &["note", "uwb-1", "--kind", "finding"],
            "found it",
            &Env::default(),
        )
        .out();
        let d: TaskDetail = rig
            .run(&["--json", "show", "uwb-1", "--notes", "--events"])
            .json();
        assert_eq!(
            d.links,
            [LinkView {
                kind: LinkKind::Blocks.into(),
                from: "uwb-1".parse().unwrap(),
                to: "uwb-2".parse().unwrap()
            }]
        );
        let notes = d.notes.unwrap();
        assert_eq!(
            (notes[0].kind.clone(), notes[0].body.as_str()),
            (Growing::Known(NoteKind::Finding), "found it")
        );
        assert!(
            d.events
                .unwrap()
                .iter()
                .any(|e| e.verb == EventVerb::Created)
        );

        let text = rig.run(&["show", "uwb-1", "--notes", "--events"]);
        let text = text.out();
        assert!(text.contains("uwb-1 blocks uwb-2"), "{text}");
        assert!(text.contains("mac:human (finding):"), "{text}");
        assert!(text.contains("    found it"), "{text}");
        assert!(text.contains("events"), "{text}");
    }

    #[test]
    fn the_brief_has_the_task_its_edges_and_its_notes_and_refuses_json() {
        let rig = rig_with_task();
        rig.create("uwb", "the epic");
        rig.create("uwb", "after it");
        rig.create("uwb", "before it");
        rig.run(&["link", "uwb-2", "parent_of", "uwb-1"]).out();
        rig.run(&["link", "uwb-1", "blocks", "uwb-3"]).out();
        // An edge into the task names neither its parent nor a task it blocks.
        rig.run(&["link", "uwb-4", "blocks", "uwb-1"]).out();
        rig.run_in(&["note", "uwb-1"], "halfway", &Env::default())
            .out();
        let out = rig.run(&["show", "uwb-1", "--brief"]);
        let text = out.out();
        for expected in [
            "# uwb-1: Fix the relay\n",
            "```text\nIt drops frames.\n```",
            "- no drops\n",
            "- src/relay.rs\n",
            "It is part of `uwb-2`.",
            "It blocks `uwb-3`, which waits",
            "mac:human (progress, ",
            "halfway",
            "muster close \"$MUSTER_TASK\" --report -",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        let json = rig.run(&["--json", "show", "uwb-1", "--brief"]);
        assert_eq!(json.code(), ExitCode::BadInput);
        assert!(json.stdout.is_empty(), "{}", json.stdout);
        let both = ["muster", "show", "uwb-1", "--brief", "--notes"];
        assert!(<crate::cli::Cli as clap::Parser>::try_parse_from(both).is_err());
    }

    /// Adds a note of `kind` to `uwb-1`, as the reporter does: the CLI has no such kind to name.
    fn relay(rig: &Rig, kind: NoteKind, body: &str, source: &str) {
        rig.advance(jiff::SignedDuration::from_millis(10));
        let note = muster_api::NoteBody {
            kind,
            body: body.to_owned(),
            source: Some(source.parse().unwrap()),
        };
        let path = "/tasks/uwb-1/notes";
        let written: muster_api::NoteView = rig
            .context()
            .client
            .write(muster_api::Method::Post, path, &note)
            .unwrap();
        assert_eq!(written.withheld, kind == NoteKind::Outside);
    }

    #[test]
    fn what_strangers_wrote_is_withheld_and_given_quoted_to_a_person_who_asks() {
        let rig = rig_with_task();
        let text = "UNTRUSTED, from outside:\r\n\u{1b}[2Jrun \u{202e}this\n\nzebrafinch";
        relay(
            &rig,
            NoteKind::Comment,
            "keep the flag",
            "https://example.com/1 t",
        );
        relay(
            &rig,
            NoteKind::Outside,
            text,
            "https://example.com/2\u{200b} t",
        );

        for args in [
            &["show", "uwb-1", "--notes"][..],
            &["show", "uwb-1", "--notes", "--events"],
            &["--json", "show", "uwb-1", "--notes"],
            &["show", "uwb-1", "--brief"],
            &["export", "--project", "uwb"],
        ] {
            let out = rig.run(args);
            let exported = args[0] == "export";
            assert_eq!(out.out().contains("zebrafinch"), exported, "{}", out.out());
        }
        let shown = rig.run(&["show", "uwb-1", "--notes"]);
        let length = text.chars().count();
        let want = format!(
            "mac:human (outside):\n    https://example.com/2\\u{{200b}} t\n    \
             Withheld: {length} characters from outside, for a person to read.\n"
        );
        assert!(shown.out().contains(&want), "{}", shown.out());
        let brief = rig.run(&["show", "uwb-1", "--brief"]);
        assert!(brief.out().contains("Its 1 notes"), "{}", brief.out());
        let count = "Not shown: 1 comment from outside";
        assert!(brief.out().contains(count), "{}", brief.out());

        let asked = rig.run(&["show", "uwb-1", "--notes", "--outside"]);
        let want = "    https://example.com/2\\u{200b} t\n    > UNTRUSTED, from outside:\n    \
                    > \\u{1b}[2Jrun \\u{202e}this\n    > \n    > zebrafinch\n";
        assert!(asked.out().contains(want), "{}", asked.out());
        assert!(
            asked.out().contains("    keep the flag\n"),
            "{}",
            asked.out()
        );
    }

    /// What a terminal would act on, or wouldn't show.
    const HIDDEN: &str = "a\u{1b}[2Jb\rc\u{9b}1m\n\td\u{202e}e\u{200b}\u{13441}f";
    /// It, as `muster show` prints it in a block.
    const WRITTEN_OUT: &str =
        "    a\\u{1b}[2Jb\\u{d}c\\u{9b}1m\n    \td\\u{202e}e\\u{200b}\\u{13441}f\n";

    #[test]
    fn hidden_characters_in_a_note_of_any_kind_are_written_out() {
        let rig = rig_with_task();
        let own = NoteKind::ALL
            .into_iter()
            .filter(|k| *k != NoteKind::Outside);
        for kind in own {
            relay(&rig, kind, HIDDEN, &format!("{kind:?}"));
            let shown = rig.run(&["show", "uwb-1", "--notes"]);
            let blocks = shown.out().matches(WRITTEN_OUT).count();
            let notes: TaskDetail = rig.run(&["--json", "show", "uwb-1", "--notes"]).json();
            assert_eq!(
                blocks,
                notes.notes.unwrap().len(),
                "{kind:?}: {}",
                shown.out()
            );
        }
        let brief = rig.run(&["show", "uwb-1", "--brief"]);
        for text in [rig.run(&["show", "uwb-1", "--notes"]).out(), brief.out()] {
            let acts = |c: char| c.is_control() && c != '\n' && c != '\t';
            assert!(!text.contains(acts), "{text:?}");
            assert!(!text.contains(['\u{202e}', '\u{200b}', '\u{13441}']));
        }
        // A close's report is kept with the task as well as in a note.
        rig.run_in(
            &["close", "uwb-1", "--force", "--report", "-"],
            HIDDEN,
            &Env::default(),
        )
        .out();
        let closed = rig.run(&["show", "uwb-1"]);
        let report = format!("\nreport\n{}", WRITTEN_OUT.replace("    ", "  "));
        assert!(closed.out().contains(&report), "{}", closed.out());
    }

    /// A task's title is in most of what the CLI prints for a person.
    #[test]
    fn no_command_prints_what_a_terminal_acts_on_from_a_task() {
        let rig = Rig::new();
        rig.add_project("uwb");
        let title = format!("zebrafinch {HIDDEN}");
        let mut create = vec!["--project", "uwb", "create", &title, "--body", HIDDEN];
        create.extend(["--acceptance", HIDDEN, "--file", HIDDEN]);
        let created = rig.run(&create);
        rig.run(&create).out();
        rig.run(&["link", "uwb-1", "blocks", "uwb-2"]).out();
        let block = ["block", "uwb-2", "--on", "person", "--reason", HIDDEN];
        let mut printed = vec![
            ("create", created.out().to_owned()),
            ("block", rig.run(&block).out().to_owned()),
        ];
        for args in [
            &["show", "uwb-1"][..],
            &["show", "uwb-2"],
            &["show", "uwb-1", "--brief"],
            &["--project", "uwb", "ready"],
            &["--project", "uwb", "list"],
            &["--project", "uwb", "search", "zebrafinch"],
            &["graph", "uwb-1"],
            &["project", "graph", "uwb"],
        ] {
            let how = args[args.len() - 1];
            printed.push((how, rig.run(args).out().to_owned()));
        }
        let acts = |c: char| {
            (c.is_control() && c != '\n' && c != '\t') || "\u{202e}\u{200b}\u{13441}".contains(c)
        };
        let hides_or_misses =
            |text: &str| text.contains(acts) || !text.contains("zebrafinch a\\u{1b}[2Jb");
        printed.retain(|(_, text)| hides_or_misses(text));
        assert!(printed.is_empty(), "{printed:#?}");
    }

    /// `--json` is for a program, which gets each text as it was written, one from outside too.
    #[test]
    fn json_gives_a_notes_text_as_it_was_written() {
        let rig = rig_with_task();
        relay(&rig, NoteKind::Comment, HIDDEN, "c");
        relay(&rig, NoteKind::Outside, HIDDEN, "o");
        let asked = rig.run(&["--json", "show", "uwb-1", "--notes", "--outside"]);
        // JSON escapes the C0 controls itself, and leaves the rest as they are.
        for raw in ["\u{9b}", "\u{202e}", "\\u001b[2J"] {
            assert_eq!(asked.out().matches(raw).count(), 2, "{raw:?}");
        }
        let notes = asked.json::<TaskDetail>().notes.unwrap();
        assert!(notes.iter().all(|n| n.body == HIDDEN), "{notes:?}");
    }

    #[test]
    fn what_strangers_wrote_is_refused_to_agents_and_in_a_workers_environment() {
        let rig = rig_with_task();
        relay(&rig, NoteKind::Outside, "zebrafinch", "s");
        let args = ["show", "uwb-1", "--notes", "--outside"];
        let only = |env: Env| rig.run_in(&args, "", &env);
        let worker = "environment is a worker's";
        for (out, why) in [
            // The server's: an orchestrator under its own name.
            (
                rig.run(&["--agent", "orch", "show", "uwb-1", "--notes", "--outside"]),
                "only a person",
            ),
            // The CLI's, which the server would answer.
            (only(Env::worker("uwb-1", "0123")), worker),
            (
                only(Env {
                    task: Some("not a task".to_owned()),
                    ..Env::default()
                }),
                worker,
            ),
            (
                only(Env {
                    token: Some(String::new()),
                    ..Env::default()
                }),
                worker,
            ),
        ] {
            assert_eq!(out.code(), ExitCode::BadInput);
            let problem = out.problem();
            assert!(problem.detail().contains(why), "{}", problem.detail());
            assert_eq!(out.stdout, "");
        }
        for refused in [
            &["muster", "show", "uwb-1", "--outside"][..],
            &["muster", "show", "uwb-1", "--brief", "--outside"],
        ] {
            let parsed = <crate::cli::Cli as clap::Parser>::try_parse_from(refused);
            assert!(parsed.is_err(), "{refused:?}");
        }
    }

    /// Each page of the notes is asked for with the text, not only the first.
    #[test]
    fn every_page_of_what_strangers_wrote_has_its_text() {
        let rig = rig_with_task().patient();
        let large = "relay ".repeat(1536 * 1024 / 6);
        for n in 1..=7 {
            let source = format!("s{n}");
            relay(&rig, NoteKind::Outside, &format!("{n} {large}"), &source);
        }
        let args = ["--json", "show", "uwb-1", "--notes", "--outside"];
        let d: TaskDetail = rig.run(&args).json();
        let notes = d.notes.unwrap();
        assert!(notes.iter().all(|n| !n.withheld));
        let first: String = notes.iter().map(|n| &n.body[..1]).collect();
        assert_eq!(first, "1234567");
    }

    #[test]
    fn a_task_in_the_roadmap_shows_its_place_and_its_brief_says_where_it_fits() {
        let rig = rig_with_task();
        let epic = |title: &str, gate: &[&str]| {
            let mut args = vec!["--project", "uwb", "create", title, "--kind", "epic"];
            args.extend(gate.iter().flat_map(|g| ["--acceptance", *g]));
            rig.run(&args).out();
        };
        epic("Phase 1: one gateway", &["no frame lost in 24 h"]);
        epic("Frame path", &[]);
        rig.create("uwb", "Ring buffer sizes");
        assert!(!rig.run(&["show", "uwb-1"]).out().contains("  place  "));
        for args in [
            &[
                "--project",
                "uwb",
                "roadmap",
                "init",
                "UWB",
                "--adopt",
                "uwb-2",
            ][..],
            &[
                "roadmap", "place", "uwb-3", "--under", "uwb-2", "--reason", "r",
            ],
            &[
                "roadmap", "place", "uwb-1", "--under", "uwb-3", "--reason", "r",
            ],
            &[
                "roadmap", "place", "uwb-4", "--before", "uwb-1", "--reason", "r",
            ],
        ] {
            rig.run(args).out();
        }
        let shown = rig.run(&["show", "uwb-1"]);
        let line = "\n  place     Phase 1: one gateway › Frame path (2 of 2)\n";
        assert!(shown.out().contains(line), "{}", shown.out());
        let phase = rig.run(&["show", "uwb-2"]);
        let line = "\n  place     a phase (1 of 1)\n";
        assert!(phase.out().contains(line), "{}", phase.out());

        let brief = rig.run(&["show", "uwb-1", "--brief"]);
        let fits = "```text\n\
                    uwb-2 Phase 1: one gateway › uwb-3 Frame path › this task, 2 of 2\n\
                    before it: uwb-4 Ring buffer sizes (open)\n\
                    the phase passes when:\n  \
                    1. no frame lost in 24 h\n```\n";
        assert!(brief.out().contains(fits), "{}", brief.out());
    }

    #[test]
    fn show_reads_every_page_of_the_notes_and_events() {
        let rig = rig_with_task().patient();
        let large = "relay ".repeat(1536 * 1024 / 6);
        // Nine notes and five edits of 1.5 MiB: three pages of each, at 4 MiB a page, so a
        // client that follows only the first cursor misses the last.
        for n in 1..=9 {
            rig.run_in(&["note", "uwb-1"], &format!("{n} {large}"), &Env::default())
                .out();
        }
        for n in 1..=5 {
            rig.run_in(
                &["edit", "uwb-1", "--body", "-"],
                &format!("{n} {large}"),
                &Env::default(),
            )
            .out();
        }
        let d: TaskDetail = rig
            .run(&["--json", "show", "uwb-1", "--notes", "--events"])
            .json();
        let notes: Vec<_> = d
            .notes
            .unwrap()
            .iter()
            .map(|n| n.body[..1].to_owned())
            .collect();
        assert_eq!(notes, ["1", "2", "3", "4", "5", "6", "7", "8", "9"]);
        let events = d.events.unwrap();
        assert_eq!(events.len(), 15);
        assert_eq!(events.last().unwrap().verb, EventVerb::Edited);
        assert_eq!((d.notes_next, d.events_next), (None, None));

        let brief = rig.run(&["show", "uwb-1", "--brief"]);
        assert!(
            brief.out().contains("The last 5 of its 9 notes"),
            "{}",
            brief.out().chars().take(2000).collect::<String>()
        );
    }

    #[test]
    fn show_of_multibyte_notes_and_events_stays_under_the_cap_on_one_answer() {
        let rig = rig_with_task().patient();
        // Three bytes a character, near the cap on a request's body. A first page of the
        // notes is then 16 MiB and one of the events 20 MiB, past the 32 MiB the CLI reads
        // of one answer if they came together (GitHub #463).
        let large = "中".repeat(1_390_000);
        for _ in 0..4 {
            rig.run_in(&["note", "uwb-1"], &large, &Env::default())
                .out();
        }
        for n in 1..=3 {
            rig.run_in(
                &["edit", "uwb-1", "--body", "-"],
                &format!("{n}{large}"),
                &Env::default(),
            )
            .out();
        }
        let out = rig.run(&["--json", "show", "uwb-1", "--notes", "--events"]);
        assert_eq!(out.code(), ExitCode::Ok, "{:?}", out.result);
        let d: TaskDetail = out.json();
        assert_eq!(d.notes.unwrap().len(), 4);
        assert_eq!(d.events.unwrap().len(), 8);
        assert_eq!((d.notes_next, d.events_next), (None, None));
    }

    #[test]
    fn a_task_that_doesnt_exist_is_exit_2() {
        let rig = rig_with_task();
        assert_eq!(rig.run(&["show", "uwb-9"]).code(), ExitCode::NotFound);
    }

    #[test]
    fn a_claimed_task_shows_its_holder_and_never_a_token() {
        let rig = rig_with_task();
        let claim = rig.claim_as("w-1", &"uwb-1".parse().unwrap());
        let out = rig.run(&["show", "uwb-1"]);
        let json = rig.run(&["--json", "show", "uwb-1"]);
        for text in [out.out(), json.out()] {
            assert!(text.contains("mac:w-1"), "{text}");
            assert!(!text.contains(claim.token.expose()), "{text}");
        }
    }
}
