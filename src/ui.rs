//! Footer bar: system sans font rasterised with fontdue, glyphs cached.

use std::collections::HashMap;

use fontdue::{Font, FontSettings, Metrics};

/// Footer height in logical pixels: one line of text.
const FOOTER_LOGICAL: f64 = 24.0;
const FONT_LOGICAL: f32 = 12.5;
const PAD_LOGICAL: f32 = 10.0;
const GAP_LOGICAL: f32 = 18.0;

pub const BAR_BG: u32 = 0x111111;
const BAR_BORDER: u32 = 0x2a2a2a;
const TEXT: u32 = 0xe6e6e6;
const TEXT_DIM: u32 = 0x8a8a8a;

/// Controls hint, longest first; the longest that fits is shown.
const CONTROLS: &[&str] = &[
    "←/→ navigate   0 fit   1 1:1   r rotate   m mirror   s slideshow   f fullscreen   i hide   q quit",
    "←/→ navigate   0 fit   1 1:1   r rotate   s slideshow   f fullscreen   q quit",
    "←/→   scroll   0 fit   r rotate   s slideshow   q quit",
];

pub fn footer_height(scale: f64) -> usize {
    (FOOTER_LOGICAL * scale).round() as usize
}

/// Finds the desktop's sans-serif font. Asks fontconfig first (so it matches
/// the rest of the desktop), else scans font dirs. Runs on a background thread.
pub fn load_system_font() -> Option<Font> {
    from_fontconfig().or_else(from_fontdb)
}

fn from_fontconfig() -> Option<Font> {
    let out = std::process::Command::new("fc-match")
        .args(["-f", "%{file}\n%{index}", "sans-serif:style=Regular"])
        .output()
        .ok()?;
    let out = String::from_utf8(out.stdout).ok()?;
    let (file, index) = out.split_once('\n')?;
    let data = std::fs::read(file).ok()?;
    let index = index.trim().parse().unwrap_or(0);
    Font::from_bytes(
        data,
        FontSettings {
            collection_index: index,
            ..Default::default()
        },
    )
    .ok()
}

fn from_fontdb() -> Option<Font> {
    use fontdb::{Database, Style};
    let mut db = Database::new();
    db.load_system_fonts();
    let preferred = [
        "Adwaita Sans",
        "Cantarell",
        "Noto Sans",
        "DejaVu Sans",
        "Liberation Sans",
    ];
    let upright = |f: &&fontdb::FaceInfo| {
        f.style == Style::Normal && f.weight.0 == 400 && !f.post_script_name.contains("Italic")
    };
    let face = preferred
        .iter()
        .find_map(|name| {
            db.faces()
                .filter(upright)
                .find(|f| f.families.iter().any(|(n, _)| n == name))
        })
        .or_else(|| db.faces().find(upright))?;
    db.with_face_data(face.id, |data, index| {
        Font::from_bytes(
            data,
            FontSettings {
                collection_index: index,
                ..Default::default()
            },
        )
        .ok()
    })?
}

pub struct Text {
    font: Font,
    cache: HashMap<(char, u32), (Metrics, Vec<u8>)>,
}

impl Text {
    pub fn new(font: Font) -> Self {
        Self {
            font,
            cache: HashMap::new(),
        }
    }

    fn glyph(&mut self, ch: char, px: f32) -> &(Metrics, Vec<u8>) {
        let font = &self.font;
        self.cache
            .entry((ch, px.to_bits()))
            .or_insert_with(|| font.rasterize(ch, px))
    }

    fn width(&mut self, s: &str, px: f32) -> f32 {
        s.chars().map(|c| self.glyph(c, px).0.advance_width).sum()
    }

    /// Draws `s` with its baseline at `y`, cutting it with "…" before `max_x`.
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        buf: &mut [u32],
        bw: usize,
        bh: usize,
        mut x: f32,
        y: f32,
        s: &str,
        px: f32,
        color: u32,
        max_x: f32,
    ) {
        let fits = x + self.width(s, px) <= max_x;
        let ell = self.width("…", px);
        for ch in s.chars() {
            let adv = self.glyph(ch, px).0.advance_width;
            if !fits && x + adv + ell > max_x {
                self.blit('…', x, y, px, color, buf, bw, bh);
                return;
            }
            self.blit(ch, x, y, px, color, buf, bw, bh);
            x += adv;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn blit(
        &mut self,
        ch: char,
        x: f32,
        y: f32,
        px: f32,
        color: u32,
        buf: &mut [u32],
        bw: usize,
        bh: usize,
    ) {
        let (m, bitmap) = self.glyph(ch, px);
        let gx = x.round() as i64 + m.xmin as i64;
        let gy = y.round() as i64 - m.height as i64 - m.ymin as i64;
        for row in 0..m.height {
            let dy = gy + row as i64;
            if dy < 0 || dy >= bh as i64 {
                continue;
            }
            for col in 0..m.width {
                let dx = gx + col as i64;
                let a = bitmap[row * m.width + col] as u32;
                if a == 0 || dx < 0 || dx >= bw as i64 {
                    continue;
                }
                let d = &mut buf[dy as usize * bw + dx as usize];
                let mix = |sh: u32| {
                    ((color >> sh & 0xff) * a + (*d >> sh & 0xff) * (255 - a) + 127) / 255
                };
                *d = mix(16) << 16 | mix(8) << 8 | mix(0);
            }
        }
    }

    /// Draws the one-line bar into the bottom `fh` rows:
    /// `count` at the far left, then `meta` (truncated as needed), and the
    /// controls hint right-aligned when there's room for it.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_footer(
        &mut self,
        buf: &mut [u32],
        bw: usize,
        bh: usize,
        fh: usize,
        scale: f64,
        count: &str,
        meta: &str,
    ) {
        let top = bh.saturating_sub(fh);
        buf[top * bw..bh * bw].fill(BAR_BG);
        if top < bh {
            buf[top * bw..(top + 1) * bw].fill(BAR_BORDER);
        }
        let s = scale as f32;
        let px = (FONT_LOGICAL * s).round();
        let (pad, gap) = (PAD_LOGICAL * s, GAP_LOGICAL * s);
        let (ascent, descent) = self
            .font
            .horizontal_line_metrics(px)
            .map_or((px * 0.8, -px * 0.2), |m| (m.ascent, m.descent));
        // Centre the text's ascent..descent span in the bar (below the border).
        let y = (top as f32 + 1.0 + (fh as f32 - 1.0 + ascent + descent) / 2.0).round();
        let right_edge = bw as f32 - pad;

        let meta_x = pad + self.width(count, px) + gap;
        let meta_w = self.width(meta, px);
        // Prefer the longest hint that fits beside the full metadata; failing
        // that, keep the shortest one if it leaves metadata most of the bar.
        let room = right_edge - meta_x;
        let hint = CONTROLS
            .iter()
            .map(|c| (*c, self.width(c, px)))
            .find(|&(_, w)| meta_w + gap * 2.0 + w <= room)
            .or_else(|| {
                let short = CONTROLS[CONTROLS.len() - 1];
                let w = self.width(short, px);
                (w <= room * 0.45).then_some((short, w))
            });

        self.draw(buf, bw, bh, pad, y, count, px, TEXT_DIM, right_edge);
        let meta_limit = hint.map_or(right_edge, |(_, w)| right_edge - w - gap * 2.0);
        self.draw(buf, bw, bh, meta_x, y, meta, px, TEXT, meta_limit);
        if let Some((hint, w)) = hint {
            self.draw(
                buf,
                bw,
                bh,
                right_edge - w,
                y,
                hint,
                px,
                TEXT_DIM,
                right_edge + 1.0,
            );
        }
    }
}
