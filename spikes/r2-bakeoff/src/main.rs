//! Mount-layer bake-off: the same in-memory FS behind NFS loopback or FUSE.
//!   bakeoff nfs <port>          (then: mount_nfs -o … localhost:/ <dir>)
//!   bakeoff fuse <mountpoint>

mod memfs;
mod fuse_c;
mod nfs_adapter;

fn ids() -> (u32, u32) {
    unsafe extern "C" {
        fn getuid() -> u32;
        fn getgid() -> u32;
    }
    unsafe { (getuid(), getgid()) }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (uid, gid) = ids();
    match args.get(1).map(String::as_str) {
        Some("nfs") => {
            let port = args.get(2).map(String::as_str).unwrap_or("11111");
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            rt.block_on(async {
                use nfsserve::tcp::{NFSTcp, NFSTcpListener};
                let fs = nfs_adapter::NfsFs(memfs::MemFs::new(uid, gid));
                let l = NFSTcpListener::bind(&format!("127.0.0.1:{port}"), fs).await.unwrap();
                eprintln!("nfs listening on 127.0.0.1:{port}");
                l.handle_forever().await.unwrap();
            });
        }
        Some("fuse") => {
            // args after "fuse" go straight to fuse_main: <mountpoint> [-f] [-o opts]
            fuse_c::install(memfs::MemFs::new(uid, gid));
            let mut fa = vec![args[0].clone()];
            fa.extend_from_slice(&args[2..]);
            std::process::exit(fuse_c::run(&fa));
        }
        _ => {
            eprintln!("usage: bakeoff nfs <port> | bakeoff fuse <mountpoint>");
            std::process::exit(2);
        }
    }
}
