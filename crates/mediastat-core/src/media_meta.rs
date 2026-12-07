use serde::{Deserialize, Serialize};

use crate::categories::{is_known_image_ext, is_known_video_ext};
use crate::i18n::t;

/// High-level media kind for on-demand technical metadata probing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MediaKind {
    Video,
    Image,
}

/// Orientation classification for images and videos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MediaOrientation {
    #[default]
    Any,
    Landscape,
    Portrait,
    Square,
}

impl MediaOrientation {
    pub const ALL: [Self; 4] = [Self::Any, Self::Landscape, Self::Portrait, Self::Square];

    pub fn label(self) -> &'static str {
        match self {
            Self::Any => t("Cualquiera", "Any"),
            Self::Landscape => t("Horizontal ▭", "Landscape ▭"),
            Self::Portrait => t("Vertical ▯", "Portrait ▯"),
            Self::Square => t("Cuadrada □", "Square □"),
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Any => t("Orient.", "Orient."),
            Self::Landscape => t("Horiz. ▭", "Land. ▭"),
            Self::Portrait => t("Vert. ▯", "Port. ▯"),
            Self::Square => t("Cuad. □", "Sq. □"),
        }
    }

    pub fn matches_dims(self, width: u32, height: u32) -> bool {
        if self == Self::Any {
            return true;
        }
        if width == 0 || height == 0 {
            return false;
        }
        match self {
            Self::Any => true,
            Self::Landscape => width > height,
            Self::Portrait => height > width,
            Self::Square => width == height,
        }
    }
}

/// Resolution tier presets spanning SD through 8K+ (orientation-agnostic via long/short edge).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ResolutionTier {
    #[default]
    Any,
    SdBelow720p,
    Hd720p,
    FullHd1080p,
    Qhd1440p,
    Uhd4k,
    Res5k6k,
    Uhd8k,
}

impl ResolutionTier {
    pub const ALL: [Self; 8] = [
        Self::Any,
        Self::SdBelow720p,
        Self::Hd720p,
        Self::FullHd1080p,
        Self::Qhd1440p,
        Self::Uhd4k,
        Self::Res5k6k,
        Self::Uhd8k,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Any => t("Resolución: Cualquiera", "Resolution: Any"),
            Self::SdBelow720p => t("SD (< 720p)", "SD (< 720p)"),
            Self::Hd720p => "HD 720p+ (≥ 1280×720)",
            Self::FullHd1080p => "Full HD 1080p+ (≥ 1920×1080)",
            Self::Qhd1440p => "2K / QHD 1440p+ (≥ 2560×1440)",
            Self::Uhd4k => "4K UHD/DCI+ (≥ 3840×2160)",
            Self::Res5k6k => "5K / 6K+ (≥ 5120×2880)",
            Self::Uhd8k => "8K+ (≥ 7680×4320)",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Any => t("Cualq.", "Any"),
            Self::SdBelow720p => "<720p",
            Self::Hd720p => "720p+",
            Self::FullHd1080p => "1080p+",
            Self::Qhd1440p => "2K+",
            Self::Uhd4k => "4K+",
            Self::Res5k6k => "5K/6K+",
            Self::Uhd8k => "8K+",
        }
    }

    /// Evaluate whether `(width, height)` satisfies this preset (handles both horizontal and vertical media,
    /// as well as cinema/ultrawide aspect ratios via long edge).
    pub fn matches_dims(self, width: u32, height: u32) -> bool {
        if self == Self::Any {
            return true;
        }
        if width == 0 || height == 0 {
            return false;
        }
        let long = width.max(height);
        let short = width.min(height);
        match self {
            Self::Any => true,
            Self::SdBelow720p => long < 1280 && short < 720,
            Self::Hd720p => long >= 1280 || short >= 720,
            Self::FullHd1080p => long >= 1920 || short >= 1080,
            Self::Qhd1440p => long >= 2560 || short >= 1440,
            Self::Uhd4k => long >= 3840 || short >= 2160,
            Self::Res5k6k => long >= 5120 || short >= 2880,
            Self::Uhd8k => long >= 7680 || short >= 4320,
        }
    }
}

/// On-demand technical metadata extracted from a video or image file header.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaMeta {
    pub kind: MediaKind,
    pub width: u32,
    pub height: u32,
    /// Video duration in seconds (`None` for still images).
    pub duration_secs: Option<f64>,
    /// Video frames per second (`None` for still images).
    pub fps: Option<f32>,
    /// Video or overall bitrate in kbps (`None` for still images).
    pub bitrate_kbps: Option<u32>,
    /// Video codec (e.g. `"H.264"`, `"HEVC"`, `"ProRes"`) or image color format (e.g. `"RGB 8b"`, `"RGBA 8b"`, `"RGB 16b"`).
    pub codec_or_color: String,
    /// Optional audio codec summary for videos (e.g. `"AAC"`, `"PCM"`, `"Opus"`).
    pub audio_codec: Option<String>,
    /// Bits per pixel / sample depth for images (e.g. `8`, `16`, `24`, `32`).
    pub bit_depth: Option<u8>,
    /// Horizontal DPI for images when available in EXIF/JFIF/PNG metadata.
    pub dpi: Option<u32>,
    /// EXIF camera make & model (e.g. `"DJI FC8482"`, `"Canon EOS R5"`).
    pub camera_model: Option<String>,
    /// EXIF original capture date (e.g. `"2025-09-26 14:32"`).
    pub date_taken: Option<String>,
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
    pub fn orientation(&self) -> MediaOrientation {
        if self.width == 0 || self.height == 0 {
            MediaOrientation::Any
        } else if self.width > self.height {
            MediaOrientation::Landscape
        } else if self.height > self.width {
            MediaOrientation::Portrait
        } else {
            MediaOrientation::Square
        }
    }
}

/// Classify whether a lowercase file extension (without leading dot) can be probed for video or image metadata.
#[inline]
pub fn media_kind_for_extension(ext_lower: &str) -> Option<MediaKind> {
    if ext_lower.is_empty() {
        return None;
    }
    if is_known_video_ext(ext_lower) {
        Some(MediaKind::Video)
    } else if is_known_image_ext(ext_lower) || matches!(ext_lower, "svg" | "psd" | "psb") {
        Some(MediaKind::Image)
    } else {
        None
    }
}

/// Short resolution badge for video dimensions (orientation-agnostic).
pub fn resolution_badge(width: u32, height: u32) -> Option<&'static str> {
    if width == 0 || height == 0 {
        return None;
    }
    let long = width.max(height);
    let short = width.min(height);
    if long >= 7680 || short >= 4320 {
        Some("8K")
    } else if long >= 5760 || short >= 3240 {
        Some("6K")
    } else if long >= 5120 || short >= 2880 {
        Some("5K")
    } else if long >= 3840 || short >= 2160 {
        Some("4K")
    } else if long >= 2560 || short >= 1440 {
        Some("2K")
    } else if long >= 1920 || short >= 1080 {
        Some("1080p")
    } else if long >= 1280 || short >= 720 {
        Some("720p")
    } else if short >= 480 {
        Some("480p")
    } else {
        Some("SD")
    }
}

/// Format resolution cleanly: e.g. `"3840×2160 (4K)"` for videos, `"6000×4000"` for images.
pub fn format_resolution(width: u32, height: u32, with_video_badge: bool) -> String {
    if width == 0 || height == 0 {
        return "—".to_string();
    }
    if with_video_badge {
        if let Some(badge) = resolution_badge(width, height) {
            return format!("{width}×{height} ({badge})");
        }
    }
    format!("{width}×{height}")
}

/// Format duration in seconds as `HH:MM:SS` or `MM:SS` (or `0.Xs` for sub-second clips).
pub fn format_duration(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "—".to_string();
    }
    if secs < 1.0 {
        return format!("{secs:.1}s");
    }
    let total = secs.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Format frame rate cleanly (e.g. `"29.97"`, `"60"`, `"23.98"`).
pub fn format_fps(fps: f32) -> String {
    if !fps.is_finite() || fps <= 0.0 {
        return "—".to_string();
    }
    let rounded = fps.round();
    if (fps - rounded).abs() < 0.01 {
        format!("{rounded:.0} fps")
    } else {
        format!("{fps:.2} fps")
    }
}

/// Format bitrate in kbps as `"45.2 Mbps"` or `"850 kbps"`.
pub fn format_bitrate_kbps(kbps: u32) -> String {
    if kbps == 0 {
        return "—".to_string();
    }
    if kbps >= 1_000 {
        let mbps = kbps as f64 / 1_000.0;
        if mbps >= 100.0 {
            format!("{mbps:.0} Mbps")
        } else {
            format!("{mbps:.1} Mbps")
        }
    } else {
        format!("{kbps} kbps")
    }
}

/// Format image megapixels (e.g. `"24.0 MP"`, `"0.92 MP"`).
pub fn format_megapixels(width: u32, height: u32) -> String {
    if width == 0 || height == 0 {
        return "—".to_string();
    }
    let mp = (width as f64 * height as f64) / 1_000_000.0;
    if mp >= 10.0 {
        format!("{mp:.1} MP")
    } else {
        format!("{mp:.2} MP")
    }
}

/// Format simplified aspect ratio + orientation symbol (e.g. `"16:9 ▭"`, `"9:16 ▯"`, `"1:1 □"`).
pub fn format_aspect_ratio(width: u32, height: u32) -> String {
    if width == 0 || height == 0 {
        return "—".to_string();
    }
    let glyph = if width > height {
        "▭"
    } else if height > width {
        "▯"
    } else {
        "□"
    };
    let ratio = width as f64 / height as f64;
    let common: &[(&str, f64)] = &[
        ("1:1", 1.0),
        ("4:3", 4.0 / 3.0),
        ("3:4", 3.0 / 4.0),
        ("3:2", 3.0 / 2.0),
        ("2:3", 2.0 / 3.0),
        ("16:9", 16.0 / 9.0),
        ("9:16", 9.0 / 16.0),
        ("16:10", 16.0 / 10.0),
        ("21:9", 21.0 / 9.0),
        ("5:4", 5.0 / 4.0),
        ("4:5", 4.0 / 5.0),
        ("2:1", 2.0),
    ];
    for &(label, target) in common {
        if ((ratio - target) / target).abs() < 0.025 {
            return format!("{label} {glyph}");
        }
    }
    let g = gcd_u32(width, height).max(1);
    let rw = width / g;
    let rh = height / g;
    if rw <= 32 && rh <= 32 {
        format!("{rw}:{rh} {glyph}")
    } else if width >= height {
        format!("{ratio:.2}:1 {glyph}")
    } else {
        format!("1:{:.2} {glyph}", height as f64 / width as f64)
    }
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_media_formatters_and_resolution_tiers() {
        assert_eq!(format_duration(0.0), "—");
        assert_eq!(format_duration(0.6), "0.6s");
        assert_eq!(format_duration(222.0), "03:42");
        assert_eq!(format_duration(5_055.0), "1:24:15");

        assert_eq!(format_resolution(3840, 2160, true), "3840×2160 (4K)");
        assert_eq!(format_resolution(1080, 1920, true), "1080×1920 (1080p)");
        assert_eq!(format_resolution(6000, 4000, false), "6000×4000");

        assert_eq!(format_fps(29.97), "29.97 fps");
        assert_eq!(format_fps(60.0), "60 fps");

        assert_eq!(format_bitrate_kbps(850), "850 kbps");
        assert_eq!(format_bitrate_kbps(45_200), "45.2 Mbps");
        assert_eq!(format_bitrate_kbps(125_000), "125 Mbps");

        assert_eq!(format_megapixels(6000, 4000), "24.0 MP");
        assert_eq!(format_aspect_ratio(1920, 1080), "16:9 ▭");
        assert_eq!(format_aspect_ratio(1080, 1920), "9:16 ▯");
        assert_eq!(format_aspect_ratio(1024, 1024), "1:1 □");

        // Orientation-agnostic resolution tiers
        assert!(ResolutionTier::FullHd1080p.matches_dims(1080, 1920));
        assert!(ResolutionTier::Uhd4k.matches_dims(4096, 2160));
        assert!(ResolutionTier::Res5k6k.matches_dims(5472, 3648));
        assert!(!ResolutionTier::Uhd4k.matches_dims(1920, 1080));
        assert!(ResolutionTier::SdBelow720p.matches_dims(640, 480));
    }
}
