//! Compact in-memory media metadata for videos and images (zero external DB, zero `.mstat` bloat).

use serde::{Deserialize, Serialize};

use crate::i18n::{active_language, t_for};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MediaKind {
    Video,
    Image,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum MediaCodec {
    #[default]
    Unknown,
    // Video codecs
    H264,
    Hevc,
    Av1,
    Vp9,
    Vp8,
    ProRes,
    Mpeg4,
    Mpeg2,
    Mpeg1,
    Mjpeg,
    Wmv,
    Theora,
    Dnxhd,
    H263,
    VideoOther,
    // Image formats / codecs
    Jpeg,
    Png,
    WebP,
    Tiff,
    Bmp,
    Gif,
    Heic,
    Avif,
    Psd,
    Raw,
    Tga,
    Ico,
    Jxl,
    Svg,
    ImageOther,
}

impl MediaCodec {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "—",
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
            Self::Vp9 => "VP9",
            Self::Vp8 => "VP8",
            Self::ProRes => "ProRes",
            Self::Mpeg4 => "MPEG-4",
            Self::Mpeg2 => "MPEG-2",
            Self::Mpeg1 => "MPEG-1",
            Self::Mjpeg => "MJPEG",
            Self::Wmv => "WMV",
            Self::Theora => "Theora",
            Self::Dnxhd => "DNxHD",
            Self::H263 => "H.263",
            Self::VideoOther => "Video",
            Self::Jpeg => "JPEG",
            Self::Png => "PNG",
            Self::WebP => "WebP",
            Self::Tiff => "TIFF",
            Self::Bmp => "BMP",
            Self::Gif => "GIF",
            Self::Heic => "HEIC",
            Self::Avif => "AVIF",
            Self::Psd => "PSD",
            Self::Raw => "RAW",
            Self::Tga => "TGA",
            Self::Ico => "ICO",
            Self::Jxl => "JXL",
            Self::Svg => "SVG",
            Self::ImageOther => "Img",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ColorSpace {
    #[default]
    Unknown,
    Rgb,
    Rgba,
    Cmyk,
    Gray,
    GrayAlpha,
    Yuv,
    Indexed,
    Lab,
}

impl ColorSpace {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Unknown => "",
            Self::Rgb => "RGB",
            Self::Rgba => "RGBA",
            Self::Cmyk => "CMYK",
            Self::Gray => "Gray",
            Self::GrayAlpha => "GrayA",
            Self::Yuv => "YUV",
            Self::Indexed => "Idx",
            Self::Lab => "Lab",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum MediaOrientation {
    #[default]
    Unknown,
    Landscape,
    Portrait,
    Square,
}

impl MediaOrientation {
    pub fn label(self) -> &'static str {
        let lang = active_language();
        match self {
            Self::Unknown => "—",
            Self::Landscape => t_for(lang, "Horizontal", "Landscape"),
            Self::Portrait => t_for(lang, "Vertical", "Portrait"),
            Self::Square => t_for(lang, "Cuadrada", "Square"),
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Unknown => "",
            Self::Landscape => "↔",
            Self::Portrait => "↕",
            Self::Square => "◻",
        }
    }
}

/// Compact metadata extracted on-demand from a video or image header (~28 bytes, `Copy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaMeta {
    pub kind: MediaKind,
    pub width: u32,
    pub height: u32,
    /// Video duration in milliseconds (`0` for images or unknown).
    pub duration_ms: u32,
    /// Video frames per second multiplied by 100 (e.g., `2997` = `29.97 fps`, `0` for images).
    pub fps_x100: u32,
    /// Video overall bitrate in kbps (e.g., `12400` = `12.4 Mbps`, `0` for images).
    pub bitrate_kbps: u32,
    pub codec: MediaCodec,
    /// Bits per color channel (`8`, `10`, `12`, `16`, `32`, or `0` if unknown).
    pub bits_per_channel: u8,
    pub color_space: ColorSpace,
    pub orientation: MediaOrientation,
}

impl MediaMeta {
    #[inline]
    pub fn pixels(&self) -> u64 {
        (self.width as u64).saturating_mul(self.height as u64)
    }

    #[inline]
    pub fn megapixels(&self) -> f64 {
        self.pixels() as f64 / 1_000_000.0
    }

    #[inline]
    pub fn effective_orientation(&self) -> MediaOrientation {
        if self.orientation != MediaOrientation::Unknown {
            return self.orientation;
        }
        if self.width == 0 || self.height == 0 {
            MediaOrientation::Unknown
        } else if self.width > self.height {
            MediaOrientation::Landscape
        } else if self.height > self.width {
            MediaOrientation::Portrait
        } else {
            MediaOrientation::Square
        }
    }

    pub fn resolution_string(&self) -> String {
        if self.width > 0 && self.height > 0 {
            format!("{}×{}", self.width, self.height)
        } else {
            "—".to_string()
        }
    }

    /// Standard resolution tier based on the long/short edge (works for landscape & portrait).
    pub fn resolution_tier(&self) -> &'static str {
        let short = self.width.min(self.height);
        let long = self.width.max(self.height);
        if long == 0 {
            ""
        } else if long >= 7680 || short >= 4320 {
            "8K"
        } else if long >= 3840 || short >= 2160 {
            "4K"
        } else if long >= 2560 || short >= 1440 {
            "1440p"
        } else if long >= 1920 || short >= 1080 {
            "1080p"
        } else if long >= 1280 || short >= 720 {
            "720p"
        } else {
            "<720p"
        }
    }

    /// Compact aspect ratio label for common video & photo proportions.
    pub fn aspect_ratio_label(&self) -> &'static str {
        if self.width == 0 || self.height == 0 {
            return "";
        }
        let r = self.width as f64 / self.height as f64;
        const RATIOS: &[(f64, &str)] = &[
            (1.0, "1:1"),
            (4.0 / 3.0, "4:3"),
            (3.0 / 4.0, "3:4"),
            (3.0 / 2.0, "3:2"),
            (2.0 / 3.0, "2:3"),
            (16.0 / 9.0, "16:9"),
            (9.0 / 16.0, "9:16"),
            (16.0 / 10.0, "16:10"),
            (10.0 / 16.0, "10:16"),
            (21.0 / 9.0, "21:9"),
            (5.0 / 4.0, "5:4"),
            (4.0 / 5.0, "4:5"),
        ];
        for &(target, label) in RATIOS {
            if (r - target).abs() / target < 0.035 {
                return label;
            }
        }
        ""
    }

    /// Compact combined Codec / Color cell text:
    /// - Video: `"HEVC 10b"`, `"H.264"`, `"ProRes 10b"`
    /// - Image: `"JPEG · RGB 8b"`, `"PNG · RGBA 8b"`, `"TIFF · CMYK 16b"`
    pub fn codec_color_summary(&self) -> String {
        let codec_lbl = self.codec.label();
        let cs = self.color_space.short_label();
        match self.kind {
            MediaKind::Video => {
                if self.bits_per_channel >= 10 {
                    format!("{codec_lbl} {}b", self.bits_per_channel)
                } else {
                    codec_lbl.to_string()
                }
            }
            MediaKind::Image => match (!cs.is_empty(), self.bits_per_channel > 0) {
                (true, true) => format!("{codec_lbl} · {cs} {}b", self.bits_per_channel),
                (true, false) => format!("{codec_lbl} · {cs}"),
                (false, true) => format!("{codec_lbl} · {}b", self.bits_per_channel),
                (false, false) => codec_lbl.to_string(),
            },
        }
    }

    /// Compact MP / Aspect / Orientation cell text:
    /// - Image: `"24.0 MP · 3:2 ↔"`, `"12.2 MP ↕"`
    /// - Video: `"16:9 ↔"`, `"9:16 ↕"`
    pub fn mp_orientation_summary(&self) -> String {
        let orient = self.effective_orientation();
        let icon = orient.icon();
        let ar = self.aspect_ratio_label();
        match self.kind {
            MediaKind::Image => {
                let mp = self.megapixels();
                if mp <= 0.0 {
                    return "—".to_string();
                }
                let mp_str = if mp >= 10.0 {
                    format!("{mp:.1} MP")
                } else if mp >= 0.1 {
                    format!("{mp:.2} MP")
                } else {
                    format!("{:.0} KP", self.pixels() as f64 / 1000.0)
                };
                match (!ar.is_empty(), !icon.is_empty()) {
                    (true, true) => format!("{mp_str} · {ar} {icon}"),
                    (true, false) => format!("{mp_str} · {ar}"),
                    (false, true) => format!("{mp_str} {icon}"),
                    (false, false) => mp_str,
                }
            }
            MediaKind::Video => match (!ar.is_empty(), !icon.is_empty()) {
                (true, true) => format!("{ar} {icon}"),
                (true, false) => ar.to_string(),
                (false, true) => format!("{} {icon}", orient.label()),
                (false, false) => "—".to_string(),
            },
        }
    }
}

pub fn format_duration_ms(ms: u32) -> String {
    if ms == 0 {
        return "—".to_string();
    }
    let total_secs = ms / 1000;
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else if total_secs > 0 {
        format!("{m:02}:{s:02}")
    } else {
        format!("0.{:01}s", (ms / 100).max(1))
    }
}

pub fn format_fps_x100(fps_x100: u32) -> String {
    if fps_x100 == 0 {
        return "—".to_string();
    }
    if fps_x100.is_multiple_of(100) {
        format!("{}", fps_x100 / 100)
    } else {
        format!("{:.2}", fps_x100 as f64 / 100.0)
    }
}

pub fn format_bitrate_kbps(kbps: u32) -> String {
    if kbps == 0 {
        return "—".to_string();
    }
    if kbps >= 1000 {
        format!("{:.1} Mbps", kbps as f64 / 1000.0)
    } else {
        format!("{kbps} kbps")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_media_meta_formatting_and_helpers() {
        let vid = MediaMeta {
            kind: MediaKind::Video,
            width: 3840,
            height: 2160,
            duration_ms: 3_725_000,
            fps_x100: 2997,
            bitrate_kbps: 24_500,
            codec: MediaCodec::Hevc,
            bits_per_channel: 10,
            color_space: ColorSpace::Yuv,
            orientation: MediaOrientation::Landscape,
        };
        assert_eq!(vid.resolution_string(), "3840×2160");
        assert_eq!(vid.resolution_tier(), "4K");
        assert_eq!(vid.aspect_ratio_label(), "16:9");
        assert_eq!(vid.codec_color_summary(), "HEVC 10b");
        assert_eq!(vid.mp_orientation_summary(), "16:9 ↔");
        assert_eq!(format_duration_ms(vid.duration_ms), "1:02:05");
        assert_eq!(format_fps_x100(vid.fps_x100), "29.97");
        assert_eq!(format_bitrate_kbps(vid.bitrate_kbps), "24.5 Mbps");

        let img = MediaMeta {
            kind: MediaKind::Image,
            width: 6000,
            height: 4000,
            duration_ms: 0,
            fps_x100: 0,
            bitrate_kbps: 0,
            codec: MediaCodec::Jpeg,
            bits_per_channel: 8,
            color_space: ColorSpace::Rgb,
            orientation: MediaOrientation::Unknown,
        };
        assert_eq!(img.effective_orientation(), MediaOrientation::Landscape);
        assert_eq!(img.codec_color_summary(), "JPEG · RGB 8b");
        assert_eq!(img.mp_orientation_summary(), "24.0 MP · 3:2 ↔");
        assert_eq!(format_duration_ms(0), "—");
    }
}
