# Worktrees and build directories

A git worktree is a second working tree for the same repository:
`git worktree add .worktrees/<task> <commit>` checks out a branch beside the
main checkout, and parallel workers each get one. They share the object store
and nothing else, which is what you want — except that cargo's build directory
is per checkout by default, and pointing several checkouts at one `target/`
makes them run each other's binaries without saying so.

## The rule

One target directory per checkout, which is what cargo does when
`CARGO_TARGET_DIR` is unset: `<checkout>/target`, already ignored by
`.gitignore` (`/target`). The rule is therefore the absence of an override —
do not export `CARGO_TARGET_DIR` across checkouts, and do not use
`/home/codebam/git/viewport/target` from inside `.worktrees/*`.

If a task body, script or note tells you to export the main checkout's
`target/` before running cargo in a worktree, that instruction is older than
this rule and is the bug: ignore it.

`scripts/cargo-worktree` enforces it. It runs cargo with `CARGO_TARGET_DIR` set
to the checkout it was invoked from, and exits 2 when an inherited value points
outside that checkout:

```sh
nix develop /home/codebam/git/viewport#rust --command \
    scripts/cargo-worktree test -p viewport-shell-bridge
```

(The flake path is the main checkout's on purpose: `nix develop .#rust` from
inside a linked worktree fails, because nix tries to fetch the worktree itself
as a `git+file://` input.)

## Why a shared directory breaks

Cargo gives a workspace member an artifact name that is stable across
checkouts, deliberately: a package's path is hashed relative to the workspace
root, so the crate does not get a new `-C metadata` hash just because the
repository moved. In every checkout of this commit graph,
`viewport-shell-bridge`'s test binary is
`target/debug/deps/viewport_shell_bridge-bc8e543b16ddcfee`, and its dep-info
names `crates/viewport-shell-bridge/src/lib.rs` — also relative to the
workspace root.

That is harmless while each checkout has its own target directory, because the
two binaries are different files in different directories. With one shared
directory there is a single file, and cargo decides whether to reuse it by
mtime: if the artifact is newer than every source file, the unit is fresh.
A sibling checkout's build is newer than this checkout's sources, so this
checkout's next run is "fresh" and executes the sibling's binary. The exit
status is 0 and the test count is whatever the other branch has.

## Measured, 2026-12-12

Two checkouts, both `cargo test -p viewport-shell-bridge --lib`:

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

## What it costs

A test build of `viewport-shell-bridge` and its 42 dependencies came to 270 MB
and about 35 s from a warm registry cache; a full workspace build is multiple
GB. Keeping the per-task directory *inside* the main checkout (`target-t_<task>`,
as some runs have) isolates the builds too, but it is not ignored: it shows up
as an untracked directory in the main checkout's `git status` and it outlives
the worktree it belonged to. Six of those on this machine came to 50 GB.
`<worktree>/target` has neither problem — `/target` is ignored, and removing
the worktree removes the cache.

Worktrees are meant to be short-lived, so the directory goes when the worktree
does:

```sh
git worktree remove .worktrees/<task>    # target/ is ignored, so this just works
```

That deletes the directory recursively, `target/` included; a non-ignored
untracked file is what makes git ask for `--force`, which deletes it too. If
the worktree stays and only the cache should go, `rm -rf .worktrees/<task>/target`
and the next run rebuilds it.

## A target directory shared on purpose

There is one legitimate use: a single checkout, rebuilt repeatedly, can keep a
warm `target/` — that is the default and needs no configuration. Sharing dep
artifacts between *checkouts* needs a content-addressed cache (sccache or
similar), not a shared directory; cargo's mtime freshness cannot tell two
checkouts apart, which is exactly the failure above.
