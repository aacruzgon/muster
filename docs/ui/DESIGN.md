# Muster UI: design

A design for Muster's Phase 4 UI ([roadmap](../roadmap.md#phase-4-scale-and-convenience), [risks Q13](../risks.md#open-questions)). The UI is for one human who supervises a team of AI coding agents through an orchestrator agent, and it is also for those agents. It is read-only first; the first write, of the human's own read position, came on 2026-12-24 ([section 5](#5-interactions)). Its first target is a native Rust app drawing in a Rex pane with the kitty graphics protocol ([spike](../spikes/ui-kitty-pane.md)).

The wireframes are in `svg/` (one per screen, linked from the table) and `png/` (each in the light and the dark theme, reduced to 64 colours). The page that showed them with their notes and the Python that drew them stayed in the design's working folder and are not in the repository; wireframes 12 (2026-12-14) and 13 (2026-12-30) were drawn the same way, in the same palette and cell grid, and their PNGs rendered with headless Chrome and reduced to 64 colours. The research brief behind the principles is [`literature.md`](literature.md).

**Built so far** (decided by the user on 2026-12-10, ahead of Phase 4; [roadmap U1](../roadmap.md#the-ui-early)): `crates/muster-ui` draws 01, 02 (with its cannot-vouch state), 08 and 11, read-only, in a pane and as PNGs; U2 (decided 2026-12-14) adds 03 and 07, each with a narrow text form, without the scrubber, shelving or snooze ([README](README.md#the-debrief-since-you-left)); U3 adds 05 and 06, with their narrow text forms, from what tasks record today: CI, merge, the audited head, cost, the peek and turns stay "not available yet" ([README](README.md#task-detail-what-backs-this-close)). Your push target and unread notices are read as `<machine>:human` on every poll, as passive reads that don't make you look present and mark nothing read. **The first write** (decided by the user on 2026-12-24, [GitHub #920](https://github.com/aacruzgon/muster/issues/920)): the human marks notices of their own inbox read from the UI, and nothing else is written yet ([README](README.md#acting-on-your-inbox)); the same decision makes everything a key does reachable by the mouse. The idle workers and the first responder come from `GET /v1/agents`. U7 adds 12's Agents tab, with its narrow text form ([README](README.md#the-agents)). U4 adds 04, with its narrow text form, from one `GET /v1/projects/{key}/graph` per project with open work, without the hover layer, focus, pan, zoom or time ([README](README.md#the-dependency-graph)). Step 7 of [procedures](../procedures.md#building-it) adds their runs (2026-12-25): the ladder from the run in 05 and in 01's strips, the graph's badges and its by-step mode (`g`), open decisions in 01's needs-you queue and the orchestrator's band, and everything that needs you in full (`e`, `@needs-you`) ([README](README.md#procedures)). The Roadmap tab of 13 is built too (2027-01-02, slice 8 of [the living roadmap](../living-roadmap.md#building-it); [README](README.md#the-roadmap)), with its list, both narrow forms, the plan of a past day, and the graph and the by-step board of one phase. What the API can't give yet (metric history, who handled what, task lengths) is shown as "not available yet". The rest stays in Phase 4.

| # | Wireframe | Question it answers |
| --- | --- | --- |
| [01](svg/01-overview-needs-you.svg) ([light](png/01-overview-needs-you.png), [dark](png/01-overview-needs-you-dark.png)) | Overview: does anything need me? | Is there something only I can do, and is everything else in hand? |
| [02](svg/02-overview-all-clear.svg) ([light](png/02-overview-all-clear.png), [dark](png/02-overview-all-clear-dark.png)) | Overview, all clear | Nothing needs me: how do I know, and how long can I leave? |
| [03](svg/03-since-you-left.svg) ([light](png/03-since-you-left.png), [dark](png/03-since-you-left-dark.png)) | Debrief: since you left | What happened while I was away, and what does it mean for me? |
| [04](svg/04-graph-frontier.svg) ([light](png/04-graph-frontier.png), [dark](png/04-graph-frontier-dark.png)) | Dependency graph: the frontier | Where is the work, what holds it up, what unblocks the most? |
| [05](svg/05-task-provenance.svg) ([light](png/05-task-provenance.png), [dark](png/05-task-provenance-dark.png)) | Task detail: what backs this close | Is this task really done, and who says so? |
| [06](svg/06-agent-detail.svg) ([light](png/06-agent-detail.png), [dark](png/06-agent-detail-dark.png)) | Agent detail | What is this agent trying to do, is it healthy, how good is it? |
| [07](svg/07-attention-inbox.svg) ([light](png/07-attention-inbox.png), [dark](png/07-attention-inbox-dark.png)) | Inbox and the attention model | What reaches me, why, and what was kept from me? |
| [08](svg/08-health-vitals.svg) ([light](png/08-health-vitals.png), [dark](png/08-health-vitals-dark.png)) | Health: checks and vitals | Is Muster itself well? |
| [09](svg/09-shared-view-addresses.svg) ([light](png/09-shared-view-addresses.png), [dark](png/09-shared-view-addresses-dark.png)) | Shared view: addresses, pointing, text twin | How do the orchestrator and I look at the same thing? *(novel)* |
| [10](svg/10-decision-card-later.svg) ([light](png/10-decision-card-later.png), [dark](png/10-decision-card-later-dark.png)) | Later: decision card and delegation contract | How do I answer what only I can decide, and who decided that? *(novel, beyond read-only)* |
| [11](svg/11-narrow-pane.svg) ([light](png/11-narrow-pane.png), [dark](png/11-narrow-pane-dark.png)) | Narrow pane | What does the overview become at 54 columns, or with no graphics? |
| [12](svg/12-agents.svg) ([light](png/12-agents.png), [dark](png/12-agents-dark.png)) | Agents: every orchestrator and each project's agents | Who answers for each project, and who works on it? *(design, 2026-12-14; not built)* |
| [13](svg/13-roadmap.svg) ([light](png/13-roadmap.png), [dark](png/13-roadmap-dark.png)) | Roadmap: where the project is | Where is the project, what comes next, and is the plan still true? |

## 1. The situation it is designed for

Today the user runs an orchestrator Claude session that spawns 3 to 10 workers in Rex tabs on two machines (or several orchestrators sharing one `musterd`, each for its own projects: [12](#12-agents-orchestrators-and-each-projects-agents)), gets their reports pushed, has every pull request audited by another agent, merges when CI and the audit pass, and asks the user only for real decisions. The user checks in between other work. Muster will carry this: tasks with dependencies, atomic claims with leases, holder notices, subscriptions, inboxes, push, health checks and metrics.

Three users, with different needs:

- **The human**, whose attention is the scarcest thing in the system. They are a supervisor by exception (Sheridan's supervisory control [3, 4]): most of the time nothing needs them; when something does, it is a decision no agent may make, or a physical act no agent can do (a tape measure, an admin console).
- **The orchestrator agent**, the first responder. It already gets every notice, handles lease expiries, respawns, merges, and relays questions. It needs the same facts the human sees, as text.
- **Workers and auditors**, who mostly need their own task and inbox, and are already served by the CLI.

So the UI is not a project-management tool for a person (Muster's own non-goal), and it is not an agent-observability trace viewer. It is a **supervisory display for a human–agent team**, shared by the human and the orchestrator.

## 2. Principles, and the research behind each

Each principle changed something in the wireframes; the evidence is in section 12's references (the full brief, with verification notes, is [`literature.md`](literature.md)).

**P1. Answer "does anything need me?" first, and only count what truly needs a human.**
The default view leads with a queue that holds only items with a *required human response*: ISA-18.2's rule that every alarm must have a defined operator response, or it is not an alarm [10, 13]. An item qualifies if a person must act and an agent may not (a decision the delegation contract reserves, a physical act). Everything else is handled, ambient or recorded. Endsley's three levels of situation awareness give the screen's order: what is happening (strips), what it means (needs you, handled for you), what will happen (horizon) [8, 9]. *Wireframes 01, 07.*

**P2. Calm must be proven, not assumed.**
An empty list is ambiguous: idle, done, or broken. Weiser and Brown's calm technology moves information between periphery and centre [21], but a supervisory display that goes quiet because its feed died is the worst failure it can have. So the zero state is an **all-clear receipt**: the checks that would have put something in front of the human, each with its source, the time it was true, and the state of the monitoring chain itself (stream, push path, health subscription, orchestrator). When the UI cannot vouch, it says so and grays the receipt with its age. *Wireframe 02.*

**P3. Gray by default; colour only for abnormal and for "you".**
High-performance HMI: a gray, low-contrast base, colour reserved for abnormal states, redundant coding by shape and text, analog indicators with normal ranges [14, 15]. The UI uses four colours and nothing else: indigo for "waits on you", red for alarm, ochre for warn, teal for an agent's voice (the orchestrator, pointing). Every status also has a shape (hollow ready, dotted waiting, half-filled claimed, diamond on you, clock deferred, check closed), so the UI reads in grayscale, in the narrow text form and in the text twin. *All wireframes; legend in 04.*

*Amended for reading (muster-52, #197):* the task view's prose is read, not monitored, and in gray it read as black and white. Its **vivid** style, the default, sets four syntax inks there and nowhere else: steel for field labels, section titles and headings, blue for links, addresses and task ids, plum for inline code, green for file paths. They are decoration, so their hues stay at least 30° from the four that mean something, and each passes 4.5:1 on the pane and both panels in both themes (tested in `theme.rs`). The **quiet** style keeps the task view gray, as P3 first had it. The overview and health stay gray in either style.

**P4. Budget interruptions like an alarm system.**
ISA-18.2 and EEMUA 191 treat about one alarm per 10 minutes as acceptable for an operator, define floods (more than 10 in 10 minutes), chattering and stale alarms, and target a 5/15/80 high/medium/low mix [10–12]. Interruption research finds negotiated interruption (the person chooses when) best overall, with immediate interruption only where small delays matter [23–25], and that interrupted people work faster but with more stress [27]. The UI has four tiers (Interrupt, Queue, Ambient, Record), a rule per notice kind that says which tier and what response is expected, an attention budget the human sets, flood grouping, chatter holding, and shelving that expires. *Wireframe 07.*

**P5. Agents are first responders; the human is the escalation tier.**
Incident tools escalate from an acknowledging responder to the next tier only on timeout [45, 46]. In Muster the orchestrator already does this informally. The UI makes it explicit: the orchestrator's band shows it is alive and what it is on; "Handled for you" shows what it did and by which rule; a UI rule escalates to the human if the orchestrator is silent for 10 minutes with work waiting. Seeing the automation's actions keeps the human in the loop without asking for attention, against Bainbridge's ironies and out-of-the-loop loss [6, 7]. *Wireframes 01, 07.*

**P6. Show evidence, not confidence.**
Amershi et al.'s G1–G2 (make clear what the system can do and how well) and G11 (explain why) [2], and trust calibration against complacency and automation bias [5]: an agent's self-reported confidence is the wrong thing to show. The UI shows an **evidence ladder** (claim, work, PR, CI, audit, merge, close), marks every fact by its **source** (Muster saw it; recorded evidence; the worker says so; looked up live), separates **claimed** from **verified** acceptance criteria, flags an audit that no longer covers the merged head (GitHub's stale-approval rule [42]), and shows a track record per model and role in which a missed audit counts as a failure. *Wireframes 05, 06.*

**P7. Agents are users too: every view has an address and a text twin.**
Muster's agents read JSON and text, and the orchestrator and human already talk about tasks by id. The UI gives every region a stable **address** (`@mus-74.lane`, `@agent/mac:r4-notifier.heartbeat`), a **text twin** (`muster view <address> --text`, and `--json`), and a way for an agent to **point** at a region on the human's screen. This is new; it is argued in section 6. *Wireframe 09.*

**P8. Overview first; draw the frontier, not the graph.**
Shneiderman's mantra [49], Furnas's degree of interest and van Ham and Perer's "search, show context, expand on demand" [56–58]: at 512 tasks the graph shows the frontier (claimed, ready, on you) two hops deep, folds closed work into its epic band and deep waiting work into counts, and keeps the whole graph as a minimap. Sugiyama layering left to right [54, 55], epic bands for visual momentum across re-layouts [59]. *Wireframe 04.*

**P9. Time is a first-class axis: now, while you were away, and next.**
Change blindness: changes during a disruption go unnoticed unless marked [61]; Shneiderman's "history" task [49]; Endsley's projection [8]. The UI marks what changed since the human's last look (an indigo dot that clears when opened), offers a debrief ranked by meaning rather than time, a scrubber that rebuilds every view as of a past moment, and a **horizon** that projects what Muster knows (lease ends, deferrals, the ready queue running dry, the human's own subscription lapsing). *Wireframes 01, 02, 03.*

**P10. Supervise capacity, not just state.**
Fan-out and neglect-tolerance research: how many agents one person can supervise depends on how long each runs well unattended and on the wait times the person causes [18–20]. The agent view shows time since human touch against a tolerance learned from the lane's history; the decision card shows the cost of the human's waiting; the contract's statistics show how often the human was needed. *Wireframes 06, 10.*

**P11. Respect the pane.**
The spike's rules: dirty 256-px tiles are cheap, full Retina redraws are not; hover belongs on its own layer; draw only on change. (It also saw a slow server after idling, which [did not show again on Rex 1.0.1](../spikes/ui-kitty-pane.md#re-measured-on-rex-101).) A calm UI is also an idle UI: nothing animates, lease rings step once a minute, and the screen redraws only what changed. Text lives in terminal cells, which cost no tiles and are readable by agents through `rex capture`. *Section 9.*

## 3. Information architecture

**Objects.** Task (with its links, claim, notes, events, evidence), agent (identity; what it is to the team, an orchestrator, a worker, a person or a view; the projects it answers for or works on; claim, inbox, heartbeat), notice, check, and the views that combine them. The human is an object too: `mac:human`, an agent in Muster's model with an inbox, subscriptions and a read position, which anchors "since you left" on every machine.

**Display statuses.** Muster stores four statuses (`open`, `in_progress`, `blocked`, `closed`); the UI shows the states a supervisor reasons with, all derived from the record:

| Display | Glyph | From the record |
| --- | --- | --- |
| ready | hollow circle | `open`, every blocker closed, not deferred, not an epic (`muster ready`'s rule) |
| waiting | dotted circle | `open` with an open blocker (a `blocks` edge) |
| claimed | half circle + lease ring | `in_progress`; the ring is `lease_until − now` of the lease |
| on you | indigo diamond | `blocked` with `on: person` (v1); later an open `ask` or a close gate |
| blocked | square with a bar | `blocked` on `task` or `external` |
| deferred | clock | `open` with `defer_until` in the future |
| closed | check (faded) | `closed`; the outcome as text |
| proposed *(later)* | dashed circle with a plus | the roadmap's triage status |

"On you" is derived in v1 from `blocked.on = person`, which today also covers "waits on the orchestrator". Section 8 proposes how to tell the two apart.

**When a deferral ends.** A deferral set as a date (`muster defer --until 2027-06-30`) is stored as midnight UTC, so one ending then reads as that date, year included (`2027-06-30`), in every time zone; in one west of UTC it ends the evening before. Any other end reads in the reader's zone, with its year when that isn't this one. Where the date is longer than the room, a title or an id is cut, never the date. The horizon, which looks three hours ahead, is about when: it says the clock time an end comes at in the reader's zone (`19:00`), one set as a date too.

**Views and navigation.** Seven top-level views on number keys (Overview, Roadmap, Graph, Agents, Inbox, Health, Debrief: Roadmap took `2` on 2027-01-02, and the five after it [moved up by one](../living-roadmap.md#the-tab-keys-move). Wireframes 01 to 12 keep the numbers they were drawn with), plus detail views for a task and an agent, reached from any mention. Shneiderman's levels map to HP-HMI's display hierarchy: Overview is level 1 (the whole span of control), Graph, Agents (every orchestrator and each project's agents: [12](#12-agents-orchestrators-and-each-projects-agents)), Inbox and Health are level 2, task and agent details are level 3, and the raw `/metrics`, doctor output and event log are level 4.

**Persistent chrome.** Three rows never move (visual momentum [59]): the tab row with the stream's liveness and the clock; the **attention line** (how many things need you, the board's counts, the first responder: with several orchestrators, the one that answers for what needs you and how many others there are, [12](#12-agents-orchestrators-and-each-projects-agents)); and the key row, which ends with the current view's address.

**Addresses.** Every view and region has one (section 6). The grammar:

```
@overview  @graph?focus=mus-88  @debrief?since=13:05  @health/notifier_lag
@mus-74  @mus-74.lane  @mus-74.evidence  @mus-74.notes  @mus-74.brief  @mus-74.graph
@agent/mac:r4-notifier  @agent/mac:r4-notifier.heartbeat  .plan  .peek
@agents  @agents/app  @agents.orchestrators  @agents.people  @agents.others  @agents?group=machine
@inbox/mac:human  @inbox/mac:human#2011
@roadmap  @roadmap/app  @roadmap/app.drift  @roadmap/app.next
any address + ?at=2026-12-08T15:30        the same view in the past
```

## 4. The screens

### 01 Overview: does anything need me?
Three columns at 171 cells. **Needs you** holds decision and "blocked on you" cards, each with who asked and who relayed it, the question in the agent's words, *why you* (the contract row, or "no agent can do it"), what it holds up, and the read-only command that shows the rest. Below it: **Later, not now** (a real but distant operator task, scheduled rather than alarmed), **Handled for you** (what the orchestrator did, with its rule), and the **board** per project. The middle column has the orchestrator's band and one **flight strip** per agent [16], sorted by attention: name, kind and model, task, evidence ladder, the last 60 minutes (renewal ticks, note dots, PR squares), last note, lease ring. Quiet work (renewing with no notes) and stopped renewals are tinted, not alarmed. The right column has the **horizon** (the next 3 hours), **vitals** as gray sparklines in normal bands, with a **machines** row under them (each machine's load per CPU over the last hour against the 1.5 strain limit, its memory, swap and disk in words, and a strain held for 10 minutes or a silent reporter called out: [GitHub #227](https://github.com/aacruzgon/muster/issues/227)), and **watching for you** (the monitoring chain).

*States:* needs-you present (01), all clear (02), cannot vouch (02's inset), narrow (11). *Data:* `/v1/tasks?status=…`, a new agents list, `/v1/stream`, `/v1/inbox` as `mac:human`, `/v1/doctor`, `/metrics`.

*Amended for the read-only slice (muster-48, muster-49, muster-45; #193, #194, #189):* a strip whose holder's newest note is a `report` (a finished turn) **waits**, in gray with a thin gray edge, `waiting for review · PR #N` when its notes name one, and its silence isn't tinted as quiet, so the ochre edge means only a holder that may be stuck; after 4 hours of waiting with no new note it is quiet again (`waiting 4h+`). A strip with a note newer than the human last read its agent is marked **unread** (a bold name and a dot, never the attention edge); until the inbox gives `mac:human` a read position in Muster, the positions are kept per machine in the UI's state file. On a tall pane the rows the right and middle columns leave list the **checks**, compactly. Details in the [README](README.md#what-a-strip-says).

### 02 Overview, all clear
The same view with nothing to do. "Nothing needs you." in words, with the time and the source, then the **receipt** (nine checks, each naming its endpoint or metric), **what would break the calm** (the interrupt rules, a line each: four, and with several orchestrators a fifth for a busy project's ([12](#12-agents-orchestrators-and-each-projects-agents)); then the escalation path that works while the UI is closed), **you can leave for** (the earliest *known* future need, here the ready queue running dry, with the explicit caveat that unscheduled needs are pushed), and the **negative state**: when the stream drops or `musterd` is unready, the column says it can't confirm, shows the last good time, and grays the receipt. Agents recede to three gray lines each.

**A silent orchestrator breaks the calm.** While one of the interrupts for it (07, and [12](#12-agents-orchestrators-and-each-projects-agents)) holds on a fresh answer, nothing says that nothing needs you: the attention chip, on every screen, reads `● orchestrator silent`, or `● ops silent` for a project's (`● 2 projects silent` for more), and follows `◆ N need you` as `● silent` or `● ops silent`; the head says `Not calm: …`, with each interrupt's line under it. On a short pane the column keeps the escalation line on the screen: the two silence rules fold into one (`1st responder silent 10m, or a project's`), then the blank rows go, then receipt lines that warn of nothing are counted (`+3 more, no warning`); under an old answer's box, or failing checks and an alarm together, the paused line, the failing checks past the first and at last the receipt's warnings give way too, the last two counted.

### 03 Debrief: since you left
Opens with **one sentence** built from the counts by a fixed template (not a model): what closed, what merged, what now waits on you, what went wrong and recovered. A **swimlane timeline** has one lane per agent that held a claim (bars are claims, dashes are lapsed leases, dots are notes, squares are PRs, checks are closes, crosses are expiries, diamonds are blocks on you), plus a health lane, a lane for the human (last look, pushes), and the event density above. A **scrubber** (drag, or `[` `]` by event) rebuilds every view as of that moment from the event log, under a persistent teal frame so the past is never mistaken for now. The changes are **ranked for you** (needs you, your epics, handled, noise), epics show before/after progress, and **then → now** small multiples show the deltas.

### 04 Dependency graph: the frontier
Epic bands (`parent_of`) run horizontally; `blocks` edges run left to right in layers. The **critical path** to a chosen milestone is drawn heavy with an estimate from median task lengths; **leverage** badges count the open tasks downstream of each blocker ("unblocks 14"), indigo when the blocker waits on you, so the value of an answer is visible. The frontier is drawn in full; closed work folds into its band, deep waiting work into stacks ("+18 waiting · Phase 4"). **Hover** draws the node's neighbourhood and a card on a separate transparent layer. A left panel states the filter, the critical path and the leverage ranking in text, with a legend and a whole-graph minimap.

### 05 Task detail: what backs this close
The header states the verdict and the evidence ladder's count. **Acceptance** lists each criterion with who vouches for it: *verified* (an audit finding, a test, a check outside the worker) or *claimed* (the worker's report alone). **Provenance** is the chain from brief to unblocked tasks (claim, a lapse while the Mac lid was closed, revive, commits, PR, CI, audit with its must-fix and re-audit, merge, close), each step marked by **source**: an event Muster recorded, evidence the orchestrator recorded and Muster shape-checked (Muster never calls GitHub, per the roadmap's close-gate decision), the worker's own report, or a live lookup the UI made. The ladder checks that the audited head is the merged head. Right: links, claim history, cost against budget (later), and the source legend. Bottom: the task's **lane** (events in `task_rev` order on a time axis) and **who was told** (each notice the task caused and whether it was delivered by push or read from the inbox).

### 06 Agent detail
Identity chips (kind, model, role, launcher, run, machine, push target, inbox position) and a large lease ring. **Intent** from the brief, then the **plan** the worker posted as a note, ticked off by its later notes and labelled as the worker's word. **Notes**, and a **peek** at the last lines of the worker's Rex pane (`rex capture`, read-only). The **heartbeat**: the lease as a sawtooth (each renewal resets it; a stall runs down through the warn line), notes, questions, turns and tokens on one axis. **Supervision**: time since the human and since the orchestrator touched it, against a tolerance. **Track record** for this model and role in this project. **Steer** (later) as dashed placeholders with the exact command beside each. **Its inbox**: whether its warnings reached it.

### 07 Inbox and the attention model
The **funnel** (1,284 events → 212 notices → 205 handled by agents → 7 queued → 2 pushed) makes the filtering visible and auditable. The **attention budget**: interrupts per hour against a ceiling, the priority mix against 5/15/80, floods grouped, chatter held. The **rules** table: for each notice kind, its first responder, when it reaches the human, the expected response, whether it can be shelved, and its tier. **Your inbox** shows each notice with how it was delivered or why it was held. **Every inbox** shows unread counts and push results per agent; here it finds a real fault (a worker whose pushes fail, which explains its stopped renewals in 01). **Shelved and scheduled** items expire and record who shelved them. **Snooze to activity** hides an item until it changes or a time passes (Linear [38]).

### 08 Health: checks and vitals
All 27 doctor checks as a quiet matrix (gray when ok, dashed when shelved, a faint mark when one recovered). Nine panels over 24 hours: read and write latency against N2 and N3, notifier lag against 15 s and 60 s with the earlier warn as a tinted span, notices per hour as small multiples by kind, memory against each unit's N9 share as bullet graphs, leases (renewals, expiries, reaper), backups as bullet graphs against their thresholds, flow (claims, closes, work in progress), pushes and the store. Tufte's sparklines and small multiples, Few's bullet graphs, no gauges [50–52].

### 09 Shared view: addresses, pointing and the text twin *(novel)*
Two Rex panes side by side: the UI in address mode, and the orchestrator's Claude session. The human asks why uwb-151 stalled; the orchestrator answers *with addresses* (`@uwb-151.lane`, `@inbox/mac:uwb-fw-ota`), runs `muster ui point @uwb-151.lane`, and the UI outlines that region in teal, saying who pointed and when. The orchestrator read the same region as its **text twin** (`muster view @uwb-151.lane --text`), which is shown in its pane. The palette completes addresses and verbs; addresses in notes and reports are links; ⌥-click pastes a region's address into the session beside it.

### 10 Later: a decision card and the delegation contract *(novel, beyond read-only)*
The decision card for `muster ask` / `answer`: the question, short context, **options with consequences** proposed by the asking agent (with its recommendation), **the default if nobody answers** and the **cost of waiting**, evidence as addresses, one-key answers, and **not mine**, which hands it back and counts as a vote to change the contract. The **delegation contract**: for each class of action (claim, respawn, take back, merge, triage, contract change, unsettled design choice, close an epic, budgets, force-push), what agents may do at each stage (see, judge, decide, act [3]) in five words (auto, tell, ask, you, never), the roles (Feng et al.'s levels [30]), and statistics that tell the human whether to delegate more or less.

### 11 Narrow pane
At 54 columns and with no images, the overview keeps its reading order and gets shorter: two-line strips without machine prefixes, a four-cell lease bar, text horizon, cell sparklines, the monitoring chain, since-you-left and the board. This layout *is* the text twin of `@overview`.

### 12 Agents: orchestrators and each project's agents
*Design, 2026-12-14 ([GitHub #548](https://github.com/aacruzgon/muster/issues/548)). The tab is built (roadmap U7, [README](README.md#the-agents)), and what changes on the overview, its attention line and silence rule among it (U8, [README](README.md#the-overview-with-several-orchestrators)). The user's decisions of the same day are at its end.*

The Agents tab (`4`, `@agents`) answers "who answers for each project, and who works on it?". Several orchestrators can share one `musterd`: in the wireframe, `mac:orchestrator` runs project `app` from the Mac and `build-box:orchestrator` runs `ops` and `web` from the other machine. Today's UI names one first responder, the unlaunched agent seen last, so the second orchestrator shows nowhere; its agents column lists only claim holders, which an orchestrator never is; and nothing in `/v1` ties an agent to a project ([README](README.md#running-it)).

**The tab, wide.** The left column lists the **current orchestrators** (below), one card each in an agent's teal: its kind and model, machine, the projects it is first responder for as chips, the projects it watches where another answers first as dashed `web 2nd` chips, its workers (those listed under the projects it is first responder for: holding, idle, finished), any claim it holds itself, and *because*, the record that makes it one ("subscribed to app and web"), so an inference is never shown as a fact (P6). Under them, the receipt's own check, "every project with active work has a live one", and the other sessions folded into one line (`+ 3 other sessions`, `e`). Then **people and views** (`<machine>:human`, `<machine>:muster-ui`, each machine's `muster-host`), listed with what they are, and any claim they hold, and never a responder; **not tied to a project** (below); a **machines × projects** grid (■ holding, □ idle); and **how Muster knows**, the rules below in one place. The rest of the pane is one section per project that isn't paused and has a task that isn't closed or a worker listed under it: its key, its first responder and how recently it was seen (`1st none` when nobody watches it, in ochre if it has active work), `+N watching` for the other current orchestrators that watch it, its counts (holding, idle, finished, ready, on you), then its workers, holding first, one two-line row each: the claimed glyph, the agent, kind and model, launcher, the claim (task id and title), the lease as a strip shows it (ring, `waiting · PR #N`, ochre `quiet 34m`), and its newest note. An idle worker shows the task it was placed by and how that ended; finished workers fold into one line (`+ 2 finished`, `e` expands it). **Paused** projects (below) fold into one gray line after the sections (`paused  uwb · 2 ready · its 1st quiet since Dec 9`, `e`). `g` groups by machine or by orchestrator (an orchestrator's group is the projects it is first responder for) instead of by project; `⏎` opens an agent's detail (06).

**Who is what.** Each agent the tab lists is in exactly one place, by the first of these that fits it:

1. **A person or a view:** named `human` or of kind `human`, or named `muster-ui` or `muster-host`.
2. **An orchestrator:** an agent that no launcher started, not retired, that holds a **live subscription** naming any notice kind but `health` (`NoticeKind::names_a_task`, so a kind added later, such as `no_progress`, counts too; one to `health` alone doesn't).
3. **A worker:** an agent a launcher started, or one that holds a claim or is named by a task's `last_claim` (an agent run by hand with `muster claim`, and the few early workers here started without a launcher). A worker with no task to place it by (it holds no claim, and no task's `last_claim` names it, such as one whose only task another agent has claimed since, or the loop of a [`rex-agent fanout`](../rex-agent-integration.md#fan-out), which is an agent of its own) has no project to be listed under, so it is listed under *not tied to a project*, once.
4. **Not tied to a project:** the rest, such as an unlaunched agent with no subscription and no task that names it, listed so that nothing Muster records is hidden.

A claim held by a person or an orchestrator shows on its line or card, not as a worker row, and counts in its project's holding count, but it isn't active work (below). `rex-agent spawn --task` (and `--next`) already subscribes the spawning orchestrator to the task's project ([rex-agent](../rex-agent-integration.md#notifications)), and an orchestrator that runs `muster watch` is subscribed too; a worker needs no subscription, since holder notices follow the claim. So this asks nothing new of an agent, and it is P5's own definition: the first responder is who Muster tells first. An agent that gains a subscription becomes an orchestrator at the next poll.

**Active work, and paused projects.** A project has **active work** while a worker (rule 3 above) holds a claim on one of its tasks: a worker is running there, and someone should be watching it. A claim held by a person (who is doing the work by hand) or by an orchestrator (which is its own watcher) isn't active work, so it never wakes a paused project, makes an old session current or raises the per-project interrupt. That one term is what the silence rule, the current-orchestrator rule, the receipt's check and its no-first-responder warning all use. A task blocked on you isn't active work: it is already the human's, in *needs you*, queued for the tier the silence rule escalates to, so it never turns into an interrupt because its project's orchestrator session has ended. A project with no active work whose first responder isn't live (or which has none) is **paused**: the normal state of a project run now and then, with ready, deferred or blocked tasks waiting for its next session. A paused project raises no interrupt and no warning, makes no orchestrator current, and folds into one gray line on the tab and on the receipt (`paused: uwb · 2 ready · its 1st quiet since Dec 9`).

**Current orchestrators, and other sessions.** `rex-agent` subscribes an orchestrator with no `--until`, and an orchestrator's Muster name is its session's, which changes with every session, so every orchestrator session of the last 30 days still holds a live subscription and is an orchestrator by the rule above. An orchestrator is **current** when it was seen within 10 minutes (`SEEN_WITHIN`), or is the first responder of a project with active work. Only current orchestrators get a card on the tab, a band on the overview, a place in the attention line's `+N`, a `1st` line in WATCHING FOR YOU and a line in either narrow form. The others are **other sessions**, ended or quiet: they fold into one line, `+ N other sessions`, which `e` expands, and they still take part in choosing a first responder, where one wins a project only when no live orchestrator watches it; it is current only if that project has active work, and then shows quiet, in gray.

**Its projects.** An orchestrator's projects are the projects its live subscriptions name; a subscription to every project makes it a candidate for each.

**Workers.** A worker is **holding** while it holds a claim, under its claim's task's project. One that holds none is **idle** while seen within 10 minutes (`SEEN_WITHIN`, today's idle workers), and **finished** while last seen between 10 minutes and 7 days ago, which is most workers whose task has ended; it isn't listed once unseen for 7 days, so a **retired** agent (unseen 30 days, `retired_at`) is never on the tab, and `muster agents --retired` still lists it. The tab reads no retired agents. An idle or finished worker is placed under one project, by the task, among those `GET /v1/tasks` answers (which the UI already reads every poll), whose `last_claim` names it, with the latest `updated_at`; ties go to the higher task id. Three limits follow from what is recorded, and the tab doesn't hide them:

- `last_claim` carries no time, so the task is chosen by `updated_at`, when the task last changed, which a later note or edit moves too.
- The time shown beside it (`closed done 17:31`, `released 17:35`) is that task's `updated_at`, not when the claim ended.
- A task claimed since by another agent names that agent in its `last_claim`, so a worker whose only task was taken over has no task left and is listed under *not tied to a project*.

A worker that holds a claim in two projects at once (an auditor with a task in each) is listed under each, with that project's claim, and counts once in each project's counts and in each project's column of the machines × projects grid, but once in its machine's total of workers. One that held tasks in two projects and holds none now is listed once, under the project of its placing task.

The `idle` on the attention line and the footer's `idle workers` are the overview's count, of launched workers alone. An idle worker run by hand (rule 3) is still listed and counted in its project, and its row says `no launcher, not in the idle count`, so a count of 0 above it isn't read as a mistake.

**The first responder, per project** (`muster_core::first_responder`, which `muster roadmap --all` asks too). Of the orchestrators that watch a project, by name or through a subscription to every project, the first responder is chosen in this order: one seen within 10 minutes before one that wasn't; among those seen within 10 minutes, one subscribed to the project by name before one subscribed to every project, then the one first seen earliest, then the lower id; among the rest, the one seen last, then the lower id. `first_seen` never moves, so with two live orchestrators on one project the longest-running session keeps it until it goes quiet, and the choice doesn't flip with each minute's `last_seen`. Liveness comes first, so an orchestrator subscribed to every project (a bare `muster watch` outside a mapped repository makes one, and `rex-agent` then adds no named one) still answers for a project whose only named subscriber is another session; it loses only to a live orchestrator subscribed by name. An orchestrator that watches a project but isn't its first responder shows it as a dashed `2nd` chip on its card, and the project's line counts it (`+1 watching`). A first responder is live while seen within 10 minutes, in teal, and quiet after, in gray. A project nobody watches says `1st none`.

**The silence rule: today's interrupt, plus one per project.** Today's rule (07, `silent()` in `attention.rs`) is one interrupt when today's first responder, the agent seen last among the unlaunched agents that aren't a person, a view or a reporter and aren't retired, with or without a subscription (`crew()`), hasn't been seen for 10 minutes while anything waits (a task on you, or a ready task). The design keeps exactly that rule, over exactly that set of agents, not over its narrower *orchestrators*, and adds one per project:

- **Today's interrupt, unchanged:** today's first responder (above) not seen within 10 minutes, so no unlaunched agent that isn't a person, a view or a reporter has been, while a task is on you or ready anywhere: one interrupt, exactly `silent()`, with its message. So a new orchestrator session that hasn't subscribed yet, live, keeps it quiet, as today.
- **A project with active work whose first responder is quiet**, while another orchestrator is live: an interrupt naming the project ("ops: build-box:orchestrator silent 12m, 3 claims held"). It holds only while a worker holds a claim there, and counts those claims alone, so it ends when the work does, and it can't stand on a paused project.
- **A project with active work and no first responder at all:** a warning on the receipt, naming the project, since it is the gap below rather than a silence.

The per-project interrupt is the one place the design is louder than today, on purpose: it fires where a worker is running with no live orchestrator watching its project, which today's rule misses whenever any other orchestrator is live. Ready tasks alone never fire it, nor a person's or an orchestrator's own claim, nor a paused project; and with a single orchestrator it can't fire at all, since it needs another one live, so the interrupts are then exactly today's.

**The attention line** names a current orchestrator and no other agent: one with no subscription, seen later, is never named.

- **With several current ones**, it names the first responder of the project of the top "needs you" item when that one is current (`1st responder build-box:orchestrator for ops +1`); otherwise, and with nothing needing you, the current orchestrator seen last; `+N` counts the other current orchestrators.
- **With one**, it names that one with how long ago it was seen, as today's line does: `1st responder mac:orchestrator · 23 s`, or `· quiet 12m` in gray.
- **With none**, it says `none current · quiet 5 d`, how long since any orchestrator was seen, or `none current` alone when there is none at all.

The Agents tab's line and the overview's do this alike. Where the tab's line doesn't all fit, the name is the last thing cut: `for <project>` goes first, then the gaps close, then `(N on you)`, which the chip at the line's left covers, then the age (`+N` stays). Each is there wherever there is room for it.

**The overview, with several orchestrators.** With one current orchestrator nothing changes but who is named, and one warning: the band, WATCHING FOR YOU's `1st` row and the narrow form's line name that orchestrator, as the attention line does, and the receipt, whose first-responder line stays today's (the silence rule's own check), also warns of a project with active work that nobody watches (decided by the user on 2026-12-23). With more:

- **The agents column** has one band per current orchestrator, at most three, the one the attention line names always among them, then `+N more → 4 Agents`, each one line: its name, `1st ·` and its projects, and how recently it was seen. Workers' strips stay one per claim, sorted by attention; their task ids already name the project. Idle workers keep their count beside the ready queue.
- **WATCHING FOR YOU's `1st` row** becomes one line per current orchestrator: its projects, its name, its age.
- **The all-clear's receipt** says "first responders active · app, ops, web", checked for each project with active work, lists the paused ones on one gray line, and warns "ops: first responder quiet 12m" when a project with active work has none live.
- **The narrow overview (11)** has one orchestrator line per current orchestrator instead of one.

**The narrow text form** (below 100 columns, `t`, and `muster view @agents --text`) keeps the same order in one column: the attention line, current orchestrators (name, machine, projects, `2nd` ones, age), each project with its first responder, its counts and its workers (name without the machine, the machine in a column of its own, since here it is the point, kind, claim, lease or state, worded as the wide form words it), the paused projects' line, people and views, and the agents not tied to a project. It is the text twin of `@agents`.

**Addresses.** `@agents` is the tab; `@agents/<project>` one project's section (`@agents/app`), as `@health/<check>` is a check; `@agents.orchestrators`, `@agents.people` and `@agents.others` its left column's regions; `@agents?group=machine` (or `orchestrator`) the other groupings. An agent's detail stays `@agent/<machine>:<name>`.

**What the contract needs.** One read-only field: `AgentView.watching`, the projects of the agent's live subscriptions that name a task notice, in key order, and `watching_every_project`, true when one of them is for every project (no sentinel key). A server that knows them always sends both, `watching` as a list (empty when the agent watches nothing) and `watching_every_project` as a boolean; in `muster-api` both are `Option`s, so a client reading an older server's answer, which has neither, tells it from an agent that watches nothing. `musterd` fills them from `Store::subscriptions`, which already lists every live subscription, so no store change and no migration; `listAgents` becomes three reads (the agents, the tasks in progress, the subscriptions); `openapi.yaml` gains two response fields, which `oasdiff` doesn't count as a break; `muster agents` prints them. It changes one rule: `GET /v1/subscriptions` answers "never another agent's" ([Notices](../notices.md), [CLI and API](../cli-and-api.md#the-http-api)), and `/v1/agents` shows which projects another agent watches, the project keys and nothing more: not its notice kinds or when it lapses (decision 4 below). Appearing in `watching` at all also says one thing: that the agent has a subscription to a notice kind other than `health`. In `token` mode this widens what another machine reads ([Security](../security.md), "Who may list whom"), by project keys that `/v1/projects` and every task already show. The UI's fallback is triggered by the field's absence: against a server that doesn't send it, the UI uses today's rule, listing every agent it matches instead of the one seen last, marked `inferred`, with its projects "not known".

**The gap, and how to close it.** `rex-agent` subscribes the spawning orchestrator only for a spawn with a task (`--task` or `--next`), with a push (not `--no-push`), from the orchestrator's own host, and against a CLI and server that know `watch --show` ([rex-agent](../rex-agent-integration.md#notifications)). An orchestrator outside those cases has no subscription and shows under *not tied to a project* until it has one; one that claims a task itself in that time is a worker by rule 3, so its claim counts as active work and it is not named first responder. Two fixes:

- **No code:** the orchestrator's loop in the `muster` skill ([SKILL.md](../../.claude/skills/muster/SKILL.md#the-orchestrators-loop)) runs `muster watch --project <p>` once per session for each project it runs. This covers every case above, another host included, and is part of U7.
- **A follow-up outside this repository:** `rex-agent` could subscribe the orchestrator even with `--no-push`, since a subscription fills the inbox without any push.

The options weighed for each question, with what each would need; the one taken on 2026-12-14 is marked:

| Question | Option | Contract | Against the existing rules |
| --- | --- | --- | --- |
| Who is an orchestrator | **Its live subscription, no launcher** (taken) | `AgentView.watching`; no migration | Uses what `rex-agent` already records; passive reads are untouched; misses an orchestrator until its first subscription (the gap above); other sessions keep theirs, hence *current* and *paused* |
| | A reported role: `Muster-Agent-Role` from `MUSTER_AGENT_ROLE` (`orchestrator`, `worker`), set by `rex-agent` for its workers and on its calls as the orchestrator, and by the orchestrator's own start line | the header in `muster-api`; an `AgentRole` growing set in `muster-core`; the store's `AgentReport`; `schema/migrations/0007_agent_role.surql`; `AgentView.role`; the CLI reading and checking the variable; `rex-agent` | The same shape as kind, launcher and run, but the agent's own word (P6), and every orchestrator's environment must carry it; kind is rewritten at each refresh, so a call without the header would clear the role unless the role is kept until another replaces it, a new rule |
| | Today's inference, every match listed | none | Counts an agent run by hand outside a launcher, and gives no projects |
| | Registration: `muster agent --role orchestrator --project app,ops`, a `PUT` of the caller's own record | a new operation and body; a migration for the role and the projects; a CLI command | Explicit, but one more step each session, and stale when a session ends without unregistering; orchestrators are named per session |
| Its projects | **Its subscriptions** (taken) | the same field | Exactly who is told about the project |
| | Recorded activity: an `agent_project:[agent, project]` row with `last_at`, refreshed at most once a minute on each recorded request naming a project (a `project` query or body, a task id in the path) | a migration; a write beside `last_seen`'s; `AgentView.projects` | Shows where it acted, not what it answers for: an auditor reading another project's task would count; passive reads skip it, as `last_seen` does |
| | Reported: `Muster-Agent-Projects` from `MUSTER_PROJECTS` | a header, a migration, a field | Another variable to keep right, and the agent's word |
| | Configured: a project's `orchestrator` setting | a migration and an admin write | Stale, since an orchestrator's name changes with its session |
| The first responder | **Per project** (taken), the attention line naming the one for what needs you | none beyond the above | P5 per project; the silence rule per project |
| | One, globally, as today | none | Hides every other orchestrator |

A link from each worker to the orchestrator that spawned it (`Muster-Agent-Parent` from a `MUSTER_PARENT` that `rex-agent` sets) would make "by orchestrator" exact rather than by project; it needs a header, a migration and a field, and nothing in this design depends on it. Not now (decision 5). *(Since recorded, as `orchestrator`: [#522](https://github.com/aacruzgon/muster/issues/522), decided by the user on 2026-12-14. The agent detail's supervision uses it; the grouping here is still by project.)*

**Decisions taken (2026-12-14).** The user decided 1 to 4 and 6 on [the design's pull request](https://github.com/aacruzgon/muster/pull/549); 5 follows the design's recommendation and is taken by default, so the user can still change it at review:

1. **Who is an orchestrator:** an agent with a live task-notice subscription and no launcher (not a person, a view or a reporter). Not a reported `Muster-Agent-Role`, not today's inference alone (kept only for a server without `watching`), not registration.
2. **Its projects:** the projects its live subscriptions name. Not recorded activity, a reported header or a project setting.
3. **The first responder:** one per project, the attention line naming the one for what needs you, with `+N` for the others.
4. **What `/v1/agents` shows of another agent's subscriptions:** the project keys it watches (`watching`, `watching_every_project`), and nothing more (beyond the fact, implied, that it has such a subscription).
5. **The worker-to-orchestrator link** (`Muster-Agent-Parent`): not now. *(Taken by default.)*
6. **Past workers on the tab:** the 7-day fold covers *finished* workers, those with no claim last seen between 10 minutes and 7 days ago, folded per project; retired agents (unseen 30 days) never appear on the tab, and `muster agents --retired` still lists them. Not a fold of agents retired in the last 7 days.

**Decided on the tab's pull request (2026-12-22),** [PR #704](https://github.com/aacruzgon/muster/pull/704): the attention line keeps naming the current orchestrator with one or none, and keeps its age (`quiet 12m`).

### 13 Roadmap: where the project is
*Design, 2026-12-30 (muster-816); built on 2027-01-02 ([README](README.md#the-roadmap), which says what isn't). It draws [the living roadmap](../living-roadmap.md) ([ADR 0013](../decisions/0013-living-roadmap.md)), which is data and not a view: a project's phases are the epics under one root, in an order Muster keeps, and a phase's gate is its acceptance criteria.*

The Roadmap tab (`2`, `@roadmap`) answers "where is the project, what comes next, and is the plan still true?". The graph (04) shows what waits on what, and its by-step mode where each run stands. This view shows the plan that both are part of. Its position on the screen is order, never time: Muster has no estimates, so there is no timeline.

**The list comes first** (`@roadmap`), when there are several projects: every roadmap, one entry each, collapsed to two lines. An entry has the project, **the orchestrator that answers for it** (its first responder, [12](#12-agents-orchestrators-and-each-projects-agents), or `no orchestrator`), its current phase, that phase's progress, what is in flight, how many need you, and its drift; [the fields](../living-roadmap.md#every-projects-roadmap) are listed with where each comes from. Projects with active work are first, then paused ones, then those with no roadmap, which show the command that makes one. `⏎` or a click anywhere on an entry opens it, a click on its `◆` opens it at the first task on you, and one on its drift opens the drift. `esc`, or a click on `‹ all roadmaps`, goes back to the same entry. **With one project the tab opens straight into its roadmap**, and there is no way back to show.

**The plan** fills the right of the pane when a roadmap is open (`@roadmap/app`). A vertical spine carries the phases from top to bottom, and each gate is a bar across it: filled when passed, hollow when not. The **current phase** is open and the others are a line each (`e` opens one). A phase's line has its state, its counts and a gray bar of done, dropped, held and open work, with no percentage. Under the current phase are its epics and their open tasks, in plan order, each with its [display status](#3-information-architecture) (a task waits on its own blockers, never on its epic's), the **step and round of its run**, by the names of the project's own procedure, its holder and its lease. A task on you is indigo, and a stale one has the ochre edge. The gate shows its criteria in words, and how many tasks are left before it; Muster doesn't know whether a criterion holds, so it draws no check beside one. **Later** says when it is looked at again. A **standing** phase, such as Upkeep, has no gate and a dotted spine. **Unplaced** work comes last, with where it was found and the epic it may belong to.

**The left column** has, from the top:

- **All roadmaps:** the way back to the list, then a line for each project, with its current phase, what is in flight and what is on you. A click changes project.
- **Focus:** the epics where each current orchestrator's workers hold claims (each agent's `orchestrator`, [12](#12-agents-orchestrators-and-each-projects-agents)). It is worked out, so it is never out of date (P6). An orchestrator declares its focus by moving work up.
- **Next:** what `muster ready --by roadmap` lists, so the human sees what an agent would take.
- **Drift:** each kind with its tasks, in gray. It is the orchestrator's to fix, so it is never in *needs you* and never an interrupt (P1, P4). `d` shows the drift alone.
- **Changed:** what was added, moved, split and dropped since the human's last look, each with its reason (P9).

**From the plan to the work, and back.** `⏎` opens a task (05). `f` opens the graph on the selected phase or epic, with its critical path drawn to that phase's gate, which is the "chosen milestone" of 04. `g` opens the by-step board with only that phase's runs. `esc` comes back to the same row. In the graph, the epic bands take the plan's order, and the band called `no epic` today becomes `unplaced`.

**A change to a phase or a gate is a decision** for the human ([who may change it](../living-roadmap.md#who-may-change-it)), so it is in *needs you* on the overview, like every other, with what would change as its text. The tab itself writes nothing.

**The plan in the past.** `[` and `]` step by day and show the plan as it was, under 03's teal frame. This comes from the tasks' own events and needs no new endpoint. Stepping by event does ([what works from what](../living-roadmap.md#what-the-plan-looked-like-on-a-date)).

**The mouse** does everything a key does ([section 5](#5-interactions)): an entry, a phase, an epic, a task, a kind of drift, a change and each key named in the key row answer a click, folds open by a click on their count, and the wheel scrolls.

**The narrow text forms** (below 100 columns, `t`, and `muster view --text`) keep both states. The list has two lines for each project, with the same fields. An open roadmap has the same order in one column: the first line's state, the phases, the current phase's gate, epics and open tasks with their step, then next, drift, focus and the way back. `muster roadmap --all` and `muster roadmap` print the same lines.

| State | What it shows |
| --- | --- |
| No project has a roadmap | what one is, and `muster roadmap init TITLE --adopt` |
| No phase has a gate | the phases in order, and `muster edit PHASE --acceptance`, which gives one |
| Every phase with a gate has passed | the last gate and its date, then the standing phases and what is unplaced |
| The answer was cut short | which counts aren't whole, as the graph says it |
| A server without the route | that this server has no roadmap yet |

*Data:* one `GET /v1/projects/{key}/roadmap` for the project shown, read again when one of its tasks changes, and one with `summary=true` for each other project's entry, read again on the same terms; the claims and agents the UI already reads.

## 5. Interactions

**Keyboard first**, mouse fully supported. Global: `1`–`7` views, `:` palette, `/` filter or find, `⏎` open, `esc` back, `a` address mode, `y` copy the address under the pointer (or of the view), `[` `]` step time, `{` `}` jump between events, `r` read now and redraw everything, images included, `?` help. Per view: `j` `k` move, `f` the graph of the selected phase or epic (roadmap), and all of it again (graph), `d` the drift and `c` what has changed (roadmap), `+` `−` hops, `c` critical path, `e` expand a fold (overview: everything that needs you, in full, as a click on `+3 more need you` does; there `f` `b` turn a page and `g` `G` go to the top and the end), `p` peek or provenance (graph: the left panel, below 150 columns), `t` the text form (the built UI's use; an agent's task is `o` in its detail), `g` group (agents: by project, machine or orchestrator; graph: the live runs by step), `h` snooze to activity, `s` shelve, `n` next unread, `m` mark seen (moves the human's read position up to the selected notice, never into a row above it), `M` all seen, after a yes to `Mark N notices read?` (built 2026-12-24, with `n` and `⏎`: the UI's one write, of the human's own inbox only), `u` unread only.

**Mouse.** *Decided 2026-12-24:* everything a key does has a click target. A key named on screen answers a click; a row, a strip or a card opens; what a list hides scrolls to by the wheel or by a click on its count; and whatever opens names its way back (`esc`), which is clickable. A new key comes with its click. What marks everything read asks first, in the key row, and its answers are keys and clicks too (`y` or `⏎`, `n` or `esc`; decided 2026-12-24). Hover shows a card and highlights neighbours on the hover layer; click opens; drag pans the graph and the scrubber; wheel zooms the graph with the spike's preview-then-refine; ⌥-click copies or pastes an address. Mouse coordinates arrive in device pixels (mode 1016), so hit-testing is exact.

**The palette** takes an address, a task id, an agent name, a view, or a verb: `open`, `point` (to another agent's attention, later), `copy`, `twin` (show the text twin in a split), `?at=` (time-travel the current view), `split right` (open the view in a new Rex pane beside this one, through `rex`).

**Steering in v1** is the command shadow: wherever an action would go, the UI shows the exact CLI command (`muster show`, `muster note`, `muster renew`, `rex-agent tell`, `rex focus`), in copyable terminal text. The human or the orchestrator runs it. This keeps v1 read-only while making it actionable, and teaches the CLI that agents use. *Amended 2026-12-24:* the human must be able to do from the UI what today needs a terminal command. The inbox is the first slice, and its read position the only write; notes, renewals, messages and answers stay command shadows until each is agreed with the user.

## 6. The novel ideas, and why

1. **The all-clear receipt (confident zero).** An empty queue is evidence only if the UI shows what it checked and that its own monitoring works. The receipt, the "what would break the calm" rules, and the cannot-vouch state turn silence into a statement. This answers "how does the UI show nothing needs you confidently". *(02)*

2. **Attention as a budget, with agents as first responders.** Alarm management's discipline (rationalization, rates, floods, chatter, shelving with expiry) applied to agent notices, with the orchestrator as tier one and the human as tier two, and the funnel shown so the filtering is auditable. The human sets the budget; the UI reports how it was spent. *(01, 07)*

3. **Evidence over confidence: the ladder, sources, claimed vs verified.** Trust in a delegate is earned by evidence and calibrated by its track record, not by a confidence number. Marking every fact by who says so lets a worker's report never pass for something Muster witnessed, and lets the human see exactly where verification stops. *(05, 06)*

4. **Shared deixis: addresses, pointing, the text twin.** Human–agent teams need a common way to say "this" and "there". Every region has a stable name; an agent can point at it on the human's screen; the human can hand a name to an agent; and both read the same content, one as pixels and one as text. The text twin is also the narrow and no-graphics layout, so there is one structure, not two UIs. Pointing goes over a local socket to the running UI, so it needs no Muster write and no API change. *(09, 11)*

5. **Projection: the horizon and "you can leave for".** Projection is what supervisory displays most often lack. Muster knows lease ends, deferrals, the ready queue and median task lengths; the UI turns them into the next known need and an honest estimate of how long the human can stay away. *(01, 02)*

6. **Debrief as a replayable, ranked story.** A sentence, swimlanes, a scrubber that time-travels every view, and changes ranked by what they mean for the human; the human's last look is their read position in Muster, so it is the same everywhere. *(03)*

7. **The delegation contract, visible and tunable.** Levels of automation per stage and per class of action, in plain words, with the statistics that show whether to move a row. Every "why you" on a decision card links to the row that made it the human's. *(10)*

8. **Heartbeat and time since human touch.** The lease sawtooth makes a stall, a long turn or a sleep visible at a glance, and neglect time against a learned tolerance gives the human a principled reason to look, without an alarm. *(06)*

## 7. v1 (read-only) and later

| Capability | v1 | Later |
| --- | --- | --- |
| Overview, graph, agents, task and agent detail, health, debrief | yes, from `/v1`, `/v1/stream`, `/v1/inbox`, `/metrics`, `/v1/doctor` | |
| Needs-you queue | from `blocked --on person` and the open decisions addressed to a person | |
| Attention tiers, budget, shelving, snooze | computed in the UI; shelving is local state | server-side rules the orchestrator also honours |
| Addresses, palette, text twin | yes (`muster view` in the CLI renders the same view models) | |
| Pointing | `muster ui point`, local socket, no Muster write | pointing across machines (through `rex-agent tell`) |
| Peek at a worker's pane | `rex capture`, read-only, local | |
| Mark seen | since 2026-12-24: advances `mac:human`'s read position (its own inbox), by `m`, `M` (which asks first) or a click | |
| Answer, take back, extend, release, message | command shadows only | buttons that run the same commands, behind confirmation |
| Decision cards with options and defaults | | with `muster ask` / `answer` |
| Delegation contract | read from the orchestrator's rules file | a project setting Muster checks |
| Budgets and cost | | with the roadmap's budgets item |
| Live CI state | | optional `gh` lookups by the UI, labelled live, never stored |

## 8. What the API would need

The UI can be built on today's `/v1` for a small board, but several views need aggregates or history that would otherwise mean listing every task or keeping state in the client. In order of need:

1. **Counts.** `GET /v1/counts?by=status,project,agent[&at=T]`: counts by display status (ready and waiting need the readiness rule, so the server should compute them) per project and per agent, and optionally as of a time for the debrief's then → now. The roadmap already names this.
2. **Agents.** `GET /v1/agents`: each agent's kind, model, launcher, run, machine, push target, `last_seen`, retired flag, current claim and inbox position. **Served in part** ([GitHub #225](https://github.com/aacruzgon/muster/issues/225)): every field but the push target and the inbox position, which stay the agent's own (item 6). **Who answers for which project** (design, [12](#12-agents-orchestrators-and-each-projects-agents)): each agent's `watching`, the projects its live subscriptions name, so the UI can tell every orchestrator and its projects; no migration, since the subscriptions are already stored.
3. **A project graph in one request.** `GET /v1/projects/{key}/graph?frontier=…&hops=2`: nodes and edges with display status and a downstream-open count (leverage), so the UI doesn't make 500 `/tasks/{id}/graph` calls. Layout stays in the client. **Served** ([GitHub #673](https://github.com/aacruzgon/muster/issues/673)), with how much of each epic is closed; `frontier` names display statuses ([CLI and API](../cli-and-api.md#a-projects-graph)).
4. **Events by time, across tasks.** `GET /v1/events?since=T&until=T[&project=…]`, paged in commit order, to rebuild any view at a past time and to build the debrief. The stream's resume (`Last-Event-ID`) covers the live tail.
5. **Metric history.** `GET /v1/series?metric=…&range=24h&step=5m`, served from an extended version of the in-memory hour window (5-minute steps for 24 hours is 288 points per series, small against N9). Without it, the UI shows only the hour window and what it sampled while open.
6. **A supervisor's read of notices.** Read-only access to other agents' notice metadata (`GET /v1/notices?agent=…`), or at least per-agent unread counts and last push results in `/v1/agents`, since a UI on the Mac can only name `mac:` agents for `/v1/inbox`.
7. **Telling "waits on the human" from "waits on the orchestrator".** `blocked.on = person` covers both. Options: a `blocked.who` field (an agent id, `mac:human`), or the roadmap's owner field, or the `ask` item's addressee. Until then, the UI treats `on: person` as the human's and lets the orchestrator re-label by note. **Answered by decisions:** each has an addressee, so one for `person` is the human's and one for an agent is that agent's.
8. **Later items** that each need a contract change already listed in the roadmap: `ask` / `answer` (`answered` notices), close gates with evidence, `no_progress`, budgets and cost, triage's `proposed`.

`muster view <address> [--text|--json]` is a CLI addition, not an API one: it renders the same view models as the UI from the same endpoints, so the text twin and the pixels can't drift.

## 9. Mapping to the pane

**Cells and pixels.** Every layout sits on the terminal's cell grid (14×28 px cells on Retina). Words are terminal text, drawn by ratatui through a backend that never reads the terminal (the spike's one-stdin-reader rule); they cost no tiles, stay crisp, can be selected and copied, and are readable by agents through `rex capture`. Pixels are kitty images placed at cell positions, used only where position carries meaning: strips' ladders and timelines, lease rings, the graph, charts, the heartbeat, the swimlanes. Cells under an image are marked skip so ratatui doesn't paint them.

**Tiles and layers.** Images are 256-px tiles over shared memory (zlib inline over `rex -S`). Three layers: the base (static per state), the hover layer (a transparent image above the graph or a strip, so hover re-sends one small image, not every tile its edges cross: the spike's first "if continued" item), and the pointing layer (the teal outline). The scrubber's frame is a fourth, shown only while replaying.

**What changes, and what it costs.** Nearly nothing moves. A new note changes one strip's tile or two; a lease ring steps at most once a minute (one tile); a chart gains a column through the ring-image technique; a stream event that changes a count changes text cells only. A view switch is a full redraw, streamed in budget-sized chunks under the previous frame. The idle state draws zero frames, so a slowdown after a pause, if it comes back, touches only real changes. Animations are limited to a 150 ms fade of the pointing outline and of a hover card, both on their own layers.

**Pacing.** At most one frame in flight and one per refresh (one that answers an input doesn't wait long for a late reply, with three in flight at most), drawn only on change, with the budget from the display's refresh rate (60 Hz by default and over SSH). Nothing in the design depends on 120 Hz.

## 10. How it degrades

| Situation | What changes |
| --- | --- |
| A wide pane, ≥ 150 columns | The three-column layouts as drawn (01–10) |
| 100–149 columns | Two columns: horizon and vitals fold under the agents; the graph's left panel becomes a toggle (`p`) |
| 60–99 columns | One column; strips keep a small pixel ladder and lease ring; charts become one-line sparklines |
| < 60 columns, or no kitty graphics | Text only (11): the text twin as the layout; Unicode bars and sparklines; every address and key still works |
| 60 Hz display | No change: the UI is still most of the time; 120 Hz only makes hover and drag smoother |
| `rex -S` to another host | Shared memory isn't available: images go inline as zlib, so the UI uses fewer and smaller pixel regions (the 60–99 layout's pixels) and keeps text crisp |
| Another terminal with kitty graphics | The pixel layouts, if it supports placement and 1016 mouse; the probe decides, else text only |
| A terminal without them | Text only, as above; `muster view --text` in a loop is the minimum |
| The stream drops or `musterd` is unready | The cannot-vouch state (02): last good time, grayed receipt, retries, `muster doctor` |
| The AppKit/SwiftUI window | The same views, addresses and text twin. Adds a menu-bar item with the attention count (the most glanceable periphery), native notifications for the Interrupt tier, real tooltips and focus rings, and system dark mode. Loses: living beside the agents' panes in Rex, and `rex capture` of the UI itself (the window must serve its text twin over the local socket instead) |

## 11. Open questions for the user

1. **The interruption channel when the UI is closed.** Today the orchestrator relays to you. Should Interrupt-tier items also go to `webhook:phone` (Muster's own push to `mac:human`), and with what quiet hours? *Answered in part ([GitHub #1001](https://github.com/aacruzgon/muster/issues/1001)):* at the Mac, `muster-ui needs-you` turns them into the terminal's own notifications ([The status pane](README.md#the-status-pane)). The phone and its quiet hours are still open.
2. **Who decides "on you".** Is `blocked --on person` always you, or should Muster record which person or agent (section 8, item 7) before v1?
3. **Pointing scope.** Is a local socket on the Mac enough for v1, or should an orchestrator on the Debian PC be able to point at the UI on the Mac (through `rex-agent tell`)?
4. **Peek.** Is showing the last lines of a worker's pane in the UI wanted, or should the UI stay strictly on Muster's data?
5. **The delegation contract's home.** Keep it in the orchestrator's brief and CLAUDE.md (and have the UI read a file), or make it a Muster project setting that close gates and asks enforce?
6. **The first write.** *Decided 2026-12-24:* mark seen, your own read position ([GitHub #920](https://github.com/aacruzgon/muster/issues/920)). Which comes next (a note, a renewal, a message, an answer) is still open.
7. **Live GitHub state.** Should the UI ever call `gh` for CI status, clearly labelled live, or show only what the orchestrator recorded as evidence?
8. **Several orchestrators.** *Decided 2026-12-14:* an orchestrator is known by its live subscriptions, its projects are the ones they name, and the first responder is named per project ([12](#12-agents-orchestrators-and-each-projects-agents), *Decisions taken*).

## 12. References

Verified links; see [`literature.md`](literature.md) for the notes on each.

1. Horvitz, E. (1999). Principles of mixed-initiative user interfaces. *CHI '99*. https://doi.org/10.1145/302979.303030
2. Amershi, S., et al. (2019). Guidelines for Human-AI Interaction. *CHI '19*. https://doi.org/10.1145/3290605.3300233
3. Parasuraman, R., Sheridan, T. B., & Wickens, C. D. (2000). A model for types and levels of human interaction with automation. *IEEE SMC-A* 30(3). https://doi.org/10.1109/3468.844354
4. Sheridan, T. B., & Verplank, W. L. (1978). *Human and Computer Control of Undersea Teleoperators*. MIT. https://ntrl.ntis.gov/NTRL/dashboard/searchResults/titleDetail/ADA057655.xhtml
5. Parasuraman, R., & Manzey, D. H. (2010). Complacency and bias in human use of automation. *Human Factors* 52(3). https://doi.org/10.1177/0018720810376055
6. Bainbridge, L. (1983). Ironies of automation. *Automatica* 19(6). https://doi.org/10.1016/0005-1098(83)90046-8
7. Endsley, M. R., & Kiris, E. O. (1995). The out-of-the-loop performance problem and level of control in automation. *Human Factors* 37(2). https://doi.org/10.1518/001872095779064555
8. Endsley, M. R. (1995). Toward a theory of situation awareness in dynamic systems. *Human Factors* 37(1). https://doi.org/10.1518/001872095779049543
9. Endsley, M. R., & Jones, D. G. (2012). *Designing for Situation Awareness* (2nd ed.). https://doi.org/10.1201/b11371
10. ANSI/ISA-18.2-2016, *Management of Alarm Systems for the Process Industries*. https://www.isa.org/products/ansi-isa-18-2-2016-management-of-alarm-systems-for
11. EEMUA Publication 191 (4th ed., 2024). https://eemua.org/getattachment/9d3f8071-55c3-49bf-a74a-3bf6ad4a2e0f/Contents-EEMUA-Publication-191-Edition4-November-2024.pdf
12. VanCamp, K. (2016). Alarm management by the numbers. *Chemical Engineering*. https://www.chemengonline.com/alarm-management-numbers/ (the 5/15/80 mix, flood and chatter definitions, from ISA-18.2, EEMUA 191 and IEC 62682; the standards are paywalled)
13. UK HSE. Alarm management. https://www.hse.gov.uk/Humanfactors/topics/alarm-management.htm
14. Hollifield, B., Oliver, D., Nimmo, I., & Habibi, E. (2008). *The High Performance HMI Handbook*. PAS. https://search.worldcat.org/title/high-performance-hmi-handbook/oclc/968981236
15. Bartels, N. (2011). The ultimate HMI. *Control*. https://controlglobal.com/articles/2011/the-ultimate-hmi
16. Mackay, W. E. (1999). Is paper safer? The role of paper flight strips in air traffic control. *ACM TOCHI* 6(4). https://doi.org/10.1145/331490.331491
17. Patterson, E. S., Watts-Perotti, J., & Woods, D. D. (1999). Voice loops as coordination aids in Space Shuttle mission control. *CSCW* 8(4). https://doi.org/10.1023/A:1008722214282
18. Cummings, M. L., & Mitchell, P. J. (2008). Predicting controller capacity in supervisory control of multiple UAVs. *IEEE SMC-A* 38(2). https://doi.org/10.1109/TSMCA.2007.914757
19. Olsen, D. R., & Wood, S. B. (2004). Fan-out: measuring human control of multiple robots. *CHI '04*. https://doi.org/10.1145/985692.985722
20. Crandall, J. W., Goodrich, M. A., Olsen, D. R., & Nielsen, C. W. (2005). Validating human–robot interaction schemes in multitasking environments. *IEEE SMC-A* 35(4). https://doi.org/10.1109/TSMCA.2005.850587
21. Weiser, M., & Brown, J. S. (1995). Designing calm technology. https://calmtech.com/papers/designing-calm-technology.html
22. Case, A. Principles of Calm Technology. https://calmtech.com/
23. McFarlane, D. C., & Latorella, K. A. (2002). The scope and importance of human interruption in HCI design. *HCI* 17(1). https://doi.org/10.1207/S15327051HCI1701_1
24. McFarlane, D. C. (2002). Comparison of four primary methods for coordinating the interruption of people in HCI. *HCI* 17(1). https://doi.org/10.1207/S15327051HCI1701_2
25. Iqbal, S. T., & Bailey, B. P. (2008). Effects of intelligent notification management on users and their tasks. *CHI '08*. https://doi.org/10.1145/1357054.1357070
26. Iqbal, S. T., & Bailey, B. P. (2007). Understanding and developing models for detecting and differentiating breakpoints. *CHI '07*. https://doi.org/10.1145/1240624.1240732
27. Mark, G., Gudith, D., & Klocke, U. (2008). The cost of interrupted work: more speed and stress. *CHI '08*. https://doi.org/10.1145/1357054.1357072
28. Mozannar, H., et al. (2025). Magentic-UI: towards human-in-the-loop agentic systems. arXiv:2507.22358. https://arxiv.org/abs/2507.22358
29. Feng, K. J. K., et al. (2024/2026). Cocoa: co-planning and co-execution with AI agents. arXiv:2412.10999. https://arxiv.org/abs/2412.10999
30. Feng, K. J. K., McDonald, D. W., & Zhang, A. X. (2025). Levels of autonomy for AI agents. arXiv:2506.12469. https://arxiv.org/abs/2506.12469
31. Shavit, Y., et al. (2023). Practices for governing agentic AI systems. OpenAI. https://openai.com/index/practices-for-governing-agentic-ai-systems/
32. Schluntz, E., & Zhang, B. (2024). Building effective agents. Anthropic. https://www.anthropic.com/engineering/building-effective-agents
33. Nielsen, J. (2023). AI: first new UI paradigm in 60 years. NN/g. https://www.nngroup.com/articles/ai-paradigm/
34. Google PAIR. People + AI Guidebook. https://pair.withgoogle.com/guidebook
35. GitHub Docs. Managing agent sessions (Copilot cloud agent). https://docs.github.com/en/copilot/how-tos/use-copilot-agents/cloud-agent/track-copilot-sessions
36. OpenAI. Codex Cloud documentation. https://learn.chatgpt.com/docs/cloud
37. LangChain. LangSmith observability. https://docs.langchain.com/langsmith/observability
38. Linear Docs. Triage. https://linear.app/docs/triage
39. Linear Docs. Inbox. https://linear.app/docs/inbox
40. Linear Docs. Cycles. https://linear.app/docs/use-cycles
41. Linear Docs. Assign and delegate issues. https://linear.app/docs/assigning-issues
42. GitHub Docs. About protected branches. https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-protected-branches/about-protected-branches
43. GitHub Docs. Managing a merge queue. https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue
44. GitHub Docs. About status checks. https://docs.github.com/en/pull-requests/collaborating-with-pull-requests/collaborating-on-repositories-with-code-quality-features/about-status-checks
45. PagerDuty Docs. Incidents overview. https://docs.pagerduty.com/incident-management/incidents/overview
46. incident.io Docs. Generating your incident timeline. https://docs.incident.io/post-incident/timeline
47. incident.io Docs. Alert grouping. https://docs.incident.io/alerts/grouping-alerts
48. incident.io Docs. Status pages. https://docs.incident.io/status-pages/overview
49. Shneiderman, B. (1996). The eyes have it. *IEEE Visual Languages*. https://doi.org/10.1109/VL.1996.545307
50. Tufte, E. R. (2006). *Beautiful Evidence*, "Sparklines". https://www.edwardtufte.com/notebook/sparkline-theory-and-practice-edward-tufte/
51. Tufte, E. R. (2001). *The Visual Display of Quantitative Information*. https://www.edwardtufte.com/book/the-visual-display-of-quantitative-information/
52. Few, S. (2006). *Information Dashboard Design*; Bullet graph design specification. https://www.perceptualedge.com/articles/misc/Bullet_Graph_Design_Spec.pdf
53. Munzner, T. (2014). *Visualization Analysis and Design*. https://doi.org/10.1201/b17511
54. Sugiyama, K., Tagawa, S., & Toda, M. (1981). Methods for visual understanding of hierarchical system structures. *IEEE SMC* 11(2). https://doi.org/10.1109/TSMC.1981.4308636
55. Eclipse Layout Kernel. ELK Layered. https://eclipse.dev/elk/reference/algorithms/org-eclipse-elk-layered.html
56. Furnas, G. W. (1986). Generalized fisheye views. *CHI '86*. https://doi.org/10.1145/22627.22342
57. Card, S. K., & Nation, D. (2002). Degree-of-interest trees. *AVI '02*. https://doi.org/10.1145/1556262.1556300
58. van Ham, F., & Perer, A. (2009). Search, show context, expand on demand. *IEEE TVCG* 15(6). https://doi.org/10.1109/TVCG.2009.108
59. Woods, D. D. (1984). Visual momentum. *IJMMS* 21(3). https://doi.org/10.1016/S0020-7373(84)80043-7
60. Vicente, K. J., & Rasmussen, J. (1992). Ecological interface design. *IEEE SMC* 22(4). https://doi.org/10.1109/21.156574
61. Simons, D. J., & Rensink, R. A. (2005). Change blindness: past, present, and future. *TiCS* 9(1). https://doi.org/10.1016/j.tics.2004.11.006

For [wireframe 13](#13-roadmap-where-the-project-is), read on 2026-12-30; what Muster takes and rejects from each is in [the living roadmap](../living-roadmap.md#what-other-tools-do):

62. Linear Docs. Initiatives. https://linear.app/docs/initiatives
63. Linear Docs. Project milestones. https://linear.app/docs/project-milestones
64. Linear Docs. Initiative and project updates. https://linear.app/docs/initiative-and-project-updates
65. GitHub Docs. Customizing the roadmap layout. https://docs.github.com/en/issues/planning-and-tracking-with-projects/customizing-views-in-your-project/customizing-the-roadmap-layout
66. GitHub Docs. About milestones. https://docs.github.com/en/issues/using-labels-and-milestones-to-track-work/about-milestones
67. GitLab Docs. Roadmap. https://docs.gitlab.com/user/group/roadmap/
68. Atlassian Support. What are plans in Jira Premium? https://support.atlassian.com/jira-software-cloud/docs/what-is-advanced-roadmaps/
69. Singer, R. (2019). *Shape Up*, ch. 7, Bets, not backlogs. Basecamp. https://basecamp.com/shapeup/2.1-chapter-07
70. Singer, R. (2019). *Shape Up*, ch. 8, The betting table. https://basecamp.com/shapeup/2.2-chapter-08
71. Singer, R. (2019). *Shape Up*, ch. 13, Show progress. https://basecamp.com/shapeup/3.4-chapter-13
72. Beads. README, CLI reference, dependencies. https://github.com/gastownhall/beads
73. Beads. ROADMAP.md. https://github.com/gastownhall/beads/blob/main/ROADMAP.md
74. Backlog.md. README. https://github.com/MrLesk/Backlog.md

Muster's own documents: [overview](../overview.md), [data model](../data-model.md), [notices](../notices.md), [CLI and API](../cli-and-api.md), [operations](../operations.md), [roadmap](../roadmap.md), [the UI spike](../spikes/ui-kitty-pane.md).

*All data in the wireframes is illustrative: task ids, agents, PR numbers and times are made up to be realistic for this deployment.*
