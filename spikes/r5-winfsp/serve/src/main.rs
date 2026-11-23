//! r5 spike: serve a chonkfs image through WinFsp.
//!
//! `serve <image> <mountpoint> [--ro] [--stop-event <name>] [--regkey <hklm-subkey>] [--trace]`
//!
//! `<mountpoint>` is handed to `FspFileSystemSetMountPoint` as is (`X:`, a directory, or
//! `*` for the first free letter). Prints `READY ...` once mounted; ends on the stop event
//! or Ctrl+C / Ctrl+Break. Exit 0 only when the image closed cleanly.
//! Exit codes: 2 usage or DLL load, 3 image open, 4 mount, 5 close.

#[cfg(windows)]
mod backing;
#[cfg(windows)]
mod map;

#[cfg(not(windows))]
fn main() {
    eprintln!("serve drives WinFsp; run it on Windows");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    win::main()
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::sync::Arc;
    use std::sync::atomic::Ordering::Relaxed;

    use chonkfs_core::{Volume, VolumeOptions};
    use chonkfs_meta::Meta;
    use chonkfs_store::{OpenOptions, Store};
    use chonkfs_vfs::Filesystem;

    use crate::backing::WinFileBacking;
    use crate::map::Mapper;

    #[repr(C)]
    struct Shim {
        _private: [u8; 0],
    }

    unsafe extern "C" {
        fn sh_load(subkey: *const u16, out: *mut u16, cap: u32) -> u32;
        fn sh_module(out: *mut u16, cap: u32, count: *mut u32) -> u32;
        fn sh_mount(
            rs_ctx: *mut c_void,
            mountpoint: *const u16,
            case_sensitive: i32,
            read_only: i32,
            stop_event: *const u16,
            out: *mut *mut Shim,
        ) -> i32;
        fn sh_mountpoint(s: *mut Shim, out: *mut u16, cap: u32);
        fn sh_wait(s: *mut Shim) -> i32;
        fn sh_stop(s: *mut Shim);
    }

    struct Args {
        image: PathBuf,
        mountpoint: String,
        ro: bool,
        stop_event: Option<String>,
        regkey: Option<String>,
        trace: bool,
    }

    fn parse() -> Option<Args> {
        let mut it = std::env::args().skip(1);
        let image = PathBuf::from(it.next()?);
        let mountpoint = it.next()?;
        let mut a = Args { image, mountpoint, ro: false, stop_event: None, regkey: None, trace: false };
        while let Some(flag) = it.next() {
            match flag.as_str() {
                "--ro" => a.ro = true,
                "--trace" => a.trace = true,
                "--stop-event" => a.stop_event = Some(it.next()?),
                "--regkey" => a.regkey = Some(it.next()?),
                _ => return None,
            }
        }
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
                "usage: serve <image> <mountpoint|*> [--ro] [--stop-event <name>] [--regkey <subkey>] [--trace]"
            );
            return ExitCode::from(2);
        };
        match run(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err((code, msg)) => {
                eprintln!("serve: {msg}");
                ExitCode::from(code)
            }
        }
    }

    fn run(args: &Args) -> Result<(), (u8, String)> {
        // D4: load the DLL by full path from HKLM before anything else; fail closed.
        let key = args.regkey.as_deref().map(wide);
        let mut dll = [0u16; 520];
        // SAFETY: valid NUL-terminated key (or NULL) and a writable buffer of `cap` units.
        let rc = unsafe {
            sh_load(key.as_ref().map_or(std::ptr::null(), |k| k.as_ptr()), dll.as_mut_ptr(), dll.len() as u32)
        };
        if rc != 0 {
            return Err((2, format!("can't load WinFsp by full path from HKLM (win32 error {rc}); not mounting")));
        }
        println!("DLL loaded: {}", from_wide(&dll));

        let writable = !args.ro;
        let backing = WinFileBacking::open(&args.image, writable)
            .map_err(|e| (3, format!("can't open {}: {e}", args.image.display())))?;
        let (store, report) = Store::open(backing, OpenOptions { writable, rollback: 0 })
            .map_err(|e| (3, format!("can't open the image: {e}")))?;
        let _ = report;
        let store = Arc::new(store);
        let meta = Meta::open(store).map_err(|e| (3, format!("can't open the metadata: {e}")))?;
        let volume = Arc::new(
            Volume::open(meta, VolumeOptions::default()).map_err(|e| (3, format!("can't open the volume: {e}")))?,
        );
        let props = volume.properties();
        volume.init().map_err(|e| (3, format!("volume init: {e}")))?;

        let mapper = Box::into_raw(Box::new(Mapper::new(volume.clone(), args.trace)));
        let mp = (args.mountpoint != "*").then(|| wide(&args.mountpoint));
        let ev = args.stop_event.as_deref().map(wide);
        let mut shim: *mut Shim = std::ptr::null_mut();
        // SAFETY: `mapper` outlives the shim (reclaimed after sh_stop); strings are NUL-terminated.
        let st = unsafe {
            sh_mount(
                mapper.cast(),
                mp.as_ref().map_or(std::ptr::null(), |m| m.as_ptr()),
                i32::from(props.case_sensitive),
                i32::from(props.read_only),
                ev.as_ref().map_or(std::ptr::null(), |e| e.as_ptr()),
                &mut shim,
            )
        };
        if st < 0 {
            // SAFETY: the mount failed, so nothing else holds the mapper.
            drop(unsafe { Box::from_raw(mapper) });
            volume.destroy();
            if let Ok(v) = Arc::try_unwrap(volume) {
                let _ = v.close();
            }
            return Err((4, format!("mount failed: NTSTATUS 0x{:08X}", st as u32)));
        }

        let mut mount = [0u16; 260];
        let mut modpath = [0u16; 520];
        let mut count = 0u32;
        // SAFETY: valid buffers and a live shim.
        unsafe {
            sh_mountpoint(shim, mount.as_mut_ptr(), mount.len() as u32);
            sh_module(modpath.as_mut_ptr(), modpath.len() as u32, &mut count);
        }
        println!(
            "READY mount={} case_sensitive={} read_only={} dll={} dll_modules={}",
            from_wide(&mount),
            props.case_sensitive,
            props.read_only,
            from_wide(&modpath),
            count
        );
        let _ = std::io::stdout().flush();

        // SAFETY: live shim.
        let why = unsafe { sh_wait(shim) };
        println!("STOPPING ({})", match why { 1 => "stop event", 2 => "console", _ => "wait error" });
        let _ = std::io::stdout().flush();

        // The order the contract fixes: dispatcher, file system, then the core's destroy.
        // SAFETY: the shim is used no more after this call.
        unsafe { sh_stop(shim) };
        // SAFETY: the dispatcher is stopped, no callback runs any more.
        let mapper = unsafe { Box::from_raw(mapper) };
        let c = &mapper.counts;
        let counters = |when: &str| {
            println!(
                "counters {when}: lookups={} forgets={} held={} open_handles={} file_fsyncs={} volume_flushes={}",
                c.lookups.load(Relaxed),
                c.forgets.load(Relaxed),
                c.held.load(Relaxed),
                c.handles.load(Relaxed),
                c.fsyncs.load(Relaxed),
                c.volume_flushes.load(Relaxed)
            );
        };
        counters("at stop");
        // SAFETY: as above.
        let left = unsafe { mapper.close_leftovers() };
        if !left.is_empty() {
            println!("handles never closed by WinFsp before the dispatcher stopped (closed by the spike now): {left:?}");
        }
        counters("after closing leftovers");
        volume.destroy();
        drop(mapper);
        let volume = Arc::try_unwrap(volume).map_err(|_| (5, "the volume is still in use after the stop".to_owned()))?;
        volume.close().map_err(|e| (5, format!("closing the image failed: {e}")))?;
        println!("CLOSED CLEAN");
        Ok(())
    }
}
