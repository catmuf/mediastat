use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::Result;
use mediastat_core::{
    format_bitrate_kbps, format_duration_ms, format_fps_x100, format_timestamp, t, FileCategory,
    NodeFlags, NodeId, ScanIssue, ScanTree, StorageTierConfig,
};
use serde::Serialize;

use crate::html_report::write_executive_html_report;
use crate::xlsx_export::{write_audit_xlsx_report, write_xlsx_report};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Xlsx,
    Csv,
    Json,
    Jsonl,
    ExecutiveHtml,
    PermissionsCsv,
    DuplicatesCsv,
    PowerShellQuarantine,
}

impl ExportFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Xlsx => t(
                "Excel nativo (.xlsx — tabla filtrable TB/GB/MB/KB/B)",
                "Native Excel (.xlsx — filterable TB/GB/MB/KB/B table)",
            ),
            Self::Csv => t("CSV estándar (.csv)", "Standard CSV (.csv)"),
            Self::Json => t("JSON estructurado (.json)", "Structured JSON (.json)"),
            Self::Jsonl => t("JSON Lines streaming (.jsonl)", "Streaming JSON Lines (.jsonl)"),
            Self::ExecutiveHtml => t(
                "Reporte Ejecutivo HTML autocontenido (.html)",
                "Self-Contained Executive HTML Report (.html)",
            ),
            Self::PermissionsCsv => {
                t("Auditoría de Permisos DACL (.csv)", "DACL Permissions Audit (.csv)")
            }
            Self::DuplicatesCsv => t("Grupos de Duplicados (.csv)", "Duplicate Groups (.csv)"),
            Self::PowerShellQuarantine => t(
                "Script PowerShell de Cuarentena (.ps1)",
                "PowerShell Quarantine Script (.ps1)",
            ),
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Xlsx => "xlsx",
            Self::Csv | Self::PermissionsCsv | Self::DuplicatesCsv => "csv",
            Self::Json => "json",
            Self::Jsonl => "jsonl",
            Self::ExecutiveHtml => "html",
            Self::PowerShellQuarantine => "ps1",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditExportFormat {
    Xlsx,
    Csv,
    Json,
    Jsonl,
}

impl AuditExportFormat {
    pub const ALL: [Self; 4] = [Self::Xlsx, Self::Csv, Self::Json, Self::Jsonl];

    pub fn label(self) -> &'static str {
        match self {
            Self::Xlsx => t(
                "Excel nativo (.xlsx — tabla filtrable + resumen)",
                "Native Excel (.xlsx — filterable table + summary)",
            ),
            Self::Csv => t("CSV estándar (.csv)", "Standard CSV (.csv)"),
            Self::Json => t("JSON estructurado (.json)", "Structured JSON (.json)"),
            Self::Jsonl => t("JSON Lines streaming (.jsonl)", "Streaming JSON Lines (.jsonl)"),
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Xlsx => "xlsx",
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Jsonl => "jsonl",
        }
    }
}

/// Export filtered or selected SysAdmin Audit issues to Excel `.xlsx`, CSV, JSON, or JSONL.
pub fn export_audit_issues(
    tree: &ScanTree,
    issues: &[ScanIssue],
    format: AuditExportFormat,
    output_path: &Path,
) -> Result<usize> {
    if format == AuditExportFormat::Xlsx {
        return write_audit_xlsx_report(tree, issues, output_path);
    }

    #[derive(Serialize)]
    struct AuditRow<'a> {
        issue_type: &'a str,
        detail: &'a str,
        path_length: usize,
        path: String,
    }

    fn make_row(iss: &ScanIssue) -> AuditRow<'_> {
        let path_str = iss.path.to_string_lossy().into_owned();
        let path_length = path_str.chars().count();
        AuditRow {
            issue_type: iss.kind.label(),
            detail: &iss.detail,
            path_length,
            path: path_str,
        }
    }

    let file = File::create(output_path)?;
    let mut writer = BufWriter::new(file);

    match format {
        AuditExportFormat::Xlsx => unreachable!(),
        AuditExportFormat::Csv => {
            writer.write_all(&[0xEF, 0xBB, 0xBF])?;
            let mut csv_w = csv::Writer::from_writer(writer);
            for iss in issues {
                csv_w.serialize(make_row(iss))?;
            }
            csv_w.flush()?;
            Ok(issues.len())
        }
        AuditExportFormat::Json => {
            #[derive(Serialize)]
            struct AuditJsonPayload<'a> {
                exported_count: usize,
                targets: &'a [std::path::PathBuf],
                issues: Vec<AuditRow<'a>>,
            }
            let rows: Vec<AuditRow<'_>> = issues.iter().map(make_row).collect();
            let payload = AuditJsonPayload {
                exported_count: rows.len(),
                targets: &tree.root_targets,
                issues: rows,
            };
            serde_json::to_writer_pretty(&mut writer, &payload)?;
            writer.flush()?;
            Ok(issues.len())
        }
        AuditExportFormat::Jsonl => {
            for iss in issues {
                let row = make_row(iss);
                serde_json::to_writer(&mut writer, &row)?;
                writer.write_all(b"\n")?;
            }
            writer.flush()?;
            Ok(issues.len())
        }
    }
}

#[derive(Debug, Serialize)]
struct ExportRow {
    full_path: String,
    filename: String,
    is_dir: bool,
    extension: String,
    category: String,
    attributes: String,
    owner: String,
    logical_size_bytes: u64,
    allocated_size_bytes: u64,
    ctime: String,
    mtime: String,
}

#[derive(Debug, Serialize)]
struct ExportRowWithMedia {
    #[serde(flatten)]
    base: ExportRow,
    media_resolution: String,
    media_codec_color: String,
    media_duration: String,
    media_fps: String,
    media_bitrate: String,
    media_mp_orientation: String,
}

fn build_row(tree: &ScanTree, nid: NodeId) -> ExportRow {
    let idx = nid.index();
    let is_dir = tree.flags[idx].contains(NodeFlags::IS_DIR);
    let ext = tree.ext(nid);
    let category = if is_dir {
        t("Carpeta", "Folder").to_string()
    } else {
        FileCategory::from_extension(ext).label().to_string()
    };

    ExportRow {
        full_path: tree.resolve_path(nid).to_string_lossy().into_owned(),
        filename: tree.name(nid).to_string(),
        is_dir,
        extension: ext.to_string(),
        category,
        attributes: tree.win_attrs[idx].to_compact_string(),
        owner: tree.owner(nid).to_string(),
        logical_size_bytes: tree.logical_sizes[idx],
        allocated_size_bytes: tree.allocated_sizes[idx],
        ctime: format_timestamp(tree.effective_ctime(nid)),
        mtime: format_timestamp(tree.effective_mtime(nid)),
    }
}

fn build_row_with_media(tree: &ScanTree, nid: NodeId) -> ExportRowWithMedia {
    let base = build_row(tree, nid);
    if let Some(m) = tree.media_meta.get(&nid) {
        ExportRowWithMedia {
            base,
            media_resolution: m.resolution_string(),
            media_codec_color: m.codec_color_summary(),
            media_duration: format_duration_ms(m.duration_ms),
            media_fps: format_fps_x100(m.fps_x100),
            media_bitrate: format_bitrate_kbps(m.bitrate_kbps),
            media_mp_orientation: m.mp_orientation_summary(),
        }
    } else {
        ExportRowWithMedia {
            base,
            media_resolution: String::new(),
            media_codec_color: String::new(),
            media_duration: String::new(),
            media_fps: String::new(),
            media_bitrate: String::new(),
            media_mp_orientation: String::new(),
        }
    }
}

pub fn export_nodes(
    tree: &ScanTree,
    nodes: &[NodeId],
    format: ExportFormat,
    output_path: &Path,
) -> Result<usize> {
    export_nodes_with_cost(
        tree,
        nodes,
        format,
        &StorageTierConfig::default_tiers(),
        18.0,
        "€",
        output_path,
    )
}

pub fn export_nodes_with_cost(
    tree: &ScanTree,
    nodes: &[NodeId],
    format: ExportFormat,
    tiers: &[StorageTierConfig],
    cost_per_tib: f64,
    currency: &str,
    output_path: &Path,
) -> Result<usize> {
    if format == ExportFormat::ExecutiveHtml {
        return write_executive_html_report(tree, nodes, tiers, cost_per_tib, currency, output_path);
    }
    if format == ExportFormat::Xlsx {
        return write_xlsx_report(tree, nodes, tiers, output_path);
    }

    let file = File::create(output_path)?;
    let mut writer = BufWriter::new(file);

    let has_media =
        !tree.media_meta.is_empty() && nodes.iter().any(|nid| tree.media_meta.contains_key(nid));

    match format {
        ExportFormat::ExecutiveHtml | ExportFormat::Xlsx => unreachable!(),
        ExportFormat::Csv => {
            writer.write_all(&[0xEF, 0xBB, 0xBF])?;
            let mut csv_w = csv::Writer::from_writer(writer);
            if has_media {
                csv_w.write_record([
                    "full_path",
                    "filename",
                    "is_dir",
                    "extension",
                    "category",
                    "attributes",
                    "owner",
                    "logical_size_bytes",
                    "allocated_size_bytes",
                    "ctime",
                    "mtime",
                    "media_resolution",
                    "media_codec_color",
                    "media_duration",
                    "media_fps",
                    "media_bitrate",
                    "media_mp_orientation",
                ])?;
                for &nid in nodes {
                    let m = build_row_with_media(tree, nid);
                    csv_w.write_record([
                        m.base.full_path,
                        m.base.filename,
                        m.base.is_dir.to_string(),
                        m.base.extension,
                        m.base.category,
                        m.base.attributes,
                        m.base.owner,
                        m.base.logical_size_bytes.to_string(),
                        m.base.allocated_size_bytes.to_string(),
                        m.base.ctime,
                        m.base.mtime,
                        m.media_resolution,
                        m.media_codec_color,
                        m.media_duration,
                        m.media_fps,
                        m.media_bitrate,
                        m.media_mp_orientation,
                    ])?;
                }
            } else {
                for &nid in nodes {
                    csv_w.serialize(build_row(tree, nid))?;
                }
            }
            csv_w.flush()?;
            Ok(nodes.len())
        }
        ExportFormat::PermissionsCsv => {
            #[derive(Serialize)]
            struct PermRow<'a> {
                path: String,
                is_dir: bool,
                owner: &'a str,
                identity: &'a str,
                access_type: &'a str,
                rights: &'a str,
                inherited: bool,
            }
            writer.write_all(&[0xEF, 0xBB, 0xBF])?;
            let mut csv_w = csv::Writer::from_writer(writer);
            for p in &tree.permissions {
                csv_w.serialize(PermRow {
                    path: p.path.to_string_lossy().into_owned(),
                    is_dir: p.is_dir,
                    owner: &p.owner,
                    identity: &p.identity,
                    access_type: &p.access_type,
                    rights: &p.rights,
                    inherited: p.inherited,
                })?;
            }
            csv_w.flush()?;
            Ok(tree.permissions.len())
        }
        ExportFormat::DuplicatesCsv => {
            #[derive(Serialize)]
            struct DupRow<'a> {
                group_index: usize,
                blake3: &'a str,
                is_probable_sparse: bool,
                file_size_bytes: u64,
                reclaimable_bytes: u64,
                full_path: String,
            }
            writer.write_all(&[0xEF, 0xBB, 0xBF])?;
            let mut csv_w = csv::Writer::from_writer(writer);
            let mut total = 0usize;
            for (gi, g) in tree.duplicates.iter().enumerate() {
                let rec = g.reclaimable_bytes();
                for &nid in &g.nodes {
                    csv_w.serialize(DupRow {
                        group_index: gi + 1,
                        blake3: &g.blake3_hex,
                        is_probable_sparse: g.is_probable_sparse,
                        file_size_bytes: g.file_size,
                        reclaimable_bytes: rec,
                        full_path: tree.resolve_path(nid).to_string_lossy().into_owned(),
                    })?;
                    total += 1;
                }
            }
            csv_w.flush()?;
            Ok(total)
        }
        ExportFormat::Json => {
            if has_media {
                #[derive(Serialize)]
                struct JsonMediaPayload<'a> {
                    summary: mediastat_core::ScanSummary,
                    exported_count: usize,
                    targets: &'a [std::path::PathBuf],
                    files: Vec<ExportRowWithMedia>,
                }
                let rows: Vec<ExportRowWithMedia> = nodes
                    .iter()
                    .map(|&nid| build_row_with_media(tree, nid))
                    .collect();
                let payload = JsonMediaPayload {
                    summary: tree.summary(),
                    exported_count: rows.len(),
                    targets: &tree.root_targets,
                    files: rows,
                };
                serde_json::to_writer_pretty(&mut writer, &payload)?;
            } else {
                #[derive(Serialize)]
                struct JsonPayload<'a> {
                    summary: mediastat_core::ScanSummary,
                    exported_count: usize,
                    targets: &'a [std::path::PathBuf],
                    files: Vec<ExportRow>,
                }
                let rows: Vec<ExportRow> = nodes.iter().map(|&nid| build_row(tree, nid)).collect();
                let payload = JsonPayload {
                    summary: tree.summary(),
                    exported_count: rows.len(),
                    targets: &tree.root_targets,
                    files: rows,
                };
                serde_json::to_writer_pretty(&mut writer, &payload)?;
            }
            writer.flush()?;
            Ok(nodes.len())
        }
        ExportFormat::Jsonl => {
            if has_media {
                for &nid in nodes {
                    let row = build_row_with_media(tree, nid);
                    serde_json::to_writer(&mut writer, &row)?;
                    writer.write_all(b"\n")?;
                }
            } else {
                for &nid in nodes {
                    let row = build_row(tree, nid);
                    serde_json::to_writer(&mut writer, &row)?;
                    writer.write_all(b"\n")?;
                }
            }
            writer.flush()?;
            Ok(nodes.len())
        }
        ExportFormat::PowerShellQuarantine => {
            writer.write_all(&[0xEF, 0xBB, 0xBF])?;
            writeln!(
                writer,
                "# ============================================================================"
            )?;
            writeln!(
                writer,
                "# MediaStat — Script PowerShell de Cuarentena / Revisión (Solo revisión manual)"
            )?;
            writeln!(
                writer,
                "# Ejecuta con -WhatIf primero: .\\script.ps1 -QuarantineRoot 'D:\\Cuarentena' -WhatIf"
            )?;
            writeln!(
                writer,
                "# ============================================================================"
            )?;
            writeln!(writer, "[CmdletBinding(SupportsShouldProcess = $true)]")?;
            writeln!(writer, "param(")?;
            writeln!(
                writer,
                "    [Parameter(Mandatory = $true)][string]$QuarantineRoot,"
            )?;
            writeln!(writer, "    [switch]$MoveInsteadOfCopy")?;
            writeln!(writer, ")\n")?;
            writeln!(writer, "$Files = @(")?;
            for &nid in nodes {
                let p = tree
                    .resolve_path(nid)
                    .to_string_lossy()
                    .replace('\'', "''");
                writeln!(writer, "    '{p}'")?;
            }
            writeln!(writer, ")\n")?;
            writeln!(writer, "foreach ($src in $Files) {{")?;
            writeln!(
                writer,
                "    if (-not (Test-Path -LiteralPath $src)) {{ Write-Warning \"No existe: $src\"; continue }}"
            )?;
            writeln!(
                writer,
                "    $rel = $src -replace '^([A-Za-z]):\\\\', '$1\\' -replace '^\\\\\\\\', 'UNC\\'"
            )?;
            writeln!(writer, "    $dst = Join-Path $QuarantineRoot $rel")?;
            writeln!(writer, "    $dstDir = Split-Path -Parent $dst")?;
            writeln!(
                writer,
                "    if ($PSCmdlet.ShouldProcess($src, \"Copiar/Mover a $dst\")) {{"
            )?;
            writeln!(
                writer,
                "        New-Item -ItemType Directory -Force -Path $dstDir | Out-Null"
            )?;
            writeln!(
                writer,
                "        if ($MoveInsteadOfCopy) {{ Move-Item -LiteralPath $src -Destination $dst }}"
            )?;
            writeln!(
                writer,
                "        else {{ Copy-Item -LiteralPath $src -Destination $dst }}"
            )?;
            writeln!(writer, "    }}")?;
            writeln!(writer, "}}")?;
            writer.flush()?;
            Ok(nodes.len())
        }
    }
}
