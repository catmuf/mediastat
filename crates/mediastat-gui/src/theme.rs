//! Adaptive Dark & Light Theme Engine, Native Windows Font Loader, and WCAG Contrast Palette.
//!
//! Solves three classic `egui 0.31` desktop issues:
//! 1. Explicitly binds `Theme::Dark` and `Theme::Light` styles via `ctx.set_style_of(...)` and
//!    switches via `ctx.set_theme(...)` + `ViewportCommand::SetTheme(...)` + `request_discard`,
//!    preventing Windows' `ThemeChanged` event from overriding the user's choice and making theme
//!    switches instantaneous across the root window and every open native OS subwindow.
//! 2. Loads crisp native Windows `Segoe UI`, `Consolas`, and `Segoe UI Symbol` fonts (with graceful
//!    fallback to `egui`'s bundled fonts), eliminating thin glyphs and missing-symbol `□` boxes.
//! 3. Provides `UiPalette` with high-contrast WCAG AA/AAA semantic colors for BOTH Light and Dark
//!    modes plus automatic luminance adaptation for category/tier/badge accents.

use std::sync::Arc;

use egui::epaint::Shadow;
use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Stroke, Style,
    SystemTheme, TextStyle, Theme, Ui, Visuals,
};

const THEME_GEN_KEY: &str = "mediastat_theme_generation";

/// Install native Windows UI fonts (`Segoe UI`, `Consolas`, `Segoe UI Symbol`) with clean fallback
/// to `egui`'s bundled fonts so text is crisp and UI symbols render cleanly without `□` tofu boxes.
pub fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    #[cfg(target_os = "windows")]
    {
        let windir = std::env::var_os("WINDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        let font_dir = windir.join("Fonts");

        if let Ok(bytes) = std::fs::read(font_dir.join("segoeui.ttf")) {
            fonts
                .font_data
                .insert("segoe_ui".into(), Arc::new(FontData::from_owned(bytes)));
            if let Some(fam) = fonts.families.get_mut(&FontFamily::Proportional) {
                fam.insert(0, "segoe_ui".into());
            }
        }

        if let Ok(bytes) = std::fs::read(font_dir.join("consola.ttf")) {
            fonts
                .font_data
                .insert("consolas".into(), Arc::new(FontData::from_owned(bytes)));
            if let Some(fam) = fonts.families.get_mut(&FontFamily::Monospace) {
                fam.insert(0, "consolas".into());
            }
        }

        if let Ok(bytes) = std::fs::read(font_dir.join("seguisym.ttf")) {
            fonts
                .font_data
                .insert("segoe_sym".into(), Arc::new(FontData::from_owned(bytes)));
            for fam_key in [FontFamily::Proportional, FontFamily::Monospace] {
                if let Some(fam) = fonts.families.get_mut(&fam_key) {
                    let insert_pos = usize::from(!fam.is_empty());
                    fam.insert(insert_pos, "segoe_sym".into());
                }
            }
        }
    }

    ctx.set_fonts(fonts);
}

/// Build a cohesive, high-contrast `egui::Style` for Dark or Light mode with uniform button/control
/// heights and legible typography.
pub fn build_theme_style(dark: bool) -> Style {
    let mut style = Style {
        visuals: if dark {
            build_dark_visuals()
        } else {
            build_light_visuals()
        },
        ..Style::default()
    };

    // Crisp, readable font hierarchy (replaces egui's tiny 9px Small / 12.5px Body defaults)
    style.text_styles = [
        (TextStyle::Small, FontId::new(11.0, FontFamily::Proportional)),
        (TextStyle::Body, FontId::new(13.5, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(13.0, FontFamily::Proportional)),
        (TextStyle::Heading, FontId::new(17.5, FontFamily::Proportional)),
        (TextStyle::Monospace, FontId::new(12.5, FontFamily::Monospace)),
    ]
    .into();

    // Uniform spacing & interactive heights so buttons, combos, checkboxes, and tabs align cleanly
    style.spacing.item_spacing = egui::vec2(6.0, 5.0);
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    style.spacing.interact_size = egui::vec2(32.0, 24.0);
    style.spacing.window_margin = Margin::same(10);
    style.spacing.menu_margin = Margin::same(6);
    style.spacing.icon_width = 15.0;
    style.spacing.icon_spacing = 5.0;
    style.spacing.combo_width = 110.0;
    style.spacing.slider_width = 130.0;

    style
}

fn build_dark_visuals() -> Visuals {
    let mut v = Visuals::dark();
    v.dark_mode = true;
    v.panel_fill = Color32::from_rgb(20, 23, 30);
    v.window_fill = Color32::from_rgb(26, 30, 39);
    v.extreme_bg_color = Color32::from_rgb(14, 16, 22);
    v.faint_bg_color = Color32::from_rgb(28, 33, 43);
    v.code_bg_color = Color32::from_rgb(36, 42, 54);
    v.hyperlink_color = Color32::from_rgb(108, 186, 255);
    v.warn_fg_color = Color32::from_rgb(248, 196, 78);
    v.error_fg_color = Color32::from_rgb(248, 102, 102);

    v.window_corner_radius = CornerRadius::same(6);
    v.menu_corner_radius = CornerRadius::same(6);
    v.window_stroke = Stroke::new(1.0_f32, Color32::from_rgb(58, 67, 84));
    v.window_shadow = Shadow {
        offset: [0, 6],
        blur: 16,
        spread: 0,
        color: Color32::from_black_alpha(110),
    };

    v.selection.bg_fill = Color32::from_rgb(36, 98, 178);
    v.selection.stroke = Stroke::new(1.0_f32, Color32::from_rgb(185, 222, 255));

    // High-contrast text (>13:1 on #14171E) and crisp bordered widgets with zero hover expansion jitter
    v.widgets.noninteractive.weak_bg_fill = Color32::from_rgb(26, 30, 39);
    v.widgets.noninteractive.bg_fill = Color32::from_rgb(26, 30, 39);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(52, 60, 74));
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(226, 232, 240));
    v.widgets.noninteractive.corner_radius = CornerRadius::same(4);

    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(36, 42, 54);
    v.widgets.inactive.bg_fill = Color32::from_rgb(44, 52, 66);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(66, 76, 94));
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(236, 241, 248));
    v.widgets.inactive.corner_radius = CornerRadius::same(4);
    v.widgets.inactive.expansion = 0.0;

    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(48, 57, 73);
    v.widgets.hovered.bg_fill = Color32::from_rgb(56, 67, 86);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(96, 158, 236));
    v.widgets.hovered.fg_stroke = Stroke::new(1.2_f32, Color32::WHITE);
    v.widgets.hovered.corner_radius = CornerRadius::same(4);
    v.widgets.hovered.expansion = 0.0;

    v.widgets.active.weak_bg_fill = Color32::from_rgb(40, 92, 164);
    v.widgets.active.bg_fill = Color32::from_rgb(46, 108, 192);
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(130, 192, 255));
    v.widgets.active.fg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
    v.widgets.active.corner_radius = CornerRadius::same(4);
    v.widgets.active.expansion = 0.0;

    v.widgets.open.weak_bg_fill = Color32::from_rgb(44, 53, 68);
    v.widgets.open.bg_fill = Color32::from_rgb(32, 37, 48);
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(86, 148, 224));
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.open.corner_radius = CornerRadius::same(4);
    v.widgets.open.expansion = 0.0;

    v
}

fn build_light_visuals() -> Visuals {
    let mut v = Visuals::light();
    v.dark_mode = false;
    v.panel_fill = Color32::from_rgb(244, 246, 250);
    v.window_fill = Color32::from_rgb(255, 255, 255);
    v.extreme_bg_color = Color32::from_rgb(255, 255, 255);
    v.faint_bg_color = Color32::from_rgb(233, 238, 245);
    v.code_bg_color = Color32::from_rgb(226, 232, 240);
    v.hyperlink_color = Color32::from_rgb(14, 92, 186);
    v.warn_fg_color = Color32::from_rgb(168, 92, 0);
    v.error_fg_color = Color32::from_rgb(196, 36, 36);

    v.window_corner_radius = CornerRadius::same(6);
    v.menu_corner_radius = CornerRadius::same(6);
    v.window_stroke = Stroke::new(1.0_f32, Color32::from_rgb(194, 204, 218));
    v.window_shadow = Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: Color32::from_black_alpha(32),
    };

    v.selection.bg_fill = Color32::from_rgb(194, 223, 255);
    v.selection.stroke = Stroke::new(1.0_f32, Color32::from_rgb(15, 58, 122));

    // Crisp dark ink (>14:1 on #F4F6FA) and cleanly outlined buttons so nothing washes out on white
    v.widgets.noninteractive.weak_bg_fill = Color32::from_rgb(244, 246, 250);
    v.widgets.noninteractive.bg_fill = Color32::from_rgb(244, 246, 250);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(203, 213, 225));
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(24, 31, 43));
    v.widgets.noninteractive.corner_radius = CornerRadius::same(4);

    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(255, 255, 255);
    v.widgets.inactive.bg_fill = Color32::from_rgb(230, 236, 245);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(192, 203, 218));
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(24, 32, 46));
    v.widgets.inactive.corner_radius = CornerRadius::same(4);
    v.widgets.inactive.expansion = 0.0;

    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(233, 242, 255);
    v.widgets.hovered.bg_fill = Color32::from_rgb(218, 233, 252);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(37, 99, 235));
    v.widgets.hovered.fg_stroke = Stroke::new(1.2_f32, Color32::from_rgb(15, 23, 42));
    v.widgets.hovered.corner_radius = CornerRadius::same(4);
    v.widgets.hovered.expansion = 0.0;

    v.widgets.active.weak_bg_fill = Color32::from_rgb(206, 227, 255);
    v.widgets.active.bg_fill = Color32::from_rgb(186, 217, 254);
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(29, 78, 216));
    v.widgets.active.fg_stroke = Stroke::new(1.5_f32, Color32::from_rgb(15, 23, 42));
    v.widgets.active.corner_radius = CornerRadius::same(4);
    v.widgets.active.expansion = 0.0;

    v.widgets.open.weak_bg_fill = Color32::from_rgb(228, 239, 255);
    v.widgets.open.bg_fill = Color32::from_rgb(246, 249, 254);
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(59, 130, 246));
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(15, 23, 42));
    v.widgets.open.corner_radius = CornerRadius::same(4);
    v.widgets.open.expansion = 0.0;

    v
}

/// Apply Dark or Light mode + UI scale immediately across the entire app and every native OS window.
///
/// Always configures BOTH `Theme::Dark` and `Theme::Light` styles and locks `ThemePreference` via
/// `ctx.set_theme(...)` so Windows OS theme notifications can never silently override the setting.
pub fn apply_visual_theme(
    ctx: &egui::Context,
    dark: bool,
    scale_percent: u16,
    instant_discard: bool,
) {
    ctx.set_style_of(Theme::Dark, build_theme_style(true));
    ctx.set_style_of(Theme::Light, build_theme_style(false));
    ctx.set_theme(if dark { Theme::Dark } else { Theme::Light });

    let sys_theme = if dark {
        SystemTheme::Dark
    } else {
        SystemTheme::Light
    };
    ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::SetTheme(sys_theme));

    let factor = (scale_percent as f32 / 100.0).clamp(0.85, 2.0);
    ctx.set_zoom_factor(factor);

    // Bump theme generation counter so open native child viewports sync immediately
    let gen_id = egui::Id::new(THEME_GEN_KEY);
    let next_gen = ctx
        .data(|d| d.get_temp::<u64>(gen_id))
        .unwrap_or(0)
        .wrapping_add(1);
    ctx.data_mut(|d| d.insert_temp(gen_id, next_gen));

    if instant_discard {
        ctx.request_discard("theme changed");
    }
    ctx.request_repaint();
    ctx.request_repaint_of(egui::ViewportId::ROOT);
}

/// Read the current theme generation counter (used by `show_native_window` to sync child viewports).
pub fn current_theme_generation(ctx: &egui::Context) -> u64 {
    ctx.data(|d| d.get_temp::<u64>(egui::Id::new(THEME_GEN_KEY)))
        .unwrap_or(0)
}

/// Theme-adaptive high-contrast semantic palette for all views, badges, chips, and charts.
#[derive(Debug, Clone, Copy)]
pub struct UiPalette {
    pub dark: bool,
    pub info: Color32,
    pub accent: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub danger: Color32,
    pub purple: Color32,
    pub teal: Color32,
    pub hardlink: Color32,
    pub folder: Color32,
    pub bar_track: Color32,
    pub card_bg: Color32,
    pub card_hover: Color32,
    pub card_active: Color32,
    pub card_border: Color32,
    pub primary_btn_fill: Color32,
    pub primary_btn_text: Color32,
}

impl UiPalette {
    #[inline]
    pub fn of(ui: &Ui) -> Self {
        Self::from_dark(ui.visuals().dark_mode)
    }

    #[inline]
    pub fn from_dark(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                info: Color32::from_rgb(122, 196, 255),
                accent: Color32::from_rgb(92, 174, 255),
                success: Color32::from_rgb(76, 210, 130),
                warning: Color32::from_rgb(248, 194, 74),
                danger: Color32::from_rgb(248, 102, 102),
                purple: Color32::from_rgb(192, 142, 252),
                teal: Color32::from_rgb(92, 214, 196),
                hardlink: Color32::from_rgb(224, 176, 116),
                folder: Color32::from_rgb(242, 198, 86),
                bar_track: Color32::from_rgb(40, 46, 58),
                card_bg: Color32::from_rgb(30, 35, 45),
                card_hover: Color32::from_rgb(42, 50, 65),
                card_active: Color32::from_rgb(34, 72, 122),
                card_border: Color32::from_rgb(72, 82, 100),
                primary_btn_fill: Color32::from_rgb(38, 124, 214),
                primary_btn_text: Color32::WHITE,
            }
        } else {
            Self {
                dark: false,
                info: Color32::from_rgb(14, 92, 178),
                accent: Color32::from_rgb(22, 86, 196),
                success: Color32::from_rgb(15, 128, 66),
                warning: Color32::from_rgb(168, 92, 0),
                danger: Color32::from_rgb(196, 34, 34),
                purple: Color32::from_rgb(118, 44, 186),
                teal: Color32::from_rgb(12, 124, 116),
                hardlink: Color32::from_rgb(146, 84, 14),
                folder: Color32::from_rgb(184, 120, 0),
                bar_track: Color32::from_rgb(212, 220, 232),
                card_bg: Color32::from_rgb(248, 250, 253),
                card_hover: Color32::from_rgb(233, 242, 255),
                card_active: Color32::from_rgb(212, 232, 255),
                card_border: Color32::from_rgb(186, 198, 214),
                primary_btn_fill: Color32::from_rgb(28, 108, 200),
                primary_btn_text: Color32::WHITE,
            }
        }
    }

    /// Adapt any raw RGB accent (e.g. `FileCategory::accent_rgb()`, storage tier color, watcher
    /// action color) so it remains crisp and high-contrast against BOTH Light and Dark backgrounds.
    pub fn adapt_rgb(&self, rgb: [u8; 3]) -> Color32 {
        let [r, g, b] = rgb;
        let lum = 0.2126 * (r as f32) + 0.7152 * (g as f32) + 0.0722 * (b as f32);
        if self.dark {
            // Lift very dark colors so they remain legible on dark surfaces
            if lum < 95.0 {
                let lift = ((95.0 - lum) * 0.75).min(80.0);
                Color32::from_rgb(
                    (r as f32 + lift).min(245.0) as u8,
                    (g as f32 + lift).min(245.0) as u8,
                    (b as f32 + lift).min(245.0) as u8,
                )
            } else {
                Color32::from_rgb(r, g, b)
            }
        } else {
            // Deepen bright/pastel accents so they pass WCAG contrast on white/light surfaces
            if lum > 115.0 {
                let scale = (108.0 / lum).clamp(0.45, 0.85);
                Color32::from_rgb(
                    (r as f32 * scale) as u8,
                    (g as f32 * scale) as u8,
                    (b as f32 * scale) as u8,
                )
            } else {
                Color32::from_rgb(r, g, b)
            }
        }
    }

    #[inline]
    pub fn chip_fill(&self, accent: Color32) -> Color32 {
        let alpha = if self.dark { 28 } else { 22 };
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), alpha)
    }

    #[inline]
    pub fn chip_stroke(&self, accent: Color32) -> Stroke {
        let alpha = if self.dark { 125 } else { 110 };
        Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), alpha),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apply_visual_theme_switches_dark_and_light_immediately() {
        let ctx = egui::Context::default();
        apply_visual_theme(&ctx, false, 100, false);
        assert_eq!(ctx.theme(), Theme::Light);
        assert!(!ctx.style().visuals.dark_mode);

        apply_visual_theme(&ctx, true, 125, true);
        assert_eq!(ctx.theme(), Theme::Dark);
        assert!(ctx.style().visuals.dark_mode);
        assert!(ctx.will_discard() || current_theme_generation(&ctx) >= 2);
    }

    #[test]
    fn test_ui_palette_adapts_bright_accents_for_light_mode() {
        let light = UiPalette::from_dark(false);
        // Bright yellow [243, 180, 52] must be darkened substantially for white backgrounds
        let adapted = light.adapt_rgb([243, 180, 52]);
        let lum = 0.2126 * adapted.r() as f32
            + 0.7152 * adapted.g() as f32
            + 0.0722 * adapted.b() as f32;
        assert!(lum < 120.0, "Light mode adapted yellow too bright: lum={lum}");
    }
}
