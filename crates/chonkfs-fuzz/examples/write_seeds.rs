//! Writes the seeds of every target into `<dir>/<target>/` for the libFuzzer
//! driver (`fuzz/run.sh seed`): `cargo run -p chonkfs-fuzz --example
//! write_seeds -- <dir>`. The only code of this crate that writes host files.

use std::path::PathBuf;
use std::process::ExitCode;

use chonkfs_fuzz::TARGETS;
use chonkfs_fuzz::seeds::seeds;

fn main() -> ExitCode {
    let Some(dir) = std::env::args_os().nth(1).map(PathBuf::from) else {
        eprintln!("usage: write_seeds <dir>");
        return ExitCode::FAILURE;
    };
    match write(&dir) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("write_seeds: {e}");
            ExitCode::FAILURE
        }
    }
}

fn write(dir: &std::path::Path) -> std::io::Result<()> {
    for (target, _) in TARGETS {
        let out = dir.join(target);
        std::fs::create_dir_all(&out)?;
        let seeds = seeds(target);
        for (i, seed) in seeds.iter().enumerate() {
            std::fs::write(out.join(format!("seed-{i:04}")), seed)?;
        }
        eprintln!("{target}: {} seeds", seeds.len());
    }
    Ok(())
}
