//! Known-bad inputs for `fuzz/run.sh canary`: an instrument that fails
//! quietly would report a clean campaign.
#![no_main]

use libfuzzer_sys::fuzz_target;

/// 4 GiB, far past the 512 MB limit the canary check sets.
const OOM_BYTES: usize = 4 << 30;

fuzz_target!(|data: &[u8]| {
    if data.starts_with(b"PANIC") {
        panic!("canary: PANIC input");
    }
    if data.starts_with(b"HANG") {
        loop {
            std::hint::black_box(0u8);
        }
    }
    if data.starts_with(b"OOM") {
        let mut v = vec![0u8; OOM_BYTES];
        // Touch every page so the memory is resident, not just reserved.
        for i in (0..v.len()).step_by(4096) {
            v[i] = 1;
        }
        std::hint::black_box(&v);
    }
});
