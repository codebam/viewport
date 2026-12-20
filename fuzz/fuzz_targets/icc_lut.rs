#![no_main]

use libfuzzer_sys::fuzz_target;

mod gamma {
    #[allow(dead_code)]
    pub struct Ramp {
        pub red: Vec<u16>,
        pub green: Vec<u16>,
        pub blue: Vec<u16>,
    }
}

// Each target uses only part of the production ICC module.
#[allow(dead_code, unused_imports)]
mod icc;
use icc::ParsedTransform;

fuzz_target!(|data: &[u8]| {
    // Parsing includes tag-directory lookup and every LUT representation and
    // direction. Mapping a few points also exercises the parsed pipelines
    // without paying for a full 33^3 cube bake on every fuzz iteration.
    if let Some(transform) = ParsedTransform::for_profile(data) {
        for colour in [
            [0.0, 0.0, 0.0],
            [0.2, 0.4, 0.6],
            [0.5, 0.5, 0.5],
            [1.0, 1.0, 1.0],
        ] {
            std::hint::black_box(transform.map(colour));
        }
    }
});
