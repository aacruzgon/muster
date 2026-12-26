# Phase 4 UI: a native Rust app drawing in a Rex pane with kitty graphics

**Verdict: confirmed locally.** A native Rust program in a Rex pane drew an interactive Retina scene (a draggable dependency graph of 200 nodes, two live charts and a text panel) with the kitty graphics protocol, and every frame of hover, drag and zoom in the user's scripted runs reached Rex's server within one display refresh: 0 frames missed at 60 Hz on the user's 4578×2688 pane on the Studio Display, and 0 at 120 Hz on the built-in ProMotion display, with 1 idle frame missed in each run. Drawing costs a few milliseconds; the time goes to Rex's side of the pipe. [Re-measured on Rex 1.0.1](#re-measured-on-rex-101) on 2026-12-25, against the server only: it holds, and the slowdown after a pause did not show again. Rex presenting at 120 Hz is very likely supported (its binary uses the ProMotion opt-in API, and input arrives at 120 Hz) but was not measured on screen. Not tried: the app drawing through `rex -S` to another host, and any terminal other than Rex.

Checks: the UI item of [Phase 4](../roadmap.md#phase-4-scale-and-convenience) and [open question 13](../risks.md#open-questions), whose first option is "a native Rust graphical app drawing in a Rex pane through the kitty graphics protocol", after a spike: whether an app can draw that way in a Rex pane, locally and through `rex -S`.

**The spike was throwaway and its code is not in this repository.** It ran on 2026-11-26 in a scratch directory on the Mac (`/Volumes/P7/scratch/kitty-spike/`), with its own Cargo workspace, its result files and a longer research record; none of it is kept here, and the UI, when it is built, starts from this write-up, not from that code. [terminal-browser](https://github.com/zenbu-labs/terminal-browser) (MIT; its Rust engine `pixel/engine/crates/pixel-kitty` and `pixel-terminal`, read at `690f59f2`, 2026-11-25) was the template for the kitty writer, the shared-memory pool, the tile size and the input setup.

## The question

Can a native Rust program, with no browser and no GPU required, draw Muster's UI as pixels in a Rex pane: real charts and a dependency graph, interactive (hover, drag, wheel zoom), on a Retina display, with each change on screen within one display refresh (16.7 ms at 60 Hz, 8.3 ms at 120 Hz) at p99, and the size of pane the user actually works in?

## Environment

| | |
| --- | --- |
| Machine | Apple M3 Pro (5 performance and 6 efficiency cores, 14-core GPU, 18 GB), macOS 27.2.1 |
| Displays | Apple Studio Display, 60 Hz, 2560×1440 points (5120×2880 px); the MacBook Pro's built-in ProMotion display, 120 Hz |
| Rex app | `0.1.0-preview.34` |
| Rex server | `rex 0.1.0-preview.19`, commit `ad5a836c`, built 2026-11-13, API revision 14; libghostty revision `36ec90a07fcb58e3033296c06c82438bf30d2e42` (from `rex terminfo show`). A preview.23 server was staged but not running, and was not measured |
| Toolchain | cargo and rustc 1.99.1 |
| Load | the machine was shared with about 15 other agent sessions |

**These results predate Rex 1.0** (2026-12-03, API revision 31). The Mac's stable `1.0.1` was measured on 2026-12-25, [in a section of its own](#re-measured-on-rex-101); everything else here is preview.19. The Debian PC deliberately stays on the `snapshot` channel (the user's decision), with `1.0.2-snapshot.2940`.

Rex embeds libghostty ([What's Rex](https://www.superlogical.com/rex/docs/what-is-rex)), so its terminal capabilities are taken to be Ghostty's: [Ghostty's features](https://ghostty.org/docs/features) list the kitty graphics protocol, the kitty keyboard protocol and synchronized rendering, and libghostty's C API gives embedders kitty graphics: at the revision Rex builds against it is on by default with a 10 MB image storage limit ([`Terminal.zig`](https://github.com/ghostty-org/ghostty/blob/36ec90a07fcb58e3033296c06c82438bf30d2e42/src/terminal/Terminal.zig)), and the file, temporary-file and shared-memory media are off until the embedder turns each on ([`terminal.h`](https://github.com/ghostty-org/ghostty/blob/36ec90a07fcb58e3033296c06c82438bf30d2e42/include/ghostty/vt/terminal.h)). The protocol itself is [kitty's specification](https://sw.kovidgoyal.net/kitty/graphics-protocol/). The program's output is parsed by Rex's **server** and drawn by Rex's **app**. Apart from render-bench's, every timing below ends at the server: a frame counts as done when the server answers the `CSI 6n` sent after it, which proves it has parsed the frame and read its pixels (shared memory or zlib included), not that the app has drawn them.

## Method

One binary, `spike`, with five subcommands:

- **`probe`** asked the pane what it supports: XTVERSION, DECRQM for 1016 (SGR-Pixels mouse) and 2026 (synchronized output), the kitty keyboard flags, the sizes (`TIOCGWINSZ`, `CSI 14t`, `16t`, `18t`, mode 2048), and each kitty medium with a 1×1 `a=q`.
- **`render-bench`** rendered one fixed scene with four renderers, each in its own process, 200 frames after 20 warm-up. The scene: 200 nodes laid out by rust-sugiyama, 300 Bézier edges, over 200 labels, two charts of 2,000 points each and a text panel, about 1,500 display-list entries. "Dirty" is one dragged node with 12 edges: 5 or 6 tiles of 256 px per frame, each re-rendered with a translate and culling.
  - **A** tiny-skia with cosmic-text; **B** vello_cpu, single-threaded; **C*n*** vello_cpu with *n* threads; **D** vello on the GPU (Metal through wgpu), read back every frame.
- **`transport-bench`** sent the same dragged-node frames to Rex closed-loop (each frame waits for its sync reply), 60 frames per configuration: tiles, frame edits and one full image, each over shared memory (`t=s`), inline zlib (`t=d,o=z`) and a file (`t=f`); and a paced flood to find the ceiling.
- **`demo`** is the interactive app: the scene in a Rex pane, with mouse input through 1003, 1006 and 1016, the kitty keyboard protocol, and the stats in a ratatui text panel. Every input event and frame is logged as JSON lines. Its scripted mode (`demo-bench`) drives a synthetic pointer through four scenarios: idle 5 s (the charts tick at 10 Hz), hover 5 s, drag 6 s and wheel zoom 5 s (8 steps a second), and ignores the real mouse.
- **`input-rate`** measured how often Rex forwards mouse motion.

The work ran in two rounds. **Round 1** built the four renderers, the three transports and the first demo, measured them, and gave the user a demo to try. **Round 2** made every frame fit one refresh at the user's pane size. The worker's own runs used hidden panes sized with `--size 4578x2688`, which time only the server (checked against round 1's visible-pane numbers at 2254×2688: within about 15%, slightly optimistic); `--refresh 120` there is a budget simulated on a 60 Hz display. Each configuration ran three times, interleaved before and after, and the tables give the median of each figure over the three runs, with the worst run's p99.

**The user's runs** close it: the scripted scenarios in a visible, full-screen pane on each display, and two manual sessions of about 9.5 minutes each, dragging, hovering and zooming by hand.

## Results

### What the pane supports (probe)

- **The Mac server accepted every kitty medium:** `t=s`, `t=f`, `t=t`, `t=d` and `t=d,o=z` all answer `OK`. The server unlinks the shared-memory object after reading it and deletes the `t=t` file, so it reads both on its own host. A pane's program runs on its server's host ([What's Rex](https://www.superlogical.com/rex/docs/what-is-rex)), so shared memory should work through `rex -S` if the remote server enables `t=s` as the Mac's does. The spike probed the Mac server only. Debian's server was untested. Only a program on another host than the server whose pane it draws in, such as one run over a plain `ssh`, is limited to inline (`t=d`). What `rex -S` adds is the images' way from the remote server to the Mac, which was not measured. (Corrected 2026-12-08: this said that through `rex -S` only inline can work.)
- **Frame edits** (`a=f,r=1,X=1`) and **composition** (`a=c`) are accepted. `C=1` keeps the cursor still.
- **1016** is supported (DECRQM 2) and turns on; its coordinates are 0-based device pixels (the user's mouse confirmed both). **2026** is supported and costs nothing measurable. **Kitty keyboard flags** pass through (`CSI ?u` → 0, push `CSI >1u` → 1).
- **A new pane starts at the server's default, 80×24 cells and 640×384 px,** in `TIOCGWINSZ` and, for the first ~0.3 s, in `CSI 14t` too. One SIGWINCH arrives within ~0.37 s, and after it every size report agrees (2254×2688 px, cell 14×28 px).
- **The replies prove the server's parse, nothing more.** Idle, `CSI 6n` and `a=q` round-trip in 0.03 ms and DA1 in 0.07–0.1 ms. After a 24 MB shared-memory frame, `CSI 6n` and `a=q` both wait ~21 ms: they queue behind the image's ingestion.

### Renderers

render-bench, ms p50 (CPU ms per frame in brackets):

| | full 1× 1200×900 | dirty 1× | full 2× 2400×1800 | dirty 2× | peak RSS 2× |
| --- | --- | --- | --- | --- | --- |
| A tiny-skia + cosmic-text | 9.9 (10.0) | 4.6 | 21.3 (21.5) | 3.4 | 49 MB |
| B vello_cpu, 1 thread | 3.5 (3.6) | 1.5 | 6.6 (6.7) | 1.0 | 53 MB |
| C vello_cpu ×2 / ×4 / ×5 / ×8 | 1.9 / 1.2 / 1.2 / 1.3 (4.5–7.2) | 0.9–1.4 | 3.5 / 2.4 / 2.3 / 2.1 (7.9–11.6) | 0.8–1.2 | 98–116 MB |
| D vello GPU, single-buffered | 2.8 (1.1) | 1.1 | 2.2 (1.4) | 1.1 | 156 MB |
| D vello GPU, double-buffered | 1.4 (1.1) | 1.1 | 2.2 (1.4) | 1.0 | 179 MB |

At the image the demo draws in the user's 4578×2688 pane (3248×2436), round 2 measured A, B, C5 and D again (120 frames after 15 warm-up):

| ms p50 at 3248×2436 | full frame | dirty region (8.8 tiles) |
| --- | --- | --- |
| A tiny-skia + cosmic-text | 34.0 | 4.13 |
| B vello_cpu, 1 thread | 9.6 | 1.08 |
| C5 vello_cpu, 5 threads | 4.5 | 1.68 |
| D vello GPU | 7.7 | 2.65 |

- **A** is about 3× slower than B for comparable output, and its tiles are not bit-exact with its own full frame (it subdivides clipped curves differently).
- **D**'s tail is GPU execution time, not the readback: at 3248×2436 its render is p50 6.2 / p99 13.1 ms, the readback p50 1.1 / p99 2.6 ms, and double-buffering only moves the wait. Its device and shaders take 776 ms the first time ever (cold Metal shader cache) and 14–42 ms after. It costs about 3× B's memory.
- **Multithreading a small region costs more than it saves** (C5 1.68 against B 1.08 ms), and C5 as the tile renderer gave idle spikes of 55–85 ms. So B renders tiles and C5 renders full frames.
- Every backend's frame is fully opaque, so the premultiplied output equals the straight alpha kitty's `f=32` expects. That holds only while the scene's first item is an opaque full-canvas rectangle.

### Transports

transport-bench at 2254×2688 (a full frame is 24.2 MB of RGBA), a dragged node giving 5 dirty tiles a frame, renderer untimed:

| | ms p50 / p95 | wire per frame | sustainable fps |
| --- | --- | --- | --- |
| tiles, shm | **3.7 / 4.2** | 0.5 KB | 267 |
| tiles, d+z | 4.8 / 5.1 | 127 KB | 210 |
| tiles, file | 4.2 / 5.3 | 0.8 KB | 226 |
| frame edits, shm | 4.1 / 4.9 | 0.4 KB | 233 |
| frame edits, d+z | 5.2 / 5.8 | 127 KB | 191 |
| full image, shm | 24.2 / 25.8 | 0.1 KB (24 MB read by the server) | 41 |
| full image, d+z | 19.2 / 20.2 | 1.07 MB (encode 10.4 ms CPU) | 52 |
| full image, file | 26.6 / 36.4 | 0.2 KB | 36 |

- **The ceiling:** inline uncompressed base64 stops at ~275 MB/s on the wire (~205 MB/s of pixels), shared memory at ~900–1,000 MB/s of pixels. Past it, `write()` blocks (up to ~220 ms) while `TIOCOUTQ` stays at its ~1 KB maximum or at 0, so on macOS the signal that Rex can't keep up is a blocking write and a slow sync reply, not the output queue.
- **Per-image overhead** is ~0.03 ms at the server, about 30 KB at 1.1 GB/s, which agrees with terminal-browser's ~26 KB model for Rex. 256-px tiles beat 384 and 512 at the user's pane size (drag frame 5.8 against 6.3 and 8.6 ms).
- 2026 on or off, and `a=q` against `CSI 6n` as the sync point, made no difference to any row.
- For a full redraw, d+z is about 20% faster than shared memory for flat UI content (22:1 compression), at 10 ms of CPU per 24 MB frame.

### Round 1 against round 2

Hidden pane at 4578×2688, image 3248×2436, frame ms. "Before" is the round-1 demo (B, shared memory, 256-px tiles, the whole frame rendered and diffed); "after" is round 2's defaults ([the chosen design](#the-chosen-design)).

| | budget | scenario | before p50 / p95 / p99 | before missed | after p50 / p95 / p99 (worst run's p99) | after missed |
| --- | --- | --- | --- | --- | --- | --- |
| 60 Hz | 16.7 | idle chart ticks | 29.7 / 34.6 / 36.8 | 100% | 1.4 / 5.1 / 5.3 (7.3) | 0% |
| | | hover | 20.2 / 34.0 / 37.6 | 72% | 2.1 / 11.1 / 13.4 (14.2) | 0% |
| | | drag | 13.8 / 17.4 / 18.3 | 13% | 5.0 / 7.6 / 8.1 (8.8) | 0% |
| | | zoom | 19.1 / 32.1 / 35.2 | 77% | 2.5 / 14.4 / 16.9 (18.6) | 2% |
| | | first frame (whole image) | 50.6 | | 21.6 (streamed in chunks) | |
| 120 Hz, simulated | 8.3 | idle chart ticks | 29.2 / 37.1 / 38.5 | 100% | 1.6 / 3.0 / 3.2 (3.2) | 1.7% |
| | | hover | 20.0 / 32.5 / 33.8 | 100% | 2.1 / 11.3 / 13.0 (13.6) | 17% |
| | | drag | 13.8 / 17.6 / 20.4 | 100% | 4.1 / 5.2 / 5.8 (5.8) | 0.3% |
| | | zoom | 22.4 / 34.1 / 35.0 | 100% | 2.1 / 10.8 / 13.7 (14.6) | 10% |

The user's own round-1 session (4578×2688, visible) gave p50 22.5 / p95 34.2 / p99 41.6 ms with 74% of frames over 16.7 ms, close to the "before" rows. What each round-2 change was worth: damage-driven rendering took the drag render from 9.2 to ~1.0–1.9 ms; ring charts took an idle tick from 9–14 ms of render to a 0.6–2 ms frame; streaming whole-image re-sends in chunks took the first frame from 50.6 to ~20 ms; shaping labels once and scaling them removed 7–14 ms of re-shaping per zoom step; and timestamping on arrival removed our own render time from the measured acknowledgement.

### The user's final runs

Rex server preview.19, a visible full-screen pane, the scripted scenarios with a synthetic pointer. Both runs had 0 loop stalls and 0 reply timeouts. Frame ms:

**120 Hz,** the built-in display (budget 8.3 ms), pane 2478×1764, image 2015×1512:

| scenario | frames | p50 | p95 | p99 | max | missed at 8.3 ms |
| --- | --- | --- | --- | --- | --- | --- |
| idle | 52 | 0.4 | 4.0 | 6.3 | 8.7 | 1 frame (1.9%) |
| hover | 82 | 0.4 | 2.5 | 2.8 | 3.7 | 0 |
| drag | 506 | 2.8 | 3.9 | 4.5 | 6.6 | 0 |
| zoom | 104 | 1.4 | 4.7 | 5.3 | 5.4 | 0 |

**60 Hz,** the Studio Display (budget 16.7 ms), pane 4578×2688, image 3248×2436:

| scenario | frames | p50 | p95 | p99 | max | missed at 16.7 ms | missed at 8.3 ms |
| --- | --- | --- | --- | --- | --- | --- | --- |
| idle | 53 | 0.4 | 7.6 | 9.1 | 19.1 | 1 frame (1.9%) | 5.7% |
| hover | 81 | 0.4 | 3.3 | 3.6 | 4.9 | 0 | 0 |
| drag | 337 | 3.5 | 4.3 | 4.9 | 5.8 | 0 | 0 |
| zoom | 96 | 2.5 | 7.9 | 8.3 | 9.1 | 0 | 1.0% |

The whole-image first frame, reported apart from the rows and streamed in chunks: 18.1 ms for 6.1 MB at 120 Hz, 37.7 ms for 13.8 MB at 60 Hz.

**The manual sessions,** the user dragging, hovering and zooming by hand for about 9.5 minutes on each display:

| display | pane | frames | p50 | p95 | p99 | max | over budget |
| --- | --- | --- | --- | --- | --- | --- | --- |
| built-in, 120 Hz | 2478×1764 | 7,341 | 0.6 | 6.0 | 9.7 | 76.1 | 1.4% over 8.3 ms |
| Studio Display, 60 Hz | 4578×2688 for 97% of frames (resized several times in the first 33 s, from 2436×1708) | 6,753 | 0.6 | 7.0 | 12.2 | 76.3 | 0.5% over 16.7 ms |

These are the spike worker's figures from the logs, over every frame except the whole-image re-sends after a resize or a mode change (the 120 Hz session had 6 resizes and 44 focus events, the 60 Hz one 13 and 39). Counting the re-sends, p99 is 10.1 and 13.0 ms. The orchestrating session's computation from the same logs, by a slightly different method, gave p99 10.6 ms (1.7% over) and 14.1 ms (0.6% over); this document uses the worker's, which states what it excludes. By the worker's figures about one frame in 70 misses at 120 Hz and one in 200 at 60 Hz; by the orchestrating session's, one in 60 and one in 170.

**Mouse rate.** Motion now arrives every 8.3 ms (p50), about 120 events a second, on both screens. Before the Rex app was restarted with the ProMotion display active, with the Studio Display alone, it was ~78 a second, reads 16.2 ms apart. That suggests Rex's app loop, which forwards motion once per tick, runs at 120 Hz. The app's binary (`/Applications/Rex.app/Contents/MacOS/Rex`; checked with `strings` on preview.35, which replaced preview.34 on disk after the runs) also uses the macOS display-link API (`displayLinkWithTarget:selector:`, a `CADisplayLink` from the view or screen), sets `preferredFrameRateRange` and reads `maximumFramesPerSecond`: the standard way an app opts in to ProMotion. Neither proves that it presents at 120 Hz.

### What still misses

On preview.19; the first [did not show again on 1.0.1](#re-measured-on-rex-101), and may have been the machine's rather than Rex's.

- **Rex's server ingests ~3.5× slower after it has idled.** The same 5.3 MB shared-memory frame is acknowledged in 4.5 ms sent back to back, 8.3 ms at 30 fps and 16.6 ms at 8 fps. Sparse updates (one hover, one zoom step) land on a cold server; that is most of the remaining tail and of the run-to-run swing. It looks like macOS running an idle process slowly (an inference from the rate dependence). The fix would be on Rex's side, such as user-interactive QoS for its pty-parsing threads. (Corrected 2026-12-25: `spike`'s own render and encode slowed in the same runs, so it may have been the whole machine.)
- **At 120 Hz in the hidden-pane runs,** hover missed 17% (a high-degree node recolours edges across many tiles, several MB, acknowledged cold) and zoom 10% (the preview's encode and cold acknowledgement, and refinement chunks). The user's visible runs, with a smaller pane, missed none.

## Re-measured on Rex 1.0.1

On 2026-12-25 the same `spike` binary (built 2026-11-26, not rebuilt) ran again on the same Mac (macOS 27.2.1), against Rex server `1.0.1` (commit `fd6318a2`, API revision 31, the same libghostty revision in `rex terminfo show`), and `muster-ui` ran with it for the first time ([GitHub #1002](https://github.com/aacruzgon/muster/issues/1002)). Rex for Mac was 1.0.2, but the panes were hidden, in a scratch session sized through Rex's API, and every time below ends at Rex's server: **these numbers time the server only**, and none says when anything reached the screen. The app did show the scratch session during three runs (the raw logs have its focus and size reports): one paced run at 30 a second, and part of the first two demo runs at 120 Hz. They compare with the hidden-pane rows above, not with the user's visible runs. The built-in 120 Hz display was the only one connected, so the 60 Hz rows were run with `--refresh 60`. The panes were 161×96 cells (177×63 in the run at 30 a second that the app showed), where November's were 80×24, both with the same `--size`. The audit reran the 5.3 MB frame and the demo in 80×24 panes; the two sizes were not compared side by side. Three interleaved rounds; the load average ran from 3 to 16, and the third round, the most loaded, holds all but one of the worst p99s. The pull request's audit then ran the benchmarks again the same day, on a Rex 1.0.1 server with nothing else on it, at a load of 4 to 8; its figures stand beside these as "audit", from one or two runs each. The raw records of both are in this deployment's share folder, under `m-kitty-measure/` and `audit-1032/`.

**The slowdown after a pause did not show again.** The same 5.3 MB shared-memory frame, ms until acknowledged (p50; 1.0.1: the median of three runs, and their range):

| sent | preview.19 | 1.0.1 | audit |
| --- | --- | --- | --- |
| back to back | 4.5 | 6.6 (4.9–9.1) | 4.1, 4.5 |
| 30 a second | 8.3 | 5.2 (4.6–7.8) | 4.2 |
| 8 a second | 16.6 | **5.3 (4.9–7.4)** | 4.2, 4.2 |
| 2 a second | | | 5.5 |

This may not be Rex's doing. In preview.19's run at 8 a second `spike` itself slowed too: its render took 3.7 ms (1.3 back to back) and its encode 1.6 ms (0.5), which a change in Rex would not be expected to cause. On 2026-12-25 neither depended on the rate. One of preview.19's three 120 Hz demo runs already had 1.0.1's hover figures (p99 10.0 ms, 3.7% missed). So the machine probably ran slowly after a pause that day, and it could again. That is not proof: November has one paced run at each rate, and no preview.19 build is left to run beside 1.0.1. Rex's changelog has no entry about it.

**The scripted demo,** hidden pane at 4578×2688, frame ms, p50 / p95 / p99 (worst run's p99), the median of three runs:

| budget | scenario | preview.19 | missed | 1.0.1 | missed (each run) |
| --- | --- | --- | --- | --- | --- |
| 60 Hz | idle | 1.4 / 5.1 / 5.3 (7.3) | 0% | 0.4 / 6.3 / 7.2 (18.4) | 0, 0, 3.8% |
| | hover | 2.1 / 11.1 / 13.4 (14.2) | 0% | 0.6 / 3.9 / 6.3 (45.9) | 0, 0, 2.5% |
| | drag | 5.0 / 7.6 / 8.1 (8.8) | 0% | 3.4 / 4.2 / 5.0 (51.7) | 0, 0, 6.2% |
| | zoom | 2.5 / 14.4 / 16.9 (18.6) | 2% | 2.2 / 8.3 / 9.1 (13.3) | 0, 0, 1.1% |
| 120 Hz | idle | 1.6 / 3.0 / 3.2 (3.2) | 1.7% | 0.5 / 4.2 / 5.1 (5.1) | 1.7, 1.7, 1.7% |
| | hover | 2.1 / 11.3 / 13.0 (13.6) | 17% | 0.6 / 4.5 / 9.4 (10.1) | 0, 3.7, 3.7% |
| | drag | 4.1 / 5.2 / 5.8 (5.8) | 0.3% | 3.7 / 5.0 / 5.6 (13.9) | 0.1, 0, 3.3% |
| | zoom | 2.1 / 10.8 / 13.7 (14.6) | 10% | 2.6 / 5.9 / 8.0 (9.0) | 5.6, 0, 0.9% |

Hover and zoom, the two that missed 120 Hz most in November, when frames after a pause were slow, miss about 4% and 1% in the median run. The audit's run at 120 Hz missed no hover or zoom frame (p99 3.5 and 5.3 ms); its one at 60 Hz had p99s of 3.5 ms for hover and 5.9 ms for zoom, and missed neither. The first frame is not faster: 32.3 ms at 60 Hz (was 21.6). The round-1 demo (`--legacy`) still misses every frame.

**Transports** at 2254×2688, ms p50 / p95 (new: the median of five runs) and wire bytes a frame:

| | preview.19 | 1.0.1 | audit | wire per frame |
| --- | --- | --- | --- | --- |
| tiles, shm | 3.7 / 4.2 | 4.1 / 4.8 | 3.3 / 3.5 | 0.5 KB |
| tiles, d+z | 4.8 / 5.1 | 5.0 / 7.0 | 3.9 / 4.3 | 127 KB |
| frame edits, shm | 4.1 / 4.9 | 4.4 / 5.6 | 3.4 / 3.5 | 0.4 KB |
| full image, shm | 24.2 / 25.8 | 25.4 / 30.9 | 20.2 / 20.5 | 0.1 KB |
| full image, d+z | 19.2 / 20.2 | 21.6 / 23.9 | 18.0 / 19.5 | 1.07 MB |

Level: the three rounds are a little slower than November's, and the audit's quieter run a little faster. Shared memory's ceiling is ~970–1,130 MB/s of pixels (was ~900–1,000), and inline base64's was up to ~236 MB/s on the wire (was ~275), each from one run.

**Raw pixels in a plain file are refused** (`t=f` with `f=32`): `EBADF: a file transmission must be a PNG (f=100)`. preview.19 took them. Temporary files (`t=t`), shared memory and inline still answer `OK`, and `muster-ui` sends only temporary files and inline, so nothing in it breaks. The rest of `probe` is as before.

**A resize to the size a pane already has** reaches its program as an in-band report (mode 2048) and no SIGWINCH; a real change brings both. Rex for Mac 1.0.2 stopped asking for that when you switch back to a tab ("so programs that redraw images no longer slow down your typing", changelog, [Mac 1.0.2](https://www.superlogical.com/rex/changelog#mac-1.0.2)). `muster-ui` gains nothing by it, because it never redrew for one: it compares the reported size with its own and drops a report that matches, which a test now holds.

**`muster-ui`** (the release build of `69094659`, from its own `MUSTER_UI_TRACE`), its images as temporary files, on a scratch `musterd` with 252 tasks, 15 of them claimed, at 4578×2688 (327×96 cells), the median of three runs:

| | frame, p50 | sent | the pane parses it in, p50 |
| --- | --- | --- | --- |
| idle, one frame a second | 9.2 ms | 6.6 KB, 30 of 50 images | 0.6 ms |
| switching screens | 11.3 ms; the key answered after 12.4 ms p50, 26.3 ms p95 | 30 KB, up to 50 images | 0.7 ms |
| a real resize: everything again | 15.2 ms, 59.6 ms after the resize, of which 40 ms wait for a drag to settle | 101 KB, 50 images | 0.5 ms |

- **A fourth run is left out of the table.** At the same size, on a Rex server of its own and at a load of 12.4 (the third run's was 11.6), it was 2 to 3 times slower: 26.4 ms for an idle frame, 28.9 ms for a switch of screens, a key answered after 33.7 ms (p50) and 88.5 ms (p95), and 30.6 ms for a whole redraw. It was run for the server's memory, not as one of the three rounds. The load may explain it, but that was not shown.
- **A typical round trip in another pane is not slowed, but its tail may be.** In the three runs a `CSI 6n` there took 0.11 ms (p50) while the UI redrew everything about 6 times a second, while it idled and switched screens, and with no UI. The p99s were 0.2 to 8.5 ms, the highest with the UI running: idling and switching screens was worse than no UI in two of the three. In the fourth run the medians differed too (0.29, 0.70 and 0.20 ms), and its p99 while idling and switching screens was 15.0 ms, against 2.4 ms with no UI.
- **Memory.** The UI held 58–65 MB resident in the three runs. In the fourth, its Rex server went from 32 to 71 MB resident, and was at 67 MB after the UI quit. Full 24 MB frames sent back to back take a server much higher, to 1.6–1.7 GB of footprint, and more runs add little. It gives most of that back, but not at a steady pace: one server was down to 154 MB 8 seconds after the last run (read off the terminal, not kept in the raw records), while the audit's still held 1,719 MB after 24 seconds and 464 MB after about 5 minutes (also read off the terminal; they are in the audit's comment on the pull request). So the server keeps a backlog of images for a while, and does not appear to leak them.
- **It sends more than the design asks.** 30 of its 50 images change every second, because a lease ring and a claim's timeline are drawn from exact times, while [the design](../ui/DESIGN.md#9-mapping-to-the-pane) has a ring step once a minute. It is cheap here, and not Rex's doing ([GitHub #1031](https://github.com/aacruzgon/muster/issues/1031)).

**Not measured in the app:** the switch between tabs in Rex for Mac itself. It was tried on 2026-12-25 and the app could not be driven from a program: it takes `rex -C CLIENT do` actions only with Remote Control on in its settings, which was off, and `rex window focus` moves the server's active tab, not the app's (the panes it went to stayed at 80×24, with no client as their owner). Ten such switches brought `muster-ui` focus reports, no size report and no whole redraw. That 1.0.2 no longer asks for the size again is the changelog's word; `muster-ui` ignores a resize to the size it has either way, which a test holds. Server 1.1.0, whose output should reach the app about 20% faster, is not installed.

## The chosen design

The demo's defaults at the end of round 2:

- **Rendering.** Only the damaged region is rendered and sent. Dirty tiles render on a pool of single-threaded vello_cpu renderers (B), one per performance core; full redraws use vello_cpu with one thread per performance core (C5 on the M3 Pro, from `sysctl hw.perflevel0.physicalcpu`). tiny-skia (A) and the GPU (D) were measured and rejected.
- **Transport.** 256-px tiles as separate kitty images over POSIX shared memory (`t=s`). An update over 2 MB of pixels, or any update when the program runs on another host than Rex's server (as over a plain `ssh`; not merely because the pane is reached through `rex -S`: corrected 2026-12-08), goes inline as zlib (`t=d,o=z`), compressed in parallel, one task per tile. Every frame is wrapped in synchronized output (2026).
- **Charts.** Live charts are ring images: each tick writes only the new columns with frame edits and slides the source rectangle.
- **Pacing.** At most one frame in flight and at most one frame per refresh, drawn only on change. Frame N+1 renders while N is in flight; the `CSI 6n` reply marks each frame parsed.
- **Budget.** From the refresh rate of the display under the frontmost Rex window (CoreGraphics' window list, then `CGDisplayModeGetRefreshRate`, with CVDisplayLink as the fallback), or `--refresh`; 60 Hz by default and over SSH.
- **Zoom.** Each wheel step shows a quarter-resolution preview (1.3 MB) that Rex scales up (`c=`, `r=`). When the wheel stops (120 ms), the full-resolution tiles stream in under the preview, in budget-sized chunks (6 MB a frame at 60 Hz, 3 MB at 120 Hz), and the preview is deleted.
- **Text.** Labels are shaped once at a reference size and scaled for zoom. The stats are terminal text in the ratatui panel, so they cost no tiles.
- **Threads.** Every thread runs at user-interactive QoS. A dedicated reader thread owns stdin, timestamps input and replies as they arrive.

## Rules learned

- **Exactly one stdin reader.** In the user's first ProMotion run the pane stayed black for 26.9 s, until the mouse moved. ratatui's `Terminal::clear()` asks the backend for the cursor position, and the crossterm backend answers by writing its own `CSI 6n` and reading stdin, racing the app's input thread: it either waited out a 2 s timeout or blocked in `read()` until the next input byte (reproduced in 6 panes: 1 normal, 3 delayed 2 s, 2 hung). The fix is a ratatui backend that never reads the terminal; crossterm is used only for raw mode. Benchmarks with `--size` never hit it, because they skip the resize path.
- **Every wait for a reply is bounded** (an acknowledgement 2 s, `CSI 14t`/`16t`/`18t` 500 ms, DECRQM 300 ms), and every timeout is logged.
- **The clock is never blocked by input or by a reply.** Neither the scene's clock nor a scripted scenario's waits on stdin; loop stalls are logged by phase, and a watchdog catches a hang that never ends.
- **A new pane starts at 80×24.** Until the first SIGWINCH (~0.37 s), every size report is the server's default, so the app waits for it before laying out when the size is 80×24 and 640×384 px.
- **Measure on arrival, and measure the tail.** Replies are timestamped when they arrive, not when the loop reaches them; otherwise pipelining inflates the acknowledgement by the app's own render time. In November a frame after a pause was slow, so the occasional update was the slow one: report p99 and the misses, not the mean. On a shared machine, interleave runs and report the median over the runs and the worst.

## What is not verified

- **Rex presenting at 120 Hz: very likely supported, not measured on screen.** Every number stops at Rex's server; none says when pixels reach the glass. The evidence is indirect: the app's binary uses the ProMotion opt-in API, and mouse motion arrives ~120 times a second ([mouse rate](#the-users-final-runs)). The Metal Performance HUD (`MTL_HUD_ENABLED=1`) appeared and disappeared in Rex's windows, and only idle captures were possible.
- **`rex -S` to another host.** Not run. The app would run on that host, beside its server. Shared memory should work if that server enables `t=s`. Debian's server still needs a probe, and the transfer of images from that server to the Mac still needs measuring. The zlib-inline path, for a program on another host than the server, is built but untested over a connection. No 1.0 release was measured there.
- **Other terminals.** Only Rex was tried. Other terminals support the protocol, so the app isn't tied to Rex ([ADR 0007](../decisions/0007-muster-outside-this-setup.md)), but none was measured.
- **The rest, by eye or not at all:** whether the app redraws only an edited region, tearing between tiles across server and app, `z<0` under text and Unicode placeholders, images through detach and reattach or a second client, and trackpad scroll phases and pinch.

## Crates

As locked in the spike's `Cargo.lock`:

| Crate | Version | Used for |
| --- | --- | --- |
| `vello_cpu` (feature `multithreading`) | 0.4.0 | B and C, the chosen renderer |
| `parley` | 0.13.0 | text layout for B, C and D |
| `vello` and `wgpu` | 0.12.0 and 30.0.2 | D, the GPU renderer, rejected |
| `tiny-skia` and `cosmic-text` | 0.12.0 and 0.19.0 | A, rejected |
| `petgraph` and `rust-sugiyama` | 0.8.3 and 0.4.0 | the graph and its layout |
| `ratatui` | 0.30.2 | the text panel, through a backend that never reads the terminal |
| `crossterm` | 0.29.0 | raw mode only |
| `rustix` (features `shm`, `mm`, `fs`, `termios`, `process`, `stdio`) | 1.1.6 | shared memory, the terminal, sizes |
| `miniz_oxide` | 0.9.1 | zlib, level 1 |
| `base64` | 0.23.1 | inline payloads |
| `rayon` | 1.12.0 | the tile pool and parallel compression |

The kitty escape writer and the input reader (SGR 1006 and 1016, DECRQM, APC and size replies) are hand-written: crossterm 0.29.0 doesn't parse 1016 and turns kitty APC replies into keystrokes, and neither termwiz 0.23.3 nor termion 4.0.6 parses 1016. API notes for these versions: vello_cpu's multithreaded contexts must `flush()` before `render`, and `RenderSettings { num_threads: 0 }` is single-threaded; vello 0.12 and vello_cpu 0.4 share peniko 0.6.1, kurbo 0.13.1 and `FontData`, so one parley layout feeds both; ratatui 0.30's `Cell::set_diff_option(CellDiffOption::Skip)` marks the cells under an image; rust-sugiyama 0.4's `vertex_spacing` is an `f64`.

## If continued

1. **Hover on its own layer:** the highlight (edges and neighbours) on a transparent image above the graph, so hovering a high-degree node re-sends one cheap layer instead of many tiles. It was the biggest 120 Hz miss in the hidden-pane runs.
2. **Smaller chunks at 120 Hz:** smaller zoom previews and refinement chunks when the budget is 8.3 ms.
3. **Presentation:** record Rex with Instruments' Metal System Trace (the display track) to confirm it presents at 120 Hz, since the HUD was unreliable.
4. **Another host:** run the demo in a pane of a remote server, reached through `rex -S <host>`, with shared memory and with zlib inline, and measure what the Mac shows, not only the server's `CSI 6n` replies: when frames reach the screen, and how much crosses the network during a drag.
5. **Rex 1.0: done** on 2026-12-25 ([re-measured on 1.0.1](#re-measured-on-rex-101)): the slowdown after a pause did not show again. The switch between tabs in Rex for Mac was tried and could not be measured in the app. Left: 1.1.0, once it is installed.

## What it means for the design

- **The order stands.** The Rust pane app stays the UI's first option, now validated locally ([Roadmap](../roadmap.md#phase-4-scale-and-convenience)); the AppKit or SwiftUI fallback and the web UI are unchanged.
- **The design above is the app's starting point,** with pacing to a budget from the display's refresh, so if Rex turns out not to present at 120 Hz, the app is no worse than at 60 Hz.
- **Asks to Superlogical.** None is open. Whether the server can stay fast after a pause is no longer asked: the slowdown was not reproduced on 1.0.1 (~5.3 ms for the 5.3 MB frame at 8 a second, where preview.19 took ~16.6 ms), and it may have been the machine's, since `spike` slowed with it ([re-measured](#re-measured-on-rex-101)). The other, whether third-party block types are planned, is answered below. 120 Hz is not asked: the binary already shows the ProMotion opt-in, and only a measurement on screen would add to it. A small note goes with them: a new pane's 80×24 start.
- **Third-party blocks draw a terminal UI only** (corrected 2026-12-25; this said that Rex for Mac draws none, from Rex 1.0's `rex server run --block-dir` and the 1.0.1 app's binary). Rex Server 1.1.0, still in preview, has blocks written as external programs (`rex.plugin`; "a terminal UI (other UI types coming later)"; changelog, [server 1.1.0-preview.1](https://www.superlogical.com/rex/changelog#server-1.1.0-preview.1)) or in Lua (`rex.block_type`, `rex.tui`; "an experimental API"; changelog, [1.1.0-preview.2](https://www.superlogical.com/rex/changelog#server-1.1.0-preview.2)), and Rex for Mac 1.0.2 shows them (changelog, [Mac 1.0.2](https://www.superlogical.com/rex/changelog#mac-1.0.2)). Neither is documented yet, and `--block-dir` is gone (observed in 1.1.0-preview.4's `rex server run --help`). `rex.tui` can show images (same entry), but whether a block can draw kitty graphics as the pane does is unknown. So the design above stands, and the pane stays the UI until 1.1.0 is stable and its block API is documented ([Roadmap](../roadmap.md#phase-4-scale-and-convenience)).
