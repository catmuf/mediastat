//! Engine B — Ultra-Fast Direct NTFS Master File Table (`$MFT`) v2 scanner for Windows.
//!
//! Combines upstream WinDirStat 2.10.1 (`FinderNtfs.cpp` + PR #786 rotational LCN sorting)
//! with MediaStat's double-buffered unbuffered I/O + Rayon multi-core record parsing +
//! zero-HashMap flat-indexed arena reconstruction:
//! - Queries `$MFT::$DATA` extents with dynamic buffer growth on `ERROR_MORE_DATA`.
//! - Queries `StorageDeviceSeekPenaltyProperty`: sorts extents by physical `Lcn` ascending
//!   on rotational HDDs for a single sequential elevator sweep while computing exact record
//!   numbers from each extent's `vcn_start`.
//! - Uses `FILE_FLAG_NO_BUFFERING | FILE_FLAG_SEQUENTIAL_SCAN` with two 4 KiB page-aligned
//!   buffers (16 MiB on SSD/NVMe, 8 MiB on HDD) so disk reads overlap with Rayon parallel
//!   record parsing across all CPU cores.
//! - Merges NTFS extension records (`BaseFileRecordNumber > 0`), preserves multiple non-DOS
//!   `$FILE_NAME` hardlinks, decodes resident `$REPARSE_POINT` (WOF / CompactOS, symlinks,
//!   junctions, volume mount points, cloud placeholders), and applies full `CompiledFilters`
//!   and `WalkerPolicy` rules.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use mediastat_core::{CompiledFilters, NodeId, ScanTree, WinAttrs};

use crate::walker::{filetime_to_unix_secs, IoCancelRegistry, PauseGate, WalkerCounters, WalkerPolicy};

const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
const IO_REPARSE_TAG_WOF: u32 = 0x8000_0017;

const FILE_ATTR_READONLY: u32 = 0x0000_0001;
const FILE_ATTR_HIDDEN: u32 = 0x0000_0002;
const FILE_ATTR_SYSTEM: u32 = 0x0000_0004;
const FILE_ATTR_ARCHIVE: u32 = 0x0000_0020;
const FILE_ATTR_SPARSE: u32 = 0x0000_0200;
const FILE_ATTR_REPARSE: u32 = 0x0000_0400;
const FILE_ATTR_COMPRESSED: u32 = 0x0000_0800;
const FILE_ATTR_OFFLINE: u32 = 0x0000_1000;
const FILE_ATTR_ENCRYPTED: u32 = 0x0000_4000;
const FILE_ATTR_RECALL_ON_OPEN: u32 = 0x0004_0000;
const FILE_ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

#[derive(Debug, thiserror::Error)]
pub enum MftError {
    #[error("NTFS MFT is only available on Windows")]
    UnsupportedOs,
    #[error("Path is not the root of a local NTFS volume")]
    NotWholeVolume,
    #[error("Administrator privileges are required to read $MFT directly")]
    NotElevated,
    #[error("Failed accessing NTFS volume: {0}")]
    Io(String),
}

/// Physical-to-virtual cluster mapping for a single `$MFT::$DATA` extent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MftExtent {
    pub vcn_start: u64,
    pub lcn_start: u64,
    pub cluster_count: u64,
}

/// Sort `$MFT` extents by physical disk LCN ascending on rotational HDDs (WinDirStat PR #786
/// single-pass elevator sweep), keeping logical VCN order on SSD/NVMe.
pub(crate) fn sort_mft_extents_for_media(extents: &mut [MftExtent], is_rotational: bool) {
    if is_rotational {
        extents.sort_unstable_by_key(|e| e.lcn_start);
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MftNameEntry {
    pub parent_rec: u32,
    pub name: String,
    pub is_dos_only: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedBaseRecord {
    pub rec_num: u32,
    pub is_dir: bool,
    pub is_hidden: bool,
    pub is_system: bool,
    pub is_symlink: bool,
    pub is_junction: bool,
    pub is_mount_point: bool,
    pub is_cloud: bool,
    pub win_attrs: WinAttrs,
    pub logical_size: u64,
    pub allocated_size: u64,
    pub mtime_secs: i64,
    pub ctime_secs: i64,
    pub names: Vec<MftNameEntry>,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedExtRecord {
    pub base_rec: u32,
    pub names: Vec<MftNameEntry>,
    pub has_data: bool,
    pub logical_size: u64,
    pub allocated_size: u64,
    pub reparse_tag: u32,
    pub reparse_is_junction: bool,
    pub reparse_is_mount_point: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum ParsedMftRecord {
    Base(ParsedBaseRecord),
    Ext(ParsedExtRecord),
}

#[inline]
fn is_cloud_reparse_tag(tag: u32) -> bool {
    (tag & 0xFFFF_0FFF) == 0x9000_001A
}

/// Fast UTF-16LE decoder with single-allocation ASCII fast path.
#[inline]
fn decode_mft_utf16le(bytes: &[u8]) -> String {
    let pairs = bytes.as_chunks::<2>().0;
    if pairs.iter().all(|&[lo, hi]| hi == 0 && lo < 0x80) {
        let mut ascii = Vec::with_capacity(pairs.len());
        for &[lo, _] in pairs {
            ascii.push(lo);
        }
        // SAFETY: every pushed byte is < 0x80, therefore valid UTF-8.
        return unsafe { String::from_utf8_unchecked(ascii) };
    }
    let u16s: Vec<u16> = pairs.iter().map(|&c| u16::from_le_bytes(c)).collect();
    String::from_utf16_lossy(&u16s)
}

/// Inspect a resident `$REPARSE_POINT` payload for `IO_REPARSE_TAG_MOUNT_POINT` to distinguish
/// NTFS junctions (`\??\C:\...`) from volume mount points (`\??\Volume{guid}\`) in RAM with zero syscalls.
fn classify_mount_point_payload(payload: &[u8]) -> (bool, bool) {
    if payload.len() < 16 {
        return (true, false);
    }
    let sub_off = u16::from_le_bytes([payload[8], payload[9]]) as usize;
    let sub_len = u16::from_le_bytes([payload[10], payload[11]]) as usize;
    let start = 16 + sub_off;
    let end = (start + sub_len).min(payload.len());
    if end <= start || (end - start) < 2 {
        return (true, false);
    }
    let target = decode_mft_utf16le(&payload[start..end]).to_ascii_lowercase();
    if target.starts_with(r"\??\volume{") {
        (false, true) // volume mount point
    } else {
        (true, false) // NTFS junction
    }
}

/// Parse a single NTFS `FILE` record in place (applying USA sector fixups first).
/// Supports both base records (`BaseFileRecordSegment == 0`) and extension records (`> 0`),
/// multiple `$FILE_NAME` hardlinks, `$REPARSE_POINT` (WOF/symlinks/junctions/cloud), and full `WinAttrs`.
pub(crate) fn parse_mft_record_raw(rec: &mut [u8], rec_num: u64) -> Option<ParsedMftRecord> {
    if rec.len() < 48 || &rec[0..4] != b"FILE" || rec_num > u32::MAX as u64 {
        return None;
    }
    let flags = u16::from_le_bytes([rec[22], rec[23]]);
    if (flags & 0x0001) == 0 {
        return None; // Not in use (deleted)
    }
    let is_dir = (flags & 0x0002) != 0;

    // Apply Update Sequence Array (USA) fixup to each 512-byte sector
    let usa_off = u16::from_le_bytes([rec[4], rec[5]]) as usize;
    let usa_count = u16::from_le_bytes([rec[6], rec[7]]) as usize;
    if usa_count >= 2 && usa_off + usa_count * 2 <= rec.len() {
        let usn = [rec[usa_off], rec[usa_off + 1]];
        for s in 1..usa_count {
            let sector_end = s * 512;
            if sector_end > rec.len() {
                break;
            }
            if rec[sector_end - 2] == usn[0] && rec[sector_end - 1] == usn[1] {
                rec[sector_end - 2] = rec[usa_off + s * 2];
                rec[sector_end - 1] = rec[usa_off + s * 2 + 1];
            }
        }
    }

    let base_ref = u64::from_le_bytes(rec[32..40].try_into().ok()?) & 0x0000_FFFF_FFFF_FFFF;
    let is_extension = base_ref != 0;
    if is_extension && base_ref > u32::MAX as u64 {
        return None;
    }

    let mut attr_off = u16::from_le_bytes([rec[20], rec[21]]) as usize;
    let mut names: Vec<MftNameEntry> = Vec::new();
    let mut dos_fallback: Option<MftNameEntry> = None;
    let mut has_data = false;
    let mut logical_size = 0u64;
    let mut allocated_size = 0u64;
    let mut mtime_secs = 0i64;
    let mut ctime_secs = 0i64;
    let mut file_attrs = 0u32;
    let mut reparse_tag = 0u32;
    let mut reparse_is_junction = false;
    let mut reparse_is_mount_point = false;

    while attr_off + 16 <= rec.len() {
        let attr_type = u32::from_le_bytes(rec[attr_off..attr_off + 4].try_into().ok()?);
        if attr_type == 0xFFFF_FFFF {
            break;
        }
        let attr_len =
            u32::from_le_bytes(rec[attr_off + 4..attr_off + 8].try_into().ok()?) as usize;
        if attr_len < 16 || attr_off + attr_len > rec.len() {
            break;
        }
        let non_resident = rec[attr_off + 8] != 0;
        let name_len = rec[attr_off + 9];

        match attr_type {
            // $STANDARD_INFORMATION (0x10)
            0x10 if !non_resident && !is_extension => {
                let val_off =
                    u16::from_le_bytes([rec[attr_off + 20], rec[attr_off + 21]]) as usize;
                let p = attr_off + val_off;
                if p + 36 <= attr_off + attr_len {
                    let ctime_ft = u64::from_le_bytes(rec[p..p + 8].try_into().ok()?);
                    ctime_secs = filetime_to_unix_secs(ctime_ft);
                    let mtime_ft = u64::from_le_bytes(rec[p + 8..p + 16].try_into().ok()?);
                    mtime_secs = filetime_to_unix_secs(mtime_ft);
                    file_attrs = u32::from_le_bytes(rec[p + 32..p + 36].try_into().ok()?);
                }
            }
            // $FILE_NAME (0x30) — collect all non-DOS links (hardlinks) + 1 DOS fallback
            0x30 if !non_resident => {
                let val_off =
                    u16::from_le_bytes([rec[attr_off + 20], rec[attr_off + 21]]) as usize;
                let p = attr_off + val_off;
                if p + 66 <= attr_off + attr_len {
                    let pref = u64::from_le_bytes(rec[p..p + 8].try_into().ok()?)
                        & 0x0000_FFFF_FFFF_FFFF;
                    let fn_len = rec[p + 64] as usize;
                    let namespace = rec[p + 65];
                    let name_bytes_end = p + 66 + fn_len * 2;
                    if pref <= u32::MAX as u64
                        && fn_len > 0
                        && name_bytes_end <= attr_off + attr_len
                    {
                        let decoded = decode_mft_utf16le(&rec[p + 66..name_bytes_end]);
                        if namespace == 2 {
                            if dos_fallback.is_none() {
                                dos_fallback = Some(MftNameEntry {
                                    parent_rec: pref as u32,
                                    name: decoded,
                                    is_dos_only: true,
                                });
                            }
                        } else {
                            names.push(MftNameEntry {
                                parent_rec: pref as u32,
                                name: decoded,
                                is_dos_only: false,
                            });
                        }
                    }
                }
            }
            // $DATA (0x80) — unnamed default stream only (name_len == 0)
            0x80 if name_len == 0 && !is_dir => {
                if non_resident {
                    if attr_off + 56 <= attr_off + attr_len {
                        let lowest_vcn =
                            u64::from_le_bytes(rec[attr_off + 16..attr_off + 24].try_into().ok()?);
                        if lowest_vcn == 0 {
                            let attr_flags = u16::from_le_bytes([
                                rec[attr_off + 12],
                                rec[attr_off + 13],
                            ]);
                            let comp_unit = u16::from_le_bytes([
                                rec[attr_off + 34],
                                rec[attr_off + 35],
                            ]);
                            let alloc = u64::from_le_bytes(
                                rec[attr_off + 40..attr_off + 48].try_into().ok()?,
                            );
                            let real = u64::from_le_bytes(
                                rec[attr_off + 48..attr_off + 56].try_into().ok()?,
                            );
                            logical_size = real;
                            allocated_size = if ((attr_flags & 0x8001) != 0 || comp_unit > 0)
                                && attr_off + 72 <= attr_off + attr_len
                            {
                                u64::from_le_bytes(
                                    rec[attr_off + 64..attr_off + 72].try_into().ok()?,
                                )
                            } else {
                                alloc
                            };
                            has_data = true;
                        }
                    }
                } else if attr_off + 20 <= attr_off + attr_len {
                    let val_len =
                        u32::from_le_bytes(rec[attr_off + 16..attr_off + 20].try_into().ok()?)
                            as u64;
                    logical_size = val_len;
                    allocated_size = val_len;
                    has_data = true;
                }
            }
            // $REPARSE_POINT (0xC0) — detect WOF (CompactOS), symlinks, junctions, mount points, cloud
            0xC0 if !non_resident => {
                let val_len =
                    u32::from_le_bytes(rec[attr_off + 16..attr_off + 20].try_into().ok()?) as usize;
                let val_off =
                    u16::from_le_bytes([rec[attr_off + 20], rec[attr_off + 21]]) as usize;
                let p = attr_off + val_off;
                let end = (p + val_len).min(attr_off + attr_len);
                if p + 4 <= end {
                    reparse_tag = u32::from_le_bytes(rec[p..p + 4].try_into().ok()?);
                    if reparse_tag == IO_REPARSE_TAG_MOUNT_POINT {
                        let (is_j, is_mp) = classify_mount_point_payload(&rec[p..end]);
                        reparse_is_junction = is_j;
                        reparse_is_mount_point = is_mp;
                    }
                }
            }
            _ => {}
        }

        attr_off += attr_len;
    }

    if names.is_empty() {
        if let Some(dos) = dos_fallback {
            names.push(dos);
        }
    }

    if is_extension {
        if names.is_empty() && !has_data && reparse_tag == 0 {
            return None;
        }
        return Some(ParsedMftRecord::Ext(ParsedExtRecord {
            base_rec: base_ref as u32,
            names,
            has_data,
            logical_size,
            allocated_size,
            reparse_tag,
            reparse_is_junction,
            reparse_is_mount_point,
        }));
    }

    if reparse_tag == IO_REPARSE_TAG_WOF {
        file_attrs |= FILE_ATTR_COMPRESSED;
    }

    let is_hidden = (file_attrs & FILE_ATTR_HIDDEN) != 0;
    let is_system = (file_attrs & FILE_ATTR_SYSTEM) != 0;
    let is_reparse = (file_attrs & FILE_ATTR_REPARSE) != 0 || reparse_tag != 0;
    let is_cloud = (file_attrs
        & (FILE_ATTR_OFFLINE | FILE_ATTR_RECALL_ON_OPEN | FILE_ATTR_RECALL_ON_DATA_ACCESS))
        != 0
        || is_cloud_reparse_tag(reparse_tag);

    let mut is_symlink = reparse_tag == IO_REPARSE_TAG_SYMLINK;
    let is_junction = is_dir && reparse_is_junction;
    let is_mount_point = is_dir && reparse_is_mount_point;
    if is_reparse
        && !is_cloud
        && reparse_tag != IO_REPARSE_TAG_WOF
        && reparse_tag != IO_REPARSE_TAG_MOUNT_POINT
        && (reparse_tag != 0 || is_dir)
    {
        is_symlink = true;
    }

    let mut win_attrs = WinAttrs::empty();
    if (file_attrs & FILE_ATTR_READONLY) != 0 {
        win_attrs.insert(WinAttrs::READONLY);
    }
    if is_hidden {
        win_attrs.insert(WinAttrs::HIDDEN);
    }
    if is_system {
        win_attrs.insert(WinAttrs::SYSTEM);
    }
    if (file_attrs & FILE_ATTR_ARCHIVE) != 0 {
        win_attrs.insert(WinAttrs::ARCHIVE);
    }
    if (file_attrs & FILE_ATTR_COMPRESSED) != 0 {
        win_attrs.insert(WinAttrs::COMPRESSED);
    }
    if (file_attrs & FILE_ATTR_ENCRYPTED) != 0 {
        win_attrs.insert(WinAttrs::ENCRYPTED);
    }
    if (file_attrs & FILE_ATTR_SPARSE) != 0 {
        win_attrs.insert(WinAttrs::SPARSE);
    }
    if is_cloud {
        win_attrs.insert(WinAttrs::OFFLINE_CLOUD);
    }
    if is_reparse {
        win_attrs.insert(WinAttrs::REPARSE);
    }

    Some(ParsedMftRecord::Base(ParsedBaseRecord {
        rec_num: rec_num as u32,
        is_dir,
        is_hidden,
        is_system,
        is_symlink,
        is_junction,
        is_mount_point,
        is_cloud,
        win_attrs,
        logical_size,
        allocated_size,
        mtime_secs,
        ctime_secs,
        names,
    }))
}

#[cfg(not(windows))]
#[allow(clippy::too_many_arguments)]
pub fn try_scan_ntfs_mft(
    _tree: &mut ScanTree,
    _target_root: &Path,
    _filters: &CompiledFilters,
    _policy: WalkerPolicy,
    _counters: &Arc<WalkerCounters>,
    _cancel: &Arc<AtomicBool>,
    _pause_gate: &Arc<PauseGate>,
    _io_cancel: &Arc<IoCancelRegistry>,
) -> Result<NodeId, MftError> {
    Err(MftError::UnsupportedOs)
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub fn try_scan_ntfs_mft(
    tree: &mut ScanTree,
    target_root: &Path,
    filters: &CompiledFilters,
    policy: WalkerPolicy,
    counters: &Arc<WalkerCounters>,
    cancel: &Arc<AtomicBool>,
    pause_gate: &Arc<PauseGate>,
    io_cancel: &Arc<IoCancelRegistry>,
) -> Result<NodeId, MftError> {
    use std::alloc::{alloc_zeroed, dealloc, Layout};
    use std::ffi::OsString;
    use std::ops::{Deref, DerefMut};
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::Ordering;

    use crossbeam_channel::bounded;
    use mediastat_core::NodeFlags;
    use rayon::prelude::*;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, SetFilePointerEx, FILE_BEGIN, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_NO_BUFFERING, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_SEQUENTIAL_SCAN,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        SYNCHRONIZE,
    };
    use windows_sys::Win32::System::Ioctl::{
        FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_GET_RETRIEVAL_POINTERS, NTFS_VOLUME_DATA_BUFFER,
        STARTING_VCN_INPUT_BUFFER,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    use crate::drives::{is_process_elevated, is_rotational_drive, whole_volume_drive_letter};

    const GENERIC_READ: u32 = 0x8000_0000;
    const NTFS_ROOT_RECORD: u32 = 5;
    const PAGE_ALIGN: usize = 4096;
    const NONE_LINK: u32 = u32::MAX;

    /// 4 KiB page-aligned heap buffer required for `FILE_FLAG_NO_BUFFERING` direct volume reads.
    struct AlignedBuf {
        ptr: *mut u8,
        len: usize,
        layout: Layout,
    }

    // SAFETY: AlignedBuf exclusively owns its heap allocation.
    unsafe impl Send for AlignedBuf {}

    impl AlignedBuf {
        fn new(len: usize) -> Option<Self> {
            let aligned_len = len.div_ceil(PAGE_ALIGN) * PAGE_ALIGN;
            let layout = Layout::from_size_align(aligned_len, PAGE_ALIGN).ok()?;
            let ptr = unsafe { alloc_zeroed(layout) };
            if ptr.is_null() {
                return None;
            }
            Some(Self {
                ptr,
                len: aligned_len,
                layout,
            })
        }
    }

    impl Deref for AlignedBuf {
        type Target = [u8];
        fn deref(&self) -> &[u8] {
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }
    }

    impl DerefMut for AlignedBuf {
        fn deref_mut(&mut self) -> &mut [u8] {
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
        }
    }

    impl Drop for AlignedBuf {
        fn drop(&mut self) {
            unsafe {
                dealloc(self.ptr, self.layout);
            }
        }
    }

    /// Wrapper so the reader thread exclusively owns and closes its Windows volume `HANDLE`.
    struct OwnedHandle(HANDLE);
    // SAFETY: The handle is transferred exclusively to one reader thread and closed on drop.
    unsafe impl Send for OwnedHandle {}
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    let letter = whole_volume_drive_letter(target_root).ok_or(MftError::NotWholeVolume)?;
    if !is_process_elevated() {
        return Err(MftError::NotElevated);
    }

    let to_wide = |s: &str| -> Vec<u16> {
        OsString::from(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };

    let vol_path_w = to_wide(&format!(r"\\.\{letter}:"));
    // First query geometry with a lightweight open handle
    let info_handle = unsafe {
        CreateFileW(
            vol_path_w.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_SEQUENTIAL_SCAN,
            std::ptr::null_mut(),
        )
    };
    if info_handle == INVALID_HANDLE_VALUE {
        return Err(MftError::Io(
            "Unable to open raw volume handle (Administrator + NTFS required)".into(),
        ));
    }
    let info_guard = OwnedHandle(info_handle);

    // 1. Query NTFS volume geometry
    let mut vol_data: NTFS_VOLUME_DATA_BUFFER = unsafe { std::mem::zeroed() };
    let mut bytes_ret = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            info_guard.0,
            FSCTL_GET_NTFS_VOLUME_DATA,
            std::ptr::null(),
            0,
            (&mut vol_data as *mut NTFS_VOLUME_DATA_BUFFER).cast(),
            std::mem::size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
            &mut bytes_ret,
            std::ptr::null_mut(),
        ) != 0
    };
    if !ok || vol_data.BytesPerFileRecordSegment == 0 || vol_data.BytesPerCluster == 0 {
        return Err(MftError::Io(
            "Volume is not valid NTFS or FSCTL_GET_NTFS_VOLUME_DATA failed".into(),
        ));
    }

    let record_size = vol_data.BytesPerFileRecordSegment as usize;
    let cluster_size = vol_data.BytesPerCluster as u64;
    let mft_valid_len = vol_data.MftValidDataLength as u64;
    let total_records = (mft_valid_len / record_size as u64) as usize;
    if total_records == 0 || !(512..=16384).contains(&record_size) {
        return Err(MftError::Io("Invalid NTFS MFT geometry".into()));
    }

    // Prefer FILE_FLAG_NO_BUFFERING when cluster_size is page-aligned (4 KiB+), falling back cleanly
    let vol_handle = if cluster_size >= PAGE_ALIGN as u64 && cluster_size.is_multiple_of(PAGE_ALIGN as u64) {
        let h_unbuf = unsafe {
            CreateFileW(
                vol_path_w.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_NO_BUFFERING | FILE_FLAG_SEQUENTIAL_SCAN,
                std::ptr::null_mut(),
            )
        };
        if h_unbuf != INVALID_HANDLE_VALUE {
            drop(info_guard);
            OwnedHandle(h_unbuf)
        } else {
            info_guard
        }
    } else {
        info_guard
    };

    // 2. Discover MFT extents & sort by physical LCN ascending on rotational HDDs (WinDirStat PR #786)
    let rotational = is_rotational_drive(letter);
    let mut extents = query_mft_extents(letter, &vol_data, &to_wide);
    sort_mft_extents_for_media(&mut extents, rotational);

    // 3. Double-buffered reader thread (16 MiB SSD / 8 MiB HDD) overlapping I/O with Rayon parsing
    let raw_chunk_bytes = if rotational {
        8 * 1024 * 1024
    } else {
        16 * 1024 * 1024
    };
    let chunk_records = (raw_chunk_bytes / record_size).max(PAGE_ALIGN / record_size).max(1);
    let buf_bytes = (chunk_records * record_size).div_ceil(PAGE_ALIGN) * PAGE_ALIGN;

    struct MftChunk {
        buf: AlignedBuf,
        valid_bytes: usize,
        base_rec_num: u64,
    }

    let (empty_tx, empty_rx) = bounded::<AlignedBuf>(2);
    let (full_tx, full_rx) = bounded::<MftChunk>(2);
    for _ in 0..2 {
        let b = AlignedBuf::new(buf_bytes)
            .ok_or_else(|| MftError::Io("Failed to allocate 4 KiB aligned MFT I/O buffer".into()))?;
        let _ = empty_tx.send(b);
    }

    let cancel_reader = Arc::clone(cancel);
    let pause_reader = Arc::clone(pause_gate);
    let io_cancel_reader = Arc::clone(io_cancel);
    let reader_handle = std::thread::spawn(move || {
        let _io_guard = io_cancel_reader.register_current_thread();
        let vol = vol_handle;
        let mut spare_buf: Option<AlignedBuf> = None;

        for ext in extents {
            if cancel_reader.load(Ordering::Relaxed) {
                break;
            }
            let extent_vcn_byte_start = ext.vcn_start.saturating_mul(cluster_size);
            if extent_vcn_byte_start >= mft_valid_len {
                continue;
            }
            let extent_byte_len = ext.cluster_count.saturating_mul(cluster_size);
            let max_valid_in_extent = extent_byte_len
                .min(mft_valid_len.saturating_sub(extent_vcn_byte_start));
            let mut extent_pos = 0u64;
            let physical_base = ext.lcn_start.saturating_mul(cluster_size);

            while extent_pos < max_valid_in_extent && !cancel_reader.load(Ordering::Relaxed) {
                pause_reader.wait_if_paused(&cancel_reader);
                if cancel_reader.load(Ordering::Relaxed) {
                    break;
                }
                let mut buf = if let Some(b) = spare_buf.take() {
                    b
                } else {
                    match empty_rx.recv() {
                        Ok(b) => b,
                        Err(_) => return,
                    }
                };

                let remaining_valid = (max_valid_in_extent - extent_pos) as usize;
                let remaining_extent = (extent_byte_len - extent_pos) as usize;
                let want = remaining_valid.min(buf.len());
                // Round up to PAGE_ALIGN within the physical extent so NO_BUFFERING reads stay sector-aligned
                let read_len = want
                    .div_ceil(PAGE_ALIGN)
                    .saturating_mul(PAGE_ALIGN)
                    .min(remaining_extent)
                    .min(buf.len());
                if read_len < record_size {
                    spare_buf = Some(buf);
                    break;
                }

                let seek_offset = physical_base.saturating_add(extent_pos);
                let mut new_pos = 0i64;
                let seek_ok = unsafe {
                    SetFilePointerEx(vol.0, seek_offset as i64, &mut new_pos, FILE_BEGIN) != 0
                };
                if !seek_ok {
                    return;
                }

                let mut read_bytes = 0u32;
                let read_ok = unsafe {
                    ReadFile(
                        vol.0,
                        buf.as_mut_ptr(),
                        read_len as u32,
                        &mut read_bytes,
                        std::ptr::null_mut(),
                    ) != 0
                };
                if !read_ok || read_bytes == 0 {
                    spare_buf = Some(buf);
                    break;
                }

                let valid_bytes = ((read_bytes as usize).min(remaining_valid) / record_size)
                    * record_size;
                let base_rec_num = (extent_vcn_byte_start + extent_pos) / record_size as u64;
                extent_pos += read_bytes as u64;

                if valid_bytes > 0 {
                    if full_tx
                        .send(MftChunk {
                            buf,
                            valid_bytes,
                            base_rec_num,
                        })
                        .is_err()
                    {
                        return;
                    }
                } else {
                    spare_buf = Some(buf);
                }
            }
        }
    });

    // 4. Compact flat-indexed SoA storage (zero AHashMap per record!)
    #[derive(Clone, Default)]
    struct MftBaseSlot {
        in_use: bool,
        is_dir: bool,
        is_hidden: bool,
        is_system: bool,
        is_symlink: bool,
        is_junction: bool,
        is_mount_point: bool,
        is_cloud: bool,
        has_non_dos_name: bool,
        win_attrs: WinAttrs,
        logical_size: u64,
        allocated_size: u64,
        mtime_secs: i64,
        ctime_secs: i64,
    }

    struct MftLink {
        parent_rec: u32,
        child_rec: u32,
        name_off: u32,
        name_len: u16,
        is_dos_only: bool,
        next_sibling: u32,
    }

    let mut slots: Vec<MftBaseSlot> = vec![MftBaseSlot::default(); total_records + 1];
    let mut name_arena: Vec<u8> = Vec::with_capacity(total_records.saturating_mul(16));
    let mut links: Vec<MftLink> = Vec::with_capacity(total_records / 2 + 64);
    let mut ext_records: Vec<ParsedExtRecord> = Vec::new();
    let mut valid_base_count = 0usize;

    while let Ok(mut chunk) = full_rx.recv() {
        let valid_bytes = chunk.valid_bytes;
        let base_rec = chunk.base_rec_num;

        // Parse entire 8-16 MiB chunk across all CPU cores using Rayon!
        let parsed: Vec<ParsedMftRecord> = chunk.buf[..valid_bytes]
            .par_chunks_mut(record_size)
            .enumerate()
            .filter_map(|(idx, slice)| parse_mft_record_raw(slice, base_rec + idx as u64))
            .collect();

        // Recycle buffer immediately so reader thread starts fetching chunk N+1 in parallel!
        let _ = empty_tx.send(chunk.buf);

        let mut batch_files = 0u64;
        let mut batch_dirs = 0u64;
        let mut batch_bytes = 0u64;

        for item in parsed {
            match item {
                ParsedMftRecord::Base(base) => {
                    valid_base_count += 1;
                    let idx = base.rec_num as usize;
                    if idx >= slots.len() {
                        slots.resize(idx + 1, MftBaseSlot::default());
                    }
                    if base.is_dir {
                        batch_dirs += 1;
                    } else {
                        batch_files += 1;
                        batch_bytes += base.logical_size;
                    }
                    let mut has_non_dos = false;
                    for ne in base.names {
                        if !ne.is_dos_only {
                            has_non_dos = true;
                        }
                        if ne.name.len() <= u16::MAX as usize
                            && name_arena.len() + ne.name.len() <= u32::MAX as usize
                        {
                            let off = name_arena.len() as u32;
                            name_arena.extend_from_slice(ne.name.as_bytes());
                            links.push(MftLink {
                                parent_rec: ne.parent_rec,
                                child_rec: base.rec_num,
                                name_off: off,
                                name_len: ne.name.len() as u16,
                                is_dos_only: ne.is_dos_only,
                                next_sibling: NONE_LINK,
                            });
                        }
                    }
                    slots[idx] = MftBaseSlot {
                        in_use: true,
                        is_dir: base.is_dir,
                        is_hidden: base.is_hidden,
                        is_system: base.is_system,
                        is_symlink: base.is_symlink,
                        is_junction: base.is_junction,
                        is_mount_point: base.is_mount_point,
                        is_cloud: base.is_cloud,
                        has_non_dos_name: has_non_dos,
                        win_attrs: base.win_attrs,
                        logical_size: base.logical_size,
                        allocated_size: base.allocated_size,
                        mtime_secs: base.mtime_secs,
                        ctime_secs: base.ctime_secs,
                    };
                }
                ParsedMftRecord::Ext(ext) => {
                    ext_records.push(ext);
                }
            }
        }

        if batch_files > 0 {
            counters
                .files_scanned
                .fetch_add(batch_files, Ordering::Relaxed);
        }
        if batch_dirs > 0 {
            counters
                .dirs_scanned
                .fetch_add(batch_dirs, Ordering::Relaxed);
        }
        if batch_bytes > 0 {
            counters
                .bytes_scanned
                .fetch_add(batch_bytes, Ordering::Relaxed);
        }
    }

    drop(empty_tx);
    let _ = reader_handle.join();

    if valid_base_count == 0 {
        return Err(MftError::Io("No valid NTFS MFT records extracted".into()));
    }

    // 5. Merge extension records into their base slots (extra hardlink names, overflow $DATA, $REPARSE_POINT)
    for ext in ext_records {
        let base_idx = ext.base_rec as usize;
        let Some(slot) = slots.get_mut(base_idx) else {
            continue;
        };
        if !slot.in_use {
            continue;
        }
        if ext.has_data && !slot.is_dir && slot.logical_size == 0 {
            slot.logical_size = ext.logical_size;
            slot.allocated_size = ext.allocated_size;
        }
        if ext.reparse_tag != 0 {
            slot.win_attrs.insert(WinAttrs::REPARSE);
            if ext.reparse_tag == IO_REPARSE_TAG_WOF {
                slot.win_attrs.insert(WinAttrs::COMPRESSED);
            } else if is_cloud_reparse_tag(ext.reparse_tag) {
                slot.is_cloud = true;
                slot.win_attrs.insert(WinAttrs::OFFLINE_CLOUD);
            } else if ext.reparse_tag == IO_REPARSE_TAG_SYMLINK {
                slot.is_symlink = true;
            } else if ext.reparse_tag == IO_REPARSE_TAG_MOUNT_POINT && slot.is_dir {
                slot.is_junction = ext.reparse_is_junction;
                slot.is_mount_point = ext.reparse_is_mount_point;
            }
        }
        for ne in ext.names {
            if !ne.is_dos_only {
                slot.has_non_dos_name = true;
            }
            if ne.name.len() <= u16::MAX as usize
                && name_arena.len() + ne.name.len() <= u32::MAX as usize
            {
                let off = name_arena.len() as u32;
                name_arena.extend_from_slice(ne.name.as_bytes());
                links.push(MftLink {
                    parent_rec: ne.parent_rec,
                    child_rec: ext.base_rec,
                    name_off: off,
                    name_len: ne.name.len() as u16,
                    is_dos_only: ne.is_dos_only,
                    next_sibling: NONE_LINK,
                });
            }
        }
    }

    // 6. Build flat linked-list adjacency index (`first_child[parent_rec]` -> `links` chain)
    let mut first_child = vec![NONE_LINK; slots.len()];
    for (link_idx, link) in links.iter_mut().enumerate() {
        let child_rec = link.child_rec;
        let parent_rec = link.parent_rec;
        // Skip NTFS internal metafiles (records 0..16) and self-loops
        if child_rec < 16 || child_rec == parent_rec {
            continue;
        }
        let Some(child_slot) = slots.get(child_rec as usize) else {
            continue;
        };
        if !child_slot.in_use {
            continue;
        }
        if link.is_dos_only && child_slot.has_non_dos_name {
            continue;
        }
        let name_start = link.name_off as usize;
        if parent_rec == NTFS_ROOT_RECORD
            && name_arena.get(name_start).copied() == Some(b'$')
        {
            continue;
        }
        if (parent_rec as usize) < first_child.len() {
            link.next_sibling = first_child[parent_rec as usize];
            first_child[parent_rec as usize] = link_idx as u32;
        }
    }

    // 7. Reconstruct ScanTree via iterative DFS from NTFS root record 5 (`\`)
    let root_id = tree.add_root_target(target_root);
    let root_prefix = target_root
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_string();
    let need_dir_paths = filters.has_dir_filters() || filters.has_file_path_filters();
    let has_dir_filters = filters.has_dir_filters();
    let has_file_filters = filters.has_any_file_filters();
    let has_file_path_filters = filters.has_file_path_filters();

    let mut stack: Vec<(u32, NodeId, usize, Option<String>)> = Vec::with_capacity(4096);
    stack.push((
        NTFS_ROOT_RECORD,
        root_id,
        root_prefix.len(),
        if need_dir_paths {
            Some(root_prefix.clone())
        } else {
            None
        },
    ));
    let mut full_path_scratch = String::with_capacity(512);

    while let Some((mft_parent, tree_parent, parent_path_len, parent_path_opt)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let mut cur_link = first_child
            .get(mft_parent as usize)
            .copied()
            .unwrap_or(NONE_LINK);
        while cur_link != NONE_LINK {
            let link = &links[cur_link as usize];
            cur_link = link.next_sibling;
            let child_rec = link.child_rec;
            let slot = &slots[child_rec as usize];

            // Apply WalkerPolicy attribute/reparse exclusions
            let policy_excluded = (policy.exclude_hidden && slot.is_hidden)
                || (policy.exclude_protected_system && slot.is_hidden && slot.is_system)
                || (!slot.is_dir && slot.is_symlink && policy.exclude_symlinks_file);
            if policy_excluded {
                continue;
            }

            let name_start = link.name_off as usize;
            let name_end = name_start + link.name_len as usize;
            let Ok(name) = std::str::from_utf8(&name_arena[name_start..name_end]) else {
                continue;
            };

            let excluded = if slot.is_dir {
                if has_dir_filters {
                    if let Some(ref ppath) = parent_path_opt {
                        full_path_scratch.clear();
                        full_path_scratch.push_str(ppath);
                        full_path_scratch.push('\\');
                        full_path_scratch.push_str(name);
                        filters.is_dir_excluded(name, &full_path_scratch)
                    } else {
                        filters.is_dir_excluded(name, "")
                    }
                } else {
                    false
                }
            } else if !has_file_filters {
                false
            } else if has_file_path_filters {
                if let Some(ref ppath) = parent_path_opt {
                    full_path_scratch.clear();
                    full_path_scratch.push_str(ppath);
                    full_path_scratch.push('\\');
                    full_path_scratch.push_str(name);
                    filters.is_file_excluded(
                        name,
                        &full_path_scratch,
                        slot.logical_size,
                        slot.mtime_secs,
                        slot.ctime_secs,
                    )
                } else {
                    filters.is_file_excluded(
                        name,
                        "",
                        slot.logical_size,
                        slot.mtime_secs,
                        slot.ctime_secs,
                    )
                }
            } else {
                filters.is_file_excluded(
                    name,
                    "",
                    slot.logical_size,
                    slot.mtime_secs,
                    slot.ctime_secs,
                )
            };
            if excluded {
                continue;
            }

            let mut flags = NodeFlags::empty();
            if slot.is_dir {
                flags.insert(NodeFlags::IS_DIR);
            }
            if slot.is_symlink {
                flags.insert(NodeFlags::IS_SYMLINK);
            }
            if slot.is_junction {
                flags.insert(NodeFlags::IS_JUNCTION);
            }
            if slot.is_mount_point {
                flags.insert(NodeFlags::IS_MOUNT_POINT);
            }
            if slot.is_hidden {
                flags.insert(NodeFlags::IS_HIDDEN);
            }

            let child_path_len = parent_path_len + 1 + name.len();
            if child_path_len > 260 {
                flags.insert(NodeFlags::IS_LONG_PATH);
            }

            let alloc = if slot.is_dir || slot.is_cloud {
                0
            } else {
                slot.allocated_size
            };

            let child_id = tree.add_child_full_with_ctime(
                tree_parent,
                name,
                flags,
                slot.win_attrs,
                if slot.is_dir { 0 } else { slot.logical_size },
                alloc,
                if slot.is_dir { 0 } else { child_rec as u64 },
                slot.mtime_secs,
                slot.ctime_secs,
            );

            let skip_descend = (slot.is_symlink && policy.exclude_symlinks_dir)
                || (slot.is_junction && policy.exclude_junctions)
                || (slot.is_mount_point && policy.exclude_mount_points);
            if slot.is_dir && !skip_descend {
                let child_path_opt = parent_path_opt.as_ref().map(|pp| format!(r"{pp}\{name}"));
                stack.push((child_rec, child_id, child_path_len, child_path_opt));
            }
        }
    }

    return Ok(root_id);

    /// Query `$MFT::$DATA` cluster extents via `FSCTL_GET_RETRIEVAL_POINTERS` with dynamic
    /// buffer growth on `ERROR_MORE_DATA` / `ERROR_INSUFFICIENT_BUFFER` (WinDirStat 2.10.1 parity).
    fn query_mft_extents(
        letter: char,
        vol_data: &NTFS_VOLUME_DATA_BUFFER,
        to_wide: &dyn Fn(&str) -> Vec<u16>,
    ) -> Vec<MftExtent> {
        let mft_stream = to_wide(&format!(r"\\.\{letter}:\$MFT::$DATA"));
        let mut h = unsafe {
            CreateFileW(
                mft_stream.as_ptr(),
                FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_NO_BUFFERING,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            let mft_path = to_wide(&format!(r"\\.\{letter}:\$MFT"));
            h = unsafe {
                CreateFileW(
                    mft_path.as_ptr(),
                    GENERIC_READ,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    std::ptr::null_mut(),
                )
            };
        }

        if h != INVALID_HANDLE_VALUE {
            let mut extents = Vec::new();
            let mut start_vcn = 0i64;
            let mut out_buf = vec![0u8; 64 * 1024];
            loop {
                let input = STARTING_VCN_INPUT_BUFFER {
                    StartingVcn: start_vcn,
                };
                let mut ret = 0u32;
                let ok = unsafe {
                    DeviceIoControl(
                        h,
                        FSCTL_GET_RETRIEVAL_POINTERS,
                        (&input as *const STARTING_VCN_INPUT_BUFFER).cast(),
                        std::mem::size_of::<STARTING_VCN_INPUT_BUFFER>() as u32,
                        out_buf.as_mut_ptr().cast(),
                        out_buf.len() as u32,
                        &mut ret,
                        std::ptr::null_mut(),
                    ) != 0
                };
                let last_err = if ok { 0 } else { unsafe { GetLastError() } };

                if !ok && ret < 32 {
                    if (last_err == ERROR_MORE_DATA || last_err == ERROR_INSUFFICIENT_BUFFER)
                        && out_buf.len() < 8 * 1024 * 1024
                    {
                        out_buf.resize(out_buf.len() * 2, 0);
                        continue;
                    }
                    break;
                }
                if ret < 32 {
                    break;
                }

                let extent_count =
                    u32::from_le_bytes([out_buf[0], out_buf[1], out_buf[2], out_buf[3]]) as usize;
                let mut prev_vcn = i64::from_le_bytes([
                    out_buf[8],
                    out_buf[9],
                    out_buf[10],
                    out_buf[11],
                    out_buf[12],
                    out_buf[13],
                    out_buf[14],
                    out_buf[15],
                ]);
                for i in 0..extent_count {
                    let off = 16 + i * 16;
                    if off + 16 > out_buf.len() {
                        break;
                    }
                    let next_vcn = i64::from_le_bytes(out_buf[off..off + 8].try_into().unwrap());
                    let lcn = i64::from_le_bytes(out_buf[off + 8..off + 16].try_into().unwrap());
                    let len = (next_vcn - prev_vcn).max(0) as u64;
                    if lcn >= 0 && len > 0 {
                        extents.push(MftExtent {
                            vcn_start: prev_vcn.max(0) as u64,
                            lcn_start: lcn as u64,
                            cluster_count: len,
                        });
                    }
                    prev_vcn = next_vcn;
                }
                if ok || last_err != ERROR_MORE_DATA || prev_vcn <= start_vcn {
                    break;
                }
                start_vcn = prev_vcn;
            }
            unsafe {
                CloseHandle(h);
            }
            if !extents.is_empty() {
                return extents;
            }
        }

        // Contiguous fallback from MftStartLcn
        let clusters =
            (vol_data.MftValidDataLength as u64).div_ceil(vol_data.BytesPerCluster as u64);
        vec![MftExtent {
            vcn_start: 0,
            lcn_start: vol_data.MftStartLcn as u64,
            cluster_count: clusters,
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_mft_record(
        base_ref: u64,
        flags: u16,
        attrs_payload: &[u8],
    ) -> Vec<u8> {
        let mut rec = vec![0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        // USA offset = 48, count = 3 (USN + 2 sectors of 512 bytes)
        rec[4..6].copy_from_slice(&48u16.to_le_bytes());
        rec[6..8].copy_from_slice(&3u16.to_le_bytes());
        // First attribute offset = 56
        rec[20..22].copy_from_slice(&56u16.to_le_bytes());
        rec[22..24].copy_from_slice(&flags.to_le_bytes());
        rec[32..40].copy_from_slice(&base_ref.to_le_bytes());

        // Copy attributes starting at 56 and terminate with 0xFFFF_FFFF
        rec[56..56 + attrs_payload.len()].copy_from_slice(attrs_payload);
        let end_off = 56 + attrs_payload.len();
        rec[end_off..end_off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());

        // Write synthetic USN fixup so parse_mft_record_raw exercises USA restoration
        let usn = [0x34u8, 0x12u8];
        let s1 = [rec[510], rec[511]];
        let s2 = [rec[1022], rec[1023]];
        rec[48..50].copy_from_slice(&usn);
        rec[50..52].copy_from_slice(&s1);
        rec[52..54].copy_from_slice(&s2);
        rec[510..512].copy_from_slice(&usn);
        rec[1022..1024].copy_from_slice(&usn);
        rec
    }

    fn make_resident_attr(attr_type: u32, value: &[u8]) -> Vec<u8> {
        let val_off = 24usize;
        let total_len = (val_off + value.len()).div_ceil(8) * 8;
        let mut buf = vec![0u8; total_len];
        buf[0..4].copy_from_slice(&attr_type.to_le_bytes());
        buf[4..8].copy_from_slice(&(total_len as u32).to_le_bytes());
        buf[8] = 0; // resident
        buf[9] = 0; // unnamed
        buf[16..20].copy_from_slice(&(value.len() as u32).to_le_bytes());
        buf[20..22].copy_from_slice(&(val_off as u16).to_le_bytes());
        buf[val_off..val_off + value.len()].copy_from_slice(value);
        buf
    }

    fn make_filename_val(parent_rec: u64, namespace: u8, name: &str) -> Vec<u8> {
        let utf16: Vec<u16> = name.encode_utf16().collect();
        let mut val = vec![0u8; 66 + utf16.len() * 2];
        val[0..8].copy_from_slice(&parent_rec.to_le_bytes());
        val[64] = utf16.len() as u8;
        val[65] = namespace;
        for (i, ch) in utf16.into_iter().enumerate() {
            val[66 + i * 2..66 + i * 2 + 2].copy_from_slice(&ch.to_le_bytes());
        }
        val
    }

    #[test]
    fn test_mft_extents_sorted_by_lcn_and_record_parser() {
        // 1. Verify rotational HDD sorting orders extents by physical LCN ascending while preserving VCN
        let mut extents = vec![
            MftExtent {
                vcn_start: 0,
                lcn_start: 900_000,
                cluster_count: 500,
            },
            MftExtent {
                vcn_start: 500,
                lcn_start: 100_000,
                cluster_count: 1000,
            },
            MftExtent {
                vcn_start: 1500,
                lcn_start: 400_000,
                cluster_count: 250,
            },
        ];
        sort_mft_extents_for_media(&mut extents, false);
        assert_eq!(extents[0].vcn_start, 0);
        sort_mft_extents_for_media(&mut extents, true);
        assert_eq!(extents[0].lcn_start, 100_000);
        assert_eq!(extents[0].vcn_start, 500);
        assert_eq!(extents[1].lcn_start, 400_000);
        assert_eq!(extents[2].lcn_start, 900_000);

        // 2. Verify base record parsing: $STANDARD_INFO + Win32+DOS + hardlink + WOF $REPARSE_POINT + $DATA
        let mut std_info = vec![0u8; 48];
        std_info[32..36].copy_from_slice(&(FILE_ATTR_READONLY | FILE_ATTR_REPARSE).to_le_bytes());
        let mut wof_reparse = vec![0u8; 16];
        wof_reparse[0..4].copy_from_slice(&IO_REPARSE_TAG_WOF.to_le_bytes());

        let mut attrs = Vec::new();
        attrs.extend(make_resident_attr(0x10, &std_info));
        attrs.extend(make_resident_attr(0x30, &make_filename_val(5, 2, "REPORT~1.PDF")));
        attrs.extend(make_resident_attr(0x30, &make_filename_val(5, 1, "report_final.pdf")));
        attrs.extend(make_resident_attr(0x30, &make_filename_val(42, 3, "report_hardlink.pdf")));
        attrs.extend(make_resident_attr(0x80, &[1u8; 128]));
        attrs.extend(make_resident_attr(0xC0, &wof_reparse));

        let mut base_rec = build_synthetic_mft_record(0, 0x0001, &attrs);
        let parsed = parse_mft_record_raw(&mut base_rec, 123).unwrap();
        let ParsedMftRecord::Base(base) = parsed else {
            panic!("Expected Base record");
        };
        assert_eq!(base.rec_num, 123);
        assert_eq!(base.logical_size, 128);
        assert!(base.win_attrs.contains(WinAttrs::COMPRESSED));
        assert!(base.win_attrs.contains(WinAttrs::READONLY));
        // Must preserve both non-DOS hardlinks and exclude the 8.3 DOS short alias
        assert_eq!(base.names.len(), 2);
        assert_eq!(base.names[0].name, "report_final.pdf");
        assert_eq!(base.names[1].name, "report_hardlink.pdf");
        assert_eq!(base.names[1].parent_rec, 42);

        // 3. Verify extension record parsing (BaseFileRecordSegment = 123)
        let ext_attrs = make_resident_attr(0x30, &make_filename_val(99, 1, "extra_link.pdf"));
        let mut ext_rec = build_synthetic_mft_record(123, 0x0001, &ext_attrs);
        let parsed_ext = parse_mft_record_raw(&mut ext_rec, 500).unwrap();
        let ParsedMftRecord::Ext(ext) = parsed_ext else {
            panic!("Expected Ext record");
        };
        assert_eq!(ext.base_rec, 123);
        assert_eq!(ext.names.len(), 1);
        assert_eq!(ext.names[0].name, "extra_link.pdf");
        assert_eq!(ext.names[0].parent_rec, 99);
    }
}
