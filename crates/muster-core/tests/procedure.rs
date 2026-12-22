//! Drive the PR gates with valid, stale, unauthorized and out-of-order requests.
use std::collections::BTreeSet;

use muster_core::{
    AgentId, Claim, ClaimEpoch, ClaimMode, ClaimToken, Credential, Evidence, EvidenceValue,
    GateActor, GateError, Priority, ProcedureDef, Readiness, Revision, Run, RunEnd, Serves,
    StepAction, StepFacts, Task, TaskKind, TaskParts, TaskState, Title, decide_step,
};
use serde_json::json;

fn held(id: &str, holder: &str, token: char) -> Task {
    let now = "2026-12-12T00:00:00Z".parse().unwrap();
    let claim = Claim {
        agent: holder.parse().unwrap(),
        token: ClaimToken::from_hex(token.to_string().repeat(64)).unwrap(),
        epoch: ClaimEpoch::NEVER.next().unwrap(),
        claimed_at: now,
        lease_until: "2026-12-13T00:00:00Z".parse().unwrap(),
    };
    Task::new(TaskParts {
        procedure: None,
        serves: None,
        decisions: Vec::new(),
        id: id.parse().unwrap(),
        title: Title::new("Review").unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        claim_epoch: claim.epoch,
        state: TaskState::InProgress(claim),
        last_claim: None,
        labels: BTreeSet::new(),
        acceptance: vec![],
        files: vec![],
        defer_until: None,
        rev: Revision::FIRST,
        created_at: now,
        updated_at: now,
    })
    .unwrap()
}

fn definition() -> ProcedureDef {
    serde_json::from_value(json!({
        "name":"pr","head":"head","on_new_head":"ci","step":[
            {"name":"build","kind":"work","evidence":{"head":"sha"},"next":"ci"},
            {"name":"ci","kind":"check","by":"not_author","evidence":{"head":"sha"},"on_fail":"build","next":"audit"},
            {"name":"audit","kind":"task","evidence":{"head":"sha"},"task":{"title":"Audit {title}","body":"{head}","exclude":"authors"},"on_fail":"build","next":"decisions"},
            {"name":"decisions","kind":"decision","next":"merge"},
            {"name":"merge","kind":"record","by":"not_author","evidence":{"head":"sha"}}
        ]
    })).unwrap()
}

struct World {
    parent: Task,
    auditor: Task,
    definition: ProcedureDef,
    run: Run,
    spawned: Option<Serves>,
}

impl World {
    fn new() -> Self {
        let parent = held("pr-1", "mac:author", 'a');
        let definition = definition();
        let run = Run::start(
            &parent,
            &definition,
            1,
            Evidence::new(),
            &[],
            &parent.claim().unwrap().agent,
            parent.created_at,
        )
        .unwrap()
        .run;
        Self {
            parent,
            definition,
            run,
            auditor: held("pr-2", "mac:auditor", 'b'),
            spawned: None,
        }
    }

    fn request(&mut self, pick: u8, head: &str) -> Result<(), GateError> {
        let parent = self.parent.claim().unwrap();
        let audit = self.auditor.claim().unwrap();
        let reporter: AgentId = "mac:reporter".parse().unwrap();
        let evidence = Evidence::from([("head".into(), EvidenceValue::Text(head.into()))]);
        let step = self.run.step.as_str();
        let pass = |step| StepAction::Pass {
            step,
            evidence: &evidence,
            report: Some("built"),
        };
        let (agent, credential, action) = match pick {
            0 => (&reporter, Credential::NoToken, StepAction::Head(head)),
            1 => (&reporter, Credential::NoToken, StepAction::Retry(step)),
            2 => (
                &reporter,
                Credential::NoToken,
                StepAction::Fail {
                    step,
                    head: Some(head),
                    reason: "failed",
                },
            ),
            3 => (
                &parent.agent,
                Credential::Token(parent.token.clone()),
                pass("audit"),
            ),
            4 => (&reporter, Credential::NoToken, pass("merge")),
            5 => (
                &audit.agent,
                Credential::Token(audit.token.clone()),
                StepAction::Head(head),
            ),
            _ if step == "build" => (
                &parent.agent,
                Credential::Token(parent.token.clone()),
                pass(step),
            ),
            _ if step == "audit" => (
                &audit.agent,
                Credential::Token(audit.token.clone()),
                pass(step),
            ),
            _ => (&reporter, Credential::NoToken, pass(step)),
        };
        let ready = Readiness::Ready(ClaimMode::Fresh);
        let facts = StepFacts {
            task: &self.parent,
            definition: &self.definition,
            run: &self.run,
            decisions: &[],
            readiness: ready,
            now: self.parent.created_at,
            spawned: self
                .spawned
                .as_ref()
                .map(|serves| (&self.auditor, serves, ready)),
        };
        let result = decide_step(
            &facts,
            GateActor {
                agent,
                launcher: None,
                credential: &credential,
            },
            action,
        );
        if matches!(action, StepAction::Pass { step: "audit", .. })
            && self.run.authors.contains(agent)
        {
            assert!(result.is_err(), "author verdict accepted");
        }
        let change = result?;
        self.run = change.run;
        if let Some(spawn) = change.spawn {
            self.run.awaits = Some(self.auditor.id.clone());
            self.spawned = Some(spawn.serves);
        }
        Ok(())
    }
}

#[test]
fn procedure_only_finishes_with_final_head_evidence_and_an_independent_verdict() {
    let mut seed = 0x4e91_b15a_8367_21c3_u64;
    let mut finished = 0;
    for _ in 0..512 {
        let mut world = World::new();
        for _ in 0..96 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let pick = (seed % 16) as u8;
            let candidate = format!("{:040x}", seed % 12);
            let head = if seed & 32 == 0 {
                world.run.head.clone().unwrap_or(candidate)
            } else {
                candidate
            };
            let _ = world.request(pick, &head);
            if world.run.ended == Some(RunEnd::Done) {
                for step in ["ci", "audit", "merge"] {
                    let evidence = &world.run.evidence[step];
                    assert_eq!(
                        evidence.fields["head"],
                        EvidenceValue::Text(world.run.head.clone().unwrap())
                    );
                    assert_eq!(evidence.round, world.run.rounds[step]);
                    assert!(!world.run.authors.contains(&evidence.by));
                }
                for step in ["build", "decisions"] {
                    assert!(world.run.evidence.contains_key(step));
                }
                finished += 1;
                break;
            }
        }
    }
    assert!(finished > 0, "no run exercised its final gate");
}
