# Muster UI: literature brief

Scope: one human supervising 3–20 AI coding agents that claim tasks under leases, open PRs, audit each other, and sometimes block on a human decision. Each entry below lists only findings that should change a design choice. Bracketed numbers point to the reference list at the end.

Verification: DOIs were checked against Crossref metadata and web URLs were fetched in December 2026. Some pages, including the ACM DL, block scripted fetches but open in a browser.

---

## 1. Mixed-initiative interfaces (Horvitz 1999) [1]

- **Act, ask or do nothing by expected utility.** Act if P(goal | evidence) > p\*(D,A), ask if it lies between p\*(¬A,D) and p\*(D,A), otherwise do nothing. A higher cost for an unwanted action raises the thresholds. *Muster:* give every agent request a confidence and a cost of being wrong. High-confidence, low-cost items resolve themselves and appear in the replay. Only the middle band reaches the inbox.
- **Attention sets the timing:** weigh "deferring action to a time when action will be less distracting." In LookOut, the delay users preferred before an offer of help grew with message length along a sigmoid. *Muster:* hold non-urgent notices until a natural pause.
- **Cheap invocation and termination (principles 6–7). Shrink the scope of service under uncertainty (8),** "doing less" but correctly. *Muster:* one-key dismiss, snooze and take-over. Agents may propose a scoped partial action rather than all-or-nothing.
- **Working memory of recent interactions (11).** *Muster:* the replay and recent-decision history are core features.

## 2. Guidelines for Human-AI Interaction (Amershi et al. 2019) [2]

These 18 guidelines were validated with 49 practitioners against 20 AI products. The ones that matter most here:

- **G1/G2: make clear what the system can do, and how well.** Show each agent's capability and track record on the agent card, for example its audit pass rate and how often its lease expired. Do not show a bare status.
- **G3/G4: time services by context, and show information relevant to the current task.** When the human opens a task, the side panel shows that task's agent, its PR checks and its blockers, not a global feed.
- **G7–G9: make invocation, dismissal and correction efficient. G10: scope services when in doubt.** Make reassign, revoke lease, reject audit and edit plan one-step actions on every task row.
- **G11 explain why, G12 remember recent interactions, G17 global controls, G18 notify about changes.** Give every automated transition a "why" link to its trace or audit. Provide pause-all and per-agent autonomy. Announce changes to agent policy or models in the replay.

## 3. Levels of automation, complacency and the ironies of automation [3–7]

- **Set autonomy separately for each of the four stages** [3]: information acquisition, information analysis, decision selection and action implementation. Each sits on Sheridan & Verplank's 10-level scale [4]. Parasuraman et al. recommend high automation for acquisition and analysis when they are reliable, and lower automation for decision and action when outcomes are risky. *Muster:* show autonomy settings as a per-stage matrix, per agent or per task class. Example: an agent may auto-merge docs changes but must "propose and wait" for schema migrations.
- **Complacency appears under multitask load, affects experts as well as novices, and practice does not remove it.** Automation bias produces both omission errors and commission errors [5]. *Muster:* when audits pass, do not display them as "green = safe." Sample some approvals for a forced human look, and make missed audits (omissions) as visible as failed ones.
- **Out-of-the-loop.** Passive monitoring lowers SA and slows takeover after a failure, and more operator control reduces the loss [7]. Bainbridge [6]: automation leaves humans the hardest tasks, and humans monitor rare events poorly. *Muster:* when the human steps in, show a handover view with the plan, progress against it, and what the agent tried. Keep the human engaged through small decisions rather than watching.

## 4. Situation awareness (Endsley) [8, 9]

- **SA has three levels:** perceiving the elements, understanding what they mean, and projecting their future state [8]. *Muster:* the home screen should answer three questions in that order. What is happening? Is it OK relative to the goal? What will happen next? For the last, show lease expiry countdowns, the projected critical path through the DAG and the estimated time to unblock.
- **Design principles** [9]: organize around goals, not data sources. Present comprehension directly, not raw data. Support projection and global SA, make critical cues salient, and filter with care. Avoid the "SA demons": data overload, misplaced salience, attentional tunneling, the requisite-memory trap and out-of-the-loop syndrome. *Muster:* keep an overview strip of agent and task health that never scrolls away. Group by goal or milestone, not by agent. Never make the human carry state across screens in memory.

## 5. Alarm management and high-performance HMI [10–15]

- **Rate budgets.** ISA-18.2 treats ~6 alarms/hour (~1 per 10 min, ~150/day) as "very likely acceptable" and ~12/hour (~2 per 10 min, ~300/day) as "maximum manageable" [10, 12]. A flood starts when more than 10 alarms arrive in 10 minutes and ends when fewer than 5 arrive in 10 minutes (EEMUA 191 definition). Target less than 1% of time in flood [11, 12]. *Muster:* budget notices that reach the human to about 1 per 10 minutes in steady state. Detect floods and collapse them into one grouped notice, such as "CI broken: 7 agents blocked."
- **Priority distribution about 80% low, 15% medium, 5% high**, with chattering defined as at least 3 activations in a minute and stale as active for more than 24 hours [12]. *Muster:* show the actual priority distribution and the top-10 noisy sources on the metrics page, so the human can tune notice rules. Rate-limit chattering notices and age out stale ones.
- **Every alarm needs a defined operator response** [13]. A notice with no action belongs in the log or replay, not the inbox. Rationalize each notice type by documenting its cause, consequence, response and allowed time. Support **shelving** (suppression that expires and records who shelved it) and **suppression by design**, so downstream blocked-task notices are hidden while the upstream cause is already alarming.
- **High Performance HMI** [14, 15]: use a gray, low-contrast base. Reserve color for abnormal states, and never use alarm colors for anything else. Code alarms redundantly by color, shape and text. Show analog indicators and trends with normal and abnormal ranges ("where am I compared with where I should be?"). Build a display hierarchy: Level 1 is an overview of the whole span of control, Level 2 the unit or area, Level 3 detail, and Level 4 diagnostics. *Muster:* mostly gray UI, with color only on tasks and agents that need attention. Agent rows show sparklines against expected bands, such as tokens per hour or minutes since the last commit.

## 6. Mission control, ATC and multi-vehicle supervision [16–20]

- **Flight strips** [16]: controllers kept paper strips because strips allow annotation and free rearrangement, and show peripherally what colleagues are doing. Mackay advises augmenting strips, not replacing them. *Muster:* show tasks as compact strips the human can annotate, pin, reorder and group, with position carrying whatever meaning the human gives it.
- **Voice loops** [17]: shuttle flight controllers monitor many loops in the periphery and listen in on others' loops to anticipate problems. *Muster:* show inter-agent traffic, such as audit comments and handoffs, as a low-salience peripheral stream that the human can promote to focus.
- **Capacity is bounded by wait times, chiefly loss-of-SA wait time.** Including wait times cut predicted UAV capacity by up to 67%. Even under management-by-exception, SA wait time cut capacity by 36% [18]. *Muster:* measure how long blocked tasks wait for the human and show it as a key metric. Shorten reorientation time with a "context card" on every blocked item.
- **Fan-out = (neglect time + interaction time) / interaction time** [19]. Performance decays with neglect, and neglect tolerance predicts how many robots one person can manage [20]. *Muster:* estimate each agent's neglect tolerance (how long it runs well without the human) and show "time since human touch" against it. This also gives a principled upper bound for the 3–20 agent range.

## 7. Calm technology [21, 22]

- **Move information easily between periphery and center** [21]. Calm designs inform without demanding focus, as the "Dangling String" network monitor did. *Muster:* the default state is peripheral: ambient progress, a quiet replay, and status in the tab or title bar. Only notices that pass triage move to the center.
- **Case's principles** [22]: require the smallest possible amount of attention, "communicate, but don't need to speak," and "work even when it fails." *Muster:* if the UI is closed, agents keep running and the queue of decisions waits. On return, "since you left" is the catch-up, not a backlog of pings.

## 8. Interruptions [23–27]

- **There are four ways to coordinate an interruption:** immediate, negotiated, mediated and scheduled [23]. In a 36-participant study, negotiated interruption (the user chooses when) was best overall. Immediate interruption won only when small differences in timeliness were critical [24]. *Muster:* by default, notices are negotiated: a badge and inbox the human pulls from. Push-style interruption only for high priority with a deadline, such as a lease that will expire on a merge-blocking item.
- **Deliver at breakpoints.** Scheduling notifications at breakpoints reduced frustration and reaction time compared with immediate delivery. Relevance determines which breakpoint granularity fits best [25, 26]. *Muster:* batch notices that are not urgent to coarse breakpoints, such as after a PR review is submitted or a view is closed.
- **Interrupted people work faster but report more stress, frustration, time pressure and effort, with no loss in quality** [27]. *Muster:* do not judge notice design by throughput alone. Count interruptions per hour as a cost metric.

## 9. Supervising AI agents (2023–2026) [28–37]

- **Magentic-UI** [28]: co-planning (edit the plan before it runs), co-tasking (interrupt or steer mid-run), action guards (approval before irreversible actions), multi-tasking and long-term memory. *Muster:* make each task's plan editable. Put irreversible actions (merge, deploy, branch deletion) behind a guard that lands in the inbox.
- **Cocoa** [29] lets users assign each plan step to themselves or the agent and interleaves planning with execution. It improved steerability without hurting ease of use (CHI 2026). *Muster:* let individual sub-steps of a task be marked "human" so the agent blocks precisely there, not on the whole task.
- **Autonomy as a design choice** [30] has five levels defined by the user's role: operator, collaborator, consultant, approver and observer. *Muster:* show each agent's level explicitly, and let the human change it per agent or per task class.
- **Governance practices** [31]: constrain the action space and require approval, make agent activity legible, monitor automatically, keep actions attributable, and keep agents interruptible. Anthropic [32]: show planning steps explicitly, pause at checkpoints or blockers, and set stopping conditions. *Muster:* every task needs an attributable actor trail (who claimed, wrote, audited and merged), a visible plan, a max-iteration or budget guard, and a kill switch.
- **Industry patterns.** Copilot cloud agent [35]: one sessions list, logs showing reasoning, tools and tests, each commit linked to its log, steer by follow-up, **Stop session** keeps pushed commits. Codex Cloud [36]: one workspace per task, review the changes, then commit or open a PR. LangSmith [37]: traces, dashboards, alerts, annotation queues. Nielsen [33] calls this "intent-based outcome specification" and warns of an articulation barrier and lost control, so he recommends keeping GUI controls. PAIR [34] covers confidence displays and feedback and control. *Muster:* keep the PR as the unit of review, link task to log to commit, and put steer and stop on every running task.

## 10. Product patterns: Linear, GitHub, incident tools [38–48]

- **Linear** [38–41]: triage is Accept (1), Decline (2), Duplicate (3), Snooze (H), and a snoozed item returns at a set time or on new activity, whichever comes first. The inbox has a Priority tab and J/K and U keys. Under delegation, the human stays the assignee while an agent works "on their behalf." Cycles roll unfinished work over and graph scope, started and completed. *Muster:* copy the triage verbs and single-key shortcuts for the notice inbox, use "snooze until new activity," keep human ownership separate from agent delegation, and provide a Cmd-K command menu.
- **GitHub** [42–44]: required status checks, required reviews, dismissal of stale approvals on new commits, and "require approval of the most recent reviewable push" by someone other than the pusher. The merge queue tests each PR on a temporary branch with the PRs ahead of it, and removes a failing PR with a stated reason. *Muster:* show audit state as required checks. Invalidate an audit when the agent pushes again. Forbid self-audit. Show the merge queue as an ordered lane with the reason for each removal.
- **PagerDuty** [45]: an incident goes Triggered, then Acknowledged, then Resolved. Acknowledging "claims ownership" and halts escalation only until a timeout, after which the incident re-triggers. A timeline records every change and notification. **incident.io** [46–48]: an automatic timeline, explicit roles such as Lead, alert grouping by time window or attributes, and status pages. *Muster:* make acknowledgement expire, as leases do. Keep a per-task timeline that also feeds the replay, group related notices, and add an internal status summary.

## 11. Dense displays and large DAGs [49–58]

- **Shneiderman's seven tasks** [49]: overview first, zoom and filter, then details on demand, plus relate, **history** and extract. "History" (undo and replay of actions) directly supports "since you left."
- **Tufte** [50, 51]: sparklines are "data-intense, design-simple, word-sized graphics," and small multiples and a high data-ink ratio help as well. **Few** [52]: a dashboard fits on one screen, and bullet graphs (a measure against a target with qualitative ranges) replace gauges. **Munzner** [53]: put the key attribute on position, the most effective channel, and use hue only for categories. *Muster:* use a small-multiples grid of agents with sparklines, bullet graphs for metrics, and no gauges or pies.
- **Layered DAG layout** [54, 55]: Sugiyama's method removes cycles, assigns layers, reduces edge crossings and assigns coordinates. ELK Layered implements it with ports and hierarchy. *Muster:* use ELK Layered for the dependency graph, with layers following dependency order.
- **Focus + context for about 500 nodes** [56–58]: Furnas's degree of interest is DOI = a-priori importance − distance from focus. DOI trees fit the most interesting nodes into a fixed space. Van Ham & Perer's "search, show context, expand on demand" adapts DOI to graphs. *Muster:* do not draw all 500 nodes. Show the focus task, its critical path and blocked or abnormal nodes. Collapse completed and distant subgraphs into counts.

## 12. Showing what changed [59–61]

- **Change blindness** [61]: changes that happen during a disruption, such as a reload, a view switch or time away, often go unnoticed unless attention is drawn to them. *Muster:* mark explicitly what changed since the human's last view, with a "new" or "changed" marker and a decaying highlight. Do not rely on the human to diff.
- **Visual momentum** [59]: support moving between displays with a "long shot" overview, perceptual landmarks, overlap between displays and spatial continuity. *Muster:* keep the overview strip and the selected task anchored across views. Animate graph re-layouts.
- **Ecological interface design** [60]: make the work domain's constraints and goal–means structure visible, so problems are perceived rather than inferred. *Muster:* show dependency, lease and budget constraints as visible boundaries, for example a lease bar shrinking toward expiry or a budget band.

---

## References

1. Horvitz, E. (1999). Principles of mixed-initiative user interfaces. *CHI '99*, 159–166. https://doi.org/10.1145/302979.303030 (PDF: https://www.microsoft.com/en-us/research/wp-content/uploads/2016/11/chi99horvitz-1.pdf)
2. Amershi, S., Weld, D., Vorvoreanu, M., Fourney, A., Nushi, B., et al. (2019). Guidelines for Human-AI Interaction. *CHI '19*, 1–13. https://doi.org/10.1145/3290605.3300233 (summary: https://www.microsoft.com/en-us/haxtoolkit/ai-guidelines/)
3. Parasuraman, R., Sheridan, T. B., & Wickens, C. D. (2000). A model for types and levels of human interaction with automation. *IEEE Trans. SMC-A*, 30(3), 286–297. https://doi.org/10.1109/3468.844354
4. Sheridan, T. B., & Verplank, W. L. (1978). *Human and Computer Control of Undersea Teleoperators*. MIT Man-Machine Systems Lab, ADA057655. https://ntrl.ntis.gov/NTRL/dashboard/searchResults/titleDetail/ADA057655.xhtml
5. Parasuraman, R., & Manzey, D. H. (2010). Complacency and bias in human use of automation: An attentional integration. *Human Factors*, 52(3), 381–410. https://doi.org/10.1177/0018720810376055
6. Bainbridge, L. (1983). Ironies of automation. *Automatica*, 19(6), 775–779. https://doi.org/10.1016/0005-1098(83)90046-8
7. Endsley, M. R., & Kiris, E. O. (1995). The out-of-the-loop performance problem and level of control in automation. *Human Factors*, 37(2), 381–394. https://doi.org/10.1518/001872095779064555
8. Endsley, M. R. (1995). Toward a theory of situation awareness in dynamic systems. *Human Factors*, 37(1), 32–64. https://doi.org/10.1518/001872095779049543
9. Endsley, M. R., & Jones, D. G. (2012). *Designing for Situation Awareness* (2nd ed.). CRC Press. https://doi.org/10.1201/b11371
10. ISA (2016). ANSI/ISA-18.2-2016, *Management of Alarm Systems for the Process Industries*. https://www.isa.org/products/ansi-isa-18-2-2016-management-of-alarm-systems-for
11. EEMUA (2024). Publication 191, *Alarm Systems: A Guide to Design, Management and Procurement* (4th ed.; contents). https://eemua.org/getattachment/9d3f8071-55c3-49bf-a74a-3bf6ad4a2e0f/Contents-EEMUA-Publication-191-Edition4-November-2024.pdf
12. VanCamp, K. (2016, Mar 1). Alarm management by the numbers. *Chemical Engineering* (metrics from ISA-18.2, EEMUA 191 and IEC 62682). https://www.chemengonline.com/alarm-management-numbers/
13. UK HSE. Alarm management (human factors topic). https://www.hse.gov.uk/Humanfactors/topics/alarm-management.htm
14. Hollifield, B., Oliver, D., Nimmo, I., & Habibi, E. (2008). *The High Performance HMI Handbook*. PAS. https://search.worldcat.org/title/high-performance-hmi-handbook/oclc/968981236
15. Bartels, N. (2011, Aug 15). The ultimate HMI (with Hollifield). *Control*. https://controlglobal.com/articles/2011/the-ultimate-hmi
16. Mackay, W. E. (1999). Is paper safer? The role of paper flight strips in air traffic control. *ACM TOCHI*, 6(4), 311–340. https://doi.org/10.1145/331490.331491
17. Patterson, E. S., Watts-Perotti, J., & Woods, D. D. (1999). Voice loops as coordination aids in Space Shuttle mission control. *CSCW Journal*, 8(4), 353–371. https://doi.org/10.1023/A:1008722214282
18. Cummings, M. L., & Mitchell, P. J. (2008). Predicting controller capacity in supervisory control of multiple UAVs. *IEEE Trans. SMC-A*, 38(2), 451–460. https://doi.org/10.1109/TSMCA.2007.914757
19. Olsen, D. R., & Wood, S. B. (2004). Fan-out: Measuring human control of multiple robots. *CHI '04*, 231–238. https://doi.org/10.1145/985692.985722
20. Crandall, J. W., Goodrich, M. A., Olsen, D. R., & Nielsen, C. W. (2005). Validating human–robot interaction schemes in multitasking environments. *IEEE Trans. SMC-A*, 35(4), 438–449. https://doi.org/10.1109/TSMCA.2005.850587
21. Weiser, M., & Brown, J. S. (1995). Designing calm technology. Xerox PARC (publ. *PowerGrid Journal*, 1996). https://calmtech.com/papers/designing-calm-technology.html
22. Case, A. Principles of Calm Technology. https://calmtech.com/
23. McFarlane, D. C., & Latorella, K. A. (2002). The scope and importance of human interruption in HCI design. *Human–Computer Interaction*, 17(1), 1–61. https://doi.org/10.1207/S15327051HCI1701_1
24. McFarlane, D. C. (2002). Comparison of four primary methods for coordinating the interruption of people in HCI. *Human–Computer Interaction*, 17(1), 63–139. https://doi.org/10.1207/S15327051HCI1701_2
25. Iqbal, S. T., & Bailey, B. P. (2008). Effects of intelligent notification management on users and their tasks. *CHI '08*, 93–102. https://doi.org/10.1145/1357054.1357070
26. Iqbal, S. T., & Bailey, B. P. (2007). Understanding and developing models for detecting and differentiating breakpoints during interactive tasks. *CHI '07*, 697–706. https://doi.org/10.1145/1240624.1240732
27. Mark, G., Gudith, D., & Klocke, U. (2008). The cost of interrupted work: More speed and stress. *CHI '08*, 107–110. https://doi.org/10.1145/1357054.1357072
28. Mozannar, H., Bansal, G., Tan, C., Fourney, A., Dibia, V., … Amershi, S. (2025). Magentic-UI: Towards human-in-the-loop agentic systems. arXiv:2507.22358. https://arxiv.org/abs/2507.22358
29. Feng, K. J. K., Pu, K., Latzke, M., August, T., Siangliulue, P., Bragg, J., Weld, D. S., Zhang, A. X., & Chang, J. C. (2024/2026). Cocoa: Co-planning and co-execution with AI agents. arXiv:2412.10999 (CHI 2026). https://arxiv.org/abs/2412.10999
30. Feng, K. J. K., McDonald, D. W., & Zhang, A. X. (2025). Levels of autonomy for AI agents. arXiv:2506.12469. https://arxiv.org/abs/2506.12469
31. Shavit, Y., Agarwal, S., Brundage, M., et al. (2023). Practices for governing agentic AI systems. OpenAI. https://openai.com/index/practices-for-governing-agentic-ai-systems/
32. Schluntz, E., & Zhang, B. (2024, Dec 19). Building effective agents. Anthropic. https://www.anthropic.com/engineering/building-effective-agents
33. Nielsen, J. (2023, Jun 18). AI: First new UI paradigm in 60 years. Nielsen Norman Group. https://www.nngroup.com/articles/ai-paradigm/
34. Google PAIR. People + AI Guidebook (see "Explainability + Trust", "Feedback + Control"). https://pair.withgoogle.com/guidebook ; https://pair.withgoogle.com/chapter/explainability-trust/
35. GitHub Docs. Managing agent sessions (Copilot cloud agent). https://docs.github.com/en/copilot/how-tos/use-copilot-agents/cloud-agent/track-copilot-sessions
36. OpenAI. Codex Cloud documentation. https://learn.chatgpt.com/docs/cloud
37. LangChain. LangSmith Observability. https://docs.langchain.com/langsmith/observability
38. Linear Docs. Triage. https://linear.app/docs/triage
39. Linear Docs. Inbox. https://linear.app/docs/inbox
40. Linear Docs. Cycles. https://linear.app/docs/use-cycles
41. Linear Docs. Assign and delegate issues. https://linear.app/docs/assigning-issues
42. GitHub Docs. About protected branches. https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-protected-branches/about-protected-branches
43. GitHub Docs. Managing a merge queue. https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue
44. GitHub Docs. Status checks. https://docs.github.com/en/pull-requests/collaborating-with-pull-requests/collaborating-on-repositories-with-code-quality-features/about-status-checks
45. PagerDuty Docs. Incidents overview. https://docs.pagerduty.com/incident-management/incidents/overview
46. incident.io Docs. Generating your incident timeline. https://docs.incident.io/post-incident/timeline
47. incident.io Docs. Alert grouping. https://docs.incident.io/alerts/grouping-alerts
48. incident.io Docs. Introduction to status pages. https://docs.incident.io/status-pages/overview
49. Shneiderman, B. (1996). The eyes have it: A task by data type taxonomy for information visualizations. *Proc. IEEE Symp. Visual Languages*, 336–343. https://doi.org/10.1109/VL.1996.545307
50. Tufte, E. R. (2006). *Beautiful Evidence* (ch. "Sparklines"). Graphics Press. https://www.edwardtufte.com/notebook/sparkline-theory-and-practice-edward-tufte/
51. Tufte, E. R. (1983/2001). *The Visual Display of Quantitative Information*. Graphics Press. https://www.edwardtufte.com/book/the-visual-display-of-quantitative-information/
52. Few, S. (2006). *Information Dashboard Design*. O'Reilly. Bullet graph spec: https://www.perceptualedge.com/articles/misc/Bullet_Graph_Design_Spec.pdf
53. Munzner, T. (2014). *Visualization Analysis and Design*. CRC Press. https://doi.org/10.1201/b17511
54. Sugiyama, K., Tagawa, S., & Toda, M. (1981). Methods for visual understanding of hierarchical system structures. *IEEE Trans. SMC*, 11(2), 109–125. https://doi.org/10.1109/TSMC.1981.4308636
55. Eclipse Layout Kernel. ELK Layered. https://eclipse.dev/elk/reference/algorithms/org-eclipse-elk-layered.html
56. Furnas, G. W. (1986). Generalized fisheye views. *CHI '86*, 16–23. https://doi.org/10.1145/22627.22342
57. Card, S. K., & Nation, D. (2002). Degree-of-interest trees: A component of an attention-reactive user interface. *AVI '02*, 231–245. https://doi.org/10.1145/1556262.1556300
58. van Ham, F., & Perer, A. (2009). "Search, show context, expand on demand": Supporting large graph exploration with degree-of-interest. *IEEE TVCG*, 15(6), 953–960. https://doi.org/10.1109/TVCG.2009.108
59. Woods, D. D. (1984). Visual momentum: A concept to improve the cognitive coupling of person and computer. *Int. J. Man-Machine Studies*, 21(3), 229–244. https://doi.org/10.1016/S0020-7373(84)80043-7
60. Vicente, K. J., & Rasmussen, J. (1992). Ecological interface design: Theoretical foundations. *IEEE Trans. SMC*, 22(4), 589–606. https://doi.org/10.1109/21.156574
61. Simons, D. J., & Rensink, R. A. (2005). Change blindness: Past, present, and future. *Trends in Cognitive Sciences*, 9(1), 16–20. https://doi.org/10.1016/j.tics.2004.11.006

**Caveats.** Exact ISA-18.2 table values (priority split, flood and chattering definitions) are taken from secondary sources [12], because the standard itself is paywalled. The Level 1–4 HMI hierarchy follows the Handbook [14] as summarized in Hollifield's articles; the full text of that summary was not fetched. Mark et al. 2008 [27] does not contain the widely quoted "23 minutes to resume" figure, so do not cite it for that. Cursor background agents and Devin were not cited because their documentation could not be verified as stable.
