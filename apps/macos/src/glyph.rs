//! The menu-bar glyph, rasterized on the CPU.
//!
//! The status item takes a bitmap, not a vector, so the App draws its own: a
//! cat head after `branding/mascot.jpg`, in three forms that tell the state
//! apart by shape (a dot or tag would be a second channel the bar can't
//! take: the picture must read in one ink). The director settles the three forms
//! in the menu-bar step.
//!
//! Pure and platform-independent, so it is tested everywhere and the render
//! example can write the forms without a window or a GPU.

/// Which picture the status item shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GlyphForm {
    /// Nothing is mounted: the head in outline.
    Idle,
    /// At least one volume is mounted: the head solid, eyes cut out.
    Mounted,
    /// Something needs the user: the outline head with an exclamation mark.
    Attention,
}

impl GlyphForm {
    /// Every form, in a fixed order.
    pub const ALL: [GlyphForm; 3] = [GlyphForm::Idle, GlyphForm::Mounted, GlyphForm::Attention];

    /// A file-name-safe word for the form.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            GlyphForm::Idle => "idle",
            GlyphForm::Mounted => "mounted",
            GlyphForm::Attention => "attention",
        }
    }
}

/// The colour every pixel of the glyph has; only the alpha varies. Black on a
/// light bar, white on a dark one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ink {
    /// For a light menu bar.
    Black,
    /// For a dark menu bar.
    White,
}

impl Ink {
    fn channel(self) -> u8 {
        match self {
            Ink::Black => 0,
            Ink::White => 255,
        }
    }

    /// The ink for a bar: white on a dark one, and black while the bar's look
    /// isn't known yet.
    #[must_use]
    pub fn for_bar(bar_is_dark: Option<bool>) -> Ink {
        if bar_is_dark == Some(true) {
            Ink::White
        } else {
            Ink::Black
        }
    }
}

/// A straight-alpha RGBA bitmap, `width * height * 4` bytes, row-major from
/// the top left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rgba {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The pixels.
    pub rgba: Vec<u8>,
}

/// Sub-samples per axis of each pixel's coverage estimate.
const SAMPLES: u32 = 4;
/// The outline's width, in the 1 x 1 design box.
const STROKE: f32 = 0.11;

type P = (f32, f32);

fn len(p: P) -> f32 {
    p.0.hypot(p.1)
}

/// Signed distance to an ellipse centred at `c` with radii `r` (an
/// approximation that is exact on the outline and good enough within a stroke).
fn ellipse(p: P, c: P, r: P) -> f32 {
    let q = (p.0 - c.0, p.1 - c.1);
    let k0 = len((q.0 / r.0, q.1 / r.1));
    let k1 = len((q.0 / (r.0 * r.0), q.1 / (r.1 * r.1)));
    if k1 == 0.0 {
        -r.0.min(r.1)
    } else {
        k0 * (k0 - 1.0) / k1
    }
}

fn circle(p: P, c: P, r: f32) -> f32 {
    len((p.0 - c.0, p.1 - c.1)) - r
}

/// Signed distance to a triangle (Inigo Quilez's formula).
fn triangle(p: P, a: P, b: P, c: P) -> f32 {
    let edges = [(a, b), (b, c), (c, a)];
    let mut d = f32::MAX;
    for (v0, v1) in edges {
        let e = (v1.0 - v0.0, v1.1 - v0.1);
        let w = (p.0 - v0.0, p.1 - v0.1);
        let t = ((w.0 * e.0 + w.1 * e.1) / (e.0 * e.0 + e.1 * e.1)).clamp(0.0, 1.0);
        let q = (w.0 - e.0 * t, w.1 - e.1 * t);
        d = d.min(q.0 * q.0 + q.1 * q.1);
    }
    let cross = |u: P, v: P| u.0 * v.1 - u.1 * v.0;
    let s = cross((b.0 - a.0, b.1 - a.1), (c.0 - a.0, c.1 - a.1)).signum();
    let side = |v0: P, v1: P| s * cross((v1.0 - v0.0, v1.1 - v0.1), (p.0 - v0.0, p.1 - v0.1));
    let inside = side(a, b) >= 0.0 && side(b, c) >= 0.0 && side(c, a) >= 0.0;
    let d = d.sqrt();
    if inside { -d } else { d }
}

/// A capsule from `a` to `b` of radius `r`.
fn capsule(p: P, a: P, b: P, r: f32) -> f32 {
    let (pa, ba) = ((p.0 - a.0, p.1 - a.1), (b.0 - a.0, b.1 - a.1));
    let h = ((pa.0 * ba.0 + pa.1 * ba.1) / (ba.0 * ba.0 + ba.1 * ba.1)).clamp(0.0, 1.0);
    len((pa.0 - ba.0 * h, pa.1 - ba.1 * h)) - r
}

/// The head: a wide rounded skull with two pointed ears.
fn head(p: P) -> f32 {
    let skull = ellipse(p, (0.5, 0.625), (0.41, 0.345));
    let left = triangle(p, (0.10, 0.50), (0.14, 0.10), (0.44, 0.32));
    let right = triangle(p, (0.90, 0.50), (0.86, 0.10), (0.56, 0.32));
    skull.min(left).min(right)
}

const EYES: [P; 2] = [(0.34, 0.60), (0.66, 0.60)];

/// Whether the point `p` of the design box is inked in `form`.
fn inked(form: GlyphForm, p: P) -> bool {
    let sd = head(p);
    match form {
        GlyphForm::Idle => sd <= 0.0 && sd > -STROKE,
        GlyphForm::Mounted => sd <= 0.0 && EYES.iter().all(|&e| circle(p, e, 0.07) > 0.0),
        GlyphForm::Attention => {
            (sd <= 0.0 && sd > -STROKE)
                || capsule(p, (0.5, 0.50), (0.5, 0.555), 0.05) <= 0.0
                || circle(p, (0.5, 0.722), 0.055) <= 0.0
        }
    }
}

/// The glyph `form` as a `px` x `px` bitmap in `ink`. Every pixel's RGB is the
/// ink (also where it is fully transparent), so a scaler can't bleed another
/// colour in. 18 and 36 px are the sizes the menu bar takes at 1x and 2x.
#[must_use]
pub fn render(form: GlyphForm, px: u32, ink: Ink) -> Rgba {
    let c = ink.channel();
    let mut rgba = Vec::with_capacity(px as usize * px as usize * 4);
    let step = 1.0 / (px * SAMPLES) as f32;
    for y in 0..px {
        for x in 0..px {
            let mut hit = 0u32;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let p = (
                        (x * SAMPLES + sx) as f32 * step + step / 2.0,
                        (y * SAMPLES + sy) as f32 * step + step / 2.0,
                    );
                    hit += u32::from(inked(form, p));
                }
            }
            let alpha = (hit * 255 + SAMPLES * SAMPLES / 2) / (SAMPLES * SAMPLES);
            rgba.extend_from_slice(&[c, c, c, alpha as u8]);
        }
    }
    Rgba {
        width: px,
        height: px,
        rgba,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bitmap_is_square_and_of_the_asked_size() {
        for px in [18, 36] {
            for form in GlyphForm::ALL {
                let g = render(form, px, Ink::Black);
                assert_eq!((g.width, g.height), (px, px));
                assert_eq!(g.rgba.len(), (px * px * 4) as usize);
            }
        }
    }

    fn covered(g: &Rgba) -> usize {
        g.rgba.chunks_exact(4).filter(|p| p[3] > 0).count()
    }

    #[test]
    fn every_form_covers_some_pixels_but_not_the_whole_square() {
        for px in [18u32, 36] {
            let total = (px * px) as usize;
            for form in GlyphForm::ALL {
                let n = covered(&render(form, px, Ink::White));
                assert!(n > total / 10, "{form:?} at {px}: {n} of {total}");
                assert!(n < total * 9 / 10, "{form:?} at {px}: {n} of {total}");
            }
        }
    }

    #[test]
    fn the_mounted_head_is_heavier_than_the_idle_outline() {
        let idle = covered(&render(GlyphForm::Idle, 36, Ink::Black));
        let mounted = covered(&render(GlyphForm::Mounted, 36, Ink::Black));
        assert!(mounted > idle, "{mounted} <= {idle}");
    }

    #[test]
    fn every_pixel_has_the_ink_as_its_colour() {
        for (ink, want) in [(Ink::Black, 0u8), (Ink::White, 255)] {
            for form in GlyphForm::ALL {
                let g = render(form, 18, ink);
                assert!(
                    g.rgba
                        .chunks_exact(4)
                        .all(|p| p[..3].iter().all(|&c| c == want)),
                    "{form:?} {ink:?}"
                );
            }
        }
    }

    #[test]
    fn the_forms_differ_pairwise() {
        for px in [18, 36] {
            let all: Vec<_> = GlyphForm::ALL
                .iter()
                .map(|&f| render(f, px, Ink::Black))
                .collect();
            for i in 0..all.len() {
                for j in i + 1..all.len() {
                    assert_ne!(
                        all[i],
                        all[j],
                        "{:?} vs {:?} at {px}",
                        GlyphForm::ALL[i],
                        GlyphForm::ALL[j]
                    );
                }
            }
        }
    }

    #[test]
    fn the_glyph_is_centred_enough_to_sit_in_the_bar() {
        // The ears reach the top rows and the head the bottom ones, and nothing
        // touches the left or right edge (the bar clips there).
        let g = render(GlyphForm::Mounted, 36, Ink::Black);
        let alpha = |x: u32, y: u32| g.rgba[((y * 36 + x) * 4 + 3) as usize];
        assert!((0..36).any(|x| alpha(x, 5) > 0));
        assert!((0..36).any(|x| alpha(x, 30) > 0));
        assert!((0..36).all(|y| alpha(0, y) == 0 && alpha(35, y) == 0));
    }

    #[test]
    fn the_ink_follows_the_bar() {
        assert_eq!(Ink::for_bar(None), Ink::Black);
        assert_eq!(Ink::for_bar(Some(false)), Ink::Black);
        assert_eq!(Ink::for_bar(Some(true)), Ink::White);
    }

    fn alpha_at(g: &Rgba, x: u32, y: u32) -> u8 {
        g.rgba[((y * g.width + x) * 4 + 3) as usize]
    }

    #[test]
    fn the_outline_is_solid_on_both_sides_at_1x() {
        // The stroke (about 2 px at 18 px) must not go grey: across the centre row
        // each side of the outline has a pixel that is nearly opaque.
        for form in [GlyphForm::Idle, GlyphForm::Attention] {
            let g = render(form, 18, Ink::White);
            let solid = |xs: std::ops::Range<u32>| xs.clone().any(|x| alpha_at(&g, x, 9) >= 230);
            assert!(solid(0..9) && solid(9..18), "{form:?}");
        }
    }

    #[test]
    fn the_exclamation_mark_is_separate_from_itself_and_the_outline_at_1x() {
        // Down the centre column: the outline's top, the stem, the point and the
        // outline's bottom are four runs of ink with a nearly clear pixel between.
        let g = render(GlyphForm::Attention, 18, Ink::White);
        for x in [8, 9] {
            let mut runs = 0;
            let mut inked = false;
            for y in 0..18 {
                let on = alpha_at(&g, x, y) >= 64;
                if on && !inked {
                    runs += 1;
                }
                inked = on;
            }
            assert_eq!(runs, 4, "column {x}");
        }
        // The stem is at least 1.8 px wide.
        let stem = (0..18).filter(|&x| alpha_at(&g, x, 9) >= 230).count();
        assert!(stem >= 2, "stem {stem} px");
    }

    #[test]
    fn the_idle_head_has_no_eyes() {
        let g = render(GlyphForm::Idle, 36, Ink::White);
        // The head's middle, where eyes would be, is clear.
        for (x, y) in [(12, 22), (24, 22), (18, 22)] {
            assert_eq!(alpha_at(&g, x, y), 0, "({x}, {y})");
        }
    }
}
