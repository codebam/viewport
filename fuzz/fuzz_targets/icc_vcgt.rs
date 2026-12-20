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
use icc::vcgt;

fuzz_target!(|data: &[u8]| {
    if let Some(ramp) = vcgt(data) {
        std::hint::black_box((ramp.red, ramp.green, ramp.blue));
    }
});
