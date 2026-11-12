//! Offscreen rendering: a frame of toolkit UI into a PNG on a headless GPU
//! device, with no window and no screen capture (the same sequence as the
//! toolkit gallery's `--dump`). The surface steps use it to check their looks
//! without launching the App (D44).

use std::time::Duration;

use lune_ui::access::Role;
use lune_ui::dump;
use lune_ui::frame::FrameRenderer;
use lune_ui::gpu::{self, Gpu};
use lune_ui::input::{Event, Keymap, Repaint};
use lune_ui::motion::{Cadence, MotionTier};
use lune_ui::paint::Rect;
use lune_ui::scene::FrameParams;
use lune_ui::shortcuts::Shortcuts;
use lune_ui::strings::{DisplayFormat, StringTable};
use lune_ui::ui::{FrameConfig, Ui, UiStore};

use super::fonts;
use super::theme::THEME;

/// The gaussian sigma and saturation of the glass blur, the toolkit gallery's own
/// values (physical pixels).
pub const BLUR_SIGMA: f32 = 8.0;
/// See [`BLUR_SIGMA`].
pub const BLUR_SATURATION: f32 = 1.8;

/// The most frames a render runs while waiting for the surface to settle (an
/// overlay's open motion): 60 frames of 16 ms is about a second.
const MAX_FRAMES: u32 = 60;
/// The time between two of those frames.
const FRAME: Duration = Duration::from_millis(16);

/// The colour format of an offscreen target.
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// Why a frame couldn't be rendered or encoded.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    /// The GPU device, the frame or the readback failed.
    #[error("render: {0}")]
    Gpu(String),
    /// The pixels couldn't be encoded as a PNG.
    #[error("png: {0}")]
    Png(#[from] png::EncodingError),
}

/// A node of the last frame: its role, accessible name and rect in logical pixels.
pub type Located = (Role, String, Rect);

/// A rendered frame and where the last frame put its nodes.
#[derive(Debug)]
pub struct Capture {
    /// The frame as a PNG.
    pub png: Vec<u8>,
    /// The semantic nodes of the last frame, so a caller can find a control or a
    /// row to crop or to point at.
    pub nodes: Vec<Located>,
}

/// Renders `size` logical pixels at `scale` and returns the frame as a PNG.
/// `draw` runs inside every frame's `Ui`; the window is the whole target, and
/// what `draw` leaves unpainted is transparent (there is no desktop behind it).
/// Frames run on one `UiStore` at 16 ms steps until the surface asks for no more
/// repaint (so an overlay's open motion has played out), then the last one is
/// drawn twice, a warm-up and the capture, as the gallery's dump does.
///
/// # Errors
/// [`RenderError`] when there is no GPU device or a step fails.
pub fn png(
    size: (f32, f32),
    scale: f32,
    draw: impl FnMut(&mut Ui<'_>),
) -> Result<Vec<u8>, RenderError> {
    Ok(capture(size, scale, draw, 2, |_, _| Vec::new())?.png)
}

/// [`png`] with input: before frame `n` (from 0) `script` is given `n` and the
/// nodes of the frame before it and returns the events that frame receives (a
/// pointer move, a click). At least `min_frames` frames run, so the effect of
/// the last event settles.
///
/// # Errors
/// [`RenderError`] when there is no GPU device or a step fails.
pub fn capture(
    size: (f32, f32),
    scale: f32,
    mut draw: impl FnMut(&mut Ui<'_>),
    min_frames: u32,
    mut script: impl FnMut(u32, &[Located]) -> Vec<Event>,
) -> Result<Capture, RenderError> {
    let physical = (
        (size.0 * scale).round() as u32,
        (size.1 * scale).round() as u32,
    );
    let mut gpu =
        pollster::block_on(Gpu::new(gpu::instance(None), None)).map_err(RenderError::Gpu)?;
    let mut text = fonts::text_cache();
    let mut frame = FrameRenderer::new(&mut gpu, FORMAT);

    let mut store = UiStore::default();
    let strings = StringTable::default();
    let shortcuts = Shortcuts::default();
    let mut display = None;
    let mut nodes: Vec<Located> = Vec::new();
    for n in 0..MAX_FRAMES {
        let input = lune_ui::input::RawInput {
            size,
            scale,
            time: FRAME * n,
            focused: true,
            events: script(n, &nodes),
        };
        let config = FrameConfig {
            theme: THEME,
            tier: MotionTier::Full,
            busy_cadence: Cadence::BUSY,
            strings: &strings,
            arg_format: &DisplayFormat,
            keymap: Keymap::MAC,
            shortcuts: &shortcuts,
        };
        let mut ui = Ui::begin(&mut store, &input, config, &mut text);
        draw(&mut ui);
        let (scene, out) = ui.finish();
        display = Some(scene);
        nodes = out
            .tree
            .nodes
            .iter()
            .map(|node| (node.role, node.name.clone(), node.bounds))
            .collect();
        // One frame past the first: the first only registers the hit regions.
        if n >= min_frames.max(1) && out.repaint == Repaint::Idle {
            break;
        }
    }
    let display = display.ok_or_else(|| RenderError::Gpu("no frame ran".to_owned()))?;

    let target = dump::target(&gpu.device, FORMAT, physical);
    let view = target.create_view(&Default::default());
    let params = FrameParams {
        size: physical,
        scale,
        blur_sigma: BLUR_SIGMA,
        saturation: BLUR_SATURATION,
        ..FrameParams::default()
    };
    for _ in 0..2 {
        frame
            .draw_with(&mut gpu, &mut text, &display, &view, params, &mut [])
            .map_err(RenderError::Gpu)?;
        gpu.end_frame(&mut text);
    }
    let rgba = dump::read_rgba(&gpu.device, &gpu.queue, &target).map_err(RenderError::Gpu)?;
    Ok(Capture {
        png: encode_png(physical, &rgba)?,
        nodes,
    })
}

/// Encodes `rgba` (8 bits per channel, `size` wide and high) as a PNG.
///
/// # Errors
/// [`RenderError::Png`] when `rgba` doesn't match `size`.
pub fn encode_png(size: (u32, u32), rgba: &[u8]) -> Result<Vec<u8>, RenderError> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, size.0, size.1);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    writer.finish()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame's width and height from a PNG's header.
    fn png_size(bytes: &[u8]) -> (u32, u32) {
        let reader = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .expect("a PNG");
        let info = reader.info();
        (info.width, info.height)
    }

    #[test]
    fn encode_png_round_trips_the_size_and_rejects_a_mismatch() {
        let png = encode_png((2, 3), &[7; 24]).expect("encodes");
        assert_eq!(png_size(&png), (2, 3));
        assert!(encode_png((2, 3), &[7; 23]).is_err());
    }

    /// Needs a GPU device (Metal): `cargo test -p chonkfs-app -- --ignored`.
    #[test]
    #[ignore = "needs a GPU device"]
    fn one_frame_renders_to_a_png_of_the_asked_size() {
        for scale in [1.0, 2.0] {
            let bytes = png((120.0, 80.0), scale, |ui| {
                let window = ui.painter().window;
                ui.painter().on(lune_ui::scene::LayerId::Base);
                ui.painter().fill(window, 0.0, [0x3A, 0x3C, 0x44, 0xFF]);
            })
            .expect("renders");
            let want = ((120.0 * scale) as u32, (80.0 * scale) as u32);
            assert_eq!(png_size(&bytes), want);
        }
    }
}
