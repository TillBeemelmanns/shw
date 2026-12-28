//! Image decoding (raster + SVG + ffmpeg fallback) and high quality resampling.

use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use fast_image_resize as fr;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader};

/// A packed 8-bit RGB or RGBA image (straight alpha).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Raster {
    pub w: u32,
    pub h: u32,
    pub ch: u8,
    pub data: Vec<u8>,
}

impl Raster {
    pub fn from_dynamic(img: DynamicImage) -> Raster {
        let (w, h) = (img.width(), img.height());
        if img.color().has_alpha() {
            let mut rgba = img.into_rgba8();
            // Fully opaque images are sent as RGB: 25% less data.
            if rgba.pixels().all(|p| p.0[3] == 255) {
                let rgb = DynamicImage::ImageRgba8(std::mem::take(&mut rgba)).into_rgb8();
                return Raster {
                    w,
                    h,
                    ch: 3,
                    data: rgb.into_raw(),
                };
            }
            Raster {
                w,
                h,
                ch: 4,
                data: rgba.into_raw(),
            }
        } else {
            Raster {
                w,
                h,
                ch: 3,
                data: img.into_rgb8().into_raw(),
            }
        }
    }

    pub fn to_rgba(&self) -> Raster {
        if self.ch == 4 {
            return self.clone();
        }
        let mut data = Vec::with_capacity((self.w * self.h * 4) as usize);
        for p in self.data.as_chunks::<3>().0 {
            data.extend_from_slice(&[p[0], p[1], p[2], 255]);
        }
        Raster {
            w: self.w,
            h: self.h,
            ch: 4,
            data,
        }
    }

    /// The pixel rows `y0..y1`, clamped to the image.
    pub fn strip(&self, y0: u32, y1: u32) -> Raster {
        let y1 = y1.min(self.h);
        let y0 = y0.min(y1);
        let stride = self.w as usize * self.ch as usize;
        Raster {
            w: self.w,
            h: y1 - y0,
            ch: self.ch,
            data: self.data[y0 as usize * stride..y1 as usize * stride].to_vec(),
        }
    }

    /// Composite an RGBA raster over a solid colour, giving opaque RGB.
    pub fn flatten(&self, bg: [u8; 3]) -> Raster {
        if self.ch != 4 {
            return self.clone();
        }
        let mut data = Vec::with_capacity((self.w * self.h * 3) as usize);
        for p in self.data.as_chunks::<4>().0 {
            let a = p[3] as u32;
            for c in 0..3 {
                let v = (p[c] as u32 * a + bg[c] as u32 * (255 - a) + 127) / 255;
                data.push(v as u8);
            }
        }
        Raster {
            w: self.w,
            h: self.h,
            ch: 3,
            data,
        }
    }

    pub fn rotate90(&self) -> Raster {
        let (w, h, ch) = (self.w as usize, self.h as usize, self.ch as usize);
        let mut data = vec![0u8; self.data.len()];
        for y in 0..h {
            for x in 0..w {
                let src = (y * w + x) * ch;
                // (x, y) -> (h - 1 - y, x) in a h-wide image
                let dst = (x * h + (h - 1 - y)) * ch;
                data[dst..dst + ch].copy_from_slice(&self.data[src..src + ch]);
            }
        }
        Raster {
            w: self.h,
            h: self.w,
            ch: self.ch,
            data,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Nearest,
    Bilinear,
    Lanczos,
}

/// Resample the source region `crop = (x, y, w, h)` (sub-pixel precise) into a
/// `dw` x `dh` raster.
pub fn resize_region(
    src: &Raster,
    crop: (f64, f64, f64, f64),
    dw: u32,
    dh: u32,
    filter: Filter,
) -> Raster {
    let dw = dw.max(1);
    let dh = dh.max(1);
    let pt = if src.ch == 4 {
        fr::PixelType::U8x4
    } else {
        fr::PixelType::U8x3
    };
    let Ok(src_ref) = fr::images::ImageRef::new(src.w, src.h, &src.data, pt) else {
        return Raster {
            w: dw,
            h: dh,
            ch: src.ch,
            data: vec![0; (dw * dh * src.ch as u32) as usize],
        };
    };
    let mut dst = fr::images::Image::new(dw, dh, pt);
    let alg = match filter {
        Filter::Nearest => fr::ResizeAlg::Nearest,
        Filter::Bilinear => fr::ResizeAlg::Convolution(fr::FilterType::Bilinear),
        Filter::Lanczos => fr::ResizeAlg::Convolution(fr::FilterType::Lanczos3),
    };
    let (cx, cy, cw, chh) = crop;
    let opts = fr::ResizeOptions::new().resize_alg(alg).crop(
        cx.max(0.0),
        cy.max(0.0),
        cw.max(1e-3),
        chh.max(1e-3),
    );
    let mut resizer = fr::Resizer::new();
    if resizer.resize(&src_ref, &mut dst, &opts).is_err() {
        return Raster {
            w: dw,
            h: dh,
            ch: src.ch,
            data: vec![0; (dw * dh * src.ch as u32) as usize],
        };
    }
    Raster {
        w: dw,
        h: dh,
        ch: src.ch,
        data: dst.into_vec(),
    }
}

/// Round RGB to the nearest multiple of `step` (a power of two) for more
/// repetitive PNG residuals. Preserves alpha and both endpoints, with at most
/// half a step of error per channel.
pub fn round_colours(img: &mut Raster, step: u8) {
    let half = step / 2;
    for pixel in img.data.chunks_exact_mut(img.ch as usize) {
        for c in &mut pixel[..3] {
            *c = if *c >= 0u8.wrapping_sub(half) {
                255
            } else {
                (*c + half) & !(step - 1)
            };
        }
    }
}

/// Resize the whole raster.
pub fn resize(src: &Raster, dw: u32, dh: u32) -> Raster {
    if src.w == dw && src.h == dh {
        return src.clone();
    }
    resize_region(
        src,
        (0.0, 0.0, src.w as f64, src.h as f64),
        dw,
        dh,
        Filter::Lanczos,
    )
}

pub struct Frame {
    pub raster: Raster,
    pub delay: Duration,
}

/// A decoded picture: raster frames (one for stills) or a vector document.
pub struct Picture {
    pub frames: Vec<Frame>,
    pub svg: Option<Arc<resvg::usvg::Tree>>,
    pub width: u32,
    pub height: u32,
    pub format: String,
}

impl Picture {
    pub fn is_animated(&self) -> bool {
        self.frames.len() > 1
    }

    /// Render the picture (first frame) at exactly `w` x `h`.
    pub fn render(&self, w: u32, h: u32) -> Raster {
        if let Some(tree) = &self.svg {
            return render_svg(
                tree,
                (0.0, 0.0, self.width as f64, self.height as f64),
                w,
                h,
            );
        }
        self.render_frame(0, w, h)
    }

    /// Render raster frame `i` at exactly `w` x `h`.
    pub fn render_frame(&self, i: usize, w: u32, h: u32) -> Raster {
        resize(&self.frames[i % self.frames.len()].raster, w, h)
    }
}

fn fontdb() -> Arc<resvg::usvg::fontdb::Database> {
    use std::sync::OnceLock;
    static DB: OnceLock<Arc<resvg::usvg::fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = resvg::usvg::fontdb::Database::new();
        db.load_system_fonts();
        // macOS' LastResort font claims every character but draws a "?" box
        let last_resort: Vec<_> = db
            .faces()
            .filter(|f| f.post_script_name.contains("LastResort"))
            .map(|f| f.id)
            .collect();
        last_resort.into_iter().for_each(|id| db.remove_face(id));
        crate::app::trace(format!("system fonts loaded ({} faces)", db.len()));
        Arc::new(db)
    })
    .clone()
}

/// Font files sufficient for headings and diagram labels: one sans-serif
/// family plus colour emoji. Loading these takes a few milliseconds, versus
/// ~100 ms to index every system font (810 faces on a stock macOS).
const UI_FONT_FILES: &[&str] = &[
    "/System/Library/Fonts/HelveticaNeue.ttc",
    "/System/Library/Fonts/Apple Color Emoji.ttc",
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-SemiBold.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/noto/NotoSans-SemiBold.ttf",
    "/usr/share/fonts/noto/NotoSans-Bold.ttf",
    "/usr/share/fonts/google-noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/google-noto/NotoSans-SemiBold.ttf",
    "/usr/share/fonts/google-noto-vf/NotoSans[wght].ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf",
    "/usr/share/fonts/noto/NotoColorEmoji.ttf",
    "/usr/share/fonts/google-noto-emoji/NotoColorEmoji.ttf",
    "/usr/share/fonts/google-noto-color-emoji-fonts/NotoColorEmoji.ttf",
];

/// One of these draws inline code in headings.
const MONO_FONT_FILES: &[&str] = &[
    "/System/Library/Fonts/Menlo.ttc",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf",
    "/usr/share/fonts/TTF/DejaVuSansMono-Bold.ttf",
    "/usr/share/fonts/dejavu/DejaVuSansMono-Bold.ttf",
    "/usr/share/fonts/dejavu-sans-mono-fonts/DejaVuSansMono-Bold.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansMono-Bold.ttf",
    "/usr/share/fonts/noto/NotoSansMono-Bold.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationMono-Bold.ttf",
];

/// Small font database for text shw typesets itself, or None if none of the
/// known fonts exist. Every generic family resolves to its sans-serif font.
fn ui_fontdb() -> Option<Arc<resvg::usvg::fontdb::Database>> {
    use std::sync::OnceLock;
    static DB: OnceLock<Option<Arc<resvg::usvg::fontdb::Database>>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = resvg::usvg::fontdb::Database::new();
        for f in UI_FONT_FILES {
            if Path::new(f).exists() {
                let _ = db.load_font_file(f);
            }
        }
        let family = db.faces().next()?.families.first()?.0.clone();
        db.set_sans_serif_family(&family);
        db.set_serif_family(&family);
        db.set_monospace_family(&family);
        if let Some(f) = MONO_FONT_FILES.iter().find(|f| Path::new(f).exists()) {
            let sans = db.len();
            let _ = db.load_font_file(f);
            let mono = db.faces().nth(sans).map(|f| f.families[0].0.clone());
            if let Some(mono) = mono {
                db.set_monospace_family(&mono);
            }
        }
        crate::app::trace(format!("ui fonts loaded ({} faces)", db.len()));
        Some(Arc::new(db))
    })
    .clone()
}

/// Characters the UI fonts cover: Latin, punctuation, symbols and emoji.
/// Anything else (CJK, Arabic, …) needs the full system font index.
fn ui_fonts_cover(text: &str) -> bool {
    text.chars().all(|c| {
        c <= '\u{024F}'
            || ('\u{2000}'..='\u{2BFF}').contains(&c)
            || c >= '\u{1F000}'
            || matches!(c, '\u{FE0F}' | '\u{200D}' | '\u{20E3}')
    })
}

fn ui_db_for(text: &str) -> Arc<resvg::usvg::fontdb::Database> {
    match ui_fontdb() {
        Some(db) if ui_fonts_cover(text) => db,
        _ => fontdb(),
    }
}

/// Does this SVG need fonts? Indexing the system fonts is the slowest part of
/// showing an SVG, so documents without text skip it.
fn svg_has_text(data: &[u8]) -> bool {
    let has = |needle: &[u8]| data.windows(needle.len()).any(|w| w == needle);
    data.starts_with(&[0x1f, 0x8b]) || has(b"<text") || has(b"<image")
}

pub fn parse_svg(data: &[u8], resources_dir: Option<&Path>) -> Result<resvg::usvg::Tree> {
    let fonts = if svg_has_text(data) {
        fontdb()
    } else {
        Arc::default()
    };
    parse_svg_with(data, resources_dir, fonts)
}

/// Font fallback that looks for emoji in the emoji fonts first, not in
/// whichever font happens to come first with a glyph for them.
struct EmojiFontResolver {
    fontdb: Arc<resvg::usvg::fontdb::Database>,
    resolver: resvg::usvg::FontdbResolver,
}

impl EmojiFontResolver {
    fn new(fontdb: Arc<resvg::usvg::fontdb::Database>) -> Self {
        let resolver = resvg::usvg::FontdbResolver::new({
            let fontdb = Arc::clone(&fontdb);
            move || fontdb
        });
        Self { fontdb, resolver }
    }
}

impl resvg::usvg::FontResolver for EmojiFontResolver {
    fn select_font(&self, font: &resvg::usvg::Font) -> Option<resvg::usvg::FontKey> {
        self.resolver.select_font(font)
    }

    fn select_fallback(
        &self,
        c: char,
        font: &resvg::usvg::Font,
        used: &[resvg::usvg::FontKey],
    ) -> Option<resvg::usvg::FontKey> {
        let emoji = (c >= '\u{1F000}')
            .then(|| {
                self.fontdb
                    .faces()
                    .enumerate()
                    .find(|(i, face)| {
                        !used.contains(&resvg::usvg::FontKey(*i as u64))
                            && face.families.iter().any(|name| name.0.contains("Emoji"))
                    })
                    .map(|(i, _)| resvg::usvg::FontKey(i as u64))
            })
            .flatten();
        emoji.or_else(|| self.resolver.select_fallback(c, font, used))
    }

    fn load(&self, key: resvg::usvg::FontKey) -> Option<resvg::usvg::FontData> {
        self.resolver.load(key)
    }
}

fn parse_svg_with(
    data: &[u8],
    resources_dir: Option<&Path>,
    fontdb: Arc<resvg::usvg::fontdb::Database>,
) -> Result<resvg::usvg::Tree> {
    let font_resolver = EmojiFontResolver::new(fontdb);
    let opt = resvg::usvg::Options {
        resources_dir: resources_dir.map(|p| p.to_path_buf()),
        ..Default::default()
    };
    let resolvers = resvg::usvg::Resolvers {
        font: &font_resolver,
        ..Default::default()
    };
    resvg::usvg::Tree::from_data(data, &opt, &resolvers).map_err(|e| anyhow!("invalid SVG: {e}"))
}

/// Render the region `crop` of an SVG document into a `dw` x `dh` RGBA raster.
pub fn render_svg(
    tree: &resvg::usvg::Tree,
    crop: (f64, f64, f64, f64),
    dw: u32,
    dh: u32,
) -> Raster {
    let dw = dw.max(1);
    let dh = dh.max(1);
    let Some(mut pixmap) = resvg::tiny_skia::Pixmap::new(dw, dh) else {
        return Raster {
            w: dw,
            h: dh,
            ch: 4,
            data: vec![0; (dw * dh * 4) as usize],
        };
    };
    let sx = dw as f64 / crop.2.max(1e-6);
    let sy = dh as f64 / crop.3.max(1e-6);
    let ts = resvg::tiny_skia::Transform::from_row(
        sx as f32,
        0.0,
        0.0,
        sy as f32,
        (-crop.0 * sx) as f32,
        (-crop.1 * sy) as f32,
    );
    resvg::render(tree, ts, &mut pixmap.as_mut());
    let mut data = pixmap.take();
    // tiny-skia is premultiplied; kitty wants straight alpha.
    for p in data.as_chunks_mut::<4>().0 {
        let a = p[3] as u32;
        if a != 0 && a != 255 {
            p[0] = ((p[0] as u32 * 255 + a / 2) / a).min(255) as u8;
            p[1] = ((p[1] as u32 * 255 + a / 2) / a).min(255) as u8;
            p[2] = ((p[2] as u32 * 255 + a / 2) / a).min(255) as u8;
        }
    }
    Raster {
        w: dw,
        h: dh,
        ch: 4,
        data,
    }
}

fn looks_like_svg(data: &[u8]) -> bool {
    let head = &data[..data.len().min(1024)];
    let s = String::from_utf8_lossy(head).to_ascii_lowercase();
    s.contains("<svg") || (s.trim_start().starts_with("<?xml") && s.contains("svg"))
}

fn svg_picture(tree: resvg::usvg::Tree) -> Picture {
    let size = tree.size();
    Picture {
        frames: Vec::new(),
        width: size.width().ceil().max(1.0) as u32,
        height: size.height().ceil().max(1.0) as u32,
        svg: Some(Arc::new(tree)),
        format: "SVG".into(),
    }
}

/// An SVG generated by shw itself (diagrams): its labels are set in the UI
/// fonts, which avoids indexing every system font.
pub fn decode_generated_svg(svg: &str) -> Result<Picture> {
    Ok(svg_picture(parse_svg_with(
        svg.as_bytes(),
        None,
        ui_db_for(svg),
    )?))
}

/// Decode an image from memory. `hint` is a file name or URL used for format guessing.
pub fn decode(data: &[u8], hint: &str, resources_dir: Option<&Path>) -> Result<Picture> {
    let lower = hint.to_ascii_lowercase();
    let is_svg_ext = lower.ends_with(".svg") || lower.ends_with(".svgz");
    if is_svg_ext || looks_like_svg(data) {
        return Ok(svg_picture(parse_svg(data, resources_dir)?));
    }

    let guessed = image::guess_format(data)
        .ok()
        .or_else(|| ImageFormat::from_path(hint).ok());
    match guessed {
        Some(fmt) => {
            decode_raster(data, fmt).or_else(|e| decode_with_ffmpeg_bytes(hint).map_err(|_| e))
        }
        None => decode_with_ffmpeg_bytes(hint),
    }
}

fn decode_raster(data: &[u8], fmt: ImageFormat) -> Result<Picture> {
    let format = format!("{fmt:?}").to_uppercase();

    // Animated formats
    let frames: Option<Vec<image::Frame>> = match fmt {
        ImageFormat::Gif => image::codecs::gif::GifDecoder::new(Cursor::new(data))
            .ok()
            .and_then(|d| d.into_frames().collect_frames().ok()),
        ImageFormat::WebP => image::codecs::webp::WebPDecoder::new(Cursor::new(data))
            .ok()
            .filter(|d| d.has_animation())
            .and_then(|d| d.into_frames().collect_frames().ok()),
        ImageFormat::Png => image::codecs::png::PngDecoder::new(Cursor::new(data))
            .ok()
            .filter(|d| d.is_apng().unwrap_or(false))
            .and_then(|d| d.apng().ok())
            .and_then(|d| d.into_frames().collect_frames().ok()),
        _ => None,
    };
    if let Some(frames) = frames.filter(|f| f.len() > 1) {
        let (w, h) = frames[0].buffer().dimensions();
        let frames = frames
            .into_iter()
            .map(|f| {
                let (n, d) = f.delay().numer_denom_ms();
                let ms = n.checked_div(d).map(|v| v.max(20)).unwrap_or(100);
                Frame {
                    delay: Duration::from_millis(ms as u64),
                    raster: Raster::from_dynamic(DynamicImage::ImageRgba8(f.into_buffer())),
                }
            })
            .collect();
        return Ok(Picture {
            frames,
            svg: None,
            width: w,
            height: h,
            format,
        });
    }

    if fmt == ImageFormat::Tiff {
        if let Some(raster) = decode_ycbcr_tiff(data)? {
            return Ok(still_picture(raster, format));
        }
    }

    let mut reader = ImageReader::with_format(Cursor::new(data), fmt);
    reader.no_limits();
    let mut decoder = reader.into_decoder().context("unsupported image")?;
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder).context("failed to decode image")?;
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    Ok(still_picture(Raster::from_dynamic(img), format))
}

fn still_picture(raster: Raster, format: String) -> Picture {
    Picture {
        width: raster.w,
        height: raster.h,
        frames: vec![Frame {
            raster,
            delay: Duration::ZERO,
        }],
        svg: None,
        format,
    }
}

/// 8-bit YCbCr TIFFs (JPEG-compressed GeoTIFFs, typically), which the image
/// crate rejects. None for every other TIFF.
fn decode_ycbcr_tiff(data: &[u8]) -> Result<Option<Raster>> {
    use tiff::decoder::{Decoder, DecodingResult, Limits};
    let Ok(decoder) = Decoder::new(Cursor::new(data)) else {
        return Ok(None);
    };
    let mut decoder = decoder.with_limits(Limits::unlimited());
    if !matches!(decoder.colortype(), Ok(tiff::ColorType::YCbCr(8))) {
        return Ok(None);
    }
    let (w, h) = decoder.dimensions().context("unsupported image")?;
    let orientation = decoder
        .find_tag_unsigned::<u8>(tiff::tags::Tag::Orientation)
        .ok()
        .flatten()
        .and_then(image::metadata::Orientation::from_exif);
    let DecodingResult::U8(mut pixels) = decoder.read_image().context("failed to decode image")?
    else {
        return Err(anyhow!("failed to decode image"));
    };
    for p in pixels.as_chunks_mut::<3>().0 {
        *p = ycbcr_to_rgb(*p);
    }
    let rgb = image::RgbImage::from_raw(w, h, pixels).context("failed to decode image")?;
    let mut img = DynamicImage::ImageRgb8(rgb);
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    Ok(Some(Raster::from_dynamic(img)))
}

/// Full-range BT.601, as used by JPEG.
fn ycbcr_to_rgb([y, cb, cr]: [u8; 3]) -> [u8; 3] {
    // 16.16 fixed point
    let y = ((y as i32) << 16) + (1 << 15);
    let (cb, cr) = (cb as i32 - 128, cr as i32 - 128);
    [
        y + 91_881 * cr,
        y - 22_554 * cb - 46_802 * cr,
        y + 116_130 * cb,
    ]
    .map(|v| (v >> 16).clamp(0, 255) as u8)
}

/// Fallback for formats the image crate cannot decode (HEIC, AVIF, JXL, RAW, ...):
/// let ffmpeg convert the first frame to PNG.
fn decode_with_ffmpeg_bytes(path: &str) -> Result<Picture> {
    if path.is_empty() || path == "-" {
        return Err(anyhow!("unsupported image format"));
    }
    let ffmpeg = crate::fetch::tool("ffmpeg").ok_or_else(|| {
        anyhow!("unsupported image format (install ffmpeg for HEIC/AVIF/JXL support)")
    })?;
    let out = std::process::Command::new(ffmpeg)
        .args([
            "-v",
            "error",
            "-nostdin",
            "-i",
            path,
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|_| {
            anyhow!("unsupported image format (install ffmpeg for HEIC/AVIF/JXL support)")
        })?;
    if !out.status.success() || out.stdout.is_empty() {
        return Err(anyhow!("unsupported image format"));
    }
    let ext = Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_uppercase())
        .unwrap_or_else(|| "IMAGE".into());
    let mut pic = decode_raster(&out.stdout, ImageFormat::Png)?;
    pic.format = ext;
    Ok(pic)
}

/// Horizontal composition of images (badges in a row), aligned at the bottom.
pub fn compose_row(items: &[Arc<Raster>], gap: u32) -> Raster {
    let h = items.iter().map(|r| r.h).max().unwrap_or(1).max(1);
    let w = items.iter().map(|r| r.w).sum::<u32>() + gap * items.len().saturating_sub(1) as u32;
    let w = w.max(1);
    let mut data = vec![0u8; (w * h * 4) as usize];
    let mut x0 = 0u32;
    for it in items {
        let it = it.to_rgba();
        let y0 = (h - it.h) / 2;
        for y in 0..it.h {
            let src = &it.data[(y * it.w * 4) as usize..((y + 1) * it.w * 4) as usize];
            let off = (((y0 + y) * w + x0) * 4) as usize;
            data[off..off + src.len()].copy_from_slice(src);
        }
        x0 += it.w + gap;
    }
    Raster { w, h, ch: 4, data }
}

// ---------------------------------------------------------------------------
// Typeset text (large headings)

/// GitHub's font stack, restricted to families fontdb can resolve.
const HEADING_FONTS: &str = "'Helvetica Neue', Helvetica, 'Segoe UI', 'Noto Sans', 'Liberation Sans', 'DejaVu Sans', Arial, sans-serif";
/// The same for code in headings.
const CODE_FONTS: &str =
    "Menlo, 'DejaVu Sans Mono', 'Noto Sans Mono', 'Liberation Mono', Consolas, monospace";

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Part of a heading in one style.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub text: String,
    pub color: (u8, u8, u8),
    /// Background of the text (inline code).
    pub bg: Option<(u8, u8, u8)>,
    pub mono: bool,
    pub italic: bool,
    pub underline: bool,
}

impl Run {
    fn same_style(&self, o: &Run) -> bool {
        Run {
            text: String::new(),
            ..self.clone()
        } == Run {
            text: String::new(),
            ..o.clone()
        }
    }

    /// Can a space next to this run be part of it without showing?
    fn takes_space(&self) -> bool {
        self.bg.is_none() && !self.underline
    }

    /// SVG for the run at `x`.
    fn svg(&self, x: f64, baseline: f64, size: f64) -> String {
        let (r, g, b) = self.color;
        format!(
            r##"<text x="{x:.2}" y="{baseline:.2}" xml:space="preserve" font-family="{}" font-weight="600" font-size="{size:.2}" fill="#{r:02x}{g:02x}{b:02x}"{}{}>{}</text>"##,
            if self.mono { CODE_FONTS } else { HEADING_FONTS },
            if self.italic {
                r#" font-style="italic""#
            } else {
                ""
            },
            if self.underline {
                r#" text-decoration="underline""#
            } else {
                ""
            },
            xml_escape(&self.text)
        )
    }

    /// Distance to the start of the text that follows.
    fn advance(&self, size: f64) -> Option<f64> {
        // between two letters, as spaces at the ends have no outline
        let width = |text: String| {
            let svg = Run {
                text,
                underline: false,
                ..self.clone()
            }
            .svg(0.0, size, size);
            let tree = text_tree(&svg, size.ceil() as u32 * 2, &self.text)?;
            Some(tree.root().bounding_box()?.right() as f64)
        };
        Some(width(format!("x{}x", self.text))? - width("xx".into())?)
    }
}

fn text_tree(content: &str, h: u32, text: &str) -> Option<resvg::usvg::Tree> {
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="20000" height="{h}">{content}</svg>"#
    );
    parse_svg_with(svg.as_bytes(), None, ui_db_for(text)).ok()
}

/// Lay out one line of semibold text. Returns the parsed document and the
/// width of the text in px, or None if no font is available.
fn text_line(runs: &[Run], size: f64, h: u32) -> Option<(resvg::usvg::Tree, f64)> {
    // vertically centred on the cap height
    let baseline = h as f64 / 2.0 + size * 0.36;
    let mut svg = String::new();
    let mut x = 0.0;
    for (i, run) in runs.iter().enumerate() {
        let pad = if run.bg.is_some() { size * 0.2 } else { 0.0 };
        let last = i + 1 == runs.len();
        // the width of plain text at the end is not needed
        let w = match last && run.bg.is_none() {
            true => 0.0,
            false => run.advance(size)?,
        };
        if let Some((r, g, b)) = run.bg {
            let top = (baseline - size * 0.98).max(0.0);
            let bottom = (baseline + size * 0.3).min(h as f64);
            svg.push_str(&format!(
                r##"<rect x="{x:.2}" y="{top:.2}" width="{:.2}" height="{:.2}" rx="{:.2}" fill="#{r:02x}{g:02x}{b:02x}"/>"##,
                w + 2.0 * pad,
                bottom - top,
                size * 0.19
            ));
        }
        svg.push_str(&run.svg(x + pad, baseline, size));
        x += w + 2.0 * pad;
    }
    let tree = text_tree(&svg, h, &line_text(runs))?;
    let bb = tree.root().bounding_box()?;
    (bb.width() > 0.0).then(|| (tree, bb.right() as f64))
}

fn line_text(runs: &[Run]) -> String {
    runs.iter().map(|r| r.text.as_str()).collect()
}

/// The words of `runs`; each may change its style inside.
fn heading_words(runs: &[Run]) -> Vec<Vec<Run>> {
    let mut words: Vec<Vec<Run>> = vec![Vec::new()];
    for run in runs {
        for (i, part) in run.text.split(char::is_whitespace).enumerate() {
            if i > 0 {
                words.push(Vec::new());
            }
            if !part.is_empty() {
                let part = Run {
                    text: part.to_string(),
                    ..run.clone()
                };
                words.last_mut().expect("never empty").push(part);
            }
        }
    }
    words.retain(|w| !w.is_empty());
    words
}

/// Add a word to a line, with a space in between.
fn push_word(line: &mut Vec<Run>, word: &[Run]) {
    let mut word = word.to_vec();
    if let (Some(last), Some(first)) = (line.last_mut(), word.first_mut()) {
        if last.same_style(first) || last.takes_space() {
            last.text.push(' ');
        } else if first.takes_space() {
            first.text.insert(0, ' ');
        } else {
            let space = Run {
                text: " ".into(),
                bg: None,
                mono: false,
                underline: false,
                ..last.clone()
            };
            line.push(space);
        }
    }
    for run in word {
        match line.last_mut() {
            Some(last) if last.same_style(&run) => last.text.push_str(&run.text),
            _ => line.push(run),
        }
    }
}

/// Typeset `runs` as semibold lines at most `max_w` px wide. Each line is an
/// RGBA raster exactly `h` px tall, returned with the text it shows.
/// None if there is no text or no font is available.
pub fn typeset(runs: &[Run], size: f64, h: u32, max_w: f64) -> Option<Vec<(Raster, String)>> {
    let draw = |(tree, w): (resvg::usvg::Tree, f64)| {
        let w = w.ceil() + 2.0;
        render_svg(&tree, (0.0, 0.0, w, h as f64), w as u32, h)
    };
    let words = heading_words(runs);
    let join = |words: &[Vec<Run>]| {
        let mut line = Vec::new();
        words.iter().for_each(|w| push_word(&mut line, w));
        line
    };
    // Almost every heading fits on one line: lay it out once and draw that.
    let line = join(&words);
    let whole = text_line(&line, size, h)?;
    if whole.1 <= max_w {
        return Some(vec![(draw(whole), line_text(&line))]);
    }
    // Otherwise wrap greedily, measuring each word once.
    let space = Run {
        text: " ".into(),
        mono: false,
        ..words[0][0].clone()
    }
    .advance(size)?;
    let mut lines = Vec::new();
    let (mut start, mut cur_w) = (0, 0.0);
    for (i, word) in words.iter().enumerate() {
        let w = text_line(word, size, h)?.1;
        if i > start && cur_w + space + w > max_w {
            lines.push(join(&words[start..i]));
            start = i;
        }
        cur_w = if i == start { w } else { cur_w + space + w };
    }
    lines.push(join(&words[start..]));
    lines
        .into_iter()
        .map(|l| Some((draw(text_line(&l, size, h)?), line_text(&l))))
        .collect()
}

/// Draw `shape` (SVG elements) into a `w` x `h` raster.
fn draw_shape(shape: &str, w: u32, h: u32) -> Raster {
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}">{shape}</svg>"#
    );
    match parse_svg(svg.as_bytes(), None) {
        Ok(tree) => render_svg(&tree, (0.0, 0.0, w as f64, h as f64), w, h),
        Err(_) => Raster {
            w,
            h,
            ch: 4,
            data: vec![0; (w * h * 4) as usize],
        },
    }
}

/// A 16 x 16 icon path at the left of a `w` x `h` raster, as large as text.
pub fn icon(path: &str, w: u32, h: u32, color: (u8, u8, u8)) -> Raster {
    let size = (h as f64 / 1.22).min(w as f64);
    let (y, scale) = ((h as f64 - size) / 2.0, size / 16.0);
    let (r, g, b) = color;
    draw_shape(
        &format!(
            r##"<path transform="translate(0 {y:.2}) scale({scale:.4})" fill="#{r:02x}{g:02x}{b:02x}" d="{path}"/>"##
        ),
        w,
        h,
    )
}

/// GitHub-style task list checkbox drawn into a `w` x `h` (2 x 1 cells) raster:
/// a box in `color`, filled with a `tick` if it is checked.
pub fn checkbox(checked: bool, w: u32, h: u32, color: (u8, u8, u8), tick: (u8, u8, u8)) -> Raster {
    let body = h as f64 / 1.22;
    let size = (body * 0.82).round().max(6.0);
    let x = (w as f64 * 0.08).round();
    let y = ((h as f64 - size) / 2.0).round();
    let r = (size * 0.2).max(1.5);
    let stroke = (size / 11.0).max(1.0);
    let hex = |c: (u8, u8, u8)| format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2);
    let shape = if checked {
        // tick inside a filled box
        let (x0, y0, s) = (x, y, size);
        format!(
            r#"<rect x="{x0}" y="{y0}" width="{s}" height="{s}" rx="{r}" fill="{a}"/><path d="M {} {} L {} {} L {} {}" fill="none" stroke="{t}" stroke-width="{}" stroke-linecap="round" stroke-linejoin="round"/>"#,
            x0 + s * 0.24,
            y0 + s * 0.52,
            x0 + s * 0.43,
            y0 + s * 0.70,
            x0 + s * 0.77,
            y0 + s * 0.32,
            s * 0.13,
            a = hex(color),
            t = hex(tick)
        )
    } else {
        let half = stroke / 2.0;
        format!(
            r#"<rect x="{}" y="{}" width="{}" height="{}" rx="{r}" fill="none" stroke="{}" stroke-width="{stroke}"/>"#,
            x + half,
            y + half,
            size - stroke,
            size - stroke,
            hex(color)
        )
    };
    draw_shape(&shape, w, h)
}

/// Index the system fonts in the background, for SVG images with text.
pub fn warm_fonts() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::thread::spawn(fontdb);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flatten_composites_over_background() {
        let r = Raster {
            w: 3,
            h: 1,
            ch: 4,
            data: vec![255, 0, 0, 255, 0, 0, 255, 0, 0, 0, 0, 128],
        };
        let white = r.flatten([255, 255, 255]);
        assert_eq!(white.ch, 3);
        assert_eq!(white.data, vec![255, 0, 0, 255, 255, 255, 127, 127, 127]);
        let black = r.flatten([0, 0, 0]);
        assert_eq!(black.data, vec![255, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn heading_font_coverage() {
        assert!(ui_fonts_cover("Roadmap — v1.0 🚀 ✓ Ünïcödé"));
        assert!(!ui_fonts_cover("路线图"));
        assert!(svg_has_text(b"<svg><text>a</text></svg>"));
        assert!(!svg_has_text(b"<svg><rect/></svg>"));
    }

    #[test]
    fn typeset_styled_runs() {
        let run = |text: &str, bg| Run {
            text: text.into(),
            color: (255, 255, 255),
            bg,
            mono: bg.is_some(),
            italic: false,
            underline: false,
        };
        let code = Some((255, 0, 0));
        let runs = [
            run("Use  the ", None),
            run("shw -i", code),
            run(", now", None),
        ];
        let Some(lines) = typeset(&runs, 30.0, 60, 2000.0) else {
            return; // no fonts on this machine
        };
        assert_eq!(lines.len(), 1);
        let (raster, text) = &lines[0];
        assert_eq!(text, "Use the shw -i, now");
        // the code has its background, the text before it does not
        let red = |x: u32| {
            let i = ((30 * raster.w + x) * 4) as usize;
            raster.data[i] > 200 && raster.data[i + 1] < 50 && raster.data[i + 3] > 200
        };
        assert!(!red(2) && (0..raster.w).any(red) && !red(raster.w - 2));
        // wrapped between words, also inside the code
        let lines = typeset(&runs, 30.0, 60, 140.0).unwrap();
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|(r, _)| r.h == 60));
        let text: Vec<_> = lines.into_iter().map(|l| l.1).collect();
        assert_eq!(text.join(" "), "Use the shw -i, now");
        assert!(typeset(&[run("  ", None)], 30.0, 60, 140.0).is_none());
    }

    #[test]
    fn resize_and_rotate() {
        let r = Raster {
            w: 4,
            h: 2,
            ch: 3,
            data: (0..24).map(|v| v as u8).collect(),
        };
        let rot = r.rotate90();
        assert_eq!((rot.w, rot.h), (2, 4));
        let s = resize(&r, 8, 4);
        assert_eq!((s.w, s.h, s.data.len()), (8, 4, 96));
    }

    #[test]
    fn no_last_resort_font() {
        assert!(!fontdb()
            .faces()
            .any(|f| f.post_script_name.contains("LastResort")));
    }

    #[test]
    fn decodes_svg() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><rect width="20" height="10" fill="red"/></svg>"#;
        let pic = decode(svg, "x.svg", None).unwrap();
        assert_eq!((pic.width, pic.height), (20, 10));
        let r = pic.render(40, 20);
        assert_eq!(&r.data[0..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn parses_svg_text_with_font_resolver() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><text x="0" y="8">text</text></svg>"#;
        assert!(parse_svg(svg, None).is_ok());
    }

    #[test]
    fn decodes_ycbcr_tiff() {
        // uncompressed 2x1, no chroma subsampling: a red and a white pixel
        let tags: [(u16, u16, u32); 9] = [
            (256, 3, 2),   // width
            (257, 3, 1),   // height
            (258, 3, 8),   // bits per sample (all three)
            (262, 3, 6),   // YCbCr
            (273, 4, 122), // strip offset, right after the IFD
            (277, 3, 3),   // samples per pixel
            (278, 3, 1),   // rows per strip
            (279, 4, 6),   // strip bytes
            (530, 3, 0x0001_0001),
        ];
        let mut data = b"II*\0\x08\0\0\0".to_vec();
        data.extend((tags.len() as u16).to_le_bytes());
        for (tag, kind, value) in tags {
            data.extend(tag.to_le_bytes());
            data.extend(kind.to_le_bytes());
            let count = if tag == 530 { 2u32 } else { 1 };
            data.extend(count.to_le_bytes());
            data.extend(value.to_le_bytes());
        }
        data.extend([0; 4]); // no further IFD
        assert_eq!(data.len(), 122);
        data.extend([76, 85, 255, 255, 128, 128]);
        let pic = decode(&data, "x.tif", None).unwrap();
        assert_eq!((pic.width, pic.height), (2, 1));
        assert_eq!(pic.frames[0].raster.data, [254, 0, 0, 255, 255, 255]);
    }
}
