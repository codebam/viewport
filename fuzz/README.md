# ICC parser fuzzing

Standalone [`cargo-fuzz`](https://github.com/rust-fuzz/cargo-fuzz) harness for
the compositor's ICC parser and the `viewport-ipc` request parser. It compiles
`crates/viewport/src/icc.rs` directly so the ICC targets exercise the
production parser without pulling in the compositor's renderer, Wayland, or
system dependencies; the IPC target links `crates/viewport-ipc` by path,
which is deliberately free of those dependencies.

Run from the repository root (a nightly Rust toolchain and `cargo-fuzz` are
required). The repository's ASan shell supplies the matching nightly toolchain
and sanitizer runtime:

```sh
nix develop .#asan --command nix shell nixpkgs#cargo-fuzz --command \
  cargo fuzz run --fuzz-dir fuzz icc-lut -- -max_total_time=120 -timeout=10 -rss_limit_mb=2048
nix develop .#asan --command nix shell nixpkgs#cargo-fuzz --command \
  cargo fuzz run --fuzz-dir fuzz icc-vcgt -- -max_total_time=120 -timeout=10 -rss_limit_mb=2048
nix develop .#asan --command nix shell nixpkgs#cargo-fuzz --command \
  cargo fuzz run --fuzz-dir fuzz ipc-request -- -max_total_time=120 -timeout=10 -rss_limit_mb=2048
```

`ipc-request` feeds arbitrary bytes to `viewport_ipc::parse`
(`crates/viewport-ipc/src/lib.rs`) — the entry point every shell and socket
message passes through — and to the hand-written `view.layout` fast path
(`request::decode_view_layout`). It asserts only what the parser guarantees:
the fast path and `parse` agree on every input, a resolved layout has a
positive extent and a scale in `(0, 1]`, `Debug`-formatting a parsed request
never panics, and an unknown type name echoed back at the sender stays within
its documented cap. Build all three targets with
`cargo fuzz build --fuzz-dir fuzz` (or one at a time by name, e.g.
`cargo fuzz build --fuzz-dir fuzz ipc-request`); bounded runs are 120 seconds
via `-max_total_time=120` as above.

The `icc.rs` and `icc/` symlinks in `fuzz_targets/` put the production module
at the paths rustc's module loader expects. They do not duplicate the parser,
and the fuzz crate adds no dependency to the compositor itself.

The checked-in seeds are minimal profiles derived from the existing parser
unit fixtures: `honest_small_profiles` and the `mft1`/`mft2`/`mBA `/`mAB `/MPE
constructors in `crates/viewport/src/icc/lut_tests.rs`, plus the table and
formula constructors in `crates/viewport/src/icc/vcgt.rs`. The LUT target also
maps several colours after a successful parse; it deliberately does not bake a
33³ cube for every input.

Crash artifacts are written below `fuzz/artifacts/<target>/`; generated
artifacts and corpus growth are intentionally not committed.

## Nightly fuzz runner (`scripts/fuzz-nightly.sh`)

`scripts/fuzz-nightly.sh` is the bounded, self-hosted contract the nixos
timers invoke. It builds every target once, then runs each for a
caller-supplied budget — it never runs unbounded, and it never commits
anything.

```sh
scripts/fuzz-nightly.sh                          # 300s per target (default)
scripts/fuzz-nightly.sh --seconds 120            # 120s per target
scripts/fuzz-nightly.sh --seconds 5 --only ipc-request
scripts/fuzz-nightly.sh --keep-going             # run remaining targets after a failure
```

Inside, the script re-enters `nix develop .#asan` with `cargo-fuzz` from
nixpkgs (the same shape as the manual commands above), runs
`cargo fuzz build --fuzz-dir fuzz` failing fast on build errors, then
runs each selected target with
`-max_total_time=<budget> -timeout=10 -rss_limit_mb=2048` against the
checked-in seeds in `fuzz/corpus/<target>/`. Repo root is resolved from
the script location, so it works from any cwd and from a worktree. A
`flock` guard (one per checkout) refuses a second overlapping run with
exit 2 instead of letting two fuzzers corrupt the shared corpus dirs.

One summary line is printed per target:

```text
fuzz-nightly: target=icc-lut execs=112290 crashes=0 status=ok budget_seconds=5
fuzz-nightly: target=icc-vcgt execs=1014984 crashes=0 status=ok budget_seconds=5
fuzz-nightly: target=ipc-request execs=83435 crashes=0 status=ok budget_seconds=5
```

Exit codes: `0` every selected target ran clean; `1` a target crashed,
timed out, or failed to build (without `--keep-going` the run stops at
the first failing target); `2` usage error, missing toolchain, or the
lock is held by another instance. `execs` is parsed from libFuzzer's
`Done N runs` line (`unknown` only if neither that nor the
`stat::number_of_executed_units` counter appears); `crashes` counts
`crash-*`/`timeout-*`/`oom-*`/`leak-*` artifacts in
`fuzz/artifacts/<target>/`.

Corpus and artifact handling: crash artifacts stay under the
gitignored `fuzz/artifacts/<target>/` — never copied into `corpus/`.
Corpus growth from a run (`fuzz/corpus/<target>/<hash>` files) is left
untracked and gitignored (only `seed-*` files are tracked; see
`fuzz/.gitignore`); a follow-up human triages and promotes seeds by
hand. The script itself never runs `git add`.

## Nightly mutants runner (`scripts/mutants-nightly.sh`)

`scripts/mutants-nightly.sh` runs `cargo-mutants` (27.1.0 in
`devShells.rust`) over exactly the two scopes the pilot proved, inside
`nix develop .#rust`. Mutation testing the whole workspace would take
hours, so the nightly stays scoped and bounded:

```sh
scripts/mutants-nightly.sh                                  # --timeout 60 (default)
scripts/mutants-nightly.sh --timeout 10 --output mutants.out/manual
scripts/mutants-nightly.sh --strict                         # survivors fail the run
```

Scopes, in order:

1. `crates/viewport-ipc/src/geometry.rs` (whole file; pilot: 10 mutants).
2. `crates/viewport-ipc/src/request.rs` filtered to
   `decode_view_layout|config_value_error` (pilot: 20 mutants).

`ViewLayout::resolve` is deliberately not a nightly scope: the pilot
pass over it (10 mutants, 9 caught, 1 unviable, 0 missed) already
pinned everything it found, so re-running it nightly would only
re-prove a clean surface. Each scope runs with `--no-shuffle` and
`--timeout 60` per mutant by default; output defaults to
`mutants.out/nightly` (untracked, never committed; pass `--output DIR`
to choose). The script never runs `cargo clean`, inherits the checkout's own
`target/` (cargo default; an explicit `CARGO_TARGET_DIR` is not overridden),
and takes a per-checkout/output `flock` guard so overlapping invocations
cannot race the same report dir.

One counts line is printed per scope:

```text
mutants-nightly: scope=geometry found=10 caught=9 missed=0 unviable=1 rc=0
mutants-nightly: scope=request-decode-config found=20 caught=19 missed=0 unviable=1 rc=0
```

Counts are line counts of the `caught.txt`/`missed.txt`/`unviable.txt`/
`timeout.txt` phase files in each scope's `mutants.out/` (found is
their sum); the log's `N mutants tested` summary is the fallback.

Exit codes: `0` every scope completed — survivors are the report, not a
gate, because a missed mutant is a finding to triage, not a broken
harness. With `--strict`, any `missed > 0` exits `1` instead. `1` also
covers harness/toolchain failure (cargo-mutants could not run a scope:
any exit code other than its `0`/`2`/`3` outcome codes). `2` is usage
error, missing toolchain, or lock held.
