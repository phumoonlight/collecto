//! Lossless JPEG optimization — what `jpegtran -optimize -progressive` does, through mozjpeg.
//!
//! The DCT coefficients are read and written back untouched; only the entropy coding is
//! redone (optimized Huffman tables, progressive scans, mozjpeg's scan search). No pixel is
//! decoded or re-quantized, so the picture is bit-for-bit the same one.
//!
//! libjpeg reports a fatal error by calling `error_exit`, which by default calls `exit()`.
//! Here it panics instead, and the panic unwinds out through the C frames (mozjpeg-sys'
//! `unwinding` feature) to the `catch_unwind` below, which turns it into an `Err`. Warnings —
//! corrupt data libjpeg would otherwise skip over — are treated as errors too: a file that
//! is not entirely sound is stored as uploaded rather than rewritten.

use std::ffi::CStr;
use std::mem;
use std::os::raw::{c_int, c_ulong, c_void};
use std::panic::{self, AssertUnwindSafe};
use std::ptr;

use mozjpeg_sys::*;

extern "C" {
    fn free(ptr: *mut c_void);
}

const APP1: c_int = 0xE1;
const APP2: c_int = 0xE2;

struct JpegFailure(String);

unsafe extern "C-unwind" fn error_exit(cinfo: &mut jpeg_common_struct) {
    let mut buffer = [0u8; 80];
    if let Some(format) = (*cinfo.err).format_message {
        format(cinfo, &buffer);
    }
    // `format_message` writes through what the binding calls a shared reference.
    buffer = ptr::read_volatile(&buffer);
    let text = CStr::from_bytes_until_nul(&buffer)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "libjpeg error".into());
    panic::resume_unwind(Box::new(JpegFailure(text)));
}

unsafe extern "C-unwind" fn emit_message(cinfo: &mut jpeg_common_struct, level: c_int) {
    // -1 is a warning about the data (corrupt, truncated); trace levels are ≥ 0.
    if level < 0 {
        error_exit(cinfo);
    }
}

struct Decompress(jpeg_decompress_struct);
struct Compress(jpeg_compress_struct);

impl Drop for Decompress {
    fn drop(&mut self) {
        unsafe { jpeg_destroy_decompress(&mut self.0) }
    }
}

impl Drop for Compress {
    fn drop(&mut self) {
        unsafe { jpeg_destroy_compress(&mut self.0) }
    }
}

/// Frees libjpeg's output buffer whichever way the transcode leaves.
struct Output {
    buffer: *mut u8,
    size: c_ulong,
}

impl Drop for Output {
    fn drop(&mut self) {
        if !self.buffer.is_null() {
            unsafe { free(self.buffer.cast()) }
        }
    }
}

unsafe fn transcode(input: &[u8], keep_exif: bool) -> Vec<u8> {
    let mut src_err: Box<jpeg_error_mgr> = Box::new(mem::zeroed());
    let mut dst_err: Box<jpeg_error_mgr> = Box::new(mem::zeroed());
    jpeg_std_error(&mut src_err);
    jpeg_std_error(&mut dst_err);
    for err in [&mut src_err, &mut dst_err] {
        err.error_exit = Some(error_exit);
        err.emit_message = Some(emit_message);
    }

    let mut src = Box::new(Decompress(mem::zeroed()));
    src.0.common.err = &mut *src_err;
    jpeg_create_decompress(&mut src.0);
    jpeg_mem_src(&mut src.0, input.as_ptr(), input.len() as c_ulong);
    // The two markers that change how the picture is drawn: EXIF (orientation) and ICC
    // (colour). Everything else — comments, XMP, thumbnails, maker notes — is dropped.
    jpeg_save_markers(&mut src.0, APP1, 0xFFFF);
    jpeg_save_markers(&mut src.0, APP2, 0xFFFF);
    jpeg_read_header(&mut src.0, 1);
    let coefficients = jpeg_read_coefficients(&mut src.0);

    let mut dst = Box::new(Compress(mem::zeroed()));
    dst.0.common.err = &mut *dst_err;
    jpeg_create_compress(&mut dst.0);
    jpeg_copy_critical_parameters(&src.0, &mut dst.0);
    dst.0.optimize_coding = 1;
    jpeg_simple_progression(&mut dst.0);

    let mut output = Output { buffer: ptr::null_mut(), size: 0 };
    jpeg_mem_dest(&mut dst.0, &mut output.buffer, &mut output.size);
    jpeg_write_coefficients(&mut dst.0, coefficients);

    let mut marker = src.0.marker_list;
    while !marker.is_null() {
        let m = &*marker;
        let data = std::slice::from_raw_parts(m.data, m.data_length as usize);
        let keep = (m.marker as c_int == APP1 && keep_exif && data.starts_with(b"Exif\0"))
            || (m.marker as c_int == APP2 && data.starts_with(b"ICC_PROFILE\0"));
        if keep {
            jpeg_write_marker(&mut dst.0, m.marker as c_int, m.data, m.data_length);
        }
        marker = m.next;
    }

    jpeg_finish_compress(&mut dst.0);
    jpeg_finish_decompress(&mut src.0);
    let bytes = std::slice::from_raw_parts(output.buffer, output.size as usize).to_vec();

    // Destroyed before the error managers they point at.
    drop(dst);
    drop(src);
    drop(output);
    bytes
}

/// How a fresh encode is laid out, beyond its quality.
#[derive(Default)]
pub struct EncodeOptions<'a> {
    /// The luma component's sampling factors (h, v) over chroma at 1×1 — (1, 1) is 4:4:4,
    /// (2, 1) 4:2:2, (2, 2) 4:2:0. `None` is mozjpeg's default, 4:2:0. A source keeps its own:
    /// halving the colour of red-on-white line art that was 4:4:4 is visible at any quality.
    pub luma_sampling: Option<(u8, u8)>,
    /// APP2 `ICC_PROFILE` payloads to write back, in order — the colour the pixels mean.
    pub icc: &'a [Vec<u8>],
}

/// `components` is 3 (RGB) or 1 (grey).
unsafe fn compress(pixels: &[u8], width: u32, height: u32, components: u8, quality: u8, options: &EncodeOptions) -> Vec<u8> {
    let mut err: Box<jpeg_error_mgr> = Box::new(mem::zeroed());
    jpeg_std_error(&mut err);
    err.error_exit = Some(error_exit);
    err.emit_message = Some(emit_message);

    let mut dst = Box::new(Compress(mem::zeroed()));
    dst.0.common.err = &mut *err;
    jpeg_create_compress(&mut dst.0);
    dst.0.image_width = width;
    dst.0.image_height = height;
    dst.0.input_components = components as c_int;
    dst.0.in_color_space = if components == 1 { J_COLOR_SPACE::JCS_GRAYSCALE } else { J_COLOR_SPACE::JCS_RGB };
    // mozjpeg's default profile is its max-compression one: trellis quantization, optimized
    // Huffman tables and a scan search. Progressive is asked for explicitly all the same.
    jpeg_set_defaults(&mut dst.0);
    jpeg_set_quality(&mut dst.0, quality as c_int, 1);
    if let (Some((h, v)), 3) = (options.luma_sampling, components) {
        let luma = &mut *dst.0.comp_info;
        luma.h_samp_factor = h as c_int;
        luma.v_samp_factor = v as c_int;
    }
    jpeg_simple_progression(&mut dst.0);

    let mut output = Output { buffer: ptr::null_mut(), size: 0 };
    jpeg_mem_dest(&mut dst.0, &mut output.buffer, &mut output.size);
    jpeg_start_compress(&mut dst.0, 1);
    for payload in options.icc {
        jpeg_write_marker(&mut dst.0, APP2, payload.as_ptr(), payload.len() as u32);
    }
    let stride = width as usize * components as usize;
    while dst.0.next_scanline < height {
        let row = pixels[dst.0.next_scanline as usize * stride..].as_ptr();
        jpeg_write_scanlines(&mut dst.0, &row, 1);
    }
    jpeg_finish_compress(&mut dst.0);
    let bytes = std::slice::from_raw_parts(output.buffer, output.size as usize).to_vec();

    // Destroyed before the error manager it points at.
    drop(dst);
    drop(output);
    bytes
}

fn caught(result: std::thread::Result<Vec<u8>>) -> Result<Vec<u8>, String> {
    result.map_err(|payload| match payload.downcast::<JpegFailure>() {
        Ok(failure) => failure.0,
        Err(_) => "the JPEG encoder failed".into(),
    })
}

/// The same picture with its entropy coding redone. `keep_exif` keeps the APP1 EXIF block —
/// worth its bytes only when it carries an orientation the browser has to apply.
pub fn optimize(input: &[u8], keep_exif: bool) -> Result<Vec<u8>, String> {
    // `resume_unwind` skips the panic hook, so a libjpeg error is not printed as a crash.
    caught(panic::catch_unwind(AssertUnwindSafe(|| unsafe { transcode(input, keep_exif) })))
}

/// A lossy encode through mozjpeg — the thumbnails. Its trellis quantization makes a file
/// roughly a fifth to a third smaller than a plain libjpeg-style encoder at the same quality.
pub fn encode_rgb(pixels: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>, String> {
    encode(pixels, width, height, 3, quality, &EncodeOptions::default())
}

/// The same encoder for smart lossy (`lossy.rs`): RGB or grey, with the source's chroma
/// layout and colour profile carried over.
pub fn encode(pixels: &[u8], width: u32, height: u32, components: u8, quality: u8, options: &EncodeOptions) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 || !matches!(components, 1 | 3) || pixels.len() != width as usize * height as usize * components as usize {
        return Err("bad pixel buffer".into());
    }
    let quality = quality.clamp(1, 100);
    caught(panic::catch_unwind(AssertUnwindSafe(|| unsafe { compress(pixels, width, height, components, quality, options) })))
}

/// What a JPEG's header says about re-encoding it: its component count, its chroma layout, and
/// its ICC profile's APP2 payloads. Read by walking the markers up to the first scan.
pub struct Layout {
    /// 1 grey, 3 YCbCr/RGB, 4 CMYK/YCCK.
    pub components: u8,
    /// The luma factors when the layout is one mozjpeg can repeat (chroma 1×1, luma ≤ 2×2).
    pub luma_sampling: Option<(u8, u8)>,
    pub icc: Vec<Vec<u8>>,
}

pub fn layout(bytes: &[u8]) -> Option<Layout> {
    if bytes.get(0..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut at = 2;
    let mut icc = Vec::new();
    let mut frame = None;
    loop {
        // Fill bytes may pad between markers.
        while *bytes.get(at)? == 0xFF && *bytes.get(at + 1)? == 0xFF {
            at += 1;
        }
        if *bytes.get(at)? != 0xFF {
            return None;
        }
        let marker = *bytes.get(at + 1)?;
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        let length = u16::from_be_bytes([*bytes.get(at + 2)?, *bytes.get(at + 3)?]) as usize;
        let data = bytes.get(at + 4..at + 2 + length)?;
        match marker {
            0xE2 if data.starts_with(b"ICC_PROFILE\0") => icc.push(data.to_vec()),
            // SOF0–SOF15 bar DHT (C4), JPG (C8) and DAC (CC): precision, height, width,
            // component count, then 3 bytes per component, the second holding h<<4 | v.
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                let count = *data.get(5)?;
                let factors: Vec<(u8, u8)> = (0..count as usize)
                    .map(|i| data.get(6 + i * 3 + 1).map(|&f| (f >> 4, f & 0x0F)))
                    .collect::<Option<_>>()?;
                let luma = match factors.as_slice() {
                    [(h, v), (1, 1), (1, 1)] if (1..=2).contains(h) && (1..=2).contains(v) => Some((*h, *v)),
                    _ => None,
                };
                frame = Some((count, luma));
            }
            _ => {}
        }
        at += 2 + length;
    }
    // Chunks carry their sequence number at byte 12; libjpeg writes them in order, but a
    // file is free not to.
    icc.sort_by_key(|chunk| chunk.get(12).copied().unwrap_or(0));
    let (components, luma_sampling) = frame?;
    Some(Layout { components, luma_sampling, icc })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// libjpeg's fatal errors and its warnings both come back as an `Err` — the panic unwinds
    /// out of the C frames rather than taking the process with it.
    #[test]
    fn bad_input_is_an_error_not_a_crash() {
        assert!(optimize(b"definitely not a jpeg", false).is_err());

        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode_image(&image::RgbImage::from_pixel(64, 64, image::Rgb([200, 100, 50])))
            .unwrap();
        assert!(optimize(&jpeg, false).is_ok());
        jpeg.truncate(jpeg.len() - 40);
        assert!(optimize(&jpeg, false).is_err());
    }

    #[test]
    fn layout_reads_the_chroma_and_the_profile() {
        let pixels = vec![128u8; 64 * 64 * 3];
        let icc = vec![b"ICC_PROFILE\0\x01\x01fake".to_vec()];
        let halved = encode(&pixels, 64, 64, 3, 80, &EncodeOptions { luma_sampling: None, icc: &icc }).unwrap();
        let read = layout(&halved).unwrap();
        assert_eq!((read.components, read.luma_sampling), (3, Some((2, 2))));
        assert_eq!(read.icc, icc);
        for sampling in [(1, 1), (2, 1)] {
            let options = EncodeOptions { luma_sampling: Some(sampling), icc: &[] };
            let read = layout(&encode(&pixels, 64, 64, 3, 80, &options).unwrap()).unwrap();
            assert_eq!(read.luma_sampling, Some(sampling));
            assert!(read.icc.is_empty());
        }
        let grey = encode(&pixels[..64 * 64], 64, 64, 1, 80, &EncodeOptions::default()).unwrap();
        assert_eq!(layout(&grey).unwrap().components, 1);
        assert!(layout(b"nope").is_none());
    }
}
