# ICC parser fuzzing

Standalone [`cargo-fuzz`](https://github.com/rust-fuzz/cargo-fuzz) harness for
the compositor's ICC parser. It compiles `crates/viewport/src/icc.rs` directly
so the fuzz targets exercise the production parser without pulling in the
compositor's renderer, Wayland, or system dependencies.

Run from the repository root (a nightly Rust toolchain and `cargo-fuzz` are
required). The repository's ASan shell supplies the matching nightly toolchain
and sanitizer runtime:

```sh
nix develop .#asan --command nix shell nixpkgs#cargo-fuzz --command \
  cargo fuzz run --fuzz-dir fuzz icc-lut -- -max_total_time=120 -timeout=10 -rss_limit_mb=2048
nix develop .#asan --command nix shell nixpkgs#cargo-fuzz --command \
  cargo fuzz run --fuzz-dir fuzz icc-vcgt -- -max_total_time=120 -timeout=10 -rss_limit_mb=2048
```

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
