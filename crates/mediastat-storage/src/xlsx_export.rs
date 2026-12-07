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
    classify_storage_tier, format_aspect_ratio, format_resolution, t, FileCategory, MediaKind,
    NodeFlags, NodeId, ScanTree, StorageTierConfig,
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
    let dur_fmt = Format::new()
        .set_num_format("[h]:mm:ss")
        .set_align(FormatAlign::Right);
    let fps_fmt = Format::new()
        .set_num_format("0.00")
        .set_align(FormatAlign::Right);
    let mp_fmt = Format::new()
        .set_num_format("0.00 \"MP\"")
        .set_align(FormatAlign::Right);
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

    // Aggregates gathered while writing the Files sheet(s)
    let mut total_files = 0u64;
    let mut total_dirs = 0u64;
    let mut grand_logical = 0u64;
    let mut grand_allocated = 0u64;
    let mut ext_map: AHashMap<String, ExtAgg> = AHashMap::new();
    // Bucket order: 0=TB, 1=GB, 2=MB, 3=KB, 4=B
    let mut unit_buckets: [(u64, u64, u64); 5] = [(0, 0, 0); 5];
    let mut tier_buckets: AHashMap<String, (u64, u64, u64)> = AHashMap::new();

    // Detect whether any exported node carries probed video/image metadata
    let has_any_video = valid_nodes
        .iter()
        .any(|nid| tree.media_meta.get(nid).is_some_and(|m| m.kind == MediaKind::Video));
    let has_any_image = valid_nodes
        .iter()
        .any(|nid| tree.media_meta.get(nid).is_some_and(|m| m.kind == MediaKind::Image));
    let has_any_media = has_any_video || has_any_image;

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
        if has_any_media {
            headers.push(t("Resolución", "Resolution"));
        }
        if has_any_video {
            headers.push(t("Duración", "Duration"));
            headers.push("FPS");
            headers.push(t("Bitrate (kbps)", "Bitrate (kbps)"));
        }
        if has_any_image {
            headers.push("MP");
            headers.push(t("Aspecto", "Aspect"));
            headers.push(t("Cámara / EXIF", "Camera / EXIF"));
        }
        if has_any_media {
            headers.push(t("Códec / Color", "Codec / Color"));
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

            let mut col = 8u16;
            let meta = tree.media_meta.get(&nid);
            if has_any_media {
                if let Some(m) = meta.filter(|m| m.width > 0 && m.height > 0) {
                    ws.write_string(
                        row,
                        col,
                        format_resolution(m.width, m.height, m.kind == MediaKind::Video),
                    )?;
                }
                col += 1;
            }
            if has_any_video {
                if let Some(m) = meta {
                    if let Some(dur) = m.duration_secs.filter(|&d| d > 0.0) {
                        ws.write_number_with_format(row, col, dur / 86_400.0, &dur_fmt)?;
                    }
                    if let Some(fps) = m.fps.filter(|&f| f > 0.0) {
                        ws.write_number_with_format(row, col + 1, fps as f64, &fps_fmt)?;
                    }
                    if let Some(kbps) = m.bitrate_kbps.filter(|&k| k > 0) {
                        ws.write_number_with_format(row, col + 2, kbps as f64, &int_fmt)?;
                    }
                }
                col += 3;
            }
            if has_any_image {
                if let Some(m) = meta.filter(|m| m.kind == MediaKind::Image && m.width > 0 && m.height > 0)
                {
                    ws.write_number_with_format(row, col, m.megapixels(), &mp_fmt)?;
                    ws.write_string(row, col + 1, format_aspect_ratio(m.width, m.height))?;
                    if let Some(cam) = &m.camera_model {
                        ws.write_string(row, col + 2, cam)?;
                    }
                }
                col += 3;
            }
            if has_any_media {
                if let Some(m) = meta.filter(|m| !m.codec_or_color.is_empty()) {
                    ws.write_string(row, col, &m.codec_or_color)?;
                }
                col += 1;
            }
            ws.write_string(row, col, path_str.as_ref())?;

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

        if !chunk.is_empty() {
            let total_row = (chunk.len() + 1) as u32;
            let last_col = (headers.len() - 1) as u16;
            let mut cols: Vec<TableColumn> = Vec::with_capacity(headers.len());
            for (ci, &h) in headers.iter().enumerate() {
                let col = match ci {
                    0 => TableColumn::new()
                        .set_header(h)
                        .set_total_label(t("Total", "Total")),
                    1 => TableColumn::new()
                        .set_header(h)
                        .set_total_function(TableFunction::Count),
                    4 | 5 => TableColumn::new()
                        .set_header(h)
                        .set_total_function(TableFunction::Sum),
                    _ => TableColumn::new().set_header(h),
                };
                cols.push(col);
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
        let mut wcol = 8u16;
        if has_any_media {
            ws.set_column_width(wcol, 20.0)?; // Resolution
            wcol += 1;
        }
        if has_any_video {
            ws.set_column_width(wcol, 13.0)?; // Duration
            ws.set_column_width(wcol + 1, 10.0)?; // FPS
            ws.set_column_width(wcol + 2, 16.0)?; // Bitrate (kbps)
            wcol += 3;
        }
        if has_any_image {
            ws.set_column_width(wcol, 11.0)?; // MP
            ws.set_column_width(wcol + 1, 12.0)?; // Aspect
            ws.set_column_width(wcol + 2, 22.0)?; // Camera / EXIF
            wcol += 3;
        }
        if has_any_media {
            ws.set_column_width(wcol, 16.0)?; // Codec / Color
            wcol += 1;
        }
        ws.set_column_width(wcol, 72.0)?; // Full Path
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
