# The UI app: `muster-ui`

`muster-ui` is the first read-only slice of the [UI design](DESIGN.md) ([roadmap U1](../roadmap.md#the-ui-early)). It draws four wireframes: the overview, which is [01](svg/01-overview-needs-you.svg) when something needs you and [02](svg/02-overview-all-clear.svg) when nothing does, with 02's cannot-vouch state; its narrow, text-only form, [11](svg/11-narrow-pane.svg); and health, [08](svg/08-health-vitals.svg). A doctor check at fail breaks the all-clear, as its receipt promises: the chip and the headline say how many checks fail, and which. It runs in a Rex pane, or in any terminal with the kitty graphics protocol, and it draws any screen as a PNG without a terminal.

## Running it

```sh
cargo build --release -p muster-ui
muster-ui                       # the live view in this pane
muster-ui --screen health       # start on health
muster-ui --theme dark          # pinned; it follows the terminal's colour scheme when absent
muster-ui --style quiet         # the task view in gray for this run; vivid, or ui.toml's, when absent
muster-ui --images off          # text forms only, as in a terminal without graphics
muster-ui render overview --size 2400x1600 --out overview.png [--dark] [--snapshot FILE] [--tz UTC]
muster-ui render overview --size 2400x1600 --out task.png --task mus-88 [--style quiet]   # a task as a click shows it
muster-ui snapshot --out snapshot.json
```

It reads `musterd` with the CLI's own client and `config.toml` ([CLI and API](../cli-and-api.md)), as its own agent, `<machine>:muster-ui`, every 10 seconds (`--every`). It sends no kind, so until K12 the server records it as `human` and then as `other` ([CLI and API](../cli-and-api.md#the-http-api)); its name keeps its polling from making `<machine>:human` look present. It only reads: `GET /v1/status`, `/v1/projects`, `/v1/tasks`, `/v1/ready`, `/v1/doctor`, `/v1/tasks/{id}?notes=true` for each claimed task and each task blocked on a person, and `/metrics`. It never writes.

Keys: `1` overview, `5` health, `t` the text form, `r` read now, `c` in the task view its colours (vivid or quiet), `q`, Escape or Ctrl-C to quit. Keys `2`, `3`, `4` and `6` name views that come later, in Phase 4.

The mouse ([DESIGN.md, section 5](DESIGN.md#5-interactions)): a click on a tab or a key in the key row does what its key does. A click on a "needs you" card or an agent's strip shows that task as `muster show <id> --notes` prints it, until the detail screens (05, 06) exist; it is drawn from the answers already read, so a click sends no request. There, `j` and `k`, the arrows or the wheel scroll, and Escape goes back. The body, the acceptance criteria, the report and each note are set as Markdown (see below); the head is the CLI's own. What the pointer is over is raised a step; coloured panels keep their colour. Mouse reports come in pixels where the pane offers it (mode 1016, asked with DECRQM), else in cells.

Quitting, by a key, SIGTERM, SIGHUP or SIGINT, deletes the UI's images, turns off every mode it turned on (the mouse, focus, colour-scheme and size reports) and gives the pane back as it was; a signal then ends the process as it would have. A panic gives the pane back before its message is printed.

## Colour in the task view

The task view has two styles. **Vivid**, the default, colours what helps reading: field labels, section titles and headings in steel; links (their text and address), bare addresses and task ids in blue; inline code in plum on a panel; file paths in green, in the `files` list, in code that names a file (`src/theme.rs`, `docs/ui/`, `Cargo.toml`, `src/x.rs:42`) and in text (a word with a known extension, or a leading `./`, `../`, `~/` or `/`); times dimmed, agents and the status bold. **Quiet** is the gray of before. Decorative colour never takes a hue that means something (indigo, red, ochre, teal, [DESIGN.md P3](DESIGN.md#2-principles-and-the-research-behind-each)), so a code span never looks like a warning or "needs you". `c` in the task view switches the style and keeps it in `ui.toml` beside `config.toml` (`~/.config/muster/ui.toml`, `style = "vivid"` or `"quiet"`; other keys in the file are kept); elsewhere `c` does nothing, since no other screen has a style. `--style` overrides it for one run without reading or keeping it. A `ui.toml` that can't be read, isn't TOML or names no style doesn't stop the view: it starts vivid with a note naming the file and what is wrong (`render` says so on standard error), and `c` writes a good file (a file that isn't TOML is replaced whole; one that can't be read, or a link to a file that doesn't exist, is left alone, and a note says why). A write goes to a temporary file of its own beside `ui.toml`, synced, then renamed over it, keeping its permissions; when `ui.toml` is a symbolic link (a dotfile manager's), the file it points to is replaced and the link stays. The overview and health stay gray in either style: a strip shows one sentence with its markers removed, and colour there would only compete with what means something.

## Markdown

Agents write tasks, notes and reports in Markdown. The task view sets it with [pulldown-cmark](https://crates.io/crates/pulldown-cmark), CommonMark plus tables, strike-through and task lists, wrapped at the pane's width or 120 columns, whichever is less, and left-aligned (text is measured by display width, grapheme by grapheme as the cell grid writes it: CJK and most emoji take two cells, combining and zero-width marks none, so tables line up and a cut ends in `…` rather than dropping text): bold and italic, lists with hanging indents, inline and block code dimmed on a subtle panel, headings in bold, quotes behind a bar in a quieter ink, and tables whose columns line up (when they don't fit, the widest give way, and past that each row is set as `head: value` lines). A strip shows its newest note's first sentence, and a card its question, with the Markdown markers removed.

Any agent can write this text, so it is untrusted, and it only ever becomes text styles. A link is shown as its text and its address, and nothing opens it; an image is shown as `[image: alt]`, and nothing fetches it; HTML is shown as written, never interpreted; and every span goes through the same canvas as the rest of the screen, which drops control characters, so an escape is shown, not obeyed. A test puts escapes inside every construct and checks that nothing but the view's own escapes reaches the pane.

## What is drawn how

Words are terminal cells, drawn as text, so they stay crisp, can be selected, and are read by agents through `rex capture` ([DESIGN.md](DESIGN.md#9-mapping-to-the-pane), section 9). Pixels are kitty images only where position means something: the lease ring, the evidence ladder, a claim's last hour, sparklines, bullet graphs and the board's bars. Each has a text form, used below 60 columns, with `--images off`, or when the pane doesn't answer the graphics query or refuses an image. The overview has three columns from 150 cells, two from 100, and the narrow form below that. In three columns, a tall pane's spare rows go to what the columns already hold: every line recorded in the last 2 hours and then, under a quiet head and by age, the 24 before; the board's counts in words; each strip's newest note wrapped and older notes, newest first; the ready queue under the strips; more of the horizon; and sparklines up to four rows taller. The two-column and narrow forms are drawn the same on any height.

The live view follows its pane. A resize is seen at once, by SIGWINCH and by the in-band size report (mode 2048), and also read each tick; a drag's sizes are drawn once one has held for 40 ms, or 150 ms after the first, so a long drag still follows. Every cell is written again in one synchronized update with no clear screen, so no blank frame shows, and every image is deleted and placed again; a mark whose pixels didn't change isn't drawn again. The theme follows the terminal's colour scheme: a scheme report (mode 2031, `CSI ? 997 ; 1|2 n`) makes it ask for the background again (OSC 11), and the background decides; where the terminal doesn't report its scheme, the background is asked for on focus and every 5 seconds. Everything is drawn again in the new theme, images included. `--theme` pins one. `MUSTER_UI_TRACE=FILE` appends what the pane answered at start and each frame's time, size and images sent, as a debugging aid.

The live view draws only on change: an opened task's lines are laid out once and kept until the task as read, the measure or the theme changes, so a scroll or the clock's tick only paints; cells are diffed, and an image is re-sent only when its content or place changes. Each frame is wrapped in synchronized output, and the next waits until the pane has parsed it (`CSI 6n`), as the [spike](../spikes/ui-kitty-pane.md) did. It waits out a new pane's 80×24 start and reads the pane through one thread.

## What it can't show yet

The API has no list of agents, no first responder, no inbox for the human before R4, no notices or pushes in `/metrics` before R4, and no metric history ([DESIGN.md, section 8](DESIGN.md#8-what-the-api-would-need)). Where a screen would show one of these it says "not available yet", in the design's quiet gray, and never makes one up:

- strips come from claims, so an agent without a claim isn't shown, and the strips show the agent's id, not its kind or model;
- the evidence ladder has the claim and the work; PR, CI, audit and merge are drawn dashed, as not recorded;
- "handled for you" is "recorded in the last 2 hours", from the tasks' own times, since who handled it isn't known;
- vitals are `/metrics` since `musterd` started (latency p95 from its histograms), and their sparklines are what this view sampled while open; the notifier's lag says "no notice measured since start" until the first notice, and the doctor's `notifier_lag` check gives the last hour beside it;
- the overview polls `/v1` every 10 seconds instead of following `/v1/stream`; the receipt and the cannot-vouch state say so, and the UI stops vouching when the newest answer is over 30 seconds old.

## Choices

- **Images travel as temporary files** (`t=t`) on the terminal's own host, and inline as zlib (`t=d,o=z`) when `SSH_CONNECTION` is set (`--medium` overrides). The spike chose shared memory, but `shm_open` needs `mmap`, which the workspace's `unsafe` ban rules out; for tiles the spike measured files within half a millisecond of shared memory, and this UI sends few, small images.
- **One image per mark**, not 256-pixel tiles of a full-pane image, since words are cells and the marks are small.
- **The headless font is Hack** ([MIT and Bitstream Vera licenses](../../crates/muster-ui/fonts/LICENSE-Hack.txt)), bundled so PNGs look the same on every machine. Bold is its outline stroked, and `✓` and `✕`, which it lacks, are drawn as paths. In a pane, the terminal's own font draws the words.

## Tests

`crates/muster-ui/tests/fixtures/` has four snapshots in the API's shapes, written by `make_fixtures.py` from the wireframes' illustrative world: needs you, all clear, can't vouch, and the task view (needs you with one task's Markdown, paths, links and wide characters). `tests/golden.rs` draws four screens, and the task view in both styles from `task-view.json`, at two pane sizes in both themes and compares them with `tests/golden/` within a tolerance for anti-aliasing across CPUs; `MUSTER_UI_BLESS=1 cargo test -p muster-ui --test golden` rewrites them. `tests/screens.rs` reads the narrow form as text, checks the task view's inks in both styles, its wide characters lined up and never dropped at 36 to 160 columns, and that its lines are laid out once until something changes. The headless PNGs' bundled font has no CJK glyphs, so wide characters show as blank cells there; a pane's font draws them.
