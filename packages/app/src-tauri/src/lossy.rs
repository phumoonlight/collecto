//! Smart lossy — the upload option that trades invisible detail for bytes.
//!
//! **The format is still kept**: a JPEG is re-encoded as a JPEG (mozjpeg), a WebP as a lossy
//! WebP (libwebp, sharp YUV), a PNG is cut to a 256-colour palette with Floyd–Steinberg
//! dithering (NeuQuant, then oxipng). GIF and anything animated have no smart lossy form.
//!
//! **"Invisible" is measured, not assumed.** Every candidate is decoded and scored against the
//! upload as the browser draws it, with SSIM over 8×8 windows (stride 4) on Y, Cb, Cr and
//! alpha (`Score`). It must pass two bars: the weighted mean (`MEAN_MIN`), and the worst 1% of
//! luma windows (`LOW_MIN`) — so a flat average can't hide one ruined face or line of text. For
//! JPEG and WebP the quality is binary-searched for the lowest that passes; PNG is one try.
//! The reference is the *upload*, so an already-compressed file that has no room left fails
//! the bar and stays lossless.
//!
//! Anything that would change how the picture is drawn beyond its pixels refuses the lossy
//! path: an ICC profile in another colour space than the output, PNG colour chunks, WebP
//! metadata. Refusal is never an error for the upload — `compress::optimize` falls back to
//! the lossless result.

use std::collections::HashSet;
use std::io::Cursor;

use image::metadata::Orientation;
use image::{DynamicImage, ImageFormat};
use rayon::prelude::*;

use crate::compress::{self, Effort, Header, Kind};
use crate::jpeg;

/// Weighted mean SSIM a candidate must reach. Calibrated on real uploads so that a typical
/// photo or illustration lands in mozjpeg's high 70s to 80s — where JPEG artefacts are not
/// visible at 1:1 — and line art with flat colour needs higher.
pub const MEAN_MIN: f64 = 0.985;
/// The 1st percentile of luma-window SSIM: the worst places in the picture.
pub const LOW_MIN: f64 = 0.90;
/// Past this the search's decodes and planes would want gigabytes; such an upload stays
/// lossless.
const MAX_PIXELS: u64 = 50_000_000;
/// The quality range searched for JPEG and WebP. Below 60 the encoders smear even when a
/// metric is fooled; above 95 there is little left to save.
const QUALITY_MIN: u8 = 60;
const QUALITY_MAX: u8 = 95;

/// How close a candidate came: the weighted mean over every plane, and luma's worst 1%.
#[derive(Debug, Clone, Copy, Default)]
pub struct Score {
    pub mean: f64,
    pub low: f64,
}

impl Score {
    pub fn passes(self) -> bool {
        self.mean >= MEAN_MIN && self.low >= LOW_MIN
    }
}

/// What the metric compares, one plane at a time so a large picture holds only two: Y, Cb, Cr
/// of the colour composited over mid grey (what is under a transparent pixel is not seen, so
/// it is not scored), and alpha.
#[derive(Clone, Copy)]
enum Plane {
    Y,
    Cb,
    Cr,
    Alpha,
}

fn plane(rgba: &image::RgbaImage, which: Plane) -> Vec<f32> {
    rgba.pixels()
        .map(|pixel| {
            let [r, g, b, a] = pixel.0.map(f32::from);
            let over = |c: f32| (c * a + 128.0 * (255.0 - a)) / 255.0;
            let (r, g, b) = (over(r), over(g), over(b));
            match which {
                Plane::Y => 0.299 * r + 0.587 * g + 0.114 * b,
                Plane::Cb => 128.0 - 0.168_736 * r - 0.331_264 * g + 0.5 * b,
                Plane::Cr => 128.0 + 0.5 * r - 0.418_688 * g - 0.081_312 * b,
                Plane::Alpha => a,
            }
        })
        .collect()
}

const WINDOW: usize = 8;
const STRIDE: usize = 4;

/// SSIM of each 8×8 window, stride 4, uniform weights. A picture smaller than a window is
/// one window of its own size.
fn ssim_windows(a: &[f32], b: &[f32], width: usize, height: usize) -> Vec<f64> {
    const C1: f64 = (0.01 * 255.0) * (0.01 * 255.0);
    const C2: f64 = (0.03 * 255.0) * (0.03 * 255.0);
    let (ww, wh) = (WINDOW.min(width), WINDOW.min(height));
    let starts = |size: usize, window: usize| -> Vec<usize> {
        let mut at: Vec<usize> = (0..=size - window).step_by(STRIDE).collect();
        // The far edge is always covered.
        if *at.last().unwrap() != size - window {
            at.push(size - window);
        }
        at
    };
    let xs = starts(width, ww);
    starts(height, wh)
        .into_par_iter()
        .flat_map_iter(|top| {
            let xs = &xs;
            xs.iter().map(move |&left| {
                let (mut sa, mut sb, mut saa, mut sbb, mut sab) = (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);
                for row in top..top + wh {
                    let at = row * width + left;
                    for (&p, &q) in a[at..at + ww].iter().zip(&b[at..at + ww]) {
                        let (p, q) = (p as f64, q as f64);
                        sa += p;
                        sb += q;
                        saa += p * p;
                        sbb += q * q;
                        sab += p * q;
                    }
                }
                let n = (ww * wh) as f64;
                let (ma, mb) = (sa / n, sb / n);
                let va = (saa / n - ma * ma).max(0.0);
                let vb = (sbb / n - mb * mb).max(0.0);
                let cov = sab / n - ma * mb;
                ((2.0 * ma * mb + C1) * (2.0 * cov + C2)) / ((ma * ma + mb * mb + C1) * (va + vb + C2))
            })
        })
        .collect()
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len().max(1) as f64
}

/// How the candidate compares with the reference, both as drawn. Different sizes score 0.
pub fn score(reference: &DynamicImage, candidate: &DynamicImage) -> Score {
    if reference.width() != candidate.width() || reference.height() != candidate.height() {
        return Score { mean: 0.0, low: 0.0 };
    }
    let (a, b) = (reference.to_rgba8(), candidate.to_rgba8());
    let (w, h) = (a.width() as usize, a.height() as usize);
    let windows = |which: Plane| ssim_windows(&plane(&a, which), &plane(&b, which), w, h);
    let mut y = windows(Plane::Y);
    let (cb, cr) = (mean(&windows(Plane::Cb)), mean(&windows(Plane::Cr)));
    let y_mean = mean(&y);
    let mean = if a.pixels().any(|p| p.0[3] != 255) {
        0.7 * y_mean + 0.1 * cb + 0.1 * cr + 0.1 * mean(&windows(Plane::Alpha))
    } else {
        0.8 * y_mean + 0.1 * cb + 0.1 * cr
    };
    y.sort_by(|p, q| p.total_cmp(q));
    let low = y[(y.len() - 1) / 100];
    Score { mean, low }
}

/// A smart lossy result: the bytes, and one phrase for the log ("JPEG q 78, SSIM 0.9912").
pub struct Lossy {
    pub bytes: Vec<u8>,
    pub label: String,
}

fn label(what: String, score: Score) -> String {
    format!("{what}, SSIM {:.4} (worst 1% {:.3})", score.mean, score.low)
}

/// The lowest quality in `QUALITY_MIN..=QUALITY_MAX` whose encode passes, by binary search
/// (a higher quality is assumed to score at least as well). Every encode is checked; the
/// smallest passing one is kept.
fn search(
    reference: &DynamicImage,
    kind: Kind,
    encode: impl Fn(u8) -> Result<Vec<u8>, String>,
) -> Result<(u8, Vec<u8>, Score), String> {
    let attempt = |quality: u8| -> Result<(Vec<u8>, Score), String> {
        let bytes = encode(quality)?;
        let drawn = compress::decode(&bytes).map_err(|e| format!("the lossy encode does not decode: {e}"))?;
        if Kind::detect(&bytes) != Some(kind) {
            return Err("the lossy encode came out in another format".into());
        }
        let score = score(reference, &drawn);
        Ok((bytes, score))
    };
    let (top, top_score) = attempt(QUALITY_MAX)?;
    if !top_score.passes() {
        return Err(format!(
            "even quality {QUALITY_MAX} differs visibly (SSIM {:.4}, worst 1% {:.3})",
            top_score.mean, top_score.low
        ));
    }
    let mut best = (QUALITY_MAX, top, top_score);
    let (mut lo, mut hi) = (QUALITY_MIN, QUALITY_MAX - 1);
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        // An encode that fails at one quality counts as not passing; the best so far stands.
        let (bytes, score) = attempt(mid).unwrap_or_default();
        if !bytes.is_empty() && score.passes() {
            if bytes.len() < best.1.len() {
                best = (mid, bytes, score);
            }
            if mid == QUALITY_MIN {
                break;
            }
            hi = mid - 1;
        } else {
            lo = mid + 1;
        }
    }
    Ok(best)
}

/// An ICC profile's colour space, from the first chunk: the profile header starts 14 bytes in
/// (after `ICC_PROFILE\0`, sequence, count), and its data colour space is at header byte 16.
fn icc_space(chunks: &[Vec<u8>]) -> Option<[u8; 4]> {
    chunks.first()?.get(14 + 16..14 + 20)?.try_into().ok()
}

fn smart_jpeg(bytes: &[u8], reference: &DynamicImage) -> Result<Lossy, String> {
    let layout = jpeg::layout(bytes).ok_or("the JPEG's markers could not be read")?;
    // A CMYK/YCCK JPEG is drawn through conversions (Adobe inversion, a CMYK profile) that a
    // browser and our decoder need not agree on, so its RGB re-encode might not be the
    // picture the site showed.
    if layout.components == 4 {
        return Err("a CMYK JPEG is kept lossless".into());
    }
    let grey = !reference.color().has_color();
    // The pixels are re-encoded as RGB or grey, so a profile for anything else (CMYK, Lab)
    // would be read against the wrong numbers.
    if let Some(space) = icc_space(&layout.icc) {
        let fits = if grey { &space == b"GRAY" } else { &space == b"RGB " };
        if !fits {
            return Err(format!("its colour profile is {} — kept lossless", String::from_utf8_lossy(&space).trim()));
        }
    }
    // Orientation is drawn into the pixels and the EXIF dropped, so the browser shows the
    // same upright picture with nothing left to turn.
    let (pixels, components) = if grey {
        (reference.to_luma8().into_raw(), 1)
    } else {
        (reference.to_rgb8().into_raw(), 3)
    };
    let (w, h) = (reference.width(), reference.height());
    let options = jpeg::EncodeOptions { luma_sampling: layout.luma_sampling, icc: &layout.icc };
    let (quality, bytes, score) = search(reference, Kind::Jpeg, |q| jpeg::encode(&pixels, w, h, components, q, &options))?;
    Ok(Lossy { bytes, label: label(format!("JPEG q {quality}"), score) })
}

fn smart_webp(bytes: &[u8], reference: &DynamicImage) -> Result<Lossy, String> {
    if bytes.len() >= 21 && &bytes[12..16] == b"VP8X" && bytes[20] & (0x20 | 0x08 | 0x04) != 0 {
        return Err("a WebP carrying ICC/EXIF/XMP is kept as it is".into());
    }
    let image = compress::normalize(reference.clone());
    let (layout, raw) = match &image {
        DynamicImage::ImageRgba8(rgba) => (webp::PixelLayout::Rgba, rgba.as_raw()),
        DynamicImage::ImageRgb8(rgb) => (webp::PixelLayout::Rgb, rgb.as_raw()),
        _ => return Err("unexpected pixel layout".into()),
    };
    let encoder = webp::Encoder::new(raw, layout, image.width(), image.height());
    let (quality, bytes, score) = search(reference, Kind::WebP, |q| {
        let mut config = webp::WebPConfig::new().map_err(|_| "libwebp config failed")?;
        config.lossless = 0;
        config.quality = q as f32;
        config.method = 6;
        // RGB→YUV that keeps sharp colour edges, which plain conversion blurs.
        config.use_sharp_yuv = 1;
        config.alpha_quality = 100;
        encoder.encode_advanced(&config).map(|m| m.to_vec()).map_err(|e| format!("libwebp: {e:?}"))
    })?;
    Ok(Lossy { bytes, label: label(format!("WebP q {quality}"), score) })
}

/// PNG chunks that change the colour the pixels mean, which the quantized file would not
/// carry: a profile, primaries, or a gamma other than sRGB's.
fn png_colour_managed(bytes: &[u8]) -> bool {
    let mut at = 8;
    while at + 8 <= bytes.len() {
        let length = u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize;
        match &bytes[at + 4..at + 8] {
            b"iCCP" | b"cHRM" => return true,
            b"gAMA" => {
                let Some(data) = bytes.get(at + 8..at + 12) else { return true };
                let gamma = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                // 1/2.2 as PNG stores it; Photoshop writes 45455, others 45454.
                if !(45_000..=46_000).contains(&gamma) {
                    return true;
                }
            }
            b"IDAT" => return false,
            _ => {}
        }
        at += 12 + length;
    }
    false
}

/// 256 colours by NeuQuant, mapped with Floyd–Steinberg error diffusion so a gradient becomes
/// fine noise rather than bands — noise the score then sees, so only pictures that truly
/// survive it pass.
///
/// NeuQuant seeds its darkest neurons partly transparent, so an opaque picture could map a
/// black to a see-through entry: for one, alpha is pinned at 255 and carries no error.
fn quantize(rgba: &image::RgbaImage) -> image::RgbaImage {
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    let opaque = rgba.pixels().all(|p| p.0[3] == 255);
    let quant = color_quant::NeuQuant::new(10, 256, rgba.as_raw());
    let mut out = rgba.clone();
    let mut this_row = vec![[0f32; 4]; w + 2];
    let mut next_row = vec![[0f32; 4]; w + 2];
    for y in 0..h {
        for x in 0..w {
            let pixel = rgba.get_pixel(x as u32, y as u32).0;
            let mut want = [0u8; 4];
            for c in 0..4 {
                want[c] = (pixel[c] as f32 + this_row[x + 1][c]).round().clamp(0.0, 255.0) as u8;
            }
            let mut got = quant.lookup(quant.index_of(&want)).unwrap_or(want);
            if opaque {
                got[3] = 255;
            }
            out.put_pixel(x as u32, y as u32, image::Rgba(got));
            for c in 0..4 {
                let error = want[c] as f32 - got[c] as f32;
                this_row[x + 2][c] += error * 7.0 / 16.0;
                next_row[x][c] += error * 3.0 / 16.0;
                next_row[x + 1][c] += error * 5.0 / 16.0;
                next_row[x + 2][c] += error / 16.0;
            }
        }
        std::mem::swap(&mut this_row, &mut next_row);
        next_row.iter_mut().for_each(|e| *e = [0.0; 4]);
    }
    out
}

fn smart_png(bytes: &[u8], reference: &DynamicImage, effort: Effort) -> Result<Lossy, String> {
    if png_colour_managed(bytes) {
        return Err("a colour-managed PNG is kept lossless".into());
    }
    let rgba = reference.to_rgba8();
    let mut colours = HashSet::new();
    let few = rgba.pixels().all(|p| {
        colours.insert(p.0);
        colours.len() <= 256
    });
    if few {
        return Err("it already has 256 colours or fewer — the lossless palette is exact".into());
    }
    let opaque = rgba.pixels().all(|p| p.0[3] == 255);
    let quantized = quantize(&rgba);
    let image = if opaque {
        DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(quantized).to_rgb8())
    } else {
        DynamicImage::ImageRgba8(quantized)
    };
    let mut plain = Vec::new();
    image.write_to(&mut Cursor::new(&mut plain), ImageFormat::Png).map_err(|e| e.to_string())?;
    // oxipng turns the ≤256 colours into a palette.
    let mut options = oxipng::Options::from_preset(effort.png_level.min(6));
    options.strip = oxipng::StripChunks::All;
    let candidate = oxipng::optimize_from_memory(&plain, &options).map_err(|e| e.to_string())?;
    let drawn = compress::decode(&candidate).map_err(|e| format!("the quantized PNG does not decode: {e}"))?;
    let score = score(reference, &drawn);
    if !score.passes() {
        return Err(format!(
            "256 colours differ visibly (SSIM {:.4}, worst 1% {:.3})",
            score.mean, score.low
        ));
    }
    Ok(Lossy { bytes: candidate, label: label("PNG 256 colours".into(), score) })
}

/// The smallest encode in the upload's format that scores as the same picture, or why there
/// is none.
pub fn smart(bytes: &[u8], header: &Header, effort: Effort) -> Result<Lossy, String> {
    if header.animated {
        return Err("an animated image is kept as it is".into());
    }
    if header.kind != Kind::Jpeg && header.orientation != Orientation::NoTransforms {
        return Err("a turned PNG or WebP is kept lossless".into());
    }
    if header.kind == Kind::Gif {
        return Err("GIF has no smart lossy form".into());
    }
    if header.width as u64 * header.height as u64 > MAX_PIXELS {
        return Err(format!("over {}MP is kept lossless", MAX_PIXELS / 1_000_000));
    }
    let reference = compress::decode(bytes)?;
    match header.kind {
        Kind::Jpeg => smart_jpeg(bytes, &reference),
        Kind::WebP => smart_webp(bytes, &reference),
        Kind::Png => smart_png(bytes, &reference, effort),
        Kind::Gif => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, Rgb, RgbImage};

    /// Smooth shapes with a fine texture, like a photo — something lossy has room in. (Not
    /// per-pixel white noise: SSIM rightly calls any change to that visible, so a grainy
    /// picture stays lossless.)
    fn photo(width: u32, height: u32) -> RgbImage {
        RgbImage::from_fn(width, height, |x, y| {
            let (fx, fy) = (x as f32 / width as f32, y as f32 / height as f32);
            let wave = (fx * 9.0).sin() * (fy * 7.0).cos() * 60.0;
            let texture = (x as f32 * 0.7).sin() * (y as f32 * 0.5).sin() * 8.0;
            Rgb([
                (90.0 + fx * 120.0 + wave + texture).clamp(0.0, 255.0) as u8,
                (60.0 + fy * 140.0 - wave * 0.5 + texture).clamp(0.0, 255.0) as u8,
                (150.0 + wave * 0.8 + texture).clamp(0.0, 255.0) as u8,
            ])
        })
    }

    fn effort() -> Effort {
        Effort { png_level: 2, zopfli: false }
    }

    #[test]
    fn identical_scores_one_and_noise_fails() {
        let image = DynamicImage::ImageRgb8(photo(64, 48));
        let same = score(&image, &image);
        assert!((same.mean - 1.0).abs() < 1e-9 && (same.low - 1.0).abs() < 1e-9);

        let mut noisy = image.to_rgb8();
        for (i, p) in noisy.pixels_mut().enumerate() {
            p.0[0] = p.0[0].wrapping_add(if i % 2 == 0 { 40 } else { 0 });
        }
        assert!(!score(&image, &DynamicImage::ImageRgb8(noisy)).passes());
        assert_eq!(score(&image, &DynamicImage::ImageRgb8(photo(32, 32))).mean, 0.0);
    }

    #[test]
    fn jpeg_gets_smaller_and_still_passes() {
        let mut original = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut original, 98).encode_image(&photo(800, 600)).unwrap();
        let header = compress::read_header(&original).unwrap();
        let result = smart(&original, &header, effort()).unwrap();
        assert!(result.bytes.len() < original.len() * 2 / 3, "{} vs {}: {}", result.bytes.len(), original.len(), result.label);
        assert_eq!(Kind::detect(&result.bytes), Some(Kind::Jpeg));
        let drawn = compress::decode(&result.bytes).unwrap();
        assert!(score(&compress::decode(&original).unwrap(), &drawn).passes());
    }

    #[test]
    fn webp_gets_smaller_and_still_passes() {
        let image = DynamicImage::ImageRgb8(photo(600, 400));
        let lossless = webp::Encoder::from_image(&image).unwrap().encode_simple(true, 75.0).unwrap().to_vec();
        let header = compress::read_header(&lossless).unwrap();
        let result = smart(&lossless, &header, effort()).unwrap();
        assert!(result.bytes.len() < lossless.len() / 2, "{}", result.label);
        assert_eq!(Kind::detect(&result.bytes), Some(Kind::WebP));
    }

    #[test]
    fn few_colour_png_is_left_to_the_lossless_pass() {
        let image = RgbImage::from_fn(400, 400, |x, _| if x < 200 { Rgb([255, 0, 0]) } else { Rgb([0, 0, 255]) });
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(image.as_raw(), 400, 400, image::ExtendedColorType::Rgb8)
            .unwrap();
        let header = compress::read_header(&png).unwrap();
        assert!(smart(&png, &header, effort()).is_err());
    }

    #[test]
    fn quantized_png_is_checked() {
        let image = DynamicImage::ImageRgb8(photo(400, 400));
        let mut png = Vec::new();
        image.write_to(&mut Cursor::new(&mut png), ImageFormat::Png).unwrap();
        let header = compress::read_header(&png).unwrap();
        // Whichever way it goes, a passing result is a smaller PNG that scores as the same.
        if let Ok(result) = smart(&png, &header, effort()) {
            assert_eq!(Kind::detect(&result.bytes), Some(Kind::Png));
            assert!(score(&image, &compress::decode(&result.bytes).unwrap()).passes());
        }
    }

    #[test]
    fn gif_and_animation_refuse() {
        let mut gif = Vec::new();
        DynamicImage::ImageRgb8(photo(400, 400)).write_to(&mut Cursor::new(&mut gif), ImageFormat::Gif).unwrap();
        let header = compress::read_header(&gif).unwrap();
        assert!(smart(&gif, &header, effort()).is_err());
    }

    #[test]
    fn png_colour_chunks_are_seen() {
        let mut png = Vec::new();
        DynamicImage::ImageRgb8(photo(10, 10)).write_to(&mut Cursor::new(&mut png), ImageFormat::Png).unwrap();
        assert!(!png_colour_managed(&png));
        let ihdr_end = 8 + 12 + 13;
        let mut tagged = png[..ihdr_end].to_vec();
        tagged.extend_from_slice(&[0, 0, 0, 4, b'g', b'A', b'M', b'A', 0, 0, 0x9C, 0x40, 0, 0, 0, 0]);
        tagged.extend_from_slice(&png[ihdr_end..]);
        // 40000: gamma 1/2.5, not sRGB's.
        assert!(png_colour_managed(&tagged));
    }
}

