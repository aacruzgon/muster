use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;

use muster_core::{
    BlockedOn, Claim, ClaimEnd, ClaimEpoch, ClaimMode, ClaimToken, DisplayStatus, LastClaim,
    Priority, RenewMode, Repeat, Revision, Status, Task, TaskKind, TaskParts, TaskState, Title,
};
use serde::de::DeserializeOwned;

use super::*;

const TOKEN: &str = "abababababababababababababababababababababababababababababababab";
const OLD_TOKEN: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";

fn held_task() -> Task {
    let t0: jiff::Timestamp = "2026-11-24T00:00:00Z".parse().unwrap();
    let e1 = ClaimEpoch::NEVER.next().unwrap();
    let e2 = e1.next().unwrap();
    Task::new(TaskParts {
        procedure: None,
        serves: None,
        decisions: Vec::new(),
        id: "uwb-17".parse().unwrap(),
        title: Title::new("Fix the parser").unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        state: TaskState::InProgress(Claim {
            agent: "mac:w1".parse().unwrap(),
            token: ClaimToken::from_hex(TOKEN).unwrap(),
            epoch: e2,
            claimed_at: t0,
            lease_until: t0 + jiff::SignedDuration::from_mins(15),
            lease: None,
        }),
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        last_claim: Some(LastClaim {
            agent: "mac:w0".parse().unwrap(),
            token: ClaimToken::from_hex(OLD_TOKEN).unwrap(),
            epoch: e1,
            ended: ClaimEnd::Expired,
        }),
        claim_epoch: e2,
        defer_until: None,
        rank: None,
        rev: Revision::FIRST,
        created_by: Some("mac:w9".parse().unwrap()),
        created_at: t0,
        updated_at: t0,
    })
    .unwrap()
}

#[test]
fn no_task_response_carries_a_claim_token() {
    let task = held_task();
    // The stored record does carry them: that is why responses never send it.
    let stored = serde_json::to_string(&task).unwrap();
    assert!(stored.contains(TOKEN) && stored.contains(OLD_TOKEN));

    let view = TaskView::from(&task);
    let list = serde_json::to_string(&TaskList {
        tasks: vec![view.clone()],
        next: None,
    })
    .unwrap();
    let detail = serde_json::to_string(&TaskDetail {
        task: view.clone(),
        links: Vec::new(),
        place: None,
        notes: None,
        events: None,
        notes_next: None,
        events_next: None,
    })
    .unwrap();
    let line = serde_json::to_string(&ExportLine::Task(Box::new(view.clone()))).unwrap();
    for json in [&list, &detail, &line] {
        assert!(!json.contains(TOKEN), "{json}");
        assert!(!json.contains(OLD_TOKEN), "{json}");
        assert!(!json.contains("token"), "{json}");
    }
    assert!(list.contains(r#""schema":"muster.task/1""#), "{list}");
    assert!(list.contains(r#""agent":"mac:w1""#), "{list}");
    let back: TaskView = serde_json::from_str(&serde_json::to_string(&view).unwrap()).unwrap();
    assert_eq!(back, view);
}

/// A client reads a task without `created_by` (one from an older server, or created before it
/// was recorded), and the document doesn't require it.
#[test]
fn a_tasks_creator_is_optional() {
    let mut task = serde_json::to_value(TaskView::from(&held_task())).unwrap();
    assert_eq!(task["created_by"], "mac:w9");
    task.as_object_mut().unwrap().remove("created_by");
    let view: TaskView = serde_json::from_value(task.clone()).unwrap();
    assert_eq!(view.created_by, None);
    assert_eq!(serde_json::to_value(&view).unwrap(), task);
    let doc = serde_json::to_value(openapi()).unwrap();
    let schema = &doc["components"]["schemas"]["TaskView"];
    assert_eq!(schema["properties"]["created_by"]["type"], "string");
    let required = schema["required"].as_array().unwrap();
    assert!(!required.contains(&json!("created_by")), "{required:?}");
}

#[test]
fn the_document_is_openapi_3_2_0() {
    let json = serde_json::to_string(&openapi()).unwrap();
    assert!(json.starts_with(r#"{"openapi":"3.2.0""#), "{}", &json[..40]);
    assert_eq!(OPENAPI_VERSION, "3.2.0");
}

#[test]
fn every_operation_names_declared_schemas_and_has_a_unique_id() {
    let doc = serde_json::to_value(openapi()).unwrap();
    let schemas = &doc["components"]["schemas"];
    let mut ids = BTreeSet::new();
    for op in OPERATIONS {
        assert!(ids.insert(op.id), "duplicate operationId {}", op.id);
        for name in op.body.iter().chain(op.response.iter()) {
            assert!(schemas.get(name).is_some(), "{}: no schema {name}", op.id);
        }
        if matches!(op.method, Method::Get) {
            assert!(op.body.is_none(), "{} reads with a body", op.id);
        }
    }
    assert!(schemas.get("Problem").is_some());
}

#[test]
fn enum_schemas_list_the_core_wire_names() {
    let doc = serde_json::to_value(openapi()).unwrap();
    let status = &doc["components"]["schemas"]["TaskView"]["properties"]["status"]["enum"];
    assert_eq!(
        status,
        &serde_json::json!(["open", "in_progress", "blocked", "closed"])
    );
    let kind = &doc["components"]["schemas"]["LinkBody"]["properties"]["kind"]["enum"];
    assert_eq!(
        kind,
        &serde_json::json!(["blocks", "parent_of", "relates_to", "duplicates"])
    );
}

#[test]
fn a_body_gives_a_token_or_force_not_both() {
    let both: CloseBody = serde_json::from_str(&format!(
        r#"{{"token":"{TOKEN}","force":true,"outcome":"wontfix"}}"#
    ))
    .unwrap();
    assert_eq!(both.credential(), Err(TokenAndForce));
    let force: BlockBody =
        serde_json::from_str(r#"{"force":true,"on":"person","reason":"hung"}"#).unwrap();
    assert_eq!(force.credential(), Ok(muster_core::Credential::Force));
}

/// The stream's item schemas, checked byte for byte: oasdiff doesn't classify
/// changes inside an `itemSchema` (oasdiff #1167), so this snapshot stands in for it.
/// Rewrite it with `MUSTER_UPDATE_GOLDENS=1 cargo test -p muster-api`.
#[test]
fn the_stream_item_schemas_match_their_snapshot() {
    let doc = serde_json::to_value(openapi()).unwrap();
    let schemas = &doc["components"]["schemas"];
    let mut snap = serde_json::Map::new();
    for name in ["StreamItem", "HistoryView", "ActorView"] {
        snap.insert(name.into(), schemas[name].clone());
    }
    let got = serde_json::to_string_pretty(&snap).unwrap() + "\n";
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/stream-item.schema.json"
    );
    if std::env::var_os("MUSTER_UPDATE_GOLDENS").is_some() {
        std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
        std::fs::write(path, &got).unwrap();
    }
    let want = std::fs::read_to_string(path).unwrap();
    assert_eq!(
        got, want,
        "the stream item schemas changed; see the doc comment"
    );
}

#[test]
fn a_blank_search_is_refused_before_the_database() {
    for q in ["", "   "] {
        let params = serde_json::json!({ "q": q });
        assert!(
            serde_json::from_value::<SearchParams>(params).is_err(),
            "{q:?}"
        );
    }
    let ok: SearchParams = serde_json::from_value(serde_json::json!({ "q": "relay" })).unwrap();
    assert_eq!(ok.q.as_str(), "relay");
}

#[test]
fn a_note_hit_is_shown_as_its_task_with_where_it_matched() {
    let hit = SearchHitView {
        task: TaskView::from(&held_task()),
        matched: [muster_core::SearchField::Notes.into()].into(),
    };
    let json = serde_json::to_value(SearchResults { hits: vec![hit] }).unwrap();
    assert_eq!(json["hits"][0]["task"]["id"], "uwb-17");
    assert_eq!(json["hits"][0]["matched"], serde_json::json!(["notes"]));
    // No hit carries a claim token, any more than a task list does.
    assert!(!json.to_string().contains(TOKEN));
}

#[test]
fn search_hits_list_where_they_matched_in_rank_order() {
    let doc = serde_json::to_value(openapi()).unwrap();
    let matched = &doc["components"]["schemas"]["SearchHitView"]["properties"]["matched"];
    assert_eq!(
        matched["items"]["enum"],
        serde_json::json!(["title", "body", "notes"])
    );
    assert_eq!(matched["minItems"], 1);
    let search = OPERATIONS.iter().find(|op| op.id == "searchTasks").unwrap();
    assert_eq!(search.response, Some("SearchResults"));
}

/// `createTask`'s answer is the task and one more field: every property of `TaskView` as it is
/// there, `similar` optional, and nothing else, so an older CLI goes on reading the task.
#[test]
fn a_created_task_is_the_task_and_the_similar_ones() {
    let doc = serde_json::to_value(openapi()).unwrap();
    let schemas = &doc["components"]["schemas"];
    let (task, mut created) = (&schemas["TaskView"], schemas["CreatedTaskView"].clone());
    assert_eq!(created["required"], task["required"]);
    let similar = created["properties"]
        .as_object_mut()
        .unwrap()
        .remove("similar")
        .unwrap();
    assert_eq!(created["properties"], task["properties"]);
    assert_eq!(
        similar["items"]["$ref"],
        "#/components/schemas/SimilarTaskView"
    );

    let view = TaskView::from(&held_task());
    let plain = CreatedTaskView {
        task: view.clone(),
        similar: Vec::new(),
    };
    // With none to name, the answer is byte for byte what it was.
    assert_eq!(
        serde_json::to_string(&plain).unwrap(),
        serde_json::to_string(&view).unwrap()
    );
}

#[test]
fn a_release_note_is_progress_unless_the_body_names_its_kind() {
    let plain: ReleaseBody = serde_json::from_str(&format!(
        r#"{{"token":"{TOKEN}","note":"ran out of time"}}"#
    ))
    .unwrap();
    assert_eq!(
        plain.note(),
        Some((muster_core::NoteKind::Progress, "ran out of time"))
    );
    // `rex-agent close` leaves the worker's last report as a `report` note.
    let report: ReleaseBody = serde_json::from_str(&format!(
        r#"{{"token":"{TOKEN}","note":"the last report","note_kind":"report"}}"#
    ))
    .unwrap();
    assert_eq!(
        report.note(),
        Some((muster_core::NoteKind::Report, "the last report"))
    );
    let silent: ReleaseBody = serde_json::from_str(&format!(r#"{{"token":"{TOKEN}"}}"#)).unwrap();
    assert_eq!(silent.note(), None);
    assert!(
        serde_json::from_str::<ReleaseBody>(&format!(
            r#"{{"token":"{TOKEN}","note":"x","note_kind":"diary"}}"#
        ))
        .is_err(),
        "an unknown kind is refused"
    );
    let back: ReleaseBody = serde_json::from_str(&serde_json::to_string(&report).unwrap()).unwrap();
    assert_eq!(back, report);

    let doc = serde_json::to_value(openapi()).unwrap();
    let schema = &doc["components"]["schemas"]["ReleaseBody"];
    assert_eq!(schema["properties"]["note_kind"]["default"], "progress");
    assert_eq!(
        schema["properties"]["note_kind"]["enum"],
        serde_json::json!([
            "progress", "finding", "question", "report", "comment", "outside"
        ])
    );
    assert_eq!(schema["required"], serde_json::json!(["token"]));
}

/// A note's source and `withheld` are left out when there is nothing to say, so a note without
/// them reads and writes as it always did; a source that isn't one line of 1 to 300 characters
/// is refused.
#[test]
fn a_notes_source_is_optional_and_checked_at_the_boundary() {
    let plain = json!({"kind": "comment", "body": "b"});
    let body: NoteBody = serde_json::from_value(plain.clone()).unwrap();
    assert_eq!(body.source, None);
    assert_eq!(serde_json::to_value(&body).unwrap(), plain);
    let null = json!({"kind": "comment", "body": "b", "source": null});
    assert_eq!(serde_json::from_value::<NoteBody>(null).unwrap(), body);
    let with = |source: &str| {
        let body = json!({"kind": "outside", "body": "b", "source": source});
        serde_json::from_value::<NoteBody>(body)
    };
    let longest = "s".repeat(300);
    assert_eq!(with(&longest).unwrap().source.unwrap().as_str(), longest);
    for refused in ["", " ", "two\nlines", &format!("{longest}s")] {
        assert!(with(refused).is_err(), "{refused:?}");
    }

    let mut note = muster_core::Note {
        task: "uwb-1".parse().unwrap(),
        author: "mac:w1".parse().unwrap(),
        kind: muster_core::NoteKind::Comment,
        body: "b".into(),
        created_at: t0(),
        source: None,
    };
    let view = serde_json::to_value(NoteView::from(&note)).unwrap();
    assert_eq!(view.get("source"), None);
    assert_eq!(view.get("withheld"), None);
    let read: NoteView = serde_json::from_value(view).unwrap();
    assert_eq!((read.source, read.withheld), (None, false));
    note.source = Some("s".parse().unwrap());
    let view = serde_json::to_value(NoteView::from(&note)).unwrap();
    assert_eq!(view["source"], "s");
}

/// The text of a note from outside is withheld unless the answer asks for the whole note: in its
/// place there is its length, and `withheld` says so. Every other kind keeps its text.
#[test]
fn a_note_from_outside_is_shown_without_its_text() {
    for kind in muster_core::NoteKind::ALL {
        let note = muster_core::Note {
            task: "uwb-1".parse().unwrap(),
            author: "pc:ci-reporter".parse().unwrap(),
            kind,
            body: "ñandú\n".into(),
            created_at: t0(),
            source: Some("s".parse().unwrap()),
        };
        let whole = NoteView::whole(&note);
        assert_eq!((whole.body.as_str(), whole.withheld), ("ñandú\n", false));
        let shown = NoteView::from(&note);
        if kind == muster_core::NoteKind::Outside {
            let line = "Withheld: 6 characters from outside, for a person to read.";
            assert_eq!((shown.body.as_str(), shown.withheld), (line, true));
            let rest = NoteView {
                body: whole.body.clone(),
                withheld: false,
                ..shown
            };
            assert_eq!(rest, whole, "only the text differs");
        } else {
            assert_eq!(shown, whole, "{kind:?}");
        }
    }
}

#[test]
fn a_bad_project_name_is_refused_at_the_boundary() {
    let body = |name: &str| {
        serde_json::from_value::<CreateProjectBody>(serde_json::json!({"key": "uwb", "name": name}))
    };
    assert_eq!(
        body("UWB positioning").unwrap().name.as_str(),
        "UWB positioning"
    );
    assert_eq!(
        body(&"é".repeat(100))
            .unwrap()
            .name
            .as_str()
            .chars()
            .count(),
        100
    );
    for bad in ["", "   ", "two\nlines", "tab\there", &"x".repeat(101)] {
        assert!(body(bad).is_err(), "{bad:?}");
    }
    // A project read back, or imported, carries a name under the same rules.
    let project = muster_core::Project {
        key: "uwb".parse().unwrap(),
        name: "UWB".parse().unwrap(),
        repos: Vec::new(),
        next_number: muster_core::TaskNumber::FIRST,
        roadmap: None,
        created_at: "2026-11-24T00:00:00Z".parse().unwrap(),
    };
    let mut line = serde_json::to_value(ExportLine::Project(ProjectView::from(&project))).unwrap();
    assert!(
        serde_json::from_value::<ExportLine>(line.clone()).is_ok(),
        "{line}"
    );
    line["name"] = "two\nlines".into();
    assert!(serde_json::from_value::<ExportLine>(line).is_err());

    let doc = serde_json::to_value(openapi()).unwrap();
    for schema in ["CreateProjectBody", "ProjectView"] {
        let name = &doc["components"]["schemas"][schema]["properties"]["name"];
        assert_eq!(
            (name["minLength"].clone(), name["maxLength"].clone()),
            (1.into(), 100.into()),
            "{schema}"
        );
    }
}

#[test]
fn a_project_view_keeps_the_projects_name() {
    let project = muster_core::Project {
        key: "uwb".parse().unwrap(),
        name: "UWB positioning".parse().unwrap(),
        repos: Vec::new(),
        next_number: muster_core::TaskNumber::FIRST,
        roadmap: None,
        created_at: "2026-11-24T00:00:00Z".parse().unwrap(),
    };
    let view = ProjectView::from(&project);
    assert_eq!(view.name, project.name);
    let json = serde_json::to_value(&view).unwrap();
    assert_eq!(json["name"], "UWB positioning");
    assert_eq!(serde_json::from_value::<ProjectView>(json).unwrap(), view);
}

/// The schema of `name`, with its `oneOf` arms.
fn arms(name: &str) -> Vec<serde_json::Value> {
    let doc = serde_json::to_value(openapi()).unwrap();
    doc["components"]["schemas"][name]["oneOf"]
        .as_array()
        .unwrap_or_else(|| panic!("{name} isn't a oneOf"))
        .clone()
}

/// Whether every arm of a `oneOf` requires exactly what it declares, and is closed.
fn arm_shape(arm: &serde_json::Value) -> bool {
    let declared: BTreeSet<_> = arm["properties"].as_object().unwrap().keys().collect();
    let required: BTreeSet<_> = arm["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(declared.len(), required.len(), "{arm}");
    assert!(declared.iter().all(|d| required.contains(*d)), "{arm}");
    arm["additionalProperties"] == false
}

#[test]
fn a_repo_view_is_read_open_in_a_response_and_closed_in_a_request() {
    let valid = [
        serde_json::json!({"by": "remote", "url": "git@github.com:o/r.git"}),
        serde_json::json!({"by": "path", "machine": "mac", "path": "/work/r"}),
    ];
    for json in valid {
        let view: RepoView = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&view).unwrap(), json);
        let body: MapRepoBody = serde_json::from_value(serde_json::json!({"repo": json})).unwrap();
        assert_eq!(body.repo, view);
        // A field a newer server adds is ignored by the view...
        let mut extra = json;
        extra["extra"] = serde_json::json!(1);
        assert_eq!(
            serde_json::from_value::<RepoView>(extra.clone()).unwrap(),
            view
        );
        // ...and refused in a request, as every request body refuses one.
        let e =
            serde_json::from_value::<MapRepoBody>(serde_json::json!({"repo": extra})).unwrap_err();
        assert!(e.to_string().contains("unknown field `extra`"), "{e}");
    }
    // A remote with a path's field, and a path with a remote's, are refused in a request.
    for mixed in [
        serde_json::json!({"by": "remote", "url": "git@github.com:o/r.git", "path": "/p"}),
        serde_json::json!({"by": "path", "machine": "mac", "path": "/p", "url": "u"}),
    ] {
        let e =
            serde_json::from_value::<MapRepoBody>(serde_json::json!({"repo": mixed})).unwrap_err();
        assert!(e.to_string().contains("unknown field"), "{e}");
    }
    // A request's repo is still checked as the view's is: a bad remote is refused.
    let bad = serde_json::json!({"repo": {"by": "remote", "url": "no host"}});
    assert!(serde_json::from_value::<MapRepoBody>(bad).is_err());
    // The schemas say the same: the view's arms are open, the request's closed, and each
    // requires what it declares.
    let open = arms("RepoView");
    assert_eq!(open.len(), 2);
    assert!(open.iter().all(|arm| !arm_shape(arm)));
    let doc = serde_json::to_value(openapi()).unwrap();
    let closed = doc["components"]["schemas"]["MapRepoBody"]["properties"]["repo"]["oneOf"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(closed.len(), 2);
    assert!(closed.iter().all(arm_shape));
}

#[test]
fn an_actor_view_is_an_agent_or_the_system_and_nothing_else() {
    let agent = ActorView::Agent("mac:w1".parse().unwrap());
    let system = ActorView::System(muster_core::SystemActor::Reaper.into());
    assert_eq!(
        serde_json::to_value(&agent).unwrap(),
        serde_json::json!({"agent": "mac:w1"})
    );
    assert_eq!(
        serde_json::to_value(&system).unwrap(),
        serde_json::json!({"system": "reaper"})
    );
    for view in [agent, system] {
        let back: ActorView = serde_json::from_value(serde_json::to_value(&view).unwrap()).unwrap();
        assert_eq!(back, view);
    }
    // A part of `musterd` added after this build is kept by name.
    let newer: ActorView =
        serde_json::from_value(serde_json::json!({"system": "notifier"})).unwrap();
    assert_eq!(
        newer,
        ActorView::System(Growing::Unknown("notifier".into()))
    );
    // Neither, both, and an extra field are all refused: an actor's one field is its form.
    for bad in [
        serde_json::json!({}),
        serde_json::json!({"agent": "mac:w1", "system": "reaper"}),
        serde_json::json!({"agent": "mac:w1", "extra": 1}),
        serde_json::json!({"system": "reaper", "extra": 1}),
        serde_json::json!({"system": 7}),
    ] {
        assert!(
            serde_json::from_value::<ActorView>(bad.clone()).is_err(),
            "{bad}"
        );
    }
    // The schema: exactly two forms, each requiring its one field and no other.
    let arms = arms("ActorView");
    let forms: Vec<_> = arms
        .iter()
        .map(|arm| {
            assert_eq!(arm["additionalProperties"], false, "{arm}");
            assert_eq!(arm["properties"].as_object().unwrap().len(), 1, "{arm}");
            arm["required"].clone()
        })
        .collect();
    assert_eq!(
        forms,
        [serde_json::json!(["agent"]), serde_json::json!(["system"])]
    );
}

#[test]
fn a_history_entry_shows_who_made_it() {
    let entry = |actor| muster_core::HistoryEntry {
        id: "ev1".parse().unwrap(),
        task: None,
        actor,
        verb: muster_core::EventVerb::Created,
        before: None,
        after: None,
        at: "2026-11-24T00:00:00Z".parse().unwrap(),
    };
    let by_agent =
        HistoryView::try_from(&entry(muster_core::Actor::Agent("mac:w1".parse().unwrap())))
            .unwrap();
    let by_reaper = HistoryView::try_from(&entry(muster_core::Actor::System(
        muster_core::SystemActor::Reaper,
    )))
    .unwrap();
    assert_eq!(by_agent.actor, ActorView::Agent("mac:w1".parse().unwrap()));
    assert_eq!(
        by_reaper.actor,
        ActorView::System(muster_core::SystemActor::Reaper.into())
    );
}

/// The `oneOf` arm of `name` whose fields are exactly `json`'s, with every constant
/// (`by`'s one value) equal to `json`'s: the hand-written schema and serde agree on it.
fn the_arm_for(name: &str, json: &serde_json::Value) -> usize {
    let keys: BTreeSet<_> = json.as_object().unwrap().keys().cloned().collect();
    let fits: Vec<_> = arms(name)
        .iter()
        .enumerate()
        .filter(|(_, arm)| {
            let props = arm["properties"].as_object().unwrap();
            props.keys().cloned().collect::<BTreeSet<_>>() == keys
                && props.iter().all(|(k, p)| match p["enum"].as_array() {
                    Some(values) => values.contains(&json[k]),
                    None => true,
                })
        })
        .map(|(i, _)| i)
        .collect();
    assert_eq!(fits.len(), 1, "{name}: {json} fits arms {fits:?}");
    fits[0]
}

#[test]
fn the_hand_written_schemas_name_exactly_the_fields_serde_writes() {
    // Every form of each type, as serde writes it, fits one arm of its schema, and each
    // arm is some form's: a field renamed in the type, or a form added, fails here.
    let repos = [
        RepoView::Remote {
            url: "git@github.com:o/r.git".parse().unwrap(),
        },
        RepoView::Path {
            machine: "mac".parse().unwrap(),
            path: "/work/r".into(),
        },
    ];
    let fitted: BTreeSet<_> = repos
        .iter()
        .map(|r| the_arm_for("RepoView", &serde_json::to_value(r).unwrap()))
        .collect();
    assert_eq!(fitted.len(), arms("RepoView").len());
    let actors = [
        ActorView::Agent("mac:w1".parse().unwrap()),
        ActorView::System(muster_core::SystemActor::Reaper.into()),
    ];
    let fitted: BTreeSet<_> = actors
        .iter()
        .map(|a| the_arm_for("ActorView", &serde_json::to_value(a).unwrap()))
        .collect();
    assert_eq!(fitted.len(), arms("ActorView").len());
    // `system`'s values are `SystemActor`'s, all of them.
    let system = &arms("ActorView")[1]["properties"]["system"]["enum"];
    for s in [
        muster_core::SystemActor::Reaper,
        muster_core::SystemActor::Admin,
    ] {
        assert!(
            system
                .as_array()
                .unwrap()
                .contains(&serde_json::to_value(s).unwrap()),
            "{system}"
        );
    }
}

// ---- What `/v1` promises as it grows (docs/versioning.md) ------------------------------

use serde_json::{Value, json};

fn t0() -> jiff::Timestamp {
    "2026-11-24T00:00:00Z".parse().unwrap()
}

/// Reads `json` as `T` and writes it back, as a client that passes an answer on does.
fn reread<T: serde::de::DeserializeOwned + serde::Serialize>(json: Value) -> Result<Value, String> {
    serde_json::from_value::<T>(json)
        .map(|t| serde_json::to_value(t).unwrap())
        .map_err(|e| e.to_string())
}

/// How a client reads one kind of answer.
type Reader = fn(Value) -> Result<Value, String>;

/// One of each answer `/v1` gives, every optional field filled, as `musterd` writes it;
/// and how a client reads it.
#[expect(clippy::too_many_lines, reason = "one of each answer, written out")]
fn every_response() -> Vec<(&'static str, Value, Reader)> {
    let held = TaskView::from(&held_task());
    let mut closed = held.clone();
    closed.status = muster_core::Status::Closed.into();
    closed.claim = None;
    closed.outcome = Some(muster_core::Outcome::Done.into());
    closed.report = Some("fixed".into());
    closed.defer_until = Some(t0());
    let mut blocked = held.clone();
    blocked.status = muster_core::Status::Blocked.into();
    blocked.claim = None;
    blocked.blocked = Some(BlockedView {
        reason: "waits on the PC".into(),
        on: muster_core::BlockedOn::External.into(),
        since: t0(),
    });
    let created = CreatedTaskView {
        task: held.clone(),
        similar: vec![SimilarTaskView {
            id: "uwb-9".parse().unwrap(),
            title: Title::new("Fix the decoder's drops").unwrap(),
            status: muster_core::Status::Closed.into(),
            outcome: Some(muster_core::Outcome::Done.into()),
        }],
    };
    let link = LinkView {
        kind: muster_core::LinkKind::Blocks.into(),
        from: "uwb-17".parse().unwrap(),
        to: "uwb-18".parse().unwrap(),
    };
    let note = NoteView {
        task: "uwb-17".parse().unwrap(),
        author: "mac:w1".parse().unwrap(),
        kind: muster_core::NoteKind::Finding.into(),
        body: "it drops frames".into(),
        created_at: t0(),
        source: Some("https://example.com/pull/1#issuecomment-2".parse().unwrap()),
        withheld: true,
    };
    let by_agent = HistoryView {
        id: "ev1".parse().unwrap(),
        task: Some("uwb-17".parse().unwrap()),
        actor: ActorView::Agent("mac:w1".parse().unwrap()),
        verb: muster_core::EventVerb::Edited.into(),
        before: Some(json!({"title": "old"})),
        after: Some(json!({"title": "new"})),
        at: t0(),
    };
    let by_reaper = HistoryView {
        actor: ActorView::System(muster_core::SystemActor::Reaper.into()),
        verb: muster_core::EventVerb::Expired.into(),
        ..by_agent.clone()
    };
    let project = ProjectView {
        key: "uwb".parse().unwrap(),
        name: "UWB".parse().unwrap(),
        repos: vec![
            RepoView::Remote {
                url: "git@github.com:o/r.git".parse().unwrap(),
            },
            RepoView::Path {
                machine: "mac".parse().unwrap(),
                path: "/work/r".into(),
            },
        ],
        next_number: muster_core::TaskNumber::FIRST,
        roadmap: Some("uwb-1".parse().unwrap()),
        created_at: t0(),
    };
    let subscription = SubscriptionView {
        agent: "mac:orch-ad".parse().unwrap(),
        project: Some("uwb".parse().unwrap()),
        notices: muster_core::NoticeKind::SUBSCRIBER
            .map(Growing::Known)
            .into(),
        expires_at: Some(t0()),
    };
    let worker = AgentView::new(
        &muster_core::Agent {
            id: "mac:w-build-3".parse().unwrap(),
            kind: muster_core::AgentKind::Claude,
            model: Some("opus".into()),
            launcher: Some("rex-agent".into()),
            run: Some("w-build-3".into()),
            orchestrator: Some("debian:orch".parse().unwrap()),
            first_seen: t0(),
            last_seen: t0(),
            retired_at: None,
        },
        vec!["uwb-17".parse().unwrap()],
    )
    .with_watching(["uwb".parse().unwrap()].into(), true);
    let human = AgentView::new(
        &muster_core::Agent {
            id: "mac:human".parse().unwrap(),
            kind: muster_core::AgentKind::Human,
            model: None,
            launcher: None,
            run: None,
            orchestrator: None,
            first_seen: t0(),
            last_seen: t0(),
            retired_at: Some(t0()),
        },
        Vec::new(),
    );
    let machines = MachineList::of(&[
        muster_core::MachineSample {
            machine: "debian".parse().unwrap(),
            at: t0(),
            reading: MachineReport {
                cpus: 16,
                load: 2.5,
                cpu_pressure: Some(1.25),
                memory_total_mib: 64_000,
                memory_available_mib: 20_000,
                memory_pressure: Some(0.0),
                memory_level: None,
                swap_total_mib: 0,
                swap_used_mib: 0,
                disk_total_mib: 1_000,
                disk_free_mib: 500,
                gpus: vec![GpuBody {
                    busy_percent: 87,
                    memory_used_mib: 6_000,
                    memory_total_mib: 8_192,
                }],
            }
            .into(),
        },
        muster_core::MachineSample {
            machine: "mac".parse().unwrap(),
            at: t0(),
            reading: MachineReport {
                cpus: 11,
                load: 3.0,
                cpu_pressure: None,
                memory_total_mib: 18_432,
                memory_available_mib: 9_000,
                memory_pressure: None,
                memory_level: Some(muster_core::MemoryLevel::Warn),
                swap_total_mib: 3_072,
                swap_used_mib: 2_465,
                disk_total_mib: 471_482,
                disk_free_mib: 60_054,
                gpus: Vec::new(),
            }
            .into(),
        },
    ]);
    let lease_expiring = NoticeView {
        agent: "mac:w-build-3".parse().unwrap(),
        number: muster_core::NoticeNumber::new(1843),
        kind: muster_core::NoticeKind::LeaseExpiring.into(),
        task: Some("uwb-17".parse().unwrap()),
        event: None,
        created_at: t0(),
        summary: "uwb-17: the lease ends in 4m".into(),
        health: None,
    };
    let note_added = NoticeView {
        number: muster_core::NoticeNumber::new(1844),
        kind: muster_core::NoticeKind::NoteAdded.into(),
        event: Some("ev1".parse().unwrap()),
        summary: "uwb-17: mac:w1 added a finding".into(),
        ..lease_expiring.clone()
    };
    let health = NoticeView {
        number: muster_core::NoticeNumber::new(1902),
        kind: muster_core::NoticeKind::Health.into(),
        task: None,
        summary: "health notifier_lag: warn (was ok): p95 22 s (120 notices)".into(),
        health: Some(HealthView {
            check: DoctorCheck::NotifierLag.into(),
            level: CheckLevel::Warn,
            was: CheckLevel::Ok,
            detail: "p95 22 s (120 notices)".into(),
        }),
        ..lease_expiring.clone()
    };
    let notices = vec![lease_expiring, note_added, health];
    let doctor = DoctorReport {
        checks: vec![CheckResult {
            check: DoctorCheck::Database.into(),
            level: CheckLevel::Ok,
            detail: "4.0.1".into(),
        }],
    };
    vec![
        (
            "ProcedureView",
            json!({"project":"uwb","name":"pr","version":1,"definition":{"name":"pr","description":"","step":[]},"defined_by":"mac:orch","defined_at":t0()}),
            reread::<ProcedureView>,
        ),
        (
            "ProcedureList",
            json!({"procedures":[]}),
            reread::<ProcedureList>,
        ),
        (
            "DecisionView",
            json!({"n":1,"question":"why?","options":[],"to":"person","by":"mac:orch","at":t0()}),
            reread::<DecisionView>,
        ),
        ("GateView", json!({"allowed":true}), reread::<GateView>),
        ("RunList", json!({"runs":[]}), reread::<RunList>),
        ("RoadmapView", v(&roadmap_view()), reread::<RoadmapView>),
        (
            "RoadmapChanges",
            v(&roadmap_changes()),
            reread::<RoadmapChanges>,
        ),
        ("TaskView", v(&held), reread::<TaskView>),
        ("TaskView", v(&closed), reread::<TaskView>),
        ("TaskView", v(&blocked), reread::<TaskView>),
        ("CreatedTaskView", v(&created), reread::<CreatedTaskView>),
        ("CreatedTaskView", v(&held), reread::<CreatedTaskView>),
        (
            "TaskList",
            v(&TaskList {
                tasks: vec![held.clone(), closed.clone()],
                next: None,
            }),
            reread::<TaskList>,
        ),
        (
            "SearchResults",
            v(&SearchResults {
                hits: vec![SearchHitView {
                    task: held.clone(),
                    matched: [
                        muster_core::SearchField::Title.into(),
                        muster_core::SearchField::Notes.into(),
                    ]
                    .into(),
                }],
            }),
            reread::<SearchResults>,
        ),
        (
            "TaskDetail",
            v(&TaskDetail {
                task: held.clone(),
                links: vec![link.clone()],
                notes: Some(vec![note.clone()]),
                events: Some(vec![by_agent.clone(), by_reaper.clone()]),
                notes_next: Some("12.0".into()),
                events_next: Some("12.1".into()),
                place: Some(place_view()),
            }),
            reread::<TaskDetail>,
        ),
        (
            "Graph",
            v(&Graph {
                root: "uwb-17".parse().unwrap(),
                tasks: vec![GraphTask {
                    id: "uwb-17".parse().unwrap(),
                    title: Title::new("Fix the decoder").unwrap(),
                    kind: TaskKind::Task.into(),
                    status: Status::Blocked.into(),
                    claimed_by: Some("mac:w-1".parse().unwrap()),
                    blocked_on: Some(BlockedOn::Person.into()),
                }],
                links: vec![link.clone()],
                truncated: true,
            }),
            reread::<Graph>,
        ),
        (
            "ProjectGraph",
            v(&ProjectGraph {
                project: "uwb".parse().unwrap(),
                tasks: vec![ProjectGraphTask {
                    id: "uwb-17".parse().unwrap(),
                    title: Title::new("Ship the decoder").unwrap(),
                    kind: TaskKind::Epic.into(),
                    status: Status::Blocked.into(),
                    display: DisplayStatus::OnPerson.into(),
                    claimed_by: Some("mac:w-1".parse().unwrap()),
                    blocked_on: Some(BlockedOn::Person.into()),
                    downstream_open: 4,
                    subtasks: Some(SubtaskCounts {
                        closed: 2,
                        total: 11,
                    }),
                }],
                links: vec![link.clone()],
                truncated: true,
                chains_truncated: true,
                closed_truncated: true,
            }),
            reread::<ProjectGraph>,
        ),
        (
            "EventPage",
            v(&EventPage {
                events: vec![by_agent.clone()],
                next: Some("c1".into()),
            }),
            reread::<EventPage>,
        ),
        (
            "StreamItem",
            v(&StreamItem {
                cursor: "c1".into(),
                entry: by_reaper,
            }),
            reread::<StreamItem>,
        ),
        (
            "ClaimResponse",
            v(&ClaimResponse {
                task: "uwb-17".parse().unwrap(),
                token: ClaimToken::from_hex(TOKEN).unwrap(),
                epoch: ClaimEpoch::NEVER.next().unwrap(),
                lease_until: t0(),
                mode: muster_core::ClaimMode::Fresh,
                repeat: muster_core::Repeat::New,
                lease: "15m".parse().unwrap(),
            }),
            reread::<ClaimResponse>,
        ),
        (
            "RenewResponse",
            v(&RenewResponse {
                lease_until: t0(),
                mode: muster_core::RenewMode::Extended,
                lease: "15m".parse().unwrap(),
            }),
            reread::<RenewResponse>,
        ),
        ("LinkView", v(&link), reread::<LinkView>),
        ("NoteView", v(&note), reread::<NoteView>),
        ("ProjectView", v(&project), reread::<ProjectView>),
        (
            "ProjectList",
            v(&ProjectList {
                projects: vec![project.clone()],
            }),
            reread::<ProjectList>,
        ),
        (
            "SubscriptionView",
            v(&subscription),
            reread::<SubscriptionView>,
        ),
        (
            "SubscriptionList",
            v(&SubscriptionList {
                subscriptions: vec![subscription.clone()],
            }),
            reread::<SubscriptionList>,
        ),
        ("AgentView", v(&worker), reread::<AgentView>),
        (
            "MachineView",
            v(&machines.machines[0]),
            reread::<MachineView>,
        ),
        ("MachineList", v(&machines), reread::<MachineList>),
        (
            "AgentList",
            v(&AgentList {
                agents: vec![worker.clone(), human.clone()],
            }),
            reread::<AgentList>,
        ),
        (
            "ImportReport",
            v(&ImportReport {
                tasks: 2,
                links: 1,
                notes: 1,
                procedures: 1,
                skipped_links: vec![link.clone()],
                skipped_ranks: vec![link.to.clone()],
                left_out: vec!["2 memories".into()],
            }),
            reread::<ImportReport>,
        ),
        (
            "ExportLine",
            v(&ExportLine::Project(project)),
            reread::<ExportLine>,
        ),
        (
            "ExportLine",
            v(&ExportLine::Task(Box::new(closed))),
            reread::<ExportLine>,
        ),
        (
            "ExportLine",
            v(&ExportLine::Link(link)),
            reread::<ExportLine>,
        ),
        (
            "ExportLine",
            v(&ExportLine::Note(note)),
            reread::<ExportLine>,
        ),
        (
            "ServerStatus",
            v(&ServerStatus {
                api_version: API_VERSION,
                schema_version: 1,
                server_version: "0.1.0".into(),
                surrealdb_version: "4.0.1".into(),
                min_cli_version: "0.1.0".into(),
                now: t0(),
                lease_warn_before: Some("5m".into()),
            }),
            reread::<ServerStatus>,
        ),
        ("DoctorReport", v(&doctor), reread::<DoctorReport>),
        (
            "InboxPage",
            v(&InboxPage {
                notices: notices.clone(),
                read: muster_core::NoticeNumber::new(1842),
                more: true,
            }),
            reread::<InboxPage>,
        ),
        (
            "InboxPosition",
            v(&InboxPosition {
                read: muster_core::NoticeNumber::new(1902),
            }),
            reread::<InboxPosition>,
        ),
        (
            "PushView",
            v(&PushView {
                target: Some(
                    "webhook:ops"
                        .parse::<muster_core::PushTarget>()
                        .unwrap()
                        .into(),
                ),
            }),
            reread::<PushView>,
        ),
        (
            "NoticeBatch",
            v(&NoticeBatch {
                agent: "mac:w-build-3".parse().unwrap(),
                notices,
            }),
            reread::<NoticeBatch>,
        ),
        (
            "Problem",
            v(&Problem::new(muster_core::ExitCode::AlreadyClaimed, "held")
                .unwrap()
                .with_task("uwb-17".parse().unwrap())),
            reread::<Problem>,
        ),
    ]
}

/// A plan with something in every field: a phase under way with an audited task, a closed one, and
/// work nobody placed.
fn plan_facts() -> muster_core::PlanFacts {
    use muster_core::{DisplayStatus, PlanTask};
    let task = |n: u32, parent: Option<u32>, display| {
        let mut parts = held_task().into_parts();
        parts.id = format!("uwb-{n}").parse().unwrap();
        parts.last_claim = None;
        let parent = parent.map(|n| format!("uwb-{n}").parse().unwrap());
        PlanTask::of(&Task::new(parts).unwrap(), parent, display)
    };
    let epic = |n, parent| PlanTask {
        kind: TaskKind::Epic,
        holder: None,
        ..task(n, parent, DisplayStatus::Waiting)
    };
    let mut phase = epic(2, Some(1));
    phase.acceptance = vec!["no frame lost in 24 h".into()];
    let mut held = task(3, Some(2), DisplayStatus::Claimed);
    held.run = Some(muster_core::PlanRun {
        step: "audit".into(),
        round: 2,
        past_first: true,
    });
    let mut on_person = task(4, Some(2), DisplayStatus::OnPerson);
    on_person.blocked_on = Some(muster_core::BlockedOn::Person);
    on_person.defer_until = Some(t0());
    let mut done = task(5, Some(2), DisplayStatus::Closed);
    done.outcome = Some(muster_core::Outcome::Done);
    let found = task(6, None, DisplayStatus::Ready);
    let blocks = |from: &str, to: &str| {
        let kind = muster_core::LinkKind::Blocks;
        muster_core::Link::new(kind, from.parse().unwrap(), to.parse().unwrap()).unwrap()
    };
    muster_core::PlanFacts {
        project: "uwb".parse().unwrap(),
        root: Some("uwb-1".parse().unwrap()),
        other_roots: BTreeSet::new(),
        tasks: vec![epic(1, None), phase, held, on_person, done, found],
        links: vec![blocks("uwb-6", "uwb-3")],
        cut: ["uwb-2".parse().unwrap()].into(),
        truncated: false,
    }
}

fn roadmap_view() -> RoadmapView {
    let whole = muster_core::PlanView::Plan {
        under: None,
        closed: true,
    };
    let read = muster_core::roadmap(&plan_facts(), &whole, t0()).unwrap();
    RoadmapView::try_from(&read).unwrap()
}

fn place_view() -> PlaceView {
    let place = muster_core::place_of(&plan_facts(), &"uwb-4".parse().unwrap());
    PlaceView::try_from(&place.unwrap()).unwrap()
}

fn roadmap_changes() -> RoadmapChanges {
    let body: RoadmapBody = serde_json::from_value(json!({
        "reason": "split it", "dry_run": true, "changes": [
            {"change": "root", "title": "App", "adopt": ["uwb-1"]},
            {"change": "place", "task": "uwb-4", "out": true},
            {"change": "place", "task": "uwb-6", "after": "uwb-5"},
            {"change": "replace", "old": ["uwb-4"], "with": ["uwb-6"]}
        ]
    }))
    .unwrap();
    let mut facts = plan_facts();
    for task in &mut facts.tasks {
        task.holder = None;
        task.run = None;
    }
    let request = body.try_into().unwrap();
    let next = "uwb-7".parse().unwrap();
    let decision = muster_core::decide_roadmap(&facts, &next, &request, None, t0()).unwrap();
    RoadmapChanges::new(facts.project, &request.reason, true, &decision)
}

#[test]
fn a_roadmap_view_says_what_the_design_draws() {
    let view = v(&roadmap_view());
    assert_eq!(
        view["root"],
        json!({"id": "uwb-1", "title": "Fix the parser"})
    );
    let current = &view["current"];
    assert_eq!((&current["number"], &view["gates"]), (&json!(1), &json!(1)));
    assert_eq!(current["state"], "under_way");
    let progress = json!({"done": 1, "dropped": 0, "open": 2, "held": 1, "cut": true});
    assert_eq!(current["progress"], progress);
    let nodes = view["nodes"].as_array().unwrap();
    assert_eq!(nodes[0]["gate"], json!(["no frame lost in 24 h"]));
    assert_eq!(nodes[1]["run"], json!({"step": "audit", "round": 2}));
    assert_eq!(nodes[1]["position"], json!({"at": 1, "of": 3}));
    assert_eq!(view["unplaced"][0]["id"], "uwb-6");
    assert_eq!(
        view["drift"],
        json!([
            {"kind": "unplaced", "task": "uwb-6", "about": "uwb-3", "epic": "uwb-2"},
            {"kind": "order", "task": "uwb-3", "about": "uwb-6"}
        ])
    );
    let place = v(&place_view());
    assert_eq!(place["before"]["status"], "in_progress");
    assert_eq!(place["after"]["outcome"], "done");
    // Neither these nor any task shows a rank; only an export's line has one.
    let mut parts = held_task().into_parts();
    parts.rank = Some(muster_core::Rank::new("i").unwrap());
    let ranked = Task::new(parts).unwrap();
    assert!(v(&TaskView::from(&ranked)).get("rank").is_none());
    assert_eq!(v(&TaskView::exported(&ranked))["rank"], "i");
}

/// A plan since a date: what each epic gained, and each change with who made it.
#[test]
fn a_roadmap_since_a_date_says_what_has_changed() {
    let facts = plan_facts();
    let at: jiff::Timestamp = t0();
    let since = at - jiff::SignedDuration::from_hours(1);
    let event = |task: &str, before: Value, after: Value| {
        let entry = muster_core::HistoryEntry {
            id: "ev1".parse().unwrap(),
            task: Some(muster_core::EventTask {
                id: task.parse().unwrap(),
                position: muster_core::HistoryPosition {
                    task_rev: muster_core::Revision::FIRST,
                    seq: 0,
                },
            }),
            actor: muster_core::Actor::Agent("mac:orch".parse().unwrap()),
            verb: muster_core::EventVerb::Placed,
            before: Some(before),
            after: Some(after),
            at,
        };
        muster_core::PlanEvent::of(&entry).unwrap().unwrap()
    };
    let history = muster_core::PlanHistory {
        events: vec![
            event(
                "uwb-3",
                json!({"parent": null}),
                json!({"parent": "uwb-2", "reason": "why"}),
            ),
            event("uwb-6", json!({"parent": "uwb-2"}), json!({"parent": null})),
        ],
        facts: facts.clone(),
        unread: BTreeSet::new(),
    };
    let whole = muster_core::PlanView::Plan {
        under: None,
        closed: false,
    };
    let time = muster_core::PlanTime::Since(since);
    let read = muster_core::dated_roadmap(&facts, &history, &whole, time, at).unwrap();
    let view = v(&RoadmapView::try_from(&read).unwrap());
    assert_eq!(view["since"], json!(since));
    assert_eq!(view["current"]["progress"]["added"], 1);
    assert_eq!(
        view["changes"],
        json!([
            {"kind": "added", "id": "uwb-3", "title": "Fix the parser", "at": at,
             "actor": {"agent": "mac:orch"}, "reason": "why",
             "to": {"id": "uwb-2", "title": "Fix the parser"}},
            {"kind": "moved", "id": "uwb-6", "title": "Fix the parser", "at": at,
             "actor": {"agent": "mac:orch"},
             "from": {"id": "uwb-2", "title": "Fix the parser"}}
        ])
    );
    assert_eq!(reread::<RoadmapView>(view.clone()), Ok(view));
    let time = muster_core::PlanTime::At(since);
    let read = muster_core::dated_roadmap(&facts, &history, &whole, time, at).unwrap();
    let view = v(&RoadmapView::try_from(&read).unwrap());
    assert_eq!((&view["at"], view.get("changes")), (&json!(since), None));
}

#[test]
fn a_changes_answer_names_what_it_did() {
    let changes = v(&roadmap_changes());
    assert_eq!(changes["root"]["id"], "uwb-7");
    assert_eq!(changes["root"]["before"], "uwb-1");
    let moved = changes["moved"].as_array().unwrap();
    let ids: Vec<_> = moved.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["uwb-1", "uwb-4", "uwb-6"]);
    assert_eq!(moved[2]["to"]["id"], "uwb-2");
    assert_eq!(moved[2]["replaces"][0]["id"], "uwb-4");
    assert_eq!(changes["closed"][0]["id"], "uwb-4");
    assert_eq!(changes["dry_run"], true);
}

/// The design's example (docs/living-roadmap.md, "Changing the plan") is a request, and a change
/// whose fields don't go together isn't.
#[test]
fn a_roadmap_request_is_read_closed_and_each_change_has_one_meaning() {
    let example = json!({"reason": "the radio isn't chosen yet",
        "changes": [
            {"change": "place", "task": "app-52", "under": "app-5"},
            {"change": "place", "task": "app-46", "after": "app-45"},
            {"change": "replace", "old": ["app-38"], "with": ["app-41", "app-44"]}]});
    let body: RoadmapBody = serde_json::from_value(example).unwrap();
    let request = muster_core::RoadmapRequest::try_from(body).unwrap();
    assert_eq!(request.changes.len(), 3);

    let read = |change: Value| -> Result<_, String> {
        let body = json!({"reason": "why", "changes": [change]});
        let body: RoadmapBody = serde_json::from_value(body).map_err(|e| e.to_string())?;
        muster_core::RoadmapRequest::try_from(body).map_err(|e| e.to_string())
    };
    for (change, want) in [
        (json!({"change": "root"}), "either the title"),
        (
            json!({"change": "root", "title": "App", "epic": "app-1"}),
            "either the title",
        ),
        (
            json!({"change": "root", "epic": "app-1", "adopt": ["app-2"], "adopt_all": true}),
            "not both",
        ),
        (json!({"change": "place", "task": "app-2"}), "one of under"),
        (
            json!({"change": "place", "task": "app-2", "out": true, "under": "app-1"}),
            "one of under",
        ),
        (
            json!({"change": "place", "task": "app-2", "to": "app-1"}),
            "unknown field `to`",
        ),
        (
            json!({"change": "replace", "old": [], "with": [], "undeclared": 1}),
            "unknown field `undeclared`",
        ),
        (
            json!({"change": "drop", "task": "app-2"}),
            "unknown variant",
        ),
    ] {
        let refused = read(change.clone()).unwrap_err();
        assert!(refused.contains(want), "{change}: {refused}");
    }
    let nulls = json!({"change": "place", "task": "app-2", "under": null, "after": "app-1"});
    assert!(read(nulls).is_ok());
    // The document closes each form, as serde does.
    let doc = serde_json::to_value(openapi()).unwrap();
    let forms = &doc["components"]["schemas"]["RoadmapChangeBody"]["oneOf"];
    for form in forms.as_array().unwrap() {
        assert_eq!(form["additionalProperties"], false, "{form}");
    }
}

/// `value` as JSON.
fn v<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap()
}

/// `json` with a field nobody declares added to every object in it, but an actor (whose
/// one field is its form) and an event's `before` and `after` (which hold whatever
/// changed, and keep it). How many were added.
fn add_unknown_fields(json: &mut Value, at: &str) -> usize {
    let mut added = 0;
    match json {
        Value::Object(map) => {
            for (key, inner) in map.iter_mut() {
                if !matches!(key.as_str(), "before" | "after" | "actor") {
                    added += add_unknown_fields(inner, key);
                }
            }
            if at != "actor" {
                map.insert("added_later".into(), json!({"by": "a newer musterd"}));
                added += 1;
            }
        }
        Value::Array(items) => {
            for inner in items {
                added += add_unknown_fields(inner, at);
            }
        }
        _ => {}
    }
    added
}

#[test]
fn an_old_client_reads_an_answer_with_fields_it_doesnt_know() {
    let mut seen = BTreeSet::new();
    for (name, json, read) in every_response() {
        seen.insert(name);
        assert_eq!(read(json.clone()).as_ref(), Ok(&json), "{name}: round trip");
        let mut newer = json.clone();
        let added = add_unknown_fields(&mut newer, "");
        assert!(added > 0, "{name}");
        // Read, the new fields are dropped and everything else is as it was.
        assert_eq!(
            read(newer).as_ref(),
            Ok(&json),
            "{name} with {added} new fields"
        );
    }
    // Every answer an operation gives is in the table.
    for op in OPERATIONS {
        if let Some(response) = op.response {
            assert!(
                seen.contains(response),
                "{}: no {response} in the table",
                op.id
            );
        }
    }
}

/// A request body with every required field, for each body an operation takes.
#[expect(clippy::too_many_lines, reason = "one of each body, written out")]
fn every_request_body() -> Vec<(&'static str, Value, Reader)> {
    let token = TOKEN;
    vec![
        (
            "CreateTaskBody",
            json!({"project": "uwb", "title": "Fix it"}),
            reread::<CreateTaskBody>,
        ),
        (
            "ProcedureBody",
            json!({"name":"pr","step":[]}),
            reread::<ProcedureBody>,
        ),
        (
            "StartProcedureBody",
            json!({"name":"pr"}),
            reread::<StartProcedureBody>,
        ),
        (
            "DetachProcedureBody",
            json!({"reason":"test"}),
            reread::<DetachProcedureBody>,
        ),
        (
            "ReportStepBody",
            json!({"outcome":"retry"}),
            reread::<ReportStepBody>,
        ),
        (
            "RaiseDecisionBody",
            json!({"question":"why?"}),
            reread::<RaiseDecisionBody>,
        ),
        (
            "AnswerDecisionBody",
            json!({"answer":"ok"}),
            reread::<AnswerDecisionBody>,
        ),
        (
            "RoadmapBody",
            json!({"reason": "why", "changes": [
                {"change": "root", "title": "App", "adopt_all": true},
                {"change": "place", "task": "app-2", "under": "app-1"},
                {"change": "replace", "old": ["app-3"], "with": ["app-4"]}
            ]}),
            reread::<RoadmapBody>,
        ),
        ("EditTaskBody", json!({}), reread::<EditTaskBody>),
        ("ClaimBody", json!({}), reread::<ClaimBody>),
        ("NextClaimBody", json!({}), reread::<NextClaimBody>),
        ("RenewBody", json!({"token": token}), reread::<RenewBody>),
        (
            "ReleaseBody",
            json!({"token": token}),
            reread::<ReleaseBody>,
        ),
        ("CloseBody", json!({"outcome": "done"}), reread::<CloseBody>),
        (
            "BlockBody",
            json!({"on": "person", "reason": "hung"}),
            reread::<BlockBody>,
        ),
        (
            "ReopenBody",
            json!({"why": "not done"}),
            reread::<ReopenBody>,
        ),
        ("DeferBody", json!({}), reread::<DeferBody>),
        (
            "LinkBody",
            json!({"kind": "blocks", "to": "uwb-2"}),
            reread::<LinkBody>,
        ),
        (
            "NoteBody",
            json!({"kind": "finding", "body": "x"}),
            reread::<NoteBody>,
        ),
        (
            "CreateProjectBody",
            json!({"key": "uwb", "name": "UWB"}),
            reread::<CreateProjectBody>,
        ),
        (
            "MapRepoBody",
            json!({"repo": {"by": "path", "machine": "mac", "path": "/r"}}),
            reread::<MapRepoBody>,
        ),
        ("SubscribeBody", json!({}), reread::<SubscribeBody>),
        (
            "MarkReadBody",
            json!({"through": 1843}),
            reread::<MarkReadBody>,
        ),
        ("PushBody", json!({"target": "rex"}), reread::<PushBody>),
        (
            "MachineReport",
            json!({
                "cpus": 16, "load": 2.5, "cpu_pressure": 1.25, "memory_total_mib": 64000,
                "memory_available_mib": 20000, "memory_pressure": 0.0,
                "swap_total_mib": 0, "swap_used_mib": 0, "disk_total_mib": 1000,
                "disk_free_mib": 500,
                "gpus": [{"busy_percent": 87, "memory_used_mib": 6000, "memory_total_mib": 8192}]
            }),
            reread::<MachineReport>,
        ),
    ]
}

#[test]
fn every_request_body_still_refuses_a_field_it_doesnt_declare() {
    let mut seen = BTreeSet::new();
    for (name, json, read) in every_request_body() {
        seen.insert(name);
        read(json.clone()).unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut extra = json;
        extra["undeclared"] = json!(1);
        let e = read(extra).unwrap_err();
        assert!(e.contains("unknown field `undeclared`"), "{name}: {e}");
    }
    // Every body an operation takes is in the table, but an import's lines, which are
    // the export's views.
    for op in OPERATIONS {
        if let Some(body) = op.body.filter(|b| *b != "ExportLine") {
            assert!(seen.contains(body), "{}: no {body} in the table", op.id);
        }
    }
}

/// Every schema `name` reaches through `$ref`, `name` included.
fn reached(doc: &Value, name: &str) -> BTreeSet<String> {
    fn refs(v: &Value, into: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                for (k, inner) in map {
                    match (k.as_str(), inner.as_str()) {
                        ("$ref", Some(r)) => {
                            into.push(r.trim_start_matches("#/components/schemas/").to_owned());
                        }
                        _ => refs(inner, into),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|i| refs(i, into)),
            _ => {}
        }
    }
    let mut seen = BTreeSet::new();
    let mut todo = vec![name.to_owned()];
    while let Some(next) = todo.pop() {
        if seen.insert(next.clone()) {
            refs(&doc["components"]["schemas"][&next], &mut todo);
        }
    }
    seen
}

/// Every place in `schema` that says `additionalProperties: false`, as a path.
fn closed_places(schema: &Value, at: &str, into: &mut Vec<String>) {
    match schema {
        Value::Object(map) => {
            if map.get("additionalProperties") == Some(&Value::Bool(false)) {
                into.push(at.to_owned());
            }
            for (k, inner) in map {
                closed_places(inner, &format!("{at}/{k}"), into);
            }
        }
        Value::Array(items) => {
            for (i, inner) in items.iter().enumerate() {
                closed_places(inner, &format!("{at}/{i}"), into);
            }
        }
        _ => {}
    }
}

#[test]
fn the_document_leaves_answers_open_and_closes_request_bodies() {
    let doc = serde_json::to_value(openapi()).unwrap();
    let schemas = &doc["components"]["schemas"];
    for op in OPERATIONS {
        for name in op.response.iter().flat_map(|r| reached(&doc, r)) {
            let mut closed = Vec::new();
            closed_places(&schemas[&name], &name, &mut closed);
            // An actor's forms are closed: its one field says which it is.
            closed.retain(|at| !at.starts_with("ActorView/oneOf/"));
            assert!(closed.is_empty(), "{}: {closed:?} closed", op.id);
        }
        if let Some(body) = op.body.filter(|b| *b != "ExportLine") {
            assert_eq!(
                schemas[body]["additionalProperties"], false,
                "{}: {body} is open",
                op.id
            );
        }
    }
}

#[test]
fn a_value_a_newer_server_added_is_kept_by_name() {
    let mut task = serde_json::to_value(TaskView::from(&held_task())).unwrap();
    task["status"] = json!("frozen");
    task["kind"] = json!("spike");
    task["outcome"] = json!("merged");
    task["blocked"] = json!({"reason": "r", "on": "a_machine", "since": "2026-11-24T00:00:00Z"});
    let view: TaskView = serde_json::from_value(task.clone()).unwrap();
    assert_eq!(view.status, Growing::Unknown("frozen".into()));
    assert_eq!(view.kind, Growing::Unknown("spike".into()));
    assert_eq!(view.outcome, Some(Growing::Unknown("merged".into())));
    assert_eq!(
        view.blocked.as_ref().unwrap().on,
        Growing::Unknown("a_machine".into())
    );
    // Passed on, the names are as the server sent them.
    assert_eq!(serde_json::to_value(&view).unwrap(), task);
    assert_eq!(view.status.to_string(), "frozen (unknown)");
    assert_eq!(view.claim_epoch.get(), 2);

    let event = json!({
        "id": "ev1", "actor": {"system": "notifier"}, "verb": "archived",
        "at": "2026-11-24T00:00:00Z"
    });
    let read: HistoryView = serde_json::from_value(event.clone()).unwrap();
    assert_eq!(read.verb, Growing::Unknown("archived".into()));
    assert_eq!(
        read.actor,
        ActorView::System(Growing::Unknown("notifier".into()))
    );
    assert_eq!(serde_json::to_value(&read).unwrap(), event);

    for (json, read) in [
        (
            json!({"kind": "mirrors", "from": "uwb-1", "to": "uwb-2"}),
            reread::<LinkView> as Reader,
        ),
        (
            json!({"task": "uwb-1", "author": "mac:w1", "kind": "plan", "body": "b",
                   "created_at": "2026-11-24T00:00:00Z"}),
            reread::<NoteView>,
        ),
        (
            json!({"agent": "mac:w1", "notices": ["ready", "digest"]}),
            reread::<SubscriptionView>,
        ),
        (
            json!({"agent": "mac:w1", "number": 7, "kind": "answered", "task": "uwb-1",
                   "created_at": "2026-11-24T00:00:00Z", "summary": "uwb-1: answered"}),
            reread::<NoticeView>,
        ),
        (
            json!({"agent": "mac:w1", "number": 8, "kind": "health",
                   "created_at": "2026-11-24T00:00:00Z", "summary": "health disk: fail (was ok)",
                   "health": {"check": "disk", "level": "fail", "was": "ok", "detail": "d"}}),
            reread::<NoticeView>,
        ),
        (json!({"target": "pager:me"}), reread::<PushView>),
        (
            json!({"title": "Audit", "labels": [], "body": "b", "exclude": "reviewers"}),
            reread::<SpawnView>,
        ),
        (
            json!({"task": task, "matched": ["title", "labels"]}),
            reread::<SearchHitView>,
        ),
        (
            json!({"checks": [{"check": "backup_age", "level": "warn", "detail": "d"}]}),
            reread::<DoctorReport>,
        ),
    ] {
        assert_eq!(read(json.clone()).as_ref(), Ok(&json));
    }

    // The sets that don't grow in `/v1` still refuse a value they don't know: the claim
    // protocol's answers, a check's level, which decides `muster doctor`'s exit, and the
    // task document's shape, which a parser checks.
    let mut shape = serde_json::to_value(TaskView::from(&held_task())).unwrap();
    shape["schema"] = json!("muster.task/2");
    assert!(serde_json::from_value::<TaskView>(shape).is_err());
    let mut ended = serde_json::to_value(TaskView::from(&held_task())).unwrap();
    ended["last_claim"]["ended"] = json!("abandoned");
    assert!(serde_json::from_value::<TaskView>(ended).is_err());
    let level = json!({"check": "database", "level": "meh", "detail": "d"});
    assert!(serde_json::from_value::<CheckResult>(level).is_err());
    let renew = json!({"lease_until": "2026-11-24T00:00:00Z", "mode": "stretched"});
    assert!(serde_json::from_value::<RenewResponse>(renew).is_err());
    // A request still takes only the values this build knows.
    let note = json!({"kind": "plan", "body": "b"});
    assert!(serde_json::from_value::<NoteBody>(note).is_err());
    let spawn = |exclude: &str| {
        let spawn = json!({"title": "Audit", "body": "b", "exclude": exclude});
        serde_json::from_value::<SpawnBody>(spawn)
    };
    assert!(spawn("authors").is_ok());
    assert!(spawn("reviewers").is_err());
    // And a value that isn't a name at all is refused, grown set or not.
    let mut not_a_name = serde_json::to_value(TaskView::from(&held_task())).unwrap();
    not_a_name["status"] = json!(3);
    assert!(serde_json::from_value::<TaskView>(not_a_name).is_err());
}

#[test]
fn a_grown_fields_schema_is_its_sets() {
    let doc = serde_json::to_value(openapi()).unwrap();
    let s = &doc["components"]["schemas"];
    let names = |values: Vec<String>| json!(values);
    for (got, want) in [
        (
            &s["TaskView"]["properties"]["kind"]["enum"],
            names(schema::names(&schema::KINDS)),
        ),
        (
            &s["TaskView"]["properties"]["outcome"]["enum"],
            names(schema::names(&schema::OUTCOMES)),
        ),
        (
            &s["BlockedView"]["properties"]["on"]["enum"],
            names(schema::names(&schema::BLOCKED_ON)),
        ),
        (
            &s["LinkView"]["properties"]["kind"]["enum"],
            names(schema::names(&schema::LINK_KINDS)),
        ),
        (
            &s["NoteView"]["properties"]["kind"]["enum"],
            names(schema::names(&schema::NOTE_KINDS)),
        ),
        (
            &s["HistoryView"]["properties"]["verb"]["enum"],
            names(schema::names(&schema::EVENT_VERBS)),
        ),
        (
            &s["SubscriptionView"]["properties"]["notices"]["items"]["enum"],
            names(schema::names(&schema::SUBSCRIBER_KINDS)),
        ),
        (
            &s["NoticeView"]["properties"]["kind"]["enum"],
            names(schema::names(&schema::NOTICE_KINDS)),
        ),
        (
            &s["AgentView"]["properties"]["kind"]["enum"],
            names(schema::names(&schema::AGENT_KINDS)),
        ),
        (
            &s["HealthView"]["properties"]["check"]["$ref"],
            json!("#/components/schemas/DoctorCheck"),
        ),
        (
            &s["CheckResult"]["properties"]["check"]["$ref"],
            json!("#/components/schemas/DoctorCheck"),
        ),
    ] {
        assert_eq!(got, &want);
    }
}

#[test]
fn an_optional_request_field_may_be_null_or_absent() {
    let doc = serde_json::to_value(openapi()).unwrap();
    let s = &doc["components"]["schemas"];
    let fields = [
        ("ClaimBody", "lease"),
        ("NextClaimBody", "project"),
        ("NextClaimBody", "lease"),
        ("NextClaimBody", "by"),
        ("RenewBody", "lease"),
        ("CloseBody", "token"),
        ("CloseBody", "duplicate_of"),
        ("BlockBody", "token"),
        ("DeferBody", "until"),
        ("CreateTaskBody", "parent"),
        ("EditTaskBody", "title"),
        ("EditTaskBody", "priority"),
        ("SubscribeBody", "project"),
        ("SubscribeBody", "expires_at"),
        // Those utoipa's derive describes itself.
        ("EditTaskBody", "body"),
        ("EditTaskBody", "acceptance"),
        ("EditTaskBody", "files"),
        ("ReleaseBody", "note"),
        ("CloseBody", "report"),
    ];
    let bodies = every_request_body();
    for (body, field) in fields {
        let schema = &s[body]["properties"][field];
        let types = schema["type"]
            .as_array()
            .unwrap_or_else(|| panic!("{body}.{field}: {schema}"));
        assert!(types.contains(&json!("null")), "{body}.{field}: {schema}");
        assert!(
            !s[body]["required"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|r| r == field),
            "{body}.{field} is required"
        );
        // serde reads `null` as it reads the field's absence.
        let (_, base, read) = bodies.iter().find(|(n, ..)| *n == body).unwrap();
        let mut with_null = base.clone();
        with_null[field] = Value::Null;
        assert_eq!(read(with_null), read(base.clone()), "{body}.{field}");
    }
    // An ordinary close still sends a body that predates duplicate_of.
    let close: CloseBody = serde_json::from_value(json!({"outcome": "done"})).unwrap();
    assert!(v(&close).get("duplicate_of").is_none());
    // `null` clears a deferral, as no `until` does.
    let clear: DeferBody = serde_json::from_value(json!({"until": null})).unwrap();
    assert_eq!(clear.until, None);
}

/// The schema of `name` among `P`'s query parameters, and whether it is required.
fn param<P: utoipa::IntoParams>(name: &str) -> (Value, bool) {
    let all = P::into_params(|| None);
    let p = all
        .iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("no parameter {name}"));
    let json = serde_json::to_value(p).unwrap();
    assert!(
        json["description"].as_str().is_some_and(|d| !d.is_empty()),
        "{name} has no description: {json}"
    );
    assert_eq!(json["in"], "query", "{name}");
    (json["schema"].clone(), json["required"] == true)
}

#[test]
fn query_parameters_keep_the_core_types_constraints() {
    let key = schema::project_key().pattern;
    let agent = schema::agent_id().pattern;
    for (schema, _) in [
        param::<ReadyParams>("project"),
        param::<ListParams>("project"),
        param::<SearchParams>("project"),
        param::<UnsubscribeParams>("project"),
    ] {
        assert_eq!(schema["type"], "string", "{schema}");
        assert_eq!(schema["pattern"].as_str(), key.as_deref(), "{schema}");
    }
    let (claimed_by, required) = param::<ListParams>("claimed_by");
    assert_eq!(claimed_by["pattern"].as_str(), agent.as_deref());
    assert!(!required);
    let (status, required) = param::<ListParams>("status");
    assert_eq!(status["type"], "array", "{status}");
    assert_eq!(
        status["items"]["enum"],
        json!(["open", "in_progress", "blocked", "closed"])
    );
    assert!(!required);
    let (from, required) = param::<ImportParams>("from");
    assert_eq!(
        from["enum"],
        json!(["muster", "beads", "markdown"]),
        "{from}"
    );
    assert!(!required);
    let (after, required) = param::<InboxParams>("after");
    assert_eq!(
        (after["type"].clone(), after["minimum"].clone()),
        (json!("integer"), json!(0))
    );
    assert!(!required);
    let (wait, required) = param::<InboxParams>("wait");
    assert_eq!(wait["type"], "string", "{wait}");
    assert!(!required);
    let (q, required) = param::<SearchParams>("q");
    assert_eq!(
        (q["type"].clone(), q["minLength"].clone()),
        (json!("string"), json!(1))
    );
    assert!(required);
    let (similar, required) = param::<SearchParams>("similar");
    assert_eq!(similar["type"], "boolean", "{similar}");
    assert!(!required);
    // A parameter given a core type's schema is not nullable: a query has no `null`.
    assert!(param::<ReadyParams>("project").0["type"].is_string());
}

mod growing_names {
    use proptest::prelude::*;
    use proptest::test_runner::{Config as ProptestConfig, RngAlgorithm, RngSeed};

    use crate::Growing;
    use crate::schema::{EVENT_VERBS, names};

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            rng_algorithm: RngAlgorithm::ChaCha,
            rng_seed: RngSeed::Fixed(0x0A10),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// Any name reads as a known verb exactly when it is one of the verbs' wire names,
        /// and is written back as it came.
        #[test]
        fn a_name_is_known_iff_it_is_the_sets_and_is_written_back_unchanged(
            name in prop_oneof![
                prop::sample::select(names(&EVENT_VERBS)),
                "[a-z_]{0,12}",
                ".{0,8}",
            ],
        ) {
            let read: Growing<muster_core::EventVerb> =
                serde_json::from_value(serde_json::Value::String(name.clone())).unwrap();
            prop_assert_eq!(read.known().is_some(), names(&EVENT_VERBS).contains(&name));
            prop_assert_eq!(serde_json::to_value(&read).unwrap(), serde_json::Value::String(name));
        }
    }
}

#[test]
fn each_operation_that_reads_a_query_names_its_parameters() {
    for (id, _) in operation::QUERIES {
        let op = OPERATIONS.iter().find(|op| op.id == *id);
        assert!(op.is_some(), "no operation {id}");
    }
    let names = |id: &str| -> Vec<String> {
        let op = OPERATIONS.iter().find(|op| op.id == id).unwrap();
        op.query_parameters()
            .iter()
            .map(|p| p.name.clone())
            .collect()
    };
    assert_eq!(
        names("listTasks"),
        ["project", "status", "label", "claimed_by", "limit", "after"]
    );
    assert_eq!(names("unsubscribe"), ["project"]);
    assert_eq!(names("listInbox"), ["after", "wait"]);
    assert_eq!(names("importTasks"), ["from", "project"]);
    assert_eq!(names("createTask"), Vec::<String>::new());
}

#[test]
fn doctor_check_wire_names_and_schema_match_operations() {
    let expected: [(DoctorCheck, &str); 32] = [
        (DoctorCheck::Database, "database"),
        (DoctorCheck::Schema, "schema"),
        (DoctorCheck::SchemaDefinitions, "schema_definitions"),
        (DoctorCheck::StaleClaims, "stale_claims"),
        (DoctorCheck::HourlyExport, "hourly_export"),
        (DoctorCheck::RestoreTest, "restore_test"),
        (DoctorCheck::P7Copy, "p7_copy"),
        (DoctorCheck::Drill, "drill"),
        (DoctorCheck::DiskFree, "disk_free"),
        (DoctorCheck::Lingering, "lingering"),
        (DoctorCheck::ClockFeed, "clock_feed"),
        (DoctorCheck::TailscaleKeys, "tailscale_keys"),
        (DoctorCheck::ConflictRate, "conflict_rate"),
        (DoctorCheck::SecretScan, "secret_scan"),
        (DoctorCheck::ReadLatency, "read_latency"),
        (DoctorCheck::ReadLatencyP99, "read_latency_p99"),
        (DoctorCheck::WriteLatency, "write_latency"),
        (DoctorCheck::WriteLatencyP99, "write_latency_p99"),
        (DoctorCheck::NotifierLag, "notifier_lag"),
        (DoctorCheck::NotifierLagP99, "notifier_lag_p99"),
        (DoctorCheck::NotifierCursor, "notifier_cursor"),
        (DoctorCheck::UnreadInboxes, "unread_inboxes"),
        (DoctorCheck::Reaper, "reaper"),
        (DoctorCheck::StoreDeadline, "store_deadline"),
        (DoctorCheck::Memory, "memory"),
        (DoctorCheck::Restarts, "restarts"),
        (DoctorCheck::PushFailures, "push_failures"),
        (DoctorCheck::PendingPushes, "pending_pushes"),
        (DoctorCheck::HealthWatch, "health_watch"),
        (DoctorCheck::MachinePressure, "machine_pressure"),
        (DoctorCheck::Compaction, "compaction"),
        (DoctorCheck::Reporters, "reporters"),
    ];

    for (variant, wire) in expected {
        assert_eq!(variant.as_str(), wire, "{variant:?}");
        assert_eq!(variant.to_string(), wire, "{variant:?}");
        let serialized = serde_json::to_value(variant).unwrap();
        assert_eq!(serialized, json!(wire), "{variant:?}");
        let parsed: DoctorCheck = serde_json::from_value(serialized.clone()).unwrap();
        assert_eq!(parsed, variant);
        let growing: Growing<DoctorCheck> = serde_json::from_value(serialized).unwrap();
        assert_eq!(growing, variant);
        assert_eq!(growing.to_string(), wire);
    }

    let doc = serde_json::to_value(openapi()).unwrap();
    let schema_names: Vec<&str> = doc["components"]["schemas"]["DoctorCheck"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let expected_names: Vec<&str> = expected.iter().map(|(_, wire)| *wire).collect();
    assert_eq!(schema_names, expected_names);
}

#[test]
fn an_older_cli_reads_an_unknown_doctor_check_as_versioning_promises() {
    // docs/versioning.md: `DoctorCheck` is a growing set. A client built before a new
    // check existed reads it as `Growing::Unknown`, shows `<name> (unknown)`, and passes
    // it on unchanged in `--json` without breaking the rest of the report.
    let wire = json!({
        "checks": [
            {"check": "read_latency", "level": "ok", "detail": "ready p95 24 ms (1520 requests)"},
            {"check": "future_probe", "level": "warn", "detail": "something new"}
        ]
    });
    let report: DoctorReport = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(report.checks.len(), 2);

    assert_eq!(report.checks[0].check, DoctorCheck::ReadLatency);
    assert_eq!(
        report.checks[0].check.known(),
        Some(&DoctorCheck::ReadLatency)
    );
    assert_eq!(report.checks[0].check.to_string(), "read_latency");

    assert_eq!(
        report.checks[1].check,
        Growing::Unknown("future_probe".into())
    );
    assert_eq!(report.checks[1].check.known(), None);
    assert_eq!(report.checks[1].check.to_string(), "future_probe (unknown)");
    assert_eq!(report.checks[1].level, CheckLevel::Warn);

    // Passed on unchanged in `--json`.
    assert_eq!(serde_json::to_value(&report).unwrap(), wire);

    // Non-string check names and unknown check levels are still refused.
    let non_string = json!({"check": 42, "level": "ok", "detail": "d"});
    assert!(serde_json::from_value::<CheckResult>(non_string).is_err());
    let bad_level = json!({"check": "future_probe", "level": "info", "detail": "d"});
    assert!(serde_json::from_value::<CheckResult>(bad_level).is_err());
}

/// Every `enum` (or single-value `const`) in `schema`, keyed by its path from the
/// schema's root.
fn enum_places(schema: &Value, at: &str, into: &mut BTreeMap<String, Vec<Value>>) {
    match schema {
        Value::Object(map) => {
            if let Some(values) = map.get("enum").and_then(Value::as_array) {
                into.insert(at.to_owned(), values.clone());
            } else if let Some(value) = map.get("const") {
                into.insert(at.to_owned(), vec![value.clone()]);
            }
            for (k, inner) in map {
                if !matches!(k.as_str(), "enum" | "const") {
                    enum_places(inner, &format!("{at}/{k}"), into);
                }
            }
        }
        Value::Array(items) => {
            for (i, inner) in items.iter().enumerate() {
                enum_places(inner, &format!("{at}/{i}"), into);
            }
        }
        _ => {}
    }
}

/// The variant names serde reads for `T`, as its refusal of `probe`, a variant it
/// doesn't have, lists them.
fn serde_variants<T: DeserializeOwned + Debug>(probe: Value) -> Vec<String> {
    let refusal = serde_json::from_value::<T>(probe).unwrap_err().to_string();
    let (_, expected) = refusal
        .split_once("expected ")
        .unwrap_or_else(|| panic!("serde didn't list the variants: {refusal}"));
    expected
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// The places in `/v1` responses of the growing sets, after checking that
/// `docs/versioning.md` still lists exactly these sets, each as worded here.
#[expect(
    clippy::too_many_lines,
    reason = "every set and its places, written out"
)]
fn growing_places() -> BTreeSet<&'static str> {
    let declared: [(&str, &[&str]); 18] = [
        (
            "a task's status, kind and outcome",
            &[
                "TaskView/properties/status",
                "TaskView/properties/kind",
                "TaskView/properties/outcome",
                "CreatedTaskView/properties/status",
                "CreatedTaskView/properties/kind",
                "CreatedTaskView/properties/outcome",
                "SimilarTaskView/properties/status",
                "SimilarTaskView/properties/outcome",
                "GraphTask/properties/status",
                "GraphTask/properties/kind",
                "ProjectGraphTask/properties/status",
                "ProjectGraphTask/properties/kind",
                "RoadmapNodeView/properties/kind",
                "RoadmapNodeView/properties/outcome",
                "NeighbourView/properties/status",
                "NeighbourView/properties/outcome",
            ],
        ),
        (
            "a task's display status (in a project's graph and roadmap)",
            &[
                "ProjectGraphTask/properties/display",
                "RoadmapNodeView/properties/display",
            ],
        ),
        (
            "what a blocked task waits on",
            &[
                "BlockedView/properties/on",
                "GraphTask/properties/blocked_on",
                "ProjectGraphTask/properties/blocked_on",
                "RoadmapNodeView/properties/blocked_on",
            ],
        ),
        ("a link's kind", &["LinkView/properties/kind"]),
        ("a note's kind", &["NoteView/properties/kind"]),
        ("an event's verb", &["HistoryView/properties/verb"]),
        (
            "the part of `musterd` that acted (`SystemActor`)",
            &["ActorView/oneOf/1/properties/system"],
        ),
        (
            "a notice's kind (in a subscription's notices and in an inbox, the holder's \
             kinds `lease_expiring`, `taken_back` and `note_added` and the task-less \
             `health` included: [Notices](notices.md#notice-kinds))",
            &[
                "SubscriptionView/properties/notices/items",
                "NoticeView/properties/kind",
            ],
        ),
        // A string with no `enum`, nor a `pattern` in an answer, so a new adapter
        // reaches an old client.
        ("a push target's adapter (`rex`, `webhook:<name>`)", &[]),
        (
            "where a search matched",
            &["SearchHitView/properties/matched/items"],
        ),
        ("a doctor check", &["DoctorCheck"]),
        (
            "an agent's kind (in `GET /v1/agents`)",
            &["AgentView/properties/kind"],
        ),
        (
            "procedure step kinds, reporters, evidence types, run endings and report outcomes",
            &[
                "StepView/properties/kind",
                "StepView/properties/by",
                "StepView/properties/evidence/additionalProperties",
                "StartView/properties/evidence/additionalProperties",
                "RunView/properties/ended",
            ],
        ),
        // A string with no `enum` in an answer, as a push target is.
        (
            "who can't claim a spawned task (a procedure step's `exclude`)",
            &[],
        ),
        (
            "a phase's state",
            &[
                "CurrentPhaseView/properties/state",
                "RoadmapNodeView/properties/phase",
            ],
        ),
        (
            "a roadmap's kinds of drift",
            &["DriftCount/properties/kind", "DriftView/properties/kind"],
        ),
        (
            "the kinds of change to a roadmap",
            &["PlanChangeView/properties/kind"],
        ),
        (
            "and an export line's `record`",
            &[
                "ExportLine/oneOf/0/allOf/1/properties/record",
                "ExportLine/oneOf/1/allOf/1/properties/record",
                "ExportLine/oneOf/2/allOf/1/properties/record",
                "ExportLine/oneOf/3/allOf/1/properties/record",
                "ExportLine/oneOf/4/allOf/1/properties/record",
            ],
        ),
    ];
    let listed = include_str!("../../../docs/versioning.md")
        .split_once("in these sets, and only these: ")
        .and_then(|(_, rest)| rest.split_once(". A client reads"))
        .expect("docs/versioning.md lists the growing sets")
        .0;
    assert_eq!(
        listed,
        declared.map(|(words, _)| words).join(", "),
        "the growing sets docs/versioning.md lists changed; update `declared` here, and \
         move the set's values out of or into the pinned closed enums"
    );
    declared
        .iter()
        .flat_map(|(_, places)| places.iter().copied())
        .collect()
}

/// Pins every closed response enum in the generated OpenAPI schema and checks that the
/// remaining response enums are exactly the growing sets `docs/versioning.md` lists.
///
/// `.github/oasdiff-levels.txt` sets `response-property-enum-value-added info` so the
/// growing sets can gain values. Because oasdiff can't scope that level per schema, this
/// test guards the closed response enums instead.
#[test]
fn closed_response_enums_are_pinned_and_growing_sets_match_versioning() {
    let doc = serde_json::to_value(openapi()).unwrap();
    let schemas = &doc["components"]["schemas"];
    let response_schemas: BTreeSet<String> = OPERATIONS
        .iter()
        .filter_map(|op| op.response)
        .chain(std::iter::once("Problem"))
        .flat_map(|r| reached(&doc, r))
        .collect();

    let mut found = BTreeMap::new();
    for name in &response_schemas {
        assert!(schemas.get(name).is_some(), "missing schema {name}");
        enum_places(&schemas[name], name, &mut found);
    }

    // Closed response enums and their exact wire values in the generated OpenAPI schema.
    let closed: BTreeMap<&str, &[&str]> = [
        ("CheckLevel", &["ok", "warn", "fail"][..]),
        (
            "ClaimResponse/properties/mode",
            &["fresh", "take_over_expired"],
        ),
        ("ClaimResponse/properties/repeat", &["new", "already_yours"]),
        ("LastClaimView/properties/ended", &["expired", "released"]),
        ("RenewResponse/properties/mode", &["extended", "revived"]),
        ("RepoView/oneOf/0/properties/by", &["remote"]),
        ("RepoView/oneOf/1/properties/by", &["path"]),
        (
            "MachineSampleView/properties/memory_level",
            &["normal", "warn", "critical"],
        ),
        ("TaskShape", &["muster.task/1"]),
    ]
    .into();

    let growing = growing_places();

    assert!(
        growing.iter().all(|path| !closed.contains_key(path)),
        "a response enum can't be listed as both closed and growing"
    );

    for (&path, &want) in &closed {
        let got = found.get(path).unwrap_or_else(|| {
            panic!(
                "closed response enum {path} is missing from the generated OpenAPI schema; \
                 changing a closed response enum is a breaking change per docs/versioning.md, \
                 unless the set is declared growing there"
            )
        });
        let want: Vec<Value> = want.iter().map(|value| json!(value)).collect();
        assert_eq!(
            got, &want,
            "closed response enum {path} changed in the generated OpenAPI schema; \
             adding a value is a breaking change per docs/versioning.md, unless the set \
             is declared growing there"
        );
    }

    let found_growing: BTreeSet<&str> = found
        .keys()
        .map(String::as_str)
        .filter(|path| !closed.contains_key(path))
        .collect();
    assert_eq!(
        found_growing, growing,
        "unpinned response enums in the generated OpenAPI schema don't match the growing \
         sets listed in docs/versioning.md; pin any closed response enum here (adding a \
         value to one is a breaking change per docs/versioning.md) or declare the set \
         growing in docs/versioning.md with Growing<T>"
    );
}

/// Some closed schemas are written by hand (`schema.rs`, `RepoView`, `ActorView`), so a
/// new variant wouldn't reach the document the test above reads: this pins the variants
/// serde knows. `ActorView`'s two forms are closed too, though neither is an enum there.
#[test]
fn closed_enums_with_hand_written_schemas_have_no_new_variants() {
    let one = || json!("?");
    for (name, got, want) in [
        (
            "ClaimMode",
            serde_variants::<ClaimMode>(one()),
            &["fresh", "take_over_expired"][..],
        ),
        (
            "Repeat",
            serde_variants::<Repeat>(one()),
            &["new", "already_yours"],
        ),
        (
            "ClaimEnd",
            serde_variants::<ClaimEnd>(one()),
            &["expired", "released"],
        ),
        (
            "RenewMode",
            serde_variants::<RenewMode>(one()),
            &["extended", "revived"],
        ),
        (
            "RepoView",
            serde_variants::<RepoView>(json!({"by": "?"})),
            &["remote", "path"],
        ),
        (
            "ActorView",
            serde_variants::<ActorView>(json!({"?": null})),
            &["agent", "system"],
        ),
    ] {
        assert_eq!(
            got, want,
            "the variants of closed response enum {name} changed; adding one is a breaking \
             change per docs/versioning.md, unless the set is declared growing there"
        );
    }
}

#[test]
fn a_notice_view_shows_its_notice_and_a_health_change_by_name() {
    let notice = muster_core::NewNotice {
        agent: "mac:op".parse().unwrap(),
        kind: muster_core::NoticeKind::Health,
        task: None,
        event: None,
        source: "notifier_lag@2026-11-24T00:00:00Z".into(),
        created_at: t0(),
        detail: None,
        health: Some(muster_core::HealthChange {
            check: "notifier_lag".into(),
            level: muster_core::HealthLevel::Warn,
            was: muster_core::HealthLevel::Ok,
            detail: "p95 22 s (120 notices)".into(),
        }),
    }
    .numbered(muster_core::NoticeNumber::new(1902));
    let summary = "health notifier_lag: warn (was ok): p95 22 s (120 notices)";
    let view = NoticeView::new(&notice, summary.into());
    assert_eq!(
        serde_json::to_value(&view).unwrap(),
        json!({
            "agent": "mac:op", "number": 1902, "kind": "health",
            "created_at": "2026-11-24T00:00:00Z", "summary": summary,
            "health": {
                "check": "notifier_lag", "level": "warn", "was": "ok",
                "detail": "p95 22 s (120 notices)"
            }
        })
    );
    // A check this build doesn't know is shown by its name, as a client reads it.
    let mut newer = notice.health.clone().unwrap();
    newer.check = "disk_temperature".into();
    newer.level = muster_core::HealthLevel::Fail;
    let shown = HealthView::from(&newer);
    assert_eq!(shown.check, Growing::Unknown("disk_temperature".into()));
    assert_eq!(shown.level, CheckLevel::Fail);
    assert_eq!(shown.was, CheckLevel::Ok);
}

#[test]
fn a_push_body_takes_rex_or_a_named_webhook_and_its_view_reads_a_newer_adapter() {
    for target in ["rex", "webhook:ops"] {
        let body: PushBody = serde_json::from_value(json!({ "target": target })).unwrap();
        assert_eq!(body.target.to_string(), target);
    }
    for target in ["slack", "webhook:", "webhook:a b", "Rex"] {
        assert!(
            serde_json::from_value::<PushBody>(json!({ "target": target })).is_err(),
            "{target}"
        );
    }
    // `if_unset` is optional and false when absent, and is written only when true, so a
    // plain set reads as it did before it existed.
    let plain: PushBody = serde_json::from_value(json!({"target": "rex"})).unwrap();
    assert!(!plain.if_unset);
    assert_eq!(
        serde_json::to_value(&plain).unwrap(),
        json!({"target": "rex"})
    );
    let guarded: PushBody =
        serde_json::from_value(json!({"target": "rex", "if_unset": true})).unwrap();
    assert!(guarded.if_unset);
    assert_eq!(
        serde_json::to_value(&guarded).unwrap(),
        json!({"target": "rex", "if_unset": true})
    );
    assert!(
        serde_json::from_value::<PushBody>(json!({"target": "rex", "if_unset": "yes"})).is_err()
    );
    // No target is no push: `muster push --off` prints `{}`.
    let cleared: PushView = serde_json::from_value(json!({})).unwrap();
    assert_eq!(cleared.target, None);
    assert_eq!(serde_json::to_value(&cleared).unwrap(), json!({}));
    let newer: PushView = serde_json::from_value(json!({"target": "pager:me"})).unwrap();
    assert_eq!(newer.target, Some(Growing::Unknown("pager:me".into())));
    // The request's schema holds the rule; the answer's leaves room for a new adapter.
    let doc = serde_json::to_value(openapi()).unwrap();
    let s = &doc["components"]["schemas"];
    let forms = &s["PushBody"]["properties"]["target"]["oneOf"];
    assert_eq!(forms[0]["enum"], json!(["rex"]));
    assert_eq!(forms[1]["pattern"], "^webhook:[A-Za-z0-9_-]{1,64}$");
    assert!(
        s["PushView"]["properties"]["target"]
            .get("pattern")
            .is_none()
    );
    assert!(s["PushView"]["properties"]["target"].get("enum").is_none());
}

#[test]
fn a_subscriptions_add_is_optional_and_written_only_when_true() {
    // So a plain subscription reads, and hashes for its idempotency key, as it did before
    // `add` existed.
    let plain: SubscribeBody = serde_json::from_value(json!({"project": "uwb"})).unwrap();
    assert!(!plain.add);
    assert!(serde_json::to_value(&plain).unwrap().get("add").is_none());
    let adding: SubscribeBody = serde_json::from_value(json!({"add": true})).unwrap();
    assert!(adding.add);
    assert_eq!(serde_json::to_value(&adding).unwrap()["add"], true);
    assert!(serde_json::from_value::<SubscribeBody>(json!({"add": "yes"})).is_err());
    let doc = serde_json::to_value(openapi()).unwrap();
    let body = &doc["components"]["schemas"]["SubscribeBody"];
    assert_eq!(body["properties"]["add"]["type"], "boolean");
    assert!(
        !body["required"]
            .as_array()
            .is_some_and(|r| r.contains(&json!("add"))),
        "{body}"
    );
}

#[test]
fn a_subscription_names_no_address_its_agent_is_the_caller() {
    assert!(serde_json::from_value::<SubscribeBody>(json!({"address": "mac:orch-ad"})).is_err());
    let doc = serde_json::to_value(openapi()).unwrap();
    let s = &doc["components"]["schemas"];
    assert!(s["SubscribeBody"]["properties"].get("address").is_none());
    assert!(s["SubscriptionView"]["properties"].get("address").is_none());
    assert_eq!(s["SubscriptionView"]["required"][0], "agent");
}

#[test]
fn an_agent_view_tells_an_older_answer_from_an_agent_that_watches_nothing() {
    let seen: jiff::Timestamp = "2026-11-24T00:00:00Z".parse().unwrap();
    let agent = muster_core::Agent {
        id: "mac:orchestrator".parse().unwrap(),
        kind: muster_core::AgentKind::Claude,
        model: None,
        launcher: None,
        run: None,
        orchestrator: None,
        first_seen: seen,
        last_seen: seen,
        retired_at: None,
    };

    // Unfilled, as an older server answers: neither field, read back as not known.
    let older = serde_json::to_value(AgentView::new(&agent, Vec::new())).unwrap();
    assert!(older.get("watching").is_none() && older.get("watching_every_project").is_none());
    let older: AgentView = serde_json::from_value(older).unwrap();
    assert_eq!((older.watching, older.watching_every_project), (None, None));

    // An agent that watches nothing still sends both.
    let nothing = AgentView::new(&agent, Vec::new()).with_watching(BTreeSet::new(), false);
    let sent = serde_json::to_value(&nothing).unwrap();
    assert_eq!(sent["watching"], json!([]));
    assert_eq!(sent["watching_every_project"], json!(false));
    assert_eq!(serde_json::from_value::<AgentView>(sent).unwrap(), nothing);

    // Project keys only, in key order, and no key stands for every project.
    let projects = ["web", "app", "ops"].map(|key| key.parse().unwrap());
    let watching = AgentView::new(&agent, Vec::new()).with_watching(projects.into(), true);
    let sent = serde_json::to_value(&watching).unwrap();
    assert_eq!(sent["watching"], json!(["app", "ops", "web"]));
    assert_eq!(sent["watching_every_project"], json!(true));
}

#[test]
fn future_export_records_round_trip_but_malformed_known_records_fail() {
    let line = json!({"record":"future","new":{"fields":["stay"]}});
    assert_eq!(
        v(&serde_json::from_value::<ExportLine>(line.clone()).unwrap()),
        line
    );
    for malformed in [
        json!({"record":"task","id":"uwb-1"}),
        json!({"record":5}),
        json!({}),
    ] {
        assert!(serde_json::from_value::<ExportLine>(malformed).is_err());
    }
}
