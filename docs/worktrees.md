# Worktrees and build directories

A git worktree is a second working tree for the same repository:
`git worktree add .worktrees/<task> <commit>` checks out a branch beside the
main checkout, and parallel workers each get one. They share the object store
and nothing else — each checkout has its own build directory.

## The rule

Every checkout — the main one and every worktree — builds into its own
`target/`, cargo's default. `.gitignore` already covers `/target`, so a
worktree's build directory stays out of the commit. Never share
`CARGO_TARGET_DIR` between the main checkout and a worktree, or between two
worktrees: a shared target is not a cache, it is a collision waiting for a
freshness check (see [Why sharing is a risk](#why-sharing-is-a-risk)).

Cargo takes a lock on its build directory. On "Blocking waiting for file lock
on build directory", another cargo process is using this same checkout's
`target/`; wait and retry the same command rather than pointing at another
checkout's directory to get around the wait. `AGENTS.md` carries the same rule
for agents.

On the Hermes hosts this is the configuration: the gateway exports no
`CARGO_TARGET_DIR`, `RUSTC_WRAPPER` is `viewport-sccache-rustc` (which exports
`SCCACHE_BASEDIRS="$root:${CARGO_HOME:-$HOME/.cargo}:$HOME"` per invocation so
sccache reuses cross-worktree compiles), and `CARGO_INCREMENTAL=0` keeps worker
compiles cacheable and avoids multi-GB incremental dirs. `hermes-sweep-targets`
runs daily and `disk-guard.py` (which skips worktrees with live `cargo`/`rustc`
processes) reclaims stale worktree targets.

## Why sharing is a risk

Cargo gives a workspace member an artifact name that is stable across
checkouts, deliberately: a package's path is hashed relative to the workspace
root, so the crate does not get a new `-C metadata` hash just because the
repository moved. In every checkout of this commit graph,
`viewport-shell-bridge`'s test binary is
`target/debug/deps/viewport_shell_bridge-bc8e543b16ddcfee`, and its dep-info
names `crates/viewport-shell-bridge/src/lib.rs` — also relative to the
workspace root.

With one shared directory there is a single file, and cargo decides whether to
reuse it by mtime: if the artifact is newer than every source file, the unit is
fresh. A sibling checkout's build is newer than this checkout's sources, so
this checkout's next run is "fresh" and executes the sibling's binary. The exit
status is 0 and the test count is whatever the other branch has. Cargo's own
file lock keeps concurrent builds correct; it is freshness across checkouts,
not corruption, that the measurement below is about.

That is not only a test-count curiosity. On 2026-12-23 `.worktrees/t_47fba980`
built an uncommitted `viewport-ipc` `Request::SessionLockQuery` variant into
the shared target's `libviewport_ipc-9f3fc345aae9d1e1`; the main checkout then
linked it against its clean `apply.rs` and failed with `E0004 non-exhaustive
patterns: viewport_ipc::Request::SessionLockQuery not covered` at
`apply.rs:339`. A clean `.worktrees/t_d4f7618c` reproduced it. The shared
target had been poisoning the merge-train gate, so it was retired in favour of
per-checkout `target/` directories.

## Measured, 2026-12-12

At the time the shared target was still in force. Two checkouts, both
`cargo test -p viewport-shell-bridge --lib`, the same runs measured against a
shared `target/` and against one per checkout:

| checkout | `#[test]` in source | shared `target/` | own `target/` |
| --- | --- | --- | --- |
| `.worktrees/t_0954123d` (`f6a0bf4`, shell-bridge queue fix) | 57 | 49, then **48**, exit 0 | 57, cargo says `Fresh` |
| `.worktrees/t_e06e71b1-b` (`17359ea`, main) | 48 | 48, rewrote the binary | 48, cargo says `Fresh` |

The sequence with the shared directory:

1. `t_0954123d` ran: 49 tests. Its source has 57; the directory already held
   someone else's build.
2. `t_e06e71b1-b` ran: 48 tests. Same file name
   (`viewport_shell_bridge-bc8e543b16ddcfee`), sha256 changed from
   `9d60ce81…` to `299e92e1…`.
3. `t_0954123d` ran again, nothing touched: **48 tests, exit 0**. It executed
   the binary step 2 wrote.
4. `touch crates/viewport-shell-bridge/src/cdp.rs`, run again: recompiled,
   57 tests.

With `CARGO_TARGET_DIR=$PWD/target` in each checkout, the same three runs in
the same order reported 57, 48, 57, each told `Fresh`, with no `touch` and no
recompile: `2e3be15e…` in the first checkout's directory, `299e92e1…` in the
second's. The file name is still identical in both, which is the point — the
name is checkout-independent, so only the directory separates them.

To reproduce, pick two commits that differ in test count in one crate, build
the same crate in both with one shared `CARGO_TARGET_DIR`, and compare
`running N tests` with each checkout's `#[test]` count.

## The backstop

The merge train builds and tests the *merged* tree in the main checkout. With
per-checkout `target/` that gate builds from its own sources and its own
artifacts, so it is the correctness check: treat a green run in a worktree as
provisional and let the merge train confirm it. Sharing the directory defeats
that role — the main checkout can link a sibling's rlib against clean sources
(the 2026-12-23 `E0004`) or run a sibling's binary as fresh — so never point
the merge train or any other checkout at a shared target. `AGENTS.md` names
the same rule.

## `scripts/cargo-worktree`

`scripts/cargo-worktree` is an optional wrapper: it runs cargo with
`CARGO_TARGET_DIR` set to the checkout it was invoked from, and exits 2 when an
inherited value, a `--target-dir`, or `--config build.target-dir=...` points
outside that checkout:

```sh
nix develop /home/codebam/git/viewport#rust --command \
    scripts/cargo-worktree test -p viewport-shell-bridge
```

(The flake path is the main checkout's on purpose: `nix develop .#rust` from
inside a linked worktree fails, because nix tries to fetch the worktree itself
as a `git+file://` input.)

Workers do not need to run it — cargo's default is already this checkout's
`target/`. It is useful for a shell or script that may carry an inherited
`CARGO_TARGET_DIR`, or on a runner that wants the refusal enforced;
`CARGO_WORKTREE_ALLOW_SHARED=1` overrides the check deliberately.

## What it costs

Per-checkout directories multiply disk use. A test build of
`viewport-shell-bridge` and its 42 dependencies came to 270 MB and about 35 s
from a warm registry cache; a full workspace build is multiple GB. Earlier
`target-t_<task>` directories left in the main checkout by per-checkout runs
came to 50 GB across six of them, and they were not ignored by git either;
today's per-checkout `target/` is gitignored, and the host reclaims stale
worktree targets with `hermes-sweep-targets` (daily) and `disk-guard.py`
(which skips worktrees with live `cargo`/`rustc` processes). Cross-worktree
compile reuse comes from the host's sccache `RUSTC_WRAPPER`
(`viewport-sccache-rustc`) rather than from sharing a target directory, and
`CARGO_INCREMENTAL=0` keeps worker target dirs smaller and cacheable.

## Removing a worktree

```sh
git worktree remove .worktrees/<task>
```

The worktree's `target/` is gitignored and lives inside the worktree, so it
normally goes away with the tree; if git refuses because of build leftovers,
remove `.worktrees/<task>/target` first or pass `--force`, which deletes the
tree. `git worktree remove` refuses when the worktree has non-ignored untracked
files, which `--force` deletes along with the tree. The host's
`hermes-sweep-targets` and `disk-guard.py` also reclaim stale worktree targets.
