//! On-demand, header-only technical metadata prober for Videos and Images.
//!
//! Design goals:
//! - **Zero impact on initial disk scans** (invoked strictly on demand for Search / Inspector / Export).
//! - **Anti-cloud-hydration**: skips `OFFLINE_CLOUD` placeholders without opening them.
//! - **Single-syscall image header reads** (1 open + 1 read into a reusable thread-local 32 KiB
//!   buffer, zero per-file heap allocations, zero pixel decoding) for JPEG (SOF + JFIF + EXIF),
//!   PNG (IHDR + pHYs), BMP, GIF, WebP (VP8/VP8L/VP8X), TIFF/RAW, PSD, SVG, and HEIC/AVIF.
//! - **Optimized video container parsers**: MP4/MOV/M4V/3GP (16 KiB prefetch + direct single-seek
//!   to EOF `moov` + selective streaming traversal skipping large `stco`/`co64`/`stsz` tables),
//!   MKV/WebM (EBML, 64 KiB initial read), AVI (RIFF), plus optional `ffprobe` fallback for exotic
//!   formats (`.mxf`, `.mts`, `.wmv`, `.mpg`).

use std::cell::RefCell;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use image::{ColorType, ImageDecoder, ImageReader};
use mediastat_core::{media_kind_for_extension, MediaKind, MediaMeta};

const FAST_IMAGE_BUF_BYTES: usize = 32 * 1024;
const MAX_IMAGE_EXTENDED_BYTES: usize = 256 * 1024;
const MP4_PREFETCH_BYTES: usize = 16 * 1024;
const MP4_INMEM_MOOV_MAX_BYTES: u64 = 2 * 1024 * 1024;
const MP4_SELECTIVE_MOOV_MAX_BYTES: u64 = 64 * 1024 * 1024;
const MKV_INITIAL_READ_BYTES: usize = 64 * 1024;
const MAX_MKV_HEADER_BYTES: usize = 256 * 1024;
const MAX_AVI_HEADER_BYTES: usize = 64 * 1024;

thread_local! {
    /// Per-worker reusable read buffer to avoid per-file heap allocations across large batches.
    static SCRATCH_BUF: RefCell<Vec<u8>> = RefCell::new(Vec::with_capacity(64 * 1024));
}

/// Read up to `target` bytes from `file` into `buf[start..start + target]`, avoiding a trailing
/// EOF syscall when the caller already knows the bounded read size.
fn read_up_to_at(file: &mut File, buf: &mut Vec<u8>, start: usize, target: usize) -> std::io::Result<usize> {
    if target == 0 {
        return Ok(0);
    }
    let needed_len = start.saturating_add(target);
    if buf.len() < needed_len {
        buf.resize(needed_len, 0);
    }
    let mut got = 0usize;
    while got < target {
        match file.read(&mut buf[start + got..start + target]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

/// Probe technical metadata for a single video or image file.
/// Returns `None` for non-media files, cloud-offline placeholders, or unreadable/unsupported files.
pub fn probe_media_file(
    path: &Path,
    ext_lower: &str,
    file_size: u64,
    is_cloud_offline: bool,
) -> Option<MediaMeta> {
    if is_cloud_offline || file_size == 0 {
        return None;
    }
    let kind = media_kind_for_extension(ext_lower)?;
    match kind {
        MediaKind::Video => probe_video(path, ext_lower, file_size),
        MediaKind::Image => probe_image(path, ext_lower, file_size),
    }
}

fn probe_video(path: &Path, ext_lower: &str, file_size: u64) -> Option<MediaMeta> {
    let native = match ext_lower {
        "mp4" | "m4v" | "mov" | "qt" | "3gp" | "3g2" | "ismv" => probe_mp4_mov(path, file_size),
        "mkv" | "webm" | "mkv3d" | "mk3d" => probe_mkv_webm(path, file_size),
        "avi" | "divx" => probe_avi(path, file_size),
        _ => None,
    };
    if native.is_some() {
        return native;
    }
    probe_via_ffprobe(path, MediaKind::Video, file_size)
}

fn probe_image(path: &Path, ext_lower: &str, file_size: u64) -> Option<MediaMeta> {
    let mut f = File::open(path).ok()?;
    let initial_target = (file_size as usize).min(FAST_IMAGE_BUF_BYTES);

    // Fast path: 1 open + 1 read into thread-local 32 KiB scratch buffer (zero extra syscalls)
    let fast_res = SCRATCH_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        let mut n = read_up_to_at(&mut f, &mut buf, 0, initial_target).ok()?;
        if n == 0 {
            return None;
        }

        // 1. Format-specific zero-alloc parsers directly over the prefetched buffer
        match ext_lower {
            "psd" | "psb" => return parse_psd_bytes(&buf[..n]),
            "svg" => return parse_svg_bytes(&buf[..n]),
            "heic" | "heif" | "hif" | "heics" | "avif" | "avifs" | "cr3" => {
                if let Some(m) = parse_isobmff_image_bytes(&buf[..n], ext_lower) {
                    return Some(m);
                }
                // Some HEIC/AVIF files place `ispe` slightly past 32 KiB
                let ext_target = (file_size as usize).min(64 * 1024);
                if n < ext_target {
                    if let Ok(extra) = read_up_to_at(&mut f, &mut buf, n, ext_target - n) {
                        n += extra;
                        if let Some(m) = parse_isobmff_image_bytes(&buf[..n], ext_lower) {
                            return Some(m);
                        }
                    }
                }
            }
            _ => {}
        }

        // 2. Magic-byte dispatch (handles mismatched extensions too, e.g. JPEG saved as .png)
        if let Some(m) = parse_image_from_header_buf(&buf[..n], ext_lower) {
            return Some(m);
        }

        // 3. JPEG with large APP1/EXIF or ICC profile (>32 KiB before SOF marker):
        // extend the read on the SAME File handle (no second open!).
        if n >= 2 && buf[0] == 0xFF && buf[1] == 0xD8 {
            let ext_target = (file_size as usize).min(MAX_IMAGE_EXTENDED_BYTES);
            if n < ext_target {
                if let Ok(extra) = read_up_to_at(&mut f, &mut buf, n, ext_target - n) {
                    n += extra;
                    if let Some(m) = parse_jpeg_fast(&buf[..n]) {
                        return Some(m);
                    }
                }
            }
        }

        None
    });

    if fast_res.is_some() {
        return fast_res;
    }

    // 4. Fallback via `image` crate header-only decoder reusing the ALREADY OPEN File handle
    if f.seek(SeekFrom::Start(0)).is_ok() {
        let reader = ImageReader::new(BufReader::new(&mut f));
        if let Ok(guessed) = reader.with_guessed_format() {
            if let Ok(decoder) = guessed.into_decoder() {
                let (mut width, mut height) = decoder.dimensions();
                let color_type = decoder.color_type();
                let (codec_or_color, bit_depth) = describe_color_type(color_type);
                let mut dpi = None;
                let mut camera_model = None;
                let mut date_taken = None;

                if matches!(
                    ext_lower,
                    "jpg" | "jpeg" | "jpe" | "jfif" | "jif" | "tif" | "tiff" | "dng" | "cr2"
                        | "nef" | "arw" | "orf" | "rw2" | "pef"
                ) {
                    if let Some(exif) = SCRATCH_BUF.with(|cell| {
                        let buf = cell.borrow();
                        let avail = buf.len().min(file_size as usize).min(MAX_IMAGE_EXTENDED_BYTES);
                        parse_exif_bytes(&buf[..avail])
                    }) {
                        if matches!(exif.orientation, Some(5..=8)) {
                            std::mem::swap(&mut width, &mut height);
                        }
                        dpi = exif.dpi;
                        camera_model = exif.camera_model;
                        date_taken = exif.date_taken;
                    }
                }

                return Some(MediaMeta {
                    kind: MediaKind::Image,
                    width,
                    height,
                    duration_secs: None,
                    fps: None,
                    bitrate_kbps: None,
                    codec_or_color,
                    audio_codec: None,
                    bit_depth: Some(bit_depth),
                    dpi,
                    camera_model,
                    date_taken,
                });
            }
        }
    }

    None
}

/// Dispatch fast single-read pure-Rust image header parsers by magic signature.
fn parse_image_from_header_buf(buf: &[u8], ext_lower: &str) -> Option<MediaMeta> {
    if buf.len() < 8 {
        return None;
    }
    // JPEG (FF D8)
    if buf[0] == 0xFF && buf[1] == 0xD8 {
        return parse_jpeg_fast(buf);
    }
    // PNG (\x89PNG\r\n\x1a\n)
    if &buf[0..8] == b"\x89PNG\r\n\x1a\n" {
        return parse_png_fast(buf);
    }
    // WebP (RIFF....WEBP)
    if buf.len() >= 16 && &buf[0..4] == b"RIFF" && &buf[8..12] == b"WEBP" {
        return parse_webp_fast(buf);
    }
    // GIF (GIF87a / GIF89a)
    if buf.len() >= 10 && (&buf[0..6] == b"GIF87a" || &buf[0..6] == b"GIF89a") {
        return parse_gif_fast(buf);
    }
    // BMP (BM)
    if buf.len() >= 26 && &buf[0..2] == b"BM" {
        return parse_bmp_fast(buf);
    }
    // PSD / PSB (8BPS)
    if buf.len() >= 26 && &buf[0..4] == b"8BPS" {
        return parse_psd_bytes(buf);
    }
    // TIFF / Camera RAW (II*\0 or MM\0*)
    if (buf[0] == b'I' && buf[1] == b'I' && buf[2] == 42 && buf[3] == 0)
        || (buf[0] == b'M' && buf[1] == b'M' && buf[2] == 0 && buf[3] == 42)
    {
        return parse_tiff_image_fast(buf, ext_lower);
    }
    None
}

/// Single-pass JPEG parser extracting SOF dimensions, bit depth, color space, JFIF DPI, and EXIF
/// (camera model, date taken, orientation, DPI) from one prefetched buffer.
fn parse_jpeg_fast(buf: &[u8]) -> Option<MediaMeta> {
    if buf.len() < 4 || buf[0] != 0xFF || buf[1] != 0xD8 {
        return None;
    }

    let mut width: u32 = 0;
    let mut height: u32 = 0;
    let mut precision: u8 = 8;
    let mut components: u8 = 3;
    let mut found_sof = false;
    let mut jfif_dpi: Option<u32> = None;
    let mut exif_data: Option<ExifHeaderData> = None;

    let mut pos = 2usize;
    while pos + 2 <= buf.len() {
        if buf[pos] != 0xFF {
            // Unexpected non-marker byte before SOF
            break;
        }
        while pos < buf.len() && buf[pos] == 0xFF {
            pos += 1;
        }
        if pos >= buf.len() {
            break;
        }
        let marker = buf[pos];
        pos += 1;

        // Standalone markers without length field
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        // Start of Scan (0xDA) or End of Image (0xD9)
        if marker == 0xDA || marker == 0xD9 {
            break;
        }

        if pos + 2 > buf.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > buf.len() {
            // Segment truncated by buffer boundary (caller can extend buffer up to 256 KiB)
            break;
        }
        let payload = &buf[pos + 2..pos + seg_len];

        match marker {
            // APP0 JFIF
            0xE0 if jfif_dpi.is_none() && payload.len() >= 12 && &payload[..5] == b"JFIF\0" => {
                let units = payload[7];
                let x_den = u16::from_be_bytes([payload[8], payload[9]]) as u32;
                if units == 1 && x_den > 0 {
                    jfif_dpi = Some(x_den);
                } else if units == 2 && x_den > 0 {
                    jfif_dpi = Some(((x_den as f64) * 2.54).round() as u32);
                }
            }
            // APP1 EXIF
            0xE1 if exif_data.is_none() && payload.len() > 14 && &payload[..6] == b"Exif\0\0" => {
                exif_data = parse_tiff_ifd(&payload[6..]);
            }
            // Start Of Frame markers (baseline, extended, progressive, lossless)
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF if payload.len() >= 6 => {
                precision = payload[0];
                height = u16::from_be_bytes([payload[1], payload[2]]) as u32;
                width = u16::from_be_bytes([payload[3], payload[4]]) as u32;
                components = payload[5];
                found_sof = width > 0 && height > 0;
                if found_sof {
                    break;
                }
            }
            _ => {}
        }

        pos += seg_len;
    }

    if !found_sof {
        return None;
    }

    let mut dpi = jfif_dpi;
    let mut camera_model = None;
    let mut date_taken = None;
    if let Some(exif) = exif_data {
        if matches!(exif.orientation, Some(5..=8)) {
            std::mem::swap(&mut width, &mut height);
        }
        if exif.dpi.is_some() {
            dpi = exif.dpi;
        }
        camera_model = exif.camera_model;
        date_taken = exif.date_taken;
    }

    let codec_or_color = match components {
        1 => format!("Gray {precision}b"),
        3 => format!("RGB {precision}b"),
        4 => format!("CMYK {precision}b"),
        _ => format!("JPEG {precision}b"),
    };

    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_secs: None,
        fps: None,
        bitrate_kbps: None,
        codec_or_color,
        audio_codec: None,
        bit_depth: Some(precision),
        dpi,
        camera_model,
        date_taken,
    })
}

/// Single-pass PNG parser reading `IHDR` (dimensions, bit depth, color type) and `pHYs` (DPI).
fn parse_png_fast(buf: &[u8]) -> Option<MediaMeta> {
    // 8B signature + 4B len + 4B "IHDR" + 13B IHDR body + 4B CRC = 33B minimum
    if buf.len() < 33 || &buf[0..8] != b"\x89PNG\r\n\x1a\n" || &buf[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]);
    let height = u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]);
    if width == 0 || height == 0 {
        return None;
    }
    let bit_depth = buf[24];
    let color_type = buf[25];
    let effective_bits = bit_depth.max(1);
    let codec_or_color = match color_type {
        0 => format!("Gray {effective_bits}b"),
        2 => format!("RGB {effective_bits}b"),
        3 => "RGB 8b".to_string(), // Indexed palette
        4 => format!("GrayA {effective_bits}b"),
        6 => format!("RGBA {effective_bits}b"),
        _ => format!("PNG {effective_bits}b"),
    };

    // Scan ancillary chunks before IDAT for `pHYs` DPI
    let mut dpi = None;
    let mut pos = 8usize;
    while pos + 12 <= buf.len() {
        let len = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        let cc = &buf[pos + 4..pos + 8];
        if cc == b"IDAT" || cc == b"IEND" {
            break;
        }
        if cc == b"pHYs" && len == 9 && pos + 8 + 9 <= buf.len() {
            let ppu_x = u32::from_be_bytes([
                buf[pos + 8],
                buf[pos + 9],
                buf[pos + 10],
                buf[pos + 11],
            ]);
            let unit = buf[pos + 16];
            if unit == 1 && ppu_x > 0 {
                dpi = Some(((ppu_x as f64) * 0.0254).round() as u32);
            }
            break;
        }
        let next = pos.saturating_add(12).saturating_add(len);
        if next <= pos {
            break;
        }
        pos = next;
    }

    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_secs: None,
        fps: None,
        bitrate_kbps: None,
        codec_or_color,
        audio_codec: None,
        bit_depth: Some(if color_type == 3 { 8 } else { effective_bits }),
        dpi,
        camera_model: None,
        date_taken: None,
    })
}

/// Fast WebP header parser supporting VP8 (lossy), VP8L (lossless), and VP8X (extended).
fn parse_webp_fast(buf: &[u8]) -> Option<MediaMeta> {
    if buf.len() < 30 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WEBP" {
        return None;
    }
    let chunk = &buf[12..16];
    let payload = &buf[20..];
    let (width, height, has_alpha) = match chunk {
        b"VP8 " if payload.len() >= 10 && payload[3] == 0x9D && payload[4] == 0x01 && payload[5] == 0x2A => {
            let w = (u16::from_le_bytes([payload[6], payload[7]]) & 0x3FFF) as u32;
            let h = (u16::from_le_bytes([payload[8], payload[9]]) & 0x3FFF) as u32;
            (w, h, false)
        }
        b"VP8L" if payload.len() >= 5 && payload[0] == 0x2F => {
            let bits = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            let alpha = ((bits >> 28) & 1) != 0;
            (w, h, alpha)
        }
        b"VP8X" if payload.len() >= 10 => {
            let alpha = (payload[0] & 0x10) != 0;
            let w = 1 + (payload[4] as u32 | ((payload[5] as u32) << 8) | ((payload[6] as u32) << 16));
            let h = 1 + (payload[7] as u32 | ((payload[8] as u32) << 8) | ((payload[9] as u32) << 16));
            (w, h, alpha)
        }
        _ => return None,
    };
    if width == 0 || height == 0 {
        return None;
    }
    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_secs: None,
        fps: None,
        bitrate_kbps: None,
        codec_or_color: if has_alpha { "RGBA 8b".into() } else { "RGB 8b".into() },
        audio_codec: None,
        bit_depth: Some(8),
        dpi: None,
        camera_model: None,
        date_taken: None,
    })
}

/// Fast GIF87a / GIF89a header parser (10 bytes).
fn parse_gif_fast(buf: &[u8]) -> Option<MediaMeta> {
    if buf.len() < 10 {
        return None;
    }
    let width = u16::from_le_bytes([buf[6], buf[7]]) as u32;
    let height = u16::from_le_bytes([buf[8], buf[9]]) as u32;
    if width == 0 || height == 0 {
        return None;
    }
    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_secs: None,
        fps: None,
        bitrate_kbps: None,
        codec_or_color: "RGBA 8b".into(),
        audio_codec: None,
        bit_depth: Some(8),
        dpi: None,
        camera_model: None,
        date_taken: None,
    })
}

/// Fast BMP header parser (BITMAPCOREHEADER and BITMAPINFOHEADER/V4/V5).
fn parse_bmp_fast(buf: &[u8]) -> Option<MediaMeta> {
    if buf.len() < 26 || &buf[0..2] != b"BM" {
        return None;
    }
    let dib_size = u32::from_le_bytes([buf[14], buf[15], buf[16], buf[17]]);
    let (width, height, bpp, dpi) = if dib_size == 12 {
        let w = u16::from_le_bytes([buf[18], buf[19]]) as u32;
        let h = u16::from_le_bytes([buf[20], buf[21]]) as u32;
        let bpp = u16::from_le_bytes([buf[24], buf[25]]);
        (w, h, bpp, None)
    } else if dib_size >= 40 && buf.len() >= 30 {
        let w = i32::from_le_bytes([buf[18], buf[19], buf[20], buf[21]]).unsigned_abs();
        let h = i32::from_le_bytes([buf[22], buf[23], buf[24], buf[25]]).unsigned_abs();
        let bpp = u16::from_le_bytes([buf[28], buf[29]]);
        let dpi = if buf.len() >= 42 {
            let ppm = i32::from_le_bytes([buf[38], buf[39], buf[40], buf[41]]);
            if ppm > 0 {
                Some(((ppm as f64) * 0.0254).round() as u32)
            } else {
                None
            }
        } else {
            None
        };
        (w, h, bpp, dpi)
    } else {
        return None;
    };

    if width == 0 || height == 0 {
        return None;
    }
    let (codec_or_color, bit_depth) = match bpp {
        32 => ("RGBA 8b".into(), 8),
        24 => ("RGB 8b".into(), 8),
        16 => ("RGB 5b".into(), 5),
        8 => ("Gray 8b".into(), 8),
        _ => (format!("BMP {bpp}b"), 8),
    };
    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_secs: None,
        fps: None,
        bitrate_kbps: None,
        codec_or_color,
        audio_codec: None,
        bit_depth: Some(bit_depth),
        dpi,
        camera_model: None,
        date_taken: None,
    })
}

/// Fast TIFF & TIFF-based Camera RAW parser directly over the prefetched buffer.
fn parse_tiff_image_fast(buf: &[u8], ext_lower: &str) -> Option<MediaMeta> {
    let exif = parse_tiff_ifd(buf)?;
    let (mut width, mut height) = (exif.width?, exif.height?);
    if width == 0 || height == 0 {
        return None;
    }
    if matches!(exif.orientation, Some(5..=8)) {
        std::mem::swap(&mut width, &mut height);
    }
    let is_raw_ext = !matches!(ext_lower, "tif" | "tiff");
    let bits = exif.bit_depth.unwrap_or(8);
    let codec_or_color = if is_raw_ext {
        format!("RAW ({})", ext_lower.to_ascii_uppercase())
    } else {
        match exif.samples_per_pixel.unwrap_or(3) {
            1 => format!("Gray {bits}b"),
            2 => format!("GrayA {bits}b"),
            3 => format!("RGB {bits}b"),
            4 => format!("RGBA {bits}b"),
            n => format!("TIFF {bits}b ({n}ch)"),
        }
    };
    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_secs: None,
        fps: None,
        bitrate_kbps: None,
        codec_or_color,
        audio_codec: None,
        bit_depth: Some(bits),
        dpi: exif.dpi,
        camera_model: exif.camera_model,
        date_taken: exif.date_taken,
    })
}

fn describe_color_type(ct: ColorType) -> (String, u8) {
    match ct {
        ColorType::L8 => ("Gray 8b".into(), 8),
        ColorType::La8 => ("GrayA 8b".into(), 8),
        ColorType::Rgb8 => ("RGB 8b".into(), 8),
        ColorType::Rgba8 => ("RGBA 8b".into(), 8),
        ColorType::L16 => ("Gray 16b".into(), 16),
        ColorType::La16 => ("GrayA 16b".into(), 16),
        ColorType::Rgb16 => ("RGB 16b".into(), 16),
        ColorType::Rgba16 => ("RGBA 16b".into(), 16),
        ColorType::Rgb32F => ("RGB 32f".into(), 32),
        ColorType::Rgba32F => ("RGBA 32f".into(), 32),
        _ => ("Image".into(), 8),
    }
}

// ============================================================================
// 1. ISO BMFF (MP4 / MOV / M4V / 3GP) Header-Only Parser
// ============================================================================

fn probe_mp4_mov(path: &Path, file_size: u64) -> Option<MediaMeta> {
    let mut f = File::open(path).ok()?;
    let prefetch_target = (file_size as usize).min(MP4_PREFETCH_BYTES);

    // Step 1: Prefetch first 16 KiB in 1 read to skip `ftyp`/`free`/`wide` in RAM
    // (and parse small faststart `moov` boxes in 0 extra syscalls!).
    enum MoovPlan {
        Parsed(Option<MediaMeta>),
        ReadRemainder {
            prefix_end_in_scratch: usize,
            moov_start_in_scratch: usize,
            payload_len: usize,
        },
        StreamAt {
            payload_start: u64,
            payload_end: u64,
        },
        SeekTo(u64),
        NotFound,
    }

    let plan = SCRATCH_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        let n = match read_up_to_at(&mut f, &mut buf, 0, prefetch_target) {
            Ok(n) if n >= 8 => n,
            _ => return MoovPlan::NotFound,
        };
        let mut pos: u64 = 0;
        for _ in 0..128 {
            if pos + 8 > file_size {
                return MoovPlan::NotFound;
            }
            if pos as usize + 8 > n {
                return MoovPlan::SeekTo(pos);
            }
            let p = pos as usize;
            let size32 = u32::from_be_bytes([buf[p], buf[p + 1], buf[p + 2], buf[p + 3]]) as u64;
            let fourcc = [buf[p + 4], buf[p + 5], buf[p + 6], buf[p + 7]];
            let (box_size, header_len) = if size32 == 1 {
                if p + 16 > n {
                    return MoovPlan::SeekTo(pos);
                }
                let sz64 = u64::from_be_bytes([
                    buf[p + 8],
                    buf[p + 9],
                    buf[p + 10],
                    buf[p + 11],
                    buf[p + 12],
                    buf[p + 13],
                    buf[p + 14],
                    buf[p + 15],
                ]);
                (sz64, 16u64)
            } else if size32 == 0 {
                (file_size.saturating_sub(pos), 8u64)
            } else {
                (size32, 8u64)
            };
            if box_size < header_len {
                return MoovPlan::NotFound;
            }
            if &fourcc == b"moov" {
                let payload_len = box_size - header_len;
                let payload_start = pos + header_len;
                let payload_end = pos.saturating_add(box_size).min(file_size);
                if payload_len == 0 || payload_len > MP4_SELECTIVE_MOOV_MAX_BYTES {
                    return MoovPlan::NotFound;
                }
                if payload_end <= n as u64 {
                    return MoovPlan::Parsed(parse_mp4_moov(
                        &buf[payload_start as usize..payload_end as usize],
                        file_size,
                    ));
                }
                if payload_len <= MP4_INMEM_MOOV_MAX_BYTES {
                    return MoovPlan::ReadRemainder {
                        prefix_end_in_scratch: n,
                        moov_start_in_scratch: payload_start as usize,
                        payload_len: payload_len as usize,
                    };
                }
                return MoovPlan::StreamAt {
                    payload_start,
                    payload_end,
                };
            }
            pos = pos.saturating_add(box_size);
        }
        MoovPlan::NotFound
    });

    match plan {
        MoovPlan::Parsed(meta) => return meta,
        MoovPlan::NotFound => return None,
        MoovPlan::ReadRemainder {
            prefix_end_in_scratch,
            moov_start_in_scratch,
            payload_len,
        } => {
            let mut moov = vec![0u8; payload_len];
            let already = prefix_end_in_scratch.saturating_sub(moov_start_in_scratch);
            if already > 0 {
                SCRATCH_BUF.with(|cell| {
                    let buf = cell.borrow();
                    let copy_n = already.min(payload_len);
                    moov[..copy_n].copy_from_slice(&buf[moov_start_in_scratch..moov_start_in_scratch + copy_n]);
                });
            }
            if already < payload_len && f.read_exact(&mut moov[already..]).is_err() {
                return None;
            }
            return parse_mp4_moov(&moov, file_size);
        }
        MoovPlan::StreamAt {
            payload_start,
            payload_end,
        } => {
            return parse_mp4_moov_streaming(&mut f, payload_start, payload_end, file_size);
        }
        MoovPlan::SeekTo(mut pos) => {
            // Single direct seek past `mdat` (or other large top-level box), then prefetch 16 KiB
            // at the target offset so small EOF `moov` boxes finish in 1 read.
            for _ in 0..128 {
                if pos + 8 > file_size {
                    break;
                }
                f.seek(SeekFrom::Start(pos)).ok()?;
                let win_target = (file_size - pos).min(MP4_PREFETCH_BYTES as u64) as usize;
                let step = SCRATCH_BUF.with(|cell| {
                    let mut buf = cell.borrow_mut();
                    let n = match read_up_to_at(&mut f, &mut buf, 0, win_target) {
                        Ok(n) if n >= 8 => n,
                        _ => return MoovPlan::NotFound,
                    };
                    let mut local = 0usize;
                    while local + 8 <= n {
                        let abs_pos = pos + local as u64;
                        let size32 = u32::from_be_bytes([
                            buf[local],
                            buf[local + 1],
                            buf[local + 2],
                            buf[local + 3],
                        ]) as u64;
                        let fourcc = [
                            buf[local + 4],
                            buf[local + 5],
                            buf[local + 6],
                            buf[local + 7],
                        ];
                        let (box_size, header_len) = if size32 == 1 {
                            if local + 16 > n {
                                return MoovPlan::SeekTo(abs_pos);
                            }
                            let sz64 = u64::from_be_bytes([
                                buf[local + 8],
                                buf[local + 9],
                                buf[local + 10],
                                buf[local + 11],
                                buf[local + 12],
                                buf[local + 13],
                                buf[local + 14],
                                buf[local + 15],
                            ]);
                            (sz64, 16u64)
                        } else if size32 == 0 {
                            (file_size.saturating_sub(abs_pos), 8u64)
                        } else {
                            (size32, 8u64)
                        };
                        if box_size < header_len {
                            return MoovPlan::NotFound;
                        }
                        if &fourcc == b"moov" {
                            let payload_len = box_size - header_len;
                            let payload_start = abs_pos + header_len;
                            let payload_end = abs_pos.saturating_add(box_size).min(file_size);
                            if payload_len == 0 || payload_len > MP4_SELECTIVE_MOOV_MAX_BYTES {
                                return MoovPlan::NotFound;
                            }
                            let local_pstart = local + header_len as usize;
                            let local_pend = local_pstart.saturating_add(payload_len as usize);
                            if local_pend <= n {
                                return MoovPlan::Parsed(parse_mp4_moov(
                                    &buf[local_pstart..local_pend],
                                    file_size,
                                ));
                            }
                            if payload_len <= MP4_INMEM_MOOV_MAX_BYTES {
                                return MoovPlan::ReadRemainder {
                                    prefix_end_in_scratch: n,
                                    moov_start_in_scratch: local_pstart,
                                    payload_len: payload_len as usize,
                                };
                            }
                            return MoovPlan::StreamAt {
                                payload_start,
                                payload_end,
                            };
                        }
                        let next_abs = abs_pos.saturating_add(box_size);
                        if next_abs >= pos + n as u64 {
                            return MoovPlan::SeekTo(next_abs);
                        }
                        local = (next_abs - pos) as usize;
                    }
                    MoovPlan::SeekTo(pos + n as u64)
                });

                match step {
                    MoovPlan::Parsed(meta) => return meta,
                    MoovPlan::NotFound => return None,
                    MoovPlan::ReadRemainder {
                        prefix_end_in_scratch,
                        moov_start_in_scratch,
                        payload_len,
                    } => {
                        let mut moov = vec![0u8; payload_len];
                        let already = prefix_end_in_scratch.saturating_sub(moov_start_in_scratch);
                        if already > 0 {
                            SCRATCH_BUF.with(|cell| {
                                let buf = cell.borrow();
                                let copy_n = already.min(payload_len);
                                moov[..copy_n].copy_from_slice(
                                    &buf[moov_start_in_scratch..moov_start_in_scratch + copy_n],
                                );
                            });
                        }
                        if already < payload_len && f.read_exact(&mut moov[already..]).is_err() {
                            return None;
                        }
                        return parse_mp4_moov(&moov, file_size);
                    }
                    MoovPlan::StreamAt {
                        payload_start,
                        payload_end,
                    } => {
                        return parse_mp4_moov_streaming(&mut f, payload_start, payload_end, file_size);
                    }
                    MoovPlan::SeekTo(next_pos) => {
                        if next_pos <= pos {
                            break;
                        }
                        pos = next_pos;
                    }
                }
            }
        }
    }

    None
}

/// Selective streaming `moov` parser for very large (>2 MiB) MP4/MOV movie headers:
/// reads only `mvhd`, `tkhd`, `mdhd`, `hdlr`, `stsd`, and `stts`, seeking directly over multi-MB
/// `stco`/`co64`/`stsz`/`stss`/`ctts`/`udta` boxes without transferring them over disk/SMB.
fn parse_mp4_moov_streaming(
    f: &mut File,
    moov_start: u64,
    moov_end: u64,
    file_size: u64,
) -> Option<MediaMeta> {
    let mut movie_duration_secs: Option<f64> = None;
    let mut video_track: Option<Mp4TrackInfo> = None;
    let mut audio_codec: Option<String> = None;

    let mut pos = moov_start;
    while pos + 8 <= moov_end {
        let Some((fourcc, body_start, box_end)) = read_bmff_box_hdr(f, pos, moov_end) else {
            break;
        };
        if &fourcc == b"mvhd" {
            if let Some(body) = read_bounded_box(f, body_start, box_end, 256) {
                if let Some(d) = parse_mvhd_duration(&body) {
                    if d > 0.0 {
                        movie_duration_secs = Some(d);
                    }
                }
            }
        } else if &fourcc == b"trak" && (video_track.is_none() || audio_codec.is_none()) {
            let t = parse_mp4_trak_streaming(f, body_start, box_end);
            if t.is_video && video_track.is_none() {
                video_track = Some(t);
            } else if t.is_audio && audio_codec.is_none() && !t.codec.is_empty() {
                audio_codec = Some(t.codec);
            }
        }
        pos = box_end;
    }

    finalize_mp4_meta(video_track?, movie_duration_secs, audio_codec, file_size)
}

fn read_bmff_box_hdr(f: &mut File, pos: u64, parent_end: u64) -> Option<([u8; 4], u64, u64)> {
    if pos + 8 > parent_end {
        return None;
    }
    f.seek(SeekFrom::Start(pos)).ok()?;
    let mut hdr = [0u8; 16];
    f.read_exact(&mut hdr[..8]).ok()?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
    let fourcc = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let (box_size, hdr_len) = if size32 == 1 {
        if pos + 16 > parent_end {
            return None;
        }
        f.read_exact(&mut hdr[8..16]).ok()?;
        let sz64 = u64::from_be_bytes([
            hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
        ]);
        (sz64, 16u64)
    } else if size32 == 0 {
        (parent_end.saturating_sub(pos), 8u64)
    } else {
        (size32, 8u64)
    };
    if box_size < hdr_len {
        return None;
    }
    let body_start = pos + hdr_len;
    let box_end = pos.saturating_add(box_size).min(parent_end);
    if box_end <= pos {
        return None;
    }
    Some((fourcc, body_start, box_end))
}

fn read_bounded_box(f: &mut File, start: u64, end: u64, max_bytes: usize) -> Option<Vec<u8>> {
    let len = end.saturating_sub(start).min(max_bytes as u64) as usize;
    if len == 0 {
        return Some(Vec::new());
    }
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; len];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn parse_mp4_trak_streaming(f: &mut File, trak_start: u64, trak_end: u64) -> Mp4TrackInfo {
    let mut info = Mp4TrackInfo::default();
    let mut stts_samples: u64 = 0;
    let mut stts_delta: u64 = 0;

    let mut pos = trak_start;
    while pos + 8 <= trak_end {
        let Some((fourcc, body_start, box_end)) = read_bmff_box_hdr(f, pos, trak_end) else {
            break;
        };
        if &fourcc == b"tkhd" {
            if let Some(body) = read_bounded_box(f, body_start, box_end, 256) {
                apply_tkhd_box(&body, &mut info);
            }
        } else if &fourcc == b"mdia" {
            let mut mpos = body_start;
            while mpos + 8 <= box_end {
                let Some((m_cc, m_start, m_end)) = read_bmff_box_hdr(f, mpos, box_end) else {
                    break;
                };
                if &m_cc == b"mdhd" {
                    if let Some(body) = read_bounded_box(f, m_start, m_end, 256) {
                        apply_mdhd_box(&body, &mut info);
                    }
                } else if &m_cc == b"hdlr" {
                    if let Some(body) = read_bounded_box(f, m_start, m_end, 128) {
                        apply_hdlr_box(&body, &mut info);
                    }
                } else if &m_cc == b"minf" {
                    let mut minf_pos = m_start;
                    while minf_pos + 8 <= m_end {
                        let Some((minf_cc, minf_start, minf_end)) =
                            read_bmff_box_hdr(f, minf_pos, m_end)
                        else {
                            break;
                        };
                        if &minf_cc == b"stbl" {
                            let mut spos = minf_start;
                            while spos + 8 <= minf_end {
                                let Some((st_cc, st_start, st_end)) =
                                    read_bmff_box_hdr(f, spos, minf_end)
                                else {
                                    break;
                                };
                                if &st_cc == b"stsd" {
                                    if let Some(body) = read_bounded_box(f, st_start, st_end, 4096) {
                                        apply_stsd_box(&body, &mut info);
                                    }
                                } else if &st_cc == b"stts" {
                                    // Read up to 512 KiB (~65k entries); skip giant tables beyond that
                                    if let Some(body) =
                                        read_bounded_box(f, st_start, st_end, 512 * 1024)
                                    {
                                        apply_stts_box(&body, &mut stts_samples, &mut stts_delta);
                                    }
                                }
                                // Skip `stco`, `co64`, `stsz`, `stss`, `ctts`, `stsc` directly via seek!
                                spos = st_end;
                            }
                        }
                        minf_pos = minf_end;
                    }
                }
                mpos = m_end;
            }
        }
        pos = box_end;
    }

    if info.is_video && info.mdhd_timescale > 0 && stts_samples > 0 && stts_delta > 0 {
        let fps = (stts_samples as f64 * info.mdhd_timescale as f64) / stts_delta as f64;
        if (0.5..=1000.0).contains(&fps) {
            info.fps = Some(fps as f32);
        }
    }

    info
}

#[derive(Default)]
struct Mp4TrackInfo {
    is_video: bool,
    is_audio: bool,
    tkhd_w: u32,
    tkhd_h: u32,
    rotated_90: bool,
    stsd_w: u32,
    stsd_h: u32,
    mdhd_timescale: u32,
    mdhd_duration: u64,
    codec: String,
    fps: Option<f32>,
}

fn parse_mp4_moov(moov: &[u8], file_size: u64) -> Option<MediaMeta> {
    let mut movie_duration_secs: Option<f64> = None;
    let mut video_track: Option<Mp4TrackInfo> = None;
    let mut audio_codec: Option<String> = None;

    for (fourcc, body) in iter_bmff_boxes(moov) {
        if &fourcc == b"mvhd" {
            if let Some(d) = parse_mvhd_duration(body) {
                if d > 0.0 {
                    movie_duration_secs = Some(d);
                }
            }
        } else if &fourcc == b"trak" {
            let t = parse_mp4_trak(body);
            if t.is_video && video_track.is_none() {
                video_track = Some(t);
            } else if t.is_audio && audio_codec.is_none() && !t.codec.is_empty() {
                audio_codec = Some(t.codec);
            }
        }
    }

    finalize_mp4_meta(video_track?, movie_duration_secs, audio_codec, file_size)
}

fn finalize_mp4_meta(
    vt: Mp4TrackInfo,
    movie_duration_secs: Option<f64>,
    audio_codec: Option<String>,
    file_size: u64,
) -> Option<MediaMeta> {
    let (mut width, mut height) = if vt.stsd_w > 0 && vt.stsd_h > 0 {
        (vt.stsd_w, vt.stsd_h)
    } else {
        (vt.tkhd_w, vt.tkhd_h)
    };
    if vt.rotated_90 {
        std::mem::swap(&mut width, &mut height);
    }

    let track_dur = if vt.mdhd_timescale > 0 && vt.mdhd_duration > 0 {
        Some(vt.mdhd_duration as f64 / vt.mdhd_timescale as f64)
    } else {
        None
    };
    let duration_secs = movie_duration_secs.or(track_dur);
    let bitrate_kbps = duration_secs.and_then(|d| compute_bitrate_kbps(file_size, d));

    if width == 0 && height == 0 && duration_secs.is_none() {
        return None;
    }

    Some(MediaMeta {
        kind: MediaKind::Video,
        width,
        height,
        duration_secs,
        fps: vt.fps,
        bitrate_kbps,
        codec_or_color: if vt.codec.is_empty() {
            "Video".to_string()
        } else {
            vt.codec
        },
        audio_codec,
        bit_depth: None,
        dpi: None,
        camera_model: None,
        date_taken: None,
    })
}

fn parse_mvhd_duration(body: &[u8]) -> Option<f64> {
    if body.is_empty() {
        return None;
    }
    let version = body[0];
    if version == 0 && body.len() >= 20 {
        let timescale = u32::from_be_bytes([body[12], body[13], body[14], body[15]]);
        let duration = u32::from_be_bytes([body[16], body[17], body[18], body[19]]);
        if timescale > 0 && duration > 0 {
            return Some(duration as f64 / timescale as f64);
        }
    } else if version == 1 && body.len() >= 32 {
        let timescale = u32::from_be_bytes([body[20], body[21], body[22], body[23]]);
        let duration = u64::from_be_bytes([
            body[24], body[25], body[26], body[27], body[28], body[29], body[30], body[31],
        ]);
        if timescale > 0 && duration > 0 {
            return Some(duration as f64 / timescale as f64);
        }
    }
    None
}

fn apply_tkhd_box(body: &[u8], info: &mut Mp4TrackInfo) {
    if body.is_empty() {
        return;
    }
    let ver = body[0];
    let (mat_off, dim_off) = if ver == 1 { (52, 88) } else { (40, 76) };
    if body.len() >= dim_off + 8 {
        let a = i32::from_be_bytes([
            body[mat_off],
            body[mat_off + 1],
            body[mat_off + 2],
            body[mat_off + 3],
        ]);
        let b = i32::from_be_bytes([
            body[mat_off + 4],
            body[mat_off + 5],
            body[mat_off + 6],
            body[mat_off + 7],
        ]);
        // Rotation by 90° or 270° sets a == 0 and |b| != 0
        if a == 0 && b != 0 {
            info.rotated_90 = true;
        }
        let w_fixed = u32::from_be_bytes([
            body[dim_off],
            body[dim_off + 1],
            body[dim_off + 2],
            body[dim_off + 3],
        ]);
        let h_fixed = u32::from_be_bytes([
            body[dim_off + 4],
            body[dim_off + 5],
            body[dim_off + 6],
            body[dim_off + 7],
        ]);
        info.tkhd_w = w_fixed >> 16;
        info.tkhd_h = h_fixed >> 16;
    }
}

fn apply_mdhd_box(m_body: &[u8], info: &mut Mp4TrackInfo) {
    if m_body.is_empty() {
        return;
    }
    let ver = m_body[0];
    if ver == 0 && m_body.len() >= 20 {
        info.mdhd_timescale = u32::from_be_bytes([m_body[12], m_body[13], m_body[14], m_body[15]]);
        info.mdhd_duration =
            u32::from_be_bytes([m_body[16], m_body[17], m_body[18], m_body[19]]) as u64;
    } else if ver == 1 && m_body.len() >= 32 {
        info.mdhd_timescale = u32::from_be_bytes([m_body[20], m_body[21], m_body[22], m_body[23]]);
        info.mdhd_duration = u64::from_be_bytes([
            m_body[24], m_body[25], m_body[26], m_body[27], m_body[28], m_body[29], m_body[30],
            m_body[31],
        ]);
    }
}

fn apply_hdlr_box(m_body: &[u8], info: &mut Mp4TrackInfo) {
    if m_body.len() >= 12 {
        let handler = &m_body[8..12];
        if handler == b"vide" {
            info.is_video = true;
        } else if handler == b"soun" {
            info.is_audio = true;
        }
    }
}

fn apply_stsd_box(st_body: &[u8], info: &mut Mp4TrackInfo) {
    if st_body.len() >= 16 {
        let entry = &st_body[8..];
        if entry.len() >= 8 {
            let cc = [entry[4], entry[5], entry[6], entry[7]];
            info.codec = map_mp4_fourcc(&cc);
            if entry.len() >= 36 {
                let w = u16::from_be_bytes([entry[32], entry[33]]) as u32;
                let h = u16::from_be_bytes([entry[34], entry[35]]) as u32;
                if (16..=32768).contains(&w) && (16..=32768).contains(&h) {
                    info.stsd_w = w;
                    info.stsd_h = h;
                }
            }
        }
    }
}

fn apply_stts_box(st_body: &[u8], stts_samples: &mut u64, stts_delta: &mut u64) {
    if st_body.len() >= 8 {
        let count = u32::from_be_bytes([st_body[4], st_body[5], st_body[6], st_body[7]]) as usize;
        let max_entries = ((st_body.len() - 8) / 8).min(count).min(65536);
        for i in 0..max_entries {
            let o = 8 + i * 8;
            let sc = u32::from_be_bytes([
                st_body[o],
                st_body[o + 1],
                st_body[o + 2],
                st_body[o + 3],
            ]) as u64;
            let sd = u32::from_be_bytes([
                st_body[o + 4],
                st_body[o + 5],
                st_body[o + 6],
                st_body[o + 7],
            ]) as u64;
            *stts_samples = stts_samples.saturating_add(sc);
            *stts_delta = stts_delta.saturating_add(sc.saturating_mul(sd));
        }
    }
}

fn parse_mp4_trak(trak: &[u8]) -> Mp4TrackInfo {
    let mut info = Mp4TrackInfo::default();
    let mut stts_samples: u64 = 0;
    let mut stts_delta: u64 = 0;

    for (fourcc, body) in iter_bmff_boxes(trak) {
        if &fourcc == b"tkhd" {
            apply_tkhd_box(body, &mut info);
        } else if &fourcc == b"mdia" {
            for (m_cc, m_body) in iter_bmff_boxes(body) {
                if &m_cc == b"mdhd" {
                    apply_mdhd_box(m_body, &mut info);
                } else if &m_cc == b"hdlr" {
                    apply_hdlr_box(m_body, &mut info);
                } else if &m_cc == b"minf" {
                    for (minf_cc, minf_body) in iter_bmff_boxes(m_body) {
                        if &minf_cc == b"stbl" {
                            for (st_cc, st_body) in iter_bmff_boxes(minf_body) {
                                if &st_cc == b"stsd" {
                                    apply_stsd_box(st_body, &mut info);
                                } else if &st_cc == b"stts" {
                                    apply_stts_box(st_body, &mut stts_samples, &mut stts_delta);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if info.is_video && info.mdhd_timescale > 0 && stts_samples > 0 && stts_delta > 0 {
        let fps = (stts_samples as f64 * info.mdhd_timescale as f64) / stts_delta as f64;
        if (0.5..=1000.0).contains(&fps) {
            info.fps = Some(fps as f32);
        }
    }

    info
}

fn iter_bmff_boxes(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size32 =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let fourcc = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let (box_size, hdr_len) = if size32 == 1 {
            if pos + 16 > data.len() {
                break;
            }
            let sz64 = u64::from_be_bytes([
                data[pos + 8],
                data[pos + 9],
                data[pos + 10],
                data[pos + 11],
                data[pos + 12],
                data[pos + 13],
                data[pos + 14],
                data[pos + 15],
            ]);
            (sz64.min((data.len() - pos) as u64) as usize, 16)
        } else if size32 == 0 {
            (data.len() - pos, 8)
        } else {
            (size32, 8)
        };
        if box_size < hdr_len || pos + box_size > data.len() {
            break;
        }
        out.push((fourcc, &data[pos + hdr_len..pos + box_size]));
        pos += box_size;
    }
    out
}

fn map_mp4_fourcc(cc: &[u8; 4]) -> String {
    match cc {
        b"avc1" | b"avc3" | b"avc2" | b"H264" | b"h264" | b"X264" | b"x264" => "H.264".into(),
        b"hvc1" | b"hev1" | b"HEVC" | b"H265" | b"h265" => "HEVC".into(),
        b"av01" | b"AV01" => "AV1".into(),
        b"vp09" | b"VP90" => "VP9".into(),
        b"vp08" | b"VP80" => "VP8".into(),
        b"mp4v" | b"XVID" | b"xvid" | b"DIVX" | b"DX50" => "MPEG-4".into(),
        b"apch" => "ProRes HQ".into(),
        b"apcn" => "ProRes 422".into(),
        b"apcs" => "ProRes LT".into(),
        b"apco" => "ProRes Proxy".into(),
        b"ap4h" | b"ap4x" => "ProRes 4444".into(),
        b"AVdn" => "DNxHD".into(),
        b"jpeg" | b"mjpa" | b"mjpb" | b"MJPG" | b"mjpg" => "MJPEG".into(),
        b"dvc " | b"dvcp" | b"dvsd" => "DV".into(),
        b"mp4a" => "AAC".into(),
        b"ac-3" => "AC-3".into(),
        b"ec-3" => "E-AC-3".into(),
        b"Opus" => "Opus".into(),
        b"fLaC" => "FLAC".into(),
        b"lpcm" | b"sowt" | b"twos" | b"in24" | b"in32" | b"fl32" => "PCM".into(),
        _ => {
            let s: String = cc
                .iter()
                .filter(|&&b| b.is_ascii_graphic())
                .map(|&b| b as char)
                .collect();
            s
        }
    }
}

// ============================================================================
// 2. Matroska / WebM (EBML) Header-Only Parser
// ============================================================================

fn probe_mkv_webm(path: &Path, file_size: u64) -> Option<MediaMeta> {
    let mut f = File::open(path).ok()?;
    let initial = (file_size as usize).min(MKV_INITIAL_READ_BYTES);
    SCRATCH_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        let mut n = read_up_to_at(&mut f, &mut buf, 0, initial).ok()?;
        if let Some(meta) = parse_mkv_bytes(&buf[..n], file_size) {
            return Some(meta);
        }
        let max_target = (file_size as usize).min(MAX_MKV_HEADER_BYTES);
        if n < max_target {
            if let Ok(extra) = read_up_to_at(&mut f, &mut buf, n, max_target - n) {
                n += extra;
                return parse_mkv_bytes(&buf[..n], file_size);
            }
        }
        None
    })
}

fn parse_mkv_bytes(buf: &[u8], file_size: u64) -> Option<MediaMeta> {
    if buf.len() < 4 || buf[0..4] != [0x1A, 0x45, 0xDF, 0xA3] {
        return None;
    }

    let mut pos = 0usize;
    let mut segment_start = None;
    let mut segment_end = buf.len();

    while pos < buf.len() {
        let (id, id_len) = read_ebml_id(&buf[pos..])?;
        pos += id_len;
        let (size_opt, sz_len) = read_ebml_size(&buf[pos..])?;
        pos += sz_len;
        if id == 0x1853_8067 {
            // Segment
            segment_start = Some(pos);
            if let Some(sz) = size_opt {
                segment_end = (pos.saturating_add(sz as usize)).min(buf.len());
            }
            break;
        }
        let skip = size_opt? as usize;
        pos = pos.saturating_add(skip);
    }

    let seg = &buf[segment_start?..segment_end];
    let mut timestamp_scale: u64 = 1_000_000;
    let mut raw_duration: Option<f64> = None;
    let mut width: u32 = 0;
    let mut height: u32 = 0;
    let mut fps: Option<f32> = None;
    let mut codec = String::new();
    let mut audio_codec: Option<String> = None;

    let mut p = 0usize;
    while p < seg.len() {
        let Some((id, id_len)) = read_ebml_id(&seg[p..]) else {
            break;
        };
        p += id_len;
        let Some((size_opt, sz_len)) = read_ebml_size(&seg[p..]) else {
            break;
        };
        p += sz_len;
        // Stop immediately at first Cluster (video frames begin here)
        if id == 0x1F43_B675 {
            break;
        }
        let Some(sz) = size_opt else {
            break;
        };
        let end = (p.saturating_add(sz as usize)).min(seg.len());
        let body = &seg[p..end];

        if id == 0x1549_A966 {
            // Segment Info
            let mut ip = 0usize;
            while ip < body.len() {
                let Some((eid, el)) = read_ebml_id(&body[ip..]) else {
                    break;
                };
                ip += el;
                let Some((esz_opt, sl)) = read_ebml_size(&body[ip..]) else {
                    break;
                };
                ip += sl;
                let Some(esz) = esz_opt else {
                    break;
                };
                let eend = (ip.saturating_add(esz as usize)).min(body.len());
                let eb = &body[ip..eend];
                if eid == 0x2AD7B1 {
                    timestamp_scale = read_ebml_uint(eb).max(1);
                } else if eid == 0x4489 {
                    raw_duration = read_ebml_float(eb);
                }
                ip = eend;
            }
        } else if id == 0x1654_AE6B {
            // Tracks
            let mut tp = 0usize;
            while tp < body.len() {
                let Some((tid, tl)) = read_ebml_id(&body[tp..]) else {
                    break;
                };
                tp += tl;
                let Some((tsz_opt, sl)) = read_ebml_size(&body[tp..]) else {
                    break;
                };
                tp += sl;
                let Some(tsz) = tsz_opt else {
                    break;
                };
                let tend = (tp.saturating_add(tsz as usize)).min(body.len());
                if tid == 0xAE {
                    // TrackEntry
                    let te = &body[tp..tend];
                    let mut track_type: u64 = 0;
                    let mut t_codec = String::new();
                    let mut def_dur: u64 = 0;
                    let mut tw: u32 = 0;
                    let mut th: u32 = 0;

                    let mut ep = 0usize;
                    while ep < te.len() {
                        let Some((eid, el)) = read_ebml_id(&te[ep..]) else {
                            break;
                        };
                        ep += el;
                        let Some((esz_opt, esl)) = read_ebml_size(&te[ep..]) else {
                            break;
                        };
                        ep += esl;
                        let Some(esz) = esz_opt else {
                            break;
                        };
                        let eend = (ep.saturating_add(esz as usize)).min(te.len());
                        let eb = &te[ep..eend];
                        match eid {
                            0x83 => track_type = read_ebml_uint(eb),
                            0x86 => {
                                t_codec = String::from_utf8_lossy(eb).trim_end_matches('\0').to_string()
                            }
                            0x23_E383 => def_dur = read_ebml_uint(eb),
                            0xE0 => {
                                // Video element
                                let mut vp = 0usize;
                                while vp < eb.len() {
                                    let Some((vid, vl)) = read_ebml_id(&eb[vp..]) else {
                                        break;
                                    };
                                    vp += vl;
                                    let Some((vsz_opt, vsl)) = read_ebml_size(&eb[vp..]) else {
                                        break;
                                    };
                                    vp += vsl;
                                    let Some(vsz) = vsz_opt else {
                                        break;
                                    };
                                    let vend = (vp.saturating_add(vsz as usize)).min(eb.len());
                                    let vb = &eb[vp..vend];
                                    if vid == 0xB0 {
                                        tw = read_ebml_uint(vb) as u32;
                                    } else if vid == 0xBA {
                                        th = read_ebml_uint(vb) as u32;
                                    }
                                    vp = vend;
                                }
                            }
                            _ => {}
                        }
                        ep = eend;
                    }

                    if track_type == 1 && width == 0 {
                        width = tw;
                        height = th;
                        codec = map_mkv_codec(&t_codec);
                        if def_dur > 0 {
                            let f = 1_000_000_000.0 / def_dur as f64;
                            if (0.5..=1000.0).contains(&f) {
                                fps = Some(f as f32);
                            }
                        }
                    } else if track_type == 2 && audio_codec.is_none() && !t_codec.is_empty() {
                        audio_codec = Some(map_mkv_codec(&t_codec));
                    }
                }
                tp = tend;
            }
        }
        p = end;
    }

    let duration_secs = raw_duration.and_then(|d| {
        let s = (d * timestamp_scale as f64) / 1_000_000_000.0;
        if s.is_finite() && s > 0.0 {
            Some(s)
        } else {
            None
        }
    });
    let bitrate_kbps = duration_secs.and_then(|d| compute_bitrate_kbps(file_size, d));

    if width == 0 && height == 0 && duration_secs.is_none() {
        return None;
    }

    Some(MediaMeta {
        kind: MediaKind::Video,
        width,
        height,
        duration_secs,
        fps,
        bitrate_kbps,
        codec_or_color: if codec.is_empty() {
            "MKV".to_string()
        } else {
            codec
        },
        audio_codec,
        bit_depth: None,
        dpi: None,
        camera_model: None,
        date_taken: None,
    })
}

fn read_ebml_id(data: &[u8]) -> Option<(u32, usize)> {
    let first = *data.first()?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || len > data.len() {
        return None;
    }
    let mut val = 0u32;
    for &b in &data[..len] {
        val = (val << 8) | (b as u32);
    }
    Some((val, len))
}

fn read_ebml_size(data: &[u8]) -> Option<(Option<u64>, usize)> {
    let first = *data.first()?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || len > data.len() {
        return None;
    }
    let mask = if len == 8 { 0u8 } else { 0xFFu8 >> len };
    let mut val = (first & mask) as u64;
    for &b in &data[1..len] {
        val = (val << 8) | (b as u64);
    }
    let all_ones = (1u64 << (7 * len)) - 1;
    if val == all_ones {
        Some((None, len))
    } else {
        Some((Some(val), len))
    }
}

fn read_ebml_uint(data: &[u8]) -> u64 {
    let mut v = 0u64;
    for &b in data.iter().take(8) {
        v = (v << 8) | (b as u64);
    }
    v
}

fn read_ebml_float(data: &[u8]) -> Option<f64> {
    match data.len() {
        4 => Some(f32::from_be_bytes([data[0], data[1], data[2], data[3]]) as f64),
        8 => Some(f64::from_be_bytes([
            data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7],
        ])),
        _ => None,
    }
}

fn map_mkv_codec(id: &str) -> String {
    match id {
        "V_MPEG4/ISO/AVC" => "H.264".into(),
        "V_MPEGH/ISO/HEVC" => "HEVC".into(),
        "V_VP9" => "VP9".into(),
        "V_VP8" => "VP8".into(),
        "V_AV1" => "AV1".into(),
        "V_MPEG2" => "MPEG-2".into(),
        "V_PRORES" => "ProRes".into(),
        "V_MJPEG" => "MJPEG".into(),
        "A_OPUS" => "Opus".into(),
        "A_VORBIS" => "Vorbis".into(),
        "A_AAC" | "A_AAC/MPEG4/LC" => "AAC".into(),
        "A_AC3" => "AC-3".into(),
        "A_EAC3" => "E-AC-3".into(),
        "A_DTS" => "DTS".into(),
        "A_FLAC" => "FLAC".into(),
        "A_MPEG/L3" => "MP3".into(),
        "A_PCM/INT/LIT" | "A_PCM/INT/BIG" => "PCM".into(),
        other => other
            .trim_start_matches("V_")
            .trim_start_matches("A_")
            .to_string(),
    }
}

// ============================================================================
// 3. AVI (RIFF) Header-Only Parser
// ============================================================================

fn probe_avi(path: &Path, file_size: u64) -> Option<MediaMeta> {
    let mut f = File::open(path).ok()?;
    let to_read = (file_size as usize).min(MAX_AVI_HEADER_BYTES);
    SCRATCH_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        let n = read_up_to_at(&mut f, &mut buf, 0, to_read).ok()?;
        parse_avi_bytes(&buf[..n], file_size)
    })
}

fn parse_avi_bytes(buf: &[u8], file_size: u64) -> Option<MediaMeta> {
    if buf.len() < 12 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"AVI " {
        return None;
    }
    let mut width: u32 = 0;
    let mut height: u32 = 0;
    let mut avih_us_per_frame: u32 = 0;
    let mut avih_total_frames: u32 = 0;
    let mut stream_fps: Option<f32> = None;
    let mut stream_dur: Option<f64> = None;
    let mut codec = String::new();

    scan_avi_chunks(
        &buf[12..],
        &mut width,
        &mut height,
        &mut avih_us_per_frame,
        &mut avih_total_frames,
        &mut stream_fps,
        &mut stream_dur,
        &mut codec,
    );

    let fps = stream_fps.or_else(|| {
        if avih_us_per_frame > 0 {
            let f = 1_000_000.0 / avih_us_per_frame as f64;
            if (0.5..=1000.0).contains(&f) {
                Some(f as f32)
            } else {
                None
            }
        } else {
            None
        }
    });
    let duration_secs = stream_dur.or_else(|| {
        if avih_total_frames > 0 && avih_us_per_frame > 0 {
            Some((avih_total_frames as f64 * avih_us_per_frame as f64) / 1_000_000.0)
        } else {
            None
        }
    });
    let bitrate_kbps = duration_secs.and_then(|d| compute_bitrate_kbps(file_size, d));

    if width == 0 && height == 0 && duration_secs.is_none() {
        return None;
    }

    Some(MediaMeta {
        kind: MediaKind::Video,
        width,
        height,
        duration_secs,
        fps,
        bitrate_kbps,
        codec_or_color: if codec.is_empty() {
            "AVI".to_string()
        } else {
            codec
        },
        audio_codec: None,
        bit_depth: None,
        dpi: None,
        camera_model: None,
        date_taken: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn scan_avi_chunks(
    data: &[u8],
    width: &mut u32,
    height: &mut u32,
    avih_us_per_frame: &mut u32,
    avih_total_frames: &mut u32,
    stream_fps: &mut Option<f32>,
    stream_dur: &mut Option<f64>,
    codec: &mut String,
) {
    let mut pos = 0usize;
    let mut in_vids_strl = false;

    while pos + 8 <= data.len() {
        let cc = &data[pos..pos + 4];
        let sz = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
            as usize;
        pos += 8;
        let end = pos.saturating_add(sz).min(data.len());
        let body = &data[pos..end];

        if cc == b"LIST" && body.len() >= 4 {
            let list_type = &body[0..4];
            if list_type == b"hdrl" || list_type == b"strl" {
                scan_avi_chunks(
                    &body[4..],
                    width,
                    height,
                    avih_us_per_frame,
                    avih_total_frames,
                    stream_fps,
                    stream_dur,
                    codec,
                );
            } else if list_type == b"movi" {
                break;
            }
        } else if cc == b"avih" && body.len() >= 40 {
            *avih_us_per_frame = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
            *avih_total_frames = u32::from_le_bytes([body[16], body[17], body[18], body[19]]);
            *width = u32::from_le_bytes([body[32], body[33], body[34], body[35]]);
            *height = u32::from_le_bytes([body[36], body[37], body[38], body[39]]);
        } else if cc == b"strh" && body.len() >= 36 {
            if &body[0..4] == b"vids" {
                in_vids_strl = true;
                let h_cc = [body[4], body[5], body[6], body[7]];
                let mapped = map_mp4_fourcc(&h_cc);
                if !mapped.is_empty() && codec.is_empty() {
                    *codec = mapped;
                }
                let scale = u32::from_le_bytes([body[20], body[21], body[22], body[23]]);
                let rate = u32::from_le_bytes([body[24], body[25], body[26], body[27]]);
                let length = u32::from_le_bytes([body[32], body[33], body[34], body[35]]);
                if scale > 0 && rate > 0 {
                    let f = rate as f64 / scale as f64;
                    if (0.5..=1000.0).contains(&f) {
                        *stream_fps = Some(f as f32);
                        if length > 0 {
                            *stream_dur = Some(length as f64 / f);
                        }
                    }
                }
            } else {
                in_vids_strl = false;
            }
        } else if cc == b"strf" && in_vids_strl && body.len() >= 20 && codec.is_empty() {
            let comp = [body[16], body[17], body[18], body[19]];
            let mapped = map_mp4_fourcc(&comp);
            if !mapped.is_empty() {
                *codec = mapped;
            }
        }

        // RIFF chunks are 2-byte aligned
        pos = end + (sz & 1);
    }
}

// ============================================================================
// 4. Image Extra Header Parsers: EXIF/TIFF, PNG DPI, PSD, SVG, HEIC/AVIF
// ============================================================================

#[derive(Default)]
struct ExifHeaderData {
    width: Option<u32>,
    height: Option<u32>,
    bit_depth: Option<u8>,
    samples_per_pixel: Option<u16>,
    orientation: Option<u16>,
    dpi: Option<u32>,
    camera_model: Option<String>,
    date_taken: Option<String>,
}

fn parse_exif_bytes(buf: &[u8]) -> Option<ExifHeaderData> {
    if buf.len() < 12 {
        return None;
    }
    // Case A: Raw TIFF / DNG / CR2 / NEF / ARW (starts with II\x2A\x00 or MM\x00\x2A)
    if (buf[0] == b'I' && buf[1] == b'I' && buf[2] == 42 && buf[3] == 0)
        || (buf[0] == b'M' && buf[1] == b'M' && buf[2] == 0 && buf[3] == 42)
    {
        return parse_tiff_ifd(buf);
    }
    // Case B: JPEG (FF D8 ...) -> scan segments for APP1 "Exif\0\0" or APP0 "JFIF\0"
    if buf[0] == 0xFF && buf[1] == 0xD8 {
        let mut jfif_dpi: Option<u32> = None;
        let mut pos = 2usize;
        while pos + 4 <= buf.len() {
            if buf[pos] != 0xFF {
                break;
            }
            while pos < buf.len() && buf[pos] == 0xFF {
                pos += 1;
            }
            if pos >= buf.len() {
                break;
            }
            let marker = buf[pos];
            pos += 1;
            if marker == 0xDA || marker == 0xD9 {
                break;
            }
            if pos + 2 > buf.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
            if seg_len < 2 || pos + seg_len > buf.len() {
                break;
            }
            let payload = &buf[pos + 2..pos + seg_len];
            if marker == 0xE1 && payload.len() > 14 && &payload[..6] == b"Exif\0\0" {
                if let Some(mut ex) = parse_tiff_ifd(&payload[6..]) {
                    if ex.dpi.is_none() {
                        ex.dpi = jfif_dpi;
                    }
                    return Some(ex);
                }
            } else if marker == 0xE0 && payload.len() >= 12 && &payload[..5] == b"JFIF\0" {
                let units = payload[7];
                let x_den = u16::from_be_bytes([payload[8], payload[9]]) as u32;
                if units == 1 && x_den > 0 {
                    jfif_dpi = Some(x_den);
                } else if units == 2 && x_den > 0 {
                    jfif_dpi = Some(((x_den as f64) * 2.54).round() as u32);
                }
            }
            pos += seg_len;
        }
        if jfif_dpi.is_some() {
            return Some(ExifHeaderData {
                dpi: jfif_dpi,
                ..Default::default()
            });
        }
    }
    None
}

fn parse_tiff_ifd(tiff: &[u8]) -> Option<ExifHeaderData> {
    if tiff.len() < 8 {
        return None;
    }
    let le = match (&tiff[0..2], &tiff[2..4]) {
        (b"II", [42, 0]) => true,
        (b"MM", [0, 42]) => false,
        _ => return None,
    };
    let r16 = |o: usize| -> Option<u16> {
        let s = tiff.get(o..o + 2)?;
        Some(if le {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        })
    };
    let r32 = |o: usize| -> Option<u32> {
        let s = tiff.get(o..o + 4)?;
        Some(if le {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else {
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        })
    };
    let read_ascii = |count: u32, val_off: usize| -> Option<String> {
        let c = (count as usize).min(128);
        if c == 0 {
            return None;
        }
        let start = if c <= 4 { val_off } else { r32(val_off)? as usize };
        let slice = tiff.get(start..start + c)?;
        let s = String::from_utf8_lossy(slice)
            .trim_end_matches('\0')
            .trim()
            .to_string();
        if s.is_empty() { None } else { Some(s) }
    };
    let read_uint = |typ: u16, val_off: usize| -> Option<u32> {
        match typ {
            3 => r16(val_off).map(u32::from),
            4 => r32(val_off),
            _ => None,
        }
    };
    let read_rational = |val_off: usize| -> Option<f64> {
        let off = r32(val_off)? as usize;
        let num = r32(off)? as f64;
        let den = r32(off + 4)? as f64;
        if den > 0.0 { Some(num / den) } else { None }
    };

    let ifd0 = r32(4)? as usize;
    let count0 = r16(ifd0)? as usize;
    let mut out = ExifHeaderData::default();
    let mut make: Option<String> = None;
    let mut model: Option<String> = None;
    let mut res_unit: u32 = 2; // 2 = inches (DPI), 3 = cm
    let mut x_res: Option<f64> = None;
    let mut exif_ifd_off: Option<usize> = None;

    for i in 0..count0.min(128) {
        let e = ifd0 + 2 + i * 12;
        if e + 12 > tiff.len() {
            break;
        }
        let tag = r16(e)?;
        let typ = r16(e + 2)?;
        let cnt = r32(e + 4)?;
        let val_off = e + 8;
        match tag {
            0x0100 => out.width = read_uint(typ, val_off),
            0x0101 => out.height = read_uint(typ, val_off),
            0x0102 => {
                // BitsPerSample: inline when count <= 2, offset when count >= 3 (e.g. RGB [8,8,8])
                out.bit_depth = if typ == 3 && cnt > 2 {
                    r32(val_off)
                        .and_then(|off| r16(off as usize))
                        .map(|v| v as u8)
                } else {
                    read_uint(typ, val_off).map(|v| v as u8)
                };
            }
            0x010F => make = read_ascii(cnt, val_off),
            0x0110 => model = read_ascii(cnt, val_off),
            0x0112 => out.orientation = read_uint(typ, val_off).map(|v| v as u16),
            0x0115 => out.samples_per_pixel = read_uint(typ, val_off).map(|v| v as u16),
            0x011A if typ == 5 => x_res = read_rational(val_off),
            0x0128 => {
                if let Some(u) = read_uint(typ, val_off) {
                    res_unit = u;
                }
            }
            0x0132 if out.date_taken.is_none() => {
                out.date_taken = read_ascii(cnt, val_off).map(|s| normalize_exif_date(&s));
            }
            0x8769 => exif_ifd_off = read_uint(typ, val_off).map(|v| v as usize),
            _ => {}
        }
    }

    if let Some(exif_off) = exif_ifd_off {
        if let Some(ecnt) = r16(exif_off) {
            for i in 0..(ecnt as usize).min(128) {
                let e = exif_off + 2 + i * 12;
                if e + 12 > tiff.len() {
                    break;
                }
                let tag = r16(e)?;
                let typ = r16(e + 2)?;
                let cnt = r32(e + 4)?;
                let val_off = e + 8;
                match tag {
                    0x9003 => {
                        if let Some(dt) = read_ascii(cnt, val_off) {
                            out.date_taken = Some(normalize_exif_date(&dt));
                        }
                    }
                    0xA002 if out.width.is_none() => out.width = read_uint(typ, val_off),
                    0xA003 if out.height.is_none() => out.height = read_uint(typ, val_off),
                    _ => {}
                }
            }
        }
    }

    if let Some(xr) = x_res {
        let dpi = if res_unit == 3 { xr * 2.54 } else { xr };
        if (1.0..=20_000.0).contains(&dpi) {
            out.dpi = Some(dpi.round() as u32);
        }
    }

    out.camera_model = match (make, model) {
        (Some(mk), Some(md)) => {
            if md.to_ascii_lowercase().starts_with(&mk.to_ascii_lowercase()) {
                Some(md)
            } else {
                Some(format!("{mk} {md}"))
            }
        }
        (None, Some(md)) => Some(md),
        (Some(mk), None) => Some(mk),
        (None, None) => None,
    };

    Some(out)
}

fn normalize_exif_date(raw: &str) -> String {
    // Convert "2025:09:26 14:32:10" -> "2025-09-26 14:32"
    let b = raw.as_bytes();
    if b.len() >= 16 && b[4] == b':' && b[7] == b':' {
        format!(
            "{}-{}-{} {}",
            &raw[0..4],
            &raw[5..7],
            &raw[8..10],
            &raw[11..16]
        )
    } else {
        raw.to_string()
    }
}

fn parse_psd_bytes(hdr: &[u8]) -> Option<MediaMeta> {
    if hdr.len() < 26 || &hdr[0..4] != b"8BPS" {
        return None;
    }
    let channels = u16::from_be_bytes([hdr[12], hdr[13]]);
    let height = u32::from_be_bytes([hdr[14], hdr[15], hdr[16], hdr[17]]);
    let width = u32::from_be_bytes([hdr[18], hdr[19], hdr[20], hdr[21]]);
    let depth = u16::from_be_bytes([hdr[22], hdr[23]]) as u8;
    let mode = u16::from_be_bytes([hdr[24], hdr[25]]);
    let mode_str = match mode {
        1 => "Gray",
        3 => "RGB",
        4 => "CMYK",
        9 => "Lab",
        _ => "PSD",
    };
    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_secs: None,
        fps: None,
        bitrate_kbps: None,
        codec_or_color: format!("{mode_str} {depth}b ({channels}ch)"),
        audio_codec: None,
        bit_depth: Some(depth),
        dpi: None,
        camera_model: None,
        date_taken: None,
    })
}

fn parse_svg_bytes(buf: &[u8]) -> Option<MediaMeta> {
    let text = String::from_utf8_lossy(&buf[..buf.len().min(8192)]);
    let svg_pos = text.find("<svg")?;
    let tag_end = text[svg_pos..].find('>')? + svg_pos;
    let tag = &text[svg_pos..=tag_end];

    let (mut w, mut h) = (0u32, 0u32);
    if let Some(vb) = extract_xml_attr(tag, "viewBox") {
        let nums: Vec<f64> = vb
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter_map(|p| p.parse::<f64>().ok())
            .collect();
        if nums.len() == 4 && nums[2] > 0.0 && nums[3] > 0.0 {
            w = nums[2].round() as u32;
            h = nums[3].round() as u32;
        }
    }
    if w == 0 || h == 0 {
        if let (Some(ws), Some(hs)) = (
            extract_xml_attr(tag, "width"),
            extract_xml_attr(tag, "height"),
        ) {
            let parse_px = |s: &str| -> u32 {
                let digits: String = s
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '.')
                    .collect();
                digits.parse::<f64>().ok().map(|v| v.round() as u32).unwrap_or(0)
            };
            w = parse_px(&ws);
            h = parse_px(&hs);
        }
    }

    Some(MediaMeta {
        kind: MediaKind::Image,
        width: w,
        height: h,
        duration_secs: None,
        fps: None,
        bitrate_kbps: None,
        codec_or_color: "SVG Vector".into(),
        audio_codec: None,
        bit_depth: None,
        dpi: None,
        camera_model: None,
        date_taken: None,
    })
}

fn extract_xml_attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=");
    let idx = tag.find(&needle)?;
    let rest = tag[idx + needle.len()..].trim_start();
    let quote = rest.as_bytes().first().copied()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let after = &rest[1..];
    let end = after.find(quote as char)?;
    Some(after[..end].to_string())
}

fn parse_isobmff_image_bytes(buf: &[u8], ext_lower: &str) -> Option<MediaMeta> {
    // Find `ispe` (Image Spatial Extents) FullBox: 4B size + "ispe" + 4B ver/flags + 4B w + 4B h
    let mut best: Option<(u32, u32)> = None;
    for i in 0..buf.len().saturating_sub(16) {
        if &buf[i..i + 4] == b"ispe" && i + 16 <= buf.len() {
            let w = u32::from_be_bytes([buf[i + 8], buf[i + 9], buf[i + 10], buf[i + 11]]);
            let h = u32::from_be_bytes([buf[i + 12], buf[i + 13], buf[i + 14], buf[i + 15]]);
            if (16..=65536).contains(&w)
                && (16..=65536).contains(&h)
                && best.is_none_or(|(bw, bh)| (w as u64 * h as u64) > (bw as u64 * bh as u64))
            {
                best = Some((w, h));
            }
        }
    }
    let (width, height) = best?;
    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_secs: None,
        fps: None,
        bitrate_kbps: None,
        codec_or_color: ext_lower.to_ascii_uppercase(),
        audio_codec: None,
        bit_depth: None,
        dpi: None,
        camera_model: None,
        date_taken: None,
    })
}

// ============================================================================
// 5. Optional `ffprobe` Fallback (for `.wmv`, `.mpg`, `.mts`, `.mxf`, `.braw`)
// ============================================================================

fn ffprobe_available() -> bool {
    static AVAIL: OnceLock<bool> = OnceLock::new();
    *AVAIL.get_or_init(|| {
        let mut cmd = Command::new("ffprobe");
        cmd.arg("-version");
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        cmd.output().map(|o| o.status.success()).unwrap_or(false)
    })
}

fn probe_via_ffprobe(path: &Path, kind: MediaKind, file_size: u64) -> Option<MediaMeta> {
    if !ffprobe_available() {
        return None;
    }
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "quiet",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
    ])
    .arg(path);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let streams = json.get("streams")?.as_array()?;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut fps = None;
    let mut codec = String::new();
    let mut audio_codec = None;

    for s in streams {
        let stype = s.get("codec_type").and_then(|v| v.as_str()).unwrap_or("");
        if stype == "video" && width == 0 {
            width = s.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            height = s.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            if let Some(cn) = s.get("codec_name").and_then(|v| v.as_str()) {
                codec = cn.to_ascii_uppercase();
            }
            if let Some(fr) = s
                .get("avg_frame_rate")
                .or_else(|| s.get("r_frame_rate"))
                .and_then(|v| v.as_str())
            {
                if let Some((num, den)) = fr.split_once('/') {
                    if let (Ok(n), Ok(d)) = (num.parse::<f64>(), den.parse::<f64>()) {
                        if d > 0.0 && n > 0.0 {
                            let f = n / d;
                            if (0.5..=1000.0).contains(&f) {
                                fps = Some(f as f32);
                            }
                        }
                    }
                }
            }
        } else if stype == "audio" && audio_codec.is_none() {
            if let Some(cn) = s.get("codec_name").and_then(|v| v.as_str()) {
                audio_codec = Some(cn.to_ascii_uppercase());
            }
        }
    }

    let duration_secs = json
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|&d| d.is_finite() && d > 0.0);

    let bitrate_kbps = json
        .get("format")
        .and_then(|f| f.get("bit_rate"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u64>().ok())
        .map(|bps| (bps / 1000) as u32)
        .filter(|&k| k > 0)
        .or_else(|| duration_secs.and_then(|d| compute_bitrate_kbps(file_size, d)));

    if width == 0 && height == 0 && duration_secs.is_none() {
        return None;
    }

    Some(MediaMeta {
        kind,
        width,
        height,
        duration_secs,
        fps,
        bitrate_kbps,
        codec_or_color: if codec.is_empty() {
            "Video".to_string()
        } else {
            codec
        },
        audio_codec,
        bit_depth: None,
        dpi: None,
        camera_model: None,
        date_taken: None,
    })
}

#[inline]
fn compute_bitrate_kbps(file_size: u64, duration_secs: f64) -> Option<u32> {
    if file_size == 0 || !duration_secs.is_finite() || duration_secs <= 0.0 {
        return None;
    }
    let kbps = ((file_size as f64) * 8.0) / (duration_secs * 1000.0);
    if kbps.is_finite() && kbps >= 1.0 {
        Some(kbps.round().min(u32::MAX as f64) as u32)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn make_bmff_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn test_probe_synthetic_mp4_mkv_avi_png_and_anti_cloud() {
        let dir = tempdir().unwrap();

        // 1. Synthetic MP4 (1920x1080, 30 fps, 10s, H.264, 5 MB file -> ~4000 kbps)
        let mut mvhd = vec![0u8; 24];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes()); // timescale
        mvhd[16..20].copy_from_slice(&10_000u32.to_be_bytes()); // 10s

        let mut tkhd = vec![0u8; 84];
        tkhd[76..80].copy_from_slice(&(1920u32 << 16).to_be_bytes());
        tkhd[80..84].copy_from_slice(&(1080u32 << 16).to_be_bytes());

        let mut mdhd = vec![0u8; 24];
        mdhd[12..16].copy_from_slice(&30_000u32.to_be_bytes()); // timescale 30000
        mdhd[16..20].copy_from_slice(&300_000u32.to_be_bytes()); // 10s

        let mut hdlr = vec![0u8; 16];
        hdlr[8..12].copy_from_slice(b"vide");

        let mut stsd = vec![0u8; 8 + 40];
        stsd[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd[8..12].copy_from_slice(&40u32.to_be_bytes());
        stsd[12..16].copy_from_slice(b"avc1");
        stsd[40..42].copy_from_slice(&1920u16.to_be_bytes());
        stsd[42..44].copy_from_slice(&1080u16.to_be_bytes());

        let mut stts = vec![0u8; 16];
        stts[4..8].copy_from_slice(&1u32.to_be_bytes());
        stts[8..12].copy_from_slice(&300u32.to_be_bytes()); // 300 frames
        stts[12..16].copy_from_slice(&1000u32.to_be_bytes()); // delta 1000 -> 30 fps

        let mut stbl_p = Vec::new();
        stbl_p.extend(make_bmff_box(b"stsd", &stsd));
        stbl_p.extend(make_bmff_box(b"stts", &stts));
        let minf = make_bmff_box(b"minf", &make_bmff_box(b"stbl", &stbl_p));
        let mut mdia_p = Vec::new();
        mdia_p.extend(make_bmff_box(b"mdhd", &mdhd));
        mdia_p.extend(make_bmff_box(b"hdlr", &hdlr));
        mdia_p.extend(minf);
        let mut trak_p = Vec::new();
        trak_p.extend(make_bmff_box(b"tkhd", &tkhd));
        trak_p.extend(make_bmff_box(b"mdia", &mdia_p));
        let mut moov_p = Vec::new();
        moov_p.extend(make_bmff_box(b"mvhd", &mvhd));
        moov_p.extend(make_bmff_box(b"trak", &trak_p));

        let mut mp4_bytes = Vec::new();
        mp4_bytes.extend(make_bmff_box(b"ftyp", b"isom\0\0\x02\0"));
        mp4_bytes.extend(make_bmff_box(b"moov", &moov_p));
        let mp4_path = dir.path().join("drone.mp4");
        std::fs::write(&mp4_path, &mp4_bytes).unwrap();

        let meta = probe_media_file(&mp4_path, "mp4", 5_000_000, false).expect("MP4 parsed");
        assert_eq!(meta.kind, MediaKind::Video);
        assert_eq!((meta.width, meta.height), (1920, 1080));
        assert!((meta.duration_secs.unwrap() - 10.0).abs() < 0.01);
        assert!((meta.fps.unwrap() - 30.0).abs() < 0.01);
        assert_eq!(meta.bitrate_kbps, Some(4000));
        assert_eq!(meta.codec_or_color, "H.264");

        // Anti-cloud-hydration must return None without opening
        assert!(probe_media_file(&mp4_path, "mp4", 5_000_000, true).is_none());

        // 2. Synthetic AVI (1280x720, 25 fps, 4s, MJPG)
        let mut avih = vec![0u8; 40];
        avih[0..4].copy_from_slice(&40_000u32.to_le_bytes()); // 25 fps
        avih[16..20].copy_from_slice(&100u32.to_le_bytes()); // 100 frames -> 4s
        avih[32..36].copy_from_slice(&1280u32.to_le_bytes());
        avih[36..40].copy_from_slice(&720u32.to_le_bytes());
        let mut strh = vec![0u8; 36];
        strh[0..4].copy_from_slice(b"vids");
        strh[4..8].copy_from_slice(b"MJPG");
        strh[20..24].copy_from_slice(&1u32.to_le_bytes());
        strh[24..28].copy_from_slice(&25u32.to_le_bytes());
        strh[32..36].copy_from_slice(&100u32.to_le_bytes());
        let mut hdrl = Vec::new();
        hdrl.extend_from_slice(b"hdrl");
        hdrl.extend_from_slice(b"avih");
        hdrl.extend_from_slice(&(avih.len() as u32).to_le_bytes());
        hdrl.extend_from_slice(&avih);
        hdrl.extend_from_slice(b"strh");
        hdrl.extend_from_slice(&(strh.len() as u32).to_le_bytes());
        hdrl.extend_from_slice(&strh);
        let mut avi_bytes = Vec::new();
        avi_bytes.extend_from_slice(b"RIFF");
        avi_bytes.extend_from_slice(&((12 + hdrl.len()) as u32).to_le_bytes());
        avi_bytes.extend_from_slice(b"AVI ");
        avi_bytes.extend_from_slice(b"LIST");
        avi_bytes.extend_from_slice(&(hdrl.len() as u32).to_le_bytes());
        avi_bytes.extend_from_slice(&hdrl);
        let avi_path = dir.path().join("clip.avi");
        std::fs::write(&avi_path, &avi_bytes).unwrap();

        let avi_meta = probe_media_file(&avi_path, "avi", 2_000_000, false).expect("AVI parsed");
        assert_eq!((avi_meta.width, avi_meta.height), (1280, 720));
        assert!((avi_meta.fps.unwrap() - 25.0).abs() < 0.01);
        assert!((avi_meta.duration_secs.unwrap() - 4.0).abs() < 0.01);
        assert_eq!(avi_meta.codec_or_color, "MJPEG");

        // 3. Real PNG written via `image` crate (640x480 RGB 8b)
        let png_path = dir.path().join("photo.png");
        let img = image::RgbImage::new(640, 480);
        img.save(&png_path).unwrap();
        let png_meta = probe_media_file(&png_path, "png", 10_000, false).expect("PNG parsed");
        assert_eq!(png_meta.kind, MediaKind::Image);
        assert_eq!((png_meta.width, png_meta.height), (640, 480));
        assert_eq!(png_meta.codec_or_color, "RGB 8b");
        assert_eq!(png_meta.bit_depth, Some(8));
    }

    #[test]
    fn test_single_read_image_parsers_jpeg_png_bmp_gif_webp_tiff_and_exif() {
        let dir = tempdir().unwrap();

        // 1. Synthetic JPEG with APP1 EXIF (Sony ILCE-7M4, Orientation=6 -> swap 4000x3000 to 3000x4000, 300 DPI) + SOF0
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II"); // Little-endian
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset = 8
        // IFD0: 5 entries -> size = 2 + 5*12 + 4 = 66 bytes -> strings start at offset 8 + 66 = 74
        let make_str = b"Sony\0";
        let model_str = b"ILCE-7M4\0";
        let date_str = b"2025:09:26 14:32:10\0";
        let make_off = 74u32;
        let model_off = make_off + make_str.len() as u32;
        let date_off = model_off + model_str.len() as u32;
        let xres_off = date_off + date_str.len() as u32;

        tiff.extend_from_slice(&5u16.to_le_bytes());
        // Tag 0x010F Make (ASCII, count 5)
        tiff.extend_from_slice(&0x010Fu16.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&(make_str.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&make_off.to_le_bytes());
        // Tag 0x0110 Model (ASCII, count 9)
        tiff.extend_from_slice(&0x0110u16.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&(model_str.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&model_off.to_le_bytes());
        // Tag 0x0112 Orientation = 6 (90° CW -> swap width/height)
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&6u16.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        // Tag 0x011A XResolution = 300/1 (RATIONAL)
        tiff.extend_from_slice(&0x011Au16.to_le_bytes());
        tiff.extend_from_slice(&5u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&xres_off.to_le_bytes());
        // Tag 0x0132 DateTime
        tiff.extend_from_slice(&0x0132u16.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&(date_str.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&date_off.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0
        tiff.extend_from_slice(make_str);
        tiff.extend_from_slice(model_str);
        tiff.extend_from_slice(date_str);
        tiff.extend_from_slice(&300u32.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());

        let mut app1 = Vec::new();
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);

        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpg.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
        jpg.extend_from_slice(&app1);
        // SOF0: precision=8, height=3000, width=4000, components=3
        let sof0 = [8u8, (3000u16 >> 8) as u8, (3000u16 & 0xFF) as u8, (4000u16 >> 8) as u8, (4000u16 & 0xFF) as u8, 3u8];
        jpg.extend_from_slice(&[0xFF, 0xC0]);
        jpg.extend_from_slice(&((sof0.len() + 2) as u16).to_be_bytes());
        jpg.extend_from_slice(&sof0);
        jpg.extend_from_slice(&[0xFF, 0xD9]);

        let jpg_path = dir.path().join("camera.jpg");
        std::fs::write(&jpg_path, &jpg).unwrap();
        let jm = probe_media_file(&jpg_path, "jpg", jpg.len() as u64, false).expect("JPEG parsed");
        assert_eq!((jm.width, jm.height), (3000, 4000)); // swapped by EXIF orientation 6
        assert_eq!(jm.codec_or_color, "RGB 8b");
        assert_eq!(jm.dpi, Some(300));
        assert_eq!(jm.camera_model.as_deref(), Some("Sony ILCE-7M4"));
        assert_eq!(jm.date_taken.as_deref(), Some("2025-09-26 14:32"));

        // 2. Synthetic PNG with IHDR (1920x1080 RGBA 16b) + pHYs (11811 px/m -> 300 DPI)
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1920u32.to_be_bytes());
        png.extend_from_slice(&1080u32.to_be_bytes());
        png.extend_from_slice(&[16, 6, 0, 0, 0]); // 16-bit RGBA
        png.extend_from_slice(&0u32.to_be_bytes()); // CRC
        png.extend_from_slice(&9u32.to_be_bytes());
        png.extend_from_slice(b"pHYs");
        png.extend_from_slice(&11811u32.to_be_bytes());
        png.extend_from_slice(&11811u32.to_be_bytes());
        png.push(1); // meters
        png.extend_from_slice(&0u32.to_be_bytes()); // CRC
        let png_path = dir.path().join("render.png");
        std::fs::write(&png_path, &png).unwrap();
        let pm = probe_media_file(&png_path, "png", png.len() as u64, false).expect("PNG parsed");
        assert_eq!((pm.width, pm.height), (1920, 1080));
        assert_eq!(pm.codec_or_color, "RGBA 16b");
        assert_eq!(pm.bit_depth, Some(16));
        assert_eq!(pm.dpi, Some(300));

        // 3. Synthetic BMP (1280x720, 24-bit RGB)
        let mut bmp = vec![0u8; 54];
        bmp[0..2].copy_from_slice(b"BM");
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp[18..22].copy_from_slice(&1280i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&(-720i32).to_le_bytes()); // top-down negative height
        bmp[28..30].copy_from_slice(&24u16.to_le_bytes());
        let bmp_path = dir.path().join("frame.bmp");
        std::fs::write(&bmp_path, &bmp).unwrap();
        let bm = probe_media_file(&bmp_path, "bmp", bmp.len() as u64, false).expect("BMP parsed");
        assert_eq!((bm.width, bm.height), (1280, 720));
        assert_eq!(bm.codec_or_color, "RGB 8b");

        // 4. Synthetic GIF89a (800x600)
        let mut gif = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        gif.extend_from_slice(&800u16.to_le_bytes());
        gif.extend_from_slice(&600u16.to_le_bytes());
        gif.extend_from_slice(&[0u8; 6]);
        let gif_path = dir.path().join("anim.gif");
        std::fs::write(&gif_path, &gif).unwrap();
        let gm = probe_media_file(&gif_path, "gif", gif.len() as u64, false).expect("GIF parsed");
        assert_eq!((gm.width, gm.height), (800, 600));

        // 5. Synthetic WebP VP8X (2560x1440 with alpha)
        let mut webp = Vec::new();
        webp.extend_from_slice(b"RIFF");
        webp.extend_from_slice(&22u32.to_le_bytes());
        webp.extend_from_slice(b"WEBP");
        webp.extend_from_slice(b"VP8X");
        webp.extend_from_slice(&10u32.to_le_bytes());
        let w_m1 = 2560u32 - 1;
        let h_m1 = 1440u32 - 1;
        webp.extend_from_slice(&[
            0x10, 0, 0, 0, // alpha flag set
            (w_m1 & 0xFF) as u8,
            ((w_m1 >> 8) & 0xFF) as u8,
            ((w_m1 >> 16) & 0xFF) as u8,
            (h_m1 & 0xFF) as u8,
            ((h_m1 >> 8) & 0xFF) as u8,
            ((h_m1 >> 16) & 0xFF) as u8,
        ]);
        let webp_path = dir.path().join("hero.webp");
        std::fs::write(&webp_path, &webp).unwrap();
        let wm = probe_media_file(&webp_path, "webp", webp.len() as u64, false).expect("WebP parsed");
        assert_eq!((wm.width, wm.height), (2560, 1440));
        assert_eq!(wm.codec_or_color, "RGBA 8b");
    }

    #[test]
    fn test_mp4_moov_at_end_and_streaming_selective_skip() {
        let dir = tempdir().unwrap();

        let mut mvhd = vec![0u8; 24];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&20_000u32.to_be_bytes()); // 20s

        let mut tkhd = vec![0u8; 84];
        tkhd[76..80].copy_from_slice(&(3840u32 << 16).to_be_bytes());
        tkhd[80..84].copy_from_slice(&(2160u32 << 16).to_be_bytes());

        let mut mdhd = vec![0u8; 24];
        mdhd[12..16].copy_from_slice(&60_000u32.to_be_bytes());
        mdhd[16..20].copy_from_slice(&1_200_000u32.to_be_bytes());

        let mut hdlr = vec![0u8; 16];
        hdlr[8..12].copy_from_slice(b"vide");

        let mut stsd = vec![0u8; 8 + 40];
        stsd[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd[8..12].copy_from_slice(&40u32.to_be_bytes());
        stsd[12..16].copy_from_slice(b"hvc1");
        stsd[40..42].copy_from_slice(&3840u16.to_be_bytes());
        stsd[42..44].copy_from_slice(&2160u16.to_be_bytes());

        let mut stts = vec![0u8; 16];
        stts[4..8].copy_from_slice(&1u32.to_be_bytes());
        stts[8..12].copy_from_slice(&1200u32.to_be_bytes());
        stts[12..16].copy_from_slice(&1000u32.to_be_bytes()); // 60 fps

        // Dummy `stsz` box to confirm streaming parser skips unused tables cleanly
        let stsz_dummy = vec![0u8; 4096];

        let mut stbl_p = Vec::new();
        stbl_p.extend(make_bmff_box(b"stsd", &stsd));
        stbl_p.extend(make_bmff_box(b"stsz", &stsz_dummy));
        stbl_p.extend(make_bmff_box(b"stts", &stts));
        let minf = make_bmff_box(b"minf", &make_bmff_box(b"stbl", &stbl_p));
        let mut mdia_p = Vec::new();
        mdia_p.extend(make_bmff_box(b"mdhd", &mdhd));
        mdia_p.extend(make_bmff_box(b"hdlr", &hdlr));
        mdia_p.extend(minf);
        let mut trak_p = Vec::new();
        trak_p.extend(make_bmff_box(b"tkhd", &tkhd));
        trak_p.extend(make_bmff_box(b"mdia", &mdia_p));
        let mut moov_p = Vec::new();
        moov_p.extend(make_bmff_box(b"mvhd", &mvhd));
        moov_p.extend(make_bmff_box(b"trak", &trak_p));

        // Build an MP4 where `mdat` (40 KiB, well past 16 KiB prefetch!) comes BEFORE `moov`
        let mut mp4_eof = Vec::new();
        mp4_eof.extend(make_bmff_box(b"ftyp", b"isom\0\0\x02\0"));
        mp4_eof.extend(make_bmff_box(b"free", &[0u8; 32]));
        mp4_eof.extend(make_bmff_box(b"mdat", &vec![0u8; 40_000]));
        let moov_offset = mp4_eof.len() as u64;
        let moov_box = make_bmff_box(b"moov", &moov_p);
        mp4_eof.extend(&moov_box);

        let path = dir.path().join("4k_eof_moov.mp4");
        std::fs::write(&path, &mp4_eof).unwrap();
        let file_len = mp4_eof.len() as u64;

        // 1. Standard probe (16 KiB prefetch -> single direct seek to moov at EOF)
        let meta = probe_media_file(&path, "mp4", file_len, false).expect("EOF moov MP4 parsed");
        assert_eq!((meta.width, meta.height), (3840, 2160));
        assert_eq!(meta.codec_or_color, "HEVC");
        assert!((meta.fps.unwrap() - 60.0).abs() < 0.01);
        assert!((meta.duration_secs.unwrap() - 20.0).abs() < 0.01);

        // 2. Streaming selective moov parser directly on the same file
        let mut f = File::open(&path).unwrap();
        let sm = parse_mp4_moov_streaming(
            &mut f,
            moov_offset + 8,
            moov_offset + moov_box.len() as u64,
            file_len,
        )
        .expect("Streaming selective moov parsed");
        assert_eq!((sm.width, sm.height), (3840, 2160));
        assert_eq!(sm.codec_or_color, "HEVC");
        assert!((sm.fps.unwrap() - 60.0).abs() < 0.01);
    }
}
