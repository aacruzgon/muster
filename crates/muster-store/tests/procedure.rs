//! Procedure runs against a real SurrealDB 4.0.1 (docs/procedures.md): what each operation
//! writes, in the task, in the tasks its steps spawn and in their events. The rules themselves
//! are tested in `muster-core`; two writes at once are in `tests/procedure_races.rs`.

#[path = "support/runs.rs"]
mod runs;
#[path = "support/runtime.rs"]
mod runtime;

use muster_core::{
    BlockedOn, ClaimEnd, Credential, DecisionAddressee, DecisionError, ExitCode, GateError,
    LeaseLost, NotReady, NoteKind, Outcome, RunEnd, Status, TaskId,
};
use muster_store::{
    BlockRequest, ClaimTarget, DecisionAnswer, DecisionQuestion, Missing, ProcedureStart,
    ReadyQuery, RunFilter, StepOutcome, Store, StoreError, SurrealStore,
};
use muster_testkit::surreal::{ScratchServer, Storage};
use runs::*;
use runtime::run;
use serde_json::{Value, json};

async fn setup() -> Option<(ScratchServer, SurrealStore)> {
    setup_on(Storage::Memory).await
}

fn start(name: &str) -> ProcedureStart {
    ProcedureStart {
        name: name.to_owned(),
        evidence: evidence(json!({"issue": 542})),
    }
}

fn gate(error: StoreError) -> GateError {
    assert_eq!(error.exit_code(), ExitCode::BadInput, "{error:?}");
    match error {
        StoreError::Gate(why) => why,
        other => panic!("not a gate's refusal: {other:?}"),
    }
}

async fn rev(store: &SurrealStore, id: &TaskId) -> u32 {
    store.task(id).await.unwrap().rev.get()
}

/// The whole PR procedure, from the task's creation to its close: each step's effect, the audit
/// it spawns, and the events, which say where the run stands each time.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one run, from its task's creation to its close"
)]
fn a_run_goes_from_its_tasks_creation_to_its_close() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let task = following(&store, "Fix it").await;
        assert_eq!(
            rev(&store, &task).await,
            1,
            "a task and its run, one revision"
        );
        let working = claim(&store, WORKER, &task).await;
        let head = sha(1);
        let build = with(passing(&task, "build", &head), token(&working));
        let after_build = send(&store, &at(WORKER), build).await.unwrap();
        assert_eq!(run_of(&after_build).step, "ci");
        assert_eq!(
            after_build.status(),
            Status::InProgress,
            "the worker may stay"
        );
        assert_eq!(
            gate(
                send(&store, &at(WORKER), passing(&task, "ci", &head))
                    .await
                    .unwrap_err()
            ),
            GateError::Author
        );

        let audit = passed_ci(&store, &task, &head).await;
        let spawned = store.task(&audit).await.unwrap();
        assert_eq!(spawned.title.as_str(), "Audit PR #7: Fix it");
        assert_eq!(spawned.body, format!("Audit {head} for {task}."));
        assert_eq!(spawned.labels.iter().collect::<Vec<_>>(), ["audit"]);
        let round = spawned.serves.clone().unwrap();
        assert_eq!(
            (&round.task, round.step.as_str(), round.round),
            (&task, "audit", 1)
        );
        let created = events(&server, &audit).await;
        assert_eq!(verbs(&created), ["created"]);
        assert_eq!(created[0]["after"]["serves"]["task"], json!(task));

        let refused = store.claim(&at(WORKER), by_id(&audit), &response).await;
        assert!(matches!(
            refused,
            Err(StoreError::NotReady(NotReady::ProcedureAuthor))
        ));
        // Its creator is the agent whose pass of `ci` spawned it.
        let spawned = events(&server, &audit).await[0]["actor"].clone();
        let creator = store.task(&audit).await.unwrap().created_by;
        assert_eq!(creator, Some(agent(ORCH)));
        assert_eq!(spawned, ORCH);
        let auditing = claim(&store, AUDITOR, &audit).await;
        let gated = store
            .check_gate(&agent(ORCH), None, &task, "merge")
            .await
            .unwrap();
        assert_eq!(
            gated.unwrap_err().to_string(),
            "the run is at audit, not merge"
        );
        let verdict = with(passing(&task, "audit", &head), token(&auditing));
        let audited = send(&store, &at(AUDITOR), verdict).await.unwrap();
        assert_eq!(run_of(&audited).step, "merge", "no decision was open");
        assert_eq!(
            store
                .check_gate(&agent(ORCH), None, &task, "merge")
                .await
                .unwrap(),
            Ok(())
        );
        // Who asks counts: the worker wrote the change, so its merge record would be refused.
        assert_eq!(
            store
                .check_gate(&agent(WORKER), None, &task, "merge")
                .await
                .unwrap(),
            Err(GateError::Author)
        );
        // The verdict leaves the audit to its holder, who closes it.
        assert_eq!(
            store.task(&audit).await.unwrap().status(),
            Status::InProgress
        );
        let done = close(&audit, Outcome::Done, token(&auditing));
        let _ = store.close(&at(AUDITOR), done, &response).await.unwrap();

        let _ = send(&store, &at(ORCH), passing(&task, "merge", &head))
            .await
            .unwrap();
        let closed = send(&store, &at(ORCH), passing(&task, "issue", &head))
            .await
            .unwrap();
        assert_eq!(run_of(&closed).ended, Some(RunEnd::Done));
        let closure = closed.state().closure().unwrap();
        assert_eq!(closure.outcome, Outcome::Done);
        assert_eq!(closure.report.as_deref(), Some("built it"));
        // The worker still held it: its claim ended as released.
        assert_eq!(closed.last_claim().unwrap().ended, ClaimEnd::Released);
        let notes = store.notes(&task).await.unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(
            (notes[0].kind, &notes[0].author, notes[0].body.as_str()),
            (NoteKind::Report, &agent(WORKER), "built it")
        );

        let history = events(&server, &task).await;
        assert_eq!(
            verbs(&history),
            [
                "created",
                "procedure_started",
                "claimed",
                "step_reported",
                "step_passed",
                "step_passed",
                "step_passed",
                "step_passed",
                "step_passed",
                "step_passed",
                "closed",
                "note_added"
            ]
        );
        // The creation and the start are one commit.
        assert_eq!(
            (&history[1]["task_rev"], &history[1]["task_seq"]),
            (&json!(1), &json!(1))
        );
        let steps: Vec<&Value> = history.iter().map(|e| &e["after"]["step"]).collect();
        assert_eq!(
            steps[1..10],
            [
                &json!("build"),
                &Value::Null,
                &json!("build"),
                &json!("ci"),
                &json!("audit"),
                &json!("decisions"),
                &json!("merge"),
                &json!("issue"),
                &json!("issue")
            ]
        );
        assert_eq!(history[5]["before"]["step"], json!("ci"));
        assert_eq!(history[5]["after"]["awaits"], json!(audit));
        assert_eq!(history[9]["after"]["ended"], json!("done"));
        assert_eq!(history[8]["after"]["ended"], Value::Null);
        assert!(
            history[8]["after"]
                .as_object()
                .unwrap()
                .contains_key("ended")
        );
        // The report is in the event of the pass that gave it, and no other of the run's.
        for (n, event) in history[1..10].iter().enumerate() {
            let has = event["after"].get("report").is_some();
            assert_eq!(has, n == 3, "{event}");
        }
    });
}

/// A report the run already has writes nothing: no event and no new revision, and no error,
/// even once the run has ended.
#[test]
fn a_repeated_report_writes_nothing() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let (task, _, audit) = at_audit(&store, "repeat").await;
        let head = sha(1);
        let auditing = claim(&store, AUDITOR, &audit).await;
        let verdict = || with(passing(&task, "audit", &head), token(&auditing));
        let _ = send(&store, &at(AUDITOR), verdict()).await.unwrap();
        for step in ["merge", "issue"] {
            let _ = send(&store, &at(ORCH), passing(&task, step, &head))
                .await
                .unwrap();
        }
        let before = (rev(&store, &task).await, events(&server, &task).await.len());
        // The verdict again too: its round is void, and only its token leads to its task.
        for (who, again) in [
            (AUDITOR, verdict()),
            (ORCH, passing(&task, "ci", &head)),
            (ORCH, passing(&task, "issue", &head)),
        ] {
            let same = send(&store, &at(who), again).await.unwrap();
            assert_eq!(same.status(), Status::Closed);
        }
        let after = (rev(&store, &task).await, events(&server, &task).await.len());
        assert_eq!(before, after);
    });
}

/// A void round's task is closed as `superseded` if nobody holds it. If somebody does, its `rev`
/// moves and the claim stays, for the holder to close it; the verdict is refused, and a release
/// closes it.
#[test]
fn a_void_rounds_task_is_closed_or_left_to_its_holder() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let retry = |task: &TaskId| report(task, StepOutcome::Retry, "audit", json!({}));
        let (task, _, first) = at_audit(&store, "unheld").await;
        let moved = send(&store, &at(ORCH), retry(&task)).await.unwrap();
        let second = run_of(&moved).awaits.clone().unwrap();
        assert_ne!(first, second);
        assert_eq!(run_of(&moved).round, 2);
        let closed = store.task(&first).await.unwrap();
        assert_eq!(
            closed.state().closure().unwrap().outcome,
            Outcome::Superseded
        );
        assert_eq!(verbs(&events(&server, &first).await), ["created", "closed"]);
        let title = store.task(&second).await.unwrap().title;
        assert_eq!(title.as_str(), "Audit PR #7: unheld (round 2)");
        let again = store
            .reopen(&at(ORCH), &first, "again".into(), &response)
            .await;
        assert!(matches!(
            again,
            Err(StoreError::NotReady(NotReady::VoidRound))
        ));

        let held = claim(&store, AUDITOR, &second).await;
        let was = rev(&store, &second).await;
        let _ = send(&store, &at(ORCH), retry(&task)).await.unwrap();
        let kept = store.task(&second).await.unwrap();
        assert_eq!(
            (kept.status(), kept.rev.get()),
            (Status::InProgress, was + 1)
        );
        let verdict = with(passing(&task, "audit", &sha(1)), token(&held));
        let refused = send(&store, &at(AUDITOR), verdict).await.unwrap_err();
        assert_eq!(gate(refused), GateError::VoidRound);
        let released = store
            .release(&at(AUDITOR), &second, &held.token, None, &response)
            .await
            .unwrap();
        let closure = fresh(released).state().closure().cloned().unwrap();
        assert_eq!(closure.outcome, Outcome::Superseded);
    });
}

/// Blocking a void round's task closes it, and the reason isn't lost.
#[test]
fn a_blocked_void_task_keeps_the_reason() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let (task, _, audit) = at_audit(&store, "blocked").await;
        let held = claim(&store, AUDITOR, &audit).await;
        let _ = store
            .detach_procedure(&at(ORCH), &task, "by hand", &response)
            .await
            .unwrap();
        let block = BlockRequest {
            task: audit.clone(),
            credential: token(&held),
            on: BlockedOn::Person,
            reason: "which branch?".to_owned(),
        };
        let closed = fresh(store.block(&at(AUDITOR), block, &response).await.unwrap());
        assert_eq!(closed.status(), Status::Closed);
        let notes = store.notes(&audit).await.unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].body, "which branch?");
        assert_eq!(notes[0].kind, NoteKind::Progress);
    });
}

/// An auditor that pushes a fix is an author from then on, whether it reports the head first or
/// after somebody else did, and even once its void task was closed under it.
#[test]
fn an_auditor_that_pushed_is_excluded_however_late_it_says_so() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        for when_told in ["first", "after another", "after its claim ended"] {
            let (task, _, audit) = at_audit(&store, when_told).await;
            let held = claim(&store, AUDITOR, &audit).await;
            let fix = sha(2);
            let its_own = with(new_head(&task, &fix), token(&held));
            if when_told != "first" {
                let _ = send(&store, &at(ORCH), new_head(&task, &fix))
                    .await
                    .unwrap();
                let run = store.task(&task).await.unwrap();
                assert!(!run_of(&run).authors.contains(&agent(AUDITOR)));
            }
            if when_told == "after its claim ended" {
                let _ = store
                    .release(&at(AUDITOR), &audit, &held.token, None, &response)
                    .await
                    .unwrap();
            }
            let named = send(&store, &at(AUDITOR), its_own).await.unwrap();
            assert_eq!(run_of(&named).step, "ci", "{when_told}");
            assert!(
                run_of(&named).authors.contains(&agent(AUDITOR)),
                "{when_told}"
            );
            let next = passed_ci(&store, &task, &fix).await;
            let refused = store.claim(&at(AUDITOR), by_id(&next), &response).await;
            assert!(
                matches!(
                    refused,
                    Err(StoreError::NotReady(NotReady::ProcedureAuthor))
                ),
                "{when_told}: {refused:?}"
            );
            let _ = claim(&store, SECOND, &next).await;
        }
    });
}

/// A verdict with an expired claim counts if nobody took the audit since: the claim is live
/// again, for its holder to close the task. Once somebody has, it is exit 4.
#[test]
fn a_late_verdict_revives_its_claim_unless_the_audit_was_taken() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let (task, _, audit) = at_audit(&store, "late").await;
        let held = claim(&store, AUDITOR, &audit).await;
        let late = later(7200);
        assert_eq!(store.expire_leases(late).await.unwrap().len(), 2);
        let verdict = |head: &str| with(passing(&task, "audit", head), token(&held));
        let audited = send(&store, &when(AUDITOR, late), verdict(&sha(1)))
            .await
            .unwrap();
        assert_eq!(run_of(&audited).step, "merge");
        let kept = store.task(&audit).await.unwrap();
        assert_eq!(kept.claim().unwrap().token, held.token);
        assert_eq!(
            kept.claim().unwrap().lease_until,
            late + jiff::SignedDuration::from_hours(1)
        );
        assert_eq!(
            kept.claim().unwrap().lease,
            Some("1h".parse().unwrap()),
            "the revival records the length it set"
        );
        assert_eq!(
            verbs(&events(&server, &audit).await),
            ["created", "claimed", "expired", "revived"]
        );

        let (task, _, audit) = at_audit(&store, "taken").await;
        let held = claim(&store, AUDITOR, &audit).await;
        let _ = store.expire_leases(late).await.unwrap();
        let _ = fresh(
            store
                .claim(&when(SECOND, late), by_id(&audit), &response)
                .await
                .unwrap(),
        );
        let verdict = with(passing(&task, "audit", &sha(1)), token(&held));
        let lost = send(&store, &when(AUDITOR, late), verdict)
            .await
            .unwrap_err();
        assert!(
            matches!(lost, StoreError::LeaseLost(LeaseLost::HeldByAnother)),
            "{lost:?}"
        );
    });
}

/// A live run's task isn't closed as `done`, by its holder or by force. Any other outcome ends
/// the run as `abandoned` and voids the audit, and the task, reopened, starts a new run.
#[test]
fn a_close_abandons_a_live_run_and_done_is_refused() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let (task, held, audit) = at_audit(&store, "closed").await;
        for credential in [token(&held), Credential::Force] {
            let done = close(&task, Outcome::Done, credential);
            let refused = store.close(&at(ORCH), done, &response).await.unwrap_err();
            assert_eq!(refused.exit_code(), ExitCode::BadInput);
            assert!(
                refused.to_string().contains("the run is at audit"),
                "{refused}"
            );
        }
        let wontfix = close(&task, Outcome::Wontfix, Credential::Force);
        let closed = fresh(store.close(&at(ORCH), wontfix, &response).await.unwrap());
        assert_eq!(run_of(&closed).ended, Some(RunEnd::Abandoned));
        assert_eq!(run_of(&closed).awaits, None);
        let history = events(&server, &task).await;
        let last = &verbs(&history)[history.len() - 2..];
        assert_eq!(last, ["procedure_ended", "closed"]);
        let voided = store.task(&audit).await.unwrap();
        assert_eq!(
            voided.state().closure().unwrap().outcome,
            Outcome::Superseded
        );

        let again = store
            .start_procedure(&at(ORCH), &task, &start("pr"), &response)
            .await
            .unwrap_err();
        assert_eq!(gate(again), GateError::CannotStart);
        let _ = store
            .reopen(&at(ORCH), &task, "after all".into(), &response)
            .await
            .unwrap();
        let restarted = fresh(
            store
                .start_procedure(&at(ORCH), &task, &start("pr"), &response)
                .await
                .unwrap(),
        );
        assert_eq!(
            (run_of(&restarted).step.as_str(), run_of(&restarted).ended),
            ("build", None)
        );
        assert!(run_of(&restarted).authors.is_empty());
    });
}

/// The audit itself is the target. Its voiding and the new link share one revision.
#[test]
fn duplicate_of_abandons_a_run_and_links_to_its_voided_audit() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let (task, held, audit) = at_audit(&store, "duplicate").await;
        let before = rev(&store, &audit).await;
        let mut request = close(&task, Outcome::Duplicate, token(&held));
        request.duplicate_of = Some(audit.clone());
        let closed = fresh(store.close(&at(WORKER), request, &response).await.unwrap());
        assert_eq!(run_of(&closed).ended, Some(RunEnd::Abandoned));
        assert_eq!(
            closed.state().closure().unwrap().outcome,
            Outcome::Duplicate
        );
        let voided = store.task(&audit).await.unwrap();
        assert_eq!(
            voided.state().closure().unwrap().outcome,
            Outcome::Superseded
        );
        assert_eq!(voided.rev.get(), before + 1);
        let history = events(&server, &audit).await;
        assert_eq!(&verbs(&history)[history.len() - 2..], ["closed", "linked"]);
    });
}

/// An audit closes as a duplicate of the task it serves, whose `rev` its close bumps anyway.
#[test]
fn duplicate_of_the_served_task_shares_its_one_revision() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let (task, _held, audit) = at_audit(&store, "served").await;
        let before = rev(&store, &task).await;
        let mut request = close(&audit, Outcome::Duplicate, Credential::Force);
        request.duplicate_of = Some(task.clone());
        let _ = fresh(store.close(&at(ORCH), request, &response).await.unwrap());
        assert_eq!(rev(&store, &task).await, before + 1);
        let history = events(&server, &task).await;
        let last = history.last().unwrap();
        assert_eq!(last["verb"], "linked");
        assert_eq!(last["task_rev"], before + 1);
        assert_eq!(last["task_seq"], 0);
    });
}

/// A detached run and a breached one leave the task as it is and void the audit. An ended run
/// is no longer live, so the task closes as `done`.
#[test]
fn a_detach_and_a_breach_end_the_run_and_not_the_task() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        for how in ["detach", "breach"] {
            let (task, held, audit) = at_audit(&store, how).await;
            let ended = if how == "detach" {
                let why = "merged by hand";
                let detached = store
                    .detach_procedure(&at(ORCH), &task, why, &response)
                    .await;
                fresh(detached.unwrap())
            } else {
                send(&store, &at(ORCH), passing(&task, "merge", &sha(1)))
                    .await
                    .unwrap()
            };
            let (end, verb) = if how == "detach" {
                (RunEnd::Detached, "procedure_detached")
            } else {
                (RunEnd::Breached, "step_breached")
            };
            assert_eq!(run_of(&ended).ended, Some(end));
            assert_eq!(ended.status(), Status::InProgress);
            let history = events(&server, &task).await;
            let last = history.last().unwrap();
            assert_eq!(last["verb"], json!(verb));
            if how == "detach" {
                assert_eq!(last["after"]["reason"], json!("merged by hand"));
            }
            assert_eq!(store.task(&audit).await.unwrap().status(), Status::Closed);
            let done = close(&task, Outcome::Done, token(&held));
            let _ = store.close(&at(WORKER), done, &response).await.unwrap();
        }
    });
}

/// `--force` passes a dead worker's `work` step with the evidence and a report, and the event
/// names who forced it.
#[test]
fn a_dead_workers_step_is_passed_by_force() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let task = following(&store, "dead").await;
        let _ = claim(&store, WORKER, &task).await;
        let _ = store.expire_leases(later(7200)).await.unwrap();
        let mut forced = with(passing(&task, "build", &sha(1)), Credential::Force);
        forced.report = None;
        let bare = send(&store, &at(ORCH), forced.clone()).await.unwrap_err();
        assert_eq!(gate(bare), GateError::ReportRequired);
        forced.report = Some("it had opened the pull request".to_owned());
        let moved = send(&store, &at(ORCH), forced).await.unwrap();
        assert_eq!(run_of(&moved).step, "ci");
        // The worker held the step, so it is an author though it passed nothing.
        assert!(run_of(&moved).authors.contains(&agent(WORKER)));
        let history = events(&server, &task).await;
        assert_eq!(history.last().unwrap()["actor"], json!(ORCH));
    });
}

fn question(to: DecisionAddressee) -> DecisionQuestion {
    DecisionQuestion {
        question: "Which way?".to_owned(),
        options: vec!["left".to_owned(), "right".to_owned()],
        to,
    }
}

fn answer(number: u32, send_back: bool) -> DecisionAnswer {
    DecisionAnswer {
        number,
        answer: "left".to_owned(),
        send_back,
        launcher: None,
    }
}

/// A run waits at its `decision` step for every open decision, passes with the last answer, and
/// goes back when an answer sends it back. A question later than that is refused.
#[test]
fn a_run_waits_for_its_tasks_decisions() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        for send_back in [false, true] {
            let (task, _, audit) = at_audit(&store, "asked").await;
            for to in [
                DecisionAddressee::Person,
                DecisionAddressee::Agent(agent(ORCH)),
            ] {
                let raised = store
                    .raise_decision(&at(WORKER), &task, &question(to), &response)
                    .await;
                let _ = raised.unwrap();
            }
            let early = store
                .answer_decision(&at(PERSON), &task, &answer(1, true), &response)
                .await
                .unwrap_err();
            assert_eq!(
                gate(early).to_string(),
                "the run is at audit, not decisions"
            );
            assert!(
                store.task(&task).await.unwrap().decisions[0]
                    .answer
                    .is_none()
            );
            let auditing = claim(&store, AUDITOR, &audit).await;
            let verdict = with(passing(&task, "audit", &sha(1)), token(&auditing));
            let waiting = send(&store, &at(AUDITOR), verdict).await.unwrap();
            assert_eq!(run_of(&waiting).step, "decisions");

            let refused = store
                .answer_decision(&at(WORKER), &task, &answer(1, false), &response)
                .await;
            assert!(matches!(
                refused,
                Err(StoreError::Decision(DecisionError::Addressee(_)))
            ));
            let one = store
                .answer_decision(&at(ORCH), &task, &answer(2, false), &response)
                .await;
            assert_eq!(fresh(one.unwrap()).answer.as_deref(), Some("left"));
            assert_eq!(run_of(&store.task(&task).await.unwrap()).step, "decisions");
            let last = store
                .answer_decision(&at(PERSON), &task, &answer(1, send_back), &response)
                .await;
            let _ = last.unwrap();
            let moved = store.task(&task).await.unwrap();
            let expected = if send_back { "build" } else { "merge" };
            assert_eq!(run_of(&moved).step, expected);
            assert_eq!(moved.decisions[0].answered_by, Some(agent(PERSON)));

            let history = events(&server, &task).await;
            let [.., answered, stepped] = history.as_slice() else {
                panic!("{history:?}")
            };
            assert_eq!(answered["verb"], json!("decision_answered"));
            assert_eq!(
                answered["after"]["decisions"],
                json!([{"n": 1, "answered": true}, {"n": 2, "answered": true}])
            );
            assert_eq!(answered["after"]["decision"]["by"], json!(WORKER));
            assert_eq!(answered["task_rev"], stepped["task_rev"], "one commit");
            let verb = if send_back {
                "step_failed"
            } else {
                "step_passed"
            };
            assert_eq!(stepped["verb"], json!(verb));

            let person = question(DecisionAddressee::Person);
            let late = store
                .raise_decision(&at(ORCH), &task, &person, &response)
                .await;
            if send_back {
                assert_eq!(fresh(late.unwrap()).n, 3);
            } else {
                assert!(matches!(
                    late,
                    Err(StoreError::Decision(DecisionError::TooLate { .. }))
                ));
            }
        }
    });
}

/// A task with no run takes questions too; an answer that would send a run back has none to
/// send, and an unknown number is not found.
#[test]
fn a_task_without_a_run_has_decisions() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let task = create(&store, "plain").await;
        let person = question(DecisionAddressee::Person);
        let raised = store
            .raise_decision(&at(WORKER), &task, &person, &response)
            .await;
        assert_eq!(fresh(raised.unwrap()).n, 1);
        let back = store
            .answer_decision(&at(PERSON), &task, &answer(1, true), &response)
            .await
            .unwrap_err();
        assert_eq!(gate(back), GateError::NoRun);
        let unknown = store
            .answer_decision(&at(PERSON), &task, &answer(2, false), &response)
            .await
            .unwrap_err();
        assert_eq!(unknown.exit_code(), ExitCode::NotFound);
        let answered = store
            .answer_decision(&at(PERSON), &task, &answer(1, false), &response)
            .await;
        let answered = fresh(answered.unwrap());
        assert_eq!(store.task(&task).await.unwrap().decisions, [answered]);
    });
}

/// Defining a name again makes its next version, which only later runs follow.
#[test]
fn a_run_keeps_the_version_it_started_with() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let uwb = "uwb".parse().unwrap();
        let old = following(&store, "old").await;
        let mut changed = pr();
        changed["step"][0]["evidence"] = json!({"head": "sha"});
        changed["step"][2]["task"]["title"] = json!("Audit {title}");
        define(&store, &changed).await;
        let mut other = pr();
        other["name"] = json!("a-hotfix");
        define(&store, &other).await;
        let listed = store.list_procedures(&uwb).await.unwrap();
        let names: Vec<(&str, u32)> = listed
            .iter()
            .map(|p| (p.definition.name.as_str(), p.version))
            .collect();
        assert_eq!(names, [("a-hotfix", 1), ("pr", 2)]);
        let version = |n: u32| core::num::NonZeroU32::new(n);
        let first = store.get_procedure(&uwb, "pr", version(1)).await.unwrap();
        assert_eq!(
            serde_json::to_value(&first.definition).unwrap()["step"][0]["evidence"]["pr"],
            "int"
        );
        assert_eq!(
            store.get_procedure(&uwb, "pr", None).await.unwrap(),
            listed[1]
        );
        for (name, n) in [("pr", version(3)), ("prs", None), ("p", None)] {
            let missing = store.get_procedure(&uwb, name, n).await.unwrap_err();
            assert!(
                matches!(&missing, StoreError::NotFound(Missing::Procedure { .. })),
                "{missing:?}"
            );
        }
        let new = following(&store, "new").await;
        for (id, version) in [(&old, 1), (&new, 2)] {
            let task = store.task(id).await.unwrap();
            assert_eq!(run_of(&task).version, version);
        }
        // Version 1 still wants the pull request's number.
        let held = claim(&store, WORKER, &old).await;
        let mut bare = with(passing(&old, "build", &sha(1)), token(&held));
        bare.evidence = evidence(json!({"head": sha(1)}));
        let refused = send(&store, &at(WORKER), bare).await.unwrap_err();
        assert_eq!(gate(refused), GateError::Evidence("pr".into()));

        let mut broken = pr();
        broken["step"][5]["next"] = json!("build");
        let broken = serde_json::from_value(broken).unwrap();
        let refused = store
            .define_procedure(&at(ORCH), &uwb, &broken, &response)
            .await
            .unwrap_err();
        assert_eq!(refused.exit_code(), ExitCode::BadInput);
    });
}

/// A start that is refused creates no task, and takes no number.
#[test]
fn a_refused_start_creates_nothing() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let mut bare = start("pr");
        bare.evidence.clear();
        let refused = store
            .create_task_with_run(&at(ORCH), new_task("none"), &bare, &response)
            .await
            .unwrap_err();
        assert_eq!(gate(refused), GateError::Evidence("issue".into()));
        let unknown = store
            .create_task_with_run(&at(ORCH), new_task("none"), &start("rp"), &response)
            .await
            .unwrap_err();
        assert_eq!(unknown.exit_code(), ExitCode::NotFound);
        assert_eq!(create(&store, "first").await.to_string(), "uwb-1");
    });
}

/// A field a report has no use for is refused, so nobody takes it for recorded. The step's name
/// isn't read with a new head.
#[test]
fn a_report_takes_only_what_it_records() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let (task, _, _) = at_audit(&store, "fields").await;
        let mut noted = passing(&task, "ci", &sha(1));
        noted.report = Some("green".to_owned());
        let mut explained = passing(&task, "ci", &sha(1));
        explained.reason = Some("flaky".to_owned());
        let failed = report(&task, StepOutcome::Fail, "ci", json!({"run": 9}));
        let headless = report(&task, StepOutcome::Head, "ci", json!({}));
        let retried = report(&task, StepOutcome::Retry, "audit", json!({"head": sha(1)}));
        for (request, why) in [
            (noted, GateError::ReportUnused),
            (explained, GateError::ReasonUnused),
            (failed, GateError::Evidence("run".into())),
            (headless, GateError::Evidence("head".into())),
            (retried, GateError::Evidence("head".into())),
        ] {
            let refused = send(&store, &at(ORCH), request).await.unwrap_err();
            assert_eq!(gate(refused), why);
        }
        let mut anywhere = new_head(&task, &sha(2));
        anywhere.step = "head".to_owned();
        let moved = send(&store, &at(ORCH), anywhere).await.unwrap();
        assert_eq!(run_of(&moved).head, Some(sha(2)));
        let plain = create(&store, "no run").await;
        let refused = send(&store, &at(ORCH), new_head(&plain, &sha(1)))
            .await
            .unwrap_err();
        assert_eq!(gate(refused), GateError::NoRun);
        assert_eq!(
            store
                .check_gate(&agent(ORCH), None, &plain, "merge")
                .await
                .unwrap(),
            Err(GateError::NoRun)
        );
    });
}

/// A spawned task that follows a run of its own: voiding its round abandons that run, and closes
/// the task that one awaited in turn.
#[test]
fn a_void_round_reaches_a_spawned_tasks_own_run() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let review = json!({"name": "review", "step": [
            {"name": "second", "kind": "task", "task": {"title": "Second: {title}", "body": ""}}
        ]});
        define(&store, &review).await;
        let (task, _, audit) = at_audit(&store, "nested").await;
        let mut own = start("review");
        own.evidence.clear();
        let started = store
            .start_procedure(&at(ORCH), &audit, &own, &response)
            .await;
        let inner = run_of(&fresh(started.unwrap())).awaits.clone().unwrap();
        let _ = store
            .detach_procedure(&at(ORCH), &task, "by hand", &response)
            .await
            .unwrap();
        for id in [&audit, &inner] {
            let closed = store.task(id).await.unwrap();
            assert_eq!(
                closed.state().closure().unwrap().outcome,
                Outcome::Superseded
            );
        }
        let audit = store.task(&audit).await.unwrap();
        assert_eq!(run_of(&audit).ended, Some(RunEnd::Abandoned));
    });
}

/// A held void audit that follows a run of its own: however its claim ends, the task that run
/// awaits closes with it. A release, an expiry (by one task's lease, and `expire-all`), a block
/// and a close by its holder or by force each reach `void_rounds` by their own path
/// (`release_one`, `expire`, `holder_action`'s `Supersede` arm, `block`, `close`).
#[test]
fn a_held_void_audit_with_a_run_of_its_own_closes_it_when_the_claim_ends() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let review = json!({"name": "review", "step": [
            {"name": "second", "kind": "task", "task": {"title": "Second", "body": ""}}]});
        define(&store, &review).await;
        for how in [
            "release",
            "expire",
            "expire_all",
            "block",
            "close",
            "force_close",
        ] {
            let (task, _, audit) = at_audit(&store, how).await;
            let held = claim(&store, AUDITOR, &audit).await;
            let mut own = start("review");
            own.evidence.clear();
            let started = store
                .start_procedure(&at(ORCH), &audit, &own, &response)
                .await;
            let inner = run_of(&fresh(started.unwrap())).awaits.clone().unwrap();
            let _ = store
                .detach_procedure(&at(ORCH), &task, "by hand", &response)
                .await
                .unwrap();
            let still = store.task(&inner).await.unwrap();
            assert_eq!(still.status(), Status::Open, "{how}: held, so still open");
            match how {
                "release" => {
                    let ended = store
                        .release(&at(AUDITOR), &audit, &held.token, None, &response)
                        .await;
                    let _ = ended.unwrap();
                }
                "expire" => drop(store.expire_leases(later(7200)).await.unwrap()),
                "expire_all" => drop(store.expire_all(t0()).await.unwrap()),
                "block" => {
                    let block = BlockRequest {
                        task: audit.clone(),
                        on: BlockedOn::Person,
                        reason: "stuck".into(),
                        credential: token(&held),
                    };
                    drop(store.block(&at(AUDITOR), block, &response).await.unwrap());
                }
                "close" => {
                    let by_holder = close(&audit, Outcome::Superseded, token(&held));
                    drop(
                        store
                            .close(&at(AUDITOR), by_holder, &response)
                            .await
                            .unwrap(),
                    );
                }
                _ => {
                    let forced = close(&audit, Outcome::Superseded, Credential::Force);
                    drop(store.close(&at(ORCH), forced, &response).await.unwrap());
                }
            }
            for id in [&audit, &inner] {
                let ended = store.task(id).await.unwrap();
                assert_eq!(ended.status(), Status::Closed, "{how}: {id}");
            }
        }
    });
}

/// The report is written in the event of the `work` step's pass, even when a new head passed a
/// `decision` step on its way, in an event before it.
#[test]
fn a_report_is_written_in_the_work_steps_event() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let rework = json!({"name": "rework", "head": "head", "on_new_head": "ask", "step": [
            {"name": "ask", "kind": "decision", "next": "build"},
            {"name": "build", "kind": "work", "evidence": {"head": "sha"}, "next": "audit"},
            {"name": "audit", "kind": "task", "task": {"title": "Audit", "body": ""}}]});
        define(&store, &rework).await;
        let mut own = start("rework");
        own.evidence.clear();
        let task = create(&store, "reworked").await;
        let started = store
            .start_procedure(&at(ORCH), &task, &own, &response)
            .await;
        let _ = started.unwrap();
        let held = claim(&store, WORKER, &task).await;
        let mut build = with(passing(&task, "build", &sha(1)), token(&held));
        build.evidence = evidence(json!({"head": sha(1)}));
        let _ = send(&store, &at(WORKER), build).await.unwrap();
        let history = events(&server, &task).await;
        // The pass of `build` is the last event, and the only one that tells the report. Before
        // it, the new head reset the run to `ask`, which passed on its own.
        let verbs = verbs(&history);
        assert_eq!(
            verbs[verbs.len() - 3..],
            ["step_reset", "step_passed", "step_passed"]
        );
        let told: Vec<usize> = (0..history.len())
            .filter(|n| history[*n]["after"]["report"].as_str().is_some())
            .collect();
        assert_eq!(told, [history.len() - 1], "{history:?}");
        assert_eq!(history[told[0]]["after"]["step"], json!("audit"));
    });
}

/// A run's end closes its task as `done`, which makes ready what the task blocked: its `rev`
/// moves, as any close's does, so a claim of it that read it as blocked conflicts.
#[test]
fn a_runs_end_bumps_what_its_task_blocked() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let solo = json!({"name": "solo", "step": [{"name": "build", "kind": "work"}]});
        define(&store, &solo).await;
        let mut own = start("solo");
        own.evidence.clear();
        let task = fresh(
            store
                .create_task_with_run(&at(ORCH), new_task("blocker"), &own, &response)
                .await
                .unwrap(),
        )
        .id;
        let waiting = create(&store, "waiting").await;
        let link =
            muster_core::Link::new(muster_core::LinkKind::Blocks, task.clone(), waiting.clone());
        let _ = fresh(
            store
                .link(&at(ORCH), link.unwrap(), &response)
                .await
                .unwrap(),
        );
        let before = rev(&store, &waiting).await;
        let held = claim(&store, WORKER, &task).await;
        let mut build = with(passing(&task, "build", &sha(1)), token(&held));
        build.evidence.clear();
        let ended = send(&store, &at(WORKER), build).await.unwrap();
        assert_eq!(ended.status(), Status::Closed);
        assert_eq!(rev(&store, &waiting).await, before + 1);
    });
}

/// A verdict that revives its expired claim gives the audit back to its holder, so if the audit
/// follows a run of its own, started at a `work` step after the claim ended, that run records
/// the holder as an author, as any revival there does.
#[test]
fn a_verdict_that_revives_a_work_steps_holder_records_it() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let fixing = json!({"name": "fixing", "step": [{"name": "fix", "kind": "work"}]});
        define(&store, &fixing).await;
        let (task, _, audit) = at_audit(&store, "its own run").await;
        let held = claim(&store, AUDITOR, &audit).await;
        let late = later(7200);
        let _ = store.expire_leases(late).await.unwrap();
        let mut own = start("fixing");
        own.evidence.clear();
        let started = store
            .start_procedure(&when(ORCH, late), &audit, &own, &response)
            .await;
        assert!(run_of(&fresh(started.unwrap())).authors.is_empty());
        let verdict = with(passing(&task, "audit", &sha(1)), token(&held));
        let _ = send(&store, &when(AUDITOR, late), verdict).await.unwrap();
        let audit = store.task(&audit).await.unwrap();
        assert_eq!(audit.claim().unwrap().agent, agent(AUDITOR));
        assert!(run_of(&audit).authors.contains(&agent(AUDITOR)));
    });
}

/// The board lists live runs only, the longest at its step first, by project, procedure and
/// step.
#[test]
fn the_board_lists_live_runs() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let (audited, _, _) = at_audit(&store, "audited").await;
        let building = following(&store, "building").await;
        let (ended, _, _) = at_audit(&store, "ended").await;
        let _ = store
            .detach_procedure(&at(ORCH), &ended, "by hand", &response)
            .await
            .unwrap();
        let retry = report(&audited, StepOutcome::Retry, "audit", json!({}));
        let _ = send(&store, &when(ORCH, later(60)), retry).await.unwrap();
        let list = async |project: Option<&str>, procedure: Option<&str>, step: Option<&str>| {
            let filter = RunFilter {
                project: project.map(|p| p.parse().unwrap()),
                procedure: procedure.map(str::to_owned),
                step: step.map(str::to_owned),
            };
            let runs = store.list_runs(&filter).await?;
            Ok::<_, StoreError>(runs.into_iter().map(|r| r.task).collect::<Vec<_>>())
        };
        let both = [building.clone(), audited.clone()];
        for project in [None, Some("uwb")] {
            assert_eq!(list(project, None, None).await.unwrap(), both);
            assert_eq!(list(project, Some("pr"), None).await.unwrap(), both);
            assert_eq!(list(project, Some("rp"), None).await.unwrap(), []);
            assert_eq!(list(project, None, Some("audit")).await.unwrap(), both[1..]);
        }
        let unknown = list(Some("nope"), None, None).await.unwrap_err();
        assert_eq!(unknown.exit_code(), ExitCode::NotFound);
        let all = store.list_runs(&RunFilter::default()).await.unwrap();
        assert_eq!((all[1].round, all[1].since), (2, later(60)));
        assert_eq!(all[1].version.get(), 1);
    });
}

/// A claim of the next ready task passes over an audit its claimer may not take, and over a
/// task whose run waits, and takes what is left.
#[test]
fn a_claim_of_the_next_ready_task_passes_over_an_excluded_audit() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let next = |who: &'static str| {
            let store = store.clone();
            async move {
                let query = ReadyQuery {
                    project: Some("uwb".parse().unwrap()),
                    labels: std::collections::BTreeSet::new(),
                    limit: core::num::NonZeroU32::MIN,
                };
                let mut request = by_id(&"uwb-1".parse().unwrap());
                request.target = ClaimTarget::NextReady(query);
                store.claim(&at(who), request, &response).await.map(fresh)
            }
        };
        let (task, held, audit) = at_audit(&store, "next").await;
        // The run waits at `audit`, so its task isn't ready once nobody holds it.
        let _ = store
            .release(&at(WORKER), &task, &held.token, None, &response)
            .await
            .unwrap();
        let none = next(WORKER).await.unwrap_err();
        assert!(matches!(none, StoreError::NotFound(Missing::ReadyTask)));
        let after = create(&store, "after it").await;
        assert_eq!(next(WORKER).await.unwrap().task, after);
        assert_eq!(next(AUDITOR).await.unwrap().task, audit);
    });
}
