//! Registry-liveness lock placements on Windows (P3 follow-up, r5 step 1).
//!
//! Three placements, each tested with a holder process and separate probe
//! processes:
//!
//! * **A** today's protocol: an exclusive `LockFileEx` over the whole entry file.
//! * **B** an exclusive lock on one byte at offset 2^62 of the entry file itself.
//! * **C** a sidecar `<entry>.lock` locked whole; the entry file is not locked.
//!
//! Roles (separate processes):
//!
//! * `hold <entry> <A|B|C> [--direct] [--hold-ms N]`: writes the entry (temp file
//!   and rename into place while holding the lock, unless `--direct`: written in
//!   place before the lock), takes the lock, prints `READY <pid>`, then sleeps
//!   `N` ms (0 or absent: until killed) and exits normally.
//! * `probe <entry> <A|B|C>`: one reader's view, printed as
//!   `key=value` pairs on one line.
//! * `run <dir> <A|B|C>`: the driver; runs the five cases with raw numbers.

#[cfg(windows)]
mod imp;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    imp::main()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("lockprobe measures Windows byte-range locks; run it on Windows");
    std::process::ExitCode::from(2)
}
