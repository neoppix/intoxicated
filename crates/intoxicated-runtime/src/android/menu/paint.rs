//! The menu's canvas: boxes and text into opaque pixels, drawn by the
//! CPU only when something in the menu changed. Lengths are in points; one
//! point is `scale` pixels.

use std::collections::HashMap;

pub(super) type Colour = u32;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub(super) const fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }

    pub(super) fn has(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    pub(super) fn and(&self, o: &Rect) -> Rect {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        let (r, b) = ((self.x + self.w).min(o.x + o.w), (self.y + self.h).min(o.y + o.h));
        Rect::new(x, y, (r - x).max(0.0), (b - y).max(0.0))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Weight {
    Medium,
    Bold,
}

type Glyph = (fontdue::Metrics, Vec<u8>);

/// Roblox's own typeface, from the APK, with the glyphs drawn so far.
pub(super) struct Fonts {
    medium: fontdue::Font,
    bold: fontdue::Font,
    glyphs: HashMap<(char, u32, Weight), Glyph>,
}

impl Fonts {
    pub(super) fn load() -> Result<Fonts, String> {
        let dir = crate::android::assets::fonts_on_disk()?;
        let read = |leaf: &str| {
            let path = dir.join(leaf);
            let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).map_err(|e| format!("{leaf}: {e}"))
        };
        Ok(Fonts { medium: read("BuilderSans-Medium.otf")?, bold: read("BuilderSans-Bold.otf")?, glyphs: HashMap::new() })
    }

    fn font(&self, w: Weight) -> &fontdue::Font {
        match w {
            Weight::Medium => &self.medium,
            Weight::Bold => &self.bold,
        }
    }
}

pub(super) struct Canvas<'a> {
    pub w: usize,
    pub h: usize,
    /// `0xRRGGBB`, row by row.
    pub pixels: Vec<u32>,
    pub scale: f32,
    /// Nothing is drawn outside it (points).
    pub clip: Rect,
    /// None in tests: text then takes room and leaves no mark.
    fonts: Option<&'a mut Fonts>,
}

fn mix(under: u32, over: Colour, a: f32) -> u32 {
    let ch = |s: u32| {
        let (u, o) = ((under >> s & 255) as f32, (over >> s & 255) as f32);
        ((u + (o - u) * a + 0.5) as u32) << s
    };
    ch(16) | ch(8) | ch(0)
}

impl<'a> Canvas<'a> {
    pub(super) fn new(w: f32, h: f32, scale: f32, fonts: Option<&'a mut Fonts>) -> Canvas<'a> {
        let (pw, ph) = ((w * scale).round() as usize, (h * scale).round() as usize);
        Canvas { w: pw, h: ph, pixels: vec![0; pw * ph], scale, clip: Rect::new(0.0, 0.0, w, h), fonts }
    }

    /// The pixels `r` may touch: x and y ranges.
    fn span(&self, r: Rect) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
        let s = self.scale;
        // The clip on whole pixels, as `fill` puts the lines around it.
        let part = |at: f32, long: f32, clip: f32, clip_long: f32, most: usize| {
            let from = (at * s).floor().max((clip * s).round()).max(0.0) as usize;
            let to = ((at + long) * s).ceil().min(((clip + clip_long) * s).round()).max(0.0) as usize;
            let to = to.min(most);
            from.min(to)..to
        };
        (part(r.x, r.w, self.clip.x, self.clip.w, self.w), part(r.y, r.h, self.clip.y, self.clip.h, self.h))
    }

    /// A box on whole pixels, at least one thick.
    pub(super) fn fill(&mut self, r: Rect, colour: Colour) {
        let s = self.scale;
        let snap = |v: f32| (v * s).round() / s;
        let (x, y) = (snap(r.x), snap(r.y));
        let (w, h) = ((snap(r.x + r.w) - x).max(1.0 / s), (snap(r.y + r.h) - y).max(1.0 / s));
        // Half a pixel in, so rounding never takes in the next one.
        let e = 0.25 / s;
        let (xs, ys) = self.span(Rect::new(x + e, y + e, w - 2.0 * e, h - 2.0 * e));
        for y in ys {
            self.pixels[y * self.w + xs.start..y * self.w + xs.end].fill(colour);
        }
    }

    /// A line `wide` points thick with round ends.
    pub(super) fn stroke(&mut self, a: (f32, f32), b: (f32, f32), wide: f32, colour: Colour) {
        let r = 0.5 * wide;
        let (x, y) = (a.0.min(b.0) - r, a.1.min(b.1) - r);
        let (xs, ys) = self.span(Rect::new(x, y, a.0.max(b.0) + r - x, a.1.max(b.1) + r - y));
        let s = self.scale;
        let (dx, dy) = ((b.0 - a.0) * s, (b.1 - a.1) * s);
        for py in ys {
            for px in xs.clone() {
                let (vx, vy) = (px as f32 + 0.5 - a.0 * s, py as f32 + 0.5 - a.1 * s);
                let t = ((vx * dx + vy * dy) / (dx * dx + dy * dy).max(1e-6)).clamp(0.0, 1.0);
                let cover = (r * s + 0.5 - (vx - t * dx).hypot(vy - t * dy)).clamp(0.0, 1.0);
                let p = &mut self.pixels[py * self.w + px];
                *p = mix(*p, colour, cover);
            }
        }
    }

    pub(super) fn width(&self, text: &str, size: f32, weight: Weight) -> f32 {
        match &self.fonts {
            Some(f) => {
                let font = f.font(weight);
                text.chars().map(|c| font.metrics(c, size * self.scale).advance_width).sum::<f32>() / self.scale
            }
            None => text.chars().count() as f32 * size * 0.5,
        }
    }

    /// One line of text whose capitals are centred on `mid`.
    pub(super) fn text(&mut self, x: f32, mid: f32, size: f32, weight: Weight, colour: Colour, text: &str) {
        let Some(fonts) = self.fonts.take() else { return };
        let px = size * self.scale;
        // A capital is about 0.7 of the size tall.
        let base = (mid * self.scale + 0.35 * px).round() as i32;
        let mut pen = x * self.scale;
        let (xs, ys) = self.span(self.clip);
        for c in text.chars() {
            let key = (c, px.to_bits(), weight);
            if !fonts.glyphs.contains_key(&key) {
                let g = fonts.font(weight).rasterize(c, px);
                fonts.glyphs.insert(key, g);
            }
            let (m, cover) = &fonts.glyphs[&key];
            let (left, top) = (pen.round() as i32 + m.xmin, base - m.ymin - m.height as i32);
            for (i, &a) in cover.iter().enumerate() {
                let (px_, py) = (left + (i % m.width) as i32, top + (i / m.width) as i32);
                if a == 0 || px_ < xs.start as i32 || px_ >= xs.end as i32 || py < ys.start as i32 || py >= ys.end as i32 {
                    continue;
                }
                let p = &mut self.pixels[py as usize * self.w + px_ as usize];
                *p = mix(*p, colour, a as f32 / 255.0);
            }
            pen += m.advance_width;
        }
        self.fonts = Some(fonts);
    }

    pub(super) fn text_right(&mut self, right: f32, mid: f32, size: f32, weight: Weight, colour: Colour, text: &str) {
        let w = self.width(text, size, weight);
        self.text(right - w, mid, size, weight, colour, text);
    }

    /// `text` broken at spaces into lines of at most `width`.
    pub(super) fn wrap(&self, text: &str, size: f32, weight: Weight, width: f32) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        for word in text.split_whitespace() {
            if let Some(last) = lines.last_mut() {
                let longer = format!("{last} {word}");
                if self.width(&longer, size, weight) <= width {
                    *last = longer;
                    continue;
                }
            }
            lines.push(word.to_string());
        }
        lines
    }
}
