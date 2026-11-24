//! Prints `TCPROBE OK 4242` when the C function compiled by `build.rs` links and runs.

unsafe extern "C" {
    fn tcprobe_marker() -> i32;
}

fn main() {
    // SAFETY: `tcprobe_marker` is defined in probe.c, takes no arguments and only returns a constant.
    let v = unsafe { tcprobe_marker() };
    println!("TCPROBE OK {v}");
}
