#![no_main]

use libfuzzer_sys::fuzz_target;
use viewport_ipc::request::{decode_view_layout, Request, ViewLayout};
use viewport_ipc::{Box, ParseError};

/// The longest an echoed unknown-type name may be: `MAX_TYPE_NAME_BYTES`
/// (64, `crates/viewport-ipc/src/lib.rs`) plus the 3-byte `…` suffix the
/// truncation appends.
const MAX_ECHOED_NAME: usize = 64 + '…'.len_utf8();

fn check_layout(layout: &ViewLayout) {
    // `resolve()` drops a degenerate box and clamps the scale into
    // `0.0 < scale <= 1.0` by construction (`request.rs`): a resolved
    // layout that breaks either has found a way past both.
    if let Some(resolved) = layout.resolve(Box::new(0, 0, 800, 600)) {
        assert!(resolved.box_.is_valid());
        assert!(resolved.scale > 0.0 && resolved.scale <= 1.0);
    }
}

fuzz_target!(|data: &[u8]| {
    // The hand-written `view.layout` fast path must agree with the public
    // entry point: `parse` tries it first and returns its value verbatim, so
    // a fast-path hit that `parse` then refuses (or reads differently) is a
    // disagreement between two decoders of the same bytes.
    if let Some(layout) = decode_view_layout(data) {
        match viewport_ipc::parse(data) {
            Ok(Request::ViewLayout(via_parse)) => assert_eq!(via_parse, layout),
            _ => panic!("decode_view_layout accepted bytes parse() did not"),
        }
        check_layout(&layout);
    }

    match viewport_ipc::parse(data) {
        Ok(request) => {
            // The refusal paths in the compositor log a whole request, so
            // its `Debug` (which serialises and redacts secrets) must never
            // panic on a value the parser produced.
            std::hint::black_box(format!("{request:?}").len());
            if let Request::ViewLayout(layout) = &request {
                check_layout(layout);
            }
        }
        Err(error) => {
            // An unknown type is named back at the sender, in the error
            // event and the log — the name is capped before it is stored.
            std::hint::black_box(error.to_event());
            if let ParseError::UnknownType { name } = &error {
                assert!(name.len() <= MAX_ECHOED_NAME);
            }
        }
    }
});
