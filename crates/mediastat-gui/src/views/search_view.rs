//! Supercharged Advanced File Search Tab (WinDirStat `SearchDlg`/`FileSearchControl` parity
//! + Multi-Category Chips + Multi-Extension Include/Exclude + Logical/Physical Size Units + MediaStat Diagnostics).

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use ahash::AHashSet;
use egui::{Color32, RichText, Stroke, Ui};
use egui_extras::{Column, TableBuilder};
use mediastat_core::{
    format_bitrate_kbps, format_bytes, format_count, format_duration_ms, format_fps_x100,
    format_timestamp_opts, is_known_image_ext, is_known_video_ext, is_light_rgb, t, AppSettings,
    DateFilterField, ExtensionInfo, FileCategory, MediaCodec, MediaKind, MediaOrientation,
    NodeFlags, NodeId, ScanTree, SizeMetric, WinAttrs,
};
use regex::RegexBuilder;

use crate::selection::{show_node_actions_menu, MenuScope, NodeAction, SelectionState};
use crate::shell_actions::reveal_in_explorer;
use crate::theme::UiPalette;
use crate::views::sort_header_button;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeUnit {
    Bytes,
    Kb,
    Mb,
    Gb,
    Tb,
}

impl SizeUnit {
    pub const ALL: [Self; 5] = [Self::Bytes, Self::Kb, Self::Mb, Self::Gb, Self::Tb];

    pub fn label(self) -> &'static str {
        match self {
            Self::Bytes => "B",
            Self::Kb => "KB",
            Self::Mb => "MB",
            Self::Gb => "GB",
            Self::Tb => "TB",
        }
    }

    pub fn to_bytes(self, val: f64) -> u64 {
        if !val.is_finite() || val <= 0.0 {
            return 0;
        }
        let mult: f64 = match self {
            Self::Bytes => 1.0,
            Self::Kb => 1024.0,
            Self::Mb => 1024.0 * 1024.0,
            Self::Gb => 1024.0 * 1024.0 * 1024.0,
            Self::Tb => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        };
        (val * mult).min(u64::MAX as f64) as u64
    }
}

/// Live progress snapshot passed from `MediaStatApp` into the Search toolbar.
#[derive(Debug, Clone, Default)]
pub struct MediaProbeUiStatus {
    pub active: bool,
    pub done: u64,
    pub total: u64,
    pub files_per_sec: f64,
    pub eta_secs: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchSortColumn {
    Name,
    CategoryExt,
    LogicalSize,
    AllocatedSize,
    PctTotal,
    Flags,
    MediaResolution,
    MediaCodec,
    MediaDuration,
    MediaFps,
    MediaBitrate,
    MediaMpOrientation,
    Created,
    Modified,
    Owner,
    Attributes,
    FullPath,
}

pub struct SearchViewState {
    // Query & matching flags
    pub query: String,
    pub use_regex: bool,
    pub whole_phrase: bool,
    pub case_sensitive: bool,
    pub match_full_path: bool,
    pub include_files: bool,
    pub include_dirs: bool,
    pub scope_folder: Option<NodeId>,

    // Advanced panel toggle
    pub advanced_open: bool,

    // Categories (multi-select)
    pub selected_categories: Vec<FileCategory>,

    // Extensions include/exclude
    pub include_exts_input: String,
    pub exclude_exts_input: String,

    // Logical & Physical size bounds with units
    pub min_logical_val: f64,
    pub min_logical_unit: SizeUnit,
    pub max_logical_val: f64,
    pub max_logical_unit: SizeUnit,
    pub min_alloc_val: f64,
    pub min_alloc_unit: SizeUnit,
    pub max_alloc_val: f64,
    pub max_alloc_unit: SizeUnit,

    // Age & Owner
    pub date_filter_field: DateFilterField,
    pub older_than_days: u32,
    pub newer_than_days: u32,
    pub owner_query: String,

    // Diagnostic & Win32 attribute filters
    pub only_duplicates: bool,
    pub only_hardlinks: bool,
    pub only_compressed: bool,
    pub only_offline_cloud: bool,
    pub only_hidden: bool,
    pub only_system: bool,
    pub only_readonly: bool,
    pub only_long_path: bool,

    // On-demand Media Analyzer columns & dynamic hybrid filters
    pub show_media_columns: Option<bool>,
    pub media_res_filter: String,
    pub media_codec_filter: Option<MediaCodec>,
    pub media_orient_filter: Option<MediaOrientation>,
    pub media_min_dur_secs: u32,
    pub media_min_fps: f64,
    pub media_min_bitrate_mbps: f64,
    pub media_min_mp: f64,

    // Results & exact aggregates
    pub results: Vec<NodeId>,
    pub has_executed_search: bool,
    pub matched_extensions: Vec<ExtensionInfo>,
    /// Extensions matching all active search filters *except* `include_exts_input`
    /// so the extension picker stays 1:1 with the Extensions tab while allowing multi-select.
    pub picker_extensions: Vec<ExtensionInfo>,
    pub ext_picker_filter: String,
    pub ext_picker_use_full_scan: bool,
    pub search_generation: u64,
    pub total_matches_found: u64,
    pub total_files_matched: u64,
    pub total_dirs_matched: u64,
    pub total_logical_bytes: u64,
    pub total_allocated_bytes: u64,
    pub sort_col: SearchSortColumn,
    pub sort_desc: bool,
    pub regex_error: Option<String>,
    pub focus_input_requested: bool,
    cached_sel_rev: u64,
    cached_sel_search_gen: u64,
    cached_all_selected: bool,
}

impl Default for SearchViewState {
    fn default() -> Self {
        Self {
            query: String::new(),
            use_regex: false,
            whole_phrase: false,
            case_sensitive: false,
            match_full_path: false,
            include_files: true,
            include_dirs: false,
            scope_folder: None,
            advanced_open: true,
            selected_categories: Vec::new(),
            include_exts_input: String::new(),
            exclude_exts_input: String::new(),
            min_logical_val: 0.0,
            min_logical_unit: SizeUnit::Mb,
            max_logical_val: 0.0,
            max_logical_unit: SizeUnit::Mb,
            min_alloc_val: 0.0,
            min_alloc_unit: SizeUnit::Mb,
            max_alloc_val: 0.0,
            max_alloc_unit: SizeUnit::Mb,
            date_filter_field: DateFilterField::Modified,
            older_than_days: 0,
            newer_than_days: 0,
            owner_query: String::new(),
            only_duplicates: false,
            only_hardlinks: false,
            only_compressed: false,
            only_offline_cloud: false,
            only_hidden: false,
            only_system: false,
            only_readonly: false,
            only_long_path: false,
            show_media_columns: None,
            media_res_filter: String::new(),
            media_codec_filter: None,
            media_orient_filter: None,
            media_min_dur_secs: 0,
            media_min_fps: 0.0,
            media_min_bitrate_mbps: 0.0,
            media_min_mp: 0.0,
            results: Vec::new(),
            has_executed_search: false,
            matched_extensions: Vec::new(),
            picker_extensions: Vec::new(),
            ext_picker_filter: String::new(),
            ext_picker_use_full_scan: false,
            search_generation: 0,
            total_matches_found: 0,
            total_files_matched: 0,
            total_dirs_matched: 0,
            total_logical_bytes: 0,
            total_allocated_bytes: 0,
            sort_col: SearchSortColumn::LogicalSize,
            sort_desc: true,
            regex_error: None,
            focus_input_requested: false,
            cached_sel_rev: u64::MAX,
            cached_sel_search_gen: u64::MAX,
            cached_all_selected: false,
        }
    }
}

impl SearchViewState {
    pub fn reset_filters(&mut self) {
        let adv = self.advanced_open;
        let search_gen = self.search_generation;
        *self = Self::default();
        self.advanced_open = adv;
        self.search_generation = search_gen;
    }

    /// Clear previous scan's results and scoped folder when a new tree/snapshot is loaded.
    pub fn clear_for_new_tree(&mut self) {
        self.results.clear();
        self.matched_extensions.clear();
        self.picker_extensions.clear();
        self.ext_picker_filter.clear();
        self.ext_picker_use_full_scan = false;
        self.has_executed_search = false;
        self.scope_folder = None;
        self.total_matches_found = 0;
        self.total_files_matched = 0;
        self.total_dirs_matched = 0;
        self.total_logical_bytes = 0;
        self.total_allocated_bytes = 0;
        self.regex_error = None;
        self.cached_sel_rev = u64::MAX;
        self.cached_sel_search_gen = u64::MAX;
        self.cached_all_selected = false;
    }

    /// Jump directly to searching all files of one or more extensions (from Extension List).
    pub fn search_for_extensions(
        &mut self,
        exts: &[String],
        tree: &ScanTree,
        settings: &mut AppSettings,
    ) {
        if exts.is_empty() {
            return;
        }
        self.reset_filters();
        merge_exts_into_csv(&mut self.include_exts_input, exts);
        self.execute_search(tree, settings);
    }

    /// Jump directly to searching all files of a specific extension.
    #[allow(dead_code)]
    pub fn search_for_extension(&mut self, ext: &str, tree: &ScanTree, settings: &mut AppSettings) {
        self.search_for_extensions(&[ext.to_string()], tree, settings);
    }

    /// Narrow the CURRENT search (preserving age, size, folder scope, and attribute filters)
    /// to one or more extensions selected from the Extensions panel.
    /// When `append` is true, merges into `include_exts_input` instead of replacing it.
    pub fn narrow_to_extensions(
        &mut self,
        exts: &[String],
        append: bool,
        tree: &ScanTree,
        settings: &mut AppSettings,
    ) {
        if exts.is_empty() {
            return;
        }
        self.include_files = true;
        if !append {
            self.include_exts_input.clear();
        }
        merge_exts_into_csv(&mut self.include_exts_input, exts);
        remove_exts_from_csv(&mut self.exclude_exts_input, exts);
        self.execute_search(tree, settings);
    }

    /// Narrow the CURRENT search to a single extension.
    #[allow(dead_code)]
    pub fn narrow_to_extension(&mut self, ext: &str, tree: &ScanTree, settings: &mut AppSettings) {
        self.narrow_to_extensions(&[ext.to_string()], false, tree, settings);
    }

    /// Exclude one or more extensions from the CURRENT search (preserving all other active filters).
    pub fn exclude_extensions_in_search(
        &mut self,
        exts: &[String],
        tree: &ScanTree,
        settings: &mut AppSettings,
    ) {
        if exts.is_empty() {
            return;
        }
        merge_exts_into_csv(&mut self.exclude_exts_input, exts);
        remove_exts_from_csv(&mut self.include_exts_input, exts);
        self.execute_search(tree, settings);
    }

    /// Jump directly to searching all files belonging to one or more categories.
    pub fn search_for_categories(
        &mut self,
        cats: &[FileCategory],
        tree: &ScanTree,
        settings: &mut AppSettings,
    ) {
        if cats.is_empty() {
            return;
        }
        self.reset_filters();
        for &c in cats {
            if !self.selected_categories.contains(&c) {
                self.selected_categories.push(c);
            }
        }
        self.execute_search(tree, settings);
    }

    /// Narrow the CURRENT search (preserving age, size, folder scope, and attribute filters)
    /// to one or more categories. When `append` is true, merges into `selected_categories`.
    pub fn narrow_to_categories(
        &mut self,
        cats: &[FileCategory],
        append: bool,
        tree: &ScanTree,
        settings: &mut AppSettings,
    ) {
        if cats.is_empty() {
            return;
        }
        self.include_files = true;
        if !append {
            self.selected_categories.clear();
        }
        for &c in cats {
            if !self.selected_categories.contains(&c) {
                self.selected_categories.push(c);
            }
        }
        self.execute_search(tree, settings);
    }

    /// Scope search inside a specific directory (from Tree context menu).
    pub fn search_in_folder(&mut self, folder: NodeId, tree: &ScanTree, settings: &mut AppSettings) {
        self.scope_folder = Some(folder);
        self.focus_input_requested = true;
        self.execute_search(tree, settings);
    }

    /// Re-run the active search after tree mutations (deletions/rescans) without duplicating search history.
    pub fn refresh_search(&mut self, tree: &ScanTree, settings: &mut AppSettings) {
        if self.has_executed_search {
            self.execute_search_internal(tree, settings, false);
        }
    }

    /// Build a compact human-readable summary of active search filters for the Extensions tab banner.
    pub fn active_filter_summary(&self, tree: &ScanTree) -> String {
        let mut parts: Vec<String> = Vec::new();
        let q = self.query.trim();
        if !q.is_empty() {
            parts.push(format!("\"{q}\""));
        }
        if self.older_than_days > 0 {
            if self.date_filter_field == DateFilterField::Modified {
                parts.push(format!("> {} d", self.older_than_days));
            } else {
                parts.push(format!(
                    "{} > {} d",
                    self.date_filter_field.short_label(),
                    self.older_than_days
                ));
            }
        }
        if self.newer_than_days > 0 {
            if self.date_filter_field == DateFilterField::Modified {
                parts.push(format!("< {} d", self.newer_than_days));
            } else {
                parts.push(format!(
                    "{} < {} d",
                    self.date_filter_field.short_label(),
                    self.newer_than_days
                ));
            }
        }
        if self.min_logical_val > 0.0 {
            parts.push(format!("≥ {} {}", self.min_logical_val, self.min_logical_unit.label()));
        }
        if self.max_logical_val > 0.0 {
            parts.push(format!("≤ {} {}", self.max_logical_val, self.max_logical_unit.label()));
        }
        if self.min_alloc_val > 0.0 {
            parts.push(format!(
                "{} ≥ {} {}",
                t("disco", "disk"),
                self.min_alloc_val,
                self.min_alloc_unit.label()
            ));
        }
        if self.max_alloc_val > 0.0 {
            parts.push(format!(
                "{} ≤ {} {}",
                t("disco", "disk"),
                self.max_alloc_val,
                self.max_alloc_unit.label()
            ));
        }
        if !self.selected_categories.is_empty() {
            let cats: Vec<&str> = self
                .selected_categories
                .iter()
                .map(|c| c.short_label())
                .collect();
            parts.push(cats.join("+"));
        }
        let inc = self.include_exts_input.trim();
        if !inc.is_empty() {
            parts.push(format!("+{inc}"));
        }
        let exc = self.exclude_exts_input.trim();
        if !exc.is_empty() {
            parts.push(format!("-{exc}"));
        }
        if let Some(sf) = self.scope_folder {
            if sf != NodeId::ROOT && sf.index() < tree.len() {
                parts.push(format!("📂 {}", tree.name(sf)));
            }
        }
        if !self.owner_query.trim().is_empty() {
            parts.push(format!("👤 {}", self.owner_query.trim()));
        }
        if self.only_duplicates {
            parts.push(t("Duplicados", "Duplicates").into());
        }
        if self.only_hardlinks {
            parts.push("Hardlinks".into());
        }
        if self.only_compressed {
            parts.push("NTFS".into());
        }
        if self.only_offline_cloud {
            parts.push("Cloud".into());
        }
        if self.only_hidden {
            parts.push(t("Ocultos", "Hidden").into());
        }
        if self.only_system {
            parts.push(t("Sistema", "System").into());
        }
        if self.only_readonly {
            parts.push(t("Solo Lect.", "Read-Only").into());
        }
        if self.only_long_path {
            parts.push(">260".into());
        }
        if parts.is_empty() {
            t("Todos los resultados", "All results").to_string()
        } else {
            parts.join(" · ")
        }
    }

    pub fn execute_search(&mut self, tree: &ScanTree, settings: &mut AppSettings) {
        self.execute_search_internal(tree, settings, true);
    }

    fn execute_search_internal(
        &mut self,
        tree: &ScanTree,
        settings: &mut AppSettings,
        record_history: bool,
    ) {
        self.results.clear();
        self.matched_extensions.clear();
        self.picker_extensions.clear();
        self.total_matches_found = 0;
        self.total_files_matched = 0;
        self.total_dirs_matched = 0;
        self.total_logical_bytes = 0;
        self.total_allocated_bytes = 0;
        self.regex_error = None;
        self.has_executed_search = true;
        self.search_generation = self.search_generation.wrapping_add(1);

        if tree.is_empty() || (!self.include_files && !self.include_dirs) {
            return;
        }

        let trimmed = self.query.trim();
        let compiled_re = if trimmed.is_empty() {
            None
        } else {
            let mut pat = if self.use_regex {
                trimmed.to_string()
            } else if trimmed.contains('*') || trimmed.contains('?') {
                mediastat_core::filtering::glob_to_regex(trimmed)
            } else {
                regex::escape(trimmed)
            };
            if self.whole_phrase {
                pat = format!("^(?:{pat})$");
            }
            match RegexBuilder::new(&pat)
                .case_insensitive(!self.case_sensitive)
                .build()
            {
                Ok(re) => Some(re),
                Err(e) => {
                    self.regex_error = Some(format!("{}: {e}", t("Regex inválido", "Invalid Regex")));
                    return;
                }
            }
        };

        if record_history && !trimmed.is_empty() {
            settings.push_search_history(trimmed);
        }

        let inc_exts = parse_ext_set(&self.include_exts_input);
        let exc_exts = parse_ext_set(&self.exclude_exts_input);
        let has_cat_filter = !self.selected_categories.is_empty();

        let min_log = self.min_logical_unit.to_bytes(self.min_logical_val);
        let max_log = if self.max_logical_val > 0.0 {
            Some(self.max_logical_unit.to_bytes(self.max_logical_val))
        } else {
            None
        };
        let min_alloc = self.min_alloc_unit.to_bytes(self.min_alloc_val);
        let max_alloc = if self.max_alloc_val > 0.0 {
            Some(self.max_alloc_unit.to_bytes(self.max_alloc_val))
        } else {
            None
        };

        let now = chrono::Utc::now().timestamp();
        let older_cut = if self.older_than_days > 0 {
            Some(now - (self.older_than_days as i64 * 86_400))
        } else {
            None
        };
        let newer_cut = if self.newer_than_days > 0 {
            Some(now - (self.newer_than_days as i64 * 86_400))
        } else {
            None
        };
        let own_q = self.owner_query.trim().to_ascii_lowercase();

        // Build candidate list: scoped subtree OR entire tree
        let candidates: Vec<NodeId> = match self
            .scope_folder
            .filter(|&f| f != NodeId::ROOT && f.index() < tree.len() && !tree.is_deleted(f))
        {
            Some(scope_root) => {
                let mut out = Vec::new();
                let mut stack = vec![scope_root];
                while let Some(cur) = stack.pop() {
                    for c in tree.children(cur) {
                        if tree.is_deleted(c) {
                            continue;
                        }
                        out.push(c);
                        if tree.flags[c.index()].contains(NodeFlags::IS_DIR) {
                            stack.push(c);
                        }
                    }
                }
                out
            }
            None => (1..tree.len()).map(|i| NodeId(i as u32)).collect(),
        };

        // Precompute hardlinked FileIds set if `only_hardlinks` is active
        let hardlink_nodes: AHashSet<NodeId> = if self.only_hardlinks {
            tree.hardlinks
                .iter()
                .flat_map(|g| g.nodes.iter().copied())
                .collect()
        } else {
            AHashSet::new()
        };

        let limit_cap = if settings.search_limit_results {
            Some(settings.search_max_results.max(100))
        } else {
            None
        };
        let mut heap: BinaryHeap<Reverse<(u64, NodeId)>> = match limit_cap {
            Some(cap) => BinaryHeap::with_capacity(cap.min(4096)),
            None => BinaryHeap::new(),
        };
        let mut all_results: Vec<NodeId> = Vec::new();
        let ext_slots = tree.extensions.entries().len();
        let mut ext_acc: Vec<(u64, u64, u64)> = vec![(0, 0, 0); ext_slots];
        let mut picker_ext_acc: Vec<(u64, u64, u64)> = if inc_exts.is_empty() {
            Vec::new()
        } else {
            vec![(0, 0, 0); ext_slots]
        };

        for nid in candidates {
            let idx = nid.index();
            let f = tree.flags[idx];
            if f.contains(NodeFlags::IS_DELETED) {
                continue;
            }
            let is_dir = f.contains(NodeFlags::IS_DIR);
            if is_dir && !self.include_dirs {
                continue;
            }
            if !is_dir && !self.include_files {
                continue;
            }

            let log_sz = tree.logical_sizes[idx];
            let alloc_sz = if !is_dir && f.contains(NodeFlags::IS_HARDLINK_DUP) {
                0
            } else {
                tree.allocated_sizes[idx]
            };

            if log_sz < min_log {
                continue;
            }
            if let Some(mx) = max_log {
                if log_sz > mx {
                    continue;
                }
            }
            if alloc_sz < min_alloc {
                continue;
            }
            if let Some(mx) = max_alloc {
                if alloc_sz > mx {
                    continue;
                }
            }

            let mtime = tree.effective_mtime(nid);
            let ctime = tree.effective_ctime(nid);
            if !self
                .date_filter_field
                .matches_bounds(older_cut, newer_cut, mtime, ctime)
            {
                continue;
            }

            // Category & exclude-extension filters apply to files (dirs excluded when file-only filters are active)
            let ext = if is_dir { "" } else { tree.ext(nid) };
            if has_cat_filter {
                if is_dir {
                    continue;
                }
                let cat = FileCategory::from_extension(ext);
                if !self.selected_categories.contains(&cat) {
                    continue;
                }
            }
            if !exc_exts.is_empty() && !is_dir && exc_exts.contains(ext) {
                continue;
            }

            // Diagnostic & Win32 attribute filters
            if self.only_duplicates && !f.contains(NodeFlags::IS_DUPLICATE) {
                continue;
            }
            if self.only_hardlinks && !hardlink_nodes.contains(&nid) {
                continue;
            }
            let attrs = tree.win_attrs[idx];
            if self.only_compressed && !attrs.contains(WinAttrs::COMPRESSED) {
                continue;
            }
            if self.only_offline_cloud && !attrs.contains(WinAttrs::OFFLINE_CLOUD) {
                continue;
            }
            if self.only_hidden && !attrs.contains(WinAttrs::HIDDEN) {
                continue;
            }
            if self.only_system && !attrs.contains(WinAttrs::SYSTEM) {
                continue;
            }
            if self.only_readonly && !attrs.contains(WinAttrs::READONLY) {
                continue;
            }
            if self.only_long_path && !f.contains(NodeFlags::IS_LONG_PATH) {
                continue;
            }

            if !own_q.is_empty() && !tree.owner(nid).to_ascii_lowercase().contains(&own_q) {
                continue;
            }

            if let Some(re) = &compiled_re {
                let matched = if self.match_full_path {
                    let p = tree.resolve_path(nid).to_string_lossy().into_owned();
                    re.is_match(&p)
                } else {
                    re.is_match(tree.name(nid))
                };
                if !matched {
                    continue;
                }
            }

            // On-demand Media Metadata Filters (active only when user selects a media filter)
            let has_media_filter = !self.media_res_filter.is_empty()
                || self.media_codec_filter.is_some()
                || self.media_orient_filter.is_some()
                || self.media_min_dur_secs > 0
                || self.media_min_fps > 0.0
                || self.media_min_bitrate_mbps > 0.0
                || self.media_min_mp > 0.0;
            if has_media_filter {
                let Some(m) = tree.media_meta.get(&nid) else {
                    continue;
                };
                if !self.media_res_filter.is_empty() {
                    let tier_match = m.resolution_tier() == self.media_res_filter;
                    let exact_match = m.resolution_string() == self.media_res_filter;
                    if !tier_match && !exact_match {
                        continue;
                    }
                }
                if let Some(c) = self.media_codec_filter {
                    if m.codec != c {
                        continue;
                    }
                }
                if let Some(o) = self.media_orient_filter {
                    if m.effective_orientation() != o {
                        continue;
                    }
                }
                if self.media_min_dur_secs > 0
                    && (m.duration_ms / 1000) < self.media_min_dur_secs
                {
                    continue;
                }
                if self.media_min_fps > 0.0
                    && (m.fps_x100 as f64 / 100.0) < self.media_min_fps
                {
                    continue;
                }
                if self.media_min_bitrate_mbps > 0.0
                    && (m.bitrate_kbps as f64 / 1000.0) < self.media_min_bitrate_mbps
                {
                    continue;
                }
                if self.media_min_mp > 0.0 && m.megapixels() < self.media_min_mp {
                    continue;
                }
            }

            // Before `inc_exts`: record candidate extension stats so the extension picker
            // matches all active filters (age, size, category, owner, flags, query, exclude)
            // and retains sibling extensions while multi-selecting in `include_exts_input`.
            if !inc_exts.is_empty() {
                if !is_dir {
                    let ext_id = tree.ext_ids[idx] as usize;
                    if let Some(slot) = picker_ext_acc.get_mut(ext_id) {
                        slot.0 += 1;
                        slot.1 = slot.1.saturating_add(log_sz);
                        slot.2 = slot.2.saturating_add(alloc_sz);
                    }
                }
                if is_dir || !inc_exts.contains(ext) {
                    continue;
                }
            }

            // Matched! Update true totals & exact per-extension breakdown across ALL matched files
            self.total_matches_found += 1;
            if is_dir {
                self.total_dirs_matched += 1;
            } else {
                self.total_files_matched += 1;
                self.total_logical_bytes = self.total_logical_bytes.saturating_add(log_sz);
                self.total_allocated_bytes = self.total_allocated_bytes.saturating_add(alloc_sz);
                let ext_id = tree.ext_ids[idx] as usize;
                if let Some(slot) = ext_acc.get_mut(ext_id) {
                    slot.0 += 1;
                    slot.1 = slot.1.saturating_add(log_sz);
                    slot.2 = slot.2.saturating_add(alloc_sz);
                }
            }

            if let Some(cap) = limit_cap {
                // Min-heap keeping the top-N largest matches when user opts into a cap
                if heap.len() < cap {
                    heap.push(Reverse((log_sz, nid)));
                } else if let Some(&Reverse((smallest, _))) = heap.peek() {
                    if log_sz > smallest {
                        heap.pop();
                        heap.push(Reverse((log_sz, nid)));
                    }
                }
            } else {
                all_results.push(nid);
            }
        }

        self.matched_extensions = materialize_ext_stats(tree, ext_acc);
        self.picker_extensions = if inc_exts.is_empty() {
            self.matched_extensions.clone()
        } else {
            materialize_ext_stats(tree, picker_ext_acc)
        };

        self.results = if limit_cap.is_some() {
            heap.into_iter().map(|Reverse((_, id))| id).collect()
        } else {
            all_results
        };
        self.resort_results(tree);
    }

    pub fn resort_results(&mut self, tree: &ScanTree) {
        let col = self.sort_col;
        let desc = self.sort_desc;
        if col == SearchSortColumn::FullPath {
            self.results.sort_by_cached_key(|&id| tree.resolve_path(id));
            if desc {
                self.results.reverse();
            }
            return;
        }
        self.results.sort_unstable_by(|&a, &b| {
            let ia = a.index();
            let ib = b.index();
            let ord = match col {
                SearchSortColumn::Name => cmp_ascii_ignore_case(tree.name(a), tree.name(b)),
                SearchSortColumn::CategoryExt => tree.ext(a).cmp(tree.ext(b)),
                SearchSortColumn::LogicalSize | SearchSortColumn::PctTotal => {
                    tree.logical_sizes[ia].cmp(&tree.logical_sizes[ib])
                }
                SearchSortColumn::AllocatedSize => {
                    tree.allocated_sizes[ia].cmp(&tree.allocated_sizes[ib])
                }
                SearchSortColumn::Flags => search_node_flags_rank(tree, a)
                    .cmp(&search_node_flags_rank(tree, b)),
                SearchSortColumn::MediaResolution => {
                    let pa = tree.media_meta.get(&a).map(|m| m.pixels()).unwrap_or(0);
                    let pb = tree.media_meta.get(&b).map(|m| m.pixels()).unwrap_or(0);
                    pa.cmp(&pb)
                }
                SearchSortColumn::MediaCodec => {
                    let ca = tree
                        .media_meta
                        .get(&a)
                        .map(|m| m.codec.label())
                        .unwrap_or("");
                    let cb = tree
                        .media_meta
                        .get(&b)
                        .map(|m| m.codec.label())
                        .unwrap_or("");
                    ca.cmp(cb)
                }
                SearchSortColumn::MediaDuration => {
                    let da = tree.media_meta.get(&a).map(|m| m.duration_ms).unwrap_or(0);
                    let db = tree.media_meta.get(&b).map(|m| m.duration_ms).unwrap_or(0);
                    da.cmp(&db)
                }
                SearchSortColumn::MediaFps => {
                    let fa = tree.media_meta.get(&a).map(|m| m.fps_x100).unwrap_or(0);
                    let fb = tree.media_meta.get(&b).map(|m| m.fps_x100).unwrap_or(0);
                    fa.cmp(&fb)
                }
                SearchSortColumn::MediaBitrate => {
                    let ba = tree.media_meta.get(&a).map(|m| m.bitrate_kbps).unwrap_or(0);
                    let bb = tree.media_meta.get(&b).map(|m| m.bitrate_kbps).unwrap_or(0);
                    ba.cmp(&bb)
                }
                SearchSortColumn::MediaMpOrientation => {
                    let pa = tree.media_meta.get(&a).map(|m| m.pixels()).unwrap_or(0);
                    let pb = tree.media_meta.get(&b).map(|m| m.pixels()).unwrap_or(0);
                    pa.cmp(&pb)
                }
                SearchSortColumn::Created => tree.effective_ctime(a).cmp(&tree.effective_ctime(b)),
                SearchSortColumn::Modified => tree.effective_mtime(a).cmp(&tree.effective_mtime(b)),
                SearchSortColumn::Owner => tree.owner(a).cmp(tree.owner(b)),
                SearchSortColumn::Attributes => tree.win_attrs[ia]
                    .bits()
                    .cmp(&tree.win_attrs[ib].bits()),
                SearchSortColumn::FullPath => unreachable!(),
            };
            if desc {
                ord.reverse()
            } else {
                ord
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui,
        tree: &ScanTree,
        selection: &mut SelectionState,
        settings: &mut AppSettings,
        read_only_locked: bool,
        media_status: &MediaProbeUiStatus,
    ) -> Option<NodeAction> {
        let mut action: Option<NodeAction> = None;
        let mut trigger_search = false;
        let mut sort_clicked: Option<SearchSortColumn> = None;
        let mut pending_click: Option<(NodeId, egui::Modifiers)> = None;
        let mut pending_check: Option<(NodeId, bool)> = None;
        let mut pending_rclick: Option<NodeId> = None;
        let mut master_toggle: Option<bool> = None;

        let pal = UiPalette::of(ui);

        // 1. Primary Search Bar + History Dropdown (uniform button heights & responsive input width)
        ui.horizontal_wrapped(|ui| {
            ui.label(t("🔎 Patrón:", "🔎 Pattern:"));
            let q_w = (ui.available_width() * 0.28).clamp(150.0, 260.0);
            let te = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text(t(
                        "Nombre, *.bak, IMG_*, ^202[0-5].*\\.mov$",
                        "Name, *.bak, IMG_*, ^202[0-5].*\\.mov$",
                    ))
                    .desired_width(q_w),
            );
            if self.focus_input_requested {
                te.request_focus();
                self.focus_input_requested = false;
            }
            if te.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                trigger_search = true;
            }

            if !settings.search_history.is_empty() {
                ui.menu_button("🕘", |ui| {
                    ui.label(RichText::new(t("Historial reciente:", "Recent searches:")).small().weak());
                    let hist = settings.search_history.clone();
                    for h in hist {
                        if ui.button(&h).clicked() {
                            self.query = h;
                            trigger_search = true;
                            ui.close_menu();
                        }
                    }
                    ui.separator();
                    if ui.button(t("🗑 Limpiar historial", "🗑 Clear history")).clicked() {
                        settings.search_history.clear();
                        ui.close_menu();
                    }
                });
            }

            ui.checkbox(&mut self.use_regex, "Regex");
            ui.checkbox(&mut self.whole_phrase, t("Exacto", "Exact"));
            ui.checkbox(&mut self.case_sensitive, "Aa");
            ui.checkbox(&mut self.match_full_path, t("Ruta", "Path"));
            ui.separator();
            ui.checkbox(&mut self.include_files, t("Ficheros", "Files"));
            ui.checkbox(&mut self.include_dirs, t("Carpetas", "Folders"));

            if ui
                .add(
                    egui::Button::new(
                        RichText::new(t("🔍 Buscar", "🔍 Search"))
                            .strong()
                            .color(pal.primary_btn_text),
                    )
                    .fill(pal.primary_btn_fill),
                )
                .clicked()
            {
                trigger_search = true;
            }
            if ui
                .button(if self.advanced_open {
                    t("▾ Filtros", "▾ Filters")
                } else {
                    t("▸ Filtros", "▸ Filters")
                })
                .clicked()
            {
                self.advanced_open = !self.advanced_open;
            }
            if ui
                .button(t("↺ Limpiar", "↺ Reset"))
                .on_hover_text(t(
                    "Restablecer todos los filtros de búsqueda",
                    "Reset all search filters",
                ))
                .clicked()
            {
                self.reset_filters();
            }
        });

        // Scope indicator if narrowed to a folder
        if let Some(sf) = self.scope_folder {
            if sf != NodeId::ROOT && sf.index() < tree.len() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "📂 {}: {}",
                            t("Ámbito", "Scope"),
                            tree.resolve_path(sf).to_string_lossy()
                        ))
                        .small()
                        .strong()
                        .color(pal.info),
                    );
                    if ui.small_button(t("✕ Buscar en todo", "✕ Search all")).clicked() {
                        self.scope_folder = None;
                        trigger_search = true;
                    }
                });
            }
        }

        // 2. Advanced Search Filter Panel
        if self.advanced_open {
            egui::Frame::group(ui.style())
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    // Row A: 14 File Categories
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(t("Categorías:", "Categories:"));
                        for cat in FileCategory::ALL {
                            let active = self.selected_categories.contains(&cat);
                            let [r, g, b] = cat.accent_rgb();
                            let lbl = format!("{} {}", cat.icon(), cat.short_label());
                            let btn = if active {
                                let fill_rgb = if pal.dark {
                                    [r, g, b]
                                } else {
                                    let c = pal.adapt_rgb([r, g, b]);
                                    [c.r(), c.g(), c.b()]
                                };
                                let fg = if is_light_rgb(fill_rgb) {
                                    Color32::from_rgb(16, 20, 28)
                                } else {
                                    Color32::WHITE
                                };
                                egui::Button::new(RichText::new(lbl).strong().color(fg))
                                    .fill(Color32::from_rgb(fill_rgb[0], fill_rgb[1], fill_rgb[2]))
                                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(r, g, b)))
                            } else {
                                egui::Button::new(RichText::new(lbl).small())
                            };
                            if ui.add(btn).clicked() {
                                if active {
                                    self.selected_categories.retain(|&c| c != cat);
                                } else {
                                    self.selected_categories.push(cat);
                                }
                                trigger_search = true;
                            }
                        }
                    });

                    // Row B: Multi-extension include/exclude + Uncapped Synchronized Extension Picker
                    ui.horizontal_wrapped(|ui| {
                        ui.label(t("Incluir ext.:", "Include ext.:"));
                        let inc_te = ui.add(
                            egui::TextEdit::singleline(&mut self.include_exts_input)
                                .hint_text("bmp, tif, cr2, mov, dwg")
                                .desired_width(180.0),
                        );
                        if inc_te.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            trigger_search = true;
                        }

                        let global_ext_count = tree
                            .extensions
                            .entries()
                            .iter()
                            .filter(|e| e.file_count > 0)
                            .count();
                        let filtered_ext_count = self.picker_extensions.len();
                        let use_filter_pool =
                            self.has_executed_search && !self.ext_picker_use_full_scan;
                        let picker_btn_label = if use_filter_pool {
                            format!(
                                "{} ({}) ▾",
                                t("+ Del filtro", "+ From filter"),
                                format_count(filtered_ext_count as u64)
                            )
                        } else {
                            format!(
                                "{} ({}) ▾",
                                t("+ Del escaneo", "+ From scan"),
                                format_count(global_ext_count as u64)
                            )
                        };

                        ui.menu_button(picker_btn_label, |ui| {
                            ui.set_min_width(320.0);

                            // Scope toggle when a search has been executed + clear selected extensions
                            ui.horizontal_wrapped(|ui| {
                                if self.has_executed_search {
                                    if ui
                                        .selectable_label(
                                            !self.ext_picker_use_full_scan,
                                            format!(
                                                "🔍 {} ({})",
                                                t("Del filtro", "From filter"),
                                                format_count(filtered_ext_count as u64)
                                            ),
                                        )
                                        .clicked()
                                    {
                                        self.ext_picker_use_full_scan = false;
                                    }
                                    if ui
                                        .selectable_label(
                                            self.ext_picker_use_full_scan,
                                            format!(
                                                "🌐 {} ({})",
                                                t("Todo el escaneo", "Entire scan"),
                                                format_count(global_ext_count as u64)
                                            ),
                                        )
                                        .clicked()
                                    {
                                        self.ext_picker_use_full_scan = true;
                                    }
                                } else {
                                    ui.label(
                                        RichText::new(format!(
                                            "🌐 {} ({})",
                                            t("Todo el escaneo", "Entire scan"),
                                            format_count(global_ext_count as u64)
                                        ))
                                        .small()
                                        .strong(),
                                    );
                                }
                                if !self.include_exts_input.trim().is_empty()
                                    && ui
                                        .small_button(t("✕ Limpiar ext.", "✕ Clear exts"))
                                        .clicked()
                                {
                                    self.include_exts_input.clear();
                                    trigger_search = true;
                                }
                            });

                            // Instant text filter inside the extension picker
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.ext_picker_filter)
                                        .hint_text(t(
                                            "🔎 Filtrar extensión...",
                                            "🔎 Filter extension...",
                                        ))
                                        .desired_width(240.0),
                                );
                                if !self.ext_picker_filter.is_empty()
                                    && ui.small_button("✕").clicked()
                                {
                                    self.ext_picker_filter.clear();
                                }
                            });
                            ui.separator();

                            let pool: &[ExtensionInfo] = if use_filter_pool {
                                &self.picker_extensions
                            } else {
                                tree.extensions.entries()
                            };
                            let filter_q = self
                                .ext_picker_filter
                                .trim()
                                .trim_start_matches('.')
                                .to_ascii_lowercase();
                            let no_ext_es = "(sin ext)";
                            let no_ext_en = "(no ext)";

                            let mut exts: Vec<&ExtensionInfo> = pool
                                .iter()
                                .filter(|e| e.file_count > 0)
                                .filter(|e| {
                                    if filter_q.is_empty() {
                                        true
                                    } else if e.ext.is_empty() {
                                        no_ext_es.contains(&filter_q)
                                            || no_ext_en.contains(&filter_q)
                                            || NO_EXT_TOKEN.contains(&filter_q)
                                    } else {
                                        e.ext.contains(&filter_q)
                                    }
                                })
                                .collect();

                            let metric = settings.size_metric;
                            let ext_bytes = |e: &ExtensionInfo| match metric {
                                SizeMetric::Logical => e.total_logical_bytes,
                                SizeMetric::AllocatedOnDisk => e.total_allocated_bytes,
                            };
                            exts.sort_unstable_by(|a, b| {
                                ext_bytes(b)
                                    .cmp(&ext_bytes(a))
                                    .then_with(|| b.file_count.cmp(&a.file_count))
                                    .then_with(|| a.ext.cmp(&b.ext))
                            });

                            let current_set = parse_ext_set(&self.include_exts_input);
                            if exts.is_empty() {
                                ui.label(
                                    RichText::new(t(
                                        "No hay extensiones que coincidan.",
                                        "No matching extensions.",
                                    ))
                                    .small()
                                    .weak(),
                                );
                            } else {
                                let row_h = ui.spacing().interact_size.y.max(20.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("search_ext_picker_scroll")
                                    .max_height(340.0)
                                    .auto_shrink([false, true])
                                    .show_rows(ui, row_h, exts.len(), |ui, range| {
                                        for e in &exts[range] {
                                            let checked = current_set.contains(&e.ext);
                                            let ext_lbl = if e.ext.is_empty() {
                                                t("(sin ext)", "(no ext)").to_string()
                                            } else {
                                                format!(".{}", e.ext)
                                            };
                                            let text = format!(
                                                "{ext_lbl}  ({}, {} {})",
                                                format_bytes(ext_bytes(e)),
                                                format_count(e.file_count),
                                                t("fich.", "files")
                                            );
                                            if ui.selectable_label(checked, text).clicked() {
                                                toggle_ext_in_csv(
                                                    &mut self.include_exts_input,
                                                    &e.ext,
                                                );
                                                trigger_search = true;
                                            }
                                        }
                                    });
                            }

                            ui.separator();
                            let total_pool_count = if use_filter_pool {
                                filtered_ext_count
                            } else {
                                global_ext_count
                            };
                            let footer = if filter_q.is_empty() {
                                format!(
                                    "{}: {} {}",
                                    t("Mostrando todas", "Showing all"),
                                    format_count(exts.len() as u64),
                                    t("extensiones", "extensions")
                                )
                            } else {
                                format!(
                                    "{} {} / {} {}",
                                    t("Mostrando", "Showing"),
                                    format_count(exts.len() as u64),
                                    format_count(total_pool_count as u64),
                                    t("extensiones", "extensions")
                                )
                            };
                            ui.label(RichText::new(footer).small().weak());
                        });

                        ui.separator();
                        ui.label(t("Excluir ext.:", "Exclude ext.:"));
                        let exc_te = ui.add(
                            egui::TextEdit::singleline(&mut self.exclude_exts_input)
                                .hint_text("tmp, log, dll")
                                .desired_width(135.0),
                        );
                        if exc_te.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            trigger_search = true;
                        }

                        ui.separator();
                        if let Some(sel) = selection.primary().filter(|&n| n.index() < tree.len()) {
                            let dir_target = if tree.is_dir(sel) {
                                sel
                            } else {
                                tree.parents[sel.index()]
                            };
                            if dir_target != NodeId::ROOT
                                && dir_target.is_some()
                                && ui
                                    .small_button(t(
                                        "📂 Limitar a carpeta sel.",
                                        "📂 Scope to sel. folder",
                                    ))
                                    .clicked()
                            {
                                self.scope_folder = Some(dir_target);
                                trigger_search = true;
                            }
                        }
                    });

                    // Row C: Logical & Physical Size with Units (B / KB / MB / GB / TB)
                    let enter_pressed = ui.input(|i| i.key_pressed(egui::Key::Enter));
                    ui.horizontal_wrapped(|ui| {
                        ui.label(t("Lógico mín:", "Logical min:"));
                        if ui
                            .add(
                                egui::DragValue::new(&mut self.min_logical_val)
                                    .speed(1.0)
                                    .range(0.0..=1_000_000.0),
                            )
                            .lost_focus()
                            && enter_pressed
                        {
                            trigger_search = true;
                        }
                        size_unit_combo(ui, "s_min_log_u", &mut self.min_logical_unit);
                        ui.label(t("máx:", "max:"));
                        if ui
                            .add(
                                egui::DragValue::new(&mut self.max_logical_val)
                                    .speed(1.0)
                                    .range(0.0..=1_000_000.0),
                            )
                            .lost_focus()
                            && enter_pressed
                        {
                            trigger_search = true;
                        }
                        size_unit_combo(ui, "s_max_log_u", &mut self.max_logical_unit);

                        ui.separator();
                        ui.label(t("En Disco mín:", "On Disk min:"));
                        if ui
                            .add(
                                egui::DragValue::new(&mut self.min_alloc_val)
                                    .speed(1.0)
                                    .range(0.0..=1_000_000.0),
                            )
                            .lost_focus()
                            && enter_pressed
                        {
                            trigger_search = true;
                        }
                        size_unit_combo(ui, "s_min_al_u", &mut self.min_alloc_unit);
                        ui.label(t("máx:", "max:"));
                        if ui
                            .add(
                                egui::DragValue::new(&mut self.max_alloc_val)
                                    .speed(1.0)
                                    .range(0.0..=1_000_000.0),
                            )
                            .lost_focus()
                            && enter_pressed
                        {
                            trigger_search = true;
                        }
                        size_unit_combo(ui, "s_max_al_u", &mut self.max_alloc_unit);
                    });

                    // Row D: Age, Owner & Diagnostic / Attribute Flags
                    ui.horizontal_wrapped(|ui| {
                        let prev_field = self.date_filter_field;
                        egui::ComboBox::from_id_salt("search_date_field")
                            .width(96.0)
                            .selected_text(self.date_filter_field.short_label())
                            .show_ui(ui, |ui| {
                                for f in DateFilterField::ALL {
                                    ui.selectable_value(&mut self.date_filter_field, f, f.label());
                                }
                            })
                            .response
                            .on_hover_text(t(
                                "Fecha usada por los filtros 'Más viejo >' y 'Más nuevo <' (Modificado, Creado o Cualquiera).",
                                "Date field evaluated by 'Older than >' and 'Newer than <' (Modified, Created, or Either).",
                            ));
                        if self.date_filter_field != prev_field
                            && (self.older_than_days > 0 || self.newer_than_days > 0)
                        {
                            trigger_search = true;
                        }
                        let older_tip = t(
                            "Antigüedad mínima en días respecto a hoy (0 d = desactivado). Ej.: 30 d muestra elementos de hace más de 30 días.",
                            "Minimum age in days relative to today (0 d = disabled). E.g. 30 d matches items older than 30 days.",
                        );
                        ui.label(t("Más viejo >", "Older than >"))
                            .on_hover_text(older_tip);
                        if ui
                            .add(
                                egui::DragValue::new(&mut self.older_than_days)
                                    .speed(5)
                                    .range(0..=20_000)
                                    .suffix(" d"),
                            )
                            .on_hover_text(older_tip)
                            .lost_focus()
                            && enter_pressed
                        {
                            trigger_search = true;
                        }
                        let newer_tip = t(
                            "Antigüedad máxima en días respecto a hoy (0 d = desactivado). Ej.: 2 d muestra elementos de los últimos 2 días.",
                            "Maximum age in days relative to today (0 d = disabled). E.g. 2 d matches items from the last 2 days.",
                        );
                        ui.label(t("Más nuevo <", "Newer than <"))
                            .on_hover_text(newer_tip);
                        if ui
                            .add(
                                egui::DragValue::new(&mut self.newer_than_days)
                                    .speed(5)
                                    .range(0..=20_000)
                                    .suffix(" d"),
                            )
                            .on_hover_text(newer_tip)
                            .lost_focus()
                            && enter_pressed
                        {
                            trigger_search = true;
                        }
                        ui.label(t("Propietario:", "Owner:"));
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut self.owner_query)
                                    .hint_text(t("DOMINIO\\user", "DOMAIN\\user"))
                                    .desired_width(110.0),
                            )
                            .lost_focus()
                            && enter_pressed
                        {
                            trigger_search = true;
                        }
                        ui.separator();
                        ui.checkbox(&mut self.only_duplicates, t("⧉ Duplicados", "⧉ Duplicates"));
                        ui.checkbox(&mut self.only_hardlinks, "🔗 Hardlinks");
                        ui.checkbox(&mut self.only_compressed, "🗜 NTFS");
                        ui.checkbox(&mut self.only_offline_cloud, "☁ Cloud");
                        ui.checkbox(&mut self.only_hidden, t("Ocultos", "Hidden"));
                        ui.checkbox(&mut self.only_system, t("Sistema", "System"));
                        ui.checkbox(&mut self.only_readonly, t("Solo Lect.", "Read-Only"));
                        ui.checkbox(&mut self.only_long_path, ">260");
                    });

                    // Row E: Dynamic Hybrid Media Metadata Filters (shown once any file is analyzed)
                    if !tree.media_meta.is_empty() {
                        let mut discovered_res: Vec<(String, u64)> = Vec::new();
                        let mut seen_res = AHashSet::new();
                        let mut discovered_codecs: Vec<MediaCodec> = Vec::new();
                        let mut seen_codecs = AHashSet::new();
                        let mut any_video_meta = false;

                        for m in tree.media_meta.values() {
                            if m.kind == MediaKind::Video {
                                any_video_meta = true;
                            }
                            if m.width > 0 && m.height > 0 {
                                let rs = m.resolution_string();
                                if seen_res.insert(rs.clone()) {
                                    discovered_res.push((rs, m.pixels()));
                                }
                            }
                            if m.codec != MediaCodec::Unknown && seen_codecs.insert(m.codec) {
                                discovered_codecs.push(m.codec);
                            }
                        }
                        discovered_res.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                        discovered_res.truncate(60);
                        discovered_codecs.sort_unstable_by_key(|c| c.label());

                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(t("🎬 Filtros Media:", "🎬 Media Filters:")).small().strong().color(pal.info));

                            let prev_res = self.media_res_filter.clone();
                            egui::ComboBox::from_id_salt("search_media_res")
                                .width(110.0)
                                .selected_text(if self.media_res_filter.is_empty() {
                                    t("Resolución: Todas", "Res: All")
                                } else {
                                    self.media_res_filter.as_str()
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.media_res_filter,
                                        String::new(),
                                        t("Todas", "All"),
                                    );
                                    for tier in ["8K", "4K", "1440p", "1080p", "720p", "<720p"] {
                                        ui.selectable_value(
                                            &mut self.media_res_filter,
                                            tier.to_string(),
                                            format!("★ {tier}"),
                                        );
                                    }
                                    if !discovered_res.is_empty() {
                                        ui.separator();
                                        for (rs, _) in &discovered_res {
                                            ui.selectable_value(
                                                &mut self.media_res_filter,
                                                rs.clone(),
                                                rs.as_str(),
                                            );
                                        }
                                    }
                                });
                            if self.media_res_filter != prev_res {
                                trigger_search = true;
                            }

                            let prev_codec = self.media_codec_filter;
                            egui::ComboBox::from_id_salt("search_media_codec")
                                .width(92.0)
                                .selected_text(
                                    self.media_codec_filter
                                        .map(|c| c.label())
                                        .unwrap_or_else(|| t("Códec: Todos", "Codec: All")),
                                )
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.media_codec_filter,
                                        None,
                                        t("Todos", "All"),
                                    );
                                    for c in &discovered_codecs {
                                        ui.selectable_value(
                                            &mut self.media_codec_filter,
                                            Some(*c),
                                            c.label(),
                                        );
                                    }
                                });
                            if self.media_codec_filter != prev_codec {
                                trigger_search = true;
                            }

                            let prev_orient = self.media_orient_filter;
                            egui::ComboBox::from_id_salt("search_media_orient")
                                .width(92.0)
                                .selected_text(
                                    self.media_orient_filter
                                        .map(|o| o.label())
                                        .unwrap_or_else(|| t("Orient.: Todas", "Orient: All")),
                                )
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.media_orient_filter,
                                        None,
                                        t("Todas", "All"),
                                    );
                                    for o in [
                                        MediaOrientation::Landscape,
                                        MediaOrientation::Portrait,
                                        MediaOrientation::Square,
                                    ] {
                                        ui.selectable_value(
                                            &mut self.media_orient_filter,
                                            Some(o),
                                            format!("{} {}", o.icon(), o.label()),
                                        );
                                    }
                                });
                            if self.media_orient_filter != prev_orient {
                                trigger_search = true;
                            }

                            if any_video_meta {
                                ui.label(RichText::new(t("Dur ≥", "Dur ≥")).small());
                                if ui
                                    .add(
                                        egui::DragValue::new(&mut self.media_min_dur_secs)
                                            .range(0..=86_400)
                                            .speed(5)
                                            .suffix(" s"),
                                    )
                                    .lost_focus()
                                    && enter_pressed
                                {
                                    trigger_search = true;
                                }
                                ui.label(RichText::new("FPS ≥").small());
                                if ui
                                    .add(
                                        egui::DragValue::new(&mut self.media_min_fps)
                                            .range(0.0..=240.0)
                                            .speed(1.0)
                                            .fixed_decimals(0),
                                    )
                                    .lost_focus()
                                    && enter_pressed
                                {
                                    trigger_search = true;
                                }
                                ui.label(RichText::new("Mbps ≥").small());
                                if ui
                                    .add(
                                        egui::DragValue::new(&mut self.media_min_bitrate_mbps)
                                            .range(0.0..=1000.0)
                                            .speed(0.5)
                                            .fixed_decimals(1),
                                    )
                                    .lost_focus()
                                    && enter_pressed
                                {
                                    trigger_search = true;
                                }
                            }
                            ui.label(RichText::new("MP ≥").small());
                            if ui
                                .add(
                                    egui::DragValue::new(&mut self.media_min_mp)
                                        .range(0.0..=500.0)
                                        .speed(0.5)
                                        .fixed_decimals(1),
                                )
                                .lost_focus()
                                && enter_pressed
                            {
                                trigger_search = true;
                            }
                        });
                    }
                });
        }

        if trigger_search {
            self.execute_search(tree, settings);
        }

        if let Some(err) = &self.regex_error {
            ui.label(RichText::new(err).strong().color(pal.danger));
        }

        // 3. Rich Summary Totals Bar (responsive without RTL overlap)
        let scan_total_logical = tree.logical_sizes.first().copied().unwrap_or(1).max(1);
        let pct_of_scan = (self.total_logical_bytes as f64 / scan_total_logical as f64) * 100.0;
        ui.horizontal_wrapped(|ui| {
            let cap_note = if self.total_matches_found as usize > self.results.len() {
                format!(
                    " ({} {})",
                    t("mostrando top", "showing top"),
                    format_count(self.results.len() as u64)
                )
            } else {
                String::new()
            };
            ui.label(
                RichText::new(format!(
                    "{}: {}{} ({} {}, {} {})  ·  {}: {} ({pct_of_scan:.2}%)  ·  {}: {}",
                    t("Coincidencias", "Matches"),
                    format_count(self.total_matches_found),
                    cap_note,
                    format_count(self.total_files_matched),
                    t("fich.", "files"),
                    format_count(self.total_dirs_matched),
                    t("carp.", "dirs"),
                    t("Lógico", "Logical"),
                    format_bytes(self.total_logical_bytes),
                    t("En Disco", "On Disk"),
                    format_bytes(self.total_allocated_bytes),
                ))
                .small()
                .strong()
                .color(pal.info),
            );
            ui.separator();
            if !self.results.is_empty()
                && ui
                    .button(t("☑ Selec. todo", "☑ Select all"))
                    .on_hover_text(t(
                        "Seleccionar todos los resultados visibles (Ctrl+A)",
                        "Select all visible search results (Ctrl+A)",
                    ))
                    .clicked()
            {
                master_toggle = Some(true);
            }
            if ui
                .add_enabled(
                    !self.results.is_empty(),
                    egui::Button::new(t("📤 Exportar resultados...", "📤 Export results...")),
                )
                .clicked()
            {
                action = Some(NodeAction::ExportNodes(self.results.clone()));
            }

            // On-Demand Multi-Threaded Media Analyzer button + live progress + thread count
            let mut pending_media_nodes: Vec<NodeId> = Vec::new();
            let mut analyzed_in_results = 0usize;
            for &nid in &self.results {
                if !tree.is_dir(nid) {
                    let ext = tree.ext(nid);
                    if is_known_video_ext(ext) || is_known_image_ext(ext) {
                        if tree.media_meta.contains_key(&nid) {
                            analyzed_in_results += 1;
                        } else {
                            pending_media_nodes.push(nid);
                        }
                    }
                }
            }

            ui.separator();
            if media_status.active {
                ui.spinner();
                let frac = if media_status.total > 0 {
                    (media_status.done as f32 / media_status.total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let eta_txt = if media_status.eta_secs >= 60.0 {
                    format!(
                        "~{}m {}s",
                        (media_status.eta_secs / 60.0) as u64,
                        (media_status.eta_secs % 60.0) as u64
                    )
                } else if media_status.eta_secs > 0.5 {
                    format!("~{:.0}s", media_status.eta_secs)
                } else {
                    String::new()
                };
                ui.label(
                    RichText::new(format!(
                        "{}: {} / {} ({:.0}/s{})",
                        t("Analizando media", "Analyzing media"),
                        format_count(media_status.done),
                        format_count(media_status.total),
                        media_status.files_per_sec,
                        if eta_txt.is_empty() {
                            String::new()
                        } else {
                            format!(" · {eta_txt}")
                        },
                    ))
                    .small()
                    .strong()
                    .color(pal.warning),
                );
                ui.add(egui::ProgressBar::new(frac).desired_width(88.0));
                if ui.button(t("✕ Cancelar", "✕ Cancel")).clicked() {
                    action = Some(NodeAction::CancelMediaAnalysis);
                }
            } else {
                ui.label(RichText::new("🧵").small())
                    .on_hover_text(t(
                        "Hilos paralelos del Analizador Media (por defecto 16)",
                        "Parallel worker threads for Media Analyzer (default 16)",
                    ));
                ui.add(
                    egui::DragValue::new(&mut settings.media_probe_threads)
                        .range(1..=64)
                        .speed(0.2),
                )
                .on_hover_text(t(
                    "Hilos paralelos para extraer metadatos y códecs (independiente del escaneo de disco)",
                    "Parallel worker threads for metadata & codec probing (independent of disk scanning)",
                ));

                let btn_lbl = if pending_media_nodes.is_empty() {
                    if analyzed_in_results > 0 {
                        format!(
                            "✓ {} ({})",
                            t("Media analizada", "Media analyzed"),
                            format_count(analyzed_in_results as u64)
                        )
                    } else {
                        t("⚡ Analizar media", "⚡ Analyze media").to_string()
                    }
                } else {
                    format!(
                        "⚡ {} ({})",
                        t("Analizar media", "Analyze media"),
                        format_count(pending_media_nodes.len() as u64)
                    )
                };
                if ui
                    .add_enabled(
                        !pending_media_nodes.is_empty(),
                        egui::Button::new(btn_lbl),
                    )
                    .on_hover_text(t(
                        "Extraer resolución, códec, duración, FPS, bitrate y color de vídeos e imágenes en los resultados actuales (Rust puro multihilo; omite archivos Cloud Offline)",
                        "Extract resolution, codec, duration, FPS, bitrate, and color for videos & images in current results (multi-threaded pure Rust; skips Cloud Offline files)",
                    ))
                    .clicked()
                {
                    action = Some(NodeAction::AnalyzeMedia(pending_media_nodes));
                }

                if !tree.media_meta.is_empty() {
                    let active_cols = self
                        .show_media_columns
                        .unwrap_or(analyzed_in_results > 0);
                    if ui
                        .selectable_label(
                            active_cols,
                            RichText::new(t("🎬 Columnas", "🎬 Columns")).small(),
                        )
                        .on_hover_text(t(
                            "Mostrar / ocultar columnas de metadatos media (oculta Duración/FPS/Bitrate automáticamente si solo hay imágenes)",
                            "Show / hide media metadata columns (auto-hides Duration/FPS/Bitrate when only images are present)",
                        ))
                        .clicked()
                    {
                        self.show_media_columns = Some(!active_cols);
                    }
                }
            }
        });
        ui.separator();

        // Determine smart column visibility:
        // - Show media columns automatically when any result has MediaMeta (or toggled by user).
        // - Auto-hide the 3 video-only columns (Duration, FPS, Bitrate) when results contain NO videos!
        let has_any_media_in_results = !tree.media_meta.is_empty()
            && self
                .results
                .iter()
                .any(|nid| tree.media_meta.contains_key(nid));
        let show_media_cols = self.show_media_columns.unwrap_or(has_any_media_in_results);
        let has_any_video_in_results = show_media_cols
            && self.results.iter().any(|&nid| {
                !tree.is_dir(nid)
                    && (is_known_video_ext(tree.ext(nid))
                        || tree
                            .media_meta
                            .get(&nid)
                            .map(|m| m.kind == MediaKind::Video)
                            .unwrap_or(false))
            });
        let show_video_only_cols = show_media_cols && has_any_video_in_results;

        // 4. 11-Column Sortable Results Table + Horizontal Scroll & Multi-Select Checkbox Column
        let total_rows = self.results.len();
        let sel_rev = selection.revision();
        let all_results_selected =
            if self.results.is_empty() || selection.len() < self.results.len() {
                false
            } else if self.cached_sel_rev == sel_rev
                && self.cached_sel_search_gen == self.search_generation
            {
                self.cached_all_selected
            } else {
                let all_sel = self.results.iter().all(|&n| selection.contains(n));
                self.cached_sel_rev = sel_rev;
                self.cached_sel_search_gen = self.search_generation;
                self.cached_all_selected = all_sel;
                all_sel
            };
        let show_seconds = settings.show_timestamp_seconds;

        egui::ScrollArea::horizontal()
            .id_salt("search_table_hscroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
        let mut table = TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .min_scrolled_height(0.0)
            .auto_shrink([false, false])
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::exact(26.0)) // Select checkbox
            .column(Column::initial(175.0).at_least(100.0).clip(true))
            .column(Column::initial(80.0).at_least(58.0))
            .column(Column::initial(82.0).at_least(60.0))
            .column(Column::initial(82.0).at_least(60.0))
            .column(Column::initial(58.0).at_least(44.0))
            .column(Column::initial(120.0).at_least(78.0).clip(true));
        if show_media_cols {
            table = table
                .column(Column::initial(96.0).at_least(72.0)) // Resolution
                .column(Column::initial(112.0).at_least(78.0).clip(true)); // Codec / Color
            if show_video_only_cols {
                table = table
                    .column(Column::initial(72.0).at_least(56.0)) // Duration
                    .column(Column::initial(54.0).at_least(42.0)) // FPS
                    .column(Column::initial(82.0).at_least(64.0)); // Bitrate
            }
            table = table.column(Column::initial(118.0).at_least(80.0).clip(true)); // MP / Orientation
        }
        table = table
            .column(Column::initial(108.0).at_least(84.0)) // Created
            .column(Column::initial(108.0).at_least(84.0)) // Modified
            .column(Column::initial(95.0).at_least(60.0).clip(true))
            .column(Column::initial(52.0).at_least(38.0))
            .column(Column::remainder().at_least(180.0).clip(true));

        table
            .header(26.0, |mut h| {
                h.col(|ui| {
                    let mut all_chk = all_results_selected;
                    if ui
                        .checkbox(&mut all_chk, "")
                        .on_hover_text(t(
                            "Seleccionar / deseleccionar todos los resultados (Ctrl+A)",
                            "Select / deselect all results (Ctrl+A)",
                        ))
                        .changed()
                    {
                        master_toggle = Some(all_chk);
                    }
                });
                let mut hdr =
                    |row: &mut egui_extras::TableRow<'_, '_>, label: &str, col: SearchSortColumn| {
                        row.col(|ui| {
                            if sort_header_button(ui, label, self.sort_col == col, self.sort_desc) {
                                sort_clicked = Some(col);
                            }
                        });
                    };
                hdr(&mut h, t("Nombre", "Name"), SearchSortColumn::Name);
                hdr(&mut h, t("Tipo/Ext", "Type/Ext"), SearchSortColumn::CategoryExt);
                hdr(&mut h, t("Lógico", "Logical"), SearchSortColumn::LogicalSize);
                hdr(&mut h, t("En Disco", "On Disk"), SearchSortColumn::AllocatedSize);
                hdr(&mut h, "%", SearchSortColumn::PctTotal);
                hdr(&mut h, t("Etiquetas", "Flags"), SearchSortColumn::Flags);
                if show_media_cols {
                    hdr(&mut h, t("Resolución", "Resolution"), SearchSortColumn::MediaResolution);
                    hdr(&mut h, t("Códec / Color", "Codec / Color"), SearchSortColumn::MediaCodec);
                    if show_video_only_cols {
                        hdr(&mut h, t("Duración", "Duration"), SearchSortColumn::MediaDuration);
                        hdr(&mut h, "FPS", SearchSortColumn::MediaFps);
                        hdr(&mut h, "Bitrate", SearchSortColumn::MediaBitrate);
                    }
                    hdr(
                        &mut h,
                        if show_video_only_cols {
                            t("MP / Orient.", "MP / Orient.")
                        } else {
                            t("MP / Aspecto", "MP / Aspect")
                        },
                        SearchSortColumn::MediaMpOrientation,
                    );
                }
                hdr(&mut h, t("Creado", "Created"), SearchSortColumn::Created);
                hdr(&mut h, t("Modificado", "Modified"), SearchSortColumn::Modified);
                hdr(&mut h, t("Propietario", "Owner"), SearchSortColumn::Owner);
                hdr(&mut h, t("Atrib.", "Attrs"), SearchSortColumn::Attributes);
                hdr(&mut h, t("Ruta completa", "Full Path"), SearchSortColumn::FullPath);
            })
            .body(|body| {
                body.rows(24.0, total_rows, |mut row| {
                    let nid = self.results[row.index()];
                    let idx = nid.index();
                    let is_dir = tree.is_dir(nid);
                    let is_sel = selection.contains(nid);
                    row.set_selected(is_sel);
                    let path = tree.resolve_path(nid);

                    // Checkbox column
                    row.col(|ui| {
                        let mut chk = is_sel;
                        if ui.checkbox(&mut chk, "").changed() {
                            pending_check = Some((nid, chk));
                        }
                    });

                    // 0: Name + unified single/multi context menu
                    row.col(|ui| {
                        let icon = if is_dir { "📁" } else { "📄" };
                        let r = ui.selectable_label(is_sel, format!("{icon} {}", tree.name(nid)));
                        if r.clicked() {
                            pending_click = Some((nid, ui.input(|i| i.modifiers)));
                        }
                        if r.secondary_clicked() {
                            pending_rclick = Some(nid);
                        }
                        if r.double_clicked() {
                            reveal_in_explorer(&path);
                        }
                        r.context_menu(|ui| {
                            let targets = selection.context_targets_for(nid);
                            if let Some(act) = show_node_actions_menu(
                                ui,
                                tree,
                                &targets,
                                Some(MenuScope {
                                    visible_nodes: &self.results,
                                    allow_tree_ops: false,
                                }),
                                settings,
                                read_only_locked,
                            ) {
                                action = Some(act);
                            }
                        });
                    });

                    // 1: Category + Ext
                    row.col(|ui| {
                        if is_dir {
                            ui.label(RichText::new(t("📁 Carpeta", "📁 Folder")).small().weak());
                        } else {
                            let ext = tree.ext(nid);
                            let cat = FileCategory::from_extension(ext);
                            let txt = if ext.is_empty() {
                                format!("{} —", cat.icon())
                            } else {
                                format!("{} .{ext}", cat.icon())
                            };
                            ui.label(RichText::new(txt).small().color(pal.adapt_rgb(cat.accent_rgb())))
                                .on_hover_text(cat.label());
                        }
                    });

                    // 2: Logical Size
                    row.col(|ui| {
                        ui.label(format_bytes(tree.logical_sizes[idx]));
                    });

                    // 3: Allocated Size
                    row.col(|ui| {
                        if !is_dir && tree.flags[idx].contains(NodeFlags::IS_HARDLINK_DUP) {
                            ui.label(
                                RichText::new("0 B (hl)")
                                    .small()
                                    .color(pal.hardlink),
                            );
                        } else {
                            ui.label(format_bytes(tree.allocated_sizes[idx]));
                        }
                    });

                    // 4: % of total scan
                    row.col(|ui| {
                        let pct = (tree.logical_sizes[idx] as f64 / scan_total_logical as f64)
                            * 100.0;
                        ui.label(RichText::new(format!("{pct:.2}%")).small());
                    });

                    // 5: Flags / Diagnostic badges
                    row.col(|ui| {
                        let f = tree.flags[idx];
                        let a = tree.win_attrs[idx];
                        let mut tags: Vec<&'static str> = Vec::new();
                        if f.contains(NodeFlags::IS_DUPLICATE) {
                            tags.push("⧉ Dup");
                        }
                        if f.contains(NodeFlags::IS_HARDLINK_DUP) {
                            tags.push("🔗 HL");
                        }
                        if a.contains(WinAttrs::COMPRESSED) {
                            tags.push("🗜 NTFS");
                        }
                        if a.contains(WinAttrs::OFFLINE_CLOUD) {
                            tags.push("☁ Cloud");
                        }
                        if f.contains(NodeFlags::IS_LONG_PATH) {
                            tags.push(">260");
                        }
                        if tags.is_empty() {
                            ui.label(RichText::new("—").weak());
                        } else {
                            ui.label(
                                RichText::new(tags.join(" "))
                                    .small()
                                    .strong()
                                    .color(pal.info),
                            );
                        }
                    });

                    // Optional Media Metadata Columns (auto-hides Duration/FPS/Bitrate when only images)
                    if show_media_cols {
                        let m_opt = tree.media_meta.get(&nid);
                        row.col(|ui| {
                            if let Some(m) = m_opt {
                                ui.label(RichText::new(m.resolution_string()).small().monospace());
                            } else {
                                ui.label(RichText::new("—").weak());
                            }
                        });
                        row.col(|ui| {
                            if let Some(m) = m_opt {
                                ui.label(RichText::new(m.codec_color_summary()).small());
                            } else {
                                ui.label(RichText::new("—").weak());
                            }
                        });
                        if show_video_only_cols {
                            row.col(|ui| {
                                if let Some(m) = m_opt {
                                    ui.label(
                                        RichText::new(format_duration_ms(m.duration_ms))
                                            .small()
                                            .monospace(),
                                    );
                                } else {
                                    ui.label(RichText::new("—").weak());
                                }
                            });
                            row.col(|ui| {
                                if let Some(m) = m_opt {
                                    ui.label(
                                        RichText::new(format_fps_x100(m.fps_x100))
                                            .small()
                                            .monospace(),
                                    );
                                } else {
                                    ui.label(RichText::new("—").weak());
                                }
                            });
                            row.col(|ui| {
                                if let Some(m) = m_opt {
                                    ui.label(
                                        RichText::new(format_bitrate_kbps(m.bitrate_kbps)).small(),
                                    );
                                } else {
                                    ui.label(RichText::new("—").weak());
                                }
                            });
                        }
                        row.col(|ui| {
                            if let Some(m) = m_opt {
                                ui.label(RichText::new(m.mp_orientation_summary()).small());
                            } else {
                                ui.label(RichText::new("—").weak());
                            }
                        });
                    }

                    // 6: Created
                    row.col(|ui| {
                        ui.label(format_timestamp_opts(
                            tree.effective_ctime(nid),
                            show_seconds,
                        ));
                    });

                    // 7: Modified
                    row.col(|ui| {
                        ui.label(format_timestamp_opts(
                            tree.effective_mtime(nid),
                            show_seconds,
                        ));
                    });

                    // 8: Owner
                    row.col(|ui| {
                        let o = tree.owner(nid);
                        if o.is_empty() {
                            ui.label(RichText::new("—").weak());
                        } else {
                            ui.label(RichText::new(o).small());
                        }
                    });

                    // 8: Attributes
                    row.col(|ui| {
                        ui.label(
                            RichText::new(tree.win_attrs[idx].to_compact_string())
                                .small()
                                .monospace(),
                        );
                    });

                    // 9: Full Path
                    row.col(|ui| {
                        let pr = ui.selectable_label(
                            is_sel,
                            RichText::new(path.to_string_lossy().as_ref())
                                .small()
                                .monospace(),
                        );
                        if pr.clicked() {
                            pending_click = Some((nid, ui.input(|i| i.modifiers)));
                        }
                        if pr.secondary_clicked() {
                            pending_rclick = Some(nid);
                        }
                        pr.context_menu(|ui| {
                            let targets = selection.context_targets_for(nid);
                            if let Some(act) = show_node_actions_menu(
                                ui,
                                tree,
                                &targets,
                                Some(MenuScope {
                                    visible_nodes: &self.results,
                                    allow_tree_ops: false,
                                }),
                                settings,
                                read_only_locked,
                            ) {
                                action = Some(act);
                            }
                        });
                    });
                });
            });
            });

        if let Some(chk_all) = master_toggle {
            if chk_all {
                selection.select_all(&self.results);
            } else {
                selection.clear();
            }
        }
        if let Some((nid, chk)) = pending_check {
            selection.set_checked(nid, chk);
        }
        if let Some((nid, mods)) = pending_click {
            selection.handle_click(nid, mods, &self.results);
        }
        if let Some(nid) = pending_rclick {
            selection.ensure_for_context_menu(nid);
        }
        if let Some(col) = sort_clicked {
            if self.sort_col == col {
                self.sort_desc = !self.sort_desc;
            } else {
                self.sort_col = col;
                self.sort_desc = !matches!(
                    col,
                    SearchSortColumn::Name
                        | SearchSortColumn::CategoryExt
                        | SearchSortColumn::Owner
                        | SearchSortColumn::Attributes
                        | SearchSortColumn::FullPath
                );
            }
            self.resort_results(tree);
        }

        action
    }
}

fn search_node_flags_rank(tree: &ScanTree, nid: NodeId) -> u8 {
    let idx = nid.index();
    let f = tree.flags[idx];
    let a = tree.win_attrs[idx];
    let mut bits = 0u8;
    if f.contains(NodeFlags::IS_DUPLICATE) {
        bits |= 1 << 4;
    }
    if f.contains(NodeFlags::IS_HARDLINK_DUP) {
        bits |= 1 << 3;
    }
    if a.contains(WinAttrs::COMPRESSED) {
        bits |= 1 << 2;
    }
    if a.contains(WinAttrs::OFFLINE_CLOUD) {
        bits |= 1 << 1;
    }
    if f.contains(NodeFlags::IS_LONG_PATH) {
        bits |= 1;
    }
    bits
}

fn size_unit_combo(ui: &mut Ui, id: &str, unit: &mut SizeUnit) {
    egui::ComboBox::from_id_salt(id)
        .width(42.0)
        .selected_text(unit.label())
        .show_ui(ui, |ui| {
            for u in SizeUnit::ALL {
                ui.selectable_value(unit, u, u.label());
            }
        });
}

const NO_EXT_TOKEN: &str = "<none>";

fn materialize_ext_stats(tree: &ScanTree, ext_acc: Vec<(u64, u64, u64)>) -> Vec<ExtensionInfo> {
    ext_acc
        .into_iter()
        .enumerate()
        .filter(|&(_, (cnt, _, _))| cnt > 0)
        .filter_map(|(id, (cnt, log_b, alloc_b))| {
            let base = tree.extensions.get(id as u16)?;
            Some(ExtensionInfo {
                id: base.id,
                ext: base.ext.clone(),
                color: base.color,
                file_count: cnt,
                total_logical_bytes: log_b,
                total_allocated_bytes: alloc_b,
            })
        })
        .collect()
}

#[inline]
fn cmp_ascii_ignore_case(a: &str, b: &str) -> std::cmp::Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

fn parse_ext_set(raw: &str) -> AHashSet<String> {
    raw.split([',', ';', ' ', '\t'])
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .map(|s| if s == NO_EXT_TOKEN { String::new() } else { s })
        .collect()
}

pub(crate) fn format_ext_token(ext: &str) -> String {
    let clean = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if clean.is_empty() {
        NO_EXT_TOKEN.to_string()
    } else {
        clean
    }
}

fn parse_csv_tokens(csv: &str) -> Vec<String> {
    csv.split([',', ';', ' ', '\t'])
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn merge_exts_into_csv(csv: &mut String, exts: &[String]) {
    let mut parts = parse_csv_tokens(csv);
    for ext in exts {
        let tok = format_ext_token(ext);
        if !parts.iter().any(|p| p == &tok) {
            parts.push(tok);
        }
    }
    *csv = parts.join(", ");
}

fn remove_exts_from_csv(csv: &mut String, exts: &[String]) {
    if csv.trim().is_empty() {
        return;
    }
    let to_remove: AHashSet<String> = exts.iter().map(|e| format_ext_token(e)).collect();
    let parts: Vec<String> = parse_csv_tokens(csv)
        .into_iter()
        .filter(|p| !to_remove.contains(p))
        .collect();
    *csv = parts.join(", ");
}

fn toggle_ext_in_csv(csv: &mut String, ext: &str) {
    let ext_low = format_ext_token(ext);
    let mut parts = parse_csv_tokens(csv);
    if let Some(pos) = parts.iter().position(|e| e == &ext_low) {
        parts.remove(pos);
    } else {
        parts.push(ext_low);
    }
    *csv = parts.join(", ");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn build_sample_tree() -> (ScanTree, NodeId, NodeId, NodeId, NodeId, NodeId) {
        let mut tree = ScanTree::new();
        let root = tree.add_root_target(Path::new(r"P:\Proyectos"));
        let fotos = tree.add_child(root, "Fotos", NodeFlags::IS_DIR, 0, 0, 1_700_000_000);
        let cad = tree.add_child(root, "CAD", NodeFlags::IS_DIR, 0, 0, 1_700_000_000);

        let bmp = tree.add_child_full(
            fotos,
            "RAW_SCAN.bmp",
            NodeFlags::IS_DUPLICATE,
            WinAttrs::ARCHIVE,
            50_000_000,
            50_000_000,
            0x1001,
            1_650_000_000,
        );
        let mp4 = tree.add_child_full(
            fotos,
            "drone_4k.mp4",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            200_000_000,
            200_000_000,
            0x1002,
            1_720_000_000,
        );
        let dwg = tree.add_child_full(
            cad,
            "planta_v1.dwg",
            NodeFlags::empty(),
            WinAttrs::READONLY | WinAttrs::COMPRESSED,
            15_000_000,
            8_000_000,
            0x1003,
            1_700_000_000,
        );
        // Hardlink twin of dwg
        let dwg_hl = tree.add_child_full(
            cad,
            "planta_link.dwg",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            15_000_000,
            8_000_000,
            0x1003,
            1_700_000_000,
        );
        tree.deduplicate_hardlinks();
        (tree, fotos, bmp, mp4, dwg, dwg_hl)
    }

    #[test]
    fn test_advanced_search_categories_extensions_units_and_flags() {
        let (tree, fotos, bmp, mp4, dwg, dwg_hl) = build_sample_tree();
        let mut settings = AppSettings::default();

        // 1. Category filter: CAD/BIM/3D only
        let mut s = SearchViewState {
            selected_categories: vec![FileCategory::CadBim3d],
            ..Default::default()
        };
        s.execute_search(&tree, &mut settings);
        assert_eq!(s.total_files_matched, 2);
        assert!(s.results.contains(&dwg) && s.results.contains(&dwg_hl));

        // 2. Multi-extension include + exclude
        let mut s2 = SearchViewState {
            include_exts_input: ".bmp, mp4, dwg".into(),
            exclude_exts_input: "dwg".into(),
            ..Default::default()
        };
        s2.execute_search(&tree, &mut settings);
        assert_eq!(s2.total_files_matched, 2);
        assert_eq!(s2.results, vec![mp4, bmp]); // sorted descending by logical size
        assert_eq!(s2.total_logical_bytes, 250_000_000);

        // 3. Size units (MB / GB) & physical size deduplication
        let mut s3 = SearchViewState {
            min_logical_val: 100.0,
            min_logical_unit: SizeUnit::Mb,
            ..Default::default()
        };
        s3.execute_search(&tree, &mut settings);
        assert_eq!(s3.results, vec![mp4]);

        // 4. Hardlinks + Duplicates + Scope folder
        let mut s4 = SearchViewState {
            only_hardlinks: true,
            ..Default::default()
        };
        s4.execute_search(&tree, &mut settings);
        assert_eq!(s4.results.len(), 2);

        let mut s5 = SearchViewState {
            only_duplicates: true,
            scope_folder: Some(fotos),
            ..Default::default()
        };
        s5.execute_search(&tree, &mut settings);
        assert_eq!(s5.results, vec![bmp]);

        // 5. Case-sensitive + whole phrase + history persistence
        let mut s6 = SearchViewState {
            query: "RAW_SCAN.bmp".into(),
            whole_phrase: true,
            case_sensitive: true,
            ..Default::default()
        };
        s6.execute_search(&tree, &mut settings);
        assert_eq!(s6.results, vec![bmp]);
        assert_eq!(settings.search_history.first().map(String::as_str), Some("RAW_SCAN.bmp"));
    }

    #[test]
    fn test_search_matched_extensions_aggregation_and_narrowing() {
        let now = chrono::Utc::now().timestamp();
        let mut tree = ScanTree::new();
        let root = tree.add_root_target(Path::new(r"D:\Data"));
        // 10 days old (matches older_than_days = 4)
        let _old_pdf1 = tree.add_child_full(
            root,
            "report1.pdf",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            10_000,
            12_288,
            0x2001,
            now - 10 * 86_400,
        );
        let _old_pdf2 = tree.add_child_full(
            root,
            "report2.pdf",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            20_000,
            20_480,
            0x2002,
            now - 6 * 86_400,
        );
        let _old_dwg = tree.add_child_full(
            root,
            "plan.dwg",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            50_000,
            40_960,
            0x2003,
            now - 8 * 86_400,
        );
        // Hardlink twin of old_dwg (allocated must be 0 in matched_extensions!)
        let _old_dwg_hl = tree.add_child_full(
            root,
            "plan_link.dwg",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            50_000,
            40_960,
            0x2003,
            now - 8 * 86_400,
        );
        // Only 1 day old (must NOT match older_than_days = 4)
        let _fresh_jpg = tree.add_child_full(
            root,
            "today.jpg",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            999_999,
            999_999,
            0x2004,
            now - 86_400,
        );
        tree.deduplicate_hardlinks();

        let mut settings = AppSettings::default();
        let mut s = SearchViewState {
            older_than_days: 4,
            ..Default::default()
        };
        s.execute_search(&tree, &mut settings);
        assert!(s.has_executed_search);
        assert_eq!(s.search_generation, 1);
        assert_eq!(s.total_files_matched, 4);
        assert_eq!(s.matched_extensions.len(), 2);

        let pdf_ext = s
            .matched_extensions
            .iter()
            .find(|e| e.ext == "pdf")
            .expect("pdf extension aggregated");
        assert_eq!(pdf_ext.file_count, 2);
        assert_eq!(pdf_ext.total_logical_bytes, 30_000);
        assert_eq!(pdf_ext.total_allocated_bytes, 32_768);

        let dwg_ext = s
            .matched_extensions
            .iter()
            .find(|e| e.ext == "dwg")
            .expect("dwg extension aggregated");
        assert_eq!(dwg_ext.file_count, 2);
        assert_eq!(dwg_ext.total_logical_bytes, 100_000);
        assert_eq!(dwg_ext.total_allocated_bytes, 40_960); // hardlink dup deduplicated

        assert!(s.matched_extensions.iter().all(|e| e.ext != "jpg"));
        assert!(s.active_filter_summary(&tree).contains("> 4 d"));

        // Narrowing to .pdf preserves older_than_days = 4, updates matched_extensions to 1,
        // and keeps BOTH filtered extensions (.pdf + .dwg) in picker_extensions for multi-select!
        s.narrow_to_extension("pdf", &tree, &mut settings);
        assert_eq!(s.older_than_days, 4);
        assert_eq!(s.total_files_matched, 2);
        assert_eq!(s.matched_extensions.len(), 1);
        assert_eq!(s.matched_extensions[0].ext, "pdf");
        assert_eq!(s.picker_extensions.len(), 2);
        assert!(s.picker_extensions.iter().all(|e| e.ext != "jpg"));

        // Reset clears active search state
        s.reset_filters();
        assert!(!s.has_executed_search);
        assert!(s.matched_extensions.is_empty());
        assert!(s.picker_extensions.is_empty());
    }

    #[test]
    fn test_uncapped_results_optional_limit_and_full_extension_picker() {
        let now = chrono::Utc::now().timestamp();
        let mut tree = ScanTree::new();
        let root = tree.add_root_target(Path::new(r"D:\BigScan"));

        // Create 40 distinct recent extensions (more than old Top 25 limit) + 1 extensionless file
        // + 300 old files (so total > 100 cap and global != filtered counts/sizes).
        for i in 0..40u32 {
            let name = format!("recent_{i:02}.ext{i:02}");
            tree.add_child_full(
                root,
                &name,
                NodeFlags::empty(),
                WinAttrs::ARCHIVE,
                (i as u64 + 1) * 1_000,
                (i as u64 + 1) * 4_096,
                0x3000 + i as u64,
                now - 86_400, // 1 day old
            );
        }
        tree.add_child_full(
            root,
            "README",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            5_000,
            4_096,
            0x3999,
            now - 86_400,
        );
        for i in 0..300u32 {
            let name = format!("old_{i:03}.ext00");
            tree.add_child_full(
                root,
                &name,
                NodeFlags::empty(),
                WinAttrs::ARCHIVE,
                9_000_000,
                9_000_000,
                0x4000 + i as u64,
                now - 30 * 86_400, // 30 days old
            );
        }

        // 1. Default settings (`search_limit_results == false`) return ALL 341 matches even if search_max_results = 100
        let mut settings = AppSettings {
            search_limit_results: false,
            search_max_results: 100,
            ..Default::default()
        };
        let mut s = SearchViewState::default();
        s.execute_search(&tree, &mut settings);
        assert_eq!(s.total_matches_found, 341);
        assert_eq!(s.results.len(), 341);

        // 2. Opting into `search_limit_results = true` caps `results` to `search_max_results` while keeping exact totals
        settings.search_limit_results = true;
        s.execute_search(&tree, &mut settings);
        assert_eq!(s.total_matches_found, 341);
        assert_eq!(s.results.len(), 100);

        // 3. Filtered search (`newer_than_days = 4`): picker_extensions shows ALL 41 filtered extensions
        //    (40 named + 1 extensionless) with exact filtered file counts and sizes (NOT global partition totals!)
        settings.search_limit_results = false;
        s.newer_than_days = 4;
        s.execute_search(&tree, &mut settings);
        assert_eq!(s.total_files_matched, 41);
        assert_eq!(s.matched_extensions.len(), 41);
        assert_eq!(s.picker_extensions.len(), 41);

        let ext00 = s
            .picker_extensions
            .iter()
            .find(|e| e.ext == "ext00")
            .expect("ext00 present in filtered picker");
        assert_eq!(ext00.file_count, 1); // NOT 301 from full partition
        assert_eq!(ext00.total_logical_bytes, 1_000);

        // 4. Selecting extensionless `<none>` via toggle_ext_in_csv matches ONLY README while preserving all 41 in picker
        toggle_ext_in_csv(&mut s.include_exts_input, "");
        assert_eq!(s.include_exts_input, NO_EXT_TOKEN);
        s.execute_search(&tree, &mut settings);
        assert_eq!(s.total_files_matched, 1);
        assert_eq!(s.matched_extensions.len(), 1);
        assert_eq!(s.matched_extensions[0].ext, "");
        assert_eq!(s.picker_extensions.len(), 41);
    }

    #[test]
    fn test_search_creation_date_filter_and_sort() {
        let now = chrono::Utc::now().timestamp();
        let mut tree = ScanTree::new();
        let root = tree.add_root_target(Path::new(r"D:\Dates"));

        // File A: created 1 day ago, modified 20 days ago (e.g., copied/restored archive)
        let a = tree.add_child_full_with_ctime(
            root,
            "copied_old.zip",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            10_000,
            12_288,
            0x5001,
            now - 20 * 86_400,
            now - 86_400,
        );
        // File B: created 40 days ago, modified 1 day ago (long-lived doc edited recently)
        let b = tree.add_child_full_with_ctime(
            root,
            "edited_doc.docx",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            20_000,
            20_480,
            0x5002,
            now - 86_400,
            now - 40 * 86_400,
        );
        // File C: created 30 days ago, modified 30 days ago
        let c = tree.add_child_full_with_ctime(
            root,
            "ancient.bak",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            30_000,
            32_768,
            0x5003,
            now - 30 * 86_400,
            now - 30 * 86_400,
        );
        tree.recompute_aggregates();

        let mut settings = AppSettings::default();

        // 1. Modified < 3 days -> only B
        let mut s = SearchViewState {
            date_filter_field: DateFilterField::Modified,
            newer_than_days: 3,
            ..Default::default()
        };
        s.execute_search(&tree, &mut settings);
        assert_eq!(s.results, vec![b]);

        // 2. Created < 3 days -> only A
        s.date_filter_field = DateFilterField::Created;
        s.execute_search(&tree, &mut settings);
        assert_eq!(s.results, vec![a]);

        // 3. Either < 3 days -> both A and B (sorted descending by logical size: B then A)
        s.date_filter_field = DateFilterField::Either;
        s.execute_search(&tree, &mut settings);
        assert_eq!(s.results, vec![b, a]);

        // 4. Sort all files by Created descending -> A (1d), C (30d), B (40d)
        s.newer_than_days = 0;
        s.sort_col = SearchSortColumn::Created;
        s.sort_desc = true;
        s.execute_search(&tree, &mut settings);
        assert_eq!(s.results, vec![a, c, b]);
    }

    #[test]
    fn test_search_multi_extension_include_append_exclude_and_none() {
        let mut tree = ScanTree::new();
        let root = tree.add_root_target(Path::new(r"D:\Exts"));
        let f_pdf = tree.add_child_full(
            root,
            "a.pdf",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            100,
            100,
            1,
            1_700_000_000,
        );
        let f_dwg = tree.add_child_full(
            root,
            "b.dwg",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            200,
            200,
            2,
            1_700_000_000,
        );
        let f_bak = tree.add_child_full(
            root,
            "c.bak",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            300,
            300,
            3,
            1_700_000_000,
        );
        let f_none = tree.add_child_full(
            root,
            "LICENSE",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            400,
            400,
            4,
            1_700_000_000,
        );
        tree.recompute_aggregates();

        let mut settings = AppSettings::default();
        let mut s = SearchViewState::default();

        // 1. Fresh search for multiple extensions including extensionless ("")
        s.search_for_extensions(&["pdf".into(), "".into()], &tree, &mut settings);
        assert_eq!(s.include_exts_input, "pdf, <none>");
        assert_eq!(s.results, vec![f_none, f_pdf]);

        // 2. Append another extension while preserving existing include_exts_input
        s.narrow_to_extensions(&["dwg".into()], true, &tree, &mut settings);
        assert_eq!(s.include_exts_input, "pdf, <none>, dwg");
        assert_eq!(s.results, vec![f_none, f_dwg, f_pdf]);

        // 3. Exclude an already-included extension -> moves it to exclude & removes contradiction from include
        s.exclude_extensions_in_search(&["pdf".into()], &tree, &mut settings);
        assert_eq!(s.exclude_exts_input, "pdf");
        assert_eq!(s.include_exts_input, "<none>, dwg");
        assert_eq!(s.results, vec![f_none, f_dwg]);

        // 4. Replace narrow_to_extensions with bak + pdf -> clears pdf from exclude_exts_input
        s.narrow_to_extensions(&["bak".into(), "pdf".into()], false, &tree, &mut settings);
        assert_eq!(s.include_exts_input, "bak, pdf");
        assert_eq!(s.exclude_exts_input, "");
        assert_eq!(s.results, vec![f_bak, f_pdf]);
    }

    #[test]
    fn test_search_for_and_narrow_to_categories() {
        let mut tree = ScanTree::new();
        let root = tree.add_root_target(Path::new(r"D:\Cats"));
        let f_mp4 = tree.add_child_full(
            root,
            "clip.mp4",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            500,
            500,
            1,
            1_700_000_000,
        );
        let f_gpkg = tree.add_child_full(
            root,
            "map.gpkg",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            400,
            400,
            2,
            1_700_000_000,
        );
        let f_bak = tree.add_child_full(
            root,
            "old.bak",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            300,
            300,
            3,
            1_700_000_000,
        );
        tree.recompute_aggregates();

        let mut settings = AppSettings::default();
        let mut s = SearchViewState::default();

        s.search_for_categories(&[FileCategory::Video], &tree, &mut settings);
        assert_eq!(s.results, vec![f_mp4]);

        s.min_logical_val = 200.0;
        s.min_logical_unit = SizeUnit::Bytes;
        s.narrow_to_categories(&[FileCategory::GisMapping], true, &tree, &mut settings);
        assert_eq!(s.selected_categories, vec![FileCategory::Video, FileCategory::GisMapping]);
        assert_eq!(s.results, vec![f_mp4, f_gpkg]);

        s.narrow_to_categories(&[FileCategory::TempBackup], false, &tree, &mut settings);
        assert_eq!(s.selected_categories, vec![FileCategory::TempBackup]);
        assert_eq!(s.results, vec![f_bak]);
        assert_eq!(s.min_logical_val, 200.0);
    }
}
