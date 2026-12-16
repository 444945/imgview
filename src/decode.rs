//! Decoding every supported format into pre-composited 0RGB frames.
//!
//! Pixels are stored as `u32` 0x00RRGGBB (what softbuffer presents) with alpha
//! already blended over the background and embedded ICC profiles converted to
//! sRGB, so drawing is a plain copy/scale and each pixel costs exactly 4 bytes.

use std::{
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
    sync::Arc,
    time::Duration,
};

use image::{
    AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits,
    codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder},
    metadata::Orientation,
};
use moxcms::{ColorProfile, Layout, ProfileText, TransformOptions};
use rayon::prelude::*;
#[cfg(feature = "svg")]
use resvg::{tiny_skia, usvg};

use crate::theme;

/// Stop decoding animation frames past this many bytes of decoded pixels.
const MAX_ANIM_BYTES: usize = 1 << 30;

const EXTENSIONS: &[&str] = &[
    "png", "apng", "jpg", "jpeg", "jpe", "jfif", "gif", "webp", "avif", "jxl", "bmp", "ico",
    "tif", "tiff", "tga", "pnm", "pbm", "pgm", "ppm", "pam", "hdr", "exr", "dds", "qoi", "ff",
];
#[cfg(feature = "svg")]
const SVG_EXTENSIONS: &[&str] = &["svg", "svgz"];
#[cfg(not(feature = "svg"))]
const SVG_EXTENSIONS: &[&str] = &[];

pub fn is_supported(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        EXTENSIONS.iter().chain(SVG_EXTENSIONS).any(|x| x.eq_ignore_ascii_case(e))
    })
}

pub struct Frame {
    pub pixels: Vec<u32>,
    pub delay: Duration,
}

/// Details shown in the footer.
#[derive(Default)]
pub struct Info {
    pub format: String,
    /// Pixel layout as stored in the file, e.g. "Rgb8", "Rgba16".
    pub color: String,
    /// Name of the embedded colour profile, if any.
    pub profile: Option<String>,
    pub file_size: u64,
    /// Human-readable EXIF fields (camera, lens, exposure, date), in display order.
    pub exif: Vec<String>,
}

pub struct Picture {
    /// Full-resolution size (what the image "is"; zoom is relative to this).
    pub width: u32,
    pub height: u32,
    /// Size of the stored pixels: smaller than width×height when a JPEG was
    /// decoded at reduced scale because the screen can't show more anyway.
    pub pw: u32,
    pub ph: u32,
    pub frames: Vec<Frame>,
    pub info: Info,
}

impl Picture {
    fn still(width: u32, height: u32, pixels: Vec<u32>, info: Info) -> Self {
        let frames = vec![Frame { pixels, delay: Duration::ZERO }];
        Picture { width, height, pw: width, ph: height, frames, info }
    }

    pub fn reduced(&self) -> bool {
        self.pw < self.width || self.ph < self.height
    }

    pub fn bytes(&self) -> usize {
        self.frames.iter().map(|f| f.pixels.len() * 4).sum()
    }

    /// Mirror horizontally if `flip`, then rotate clockwise `rot` quarter turns.
    pub fn transform(&mut self, rot: u8, flip: bool) {
        for f in &mut self.frames {
            let px = std::mem::take(&mut f.pixels);
            f.pixels = orient(px, self.pw as usize, self.ph as usize, rot, flip).0;
        }
        if rot % 2 == 1 {
            std::mem::swap(&mut self.width, &mut self.height);
            std::mem::swap(&mut self.pw, &mut self.ph);
        }
    }
}

/// EXIF orientation as (clockwise quarter turns, applied after a horizontal mirror).
fn orientation_ops(o: Orientation) -> (u8, bool) {
    match o {
        Orientation::NoTransforms => (0, false),
        Orientation::Rotate90 => (1, false),
        Orientation::Rotate180 => (2, false),
        Orientation::Rotate270 => (3, false),
        Orientation::FlipHorizontal => (0, true),
        Orientation::FlipVertical => (2, true),
        Orientation::Rotate90FlipH => (3, true),
        Orientation::Rotate270FlipH => (1, true),
    }
}

/// Mirror (if `flip`) then rotate a w×h buffer; returns the new buffer and size.
fn orient(mut px: Vec<u32>, w: usize, h: usize, rot: u8, flip: bool) -> (Vec<u32>, usize, usize) {
    if flip {
        px.par_chunks_mut(w).for_each(<[u32]>::reverse);
    }
    match rot % 4 {
        0 => (px, w, h),
        2 => {
            px.reverse();
            (px, w, h)
        }
        r => {
            let mut out = vec![0u32; w * h];
            out.par_chunks_mut(h).enumerate().for_each(|(y, row)| {
                if r == 1 {
                    // Clockwise: new (y, x) = old (h-1-x, y).
                    for (x, o) in row.iter_mut().enumerate() {
                        *o = px[(h - 1 - x) * w + y];
                    }
                } else {
                    // Counter-clockwise: new (y, x) = old (x, w-1-y).
                    let sx = w - 1 - y;
                    for (x, o) in row.iter_mut().enumerate() {
                        *o = px[x * w + sx];
                    }
                }
            });
            (out, h, w)
        }
    }
}

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

enum Kind {
    #[cfg(feature = "svg")]
    Svg,
    Jxl(BufReader<File>),
    Raster(BufReader<File>, ImageFormat),
}

fn detect(path: &Path) -> Res<Kind> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    #[cfg(feature = "svg")]
    if ext == "svg" || ext == "svgz" {
        return Ok(Kind::Svg);
    }
    #[cfg(not(feature = "svg"))]
    if ext == "svg" || ext == "svgz" {
        return Err("SVG support not compiled in (build with --features svg)".into());
    }
    let mut file = BufReader::with_capacity(64 * 1024, File::open(path)?);
    let head = file.fill_buf()?;
    if head.starts_with(&[0xff, 0x0a]) || head.starts_with(b"\0\0\0\x0cJXL ") {
        return Ok(Kind::Jxl(file));
    }
    let format = image::guess_format(head)
        .ok()
        .or_else(|| ImageFormat::from_extension(&ext))
        .ok_or("unrecognised image format")?;
    Ok(Kind::Raster(file, format))
}

/// Displayed size of an image, from its header only (cheap). Used to size the
/// window before the full decode finishes.
pub fn probe(path: &Path) -> Option<(u32, u32)> {
    match detect(path).ok()? {
        #[cfg(feature = "svg")]
        Kind::Svg => svg_tree(path).ok().map(|t| svg_raster_size(&t).0),
        Kind::Jxl(f) => Some(jxl_oxide::integration::JxlDecoder::new(f).ok()?.dimensions()),
        // The AVIF decoder decodes the whole image up front; read the size box.
        Kind::Raster(mut f, ImageFormat::Avif) => avif_size(f.fill_buf().ok()?),
        Kind::Raster(f, format) => {
            let mut dec = ImageReader::with_format(f, format).into_decoder().ok()?;
            let (w, h) = dec.dimensions();
            let (rot, _) = orientation_ops(dec.orientation().unwrap_or(Orientation::NoTransforms));
            Some(if rot % 2 == 1 { (h, w) } else { (w, h) })
        }
    }
}

/// Image size from the AVIF `ispe` (image spatial extents) properties. Grid
/// images also carry one per tile, so take the largest.
fn avif_size(head: &[u8]) -> Option<(u32, u32)> {
    let be = |b: &[u8]| u32::from_be_bytes(b.try_into().unwrap());
    head.windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"ispe")
        // "ispe", 4 bytes version/flags, then width and height.
        .filter_map(|(i, _)| head.get(i + 8..i + 16))
        .map(|b| (be(&b[..4]), be(&b[4..])))
        .max_by_key(|&(w, h)| w as u64 * h as u64)
}

/// Decodes `path`. `screen` is the largest size it will be shown at when
/// fitted; JPEGs much larger than that are decoded at 1/2..1/8 scale. `None`
/// forces full resolution.
pub fn load(path: &Path, screen: Option<(u32, u32)>) -> Result<Picture, String> {
    // Decoders are fed arbitrary files; a panic in one must not take the
    // viewer down with it.
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| load_inner(path, screen)))
        .map_err(|_| "decoder crashed on this file".to_string())?;
    let mut pic = res.map_err(|e| e.to_string())?;
    if pic.pw == 0 || pic.ph == 0 {
        return Err("image has no pixels".into());
    }
    pic.info.file_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    Ok(pic)
}

#[cfg_attr(not(feature = "turbojpeg"), allow(unused_variables))]
fn load_inner(path: &Path, screen: Option<(u32, u32)>) -> Res<Picture> {
    let (file, format) = match detect(path)? {
        #[cfg(feature = "svg")]
        Kind::Svg => return load_svg(path),
        Kind::Jxl(f) => {
            let mut dec = jxl_oxide::integration::JxlDecoder::new(f)?;
            // jxl-oxide reports the profile of what it renders, so this both
            // labels and colour-manages wide-gamut JXLs.
            let (info, icc) = info(&mut dec, "JPEG XL");
            // jxl-oxide already renders in the codestream's orientation, which
            // takes precedence over EXIF in JPEG XL.
            return still(dec, info, icc, false);
        }
        Kind::Raster(f, format) => (f, format),
    };
    let name = format_name(format);
    match format {
        #[cfg(feature = "turbojpeg")]
        ImageFormat::Jpeg => {
            drop(file);
            // libjpeg-turbo can't do e.g. CMYK -> RGB; fall back to zune-jpeg.
            load_jpeg(path, screen).or_else(|_| {
                let reader = ImageReader::with_format(BufReader::new(File::open(path)?), format);
                generic(reader, name)
            })
        }
        ImageFormat::Gif => {
            let mut dec = GifDecoder::new(file)?;
            let (info, icc) = info(&mut dec, name);
            frames(dec.into_frames(), info, icc)
        }
        ImageFormat::Png => {
            let mut dec = PngDecoder::with_limits(file, Limits::no_limits())?;
            if dec.is_apng()? {
                let (info, icc) = info(&mut dec, "APNG");
                frames(dec.apng()?.into_frames(), info, icc)
            } else {
                let (info, icc) = info(&mut dec, name);
                still(dec, info, icc, true)
            }
        }
        ImageFormat::WebP => {
            let mut dec = WebPDecoder::new(file)?;
            let (info, icc) = info(&mut dec, name);
            if dec.has_animation() {
                frames(dec.into_frames(), info, icc)
            } else {
                still(dec, info, icc, true)
            }
        }
        _ => generic(ImageReader::with_format(file, format), name),
    }
}

fn generic<R: BufRead + std::io::Seek>(mut reader: ImageReader<R>, name: &str) -> Res<Picture> {
    reader.no_limits();
    let mut dec = reader.into_decoder()?;
    let (info, icc) = info(&mut dec, name);
    still(dec, info, icc, true)
}

/// JPEG through libjpeg-turbo, straight into the display buffer, at the
/// smallest 1/N scale that still covers `screen` when fitted.
#[cfg(feature = "turbojpeg")]
fn load_jpeg(path: &Path, screen: Option<(u32, u32)>) -> Res<Picture> {
    use turbojpeg::{Decompressor, Image, PixelFormat, ScalingFactor};

    let data = std::fs::read(path)?;
    // Metadata (EXIF, ICC, orientation) from the header via the image crate.
    let mut meta = image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(&data[..]))?;
    let (mut info, icc) = info(&mut meta, "JPEG");
    let (rot, flip) = orientation_ops(meta.orientation().unwrap_or(Orientation::NoTransforms));
    drop(meta);

    let mut dec = Decompressor::new()?;
    let header = dec.read_header(&data)?;
    let (ow, oh) = match rot % 2 {
        1 => (header.height, header.width),
        _ => (header.width, header.height),
    };
    // Fitted on screen the image shows at most max(ow/sw, oh/sh) times
    // smaller, so any 1/f with f <= that ratio loses nothing visible.
    let f = screen.map_or(1, |(sw, sh)| {
        let ratio = (ow as f64 / sw.max(1) as f64).max(oh as f64 / sh.max(1) as f64);
        [8, 4, 2].into_iter().find(|&f| f as f64 <= ratio).unwrap_or(1)
    });
    let factor = ScalingFactor::new(1, f);
    dec.set_scaling_factor(factor)?;
    let scaled = header.scaled(factor);
    let (w, h) = (scaled.width, scaled.height);

    let (profile, xf) = color_profile(icc.as_deref(), Layout::Rgb);
    info.profile = profile;
    let pixels = if xf.is_none() && cfg!(target_endian = "little") {
        // BGRX in little-endian memory is exactly our 0RGB u32: no conversion pass.
        let mut px = vec![0u32; w * h];
        let out = Image {
            pixels: bytemuck::cast_slice_mut(&mut px[..]),
            width: w,
            pitch: w * 4,
            height: h,
            format: PixelFormat::BGRX,
        };
        dec.decompress(&data, out)?;
        px.par_iter_mut().for_each(|p| *p &= 0xff_ffff); // X byte is 0xff
        px
    } else {
        let mut raw = vec![0u8; w * h * 3];
        let out = Image { pixels: &mut raw[..], width: w, pitch: w * 3, height: h, format: PixelFormat::RGB };
        dec.decompress(&data, out)?;
        to_px(&raw, 3, xf.as_ref())
    };
    drop(data);
    let (pixels, pw, ph) = orient(pixels, w, h, rot, flip);
    Ok(Picture {
        width: ow as u32,
        height: oh as u32,
        pw: pw as u32,
        ph: ph as u32,
        frames: vec![Frame { pixels, delay: Duration::ZERO }],
        info,
    })
}

fn format_name(f: ImageFormat) -> &'static str {
    match f {
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Png => "PNG",
        ImageFormat::Gif => "GIF",
        ImageFormat::WebP => "WebP",
        ImageFormat::Avif => "AVIF",
        ImageFormat::Tiff => "TIFF",
        ImageFormat::Bmp => "BMP",
        ImageFormat::Ico => "ICO",
        ImageFormat::Tga => "TGA",
        ImageFormat::Pnm => "PNM",
        ImageFormat::Hdr => "Radiance HDR",
        ImageFormat::OpenExr => "OpenEXR",
        ImageFormat::Dds => "DDS",
        ImageFormat::Qoi => "QOI",
        ImageFormat::Farbfeld => "farbfeld",
        _ => "image",
    }
}

/// Metadata that has to be read before the decoder is consumed, plus the raw
/// ICC profile.
fn info(dec: &mut impl ImageDecoder, format: &str) -> (Info, Option<Vec<u8>>) {
    let info = Info {
        format: format.into(),
        color: format!("{:?}", dec.original_color_type()),
        exif: dec.exif_metadata().ok().flatten().map(exif_summary).unwrap_or_default(),
        ..Default::default()
    };
    (info, dec.icc_profile().ok().flatten())
}

fn exif_summary(raw: Vec<u8>) -> Vec<String> {
    use exif::{In, Tag};
    let Ok(ex) = exif::Reader::new().read_raw(raw) else { return Vec::new() };
    let get = |tag| {
        ex.get_field(tag, In::PRIMARY).map(|f| {
            f.display_value().with_unit(&ex).to_string().trim_matches('"').trim().to_string()
        })
    };
    let mut out = Vec::new();
    let make = get(Tag::Make).unwrap_or_default();
    let model = get(Tag::Model).unwrap_or_default();
    // Many cameras repeat the make inside the model ("Canon" + "Canon EOS R5").
    let camera = if model.to_lowercase().starts_with(&make.to_lowercase()) {
        model
    } else {
        format!("{make} {model}")
    };
    if !camera.trim().is_empty() {
        out.push(camera.trim().to_string());
    }
    if let Some(lens) = get(Tag::LensModel).filter(|l| !l.is_empty()) {
        out.push(lens);
    }
    let exposure: Vec<String> = [
        get(Tag::FocalLength),
        get(Tag::FNumber),
        get(Tag::ExposureTime),
        get(Tag::PhotographicSensitivity).map(|v| format!("ISO {v}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !exposure.is_empty() {
        out.push(exposure.join("  "));
    }
    if let Some(date) = get(Tag::DateTimeOriginal).or_else(|| get(Tag::DateTime)) {
        out.push(date);
    }
    out
}

// ---- colour management ------------------------------------------------------

/// An ICC -> sRGB transform for 8-bit pixels.
struct Xform {
    t: Arc<moxcms::Transform8BitExecutor>,
    dst_channels: usize,
}

fn channels(l: Layout) -> usize {
    match l {
        Layout::Gray => 1,
        Layout::GrayAlpha => 2,
        Layout::Rgb => 3,
        _ => 4,
    }
}

fn profile_name(p: &ColorProfile) -> Option<String> {
    let s = match p.description.as_ref()? {
        ProfileText::PlainString(s) => s.clone(),
        ProfileText::Localizable(v) => {
            v.iter().find(|l| l.language.starts_with("en")).or(v.first())?.value.clone()
        }
        ProfileText::Description(d) => d.ascii_string.clone(),
    };
    let s = s.trim_matches(|c: char| c.is_whitespace() || c == '\0').to_string();
    (!s.is_empty()).then_some(s)
}

/// Parses an embedded profile: its display name, and a transform to sRGB
/// unless it already is (near enough) sRGB.
fn color_profile(icc: Option<&[u8]>, src: Layout) -> (Option<String>, Option<Xform>) {
    let Some(icc) = icc else { return (None, None) };
    let Ok(profile) = ColorProfile::new_from_slice(icc) else {
        return (Some("ICC (unreadable)".into()), None);
    };
    let name = Some(profile_name(&profile).unwrap_or_else(|| "ICC".into()));
    let dst = if matches!(src, Layout::Gray | Layout::Rgb) { Layout::Rgb } else { Layout::Rgba };
    let srgb = ColorProfile::new_srgb();
    let Ok(t) = profile.create_transform_8bit(src, &srgb, dst, TransformOptions::default()) else {
        return (name, None); // e.g. CMYK profile, or profile doesn't match the data
    };
    let xf = Xform { t, dst_channels: channels(dst) };

    // Skip the per-pixel work if the transform is (within rounding) a no-op:
    // run a 6×6×6 colour grid (or a grey ramp) through it.
    const LEVELS: [u8; 6] = [0, 51, 102, 153, 204, 255];
    let mut samples = Vec::new();
    match src {
        Layout::Gray | Layout::GrayAlpha => {
            for v in (0..=255u8).step_by(5) {
                samples.push(v);
                if src == Layout::GrayAlpha {
                    samples.push(255);
                }
            }
        }
        _ => {
            for r in LEVELS {
                for g in LEVELS {
                    for b in LEVELS {
                        samples.extend([r, g, b]);
                        if src == Layout::Rgba {
                            samples.push(255);
                        }
                    }
                }
            }
        }
    }
    let sc = channels(src);
    let n = samples.len() / sc;
    let mut out = vec![0u8; n * xf.dst_channels];
    if xf.t.transform(&samples, &mut out).is_err() {
        return (name, None);
    }
    let identity = (0..n).all(|i| {
        let s = &samples[i * sc..];
        let o = &out[i * xf.dst_channels..];
        let expect = if sc <= 2 { [s[0]; 3] } else { [s[0], s[1], s[2]] };
        (0..3).all(|c| o[c].abs_diff(expect[c]) <= 1)
    });
    (name, (!identity).then_some(xf))
}

// ---- pixel packing ----------------------------------------------------------

fn still(mut dec: impl ImageDecoder, mut info: Info, icc: Option<Vec<u8>>, orient: bool) -> Res<Picture> {
    let orientation = if orient { dec.orientation()? } else { Orientation::NoTransforms };
    let mut img = DynamicImage::from_decoder(dec)?;
    img.apply_orientation(orientation);
    let (width, height) = (img.width(), img.height());
    let alpha = img.color().has_alpha();
    // Take the decoded buffer as-is where possible, to avoid an extra copy.
    let (raw, layout) = match img {
        DynamicImage::ImageLuma8(b) => (b.into_raw(), Layout::Gray),
        DynamicImage::ImageLumaA8(b) => (b.into_raw(), Layout::GrayAlpha),
        DynamicImage::ImageRgb8(b) => (b.into_raw(), Layout::Rgb),
        DynamicImage::ImageRgba8(b) => (b.into_raw(), Layout::Rgba),
        other if alpha => (other.into_rgba8().into_raw(), Layout::Rgba),
        other => (other.into_rgb8().into_raw(), Layout::Rgb),
    };
    let (profile, xf) = color_profile(icc.as_deref(), layout);
    info.profile = profile;
    let pixels = to_px(&raw, channels(layout), xf.as_ref());
    Ok(Picture::still(width, height, pixels, info))
}

fn frames(it: image::Frames<'_>, mut info: Info, icc: Option<Vec<u8>>) -> Res<Picture> {
    let (profile, xf) = color_profile(icc.as_deref(), Layout::Rgba);
    info.profile = profile;
    let (mut width, mut height, mut total) = (0, 0, 0usize);
    let mut out = Vec::new();
    for f in it {
        let f = match f {
            Ok(f) => f,
            Err(e) if out.is_empty() => return Err(e.into()),
            Err(_) => break, // keep what decoded fine
        };
        let (n, d) = f.delay().numer_denom_ms();
        let ms = n.checked_div(d).unwrap_or(0);
        // Browsers treat <=10ms as "unspecified" and use 100ms.
        let delay = Duration::from_millis(if ms <= 10 { 100 } else { ms as u64 });
        let buf = f.into_buffer();
        (width, height) = buf.dimensions();
        total += buf.as_raw().len();
        out.push(Frame { pixels: to_px(buf.as_raw(), 4, xf.as_ref()), delay });
        if total > MAX_ANIM_BYTES {
            eprintln!("imgview: animation truncated at {} frames (memory cap)", out.len());
            break;
        }
    }
    if out.is_empty() {
        return Err("animation has no frames".into());
    }
    Ok(Picture { width, height, pw: width, ph: height, frames: out, info })
}

/// Packs 8-bit gray/gray+alpha/RGB/RGBA (`ch` = 1..4) into 0RGB, converting
/// colour space on the way if `xf` is set. Works in parallel chunks, so colour
/// management needs no full-size temporary buffer.
fn to_px(raw: &[u8], ch: usize, xf: Option<&Xform>) -> Vec<u32> {
    const CHUNK: usize = 16 * 1024;
    let bg = theme::background();
    let mut out = vec![0u32; raw.len() / ch];
    out.par_chunks_mut(CHUNK).zip(raw.par_chunks(CHUNK * ch)).for_each(|(o, src)| match xf {
        Some(xf) => {
            let mut tmp = vec![0u8; o.len() * xf.dst_channels];
            match xf.t.transform(src, &mut tmp) {
                Ok(()) => pack(&tmp, xf.dst_channels, o, bg),
                Err(_) => pack(src, ch, o, bg),
            }
        }
        None => pack(src, ch, o, bg),
    });
    out
}

fn pack(src: &[u8], ch: usize, out: &mut [u32], bg: u32) {
    match ch {
        1 => out.iter_mut().zip(src).for_each(|(o, &l)| *o = rgb(l, l, l)),
        2 => out.iter_mut().zip(src.as_chunks::<2>().0).for_each(|(o, p)| *o = over(p[0], p[0], p[0], p[1], bg)),
        3 => out.iter_mut().zip(src.as_chunks::<3>().0).for_each(|(o, p)| *o = rgb(p[0], p[1], p[2])),
        _ => out.iter_mut().zip(src.as_chunks::<4>().0).for_each(|(o, p)| *o = over(p[0], p[1], p[2], p[3], bg)),
    }
}

#[inline]
fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) << 16 | (g as u32) << 8 | b as u32
}

/// Straight-alpha colour composited over the background `bg`.
#[inline]
fn over(r: u8, g: u8, b: u8, a: u8, bg: u32) -> u32 {
    if a == 255 {
        return rgb(r, g, b);
    }
    let (a, inv) = (a as u32, 255 - a as u32);
    let c = |v: u8, bg: u32| (v as u32 * a + bg * inv + 127) / 255;
    (c(r, bg >> 16 & 0xff) << 16) | (c(g, bg >> 8 & 0xff) << 8) | c(b, bg & 0xff)
}

// ---- SVG --------------------------------------------------------------------

#[cfg(feature = "svg")]
fn svg_tree(path: &Path) -> Res<usvg::Tree> {
    let data = std::fs::read(path)?;
    let opt = usvg::Options { resources_dir: path.parent().map(Into::into), ..Default::default() };
    // System fonts are only scanned if the SVG actually contains text.
    let fonts = usvg::FontdbResolver::system();
    let resolvers = usvg::Resolvers { font: &fonts, ..Default::default() };
    Ok(usvg::Tree::from_data(&data, &opt, &resolvers)?)
}

/// Rasterise at >=2048px on the long side (vectors stay sharp when fitted),
/// but never beyond 8192px. Returns (pixel size, scale).
#[cfg(feature = "svg")]
fn svg_raster_size(tree: &usvg::Tree) -> ((u32, u32), f32) {
    let size = tree.size();
    let longest = size.width().max(size.height());
    let scale = (2048.0 / longest).max(1.0).min(8192.0 / longest);
    (((size.width() * scale).ceil() as u32, (size.height() * scale).ceil() as u32), scale)
}

#[cfg(feature = "svg")]
fn load_svg(path: &Path) -> Res<Picture> {
    let tree = svg_tree(path)?;
    let ((w, h), scale) = svg_raster_size(&tree);
    let mut pixmap = tiny_skia::Pixmap::new(w, h).ok_or("invalid SVG size")?;
    resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());

    // tiny-skia output is premultiplied.
    let bg = theme::background();
    let pixels = pixmap
        .data()
        .par_chunks_exact(4)
        .map(|p| {
            let inv = 255 - p[3] as u32;
            let c = |v: u8, bg: u32| v as u32 + (bg * inv + 127) / 255;
            (c(p[0], bg >> 16 & 0xff) << 16) | (c(p[1], bg >> 8 & 0xff) << 8) | c(p[2], bg & 0xff)
        })
        .collect();
    let size = tree.size();
    let info = Info {
        format: "SVG".into(),
        color: format!("vector {}×{}", size.width().round(), size.height().round()),
        ..Default::default()
    };
    Ok(Picture::still(w, h, pixels, info))
}
