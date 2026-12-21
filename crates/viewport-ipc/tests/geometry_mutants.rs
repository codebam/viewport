// SPDX-License-Identifier: MIT
//
// Regression tests pinned by a bounded cargo-mutants pilot
// (`cargo mutants -p viewport-ipc`, geometry.rs + the layout/config-value
// logic in request.rs; see mutants.out/ in the worktree, not committed).
// Each test below names the surviving mutant it kills: before the test
// existed the mutant passed the whole suite, after it the suite fails
// under the mutant and passes on real code.
//
// The pilot found three survivors worth pinning:
//
//   1. geometry.rs:35:39 `height > 0` -> `height >= 0` in `Box::is_valid`.
//      The existing unit test rejected a zero *width* and a negative
//      *height* but never a zero height, so a zero-height box read as
//      valid and `ViewLayout::resolve` would commit it instead of
//      dropping the layout, as the C build does.
//   2. request.rs:2343:51 `depth + 1` -> `depth * 1` in the object arm of
//      `config_value_error`'s depth walk. Object fields never advanced
//      the depth, so a value nested purely through objects past
//      `MAX_CONFIG_VALUE_DEPTH` was accepted.
//   3. request.rs:2341:13 deleting the object arm of that same walk.
//      Objects were never descended into at all, with the same effect:
//      depth through objects was unbounded. (Killed by the same test as
//      2; the two mutants are equivalent for every input — deleting the
//      arm leaves object children at depth 0, `depth * 1` leaves them at
//      their parent's depth, and over-cap nesting needs the counter to
//      advance per level either way.)
//
// Survivor 1 needs no new file — it is a one-line boundary case added to
// the `degenerate_box_is_rejected` unit test in geometry.rs, which this
// file does not duplicate. The two config-value tests live here.

use viewport_ipc::parse;
use viewport_ipc::request::{config_value_error, MAX_CONFIG_VALUE_DEPTH};

/// A value nested `levels` deep through objects alone: `{"a":{"a":…1…}}`.
/// The existing depth tests (`retained_config_values_over_the_cap_are_parse_errors`
/// in request/tests.rs) nest through arrays only, which is why mutants 2
/// and 3 survived: nothing ever asked the walk to count an object level.
fn object_nested(levels: usize) -> serde_json::Value {
    let mut value = serde_json::json!(1);
    for _ in 0..levels {
        value = serde_json::json!({ "a": value });
    }
    value
}

#[test]
fn config_value_nested_through_objects_past_the_depth_cap_is_refused() {
    // One level over the cap, all of it objects: refused, with the depth
    // message the array case already pins.
    let over = object_nested(MAX_CONFIG_VALUE_DEPTH + 1);
    let message = config_value_error(&over)
        .expect("a value nested past MAX_CONFIG_VALUE_DEPTH through objects must be refused");
    assert!(message.contains("nested deeper"), "{message}");

    // The same bound on the wire, through a retained config setter: the
    // parse refuses the message rather than retaining the value.
    let wire = format!(
        r#"{{"type":"config.rules","value":{}}}"#,
        serde_json::to_string(&over).unwrap()
    );
    let error = parse(wire.as_bytes()).unwrap_err();
    let viewport_ipc::ParseError::BadBody { name, message } = error else {
        panic!("over-deep object rules should be a bad body, not {error:?}");
    };
    assert_eq!(name, "config.rules");
    assert!(message.contains("nested deeper"), "{message}");
}

#[test]
fn config_value_nested_through_objects_at_the_depth_cap_still_parses() {
    // Exactly at the cap parses (the counter must advance, but not by
    // more than one per level), and a mixed array/object nesting counts
    // every level of either kind.
    let at_cap = object_nested(MAX_CONFIG_VALUE_DEPTH);
    assert_eq!(
        config_value_error(&at_cap),
        None,
        "a value nested exactly MAX_CONFIG_VALUE_DEPTH deep through objects must parse"
    );

    // Alternating containers: 33 levels of {"a":[ … ]} pairs is 66 deep.
    let mut mixed = serde_json::json!(1);
    for _ in 0..(MAX_CONFIG_VALUE_DEPTH + 1) {
        mixed = serde_json::json!({ "a": [mixed] });
    }
    let message = config_value_error(&mixed)
        .expect("mixed array/object nesting past the cap must be refused");
    assert!(message.contains("nested deeper"), "{message}");
}
