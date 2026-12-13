// SPDX-License-Identifier: GPL-3.0-or-later
//
// Links GLib, for the main loop inversion in glib_loop.rs.
//
// viewport-web's build script emits these for its own link, and Cargo carries
// the search paths through to dependents but not reliably the library names —
// so a crate that calls GLib itself has to ask for it itself. Without this the
// failure is "DSO missing from command line", which names the symptom and not
// the cause.
//
// The `input-1-28` feature (on by default) also reaches libinput through
// smithay's `input` re-export: `drag_3fg` in udev/libinput.rs calls
// `config_3fg_drag_set_enabled` / `config_3fg_drag_get_default_enabled`,
// which the `input` crate types and input-sys binds only under
// `libinput_1_28` — and those `libinput_device_config_3fg_drag_*` symbols
// exist in the system library only from libinput 1.28 (LIBINPUT_1.28
// version script; absent in the 1.27 headers and earlier). Probing the
// version here turns an undefined-symbol link error on an older distro
// libinput into a build error that names the requirement. The probe is
// metadata-only: input-sys already emits the `-linput` link directive.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var_os("CARGO_FEATURE_INPUT_1_28").is_some() {
        // `atleast_version` delegates the comparison to pkg-config itself,
        // so the version found is reported in the error rather than
        // re-derived here. Metadata is suppressed so this probe adds no
        // second `-linput`/`-L` to the link line.
        pkg_config::Config::new()
            .atleast_version("1.28")
            .cargo_metadata(false)
            .probe("libinput")
            .unwrap_or_else(|e| {
                panic!(
                    "libinput >= 1.28 not found (the default-on `input-1-28` \
                     feature needs `libinput_device_config_3fg_drag_*`, added \
                     in libinput 1.28): {e}"
                )
            });
    }

    if std::env::var_os("CARGO_FEATURE_WPE").is_none() {
        return;
    }

    for dep in ["glib-2.0", "gobject-2.0"] {
        pkg_config::Config::new()
            .probe(dep)
            .unwrap_or_else(|e| panic!("{dep} not found: {e}"));
    }
}
