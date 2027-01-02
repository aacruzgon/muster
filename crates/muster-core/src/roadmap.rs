//! A project's roadmap (docs/living-roadmap.md, ADR 0013): the tree under one epic, in the
//! order Muster keeps. The tree, its order, a phase's state, what is next and where the plan and
//! the work disagree are worked out here from the tasks at each read, and never stored
//! ([`roadmap`]); so is a plan as it was ([`dated_roadmap`]), and what a change to the plan writes ([`decide_roadmap`]).

mod change;
mod drift;
mod facts;
mod history;
mod rank;
mod tree;
mod view;

pub use change::{
    Adopt, DEFAULT_GATE, Destination, NewRoot, ParentChange, Placed, PlanReason,
    ROADMAP_MAX_CHANGES, ROADMAP_MAX_LINKS, ROADMAP_MAX_WRITES, ReasonError, RoadmapChange,
    RoadmapDecision, RoadmapError, RoadmapRequest, RootEpic, Spot, decide_roadmap,
};
pub use drift::{Drift, DriftKind, STALE_AFTER};
pub use facts::{NamedTask, PlanFacts, PlanRun, PlanTask};
pub use history::{PlanChange, PlanChangeKind, PlanEvent, PlanHistory, PlanTime, dated_roadmap};
pub use rank::{Rank, RankError};
pub use view::{
    CurrentPhase, NEXT_SHOWN, Neighbour, PhaseState, Place, PlanView, Position, Progress, Roadmap,
    RoadmapNode, place_of, plan_order, roadmap,
};
