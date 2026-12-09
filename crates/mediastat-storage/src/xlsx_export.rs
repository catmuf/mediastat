//! Native Microsoft Excel (`.xlsx`) exporter powered by `rust_xlsxwriter`.
//!
//! Stores exact raw byte counts as numeric Excel cells with per-cell custom number formats
//! (`TB`, `GB`, `MB`, `KB`, `B`) so Excel natively sorts (`TB > GB > MB > KB > B`), filters by
//! numeric thresholds or unit tier, and dynamically totals via `SUBTOTAL` in structured Excel Tables.

use std::path::Path;

use ahash::AHashMap;
use anyhow::Result;
use chrono::{DateTime, Local};
use mediastat_core::{
    classify_storage_tier, format_bitrate_kbps, format_duration_ms, format_fps_x100, t,
    FileCategory, IssueKind, NodeFlags, NodeId, ScanIssue, ScanTree, StorageTierConfig, WinAttrs,
};
use rust_xlsxwriter::{
    Color, Format, FormatAlign, Table, TableColumn, TableFunction, TableStyle, Workbook, Worksheet,
};

/// Maximum data rows per Excel worksheet (Excel hard limit is 1,048,576 including header & total row).
const MAX_DATA_ROWS_PER_SHEET: usize = 1_048_570;

/// Reusable per-unit Excel custom number formats (exact numeric bytes rendered as TB/GB/MB/KB/B).
struct ByteFormats {
    b: Format,
    kb: Format,
    mb: Format,
    gb: Format,
    tb: Format,
}

impl ByteFormats {
    fn new(bold: bool) -> Self {
        let mk = |num_fmt: &str| {
            let f = Format::new()
                .set_num_format(num_fmt)
                .set_align(FormatAlign::Right);
            if bold {
                f.set_bold()
            } else {
                f
            }
        };
        Self {
            b: mk("#,##0 \"B\""),
            kb: mk("#,##0.00, \"KB\""),
            mb: mk("#,##0.00,, \"MB\""),
            gb: mk("#,##0.00,,, \"GB\""),
            tb: mk("#,##0.00,,,, \"TB\""),
        }
    }

    #[inline]
    fn for_bytes(&self, bytes: u64) -> &Format {
        if bytes >= 1_000_000_000_000 {
            &self.tb
        } else if bytes >= 1_000_000_000 {
            &self.gb
        } else if bytes >= 1_000_000 {
            &self.mb
        } else if bytes >= 1_000 {
            &self.kb
        } else {
            &self.b
        }
    }
}

struct ExtAgg {
    ext: String,
    category: &'static str,
    files: u64,
    logical_bytes: u64,
    allocated_bytes: u64,
}

/// Write a multi-sheet native Excel `.xlsx` workbook:
/// 1. `Archivos` / `Files` — Excel Table with AutoFilter, frozen header, native dates,
///    per-cell `TB/GB/MB/KB/B` numeric byte formatting, `Unidad` bucket, and live `SUBTOTAL` Total Row.
/// 2. `Extensiones` / `Extensions` — aggregated breakdown by extension with native Excel Table.
/// 3. `Resumen` / `Summary` — totals + breakdowns by capacity unit (`TB..B`) and Storage Tier.
pub fn write_xlsx_report(
    tree: &ScanTree,
    nodes: &[NodeId],
    tiers: &[StorageTierConfig],
    output_path: &Path,
) -> Result<usize> {
    let mut workbook = Workbook::new();
    let now_unix = chrono::Utc::now().timestamp();

    let byte_fmts = ByteFormats::new(false);
    let bold_byte_fmts = ByteFormats::new(true);
    let int_fmt = Format::new()
        .set_num_format("#,##0")
        .set_align(FormatAlign::Right);
    let bold_int_fmt = Format::new()
        .set_num_format("#,##0")
        .set_align(FormatAlign::Right)
        .set_bold();
    let pct_fmt = Format::new()
        .set_num_format("0.00%")
        .set_align(FormatAlign::Right);
    let bold_pct_fmt = Format::new()
        .set_num_format("0.00%")
        .set_align(FormatAlign::Right)
        .set_bold();
    let date_fmt = Format::new().set_num_format("yyyy-mm-dd hh:mm");
    let center_fmt = Format::new().set_align(FormatAlign::Center);
    let section_title_fmt = Format::new()
        .set_bold()
        .set_font_size(12.0)
        .set_font_color(Color::RGB(0x1E3A5F));
    let header_fmt = Format::new()
        .set_bold()
        .set_font_color(Color::White)
        .set_background_color(Color::RGB(0x1E3A5F));
    let label_bold_fmt = Format::new().set_bold();

    // Filter valid nodes once so all 3 sheets stay 100% consistent
    let valid_nodes: Vec<NodeId> = nodes
        .iter()
        .copied()
        .filter(|&nid| nid.is_some() && nid != NodeId::ROOT && nid.index() < tree.len())
        .collect();
    let has_media = !tree.media_meta.is_empty()
        && valid_nodes
            .iter()
            .any(|nid| tree.media_meta.contains_key(nid));

    // Aggregates gathered while writing the Files sheet(s)
    let mut total_files = 0u64;
    let mut total_dirs = 0u64;
    let mut grand_logical = 0u64;
    let mut grand_allocated = 0u64;
    let mut ext_map: AHashMap<String, ExtAgg> = AHashMap::new();
    // Bucket order: 0=TB, 1=GB, 2=MB, 3=KB, 4=B
    let mut unit_buckets: [(u64, u64, u64); 5] = [(0, 0, 0); 5];
    let mut tier_buckets: AHashMap<String, (u64, u64, u64)> = AHashMap::new();

    // ------------------------------------------------------------------------
    // Sheet 1 (+ overflow sheets if > 1,048,570 rows): Files / Archivos
    // ------------------------------------------------------------------------
    let chunks: Vec<&[NodeId]> = if valid_nodes.is_empty() {
        vec![&[]]
    } else {
        valid_nodes.chunks(MAX_DATA_ROWS_PER_SHEET).collect()
    };

    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        let ws = workbook.add_worksheet();
        let sheet_name = if chunk_idx == 0 {
            t("Archivos", "Files").to_string()
        } else {
            format!("{} ({})", t("Archivos", "Files"), chunk_idx + 1)
        };
        ws.set_name(&sheet_name)?;
        ws.set_freeze_panes(1, 0)?;

        let mut headers: Vec<&str> = vec![
            t("Nombre", "Name"),
            t("Tipo", "Type"),
            "Ext",
            t("Categoría", "Category"),
            t("Tamaño (Lógico)", "Logical Size"),
            t("En Disco", "On Disk"),
            t("Creado", "Created"),
            t("Modificado", "Modified"),
        ];
        if has_media {
            headers.extend_from_slice(&[
                t("Resolución", "Resolution"),
                t("Códec / Color", "Codec / Color"),
                t("Duración", "Duration"),
                "FPS",
                "Bitrate",
                t("MP / Orientación", "MP / Orientation"),
            ]);
        }
        headers.push(t("Ruta completa", "Full Path"));

        for (c, h) in headers.iter().enumerate() {
            ws.write_string_with_format(0, c as u16, *h, &header_fmt)?;
        }

        let mut chunk_logical = 0u64;
        let mut chunk_allocated = 0u64;

        for (i, &nid) in chunk.iter().enumerate() {
            let row = (i + 1) as u32;
            let idx = nid.index();
            let f = tree.flags[idx];
            let is_dir = f.contains(NodeFlags::IS_DIR);
            let kind = if is_dir {
                t("Carpeta", "Folder")
            } else {
                t("Archivo", "File")
            };
            let ext = tree.ext(nid);
            let ext_display = if is_dir {
                t("Carpeta", "Folder").to_string()
            } else if ext.is_empty() {
                t("(sin ext)", "(no ext)").to_string()
            } else {
                format!(".{ext}")
            };
            let category = if is_dir {
                t("Carpeta", "Folder")
            } else {
                FileCategory::from_extension(ext).label()
            };

            let log_b = tree.logical_sizes[idx];
            let alloc_b = if !is_dir && f.contains(NodeFlags::IS_HARDLINK_DUP) {
                0
            } else {
                tree.allocated_sizes[idx]
            };

            let mtime = tree.effective_mtime(nid);
            let ctime = tree.effective_ctime(nid);
            let tier = classify_storage_tier(tiers, mtime, now_unix);
            let path = tree.resolve_path(nid);
            let path_str = path.to_string_lossy();

            ws.write_string(row, 0, tree.name(nid))?;
            ws.write_string(row, 1, kind)?;
            ws.write_string(row, 2, &ext_display)?;
            ws.write_string(row, 3, category)?;
            ws.write_number_with_format(row, 4, log_b as f64, byte_fmts.for_bytes(log_b))?;
            ws.write_number_with_format(row, 5, alloc_b as f64, byte_fmts.for_bytes(alloc_b))?;
            write_unix_mtime(ws, row, 6, ctime, &date_fmt)?;
            write_unix_mtime(ws, row, 7, mtime, &date_fmt)?;
            if has_media {
                if let Some(m) = tree.media_meta.get(&nid) {
                    ws.write_string(row, 8, m.resolution_string())?;
                    ws.write_string(row, 9, m.codec_color_summary())?;
                    ws.write_string(row, 10, format_duration_ms(m.duration_ms))?;
                    ws.write_string(row, 11, format_fps_x100(m.fps_x100))?;
                    ws.write_string(row, 12, format_bitrate_kbps(m.bitrate_kbps))?;
                    ws.write_string(row, 13, m.mp_orientation_summary())?;
                } else {
                    for c in 8..=13 {
                        ws.write_string(row, c, "—")?;
                    }
                }
                ws.write_string(row, 14, path_str.as_ref())?;
            } else {
                ws.write_string(row, 8, path_str.as_ref())?;
            }

            chunk_logical = chunk_logical.saturating_add(log_b);
            chunk_allocated = chunk_allocated.saturating_add(alloc_b);

            if is_dir {
                total_dirs += 1;
            } else {
                total_files += 1;
                grand_logical = grand_logical.saturating_add(log_b);
                grand_allocated = grand_allocated.saturating_add(alloc_b);

                let entry = ext_map.entry(ext.to_string()).or_insert_with(|| ExtAgg {
                    ext: ext.to_string(),
                    category: FileCategory::from_extension(ext).label(),
                    files: 0,
                    logical_bytes: 0,
                    allocated_bytes: 0,
                });
                entry.files += 1;
                entry.logical_bytes = entry.logical_bytes.saturating_add(log_b);
                entry.allocated_bytes = entry.allocated_bytes.saturating_add(alloc_b);

                let b_idx = unit_bucket_index(log_b);
                unit_buckets[b_idx].0 += 1;
                unit_buckets[b_idx].1 = unit_buckets[b_idx].1.saturating_add(log_b);
                unit_buckets[b_idx].2 = unit_buckets[b_idx].2.saturating_add(alloc_b);

                let tb = tier_buckets.entry(tier.to_string()).or_insert((0, 0, 0));
                tb.0 += 1;
                tb.1 = tb.1.saturating_add(log_b);
                tb.2 = tb.2.saturating_add(alloc_b);
            }
        }

        let last_col = (headers.len() - 1) as u16;
        if !chunk.is_empty() {
            let total_row = (chunk.len() + 1) as u32;
            let mut cols = vec![
                TableColumn::new()
                    .set_header(headers[0])
                    .set_total_label(t("Total", "Total")),
                TableColumn::new()
                    .set_header(headers[1])
                    .set_total_function(TableFunction::Count),
                TableColumn::new().set_header(headers[2]),
                TableColumn::new().set_header(headers[3]),
                TableColumn::new()
                    .set_header(headers[4])
                    .set_total_function(TableFunction::Sum),
                TableColumn::new()
                    .set_header(headers[5])
                    .set_total_function(TableFunction::Sum),
                TableColumn::new().set_header(headers[6]),
                TableColumn::new().set_header(headers[7]),
            ];
            for h in &headers[8..] {
                cols.push(TableColumn::new().set_header(*h));
            }
            let table = Table::new()
                .set_columns(&cols)
                .set_total_row(true)
                .set_style(TableStyle::Medium9);
            ws.add_table(0, 0, total_row, last_col, &table)?;
            // Ensure the total row cells display the dynamic grand-total unit (TB/GB/MB/KB/B)
            ws.set_cell_format(total_row, 1, &bold_int_fmt)?;
            ws.set_cell_format(total_row, 4, bold_byte_fmts.for_bytes(chunk_logical))?;
            ws.set_cell_format(total_row, 5, bold_byte_fmts.for_bytes(chunk_allocated))?;
        }

        // Clean, readable default column widths (generous padding for Excel filter arrows)
        ws.set_column_width(0, 34.0)?; // Name
        ws.set_column_width(1, 11.0)?; // Type
        ws.set_column_width(2, 12.0)?; // Ext
        ws.set_column_width(3, 20.0)?; // Category
        ws.set_column_width(4, 20.0)?; // Logical Size
        ws.set_column_width(5, 16.0)?; // On Disk
        ws.set_column_width(6, 22.0)?; // Created
        ws.set_column_width(7, 22.0)?; // Modified
        if has_media {
            ws.set_column_width(8, 15.0)?; // Resolution
            ws.set_column_width(9, 18.0)?; // Codec / Color
            ws.set_column_width(10, 12.0)?; // Duration
            ws.set_column_width(11, 10.0)?; // FPS
            ws.set_column_width(12, 14.0)?; // Bitrate
            ws.set_column_width(13, 18.0)?; // MP / Orientation
            ws.set_column_width(14, 72.0)?; // Full Path
        } else {
            ws.set_column_width(8, 72.0)?; // Full Path
        }
    }

    // ------------------------------------------------------------------------
    // Sheet 2: Extensiones / Extensions
    // ------------------------------------------------------------------------
    let mut ext_rows: Vec<ExtAgg> = ext_map.into_values().collect();
    ext_rows.sort_unstable_by(|a, b| {
        b.logical_bytes
            .cmp(&a.logical_bytes)
            .then_with(|| b.files.cmp(&a.files))
            .then_with(|| a.ext.cmp(&b.ext))
    });

    {
        let ws = workbook.add_worksheet();
        ws.set_name(t("Extensiones", "Extensions"))?;
        ws.set_freeze_panes(1, 0)?;

        let headers = [
            "Ext",
            t("Categoría", "Category"),
            t("Ficheros", "Files"),
            t("Tamaño (Lógico)", "Logical Size"),
            t("En Disco", "On Disk"),
            "%",
        ];
        for (c, h) in headers.iter().enumerate() {
            ws.write_string_with_format(0, c as u16, *h, &header_fmt)?;
        }

        let denom = grand_logical.max(1) as f64;
        for (i, agg) in ext_rows.iter().enumerate() {
            let row = (i + 1) as u32;
            let ext_lbl = if agg.ext.is_empty() {
                t("(sin ext)", "(no ext)").to_string()
            } else {
                format!(".{}", agg.ext)
            };
            ws.write_string(row, 0, &ext_lbl)?;
            ws.write_string(row, 1, agg.category)?;
            ws.write_number_with_format(row, 2, agg.files as f64, &int_fmt)?;
            ws.write_number_with_format(
                row,
                3,
                agg.logical_bytes as f64,
                byte_fmts.for_bytes(agg.logical_bytes),
            )?;
            ws.write_number_with_format(
                row,
                4,
                agg.allocated_bytes as f64,
                byte_fmts.for_bytes(agg.allocated_bytes),
            )?;
            ws.write_number_with_format(row, 5, agg.logical_bytes as f64 / denom, &pct_fmt)?;
        }

        if !ext_rows.is_empty() {
            let total_row = (ext_rows.len() + 1) as u32;
            let cols = vec![
                TableColumn::new()
                    .set_header(headers[0])
                    .set_total_label(t("Total", "Total")),
                TableColumn::new().set_header(headers[1]),
                TableColumn::new()
                    .set_header(headers[2])
                    .set_total_function(TableFunction::Sum),
                TableColumn::new()
                    .set_header(headers[3])
                    .set_total_function(TableFunction::Sum),
                TableColumn::new()
                    .set_header(headers[4])
                    .set_total_function(TableFunction::Sum),
                TableColumn::new()
                    .set_header(headers[5])
                    .set_total_function(TableFunction::Sum),
            ];
            let table = Table::new()
                .set_columns(&cols)
                .set_total_row(true)
                .set_style(TableStyle::Medium9);
            ws.add_table(0, 0, total_row, 5, &table)?;
            ws.set_cell_format(total_row, 2, &bold_int_fmt)?;
            ws.set_cell_format(total_row, 3, bold_byte_fmts.for_bytes(grand_logical))?;
            ws.set_cell_format(total_row, 4, bold_byte_fmts.for_bytes(grand_allocated))?;
            ws.set_cell_format(total_row, 5, &bold_pct_fmt)?;
        }

        ws.set_column_width(0, 14.0)?;
        ws.set_column_width(1, 20.0)?;
        ws.set_column_width(2, 14.0)?;
        ws.set_column_width(3, 20.0)?;
        ws.set_column_width(4, 17.0)?;
        ws.set_column_width(5, 11.0)?;
    }

    // ------------------------------------------------------------------------
    // Sheet 3: Resumen / Summary
    // ------------------------------------------------------------------------
    {
        let ws = workbook.add_worksheet();
        ws.set_name(t("Resumen", "Summary"))?;

        ws.write_string_with_format(
            0,
            0,
            t("MediaStat — Resumen de Exportación", "MediaStat — Export Summary"),
            &section_title_fmt,
        )?;

        ws.write_string_with_format(2, 0, t("Ficheros exportados", "Exported files"), &label_bold_fmt)?;
        ws.write_number_with_format(2, 1, total_files as f64, &int_fmt)?;

        ws.write_string_with_format(3, 0, t("Carpetas exportadas", "Exported folders"), &label_bold_fmt)?;
        ws.write_number_with_format(3, 1, total_dirs as f64, &int_fmt)?;

        ws.write_string_with_format(4, 0, t("Tamaño lógico total", "Total logical size"), &label_bold_fmt)?;
        ws.write_number_with_format(
            4,
            1,
            grand_logical as f64,
            bold_byte_fmts.for_bytes(grand_logical),
        )?;

        ws.write_string_with_format(5, 0, t("Tamaño en disco total", "Total on-disk size"), &label_bold_fmt)?;
        ws.write_number_with_format(
            5,
            1,
            grand_allocated as f64,
            bold_byte_fmts.for_bytes(grand_allocated),
        )?;

        // Breakdown by storage capacity unit (TB, GB, MB, KB, B)
        let u_start = 7u32;
        ws.write_string_with_format(
            u_start,
            0,
            t(
                "Distribución por escala de capacidad (TB / GB / MB / KB / B)",
                "Breakdown by storage capacity unit (TB / GB / MB / KB / B)",
            ),
            &section_title_fmt,
        )?;
        let u_hdr = u_start + 1;
        for (c, h) in [
            t("Unidad", "Unit"),
            t("Ficheros", "Files"),
            t("Tamaño (Lógico)", "Logical Size"),
            t("En Disco", "On Disk"),
            "%",
        ]
        .iter()
        .enumerate()
        {
            ws.write_string_with_format(u_hdr, c as u16, *h, &header_fmt)?;
        }

        let denom = grand_logical.max(1) as f64;
        const UNIT_LABELS: [&str; 5] = ["TB", "GB", "MB", "KB", "B"];
        for (idx, &ulbl) in UNIT_LABELS.iter().enumerate() {
            let r = u_hdr + 1 + idx as u32;
            let (cnt, log_b, alloc_b) = unit_buckets[idx];
            ws.write_string_with_format(r, 0, ulbl, &center_fmt)?;
            ws.write_number_with_format(r, 1, cnt as f64, &int_fmt)?;
            ws.write_number_with_format(r, 2, log_b as f64, byte_fmts.for_bytes(log_b))?;
            ws.write_number_with_format(r, 3, alloc_b as f64, byte_fmts.for_bytes(alloc_b))?;
            ws.write_number_with_format(r, 4, log_b as f64 / denom, &pct_fmt)?;
        }

        // Breakdown by Storage Tier (Hot -> Archive)
        let t_start = u_hdr + 8;
        ws.write_string_with_format(
            t_start,
            0,
            t(
                "Distribución por nivel de almacenamiento (Antigüedad)",
                "Breakdown by Storage Tier (Age)",
            ),
            &section_title_fmt,
        )?;
        let t_hdr = t_start + 1;
        for (c, h) in [
            t("Nivel", "Storage Tier"),
            t("Ficheros", "Files"),
            t("Tamaño (Lógico)", "Logical Size"),
            t("En Disco", "On Disk"),
            "%",
        ]
        .iter()
        .enumerate()
        {
            ws.write_string_with_format(t_hdr, c as u16, *h, &header_fmt)?;
        }

        let mut tier_order: Vec<&str> = tiers.iter().map(|tr| tr.name.as_str()).collect();
        if tier_buckets.contains_key("—") {
            tier_order.push("—");
        }
        for (idx, tname) in tier_order.iter().enumerate() {
            let r = t_hdr + 1 + idx as u32;
            let (cnt, log_b, alloc_b) = tier_buckets.get(*tname).copied().unwrap_or((0, 0, 0));
            ws.write_string(r, 0, *tname)?;
            ws.write_number_with_format(r, 1, cnt as f64, &int_fmt)?;
            ws.write_number_with_format(r, 2, log_b as f64, byte_fmts.for_bytes(log_b))?;
            ws.write_number_with_format(r, 3, alloc_b as f64, byte_fmts.for_bytes(alloc_b))?;
            ws.write_number_with_format(r, 4, log_b as f64 / denom, &pct_fmt)?;
        }

        ws.set_column_width(0, 26.0)?;
        ws.set_column_width(1, 16.0)?;
        ws.set_column_width(2, 18.0)?;
        ws.set_column_width(3, 18.0)?;
        ws.set_column_width(4, 12.0)?;
    }

    workbook.save(output_path)?;
    Ok(valid_nodes.len())
}

#[inline]
fn unit_bucket_index(bytes: u64) -> usize {
    if bytes >= 1_000_000_000_000 {
        0 // TB
    } else if bytes >= 1_000_000_000 {
        1 // GB
    } else if bytes >= 1_000_000 {
        2 // MB
    } else if bytes >= 1_000 {
        3 // KB
    } else {
        4 // B
    }
}

fn write_unix_mtime(
    ws: &mut Worksheet,
    row: u32,
    col: u16,
    mtime: i64,
    date_fmt: &Format,
) -> Result<()> {
    if mtime <= 0 {
        ws.write_string(row, col, "—")?;
        return Ok(());
    }
    if let Some(utc) = DateTime::from_timestamp(mtime, 0) {
        let local_naive = utc.with_timezone(&Local).naive_local();
        ws.write_datetime_with_format(row, col, local_naive, date_fmt)?;
    } else {
        ws.write_string(row, col, "—")?;
    }
    Ok(())
}

/// Write a 2-sheet native Excel `.xlsx` workbook for SysAdmin Audit issues:
/// 1. `Incidencias` / `Audit Issues` — structured Excel Table with AutoFilter & Count Total Row.
/// 2. `Resumen` / `Summary` — breakdown by issue kind + NTFS compression savings stats.
pub fn write_audit_xlsx_report(
    tree: &ScanTree,
    issues: &[ScanIssue],
    output_path: &Path,
) -> Result<usize> {
    let mut workbook = Workbook::new();

    let byte_fmts = ByteFormats::new(false);
    let int_fmt = Format::new()
        .set_num_format("#,##0")
        .set_align(FormatAlign::Right);
    let bold_int_fmt = Format::new()
        .set_num_format("#,##0")
        .set_align(FormatAlign::Right)
        .set_bold();
    let header_fmt = Format::new()
        .set_bold()
        .set_font_color(Color::White)
        .set_background_color(Color::RGB(0x1E3A5F));
    let section_title_fmt = Format::new()
        .set_bold()
        .set_font_size(12.0)
        .set_font_color(Color::RGB(0x1E3A5F));
    let label_bold_fmt = Format::new().set_bold();

    let mut denied_cnt = 0u64;
    let mut long_cnt = 0u64;
    let mut cloud_cnt = 0u64;

    // Sheet 1: Audit Issues
    let chunks: Vec<&[ScanIssue]> = if issues.is_empty() {
        vec![&[]]
    } else {
        issues.chunks(MAX_DATA_ROWS_PER_SHEET).collect()
    };

    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        let ws = workbook.add_worksheet();
        let name = if chunk_idx == 0 {
            t("Incidencias", "Audit Issues").to_string()
        } else {
            format!("{} ({})", t("Incidencias", "Audit Issues"), chunk_idx + 1)
        };
        ws.set_name(&name)?;
        ws.set_freeze_panes(1, 0)?;

        let headers = [
            t("Tipo de Incidencia", "Issue Type"),
            t("Detalle", "Detail"),
            t("Longitud Ruta", "Path Length"),
            t("Ruta Afectada", "Affected Path"),
        ];
        for (c, h) in headers.iter().enumerate() {
            ws.write_string_with_format(0, c as u16, *h, &header_fmt)?;
        }

        for (i, iss) in chunk.iter().enumerate() {
            let row = (i + 1) as u32;
            match iss.kind {
                IssueKind::AccessDenied => denied_cnt += 1,
                IssueKind::LongPath => long_cnt += 1,
                IssueKind::CloudSkipped => cloud_cnt += 1,
            }
            let path_str = iss.path.to_string_lossy();
            let char_len = path_str.chars().count() as f64;
            ws.write_string(row, 0, iss.kind.label())?;
            ws.write_string(row, 1, &iss.detail)?;
            ws.write_number_with_format(row, 2, char_len, &int_fmt)?;
            ws.write_string(row, 3, path_str.as_ref())?;
        }

        if !chunk.is_empty() {
            let total_row = (chunk.len() + 1) as u32;
            let cols = vec![
                TableColumn::new()
                    .set_header(headers[0])
                    .set_total_label(t("Total", "Total")),
                TableColumn::new()
                    .set_header(headers[1])
                    .set_total_function(TableFunction::Count),
                TableColumn::new().set_header(headers[2]),
                TableColumn::new().set_header(headers[3]),
            ];
            let table = Table::new()
                .set_columns(&cols)
                .set_total_row(true)
                .set_style(TableStyle::Medium9);
            ws.add_table(0, 0, total_row, 3, &table)?;
            ws.set_cell_format(total_row, 1, &bold_int_fmt)?;
        }

        ws.set_column_width(0, 26.0)?;
        ws.set_column_width(1, 44.0)?;
        ws.set_column_width(2, 16.0)?;
        ws.set_column_width(3, 82.0)?;
    }

    // Sheet 2: Summary (issues breakdown + active NTFS compression stats)
    let mut ntfs_comp_files = 0u64;
    let mut ntfs_comp_logical = 0u64;
    let mut ntfs_comp_alloc = 0u64;
    for i in 1..tree.len() {
        if !tree.flags[i].contains(NodeFlags::IS_DIR)
            && !tree.flags[i].contains(NodeFlags::IS_DELETED)
            && tree.win_attrs[i].contains(WinAttrs::COMPRESSED)
        {
            ntfs_comp_files += 1;
            ntfs_comp_logical = ntfs_comp_logical.saturating_add(tree.logical_sizes[i]);
            ntfs_comp_alloc = ntfs_comp_alloc.saturating_add(tree.allocated_sizes[i]);
        }
    }
    let ntfs_saved = ntfs_comp_logical.saturating_sub(ntfs_comp_alloc);

    {
        let ws = workbook.add_worksheet();
        ws.set_name(t("Resumen", "Summary"))?;
        ws.write_string_with_format(
            0,
            0,
            t("Resumen de Auditoría SysAdmin", "SysAdmin Audit Summary"),
            &section_title_fmt,
        )?;
        let rows: [(&str, u64); 4] = [
            (t("Total incidencias exportadas", "Total exported issues"), issues.len() as u64),
            (t("Acceso Denegado", "Access Denied"), denied_cnt),
            (t("Rutas > 260 caracteres", "Paths > 260 chars"), long_cnt),
            ("Cloud / OneDrive Offline", cloud_cnt),
        ];
        for (idx, (lbl, val)) in rows.iter().enumerate() {
            let r = (idx + 2) as u32;
            ws.write_string_with_format(r, 0, *lbl, &label_bold_fmt)?;
            ws.write_number_with_format(r, 1, *val as f64, &int_fmt)?;
        }

        ws.write_string_with_format(
            8,
            0,
            t("Compresión NTFS Activa", "Active NTFS Compression"),
            &section_title_fmt,
        )?;
        ws.write_string_with_format(10, 0, t("Archivos comprimidos", "Compressed files"), &label_bold_fmt)?;
        ws.write_number_with_format(10, 1, ntfs_comp_files as f64, &int_fmt)?;
        ws.write_string_with_format(11, 0, t("Tamaño lógico", "Logical size"), &label_bold_fmt)?;
        ws.write_number_with_format(11, 1, ntfs_comp_logical as f64, byte_fmts.for_bytes(ntfs_comp_logical))?;
        ws.write_string_with_format(12, 0, t("En disco", "On disk"), &label_bold_fmt)?;
        ws.write_number_with_format(12, 1, ntfs_comp_alloc as f64, byte_fmts.for_bytes(ntfs_comp_alloc))?;
        ws.write_string_with_format(13, 0, t("Espacio ahorrado", "Space saved"), &label_bold_fmt)?;
        ws.write_number_with_format(13, 1, ntfs_saved as f64, byte_fmts.for_bytes(ntfs_saved))?;

        ws.set_column_width(0, 32.0)?;
        ws.set_column_width(1, 20.0)?;
    }

    workbook.save(output_path)?;
    Ok(issues.len())
}
