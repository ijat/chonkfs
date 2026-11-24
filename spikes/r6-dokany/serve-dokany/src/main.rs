//! r6 spike, the Dokany column: serve a chonkfs image through Dokany 2.3.1.
//!
//! `serve-dokany <image> <mountpoint> [--mapping v1|v2] [--name-cap <units>] [--sample-live-ms <n>] [--ro]
//! [--stop-event <name>] [--mount-form letter|mm|session|dir] [--timeout-ms <n>] [--trace]`
//!
//! `<mountpoint>` is a drive letter (`X:`) or, with `--mount-form dir`, an existing empty directory on NTFS.
//! Prints `READY ...` once mounted; ends on the stop event, Ctrl+C / Ctrl+Break, or when the volume is
//! removed from outside (`STOPPING (unmounted)`). Exit 0 only when the image closed cleanly.
//! Exit codes: 2 usage or DLL load, 3 image open, 4 mount, 5 close.

#[cfg(windows)]
mod glue;

#[cfg(not(windows))]
fn main() {
    eprintln!("serve-dokany drives Dokany; run it on Windows");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    win::main()
}

#[cfg(windows)]
mod win {
    use std::ffi::{CStr, c_char, c_void};
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::sync::Arc;
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Duration;

    use chonkfs_vfs::Filesystem;
    use mapping::{Mapper, Options, Sampler};

    /// No r5 baseline for Dokany: v1 advertises the same 255 units v2 does by default (README row W1).
    const V1_MAX_COMPONENT: u32 = 255;

    // The values of `DS_FORM_*` in csrc/dshim.h.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Form {
        Letter = 0,
        Mm = 1,
        Session = 2,
        Dir = 3,
    }

    impl Form {
        fn parse(s: &str) -> Option<Self> {
            match s {
                "letter" => Some(Self::Letter),
                "mm" => Some(Self::Mm),
                "session" => Some(Self::Session),
                "dir" => Some(Self::Dir),
                _ => None,
            }
        }

        fn as_str(self) -> &'static str {
            match self {
                Self::Letter => "letter",
                Self::Mm => "mm",
                Self::Session => "session",
                Self::Dir => "dir",
            }
        }
    }

    #[repr(C)]
    struct DShim {
        _private: [u8; 0],
    }

    unsafe extern "C" {
        fn ds_load(out: *mut u16, cap: u32, count: *mut u32) -> u32;
        fn ds_mount(
            rs_ctx: *mut c_void,
            mountpoint: *const u16,
            form: i32,
            case_sensitive: i32,
            read_only: i32,
            max_component: u32,
            timeout_ms: u32,
            stop_event: *const u16,
            out: *mut *mut DShim,
        ) -> i32;
        fn ds_wait(s: *mut DShim) -> i32;
        fn ds_stop(s: *mut DShim);
        fn ds_code_name(code: i32) -> *const c_char;
    }

    struct Args {
        image: PathBuf,
        mountpoint: String,
        opts: Options,
        form: Form,
        timeout_ms: u32,
    }

    fn parse() -> Option<Args> {
        let mut it = std::env::args().skip(1);
        let image = PathBuf::from(it.next()?);
        let mountpoint = it.next()?;
        let mut a = Args { image, mountpoint, opts: Options::default(), form: Form::Letter, timeout_ms: 0 };
        while let Some(flag) = it.next() {
            if a.opts.take(&flag, &mut it).map_err(|e| eprintln!("serve-dokany: {e}")).ok()? {
                continue;
            }
            match flag.as_str() {
                "--mount-form" => a.form = Form::parse(&it.next()?)?,
                "--timeout-ms" => a.timeout_ms = it.next()?.parse().ok()?,
                _ => return None,
            }
        }
        a.opts.validate().map_err(|e| eprintln!("serve-dokany: {e}")).ok()?;
        Some(a)
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn from_wide(buf: &[u16]) -> String {
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..n])
    }

    pub fn main() -> ExitCode {
        let Some(args) = parse() else {
            eprintln!(
                "usage: serve-dokany <image> <mountpoint> [--mapping v1|v2] [--name-cap <units>] [--sample-live-ms <n>] [--ro] [--stop-event <name>] [--mount-form letter|mm|session|dir] [--timeout-ms <n>] [--trace]"
            );
            return ExitCode::from(2);
        };
        match run(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err((code, msg)) => {
                eprintln!("serve-dokany: {msg}");
                ExitCode::from(code)
            }
        }
    }

    fn run(args: &Args) -> Result<(), (u8, String)> {
        // D9: load dokan2.dll from System32 only, before any Dokany call; fail closed.
        let mut dll = [0u16; 520];
        let mut modules = 0u32;
        // SAFETY: a writable buffer of `cap` units and a valid out-pointer.
        let rc = unsafe { ds_load(dll.as_mut_ptr(), dll.len() as u32, &mut modules) };
        if rc != 0 {
            return Err((2, format!("can't load dokan2.dll from System32 only (win32 error {rc}, {modules} module(s) of that name); not mounting")));
        }
        println!("DLL loaded: {}", from_wide(&dll));

        let volume = mapping::open_image(&args.image, !args.opts.ro).map_err(|e| (e.code, e.message))?;
        let props = volume.properties();

        let name_cap = args.opts.advertised_cap(V1_MAX_COMPONENT);
        let mapper = Box::into_raw(Box::new(
            Mapper::new(volume.clone(), args.opts.trace, args.opts.mapping).with_name_cap(args.opts.name_cap_or_default()),
        ));
        let mp = wide(&args.mountpoint);
        let ev = args.opts.stop_event.as_deref().map(wide);
        let mut shim: *mut DShim = std::ptr::null_mut();
        // SAFETY: `mapper` outlives the shim (reclaimed after ds_stop); strings are NUL-terminated.
        let st = unsafe {
            ds_mount(
                mapper.cast(),
                mp.as_ptr(),
                args.form as i32,
                i32::from(props.case_sensitive),
                i32::from(props.read_only),
                name_cap,
                args.timeout_ms,
                ev.as_ref().map_or(std::ptr::null(), |e| e.as_ptr()),
                &mut shim,
            )
        };
        if st != 0 {
            // SAFETY: the mount failed, so nothing else holds the mapper.
            drop(unsafe { Box::from_raw(mapper) });
            volume.destroy();
            if let Ok(v) = Arc::try_unwrap(volume) {
                let _ = v.close();
            }
            // SAFETY: returns a static string.
            let name = unsafe { CStr::from_ptr(ds_code_name(st)) }.to_string_lossy();
            return Err((4, format!("mount failed: {st} ({name}); a positive number is a Win32 error from the shim's setup")));
        }

        // D6: the live-bytes sampler runs from here to the stop; it is joined before the volume is destroyed.
        let sampler = (args.opts.sample_live_ms > 0)
            .then(|| Sampler::start(volume.clone(), Duration::from_millis(args.opts.sample_live_ms)));
        println!(
            "READY layer=dokany mapping={} name_cap={} mount={} mount_form={} case_sensitive={} read_only={} dll={} dll_modules={}",
            args.opts.mapping.as_str(),
            name_cap,
            args.mountpoint,
            args.form.as_str(),
            props.case_sensitive,
            props.read_only,
            from_wide(&dll),
            modules
        );
        let _ = std::io::stdout().flush();

        // SAFETY: live shim.
        let why = unsafe { ds_wait(shim) };
        println!(
            "STOPPING ({})",
            match why {
                1 => "stop event",
                2 => "console",
                3 => "unmounted",
                _ => "wait error",
            }
        );
        let _ = std::io::stdout().flush();

        let sampled = sampler.map(Sampler::stop);

        // The order the contract fixes: unmount and wait for Dokany's threads, then the core's destroy.
        // SAFETY: the shim is used no more after this call.
        unsafe { ds_stop(shim) };
        // SAFETY: Dokany's threads are gone, no callback runs any more.
        let mapper = unsafe { Box::from_raw(mapper) };
        let c = &mapper.counts;
        let counters = |when: &str| {
            println!(
                "counters {when}: lookups={} forgets={} held={} open_handles={} file_fsyncs={} volume_flushes={} spelling_scanned={} skipped_long={}",
                c.lookups.load(Relaxed),
                c.forgets.load(Relaxed),
                c.held.load(Relaxed),
                c.handles.load(Relaxed),
                c.fsyncs.load(Relaxed),
                c.volume_flushes.load(Relaxed),
                c.spelling_scanned.load(Relaxed),
                c.skipped_long.load(Relaxed)
            );
        };
        counters("at stop");
        // SAFETY: as above.
        let left = unsafe { mapper.close_leftovers() };
        println!("handles never closed by Dokany before it stopped (closed by the spike now): {} {left:?}", left.len());
        counters("after closing leftovers");
        volume.destroy();
        drop(mapper);
        let volume = Arc::try_unwrap(volume).map_err(|_| (5, "the volume is still in use after the stop".to_owned()))?;
        volume.close().map_err(|e| (5, format!("closing the image failed: {e}")))?;
        if let Some(report) = sampled {
            println!("{report}");
        }
        println!("CLOSED CLEAN");
        Ok(())
    }
}
