//! Interactive Radial Sunburst Visualization (exact quad-strip Mesh geometry,
//! dynamic center hub, ancestor-chain highlighting, and adaptive breakdown list).

use std::f32::consts::{FRAC_PI_2, TAU};

use ahash::AHashSet;
use egui::epaint::{Mesh, Vertex};
use egui::{Color32, Pos2, Rect, RichText, Shape, Stroke, Ui};
use mediastat_core::{
    apply_saturation, blend_rgb, format_bytes, format_count, free_space_color, is_light_rgb, t,
    unknown_space_color, AppSettings, FileCategory, NodeFlags, NodeId, ScanTree, SizeMetric,
    TreemapOptions, VizColorMode, WINDIRSTAT_FOLDER_BRANCH_8,
};

use crate::selection::{show_node_actions_menu, NodeAction, SelectionState};
use crate::theme::UiPalette;
use crate::treemap::{pick_node_color, SpecialTile};

/// A laid-out ring sector in the Radial Sunburst.
/// Angles are measured clockwise starting from 12 o'clock (`0.0..=TAU`),
/// and converted to screen radians via `angle - FRAC_PI_2`.
#[derive(Debug, Clone, Copy)]
pub struct SunburstArc {
    pub depth: u8,
    pub angle0: f32,
    pub angle1: f32,
    pub item: SunburstItem,
    pub parent_dir: NodeId,
    pub bytes: u64,
    pub rgb: [u8; 3],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SunburstItem {
    Tile(SpecialTile),
    Others { count: usize },
}

pub enum VizAction {
    Select(NodeId),
    ToggleSelect(NodeId),
    ZoomInto(NodeId),
    ZoomOut,
    HoverText(String),
    Node(NodeAction),
}

const MAX_SUNBURST_RINGS: u8 = 5;
const MIN_ARC_RAD: f32 = 0.012;

/// Exact WinDirStat `CFolderColors::GetColor` branch color with depth fade and saturation.
pub fn folder_branch_color(
    branch_idx: usize,
    depth: u8,
    bg_rgb: [u8; 3],
    saturation: f32,
) -> [u8; 3] {
    let base = WINDIRSTAT_FOLDER_BRANCH_8[branch_idx % WINDIRSTAT_FOLDER_BRANCH_8.len()];
    let blend = (0.16 + (depth.min(6) as f32) * 0.07).clamp(0.0, 0.68);
    apply_saturation(blend_rgb(base, bg_rgb, blend), saturation)
}

/// Resolve the effective root node for hierarchical visualizations (`Sunburst` and `FlameGraph`).
///
/// When `root_node == NodeId::ROOT` and the workspace contains a single non-deleted target,
/// skip the redundant 100%-wide virtual wrapper so Ring 0 / Level 0 immediately displays
/// real folders and files instead of wasting an entire ring or bar.
pub fn effective_viz_root(tree: &ScanTree, root_node: NodeId) -> NodeId {
    if root_node != NodeId::ROOT || tree.is_empty() {
        return root_node;
    }
    let mut single: Option<NodeId> = None;
    for child in tree.children(NodeId::ROOT) {
        if tree.is_deleted(child) {
            continue;
        }
        if single.is_some() {
            return NodeId::ROOT;
        }
        single = Some(child);
    }
    single.unwrap_or(NodeId::ROOT)
}

/// True if the user can zoom up one level from `effective_root`.
pub fn can_zoom_out_from(tree: &ScanTree, root_node: NodeId, effective_root: NodeId) -> bool {
    if root_node == NodeId::ROOT {
        return false;
    }
    effective_root != effective_viz_root(tree, NodeId::ROOT)
}

/// Compute total bytes for `node`, including optional `<Free Space>` and `<Unknown Space>`.
pub fn compute_node_plus_special(
    tree: &ScanTree,
    node: NodeId,
    metric: SizeMetric,
    show_free: bool,
    show_unknown: bool,
) -> u64 {
    let mut tot = tree.size_for_metric(node, metric);
    if let Some(vs) = tree.volume_space.get(&node) {
        if show_free {
            tot = tot.saturating_add(vs.free_bytes);
        }
        if show_unknown {
            tot = tot.saturating_add(vs.unknown_bytes(tree.allocated_sizes[node.index()]));
        }
    }
    tot
}

/// Pick color for a folder or file in hierarchical visualizations (`Sunburst` & `FlameGraph`).
///
/// Fixes the flat-gray folder bug in `ByCategory` mode by keeping distinct branch hues on folders
/// while coloring leaf files by exact extension / category / age.
pub fn pick_hierarchical_color(
    tree: &ScanTree,
    id: NodeId,
    branch_idx: usize,
    depth: u8,
    opts: &TreemapOptions,
    now_unix: i64,
    bg_rgb: [u8; 3],
) -> [u8; 3] {
    let is_dir = tree.flags[id.index()].contains(NodeFlags::IS_DIR);
    if is_dir && matches!(opts.color_mode, VizColorMode::ByExtension | VizColorMode::ByCategory) {
        folder_branch_color(branch_idx, depth, bg_rgb, opts.saturation)
    } else {
        apply_saturation(pick_node_color(tree, id, opts, now_unix), opts.saturation)
    }
}

/// Render an interactive concentric Radial Sunburst chart with an adaptive side breakdown panel
/// on wide viewports.
#[allow(clippy::too_many_arguments)]
pub fn show_sunburst(
    ui: &mut Ui,
    tree: &ScanTree,
    root_node: NodeId,
    selection: &mut SelectionState,
    highlighted_ext_ids: Option<&AHashSet<u16>>,
    settings: &AppSettings,
    read_only_locked: bool,
) -> Option<VizAction> {
    if tree.is_empty() || root_node.index() >= tree.len() {
        return None;
    }

    let opts = &settings.treemap;
    let metric = settings.size_metric;
    let show_free = settings.show_free_space;
    let show_unknown = settings.show_unknown_space;
    let eff_root = effective_viz_root(tree, root_node);
    let can_zoom_out = can_zoom_out_from(tree, root_node, eff_root);
    let root_sz = compute_node_plus_special(tree, eff_root, metric, show_free, show_unknown);
    if root_sz == 0 {
        ui.centered_and_justified(|ui| {
            ui.label(
                RichText::new(t("Carpeta vacía (0 B).", "Empty folder (0 B).")).weak(),
            );
        });
        return None;
    }

    let now_unix = chrono::Utc::now().timestamp();
    let bg = ui.visuals().panel_fill;
    let bg_rgb = [bg.r(), bg.g(), bg.b()];

    let mut arcs = Vec::with_capacity(512);
    collect_arcs(
        tree,
        eff_root,
        0,
        None,
        0.0,
        TAU,
        opts,
        metric,
        show_free,
        show_unknown,
        now_unix,
        bg_rgb,
        &mut arcs,
    );

    let avail = ui.available_size();
    if avail.x < 40.0 || avail.y < 40.0 {
        return None;
    }

    // On wide panes (like the classic bottom Visualization pane), pair the Sunburst chart on the
    // left with an interactive ranked breakdown panel on the right instead of leaving 80% empty space.
    let show_side_panel = avail.x >= 540.0 && avail.x > avail.y * 1.45;
    let mut action: Option<VizAction> = None;
    let mut list_hovered_node: Option<NodeId> = None;

    if show_side_panel {
        let chart_w = (avail.y * 1.18).clamp(210.0, avail.x * 0.48);
        let side_w = (avail.x - chart_w - 10.0).max(200.0);

        // Remember chart hover across frames? No need: draw chart first in left column,
        // then side breakdown panel in right column sharing `hovered_arc`!
        let mut chart_hovered: Option<SunburstArc> = None;
        let prev_list_hover_id = ui.id().with("sunburst_list_hover");
        let prev_list_hovered: Option<NodeId> = ui
            .ctx()
            .data(|d| d.get_temp::<Option<NodeId>>(prev_list_hover_id).flatten());

        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(chart_w, avail.y),
                egui::Layout::top_down(egui::Align::Center),
                |ui| {
                    let (act, hov) = draw_sunburst_canvas(
                        ui,
                        egui::vec2(chart_w, avail.y),
                        tree,
                        eff_root,
                        root_sz,
                        can_zoom_out,
                        &arcs,
                        selection,
                        highlighted_ext_ids,
                        prev_list_hovered,
                        settings,
                        read_only_locked,
                    );
                    chart_hovered = hov;
                    if act.is_some() {
                        action = act;
                    }
                },
            );

            ui.separator();

            ui.allocate_ui_with_layout(
                egui::vec2(side_w, avail.y),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    let (side_act, side_hov) = show_sunburst_side_panel(
                        ui,
                        tree,
                        eff_root,
                        root_sz,
                        can_zoom_out,
                        &arcs,
                        chart_hovered,
                        selection,
                        settings,
                        read_only_locked,
                    );
                    list_hovered_node = side_hov;
                    if side_act.is_some() {
                        action = side_act;
                    }
                },
            );
        });

        if list_hovered_node != prev_list_hovered {
            ui.ctx()
                .data_mut(|d| d.insert_temp(prev_list_hover_id, list_hovered_node));
            ui.ctx().request_repaint();
        }
    } else {
        let (act, _) = draw_sunburst_canvas(
            ui,
            avail,
            tree,
            eff_root,
            root_sz,
            can_zoom_out,
            &arcs,
            selection,
            highlighted_ext_ids,
            None,
            settings,
            read_only_locked,
        );
        action = act;
    }

    action
}

#[allow(clippy::too_many_arguments)]
fn draw_sunburst_canvas(
    ui: &mut Ui,
    size: egui::Vec2,
    tree: &ScanTree,
    eff_root: NodeId,
    root_sz: u64,
    can_zoom_out: bool,
    arcs: &[SunburstArc],
    selection: &mut SelectionState,
    highlighted_ext_ids: Option<&AHashSet<u16>>,
    external_hover_node: Option<NodeId>,
    settings: &AppSettings,
    read_only_locked: bool,
) -> (Option<VizAction>, Option<SunburstArc>) {
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if rect.width() < 40.0 || rect.height() < 40.0 {
        return (None, None);
    }

    let opts = &settings.treemap;
    let pal = UiPalette::of(ui);
    let bg = ui.visuals().panel_fill;

    let max_depth_present = arcs.iter().map(|a| a.depth).max().unwrap_or(0);
    let ring_count = (max_depth_present + 1).clamp(2, MAX_SUNBURST_RINGS);

    let center = rect.center();
    let max_radius = (rect.width().min(rect.height()) * 0.46).max(24.0);
    let inner_hub = (max_radius * 0.27).clamp(22.0, 68.0);
    let ring_w = ((max_radius - inner_hub) / ring_count as f32).max(8.0);

    // Hit-test pointer in polar coordinates (0 = 12 o'clock, clockwise in 0..TAU)
    let mut hovered_arc: Option<SunburstArc> = None;
    let mut hover_hub = false;
    if let Some(pos) = response.hover_pos() {
        let dx = pos.x - center.x;
        let dy = pos.y - center.y;
        let dist = (dx * dx + dy * dy).sqrt();
        if dist < inner_hub {
            hover_hub = true;
        } else if dist <= inner_hub + ring_w * ring_count as f32 {
            let depth = ((dist - inner_hub) / ring_w).floor() as u8;
            let cw_angle = polar_cw_from_top(dx, dy);
            hovered_arc = arcs
                .iter()
                .find(|a| a.depth == depth && cw_angle >= a.angle0 && cw_angle <= a.angle1)
                .copied();
        }
    }

    // If user is hovering an entry in the side breakdown list, highlight its corresponding arc
    let active_highlight_arc = hovered_arc.or_else(|| {
        external_hover_node.and_then(|nid| {
            arcs.iter()
                .find(|a| matches!(a.item, SunburstItem::Tile(SpecialTile::Normal(id)) if id == nid))
                .copied()
        })
    });

    // Build ancestor set for the hovered/highlighted arc so the full parent->child chain lights up
    let mut ancestor_chain: Vec<NodeId> = Vec::new();
    if let Some(ha) = active_highlight_arc {
        if let SunburstItem::Tile(SpecialTile::Normal(mut cur)) = ha.item {
            while cur.is_some() && cur != eff_root && cur.index() < tree.len() {
                ancestor_chain.push(cur);
                cur = tree.parents[cur.index()];
            }
        }
    }
    let has_active_hover = active_highlight_arc.is_some();

    let painter = ui.painter_at(rect);
    let [hr, hg, hb] = opts.highlight_color;
    let sel_stroke = Stroke::new(2.0_f32, Color32::from_rgb(hr, hg, hb));
    let ext_hl_stroke = Stroke::new(1.8_f32, Color32::from_rgb(255, 232, 72));
    let sep_stroke = Stroke::new(1.0_f32, bg);

    // Draw concentric wedges using exact quad-strip meshes (zero concave polygon artifacts!)
    for arc in arcs {
        let r0 = inner_hub + arc.depth as f32 * ring_w + 0.75;
        let r1 = (inner_hub + (arc.depth + 1) as f32 * ring_w - 0.75).max(r0 + 1.5);
        let is_sel = matches!(
            arc.item,
            SunburstItem::Tile(SpecialTile::Normal(id)) if selection.contains(id)
        );
        let is_hov = active_highlight_arc.is_some_and(|h| {
            h.depth == arc.depth && (h.angle0 - arc.angle0).abs() < 1e-4
        });
        let is_in_chain = matches!(
            arc.item,
            SunburstItem::Tile(SpecialTile::Normal(id)) if ancestor_chain.contains(&id)
        );
        let is_ext_hl = highlighted_ext_ids.is_some_and(|hl_ids| {
            matches!(
                arc.item,
                SunburstItem::Tile(SpecialTile::Normal(id))
                    if !tree.is_dir(id) && hl_ids.contains(&tree.ext_ids[id.index()])
            )
        });

        let fill = if is_hov {
            boost_color(arc.rgb, 1.18)
        } else if is_in_chain || !has_active_hover {
            Color32::from_rgb(arc.rgb[0], arc.rgb[1], arc.rgb[2])
        } else {
            // Subtle dim on non-hovered branches so the hovered hierarchy pops immediately
            let dimmed = blend_rgb(arc.rgb, [bg.r(), bg.g(), bg.b()], 0.28);
            Color32::from_rgb(dimmed[0], dimmed[1], dimmed[2])
        };

        let stroke = if is_sel {
            sel_stroke
        } else if is_hov {
            Stroke::new(2.0_f32, if pal.dark { Color32::WHITE } else { Color32::from_rgb(15, 23, 42) })
        } else if is_ext_hl {
            ext_hl_stroke
        } else {
            sep_stroke
        };

        draw_ring_sector(&painter, center, r0, r1, arc.angle0, arc.angle1, fill, stroke);

        // Draw crisp, strictly fitted inline label only when arc geometry can hold it cleanly
        let span = arc.angle1 - arc.angle0;
        let mid_r = (r0 + r1) * 0.5;
        let arc_px = span * mid_r;
        let radial_px = r1 - r0;
        if radial_px >= 18.0 && arc_px >= 54.0 && span < TAU * 0.90 {
            let mid_rad = (arc.angle0 + arc.angle1) * 0.5 - FRAC_PI_2;
            let lp = Pos2::new(
                center.x + mid_rad.cos() * mid_r,
                center.y + mid_rad.sin() * mid_r,
            );
            let max_chars = ((arc_px.min(115.0) - 10.0) / 6.8).floor() as usize;
            if max_chars >= 4 {
                let raw_lbl = match arc.item {
                    SunburstItem::Tile(SpecialTile::Normal(id)) => tree.name(id).to_string(),
                    SunburstItem::Tile(SpecialTile::FreeSpace(_, _)) => {
                        t("<Libre>", "<Free>").to_string()
                    }
                    SunburstItem::Tile(SpecialTile::UnknownSpace(_, _)) => {
                        t("<Descon.>", "<Unknown>").to_string()
                    }
                    SunburstItem::Others { count } => {
                        format!("{} ({count})", t("Otros", "Others"))
                    }
                };
                let lbl = truncate_label(&raw_lbl, max_chars.min(16));
                let light = opts.contrast_labels && is_light_rgb([fill.r(), fill.g(), fill.b()]);
                let fg = if light {
                    Color32::from_rgb(18, 22, 30)
                } else {
                    Color32::WHITE
                };
                if !light {
                    painter.text(
                        lp + egui::vec2(1.0, 1.0),
                        egui::Align2::CENTER_CENTER,
                        &lbl,
                        egui::FontId::proportional(10.0),
                        Color32::from_black_alpha(150),
                    );
                }
                painter.text(
                    lp,
                    egui::Align2::CENTER_CENTER,
                    lbl,
                    egui::FontId::proportional(10.0),
                    fg,
                );
            }
        }
    }

    // Dynamic Center Hub (shows hovered item live, or "⬆ Up" when hovering hub while zoomed in,
    // or current root name + total size).
    let hub_r = (inner_hub - 1.5).max(16.0);
    let hub_fill = if hover_hub && can_zoom_out {
        pal.card_hover
    } else {
        pal.card_bg
    };
    let hub_border = if hover_hub && can_zoom_out {
        Stroke::new(1.8_f32, pal.info)
    } else {
        Stroke::new(1.2_f32, pal.card_border)
    };
    painter.circle_filled(center, hub_r, hub_fill);
    painter.circle_stroke(center, hub_r, hub_border);

    let hub_max_chars = ((hub_r * 1.7) / 6.6).floor().max(5.0) as usize;
    let hub_clip = painter.with_clip_rect(Rect::from_center_size(
        center,
        egui::vec2(hub_r * 1.85, hub_r * 1.85),
    ));

    if hover_hub && can_zoom_out {
        hub_clip.text(
            center - egui::vec2(0.0, 7.0),
            egui::Align2::CENTER_CENTER,
            t("⬆ Subir", "⬆ Go Up"),
            egui::FontId::proportional(11.5),
            pal.info,
        );
        let parent_id = tree.parents[eff_root.index()];
        let parent_name = if parent_id.is_some() && parent_id.index() < tree.len() {
            tree.name(parent_id)
        } else {
            t("Raíz", "Root")
        };
        hub_clip.text(
            center + egui::vec2(0.0, 8.0),
            egui::Align2::CENTER_CENTER,
            truncate_label(parent_name, hub_max_chars),
            egui::FontId::proportional(9.5),
            ui.visuals().weak_text_color(),
        );
    } else if let Some(ha) = active_highlight_arc {
        let pct = (ha.bytes as f64 / root_sz.max(1) as f64) * 100.0;
        let name = match ha.item {
            SunburstItem::Tile(SpecialTile::Normal(id)) => tree.name(id).to_string(),
            SunburstItem::Tile(SpecialTile::FreeSpace(_, _)) => t("<Libre>", "<Free>").into(),
            SunburstItem::Tile(SpecialTile::UnknownSpace(_, _)) => t("<Descon.>", "<Unknown>").into(),
            SunburstItem::Others { count } => format!("{} ({count})", t("Otros", "Others")),
        };
        hub_clip.text(
            center - egui::vec2(0.0, 11.0),
            egui::Align2::CENTER_CENTER,
            truncate_label(&name, hub_max_chars),
            egui::FontId::proportional(10.5),
            ui.visuals().strong_text_color(),
        );
        hub_clip.text(
            center + egui::vec2(0.0, 2.0),
            egui::Align2::CENTER_CENTER,
            format_bytes(ha.bytes),
            egui::FontId::proportional(10.5),
            pal.info,
        );
        if hub_r >= 30.0 {
            hub_clip.text(
                center + egui::vec2(0.0, 14.0),
                egui::Align2::CENTER_CENTER,
                format!("{pct:.1}%"),
                egui::FontId::proportional(9.5),
                ui.visuals().weak_text_color(),
            );
        }
    } else {
        hub_clip.text(
            center - egui::vec2(0.0, 7.0),
            egui::Align2::CENTER_CENTER,
            truncate_label(tree.name(eff_root), hub_max_chars),
            egui::FontId::proportional(11.0),
            ui.visuals().strong_text_color(),
        );
        hub_clip.text(
            center + egui::vec2(0.0, 8.0),
            egui::Align2::CENTER_CENTER,
            format_bytes(root_sz),
            egui::FontId::proportional(10.5),
            pal.info,
        );
    }

    // Cursor affordance when over interactive regions
    if (hover_hub && can_zoom_out) || hovered_arc.is_some() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let mut action = None;

    if hover_hub && can_zoom_out {
        response.clone().on_hover_text(t(
            "Clic para subir a la carpeta padre (Backspace)",
            "Click to go up to parent folder (Backspace)",
        ));
        if response.clicked() {
            return (Some(VizAction::ZoomOut), None);
        }
    }

    if let Some(arc) = hovered_arc {
        let total_root = root_sz.max(1) as f64;
        let pct = (arc.bytes as f64 / total_root) * 100.0;
        let (title, path_str, extra, hint) = describe_sunburst_item(tree, eff_root, arc.item);

        response.clone().on_hover_ui_at_pointer(|ui| {
            ui.strong(&title);
            if !path_str.is_empty() {
                ui.label(RichText::new(&path_str).small().monospace());
            }
            ui.label(format!("{} ({pct:.2}%)", format_bytes(arc.bytes)));
            ui.label(RichText::new(&extra).small().weak());
            if !hint.is_empty() {
                ui.label(RichText::new(hint).small().italics().weak());
            }
        });

        let status_label = if path_str.is_empty() { &title } else { &path_str };
        action = Some(VizAction::HoverText(format!(
            "{status_label} ({} · {pct:.2}%)",
            format_bytes(arc.bytes)
        )));

        if let SunburstItem::Tile(SpecialTile::Normal(id)) = arc.item {
            if response.double_clicked() {
                let zoom_target = if tree.is_dir(id) { id } else { arc.parent_dir };
                if zoom_target.is_some() && zoom_target != eff_root {
                    action = Some(VizAction::ZoomInto(zoom_target));
                }
            } else if response.clicked() {
                let mods = ui.input(|i| i.modifiers);
                if mods.ctrl || mods.command {
                    action = Some(VizAction::ToggleSelect(id));
                } else {
                    action = Some(VizAction::Select(id));
                }
            }
            if response.secondary_clicked() {
                selection.ensure_for_context_menu(id);
            }
            let targets = selection.context_targets_for(id);
            let mut ctx_act: Option<NodeAction> = None;
            response.context_menu(|ui| {
                ctx_act = show_node_actions_menu(
                    ui,
                    tree,
                    &targets,
                    None,
                    settings,
                    read_only_locked,
                );
            });
            if let Some(na) = ctx_act {
                action = Some(VizAction::Node(na));
            }
        }
    }

    (action, hovered_arc)
}

#[allow(clippy::too_many_arguments)]
fn show_sunburst_side_panel(
    ui: &mut Ui,
    tree: &ScanTree,
    eff_root: NodeId,
    root_sz: u64,
    can_zoom_out: bool,
    arcs: &[SunburstArc],
    chart_hovered: Option<SunburstArc>,
    selection: &mut SelectionState,
    settings: &AppSettings,
    read_only_locked: bool,
) -> (Option<VizAction>, Option<NodeId>) {
    let pal = UiPalette::of(ui);
    let mut action: Option<VizAction> = None;
    let mut hovered_row_node: Option<NodeId> = None;

    // Header bar: current folder + total + Go Up button + subtle usage hint
    ui.horizontal_wrapped(|ui| {
        if can_zoom_out && ui.small_button(t("⬆ Subir", "⬆ Up")).clicked() {
            action = Some(VizAction::ZoomOut);
        }
        ui.strong(format!("📂 {}", tree.name(eff_root)));
        ui.label(
            RichText::new(format!("— {}", format_bytes(root_sz)))
                .strong()
                .color(pal.info),
        );
        ui.label(
            RichText::new(t(
                "· Clic: seleccionar · Doble clic / ▸: entrar · Clic der.: menú",
                "· Click: select · Double-click / ▸: zoom in · Right-click: menu",
            ))
            .small()
            .weak(),
        );
    });

    // Live hover preview strip when pointer is over an inner/outer ring slice
    if let Some(ha) = chart_hovered {
        let pct = (ha.bytes as f64 / root_sz.max(1) as f64) * 100.0;
        let (title, _, extra, _) = describe_sunburst_item(tree, eff_root, ha.item);
        egui::Frame::NONE
            .fill(pal.chip_fill(pal.info))
            .stroke(pal.chip_stroke(pal.info))
            .corner_radius(4.0)
            .inner_margin(egui::Margin::symmetric(6, 3))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let (sw, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    ui.painter().rect_filled(
                        sw,
                        2.0,
                        Color32::from_rgb(ha.rgb[0], ha.rgb[1], ha.rgb[2]),
                    );
                    ui.label(RichText::new(title).small().strong());
                    ui.label(
                        RichText::new(format!("{} ({pct:.1}%) · {extra}", format_bytes(ha.bytes)))
                            .small()
                            .color(pal.info),
                    );
                });
            });
    }

    ui.add_space(3.0);

    // Direct children (depth 0 arcs) listed cleanly with color swatches, proportional bars, and zoom buttons
    let top_arcs: Vec<SunburstArc> = arcs.iter().copied().filter(|a| a.depth == 0).collect();

    egui::ScrollArea::vertical()
        .id_salt("sunburst_side_breakdown")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let total_f = root_sz.max(1) as f64;
            for arc in top_arcs {
                let pct = (arc.bytes as f64 / total_f) * 100.0;
                let frac = (arc.bytes as f64 / total_f).clamp(0.0, 1.0) as f32;
                let is_sel = matches!(
                    arc.item,
                    SunburstItem::Tile(SpecialTile::Normal(id)) if selection.contains(id)
                );
                let is_chart_hov = chart_hovered.is_some_and(|h| {
                    h.depth == 0 && (h.angle0 - arc.angle0).abs() < 1e-4
                });

                let row_bg = if is_sel {
                    pal.chip_fill(pal.accent)
                } else if is_chart_hov {
                    pal.card_hover
                } else {
                    Color32::TRANSPARENT
                };

                egui::Frame::NONE
                    .fill(row_bg)
                    .corner_radius(3.0)
                    .inner_margin(egui::Margin::symmetric(4, 2))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (sw, _) = ui.allocate_exact_size(
                                egui::vec2(11.0, 11.0),
                                egui::Sense::hover(),
                            );
                            ui.painter().rect_filled(
                                sw,
                                2.0,
                                Color32::from_rgb(arc.rgb[0], arc.rgb[1], arc.rgb[2]),
                            );

                            let (icon, name, is_dir, node_opt) = match arc.item {
                                SunburstItem::Tile(SpecialTile::Normal(id)) => {
                                    let dir = tree.is_dir(id);
                                    let ic = if dir { "📁" } else { "📄" };
                                    (ic, tree.name(id).to_string(), dir, Some(id))
                                }
                                SunburstItem::Tile(SpecialTile::FreeSpace(_, _)) => {
                                    ("💾", t("<Espacio Libre>", "<Free Space>").into(), false, None)
                                }
                                SunburstItem::Tile(SpecialTile::UnknownSpace(_, _)) => (
                                    "❓",
                                    t("<Espacio Desconocido>", "<Unknown Space>").into(),
                                    false,
                                    None,
                                ),
                                SunburstItem::Others { count } => (
                                    "⋯",
                                    format!(
                                        "{} ({} {})",
                                        t("Otros elementos pequeños", "Other small items"),
                                        format_count(count as u64),
                                        t("elem.", "items")
                                    ),
                                    false,
                                    None,
                                ),
                            };

                            let lbl_resp = ui.add(
                                egui::Button::new(
                                    RichText::new(format!("{icon} {}", truncate_label(&name, 34)))
                                        .small(),
                                )
                                .frame(false),
                            );
                            if lbl_resp.hovered() {
                                if let Some(id) = node_opt {
                                    hovered_row_node = Some(id);
                                }
                            }
                            if let Some(id) = node_opt {
                                if lbl_resp.double_clicked() && is_dir {
                                    action = Some(VizAction::ZoomInto(id));
                                } else if lbl_resp.clicked() {
                                    let mods = ui.input(|i| i.modifiers);
                                    if mods.ctrl || mods.command {
                                        action = Some(VizAction::ToggleSelect(id));
                                    } else {
                                        action = Some(VizAction::Select(id));
                                    }
                                }
                                if lbl_resp.secondary_clicked() {
                                    selection.ensure_for_context_menu(id);
                                }
                                let targets = selection.context_targets_for(id);
                                let mut ctx_act: Option<NodeAction> = None;
                                lbl_resp.context_menu(|ui| {
                                    ctx_act = show_node_actions_menu(
                                        ui,
                                        tree,
                                        &targets,
                                        None,
                                        settings,
                                        read_only_locked,
                                    );
                                });
                                if let Some(na) = ctx_act {
                                    action = Some(VizAction::Node(na));
                                }
                            }

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if let Some(id) = node_opt.filter(|_| is_dir) {
                                    if ui
                                        .small_button("▸")
                                        .on_hover_text(t(
                                            "Entrar en esta carpeta",
                                            "Zoom into this folder",
                                        ))
                                        .clicked()
                                    {
                                        action = Some(VizAction::ZoomInto(id));
                                    }
                                }
                                ui.label(
                                    RichText::new(format!("{pct:>5.1}%"))
                                        .small()
                                        .monospace()
                                        .weak(),
                                );
                                ui.label(
                                    RichText::new(format_bytes(arc.bytes))
                                        .small()
                                        .monospace()
                                        .strong(),
                                );
                                // Compact proportional bar
                                let bar_w = 56.0;
                                let (bar_rect, _) = ui.allocate_exact_size(
                                    egui::vec2(bar_w, 8.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().rect_filled(bar_rect, 2.0, pal.card_bg);
                                let fill_rect = Rect::from_min_size(
                                    bar_rect.min,
                                    egui::vec2((bar_w * frac).max(2.0), bar_rect.height()),
                                );
                                ui.painter().rect_filled(
                                    fill_rect,
                                    2.0,
                                    Color32::from_rgb(arc.rgb[0], arc.rgb[1], arc.rgb[2]),
                                );
                            });
                        });
                    });
            }
        });

    (action, hovered_row_node)
}

fn describe_sunburst_item(
    tree: &ScanTree,
    eff_root: NodeId,
    item: SunburstItem,
) -> (String, String, String, &'static str) {
    match item {
        SunburstItem::Tile(SpecialTile::Normal(id)) => {
            if tree.is_dir(id) {
                let fcnt = tree.dir_stats.get(&id).map(|d| d.total_files).unwrap_or(0);
                (
                    tree.name(id).to_string(),
                    tree.resolve_path(id).to_string_lossy().into_owned(),
                    format!(
                        "📁 {} ({} {})",
                        t("Carpeta", "Folder"),
                        format_count(fcnt),
                        t("fich.", "files")
                    ),
                    t(
                        "Clic: seleccionar · Doble clic: entrar · Clic der.: acciones",
                        "Click: select · Double-click: zoom in · Right-click: actions",
                    ),
                )
            } else {
                let cat = FileCategory::from_extension(tree.ext(id));
                (
                    tree.name(id).to_string(),
                    tree.resolve_path(id).to_string_lossy().into_owned(),
                    format!("{} {}", cat.icon(), cat.label()),
                    t(
                        "Clic: seleccionar · Doble clic: abrir carpeta · Clic der.: acciones",
                        "Click: select · Double-click: zoom parent · Right-click: actions",
                    ),
                )
            }
        }
        SunburstItem::Tile(SpecialTile::FreeSpace(_, b)) => (
            t("<Espacio Libre>", "<Free Space>").into(),
            format!("{} {}", t("Volumen", "Volume"), tree.name(eff_root)),
            format!("{}: {}", t("Libre disponible", "Available free"), format_bytes(b)),
            "",
        ),
        SunburstItem::Tile(SpecialTile::UnknownSpace(_, b)) => (
            t("<Espacio Desconocido>", "<Unknown Space>").into(),
            format!("{} {}", t("Volumen", "Volume"), tree.name(eff_root)),
            format!(
                "{}: {}",
                t("VSS / $MFT / Sistema / Sin permisos", "VSS / $MFT / System / Access Denied"),
                format_bytes(b)
            ),
            "",
        ),
        SunburstItem::Others { count } => (
            format!(
                "{} ({} {})",
                t("Otros elementos pequeños", "Other small items"),
                format_count(count as u64),
                t("elem.", "items")
            ),
            String::new(),
            t(
                "Haz doble clic en una carpeta para inspeccionar en detalle",
                "Double-click a folder to zoom in for full detail",
            )
            .into(),
            "",
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_arcs(
    tree: &ScanTree,
    node: NodeId,
    depth: u8,
    branch_idx: Option<usize>,
    a0: f32,
    a1: f32,
    opts: &TreemapOptions,
    metric: SizeMetric,
    show_free: bool,
    show_unknown: bool,
    now_unix: i64,
    bg_rgb: [u8; 3],
    out: &mut Vec<SunburstArc>,
) {
    if depth >= MAX_SUNBURST_RINGS || (a1 - a0) < MIN_ARC_RAD {
        return;
    }

    let mut kids: Vec<(SpecialTile, u64)> = tree
        .children(node)
        .filter_map(|c| {
            if tree.is_deleted(c) {
                return None;
            }
            if metric == SizeMetric::AllocatedOnDisk
                && !tree.flags[c.index()].contains(NodeFlags::IS_DIR)
                && tree.flags[c.index()].contains(NodeFlags::IS_HARDLINK_DUP)
            {
                return None;
            }
            let sz = tree.size_for_metric(c, metric);
            if sz > 0 {
                Some((SpecialTile::Normal(c), sz))
            } else {
                None
            }
        })
        .collect();

    if let Some(vs) = tree.volume_space.get(&node) {
        if show_free && vs.free_bytes > 0 {
            kids.push((SpecialTile::FreeSpace(node, vs.free_bytes), vs.free_bytes));
        }
        if show_unknown {
            let unk = vs.unknown_bytes(tree.allocated_sizes[node.index()]);
            if unk > 0 {
                kids.push((SpecialTile::UnknownSpace(node, unk), unk));
            }
        }
    }

    if kids.is_empty() {
        return;
    }
    kids.sort_unstable_by_key(|k| std::cmp::Reverse(k.1));

    let total: u64 = kids.iter().map(|(_, s)| *s).sum();
    if total == 0 {
        return;
    }

    let span = a1 - a0;
    let mut cur = a0;
    let mut others_bytes = 0u64;
    let mut others_count = 0usize;

    for (sibling_rank, (item, sz)) in kids.into_iter().enumerate() {
        let frac = (sz as f64 / total as f64) as f32;
        let next = (cur + span * frac).min(a1);
        if (next - cur) < 0.010 {
            others_bytes = others_bytes.saturating_add(sz);
            others_count += 1;
            continue;
        }
        let child_branch = branch_idx.unwrap_or(sibling_rank);
        let rgb = match item {
            SpecialTile::Normal(id) => {
                pick_hierarchical_color(tree, id, child_branch, depth, opts, now_unix, bg_rgb)
            }
            SpecialTile::FreeSpace(_, _) => {
                apply_saturation(free_space_color(opts), opts.saturation)
            }
            SpecialTile::UnknownSpace(_, _) => {
                apply_saturation(unknown_space_color(opts), opts.saturation)
            }
        };
        out.push(SunburstArc {
            depth,
            angle0: cur,
            angle1: next,
            item: SunburstItem::Tile(item),
            parent_dir: node,
            bytes: sz,
            rgb,
        });
        if let SpecialTile::Normal(cid) = item {
            if tree.flags[cid.index()].contains(NodeFlags::IS_DIR) {
                collect_arcs(
                    tree,
                    cid,
                    depth + 1,
                    Some(child_branch),
                    cur,
                    next,
                    opts,
                    metric,
                    show_free,
                    show_unknown,
                    now_unix,
                    bg_rgb,
                    out,
                );
            }
        }
        cur = next;
    }

    // Group omitted tiny siblings into a clean `<Others>` remainder wedge so rings stay visually complete
    if others_count > 0 && (a1 - cur) >= 0.014 {
        let neutral = blend_rgb([138, 148, 165], bg_rgb, 0.35);
        out.push(SunburstArc {
            depth,
            angle0: cur,
            angle1: a1,
            item: SunburstItem::Others {
                count: others_count,
            },
            parent_dir: node,
            bytes: others_bytes,
            rgb: neutral,
        });
    }
}

/// Convert pointer offset `(dx, dy)` relative to center into a clockwise angle in `0.0..TAU`
/// where `0.0` is straight up (12 o'clock).
#[inline]
fn polar_cw_from_top(dx: f32, dy: f32) -> f32 {
    (dy.atan2(dx) + FRAC_PI_2).rem_euclid(TAU)
}

#[inline]
fn boost_color(rgb: [u8; 3], factor: f32) -> Color32 {
    Color32::from_rgb(
        (rgb[0] as f32 * factor).min(255.0) as u8,
        (rgb[1] as f32 * factor).min(255.0) as u8,
        (rgb[2] as f32 * factor).min(255.0) as u8,
    )
}

/// Build an exact quad-strip `Mesh` for an annular ring sector (`r0..=r1`, clockwise `a0..=a1` from 12 o'clock).
/// Unlike `Shape::convex_polygon`, this is geometrically exact for any sweep angle up to full 360° (`TAU`)
/// and never bleeds triangles across the center hole.
fn build_ring_sector_mesh(
    center: Pos2,
    r0: f32,
    r1: f32,
    a0: f32,
    a1: f32,
    fill: Color32,
) -> (Mesh, Vec<Pos2>, Vec<Pos2>) {
    let span = (a1 - a0).clamp(0.001, TAU);
    let steps = ((span / 0.075).ceil() as usize).clamp(2, 96);

    let mut mesh = Mesh::default();
    mesh.vertices.reserve((steps + 1) * 2);
    mesh.indices.reserve(steps * 6);

    let mut outer_pts = Vec::with_capacity(steps + 1);
    let mut inner_pts = Vec::with_capacity(steps + 1);

    for i in 0..=steps {
        let t_frac = i as f32 / steps as f32;
        let rad = a0 + span * t_frac - FRAC_PI_2;
        let (sin, cos) = rad.sin_cos();
        let p_out = Pos2::new(center.x + cos * r1, center.y + sin * r1);
        let p_in = Pos2::new(center.x + cos * r0, center.y + sin * r0);
        outer_pts.push(p_out);
        inner_pts.push(p_in);

        mesh.vertices.push(Vertex {
            pos: p_out,
            uv: egui::epaint::WHITE_UV,
            color: fill,
        });
        mesh.vertices.push(Vertex {
            pos: p_in,
            uv: egui::epaint::WHITE_UV,
            color: fill,
        });
    }

    for i in 0..steps {
        let base = (i * 2) as u32;
        let o0 = base;
        let i0 = base + 1;
        let o1 = base + 2;
        let i1 = base + 3;
        mesh.indices.extend_from_slice(&[o0, o1, i1, o0, i1, i0]);
    }

    (mesh, outer_pts, inner_pts)
}

#[allow(clippy::too_many_arguments)]
fn draw_ring_sector(
    painter: &egui::Painter,
    center: Pos2,
    r0: f32,
    r1: f32,
    a0: f32,
    a1: f32,
    fill: Color32,
    stroke: Stroke,
) {
    let span = (a1 - a0).clamp(0.001, TAU);
    let (mesh, outer_pts, inner_pts) = build_ring_sector_mesh(center, r0, r1, a0, a1, fill);
    painter.add(Shape::mesh(mesh));

    if stroke.width > 0.0 && stroke.color != Color32::TRANSPARENT {
        let full_circle = span >= TAU - 1e-3;
        if full_circle {
            painter.add(Shape::closed_line(outer_pts, stroke));
            painter.add(Shape::closed_line(inner_pts, stroke));
        } else {
            let mut outline = Vec::with_capacity(outer_pts.len() + inner_pts.len());
            outline.extend(outer_pts);
            outline.extend(inner_pts.into_iter().rev());
            painter.add(Shape::closed_line(outline, stroke));
        }
    }
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let t: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{t}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mediastat_core::WinAttrs;
    use std::path::Path;

    #[test]
    fn test_ring_sector_mesh_stays_strictly_within_annulus_for_large_and_full_arcs() {
        let center = Pos2::new(200.0, 200.0);
        let r0 = 40.0;
        let r1 = 80.0;

        for span in [0.2_f32, std::f32::consts::PI, TAU * 0.75, TAU] {
            let (mesh, _, _) =
                build_ring_sector_mesh(center, r0, r1, 0.0, span, Color32::LIGHT_BLUE);
            assert!(!mesh.indices.is_empty());
            assert_eq!(mesh.indices.len() % 3, 0);

            // Every vertex must lie on r0 or r1 (never inside the hub!)
            for v in &mesh.vertices {
                let d = v.pos.distance(center);
                assert!(
                    (d - r0).abs() < 0.05 || (d - r1).abs() < 0.05,
                    "vertex radius {d} escaped annulus [{r0}, {r1}]"
                );
            }

            // Every triangle's centroid must stay outside the center hole (dist >= r0 * 0.95)
            for &[a, b, c_idx] in mesh.indices.as_chunks::<3>().0 {
                let p0 = mesh.vertices[a as usize].pos;
                let p1 = mesh.vertices[b as usize].pos;
                let p2 = mesh.vertices[c_idx as usize].pos;
                let c = Pos2::new((p0.x + p1.x + p2.x) / 3.0, (p0.y + p1.y + p2.y) / 3.0);
                let cd = c.distance(center);
                assert!(
                    cd >= r0 * 0.95,
                    "triangle centroid {cd} crossed center hole (< {r0}) for span {span}"
                );
            }
        }
    }

    #[test]
    fn test_effective_root_unwraps_single_target_and_by_category_folders_not_flat_gray() {
        let mut tree = ScanTree::new();
        let target = tree.add_root_target(Path::new(r"D:\Work"));
        let d1 = tree.add_child(target, "Projects", NodeFlags::IS_DIR, 0, 0, 1_700_000_000);
        let d2 = tree.add_child(target, "Media", NodeFlags::IS_DIR, 0, 0, 1_700_000_000);
        tree.add_child_full(
            d1,
            "model.dwg",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            500_000,
            500_000,
            1,
            1_700_000_000,
        );
        tree.add_child_full(
            d2,
            "clip.mp4",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            300_000,
            300_000,
            2,
            1_700_000_000,
        );
        tree.deduplicate_hardlinks();

        assert_eq!(effective_viz_root(&tree, NodeId::ROOT), target);
        assert!(!can_zoom_out_from(&tree, NodeId::ROOT, target));
        assert!(can_zoom_out_from(&tree, d1, d1));

        let opts = TreemapOptions {
            color_mode: VizColorMode::ByCategory,
            ..Default::default()
        };
        let mut arcs = Vec::new();
        collect_arcs(
            &tree,
            target,
            0,
            None,
            0.0,
            TAU,
            &opts,
            SizeMetric::Logical,
            false,
            false,
            1_700_100_000,
            [244, 246, 250],
            &mut arcs,
        );

        let d1_arc = arcs
            .iter()
            .find(|a| matches!(a.item, SunburstItem::Tile(SpecialTile::Normal(id)) if id == d1))
            .expect("d1 arc present at depth 0");
        let d2_arc = arcs
            .iter()
            .find(|a| matches!(a.item, SunburstItem::Tile(SpecialTile::Normal(id)) if id == d2))
            .expect("d2 arc present at depth 0");
        assert_eq!(d1_arc.depth, 0);
        assert_eq!(d2_arc.depth, 0);
        // Folders in ByCategory must have distinct branch colors instead of flat [84, 94, 110]
        assert_ne!(d1_arc.rgb, [84, 94, 110]);
        assert_ne!(d1_arc.rgb, d2_arc.rgb);
    }

    #[test]
    fn test_polar_cw_from_top_quadrants() {
        assert!(polar_cw_from_top(0.0, -10.0).abs() < 1e-4); // 12 o'clock = 0
        assert!((polar_cw_from_top(10.0, 0.0) - FRAC_PI_2).abs() < 1e-4); // 3 o'clock = pi/2
        assert!((polar_cw_from_top(0.0, 10.0) - std::f32::consts::PI).abs() < 1e-4); // 6 o'clock = pi
        assert!((polar_cw_from_top(-10.0, 0.0) - 3.0 * FRAC_PI_2).abs() < 1e-4); // 9 o'clock = 3pi/2
    }
}
