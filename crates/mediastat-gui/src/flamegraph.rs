//! Interactive Hierarchical Flame Graph Visualization (theme-aware root bar,
//! ancestor-chain highlighting, clipped inline size labels, `<Others>` grouping, and context menu).

use ahash::AHashSet;
use egui::{Color32, Pos2, Rect, RichText, Stroke, Ui};
use mediastat_core::{
    apply_saturation, blend_rgb, format_bytes, format_count, free_space_color, is_light_rgb, t,
    unknown_space_color, AppSettings, FileCategory, NodeFlags, NodeId, ScanTree, SizeMetric,
    TreemapOptions,
};

use crate::selection::{show_node_actions_menu, NodeAction, SelectionState};
use crate::sunburst::{
    can_zoom_out_from, compute_node_plus_special, effective_viz_root, pick_hierarchical_color,
    SunburstItem, VizAction,
};
use crate::theme::UiPalette;
use crate::treemap::SpecialTile;

#[derive(Debug, Clone, Copy)]
struct FlameBar {
    rect: Rect,
    item: SunburstItem,
    parent_dir: NodeId,
    bytes: u64,
    rgb: [u8; 3],
    is_root_bar: bool,
}

const MAX_FLAME_DEPTH: usize = 12;

/// Render an interactive bottom-up Flame Graph of disk usage by directory depth.
#[allow(clippy::too_many_arguments)]
pub fn show_flame_graph(
    ui: &mut Ui,
    tree: &ScanTree,
    root_node: NodeId,
    selection: &mut SelectionState,
    highlighted_ext_ids: Option<&AHashSet<u16>>,
    settings: &AppSettings,
    read_only_locked: bool,
) -> Option<VizAction> {
    let avail = ui.available_size();
    let (rect, response) = ui.allocate_exact_size(avail, egui::Sense::click());
    if rect.width() < 40.0 || rect.height() < 40.0 || tree.is_empty() || root_node.index() >= tree.len()
    {
        return None;
    }

    let opts = &settings.treemap;
    let metric = settings.size_metric;
    let show_free = settings.show_free_space;
    let show_unknown = settings.show_unknown_space;
    let eff_root = effective_viz_root(tree, root_node);
    let can_zoom_out = can_zoom_out_from(tree, root_node, eff_root);

    let row_h = (rect.height() / MAX_FLAME_DEPTH as f32).clamp(20.0, 28.0);
    let max_levels = ((rect.height() / row_h).floor() as usize).clamp(1, MAX_FLAME_DEPTH);

    let now_unix = chrono::Utc::now().timestamp();
    let bg = ui.visuals().panel_fill;
    let bg_rgb = [bg.r(), bg.g(), bg.b()];
    let pal = UiPalette::of(ui);

    let mut bars = Vec::with_capacity(512);
    let root_bytes = compute_node_plus_special(tree, eff_root, metric, show_free, show_unknown);
    if root_bytes == 0 {
        return None;
    }

    // Level 0 = bottom bar representing effective zoom root (theme-adaptive color)
    let root_rgb = if pal.dark {
        [48, 78, 120]
    } else {
        [37, 99, 175]
    };
    let y0 = rect.max.y - row_h;
    bars.push(FlameBar {
        rect: Rect::from_min_max(
            Pos2::new(rect.min.x, y0),
            Pos2::new(rect.max.x, rect.max.y - 1.0),
        ),
        item: SunburstItem::Tile(SpecialTile::Normal(eff_root)),
        parent_dir: tree.parents[eff_root.index()],
        bytes: root_bytes,
        rgb: root_rgb,
        is_root_bar: true,
    });

    collect_flame_bars(
        tree,
        eff_root,
        1,
        max_levels,
        None,
        rect.min.x,
        rect.max.x,
        rect.max.y,
        row_h,
        opts,
        metric,
        show_free,
        show_unknown,
        now_unix,
        bg_rgb,
        &mut bars,
    );

    let painter = ui.painter_at(rect);
    let [hr, hg, hb] = opts.highlight_color;
    let sel_stroke = Stroke::new(2.0_f32, Color32::from_rgb(hr, hg, hb));
    let ext_hl_stroke = Stroke::new(1.8_f32, Color32::from_rgb(255, 232, 72));
    let sep_stroke = Stroke::new(1.0_f32, bg);

    let hovered = response
        .hover_pos()
        .and_then(|p| bars.iter().rev().find(|b| b.rect.contains(p)).copied());

    // Build ancestor chain of hovered bar so its stack pops visually
    let mut ancestor_chain: Vec<NodeId> = Vec::new();
    if let Some(hb_bar) = hovered {
        if let SunburstItem::Tile(SpecialTile::Normal(mut cur)) = hb_bar.item {
            while cur.is_some() && cur.index() < tree.len() {
                ancestor_chain.push(cur);
                if cur == eff_root {
                    break;
                }
                cur = tree.parents[cur.index()];
            }
        }
    }
    let has_hover = hovered.is_some();

    for bar in &bars {
        let is_sel = matches!(
            bar.item,
            SunburstItem::Tile(SpecialTile::Normal(id)) if !bar.is_root_bar && selection.contains(id)
        );
        let is_hov = hovered.is_some_and(|h| h.rect == bar.rect);
        let is_in_chain = matches!(
            bar.item,
            SunburstItem::Tile(SpecialTile::Normal(id)) if ancestor_chain.contains(&id)
        );
        let is_ext_hl = highlighted_ext_ids.is_some_and(|hl_ids| {
            matches!(
                bar.item,
                SunburstItem::Tile(SpecialTile::Normal(id))
                    if !bar.is_root_bar && !tree.is_dir(id) && hl_ids.contains(&tree.ext_ids[id.index()])
            )
        });

        let fill = if is_hov {
            Color32::from_rgb(
                (bar.rgb[0] as f32 * 1.18).min(255.0) as u8,
                (bar.rgb[1] as f32 * 1.18).min(255.0) as u8,
                (bar.rgb[2] as f32 * 1.18).min(255.0) as u8,
            )
        } else if !has_hover || is_in_chain || bar.is_root_bar {
            Color32::from_rgb(bar.rgb[0], bar.rgb[1], bar.rgb[2])
        } else {
            let dimmed = blend_rgb(bar.rgb, bg_rgb, 0.28);
            Color32::from_rgb(dimmed[0], dimmed[1], dimmed[2])
        };

        let stroke = if is_sel {
            sel_stroke
        } else if is_hov {
            Stroke::new(
                1.8_f32,
                if pal.dark {
                    Color32::WHITE
                } else {
                    Color32::from_rgb(15, 23, 42)
                },
            )
        } else if is_ext_hl {
            ext_hl_stroke
        } else {
            sep_stroke
        };

        painter.rect_filled(bar.rect, 2.0, fill);
        painter.rect_stroke(bar.rect, 2.0, stroke, egui::StrokeKind::Inside);

        let w = bar.rect.width();
        if w > 30.0 {
            let pct = (bar.bytes as f64 / root_bytes.max(1) as f64) * 100.0;
            let label = if bar.is_root_bar {
                let nav_hint = if can_zoom_out {
                    t(
                        "doble clic aquí para subir · doble clic en carpeta para entrar",
                        "double-click here to go up · double-click folder to zoom in",
                    )
                } else {
                    t(
                        "clic: seleccionar · doble clic en carpeta: entrar · clic der.: menú",
                        "click: select · double-click folder: zoom in · right-click: menu",
                    )
                };
                if w > 420.0 {
                    format!(
                        "📁 {} — {}  ({})",
                        tree.name(eff_root),
                        format_bytes(bar.bytes),
                        nav_hint
                    )
                } else {
                    format!("📁 {} — {}", tree.name(eff_root), format_bytes(bar.bytes))
                }
            } else {
                let base_name = match bar.item {
                    SunburstItem::Tile(SpecialTile::Normal(id)) => {
                        if tree.is_dir(id) {
                            format!("📁 {}", tree.name(id))
                        } else {
                            tree.name(id).to_string()
                        }
                    }
                    SunburstItem::Tile(SpecialTile::FreeSpace(_, _)) => {
                        t("<Espacio Libre>", "<Free Space>").into()
                    }
                    SunburstItem::Tile(SpecialTile::UnknownSpace(_, _)) => {
                        t("<Espacio Desconocido>", "<Unknown Space>").into()
                    }
                    SunburstItem::Others { count } => {
                        format!("{} ({count})", t("<Otros>", "<Others>"))
                    }
                };
                if w > 145.0 {
                    format!("{base_name} ({} · {pct:.1}%)", format_bytes(bar.bytes))
                } else {
                    base_name
                }
            };

            let light =
                !bar.is_root_bar && opts.contrast_labels && is_light_rgb([fill.r(), fill.g(), fill.b()]);
            let fg = if light {
                Color32::from_rgb(18, 22, 30)
            } else {
                Color32::WHITE
            };
            let clip_rect = bar.rect.shrink2(egui::vec2(4.0, 1.0));
            if clip_rect.width() > 6.0 {
                let clipped = painter.with_clip_rect(clip_rect);
                let tp = Pos2::new(clip_rect.min.x, bar.rect.center().y);
                if !light {
                    clipped.text(
                        tp + egui::vec2(1.0, 1.0),
                        egui::Align2::LEFT_CENTER,
                        &label,
                        egui::FontId::proportional(11.0),
                        Color32::from_black_alpha(150),
                    );
                }
                clipped.text(
                    tp,
                    egui::Align2::LEFT_CENTER,
                    label,
                    egui::FontId::proportional(11.0),
                    fg,
                );
            }
        }
    }

    if hovered.is_some() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let mut action = None;
    if let Some(bar) = hovered {
        let pct = (bar.bytes as f64 / root_bytes.max(1) as f64) * 100.0;
        let (title, path_str, extra) = match bar.item {
            SunburstItem::Tile(SpecialTile::Normal(id)) => {
                let extra = if tree.is_dir(id) {
                    let fcnt = tree.dir_stats.get(&id).map(|d| d.total_files).unwrap_or(0);
                    format!(
                        "📁 {} ({} {})",
                        t("Carpeta", "Folder"),
                        format_count(fcnt),
                        t("fich.", "files")
                    )
                } else {
                    let cat = FileCategory::from_extension(tree.ext(id));
                    format!("{} {}", cat.icon(), cat.label())
                };
                (
                    tree.name(id).to_string(),
                    tree.resolve_path(id).to_string_lossy().into_owned(),
                    extra,
                )
            }
            SunburstItem::Tile(SpecialTile::FreeSpace(_, _)) => (
                t("<Espacio Libre>", "<Free Space>").into(),
                tree.name(eff_root).into(),
                String::new(),
            ),
            SunburstItem::Tile(SpecialTile::UnknownSpace(_, _)) => (
                t("<Espacio Desconocido>", "<Unknown Space>").into(),
                tree.name(eff_root).into(),
                String::new(),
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
                    "Haz doble clic en la carpeta padre para ver el detalle",
                    "Double-click parent folder to inspect details",
                )
                .into(),
            ),
        };

        response.clone().on_hover_ui_at_pointer(|ui| {
            ui.strong(&title);
            if !path_str.is_empty() {
                ui.label(RichText::new(&path_str).small().monospace());
            }
            ui.label(format!("{} ({pct:.2}%)", format_bytes(bar.bytes)));
            if !extra.is_empty() {
                ui.label(RichText::new(&extra).small().weak());
            }
        });

        let status_label = if path_str.is_empty() { &title } else { &path_str };
        action = Some(VizAction::HoverText(format!(
            "{status_label} ({} · {pct:.2}%)",
            format_bytes(bar.bytes)
        )));

        if let SunburstItem::Tile(SpecialTile::Normal(id)) = bar.item {
            if response.double_clicked() {
                if bar.is_root_bar {
                    if can_zoom_out {
                        action = Some(VizAction::ZoomOut);
                    }
                } else {
                    let zoom_target = if tree.is_dir(id) { id } else { bar.parent_dir };
                    if zoom_target.is_some() && zoom_target != eff_root {
                        action = Some(VizAction::ZoomInto(zoom_target));
                    }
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
    action
}

#[allow(clippy::too_many_arguments)]
fn collect_flame_bars(
    tree: &ScanTree,
    parent: NodeId,
    level: usize,
    max_levels: usize,
    branch_idx: Option<usize>,
    x0: f32,
    x1: f32,
    bottom_y: f32,
    row_h: f32,
    opts: &TreemapOptions,
    metric: SizeMetric,
    show_free: bool,
    show_unknown: bool,
    now_unix: i64,
    bg_rgb: [u8; 3],
    out: &mut Vec<FlameBar>,
) {
    if level >= max_levels || (x1 - x0) < 3.0 {
        return;
    }

    let mut kids: Vec<(SpecialTile, u64)> = tree
        .children(parent)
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

    if let Some(vs) = tree.volume_space.get(&parent) {
        if show_free && vs.free_bytes > 0 {
            kids.push((SpecialTile::FreeSpace(parent, vs.free_bytes), vs.free_bytes));
        }
        if show_unknown {
            let unk = vs.unknown_bytes(tree.allocated_sizes[parent.index()]);
            if unk > 0 {
                kids.push((SpecialTile::UnknownSpace(parent, unk), unk));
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

    let span = x1 - x0;
    let bar_y1 = bottom_y - (level as f32) * row_h - 1.0;
    let bar_y0 = bar_y1 - row_h + 2.0;

    let mut cx = x0;
    let mut others_bytes = 0u64;
    let mut others_count = 0usize;

    for (sibling_rank, (item, sz)) in kids.into_iter().enumerate() {
        let w = (span as f64 * (sz as f64 / total as f64)) as f32;
        if w < 2.0 {
            others_bytes = others_bytes.saturating_add(sz);
            others_count += 1;
            continue;
        }
        let nx = (cx + w).min(x1);
        let child_branch = branch_idx.unwrap_or(sibling_rank);
        let rgb = match item {
            SpecialTile::Normal(id) => pick_hierarchical_color(
                tree,
                id,
                child_branch,
                level as u8,
                opts,
                now_unix,
                bg_rgb,
            ),
            SpecialTile::FreeSpace(_, _) => {
                apply_saturation(free_space_color(opts), opts.saturation)
            }
            SpecialTile::UnknownSpace(_, _) => {
                apply_saturation(unknown_space_color(opts), opts.saturation)
            }
        };
        out.push(FlameBar {
            rect: Rect::from_min_max(Pos2::new(cx, bar_y0), Pos2::new(nx, bar_y1)),
            item: SunburstItem::Tile(item),
            parent_dir: parent,
            bytes: sz,
            rgb,
            is_root_bar: false,
        });

        if let SpecialTile::Normal(cid) = item {
            if tree.flags[cid.index()].contains(NodeFlags::IS_DIR) {
                collect_flame_bars(
                    tree,
                    cid,
                    level + 1,
                    max_levels,
                    Some(child_branch),
                    cx,
                    nx,
                    bottom_y,
                    row_h,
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
        cx = nx;
    }

    if others_count > 0 && (x1 - cx) >= 4.0 {
        let neutral = blend_rgb([138, 148, 165], bg_rgb, 0.35);
        out.push(FlameBar {
            rect: Rect::from_min_max(Pos2::new(cx, bar_y0), Pos2::new(x1, bar_y1)),
            item: SunburstItem::Others {
                count: others_count,
            },
            parent_dir: parent,
            bytes: others_bytes,
            rgb: neutral,
            is_root_bar: false,
        });
    }
}
