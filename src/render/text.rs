//! Label rendering with `fontdue`: rasterized glyphs blended onto a tiny-skia pixmap.

use std::collections::HashMap;
use std::path::Path;

use fontdue::{Font, FontSettings};
use tiny_skia::{Color, PixmapMut};

/// DejaVu Sans Bold subset embedded in the binary. Regenerate with `assets/fonts/subset.sh`.
pub const EMBEDDED_FONT: &[u8] = include_bytes!("../../assets/fonts/DejaVuSans-Bold-hintpoint.ttf");

struct CachedGlyph {
    metrics: fontdue::Metrics,
    /// Coverage bitmap, one byte per pixel, row-major.
    bitmap: Vec<u8>,
}

/// Rasterizes text with a single font and caches glyphs by `(char, size in tenths of a pixel)`.
pub struct TextRenderer {
    font: Font,
    cache: HashMap<(char, u32), CachedGlyph>,
}

impl TextRenderer {
    /// Load the font from `path`, or the embedded subset when `path` is `None`.
    pub fn load(path: Option<&Path>) -> Result<Self, String> {
        match path {
            Some(p) => {
                let bytes = std::fs::read(p)
                    .map_err(|e| format!("failed to read font {}: {e}", p.display()))?;
                Self::from_bytes(&bytes).map_err(|e| format!("invalid font {}: {e}", p.display()))
            }
            None => Self::from_bytes(EMBEDDED_FONT).map_err(|e| format!("embedded font: {e}")),
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let font = Font::from_bytes(bytes, FontSettings::default()).map_err(str::to_string)?;
        Ok(Self {
            font,
            cache: HashMap::new(),
        })
    }

    /// Width and line height of `text` rasterized at `px` pixels.
    pub fn measure(&mut self, text: &str, px: f32) -> (f32, f32) {
        let mut width = 0.0f32;
        let mut prev = None;
        for ch in text.chars() {
            if let Some(p) = prev {
                width += self.font.horizontal_kern(p, ch, px).unwrap_or(0.0);
            }
            width += glyph(&mut self.cache, &self.font, ch, px)
                .metrics
                .advance_width;
            prev = Some(ch);
        }
        let line_height = self
            .font
            .horizontal_line_metrics(px)
            .map(|m| m.new_line_size)
            .unwrap_or(px);
        (width, line_height)
    }

    /// Blend `text` onto `pixmap`, centered at `(cx, cy)` in buffer pixels.
    pub fn draw_text_centered(
        &mut self,
        pixmap: &mut PixmapMut,
        text: &str,
        cx: f32,
        cy: f32,
        px: f32,
        color: Color,
    ) {
        let (width, line_height) = self.measure(text, px);
        let ascent = self
            .font
            .horizontal_line_metrics(px)
            .map(|m| m.ascent)
            .unwrap_or(px * 0.8);
        // Center the line box vertically, then drop to the baseline.
        let baseline = cy - line_height * 0.5 + ascent;
        let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
        let data = pixmap.data_mut();
        let (cr, cg, cb, ca) = (color.red(), color.green(), color.blue(), color.alpha());

        let mut pen_x = cx - width * 0.5;
        let mut prev = None;
        for ch in text.chars() {
            if let Some(p) = prev {
                pen_x += self.font.horizontal_kern(p, ch, px).unwrap_or(0.0);
            }
            let g = glyph(&mut self.cache, &self.font, ch, px);
            let m = g.metrics;
            let left = (pen_x + m.xmin as f32).round() as i32;
            // `ymin` is the bottom edge relative to the baseline (negative below it).
            let top = (baseline - m.height as f32 - m.ymin as f32).round() as i32;
            let (gw, gh) = (m.width as i32, m.height as i32);
            blit_glyph(data, pw, ph, &g.bitmap, gw, gh, left, top, cr, cg, cb, ca);
            pen_x += m.advance_width;
            prev = Some(ch);
        }
    }
}

fn glyph<'a>(
    cache: &'a mut HashMap<(char, u32), CachedGlyph>,
    font: &Font,
    ch: char,
    px: f32,
) -> &'a CachedGlyph {
    let key = (ch, (px * 10.0).round().max(1.0) as u32);
    cache.entry(key).or_insert_with(|| {
        let (metrics, bitmap) = font.rasterize(ch, px);
        CachedGlyph { metrics, bitmap }
    })
}

/// Source-over blend of an 8-bit coverage bitmap, with straight-alpha color `(r, g, b, a)`.
#[allow(clippy::too_many_arguments)]
fn blit_glyph(
    data: &mut [u8],
    pw: i32,
    ph: i32,
    bitmap: &[u8],
    gw: i32,
    gh: i32,
    left: i32,
    top: i32,
    cr: f32,
    cg: f32,
    cb: f32,
    ca: f32,
) {
    for row in 0..gh {
        let y = top + row;
        if y < 0 || y >= ph {
            continue;
        }
        for col in 0..gw {
            let x = left + col;
            if x < 0 || x >= pw {
                continue;
            }
            let cov = bitmap[(row * gw + col) as usize];
            if cov == 0 {
                continue;
            }
            let a = ca * (f32::from(cov) / 255.0);
            let inv = 1.0 - a;
            let px = &mut data[(y * pw + x) as usize * 4..(y * pw + x) as usize * 4 + 4];
            // Premultiplied source-over: the buffer holds premultiplied RGBA.
            px[0] = (cr * a * 255.0 + f32::from(px[0]) * inv)
                .round()
                .clamp(0.0, 255.0) as u8;
            px[1] = (cg * a * 255.0 + f32::from(px[1]) * inv)
                .round()
                .clamp(0.0, 255.0) as u8;
            px[2] = (cb * a * 255.0 + f32::from(px[2]) * inv)
                .round()
                .clamp(0.0, 255.0) as u8;
            px[3] = (ca * a * 255.0 + f32::from(px[3]) * inv)
                .round()
                .clamp(0.0, 255.0) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_font_loads_and_covers_labels() {
        let mut text = TextRenderer::load(None).expect("embedded font must parse");
        let (w, h) = text.measure("ab", 24.0);
        assert!(w > 20.0 && w < 60.0, "unexpected width {w}");
        assert!(h > 20.0 && h < 40.0, "unexpected line height {h}");
        // A blank glyph (space) must not fail and must have a positive advance.
        let (space_w, _) = text.measure(" ", 24.0);
        assert!(space_w > 1.0);
    }

    #[test]
    fn draw_text_centered_marks_the_center_pixel() {
        let mut text = TextRenderer::load(None).unwrap();
        let mut buf = vec![0u8; 64 * 64 * 4];
        {
            let mut pm = PixmapMut::from_bytes(&mut buf, 64, 64).unwrap();
            text.draw_text_centered(
                &mut pm,
                "o",
                32.0,
                32.0,
                40.0,
                Color::from_rgba8(255, 0, 0, 255),
            );
        }
        let alpha = |x: usize, y: usize| buf[(y * 64 + x) * 4 + 3];
        // The counter (hole) of "o" is at the center: it stays transparent.
        assert_eq!(alpha(32, 32), 0, "counter of 'o' must stay transparent");
        // The ring is on both sides of the center on the row through it, and nowhere in the corners.
        let left = (20..32).any(|x| alpha(x, 32) > 200);
        let right = (33..44).any(|x| alpha(x, 32) > 200);
        assert!(
            left && right,
            "ring of 'o' must be opaque on both sides of the center"
        );
        assert_eq!(alpha(2, 2), 0, "far corners stay untouched");
    }
}
