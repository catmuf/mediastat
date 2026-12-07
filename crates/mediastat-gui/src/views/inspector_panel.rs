use ahash::AHashSet;
use egui::{Modifiers, RichText, Ui};
use egui_extras::{Column, TableBuilder};
use mediastat_core::{
    format_aspect_ratio, format_bitrate_kbps, format_bytes, format_count, format_duration,
    format_fps, format_megapixels, format_resolution, format_timestamp_opts,
    is_previewable_image_ext, media_kind_for_extension, t, AppSettings, ExtensionInfo,
    FileCategory, MediaKind, NodeFlags, NodeId, ScanTree, SizeMetric, TreemapOptions,
};
use mediastat_scanner::{resolve_owner_single, resolve_to_unc_path};

use crate::selection::{show_node_actions_menu, NodeAction, SelectionState};
use crate::shell_actions::{
    open_terminal_at, open_with_default_app, reveal_in_explorer, show_windows_properties,
    AsyncHashState, MediaProbeManager, ThumbnailLoader,
};
use crate::theme::UiPalette;
use crate::treemap::{draw_mini_cushion_rect, extension_display_color};
use crate::views::search_view::format_ext_token;
use crate::views::sort_header_button;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightTab {
    Extensions,
    Categories,
    Inspector,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtSortColumn {
    Ext,
    Size,
    Percent,
    Files,
}

pub struct ExtensionsScope<'a> {
    pub entries: &'a [ExtensionInfo],
    pub total_logical_bytes: u64,
    pub total_allocated_bytes: u64,
    pub total_files: u64,
    pub filter_summary: String,
    pub has_include_exts: bool,
    pub has_selected_categories: bool,
}

pub enum RightPanelAction {
    SearchExtensions(Vec<String>),
    FilterSearchIncludeExtensions {
        exts: Vec<String>,
        append: bool,
    },
    FilterSearchExcludeExtensions(Vec<String>),
    SearchCategories(Vec<FileCategory>),
    FilterSearchCategories {
        cats: Vec<FileCategory>,
        append: bool,
    },
    ExportExtensionFiles {
        ext_ids: Vec<u16>,
        use_search_scope: bool,
    },
    ExcludeExtensionsInPreScan(Vec<String>),
    CopyExtensionsText {
        text: String,
        is_tsv: bool,
    },
    Node(NodeAction),
}

/// Multi-selection state for the Extensions panel (checkboxes, Ctrl+Click, Shift+Click range,
/// category selection, and simultaneous Map highlighting).
#[derive(Debug, Clone)]
pub struct ExtensionSelectionState {
    selected: AHashSet<u16>,
    order: Vec<u16>,
    anchor: Option<u16>,
    pub highlight_on_map: bool,
}

impl Default for ExtensionSelectionState {
    fn default() -> Self {
        Self {
            selected: AHashSet::new(),
            order: Vec::new(),
            anchor: None,
            highlight_on_map: true,
        }
    }
}

impl ExtensionSelectionState {
    pub fn is_empty(&self) -> bool {
        self.selected.is_empty()
    }

    pub fn len(&self) -> usize {
        self.selected.len()
    }

    pub fn contains(&self, id: u16) -> bool {
        self.selected.contains(&id)
    }

    pub fn ids(&self) -> &[u16] {
        &self.order
    }

    pub fn selected_set(&self) -> &AHashSet<u16> {
        &self.selected
    }

    pub fn clear(&mut self) {
        self.selected.clear();
        self.order.clear();
        self.anchor = None;
    }

    pub fn select_single(&mut self, id: u16) {
        self.selected.clear();
        self.order.clear();
        self.selected.insert(id);
        self.order.push(id);
        self.anchor = Some(id);
    }

    pub fn toggle(&mut self, id: u16) {
        if self.selected.remove(&id) {
            self.order.retain(|&x| x != id);
            if self.anchor == Some(id) {
                self.anchor = self.order.last().copied();
            }
        } else {
            self.selected.insert(id);
            self.order.push(id);
            self.anchor = Some(id);
        }
    }

    pub fn set_checked(&mut self, id: u16, checked: bool) {
        if checked {
            if self.selected.insert(id) {
                self.order.push(id);
            }
            self.anchor = Some(id);
        } else if self.selected.remove(&id) {
            self.order.retain(|&x| x != id);
            if self.anchor == Some(id) {
                self.anchor = self.order.last().copied();
            }
        }
    }

    pub fn handle_click(&mut self, id: u16, mods: Modifiers, visible_ids: &[u16]) {
        if mods.shift {
            let anchor = self.anchor.unwrap_or(id);
            let pos_a = visible_ids.iter().position(|&x| x == anchor);
            let pos_b = visible_ids.iter().position(|&x| x == id);
            if let (Some(a), Some(b)) = (pos_a, pos_b) {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                if !mods.ctrl && !mods.command {
                    self.selected.clear();
                    self.order.clear();
                }
                for &vid in &visible_ids[lo..=hi] {
                    if self.selected.insert(vid) {
                        self.order.push(vid);
                    }
                }
                return;
            }
        }
        if mods.ctrl || mods.command {
            self.toggle(id);
        } else if self.len() == 1 && self.contains(id) {
            // Classic WinDirStat single-click toggle off
            self.clear();
        } else {
            self.select_single(id);
        }
    }

    /// Preserve multi-selection when right-clicking an already-selected extension,
    /// otherwise switch selection to the clicked extension.
    pub fn ensure_for_context_menu(&mut self, id: u16) {
        if !self.contains(id) {
            self.select_single(id);
        }
    }

    pub fn select_all(&mut self, visible_ids: &[u16]) {
        for &id in visible_ids {
            if self.selected.insert(id) {
                self.order.push(id);
            }
        }
        if let Some(&last) = visible_ids.last() {
            self.anchor = Some(last);
        }
    }

    pub fn invert(&mut self, visible_ids: &[u16]) {
        for &id in visible_ids {
            self.toggle(id);
        }
    }

    pub fn select_category(&mut self, cat: FileCategory, visible_entries: &[&ExtensionInfo]) {
        self.clear();
        for info in visible_entries {
            if FileCategory::from_extension(&info.ext) == cat && self.selected.insert(info.id) {
                self.order.push(info.id);
            }
        }
        self.anchor = self.order.last().copied();
    }
}

pub struct RightPanelState {
    pub active_tab: RightTab,
    pub ext_selection: ExtensionSelectionState,
    pub ext_sort_col: ExtSortColumn,
    pub ext_sort_desc: bool,
    pub expanded_categories: AHashSet<FileCategory>,
    pub cat_sort_col: ExtSortColumn,
    pub cat_sort_desc: bool,
    cat_anchor: Option<FileCategory>,
    pub force_global_extensions: bool,
    pub hash_state: AsyncHashState,
    cached_owner_node: Option<NodeId>,
    cached_owner_str: Option<String>,
}

impl Default for RightPanelState {
    fn default() -> Self {
        Self {
            active_tab: RightTab::Extensions,
            ext_selection: ExtensionSelectionState::default(),
            ext_sort_col: ExtSortColumn::Size,
            ext_sort_desc: true,
            expanded_categories: AHashSet::new(),
            cat_sort_col: ExtSortColumn::Size,
            cat_sort_desc: true,
            cat_anchor: None,
            force_global_extensions: false,
            hash_state: AsyncHashState::default(),
            cached_owner_node: None,
            cached_owner_str: None,
        }
    }
}

impl RightPanelState {
    /// Active extension IDs to highlight on Treemap / Sunburst / Flame Graph.
    pub fn highlighted_ext_ids(&self) -> Option<&AHashSet<u16>> {
        if self.ext_selection.highlight_on_map && !self.ext_selection.is_empty() {
            Some(self.ext_selection.selected_set())
        } else {
            None
        }
    }

    /// Clear transient extension/category selection state when a new scan or snapshot is loaded.
    pub fn clear_for_new_tree(&mut self) {
        self.ext_selection.clear();
        self.expanded_categories.clear();
        self.cat_anchor = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        tree: &ScanTree,
        selection: &mut SelectionState,
        thumb_loader: &mut ThumbnailLoader,
        media_probe: &mut MediaProbeManager,
        settings: &AppSettings,
        read_only_locked: bool,
        float_ext: &mut bool,
        search_scope: Option<ExtensionsScope<'_>>,
    ) -> Option<RightPanelAction> {
        self.hash_state.poll();

        let ext_lbl = if let Some(sc) = search_scope.as_ref().filter(|_| !self.force_global_extensions) {
            format!(
                "🎨 Ext. ({})",
                format_count(sc.entries.len() as u64)
            )
        } else {
            "🎨 Ext.".to_string()
        };
        let cat_lbl = t("📂 Categorías", "📂 Categories");
        let inspector_lbl = if selection.len() > 1 {
            format!("🔎 Insp. ({})", selection.len())
        } else {
            "🔎 Inspector".to_string()
        };

        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.active_tab, RightTab::Extensions, ext_lbl)
                .on_hover_text(t("Lista de extensiones", "Extensions list"));
            ui.selectable_value(&mut self.active_tab, RightTab::Categories, cat_lbl)
                .on_hover_text(t(
                    "Extensiones agrupadas por categoría (desplegables con multi-selección)",
                    "Extensions grouped by category (expandable with multi-selection)",
                ));
            ui.selectable_value(&mut self.active_tab, RightTab::Inspector, inspector_lbl);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (icon, tip) = if *float_ext {
                    (
                        "↙",
                        t(
                            "Acoplar panel de Extensiones/Inspector al layout principal",
                            "Dock Extensions/Inspector pane back into main layout",
                        ),
                    )
                } else {
                    (
                        "↗",
                        t(
                            "Desacoplar como ventana libre independiente del SO",
                            "Detach as a free OS window",
                        ),
                    )
                };
                if ui.button(icon).on_hover_text(tip).clicked() {
                    *float_ext = !*float_ext;
                }
            });
        });
        ui.separator();

        match self.active_tab {
            RightTab::Extensions => self.show_extensions(
                ui,
                tree,
                settings.size_metric,
                &settings.treemap,
                settings.group_minor_extensions,
                search_scope,
            ),
            RightTab::Categories => self.show_categories(
                ui,
                tree,
                settings.size_metric,
                &settings.treemap,
                search_scope,
            ),
            RightTab::Inspector => self
                .show_inspector(
                    ui,
                    ctx,
                    tree,
                    selection,
                    thumb_loader,
                    media_probe,
                    settings,
                    read_only_locked,
                )
                .map(RightPanelAction::Node),
        }
    }

    fn show_extensions(
        &mut self,
        ui: &mut Ui,
        tree: &ScanTree,
        metric: SizeMetric,
        opts: &TreemapOptions,
        group_minor: bool,
        search_scope: Option<ExtensionsScope<'_>>,
    ) -> Option<RightPanelAction> {
        let mut action: Option<RightPanelAction> = None;
        let using_search_scope = search_scope.is_some() && !self.force_global_extensions;
        let has_include_exts = search_scope
            .as_ref()
            .is_some_and(|sc| sc.has_include_exts);
        let (total, scope_pool): (u64, Vec<&ExtensionInfo>) =
            if let Some(sc) = search_scope.as_ref().filter(|_| !self.force_global_extensions) {
                let tot = match metric {
                    SizeMetric::Logical => sc.total_logical_bytes,
                    SizeMetric::AllocatedOnDisk => sc.total_allocated_bytes,
                }
                .max(1);
                (tot, sc.entries.iter().filter(|e| e.file_count > 0).collect())
            } else {
                (
                    tree.size_for_metric(NodeId::ROOT, metric).max(1),
                    tree.extensions
                        .entries()
                        .iter()
                        .filter(|e| e.file_count > 0)
                        .collect(),
                )
            };

        let mut exts: Vec<&ExtensionInfo> = scope_pool.clone();

        sort_extensions(&mut exts, metric, self.ext_sort_col, self.ext_sort_desc);

        let mut minor_count = 0u64;
        let mut minor_bytes = 0u64;
        if group_minor {
            let threshold = total / 1000; // <0.1%
            exts.retain(|e| {
                let b = ext_bytes_for_metric(e, metric);
                if b < threshold {
                    minor_count += e.file_count;
                    minor_bytes = minor_bytes.saturating_add(b);
                    false
                } else {
                    true
                }
            });
        }

        // Resolve selected entries in the active scope (preserves selection across quick filter typing)
        let selected_entries: Vec<&ExtensionInfo> = self
            .ext_selection
            .ids()
            .iter()
            .filter_map(|&id| scope_pool.iter().copied().find(|e| e.id == id))
            .collect();
        let visible_ids: Vec<u16> = exts.iter().map(|e| e.id).collect();

        let pal = UiPalette::of(ui);
        if let Some(sc) = &search_scope {
            let accent = if using_search_scope {
                pal.info
            } else {
                pal.teal
            };
            egui::Frame::NONE
                .fill(pal.chip_fill(accent))
                .stroke(pal.chip_stroke(accent))
                .corner_radius(4.0)
                .inner_margin(egui::Margin::symmetric(6, 4))
                .show(ui, |ui| {
                    ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
                    ui.spacing_mut().interact_size.y = 20.0;
                    ui.horizontal_wrapped(|ui| {
                        if using_search_scope {
                            ui.label(
                                RichText::new(format!(
                                    "🔍 {} ({} {} · {} {})",
                                    t("Filtro", "Filter"),
                                    format_count(sc.entries.len() as u64),
                                    t("ext.", "exts"),
                                    format_count(sc.total_files),
                                    t("fich.", "files"),
                                ))
                                .small()
                                .strong()
                                .color(accent),
                            )
                            .on_hover_text(&sc.filter_summary);
                            if ui
                                .button(t("🌐 Todo", "🌐 All"))
                                .on_hover_text(t(
                                    "Ver extensiones de todo el escaneo",
                                    "View extensions across the entire scan",
                                ))
                                .clicked()
                            {
                                self.force_global_extensions = true;
                            }
                            if !exts.is_empty()
                                && ui
                                    .button("📊 TSV")
                                    .on_hover_text(t(
                                        "Copiar tabla de extensiones (TSV para Excel)",
                                        "Copy extensions table (TSV for Excel)",
                                    ))
                                    .clicked()
                            {
                                action = Some(RightPanelAction::CopyExtensionsText {
                                    text: format_extensions_tsv(
                                        &exts,
                                        total,
                                        metric,
                                        minor_count,
                                        minor_bytes,
                                    ),
                                    is_tsv: true,
                                });
                            }
                        } else {
                            ui.label(
                                RichText::new(t("🌐 Todo el escaneo", "🌐 Entire scan"))
                                    .small()
                                    .strong()
                                    .color(accent),
                            );
                            if ui
                                .button(t("🔍 Ver filtro", "🔍 Show filter"))
                                .on_hover_text(t(
                                    "Volver al desglose de extensiones de la búsqueda activa",
                                    "Return to extensions breakdown of the active search",
                                ))
                                .clicked()
                            {
                                self.force_global_extensions = false;
                            }
                        }
                    });
                    if using_search_scope && !sc.filter_summary.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&sc.filter_summary).small().weak(),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&sc.filter_summary);
                    }
                });
            ui.add_space(4.0);
        }

        // Combined selection summary bar + instant batch actions
        if !selected_entries.is_empty() {
            let sel_bytes: u64 = selected_entries
                .iter()
                .map(|e| ext_bytes_for_metric(e, metric))
                .sum();
            let sel_files: u64 = selected_entries.iter().map(|e| e.file_count).sum();
            let sel_pct = (sel_bytes as f64 / total as f64) * 100.0;
            let sel_ext_names: Vec<String> =
                selected_entries.iter().map(|e| e.ext.clone()).collect();
            let sel_ext_ids: Vec<u16> = selected_entries.iter().map(|e| e.id).collect();
            let accent = if self.ext_selection.highlight_on_map {
                pal.warning
            } else {
                pal.accent
            };
            egui::Frame::NONE
                .fill(pal.chip_fill(accent))
                .stroke(pal.chip_stroke(accent))
                .corner_radius(4.0)
                .inner_margin(egui::Margin::symmetric(6, 4))
                .show(ui, |ui| {
                    ui.spacing_mut().button_padding = egui::vec2(5.0, 2.0);
                    ui.spacing_mut().interact_size.y = 20.0;
                    ui.label(
                        RichText::new(format!(
                            "✓ {} {} · {} ({sel_pct:.1}%) · {} {}",
                            format_count(selected_entries.len() as u64),
                            t("ext.", "exts"),
                            format_bytes(sel_bytes),
                            format_count(sel_files),
                            t("fich.", "files"),
                        ))
                        .small()
                        .strong()
                        .color(accent),
                    );
                    ui.horizontal_wrapped(|ui| {
                        if using_search_scope {
                            if ui
                                .button(t("🎯 Filtrar", "🎯 Filter"))
                                .on_hover_text(t(
                                    "Filtrar la búsqueda actual por las extensiones seleccionadas",
                                    "Filter current search to the selected extensions",
                                ))
                                .clicked()
                            {
                                action = Some(RightPanelAction::FilterSearchIncludeExtensions {
                                    exts: sel_ext_names.clone(),
                                    append: false,
                                });
                            }
                        } else if ui
                            .button(t("🔍 Buscar", "🔍 Search"))
                            .on_hover_text(t(
                                "Buscar todos los ficheros de las extensiones seleccionadas",
                                "Search all files matching the selected extensions",
                            ))
                            .clicked()
                        {
                            action = Some(RightPanelAction::SearchExtensions(sel_ext_names.clone()));
                        }
                        if ui
                            .button(t("🚫 Excluir", "🚫 Exclude"))
                            .on_hover_text(t(
                                "Excluir las extensiones seleccionadas en Búsqueda",
                                "Exclude the selected extensions in Search",
                            ))
                            .clicked()
                        {
                            action = Some(RightPanelAction::FilterSearchExcludeExtensions(
                                sel_ext_names.clone(),
                            ));
                        }
                        if ui
                            .button("📤")
                            .on_hover_text(t(
                                "Exportar ficheros de las extensiones seleccionadas (Excel .xlsx / CSV / ...)",
                                "Export files of the selected extensions (Excel .xlsx / CSV / ...)",
                            ))
                            .clicked()
                        {
                            action = Some(RightPanelAction::ExportExtensionFiles {
                                ext_ids: sel_ext_ids.clone(),
                                use_search_scope: using_search_scope,
                            });
                        }
                        let map_lbl = if self.ext_selection.highlight_on_map {
                            t("🎨 Mapa ✓", "🎨 Map ✓")
                        } else {
                            t("🎨 Mapa", "🎨 Map")
                        };
                        if ui
                            .selectable_label(self.ext_selection.highlight_on_map, map_lbl)
                            .on_hover_text(t(
                                "Activar o pausar el resaltado de extensiones seleccionadas en el Mapa",
                                "Toggle highlighting of selected extensions on the Map",
                            ))
                            .clicked()
                        {
                            self.ext_selection.highlight_on_map =
                                !self.ext_selection.highlight_on_map;
                        }
                        if ui
                            .button("✕")
                            .on_hover_text(t(
                                "Limpiar selección de extensiones",
                                "Clear extension selection",
                            ))
                            .clicked()
                        {
                            self.ext_selection.clear();
                        }
                    });
                });
            ui.add_space(4.0);
        }

        let extra_minor_row = usize::from(minor_count > 0);
        let total_rows = exts.len() + extra_minor_row;
        if total_rows == 0 {
            ui.vertical_centered(|ui| {
                ui.add_space(28.0);
                let msg = if using_search_scope {
                    t(
                        "No hay ficheros que coincidan con los filtros de búsqueda actuales.",
                        "No files match the current search filters.",
                    )
                } else {
                    t("Sin extensiones.", "No extensions.")
                };
                ui.label(RichText::new(msg).weak());
            });
            return action;
        }

        let all_visible_selected = !visible_ids.is_empty()
            && visible_ids
                .iter()
                .all(|&id| self.ext_selection.contains(id));

        let mut sort_clicked: Option<ExtSortColumn> = None;
        let mut master_toggle: Option<bool> = None;
        let mut pending_check: Option<(u16, bool)> = None;
        let mut pending_click: Option<(u16, Modifiers)> = None;
        let mut pending_dblclick: Option<String> = None;
        let mut pending_rclick: Option<u16> = None;
        let mut pending_sel_op: Option<ExtSelectionOp> = None;

        egui::ScrollArea::horizontal()
            .id_salt("ext_table_hscroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
        TableBuilder::new(ui)
            .id_salt("ext_table_v3")
            .striped(true)
            .resizable(true)
            .min_scrolled_height(0.0)
            .auto_shrink([false, false])
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::exact(22.0)) // Multi-select checkbox
            .column(Column::initial(112.0).at_least(84.0).clip(true)) // Ext
            .column(Column::initial(78.0).at_least(64.0)) // Size
            .column(Column::initial(48.0).at_least(40.0)) // %
            .column(Column::remainder().at_least(62.0)) // Files
            .header(24.0, |mut h| {
                h.col(|ui| {
                    let mut all_chk = all_visible_selected;
                    if ui
                        .checkbox(&mut all_chk, "")
                        .on_hover_text(t(
                            "Seleccionar / deseleccionar todas las extensiones visibles",
                            "Select / deselect all visible extensions",
                        ))
                        .changed()
                    {
                        master_toggle = Some(all_chk);
                    }
                });
                h.col(|ui| {
                    if sort_header_button(ui, "Ext", self.ext_sort_col == ExtSortColumn::Ext, self.ext_sort_desc) {
                        sort_clicked = Some(ExtSortColumn::Ext);
                    }
                });
                h.col(|ui| {
                    if sort_header_button(ui, t("Tamaño", "Size"), self.ext_sort_col == ExtSortColumn::Size, self.ext_sort_desc) {
                        sort_clicked = Some(ExtSortColumn::Size);
                    }
                });
                h.col(|ui| {
                    if sort_header_button(ui, "%", self.ext_sort_col == ExtSortColumn::Percent, self.ext_sort_desc) {
                        sort_clicked = Some(ExtSortColumn::Percent);
                    }
                });
                h.col(|ui| {
                    if sort_header_button(ui, t("Ficheros", "Files"), self.ext_sort_col == ExtSortColumn::Files, self.ext_sort_desc) {
                        sort_clicked = Some(ExtSortColumn::Files);
                    }
                });
            })
            .body(|body| {
                body.rows(22.0, total_rows, |mut row| {
                    let ri = row.index();
                    if ri >= exts.len() {
                        row.col(|_| {});
                        row.col(|ui| {
                            ui.label(RichText::new(t("<Otros>", "<Others>")).italics().weak());
                        });
                        row.col(|ui| {
                            ui.label(format_bytes(minor_bytes));
                        });
                        row.col(|ui| {
                            ui.label(format!("{:.1}%", (minor_bytes as f64 / total as f64) * 100.0));
                        });
                        row.col(|ui| {
                            ui.label(format_count(minor_count));
                        });
                        return;
                    }
                    let info = exts[ri];
                    let bytes = ext_bytes_for_metric(info, metric);
                    let is_sel = self.ext_selection.contains(info.id);
                    row.set_selected(is_sel);

                    let cat = FileCategory::from_extension(&info.ext);
                    let name = ext_display_name(&info.ext);
                    let hover_tip = format!(
                        "{} {} — {}",
                        cat.icon(),
                        cat.label(),
                        t(
                            "Clic/Ctrl/Shift para multi-seleccionar · Doble clic para filtrar/buscar · Clic derecho para acciones",
                            "Click/Ctrl/Shift to multi-select · Double-click to filter/search · Right-click for actions"
                        )
                    );

                    // Precompute context menu targets for this row (respects active multi-selection)
                    let menu_targets: Vec<&ExtensionInfo> = if is_sel && !selected_entries.is_empty() {
                        selected_entries.clone()
                    } else {
                        vec![info]
                    };

                    // Col 0: Checkbox
                    row.col(|ui| {
                        let mut chk = is_sel;
                        if ui.checkbox(&mut chk, "").changed() {
                            pending_check = Some((info.id, chk));
                        }
                    });

                    // Col 1: Cushion + Extension name
                    row.col(|ui| {
                        let rgb = extension_display_color(tree, info.id, opts);
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(14.0, 12.0), egui::Sense::hover());
                        draw_mini_cushion_rect(ui.painter(), rect, rgb, opts);

                        let resp = ui
                            .selectable_label(is_sel, &name)
                            .on_hover_text(&hover_tip);
                        wire_ext_cell_response(
                            resp,
                            info,
                            cat,
                            &menu_targets,
                            &exts,
                            total,
                            metric,
                            minor_count,
                            minor_bytes,
                            using_search_scope,
                            has_include_exts,
                            &self.ext_selection,
                            &mut pending_click,
                            &mut pending_dblclick,
                            &mut pending_rclick,
                            &mut pending_sel_op,
                            &mut action,
                        );
                    });

                    // Col 2: Size
                    row.col(|ui| {
                        let resp = ui.add(
                            egui::Label::new(format_bytes(bytes)).sense(egui::Sense::click()),
                        );
                        wire_ext_cell_response(
                            resp,
                            info,
                            cat,
                            &menu_targets,
                            &exts,
                            total,
                            metric,
                            minor_count,
                            minor_bytes,
                            using_search_scope,
                            has_include_exts,
                            &self.ext_selection,
                            &mut pending_click,
                            &mut pending_dblclick,
                            &mut pending_rclick,
                            &mut pending_sel_op,
                            &mut action,
                        );
                    });

                    // Col 3: %
                    row.col(|ui| {
                        let pct = (bytes as f64 / total as f64) * 100.0;
                        let resp = ui.add(
                            egui::Label::new(format!("{pct:.1}%")).sense(egui::Sense::click()),
                        );
                        wire_ext_cell_response(
                            resp,
                            info,
                            cat,
                            &menu_targets,
                            &exts,
                            total,
                            metric,
                            minor_count,
                            minor_bytes,
                            using_search_scope,
                            has_include_exts,
                            &self.ext_selection,
                            &mut pending_click,
                            &mut pending_dblclick,
                            &mut pending_rclick,
                            &mut pending_sel_op,
                            &mut action,
                        );
                    });

                    // Col 4: Files
                    row.col(|ui| {
                        let resp = ui.add(
                            egui::Label::new(format_count(info.file_count))
                                .sense(egui::Sense::click()),
                        );
                        wire_ext_cell_response(
                            resp,
                            info,
                            cat,
                            &menu_targets,
                            &exts,
                            total,
                            metric,
                            minor_count,
                            minor_bytes,
                            using_search_scope,
                            has_include_exts,
                            &self.ext_selection,
                            &mut pending_click,
                            &mut pending_dblclick,
                            &mut pending_rclick,
                            &mut pending_sel_op,
                            &mut action,
                        );
                    });
                });
            });
            });

        if let Some(chk_all) = master_toggle {
            if chk_all {
                self.ext_selection.select_all(&visible_ids);
            } else {
                for &id in &visible_ids {
                    self.ext_selection.set_checked(id, false);
                }
            }
        }
        if let Some((id, chk)) = pending_check {
            self.ext_selection.set_checked(id, chk);
        }
        if let Some((id, mods)) = pending_click {
            self.ext_selection.handle_click(id, mods, &visible_ids);
        }
        if let Some(id) = pending_rclick {
            self.ext_selection.ensure_for_context_menu(id);
        }
        if let Some(op) = pending_sel_op {
            match op {
                ExtSelectionOp::SelectAllVisible => self.ext_selection.select_all(&visible_ids),
                ExtSelectionOp::InvertVisible => self.ext_selection.invert(&visible_ids),
                ExtSelectionOp::SelectCategory(cat) => {
                    self.ext_selection.select_category(cat, &exts);
                }
                ExtSelectionOp::Clear => self.ext_selection.clear(),
                ExtSelectionOp::HighlightSet(id, enable) => {
                    if enable {
                        self.ext_selection.ensure_for_context_menu(id);
                        self.ext_selection.highlight_on_map = true;
                    } else {
                        self.ext_selection.highlight_on_map = false;
                    }
                }
            }
        }
        if let Some(ext) = pending_dblclick {
            action = Some(if using_search_scope {
                RightPanelAction::FilterSearchIncludeExtensions {
                    exts: vec![ext],
                    append: false,
                }
            } else {
                RightPanelAction::SearchExtensions(vec![ext])
            });
        }
        if let Some(col) = sort_clicked {
            if self.ext_sort_col == col {
                self.ext_sort_desc = !self.ext_sort_desc;
            } else {
                self.ext_sort_col = col;
                self.ext_sort_desc = !matches!(col, ExtSortColumn::Ext);
            }
        }

        action
    }

    fn show_categories(
        &mut self,
        ui: &mut Ui,
        tree: &ScanTree,
        metric: SizeMetric,
        opts: &TreemapOptions,
        search_scope: Option<ExtensionsScope<'_>>,
    ) -> Option<RightPanelAction> {
        let mut action: Option<RightPanelAction> = None;
        let using_search_scope = search_scope.is_some() && !self.force_global_extensions;
        let has_include_exts = search_scope
            .as_ref()
            .is_some_and(|sc| sc.has_include_exts);
        let has_selected_categories = search_scope
            .as_ref()
            .is_some_and(|sc| sc.has_selected_categories);

        let (total, scope_pool): (u64, Vec<&ExtensionInfo>) =
            if let Some(sc) = search_scope.as_ref().filter(|_| !self.force_global_extensions) {
                let tot = match metric {
                    SizeMetric::Logical => sc.total_logical_bytes,
                    SizeMetric::AllocatedOnDisk => sc.total_allocated_bytes,
                }
                .max(1);
                (tot, sc.entries.iter().filter(|e| e.file_count > 0).collect())
            } else {
                (
                    tree.size_for_metric(NodeId::ROOT, metric).max(1),
                    tree.extensions
                        .entries()
                        .iter()
                        .filter(|e| e.file_count > 0)
                        .collect(),
                )
            };

        let groups = build_category_groups(
            &scope_pool,
            metric,
            self.cat_sort_col,
            self.cat_sort_desc,
            "",
        );

        let selected_entries: Vec<&ExtensionInfo> = self
            .ext_selection
            .ids()
            .iter()
            .filter_map(|&id| scope_pool.iter().copied().find(|e| e.id == id))
            .collect();

        // Check whether current selection corresponds cleanly to 1+ complete categories
        let full_selected_cats: Option<Vec<FileCategory>> = if selected_entries.is_empty() {
            None
        } else {
            let mut full_cats = Vec::new();
            let mut covered_count = 0usize;
            for g in &groups {
                if category_check_state(g, &self.ext_selection) == CategoryCheckState::Checked {
                    full_cats.push(g.category);
                    covered_count += g.exts.len();
                }
            }
            if !full_cats.is_empty() && covered_count == selected_entries.len() {
                Some(full_cats)
            } else {
                None
            }
        };

        let pal = UiPalette::of(ui);
        if let Some(sc) = &search_scope {
            let accent = if using_search_scope {
                pal.info
            } else {
                pal.teal
            };
            egui::Frame::NONE
                .fill(pal.chip_fill(accent))
                .stroke(pal.chip_stroke(accent))
                .corner_radius(4.0)
                .inner_margin(egui::Margin::symmetric(6, 4))
                .show(ui, |ui| {
                    ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
                    ui.spacing_mut().interact_size.y = 20.0;
                    ui.horizontal_wrapped(|ui| {
                        if using_search_scope {
                            ui.label(
                                RichText::new(format!(
                                    "🔍 {} ({} {} · {} {})",
                                    t("Filtro", "Filter"),
                                    groups.len(),
                                    t("cat.", "cats"),
                                    format_count(sc.total_files),
                                    t("fich.", "files"),
                                ))
                                .small()
                                .strong()
                                .color(accent),
                            )
                            .on_hover_text(&sc.filter_summary);
                            if ui
                                .button(t("🌐 Todo", "🌐 All"))
                                .on_hover_text(t(
                                    "Ver categorías de todo el escaneo",
                                    "View categories across the entire scan",
                                ))
                                .clicked()
                            {
                                self.force_global_extensions = true;
                            }
                            if !groups.is_empty()
                                && ui
                                    .button("📊 TSV")
                                    .on_hover_text(t(
                                        "Copiar resumen de categorías (TSV para Excel)",
                                        "Copy categories summary (TSV for Excel)",
                                    ))
                                    .clicked()
                            {
                                action = Some(RightPanelAction::CopyExtensionsText {
                                    text: format_categories_tsv(&groups, total),
                                    is_tsv: true,
                                });
                            }
                        } else {
                            ui.label(
                                RichText::new(t("🌐 Todo el escaneo", "🌐 Entire scan"))
                                    .small()
                                    .strong()
                                    .color(accent),
                            );
                            if ui
                                .button(t("🔍 Ver filtro", "🔍 Show filter"))
                                .on_hover_text(t(
                                    "Volver al desglose de categorías de la búsqueda activa",
                                    "Return to categories breakdown of the active search",
                                ))
                                .clicked()
                            {
                                self.force_global_extensions = false;
                            }
                        }
                    });
                    if using_search_scope && !sc.filter_summary.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&sc.filter_summary).small().weak(),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&sc.filter_summary);
                    }
                });
            ui.add_space(4.0);
        }

        // Combined selection summary bar (shared with Extensions tab)
        if !selected_entries.is_empty() {
            let sel_bytes: u64 = selected_entries
                .iter()
                .map(|e| ext_bytes_for_metric(e, metric))
                .sum();
            let sel_files: u64 = selected_entries.iter().map(|e| e.file_count).sum();
            let sel_pct = (sel_bytes as f64 / total as f64) * 100.0;
            let sel_ext_names: Vec<String> =
                selected_entries.iter().map(|e| e.ext.clone()).collect();
            let sel_ext_ids: Vec<u16> = selected_entries.iter().map(|e| e.id).collect();
            let accent = if self.ext_selection.highlight_on_map {
                pal.warning
            } else {
                pal.accent
            };
            let summary_head = if let Some(cats) = &full_selected_cats {
                format!(
                    "✓ {} {} ({} {}) · {} ({sel_pct:.1}%) · {} {}",
                    cats.len(),
                    t("cat.", "cats"),
                    format_count(selected_entries.len() as u64),
                    t("ext.", "exts"),
                    format_bytes(sel_bytes),
                    format_count(sel_files),
                    t("fich.", "files"),
                )
            } else {
                format!(
                    "✓ {} {} · {} ({sel_pct:.1}%) · {} {}",
                    format_count(selected_entries.len() as u64),
                    t("ext.", "exts"),
                    format_bytes(sel_bytes),
                    format_count(sel_files),
                    t("fich.", "files"),
                )
            };
            egui::Frame::NONE
                .fill(pal.chip_fill(accent))
                .stroke(pal.chip_stroke(accent))
                .corner_radius(4.0)
                .inner_margin(egui::Margin::symmetric(6, 4))
                .show(ui, |ui| {
                    ui.spacing_mut().button_padding = egui::vec2(5.0, 2.0);
                    ui.spacing_mut().interact_size.y = 20.0;
                    ui.label(RichText::new(summary_head).small().strong().color(accent));
                    ui.horizontal_wrapped(|ui| {
                        if using_search_scope {
                            if ui
                                .button(t("🎯 Filtrar", "🎯 Filter"))
                                .on_hover_text(t(
                                    "Filtrar la búsqueda actual por la selección",
                                    "Filter current search to the selection",
                                ))
                                .clicked()
                            {
                                action = Some(if let Some(cats) = full_selected_cats.clone() {
                                    RightPanelAction::FilterSearchCategories {
                                        cats,
                                        append: false,
                                    }
                                } else {
                                    RightPanelAction::FilterSearchIncludeExtensions {
                                        exts: sel_ext_names.clone(),
                                        append: false,
                                    }
                                });
                            }
                        } else if ui
                            .button(t("🔍 Buscar", "🔍 Search"))
                            .on_hover_text(t(
                                "Buscar todos los ficheros de la selección",
                                "Search all files matching the selection",
                            ))
                            .clicked()
                        {
                            action = Some(if let Some(cats) = full_selected_cats.clone() {
                                RightPanelAction::SearchCategories(cats)
                            } else {
                                RightPanelAction::SearchExtensions(sel_ext_names.clone())
                            });
                        }
                        if ui
                            .button(t("🚫 Excluir", "🚫 Exclude"))
                            .on_hover_text(t(
                                "Excluir las extensiones seleccionadas en Búsqueda",
                                "Exclude the selected extensions in Search",
                            ))
                            .clicked()
                        {
                            action = Some(RightPanelAction::FilterSearchExcludeExtensions(
                                sel_ext_names.clone(),
                            ));
                        }
                        if ui
                            .button("📤")
                            .on_hover_text(t(
                                "Exportar ficheros de la selección (Excel .xlsx / CSV / ...)",
                                "Export files of the selection (Excel .xlsx / CSV / ...)",
                            ))
                            .clicked()
                        {
                            action = Some(RightPanelAction::ExportExtensionFiles {
                                ext_ids: sel_ext_ids.clone(),
                                use_search_scope: using_search_scope,
                            });
                        }
                        let map_lbl = if self.ext_selection.highlight_on_map {
                            t("🎨 Mapa ✓", "🎨 Map ✓")
                        } else {
                            t("🎨 Mapa", "🎨 Map")
                        };
                        if ui
                            .selectable_label(self.ext_selection.highlight_on_map, map_lbl)
                            .on_hover_text(t(
                                "Activar o pausar el resaltado de extensiones seleccionadas en el Mapa",
                                "Toggle highlighting of selected extensions on the Map",
                            ))
                            .clicked()
                        {
                            self.ext_selection.highlight_on_map =
                                !self.ext_selection.highlight_on_map;
                        }
                        if ui
                            .button("✕")
                            .on_hover_text(t("Limpiar selección", "Clear selection"))
                            .clicked()
                        {
                            self.ext_selection.clear();
                        }
                    });
                });
            ui.add_space(4.0);
        }

        if groups.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(28.0);
                let msg = if using_search_scope {
                    t(
                        "No hay ficheros que coincidan con los filtros de búsqueda actuales.",
                        "No files match the current search filters.",
                    )
                } else {
                    t("Sin categorías.", "No categories.")
                };
                ui.label(RichText::new(msg).weak());
            });
            return action;
        }

        // Flatten visible rows (Category headers + expanded child extensions)
        let mut flat_rows: Vec<CategoryTableRow<'_>> = Vec::with_capacity(groups.len() * 4);
        let mut all_visible_ext_ids: Vec<u16> = Vec::new();
        let mut all_visible_ext_refs: Vec<&ExtensionInfo> = Vec::new();
        for (gi, g) in groups.iter().enumerate() {
            flat_rows.push(CategoryTableRow::Category(gi));
            for &e in &g.exts {
                all_visible_ext_ids.push(e.id);
                all_visible_ext_refs.push(e);
            }
            if self.expanded_categories.contains(&g.category) {
                for &e in &g.exts {
                    flat_rows.push(CategoryTableRow::Extension(gi, e));
                }
            }
        }
        let visible_child_ids: Vec<u16> = flat_rows
            .iter()
            .filter_map(|r| match r {
                CategoryTableRow::Extension(_, e) => Some(e.id),
                CategoryTableRow::Category(_) => None,
            })
            .collect();

        let all_visible_selected = !all_visible_ext_ids.is_empty()
            && all_visible_ext_ids
                .iter()
                .all(|&id| self.ext_selection.contains(id));

        let mut sort_clicked: Option<ExtSortColumn> = None;
        let mut master_toggle: Option<bool> = None;
        let mut toggle_expand: Option<FileCategory> = None;
        let mut pending_cat_check: Option<(usize, bool)> = None;
        let mut pending_cat_click: Option<(usize, Modifiers)> = None;
        let mut pending_cat_dblclick: Option<FileCategory> = None;
        let mut pending_cat_rclick: Option<usize> = None;
        let mut pending_cat_op: Option<CatTreeOp> = None;
        let mut pending_ext_check: Option<(u16, bool)> = None;
        let mut pending_ext_click: Option<(u16, Modifiers)> = None;
        let mut pending_ext_dblclick: Option<String> = None;
        let mut pending_ext_rclick: Option<u16> = None;
        let mut pending_ext_op: Option<ExtSelectionOp> = None;

        egui::ScrollArea::horizontal()
            .id_salt("cat_table_hscroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                TableBuilder::new(ui)
                    .id_salt("cat_table_v3")
                    .striped(true)
                    .resizable(true)
                    .min_scrolled_height(0.0)
                    .auto_shrink([false, false])
                    .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                    .column(Column::exact(22.0)) // Tri-state / child checkbox
                    .column(Column::initial(168.0).at_least(145.0).clip(true)) // Category / Ext
                    .column(Column::initial(78.0).at_least(64.0)) // Size
                    .column(Column::initial(48.0).at_least(40.0)) // %
                    .column(Column::remainder().at_least(62.0)) // Files
                    .header(24.0, |mut h| {
                        h.col(|ui| {
                            let mut all_chk = all_visible_selected;
                            if ui
                                .checkbox(&mut all_chk, "")
                                .on_hover_text(t(
                                    "Seleccionar / deseleccionar todas las categorías visibles",
                                    "Select / deselect all visible categories",
                                ))
                                .changed()
                            {
                                master_toggle = Some(all_chk);
                            }
                        });
                        h.col(|ui| {
                            if sort_header_button(
                                ui,
                                t("Categoría / Ext", "Category / Ext"),
                                self.cat_sort_col == ExtSortColumn::Ext,
                                self.cat_sort_desc,
                            ) {
                                sort_clicked = Some(ExtSortColumn::Ext);
                            }
                        });
                        h.col(|ui| {
                            if sort_header_button(
                                ui,
                                t("Tamaño", "Size"),
                                self.cat_sort_col == ExtSortColumn::Size,
                                self.cat_sort_desc,
                            ) {
                                sort_clicked = Some(ExtSortColumn::Size);
                            }
                        });
                        h.col(|ui| {
                            if sort_header_button(
                                ui,
                                "%",
                                self.cat_sort_col == ExtSortColumn::Percent,
                                self.cat_sort_desc,
                            ) {
                                sort_clicked = Some(ExtSortColumn::Percent);
                            }
                        });
                        h.col(|ui| {
                            if sort_header_button(
                                ui,
                                t("Ficheros", "Files"),
                                self.cat_sort_col == ExtSortColumn::Files,
                                self.cat_sort_desc,
                            ) {
                                sort_clicked = Some(ExtSortColumn::Files);
                            }
                        });
                    })
                    .body(|body| {
                        body.rows(22.0, flat_rows.len(), |mut row| {
                            match flat_rows[row.index()] {
                                CategoryTableRow::Category(gi) => {
                                    let g = &groups[gi];
                                    let cat = g.category;
                                    let chk_state = category_check_state(g, &self.ext_selection);
                                    let is_checked = chk_state == CategoryCheckState::Checked;
                                    let is_partial = chk_state == CategoryCheckState::Partial;
                                    let is_expanded = self.expanded_categories.contains(&cat);
                                    row.set_selected(is_checked);

                                    // Compute right-click targets for this category row
                                    let in_active_sel = chk_state != CategoryCheckState::Unchecked;
                                    let menu_exts: Vec<&ExtensionInfo> =
                                        if in_active_sel && !selected_entries.is_empty() {
                                            selected_entries.clone()
                                        } else {
                                            g.exts.clone()
                                        };
                                    let menu_cats: Option<Vec<FileCategory>> = if in_active_sel {
                                        full_selected_cats.clone()
                                    } else {
                                        Some(vec![cat])
                                    };

                                    // Col 0: Tri-state Checkbox
                                    row.col(|ui| {
                                        let mut chk = is_checked;
                                        if ui
                                            .add(
                                                egui::Checkbox::without_text(&mut chk)
                                                    .indeterminate(is_partial),
                                            )
                                            .changed()
                                        {
                                            // Clicking an indeterminate checkbox selects the whole category
                                            pending_cat_check = Some((gi, !is_checked));
                                        }
                                    });

                                    // Col 1: Fixed-width expand arrow + accent swatch + fixed-width icon + Category label
                                    row.col(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        let arrow = if is_expanded { "▾" } else { "▸" };
                                        let arrow_btn = egui::Button::new(
                                            RichText::new(arrow).size(12.0),
                                        )
                                        .frame(false)
                                        .min_size(egui::vec2(14.0, 18.0));
                                        if ui.add(arrow_btn).clicked() {
                                            toggle_expand = Some(cat);
                                        }
                                        let swatch_col = pal.adapt_rgb(cat.accent_rgb());
                                        let (rect, _) = ui.allocate_exact_size(
                                            egui::vec2(9.0, 9.0),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().rect_filled(rect, 2.0, swatch_col);

                                        ui.allocate_ui_with_layout(
                                            egui::vec2(16.0, 18.0),
                                            egui::Layout::centered_and_justified(
                                                egui::Direction::LeftToRight,
                                            ),
                                            |ui| {
                                                ui.label(RichText::new(cat.icon()).size(12.5));
                                            },
                                        );

                                        let lbl = format!("{} ({})", cat.short_label(), g.exts.len());
                                        let resp = ui
                                            .selectable_label(
                                                is_checked,
                                                RichText::new(lbl).strong(),
                                            )
                                            .on_hover_text(format!(
                                                "{} {} — {} {} · {}",
                                                cat.icon(),
                                                cat.label(),
                                                g.exts.len(),
                                                t("extensiones", "extensions"),
                                                t(
                                                    "▸ para desplegar tipos · Clic/Ctrl/Shift para multi-seleccionar · Doble clic para filtrar · Clic derecho para acciones",
                                                    "▸ to expand types · Click/Ctrl/Shift to multi-select · Double-click to filter · Right-click for actions"
                                                )
                                            ));
                                        wire_cat_cell_response(
                                            resp,
                                            gi,
                                            cat,
                                            is_expanded,
                                            in_active_sel,
                                            &menu_exts,
                                            menu_cats.as_deref(),
                                            &groups,
                                            total,
                                            metric,
                                            using_search_scope,
                                            has_include_exts,
                                            has_selected_categories,
                                            &self.ext_selection,
                                            &mut pending_cat_click,
                                            &mut pending_cat_dblclick,
                                            &mut pending_cat_rclick,
                                            &mut pending_cat_op,
                                            &mut action,
                                        );
                                    });

                                    // Col 2: Category Size
                                    row.col(|ui| {
                                        let resp = ui.add(
                                            egui::Label::new(
                                                RichText::new(format_bytes(g.total_bytes)).strong(),
                                            )
                                            .sense(egui::Sense::click()),
                                        );
                                        wire_cat_cell_response(
                                            resp,
                                            gi,
                                            cat,
                                            is_expanded,
                                            in_active_sel,
                                            &menu_exts,
                                            menu_cats.as_deref(),
                                            &groups,
                                            total,
                                            metric,
                                            using_search_scope,
                                            has_include_exts,
                                            has_selected_categories,
                                            &self.ext_selection,
                                            &mut pending_cat_click,
                                            &mut pending_cat_dblclick,
                                            &mut pending_cat_rclick,
                                            &mut pending_cat_op,
                                            &mut action,
                                        );
                                    });

                                    // Col 3: Category %
                                    row.col(|ui| {
                                        let pct = (g.total_bytes as f64 / total as f64) * 100.0;
                                        let resp = ui.add(
                                            egui::Label::new(
                                                RichText::new(format!("{pct:.1}%")).strong(),
                                            )
                                            .sense(egui::Sense::click()),
                                        );
                                        wire_cat_cell_response(
                                            resp,
                                            gi,
                                            cat,
                                            is_expanded,
                                            in_active_sel,
                                            &menu_exts,
                                            menu_cats.as_deref(),
                                            &groups,
                                            total,
                                            metric,
                                            using_search_scope,
                                            has_include_exts,
                                            has_selected_categories,
                                            &self.ext_selection,
                                            &mut pending_cat_click,
                                            &mut pending_cat_dblclick,
                                            &mut pending_cat_rclick,
                                            &mut pending_cat_op,
                                            &mut action,
                                        );
                                    });

                                    // Col 4: Category Files
                                    row.col(|ui| {
                                        let resp = ui.add(
                                            egui::Label::new(
                                                RichText::new(format_count(g.total_files)).strong(),
                                            )
                                            .sense(egui::Sense::click()),
                                        );
                                        wire_cat_cell_response(
                                            resp,
                                            gi,
                                            cat,
                                            is_expanded,
                                            in_active_sel,
                                            &menu_exts,
                                            menu_cats.as_deref(),
                                            &groups,
                                            total,
                                            metric,
                                            using_search_scope,
                                            has_include_exts,
                                            has_selected_categories,
                                            &self.ext_selection,
                                            &mut pending_cat_click,
                                            &mut pending_cat_dblclick,
                                            &mut pending_cat_rclick,
                                            &mut pending_cat_op,
                                            &mut action,
                                        );
                                    });
                                }

                                CategoryTableRow::Extension(gi, info) => {
                                    let g = &groups[gi];
                                    let cat = g.category;
                                    let bytes = ext_bytes_for_metric(info, metric);
                                    let is_sel = self.ext_selection.contains(info.id);
                                    row.set_selected(is_sel);

                                    let name = ext_display_name(&info.ext);
                                    let pct_of_cat = if g.total_bytes > 0 {
                                        (bytes as f64 / g.total_bytes as f64) * 100.0
                                    } else {
                                        0.0
                                    };
                                    let hover_tip = format!(
                                        "{name} — {} {} ({pct_of_cat:.1}% {})\n{}",
                                        cat.icon(),
                                        cat.label(),
                                        t("de esta categoría", "of this category"),
                                        t(
                                            "Clic/Ctrl/Shift para multi-seleccionar · Doble clic para filtrar · Clic derecho para acciones",
                                            "Click/Ctrl/Shift to multi-select · Double-click to filter · Right-click for actions"
                                        )
                                    );
                                    let menu_targets: Vec<&ExtensionInfo> =
                                        if is_sel && !selected_entries.is_empty() {
                                            selected_entries.clone()
                                        } else {
                                            vec![info]
                                        };

                                    // Col 0: Individual extension checkbox
                                    row.col(|ui| {
                                        let mut chk = is_sel;
                                        if ui.checkbox(&mut chk, "").changed() {
                                            pending_ext_check = Some((info.id, chk));
                                        }
                                    });

                                    // Col 1: Indented mini-cushion + extension name
                                    row.col(|ui| {
                                        ui.add_space(16.0);
                                        let rgb = extension_display_color(tree, info.id, opts);
                                        let (rect, _) = ui.allocate_exact_size(
                                            egui::vec2(12.0, 10.0),
                                            egui::Sense::hover(),
                                        );
                                        draw_mini_cushion_rect(ui.painter(), rect, rgb, opts);

                                        let resp = ui
                                            .selectable_label(is_sel, &name)
                                            .on_hover_text(&hover_tip);
                                        wire_ext_cell_response(
                                            resp,
                                            info,
                                            cat,
                                            &menu_targets,
                                            &all_visible_ext_refs,
                                            total,
                                            metric,
                                            0,
                                            0,
                                            using_search_scope,
                                            has_include_exts,
                                            &self.ext_selection,
                                            &mut pending_ext_click,
                                            &mut pending_ext_dblclick,
                                            &mut pending_ext_rclick,
                                            &mut pending_ext_op,
                                            &mut action,
                                        );
                                    });

                                    // Col 2: Size
                                    row.col(|ui| {
                                        let resp = ui.add(
                                            egui::Label::new(
                                                RichText::new(format_bytes(bytes)).small(),
                                            )
                                            .sense(egui::Sense::click()),
                                        );
                                        wire_ext_cell_response(
                                            resp,
                                            info,
                                            cat,
                                            &menu_targets,
                                            &all_visible_ext_refs,
                                            total,
                                            metric,
                                            0,
                                            0,
                                            using_search_scope,
                                            has_include_exts,
                                            &self.ext_selection,
                                            &mut pending_ext_click,
                                            &mut pending_ext_dblclick,
                                            &mut pending_ext_rclick,
                                            &mut pending_ext_op,
                                            &mut action,
                                        );
                                    });

                                    // Col 3: %
                                    row.col(|ui| {
                                        let pct = (bytes as f64 / total as f64) * 100.0;
                                        let resp = ui.add(
                                            egui::Label::new(
                                                RichText::new(format!("{pct:.1}%")).small(),
                                            )
                                            .sense(egui::Sense::click()),
                                        );
                                        wire_ext_cell_response(
                                            resp,
                                            info,
                                            cat,
                                            &menu_targets,
                                            &all_visible_ext_refs,
                                            total,
                                            metric,
                                            0,
                                            0,
                                            using_search_scope,
                                            has_include_exts,
                                            &self.ext_selection,
                                            &mut pending_ext_click,
                                            &mut pending_ext_dblclick,
                                            &mut pending_ext_rclick,
                                            &mut pending_ext_op,
                                            &mut action,
                                        );
                                    });

                                    // Col 4: Files
                                    row.col(|ui| {
                                        let resp = ui.add(
                                            egui::Label::new(
                                                RichText::new(format_count(info.file_count))
                                                    .small(),
                                            )
                                            .sense(egui::Sense::click()),
                                        );
                                        wire_ext_cell_response(
                                            resp,
                                            info,
                                            cat,
                                            &menu_targets,
                                            &all_visible_ext_refs,
                                            total,
                                            metric,
                                            0,
                                            0,
                                            using_search_scope,
                                            has_include_exts,
                                            &self.ext_selection,
                                            &mut pending_ext_click,
                                            &mut pending_ext_dblclick,
                                            &mut pending_ext_rclick,
                                            &mut pending_ext_op,
                                            &mut action,
                                        );
                                    });
                                }
                            }
                        });
                    });
            });

        // Apply deferred interactions
        if let Some(chk_all) = master_toggle {
            if chk_all {
                self.ext_selection.select_all(&all_visible_ext_ids);
            } else {
                for &id in &all_visible_ext_ids {
                    self.ext_selection.set_checked(id, false);
                }
            }
        }
        if let Some(cat) = toggle_expand {
            if !self.expanded_categories.remove(&cat) {
                self.expanded_categories.insert(cat);
            }
        }
        if let Some((gi, checked)) = pending_cat_check {
            if let Some(g) = groups.get(gi) {
                for &e in &g.exts {
                    self.ext_selection.set_checked(e.id, checked);
                }
                self.cat_anchor = Some(g.category);
            }
        }
        if let Some((gi, mods)) = pending_cat_click {
            if let Some(g) = groups.get(gi) {
                if mods.shift {
                    let anchor_idx = self
                        .cat_anchor
                        .and_then(|a| groups.iter().position(|x| x.category == a))
                        .unwrap_or(gi);
                    let (lo, hi) = if anchor_idx <= gi {
                        (anchor_idx, gi)
                    } else {
                        (gi, anchor_idx)
                    };
                    if !mods.ctrl && !mods.command {
                        self.ext_selection.clear();
                    }
                    for grp in &groups[lo..=hi] {
                        for &e in &grp.exts {
                            self.ext_selection.set_checked(e.id, true);
                        }
                    }
                } else if mods.ctrl || mods.command {
                    let all_sel =
                        category_check_state(g, &self.ext_selection) == CategoryCheckState::Checked;
                    for &e in &g.exts {
                        self.ext_selection.set_checked(e.id, !all_sel);
                    }
                    self.cat_anchor = Some(g.category);
                } else {
                    let is_sole_full_cat = full_selected_cats
                        .as_ref()
                        .is_some_and(|cs| cs.len() == 1 && cs[0] == g.category);
                    if is_sole_full_cat {
                        self.ext_selection.clear();
                    } else {
                        self.ext_selection.clear();
                        for &e in &g.exts {
                            self.ext_selection.set_checked(e.id, true);
                        }
                        self.cat_anchor = Some(g.category);
                    }
                }
            }
        }
        if let Some(gi) = pending_cat_rclick {
            if let Some(g) = groups.get(gi) {
                if category_check_state(g, &self.ext_selection) == CategoryCheckState::Unchecked {
                    self.ext_selection.clear();
                    for &e in &g.exts {
                        self.ext_selection.set_checked(e.id, true);
                    }
                    self.cat_anchor = Some(g.category);
                }
            }
        }
        if let Some(op) = pending_cat_op {
            match op {
                CatTreeOp::ToggleExpand(cat) => {
                    if !self.expanded_categories.remove(&cat) {
                        self.expanded_categories.insert(cat);
                    }
                }
                CatTreeOp::ExpandAll => {
                    for g in &groups {
                        self.expanded_categories.insert(g.category);
                    }
                }
                CatTreeOp::CollapseAll => {
                    self.expanded_categories.clear();
                }
                CatTreeOp::SelectAllVisible => {
                    self.ext_selection.select_all(&all_visible_ext_ids);
                }
                CatTreeOp::Clear => {
                    self.ext_selection.clear();
                }
                CatTreeOp::HighlightCategory(gi, enable) => {
                    if enable {
                        if let Some(g) = groups.get(gi) {
                            if category_check_state(g, &self.ext_selection)
                                == CategoryCheckState::Unchecked
                            {
                                self.ext_selection.clear();
                                for &e in &g.exts {
                                    self.ext_selection.set_checked(e.id, true);
                                }
                            }
                        }
                        self.ext_selection.highlight_on_map = true;
                    } else {
                        self.ext_selection.highlight_on_map = false;
                    }
                }
            }
        }
        if let Some(cat) = pending_cat_dblclick {
            action = Some(if using_search_scope {
                RightPanelAction::FilterSearchCategories {
                    cats: vec![cat],
                    append: false,
                }
            } else {
                RightPanelAction::SearchCategories(vec![cat])
            });
        }
        if let Some((id, chk)) = pending_ext_check {
            self.ext_selection.set_checked(id, chk);
        }
        if let Some((id, mods)) = pending_ext_click {
            self.ext_selection.handle_click(id, mods, &visible_child_ids);
        }
        if let Some(id) = pending_ext_rclick {
            self.ext_selection.ensure_for_context_menu(id);
        }
        if let Some(op) = pending_ext_op {
            match op {
                ExtSelectionOp::SelectAllVisible => {
                    self.ext_selection.select_all(&all_visible_ext_ids);
                }
                ExtSelectionOp::InvertVisible => {
                    self.ext_selection.invert(&all_visible_ext_ids);
                }
                ExtSelectionOp::SelectCategory(cat) => {
                    self.ext_selection
                        .select_category(cat, &all_visible_ext_refs);
                }
                ExtSelectionOp::Clear => self.ext_selection.clear(),
                ExtSelectionOp::HighlightSet(id, enable) => {
                    if enable {
                        self.ext_selection.ensure_for_context_menu(id);
                        self.ext_selection.highlight_on_map = true;
                    } else {
                        self.ext_selection.highlight_on_map = false;
                    }
                }
            }
        }
        if let Some(ext) = pending_ext_dblclick {
            action = Some(if using_search_scope {
                RightPanelAction::FilterSearchIncludeExtensions {
                    exts: vec![ext],
                    append: false,
                }
            } else {
                RightPanelAction::SearchExtensions(vec![ext])
            });
        }
        if let Some(col) = sort_clicked {
            if self.cat_sort_col == col {
                self.cat_sort_desc = !self.cat_sort_desc;
            } else {
                self.cat_sort_col = col;
                self.cat_sort_desc = !matches!(col, ExtSortColumn::Ext);
            }
        }

        action
    }

    #[allow(clippy::too_many_arguments)]
    fn show_inspector(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        tree: &ScanTree,
        selection: &mut SelectionState,
        thumb_loader: &mut ThumbnailLoader,
        media_probe: &mut MediaProbeManager,
        settings: &AppSettings,
        read_only_locked: bool,
    ) -> Option<NodeAction> {
        let show_seconds = settings.show_timestamp_seconds;
        let mut action: Option<NodeAction> = None;

        if selection.is_empty() {
            thumb_loader.clear();
            ui.vertical_centered(|ui| {
                ui.add_space(40.0);
                ui.label(
                    RichText::new(t(
                        "Selecciona uno o varios ficheros/carpetas (Ctrl+Clic, Shift+Clic o casillas) para ver su ficha técnica, totales acumulados y acciones.",
                        "Select one or more files/folders (Ctrl+Click, Shift+Click, or checkboxes) to view technical details, combined totals, and batch actions.",
                    ))
                    .weak(),
                );
            });
            return None;
        }

        // Multi-Selection Summary Inspector
        if selection.len() > 1 {
            thumb_loader.clear();
            let stats = selection.compute_stats(tree);
            let targets = selection.items().to_vec();
            let total_root = tree.logical_sizes.first().copied().unwrap_or(1).max(1);
            let pct = (stats.logical_bytes as f64 / total_root as f64) * 100.0;
            let mut remove_node: Option<NodeId> = None;

            let pal = UiPalette::of(ui);
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.strong(
                    RichText::new(format!(
                        "✓ {} {}",
                        format_count(stats.total_items as u64),
                        t("elementos seleccionados", "items selected")
                    ))
                    .size(15.0)
                    .color(pal.accent),
                );
                ui.add_space(4.0);

                egui::Grid::new("multi_inspect_grid")
                    .num_columns(2)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.strong(t("Desglose:", "Breakdown:"));
                        ui.label(format!(
                            "{} {} · {} {}",
                            format_count(stats.file_count as u64),
                            t("archivos", "files"),
                            format_count(stats.dir_count as u64),
                            t("carpetas", "folders"),
                        ));
                        ui.end_row();

                        ui.strong(t("Tamaño lógico:", "Logical size:"));
                        ui.label(format!("{} ({pct:.2}%)", format_bytes(stats.logical_bytes)));
                        ui.end_row();

                        ui.strong(t("En disco (físico):", "Size on disk:"));
                        ui.label(format_bytes(stats.allocated_bytes));
                        ui.end_row();
                    });

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().button_padding = egui::vec2(7.0, 2.5);
                    ui.spacing_mut().interact_size.y = 22.0;
                    if ui
                        .button(t("📋 Copiar rutas", "📋 Copy paths"))
                        .clicked()
                    {
                        action = Some(NodeAction::CopyPaths(targets.clone()));
                    }
                    if ui.button(t("📄 Nombres", "📄 Names")).clicked() {
                        action = Some(NodeAction::CopyNames(targets.clone()));
                    }
                    if ui.button("📊 TSV").clicked() {
                        action = Some(NodeAction::CopyTsv(targets.clone()));
                    }
                    if ui.button(t("📤 Exportar", "📤 Export")).clicked() {
                        action = Some(NodeAction::ExportNodes(targets.clone()));
                    }
                    ui.menu_button(t("⚡ Acciones ▾", "⚡ Actions ▾"), |ui| {
                        if let Some(act) = show_node_actions_menu(
                            ui,
                            tree,
                            &targets,
                            None,
                            settings,
                            read_only_locked,
                        ) {
                            action = Some(act);
                        }
                    });
                    if ui.button(t("✕ Limpiar", "✕ Clear")).clicked() {
                        action = Some(NodeAction::ClearSelection);
                    }
                });

                ui.add_space(6.0);
                ui.separator();
                ui.label(
                    RichText::new(t("Elementos seleccionados:", "Selected items:"))
                        .small()
                        .strong(),
                );
                for &nid in targets.iter().take(250) {
                    if nid.index() >= tree.len() {
                        continue;
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .small_button("✕")
                            .on_hover_text(t("Quitar de la selección", "Remove from selection"))
                            .clicked()
                        {
                            remove_node = Some(nid);
                        }
                        let icon = if tree.is_dir(nid) { "📁" } else { "📄" };
                        let lbl = format!(
                            "{icon} {} ({})",
                            tree.name(nid),
                            format_bytes(tree.logical_sizes[nid.index()])
                        );
                        ui.label(RichText::new(lbl).small())
                            .on_hover_text(tree.resolve_path(nid).to_string_lossy().as_ref());
                    });
                }
                if targets.len() > 250 {
                    ui.label(
                        RichText::new(format!(
                            "… {} {} {}",
                            t("y", "and"),
                            format_count((targets.len() - 250) as u64),
                            t("elementos más", "more items")
                        ))
                        .small()
                        .weak(),
                    );
                }
            });

            if let Some(rm) = remove_node {
                selection.set_checked(rm, false);
            }
            return action;
        }

        let nid = selection.primary()?;

        if nid.index() >= tree.len() {
            return None;
        }

        let path = tree.resolve_path(nid);
        let is_dir = tree.flags[nid.index()].contains(NodeFlags::IS_DIR);
        self.hash_state.clear_if_different(&path);

        let owner_display = if !tree.owner(nid).is_empty() {
            tree.owner(nid).to_string()
        } else {
            if self.cached_owner_node != Some(nid) {
                self.cached_owner_node = Some(nid);
                self.cached_owner_str = resolve_owner_single(&path);
            }
            self.cached_owner_str
                .clone()
                .unwrap_or_else(|| "—".into())
        };

        let pal = UiPalette::of(ui);
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.strong(RichText::new(tree.name(nid)).size(15.0));
            ui.add_space(2.0);
            let path_str = path.to_string_lossy();
            ui.add(
                egui::Label::new(
                    RichText::new(path_str.as_ref())
                        .small()
                        .monospace()
                        .color(pal.info),
                )
                .wrap(),
            );
            let unc_str = resolve_to_unc_path(&path);
            let has_distinct_unc = !unc_str.eq_ignore_ascii_case(&path_str);
            if has_distinct_unc {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("UNC: {unc_str}"))
                            .small()
                            .monospace()
                            .color(pal.teal),
                    )
                    .wrap(),
                );
            }

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().button_padding = egui::vec2(7.0, 2.5);
                ui.spacing_mut().interact_size.y = 22.0;
                if ui.button(t("📂 Explorador", "📂 Explorer")).clicked() {
                    reveal_in_explorer(&path);
                }
                if ui.button(t("📋 Copiar", "📋 Copy")).clicked() {
                    ui.ctx().copy_text(path_str.to_string());
                }
                if has_distinct_unc && ui.button(t("🌐 Copiar UNC", "🌐 Copy UNC")).clicked() {
                    ui.ctx().copy_text(unc_str);
                }
                if ui
                    .button(">_ PS")
                    .on_hover_text(t("Abrir PowerShell aquí", "Open PowerShell here"))
                    .clicked()
                {
                    open_terminal_at(&path, true, false);
                }
                if ui
                    .button(t("ℹ Prop.", "ℹ Props"))
                    .on_hover_text(t("Propiedades de Windows (Alt+Enter)", "Windows Properties (Alt+Enter)"))
                    .clicked()
                {
                    show_windows_properties(&path);
                }
                if !is_dir && ui.button(t("▶ Abrir", "▶ Open")).clicked() {
                    open_with_default_app(&path);
                }
                ui.menu_button(t("⚡ Acciones ▾", "⚡ Actions ▾"), |ui| {
                    if let Some(act) = show_node_actions_menu(
                        ui,
                        tree,
                        &[nid],
                        None,
                        settings,
                        read_only_locked,
                    ) {
                        action = Some(act);
                    }
                });
            });

            ui.add_space(6.0);
            ui.separator();

            let attrs_str = tree.win_attrs[nid.index()].to_compact_string();

            if is_dir {
                thumb_loader.clear();
                let ds = tree.dir_stats.get(&nid).copied().unwrap_or_default();
                egui::Grid::new("dir_inspect_grid")
                    .num_columns(2)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.strong(t("Tamaño lógico:", "Logical size:"));
                        ui.label(format_bytes(tree.logical_sizes[nid.index()]));
                        ui.end_row();
                        ui.strong(t("En disco (físico):", "Size on disk:"));
                        ui.label(format_bytes(tree.allocated_sizes[nid.index()]));
                        ui.end_row();
                        ui.strong(t("Propietario:", "Owner:"));
                        ui.label(&owner_display);
                        ui.end_row();
                        ui.strong(t("Atributos Win32:", "Win32 attributes:"));
                        ui.label(if attrs_str.is_empty() {
                            "—".into()
                        } else {
                            attrs_str
                        });
                        ui.end_row();
                        ui.strong(t("Archivos / Subcarpetas:", "Files / Subfolders:"));
                        ui.label(format!(
                            "{} / {}",
                            format_count(ds.total_files),
                            format_count(ds.total_dirs)
                        ));
                        ui.end_row();
                        ui.strong(t("Creado:", "Created:"));
                        ui.label(format_timestamp_opts(
                            tree.effective_ctime(nid),
                            show_seconds,
                        ));
                        ui.end_row();
                        ui.strong(t("Modificado:", "Modified:"));
                        ui.label(format_timestamp_opts(
                            ds.max_mtime.max(tree.mtimes[nid.index()]),
                            show_seconds,
                        ));
                        ui.end_row();
                    });
                return;
            }

            // On-demand image thumbnail preview (zero scan-time I/O; decodes only when user clicks an image)
            let ext = tree.ext(nid);
            if is_previewable_image_ext(ext)
                && !tree.win_attrs[nid.index()].contains(mediastat_core::WinAttrs::OFFLINE_CLOUD)
            {
                let (tex, loading) = thumb_loader.request_for(&path, ctx);
                if let Some(t_handle) = tex {
                    ui.add(
                        egui::Image::from_texture(t_handle)
                            .max_size(egui::vec2(ui.available_width().min(260.0), 170.0))
                            .corner_radius(4.0),
                    );
                    ui.add_space(6.0);
                } else if loading {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(t("Cargando vista previa...", "Loading preview..."))
                                .small()
                                .weak(),
                        );
                    });
                }
            } else {
                thumb_loader.clear();
            }

            let cat = FileCategory::from_extension(ext);
            let fid = tree.file_ids.get(nid.index()).copied().unwrap_or(0);
            let hl_group = if fid != 0 {
                tree.hardlinks
                    .iter()
                    .find(|g| g.file_id == fid && g.nodes.contains(&nid))
            } else {
                None
            };

            egui::Grid::new("file_inspect_grid")
                .num_columns(2)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    ui.strong(t("Categoría:", "Category:"));
                    ui.label(format!("{} {}", cat.icon(), cat.label()));
                    ui.end_row();
                    ui.strong(t("Tamaño lógico / disco:", "Logical / on disk:"));
                    ui.label(format!(
                        "{} / {}",
                        format_bytes(tree.logical_sizes[nid.index()]),
                        format_bytes(tree.allocated_sizes[nid.index()])
                    ));
                    ui.end_row();
                    if let Some(hg) = hl_group {
                        ui.strong(t("Hardlink NTFS:", "NTFS Hardlink:"));
                        ui.label(
                            RichText::new(format!(
                                "🔗 {} {} (FileId 0x{:X})",
                                hg.nodes.len(),
                                t("enlaces", "links"),
                                hg.file_id
                            ))
                            .color(pal.hardlink),
                        );
                        ui.end_row();
                    }
                    ui.strong(t("Propietario:", "Owner:"));
                    ui.label(&owner_display);
                    ui.end_row();
                    ui.strong(t("Atributos Win32:", "Win32 attributes:"));
                    ui.label(if attrs_str.is_empty() {
                        "—".into()
                    } else {
                        attrs_str
                    });
                    ui.end_row();
                    ui.strong(t("Creado:", "Created:"));
                    ui.label(format_timestamp_opts(
                        tree.effective_ctime(nid),
                        show_seconds,
                    ));
                    ui.end_row();
                    ui.strong(t("Modificado:", "Modified:"));
                    ui.label(format_timestamp_opts(
                        tree.mtimes[nid.index()],
                        show_seconds,
                    ));
                    ui.end_row();
                });

            // On-demand Video / Image Technical Metadata Card
            if media_kind_for_extension(ext).is_some()
                && !tree.win_attrs[nid.index()].contains(mediastat_core::WinAttrs::OFFLINE_CLOUD)
            {
                media_probe.enqueue_node(tree, nid);
                ui.add_space(6.0);
                ui.separator();
                if let Some(m) = tree.media_meta.get(&nid) {
                    let heading = match m.kind {
                        MediaKind::Video => t("🎬 Metadatos de Vídeo", "🎬 Video Metadata"),
                        MediaKind::Image => t("🖼 Metadatos de Imagen", "🖼 Image Metadata"),
                    };
                    ui.strong(RichText::new(heading).color(pal.info));
                    ui.add_space(3.0);
                    egui::Grid::new("media_inspect_grid")
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            if m.width > 0 && m.height > 0 {
                                ui.strong(t("Resolución:", "Resolution:"));
                                ui.label(format_resolution(
                                    m.width,
                                    m.height,
                                    m.kind == MediaKind::Video,
                                ));
                                ui.end_row();
                                ui.strong(t("Relación de aspecto:", "Aspect ratio:"));
                                ui.label(format_aspect_ratio(m.width, m.height));
                                ui.end_row();
                            }
                            if m.kind == MediaKind::Video {
                                if let Some(dur) = m.duration_secs {
                                    ui.strong(t("Duración:", "Duration:"));
                                    ui.label(format_duration(dur));
                                    ui.end_row();
                                }
                                if let Some(fps) = m.fps {
                                    ui.strong(t("Fotogramas/s (FPS):", "Frame rate (FPS):"));
                                    ui.label(format_fps(fps));
                                    ui.end_row();
                                }
                                if let Some(kbps) = m.bitrate_kbps {
                                    ui.strong("Bitrate:");
                                    ui.label(format_bitrate_kbps(kbps));
                                    ui.end_row();
                                }
                                if !m.codec_or_color.is_empty() {
                                    ui.strong(t("Códec vídeo:", "Video codec:"));
                                    ui.label(&m.codec_or_color);
                                    ui.end_row();
                                }
                                if let Some(aud) = &m.audio_codec {
                                    ui.strong(t("Códec audio:", "Audio codec:"));
                                    ui.label(aud);
                                    ui.end_row();
                                }
                            } else {
                                if m.width > 0 && m.height > 0 {
                                    ui.strong(t("Megapíxeles:", "Megapixels:"));
                                    ui.label(format_megapixels(m.width, m.height));
                                    ui.end_row();
                                    let mp = m.megapixels();
                                    if mp > 0.01 {
                                        let kb_per_mp =
                                            (tree.logical_sizes[nid.index()] as f64 / 1024.0) / mp;
                                        ui.strong(t("Densidad:", "Density:"));
                                        ui.label(format!("{kb_per_mp:.0} KB/MP"));
                                        ui.end_row();
                                    }
                                }
                                if !m.codec_or_color.is_empty() {
                                    ui.strong(t("Color / Formato:", "Color / Format:"));
                                    ui.label(&m.codec_or_color);
                                    ui.end_row();
                                }
                                if let Some(dpi) = m.dpi {
                                    ui.strong("DPI:");
                                    ui.label(format!("{dpi} DPI"));
                                    ui.end_row();
                                }
                                if let Some(cam) = &m.camera_model {
                                    ui.strong(t("Cámara (EXIF):", "Camera (EXIF):"));
                                    ui.label(cam);
                                    ui.end_row();
                                }
                                if let Some(dt) = &m.date_taken {
                                    ui.strong(t("Fecha captura (EXIF):", "Date taken (EXIF):"));
                                    ui.label(dt);
                                    ui.end_row();
                                }
                            }
                        });
                } else {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(t(
                                "Leyendo metadatos multimedia...",
                                "Reading media metadata...",
                            ))
                            .small()
                            .weak(),
                        );
                    });
                }
            }

            ui.add_space(8.0);
            ui.separator();
            if self.hash_state.loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(t(
                        "Calculando MD5 / SHA-256 / BLAKE3...",
                        "Computing MD5 / SHA-256 / BLAKE3...",
                    ));
                });
            } else if let Some(res) = &self.hash_state.result {
                match res {
                    Ok(h) => {
                        ui.strong(t("Hashes Criptográficos:", "Cryptographic Hashes:"));
                        for (lbl, val) in
                            [("MD5", &h.md5), ("SHA-256", &h.sha256), ("BLAKE3", &h.blake3)]
                        {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(lbl).small().strong());
                                if ui.small_button("📋").clicked() {
                                    ui.ctx().copy_text(val.clone());
                                }
                                ui.label(RichText::new(val).small().monospace());
                            });
                        }
                    }
                    Err(e) => {
                        ui.label(
                            RichText::new(format!("{}: {e}", t("Error hash", "Hash error")))
                                .color(pal.danger),
                        );
                    }
                }
            } else if ui
                .button(t(
                    "🔑 Calcular Hashes (MD5 / SHA-256 / BLAKE3)",
                    "🔑 Compute Hashes (MD5 / SHA-256 / BLAKE3)",
                ))
                .clicked()
            {
                self.hash_state.start(path, ctx.clone());
            }
        });

        action
    }
}

#[derive(Debug, Clone, Copy)]
enum ExtSelectionOp {
    SelectAllVisible,
    InvertVisible,
    SelectCategory(FileCategory),
    Clear,
    HighlightSet(u16, bool),
}

fn ext_display_name(ext: &str) -> String {
    if ext.is_empty() {
        t("(sin ext)", "(no ext)").to_string()
    } else {
        format!(".{ext}")
    }
}

fn ext_matches_quick_filter(info: &ExtensionInfo, filter_q: &str) -> bool {
    if filter_q.is_empty() {
        return true;
    }
    if info.ext.is_empty() {
        if "(sin ext)".contains(filter_q)
            || "(no ext)".contains(filter_q)
            || "<none>".contains(filter_q)
        {
            return true;
        }
    } else if info.ext.contains(filter_q) {
        return true;
    }
    let cat = FileCategory::from_extension(&info.ext);
    cat.label().to_ascii_lowercase().contains(filter_q)
        || cat.short_label().to_ascii_lowercase().contains(filter_q)
}

#[allow(clippy::too_many_arguments)]
fn wire_ext_cell_response(
    resp: egui::Response,
    info: &ExtensionInfo,
    cat: FileCategory,
    menu_targets: &[&ExtensionInfo],
    all_visible_exts: &[&ExtensionInfo],
    total: u64,
    metric: SizeMetric,
    minor_count: u64,
    minor_bytes: u64,
    using_search_scope: bool,
    has_include_exts: bool,
    ext_selection: &ExtensionSelectionState,
    pending_click: &mut Option<(u16, Modifiers)>,
    pending_dblclick: &mut Option<String>,
    pending_rclick: &mut Option<u16>,
    pending_sel_op: &mut Option<ExtSelectionOp>,
    action: &mut Option<RightPanelAction>,
) {
    if resp.double_clicked() {
        *pending_dblclick = Some(info.ext.clone());
    } else if resp.clicked() {
        *pending_click = Some((info.id, resp.ctx.input(|i| i.modifiers)));
    }
    if resp.secondary_clicked() {
        *pending_rclick = Some(info.id);
    }

    resp.context_menu(|ui| {
        let count = menu_targets.len();
        let target_lbl = if count == 1 {
            ext_display_name(&menu_targets[0].ext)
        } else {
            format!("{count} {}", t("ext. seleccionadas", "selected exts"))
        };
        let target_exts: Vec<String> = menu_targets.iter().map(|e| e.ext.clone()).collect();
        let target_ids: Vec<u16> = menu_targets.iter().map(|e| e.id).collect();
        let non_empty_exts: Vec<String> = menu_targets
            .iter()
            .filter(|e| !e.ext.is_empty())
            .map(|e| e.ext.clone())
            .collect();

        if count > 1 {
            let sum_b: u64 = menu_targets
                .iter()
                .map(|e| ext_bytes_for_metric(e, metric))
                .sum();
            let sum_f: u64 = menu_targets.iter().map(|e| e.file_count).sum();
            ui.label(
                RichText::new(format!(
                    "{count} {} · {} · {} {}",
                    t("ext.", "exts"),
                    format_bytes(sum_b),
                    format_count(sum_f),
                    t("fich.", "files"),
                ))
                .small()
                .strong(),
            );
            ui.separator();
        }

        // 1. Search & filter actions
        if using_search_scope {
            if ui
                .button(format!(
                    "🎯 {} {target_lbl}",
                    t("Filtrar búsqueda actual por", "Filter current search by")
                ))
                .clicked()
            {
                *action = Some(RightPanelAction::FilterSearchIncludeExtensions {
                    exts: target_exts.clone(),
                    append: false,
                });
                ui.close_menu();
            }
            if has_include_exts
                && ui
                    .button(format!(
                        "➕ {} {target_lbl}",
                        t("Añadir al filtro actual:", "Append to current filter:")
                    ))
                    .clicked()
            {
                *action = Some(RightPanelAction::FilterSearchIncludeExtensions {
                    exts: target_exts.clone(),
                    append: true,
                });
                ui.close_menu();
            }
            if ui
                .button(format!(
                    "🚫 {} {target_lbl}",
                    t("Excluir de la búsqueda actual:", "Exclude from current search:")
                ))
                .clicked()
            {
                *action = Some(RightPanelAction::FilterSearchExcludeExtensions(
                    target_exts.clone(),
                ));
                ui.close_menu();
            }
        }
        if ui
            .button(format!(
                "🔎 {} {target_lbl}",
                t("Buscar todos los ficheros de", "Search all files of")
            ))
            .clicked()
        {
            *action = Some(RightPanelAction::SearchExtensions(target_exts.clone()));
            ui.close_menu();
        }
        if !using_search_scope
            && ui
                .button(format!(
                    "🚫 {} {target_lbl}",
                    t("Buscar excluyendo", "Search excluding")
                ))
                .clicked()
        {
            *action = Some(RightPanelAction::FilterSearchExcludeExtensions(
                target_exts.clone(),
            ));
            ui.close_menu();
        }

        ui.separator();

        // 2. Map highlighting, export & clipboard
        let is_actively_highlighted =
            ext_selection.highlight_on_map && ext_selection.contains(info.id);
        if is_actively_highlighted {
            if ui
                .button(t("🎨 Pausar resaltado en Mapa", "🎨 Pause Map highlight"))
                .clicked()
            {
                *pending_sel_op = Some(ExtSelectionOp::HighlightSet(info.id, false));
                ui.close_menu();
            }
        } else if ui
            .button(format!(
                "🎨 {} {target_lbl}",
                t("Resaltar en Mapa:", "Highlight on Map:")
            ))
            .clicked()
        {
            *pending_sel_op = Some(ExtSelectionOp::HighlightSet(info.id, true));
            ui.close_menu();
        }

        if ui
            .button(format!(
                "📤 {} {target_lbl} (.xlsx / CSV...)",
                t("Exportar ficheros de", "Export files of")
            ))
            .clicked()
        {
            *action = Some(RightPanelAction::ExportExtensionFiles {
                ext_ids: target_ids,
                use_search_scope: using_search_scope,
            });
            ui.close_menu();
        }

        if ui
            .button(t(
                "📋 Copiar lista de extensiones",
                "📋 Copy extension list",
            ))
            .clicked()
        {
            let csv = target_exts
                .iter()
                .map(|e| format_ext_token(e))
                .collect::<Vec<_>>()
                .join(", ");
            *action = Some(RightPanelAction::CopyExtensionsText {
                text: csv,
                is_tsv: false,
            });
            ui.close_menu();
        }

        if count > 1
            && ui
                .button(format!(
                    "📊 {} ({count})",
                    t("Copiar tabla TSV (seleccionadas)", "Copy TSV table (selected)")
                ))
                .clicked()
        {
            *action = Some(RightPanelAction::CopyExtensionsText {
                text: format_extensions_tsv(menu_targets, total, metric, 0, 0),
                is_tsv: true,
            });
            ui.close_menu();
        }
        if ui
            .button(t(
                "📊 Copiar tabla completa (TSV)",
                "📊 Copy full table (TSV)",
            ))
            .clicked()
        {
            *action = Some(RightPanelAction::CopyExtensionsText {
                text: format_extensions_tsv(
                    all_visible_exts,
                    total,
                    metric,
                    minor_count,
                    minor_bytes,
                ),
                is_tsv: true,
            });
            ui.close_menu();
        }

        ui.separator();

        // 3. Quick selection helpers
        if ui
            .button(format!(
                "☑ {} ({})",
                t("Seleccionar todas las visibles", "Select all visible"),
                format_count(all_visible_exts.len() as u64)
            ))
            .clicked()
        {
            *pending_sel_op = Some(ExtSelectionOp::SelectAllVisible);
            ui.close_menu();
        }
        if ui
            .button(t("⇄ Invertir selección", "⇄ Invert selection"))
            .clicked()
        {
            *pending_sel_op = Some(ExtSelectionOp::InvertVisible);
            ui.close_menu();
        }
        if ui
            .button(format!(
                "🏷 {} {} {}",
                t("Seleccionar categoría", "Select category"),
                cat.icon(),
                cat.short_label()
            ))
            .clicked()
        {
            *pending_sel_op = Some(ExtSelectionOp::SelectCategory(cat));
            ui.close_menu();
        }
        if !ext_selection.is_empty()
            && ui
                .button(t("✕ Limpiar selección", "✕ Clear selection"))
                .clicked()
        {
            *pending_sel_op = Some(ExtSelectionOp::Clear);
            ui.close_menu();
        }

        // 4. Pre-scan exclusion filter
        if !non_empty_exts.is_empty() {
            ui.separator();
            if ui
                .button(format!(
                    "🛑 {} (*.ext)",
                    t(
                        "Excluir en futuros escaneos",
                        "Exclude from future scans"
                    )
                ))
                .clicked()
            {
                *action = Some(RightPanelAction::ExcludeExtensionsInPreScan(non_empty_exts));
                ui.close_menu();
            }
        }
    });
}

fn ext_bytes_for_metric(e: &ExtensionInfo, metric: SizeMetric) -> u64 {
    match metric {
        SizeMetric::Logical => e.total_logical_bytes,
        SizeMetric::AllocatedOnDisk => e.total_allocated_bytes,
    }
}

pub(crate) fn sort_extensions(
    exts: &mut [&ExtensionInfo],
    metric: SizeMetric,
    col: ExtSortColumn,
    desc: bool,
) {
    exts.sort_unstable_by(|a, b| {
        let ord = match col {
            ExtSortColumn::Ext => a.ext.cmp(&b.ext),
            ExtSortColumn::Size | ExtSortColumn::Percent => ext_bytes_for_metric(a, metric)
                .cmp(&ext_bytes_for_metric(b, metric))
                .then_with(|| a.ext.cmp(&b.ext)),
            ExtSortColumn::Files => a
                .file_count
                .cmp(&b.file_count)
                .then_with(|| ext_bytes_for_metric(a, metric).cmp(&ext_bytes_for_metric(b, metric))),
        };
        if desc {
            ord.reverse()
        } else {
            ord
        }
    });
}

pub(crate) fn format_extensions_tsv(
    exts: &[&ExtensionInfo],
    total: u64,
    metric: SizeMetric,
    minor_count: u64,
    minor_bytes: u64,
) -> String {
    let denom = total.max(1) as f64;
    let mut lines = Vec::with_capacity(exts.len() + 2);
    lines.push(format!(
        "Ext\t{}\t%\t{}",
        t("Tamaño", "Size"),
        t("Ficheros", "Files"),
    ));
    for info in exts {
        let name = ext_display_name(&info.ext);
        let bytes = ext_bytes_for_metric(info, metric);
        let pct = (bytes as f64 / denom) * 100.0;
        lines.push(format!(
            "{name}\t{}\t{pct:.1}%\t{}",
            format_bytes(bytes),
            info.file_count
        ));
    }
    if minor_count > 0 {
        let pct = (minor_bytes as f64 / denom) * 100.0;
        lines.push(format!(
            "{}\t{}\t{pct:.1}%\t{}",
            t("<Otros>", "<Others>"),
            format_bytes(minor_bytes),
            minor_count
        ));
    }
    lines.join("\r\n")
}

#[derive(Debug, Clone)]
pub(crate) struct CategoryGroup<'a> {
    pub category: FileCategory,
    pub exts: Vec<&'a ExtensionInfo>,
    pub total_bytes: u64,
    pub total_files: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CategoryCheckState {
    Unchecked,
    Partial,
    Checked,
}

enum CategoryTableRow<'a> {
    Category(usize),
    Extension(usize, &'a ExtensionInfo),
}

#[derive(Debug, Clone, Copy)]
enum CatTreeOp {
    ToggleExpand(FileCategory),
    ExpandAll,
    CollapseAll,
    SelectAllVisible,
    Clear,
    HighlightCategory(usize, bool),
}

pub(crate) fn category_check_state(
    group: &CategoryGroup<'_>,
    sel: &ExtensionSelectionState,
) -> CategoryCheckState {
    if group.exts.is_empty() {
        return CategoryCheckState::Unchecked;
    }
    let count = group
        .exts
        .iter()
        .filter(|e| sel.contains(e.id))
        .count();
    if count == 0 {
        CategoryCheckState::Unchecked
    } else if count == group.exts.len() {
        CategoryCheckState::Checked
    } else {
        CategoryCheckState::Partial
    }
}

pub(crate) fn build_category_groups<'a>(
    pool: &[&'a ExtensionInfo],
    metric: SizeMetric,
    sort_col: ExtSortColumn,
    sort_desc: bool,
    filter_q: &str,
) -> Vec<CategoryGroup<'a>> {
    let mut buckets: [Vec<&'a ExtensionInfo>; FileCategory::ALL.len()] =
        std::array::from_fn(|_| Vec::new());

    for &info in pool {
        if info.file_count == 0 {
            continue;
        }
        let cat = FileCategory::from_extension(&info.ext);
        if let Some(idx) = FileCategory::ALL.iter().position(|&c| c == cat) {
            buckets[idx].push(info);
        }
    }

    let mut groups: Vec<CategoryGroup<'a>> = Vec::with_capacity(FileCategory::ALL.len());
    for (idx, mut exts) in buckets.into_iter().enumerate() {
        if exts.is_empty() {
            continue;
        }
        let cat = FileCategory::ALL[idx];
        if !filter_q.is_empty() {
            let cat_matches = cat.label().to_ascii_lowercase().contains(filter_q)
                || cat.short_label().to_ascii_lowercase().contains(filter_q);
            if !cat_matches {
                exts.retain(|e| ext_matches_quick_filter(e, filter_q));
                if exts.is_empty() {
                    continue;
                }
            }
        }
        exts.sort_unstable_by(|a, b| {
            ext_bytes_for_metric(b, metric)
                .cmp(&ext_bytes_for_metric(a, metric))
                .then_with(|| b.file_count.cmp(&a.file_count))
                .then_with(|| a.ext.cmp(&b.ext))
        });
        let total_bytes: u64 = exts
            .iter()
            .map(|e| ext_bytes_for_metric(e, metric))
            .sum();
        let total_files: u64 = exts.iter().map(|e| e.file_count).sum();
        groups.push(CategoryGroup {
            category: cat,
            exts,
            total_bytes,
            total_files,
        });
    }

    groups.sort_unstable_by(|a, b| {
        let ord = match sort_col {
            ExtSortColumn::Ext => a
                .category
                .label()
                .to_ascii_lowercase()
                .cmp(&b.category.label().to_ascii_lowercase()),
            ExtSortColumn::Size | ExtSortColumn::Percent => a
                .total_bytes
                .cmp(&b.total_bytes)
                .then_with(|| a.total_files.cmp(&b.total_files)),
            ExtSortColumn::Files => a
                .total_files
                .cmp(&b.total_files)
                .then_with(|| a.total_bytes.cmp(&b.total_bytes)),
        };
        if sort_desc {
            ord.reverse()
        } else {
            ord
        }
    });
    groups
}

pub(crate) fn format_categories_tsv(groups: &[CategoryGroup<'_>], total: u64) -> String {
    let denom = total.max(1) as f64;
    let mut lines = Vec::with_capacity(groups.len() + 1);
    lines.push(format!(
        "{}\t{}\t{}\t%\t{}",
        t("Categoría", "Category"),
        t("Extensiones", "Extensions"),
        t("Tamaño", "Size"),
        t("Ficheros", "Files"),
    ));
    for g in groups {
        let pct = (g.total_bytes as f64 / denom) * 100.0;
        lines.push(format!(
            "{}\t{}\t{}\t{pct:.1}%\t{}",
            g.category.label(),
            g.exts.len(),
            format_bytes(g.total_bytes),
            g.total_files,
        ));
    }
    lines.join("\r\n")
}

#[allow(clippy::too_many_arguments)]
fn wire_cat_cell_response(
    resp: egui::Response,
    gi: usize,
    cat: FileCategory,
    is_expanded: bool,
    in_active_sel: bool,
    menu_exts: &[&ExtensionInfo],
    menu_cats: Option<&[FileCategory]>,
    all_groups: &[CategoryGroup<'_>],
    total: u64,
    metric: SizeMetric,
    using_search_scope: bool,
    has_include_exts: bool,
    has_selected_categories: bool,
    ext_selection: &ExtensionSelectionState,
    pending_cat_click: &mut Option<(usize, Modifiers)>,
    pending_cat_dblclick: &mut Option<FileCategory>,
    pending_cat_rclick: &mut Option<usize>,
    pending_cat_op: &mut Option<CatTreeOp>,
    action: &mut Option<RightPanelAction>,
) {
    if resp.double_clicked() {
        *pending_cat_dblclick = Some(cat);
    } else if resp.clicked() {
        *pending_cat_click = Some((gi, resp.ctx.input(|i| i.modifiers)));
    }
    if resp.secondary_clicked() {
        *pending_cat_rclick = Some(gi);
    }

    resp.context_menu(|ui| {
        let target_exts: Vec<String> = menu_exts.iter().map(|e| e.ext.clone()).collect();
        let target_ids: Vec<u16> = menu_exts.iter().map(|e| e.id).collect();
        let non_empty_exts: Vec<String> = menu_exts
            .iter()
            .filter(|e| !e.ext.is_empty())
            .map(|e| e.ext.clone())
            .collect();

        let target_lbl = if let Some(cats) = menu_cats {
            if cats.len() == 1 {
                format!("{} {}", cats[0].icon(), cats[0].short_label())
            } else {
                format!("{} {}", cats.len(), t("categorías", "categories"))
            }
        } else {
            format!(
                "{} {}",
                menu_exts.len(),
                t("ext. seleccionadas", "selected exts")
            )
        };

        let sum_b: u64 = menu_exts
            .iter()
            .map(|e| ext_bytes_for_metric(e, metric))
            .sum();
        let sum_f: u64 = menu_exts.iter().map(|e| e.file_count).sum();
        ui.label(
            RichText::new(format!(
                "{target_lbl} ({} {}) · {} · {} {}",
                menu_exts.len(),
                t("ext.", "exts"),
                format_bytes(sum_b),
                format_count(sum_f),
                t("fich.", "files"),
            ))
            .small()
            .strong(),
        );
        ui.separator();

        // 1. Search & filter actions
        if using_search_scope {
            if ui
                .button(format!(
                    "🎯 {} {target_lbl}",
                    t("Filtrar búsqueda actual por", "Filter current search by")
                ))
                .clicked()
            {
                *action = Some(if let Some(cats) = menu_cats {
                    RightPanelAction::FilterSearchCategories {
                        cats: cats.to_vec(),
                        append: false,
                    }
                } else {
                    RightPanelAction::FilterSearchIncludeExtensions {
                        exts: target_exts.clone(),
                        append: false,
                    }
                });
                ui.close_menu();
            }
            let can_append = if menu_cats.is_some() {
                has_selected_categories
            } else {
                has_include_exts
            };
            if can_append
                && ui
                    .button(format!(
                        "➕ {} {target_lbl}",
                        t("Añadir al filtro actual:", "Append to current filter:")
                    ))
                    .clicked()
            {
                *action = Some(if let Some(cats) = menu_cats {
                    RightPanelAction::FilterSearchCategories {
                        cats: cats.to_vec(),
                        append: true,
                    }
                } else {
                    RightPanelAction::FilterSearchIncludeExtensions {
                        exts: target_exts.clone(),
                        append: true,
                    }
                });
                ui.close_menu();
            }
            if ui
                .button(format!(
                    "🚫 {} {target_lbl}",
                    t("Excluir de la búsqueda actual:", "Exclude from current search:")
                ))
                .clicked()
            {
                *action = Some(RightPanelAction::FilterSearchExcludeExtensions(
                    target_exts.clone(),
                ));
                ui.close_menu();
            }
        }
        if ui
            .button(format!(
                "🔎 {} {target_lbl}",
                t("Buscar todos los ficheros de", "Search all files of")
            ))
            .clicked()
        {
            *action = Some(if let Some(cats) = menu_cats {
                RightPanelAction::SearchCategories(cats.to_vec())
            } else {
                RightPanelAction::SearchExtensions(target_exts.clone())
            });
            ui.close_menu();
        }
        if !using_search_scope
            && ui
                .button(format!(
                    "🚫 {} {target_lbl}",
                    t("Buscar excluyendo", "Search excluding")
                ))
                .clicked()
        {
            *action = Some(RightPanelAction::FilterSearchExcludeExtensions(
                target_exts.clone(),
            ));
            ui.close_menu();
        }

        ui.separator();

        // 2. Map highlighting, export & clipboard
        if ext_selection.highlight_on_map && in_active_sel {
            if ui
                .button(t("🎨 Pausar resaltado en Mapa", "🎨 Pause Map highlight"))
                .clicked()
            {
                *pending_cat_op = Some(CatTreeOp::HighlightCategory(gi, false));
                ui.close_menu();
            }
        } else if ui
            .button(format!(
                "🎨 {} {target_lbl}",
                t("Resaltar en Mapa:", "Highlight on Map:")
            ))
            .clicked()
        {
            *pending_cat_op = Some(CatTreeOp::HighlightCategory(gi, true));
            ui.close_menu();
        }

        if ui
            .button(format!(
                "📤 {} {target_lbl} (.xlsx / CSV...)",
                t("Exportar ficheros de", "Export files of")
            ))
            .clicked()
        {
            *action = Some(RightPanelAction::ExportExtensionFiles {
                ext_ids: target_ids,
                use_search_scope: using_search_scope,
            });
            ui.close_menu();
        }

        if ui
            .button(t(
                "📋 Copiar lista de extensiones",
                "📋 Copy extension list",
            ))
            .clicked()
        {
            let csv = target_exts
                .iter()
                .map(|e| format_ext_token(e))
                .collect::<Vec<_>>()
                .join(", ");
            *action = Some(RightPanelAction::CopyExtensionsText {
                text: csv,
                is_tsv: false,
            });
            ui.close_menu();
        }

        if ui
            .button(t(
                "📊 Copiar resumen de categorías (TSV)",
                "📊 Copy categories summary (TSV)",
            ))
            .clicked()
        {
            *action = Some(RightPanelAction::CopyExtensionsText {
                text: format_categories_tsv(all_groups, total),
                is_tsv: true,
            });
            ui.close_menu();
        }

        ui.separator();

        // 3. Tree & selection helpers
        let toggle_lbl = if is_expanded {
            t("▾ Contraer tipos", "▾ Collapse types")
        } else {
            t("▸ Desplegar tipos", "▸ Expand types")
        };
        if ui.button(toggle_lbl).clicked() {
            *pending_cat_op = Some(CatTreeOp::ToggleExpand(cat));
            ui.close_menu();
        }
        if ui
            .button(t("⊞ Expandir todas", "⊞ Expand all"))
            .clicked()
        {
            *pending_cat_op = Some(CatTreeOp::ExpandAll);
            ui.close_menu();
        }
        if ui
            .button(t("⊟ Contraer todas", "⊟ Collapse all"))
            .clicked()
        {
            *pending_cat_op = Some(CatTreeOp::CollapseAll);
            ui.close_menu();
        }
        if ui
            .button(t(
                "☑ Seleccionar todas las visibles",
                "☑ Select all visible",
            ))
            .clicked()
        {
            *pending_cat_op = Some(CatTreeOp::SelectAllVisible);
            ui.close_menu();
        }
        if !ext_selection.is_empty()
            && ui
                .button(t("✕ Limpiar selección", "✕ Clear selection"))
                .clicked()
        {
            *pending_cat_op = Some(CatTreeOp::Clear);
            ui.close_menu();
        }

        // 4. Pre-scan exclusion filter
        if !non_empty_exts.is_empty() {
            ui.separator();
            if ui
                .button(format!(
                    "🛑 {} (*.ext)",
                    t("Excluir en futuros escaneos", "Exclude from future scans")
                ))
                .clicked()
            {
                *action = Some(RightPanelAction::ExcludeExtensionsInPreScan(non_empty_exts));
                ui.close_menu();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use mediastat_core::ExtensionInfo;

    fn make_ext(id: u16, ext: &str, bytes: u64, files: u64) -> ExtensionInfo {
        ExtensionInfo {
            id,
            ext: ext.to_string(),
            color: [0, 0, 0],
            file_count: files,
            total_logical_bytes: bytes,
            total_allocated_bytes: bytes / 2,
        }
    }

    #[test]
    fn test_extensions_column_sorting_asc_and_desc() {
        let data = [
            make_ext(0, "zip", 1_000, 8),
            make_ext(1, "bmp", 500, 2),
            make_ext(2, "iso", 9_000, 1),
            make_ext(3, "mp4", 600, 30),
        ];

        // Size descending / ascending
        let mut refs: Vec<&ExtensionInfo> = data.iter().collect();
        sort_extensions(&mut refs, SizeMetric::Logical, ExtSortColumn::Size, true);
        assert_eq!(refs.iter().map(|e| e.ext.as_str()).collect::<Vec<_>>(), ["iso", "zip", "mp4", "bmp"]);

        sort_extensions(&mut refs, SizeMetric::Logical, ExtSortColumn::Size, false);
        assert_eq!(refs.iter().map(|e| e.ext.as_str()).collect::<Vec<_>>(), ["bmp", "mp4", "zip", "iso"]);

        // Ext name ascending / descending
        sort_extensions(&mut refs, SizeMetric::Logical, ExtSortColumn::Ext, false);
        assert_eq!(refs.iter().map(|e| e.ext.as_str()).collect::<Vec<_>>(), ["bmp", "iso", "mp4", "zip"]);

        sort_extensions(&mut refs, SizeMetric::Logical, ExtSortColumn::Ext, true);
        assert_eq!(refs.iter().map(|e| e.ext.as_str()).collect::<Vec<_>>(), ["zip", "mp4", "iso", "bmp"]);

        // Files descending / ascending
        sort_extensions(&mut refs, SizeMetric::Logical, ExtSortColumn::Files, true);
        assert_eq!(refs.iter().map(|e| e.ext.as_str()).collect::<Vec<_>>(), ["mp4", "zip", "bmp", "iso"]);

        sort_extensions(&mut refs, SizeMetric::Logical, ExtSortColumn::Files, false);
        assert_eq!(refs.iter().map(|e| e.ext.as_str()).collect::<Vec<_>>(), ["iso", "bmp", "zip", "mp4"]);
    }

    #[test]
    fn test_format_extensions_tsv() {
        let data = [make_ext(0, "pdf", 8_000, 4), make_ext(1, "", 2_000, 1)];
        let refs: Vec<&ExtensionInfo> = data.iter().collect();
        let tsv = format_extensions_tsv(&refs, 10_000, SizeMetric::Logical, 0, 0);
        let lines: Vec<&str> = tsv.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].split('\t').count(), 4);
        assert!(lines[1].starts_with(".pdf\t"));
        assert!(lines[1].contains("80.0%\t4"));
        assert!(lines[2].starts_with("(sin ext)\t") || lines[2].starts_with("(no ext)\t"));
    }

    #[test]
    fn test_extension_multi_selection_ctrl_shift_invert_and_category() {
        let data = [
            make_ext(10, "dwg", 5_000, 5),
            make_ext(11, "rvt", 4_000, 4),
            make_ext(12, "pdf", 3_000, 3),
            make_ext(13, "jpg", 2_000, 2),
            make_ext(14, "", 1_000, 1),
        ];
        let visible_refs: Vec<&ExtensionInfo> = data.iter().collect();
        let visible_ids: Vec<u16> = data.iter().map(|e| e.id).collect();
        let mut sel = ExtensionSelectionState::default();

        // Single click selects; clicking the same sole item again clears (WinDirStat toggle)
        sel.handle_click(10, Modifiers::NONE, &visible_ids);
        assert_eq!(sel.ids(), &[10]);
        sel.handle_click(10, Modifiers::NONE, &visible_ids);
        assert!(sel.is_empty());

        // Ctrl+Click toggles multiple items
        sel.handle_click(10, Modifiers::NONE, &visible_ids);
        sel.handle_click(12, Modifiers::CTRL, &visible_ids);
        assert_eq!(sel.ids(), &[10, 12]);

        // Right-click on already-selected item preserves multi-selection
        sel.ensure_for_context_menu(12);
        assert_eq!(sel.ids(), &[10, 12]);

        // Shift+Click selects contiguous range from anchor (12) to 14
        sel.handle_click(14, Modifiers::SHIFT, &visible_ids);
        assert_eq!(sel.ids(), &[12, 13, 14]);

        // Invert flips visible items -> 10, 11
        sel.invert(&visible_ids);
        assert_eq!(sel.ids(), &[10, 11]);

        // Category selection selects all CAD/BIM/3D items (dwg, rvt)
        sel.clear();
        sel.select_category(FileCategory::CadBim3d, &visible_refs);
        assert_eq!(sel.ids(), &[10, 11]);

        // Quick filter matches extensionless token and category names
        assert!(ext_matches_quick_filter(&data[4], "<none>"));
        assert!(ext_matches_quick_filter(&data[0], "cad"));
        assert!(!ext_matches_quick_filter(&data[3], "cad"));
    }

    #[test]
    fn test_category_grouping_sorting_and_tsv() {
        let data = [
            make_ext(1, "mp4", 6_000, 10),
            make_ext(2, "mov", 4_000, 5),
            make_ext(3, "gpkg", 7_000, 3),
            make_ext(4, "bak", 2_000, 20),
            make_ext(5, "xyz_custom", 1_000, 2),
        ];
        let pool: Vec<&ExtensionInfo> = data.iter().collect();

        // 1. Default sort by size descending: Video (10_000) > GIS (7_000) > TempBackup (2_000) > Other (1_000)
        let groups = build_category_groups(&pool, SizeMetric::Logical, ExtSortColumn::Size, true, "");
        assert_eq!(groups.len(), 4);
        assert_eq!(groups[0].category, FileCategory::Video);
        assert_eq!(groups[0].total_bytes, 10_000);
        assert_eq!(groups[0].total_files, 15);
        assert_eq!(groups[0].exts.len(), 2);
        assert_eq!(groups[0].exts[0].ext, "mp4");
        assert_eq!(groups[0].exts[1].ext, "mov");
        assert_eq!(groups[1].category, FileCategory::GisMapping);
        assert_eq!(groups[2].category, FileCategory::TempBackup);
        assert_eq!(groups[3].category, FileCategory::Other);

        // 2. Tri-state check on Video group (Unchecked -> Partial -> Checked)
        let mut sel = ExtensionSelectionState::default();
        assert_eq!(category_check_state(&groups[0], &sel), CategoryCheckState::Unchecked);
        sel.set_checked(1, true);
        assert_eq!(category_check_state(&groups[0], &sel), CategoryCheckState::Partial);
        sel.set_checked(2, true);
        assert_eq!(category_check_state(&groups[0], &sel), CategoryCheckState::Checked);

        // 3. Quick filter by child extension ("mov") keeps only Video with just "mov"
        let filtered =
            build_category_groups(&pool, SizeMetric::Logical, ExtSortColumn::Size, true, "mov");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].category, FileCategory::Video);
        assert_eq!(filtered[0].exts.len(), 1);
        assert_eq!(filtered[0].exts[0].ext, "mov");

        // 4. TSV export includes header + 4 category rows with exact percentage
        let tsv = format_categories_tsv(&groups, 20_000);
        let lines: Vec<&str> = tsv.lines().collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0].split('\t').count(), 5);
        assert!(lines[1].contains("\t2\t"));
        assert!(lines[1].contains("50.0%\t15"));
    }

    #[test]
    fn test_right_panel_categories_and_extensions_do_not_autogrow_horizontally() {
        use std::path::Path;
        use mediastat_core::WinAttrs;

        let mut tree = ScanTree::new();
        let root = tree.add_root_target(Path::new(r"D:\Work"));
        for (i, name) in [
            "plan.dwg", "video.mp4", "map.gpkg", "temp.bak", "doc.pdf", "img.jpg",
        ]
        .iter()
        .enumerate()
        {
            tree.add_child_full(
                root,
                name,
                NodeFlags::empty(),
                WinAttrs::ARCHIVE,
                10_000 * (i as u64 + 1),
                10_000 * (i as u64 + 1),
                i as u64 + 1,
                1_700_000_000,
            );
        }
        tree.recompute_aggregates();

        let ctx = egui::Context::default();
        ctx.set_style(crate::theme::build_theme_style(false));
        let settings = AppSettings::default();
        let mut selection = SelectionState::default();
        let mut thumb = ThumbnailLoader::new(ctx.clone());
        let mut media_probe = MediaProbeManager::new(ctx.clone());
        let mut panel = RightPanelState {
            active_tab: RightTab::Categories,
            ..Default::default()
        };
        let mut float_ext = false;

        let mut widths = Vec::new();
        let mut cursor_y_after_show = 0.0_f32;
        for frame in 0..10 {
            panel.active_tab = if frame < 5 {
                RightTab::Categories
            } else {
                RightTab::Extensions
            };
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1280.0, 720.0),
                )),
                ..Default::default()
            };
            let mut panel_w = 0.0_f32;
            let _ = ctx.run(raw, |ctx| {
                egui::SidePanel::right("test_right_panel")
                    .resizable(true)
                    .default_width(360.0)
                    .width_range(160.0..=900.0)
                    .show(ctx, |ui| {
                        panel_w = ui.max_rect().width();
                        panel.show(
                            ui,
                            ctx,
                            &tree,
                            &mut selection,
                            &mut thumb,
                            &mut media_probe,
                            &settings,
                            true,
                            &mut float_ext,
                            None,
                        );
                        cursor_y_after_show = ui.min_rect().height();
                    });
                egui::CentralPanel::default().show(ctx, |_ui| {});
            });
            widths.push(panel_w);
        }

        // Panel width must stabilize and NEVER auto-grow across frames, and content must render!
        let w_first = widths[1];
        let w_last = *widths.last().unwrap();
        assert!(
            (w_last - w_first).abs() <= 1.0 && w_last <= 420.0,
            "Right panel auto-grew horizontally across frames: {widths:?}"
        );
        assert!(
            cursor_y_after_show > 120.0,
            "Right panel table did not render visible content (height={cursor_y_after_show})"
        );
    }
}
