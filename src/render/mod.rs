//! Overlay rendering: a list of primitives in global logical coordinates is drawn, per output,
//! into that output's overlay buffer. CPU raster only (tiny-skia + fontdue), no GPU stack.

mod blit;
mod text;

use std::time::{Duration, Instant};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tiny_skia::{Color, PixmapMut};

use crate::layout::{Output, OutputId, OutputMap, Rect};
use crate::region::build_tiles;

pub use blit::{blend_rect_solid, rgba_to_argb8888, stroke_rect_solid, write_rect_solid};
pub use text::{TextRenderer, EMBEDDED_FONT};

/// Straight-alpha RGBA color. In configuration files: `#RGB`, `#RGBA`, `#RRGGBB` or `#RRGGBBAA`.
/// The default is fully transparent black.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn from_rgba8(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        let hex = s
            .strip_prefix('#')
            .ok_or_else(|| format!("color '{s}' must start with '#'"))?;
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("color '{s}' contains a non-hex digit"));
        }
        // Every digit was checked above, so neither closure can fail; the errors are kept typed.
        let nib = |i: usize| {
            u8::from_str_radix(&hex[i..i + 1], 16)
                .map(|v| v * 17)
                .map_err(|e| e.to_string())
        };
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|e| e.to_string());
        let (r, g, b, a) = match hex.len() {
            3 => (nib(0)?, nib(1)?, nib(2)?, 255),
            4 => (nib(0)?, nib(1)?, nib(2)?, nib(3)?),
            6 => (byte(0)?, byte(2)?, byte(4)?, 255),
            8 => (byte(0)?, byte(2)?, byte(4)?, byte(6)?),
            _ => return Err(format!("color '{s}' must have 3, 4, 6 or 8 hex digits")),
        };
        Ok(Self { r, g, b, a })
    }

    /// The color as an opaque-on-black premultiplied pixel, for single-pass tile fills.
    pub fn to_color(self) -> Color {
        Color::from_rgba8(self.r, self.g, self.b, self.a)
    }

    /// Straight-alpha channels in buffer order, for the integer blitters.
    pub fn to_bytes(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a]
    }
}

impl std::fmt::Display for Rgba {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "#{:02x}{:02x}{:02x}{:02x}",
            self.r, self.g, self.b, self.a
        )
    }
}

impl<'de> Deserialize<'de> for Rgba {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

impl Serialize for Rgba {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

/// One drawing instruction, in global logical (GL) coordinates.
#[derive(Debug, Clone, PartialEq)]
pub enum Prim {
    Fill {
        rect: Rect,
        color: Rgba,
    },
    Stroke {
        rect: Rect,
        color: Rgba,
        width: f64,
    },
    Text {
        text: String,
        center: (f64, f64),
        px: f64,
        color: Rgba,
    },
}

/// A frame to draw: the backdrop plus the primitives on top of it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scene {
    pub backdrop: Rgba,
    pub prims: Vec<Prim>,
}

impl Scene {
    /// Scene for an output outside the selection scope: the backdrop only, so the output is dimmed.
    pub fn dimmed(backdrop: Rgba) -> Self {
        Self {
            backdrop,
            prims: Vec::new(),
        }
    }
}

/// Reusable RGBA scratch buffer used to render one output frame before the swizzle to `wl_shm`.
pub struct FrameScratch {
    rgba: Vec<u8>,
    width: u32,
    height: u32,
}

impl FrameScratch {
    pub fn new() -> Self {
        Self {
            rgba: Vec::new(),
            width: 0,
            height: 0,
        }
    }

    pub fn ensure_size(&mut self, width: u32, height: u32) {
        if self.width != width || self.height != height {
            self.rgba.resize(width as usize * height as usize * 4, 0);
            self.width = width;
            self.height = height;
        }
    }

    pub fn pixmap_mut(&mut self) -> PixmapMut<'_> {
        PixmapMut::from_bytes(&mut self.rgba, self.width, self.height)
            .expect("FrameScratch dimensions match its buffer")
    }

    /// Copy the frame into a Wayland `ARGB8888` buffer.
    pub fn copy_to_argb8888(&self, dst: &mut [u8]) {
        rgba_to_argb8888(&self.rgba, dst);
    }
}

impl Default for FrameScratch {
    fn default() -> Self {
        Self::new()
    }
}

/// Draw `scene` for one output into `pixmap` (the output's buffer, sized `logical × render scale`).
///
/// Every primitive is clipped to the output and converted from GL to buffer pixels, so the same
/// scene is correct on every output regardless of its position, scale or transform.
pub fn draw_scene(pixmap: &mut PixmapMut, text: &mut TextRenderer, output: &Output, scene: &Scene) {
    let map = OutputMap::new(output);
    let scale = output.render_scale();
    let (bw, bh) = (pixmap.width() as i32, pixmap.height() as i32);
    let (pw, ph) = (pixmap.width(), pixmap.height());
    pixmap.fill(scene.backdrop.to_color());
    let out_rect = output.logical_rect;

    // GL x coordinate -> buffer pixel column, clipped to the buffer.
    let col = |gx: f64| -> i32 { (((gx - out_rect.x) * scale).round() as i32).clamp(0, bw) };
    let row = |gy: f64| -> i32 { (((gy - out_rect.y) * scale).round() as i32).clamp(0, bh) };

    for prim in &scene.prims {
        match prim {
            Prim::Fill { rect, color } => {
                if let Some(c) = rect.intersect(out_rect) {
                    blend_rect_solid(
                        pixmap.data_mut(),
                        pw,
                        ph,
                        col(c.x),
                        row(c.y),
                        col(c.right()),
                        row(c.bottom()),
                        color.to_bytes(),
                    );
                }
            }
            Prim::Stroke { rect, color, width } => {
                if rect.intersect(out_rect).is_some() {
                    let border = ((width * scale).round() as i32).max(1);
                    stroke_rect_solid(
                        pixmap.data_mut(),
                        pw,
                        ph,
                        col(rect.x),
                        row(rect.y),
                        col(rect.right()),
                        row(rect.bottom()),
                        border,
                        color.to_bytes(),
                    );
                }
            }
            Prim::Text {
                text: label,
                center,
                px,
                color,
            } => {
                if out_rect.contains_point(center.0, center.1) {
                    let (ox, oy) = map.gl_to_ol(center.0, center.1);
                    text.draw_text_centered(
                        pixmap,
                        label,
                        (ox * scale) as f32,
                        (oy * scale) as f32,
                        (px * scale) as f32,
                        color.to_color(),
                    );
                }
            }
        }
    }
}

/// Results of one benchmark scenario.
#[derive(Debug, Clone)]
pub struct BenchRow {
    pub scenario: String,
    pub width: u32,
    pub height: u32,
    pub cold_first_ms: f64,
    pub warm_avg_ms: f64,
    pub warm_p95_ms: f64,
    pub swizzle_avg_ms: f64,
}

/// Benchmark the overlay renderer on a 6×4 tile grid at three output sizes.
pub fn run_benchmark(iters: usize) -> Result<Vec<BenchRow>, String> {
    let mut text = TextRenderer::load(None)?;
    let symbols: Vec<char> = "abcdefghijklmnopqrstuvwxyz".chars().collect();
    let labels: Vec<String> = ('a'..='x').map(|c| c.to_string()).collect();

    // (name, buffer width, buffer height, scale numerator over 120)
    let scenarios = [
        ("1080p @ 1.0", 1920u32, 1080u32, 120u32),
        ("1080p @ 1.5", 2880u32, 1620u32, 180u32),
        ("2x 1080p @ 1.0", 3840u32, 1080u32, 120u32),
        ("4K @ 1.5", 5760u32, 3240u32, 180u32),
    ];

    let mut results = Vec::new();
    for (name, bw, bh, s120) in scenarios {
        let scale = f64::from(s120) / 120.0;
        let logical = Rect::new(0.0, 0.0, f64::from(bw) / scale, f64::from(bh) / scale);
        let output = Output {
            id: OutputId(0),
            name: "bench".to_string(),
            logical_rect: logical,
            physical_size: (bw as i32, bh as i32),
            integer_scale: (scale.floor() as i32).max(1),
            preferred_scale_120: Some(s120),
            transform_raw: 0,
        };
        let tiles = build_tiles(&[logical], symbols.len(), &symbols);
        let mut scene = Scene {
            backdrop: Rgba::from_rgba8(0x22, 0x22, 0x22, 0x99),
            prims: Vec::new(),
        };
        for (tile, label) in tiles.iter().zip(labels.iter()) {
            let (cx, cy) = tile.rect.center();
            scene.prims.push(Prim::Fill {
                rect: tile.rect,
                color: Rgba::from_rgba8(0x03, 0x03, 0x03, 0x44),
            });
            scene.prims.push(Prim::Stroke {
                rect: tile.rect,
                color: Rgba::from_rgba8(0x40, 0x40, 0x40, 0xc0),
                width: 1.0,
            });
            scene.prims.push(Prim::Text {
                text: label.clone(),
                center: (cx, cy),
                px: 40.0,
                color: Rgba::from_rgba8(0xff, 0xff, 0xff, 0xdd),
            });
        }

        let mut scratch = FrameScratch::new();
        scratch.ensure_size(bw, bh);
        let mut shm = vec![0u8; bw as usize * bh as usize * 4];

        let render = |text: &mut TextRenderer, scratch: &mut FrameScratch| -> f64 {
            let t0 = Instant::now();
            let mut pm = scratch.pixmap_mut();
            draw_scene(&mut pm, text, &output, &scene);
            t0.elapsed().as_secs_f64() * 1000.0
        };

        let cold = render(&mut text, &mut scratch);
        scratch.copy_to_argb8888(&mut shm);

        let mut render_times = Vec::with_capacity(iters);
        let mut swizzle_times = Vec::with_capacity(iters);
        for _ in 0..iters {
            render_times.push(Duration::from_secs_f64(
                render(&mut text, &mut scratch) / 1000.0,
            ));
            let t = Instant::now();
            scratch.copy_to_argb8888(&mut shm);
            swizzle_times.push(t.elapsed());
        }
        render_times.sort();
        swizzle_times.sort();

        results.push(BenchRow {
            scenario: name.to_string(),
            width: bw,
            height: bh,
            cold_first_ms: cold,
            warm_avg_ms: avg_ms(&render_times),
            warm_p95_ms: percentile_ms(&render_times, 0.95),
            swizzle_avg_ms: avg_ms(&swizzle_times),
        });
    }
    Ok(results)
}

fn avg_ms(samples: &[Duration]) -> f64 {
    if samples.is_empty() {
        0.0
    } else {
        samples.iter().map(Duration::as_secs_f64).sum::<f64>() * 1000.0 / samples.len() as f64
    }
}

fn percentile_ms(sorted: &[Duration], p: f64) -> f64 {
    sorted
        .first()
        .map(|_| {
            let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
            sorted[idx].as_secs_f64() * 1000.0
        })
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_parse_and_display_round_trip() {
        assert_eq!(
            Rgba::parse("#f0d").unwrap(),
            Rgba::from_rgba8(255, 0, 221, 255)
        );
        assert_eq!(
            Rgba::parse("#fffd").unwrap(),
            Rgba::from_rgba8(255, 255, 255, 221)
        );
        assert_eq!(
            Rgba::parse("#10203080").unwrap(),
            Rgba::from_rgba8(0x10, 0x20, 0x30, 0x80)
        );
        assert_eq!(Rgba::parse("#10203080").unwrap().to_string(), "#10203080");
        for bad in ["fffd", "#12", "#12345", "#gggggg", ""] {
            assert!(Rgba::parse(bad).is_err(), "{bad:?} must not parse");
        }
    }

    fn output(x: f64, y: f64, w: f64, h: f64, s120: u32) -> Output {
        Output {
            id: OutputId(1),
            name: "t".to_string(),
            logical_rect: Rect::new(x, y, w, h),
            physical_size: (
                (w * f64::from(s120) / 120.0) as i32,
                (h * f64::from(s120) / 120.0) as i32,
            ),
            integer_scale: 1,
            preferred_scale_120: Some(s120),
            transform_raw: 0,
        }
    }

    #[test]
    fn draw_scene_maps_global_coordinates_per_output() {
        // Second monitor at x = 1920, scale 1.5: a fill on the first output must not show up,
        // and a fill at local x = 100..110 logical must land on buffer columns 150..165.
        let out = output(1920.0, 0.0, 1280.0, 720.0, 180);
        let scene = Scene {
            backdrop: Rgba::from_rgba8(0, 0, 0, 255),
            prims: vec![
                Prim::Fill {
                    rect: Rect::new(0.0, 0.0, 1920.0, 1080.0),
                    color: Rgba::from_rgba8(255, 0, 0, 255),
                },
                Prim::Fill {
                    rect: Rect::new(2020.0, 10.0, 10.0, 10.0),
                    color: Rgba::from_rgba8(0, 255, 0, 255),
                },
            ],
        };
        let mut text = TextRenderer::load(None).unwrap();
        let mut buf = vec![0u8; 1920 * 1080 * 4];
        {
            let mut pm = PixmapMut::from_bytes(&mut buf, 1920, 1080).unwrap();
            draw_scene(&mut pm, &mut text, &out, &scene);
        }
        let px = |x: usize, y: usize| &buf[(y * 1920 + x) * 4..(y * 1920 + x) * 4 + 3];
        assert_eq!(
            px(0, 0)[..3],
            [0, 0, 0],
            "first monitor's fill is clipped away"
        );
        assert_eq!(
            px(150, 15)[..3],
            [0, 255, 0],
            "local (100,10) -> buffer (150,15)"
        );
        assert_eq!(px(164, 22)[..3], [0, 255, 0]);
        assert_eq!(px(165, 15)[..3], [0, 0, 0], "exclusive right edge");
        assert_eq!(
            px(150, 29)[..3],
            [0, 255, 0],
            "10 logical px = 15 buffer px"
        );
        assert_eq!(px(150, 30)[..3], [0, 0, 0], "exclusive bottom edge");
    }
}
