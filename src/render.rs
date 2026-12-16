//! View state (zoom/pan) and drawing a frame into the window buffer.
//!
//! Only the visible part of the image is ever touched: downscaling uses a SIMD
//! (and multithreaded) bilinear convolution over the visible crop, upscaling
//! uses nearest-neighbour so pixels stay crisp when zoomed in.

use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};
use rayon::prelude::*;

use crate::theme;

const MAX_ZOOM: f64 = 64.0;

#[derive(Default)]
pub struct View {
    /// `None` = fit to window (never upscaling).
    pub zoom: Option<f64>,
    pub pan: (f64, f64),
}

/// Image size and window size, in physical pixels.
#[derive(Clone, Copy)]
pub struct Dims {
    pub iw: f64,
    pub ih: f64,
    pub ww: f64,
    pub wh: f64,
}

impl View {
    pub fn fit(d: Dims) -> f64 {
        (d.ww / d.iw).min(d.wh / d.ih).min(1.0)
    }

    pub fn scale(&self, d: Dims) -> f64 {
        self.zoom.unwrap_or_else(|| Self::fit(d))
    }

    /// Top-left corner of the image in window coordinates.
    pub fn origin(&self, d: Dims) -> (f64, f64) {
        let s = self.scale(d);
        ((d.ww - d.iw * s) / 2.0 + self.pan.0, (d.wh - d.ih * s) / 2.0 + self.pan.1)
    }

    pub fn clamp_pan(&mut self, d: Dims) {
        let s = self.scale(d);
        let mx = ((d.iw * s - d.ww) / 2.0).max(0.0);
        let my = ((d.ih * s - d.wh) / 2.0).max(0.0);
        self.pan = (self.pan.0.clamp(-mx, mx), self.pan.1.clamp(-my, my));
    }

    /// Zoom by `factor`, keeping the image point under (cx, cy) fixed.
    pub fn zoom_at(&mut self, factor: f64, cx: f64, cy: f64, d: Dims) {
        let s = self.scale(d);
        let ns = (s * factor).clamp(Self::fit(d).min(0.05), MAX_ZOOM);
        self.set_zoom(ns, cx, cy, d);
    }

    pub fn set_zoom(&mut self, ns: f64, cx: f64, cy: f64, d: Dims) {
        let s = self.scale(d);
        let (x0, y0) = self.origin(d);
        let (u, v) = ((cx - x0) / s, (cy - y0) / s);
        self.zoom = Some(ns);
        self.pan = (cx - u * ns - (d.ww - d.iw * ns) / 2.0, cy - v * ns - (d.wh - d.ih * ns) / 2.0);
        self.clamp_pan(d);
    }
}

#[derive(Default)]
pub struct Renderer {
    resizer: Resizer,
    scratch: Vec<u8>,
    xmap: Vec<usize>,
}

impl Renderer {
    /// Draws `frame` (stored at `pw`×`ph`, which may be smaller than the
    /// image's full size `d.iw`×`d.ih`) into the top `d.wh` rows of `buf`.
    /// With `fast`, large downscales use plain bilinear interpolation (cost
    /// scales with the window, not the image) instead of a full convolution;
    /// returns true if it did, so the caller can redraw at full quality once
    /// interaction stops.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        buf: &mut [u32],
        bw: usize,
        frame: &[u32],
        (pw, ph): (u32, u32),
        view: &View,
        d: Dims,
        fast: bool,
    ) -> bool {
        buf[..d.wh as usize * bw].fill(theme::background());
        let (iw, ih) = (pw as usize, ph as usize);
        // Stored pixels per full-resolution pixel.
        let (kx, ky) = (pw as f64 / d.iw, ph as f64 / d.ih);
        let s = view.scale(d);
        let (x0, y0) = view.origin(d);

        // Visible destination rectangle.
        let dx0 = x0.round().max(0.0) as usize;
        let dy0 = y0.round().max(0.0) as usize;
        let dx1 = (x0 + d.iw * s).round().min(d.ww) as usize;
        let dy1 = (y0 + d.ih * s).round().min(d.wh) as usize;
        if dx1 <= dx0 || dy1 <= dy0 {
            return false;
        }
        let (dw, dh) = (dx1 - dx0, dy1 - dy0);

        // Screen pixels per stored pixel.
        let ps = s / kx;
        if ps < 1.0 {
            // Matching source crop (in stored pixels) for the visible region.
            let sx = ((dx0 as f64 - x0) / s * kx).clamp(0.0, pw as f64);
            let sy = ((dy0 as f64 - y0) / s * ky).clamp(0.0, ph as f64);
            let sw = (dw as f64 / s * kx).min(pw as f64 - sx);
            let sh = (dh as f64 / s * ky).min(ph as f64 - sy);
            let src = ImageRef::new(iw as u32, ih as u32, bytemuck::cast_slice(frame), PixelType::U8x4)
                .expect("frame size");
            let mut scratch = std::mem::take(&mut self.scratch);
            scratch.resize(dw * dh * 4, 0);
            let mut dst = Image::from_vec_u8(dw as u32, dh as u32, scratch, PixelType::U8x4)
                .expect("scratch size");
            // Convolution reads every source pixel under the view; only worth
            // skipping when that is many times the window's pixel count.
            let approx = fast && ps < 0.5;
            let alg = match approx {
                true => ResizeAlg::Interpolation(FilterType::Bilinear),
                false => ResizeAlg::Convolution(FilterType::Bilinear),
            };
            let opts = ResizeOptions::new()
                .resize_alg(alg)
                .use_alpha(false) // pixels are opaque 0RGB, the top byte is not alpha
                .crop(sx, sy, sw, sh);
            if let Err(e) = self.resizer.resize(&src, &mut dst, &opts) {
                eprintln!("imgview: resize failed: {e}");
            }
            let out = dst.into_vec();
            let bytes: &mut [u8] = bytemuck::cast_slice_mut(buf);
            for (row, src_row) in out.chunks_exact(dw * 4).enumerate() {
                let o = ((dy0 + row) * bw + dx0) * 4;
                bytes[o..o + dw * 4].copy_from_slice(src_row);
            }
            self.scratch = out;
            approx
        } else {
            let map = |dst: usize, origin: f64, k: f64, max: usize| {
                (((dst as f64 + 0.5 - origin) / s * k) as usize).min(max - 1)
            };
            self.xmap.clear();
            self.xmap.extend((dx0..dx1).map(|x| map(x, x0, kx, iw)));
            let xmap = &self.xmap;
            buf[dy0 * bw..dy1 * bw].par_chunks_mut(bw).enumerate().for_each(|(i, row)| {
                let sy = map(dy0 + i, y0, ky, ih);
                let src = &frame[sy * iw..(sy + 1) * iw];
                for (px, &sx) in row[dx0..dx1].iter_mut().zip(xmap) {
                    *px = src[sx];
                }
            });
            false
        }
    }
}


/// Crossfade: `dst = from * (1 - t) + to * t`, with `t` in 0..=256.
pub fn blend(dst: &mut [u32], from: &[u32], to: &[u32], t: u32) {
    const CHUNK: usize = 16 * 1024;
    let u = 256 - t;
    dst.par_chunks_mut(CHUNK).zip(from.par_chunks(CHUNK)).zip(to.par_chunks(CHUNK)).for_each(|((d, a), b)| {
        for ((d, &a), &b) in d.iter_mut().zip(a).zip(b) {
            // Red+blue and green in parallel lanes of one u32.
            let rb = (((a & 0xff00ff) * u + (b & 0xff00ff) * t) >> 8) & 0xff00ff;
            let g = (((a & 0x00ff00) * u + (b & 0x00ff00) * t) >> 8) & 0x00ff00;
            *d = rb | g;
        }
    });
}
