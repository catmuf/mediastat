use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use ahash::AHashSet;
use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use egui::{ColorImage, Context, TextureHandle, TextureOptions};
use mediastat_core::{
    media_kind_for_extension, t, MediaKind, MediaMeta, NodeId, ScanTree, UserCleanupAction,
    WinAttrs,
};
use mediastat_scanner::{
    compute_file_hashes, detect_path_media_type, probe_media_file, DriveMediaType, FileHashes,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NtfsCompressionAlg {
    None,
    Lznt1,
    Xpress4k,
    Xpress8k,
    Xpress16k,
    Lzx,
}

impl NtfsCompressionAlg {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => t("Descomprimir (Ninguna)", "Uncompress (None)"),
            Self::Lznt1 => t("NTFS Clásica (LZNT1)", "Classic NTFS (LZNT1)"),
            Self::Xpress4k => t("CompactOS XPRESS4K (rápida)", "CompactOS XPRESS4K (fast)"),
            Self::Xpress8k => t("CompactOS XPRESS8K (equilibrada)", "CompactOS XPRESS8K (balanced)"),
            Self::Xpress16k => "CompactOS XPRESS16K",
            Self::Lzx => t("CompactOS LZX (máxima compresión)", "CompactOS LZX (max compression)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsSysTool {
    DiskCleanup,
    StorageSense,
    ProgramsAndFeatures,
    DiskManagement,
    DefragOptimize,
    DismAnalyze,
    DismCleanup,
    DismResetBase,
    DisableHibernation,
}

/// Open the OS file manager with the given file or folder selected/highlighted.
pub fn reveal_in_explorer(path: &Path) {
    #[cfg(windows)]
    {
        let arg = format!("/select,\"{}\"", path.display());
        use std::os::windows::process::CommandExt;
        let _ = Command::new("explorer.exe").raw_arg(&arg).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg("-R").arg(path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = path.parent().unwrap_or(path);
        let _ = Command::new("xdg-open").arg(dir).spawn();
    }
}

/// Reveal multiple files/folders in Explorer safely: groups by parent directory and caps
/// opened Explorer windows at `max_windows` (e.g. 5) so users never accidentally spawn dozens.
/// Returns `(windows_opened, skipped_parent_folders)`.
pub fn reveal_multiple_in_explorer(paths: &[PathBuf], max_windows: usize) -> (usize, usize) {
    if paths.is_empty() {
        return (0, 0);
    }
    if paths.len() == 1 {
        reveal_in_explorer(&paths[0]);
        return (1, 0);
    }

    let mut seen_parents: Vec<PathBuf> = Vec::new();
    let mut representatives: Vec<&Path> = Vec::new();
    for p in paths {
        let parent = p.parent().unwrap_or(p.as_path()).to_path_buf();
        if !seen_parents.contains(&parent) {
            seen_parents.push(parent);
            representatives.push(p.as_path());
        }
    }

    let cap = max_windows.max(1);
    let to_open = representatives.len().min(cap);
    for p in &representatives[..to_open] {
        reveal_in_explorer(p);
    }
    (to_open, representatives.len().saturating_sub(to_open))
}

/// Open `%APPDATA%` (Roaming) or `%LOCALAPPDATA%` (Local) directly in Explorer (WinDirStat `CleanUp` parity).
pub fn open_appdata_dir(roaming: bool) {
    let var = if roaming { "APPDATA" } else { "LOCALAPPDATA" };
    if let Some(p) = std::env::var_os(var) {
        #[cfg(windows)]
        {
            let _ = Command::new("explorer.exe").arg(PathBuf::from(p)).spawn();
        }
        #[cfg(not(windows))]
        {
            let _ = p;
        }
    }
}

/// Open a file or folder with the operating system's default application.
pub fn open_with_default_app(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(path)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(path).spawn();
    }
}

/// Open PowerShell or CMD directly inside `target` (or its parent directory if file).
pub fn open_terminal_at(target: &Path, powershell: bool, as_admin: bool) {
    let dir = if target.is_dir() {
        target
    } else {
        target.parent().unwrap_or(target)
    };
    #[cfg(windows)]
    {
        if as_admin {
            let exe = if powershell { "powershell.exe" } else { "cmd.exe" };
            let params = if powershell {
                format!(
                    "-NoExit -Command \"Set-Location -LiteralPath '{}'\"",
                    dir.to_string_lossy().replace('\'', "''")
                )
            } else {
                format!("/K cd /D \"{}\"", dir.display())
            };
            shell_execute_verb("runas", exe, &params);
        } else if powershell {
            let _ = Command::new("powershell.exe")
                .args([
                    "-NoExit",
                    "-Command",
                    &format!(
                        "Set-Location -LiteralPath '{}'",
                        dir.to_string_lossy().replace('\'', "''")
                    ),
                ])
                .spawn();
        } else {
            let _ = Command::new("cmd.exe")
                .args(["/K", "cd", "/D"])
                .arg(dir)
                .spawn();
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (dir, powershell, as_admin);
    }
}

/// Show native Windows File/Folder Properties dialog (`Alt+Enter` parity with WinDirStat).
pub fn show_windows_properties(path: &Path) {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::{
            ShellExecuteExW, SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOW;

        let verb: Vec<u16> = OsStr::new("properties")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let file: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_INVOKEIDLIST;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.nShow = SW_SHOW;
        unsafe {
            ShellExecuteExW(&mut info);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}

/// Safely move one or more files/folders into the Windows Recycle Bin in a single native
/// `SHFileOperationW` batch call (double-null-terminated `pFrom` buffer).
pub fn move_multiple_to_recycle_bin(paths: &[PathBuf]) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::{
            SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
            FO_DELETE, SHFILEOPSTRUCTW,
        };
        let mut wide: Vec<u16> = Vec::with_capacity(paths.len() * 64);
        for p in paths {
            wide.extend(p.as_os_str().encode_wide());
            wide.push(0);
        }
        wide.push(0);

        let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
        op.wFunc = FO_DELETE;
        op.pFrom = wide.as_ptr();
        op.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16;

        let rc = unsafe { SHFileOperationW(&mut op) };
        if rc == 0 && op.fAnyOperationsAborted == 0 {
            Ok(())
        } else {
            Err(format!("SHFileOperationW code {rc}"))
        }
    }
    #[cfg(not(windows))]
    {
        let _ = paths;
        Err(t(
            "Enviar a Papelera solo implementado en Windows",
            "Move to Recycle Bin is only implemented on Windows",
        )
        .into())
    }
}

/// Permanently delete a file or directory tree (handling read-only attributes cleanly).
#[allow(clippy::permissions_set_readonly_false)]
pub fn delete_permanently(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    if path.is_dir() {
        clear_readonly_recursive(path);
        std::fs::remove_dir_all(path).map_err(|e| e.to_string())
    } else {
        if let Ok(meta) = std::fs::metadata(path) {
            let mut perms = meta.permissions();
            if perms.readonly() {
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(path, perms);
            }
        }
        std::fs::remove_file(path).map_err(|e| e.to_string())
    }
}

#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly_recursive(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if let Ok(meta) = entry.metadata() {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    perms.set_readonly(false);
                    let _ = std::fs::set_permissions(&p, perms);
                }
                if meta.is_dir() {
                    clear_readonly_recursive(&p);
                }
            }
        }
    }
}

/// Empty Windows Recycle Bin (`SHEmptyRecycleBinW`).
pub fn empty_recycle_bin() -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::SHEmptyRecycleBinW;
        let hr = unsafe { SHEmptyRecycleBinW(std::ptr::null_mut(), std::ptr::null(), 0) };
        if hr == 0 {
            Ok(())
        } else {
            Err(format!("SHEmptyRecycleBinW devolvió 0x{hr:08X}"))
        }
    }
    #[cfg(not(windows))]
    {
        Err("Solo disponible en Windows".into())
    }
}

/// Remove empty subdirectories bottom-up under `dir`. Returns count removed.
pub fn remove_empty_subfolders(dir: &Path) -> usize {
    let mut removed = 0usize;
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            removed += remove_empty_subfolders(&p);
            if std::fs::read_dir(&p).is_ok_and(|mut it| it.next().is_none())
                && std::fs::remove_dir(&p).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

/// Mark a file as NTFS Sparse (`fsutil sparse setflag`) matching WinDirStat `ID_CLEANUP_SPARSIFY`.
pub fn sparsify_file(path: &Path) -> Result<(), String> {
    if path.is_dir() {
        return Err("Solo se puede sparsificar un archivo individual".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = Command::new("fsutil.exe")
            .args(["sparse", "setflag"])
            .arg(path)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let msg2 = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Err(if !msg.is_empty() { msg } else { msg2 })
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("Sparsificar solo disponible en Windows NTFS".into())
    }
}

/// Recursively synchronize folder modified timestamps to match the newest file/subfolder inside each folder
/// (exact WinDirStat `ID_TOOLS_SET_DATES` parity). Returns number of folders updated.
pub fn sync_folder_dates_to_newest(dir: &Path) -> Result<usize, String> {
    if !dir.is_dir() {
        return Err("La ruta seleccionada no es una carpeta".into());
    }
    #[cfg(windows)]
    {
        let mut updated = 0usize;
        let _ = sync_folder_dates_rec_win(dir, &mut updated);
        Ok(updated)
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
        Err("Sincronización de fechas de carpeta solo disponible en Windows".into())
    }
}

#[cfg(windows)]
fn sync_folder_dates_rec_win(dir: &Path, updated: &mut usize) -> Option<u64> {
    use std::os::windows::fs::MetadataExt;
    let rd = std::fs::read_dir(dir).ok()?;
    let mut newest_ft: u64 = 0;

    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let ft = if meta.is_dir() {
            sync_folder_dates_rec_win(&p, updated).unwrap_or_else(|| meta.last_write_time())
        } else {
            meta.last_write_time()
        };
        if ft > newest_ft {
            newest_ft = ft;
        }
    }

    if newest_ft > 0 && set_dir_mtime_filetime(dir, newest_ft) {
        *updated += 1;
        Some(newest_ft)
    } else {
        std::fs::metadata(dir).ok().map(|m| m.last_write_time())
    }
}

#[cfg(windows)]
fn set_dir_mtime_filetime(dir: &Path, filetime_u64: u64) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, SetFileTime, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, OPEN_EXISTING,
    };

    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_WRITE_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return false;
    }
    let ft = FILETIME {
        dwLowDateTime: (filetime_u64 & 0xFFFF_FFFF) as u32,
        dwHighDateTime: (filetime_u64 >> 32) as u32,
    };
    let ok = unsafe { SetFileTime(h, std::ptr::null(), std::ptr::null(), &ft) } != 0;
    unsafe {
        CloseHandle(h);
    }
    ok
}

/// Apply or remove native Windows NTFS / CompactOS compression on a file or folder.
pub fn apply_ntfs_compression(path: &Path, alg: NtfsCompressionAlg) -> Result<(), String> {
    #[cfg(windows)]
    {
        let mut args: Vec<String> = Vec::new();
        match alg {
            NtfsCompressionAlg::None => args.push("/U".into()),
            NtfsCompressionAlg::Lznt1 => args.push("/C".into()),
            NtfsCompressionAlg::Xpress4k => {
                args.push("/C".into());
                args.push("/EXE:XPRESS4K".into());
            }
            NtfsCompressionAlg::Xpress8k => {
                args.push("/C".into());
                args.push("/EXE:XPRESS8K".into());
            }
            NtfsCompressionAlg::Xpress16k => {
                args.push("/C".into());
                args.push("/EXE:XPRESS16K".into());
            }
            NtfsCompressionAlg::Lzx => {
                args.push("/C".into());
                args.push("/EXE:LZX".into());
            }
        }
        if path.is_dir() {
            args.push(format!("/S:{}", path.display()));
            args.push("/I".into());
        } else {
            args.push("/I".into());
            args.push(path.to_string_lossy().into_owned());
        }
        Command::new("compact.exe")
            .args(&args)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        let _ = (path, alg);
        Err("Compresión NTFS solo disponible en Windows".into())
    }
}

/// Remove Mark-of-the-Web (`Zone.Identifier` NTFS Alternate Data Stream).
pub fn remove_motw(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        let ads = format!("{}:Zone.Identifier", path.display());
        match std::fs::remove_file(&ads) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}

/// Move a file or folder into a destination folder selected by the user.
pub fn move_item_to_folder(src: &Path, dst_dir: &Path) -> Result<PathBuf, String> {
    let name = src
        .file_name()
        .ok_or_else(|| "Ruta de origen sin nombre de archivo".to_string())?;
    let dst = dst_dir.join(name);
    std::fs::rename(src, &dst)
        .map_err(|e| format!("No se pudo mover (¿distinta unidad?): {e}"))?;
    Ok(dst)
}

/// Relaunch the current `mediastat-gui.exe` process elevated as Administrator via UAC `runas`.
pub fn relaunch_as_administrator() -> bool {
    #[cfg(windows)]
    {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        shell_execute_verb("runas", &exe.to_string_lossy(), "")
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Launch native Windows SysAdmin disk maintenance tools (100% WinDirStat parity).
pub fn launch_windows_tool(tool: WindowsSysTool) {
    #[cfg(windows)]
    {
        match tool {
            WindowsSysTool::DiskCleanup => {
                let _ = Command::new("cleanmgr.exe").spawn();
            }
            WindowsSysTool::StorageSense => {
                let _ = Command::new("cmd.exe")
                    .args(["/C", "start", "ms-settings:storagesense"])
                    .spawn();
            }
            WindowsSysTool::ProgramsAndFeatures => {
                let _ = Command::new("cmd.exe")
                    .args(["/C", "start", "appwiz.cpl"])
                    .spawn();
            }
            WindowsSysTool::DiskManagement => {
                let _ = Command::new("cmd.exe")
                    .args(["/C", "start", "diskmgmt.msc"])
                    .spawn();
            }
            WindowsSysTool::DefragOptimize => {
                let _ = Command::new("dfrgui.exe").spawn();
            }
            WindowsSysTool::DismAnalyze => {
                shell_execute_verb(
                    "runas",
                    "cmd.exe",
                    "/K dism.exe /Online /Cleanup-Image /AnalyzeComponentStore",
                );
            }
            WindowsSysTool::DismCleanup => {
                shell_execute_verb(
                    "runas",
                    "cmd.exe",
                    "/K dism.exe /Online /Cleanup-Image /StartComponentCleanup",
                );
            }
            WindowsSysTool::DismResetBase => {
                shell_execute_verb(
                    "runas",
                    "cmd.exe",
                    "/K dism.exe /Online /Cleanup-Image /StartComponentCleanup /ResetBase",
                );
            }
            WindowsSysTool::DisableHibernation => {
                shell_execute_verb("runas", "cmd.exe", "/K powercfg.exe /h off");
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = tool;
    }
}

/// Execute a User-Defined Cleanup / Quick Action (`Ctrl+0..9`), resolving `%u` to real UNC on mapped SMB drives.
pub fn execute_user_cleanup(action: &UserCleanupAction, target: &Path) -> Result<(), String> {
    let unc = mediastat_scanner::resolve_to_unc_path(target);
    let expanded = action.expand_command_with_unc(target, Some(&unc));
    if expanded.trim().is_empty() {
        return Err("La línea de comando está vacía".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = Command::new("cmd.exe");
        cmd.raw_arg(format!("/C {expanded}"));
        if action.run_minimized {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        Command::new("sh")
            .args(["-c", &expanded])
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[cfg(windows)]
fn shell_execute_verb(verb: &str, file: &str, params: &str) -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb_w: Vec<u16> = OsStr::new(verb).encode_wide().chain(Some(0)).collect();
    let file_w: Vec<u16> = OsStr::new(file).encode_wide().chain(Some(0)).collect();
    let params_w: Vec<u16> = OsStr::new(params).encode_wide().chain(Some(0)).collect();

    let h = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb_w.as_ptr(),
            file_w.as_ptr(),
            if params.is_empty() {
                std::ptr::null()
            } else {
                params_w.as_ptr()
            },
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    (h as isize) > 32
}

// ============================================================================
// Asynchronous Image Thumbnail & Multi-Hash Background Loaders
// ============================================================================

struct ThumbResult {
    path: PathBuf,
    image: Option<ColorImage>,
}

pub struct ThumbnailLoader {
    req_tx: Sender<PathBuf>,
    res_rx: Receiver<ThumbResult>,
    current_path: Option<PathBuf>,
    current_texture: Option<TextureHandle>,
    loading: bool,
}

impl ThumbnailLoader {
    pub fn new(ctx: Context) -> Self {
        let (req_tx, req_rx) = bounded::<PathBuf>(8);
        let (res_tx, res_rx) = bounded::<ThumbResult>(8);

        std::thread::spawn(move || {
            while let Ok(mut path) = req_rx.recv() {
                while let Ok(newer) = req_rx.try_recv() {
                    path = newer;
                }
                let img = decode_thumbnail(&path);
                let _ = res_tx.send(ThumbResult { path, image: img });
                ctx.request_repaint();
            }
        });

        Self {
            req_tx,
            res_rx,
            current_path: None,
            current_texture: None,
            loading: false,
        }
    }

    pub fn request_for(&mut self, path: &Path, ctx: &Context) -> (Option<&TextureHandle>, bool) {
        while let Ok(res) = self.res_rx.try_recv() {
            if self.current_path.as_deref() == Some(res.path.as_path()) {
                self.loading = false;
                self.current_texture = res.image.map(|ci| {
                    ctx.load_texture(
                        format!("thumb:{}", res.path.display()),
                        ci,
                        TextureOptions::LINEAR,
                    )
                });
            }
        }

        if self.current_path.as_deref() != Some(path) {
            self.current_path = Some(path.to_path_buf());
            self.current_texture = None;
            self.loading = true;
            let _ = self.req_tx.try_send(path.to_path_buf());
        }

        (self.current_texture.as_ref(), self.loading)
    }

    pub fn clear(&mut self) {
        self.current_path = None;
        self.current_texture = None;
        self.loading = false;
    }
}

fn decode_thumbnail(path: &Path) -> Option<ColorImage> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > 80 * 1024 * 1024 || meta.len() == 0 {
        return None;
    }
    let reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let dyn_img = reader.decode().ok()?;
    let thumb = dyn_img.thumbnail(260, 190).to_rgba8();
    let size = [thumb.width() as usize, thumb.height() as usize];
    Some(ColorImage::from_rgba_unmultiplied(size, thumb.as_raw()))
}

/// On-demand async MD5 / SHA-256 / BLAKE3 hash calculator for the Inspector panel.
#[derive(Default)]
pub struct AsyncHashState {
    pub path: Option<PathBuf>,
    pub loading: bool,
    pub result: Option<Result<FileHashes, String>>,
    rx: Option<Receiver<(PathBuf, Result<FileHashes, String>)>>,
}

impl AsyncHashState {
    pub fn start(&mut self, path: PathBuf, ctx: Context) {
        let (tx, rx) = bounded(1);
        self.path = Some(path.clone());
        self.loading = true;
        self.result = None;
        self.rx = Some(rx);
        std::thread::spawn(move || {
            let res = compute_file_hashes(&path).map_err(|e| e.to_string());
            let _ = tx.send((path, res));
            ctx.request_repaint();
        });
    }

    pub fn poll(&mut self) {
        if let Some(rx) = &self.rx {
            if let Ok((p, res)) = rx.try_recv() {
                if self.path.as_deref() == Some(p.as_path()) {
                    self.loading = false;
                    self.result = Some(res);
                }
                self.rx = None;
            }
        }
    }

    pub fn clear_if_different(&mut self, current: &Path) {
        if self.path.as_deref() != Some(current) {
            self.path = None;
            self.loading = false;
            self.result = None;
            self.rx = None;
        }
    }
}

struct LazyProbeJob {
    gen: u64,
    nid: NodeId,
    path: PathBuf,
    ext: String,
    file_size: u64,
    is_cloud_offline: bool,
}

struct BatchProbeJob {
    nid: NodeId,
    path: PathBuf,
    ext: String,
    file_size: u64,
    is_video: bool,
}

/// Live progress snapshot for an active media metadata batch probe.
#[derive(Debug, Clone, Copy)]
pub struct MediaBatchStats {
    pub done: usize,
    pub total: usize,
    pub rate_per_sec: f64,
    pub eta_secs: Option<u64>,
    pub threads: usize,
    pub media_type: DriveMediaType,
}

/// Choose optimal I/O concurrency for header-only media probing based on storage medium.
fn optimal_probe_threads(media_type: DriveMediaType) -> usize {
    match media_type {
        DriveMediaType::SsdOrNvme => 24,
        DriveMediaType::NetworkShare => 16,
        DriveMediaType::HddRotational => 4,
        DriveMediaType::Removable => 6,
        DriveMediaType::Unknown => 12,
    }
}

/// On-demand asynchronous media metadata probe manager (viewport lazy queue + adaptive parallel batch lane).
pub struct MediaProbeManager {
    lazy_tx: Sender<LazyProbeJob>,
    res_tx: Sender<(u64, Vec<(NodeId, MediaMeta)>)>,
    res_rx: Receiver<(u64, Vec<(NodeId, MediaMeta)>)>,
    attempted: AHashSet<NodeId>,
    generation: u64,
    batch_active: bool,
    batch_done: Arc<AtomicUsize>,
    batch_total: usize,
    batch_started: Option<Instant>,
    batch_threads: usize,
    batch_media_type: DriveMediaType,
    batch_cancel: Arc<AtomicBool>,
    batch_finished_flag: Arc<AtomicBool>,
}

impl MediaProbeManager {
    pub fn new(ctx: Context) -> Self {
        let (lazy_tx, lazy_rx) = bounded::<LazyProbeJob>(256);
        let (res_tx, res_rx) = unbounded::<(u64, Vec<(NodeId, MediaMeta)>)>();

        // 2 lightweight background workers for instant viewport auto-probing
        for _ in 0..2 {
            let rx = lazy_rx.clone();
            let tx = res_tx.clone();
            let c = ctx.clone();
            std::thread::spawn(move || {
                while let Ok(job) = rx.recv() {
                    if let Some(meta) = probe_media_file(
                        &job.path,
                        &job.ext,
                        job.file_size,
                        job.is_cloud_offline,
                    ) {
                        let _ = tx.send((job.gen, vec![(job.nid, meta)]));
                        c.request_repaint();
                    }
                }
            });
        }

        Self {
            lazy_tx,
            res_tx,
            res_rx,
            attempted: AHashSet::new(),
            generation: 1,
            batch_active: false,
            batch_done: Arc::new(AtomicUsize::new(0)),
            batch_total: 0,
            batch_started: None,
            batch_threads: 0,
            batch_media_type: DriveMediaType::Unknown,
            batch_cancel: Arc::new(AtomicBool::new(false)),
            batch_finished_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn clear(&mut self) {
        self.cancel_batch();
        self.generation = self.generation.wrapping_add(1);
        self.attempted.clear();
    }

    pub fn cancel_batch(&mut self) {
        self.batch_cancel.store(true, Ordering::Relaxed);
        self.batch_active = false;
        self.batch_total = 0;
        self.batch_started = None;
    }

    pub fn is_batch_active(&self) -> bool {
        self.batch_active
    }

    pub fn batch_stats(&self) -> Option<MediaBatchStats> {
        if !self.batch_active || self.batch_total == 0 {
            return None;
        }
        let done = self.batch_done.load(Ordering::Relaxed).min(self.batch_total);
        let elapsed = self
            .batch_started
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let rate_per_sec = if elapsed >= 0.25 && done > 0 {
            done as f64 / elapsed
        } else {
            0.0
        };
        let remaining = self.batch_total.saturating_sub(done);
        let eta_secs = if rate_per_sec >= 1.0 && remaining > 0 {
            Some((remaining as f64 / rate_per_sec).ceil() as u64)
        } else {
            None
        };
        Some(MediaBatchStats {
            done,
            total: self.batch_total,
            rate_per_sec,
            eta_secs,
            threads: self.batch_threads,
            media_type: self.batch_media_type,
        })
    }

    /// Queue a single visible or inspected media file for background header probing (deduplicated).
    pub fn enqueue_node(&mut self, tree: &ScanTree, nid: NodeId) {
        if nid.is_none() || nid == NodeId::ROOT || nid.index() >= tree.len() {
            return;
        }
        let idx = nid.index();
        if tree.is_dir(nid) || tree.is_deleted(nid) {
            return;
        }
        if tree.media_meta.contains_key(&nid) || self.attempted.contains(&nid) {
            return;
        }
        let ext = tree.ext(nid);
        if media_kind_for_extension(ext).is_none() {
            return;
        }
        let is_cloud = tree.win_attrs[idx].contains(WinAttrs::OFFLINE_CLOUD);
        if is_cloud {
            self.attempted.insert(nid);
            return;
        }
        let job = LazyProbeJob {
            gen: self.generation,
            nid,
            path: tree.resolve_path(nid),
            ext: ext.to_string(),
            file_size: tree.logical_sizes[idx],
            is_cloud_offline: false,
        };
        if self.lazy_tx.try_send(job).is_ok() {
            self.attempted.insert(nid);
        }
    }

    /// Count how many probeable, non-cloud media files in `nodes` have not been probed yet.
    pub fn count_unprobed_media(&self, tree: &ScanTree, nodes: &[NodeId]) -> usize {
        nodes
            .iter()
            .filter(|&&nid| {
                let idx = nid.index();
                idx < tree.len()
                    && !tree.is_dir(nid)
                    && !tree.is_deleted(nid)
                    && !tree.media_meta.contains_key(&nid)
                    && !tree.win_attrs[idx].contains(WinAttrs::OFFLINE_CLOUD)
                    && media_kind_for_extension(tree.ext(nid)).is_some()
            })
            .count()
    }

    /// Launch an adaptive parallel background batch probe over all unprobed media files in `nodes`.
    pub fn start_batch(&mut self, tree: &ScanTree, nodes: &[NodeId], ctx: Context) {
        self.cancel_batch();
        let mut jobs: Vec<BatchProbeJob> = nodes
            .iter()
            .filter_map(|&nid| {
                let idx = nid.index();
                if idx >= tree.len()
                    || tree.is_dir(nid)
                    || tree.is_deleted(nid)
                    || tree.media_meta.contains_key(&nid)
                    || tree.win_attrs[idx].contains(WinAttrs::OFFLINE_CLOUD)
                {
                    return None;
                }
                let ext = tree.ext(nid);
                let kind = media_kind_for_extension(ext)?;
                self.attempted.insert(nid);
                Some(BatchProbeJob {
                    nid,
                    path: tree.resolve_path(nid),
                    ext: ext.to_string(),
                    file_size: tree.logical_sizes[idx],
                    is_video: kind == MediaKind::Video,
                })
            })
            .collect();

        if jobs.is_empty() {
            return;
        }

        // Prioritize videos and largest files first so heavy media populate immediately,
        // while still probing every single matched video and image without caps.
        jobs.sort_unstable_by(|a, b| {
            b.is_video
                .cmp(&a.is_video)
                .then_with(|| b.file_size.cmp(&a.file_size))
        });

        let media_type = detect_path_media_type(&jobs[0].path);
        let total = jobs.len();
        let threads = optimal_probe_threads(media_type).min(total).max(1);
        let gen = self.generation;
        let done = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let started = Instant::now();

        self.batch_active = true;
        self.batch_done = Arc::clone(&done);
        self.batch_total = total;
        self.batch_started = Some(started);
        self.batch_threads = threads;
        self.batch_media_type = media_type;
        self.batch_cancel = Arc::clone(&cancel);
        self.batch_finished_flag = Arc::clone(&finished);

        let tx = self.res_tx.clone();
        std::thread::spawn(move || {
            let jobs = Arc::new(jobs);
            let cursor = Arc::new(AtomicUsize::new(0));
            let last_repaint_ms = Arc::new(AtomicU64::new(0));
            const CHUNK_SIZE: usize = 16;
            const FLUSH_THRESHOLD: usize = 64;
            const REPAINT_INTERVAL_MS: u64 = 250;

            std::thread::scope(|s| {
                for _ in 0..threads {
                    let jobs = Arc::clone(&jobs);
                    let cursor = Arc::clone(&cursor);
                    let done = Arc::clone(&done);
                    let cancel = Arc::clone(&cancel);
                    let last_repaint_ms = Arc::clone(&last_repaint_ms);
                    let tx = tx.clone();
                    let ctx = ctx.clone();

                    s.spawn(move || {
                        let mut local_batch: Vec<(NodeId, MediaMeta)> =
                            Vec::with_capacity(FLUSH_THRESHOLD);
                        loop {
                            if cancel.load(Ordering::Relaxed) {
                                break;
                            }
                            let start = cursor.fetch_add(CHUNK_SIZE, Ordering::Relaxed);
                            if start >= total {
                                break;
                            }
                            let end = (start + CHUNK_SIZE).min(total);
                            let mut processed = 0usize;
                            for job in &jobs[start..end] {
                                if cancel.load(Ordering::Relaxed) {
                                    break;
                                }
                                if let Some(meta) =
                                    probe_media_file(&job.path, &job.ext, job.file_size, false)
                                {
                                    local_batch.push((job.nid, meta));
                                }
                                processed += 1;
                            }
                            if processed > 0 {
                                done.fetch_add(processed, Ordering::Relaxed);
                            }
                            let elapsed_ms = started.elapsed().as_millis() as u64;
                            let prev_ms = last_repaint_ms.load(Ordering::Relaxed);
                            let should_repaint = elapsed_ms.saturating_sub(prev_ms)
                                >= REPAINT_INTERVAL_MS
                                && last_repaint_ms
                                    .compare_exchange(
                                        prev_ms,
                                        elapsed_ms,
                                        Ordering::Relaxed,
                                        Ordering::Relaxed,
                                    )
                                    .is_ok();
                            if local_batch.len() >= FLUSH_THRESHOLD
                                || (should_repaint && !local_batch.is_empty())
                            {
                                let _ = tx.send((gen, std::mem::take(&mut local_batch)));
                            }
                            if should_repaint {
                                ctx.request_repaint();
                            }
                        }
                        if !local_batch.is_empty() {
                            let _ = tx.send((gen, local_batch));
                        }
                    });
                }
            });

            finished.store(true, Ordering::Release);
            ctx.request_repaint();
        });
    }

    /// Drain ready probe result batches into `tree.media_meta`.
    /// Returns `(new_entries_inserted, batch_just_finished)`.
    pub fn poll_into(&mut self, tree: &mut ScanTree) -> (usize, bool) {
        let mut inserted = 0usize;
        while let Ok((gen, batch)) = self.res_rx.try_recv() {
            if gen != self.generation {
                continue;
            }
            for (nid, meta) in batch {
                if nid.index() < tree.len() && !tree.is_deleted(nid) {
                    tree.media_meta.insert(nid, meta);
                    inserted += 1;
                }
            }
        }
        let mut batch_done_now = false;
        if self.batch_active && self.batch_finished_flag.load(Ordering::Acquire) {
            self.batch_active = false;
            self.batch_total = 0;
            self.batch_started = None;
            batch_done_now = true;
        }
        (inserted, batch_done_now)
    }
}
