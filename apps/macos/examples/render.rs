//! `cargo run -p chonkfs-app --example render -- <dir> [menubar]`: writes the
//! App's pictures as PNGs into `<dir>` for a look, with no window and no launch:
//! the menu-bar glyph forms at 1x and 2x (`glyph-<form>@<n>x.png`). With
//! `menubar` also the menu bar surface in each fixture state
//! (`menubar-<fixture>@<n>x.png`) and the three glyph forms on a dark and a
//! light bar (`glyph-bar-<dark|light>@<n>x.png`).
//!
//! OS glass isn't in these renders (P-LIVE-LOOK): the surface is drawn over an
//! opaque `#1C1C1E` standing in for the material.

#![deny(unsafe_code)]

#[cfg(target_os = "macos")]
mod pictures {
    use chonkfs_app::glyph::{self, GlyphForm, Ink};
    use chonkfs_app::ui::fixtures::Fixture;
    use chonkfs_app::ui::menubar;
    use chonkfs_app::ui::render::{self, encode_png};
    use lune_ui::scene::LayerId;

    /// The stand-in for the OS material behind the surface.
    const BACKDROP: [u8; 4] = [0x1C, 0x1C, 0x1E, 0xFF];
    /// The bar strips' colours: a dark bar and a light one.
    const BAR_DARK: [u8; 3] = [0x1E, 0x1E, 0x1E];
    const BAR_LIGHT: [u8; 3] = [0xF2, 0xF2, 0xF2];
    /// The strip's logical height, the gap between forms and the side padding.
    const BAR_HEIGHT: u32 = 24;
    const BAR_GAP: u32 = 16;
    const BAR_PAD: u32 = 16;
    /// The glyph's side in pixels at 1x and 2x.
    const GLYPH_PX: u32 = 18;

    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    pub fn forms(dir: &std::path::Path) -> Result<()> {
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
    }

    /// The three forms side by side on a bar strip, in the ink of that bar.
    fn bar(dark: bool, scale: u32) -> Result<Vec<u8>> {
        let ink = Ink::for_bar(Some(dark));
        let bg = if dark { BAR_DARK } else { BAR_LIGHT };
        let forms = GlyphForm::ALL.len() as u32;
        let width = (2 * BAR_PAD + forms * GLYPH_PX + (forms - 1) * BAR_GAP) * scale;
        let height = BAR_HEIGHT * scale;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            rgba.extend_from_slice(&[bg[0], bg[1], bg[2], 0xFF]);
        }
        let px = GLYPH_PX * scale;
        let top = (height - px) / 2;
        for (i, form) in GlyphForm::ALL.into_iter().enumerate() {
            let left = (BAR_PAD + i as u32 * (GLYPH_PX + BAR_GAP)) * scale;
            let g = glyph::render(form, px, ink);
            for y in 0..px {
                for x in 0..px {
                    let src = ((y * px + x) * 4) as usize;
                    let alpha = u32::from(g.rgba[src + 3]);
                    let dst = (((top + y) * width + left + x) * 4) as usize;
                    for c in 0..3 {
                        let over = u32::from(g.rgba[src + c]);
                        let under = u32::from(rgba[dst + c]);
                        rgba[dst + c] = ((over * alpha + under * (255 - alpha) + 127) / 255) as u8;
                    }
                }
            }
        }
        Ok(encode_png((width, height), &rgba)?)
    }

    pub fn menubar(dir: &std::path::Path) -> Result<()> {
        for fixture in Fixture::ALL {
            let view = menubar::view(&fixture.snapshot());
            let size = menubar::size(&view);
            for scale in [1u32, 2] {
                let png = render::png(size, scale as f32, |ui| {
                    let window = ui.painter().window;
                    ui.painter().on(LayerId::Base);
                    ui.painter().fill(window, 0.0, BACKDROP);
                    menubar::draw(ui, window, &view);
                })?;
                let name = format!("menubar-{}@{scale}x.png", fixture.name());
                std::fs::write(dir.join(&name), png)?;
                eprintln!("wrote {name}");
            }
        }
        for (name, dark) in [("dark", true), ("light", false)] {
            for scale in [1u32, 2] {
                let file = format!("glyph-bar-{name}@{scale}x.png");
                std::fs::write(dir.join(&file), bar(dark, scale)?)?;
                eprintln!("wrote {file}");
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(dir), what, None) = (args.next(), args.next(), args.next()) else {
        eprintln!("usage: render <dir> [menubar]");
        return std::process::ExitCode::from(2);
    };
    let dir = std::path::PathBuf::from(dir);
    let menubar = match what.as_deref().and_then(std::ffi::OsStr::to_str) {
        None => false,
        Some("menubar") => true,
        Some(other) => {
            eprintln!("render: unknown picture set {other:?} (menubar)");
            return std::process::ExitCode::from(2);
        }
    };
    let run = || -> Result<(), Box<dyn std::error::Error>> {
        std::fs::create_dir_all(&dir)?;
        pictures::forms(&dir)?;
        if menubar {
            pictures::menubar(&dir)?;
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
