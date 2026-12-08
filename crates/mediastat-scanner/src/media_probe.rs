//! On-demand, header-only technical metadata prober for Videos and Images.
//!
//! Design goals:
//! - **Zero impact on initial disk scans** (invoked strictly on demand for Search / Inspector / Export).
//! - **Anti-cloud-hydration**: skips `OFFLINE_CLOUD` placeholders without opening them.
//! - **Header-only reads** (typically 4–128 KiB via `Seek`, never decoding video frames or image pixels),
//!   making probing fast even over NAS / SMB network shares.
//! - **100% native pure-Rust container parsers** for MP4/MOV/M4V/3GP (ISO BMFF), MKV/WebM (EBML),
//!   AVI (RIFF), PNG/JPEG/BMP/WebP/GIF/TIFF/TGA (`image` crate header decoder), EXIF/DPI, PSD,
//!   SVG, and HEIC/AVIF (`ispe`), plus optional `ffprobe` fallback for exotic formats (`.mxf`, `.mts`, `.wmv`, `.mpg`).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use image::{ColorType, ImageDecoder, ImageReader};
use mediastat_core::{media_kind_for_extension, MediaKind, MediaMeta};

const MAX_MOOV_BYTES: u64 = 8 * 1024 * 1024;
const MAX_MKV_HEADER_BYTES: usize = 256 * 1024;
const MAX_AVI_HEADER_BYTES: usize = 64 * 1024;
const MAX_EXIF_SCAN_BYTES: usize = 128 * 1024;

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
        MediaKind::Image => probe_image(path, ext_lower),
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

fn probe_image(path: &Path, ext_lower: &str) -> Option<MediaMeta> {
    match ext_lower {
        "psd" | "psb" => return probe_psd(path),
        "svg" => return probe_svg(path),
        "heic" | "heif" | "hif" | "heics" | "avif" | "avifs" | "cr3" => {
            if let Some(m) = probe_isobmff_image(path, ext_lower) {
                return Some(m);
            }
        }
        _ => {}
    }

    // Standard raster formats via `image` crate header-only decoder (zero pixel decoding!)
    if let Ok(reader) = ImageReader::open(path) {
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
                    if let Some(exif) = parse_exif_from_file(path) {
                        if matches!(exif.orientation, Some(5..=8)) {
                            std::mem::swap(&mut width, &mut height);
                        }
                        dpi = exif.dpi;
                        camera_model = exif.camera_model;
                        date_taken = exif.date_taken;
                    }
                } else if ext_lower == "png" || ext_lower == "apng" {
                    dpi = parse_png_dpi(path);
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

    // Fallback for TIFF-based Camera RAWs (CR2, NEF, ARW, DNG, ORF, RW2, PEF, SRW...)
    if let Some(exif) = parse_exif_from_file(path) {
        if let (Some(mut w), Some(mut h)) = (exif.width, exif.height) {
            if matches!(exif.orientation, Some(5..=8)) {
                std::mem::swap(&mut w, &mut h);
            }
            return Some(MediaMeta {
                kind: MediaKind::Image,
                width: w,
                height: h,
                duration_secs: None,
                fps: None,
                bitrate_kbps: None,
                codec_or_color: format!("RAW ({})", ext_lower.to_ascii_uppercase()),
                audio_codec: None,
                bit_depth: exif.bit_depth,
                dpi: exif.dpi,
                camera_model: exif.camera_model,
                date_taken: exif.date_taken,
            });
        }
    }

    None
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
    let mut pos: u64 = 0;
    let mut moov_buf: Option<Vec<u8>> = None;

    // Walk top-level boxes, seeking past `mdat` without reading payload bytes
    let mut hdr = [0u8; 16];
    for _ in 0..256 {
        if pos + 8 > file_size {
            break;
        }
        f.seek(SeekFrom::Start(pos)).ok()?;
        let n = f.read(&mut hdr[..8]).ok()?;
        if n < 8 {
            break;
        }
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let fourcc = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, header_len) = if size32 == 1 {
            if f.read_exact(&mut hdr[8..16]).is_err() {
                break;
            }
            let sz64 = u64::from_be_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ]);
            (sz64, 16u64)
        } else if size32 == 0 {
            (file_size.saturating_sub(pos), 8u64)
        } else {
            (size32, 8u64)
        };
        if box_size < header_len {
            break;
        }
        if &fourcc == b"moov" {
            let payload_len = box_size - header_len;
            if payload_len > 0 && payload_len <= MAX_MOOV_BYTES {
                let mut buf = vec![0u8; payload_len as usize];
                if f.read_exact(&mut buf).is_ok() {
                    moov_buf = Some(buf);
                }
            }
            break;
        }
        pos = pos.saturating_add(box_size);
    }

    let moov = moov_buf?;
    parse_mp4_moov(&moov, file_size)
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

    let vt = video_track?;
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

fn parse_mp4_trak(trak: &[u8]) -> Mp4TrackInfo {
    let mut info = Mp4TrackInfo::default();
    let mut stts_samples: u64 = 0;
    let mut stts_delta: u64 = 0;

    for (fourcc, body) in iter_bmff_boxes(trak) {
        if &fourcc == b"tkhd" && !body.is_empty() {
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
        } else if &fourcc == b"mdia" {
            for (m_cc, m_body) in iter_bmff_boxes(body) {
                if &m_cc == b"mdhd" && !m_body.is_empty() {
                    let ver = m_body[0];
                    if ver == 0 && m_body.len() >= 20 {
                        info.mdhd_timescale =
                            u32::from_be_bytes([m_body[12], m_body[13], m_body[14], m_body[15]]);
                        info.mdhd_duration = u32::from_be_bytes([
                            m_body[16], m_body[17], m_body[18], m_body[19],
                        ]) as u64;
                    } else if ver == 1 && m_body.len() >= 32 {
                        info.mdhd_timescale =
                            u32::from_be_bytes([m_body[20], m_body[21], m_body[22], m_body[23]]);
                        info.mdhd_duration = u64::from_be_bytes([
                            m_body[24], m_body[25], m_body[26], m_body[27], m_body[28],
                            m_body[29], m_body[30], m_body[31],
                        ]);
                    }
                } else if &m_cc == b"hdlr" && m_body.len() >= 12 {
                    let handler = &m_body[8..12];
                    if handler == b"vide" {
                        info.is_video = true;
                    } else if handler == b"soun" {
                        info.is_audio = true;
                    }
                } else if &m_cc == b"minf" {
                    for (minf_cc, minf_body) in iter_bmff_boxes(m_body) {
                        if &minf_cc == b"stbl" {
                            for (st_cc, st_body) in iter_bmff_boxes(minf_body) {
                                if &st_cc == b"stsd" && st_body.len() >= 16 {
                                    let entry = &st_body[8..];
                                    if entry.len() >= 8 {
                                        let cc = [entry[4], entry[5], entry[6], entry[7]];
                                        info.codec = map_mp4_fourcc(&cc);
                                        if entry.len() >= 36 {
                                            let w = u16::from_be_bytes([entry[32], entry[33]]) as u32;
                                            let h = u16::from_be_bytes([entry[34], entry[35]]) as u32;
                                            if (16..=32768).contains(&w) && (16..=32768).contains(&h)
                                            {
                                                info.stsd_w = w;
                                                info.stsd_h = h;
                                            }
                                        }
                                    }
                                } else if &st_cc == b"stts" && st_body.len() >= 8 {
                                    let count = u32::from_be_bytes([
                                        st_body[4], st_body[5], st_body[6], st_body[7],
                                    ]) as usize;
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
                                        stts_samples = stts_samples.saturating_add(sc);
                                        stts_delta =
                                            stts_delta.saturating_add(sc.saturating_mul(sd));
                                    }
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
    let to_read = (file_size as usize).min(MAX_MKV_HEADER_BYTES);
    let mut buf = vec![0u8; to_read];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    parse_mkv_bytes(&buf, file_size)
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
    let mut buf = vec![0u8; to_read];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    parse_avi_bytes(&buf, file_size)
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
    orientation: Option<u16>,
    dpi: Option<u32>,
    camera_model: Option<String>,
    date_taken: Option<String>,
}

fn parse_exif_from_file(path: &Path) -> Option<ExifHeaderData> {
    let mut f = File::open(path).ok()?;
    let mut buf = vec![0u8; MAX_EXIF_SCAN_BYTES];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    parse_exif_bytes(&buf)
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
            0x0102 => out.bit_depth = read_uint(typ, val_off).map(|v| v as u8),
            0x010F => make = read_ascii(cnt, val_off),
            0x0110 => model = read_ascii(cnt, val_off),
            0x0112 => out.orientation = read_uint(typ, val_off).map(|v| v as u16),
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

fn parse_png_dpi(path: &Path) -> Option<u32> {
    let mut f = File::open(path).ok()?;
    let mut buf = [0u8; 4096];
    let n = f.read(&mut buf).ok()?;
    if n < 33 || &buf[0..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut pos = 8usize;
    while pos + 12 <= n {
        let len = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        let cc = &buf[pos + 4..pos + 8];
        if cc == b"IDAT" || cc == b"IEND" {
            break;
        }
        if cc == b"pHYs" && len == 9 && pos + 8 + 9 <= n {
            let ppu_x = u32::from_be_bytes([
                buf[pos + 8],
                buf[pos + 9],
                buf[pos + 10],
                buf[pos + 11],
            ]);
            let unit = buf[pos + 16];
            if unit == 1 && ppu_x > 0 {
                // pixels per meter -> DPI
                return Some(((ppu_x as f64) * 0.0254).round() as u32);
            }
            return None;
        }
        pos = pos.saturating_add(12 + len);
    }
    None
}

fn probe_psd(path: &Path) -> Option<MediaMeta> {
    let mut f = File::open(path).ok()?;
    let mut hdr = [0u8; 26];
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..4] != b"8BPS" {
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

fn probe_svg(path: &Path) -> Option<MediaMeta> {
    let mut f = File::open(path).ok()?;
    let mut buf = [0u8; 8192];
    let n = f.read(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf[..n]);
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

fn probe_isobmff_image(path: &Path, ext_lower: &str) -> Option<MediaMeta> {
    let mut f = File::open(path).ok()?;
    let mut buf = vec![0u8; 65_536];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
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
}
