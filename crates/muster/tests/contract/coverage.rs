//! See `main.rs`.

use std::collections::BTreeSet;

use clap::CommandFactory as _;

use super::cases::{EXPORT_GOLDEN, GOLDENS, SCHEMA_GOLDEN};
use super::golden;
use super::procedures::PROCEDURE_GOLDENS;
use super::rig::Rig;

/// The commands whose output is a later task's (docs/roadmap.md): each still says it
/// isn't built, so the day one is built this test fails until it has a golden.
const NOT_BUILT: &[(&str, &[&str])] = &[];

/// Every command, as its golden is named: `claim`, `project-add`.
fn commands() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for command in muster::cli::Cli::command().get_subcommands() {
        let subs: Vec<_> = command.get_subcommands().collect();
        // `roadmap` prints a document without a subcommand too.
        if subs.is_empty() || !command.is_subcommand_required_set() {
            names.insert(command.get_name().to_owned());
        }
        for sub in subs {
            names.insert(format!("{}-{}", command.get_name(), sub.get_name()));
        }
    }
    names.remove("help");
    // It prints no document: standard output is its command's (`launcher` tests it).
    names.remove("run");
    // It prints none either: it serves the other commands (`tests/helper.rs`).
    names.remove("helper");
    // What it prints is its own and no answer of the API's, so it has no schema (`report`).
    names.remove("report-github");
    names
}

#[test]
fn every_command_has_a_golden_or_says_it_isnt_built() {
    let on_disk = golden::on_disk();
    for command in commands() {
        let built = !NOT_BUILT.iter().any(|(n, _)| *n == command);
        if built {
            assert!(
                on_disk.contains(&command),
                "`muster {command}` has no golden: tests/golden/{command}.json"
            );
        } else {
            assert!(
                !on_disk.contains(&command),
                "`muster {command}` is built now: take it off NOT_BUILT"
            );
        }
    }
}

#[test]
fn a_command_that_isnt_built_says_so() {
    let rig = Rig::new();
    for (name, args) in NOT_BUILT {
        let run = rig.run(args);
        assert_eq!(run.code, 1, "{name}: {run:?}");
        assert!(
            run.stderr.contains("isn't built yet"),
            "{name}: {}",
            run.stderr
        );
    }
}

#[test]
fn every_golden_on_disk_has_a_case() {
    let cases: BTreeSet<String> = GOLDENS
        .iter()
        .chain(PROCEDURE_GOLDENS)
        .map(|(n, ..)| *n)
        .chain([SCHEMA_GOLDEN, EXPORT_GOLDEN])
        .map(str::to_owned)
        .collect();
    let on_disk = golden::on_disk();
    assert_eq!(
        on_disk.difference(&cases).collect::<Vec<_>>(),
        Vec::<&String>::new()
    );
}

#[test]
fn every_documented_error_has_a_golden() {
    // docs/cli-and-api.md, "Output and exit codes": exit 1 to 9.
    let exits: BTreeSet<i32> = GOLDENS
        .iter()
        .filter(|(.., exit)| *exit != 0)
        .map(|(.., e)| *e)
        .collect();
    assert_eq!(exits, (1..=9).collect());
}
