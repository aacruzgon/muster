use std::collections::BTreeSet;

use muster_core::{
    Claim, ClaimEnd, ClaimEpoch, ClaimToken, LastClaim, Priority, Revision, Task, TaskKind,
    TaskParts, TaskState, Title,
};

use super::*;

const TOKEN: &str = "abababababababababababababababababababababababababababababababab";
const OLD_TOKEN: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";

fn held_task() -> Task {
    let t0: jiff::Timestamp = "2026-11-24T00:00:00Z".parse().unwrap();
    let e1 = ClaimEpoch::NEVER.next().unwrap();
    let e2 = e1.next().unwrap();
    Task::new(TaskParts {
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
        rev: Revision::FIRST,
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
    })
    .unwrap();
    let detail = serde_json::to_string(&TaskDetail {
        task: view.clone(),
        links: Vec::new(),
        notes: None,
        events: None,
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
        matched: [muster_core::SearchField::Notes].into(),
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
        serde_json::json!(["progress", "finding", "question", "report"])
    );
    assert_eq!(schema["required"], serde_json::json!(["token"]));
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

#[test]
fn a_repo_view_refuses_fields_it_doesnt_declare() {
    let valid = [
        serde_json::json!({"by": "remote", "url": "git@github.com:o/r.git"}),
        serde_json::json!({"by": "path", "machine": "mac", "path": "/work/r"}),
    ];
    for json in valid {
        let view: RepoView = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&view).unwrap(), json);
        let mut extra = json;
        extra["extra"] = serde_json::json!(1);
        assert!(serde_json::from_value::<RepoView>(extra.clone()).is_err());
    }
    // A remote with a path's field, and a path with a remote's, are refused too.
    let mixed = serde_json::json!({"by": "remote", "url": "u", "path": "/p"});
    assert!(serde_json::from_value::<RepoView>(mixed).is_err());
    // The schema says the same: every arm is closed, and requires what it declares.
    let arms = arms("RepoView");
    assert_eq!(arms.len(), 2);
    for arm in arms {
        assert_eq!(arm["additionalProperties"], false, "{arm}");
        let declared: BTreeSet<_> = arm["properties"].as_object().unwrap().keys().collect();
        let required: BTreeSet<_> = arm["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(declared.len(), required.len(), "{arm}");
        assert!(declared.iter().all(|d| required.contains(*d)), "{arm}");
    }
}

#[test]
fn an_actor_view_is_an_agent_or_the_system_and_nothing_else() {
    let agent = ActorView::Agent("mac:w1".parse().unwrap());
    let system = ActorView::System(muster_core::SystemActor::Reaper);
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
    // Neither, both, and an extra field are all refused: the type can't hold them.
    for bad in [
        serde_json::json!({}),
        serde_json::json!({"agent": "mac:w1", "system": "reaper"}),
        serde_json::json!({"agent": "mac:w1", "extra": 1}),
        serde_json::json!({"system": "reaper", "extra": 1}),
        serde_json::json!({"system": "nobody"}),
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
        ActorView::System(muster_core::SystemActor::Reaper)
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
        ActorView::System(muster_core::SystemActor::Reaper),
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
