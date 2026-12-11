# The UI app: `muster-ui`

`muster-ui` is the first read-only slice of the [UI design](DESIGN.md) ([roadmap U1](../roadmap.md#the-ui-early)). It draws four wireframes: the overview, which is [01](svg/01-overview-needs-you.svg) when something needs you and [02](svg/02-overview-all-clear.svg) when nothing does, with 02's cannot-vouch state; its narrow, text-only form, [11](svg/11-narrow-pane.svg); and health, [08](svg/08-health-vitals.svg). It runs in a Rex pane, or in any terminal with the kitty graphics protocol, and it draws any screen as a PNG without a terminal.

## Running it

```sh
cargo build --release -p muster-ui
muster-ui                       # the live view in this pane
muster-ui --screen health       # start on health
muster-ui --theme dark          # the terminal's background decides when absent
muster-ui --images off          # text forms only, as in a terminal without graphics
muster-ui render overview --size 2400x1600 --out overview.png [--dark] [--snapshot FILE] [--tz UTC]
muster-ui snapshot --out snapshot.json
```

It reads `musterd` with the CLI's own client and `config.toml` ([CLI and API](../cli-and-api.md)), as this machine's human (`<machine>:human`), every 10 seconds (`--every`). It only reads: `GET /v1/status`, `/v1/projects`, `/v1/tasks`, `/v1/ready`, `/v1/doctor`, `/v1/tasks/{id}?notes=true` for each claimed task and each task blocked on a person, and `/metrics`. It never writes.

Keys: `1` overview, `5` health, `t` the text form, `r` read now, `q`, Escape or Ctrl-C to quit. Quitting deletes the UI's images and gives the pane back as it was. Keys `2`, `3`, `4` and `6` name views that come later, in Phase 4.

## What is drawn how

Words are terminal cells, drawn as text, so they stay crisp, can be selected, and are read by agents through `rex capture` ([DESIGN.md](DESIGN.md#9-mapping-to-the-pane), section 9). Pixels are kitty images only where position means something: the lease ring, the evidence ladder, a claim's last hour, sparklines, bullet graphs and the board's bars. Each has a text form, used below 60 columns, with `--images off`, or when the pane doesn't answer the graphics query or refuses an image. The overview has three columns from 150 cells, two from 100, and the narrow form below that.

The live view draws only on change: cells are diffed, and an image is re-sent only when its content or place changes. Each frame is wrapped in synchronized output, and the next waits until the pane has parsed it (`CSI 6n`), as the [spike](../spikes/ui-kitty-pane.md) did. It waits out a new pane's 80×24 start and reads the pane through one thread.

## What it can't show yet

The API has no list of agents, no first responder, no inbox for the human before R4, no notices or pushes in `/metrics` before R4, and no metric history ([DESIGN.md, section 8](DESIGN.md#8-what-the-api-would-need)). Where a screen would show one of these it says "not available yet", in the design's quiet gray, and never makes one up:

- strips come from claims, so an agent without a claim isn't shown, and the strips show the agent's id, not its kind or model;
- the evidence ladder has the claim and the work; PR, CI, audit and merge are drawn dashed, as not recorded;
- "handled for you" is "recorded in the last 2 hours", from the tasks' own times, since who handled it isn't known;
- vitals are `/metrics` since `musterd` started (latency p95 from its histograms), and their sparklines are what this view sampled while open;
- the overview polls `/v1` every 10 seconds instead of following `/v1/stream`; the receipt and the cannot-vouch state say so, and the UI stops vouching when the newest answer is over 30 seconds old.

## Choices

- **Images travel as temporary files** (`t=t`) on the terminal's own host, and inline as zlib (`t=d,o=z`) when `SSH_CONNECTION` is set (`--medium` overrides). The spike chose shared memory, but `shm_open` needs `mmap`, which the workspace's `unsafe` ban rules out; for tiles the spike measured files within half a millisecond of shared memory, and this UI sends few, small images.
- **One image per mark**, not 256-pixel tiles of a full-pane image, since words are cells and the marks are small.
- **The headless font is Hack** ([MIT and Bitstream Vera licenses](../../crates/muster-ui/fonts/LICENSE-Hack.txt)), bundled so PNGs look the same on every machine. Bold is its outline stroked, and `✓` and `✕`, which it lacks, are drawn as paths. In a pane, the terminal's own font draws the words.

## Tests

`crates/muster-ui/tests/fixtures/` has three snapshots in the API's shapes, written by `make_fixtures.py` from the wireframes' illustrative world: needs you, all clear, and can't vouch. `tests/golden.rs` draws four screens at two pane sizes in both themes and compares them with `tests/golden/` within a tolerance for anti-aliasing across CPUs; `MUSTER_UI_BLESS=1 cargo test -p muster-ui --test golden` rewrites them. `tests/screens.rs` reads the narrow form as text.
