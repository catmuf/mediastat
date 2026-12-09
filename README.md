# MediaStat v0.4.0

High-speed disk space analyzer inspired by **WinDirStat (`master` / 2.10.1)** with **Advanced Search** and **SysAdmin tools**, written **100% in Rust** (native performance, memory-safe, GPU-accelerated with `egui`/`eframe` + `wgpu` Vulkan/DX12).

---

## Key Features

### 1. Ultra-Fast WinDirStat 2.10.1-Aligned Scanner Engine & Interactive Visualizations
- **Native Multithreaded `ntdll!NtQueryDirectoryFile` DFS Work-Stealing Engine**:
  - Queries **`FileIdFullDirectoryInformation` (class 38)** with automatic fallback to `FileFullDirectoryInformation` (class 2) and `FindFirstFileExW`, retrieving **logical size, allocated on-disk size (`AllocationSize`), `ctime`/`mtime`, and NTFS `FileId` in a single syscall** without extra `GetCompressedFileSizeW` calls.
  - **Per-worker LIFO/DFS local stacks + shared FIFO work-stealing** with direct atomic `dir_token` worker descent (zero collector round-trip latency) and **concurrent multi-target scanning** across multiple drives, folders, or SMB shares simultaneously.
  - **Zero-allocation hot path**: reusable thread-local **4 MiB local / 64 KiB SMB** directory buffers, fast ASCII UTF-16LE decoding with trailing-NUL trimming for non-compliant SMB/NAS servers, lazy path formatting only when path filters are active, and stack-based extension interning.
  - **Adaptive & customizable per-drive-type thread pool** (`0 = Auto` or `1–64` global override, plus independent per-media-type thread fields for **NVMe/SSD**, **SMB/NAS**, **USB**, and **HDD** with one-click *Reset defaults* in *Options → General & Engine*): defaults to `8–32` on NVMe/SSD, `16` on SMB/NAS shares, `6` on USB/Removable, and `4` on rotational HDDs.
  - **Instant cancellation & zero-sleep pause/resume**: Win32 **`CancelSynchronousIo`** interrupts blocked SMB/disk syscalls immediately on cancel, and a condition-variable `PauseGate` suspends/resumes workers with zero polling delay.
  - Accurate detection of **`IO_REPARSE_TAG_WOF`** (CompactOS), **NTFS Junctions vs. Mount Points** (`FSCTL_GET_REPARSE_POINT`), **OneDrive/Cloud Offline** anti-hydration protection, **`SeBackupPrivilege` / `SeRestorePrivilege`** activation, and configurable process priority (*Low*, *Normal*, *High*).
- **Double-Buffered Parallel NTFS `$MFT` v2 Reader** *(when running elevated as Administrator)*:
  - Queries `$MFT::$DATA` extents with dynamic buffer growth on `ERROR_MORE_DATA`, detects rotational HDDs via `StorageDeviceSeekPenaltyProperty`, and **sorts extents by physical disk LCN ascending** on HDDs for a single sequential elevator sweep (WinDirStat 2.10.1 PR #786).
  - Streams **4 KiB page-aligned unbuffered reads** (`FILE_FLAG_NO_BUFFERING`, 16 MiB SSD / 8 MiB HDD) on a dedicated reader thread overlapping with **Rayon multi-core record parsing** into a flat-indexed arena (zero per-record `HashMap`s), merging **NTFS extension records (`BaseFileRecordNumber > 0`)**, multiple `$FILE_NAME` hardlinks, and resident `$REPARSE_POINT` (WOF/CompactOS, junctions, mount points, cloud).
- **Zero-Overhead NTFS Hardlink Deduplication & Parent-Cached Aggregation**:
  - Deduplicates hardlinks by `(volume, FileId)` with a 2-phase allocation-free pass (allocating groups only for true multi-link files), exposes an expandable virtual **`<Hardlinks>`** container, and aggregates bottom-up totals with a contiguous sibling parent-accumulator cache.
- **Exact 3D Cushion Treemap (`CColorSpace::NormalizeColor` + 18 Official Colors)**:
  - **Official 18-color WinDirStat palette** (`WINDIRSTAT_PALETTE_18`) normalized via `make_bright_color(c, 0.6)` and assigned by descending byte rank per extension, with **3D mini-cushions** in the Extension List.
  - Exact `AddRidge` (scale-invariant slope) + `DrawCushion` (`lz = 10.0`, brightness `/ 0.6`, saturation `0–100%`, 1px Auto/RGB grid, configurable highlight color, 5 presets: `Classic`, `Calm`, `Flat`, `Pastel`, `HighContrast`), 4 layout styles (`Squarified`, `KDirStat`, `Hilbert`, `Moore`), and a **16×16 spatial grid** for O(1) hit-testing.
  - **3 Color Modes**: *By Extension (WinDirStat)*, *By Category*, and *File Age (Cold Data)*, paired with **4 Palettes**: *Official WinDirStat (18 Colors)*, *MediaStat Semantic (CAD/Media)*, *Colorblind Safe (Okabe-Ito)*, and *SysAdmin Thermal (High Contrast)*.
  - **Radial Sunburst** (exact quad-strip mesh geometry, dynamic center hub, ancestor-chain highlighting, and adaptive breakdown list) and **Flame Graph** (theme-aware root bar, clipped inline size labels, `<Others>` grouping, and context menu) with hierarchical branch coloring (`CFolderColors` 8-color palette) and **WCAG 2.1 contrast** (`luminance > 0.179`).
  - **Adaptive Dark & Light Theme Engine**: Instant theme switching synchronized across the main window and all open native OS subwindows, native Windows `Segoe UI` / `Consolas` / `Segoe UI Symbol` typography, and WCAG AA/AAA contrast adaptation for both themes.
  - **2D `XYSlider`** light-direction control and live 3D Cushion preview (`BuildDemoTree`) in *Options → Visualization*.
- **12 Official Window Layouts (3×4 Grid in `Layout`) + Independent OS Windows**:
  - All 12 WinDirStat layouts (`LayoutPopup.cpp`) plus **independent native OS subwindows** (`HWND` multi-viewport) for dialogs and detachable Visualization / Extensions & Inspector panels across monitors.
- **Directory Tree & Integrated Windows Utilities**:
  - Virtual `<Files>`, `<Hardlinks>`, `<Free Space>` (`F6`), and `<Unknown Space>` (`F7`) nodes, classic 8-color depth bars (`FileTreeColor0..7`), configurable columns including both **Created** (`ctime`) and **Modified** (`mtime`) timestamps (captured with zero extra I/O from `NtQueryDirectoryFile`, `$MFT`, and `FindFirstFileExW`), and `Ctrl+↑/↓` / `Ctrl+←/→` keyboard navigation.
  - Built-in Windows tools: *Sparsify file (`fsutil`)*, *Sync folder timestamps to newest file*, *NTFS/CompactOS compression*, *Remove MOTW (`Unblock-File`)*, *Delete empty subfolders*, *Open AppData (Roaming/Local)*, `appwiz.cpl`, `cleanmgr`, *Storage Sense*, `dfrgui`, `diskmgmt.msc`, `DISM /AnalyzeComponentStore`, `/StartComponentCleanup`, `/ResetBase`, and *Disable Hibernation (`powercfg /h off`)*.

### 2. Supercharged Advanced Search (`Ctrl+F`) & Universal Multi-Selection
- **14 File Category Filters & Expandable Categories Panel**: Multi-select chips and a dedicated **Categories** tab (alongside *Extensions* and *Inspector*) grouping extensions into *Images*, *Videos*, *Audio*, *Documents / Office*, *CAD / BIM / 3D*, *GIS / Mapping*, *Engineering / Simulation*, *Design / Editing / Fonts*, *Archives*, *Disk Images / VMs*, *Executables / Code*, *Databases / Mail*, *Temp / Backups / Logs*, and *Other*. Each category expands inline to inspect, quick-filter, and multi-select both whole categories (tri-state checkboxes) and individual extension types with synchronized Map highlighting, search filtering, exclusion, and `.xlsx`/CSV/TSV export.
- **Extension Filters, Multi-Select Extensions Panel & Uncapped Results**: Multi-value **Include** and **Exclude** fields (`bmp, tif, cr2, dwg`, plus `<none>` for extensionless files) paired with an **uncapped, virtualized extension picker** synchronized with the active search filter's exact counts and sizes; the **Extensions** panel also supports a live quick filter (by extension or category), **multi-selection** (checkboxes, `Ctrl+Click`, `Shift+Click`, select by category, invert), combined totals banner, simultaneous **multi-extension highlighting** across *Treemap*, *Sunburst*, and *Flame Graph*, and a full-row right-click menu (*Filter current search*, *Append to filter*, *Exclude from search*, *Search all*, *Export matching files to `.xlsx`/CSV*, *Copy extension list / TSV*, and *Exclude `*.ext` from future scans*). Search returns **all matching items** by default (with an optional result cap in *Options → General*).
- **On-Demand Multi-Threaded Pure-Rust Media Analyzer (Videos & Images)**:
  - Explicit **`⚡ Analyze media`** button inside **Advanced Search** (100% manual — zero overhead on disk scanning, zero external cache databases, skips OneDrive/Cloud Offline files automatically).
  - Pure-Rust binary header parsers extract **Resolution**, **Codec & Color Depth/Space**, **Duration**, **FPS**, **Bitrate**, and **Megapixels / Aspect Ratio / EXIF Orientation** directly from container headers (MP4/MOV head & tail `moov`, MKV/WebM EBML, AVI RIFF, FLV, ASF/WMV, MPEG-TS, JPEG + EXIF, PNG, WebP, GIF, BMP, TIFF/Camera RAW, HEIC/AVIF, PSD, TGA, ICO, SVG) with parent-folder-grouped parallel workers (configurable `1–64`, default `16`, instant `CancelSynchronousIo` cancellation, and optional opt-in `ffprobe` fallback in *Options*).
  - Auto-shows sortable media columns when analyzed (automatically hiding video-only *Duration*, *FPS*, and *Bitrate* when results contain only images), unlocks dynamic hybrid resolution/codec/orientation/FPS/bitrate/MP filters, enriches the *Inspector* panel, and includes media columns in `.xlsx`/`.csv`/`.json`/`.jsonl` exports.
- **Size, Age, Owner & Diagnostic Filters**: Logical and on-disk size filters with units (`B` / `KB` / `MB` / `GB` / `TB`), file age in days selectable by **Modified**, **Created**, or **Either** date (both in Advanced Search and pre-scan filters), sortable **Created** and **Modified** columns across *Tree*, *Advanced Search*, *Largest Files*, and *Inspector*, owner (`DOMAIN\user`), scope (full scan or selected folder), **Regex / Glob / Whole Word / Case-Sensitive / Full Path**, persistent search history, and diagnostic flags (*Duplicates*, *Hardlinks*, *NTFS Compressed*, *Cloud Offline*, *Hidden*, *System*, *Read-Only*, `>260 chars`).
- **Universal Multi-Selection & Batch Actions** (across *Tree*, *Advanced Search*, *Largest Files*, *Duplicates*, *DACL Permissions*, *SysAdmin Audit*, and *Treemap*):
  - Multi-select via **`Ctrl+Click`**, **`Shift+Click`** (range), **`Ctrl+A`** (all in active view), or row/header checkboxes, plus **`Select redundant copies (keep 1st)`** in Duplicates.
  - Contextual selection bar and unified **Actions** menu with hierarchy-deduplicated totals: *Copy full paths (`Ctrl+C`)*, *Copy names*, *Copy resolved UNC paths*, *Copy TSV summary for Excel*, *Reveal in Explorer*, *Export selected items (Native Excel `.xlsx`/CSV/JSON/JSONL/HTML/Scripts)* — `.xlsx` workbooks include 3 sheets (*Files*, *Extensions*, *Summary*) with native Excel Tables, AutoFilter, native **Created** and **Modified** dates, live `SUBTOTAL` totals, and exact numeric byte cells dynamically formatted as `TB`/`GB`/`MB`/`KB`/`B`, *Exclude in filter*, *Move to folder*, *NTFS/CompactOS compression*, *Remove MOTW*, *Sparsify*, *Sync timestamps*, *Quick SMB Actions (`Ctrl+0..9`)*, and *Batch Recycle Bin / Permanent Delete* with confirmation (protected by **Read-Only Mode**).
  - **Multi-Selection Inspector** showing file/folder breakdown, deduplicated logical/physical totals, and removable selected items.

### 3. SysAdmin Safety, Snapshots & Live Bilingual UI
- **Read-Only Mode Enabled by Default**: All write/delete operations require unlocking the safety lock in the top bar and confirming in a modal dialog; read-only SMB quick actions (`Ctrl+0..6`, with real UNC `%u` resolution) work while locked.
- **Snapshots, Diff & Reports**: SQLite WAL `.mstat` v4 snapshots (preserving creation & modification timestamps with full legacy v1–v3 compatibility), CSV snapshot import, **Before vs. After Diff** viewer, real-time **File Watcher**, **Storage Analytics**, **DACL Permissions**, **SysAdmin Audit** (with dedicated **`📤 Export results...`** for filtered or selected issues to 2-sheet Excel `.xlsx`, CSV, JSON, and JSONL), and **self-contained Executive HTML Reports**.
- **Live Bilingual Interface (`EN` / `ES`)**: Switch instantly between English and Spanish without restarting via *Options → Language*, the start screen selector (`ES | EN`), or `--lang en|es` in the CLI; persisted in `%APPDATA%\MediaStat\settings.json`.

---

## Keyboard Shortcuts (GUI)

| Shortcut | Action |
|---|---|
| `Ctrl+O` / `Ctrl+S` | Select drives/folders/UNC targets · Save `.mstat` snapshot |
| `Ctrl+F` | Open **Advanced Search** |
| `Ctrl+A` / `Ctrl+Click` / `Shift+Click` | Select all in active view · Toggle item / range multi-selection |
| `F5` / `Shift+F5` | Refresh selected folder / Re-scan all targets |
| `F6` / `F7` / `F8` / `F9` | Toggle `<Free Space>` / `<Unknown Space>` / Extensions / Visualization |
| `Ctrl+E` / `Ctrl+C` / `Alt+Enter` | Reveal in Explorer · Copy full path(s) · Windows Properties |
| `Ctrl+↑` / `Ctrl+↓` | Select parent / Reselect child |
| `Ctrl+←` / `Ctrl+→` | Jump to first subfolder / largest file |
| `Del` / `Shift+Del` | Send to Recycle Bin / Permanent delete *(requires unlocking Read-Only lock)* |
| `Ctrl+0` .. `Ctrl+6` | Read-only quick SMB actions (`icacls`, PowerShell, SHA-256, copy UNC `%u`, `compact /q`, `robocopy /L`) |
| `Ctrl+7` .. `Ctrl+9` | Write SMB actions (`compact /c`, `Unblock-File`, Quarantine; *requires unlocking*) |
| `Backspace` / `Esc` | Zoom out one level in visualization / Reset zoom |

---

## Workspace Architecture

- `crates/mediastat-core` — Arena-backed scan tree, file categories, filtering, formatting/palettes, i18n, and settings.
- `crates/mediastat-scanner` — High-speed `NtQueryDirectoryFile` walker, NTFS `$MFT` reader, hardlink deduplication, BLAKE3/Sparse duplicate hashing, DACL permissions, and live file watcher.
- `crates/mediastat-storage` — SQLite WAL `.mstat` snapshots, snapshot diffing, exports, and self-contained HTML reports.
- `crates/mediastat-cli` — Headless CLI for file servers and automation.
- `crates/mediastat-gui` — GPU-accelerated desktop application (`egui`/`eframe` + `wgpu`).

---

## Build & Run

```powershell
# Build release binaries (maximum performance with LTO)
cargo build --release --workspace

# Launch the desktop GUI application
.\target\release\mediastat-gui.exe

# Run strict Clippy checks and workspace tests
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

---

## Headless CLI Usage (File Servers & Automation)

```powershell
# 1. List local drives, resolved UNC targets, and NTFS $MFT support (supports --lang en|es)
.\target\release\mediastat-cli.exe drives
.\target\release\mediastat-cli.exe --lang en drives

# 2. Scan with NTFS owners, DACL security audit, Sparse Hash duplicates, Excel (.xlsx), CSV, and Executive HTML report
.\target\release\mediastat-cli.exe scan P:\Projects \\fileserver\media `
  --out audit.mstat `
  --scan-owners --scan-perms --sparse-dupes `
  --export-xlsx largest_files.xlsx `
  --export-csv largest_files.csv `
  --export-html executive_report.html

# 3. Export Top N largest files to native Excel (.xlsx) / CSV or generate a PowerShell quarantine script from a snapshot
.\target\release\mediastat-cli.exe export audit.mstat --format xlsx --top 500 --out top500.xlsx
.\target\release\mediastat-cli.exe export audit.mstat --format csv --top 500 --out top500.csv
.\target\release\mediastat-cli.exe export audit.mstat --format ps1-quarantine --out quarantine.ps1

# 4. Print a snapshot summary or diff two snapshots (Before vs. After)
.\target\release\mediastat-cli.exe summary audit.mstat
.\target\release\mediastat-cli.exe diff audit_before.mstat audit_after.mstat
```

## License

MIT
