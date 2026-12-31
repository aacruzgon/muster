//! `muster search`: full-text or similar-title search, one line per task, best first.
//!
//! The text goes to the server as it is; the store decides the matching
//! (docs/cli-and-api.md, "Search"). Text with no letter or digit in it (empty, blank or
//! only punctuation) never gets here: `SearchText` refuses it while the command line is
//! parsed.

use muster_api::SearchResults;

use super::Context;
use super::shared::{self, Host, format};
use crate::cli::SearchArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Exit 1 for a limit over 500 or `--similar` without a project, or what the request fails with.
pub fn run(ctx: &Context, args: &SearchArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &SearchArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    muster_api::check_task_limit(Some(args.limit))
        .map_err(|e| CliError::command(muster_core::ExitCode::BadInput, e))?;
    let mut query = vec![
        ("q", args.text.as_str().to_owned()),
        ("limit", args.limit.to_string()),
    ];
    let project = if args.similar {
        query.push(("similar", "true".to_owned()));
        Some(shared::project(ctx, host)?)
    } else {
        shared::optional_project(ctx, host)?
    };
    if let Some(project) = project {
        query.push(("project", project.to_string()));
    }
    let results: SearchResults = shared::get(ctx, "/search", &query)?;
    host.emit(ctx.output, &results, |out| {
        format::search_hits(out, &results.hits)
    })
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use muster_api::SearchResults;
    use muster_core::{ExitCode, SearchField};

    use crate::commands::shared::testing::{Env, Rig};

    fn rig() -> Rig {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.run(&[
            "--project",
            "uwb",
            "create",
            "Relay drops frames",
            "--body",
            "see the log",
        ])
        .out();
        rig.run(&["--project", "uwb", "create", "Unrelated"]).out();
        rig.run_in(
            &["note", "uwb-2", "--kind", "finding"],
            "the relay is the root cause here",
            &Env::default(),
        )
        .out();
        rig
    }

    #[test]
    fn finds_tasks_by_title_and_by_note_and_says_where() {
        let rig = rig();
        let found: SearchResults = rig
            .run(&["--json", "--project", "uwb", "search", "relay"])
            .json();
        let hits: Vec<_> = found
            .hits
            .iter()
            .map(|h| (h.task.id.to_string(), h.matched.clone()))
            .collect();
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].0, "uwb-1");
        assert!(hits[0].1.contains(&SearchField::Title.into()));
        assert_eq!(hits[1].0, "uwb-2");
        assert_eq!(
            hits[1].1.iter().cloned().collect::<Vec<_>>(),
            [SearchField::Notes]
        );
    }

    #[test]
    fn human_output_marks_a_hit_found_only_in_a_note() {
        let out = rig().run(&["--project", "uwb", "search", "relay"]);
        let lines: Vec<&str> = out.out().lines().collect();
        assert_eq!(lines[0], "uwb-1  p2  open         Relay drops frames");
        assert_eq!(lines[1], "uwb-2  p2  open         Unrelated  (in a note)");
    }

    #[test]
    fn every_word_must_appear_and_the_text_is_sent_as_it_is() {
        let rig = rig();
        let ids = |text: &str| {
            let found: SearchResults = rig
                .run(&["--json", "--project", "uwb", "search", text])
                .json();
            found
                .hits
                .iter()
                .map(|h| h.task.id.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("relay frames"), ["uwb-1"]);
        assert_eq!(ids("relay nonsense").len(), 0);
        // Punctuation and quotes are the store's to read, not the CLI's to strip.
        assert_eq!(ids("\"relay\" ; drop table task").len(), 0);
    }

    #[test]
    fn a_punctuation_word_among_real_words_is_dropped_not_refused() {
        // Text with no letter or digit at all is refused while the command line is
        // parsed: the contract golden `errors/1-search-no-word` has it.
        let out = rig().run(&["--project", "uwb", "search", "relay ?!"]);
        assert_eq!(out.out().lines().count(), 2);
    }

    #[test]
    fn search_accepts_500_and_refuses_more_just_like_list() {
        let rig = rig();
        let most = rig.run(&["--project", "uwb", "search", "relay", "--limit", "500"]);
        assert_eq!(most.out().lines().count(), 2);
        let rig = Rig::behind_proxy();
        let over = rig.run(&["--json", "search", "relay", "--limit", "501"]);
        assert_eq!(over.code(), ExitCode::BadInput);
        assert_eq!(over.problem().detail(), "limit is at most 500");
        assert_eq!(rig.proxy().connections(), 0);
        assert_eq!(
            over.problem(),
            rig.run(&["--json", "list", "--limit", "501"]).problem()
        );
    }

    #[test]
    fn every_spelling_of_a_limit_over_500_is_refused_as_list_refuses_it() {
        let rig = Rig::behind_proxy();
        for limit in [
            "--limit=501",
            "--limit=+501",
            "--limit=0501",
            "--limit=4294967295",
        ] {
            let before = rig.proxy().connections();
            let over = rig.run(&["search", "relay", limit]);
            assert_eq!(over.code(), ExitCode::BadInput, "{limit}");
            assert_eq!(rig.proxy().connections(), before, "{limit}");
            assert_eq!(
                over.problem(),
                rig.run(&["list", limit]).problem(),
                "{limit}"
            );
        }
        // Neither command line takes a limit that isn't a positive u32.
        for limit in ["--limit=0", "--limit=4294967296", "--limit=-1"] {
            for command in ["search relay", "list"] {
                let words = std::iter::once("muster")
                    .chain(command.split(' '))
                    .chain([limit]);
                assert!(
                    crate::cli::Cli::try_parse_from(words).is_err(),
                    "{command} {limit}"
                );
            }
        }
    }

    #[test]
    fn the_limit_caps_the_hits_and_nothing_found_prints_nothing() {
        let rig = rig();
        let out = rig.run(&["--project", "uwb", "search", "relay", "--limit", "1"]);
        assert_eq!(out.out().lines().count(), 1);
        assert_eq!(rig.run(&["--project", "uwb", "search", "zzzz"]).out(), "");
    }
}
