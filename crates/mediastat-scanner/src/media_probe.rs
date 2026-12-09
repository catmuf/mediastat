//! On-demand, multi-threaded, pure-Rust binary header Media Analyzer (Videos & Images).
//!
//! Zero external database, zero disk-scan overhead, zero `ffprobe` subprocess spawning for
//! standard video and image formats:
//! - **Images** (single 8–64 KiB read): JPEG (+ EXIF orientation), PNG, WebP, GIF, BMP,
//!   TIFF & Camera RAW (DNG/CR2/NEF/ARW/ORF/RW2/PEF/SRW), HEIC/HEIF/AVIF/CR3, PSD/PSB, TGA, ICO.
//! - **Videos** (targeted header reads + O(1) `seek` skipping multi-GB `mdat`):
//!   MP4/MOV/M4V/3GP (ISOBMFF head & tail `moov` + rotation matrix + 10-bit detection),
//!   MKV/WebM (EBML + SeekHead), AVI (RIFF), FLV (AMF0), ASF/WMV, MPEG-TS/MTS/M2TS.
//! - Optional opt-in `ffprobe` fallback ONLY for rare unsupported containers when explicitly enabled.
//! - Parent-folder-grouped parallel work stealing + Win32 `CancelSynchronousIo` instant cancel
//!   + OneDrive/Cloud Offline anti-hydration protection.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use mediastat_core::{
    ColorSpace, MediaCodec, MediaKind, MediaMeta, MediaOrientation, NodeId,
};

use crate::walker::IoCancelRegistry;

const HEADER_BUF_SIZE: usize = 64 * 1024;
const MAX_MOOV_BYTES: usize = 12 * 1024 * 1024;

/// A single video or image file queued for on-demand header probing.
#[derive(Debug, Clone)]
pub struct MediaProbeTask {
    pub node_id: NodeId,
    pub parent_id: NodeId,
    pub path: PathBuf,
    pub ext: String,
    pub file_size: u64,
    pub is_video: bool,
    pub is_cloud_offline: bool,
}

/// Shared lock-free progress and instant-cancellation handle for the Media Analyzer.
#[derive(Debug)]
pub struct MediaProbeProgress {
    pub total: AtomicU64,
    pub done: AtomicU64,
    pub analyzed: AtomicU64,
    pub skipped_cloud: AtomicU64,
    pub failed: AtomicU64,
    pub cancel: Arc<AtomicBool>,
    pub io_cancel: Arc<IoCancelRegistry>,
}

impl Default for MediaProbeProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaProbeProgress {
    pub fn new() -> Self {
        Self {
            total: AtomicU64::new(0),
            done: AtomicU64::new(0),
            analyzed: AtomicU64::new(0),
            skipped_cloud: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            cancel: Arc::new(AtomicBool::new(false)),
            io_cancel: Arc::new(IoCancelRegistry::new()),
        }
    }

    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.io_cancel.cancel_all_io();
    }
}

/// Probe a batch of video & image files in parallel using a parent-folder-grouped work queue.
/// Streams discovered `(NodeId, MediaMeta)` batches via `batch_tx` every ~120 ms or 64 items.
pub fn probe_media_nodes_parallel(
    mut tasks: Vec<MediaProbeTask>,
    threads: usize,
    allow_ffprobe_fallback: bool,
    progress: Arc<MediaProbeProgress>,
    batch_tx: Sender<Vec<(NodeId, MediaMeta)>>,
) {
    if tasks.is_empty() {
        return;
    }

    // Sort by (parent_id, node_id) so files in the same folder are probed sequentially —
    // dramatically improves SMB/NAS directory lease locality and rotational HDD head movement.
    tasks.sort_unstable_by_key(|t| (t.parent_id.0, t.node_id.0));

    let total_tasks = tasks.len();
    progress.total.store(total_tasks as u64, Ordering::Relaxed);

    let worker_count = threads.clamp(1, 64).min(total_tasks);
    let tasks = Arc::new(tasks);
    let cursor = Arc::new(AtomicUsize::new(0));
    const CHUNK_STRIDE: usize = 8;

    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let tasks_ref = Arc::clone(&tasks);
        let cur_ref = Arc::clone(&cursor);
        let prog = Arc::clone(&progress);
        let tx = batch_tx.clone();

        handles.push(std::thread::spawn(move || {
            let _io_guard = prog.io_cancel.register_current_thread();
            let mut scratch = vec![0u8; HEADER_BUF_SIZE];
            let mut local_batch: Vec<(NodeId, MediaMeta)> = Vec::with_capacity(64);
            let mut last_flush = Instant::now();

            loop {
                if prog.cancel.load(Ordering::Relaxed) {
                    break;
                }
                let start = cur_ref.fetch_add(CHUNK_STRIDE, Ordering::Relaxed);
                if start >= tasks_ref.len() {
                    break;
                }
                let end = (start + CHUNK_STRIDE).min(tasks_ref.len());

                let mut done_inc = 0u64;
                let mut analyzed_inc = 0u64;
                let mut cloud_inc = 0u64;
                let mut fail_inc = 0u64;

                for task in &tasks_ref[start..end] {
                    if prog.cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    done_inc += 1;
                    // Never hydrate OneDrive / SharePoint Cloud-Offline placeholders!
                    if task.is_cloud_offline {
                        cloud_inc += 1;
                        continue;
                    }

                    if let Some(meta) = probe_single_file_with_buf(
                        &task.path,
                        task.file_size,
                        &task.ext,
                        task.is_video,
                        allow_ffprobe_fallback,
                        &mut scratch,
                    ) {
                        analyzed_inc += 1;
                        local_batch.push((task.node_id, meta));
                    } else {
                        fail_inc += 1;
                    }
                }

                if done_inc > 0 {
                    prog.done.fetch_add(done_inc, Ordering::Relaxed);
                }
                if analyzed_inc > 0 {
                    prog.analyzed.fetch_add(analyzed_inc, Ordering::Relaxed);
                }
                if cloud_inc > 0 {
                    prog.skipped_cloud.fetch_add(cloud_inc, Ordering::Relaxed);
                }
                if fail_inc > 0 {
                    prog.failed.fetch_add(fail_inc, Ordering::Relaxed);
                }

                if local_batch.len() >= 64
                    || (!local_batch.is_empty()
                        && last_flush.elapsed() >= Duration::from_millis(120))
                {
                    let to_send = std::mem::replace(&mut local_batch, Vec::with_capacity(64));
                    if tx.send(to_send).is_err() {
                        break;
                    }
                    last_flush = Instant::now();
                }
            }

            if !local_batch.is_empty() {
                let _ = tx.send(local_batch);
            }
        }));
    }

    drop(batch_tx);
    for h in handles {
        let _ = h.join();
    }
}

/// Probe a single media file on disk using pure-Rust header parsers (and optional `ffprobe` fallback).
pub fn probe_single_file(
    path: &Path,
    file_size: u64,
    ext_hint: &str,
    is_video_hint: bool,
    allow_ffprobe_fallback: bool,
) -> Option<MediaMeta> {
    let mut buf = vec![0u8; HEADER_BUF_SIZE];
    probe_single_file_with_buf(
        path,
        file_size,
        ext_hint,
        is_video_hint,
        allow_ffprobe_fallback,
        &mut buf,
    )
}

fn probe_single_file_with_buf(
    path: &Path,
    file_size: u64,
    ext_hint: &str,
    is_video_hint: bool,
    allow_ffprobe_fallback: bool,
    buf: &mut [u8],
) -> Option<MediaMeta> {
    let mut file = File::open(path).ok()?;
    let actual_size = if file_size > 0 {
        file_size
    } else {
        file.metadata().map(|m| m.len()).unwrap_or(0)
    };
    let n = read_up_to(&mut file, buf)?;
    if n < 8 {
        return None;
    }
    let head = &buf[..n];

    let ext = ext_hint.trim_start_matches('.').to_ascii_lowercase();

    // 1. Magic-byte dispatch first (works even for misnamed files!)
    // PNG
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        if let Some(m) = parse_png(head) {
            return Some(m);
        }
    }
    // JPEG
    if head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 {
        if let Some(m) = parse_jpeg(head, &mut file) {
            return Some(m);
        }
    }
    // GIF
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        if let Some(m) = parse_gif(head) {
            return Some(m);
        }
    }
    // BMP
    if head.starts_with(b"BM") && head.len() >= 30 {
        if let Some(m) = parse_bmp(head) {
            return Some(m);
        }
    }
    // RIFF -> WebP or AVI
    if head.len() >= 12 && &head[0..4] == b"RIFF" {
        if &head[8..12] == b"WEBP" {
            if let Some(m) = parse_webp(head) {
                return Some(m);
            }
        } else if &head[8..12] == b"AVI " {
            if let Some(m) = parse_avi(head, actual_size) {
                return Some(m);
            }
        }
    }
    // TIFF / Camera RAW (DNG, CR2, NEF, ARW, ORF, RW2, PEF, SRW)
    if (head.starts_with(b"II*\0") || head.starts_with(b"MM\0*"))
        || (head.starts_with(b"IIRO") || head.starts_with(b"IIU\0"))
    {
        if let Some(m) = parse_tiff_or_raw(head, &mut file, &ext) {
            return Some(m);
        }
    }
    // PSD / PSB
    if head.starts_with(b"8BPS") && head.len() >= 26 {
        if let Some(m) = parse_psd(head) {
            return Some(m);
        }
    }
    // EBML -> MKV / WebM
    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        if let Some(m) = parse_mkv(head, &mut file, actual_size) {
            return Some(m);
        }
    }
    // FLV
    if head.starts_with(b"FLV\x01") {
        if let Some(m) = parse_flv(head, actual_size) {
            return Some(m);
        }
    }
    // ASF / WMV
    const ASF_HEADER_GUID: [u8; 16] = [
        0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE,
        0x6C,
    ];
    if head.len() >= 30 && head[0..16] == ASF_HEADER_GUID {
        if let Some(m) = parse_asf_wmv(head, actual_size) {
            return Some(m);
        }
    }
    // ISOBMFF (MP4 / MOV / M4V / 3GP / HEIC / AVIF / CR3)
    if is_isobmff_header(head) {
        let is_img_brand = is_isobmff_image_brand(head)
            || matches!(ext.as_str(), "heic" | "heif" | "avif" | "hif" | "cr3");
        if is_img_brand && !is_video_hint {
            if let Some(m) = parse_heic_avif(head, &mut file, &ext) {
                return Some(m);
            }
        }
        if let Some(m) = parse_mp4_mov(head, &mut file, actual_size) {
            return Some(m);
        }
        // Fallback: try image parser if video track wasn't found (e.g., HEIC/AVIF)
        if let Some(m) = parse_heic_avif(head, &mut file, &ext) {
            return Some(m);
        }
    }

    // 2. Extension-assisted pure-Rust parsers (MPEG-TS, TGA, ICO, SVG)
    match ext.as_str() {
        "ts" | "mts" | "m2ts" => {
            if let Some(m) = parse_mpeg_ts(head, &mut file, actual_size) {
                return Some(m);
            }
        }
        "tga" => {
            if let Some(m) = parse_tga(head) {
                return Some(m);
            }
        }
        "ico" | "cur" => {
            if let Some(m) = parse_ico(head) {
                return Some(m);
            }
        }
        "svg" => {
            if let Some(m) = parse_svg(head) {
                return Some(m);
            }
        }
        _ => {}
    }

    // 3. Optional opt-in ffprobe fallback ONLY for unsupported exotic video containers
    if allow_ffprobe_fallback && is_video_hint {
        if let Some(m) = probe_with_ffprobe(path, actual_size) {
            return Some(m);
        }
    }

    None
}

#[inline]
fn read_up_to(file: &mut File, buf: &mut [u8]) -> Option<usize> {
    let mut total = 0;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(k) => total += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                return if total > 0 { Some(total) } else { None };
            }
        }
    }
    Some(total)
}

#[inline]
fn u16_be(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(off)?, *b.get(off + 1)?]))
}

#[inline]
fn u16_le(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(off)?, *b.get(off + 1)?]))
}

#[inline]
fn u32_be(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_be_bytes([
        *b.get(off)?,
        *b.get(off + 1)?,
        *b.get(off + 2)?,
        *b.get(off + 3)?,
    ]))
}

#[inline]
fn u32_le(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes([
        *b.get(off)?,
        *b.get(off + 1)?,
        *b.get(off + 2)?,
        *b.get(off + 3)?,
    ]))
}

#[inline]
fn u64_be(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

#[inline]
fn u64_le(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

#[inline]
fn orientation_from_dims(w: u32, h: u32) -> MediaOrientation {
    if w == 0 || h == 0 {
        MediaOrientation::Unknown
    } else if w > h {
        MediaOrientation::Landscape
    } else if h > w {
        MediaOrientation::Portrait
    } else {
        MediaOrientation::Square
    }
}

#[inline]
fn compute_bitrate_kbps(file_size: u64, duration_ms: u32) -> u32 {
    if file_size == 0 || duration_ms == 0 {
        return 0;
    }
    // bits / duration_secs / 1000 = (file_size * 8) / duration_ms
    let kbps = file_size.saturating_mul(8) / (duration_ms as u64);
    kbps.min(u32::MAX as u64) as u32
}

// =============================================================================
// IMAGE HEADER PARSERS (Pure Rust, Zero Full Decode)
// =============================================================================

fn parse_png(head: &[u8]) -> Option<MediaMeta> {
    if head.len() < 26 || &head[12..16] != b"IHDR" {
        return None;
    }
    let width = u32_be(head, 16)?;
    let height = u32_be(head, 20)?;
    if width == 0 || height == 0 {
        return None;
    }
    let bit_depth = head[24];
    let color_space = match head[25] {
        0 => ColorSpace::Gray,
        2 => ColorSpace::Rgb,
        3 => ColorSpace::Indexed,
        4 => ColorSpace::GrayAlpha,
        6 => ColorSpace::Rgba,
        _ => ColorSpace::Unknown,
    };
    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_ms: 0,
        fps_x100: 0,
        bitrate_kbps: 0,
        codec: MediaCodec::Png,
        bits_per_channel: bit_depth,
        color_space,
        orientation: orientation_from_dims(width, height),
    })
}

fn parse_gif(head: &[u8]) -> Option<MediaMeta> {
    let width = u16_le(head, 6)? as u32;
    let height = u16_le(head, 8)? as u32;
    if width == 0 || height == 0 {
        return None;
    }
    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_ms: 0,
        fps_x100: 0,
        bitrate_kbps: 0,
        codec: MediaCodec::Gif,
        bits_per_channel: 8,
        color_space: ColorSpace::Indexed,
        orientation: orientation_from_dims(width, height),
    })
}

fn parse_bmp(head: &[u8]) -> Option<MediaMeta> {
    let dib_size = u32_le(head, 14)?;
    let (width, height, bpp) = if dib_size == 12 && head.len() >= 26 {
        // BITMAPCOREHEADER
        (
            u16_le(head, 18)? as u32,
            u16_le(head, 20)? as u32,
            u16_le(head, 24)?,
        )
    } else if dib_size >= 40 && head.len() >= 30 {
        let w = (u32_le(head, 18)? as i32).unsigned_abs();
        let h = (u32_le(head, 22)? as i32).unsigned_abs();
        (w, h, u16_le(head, 28)?)
    } else {
        return None;
    };
    if width == 0 || height == 0 {
        return None;
    }
    let (color_space, bits) = match bpp {
        1 | 4 | 8 => (ColorSpace::Indexed, bpp as u8),
        16 => (ColorSpace::Rgb, 5),
        24 => (ColorSpace::Rgb, 8),
        32 => (ColorSpace::Rgba, 8),
        _ => (ColorSpace::Rgb, 8),
    };
    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_ms: 0,
        fps_x100: 0,
        bitrate_kbps: 0,
        codec: MediaCodec::Bmp,
        bits_per_channel: bits,
        color_space,
        orientation: orientation_from_dims(width, height),
    })
}

fn parse_webp(head: &[u8]) -> Option<MediaMeta> {
    if head.len() < 30 {
        return None;
    }
    let chunk = &head[12..16];
    let (width, height, has_alpha) = match chunk {
        b"VP8 " => {
            if head.len() < 30 || head[23] != 0x9D || head[24] != 0x01 || head[25] != 0x2A {
                return None;
            }
            let w = (u16_le(head, 26)? & 0x3FFF) as u32;
            let h = (u16_le(head, 28)? & 0x3FFF) as u32;
            (w, h, false)
        }
        b"VP8L" => {
            if head.len() < 25 || head[20] != 0x2F {
                return None;
            }
            let bits = u32_le(head, 21)?;
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            let alpha = ((bits >> 28) & 1) != 0;
            (w, h, alpha)
        }
        b"VP8X" => {
            if head.len() < 30 {
                return None;
            }
            let flags = head[20];
            let alpha = (flags & 0x10) != 0;
            let w = 1 + (head[24] as u32 | ((head[25] as u32) << 8) | ((head[26] as u32) << 16));
            let h = 1 + (head[27] as u32 | ((head[28] as u32) << 8) | ((head[29] as u32) << 16));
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
        duration_ms: 0,
        fps_x100: 0,
        bitrate_kbps: 0,
        codec: MediaCodec::WebP,
        bits_per_channel: 8,
        color_space: if has_alpha {
            ColorSpace::Rgba
        } else {
            ColorSpace::Rgb
        },
        orientation: orientation_from_dims(width, height),
    })
}

fn parse_jpeg(head: &[u8], file: &mut File) -> Option<MediaMeta> {
    let mut exif_orientation: u16 = 1;
    if let Some((w, h, bits, comps)) = scan_jpeg_markers(head, &mut exif_orientation) {
        return Some(build_jpeg_meta(w, h, bits, comps, exif_orientation));
    }

    // Rare case: huge APP1/APP2 ICC/XMP segment pushed SOF past 64 KiB; walk markers via seek
    if file.seek(SeekFrom::Start(2)).is_err() {
        return None;
    }
    let mut hdr = [0u8; 4];
    let mut scanned = 2u64;
    while scanned < 4 * 1024 * 1024 {
        let mut b = [0u8; 1];
        if file.read_exact(&mut b).is_err() {
            break;
        }
        scanned += 1;
        if b[0] != 0xFF {
            continue;
        }
        let mut marker = 0xFFu8;
        while marker == 0xFF {
            if file.read_exact(&mut b).is_err() {
                return None;
            }
            scanned += 1;
            marker = b[0];
        }
        if marker == 0xD9 || marker == 0xDA {
            break; // EOI or SOS
        }
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if file.read_exact(&mut hdr[..2]).is_err() {
            break;
        }
        let seg_len = u16::from_be_bytes([hdr[0], hdr[1]]) as usize;
        if seg_len < 2 {
            break;
        }
        let payload_len = seg_len - 2;
        if is_jpeg_sof_marker(marker) && payload_len >= 6 {
            let mut sof = [0u8; 6];
            if file.read_exact(&mut sof).is_ok() {
                let bits = sof[0];
                let h = u16::from_be_bytes([sof[1], sof[2]]) as u32;
                let w = u16::from_be_bytes([sof[3], sof[4]]) as u32;
                let comps = sof[5];
                return Some(build_jpeg_meta(w, h, bits, comps, exif_orientation));
            }
            break;
        }
        if file.seek(SeekFrom::Current(payload_len as i64)).is_err() {
            break;
        }
        scanned += seg_len as u64;
    }
    None
}

#[inline]
fn is_jpeg_sof_marker(m: u8) -> bool {
    matches!(
        m,
        0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
    )
}

fn scan_jpeg_markers(data: &[u8], exif_orientation: &mut u16) -> Option<(u32, u32, u8, u8)> {
    let mut i = 2usize;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        let seg_len = u16_be(data, i)? as usize;
        if seg_len < 2 || i + seg_len > data.len() {
            break;
        }
        let payload = &data[i + 2..i + seg_len];
        if marker == 0xE1 && payload.len() >= 14 && payload.starts_with(b"Exif\0\0") {
            if let Some(orient) = parse_exif_orientation(&payload[6..]) {
                *exif_orientation = orient;
            }
        } else if is_jpeg_sof_marker(marker) && payload.len() >= 6 {
            let bits = payload[0];
            let h = u16_be(payload, 1)? as u32;
            let w = u16_be(payload, 3)? as u32;
            let comps = payload[5];
            if w > 0 && h > 0 {
                return Some((w, h, bits, comps));
            }
        }
        i += seg_len;
    }
    None
}

fn build_jpeg_meta(w: u32, h: u32, bits: u8, comps: u8, exif_orientation: u16) -> MediaMeta {
    // EXIF orientations 5..=8 indicate 90° or 270° rotation
    let (width, height) = if (5..=8).contains(&exif_orientation) {
        (h, w)
    } else {
        (w, h)
    };
    let color_space = match comps {
        1 => ColorSpace::Gray,
        3 => ColorSpace::Rgb,
        4 => ColorSpace::Cmyk,
        _ => ColorSpace::Unknown,
    };
    MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_ms: 0,
        fps_x100: 0,
        bitrate_kbps: 0,
        codec: MediaCodec::Jpeg,
        bits_per_channel: bits,
        color_space,
        orientation: orientation_from_dims(width, height),
    }
}

fn parse_exif_orientation(tiff: &[u8]) -> Option<u16> {
    if tiff.len() < 8 {
        return None;
    }
    let le = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let r16 = |off: usize| if le { u16_le(tiff, off) } else { u16_be(tiff, off) };
    let r32 = |off: usize| if le { u32_le(tiff, off) } else { u32_be(tiff, off) };
    let ifd0 = r32(4)? as usize;
    let count = r16(ifd0)? as usize;
    for idx in 0..count.min(64) {
        let off = ifd0 + 2 + idx * 12;
        if off + 12 > tiff.len() {
            break;
        }
        let tag = r16(off)?;
        if tag == 0x0112 {
            return r16(off + 8);
        }
    }
    None
}

fn parse_tiff_or_raw(head: &[u8], file: &mut File, ext: &str) -> Option<MediaMeta> {
    let le = match &head[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let r16 = |buf: &[u8], off: usize| if le { u16_le(buf, off) } else { u16_be(buf, off) };
    let r32 = |buf: &[u8], off: usize| if le { u32_le(buf, off) } else { u32_be(buf, off) };

    let ifd0_off = r32(head, 4)? as u64;
    let mut best_w = 0u32;
    let mut best_h = 0u32;
    let mut best_bits = 0u8;
    let mut best_photometric: Option<u16> = None;
    let mut best_samples: u16 = 0;
    let mut orientation: u16 = 1;

    let mut ifds_to_visit = vec![ifd0_off];
    let mut visited = 0usize;
    let mut tmp_ifd = vec![0u8; 4096];

    while let Some(ifd_off) = ifds_to_visit.pop() {
        if visited >= 8 || ifd_off == 0 {
            continue;
        }
        visited += 1;

        let slice: &[u8] = if (ifd_off as usize) + 14 <= head.len() {
            &head[ifd_off as usize..]
        } else {
            if file.seek(SeekFrom::Start(ifd_off)).is_err() {
                continue;
            }
            let n = match read_up_to(file, &mut tmp_ifd) {
                Some(k) if k >= 14 => k,
                _ => continue,
            };
            &tmp_ifd[..n]
        };

        let Some(entry_count) = r16(slice, 0) else {
            continue;
        };
        let count = (entry_count as usize).min(128);
        let mut w = 0u32;
        let mut h = 0u32;
        let mut bits = 0u8;
        let mut photometric: Option<u16> = None;
        let mut samples = 0u16;

        for i in 0..count {
            let off = 2 + i * 12;
            if off + 12 > slice.len() {
                break;
            }
            let tag = r16(slice, off).unwrap_or(0);
            let typ = r16(slice, off + 2).unwrap_or(0);
            let cnt = r32(slice, off + 4).unwrap_or(0);
            let val = if typ == 3 && cnt == 1 {
                r16(slice, off + 8).unwrap_or(0) as u32
            } else {
                r32(slice, off + 8).unwrap_or(0)
            };
            match tag {
                256 => w = val,                        // ImageWidth
                257 => h = val,                        // ImageLength
                258 => {
                    // BitsPerSample (if cnt <= 2, packed in val; else offset to u16 array)
                    if typ == 3 && cnt <= 2 {
                        bits = r16(slice, off + 8).unwrap_or(0) as u8;
                    } else if typ == 3 && (val as usize) + 2 <= head.len() {
                        bits = r16(head, val as usize).unwrap_or(0) as u8;
                    }
                }
                262 => photometric = Some(val as u16), // PhotometricInterpretation
                274 => {
                    if orientation == 1 && (1..=8).contains(&val) {
                        orientation = val as u16;
                    }
                }
                277 => samples = val as u16,           // SamplesPerPixel
                330 => {
                    // SubIFDs (DNG / NEF / ARW store full-res raw dimensions here!)
                    if cnt == 1 {
                        ifds_to_visit.push(val as u64);
                    } else if cnt <= 4 && (val as usize) + (cnt as usize) * 4 <= head.len() {
                        for k in 0..cnt as usize {
                            if let Some(sub_off) = r32(head, val as usize + k * 4) {
                                ifds_to_visit.push(sub_off as u64);
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if (w as u64) * (h as u64) > (best_w as u64) * (best_h as u64) {
            best_w = w;
            best_h = h;
            best_bits = bits;
            best_photometric = photometric;
            best_samples = samples;
        }

        // Next IFD pointer
        let next_ptr_off = 2 + count * 12;
        if let Some(next_ifd) = r32(slice, next_ptr_off) {
            if next_ifd > 0 {
                ifds_to_visit.push(next_ifd as u64);
            }
        }
    }

    if best_w == 0 || best_h == 0 {
        return None;
    }

    let (width, height) = if (5..=8).contains(&orientation) {
        (best_h, best_w)
    } else {
        (best_w, best_h)
    };
    let is_raw = matches!(
        ext,
        "dng" | "cr2" | "nef" | "arw" | "orf" | "rw2" | "pef" | "srw" | "raf" | "raw"
    );
    let color_space = match (best_photometric, best_samples) {
        (Some(0 | 1), 2) => ColorSpace::GrayAlpha,
        (Some(0 | 1), _) => ColorSpace::Gray,
        (Some(2), s) if s >= 4 => ColorSpace::Rgba,
        (Some(2), _) => ColorSpace::Rgb,
        (Some(3), _) => ColorSpace::Indexed,
        (Some(5), _) => ColorSpace::Cmyk,
        (Some(6), _) => ColorSpace::Yuv,
        (Some(8), _) => ColorSpace::Lab,
        _ => ColorSpace::Rgb,
    };

    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_ms: 0,
        fps_x100: 0,
        bitrate_kbps: 0,
        codec: if is_raw {
            MediaCodec::Raw
        } else {
            MediaCodec::Tiff
        },
        bits_per_channel: best_bits,
        color_space,
        orientation: orientation_from_dims(width, height),
    })
}

fn parse_psd(head: &[u8]) -> Option<MediaMeta> {
    if head.len() < 26 {
        return None;
    }
    let channels = u16_be(head, 12)?;
    let height = u32_be(head, 14)?;
    let width = u32_be(head, 18)?;
    let depth = u16_be(head, 22)? as u8;
    let mode = u16_be(head, 24)?;
    if width == 0 || height == 0 {
        return None;
    }
    let color_space = match mode {
        0 | 1 | 8 => ColorSpace::Gray,
        2 => ColorSpace::Indexed,
        3 => {
            if channels >= 4 {
                ColorSpace::Rgba
            } else {
                ColorSpace::Rgb
            }
        }
        4 => ColorSpace::Cmyk,
        9 => ColorSpace::Lab,
        _ => ColorSpace::Unknown,
    };
    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_ms: 0,
        fps_x100: 0,
        bitrate_kbps: 0,
        codec: MediaCodec::Psd,
        bits_per_channel: depth,
        color_space,
        orientation: orientation_from_dims(width, height),
    })
}

fn parse_tga(head: &[u8]) -> Option<MediaMeta> {
    if head.len() < 18 {
        return None;
    }
    let img_type = head[2];
    if !matches!(img_type, 1 | 2 | 3 | 9 | 10 | 11) {
        return None;
    }
    let width = u16_le(head, 12)? as u32;
    let height = u16_le(head, 14)? as u32;
    let bpp = head[16];
    if width == 0 || height == 0 || !matches!(bpp, 8 | 15 | 16 | 24 | 32) {
        return None;
    }
    let color_space = match (img_type, bpp) {
        (3 | 11, _) => ColorSpace::Gray,
        (1 | 9, _) => ColorSpace::Indexed,
        (_, 32) => ColorSpace::Rgba,
        _ => ColorSpace::Rgb,
    };
    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_ms: 0,
        fps_x100: 0,
        bitrate_kbps: 0,
        codec: MediaCodec::Tga,
        bits_per_channel: 8,
        color_space,
        orientation: orientation_from_dims(width, height),
    })
}

fn parse_ico(head: &[u8]) -> Option<MediaMeta> {
    if head.len() < 22 || u16_le(head, 0)? != 0 {
        return None;
    }
    let typ = u16_le(head, 2)?;
    if typ != 1 && typ != 2 {
        return None;
    }
    let count = (u16_le(head, 4)? as usize).min(64);
    let mut best_w = 0u32;
    let mut best_h = 0u32;
    for i in 0..count {
        let off = 6 + i * 16;
        if off + 16 > head.len() {
            break;
        }
        let w = if head[off] == 0 { 256 } else { head[off] as u32 };
        let h = if head[off + 1] == 0 {
            256
        } else {
            head[off + 1] as u32
        };
        if w * h > best_w * best_h {
            best_w = w;
            best_h = h;
        }
    }
    if best_w == 0 || best_h == 0 {
        return None;
    }
    Some(MediaMeta {
        kind: MediaKind::Image,
        width: best_w,
        height: best_h,
        duration_ms: 0,
        fps_x100: 0,
        bitrate_kbps: 0,
        codec: MediaCodec::Ico,
        bits_per_channel: 8,
        color_space: ColorSpace::Rgba,
        orientation: orientation_from_dims(best_w, best_h),
    })
}

fn parse_svg(head: &[u8]) -> Option<MediaMeta> {
    let text = std::str::from_utf8(&head[..head.len().min(4096)]).ok()?;
    let svg_pos = text.find("<svg")?;
    let tag_end = text[svg_pos..].find('>')? + svg_pos;
    let tag = &text[svg_pos..tag_end];

    let extract_num = |attr: &str| -> Option<u32> {
        let needle = format!("{attr}=\"");
        let p = tag.find(&needle)? + needle.len();
        let rest = &tag[p..];
        let end = rest.find('"')?;
        let val = rest[..end].trim().trim_end_matches("px");
        val.parse::<f64>().ok().map(|v| v.round().max(0.0) as u32)
    };

    let (w, h) = match (extract_num("width"), extract_num("height")) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
        _ => {
            // Try viewBox="minx miny width height"
            let vb_pos = tag.find("viewBox=\"")? + 9;
            let vb_end = tag[vb_pos..].find('"')? + vb_pos;
            let parts: Vec<f64> = tag[vb_pos..vb_end]
                .split(|c: char| c.is_whitespace() || c == ',')
                .filter(|s| !s.is_empty())
                .filter_map(|s| s.parse::<f64>().ok())
                .collect();
            if parts.len() == 4 && parts[2] > 0.0 && parts[3] > 0.0 {
                (parts[2].round() as u32, parts[3].round() as u32)
            } else {
                return None;
            }
        }
    };

    Some(MediaMeta {
        kind: MediaKind::Image,
        width: w,
        height: h,
        duration_ms: 0,
        fps_x100: 0,
        bitrate_kbps: 0,
        codec: MediaCodec::Svg,
        bits_per_channel: 0,
        color_space: ColorSpace::Rgb,
        orientation: orientation_from_dims(w, h),
    })
}

// =============================================================================
// ISOBMFF HELPERS: HEIC / AVIF / CR3 + MP4 / MOV / M4V / 3GP
// =============================================================================

fn is_isobmff_header(head: &[u8]) -> bool {
    if head.len() < 12 {
        return false;
    }
    let tag = &head[4..8];
    matches!(tag, b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip")
}

fn is_isobmff_image_brand(head: &[u8]) -> bool {
    if head.len() < 12 || &head[4..8] != b"ftyp" {
        return false;
    }
    let major = &head[8..12];
    matches!(
        major,
        b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"avif" | b"avis" | b"crx "
    )
}

fn parse_heic_avif(head: &[u8], _file: &mut File, ext: &str) -> Option<MediaMeta> {
    let mut best_w = 0u32;
    let mut best_h = 0u32;
    let mut bits = 8u8;
    let mut rot_90 = false;

    // Scan for `ispe`, `pixi`, `irot` boxes inside the header buffer
    fn scan_boxes(
        data: &[u8],
        best_w: &mut u32,
        best_h: &mut u32,
        bits: &mut u8,
        rot_90: &mut bool,
        depth: usize,
    ) {
        if depth > 6 {
            return;
        }
        let mut off = 0usize;
        while off + 8 <= data.len() {
            let size32 = u32_be(data, off).unwrap_or(0) as usize;
            let (box_size, hdr_len) = if size32 == 1 {
                let sz64 = u64_be(data, off + 8).unwrap_or(0) as usize;
                (sz64, 16)
            } else if size32 == 0 {
                (data.len() - off, 8)
            } else {
                (size32, 8)
            };
            if box_size < hdr_len || off + hdr_len > data.len() {
                break;
            }
            let end = (off + box_size).min(data.len());
            let typ = &data[off + 4..off + 8];
            let body = &data[off + hdr_len..end];

            match typ {
                b"meta" if body.len() > 4 => {
                    // FullBox (4-byte version+flags) followed by child boxes
                    scan_boxes(&body[4..], best_w, best_h, bits, rot_90, depth + 1);
                }
                b"iprp" | b"ipco" => {
                    scan_boxes(body, best_w, best_h, bits, rot_90, depth + 1);
                }
                b"ispe" if body.len() >= 12 => {
                    let w = u32_be(body, 4).unwrap_or(0);
                    let h = u32_be(body, 8).unwrap_or(0);
                    if (w as u64) * (h as u64) > (*best_w as u64) * (*best_h as u64) {
                        *best_w = w;
                        *best_h = h;
                    }
                }
                b"pixi" if body.len() >= 6 => {
                    let num_ch = body[4] as usize;
                    if num_ch > 0 && body.len() >= 5 + num_ch {
                        *bits = body[5];
                    }
                }
                b"irot" if !body.is_empty() => {
                    let angle = body[0] & 0x03;
                    if angle == 1 || angle == 3 {
                        *rot_90 = true;
                    }
                }
                _ => {}
            }

            if end <= off {
                break;
            }
            off = end;
        }
    }

    scan_boxes(head, &mut best_w, &mut best_h, &mut bits, &mut rot_90, 0);
    if best_w == 0 || best_h == 0 {
        return None;
    }
    let (width, height) = if rot_90 {
        (best_h, best_w)
    } else {
        (best_w, best_h)
    };
    let codec = if ext == "avif" || (head.len() >= 12 && &head[8..12] == b"avif") {
        MediaCodec::Avif
    } else if ext == "cr3" {
        MediaCodec::Raw
    } else {
        MediaCodec::Heic
    };
    Some(MediaMeta {
        kind: MediaKind::Image,
        width,
        height,
        duration_ms: 0,
        fps_x100: 0,
        bitrate_kbps: 0,
        codec,
        bits_per_channel: bits,
        color_space: ColorSpace::Yuv,
        orientation: orientation_from_dims(width, height),
    })
}

fn parse_mp4_mov(head: &[u8], file: &mut File, file_size: u64) -> Option<MediaMeta> {
    // Walk top-level ISOBMFF boxes to locate `moov` (head OR tail after skipping huge `mdat`)
    let mut pos = 0u64;
    let mut box_hdr = [0u8; 16];
    let mut moov_bytes: Option<Vec<u8>> = None;

    for _ in 0..64 {
        if file_size > 0 && pos >= file_size {
            break;
        }
        let (size32, typ, ext_size) = if (pos as usize) + 16 <= head.len() {
            let p = pos as usize;
            (
                u32_be(head, p)?,
                [head[p + 4], head[p + 5], head[p + 6], head[p + 7]],
                u64_be(head, p + 8).unwrap_or(0),
            )
        } else if (pos as usize) + 8 <= head.len() {
            let p = pos as usize;
            (
                u32_be(head, p)?,
                [head[p + 4], head[p + 5], head[p + 6], head[p + 7]],
                0,
            )
        } else {
            if file.seek(SeekFrom::Start(pos)).is_err() {
                break;
            }
            let n = read_up_to(file, &mut box_hdr)?;
            if n < 8 {
                break;
            }
            let sz32 = u32_be(&box_hdr, 0)?;
            let tp = [box_hdr[4], box_hdr[5], box_hdr[6], box_hdr[7]];
            let ext = if n >= 16 {
                u64_be(&box_hdr, 8).unwrap_or(0)
            } else {
                0
            };
            (sz32, tp, ext)
        };

        let (box_size, hdr_len) = if size32 == 1 {
            (ext_size, 16u64)
        } else if size32 == 0 {
            if file_size > pos {
                (file_size - pos, 8u64)
            } else {
                break;
            }
        } else {
            (size32 as u64, 8u64)
        };

        if box_size < hdr_len {
            break;
        }

        if &typ == b"moov" {
            let payload_len = (box_size - hdr_len).min(MAX_MOOV_BYTES as u64) as usize;
            let data_start = pos + hdr_len;
            if (data_start as usize) + payload_len <= head.len() {
                return parse_moov_payload(
                    &head[data_start as usize..data_start as usize + payload_len],
                    file_size,
                );
            }
            if file.seek(SeekFrom::Start(data_start)).is_ok() {
                let mut buf = vec![0u8; payload_len];
                if let Some(got) = read_up_to(file, &mut buf) {
                    buf.truncate(got);
                    moov_bytes = Some(buf);
                }
            }
            break;
        }

        pos = pos.checked_add(box_size)?;
    }

    moov_bytes.and_then(|b| parse_moov_payload(&b, file_size))
}

fn parse_moov_payload(moov: &[u8], file_size: u64) -> Option<MediaMeta> {
    let mut mvhd_duration_ms = 0u32;
    let mut best_video: Option<MediaMeta> = None;

    let mut off = 0usize;
    while off + 8 <= moov.len() {
        let (box_size, hdr_len) = read_box_bounds(moov, off)?;
        let typ = &moov[off + 4..off + 8];
        let body = &moov[off + hdr_len..off + box_size];

        match typ {
            b"mvhd" => {
                if let Some(dur_ms) = parse_mvhd_duration_ms(body) {
                    mvhd_duration_ms = dur_ms;
                }
            }
            b"trak" => {
                if let Some(vid) = parse_video_trak(body, mvhd_duration_ms, file_size) {
                    let better = best_video
                        .map(|prev| vid.pixels() > prev.pixels())
                        .unwrap_or(true);
                    if better {
                        best_video = Some(vid);
                    }
                }
            }
            _ => {}
        }
        off += box_size;
    }

    if let Some(mut vid) = best_video {
        if vid.duration_ms == 0 && mvhd_duration_ms > 0 {
            vid.duration_ms = mvhd_duration_ms;
        }
        if vid.bitrate_kbps == 0 && vid.duration_ms > 0 {
            vid.bitrate_kbps = compute_bitrate_kbps(file_size, vid.duration_ms);
        }
        return Some(vid);
    }
    None
}

#[inline]
fn read_box_bounds(data: &[u8], off: usize) -> Option<(usize, usize)> {
    let size32 = u32_be(data, off)? as usize;
    let (box_size, hdr_len) = if size32 == 1 {
        let sz64 = u64_be(data, off + 8)? as usize;
        (sz64, 16)
    } else if size32 == 0 {
        (data.len() - off, 8)
    } else {
        (size32, 8)
    };
    if box_size < hdr_len || off + box_size > data.len() {
        return None;
    }
    Some((box_size, hdr_len))
}

fn parse_mvhd_duration_ms(body: &[u8]) -> Option<u32> {
    if body.len() < 20 {
        return None;
    }
    let version = body[0];
    let (timescale, duration) = if version == 1 && body.len() >= 32 {
        (u32_be(body, 20)? as u64, u64_be(body, 24)?)
    } else if version == 0 && body.len() >= 20 {
        (u32_be(body, 12)? as u64, u32_be(body, 16)? as u64)
    } else {
        return None;
    };
    if timescale == 0 || duration == 0 || duration == u64::MAX {
        return None;
    }
    let ms = duration.saturating_mul(1000) / timescale;
    Some(ms.min(u32::MAX as u64) as u32)
}

fn parse_video_trak(trak: &[u8], fallback_dur_ms: u32, file_size: u64) -> Option<MediaMeta> {
    let mut tkhd_w = 0u32;
    let mut tkhd_h = 0u32;
    let mut rotated_90 = false;
    let mut is_video = false;
    let mut mdhd_timescale = 0u64;
    let mut mdhd_duration = 0u64;
    let mut stsd_w = 0u32;
    let mut stsd_h = 0u32;
    let mut codec = MediaCodec::Unknown;
    let mut bits = 8u8;
    let mut stts_samples = 0u64;
    let mut stts_total_delta = 0u64;

    let mut off = 0usize;
    while off + 8 <= trak.len() {
        let Some((box_size, hdr_len)) = read_box_bounds(trak, off) else {
            break;
        };
        let typ = &trak[off + 4..off + 8];
        let body = &trak[off + hdr_len..off + box_size];

        if typ == b"tkhd" {
            if let Some((w, h, rot)) = parse_tkhd(body) {
                tkhd_w = w;
                tkhd_h = h;
                rotated_90 = rot;
            }
        } else if typ == b"mdia" {
            let mut moff = 0usize;
            while moff + 8 <= body.len() {
                let Some((msz, mhdr)) = read_box_bounds(body, moff) else {
                    break;
                };
                let mtyp = &body[moff + 4..moff + 8];
                let mbody = &body[moff + mhdr..moff + msz];
                match mtyp {
                    b"hdlr" if mbody.len() >= 12 => {
                        if &mbody[8..12] == b"vide" {
                            is_video = true;
                        }
                    }
                    b"mdhd" => {
                        if let Some((ts, dur)) = parse_mdhd(mbody) {
                            mdhd_timescale = ts;
                            mdhd_duration = dur;
                        }
                    }
                    b"minf" => {
                        parse_minf(
                            mbody,
                            &mut stsd_w,
                            &mut stsd_h,
                            &mut codec,
                            &mut bits,
                            &mut stts_samples,
                            &mut stts_total_delta,
                        );
                    }
                    _ => {}
                }
                moff += msz;
            }
        }
        off += box_size;
    }

    if !is_video {
        return None;
    }

    let raw_w = if stsd_w > 0 { stsd_w } else { tkhd_w };
    let raw_h = if stsd_h > 0 { stsd_h } else { tkhd_h };
    if raw_w == 0 || raw_h == 0 {
        return None;
    }
    let (width, height) = if rotated_90 {
        (raw_h, raw_w)
    } else {
        (raw_w, raw_h)
    };

    let track_dur_ms = if mdhd_timescale > 0 && mdhd_duration > 0 && mdhd_duration != u64::MAX {
        (mdhd_duration.saturating_mul(1000) / mdhd_timescale).min(u32::MAX as u64) as u32
    } else {
        fallback_dur_ms
    };

    let fps_x100 = if mdhd_timescale > 0 && stts_samples > 0 && stts_total_delta > 0 {
        let num = (stts_samples as u128)
            .saturating_mul(mdhd_timescale as u128)
            .saturating_mul(100);
        let fps = num / (stts_total_delta as u128);
        if (100..=100_000).contains(&fps) {
            fps as u32
        } else {
            0
        }
    } else {
        0
    };

    let bitrate_kbps = compute_bitrate_kbps(file_size, track_dur_ms);

    Some(MediaMeta {
        kind: MediaKind::Video,
        width,
        height,
        duration_ms: track_dur_ms,
        fps_x100,
        bitrate_kbps,
        codec: if codec == MediaCodec::Unknown {
            MediaCodec::VideoOther
        } else {
            codec
        },
        bits_per_channel: bits,
        color_space: ColorSpace::Yuv,
        orientation: orientation_from_dims(width, height),
    })
}

fn parse_tkhd(body: &[u8]) -> Option<(u32, u32, bool)> {
    if body.len() < 84 {
        return None;
    }
    let version = body[0];
    let (matrix_off, dims_off) = if version == 1 && body.len() >= 96 {
        (52usize, 88usize)
    } else if version == 0 && body.len() >= 84 {
        (40usize, 76usize)
    } else {
        return None;
    };
    // 3x3 fixed-point transformation matrix [a, b, u, c, d, v, ...] (16.16 fixed point)
    let a = u32_be(body, matrix_off)? as i32;
    let b = u32_be(body, matrix_off + 4)? as i32;
    let rotated_90 = a == 0 && b != 0;

    let w = u32_be(body, dims_off)? >> 16;
    let h = u32_be(body, dims_off + 4)? >> 16;
    Some((w, h, rotated_90))
}

fn parse_mdhd(body: &[u8]) -> Option<(u64, u64)> {
    if body.len() < 20 {
        return None;
    }
    let version = body[0];
    if version == 1 && body.len() >= 32 {
        Some((u32_be(body, 20)? as u64, u64_be(body, 24)?))
    } else if version == 0 && body.len() >= 20 {
        Some((u32_be(body, 12)? as u64, u32_be(body, 16)? as u64))
    } else {
        None
    }
}

fn parse_minf(
    minf: &[u8],
    stsd_w: &mut u32,
    stsd_h: &mut u32,
    codec: &mut MediaCodec,
    bits: &mut u8,
    stts_samples: &mut u64,
    stts_total_delta: &mut u64,
) {
    let mut off = 0usize;
    while off + 8 <= minf.len() {
        let Some((sz, hdr)) = read_box_bounds(minf, off) else {
            break;
        };
        if &minf[off + 4..off + 8] == b"stbl" {
            let stbl = &minf[off + hdr..off + sz];
            let mut soff = 0usize;
            while soff + 8 <= stbl.len() {
                let Some((ssz, shdr)) = read_box_bounds(stbl, soff) else {
                    break;
                };
                let styp = &stbl[soff + 4..soff + 8];
                let sbody = &stbl[soff + shdr..soff + ssz];
                if styp == b"stsd" && sbody.len() >= 48 {
                    // FullBox (4) + entry_count (4) + VisualSampleEntry
                    let entry = &sbody[8..];
                    if entry.len() >= 40 {
                        let fourcc = &entry[4..8];
                        *codec = map_video_fourcc(fourcc);
                        *stsd_w = u16_be(entry, 32).unwrap_or(0) as u32;
                        *stsd_h = u16_be(entry, 34).unwrap_or(0) as u32;
                        // Scan nested codec config boxes (hvcC, avcC, av1C) starting at offset 86
                        if entry.len() > 86 {
                            let mut coff = 86usize;
                            while coff + 8 <= entry.len() {
                                let Some((csz, chdr)) = read_box_bounds(entry, coff) else {
                                    break;
                                };
                                let ctyp = &entry[coff + 4..coff + 8];
                                let cbody = &entry[coff + chdr..coff + csz];
                                if ctyp == b"hvcC" && cbody.len() >= 18 {
                                    let bd = (cbody[17] & 0x07) + 8;
                                    if (8..=16).contains(&bd) {
                                        *bits = bd;
                                    }
                                } else if ctyp == b"av1C" && cbody.len() >= 3 {
                                    let high_bd = (cbody[2] & 0x40) != 0;
                                    let twelve_bit = (cbody[2] & 0x20) != 0;
                                    *bits = if high_bd && twelve_bit {
                                        12
                                    } else if high_bd {
                                        10
                                    } else {
                                        8
                                    };
                                }
                                coff += csz;
                            }
                        }
                    }
                } else if styp == b"stts" && sbody.len() >= 8 {
                    let count = u32_be(sbody, 4).unwrap_or(0) as usize;
                    let max_entries = count.min((sbody.len() - 8) / 8).min(200_000);
                    let mut samples = 0u64;
                    let mut delta = 0u64;
                    for i in 0..max_entries {
                        let p = 8 + i * 8;
                        let sc = u32_be(sbody, p).unwrap_or(0) as u64;
                        let sd = u32_be(sbody, p + 4).unwrap_or(0) as u64;
                        samples = samples.saturating_add(sc);
                        delta = delta.saturating_add(sc.saturating_mul(sd));
                    }
                    *stts_samples = samples;
                    *stts_total_delta = delta;
                }
                soff += ssz;
            }
        }
        off += sz;
    }
}

fn map_video_fourcc(fourcc: &[u8]) -> MediaCodec {
    let up = [
        fourcc[0].to_ascii_uppercase(),
        fourcc[1].to_ascii_uppercase(),
        fourcc[2].to_ascii_uppercase(),
        fourcc[3].to_ascii_uppercase(),
    ];
    match &up {
        b"AVC1" | b"AVC3" | b"H264" | b"X264" | b"DAVC" => MediaCodec::H264,
        b"HVC1" | b"HEV1" | b"HEVC" | b"H265" | b"X265" => MediaCodec::Hevc,
        b"AV01" => MediaCodec::Av1,
        b"VP09" | b"VP90" => MediaCodec::Vp9,
        b"VP08" | b"VP80" => MediaCodec::Vp8,
        b"APCH" | b"APCN" | b"APCS" | b"APCO" | b"AP4H" | b"AP4X" => MediaCodec::ProRes,
        b"MP4V" | b"DIVX" | b"DX50" | b"XVID" | b"FMP4" | b"MP42" | b"MP43" => MediaCodec::Mpeg4,
        b"MJPG" | b"JPEG" | b"DMB1" => MediaCodec::Mjpeg,
        b"WMV1" | b"WMV2" | b"WMV3" | b"WVC1" | b"WMVA" => MediaCodec::Wmv,
        b"MPG2" | b"MPEG" | b"HDV1" | b"HDV2" | b"HDV3" => MediaCodec::Mpeg2,
        b"MPG1" => MediaCodec::Mpeg1,
        b"AVDN" | b"AVDH" => MediaCodec::Dnxhd,
        b"H263" | b"S263" => MediaCodec::H263,
        b"THEO" => MediaCodec::Theora,
        _ => MediaCodec::VideoOther,
    }
}

// =============================================================================
// MKV / WEBM (EBML) PARSER
// =============================================================================

fn read_ebml_id(data: &[u8], pos: usize) -> Option<(u32, usize)> {
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = (first.leading_zeros() as usize) + 1;
    if len > 4 || pos + len > data.len() {
        return None;
    }
    let mut val = 0u32;
    for i in 0..len {
        val = (val << 8) | data[pos + i] as u32;
    }
    Some((val, len))
}

fn read_ebml_size(data: &[u8], pos: usize) -> Option<(u64, usize)> {
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = (first.leading_zeros() as usize) + 1;
    if len > 8 || pos + len > data.len() {
        return None;
    }
    let mask = if len == 8 { 0 } else { 0xFFu8 >> len };
    let mut val = (first & mask) as u64;
    for i in 1..len {
        val = (val << 8) | data[pos + i] as u64;
    }
    Some((val, len))
}

fn ebml_uint(bytes: &[u8]) -> u64 {
    let mut v = 0u64;
    for &b in bytes.iter().take(8) {
        v = (v << 8) | b as u64;
    }
    v
}

fn ebml_float(bytes: &[u8]) -> f64 {
    if bytes.len() == 4 {
        f32::from_be_bytes(bytes.try_into().unwrap()) as f64
    } else if bytes.len() == 8 {
        f64::from_be_bytes(bytes.try_into().unwrap())
    } else {
        0.0
    }
}

fn parse_mkv(head: &[u8], file: &mut File, file_size: u64) -> Option<MediaMeta> {
    let mut pos = 0usize;
    let mut seg_data_offset = 0u64;

    // Skip EBML header, locate Segment (0x18538067)
    while pos < head.len() {
        let (id, id_len) = read_ebml_id(head, pos)?;
        let (sz, sz_len) = read_ebml_size(head, pos + id_len)?;
        let data_start = pos + id_len + sz_len;
        if id == 0x1853_8067 {
            seg_data_offset = data_start as u64;
            pos = data_start;
            break;
        }
        pos = data_start.saturating_add(sz as usize);
    }
    if seg_data_offset == 0 {
        return None;
    }

    let mut ts_scale_ns = 1_000_000u64;
    let mut duration_raw = 0.0f64;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut default_dur_ns = 0u64;
    let mut codec = MediaCodec::Unknown;
    let mut bits = 8u8;
    let mut seek_info_pos: Option<u64> = None;
    let mut seek_tracks_pos: Option<u64> = None;

    let parse_info = |info: &[u8], ts_scale: &mut u64, dur: &mut f64| {
        let mut p = 0;
        while p < info.len() {
            let Some((id, il)) = read_ebml_id(info, p) else {
                break;
            };
            let Some((sz, sl)) = read_ebml_size(info, p + il) else {
                break;
            };
            let ds = p + il + sl;
            let de = (ds + sz as usize).min(info.len());
            match id {
                0x2A_D7B1 => *ts_scale = ebml_uint(&info[ds..de]).max(1),
                0x4489 => *dur = ebml_float(&info[ds..de]),
                _ => {}
            }
            p = de;
        }
    };

    let parse_tracks =
        |tracks: &[u8], w: &mut u32, h: &mut u32, dd: &mut u64, c: &mut MediaCodec, bd: &mut u8| {
            let mut p = 0;
            while p < tracks.len() {
                let Some((id, il)) = read_ebml_id(tracks, p) else {
                    break;
                };
                let Some((sz, sl)) = read_ebml_size(tracks, p + il) else {
                    break;
                };
                let ds = p + il + sl;
                let de = (ds + sz as usize).min(tracks.len());
                if id == 0xAE {
                    // TrackEntry
                    let te = &tracks[ds..de];
                    let mut tp = 0;
                    let mut is_vid = false;
                    let mut tw = 0u32;
                    let mut th = 0u32;
                    let mut tdd = 0u64;
                    let mut tc = MediaCodec::VideoOther;
                    let mut tbd = 8u8;

                    while tp < te.len() {
                        let Some((tid, til)) = read_ebml_id(te, tp) else {
                            break;
                        };
                        let Some((tsz, tsl)) = read_ebml_size(te, tp + til) else {
                            break;
                        };
                        let tds = tp + til + tsl;
                        let tde = (tds + tsz as usize).min(te.len());
                        match tid {
                            0x83 => is_vid = ebml_uint(&te[tds..tde]) == 1,
                            0x23_E383 => tdd = ebml_uint(&te[tds..tde]),
                            0x86 => {
                                let cid = std::str::from_utf8(&te[tds..tde]).unwrap_or("");
                                tc = match cid {
                                    "V_MPEG4/ISO/AVC" => MediaCodec::H264,
                                    "V_MPEGH/ISO/HEVC" => MediaCodec::Hevc,
                                    "V_AV1" => MediaCodec::Av1,
                                    "V_VP9" => MediaCodec::Vp9,
                                    "V_VP8" => MediaCodec::Vp8,
                                    "V_MPEG2" => MediaCodec::Mpeg2,
                                    "V_MPEG1" => MediaCodec::Mpeg1,
                                    "V_THEORA" => MediaCodec::Theora,
                                    "V_PRORES" => MediaCodec::ProRes,
                                    "V_MJPEG" => MediaCodec::Mjpeg,
                                    s if s.starts_with("V_MPEG4/") => MediaCodec::Mpeg4,
                                    _ => MediaCodec::VideoOther,
                                };
                            }
                            0xE0 => {
                                // Video element
                                let ve = &te[tds..tde];
                                let mut vp = 0;
                                while vp < ve.len() {
                                    let Some((vid, vil)) = read_ebml_id(ve, vp) else {
                                        break;
                                    };
                                    let Some((vsz, vsl)) = read_ebml_size(ve, vp + vil) else {
                                        break;
                                    };
                                    let vds = vp + vil + vsl;
                                    let vde = (vds + vsz as usize).min(ve.len());
                                    match vid {
                                        0xB0 => tw = ebml_uint(&ve[vds..vde]) as u32,
                                        0xBA => th = ebml_uint(&ve[vds..vde]) as u32,
                                        0x55B0 => {
                                            // Colour sub-element -> BitsPerChannel (0x55B2)
                                            let ce = &ve[vds..vde];
                                            let mut cp = 0;
                                            while cp < ce.len() {
                                                let Some((cid, cil)) = read_ebml_id(ce, cp) else {
                                                    break;
                                                };
                                                let Some((csz, csl)) = read_ebml_size(ce, cp + cil)
                                                else {
                                                    break;
                                                };
                                                let cds = cp + cil + csl;
                                                let cde = (cds + csz as usize).min(ce.len());
                                                if cid == 0x55B2 {
                                                    let b = ebml_uint(&ce[cds..cde]) as u8;
                                                    if (8..=16).contains(&b) {
                                                        tbd = b;
                                                    }
                                                }
                                                cp = cde;
                                            }
                                        }
                                        _ => {}
                                    }
                                    vp = vde;
                                }
                            }
                            _ => {}
                        }
                        tp = tde;
                    }
                    if is_vid && tw > 0 && th > 0 && (tw as u64) * (th as u64) > (*w as u64) * (*h as u64) {
                        *w = tw;
                        *h = th;
                        *dd = tdd;
                        *c = tc;
                        *bd = tbd;
                    }
                }
                p = de;
            }
        };

    // Scan top-level Segment elements inside initial buffer
    while pos < head.len() {
        let Some((id, il)) = read_ebml_id(head, pos) else {
            break;
        };
        let Some((sz, sl)) = read_ebml_size(head, pos + il) else {
            break;
        };
        let ds = pos + il + sl;
        if id == 0x1F43_B675 {
            break; // First Cluster reached
        }
        let de = ds.saturating_add(sz as usize);
        if de > head.len() {
            break;
        }
        match id {
            0x1549_A966 => parse_info(&head[ds..de], &mut ts_scale_ns, &mut duration_raw),
            0x1654_AE6B => parse_tracks(
                &head[ds..de],
                &mut width,
                &mut height,
                &mut default_dur_ns,
                &mut codec,
                &mut bits,
            ),
            0x114D_9B74 => {
                // SeekHead: record positions of Info / Tracks if placed at EOF
                let sh = &head[ds..de];
                let mut sp = 0;
                while sp < sh.len() {
                    let Some((sid, sil)) = read_ebml_id(sh, sp) else {
                        break;
                    };
                    let Some((ssz, ssl)) = read_ebml_size(sh, sp + sil) else {
                        break;
                    };
                    let sds = sp + sil + ssl;
                    let sde = (sds + ssz as usize).min(sh.len());
                    if sid == 0x4DBB {
                        let se = &sh[sds..sde];
                        let mut ep = 0;
                        let mut target_id = 0u32;
                        let mut target_pos = 0u64;
                        while ep < se.len() {
                            let Some((eid, eil)) = read_ebml_id(se, ep) else {
                                break;
                            };
                            let Some((esz, esl)) = read_ebml_size(se, ep + eil) else {
                                break;
                            };
                            let eds = ep + eil + esl;
                            let ede = (eds + esz as usize).min(se.len());
                            if eid == 0x53AB {
                                target_id = ebml_uint(&se[eds..ede]) as u32;
                            } else if eid == 0x53AC {
                                target_pos = ebml_uint(&se[eds..ede]);
                            }
                            ep = ede;
                        }
                        if target_id == 0x1549_A966 {
                            seek_info_pos = Some(seg_data_offset + target_pos);
                        } else if target_id == 0x1654_AE6B {
                            seek_tracks_pos = Some(seg_data_offset + target_pos);
                        }
                    }
                    sp = sde;
                }
            }
            _ => {}
        }
        pos = de;
    }

    // Follow SeekHead if Info or Tracks were placed at the end of the MKV
    let mut seek_buf = vec![0u8; 32 * 1024];
    if duration_raw == 0.0 {
        if let Some(off) = seek_info_pos {
            if file.seek(SeekFrom::Start(off)).is_ok() {
                if let Some(n) = read_up_to(file, &mut seek_buf) {
                    if let Some((0x1549_A966, il)) = read_ebml_id(&seek_buf[..n], 0) {
                        if let Some((sz, sl)) = read_ebml_size(&seek_buf[..n], il) {
                            let ds = il + sl;
                            let de = (ds + sz as usize).min(n);
                            parse_info(&seek_buf[ds..de], &mut ts_scale_ns, &mut duration_raw);
                        }
                    }
                }
            }
        }
    }
    if width == 0 {
        if let Some(off) = seek_tracks_pos {
            if file.seek(SeekFrom::Start(off)).is_ok() {
                if let Some(n) = read_up_to(file, &mut seek_buf) {
                    if let Some((0x1654_AE6B, il)) = read_ebml_id(&seek_buf[..n], 0) {
                        if let Some((sz, sl)) = read_ebml_size(&seek_buf[..n], il) {
                            let ds = il + sl;
                            let de = (ds + sz as usize).min(n);
                            parse_tracks(
                                &seek_buf[ds..de],
                                &mut width,
                                &mut height,
                                &mut default_dur_ns,
                                &mut codec,
                                &mut bits,
                            );
                        }
                    }
                }
            }
        }
    }

    if width == 0 || height == 0 {
        return None;
    }
    let duration_ms = if duration_raw > 0.0 {
        ((duration_raw * ts_scale_ns as f64) / 1_000_000.0)
            .round()
            .clamp(0.0, u32::MAX as f64) as u32
    } else {
        0
    };
    let fps_x100 = 100_000_000_000u64
        .checked_div(default_dur_ns)
        .filter(|f| (100..=100_000).contains(f))
        .unwrap_or(0) as u32;
    let bitrate_kbps = compute_bitrate_kbps(file_size, duration_ms);

    Some(MediaMeta {
        kind: MediaKind::Video,
        width,
        height,
        duration_ms,
        fps_x100,
        bitrate_kbps,
        codec: if codec == MediaCodec::Unknown {
            MediaCodec::VideoOther
        } else {
            codec
        },
        bits_per_channel: bits,
        color_space: ColorSpace::Yuv,
        orientation: orientation_from_dims(width, height),
    })
}

// =============================================================================
// AVI (RIFF) PARSER
// =============================================================================

fn parse_avi(head: &[u8], file_size: u64) -> Option<MediaMeta> {
    let mut width = 0u32;
    let mut height = 0u32;
    let mut avih_usec_per_frame = 0u32;
    let mut avih_total_frames = 0u32;
    let mut vid_rate = 0u32;
    let mut vid_scale = 0u32;
    let mut vid_length = 0u32;
    let mut codec = MediaCodec::Unknown;

    #[allow(clippy::too_many_arguments)]
    fn walk_riff(
        data: &[u8],
        width: &mut u32,
        height: &mut u32,
        avih_usec: &mut u32,
        avih_frames: &mut u32,
        vid_rate: &mut u32,
        vid_scale: &mut u32,
        vid_len: &mut u32,
        codec: &mut MediaCodec,
        in_vids: &mut bool,
        depth: usize,
    ) {
        if depth > 4 {
            return;
        }
        let mut off = 0usize;
        while off + 8 <= data.len() {
            let tag = &data[off..off + 4];
            let sz = u32_le(data, off + 4).unwrap_or(0) as usize;
            let body_start = off + 8;
            let body_end = (body_start + sz).min(data.len());
            let body = &data[body_start..body_end];

            match tag {
                b"LIST" if body.len() >= 4 => {
                    let list_type = &body[0..4];
                    if list_type == b"hdrl" || list_type == b"strl" {
                        let mut sub_vids = false;
                        walk_riff(
                            &body[4..],
                            width,
                            height,
                            avih_usec,
                            avih_frames,
                            vid_rate,
                            vid_scale,
                            vid_len,
                            codec,
                            &mut sub_vids,
                            depth + 1,
                        );
                    }
                }
                b"avih" if body.len() >= 40 => {
                    *avih_usec = u32_le(body, 0).unwrap_or(0);
                    *avih_frames = u32_le(body, 16).unwrap_or(0);
                    *width = u32_le(body, 32).unwrap_or(0);
                    *height = u32_le(body, 36).unwrap_or(0);
                }
                b"strh" if body.len() >= 36 => {
                    if &body[0..4] == b"vids" {
                        *in_vids = true;
                        let h_codec = map_video_fourcc(&body[4..8]);
                        if h_codec != MediaCodec::VideoOther {
                            *codec = h_codec;
                        }
                        *vid_scale = u32_le(body, 20).unwrap_or(0);
                        *vid_rate = u32_le(body, 24).unwrap_or(0);
                        *vid_len = u32_le(body, 32).unwrap_or(0);
                    }
                }
                b"strf" if *in_vids && body.len() >= 20 => {
                    let bw = (u32_le(body, 4).unwrap_or(0) as i32).unsigned_abs();
                    let bh = (u32_le(body, 8).unwrap_or(0) as i32).unsigned_abs();
                    if bw > 0 && bh > 0 {
                        *width = bw;
                        *height = bh;
                    }
                    let comp = map_video_fourcc(&body[16..20]);
                    if comp != MediaCodec::VideoOther || *codec == MediaCodec::Unknown {
                        *codec = comp;
                    }
                }
                _ => {}
            }

            let step = 8 + sz + (sz & 1);
            if step == 0 || off + step > data.len() {
                break;
            }
            off += step;
        }
    }

    if head.len() < 12 {
        return None;
    }
    let mut in_vids = false;
    walk_riff(
        &head[12..],
        &mut width,
        &mut height,
        &mut avih_usec_per_frame,
        &mut avih_total_frames,
        &mut vid_rate,
        &mut vid_scale,
        &mut vid_length,
        &mut codec,
        &mut in_vids,
        0,
    );

    if width == 0 || height == 0 {
        return None;
    }

    let fps_x100 = if vid_scale > 0 && vid_rate > 0 {
        ((vid_rate as u64 * 100) / vid_scale as u64).min(100_000) as u32
    } else if avih_usec_per_frame > 0 {
        (100_000_000u64 / avih_usec_per_frame as u64).min(100_000) as u32
    } else {
        0
    };

    let duration_ms = if vid_rate > 0 && vid_scale > 0 && vid_length > 0 {
        ((vid_length as u64 * vid_scale as u64 * 1000) / vid_rate as u64).min(u32::MAX as u64)
            as u32
    } else if avih_total_frames > 0 && avih_usec_per_frame > 0 {
        ((avih_total_frames as u64 * avih_usec_per_frame as u64) / 1000).min(u32::MAX as u64)
            as u32
    } else {
        0
    };

    Some(MediaMeta {
        kind: MediaKind::Video,
        width,
        height,
        duration_ms,
        fps_x100,
        bitrate_kbps: compute_bitrate_kbps(file_size, duration_ms),
        codec: if codec == MediaCodec::Unknown {
            MediaCodec::VideoOther
        } else {
            codec
        },
        bits_per_channel: 8,
        color_space: ColorSpace::Yuv,
        orientation: orientation_from_dims(width, height),
    })
}

// =============================================================================
// FLV (AMF0 onMetaData) PARSER
// =============================================================================

fn parse_flv(head: &[u8], file_size: u64) -> Option<MediaMeta> {
    if head.len() < 24 {
        return None;
    }
    let data_offset = u32_be(head, 5)? as usize;
    let mut off = data_offset + 4; // skip PreviousTagSize0
    let mut width = 0u32;
    let mut height = 0u32;
    let mut duration_secs = 0.0f64;
    let mut framerate = 0.0f64;
    let mut videocodecid = 0u32;

    for _ in 0..8 {
        if off + 11 > head.len() {
            break;
        }
        let tag_type = head[off];
        let body_len =
            ((head[off + 1] as usize) << 16) | ((head[off + 2] as usize) << 8) | head[off + 3] as usize;
        let body_start = off + 11;
        let body_end = (body_start + body_len).min(head.len());
        if tag_type == 18 && body_end > body_start + 16 {
            // Script Data tag -> scan AMF0 keys (width, height, duration, framerate, videocodecid)
            let b = &head[body_start..body_end];
            let find_amf_num = |key: &[u8]| -> Option<f64> {
                let klen = key.len();
                for i in 0..b.len().saturating_sub(klen + 11) {
                    if u16_be(b, i) == Some(klen as u16)
                        && &b[i + 2..i + 2 + klen] == key
                        && b[i + 2 + klen] == 0x00
                    {
                        let n_off = i + 3 + klen;
                        if n_off + 8 <= b.len() {
                            return Some(f64::from_be_bytes(
                                b[n_off..n_off + 8].try_into().ok()?,
                            ));
                        }
                    }
                }
                None
            };
            width = find_amf_num(b"width").unwrap_or(0.0).round() as u32;
            height = find_amf_num(b"height").unwrap_or(0.0).round() as u32;
            duration_secs = find_amf_num(b"duration").unwrap_or(0.0);
            framerate = find_amf_num(b"framerate").unwrap_or(0.0);
            videocodecid = find_amf_num(b"videocodecid").unwrap_or(0.0).round() as u32;
            break;
        }
        off = body_end + 4;
    }

    if width == 0 || height == 0 {
        return None;
    }
    let duration_ms = (duration_secs * 1000.0).round().clamp(0.0, u32::MAX as f64) as u32;
    let fps_x100 = (framerate * 100.0).round().clamp(0.0, 100_000.0) as u32;
    let codec = match videocodecid {
        2 => MediaCodec::H263,
        4 | 5 => MediaCodec::Vp8,
        7 => MediaCodec::H264,
        12 => MediaCodec::Hevc,
        _ => MediaCodec::VideoOther,
    };

    Some(MediaMeta {
        kind: MediaKind::Video,
        width,
        height,
        duration_ms,
        fps_x100,
        bitrate_kbps: compute_bitrate_kbps(file_size, duration_ms),
        codec,
        bits_per_channel: 8,
        color_space: ColorSpace::Yuv,
        orientation: orientation_from_dims(width, height),
    })
}

// =============================================================================
// ASF / WMV PARSER
// =============================================================================

fn parse_asf_wmv(head: &[u8], file_size: u64) -> Option<MediaMeta> {
    const FILE_PROPS_GUID: [u8; 16] = [
        0xA1, 0xDC, 0xAB, 0x8C, 0x47, 0xA9, 0xCF, 0x11, 0x8E, 0xE4, 0x00, 0xC0, 0x0C, 0x20, 0x53,
        0x65,
    ];
    const STREAM_PROPS_GUID: [u8; 16] = [
        0x91, 0x07, 0xDC, 0xB7, 0xB7, 0xA9, 0xCF, 0x11, 0x8E, 0xE6, 0x00, 0xC0, 0x0C, 0x20, 0x53,
        0x65,
    ];
    const VIDEO_MEDIA_GUID: [u8; 16] = [
        0xC0, 0xEF, 0x19, 0xBC, 0x4D, 0x5B, 0xCF, 0x11, 0xA8, 0xFD, 0x00, 0x80, 0x5F, 0x5C, 0x44,
        0x2B,
    ];

    let mut duration_ms = 0u32;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut codec = MediaCodec::Wmv;

    let mut off = 30usize;
    while off + 24 <= head.len() {
        let guid = &head[off..off + 16];
        let obj_size = u64_le(head, off + 16)? as usize;
        if obj_size < 24 || off + obj_size > head.len() {
            break;
        }
        let body = &head[off + 24..off + obj_size];
        if guid == FILE_PROPS_GUID && body.len() >= 72 {
            let play_dur_100ns = u64_le(body, 40).unwrap_or(0);
            let preroll_ms = u64_le(body, 56).unwrap_or(0);
            let total_ms = play_dur_100ns / 10_000;
            duration_ms = total_ms.saturating_sub(preroll_ms).min(u32::MAX as u64) as u32;
        } else if guid == STREAM_PROPS_GUID && body.len() >= 54 && body[0..16] == VIDEO_MEDIA_GUID
        {
            // Type-specific data starts at offset 54:
            // [0..4] EncodedImageWidth, [4..8] EncodedImageHeight, [8] ReservedFlags, [9..11] FormatDataSize, [11..] BITMAPINFOHEADER
            let ts = &body[54..];
            if ts.len() >= 11 {
                width = u32_le(ts, 0).unwrap_or(0);
                height = u32_le(ts, 4).unwrap_or(0);
                if ts.len() >= 31 {
                    codec = map_video_fourcc(&ts[27..31]);
                }
            }
        }
        off += obj_size;
    }

    if width == 0 || height == 0 {
        return None;
    }
    Some(MediaMeta {
        kind: MediaKind::Video,
        width,
        height,
        duration_ms,
        fps_x100: 0,
        bitrate_kbps: compute_bitrate_kbps(file_size, duration_ms),
        codec,
        bits_per_channel: 8,
        color_space: ColorSpace::Yuv,
        orientation: orientation_from_dims(width, height),
    })
}

// =============================================================================
// MPEG-TS / MTS / M2TS PARSER
// =============================================================================

fn parse_mpeg_ts(head: &[u8], file: &mut File, file_size: u64) -> Option<MediaMeta> {
    let (stride, sync_off) = if head.len() >= 376 && head[0] == 0x47 && head[188] == 0x47 {
        (188usize, 0usize)
    } else if head.len() >= 384 && head[4] == 0x47 && head[196] == 0x47 {
        (192usize, 4usize)
    } else {
        return None;
    };

    let mut pmt_pid: Option<u16> = None;
    let mut codec = MediaCodec::Unknown;
    let mut first_pcr_ms: Option<u64> = None;

    let extract_pcr_ms = |pkt: &[u8]| -> Option<u64> {
        let afc = (pkt[3] >> 4) & 0x03;
        if (afc == 2 || afc == 3) && pkt[4] >= 7 && (pkt[5] & 0x10) != 0 {
            let base = ((pkt[6] as u64) << 25)
                | ((pkt[7] as u64) << 17)
                | ((pkt[8] as u64) << 9)
                | ((pkt[9] as u64) << 1)
                | ((pkt[10] as u64) >> 7);
            return Some(base / 90);
        }
        None
    };

    let mut off = 0usize;
    while off + stride <= head.len() {
        let pkt = &head[off + sync_off..off + sync_off + 188];
        if pkt[0] == 0x47 {
            let pid = (((pkt[1] & 0x1F) as u16) << 8) | pkt[2] as u16;
            if first_pcr_ms.is_none() {
                first_pcr_ms = extract_pcr_ms(pkt);
            }
            let pusi = (pkt[1] & 0x40) != 0;
            let afc = (pkt[3] >> 4) & 0x03;
            let mut pay_off = 4usize;
            if afc == 3 {
                pay_off = 5 + pkt[4] as usize;
            }
            if pusi && (afc == 1 || afc == 3) && pay_off < 180 {
                let ptr = pkt[pay_off] as usize;
                let sec_start = pay_off + 1 + ptr;
                if sec_start + 12 < 188 {
                    let sec = &pkt[sec_start..];
                    if pid == 0 && sec[0] == 0x00 && pmt_pid.is_none() {
                        // PAT
                        let sec_len = (((sec[1] & 0x0F) as usize) << 8) | sec[2] as usize;
                        let mut p = 8usize;
                        let end = (3 + sec_len).saturating_sub(4).min(sec.len());
                        while p + 4 <= end {
                            let prog = u16_be(sec, p).unwrap_or(0);
                            let pid_v = u16_be(sec, p + 2).unwrap_or(0) & 0x1FFF;
                            if prog != 0 {
                                pmt_pid = Some(pid_v);
                                break;
                            }
                            p += 4;
                        }
                    } else if Some(pid) == pmt_pid && sec[0] == 0x02 && codec == MediaCodec::Unknown
                    {
                        // PMT
                        let sec_len = (((sec[1] & 0x0F) as usize) << 8) | sec[2] as usize;
                        let prog_info_len = (((sec[10] & 0x0F) as usize) << 8) | sec[11] as usize;
                        let mut p = 12 + prog_info_len;
                        let end = (3 + sec_len).saturating_sub(4).min(sec.len());
                        while p + 5 <= end {
                            let stype = sec[p];
                            let es_info_len =
                                (((sec[p + 3] & 0x0F) as usize) << 8) | sec[p + 4] as usize;
                            match stype {
                                0x1B => codec = MediaCodec::H264,
                                0x24 => codec = MediaCodec::Hevc,
                                0x02 => codec = MediaCodec::Mpeg2,
                                0x01 => codec = MediaCodec::Mpeg1,
                                0x10 => codec = MediaCodec::Mpeg4,
                                0xEA => codec = MediaCodec::Wmv,
                                _ => {}
                            }
                            if codec != MediaCodec::Unknown {
                                break;
                            }
                            p += 5 + es_info_len;
                        }
                    }
                }
            }
        }
        off += stride;
    }

    // Read tail 64 KiB for last PCR to compute duration
    let mut last_pcr_ms: Option<u64> = None;
    if file_size > stride as u64 * 4 {
        let tail_start = file_size.saturating_sub(64 * 1024);
        let aligned_start = (tail_start / stride as u64) * stride as u64;
        if file.seek(SeekFrom::Start(aligned_start)).is_ok() {
            let mut tail = vec![0u8; 64 * 1024];
            if let Some(n) = read_up_to(file, &mut tail) {
                let mut t = 0usize;
                while t + stride <= n {
                    let pkt = &tail[t + sync_off..t + sync_off + 188];
                    if pkt[0] == 0x47 {
                        if let Some(pcr) = extract_pcr_ms(pkt) {
                            last_pcr_ms = Some(pcr);
                        }
                    }
                    t += stride;
                }
            }
        }
    }

    let duration_ms = match (first_pcr_ms, last_pcr_ms) {
        (Some(a), Some(b)) if b > a => (b - a).min(u32::MAX as u64) as u32,
        _ => 0,
    };
    if codec == MediaCodec::Unknown && duration_ms == 0 {
        return None;
    }
    Some(MediaMeta {
        kind: MediaKind::Video,
        width: 0,
        height: 0,
        duration_ms,
        fps_x100: 0,
        bitrate_kbps: compute_bitrate_kbps(file_size, duration_ms),
        codec: if codec == MediaCodec::Unknown {
            MediaCodec::VideoOther
        } else {
            codec
        },
        bits_per_channel: 8,
        color_space: ColorSpace::Yuv,
        orientation: MediaOrientation::Unknown,
    })
}

// =============================================================================
// OPTIONAL OPT-IN FFPROBE FALLBACK (Only for rare formats when enabled in Options)
// =============================================================================

fn probe_with_ffprobe(path: &Path, file_size: u64) -> Option<MediaMeta> {
    use std::process::Command;

    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "format=duration,bit_rate:stream=codec_name,width,height,avg_frame_rate,r_frame_rate",
        "-of",
        "json",
    ])
    .arg(path);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let stream = val.get("streams")?.as_array()?.first()?;
    let width = stream.get("width")?.as_u64().unwrap_or(0) as u32;
    let height = stream.get("height")?.as_u64().unwrap_or(0) as u32;
    let codec_name = stream
        .get("codec_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let codec = match codec_name {
        "h264" => MediaCodec::H264,
        "hevc" => MediaCodec::Hevc,
        "av1" => MediaCodec::Av1,
        "vp9" => MediaCodec::Vp9,
        "vp8" => MediaCodec::Vp8,
        "prores" => MediaCodec::ProRes,
        "mpeg4" => MediaCodec::Mpeg4,
        "mpeg2video" => MediaCodec::Mpeg2,
        "mpeg1video" => MediaCodec::Mpeg1,
        "mjpeg" => MediaCodec::Mjpeg,
        "wmv3" | "wmv2" | "wmv1" | "vc1" => MediaCodec::Wmv,
        "theora" => MediaCodec::Theora,
        "dnxhd" => MediaCodec::Dnxhd,
        "h263" => MediaCodec::H263,
        _ => MediaCodec::VideoOther,
    };

    let parse_frac = |s: &str| -> u32 {
        let mut parts = s.split('/');
        let n: f64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0.0);
        let d: f64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(1.0);
        if d > 0.0 && n > 0.0 {
            let f = (n / d) * 100.0;
            if (100.0..=100_000.0).contains(&f) {
                return f.round() as u32;
            }
        }
        0
    };
    let fps_x100 = stream
        .get("avg_frame_rate")
        .and_then(|v| v.as_str())
        .map(parse_frac)
        .filter(|&f| f > 0)
        .or_else(|| {
            stream
                .get("r_frame_rate")
                .and_then(|v| v.as_str())
                .map(parse_frac)
        })
        .unwrap_or(0);

    let duration_ms = val
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| d.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .map(|secs| (secs * 1000.0).round().clamp(0.0, u32::MAX as f64) as u32)
        .unwrap_or(0);

    let bitrate_kbps = val
        .get("format")
        .and_then(|f| f.get("bit_rate"))
        .and_then(|b| b.as_str())
        .and_then(|s| s.parse::<u64>().ok())
        .map(|bps| (bps / 1000).min(u32::MAX as u64) as u32)
        .unwrap_or_else(|| compute_bitrate_kbps(file_size, duration_ms));

    Some(MediaMeta {
        kind: MediaKind::Video,
        width,
        height,
        duration_ms,
        fps_x100,
        bitrate_kbps,
        codec,
        bits_per_channel: 8,
        color_space: ColorSpace::Yuv,
        orientation: orientation_from_dims(width, height),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;
    use tempfile::tempdir;

    fn make_box(fourcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let sz = (8 + body.len()) as u32;
        let mut out = Vec::with_capacity(sz as usize);
        out.extend_from_slice(&sz.to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(body);
        out
    }

    fn build_synthetic_mp4(moov_at_end: bool) -> Vec<u8> {
        // ftyp
        let ftyp = make_box(b"ftyp", b"isom\0\0\x02\0isommp41");

        // mvhd v0: timescale=1000, duration=12000 (12.0s)
        let mut mvhd_body = vec![0u8; 100];
        mvhd_body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd_body[16..20].copy_from_slice(&12_000u32.to_be_bytes());
        let mvhd = make_box(b"mvhd", &mvhd_body);

        // tkhd v0: identity matrix, width=1920, height=1080
        let mut tkhd_body = vec![0u8; 84];
        tkhd_body[40..44].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // matrix a = 1.0
        tkhd_body[76..80].copy_from_slice(&(1920u32 << 16).to_be_bytes());
        tkhd_body[80..84].copy_from_slice(&(1080u32 << 16).to_be_bytes());
        let tkhd = make_box(b"tkhd", &tkhd_body);

        // hdlr: vide
        let mut hdlr_body = vec![0u8; 24];
        hdlr_body[8..12].copy_from_slice(b"vide");
        let hdlr = make_box(b"hdlr", &hdlr_body);

        // mdhd v0: timescale=30000, duration=360000 (12.0s)
        let mut mdhd_body = vec![0u8; 24];
        mdhd_body[12..16].copy_from_slice(&30_000u32.to_be_bytes());
        mdhd_body[16..20].copy_from_slice(&360_000u32.to_be_bytes());
        let mdhd = make_box(b"mdhd", &mdhd_body);

        // stsd -> hvc1 entry + hvcC 10-bit
        let mut hvcc_body = vec![0u8; 20];
        hvcc_body[17] = 2; // bit_depth_luma_minus8 = 2 -> 10-bit!
        let hvcc = make_box(b"hvcC", &hvcc_body);

        let mut entry = vec![0u8; 86];
        entry[4..8].copy_from_slice(b"hvc1");
        entry[32..34].copy_from_slice(&1920u16.to_be_bytes());
        entry[34..36].copy_from_slice(&1080u16.to_be_bytes());
        entry.extend_from_slice(&hvcc);
        let entry_len = entry.len() as u32;
        entry[0..4].copy_from_slice(&entry_len.to_be_bytes());

        let mut stsd_body = vec![0u8; 8];
        stsd_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_body.extend_from_slice(&entry);
        let stsd = make_box(b"stsd", &stsd_body);

        // stts: 360 samples with delta 1001 -> 30000 / 1001 = 29.97 fps
        let mut stts_body = vec![0u8; 16];
        stts_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        stts_body[8..12].copy_from_slice(&360u32.to_be_bytes());
        stts_body[12..16].copy_from_slice(&1001u32.to_be_bytes());
        let stts = make_box(b"stts", &stts_body);

        let mut stbl_body = Vec::new();
        stbl_body.extend_from_slice(&stsd);
        stbl_body.extend_from_slice(&stts);
        let stbl = make_box(b"stbl", &stbl_body);
        let minf = make_box(b"minf", &stbl);

        let mut mdia_body = Vec::new();
        mdia_body.extend_from_slice(&hdlr);
        mdia_body.extend_from_slice(&mdhd);
        mdia_body.extend_from_slice(&minf);
        let mdia = make_box(b"mdia", &mdia_body);

        let mut trak_body = Vec::new();
        trak_body.extend_from_slice(&tkhd);
        trak_body.extend_from_slice(&mdia);
        let trak = make_box(b"trak", &trak_body);

        let mut moov_body = Vec::new();
        moov_body.extend_from_slice(&mvhd);
        moov_body.extend_from_slice(&trak);
        let moov = make_box(b"moov", &moov_body);

        // Large mdat (120 KB) so tail-moov forces an actual seek beyond the 64 KiB head buffer!
        let mdat = make_box(b"mdat", &vec![0u8; 120_000]);

        let mut file_bytes = Vec::new();
        file_bytes.extend_from_slice(&ftyp);
        if moov_at_end {
            file_bytes.extend_from_slice(&mdat);
            file_bytes.extend_from_slice(&moov);
        } else {
            file_bytes.extend_from_slice(&moov);
            file_bytes.extend_from_slice(&mdat);
        }
        file_bytes
    }

    fn build_synthetic_png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&w.to_be_bytes());
        out.extend_from_slice(&h.to_be_bytes());
        out.push(16); // 16-bit
        out.push(6); // RGBA
        out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0]);
        out
    }

    fn build_synthetic_jpeg_with_exif_rot90(raw_w: u16, raw_h: u16) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        // APP1 Exif with Orientation=6 (90° CW rotation -> swaps W/H!)
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset
        tiff.extend_from_slice(&1u16.to_le_bytes()); // 1 entry
        tiff.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation tag
        tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        tiff.extend_from_slice(&1u32.to_le_bytes()); // count=1
        tiff.extend_from_slice(&6u16.to_le_bytes()); // value=6 (Rotate 90 CW)
        tiff.extend_from_slice(&0u16.to_le_bytes());

        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend_from_slice(&tiff);
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(&app1);

        // SOF0
        out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 8]);
        out.extend_from_slice(&raw_h.to_be_bytes());
        out.extend_from_slice(&raw_w.to_be_bytes());
        out.push(3); // RGB
        out.extend_from_slice(&[0, 0, 0, 0xFF, 0xD9]);
        out
    }

    fn build_synthetic_avi() -> Vec<u8> {
        // Minimal valid RIFF AVI with avih + strl (strh vids + strf H264)
        let mut avih = vec![0u8; 56];
        avih[0..4].copy_from_slice(&40_000u32.to_le_bytes()); // 25 fps
        avih[16..20].copy_from_slice(&250u32.to_le_bytes()); // 10s
        avih[32..36].copy_from_slice(&1280u32.to_le_bytes());
        avih[36..40].copy_from_slice(&720u32.to_le_bytes());

        let mut strh = vec![0u8; 56];
        strh[0..4].copy_from_slice(b"vids");
        strh[4..8].copy_from_slice(b"H264");
        strh[20..24].copy_from_slice(&1u32.to_le_bytes()); // scale
        strh[24..28].copy_from_slice(&25u32.to_le_bytes()); // rate = 25 fps
        strh[32..36].copy_from_slice(&250u32.to_le_bytes()); // length = 250 frames = 10s

        let mut strf = vec![0u8; 40];
        strf[4..8].copy_from_slice(&1280u32.to_le_bytes());
        strf[8..12].copy_from_slice(&720u32.to_le_bytes());
        strf[16..20].copy_from_slice(b"H264");

        let chunk = |tag: &[u8; 4], data: &[u8]| -> Vec<u8> {
            let mut v = Vec::new();
            v.extend_from_slice(tag);
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(data);
            v
        };
        let mut strl_body = b"strl".to_vec();
        strl_body.extend_from_slice(&chunk(b"strh", &strh));
        strl_body.extend_from_slice(&chunk(b"strf", &strf));
        let strl = chunk(b"LIST", &strl_body);

        let mut hdrl_body = b"hdrl".to_vec();
        hdrl_body.extend_from_slice(&chunk(b"avih", &avih));
        hdrl_body.extend_from_slice(&strl);
        let hdrl = chunk(b"LIST", &hdrl_body);

        let mut riff_body = b"AVI ".to_vec();
        riff_body.extend_from_slice(&hdrl);
        chunk(b"RIFF", &riff_body)
    }

    #[test]
    fn test_pure_rust_media_parsers_and_parallel_pool() {
        let dir = tempdir().unwrap();

        let png_path = dir.path().join("render.png");
        std::fs::write(&png_path, build_synthetic_png(4096, 2160)).unwrap();

        let jpg_path = dir.path().join("portrait.jpg");
        std::fs::write(&jpg_path, build_synthetic_jpeg_with_exif_rot90(4000, 3000)).unwrap();

        let mp4_head_path = dir.path().join("clip_head.mp4");
        let mp4_head = build_synthetic_mp4(false);
        std::fs::write(&mp4_head_path, &mp4_head).unwrap();

        let mp4_tail_path = dir.path().join("clip_tail.mp4");
        let mp4_tail = build_synthetic_mp4(true);
        std::fs::write(&mp4_tail_path, &mp4_tail).unwrap();

        let avi_path = dir.path().join("legacy.avi");
        let avi_bytes = build_synthetic_avi();
        std::fs::write(&avi_path, &avi_bytes).unwrap();

        let tasks = vec![
            MediaProbeTask {
                node_id: NodeId(1),
                parent_id: NodeId(10),
                path: png_path,
                ext: "png".into(),
                file_size: 100,
                is_video: false,
                is_cloud_offline: false,
            },
            MediaProbeTask {
                node_id: NodeId(2),
                parent_id: NodeId(10),
                path: jpg_path,
                ext: "jpg".into(),
                file_size: 200,
                is_video: false,
                is_cloud_offline: false,
            },
            MediaProbeTask {
                node_id: NodeId(3),
                parent_id: NodeId(10),
                path: mp4_head_path,
                ext: "mp4".into(),
                file_size: mp4_head.len() as u64,
                is_video: true,
                is_cloud_offline: false,
            },
            MediaProbeTask {
                node_id: NodeId(4),
                parent_id: NodeId(11),
                path: mp4_tail_path,
                ext: "mp4".into(),
                file_size: mp4_tail.len() as u64,
                is_video: true,
                is_cloud_offline: false,
            },
            MediaProbeTask {
                node_id: NodeId(5),
                parent_id: NodeId(11),
                path: avi_path,
                ext: "avi".into(),
                file_size: avi_bytes.len() as u64,
                is_video: true,
                is_cloud_offline: false,
            },
            // Cloud offline file MUST be skipped without opening
            MediaProbeTask {
                node_id: NodeId(6),
                parent_id: NodeId(11),
                path: dir.path().join("nonexistent_cloud.mp4"),
                ext: "mp4".into(),
                file_size: 50_000_000,
                is_video: true,
                is_cloud_offline: true,
            },
        ];

        let prog = Arc::new(MediaProbeProgress::new());
        let (tx, rx) = unbounded();
        probe_media_nodes_parallel(tasks, 4, false, Arc::clone(&prog), tx);

        let mut results = ahash::AHashMap::new();
        for batch in rx {
            for (nid, meta) in batch {
                results.insert(nid, meta);
            }
        }

        assert_eq!(prog.done.load(Ordering::Relaxed), 6);
        assert_eq!(prog.analyzed.load(Ordering::Relaxed), 5);
        assert_eq!(prog.skipped_cloud.load(Ordering::Relaxed), 1);

        let png = results[&NodeId(1)];
        assert_eq!((png.width, png.height), (4096, 2160));
        assert_eq!(png.codec, MediaCodec::Png);
        assert_eq!(png.color_space, ColorSpace::Rgba);
        assert_eq!(png.bits_per_channel, 16);

        // EXIF Orientation=6 must swap 4000x3000 -> 3000x4000 Portrait!
        let jpg = results[&NodeId(2)];
        assert_eq!((jpg.width, jpg.height), (3000, 4000));
        assert_eq!(jpg.codec, MediaCodec::Jpeg);
        assert_eq!(jpg.effective_orientation(), MediaOrientation::Portrait);

        // Both head-moov and tail-moov MP4s must parse identical HEVC 10-bit 29.97fps metadata
        for nid in [NodeId(3), NodeId(4)] {
            let mp4 = results[&nid];
            assert_eq!((mp4.width, mp4.height), (1920, 1080));
            assert_eq!(mp4.codec, MediaCodec::Hevc);
            assert_eq!(mp4.bits_per_channel, 10);
            assert_eq!(mp4.duration_ms, 12_000);
            assert_eq!(mp4.fps_x100, 2997);
            assert!(mp4.bitrate_kbps > 0);
        }

        let avi = results[&NodeId(5)];
        assert_eq!((avi.width, avi.height), (1280, 720));
        assert_eq!(avi.codec, MediaCodec::H264);
        assert_eq!(avi.duration_ms, 10_000);
        assert_eq!(avi.fps_x100, 2500);
    }
}
