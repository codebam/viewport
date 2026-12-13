// SPDX-License-Identifier: MIT
//
// `view.layout` carries no heap: an id, four coordinates and a few extras that
// all fit in a few dozen bytes of stack. Decoding one through the tagged
// `Request` enum used to cost three allocations anyway — serde's internally
// tagged enums collect the whole object into a `Content` tree before the
// variant sees a field of it, and `#[serde(flatten)]` collects it again — and
// the shell sends one of these per window per frame while a layout is moving.
//
// This pins the message to zero allocations, because that is the point of the
// one-pass decode in `request.rs` and nothing else in the test suite would
// notice a `Vec` reappearing on that path.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;

thread_local! {
    /// Per thread, so a test running in parallel cannot land in the middle of
    /// a count. A `const` initialiser keeps the first allocation from having
    /// to initialise the counter it is about to increment.
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.with(|count| count.set(count.get() + 1));
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.with(|count| count.set(count.get() + 1));
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn allocations_during(f: impl FnOnce()) -> usize {
    let before = ALLOCATIONS.with(Cell::get);
    f();
    ALLOCATIONS.with(Cell::get) - before
}

#[test]
fn a_layout_message_is_decoded_without_allocating() {
    // The tiled window, which is every window most of the time...
    let tiled = r#"{"type":"view.layout","id":3,"x":10,"y":20,"width":800,"height":600}"#;
    // ...and one with everything the message can carry.
    let full = r#"{"type":"view.layout","id":3,"x":10,"y":20,"width":800,"height":600,"scale":0.5,"clip":{"height":40},"frame":{"x":0,"y":0,"width":804,"height":604},"floating":true,"square":true}"#;

    // Warm up: the first call is the one that may touch a lazily initialised
    // table inside serde or the allocator itself.
    for raw in [tiled, full] {
        assert!(viewport_ipc::parse(raw.as_bytes()).is_ok(), "{raw}");
    }

    for raw in [tiled, full] {
        let mut parsed = None;
        let count = allocations_during(|| parsed = Some(viewport_ipc::parse(raw.as_bytes())));
        assert!(parsed.expect("parse ran").is_ok(), "{raw}");
        assert_eq!(count, 0, "{raw} allocated {count} times");
    }
}
