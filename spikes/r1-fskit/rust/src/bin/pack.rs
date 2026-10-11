//! `chonk-spike-pack <dir> <out.chonk>`: pack the regular files directly inside <dir>.

use std::fs;
use std::io::Write;

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: chonk-spike-pack <dir> <out.chonk>");
        std::process::exit(2);
    }
    let mut files = Vec::new();
    for e in fs::read_dir(&args[1])? {
        let e = e?;
        if e.file_type()?.is_file() {
            files.push((e.file_name().into_encoded_bytes(), fs::read(e.path())?));
        }
    }
    files.sort();
    let header_len: usize = 8 + 4 + files.iter().map(|(n, _)| 2 + n.len() + 16).sum::<usize>();
    let mut out = Vec::new();
    out.extend_from_slice(chonk_spike::MAGIC);
    out.extend_from_slice(&(files.len() as u32).to_le_bytes());
    let mut off = header_len as u64;
    for (name, data) in &files {
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        off += data.len() as u64;
    }
    for (_, data) in &files {
        out.extend_from_slice(data);
    }
    fs::File::create(&args[2])?.write_all(&out)?;
    println!("packed {} files into {}", files.len(), args[2]);
    Ok(())
}
