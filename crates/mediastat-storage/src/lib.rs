pub mod diff;
pub mod export;
pub mod html_report;
pub mod snapshot;
pub mod xlsx_export;

pub use diff::{compute_diff, FolderDelta, SnapshotDiff};
pub use export::{
    export_audit_issues, export_nodes, export_nodes_with_cost, AuditExportFormat, ExportFormat,
};
pub use html_report::write_executive_html_report;
pub use snapshot::{load_csv_snapshot, load_snapshot, save_snapshot};
pub use xlsx_export::{write_audit_xlsx_report, write_xlsx_report};

#[cfg(test)]
mod tests {
    use super::*;
    use mediastat_core::{NodeFlags, ScanTree, SizeMetric, WinAttrs};
    use rusqlite::Connection;
    use std::path::Path;
    use tempfile::tempdir;

    #[test]
    fn test_snapshot_v3_legacy_v2_compat_csv_html_and_diff() {
        let dir = tempdir().unwrap();

        let mut tree1 = ScanTree::new();
        let root = tree1.add_root_target(Path::new(r"D:\Filestorage"));
        let f1 = tree1.add_child_with_attrs(
            root,
            "plano.dwg",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE | WinAttrs::COMPRESSED,
            5_000_000,
            4_200_000,
            1_700_000_000,
        );
        tree1.set_owner(f1, r"CORP\admin");
        tree1.set_ctime(f1, 1_690_000_000);
        tree1.recompute_aggregates();

        let snap1 = dir.path().join("before.mstat");
        save_snapshot(&tree1, &snap1).unwrap();
        let loaded = load_snapshot(&snap1).unwrap();
        assert_eq!(loaded.summary().total_files, 1);
        assert_eq!(loaded.owner(f1), r"CORP\admin");
        assert_eq!(loaded.win_attrs[f1.index()].to_compact_string(), "AC");
        assert_eq!(loaded.ctimes[f1.index()], 1_690_000_000);

        // Verify legacy v2 `.mstat` snapshots (with extra status/media_kind & media_reports) still load cleanly
        let legacy_v2 = dir.path().join("legacy_v2.mstat");
        {
            let conn = Connection::open(&legacy_v2).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                INSERT INTO meta VALUES ('schema_version', '2');
                INSERT INTO meta VALUES ('engine_used', 'Legacy v2');
                CREATE TABLE owners (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
                INSERT INTO owners VALUES (0, ''), (1, 'CORP\\legacy');
                CREATE TABLE nodes (
                    id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL, name TEXT NOT NULL,
                    ext_id INTEGER NOT NULL, flags INTEGER NOT NULL, win_attrs INTEGER NOT NULL,
                    owner_id INTEGER NOT NULL, logical_size INTEGER NOT NULL,
                    allocated_size INTEGER NOT NULL, mtime INTEGER NOT NULL,
                    status INTEGER NOT NULL, media_kind INTEGER NOT NULL
                );
                INSERT INTO nodes VALUES (1, 0, 'D:\\Old', 0, 3, 0, 0, 0, 0, 0, 0, 0);
                INSERT INTO nodes VALUES (2, 1, 'archive.zip', 1, 0, 8, 1, 123456, 123456, 1700000000, 1, 1);
                CREATE TABLE media_reports (node_id INTEGER PRIMARY KEY, estimated_savings INTEGER NOT NULL, report_json TEXT NOT NULL);
                CREATE TABLE duplicate_groups (group_id INTEGER PRIMARY KEY, blake3_hex TEXT NOT NULL, file_size INTEGER NOT NULL, is_probable_sparse INTEGER NOT NULL, node_ids_json TEXT NOT NULL);
                CREATE TABLE extras (key TEXT PRIMARY KEY, value_json TEXT NOT NULL);
                ",
            )
            .unwrap();
        }
        let legacy_loaded = load_snapshot(&legacy_v2).unwrap();
        assert_eq!(legacy_loaded.summary().total_files, 1);
        assert_eq!(legacy_loaded.summary().total_logical_bytes, 123_456);

        // Diff before vs after
        let mut tree2 = tree1.clone();
        let root2 = tree2.children(mediastat_core::NodeId::ROOT).next().unwrap();
        tree2.add_child(root2, "backup.vhdx", NodeFlags::empty(), 20_000_000, 20_000_000, 1_710_000_000);
        tree2.recompute_aggregates();
        let diff = compute_diff(&loaded, &tree2);
        assert_eq!(diff.delta_bytes, 20_000_000);
        assert_eq!(diff.newly_added_files.len(), 1);
        assert!(diff.newly_added_files[0].0.to_string_lossy().contains("backup.vhdx"));

        // Export CSV & reload back into a ScanTree
        let all_files = loaded.all_files_sorted(SizeMetric::Logical);
        let csv_path = dir.path().join("out.csv");
        export_nodes(&loaded, &all_files, ExportFormat::Csv, &csv_path).unwrap();

        let from_csv = load_csv_snapshot(&csv_path).unwrap();
        assert_eq!(from_csv.summary().total_files, 1);
        assert_eq!(from_csv.summary().total_logical_bytes, 5_000_000);

        // Generate self-contained Executive HTML Report
        let html_path = dir.path().join("exec_report.html");
        export_nodes(&loaded, &all_files, ExportFormat::ExecutiveHtml, &html_path).unwrap();
        let html_txt = std::fs::read_to_string(&html_path).unwrap();
        assert!(html_txt.contains("<!DOCTYPE html>"));
        assert!(html_txt.contains("plano.dwg"));
        assert!(html_txt.contains(r"CORP\admin"));
    }

    #[test]
    fn test_native_xlsx_export_all_five_unit_scales_and_hardlinks() {
        let dir = tempdir().unwrap();
        let now = chrono::Utc::now().timestamp();
        let mut tree = ScanTree::new();
        let root = tree.add_root_target(Path::new(r"D:\Archive"));

        // All 5 storage scales: TB, GB, MB, KB, B + hardlink duplicate
        let tb_file = tree.add_child_full(
            root,
            "vm_backup.vhdx",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            1_450_000_000_000, // 1.45 TB
            1_450_000_000_000,
            0x100,
            now - 1_500 * 86_400, // Archive
        );
        let gb_file = tree.add_child_full(
            root,
            "movie_4k.mp4",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            8_440_000_000, // 8.44 GB
            8_440_000_000,
            0x101,
            now - 5 * 86_400, // Hot
        );
        let mb_file = tree.add_child_full(
            root,
            "project.rvt",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            912_300_000, // 912.30 MB
            912_300_000,
            0x102,
            now - 60 * 86_400, // Warm
        );
        let kb_file = tree.add_child_full(
            root,
            "notes.txt",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            450_000, // 450.00 KB
            450_000,
            0x103,
            now - 250 * 86_400, // Cool
        );
        let b_file = tree.add_child_full(
            root,
            "tiny.cfg",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            512, // 512 B
            4_096,
            0x104,
            now - 500 * 86_400, // Cold
        );
        let hl_dup = tree.add_child_full(
            root,
            "movie_link.mp4",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            8_440_000_000,
            8_440_000_000,
            0x101, // hardlink twin => 0 on-disk bytes
            now - 5 * 86_400,
        );
        tree.deduplicate_hardlinks();

        let tiers = mediastat_core::StorageTierConfig::default_tiers_for(mediastat_core::Language::En);
        let nodes = vec![tb_file, gb_file, mb_file, kb_file, b_file, hl_dup];

        let xlsx_path = dir.path().join("audit.xlsx");
        let count = export_nodes_with_cost(
            &tree,
            &nodes,
            ExportFormat::Xlsx,
            &tiers,
            18.0,
            "€",
            &xlsx_path,
        )
        .unwrap();
        assert_eq!(count, 6);

        let bytes = std::fs::read(&xlsx_path).unwrap();
        assert!(bytes.len() > 2_000);
        // Valid ZIP / OOXML signature (PK\x03\x04)
        assert_eq!(&bytes[0..4], b"PK\x03\x04");
        // Verify workbook contains all 3 worksheets + table + styles entries in ZIP directory
        let lossy = String::from_utf8_lossy(&bytes);
        assert!(lossy.contains("xl/worksheets/sheet1.xml"));
        assert!(lossy.contains("xl/worksheets/sheet2.xml"));
        assert!(lossy.contains("xl/worksheets/sheet3.xml"));
        assert!(lossy.contains("xl/tables/table1.xml"));
        assert!(lossy.contains("xl/styles.xml"));
    }

    #[test]
    fn test_audit_issues_export_and_media_enriched_exports() {
        use mediastat_core::{
            ColorSpace, IssueKind, MediaCodec, MediaKind, MediaMeta, MediaOrientation, ScanIssue,
        };
        use std::path::PathBuf;

        let dir = tempdir().unwrap();
        let mut tree = ScanTree::new();
        let root = tree.add_root_target(Path::new(r"P:\Media"));
        let vid = tree.add_child_with_attrs(
            root,
            "drone_4k.mp4",
            NodeFlags::empty(),
            WinAttrs::ARCHIVE,
            450_000_000,
            450_000_000,
            1_700_000_000,
        );
        tree.media_meta.insert(
            vid,
            MediaMeta {
                kind: MediaKind::Video,
                width: 3840,
                height: 2160,
                duration_ms: 90_000,
                fps_x100: 6000,
                bitrate_kbps: 40_000,
                codec: MediaCodec::Hevc,
                bits_per_channel: 10,
                color_space: ColorSpace::Yuv,
                orientation: MediaOrientation::Landscape,
            },
        );
        tree.issues.push(ScanIssue {
            kind: IssueKind::AccessDenied,
            path: PathBuf::from(r"P:\Media\Private"),
            detail: "Access denied".into(),
        });
        tree.issues.push(ScanIssue {
            kind: IssueKind::LongPath,
            path: PathBuf::from(format!(r"P:\Media\{}", "a".repeat(270))),
            detail: "Path > 260 chars".into(),
        });
        tree.recompute_aggregates();

        // 1. Export audit issues in all 4 formats
        let xlsx_audit = dir.path().join("audit_issues.xlsx");
        assert_eq!(
            export_audit_issues(&tree, &tree.issues, AuditExportFormat::Xlsx, &xlsx_audit).unwrap(),
            2
        );
        let bytes = std::fs::read(&xlsx_audit).unwrap();
        assert_eq!(&bytes[0..4], b"PK\x03\x04");
        let lossy = String::from_utf8_lossy(&bytes);
        assert!(lossy.contains("xl/worksheets/sheet1.xml"));
        assert!(lossy.contains("xl/worksheets/sheet2.xml"));

        let csv_audit = dir.path().join("audit_issues.csv");
        assert_eq!(
            export_audit_issues(&tree, &tree.issues, AuditExportFormat::Csv, &csv_audit).unwrap(),
            2
        );
        let csv_txt = std::fs::read_to_string(&csv_audit).unwrap();
        assert!(csv_txt.contains("issue_type,detail,path_length,path"));
        assert!(csv_txt.contains(r"P:\Media\Private"));

        let json_audit = dir.path().join("audit_issues.json");
        assert_eq!(
            export_audit_issues(&tree, &tree.issues, AuditExportFormat::Json, &json_audit).unwrap(),
            2
        );
        let jsonl_audit = dir.path().join("audit_issues.jsonl");
        assert_eq!(
            export_audit_issues(&tree, &tree.issues, AuditExportFormat::Jsonl, &jsonl_audit)
                .unwrap(),
            2
        );

        // 2. Media-enriched Search exports (.xlsx + .csv)
        let media_csv = dir.path().join("media_files.csv");
        export_nodes(&tree, &[vid], ExportFormat::Csv, &media_csv).unwrap();
        let mcsv = std::fs::read_to_string(&media_csv).unwrap();
        assert!(mcsv.contains("media_resolution,media_codec_color,media_duration"));
        assert!(mcsv.contains("3840×2160"));
        assert!(mcsv.contains("HEVC 10b"));

        let media_xlsx = dir.path().join("media_files.xlsx");
        export_nodes(&tree, &[vid], ExportFormat::Xlsx, &media_xlsx).unwrap();
        assert_eq!(&std::fs::read(&media_xlsx).unwrap()[0..4], b"PK\x03\x04");
    }
}
