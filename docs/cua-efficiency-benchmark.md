# CUA MCP efficiency benchmark

Date: 2026-12-21 09:08 EST · host: `nixos-server` · kernel: `6.18.68` ·
viewport `0.13.0 (e5e39c68, tree clean)` — `e5e39c68` is `origin/main`
(`66e8be81`, cards 1–6) merged with card 7 `a6e26022` (AT-SPI element
tokens); origin/main now records the identical tree as `bf5b58cb`, which this
branch sits on. Card 8 adds only this report, the harness and docs; no
feature code changed.

This is the committed output of the benchmark harness in
`scripts/bench-cua-mcp.py`. The harness lives in Viewport's `scripts/` rather
than the nixos repo because the headless compositor + private D-Bus/AT-SPI +
GTK4 fixture rig (the same rig as `scripts/cua-driver-interop.sh`) and the
`viewport mcp` bridge being measured are both Viewport's; the Node server is
resolved from the nixos flake's installed `mcp-viewport` package
(`nix build path:<nixos>#mcp-viewport`) and can be pinned with
`MCP_VIEWPORT_NODE_PKG`.

## How it was measured

Command (inside the repository, re-execs itself in `nix develop .#rust`):

```sh
scripts/bench-cua-mcp.py --runs 5
```

Environment used for this table:

- viewport binary: `/srv/git/Viewport/target/debug/viewport` (the shared
  `CARGO_TARGET_DIR` build of `e5e39c68` plus the card 8 harness/docs)
- Node `mcp-viewport` package:
  `/nix/store/0hkskml6v158wigfia1dmiy15jr7qbyi-mcp-viewport-0.1.0`
  (built from nixos `origin/master`; the Node server measured is "today's"
  grims + `viewport msg` per-message server, before the card 5 branch's Node
  quick wins — that branch is not on `origin/master` yet)
- `grim` 1.5.0, `at-spi2-core` 2.62.1, GTK4 fixture compiled with the dev
  shell's `pkg-config gtk4`
- `viewport --headless --width 1280 --height 720` with a private session bus
  (`tests/private-session.conf`), `ATSPI_DBUS_IMPLEMENTATION=dbus-daemon`, and
  `VIEWPORT_SHELL_BIN=/nonexistent`
- each timed run starts a fresh GTK4 fixture window (`CUA_TEST_APP_ID` unique
  per run) laid out at 40,40 480x460, focused with `view.focus` before the
  clock starts; the button and entry coordinates come from the fixture's own
  `BOUNDS button`/`BOUNDS entry` lines (entry click is the field centre)
- the fixture log must show `BUTTON_CLICKED 1` and an `ENTRY_CHANGED` line
  containing `bench`, or the run fails
- for the bridge paths a preflight `capture` (outside the timer) connects the
  lazy control socket, and for AT-SPI waits until the fixture's accessibility
  tree is registered and non-empty
- each path is measured over 5 runs; wall time is the median, spawn counts
  are exact counts from the spy wrappers, and byte counts are decoded from
  the actual MCP responses

The harness writes the same tables plus per-run details to
`results.json` and `report.md` in its `--out` directory (default a temp dir).

## Harness output

Scripted task (identical end state on every path): **capture → click the
"Activate Target" button → type `bench` into the "Value Field" entry →
capture_after**. Headless `viewport --headless --width 1280 --height 720`,
real GTK4 fixture window laid out at 40,40 480x460, fresh fixture per
run, `--runs` iterations per path; wall time is the median of the runs.

Definitions:

- **MCP tool calls**: `tools/call` requests sent over stdio during the scripted task.
- **Bridge round-trips**: MCP `tools/call` round-trips on the persistent `viewport mcp` bridge (0 for Node, which has no bridge).
- **`viewport msg` spawns**: child `viewport msg` processes counted by the spy wrapper on `MCP_VIEWPORT_BIN` / `VIEWPORT_SPAWN_LOG` (and from `sh -c` batches, one per message).
- **`grim` spawns**: child `grim` processes counted by the spy wrapper on `MCP_VIEWPORT_GRIM`/`VIEWPORT_MCP_GRIM`.
- **wall time**: `perf_counter` around the four scripted steps only; server startup, fixture startup and the AT-SPI preflight capture are before the clock.
- **image bytes**: decoded PNG bytes returned as MCP `image` content during the scripted task (text bytes are the UTF-8 JSON/text content).

### Scripted task

| Path | Runs | MCP tool calls | Bridge round-trips | `viewport msg` spawns | `grim` spawns | Total spawns | Wall time (ms, median) | Wall time runs (ms) | Image bytes | Text/JSON bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | ---: | ---: |
| Node `mcp-viewport` (grim + `viewport msg` per message) | 5 | 5 | 0 | 16 | 2 | 18 | 423.0 | 440.9, 421.8, 439.9, 423.1, 412.8 | 62357 | 427 |
| `viewport mcp` bridge (one control socket) | 5 | 5 | 5 | 0 | 0 | 0 | 7.4 | 7.2, 8.3, 7.4, 9.4, 7.3 | 0 | 2308 |
| `viewport mcp` bridge + AT-SPI element tokens | 5 | 4 | 4 | 0 | 0 | 0 | 930.6 | 956.1, 905.0, 930.6, 907.3, 987.4 | 0 | 72738 |

### Screenshot fallback check

One extra `screenshot` tools/call after the timed task (outside the scripted
task), to measure the image size and the `grim` cost the bridge's documented
screenshot fallback pays if a caller wants pixels:

| Path | Image bytes | `grim` spawns | PNG sha256 (first 16 hex) |
| --- | ---: | ---: | --- |
| Node `mcp-viewport` (grim + `viewport msg` per message) | 31753 | 1 | `4d426cd3296ce99e` |
| `viewport mcp` bridge (one control socket) | 31927 | 1 | `f044128ff1431af2` |
| `viewport mcp` bridge + AT-SPI element tokens | 31776 | 1 | `29a508fde9f71ab4` |

### Per-step medians (ms, 5 runs)

| Step | Node | bridge (seat) | bridge + AT-SPI |
| --- | ---: | ---: | ---: |
| capture | 77.6 | 2.3 | 177.5 |
| click button | 58.7 | 1.0 | 575.3 |
| click field / type | 60.6 + 162.4 | 0.7 + 2.2 | 8.9 (type element; no field click) |
| capture_after | 70.3 | 1.4 | 173.5 |

(The per-step medians are computed from the same runs' `step_ms` in
`results.json`; the AT-SPI `click button` figure includes the AX tree
read-back compare that verifies the background `DoAction`.)

### Reading the numbers

- **Spawns**: the Node path spawned **18** child processes (16 `viewport msg`
  + 2 `grim`); the bridge spawned **0** (0 `viewport msg` + 0 `grim`). Fewer
  `viewport msg` spawns: **16 → 0** (factor ∞); total spawns: **18 → 0**
  (factor ∞). This meets the ≥10× fewer-spawns target measured on the
  scripted task.
- **Wall time**: Node **423.0 ms** → bridge **7.4 ms** (median, 5 runs each).
- **Bridge + AT-SPI**: 0 total spawns, 4 bridge round-trips, wall time
  **930.6 ms**. The element rung is the background/occluded path, not a
  faster seat: each `capture` walks the real GTK accessibility tree over the
  session/a11y bus (56 elements on this fixture) and each AX action does
  read-back tree compares, so its measured wall time is higher than the bare
  seat bridge; it trades spawns and foreground focus for verified background
  input.
- **Bytes**: the Node path's two captures return PNG images (62357 bytes
  across the two captures). The bridge's `capture` returns no image bytes
  (structured snapshot JSON; its text/JSON payload is reported above), so
  the scripted task's image bytes are 0; the screenshot fallback check shows
  a single `grim` image costs 31927 bytes and 1 `grim` spawn when pixels are
  requested. With a screenshot on both capture steps substituted, total
  spawns would be Node 18 vs bridge 2 (9.0× fewer total, 16 → 0 `viewport msg`
  spawns).

## Notes and caveats

- The primary scripted task uses each transport's native capture: Node's
  `screenshot` (grim PNG) versus the bridge's structured `capture`
  (`view.query`, window/element tokens, JSON) and `capture since` for
  `capture_after`. That is why the bridge's in-task image bytes are zero and
  why the screenshot fallback is measured separately.
- The Node server measured is the `mcp-viewport` package from nixos
  `origin/master` (the `grim` + spawn-per-message server). The Node quick-wins
  branch from card 5 was not merged to `origin/master` at measurement time
  and is not included in these numbers; it still spawns per message and per
  image.
- The fixture window is focused before the timer (as a user's target window
  would be); the Node path relies on that focus because it has no token or
  focus message, the bridge seat path uses its window token on `type`, and
  the AT-SPI path acts in the background on the element without focusing.
- The per-path screenshot PNG hashes differ because each run uses its own
  fixture title/state; the image sizes are within ~0.5% of each other
  (≈31.8 KB for the 1280x720 desktop).
- The harness fails (non-zero exit) on any validation failure: fixture
  `BUTTON_CLICKED 1`, `ENTRY_CHANGED` containing `bench`, or AX click/type
  `verified: true` and `effect: confirmed` with the expected read-back (and
  the suite's stale-token/refusal coverage remains in `cargo test -p viewport
  --test mcp_atspi`).
