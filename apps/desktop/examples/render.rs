//! `cargo run -p chonkfs-app --example render -- <dir> [menubar]`: writes the
//! App's pictures as PNGs into `<dir>` for a look, with no window and no launch:
//! the menu-bar glyph forms at 1x and 2x (`glyph-<form>@<n>x.png`). With
//! `menubar` also the menu bar surface in each fixture state
//! (`menubar-<fixture>@<n>x.png`) and the three glyph forms on a dark and a
//! light bar (`glyph-bar-<dark|light>@<n>x.png`); with `window` the main window
//! in each fixture state (`window-<fixture>@<n>x.png`) and, at 2x, a crop of
//! every row of a few of them (`row-<fixture>-<i>@2x.png`).
//!
//! OS glass isn't in these renders (P-LIVE-LOOK): the surface is drawn over an
//! opaque `#1C1C1E` standing in for the material.

#![deny(unsafe_code)]

#[cfg(target_os = "macos")]
mod pictures {
    use chonkfs_app::glyph::{self, GlyphForm, Ink};
    use chonkfs_app::platform::profile::OsProfile;
    use chonkfs_app::ui::fixtures::{
        Fixture, SealFixture, SettingsFixture, SheetFixture, WindowFixture,
    };
    use chonkfs_app::ui::menubar;
    use chonkfs_app::ui::render::{self, Located, encode_png};
    use chonkfs_app::ui::window::{self, Section};
    use lune_ui::access::Role;
    use lune_ui::input::{Event, Modifiers, PointerButton};
    use lune_ui::paint::Rect;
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
    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    /// Which OS's pictures are drawn, and the prefix of their file names (none
    /// for the Mac's, `win-` for Windows').
    #[derive(Clone, Copy)]
    pub struct Look {
        pub profile: &'static OsProfile,
        pub prefix: &'static str,
    }

    impl Look {
        /// The glyph's side in pixels at 1x: the profile's small icon.
        fn glyph_px(self) -> u32 {
            self.profile.tray_icon.at(1.0)
        }
    }

    pub fn forms(dir: &std::path::Path, look: Look) -> Result<()> {
        for form in GlyphForm::ALL {
            for (n, px) in [
                (1u32, look.profile.tray_icon.at(1.0)),
                (2, look.profile.tray_icon.at(2.0)),
            ] {
                // White on a dark bar is the usual look; black is the light bar's.
                let g = glyph::render(form, px, Ink::White);
                let name = format!("{}glyph-{}@{n}x.png", look.prefix, form.name());
                std::fs::write(dir.join(&name), encode_png((g.width, g.height), &g.rgba)?)?;
                eprintln!("wrote {name}");
            }
        }
        Ok(())
    }

    /// The three forms side by side on a bar strip, in the ink of that bar.
    fn bar(look: Look, dark: bool, scale: u32) -> Result<Vec<u8>> {
        let glyph_px = look.glyph_px();
        let ink = Ink::for_bar(Some(dark));
        let bg = if dark { BAR_DARK } else { BAR_LIGHT };
        let forms = GlyphForm::ALL.len() as u32;
        let width = (2 * BAR_PAD + forms * glyph_px + (forms - 1) * BAR_GAP) * scale;
        let height = BAR_HEIGHT * scale;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            rgba.extend_from_slice(&[bg[0], bg[1], bg[2], 0xFF]);
        }
        let px = glyph_px * scale;
        let top = (height - px) / 2;
        for (i, form) in GlyphForm::ALL.into_iter().enumerate() {
            let left = (BAR_PAD + i as u32 * (glyph_px + BAR_GAP)) * scale;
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

    pub fn menubar(dir: &std::path::Path, look: Look) -> Result<()> {
        for fixture in Fixture::ALL {
            let view = menubar::view(&fixture.snapshot(), look.profile);
            let size = menubar::size(&view);
            for scale in [1u32, 2] {
                let png = render::png(size, scale as f32, |ui| {
                    let window = ui.painter().window;
                    ui.painter().on(LayerId::Base);
                    ui.painter().fill(window, 0.0, BACKDROP);
                    menubar::draw(ui, window, &view);
                })?;
                let name = format!("{}menubar-{}@{scale}x.png", look.prefix, fixture.name());
                std::fs::write(dir.join(&name), png)?;
                eprintln!("wrote {name}");
            }
        }
        for (name, dark) in [("dark", true), ("light", false)] {
            for scale in [1u32, 2] {
                let file = format!("{}glyph-bar-{name}@{scale}x.png", look.prefix);
                std::fs::write(dir.join(&file), bar(look, dark, scale)?)?;
                eprintln!("wrote {file}");
            }
        }
        Ok(())
    }

    /// The fixtures whose rows get a crop each, at 2x.
    const ROW_CROPS: [WindowFixture; 5] = [
        WindowFixture::Encrypted,
        WindowFixture::Three,
        WindowFixture::StartFailed,
        WindowFixture::LongPaths,
        WindowFixture::States,
    ];
    /// The home folder the fixtures' paths are under.
    const HOME: &str = "/Users/me";
    /// Padding around a row crop, in physical pixels at 2x.
    const CROP_PAD: i64 = 16;

    /// The centre of the first node of `role` named `name`.
    fn centre_of(nodes: &[Located], role: Role, name: &str) -> Option<(f32, f32)> {
        nodes
            .iter()
            .find(|(r, n, _)| *r == role && n == name)
            .map(|(_, _, b)| (b.x + b.w / 2.0, b.y + b.h / 2.0))
    }

    /// A crop of `png` (RGBA, 8 bits) around `rect` (physical pixels), re-encoded.
    fn crop(png: &[u8], rect: Rect, scale: f32) -> Result<Vec<u8>> {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info()?;
        let mut buf = vec![0u8; reader.output_buffer_size().ok_or("a PNG too large")?];
        let info = reader.next_frame(&mut buf)?;
        let (w, h) = (i64::from(info.width), i64::from(info.height));
        let x0 = ((f64::from(rect.x * scale)) as i64 - CROP_PAD).clamp(0, w);
        let y0 = ((f64::from(rect.y * scale)) as i64 - CROP_PAD).clamp(0, h);
        let x1 = ((f64::from(rect.right() * scale)) as i64 + CROP_PAD).clamp(0, w);
        let y1 = ((f64::from(rect.bottom() * scale)) as i64 + CROP_PAD).clamp(0, h);
        if x1 <= x0 || y1 <= y0 {
            return Err("the crop is outside the frame".into());
        }
        let mut out = Vec::new();
        for y in y0..y1 {
            let start = ((y * w + x0) * 4) as usize;
            let end = ((y * w + x1) * 4) as usize;
            out.extend_from_slice(&buf[start..end]);
        }
        Ok(encode_png(((x1 - x0) as u32, (y1 - y0) as u32), &out)?)
    }

    pub fn window(dir: &std::path::Path, look: Look) -> Result<()> {
        for fixture in WindowFixture::for_target(look.profile.target) {
            let size = fixture.size();
            let view = window::view(
                &fixture.snapshot(),
                std::path::Path::new(HOME),
                look.profile,
            );
            for scale in [1u32, 2] {
                let mut state = window::State::default();
                if fixture == WindowFixture::Settings {
                    state.section = Section::Settings;
                }
                // The row menu: point at a row's More button, press, release.
                let mut at = None;
                let script = |n: u32, nodes: &[Located]| -> Vec<Event> {
                    let more = match fixture {
                        WindowFixture::RowMenu => "More for Old laptop backup",
                        WindowFixture::LockedMenu => "More for Work files",
                        _ => return Vec::new(),
                    };
                    let pos = |at: &Option<(f32, f32)>| at.unwrap_or((0.0, 0.0));
                    match n {
                        2 => {
                            at = centre_of(nodes, Role::Button, more);
                            vec![Event::PointerMoved { pos: pos(&at) }]
                        }
                        4 | 5 => vec![Event::PointerButton {
                            pos: pos(&at),
                            button: PointerButton::Primary,
                            pressed: n == 4,
                            modifiers: Modifiers::default(),
                        }],
                        _ => Vec::new(),
                    }
                };
                let cap = render::capture(
                    size,
                    scale as f32,
                    |ui| {
                        let area = ui.painter().window;
                        ui.painter().on(LayerId::Base);
                        ui.painter().fill(area, 0.0, BACKDROP);
                        window::draw(ui, area, &view, &mut state);
                    },
                    8,
                    script,
                )?;
                let name = format!("{}window-{}@{scale}x.png", look.prefix, fixture.name());
                std::fs::write(dir.join(&name), &cap.png)?;
                eprintln!("wrote {name}");
                if scale == 2 && ROW_CROPS.contains(&fixture) {
                    for (i, item) in view.images.items.iter().enumerate() {
                        let row = cap
                            .nodes
                            .iter()
                            .find(|(r, n, b)| *r == Role::Group && *n == item.name && b.h > 60.0)
                            .map(|(_, _, b)| *b);
                        let Some(rect) = row else {
                            eprintln!("no row node for {} in {}", item.name, fixture.name());
                            continue;
                        };
                        let file = format!("{}row-{}-{i}@2x.png", look.prefix, fixture.name());
                        match crop(&cap.png, rect, 2.0) {
                            Ok(bytes) => {
                                std::fs::write(dir.join(&file), bytes)?;
                                eprintln!("wrote {file}");
                            }
                            Err(e) => eprintln!("{file}: {e}"),
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// A crop the renders ask for: its name and the rect, when the frame has it.
    type Crop = (&'static str, Option<Rect>);

    /// The first node of `role` named `name`.
    fn rect_of(nodes: &[Located], role: Role, name: &str) -> Option<Rect> {
        nodes
            .iter()
            .find(|(r, n, _)| *r == role && n == name)
            .map(|(_, _, b)| *b)
    }

    /// Renders `draw` at 1x and 2x as `<stem>@<n>x.png` and writes at 2x a
    /// crop around each rect `crops` finds in the last frame's nodes, named
    /// `<stem>-<suffix>@2x.png`.
    fn picture(
        dir: &std::path::Path,
        stem: &str,
        size: (f32, f32),
        mut draw: impl FnMut(&mut lune_ui::ui::Ui<'_>),
        crops: &dyn Fn(&[Located]) -> Vec<Crop>,
    ) -> Result<()> {
        for scale in [1u32, 2] {
            let cap = render::capture(size, scale as f32, &mut draw, 8, |_, _| Vec::new())?;
            let name = format!("{stem}@{scale}x.png");
            std::fs::write(dir.join(&name), &cap.png)?;
            eprintln!("wrote {name}");
            if scale == 2 {
                for (suffix, rect) in crops(&cap.nodes) {
                    let Some(rect) = rect else {
                        eprintln!("{stem}: no {suffix} node");
                        continue;
                    };
                    let file = format!("{stem}-{suffix}@2x.png");
                    std::fs::write(dir.join(&file), crop(&cap.png, rect, 2.0)?)?;
                    eprintln!("wrote {file}");
                }
            }
        }
        Ok(())
    }

    pub fn sheet(dir: &std::path::Path, look: Look) -> Result<()> {
        for fixture in SheetFixture::for_target(look.profile.target) {
            let view = window::view(
                &fixture.snapshot(),
                std::path::Path::new(HOME),
                look.profile,
            );
            let mut state = window::State::default();
            state.sheet = Some(fixture.sheet());
            picture(
                dir,
                &format!("{}sheet-{}", look.prefix, fixture.name()),
                fixture.size(),
                |ui| {
                    let area = ui.painter().window;
                    ui.painter().on(LayerId::Base);
                    ui.painter().fill(area, 0.0, BACKDROP);
                    window::draw(ui, area, &view, &mut state);
                },
                &|nodes| {
                    vec![(
                        "card",
                        nodes
                            .iter()
                            .find(|(r, _, _)| *r == Role::Dialog)
                            .map(|(_, _, b)| *b),
                    )]
                },
            )?;
        }
        Ok(())
    }

    /// Where the pointer goes to press `name` in the "code copied" picture,
    /// and on which frame.
    const PRESSES: [(u32, Role, &str); 2] = [
        (4, Role::Button, "Copy"),
        (10, Role::Checkbox, "I saved the recovery code"),
    ];

    /// The unlock sheet's pictures, or the conversion sheet's: a card crop at
    /// 2x of each state, and of each page the tallest card in a whole window
    /// of the least size at 1x.
    pub fn seal(dir: &std::path::Path, look: Look, unlock: bool) -> Result<()> {
        let set = if unlock { "unlock" } else { "convert" };
        let mut tallest: Vec<(&str, f32, SealFixture)> = Vec::new();
        for fixture in SealFixture::ALL {
            if fixture.is_unlock() != unlock {
                continue;
            }
            let (view, mut state) = fixture.scene(look.profile);
            let mut at = (0.0, 0.0);
            let script = |n: u32, nodes: &[Located]| -> Vec<Event> {
                if fixture != SealFixture::CodeCopiedTicked {
                    return Vec::new();
                }
                for (frame, role, name) in PRESSES {
                    let pressed = n == frame + 2;
                    if n == frame {
                        at = centre_of(nodes, role, name).unwrap_or_default();
                        return vec![Event::PointerMoved { pos: at }];
                    }
                    if pressed || n == frame + 3 {
                        return vec![Event::PointerButton {
                            pos: at,
                            button: PointerButton::Primary,
                            pressed,
                            modifiers: Modifiers::default(),
                        }];
                    }
                }
                Vec::new()
            };
            let cap = render::capture(
                (900.0, 580.0),
                2.0,
                |ui| {
                    let area = ui.painter().window;
                    ui.painter().on(LayerId::Base);
                    ui.painter().fill(area, 0.0, BACKDROP);
                    window::draw(ui, area, &view, &mut state);
                },
                20,
                script,
            )?;
            let stem = format!("{}{set}-{}", look.prefix, fixture.name());
            if fixture == SealFixture::CodeCopiedTicked
                && centre_of(&cap.nodes, Role::Button, "Copied").is_none()
            {
                return Err(format!("{stem}: Copy wasn't pressed").into());
            }
            let Some(card) = cap
                .nodes
                .iter()
                .find(|(r, _, _)| *r == Role::Dialog)
                .map(|(_, _, b)| *b)
            else {
                return Err(format!("{stem}: no dialog").into());
            };
            let file = format!("{stem}-card@2x.png");
            std::fs::write(dir.join(&file), crop(&cap.png, card, 2.0)?)?;
            eprintln!("wrote {file} ({} x {})", card.w, card.h);
            let page = if unlock {
                "unlock"
            } else {
                fixture.name().split('-').next().unwrap_or_default()
            };
            if matches!(page, "unlock" | "e1" | "e2" | "e4") {
                match tallest.iter_mut().find(|(p, _, _)| *p == page) {
                    Some(entry) if entry.1 < card.h => *entry = (page, card.h, fixture),
                    Some(_) => {}
                    None => tallest.push((page, card.h, fixture)),
                }
            }
        }
        for (_, _, fixture) in tallest {
            let (view, mut state) = fixture.scene(look.profile);
            let cap = render::capture(
                (760.0, 460.0),
                1.0,
                |ui| {
                    let area = ui.painter().window;
                    ui.painter().on(LayerId::Base);
                    ui.painter().fill(area, 0.0, BACKDROP);
                    window::draw(ui, area, &view, &mut state);
                },
                20,
                |_, _| Vec::new(),
            )?;
            let file = format!("{}{set}-{}-window@1x.png", look.prefix, fixture.name());
            std::fs::write(dir.join(&file), &cap.png)?;
            eprintln!("wrote {file}");
        }
        Ok(())
    }

    pub fn settings(dir: &std::path::Path, look: Look) -> Result<()> {
        for fixture in SettingsFixture::ALL {
            let view = window::view(
                &fixture.snapshot(),
                std::path::Path::new(HOME),
                look.profile,
            );
            let mut state = window::State::default();
            state.section = Section::Settings;
            picture(
                dir,
                &format!("{}settings-{}", look.prefix, fixture.name()),
                fixture.size(),
                |ui| {
                    let area = ui.painter().window;
                    ui.painter().on(LayerId::Base);
                    ui.painter().fill(area, 0.0, BACKDROP);
                    window::draw(ui, area, &view, &mut state);
                },
                &|nodes| {
                    vec![
                        ("setup", rect_of(nodes, Role::Group, "Setup")),
                        ("general", rect_of(nodes, Role::Group, "General")),
                    ]
                },
            )?;
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    use chonkfs_app::platform::profile;

    let mut args = std::env::args_os().skip(1);
    let Some(dir) = args.next() else {
        eprintln!(
            "usage: render <dir> [--profile windows] [menubar|window|sheet|settings|unlock|convert]..."
        );
        return std::process::ExitCode::from(2);
    };
    let dir = std::path::PathBuf::from(dir);
    let mut sets: Vec<String> = args.map(|a| a.to_string_lossy().into_owned()).collect();
    // `--profile windows` draws the Windows words and tray rules into `win-` files.
    let mut look = pictures::Look {
        profile: &profile::MACOS,
        prefix: "",
    };
    if let Some(at) = sets.iter().position(|s| s == "--profile") {
        match sets.get(at + 1).map(String::as_str) {
            Some("windows") => {
                look = pictures::Look {
                    profile: &profile::WINDOWS,
                    prefix: "win-",
                };
                sets.drain(at..=at + 1);
            }
            other => {
                eprintln!("render: --profile takes windows, not {other:?}");
                return std::process::ExitCode::from(2);
            }
        }
    }
    if let Some(bad) = sets.iter().find(|s| {
        !matches!(
            s.as_str(),
            "menubar" | "window" | "sheet" | "settings" | "unlock" | "convert"
        )
    }) {
        eprintln!(
            "render: unknown picture set {bad:?} (menubar, window, sheet, settings, unlock, convert)"
        );
        return std::process::ExitCode::from(2);
    }
    let run = || -> Result<(), Box<dyn std::error::Error>> {
        std::fs::create_dir_all(&dir)?;
        pictures::forms(&dir, look)?;
        for set in &sets {
            match set.as_str() {
                "menubar" => pictures::menubar(&dir, look)?,
                "window" => pictures::window(&dir, look)?,
                "sheet" => pictures::sheet(&dir, look)?,
                "unlock" => pictures::seal(&dir, look, true)?,
                "convert" => pictures::seal(&dir, look, false)?,
                _ => pictures::settings(&dir, look)?,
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
