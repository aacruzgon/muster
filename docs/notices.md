# Notices

A notice tells an agent that something happened to a task it cares about: its lease is about to run out, a task it watches became ready. One kind, `health`, concerns the server instead of a task: a check of `muster doctor` changed level ([below](#health-notices)). Every notice is written into its recipient's **inbox** in the database, where the agent fetches it from any terminal or tool; an agent that asks for it also has the notice **pushed** to it, through `rex-agent tell` or a webhook. Nothing in this depends on Rex: Rex is one push adapter, the best supported ([rex-agent integration](rex-agent-integration.md#notifications) says what `rex-agent` adds). The decision is [ADR 0006](decisions/0006-notices-inbox-and-push-adapters.md); how the notifier finds changes is [ADR 0004](decisions/0004-notifications-from-the-change-feed.md).

Notices are a convenience. The task state is always in the database, and `muster ready` is the source of truth for what can be started.

## Who is told

There are two kinds of recipient, and both are agents (`<machine>:<name>`, [CLI and API](cli-and-api.md#commands)).

- **The holder, automatically.** While an agent holds a claim, `musterd` sends it the holder notices for that task, with no subscription: the claim already names the agent (`claim.agent`). They start with the claim and end with it, after the notice that ends it (`taken_back` or `expired`). A revive starts them again, since the claim is live again; an agent that takes over an expired claim gets them from its own claim on.
- **Subscribers.** `muster watch` subscribes the calling agent to a project's notices, or to every project's ([CLI and API](cli-and-api.md#commands)). The subscription belongs to that agent: its record id is `[agent, project]`, with `NONE` for every project, so an agent has one subscription per project and one for every project ([Data model](data-model.md)). `--notice` picks the kinds, `--until` makes it lapse, `--off` removes it, and `--show` lists the agent's own subscriptions (`GET /v1/subscriptions`), never another agent's. A `health` notice belongs to no project, so a subscription's project doesn't filter it: every subscription that names `health` gets it, whatever its project. `rex-agent spawn --task` subscribes the orchestrator, which runs it as itself: it reads the orchestrator's subscriptions first and adds only the default kinds they lack, and sets the orchestrator's push target to `rex` only if it has none, with `muster push rex --if-unset` ([rex-agent integration](rex-agent-integration.md#notifications)).

An agent that is both the holder and a subscriber gets one notice for a change that concerns it both ways (an `expired`, say), not two.

## Notice kinds

All kinds are one set, `NoticeKind`, which grows in `/v1` ([Versioning](versioning.md#cli-and-server-compatibility)): a client built before a kind was added shows it by its name, marked `(unknown)`.

| Kind | To | Sent when |
| --- | --- | --- |
| `lease_expiring` | the holder | The lease has less than `[leases] warn_before` left (default one renewal interval, 5 minutes), because renewals stopped arriving. The reaper finds these on each pass, as it finds expired leases. One per lease end: a renewal that extends the lease and then stops again warns again |
| `taken_back` | the holder | The claim was ended by an agent other than the holder: `block --force`, `close --force`, or a release or close made by the orchestrator. In the data model's terms, the claim ended as `released` by an actor that isn't `claim.agent` ([Data model](data-model.md)) |
| `expired` | the holder, and subscribers | The claim ended as `expired`: the reaper expired its lease, `musterd admin expire-all` ended it, or a claim took it over |
| `note_added` | the holder | Another agent added a note to the task. The holder's own notes tell it nothing |
| `ready` | subscribers | A task became ready: its last blocker closed, a deferral ended, or it was unblocked, reopened or created ready. A notifier that starts with no cursor also sends one for each task that is ready then ([below](#the-ready-scan-at-a-start-with-no-cursor)) |
| `blocked` | subscribers | A task was blocked |
| `closed` | subscribers | A task was closed |
| `claimed` | subscribers | A task in the project was claimed, fresh or over an expired claim. A revive isn't a new claim, so it sends none |
| `health` | subscribers that name it | A server check of `muster doctor` changed level: to `warn` or `fail`, between them, or back to `ok`. It names no task ([below](#health-notices)) |

A subscription names subscriber kinds only, and by default the four it always had, `ready`, `blocked`, `closed` and `expired`; `claimed` is sent only to a subscription that names it (`--notice claimed`), since every spawn makes one, and so is `health` (`--notice health`), which is the operator's concern rather than a project's. The holder-only kinds, `lease_expiring`, `taken_back` and `note_added`, can't be subscribed to (exit 1): they follow the claim.

**A commit's holder notices** go to the agent that held the claim when the commit began, so a note another agent adds in the commit that ends the claim (a release with `--note`) reaches the holder with the `taken_back`.

### Health notices

The health timer in `musterd` runs the server's checks every 60 seconds and sends a `health` notice when a check's level changes. This includes the p99 checks for read latency, write latency and notifier lag. [Operations](operations.md#the-health-timer)

- **Who gets it.** Every agent with a subscription that names `health`: `muster watch --notice health`, usually with no project, since health isn't a project's. An agent gets one notice for a change, however many of its subscriptions name `health`. `rex-agent spawn` doesn't subscribe the orchestrator to it: an operator subscribes once, as the agent that should hear, and the subscription stays until `--off` or its `--until`. A `muster watch` replaces that subscription's kinds, and `rex-agent spawn --task` runs `muster watch --project <the task's project>` as the orchestrator ([rex-agent integration](rex-agent-integration.md#notifications)), so an operator who is also an orchestrator subscribes to `health` on the every-project subscription, with no repo mapped and no `MUSTER_PROJECT`, which spawn doesn't rewrite; one made for a project that spawn later watches loses `health`. While no live subscription names `health`, `muster doctor` warns, since a change would then tell no one: it is dropped, not kept for a later subscriber. If the subscriptions can't be read, that check fails.
- **When.** On a change of level only, recovery included: to a worse level once two of the last three passes found it or worse, and to a better one once two passes in a row found it or better. A level that holds sends nothing more, a single pass that is off sends nothing, and a check that flaps is told of the worse level, not every minute. A restart of `musterd` sends one notice for each check that two of its first passes found not `ok`. [Operations](operations.md#the-health-timer)
- **If it can't be written.** `musterd` keeps the change in memory, up to 200 of them (the oldest dropped first), and writes it at a later pass, once. A restart loses what it still keeps.
- **What it holds.** The check, its new level, the level it left and the check's detail, and no task: `#1902 health notifier_lag: warn (was ok): p95 22 s (120 notices)`. It can be pushed like any notice. `rex` shows `[muster #1902] health notifier_lag: warn (was ok): …`, and a webhook uses its [configured format](#webhook-formats).
- **What it can't tell.** A `musterd` that is down sends nothing, so a schema drift (status 78) or an unreadable password (`243/CREDENTIALS`) reaches agents as exit 6, and `muster doctor` on the server's host names it.

**Later kinds.** Two Phase 4 open items will deliver through the inbox when they are decided: `muster ask` and `answer`, as an `answered` notice to the asker, and the "no progress" notice, as a `no_progress` notice to subscribers. Each is added to the set then ([Roadmap](roadmap.md#phase-4-scale-and-convenience)).

## The inbox

Every notice is a row of the `notice` table ([Data model](data-model.md)): the recipient agent, its kind, the task (none for `health`), the event it came from (none for `lease_expiring`, for a `ready` found when a deferral ended, which no event records, or by the scan at a start with no cursor, and for `health`), and when it was created; a `health` notice also holds its check, the new level, the old one and the detail. A notice's id is its recipient and its **number**, `notice:['mac:w-build-3', 1843]`; numbers come from one counter, `counter:notices`, so each agent's notices are numbered in the order they were written, and one agent's inbox is one key range.

- **Who writes it.** The notifier, from the change feed, as ADR 0004 describes: the overlap, the set of delivered stamps and the cursor are unchanged. For each batch it works out the recipients: the holder of the claim each commit began with (from the task's record in the same change set, or, for a commit that ends the claim, from its event's `before`) and the subscribers from their subscriptions. It writes the batch's notices in one transaction. What the reaper's `lease_expiring` scan, the notifier's own deferral scan and its [scan at a start with no cursor](#the-ready-scan-at-a-start-with-no-cursor) find goes through the same write, and so do the health timer's `health` notices. Then it pushes ([below](#push-adapters)), then saves the cursor.
- **Written once.** A notice's source (the event it came from; for `lease_expiring`, the lease end it warns of, the claim's `lease_until`; for a deferral's `ready`, the deferral's end; for the `ready` of a start with no cursor, the task's revision, `rev:7`) is unique per recipient, kind and task, so the overlap re-reading a change, or a restart repeating a batch, finds the notice already there and writes no second one ([Data model](data-model.md)). A scan's source names what its notice is about, never when the scan ran: the reaper's next pass, 30 seconds later, finds the same `lease_until` and writes nothing, while a lease renewed and then left to run out again has a new `lease_until` and warns again. A `health` notice's source is the check and the instant of the pass that saw the change, so a retry of a write that did commit adds nothing. It has no task, and a `UNIQUE` index doesn't hold between rows whose field is `NONE` ([Data model](data-model.md)), so `notice_once` doesn't enforce this for it: the write's own look for the repeat does.
- **The read position.** Each agent's record holds the number of the last notice it read (`inbox_read`). It only moves forward.
- **Kept 30 days.** The reaper's cleanup removes notices older than 30 days, as it removes `request` rows after 24 hours (the notices' part is R4's, with the table: [Roadmap](roadmap.md#phase-3-rex-agent-integration)). A notice to an agent that is away, a sleeping Mac's or a stopped session's, waits in its inbox until then instead of being dropped.

### The ready scan at a start with no cursor

Decided by the user on 2026-12-08 ([issue #25](https://github.com/aacruzgon/muster/issues/25)). A notifier that finds no cursor (after a restore, which deletes it, whenever the file is otherwise lost, and on the first start) can't learn from the feed what is ready, so it looks at the tasks themselves before it follows the feed:

1. It takes the feed's starting point from the clock (`SINCE now_ms << 16`, [ADR 0004](decisions/0004-notifications-from-the-change-feed.md)) before `musterd` accepts any write or starts the reaper. It then raises `counter:notices` to the clock.
2. It reads `open` tasks in id order, 50 tasks at a time, and uses `muster_core::assess` to find the ones that are ready. Epics, tasks with an open blocker, and tasks deferred directly or by their parent are excluded.
3. For each ready task it writes a `ready` notice to every agent with a live subscription that names `ready` for that project or for every project. It uses the notifier's usual write, one transaction per batch of at most 100 notices. It then pushes the batch to each recipient, with one line per task in a single `rex-agent tell` for a `rex` recipient.
4. After all batches, it saves the starting point as its cursor and follows the feed from there with the usual overlap. A commit started during the scan has a stamp at or after that point, so the feed can still pick it up if it became visible after the scan's read. The deferral scan counts from the start of the ready scan, before the first page was read, so it can pick up any deferral that ended after its task was read.

This is how subscribers learn of the claims that a restore's `expire-all --direct` ended: those claims' `expired` notices are never written, to subscribers or to holders, but their tasks are `open`, so the ones that are ready are announced. A holder that is still alive revives its claim by renewing ([Backup](backup-and-recovery.md#restore)).

**A crash before the cursor is saved.** The restart takes a new starting point. Notices from commits between the two starting points can be lost. The new scan covers tasks that are still ready.

**Repeats.** The scan's notice names no event, and its source is the task's revision, which changes whenever the task stops being ready ([Concurrency](concurrency.md#write-skew-and-how-each-rule-avoids-it)). A scan that runs again after a crash or another cursor loss writes nothing new for an unchanged task while its last scan notice is kept. Two repeats are accepted. A task already announced by the feed or the deferral scan before the cursor was lost may get a scan notice with a new number. A task that becomes ready during the scan may be announced by both the ready scan and the feed or deferral scan. The source of truth is `muster ready`, and claiming a task already taken is exit 3.

## Fetching

Any agent can fetch its own notices, from any terminal or tool, through the CLI or the API.

- **`muster inbox [--wait DURATION] [--peek] [--json]`** prints the unread notices, oldest first, one line each (`#1843 lease_expiring uwb-17: the lease ends in 4m`), and advances the read position through the last one shown. `--peek` shows them and leaves the position where it was. `--wait 30s` waits up to that long for the first notice when there is none; up to 60 seconds, and more is bad input (exit 1). An empty inbox is exit 0. One answer holds at most 100 notices; the rest stay unread for the next call.
- **`GET /v1/inbox`** answers the caller's notices after `after` (default: its read position), up to 100, oldest first, with whether more remain. `wait` long-polls: with nothing to answer, the request is held until the notifier writes a notice for the caller or the wait (at most 60 seconds) runs out. **`POST /v1/inbox/read`** advances the read position through a number, its own operation, so a client can look without marking anything read ([CLI and API](cli-and-api.md#the-http-api)).
- **`GET /v1/stream`** stays a stream of task changes. It doesn't carry notices: the inbox is the one place they are read from.

### For Claude Code in any terminal

An agent that `rex-agent` didn't start can have its notices added to its context by a Claude Code hook (Claude Code's own hooks, not the terminal's). On `UserPromptSubmit` and `SessionStart`, Claude Code adds a command hook's standard output to the context Claude sees ([Claude Code hooks](https://code.claude.com/docs/en/hooks)). With `MUSTER_AGENT` set in the environment Claude Code starts from, so `muster` knows which agent it is, add to `.claude/settings.json`:

```json
{
  "hooks": {
    "UserPromptSubmit": [
      { "hooks": [ { "type": "command", "command": "muster inbox 2>/dev/null || true" } ] }
    ],
    "SessionStart": [
      { "hooks": [ { "type": "command", "command": "muster inbox 2>/dev/null || true" } ] }
    ]
  }
}
```

Each prompt then starts with whatever arrived since the last one, and the read position moves past it. Claude Code adds the output only when the hook exits 0, and reads it as plain text, which `muster inbox`'s lines are; output over 10,000 characters is saved to a file and replaced by its path and a preview, which 100 one-line notices stay under. `|| true` matters: a `UserPromptSubmit` hook that exits 2 rejects the prompt, and exit 2 is `muster`'s "not found"; any other non-zero exit (6, an unreachable server) is a non-blocking error that adds nothing. Leave out `--wait`: a `UserPromptSubmit` hook holds the prompt until it finishes, and a command hook there times out after 30 seconds by default, its output discarded (a `SessionStart` command hook's default is 600 seconds).

**Codex workers** have no network inside their sandbox, so they can't run `muster inbox`. Their watcher, outside the sandbox (R3), fetches the inbox for them and relays it (R5). Claude workers that `rex-agent` starts get the recipe above from `rex-agent`'s own hooks, so they need no settings of their own ([rex-agent integration](rex-agent-integration.md#notifications)).

## Push adapters

Push is optional. An agent may set one push target, kept on its `agent` record:

- `muster push rex` or `muster push webhook:<name>` sets it; `muster push --off` clears it; `muster push --show` prints it (`GET /v1/push`), as `rex` or `webhook:<name>`, never the webhook's URL or secret. `muster push rex --if-unset` sets it only if the agent has none: the store checks and sets in one transaction, so a webhook chosen at the same moment is never overwritten, and the answer is the target in force. Each agent sets its own: the API sets only the caller's, though the caller's name inside a machine is taken at its word, as for the inbox ([below](#who-can-read-an-inbox)).
- With no push target, notices only wait in the inbox.

**`rex`.** `musterd` runs `rex-agent tell <the agent's own id> "<notices>"` on the server's host (in this deployment, the PC). An agent id such as `mac:w-build-3` is already a `rex-agent` address, and the `HOST:NAME` routing carries it to either machine. The target is always the agent itself, so no caller can make `musterd` message another session. Each notice is one line, `[muster #1843] uwb-17: the lease ends in 4m`, its number first so `rex-agent` can drop a repeat. This adapter is why this deployment's `musterd` runs as `acruzgon`; a deployment without it can tighten the unit ([Operations](operations.md#deployment-and-operations)).

**`webhook:<name>`.** `musterd` posts to the `url` in `[push.webhook.<name>]` in its own `musterd.toml`. An agent selects a configured name with `muster push webhook:<name>` (unknown name is exit 1). A target removed from the config fails on the next push. Every format uses the same timeout, treats any 2xx as success, and follows no redirects. Logs and `/metrics` identify the target by `webhook:<name>` and redact the URL and credentials. [Configuration](operations.md#configuration), [Security](security.md#webhook-destinations).

**How a push goes.**

- Notices are batched per recipient over the notifier's 5-second window, so closing an epic's last subtask is one push, not ten.
- The inbox write comes first, and pushes never hold it up. Pushes to different recipients run at the same time, and each has a 10-second timeout. Each recipient's push runs on its own, so a webhook that hangs holds back only its own recipient's next batch, never another's, and the notifier reads the change feed on at full speed meanwhile. A recipient has one push running at a time, and the batches that came while it ran go out after it, in order. The cursor is saved past a batch once every push of it and of the batches before it has finished or timed out.
- **At most 100 waiting in memory.** `musterd` keeps at most 100 of a recipient's notices in memory in its window's batch, and 100 held behind a push still running; with the push running, at most 300 for one recipient, whatever the backlog. The rest are already in the inbox and owed their push (below), so they stay only there. When the recipient's push ends, those in memory go out as one push and the rest are read back from the store in order, 100 at a time, one push each, so no push carries more than 100 (a `muster` body of 100 notices is tens of kilobytes, and a `rex` message of 100 lines a few, far under one argument's 128 KiB limit on Linux; the provider formats show 10 lines of any batch, as [below](#webhook-formats)). A push in that run that fails, times out or is paused ends it: like any failed push it isn't retried while `musterd` runs, and the notices not pushed stay owed for the next start. A notice is owed only if its recipient had a push target when it was written, so one written before the target was set is pushed only if it was kept in memory.
- A push that fails or times out (the Mac asleep, a webhook down) is logged and counted ([Operations](operations.md#health-and-observability)), and not retried while `musterd` runs: the notice is still in the inbox.
- **A push is owed until it ends.** A notice written for an agent that has a push target is marked as owed a push (`push_pending`). The mark is cleared once the push is delivered, or once the target's kinds, urgency or quiet hours filter the notice out, or when the agent has no push target by then. A push that failed, timed out or was skipped during a rate-limit pause keeps the mark and counts one try (`push_tries`). When `musterd` starts, the notifier pushes again every notice made before the start that is still owed, so a crash between the inbox write and the push repeats the push. It does so beside the feed, so new notices reach inboxes and pushes at once however long the retry takes; if the owed pushes can't be read (3 tries), they wait for the next start, and `pending_pushes` warns. It gives a push up after 5 tries, or once the notice is 24 hours old, and records when (`push_gave_up`); `muster doctor`'s `pending_pushes` warns for a day after it gives one up ([Operations](operations.md#quiet-failures)). A notice whose push is given up is still in the inbox.

### Webhook formats

Each webhook has its own `format`. A program that accepts an HTTP `POST` and can consume `NoticeBatch` can use `muster`. Slack, Discord and ntfy use their native payloads and need no relay. [Phase 3 implementation](roadmap.md#phase-3-rex-agent-integration).

| `format` | What `musterd` sends |
| --- | --- |
| `muster` (default) | Uncompressed `application/json`, `NoticeBatch` with the recipient and its notices as in `GET /v1/inbox`. `Muster-Signature: sha256=<hex>` is the lowercase hexadecimal HMAC-SHA256 of the exact body, keyed with the UTF-8 bytes of `secret`. The receiver verifies it with a constant-time comparison. The signature covers the body alone, so a recorded body and signature still verify. Deduplicate by recipient and notice number. The wire format and signing are unchanged. |
| `slack` | `application/json` with `text` and `"mrkdwn": false`. Muster escapes `&`, `<` and `>` as Slack entities to prevent explicit mentions and omits `parse` and `link_names`. Slack's incoming webhook docs do not confirm support for `mrkdwn`, so agent text may still render as markup. Muster caps `text` at 4,000 Unicode characters. The 4,000-character recommendation is for Slack's `chat.postMessage` API, and Slack may split longer text. [Incoming webhooks](https://docs.slack.dev/messaging/sending-messages-using-incoming-webhooks/), [message length](https://docs.slack.dev/reference/methods/chat.postMessage/#truncating), [long message handling](https://docs.slack.dev/changelog/2018-truncating-really-long-messages/), [text formatting](https://docs.slack.dev/messaging/formatting-message-text/). |
| `discord` | `application/json` with `content` and `"allowed_mentions":{"parse":[]}` to prevent pings from notice text. Discord allows 2,000 characters in `content`. Muster caps it at 2,000 UTF-16 code units to fit conservatively. Set `wait=true` in the URL so Discord confirms it saved the message. With the default `wait=false`, Discord can return HTTP 204 even if the message was not saved. [Execute Webhook](https://docs.discord.com/developers/resources/webhook#execute-webhook). |
| `ntfy` | `text/plain; charset=utf-8` posted to a topic URL on `ntfy.sh` or a self-hosted ntfy server. Subscribe to the same server and topic in the ntfy phone app. For instant delivery to iOS from a self-hosted server, set `upstream-base-url: "https://ntfy.sh"` in the ntfy server config. Muster caps the body at 4,096 UTF-8 bytes, the default ntfy message limit, above which ntfy can treat it as an attachment. `Title` is `Muster notices`. `Priority` is `4` and `Tags` is `muster,warning` when the message shows an urgent notice. Otherwise they are `3` and `muster`. `Click` is the configured `click` URL if set. [Publishing](https://docs.ntfy.sh/publish/), [phone subscriptions](https://docs.ntfy.sh/subscribe/phone/), [iOS instant notifications](https://docs.ntfy.sh/config/#ios-instant-notifications). |

Only `muster` uses `Muster-Signature`. The provider formats use the destination URL as a credential where its token or topic grants access. [Security](security.md#webhook-destinations).

After filtering, each nonempty recipient batch produces at most one `POST`. Recipients that share a webhook name still send separate batches in parallel, including recipients that share a Slack webhook. A Slack 429 pauses new sends to that name for all those recipients. [Webhook rate limits](#webhook-rate-limits).

`muster` sends every eligible notice in existing batch order. The three provider formats show urgent notices first, then normal ones, by increasing notice number within each group. Each notice gets one line, `[muster #1843] lease_expiring uwb-17: the lease ends in 4m`, with the number, kind and inbox summary. Include the kind once. The health summary already starts with `health`, so its line reads `[muster #1902] health notifier_lag: warn (was ok): p95 22 s (120 notices)`. Collapse embedded whitespace and remove any remaining control characters. Show up to 10 notice lines, with a final `and N more` line counting eligible notices left out. Keep the longest prefix of whole lines that fits with its footer. If even the first line won't fit, shorten its summary at a Unicode character boundary, keeping its notice number and kind and adding `…`. Count newlines, the footer and provider escaping toward the format's text cap before JSON encoding. The inbox holds every notice in full.

### Webhook filters and quiet hours

The filters apply to all four formats after the inbox write, one notice at a time. `kinds` is an allowlist of [notice kinds](#notice-kinds). Omit it to include every kind, or set it to `[]` to include none. When both `kinds` and `min_urgency` are set, a notice must pass both. A filter can only reduce what is pushed for a recipient. The recipient still needs the claim or subscription that earns the notice, including an explicit subscription for `health`.

`min_urgency` is `normal` by default (both levels pass), or `urgent`. The webhook classifies a notice as `urgent` in these cases:

- `health` entered `fail`, using the new level on the notice.
- `blocked` on `person`, using `blocked.on` from the source event's `after` snapshot. `person` can include the orchestrator.
- `lease_expiring`, which only goes to the holder.

Everything else is `normal`, including an unrecognized kind or a `blocked` notice with no recorded block reason category. Urgency is derived from the notice and its source event without reading the current task state or storing a new field. The classification can grow as notice kinds are added. The UI's interrupt, queue, ambient and record rules are independent of webhook urgency.

`quiet` is a daily `HH:MM-HH:MM` interval in the IANA time zone named by `quiet_timezone`. If a webhook sets `quiet` without `quiet_timezone`, `musterd` refuses to start and names the webhook and the missing setting. With `quiet = "23:00-08:00"`, quiet starts at 23:00 inclusive and ends at 08:00 exclusive the next day. Compare local wall-clock time at both the notice's creation and the webhook's dispatch. If either falls in the interval, keep the notice in the inbox only. On daylight-saving changes, repeated local minutes follow the same rule both times and skipped minutes never occur. Omit `quiet` for no quiet hours.

`quiet_allow_health_fail = true` lets a `health` notice entering `fail` pass the quiet-hours check if it already passed the other filters. It defaults to `false`. Fully filtered batches make no request. Quiet hours create no backlog, replay or end-of-quiet summary. [Configuration](operations.md#configuration).

### Webhook rate limits

| Provider | Published limits and HTTP 429 response |
| --- | --- |
| Slack | Incoming webhooks are limited to one request per second per channel, with some burst tolerance. A 429 includes `Retry-After` in seconds. [Slack rate limits](https://docs.slack.dev/apis/web-api/rate-limits/#headers). |
| Discord | Route and global limits can apply (the global limit is normally 50 requests per second per IP for requests without an authorization header). Route buckets vary by webhook and are reported in rate-limit headers. A 429 provides `Retry-After` or a JSON `retry_after` in seconds, which can be fractional. [Discord rate limits](https://docs.discord.com/developers/topics/rate-limits). |
| ntfy | The default request limit per visitor allows a burst of 60 and refills one request every five seconds. The `ntfy.sh` daily limit is 250 messages. A self-hosted server can configure its limits. ntfy sends `Retry-After` in seconds when it knows when the limit will clear, and can also send quota headers. [Publishing limits](https://docs.ntfy.sh/publish/#limitations), [server rate limits](https://docs.ntfy.sh/config/#rate-limiting). |

For any webhook, log an HTTP 429 by target and status and count it as `failed`. For `slack`, `discord` and `ntfy`, also pause new POSTs to that webhook name for the provider's indicated duration. Use `Retry-After` and, for Discord, also read `retry_after`, taking the longer valid delay when both are present. Use 60 seconds if neither gives a valid delay. A delay of zero, of a day or more, or given as an HTTP date isn't a valid one. The pause is in memory, starts upon receipt of the 429, and extends to the latest deadline if concurrent responses impose several waits. Requests already in flight can finish. Other targets proceed independently. An eligible recipient batch skipped during the pause stays inbox-only. Count it once in `muster_pushes_total` with `target="webhook:<name>"` and `result="paused"`, and write one log entry giving the target name and the pause as the reason. Keep the URL, credentials and provider response out of the log. The sender does not queue batches, sleep on the notifier path, or retry the rejected batch while `musterd` runs; the batch's notices stay owed and are pushed again when it next starts ([How a push goes](#push-adapters)). A `muster` webhook's 429 is handled like any other non-2xx failure. The pause is per name and does not coordinate quotas among webhook names or other clients of the service. [Push metrics and health check](operations.md#health-and-observability).

## Delivery guarantees

- **Into the inbox: every notice the change feed yields, once.** A restart with a saved cursor loses no change within the feed's 30 days, and a repeated read writes nothing twice. A change that becomes visible later than the overlap less a second (4 s) after its stamp is the one ADR 0004 can't see, and its notice is never written.
- **`health` notices: once per change of level the passes agree on ([When](#health-notices)), while `musterd` runs.** A change not yet written is kept in memory, the newest 200, until it is. One that `musterd` doesn't live to write is lost, but the first passes after the restart send every check that still isn't `ok`, so only a recovery, or a change that has since been undone, can go untold that way. A change with no subscriber to hear it is dropped.
- **By `rex` push, at least once to a recipient that answers.** The push is owed from the inbox write until it ends, so a crash between the two pushes it again when `musterd` starts ([How a push goes](#push-adapters)). If a push fails or times out, the recipient can fetch the notice from its inbox, and the next start tries it again, up to 5 tries or a day. `rex-agent` (R5) uses the notice number to discard repeats.
- **By webhook push, best effort.** Filters and quiet hours leave a notice inbox-only; rate-limit pauses and failed pushes leave it owed, and the next start pushes it again, up to 5 tries or a day, after which it is inbox-only too. For either adapter, a crash after a push and before its end is recorded pushes the notice again at the next start, with the same number; the overlap a restart re-reads writes nothing twice, so it pushes nothing again. A `muster` webhook receiver can discard repeats by number. Slack, Discord and ntfy can display repeats.
- **Fetching: at least once.** `muster inbox` advances the read position after it has the notices, so a crash between the two shows them again; `--peek` and an explicit `after` show them as often as asked.
- **After a restore,** the notifier starts without a cursor, at the clock, and raises `counter:notices` to `musterd`'s clock in Unix milliseconds, so no notice number issued between the export and the loss is issued again for a new notice. Inboxes and read positions are as exported, so an agent may see again a notice it had read since ([Backup](backup-and-recovery.md#restore)). The restore's `expire-all --direct` runs before the notifier starts, so its `expired` notices are never written; subscribers learn of the tasks it reopened, and of every other ready task, from [the ready scan](#the-ready-scan-at-a-start-with-no-cursor).

## Who can read an inbox

Agent names inside a machine are taken at their word ([Security](security.md)), so any agent on a machine can name another agent of that machine and read its inbox, as a Codex worker's watcher does for it. Notices hold task ids, kinds and summaries, which any agent can already read with `muster show`. What an agent can't do is reach outside Muster through it: `rex` only ever tells the agent itself, and webhooks come only from the server's config.
