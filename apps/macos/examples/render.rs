//! `cargo run -p chonkfs-app --example render -- <dir>`: writes the App's
//! pictures as PNGs into `<dir>` for a look, with no window and no launch: the
//! menu-bar glyph forms at 1x and 2x (`glyph-<form>@<n>x.png`). Later steps add
//! the surfaces.

#![deny(unsafe_code)]

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    use chonkfs_app::glyph::{self, GlyphForm, Ink};
    use chonkfs_app::ui::render::encode_png;

    let mut args = std::env::args_os().skip(1);
    let (Some(dir), None) = (args.next(), args.next()) else {
        eprintln!("usage: render <dir>");
        return std::process::ExitCode::from(2);
    };
    let dir = std::path::PathBuf::from(dir);
    let run = || -> Result<(), Box<dyn std::error::Error>> {
        std::fs::create_dir_all(&dir)?;
        for form in GlyphForm::ALL {
            for (n, px) in [(1u32, 18u32), (2, 36)] {
                // White on a dark bar is the usual look; black is the light bar's.
                let g = glyph::render(form, px, Ink::White);
                let name = format!("glyph-{}@{n}x.png", form.name());
                std::fs::write(dir.join(&name), encode_png((g.width, g.height), &g.rgba)?)?;
                eprintln!("wrote {name}");
            }
        }
        Ok(())
    };
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("render: {e}");
            std::process::ExitCode::from(1)
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    eprintln!("the render example runs on macOS only");
    std::process::ExitCode::from(1)
}
