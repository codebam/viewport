# Worktrees and build directories

A git worktree is a second working tree for the same repository:
`git worktree add .worktrees/<task> <commit>` checks out a branch beside the
main checkout, and parallel workers each get one. They share the object store
and nothing else — except the build directory, which they share on purpose.

## The rule

Every checkout — the main one and every worktree — builds into the one
`target/` named by `CARGO_TARGET_DIR` in the environment, which on the build
server is the main checkout's `target/`. Do not unset it, do
not pass `--target-dir`, and do not create `<worktree>/target`: a per-checkout
directory is a second copy of every dependency in the workspace, multiple
gigabytes each, and filling the disk is how building stops being possible at
all. `AGENTS.md` carries the same rule for agents.

Cargo takes a lock on the build directory, so two checkouts building at once is
serialised rather than corrupted. On "Blocking waiting for file lock on build
directory", wait and retry the same command; do not give one checkout a private
directory to get around the wait.

## Why sharing is a risk, and what makes it acceptable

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
status is 0 and the test count is whatever the other branch has. That is the
cost of the shared directory, and it is paid deliberately: the merge train
re-gates the merged tree in the main checkout, so a stale binary that one run
reported green is caught before it lands (see [The backstop](#the-backstop)).
Cargo's own file lock keeps concurrent builds correct; it is freshness across
checkouts, not corruption, that the measurement below is about.

## Measured, 2026-12-12

Two checkouts, both `cargo test -p viewport-shell-bridge --lib`, the same runs
measured against a shared `target/` and against one per checkout:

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

The measurement above is why a per-checkout directory is the intuitive answer,
and it is not the one in force: every copy is another full dependency set on
the same disk (see [What it costs](#what-it-costs)), so the shared directory
stays and the staleness it allows is handled by never treating one worktree's
green as the gate. The merge train builds and tests the *merged* tree in the
main checkout, from its own sources, so an artifact cross-run by a sibling
checkout is caught there rather than landing. `AGENTS.md` names the same
backstop. Treat a green run in a worktree as provisional and that re-gate as
the correctness check.

## `scripts/cargo-worktree`

`scripts/cargo-worktree` runs cargo with `CARGO_TARGET_DIR` set to the checkout
it was invoked from, and exits 2 when an inherited value points outside that
checkout:

```sh
nix develop /home/codebam/git/viewport#rust --command \
    scripts/cargo-worktree test -p viewport-shell-bridge
```

(The flake path is the main checkout's on purpose: `nix develop .#rust` from
inside a linked worktree fails, because nix tries to fetch the worktree itself
as a `git+file://` input.)

It is there for a checkout that must not share — a runner with its own disk,
where the private directory is the point rather than a duplicate. It is not for
parallel work on the build server: `AGENTS.md` says never to run it there, since
a private directory per worktree is a full dependency copy each.

## What it costs

A test build of `viewport-shell-bridge` and its 42 dependencies came to 270 MB
and about 35 s from a warm registry cache; a full workspace build is multiple
GB. Those are per directory, so a per-checkout copy multiplies them by the
number of worktrees in flight: `target-t_<task>` directories left in the main
checkout by earlier runs came to 50 GB across six of them, and they were not
ignored by git either. One shared directory holds one copy, and every checkout
reuses it.

## Removing a worktree

```sh
git worktree remove .worktrees/<task>
```

There is no build cache inside the worktree to clean up — it lives in the
shared directory, and removing the worktree leaves it alone for the next
checkout to reuse. `git worktree remove` refuses when the worktree has
non-ignored untracked files, which `--force` deletes along with the tree.
