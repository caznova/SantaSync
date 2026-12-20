//! Real WinFsp integration: the DLL is loaded at mount time only, by absolute path
//! from `HKLM\SOFTWARE\WinFsp\InstallDir` (both registry views) via `LoadLibraryExW`
//! with `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32`. The browse
//! RPC path never touches this module. FFI layouts match winfsp `fsctl.h`/`winfsp.h`
//! (VOLUME_PARAMS 504 B, FILE_INFO 72 B, VOLUME_INFO 88 B, DIR_INFO 104 B + name).
use crate::{
    overlay::{MAX_BYTES, PAGE},
    vfs::{self, Attr, Error as VErr, Vfs},
    winfsp_abi::{DirInfo, FileInfo, VolumeInfo, VolumeParams, pack_dir_info},
};
use std::{
    ffi::c_void,
    mem::{offset_of, size_of},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_SUCCESS, FALSE, FreeLibrary, HANDLE, HLOCAL, LocalFree},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        GetSecurityDescriptorLength, GetTokenInformation, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    System::{
        LibraryLoader::{GetProcAddress, LoadLibraryExW},
        Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, REG_SZ,
            RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
        },
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

pub type NTSTATUS = i32;
const STATUS_SUCCESS: NTSTATUS = 0;
const STATUS_END_OF_FILE: NTSTATUS = 0xC000_0011u32 as i32;
const STATUS_ACCESS_DENIED: NTSTATUS = 0xC000_0022u32 as i32;
const STATUS_OBJECT_NAME_NOT_FOUND: NTSTATUS = 0xC000_0034u32 as i32;
const STATUS_OBJECT_NAME_COLLISION: NTSTATUS = 0xC000_0035u32 as i32;
const STATUS_OBJECT_PATH_NOT_FOUND: NTSTATUS = 0xC000_003Au32 as i32;
const STATUS_FILE_IS_A_DIRECTORY: NTSTATUS = 0xC000_00BAu32 as i32;
const STATUS_NOT_A_DIRECTORY: NTSTATUS = 0xC000_0103u32 as i32;
const STATUS_DIRECTORY_NOT_EMPTY: NTSTATUS = 0xC000_0101u32 as i32;
const STATUS_DISK_FULL: NTSTATUS = 0xC000_007Fu32 as i32;
const STATUS_MEDIA_WRITE_PROTECTED: NTSTATUS = 0xC000_00A2u32 as i32;
const STATUS_INVALID_PARAMETER: NTSTATUS = 0xC000_000Du32 as i32;
const STATUS_BUFFER_OVERFLOW: NTSTATUS = 0x8000_0005u32 as i32;
const STATUS_NOT_IMPLEMENTED: NTSTATUS = 0xC000_0002u32 as i32;
const STATUS_INTERNAL_ERROR: NTSTATUS = 0xC000_00E5u32 as i32;
const FSP_FSCTL_DISK_DEVICE_NAME: &[u16] = &[
    'W' as u16, 'i' as u16, 'n' as u16, 'F' as u16, 's' as u16, 'p' as u16, '.' as u16, 'D' as u16,
    'i' as u16, 's' as u16, 'k' as u16, 0,
];
const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x00000100;
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x00000800;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_DIRECTORY_FILE: u32 = 0x00000001;
const FILE_NON_DIRECTORY_FILE: u32 = 0x00000040;
const FILE_DELETE_ON_CLOSE: u32 = 0x00001000;
const FILE_WRITE_DATA: u32 = 0x00000002;
const FILE_APPEND_DATA: u32 = 0x00000004;
const DELETE_ACCESS: u32 = 0x00010000;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn status(e: VErr) -> NTSTATUS {
    match e {
        VErr::AccessDenied => STATUS_ACCESS_DENIED,
        VErr::NameCollision => STATUS_OBJECT_NAME_COLLISION,
        VErr::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        VErr::NotDirectory => STATUS_NOT_A_DIRECTORY,
        VErr::IsDirectory => STATUS_FILE_IS_A_DIRECTORY,
        VErr::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        VErr::ReadOnly => STATUS_MEDIA_WRITE_PROTECTED,
        VErr::NoSpace => STATUS_DISK_FULL,
        VErr::Inval | VErr::Other => STATUS_INVALID_PARAMETER,
    }
}

/// First two fields of `FSP_FILE_SYSTEM` (winfsp.h 64-bit layout): only `UserContext` is touched.
#[repr(C)]
struct FsHead {
    version: u16,
    _pad: [u8; 6],
    user_context: *mut c_void,
}
const _: () = assert!(size_of::<FsHead>() == 16);
const _: () = assert!(offset_of!(FsHead, user_context) == 8);

type FnGetVolumeInfo = extern "C" fn(*mut c_void, *mut VolumeInfo) -> NTSTATUS;
type FnGetSecurityByName =
    extern "C" fn(*mut c_void, *const u16, *mut u32, *mut c_void, *mut usize) -> NTSTATUS;
type FnCreate = extern "C" fn(
    *mut c_void,
    *const u16,
    u32,
    u32,
    u32,
    *mut c_void,
    u64,
    *mut *mut c_void,
    *mut FileInfo,
) -> NTSTATUS;
type FnOpen =
    extern "C" fn(*mut c_void, *const u16, u32, u32, *mut *mut c_void, *mut FileInfo) -> NTSTATUS;
type FnOverwrite = extern "C" fn(*mut c_void, *mut c_void, u32, u8, u64, *mut FileInfo) -> NTSTATUS;
type FnCleanup = extern "C" fn(*mut c_void, *mut c_void, *const u16, u32);
type FnClose = extern "C" fn(*mut c_void, *mut c_void);
type FnRead = extern "C" fn(*mut c_void, *mut c_void, *mut c_void, u64, u32, *mut u32) -> NTSTATUS;
type FnWrite = extern "C" fn(
    *mut c_void,
    *mut c_void,
    *const c_void,
    u64,
    u32,
    u8,
    u8,
    *mut u32,
    *mut FileInfo,
) -> NTSTATUS;
type FnFlush = extern "C" fn(*mut c_void, *mut c_void, *mut FileInfo) -> NTSTATUS;
type FnSetBasicInfo =
    extern "C" fn(*mut c_void, *mut c_void, u32, u64, u64, u64, u64, *mut FileInfo) -> NTSTATUS;
type FnSetFileSize = extern "C" fn(*mut c_void, *mut c_void, u64, u8, *mut FileInfo) -> NTSTATUS;
type FnCanDelete = extern "C" fn(*mut c_void, *mut c_void, *const u16) -> NTSTATUS;
type FnRename = extern "C" fn(*mut c_void, *mut c_void, *const u16, *const u16, u8) -> NTSTATUS;
type FnGetSecurity = extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut usize) -> NTSTATUS;
type FnSetSecurity = extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void) -> NTSTATUS;
type FnReadDirectory = extern "C" fn(
    *mut c_void,
    *mut c_void,
    *const u16,
    *const u16,
    *mut c_void,
    u32,
    *mut u32,
) -> NTSTATUS;

/// `FSP_FILE_SYSTEM_INTERFACE` in winfsp.h order; unused slots stay null.
#[repr(C)]
struct Interface {
    get_volume_info: Option<FnGetVolumeInfo>,
    set_volume_label: Option<extern "C" fn()>,
    get_security_by_name: Option<FnGetSecurityByName>,
    create: Option<FnCreate>,
    open: Option<FnOpen>,
    overwrite: Option<FnOverwrite>,
    cleanup: Option<FnCleanup>,
    close: Option<FnClose>,
    read: Option<FnRead>,
    write: Option<FnWrite>,
    flush: Option<FnFlush>,
    get_file_info: Option<FnFlush>,
    set_basic_info: Option<FnSetBasicInfo>,
    set_file_size: Option<FnSetFileSize>,
    can_delete: Option<FnCanDelete>,
    rename: Option<FnRename>,
    get_security: Option<FnGetSecurity>,
    set_security: Option<FnSetSecurity>,
    read_directory: Option<FnReadDirectory>,
    resolve_reparse_points: Option<extern "C" fn()>,
    get_reparse_point: Option<extern "C" fn()>,
    set_reparse_point: Option<extern "C" fn()>,
    delete_reparse_point: Option<extern "C" fn()>,
    get_stream_info: Option<extern "C" fn()>,
    get_dir_info_by_name: Option<extern "C" fn()>,
    control: Option<extern "C" fn()>,
    set_delete: Option<extern "C" fn()>,
    create_ex: Option<extern "C" fn()>,
    overwrite_ex: Option<extern "C" fn()>,
    get_ea: Option<extern "C" fn()>,
    set_ea: Option<extern "C" fn()>,
    obsolete0: Option<extern "C" fn()>,
    dispatcher_stopped: Option<extern "C" fn()>,
    reserved: [Option<extern "C" fn()>; 31],
}
const _: () = assert!(size_of::<Interface>() == 64 * size_of::<usize>());

/// WinFsp retains the raw `Interface` pointer (`FileSystem->Interface`), so it MUST be `'static`.
static INTERFACE: Interface = Interface {
    get_volume_info: Some(get_volume_info),
    set_volume_label: None,
    get_security_by_name: Some(get_security_by_name),
    create: Some(create),
    open: Some(open),
    overwrite: Some(overwrite),
    cleanup: Some(cleanup),
    close: Some(close),
    read: Some(read),
    write: Some(write),
    flush: Some(flush),
    get_file_info: Some(get_file_info),
    set_basic_info: Some(set_basic_info),
    set_file_size: Some(set_file_size),
    can_delete: Some(can_delete),
    rename: Some(rename),
    get_security: Some(get_security),
    set_security: Some(set_security),
    read_directory: Some(read_directory),
    resolve_reparse_points: None,
    get_reparse_point: None,
    set_reparse_point: None,
    delete_reparse_point: None,
    get_stream_info: None,
    get_dir_info_by_name: None,
    control: None,
    set_delete: None,
    create_ex: None,
    overwrite_ex: None,
    get_ea: None,
    set_ea: None,
    obsolete0: None,
    dispatcher_stopped: None,
    reserved: [None; 31],
};

/// The WinFsp entry points, resolved after the DLL is loaded.
struct Api {
    _module: *mut c_void,
    create: extern "C" fn(
        *const u16,
        *const VolumeParams,
        *const Interface,
        *mut *mut c_void,
    ) -> NTSTATUS,
    delete: extern "C" fn(*mut c_void),
    set_mount_point_ex: extern "C" fn(*mut c_void, *const u16, *mut c_void) -> NTSTATUS,
    remove_mount_point: extern "C" fn(*mut c_void),
    start_dispatcher: extern "C" fn(*mut c_void, u32) -> NTSTATUS,
    stop_dispatcher: extern "C" fn(*mut c_void),
    add_dir_info: extern "C" fn(*mut DirInfo, *mut c_void, u32, *mut u32) -> u8,
}

// SAFETY: `Api` holds an immutable Win32 HMODULE kept loaded for the process lifetime and
// thread-safe WinFsp DLL function pointers.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

static API: OnceLock<Api> = OnceLock::new();
static API_INIT: Mutex<()> = Mutex::new(());

fn load_api() -> Result<&'static Api, NTSTATUS> {
    if let Some(a) = API.get() {
        return Ok(a);
    }
    let _guard = API_INIT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(a) = API.get() {
        return Ok(a);
    }
    let api = Api::load()?;
    let _ = API.set(api);
    API.get().ok_or(STATUS_NOT_IMPLEMENTED)
}

/// Registry `InstallDir` / `SxsDir`, both 32- and 64-bit views of `HKLM\SOFTWARE\WinFsp`.
fn install_dirs() -> Vec<String> {
    let mut dirs = Vec::new();
    for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
        unsafe {
            let key_path = wide(r"SOFTWARE\WinFsp");
            let mut key: HKEY = ptr::null_mut();
            if RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                key_path.as_ptr(),
                0,
                KEY_READ | view,
                &mut key,
            ) != ERROR_SUCCESS
            {
                continue;
            }
            for name in ["InstallDir", "SxsDir"] {
                let value = wide(name);
                let mut buf = [0u16; 512];
                let mut len = (buf.len() * 2) as u32;
                let mut kind = 0u32;
                let r = RegQueryValueExW(
                    key,
                    value.as_ptr(),
                    ptr::null_mut(),
                    &mut kind,
                    buf.as_mut_ptr() as *mut u8,
                    &mut len,
                );
                if r == ERROR_SUCCESS && kind == REG_SZ && len >= 2 {
                    let units = (len as usize / 2).min(buf.len());
                    let slice = &buf[..units];
                    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                    if end > 0 {
                        let dir = String::from_utf16_lossy(&slice[..end]);
                        if !dirs.contains(&dir) {
                            dirs.push(dir);
                        }
                    }
                }
            }
            RegCloseKey(key);
        }
    }
    dirs
}

impl Api {
    /// Load `winfsp-*.dll` from the HKLM `WinFsp` registry directory only. No bare `LoadLibraryW`
    /// fallback and no PATH/CWD search: `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR |
    /// LOAD_LIBRARY_SEARCH_SYSTEM32` restricts dependencies to the DLL's own dir
    /// and system32.
    fn load() -> Result<Self, NTSTATUS> {
        let dirs = install_dirs();
        if dirs.is_empty() {
            return Err(STATUS_NOT_IMPLEMENTED);
        }
        let mut any_valid_path = false;
        let mut module: *mut c_void = ptr::null_mut();
        for dir in &dirs {
            let Some(dll) = vfs::winfsp_dll(dir) else {
                continue;
            };
            any_valid_path = true;
            let path = wide(&dll);
            module = unsafe {
                LoadLibraryExW(
                    path.as_ptr(),
                    ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if !module.is_null() {
                break;
            }
        }
        if !any_valid_path {
            return Err(STATUS_INVALID_PARAMETER);
        }
        unsafe {
            if module.is_null() {
                return Err(STATUS_NOT_IMPLEMENTED);
            }
            let sym = |name: &[u8]| -> *mut c_void {
                GetProcAddress(module, name.as_ptr())
                    .map_or(ptr::null_mut(), |f| f as usize as *mut c_void)
            };
            let (
                create,
                delete,
                set_mount_point_ex,
                remove_mount_point,
                start_dispatcher,
                stop_dispatcher,
                add_dir_info,
            ) = (
                sym(b"FspFileSystemCreate\0"),
                sym(b"FspFileSystemDelete\0"),
                sym(b"FspFileSystemSetMountPointEx\0"),
                sym(b"FspFileSystemRemoveMountPoint\0"),
                sym(b"FspFileSystemStartDispatcher\0"),
                sym(b"FspFileSystemStopDispatcher\0"),
                sym(b"FspFileSystemAddDirInfo\0"),
            );
            if [
                create,
                delete,
                set_mount_point_ex,
                remove_mount_point,
                start_dispatcher,
                stop_dispatcher,
                add_dir_info,
            ]
            .iter()
            .any(|p| p.is_null())
            {
                FreeLibrary(module);
                return Err(STATUS_NOT_IMPLEMENTED);
            }
            Ok(Self {
                _module: module,
                create: std::mem::transmute(create),
                delete: std::mem::transmute(delete),
                set_mount_point_ex: std::mem::transmute(set_mount_point_ex),
                remove_mount_point: std::mem::transmute(remove_mount_point),
                start_dispatcher: std::mem::transmute(start_dispatcher),
                stop_dispatcher: std::mem::transmute(stop_dispatcher),
                add_dir_info: std::mem::transmute(add_dir_info),
            })
        }
    }
}

/// The current user's SID as `S-1-5-...`, never logged.
fn user_sid() -> Option<Vec<u16>> {
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == FALSE {
            return None;
        }
        let mut buf = vec![0u64; 64];
        let mut need = 0u32;
        let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), 512, &mut need);
        CloseHandle(token);
        if ok == FALSE {
            return None;
        }
        let sid: PSID = (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid;
        let mut text: *mut u16 = ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut text) == FALSE {
            return None;
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let out = std::slice::from_raw_parts(text, len + 1).to_vec();
        LocalFree(text as HLOCAL);
        Some(out)
    }
}

/// Self-relative security descriptor for the current-user-only SDDL, with its size.
fn user_sd() -> Option<(*mut c_void, usize)> {
    let sid = user_sid()?;
    let sddl = wide(&vfs::sddl_user_only(&String::from_utf16_lossy(
        &sid[..sid.len().saturating_sub(1)],
    )));
    unsafe {
        let mut sd: *mut c_void = ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            ptr::null_mut(),
        ) == FALSE
            || sd.is_null()
        {
            return None;
        }
        let len = GetSecurityDescriptorLength(sd) as usize;
        Some((sd, len))
    }
}

struct Ctx {
    /// Single shared VFS instance shared with the flush thread and RPC handlers.
    vfs: Arc<Mutex<Vfs>>,
    stop: Arc<ssync_net::TransportInterrupt>,
    events: crate::events::Events,
    /// Owned `LocalAlloc` security descriptor; freed automatically on `Drop`.
    sd: *mut c_void,
    sd_len: usize,
}

impl Drop for Ctx {
    fn drop(&mut self) {
        if !self.sd.is_null() {
            unsafe {
                LocalFree(self.sd as HLOCAL);
            }
            self.sd = ptr::null_mut();
        }
    }
}

fn ctx<'a>(fs: *mut c_void) -> Option<&'a Ctx> {
    if fs.is_null() {
        return None;
    }
    unsafe {
        let head = &*(fs as *const FsHead);
        (head.user_context as *const Ctx).as_ref()
    }
}

fn lock_vfs(c: &Ctx) -> Result<MutexGuard<'_, Vfs>, NTSTATUS> {
    c.vfs.lock().map_err(|_| STATUS_INTERNAL_ERROR)
}

fn guard_status<F: FnOnce() -> NTSTATUS>(f: F) -> NTSTATUS {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(STATUS_INTERNAL_ERROR)
}

fn guard_void<F: FnOnce()>(f: F) {
    let _ = catch_unwind(AssertUnwindSafe(f));
}

fn file_name(p: *const u16) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
    Some(String::from_utf16_lossy(unsafe {
        std::slice::from_raw_parts(p, len)
    }))
}

fn resolve(vfs: &mut Vfs, path: &str) -> Result<Option<u64>, VErr> {
    let mut node = vfs::ROOT;
    for part in path
        .trim_start_matches('\\')
        .split('\\')
        .filter(|p| !p.is_empty())
    {
        match vfs.find(node, part)? {
            Some(id) => node = id,
            None => return Ok(None),
        }
    }
    Ok(Some(node))
}

/// Per-open handle context (`UserContext2` via `UmFileContextIsUserContext2`).
/// `active` tracks whether this handle still holds a count in `Overlay::open_handles`,
/// released synchronously on `Cleanup` (or on `Close` if `Cleanup` never ran).
struct Handle {
    id: u64,
    active: AtomicBool,
}

fn alloc_handle(id: u64, active: bool) -> *mut c_void {
    Box::into_raw(Box::new(Handle {
        id,
        active: AtomicBool::new(active),
    })) as *mut c_void
}

fn node_id(fctx: *mut c_void) -> Option<u64> {
    if fctx.is_null() {
        None
    } else {
        Some(unsafe { (*(fctx as *const Handle)).id })
    }
}

fn fill_info(a: Attr) -> FileInfo {
    let mtime = a.mtime_ms.saturating_add(11_644_473_600_000).max(0) as u64;
    let mtime = mtime.saturating_mul(10_000);
    FileInfo {
        file_attributes: vfs::NOT_CONTENT_INDEXED
            | if a.dir { FILE_ATTRIBUTE_DIRECTORY } else { 0 },
        file_size: a.size,
        allocation_size: a.size.div_ceil(PAGE as u64) * PAGE as u64,
        index_number: a.id,
        creation_time: mtime,
        last_access_time: mtime,
        last_write_time: mtime,
        change_time: mtime,
        ..Default::default()
    }
}

extern "C" fn get_volume_info(_fs: *mut c_void, out: *mut VolumeInfo) -> NTSTATUS {
    guard_status(|| {
        if out.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        let label = "sSync".encode_utf16().collect::<Vec<u16>>();
        let out = unsafe { &mut *out };
        out.total_size = MAX_BYTES as u64;
        out.free_size = MAX_BYTES as u64;
        out.volume_label_length = (label.len() * 2) as u16;
        out.volume_label = [0; 32];
        out.volume_label[..label.len()].copy_from_slice(&label);
        STATUS_SUCCESS
    })
}

extern "C" fn get_security_by_name(
    fs: *mut c_void,
    name: *const u16,
    attrs: *mut u32,
    sd: *mut c_void,
    sd_size: *mut usize,
) -> NTSTATUS {
    guard_status(|| {
        let Some(c) = ctx(fs) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Some(path) = file_name(name) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Ok(mut v) = lock_vfs(c) else {
            return STATUS_INTERNAL_ERROR;
        };
        let Ok(Some(id)) = resolve(&mut v, &path) else {
            return STATUS_OBJECT_NAME_NOT_FOUND;
        };
        let Ok(a) = v.getattr(id) else {
            return STATUS_OBJECT_NAME_NOT_FOUND;
        };
        if !attrs.is_null() {
            unsafe {
                *attrs =
                    vfs::NOT_CONTENT_INDEXED | if a.dir { FILE_ATTRIBUTE_DIRECTORY } else { 0 };
            }
        }
        if sd_size.is_null() {
            return STATUS_SUCCESS;
        }
        copy_sd(c, sd, sd_size)
    })
}

fn copy_sd(c: &Ctx, sd: *mut c_void, sd_size: *mut usize) -> NTSTATUS {
    if sd_size.is_null() {
        return STATUS_SUCCESS;
    }
    unsafe {
        if *sd_size < c.sd_len {
            *sd_size = c.sd_len;
            return STATUS_BUFFER_OVERFLOW;
        }
        *sd_size = c.sd_len;
        if !sd.is_null() {
            ptr::copy_nonoverlapping(c.sd as *const u8, sd as *mut u8, c.sd_len);
        }
    }
    STATUS_SUCCESS
}

extern "C" fn create(
    fs: *mut c_void,
    name: *const u16,
    create_options: u32,
    granted: u32,
    _attrs: u32,
    _sd: *mut c_void,
    _allocation: u64,
    p_ctx: *mut *mut c_void,
    info: *mut FileInfo,
) -> NTSTATUS {
    guard_status(|| {
        open_like(
            fs,
            name,
            create_options,
            granted,
            p_ctx,
            info,
            Some(create_options & FILE_DIRECTORY_FILE != 0),
        )
    })
}

extern "C" fn open(
    fs: *mut c_void,
    name: *const u16,
    create_options: u32,
    granted: u32,
    p_ctx: *mut *mut c_void,
    info: *mut FileInfo,
) -> NTSTATUS {
    guard_status(|| open_like(fs, name, create_options, granted, p_ctx, info, None))
}

fn open_like(
    fs: *mut c_void,
    name: *const u16,
    create_options: u32,
    granted: u32,
    p_ctx: *mut *mut c_void,
    info: *mut FileInfo,
    create_new: Option<bool>,
) -> NTSTATUS {
    let Some(c) = ctx(fs) else {
        return STATUS_INVALID_PARAMETER;
    };
    if p_ctx.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    let Some(path) = file_name(name) else {
        return STATUS_INVALID_PARAMETER;
    };
    let Ok(mut v) = lock_vfs(c) else {
        return STATUS_INTERNAL_ERROR;
    };
    let parts: Vec<&str> = path
        .trim_start_matches('\\')
        .split('\\')
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return match create_new {
            Some(_) => STATUS_OBJECT_NAME_COLLISION,
            None => {
                if create_options & FILE_NON_DIRECTORY_FILE != 0 {
                    return STATUS_FILE_IS_A_DIRECTORY;
                }
                if create_options & FILE_DELETE_ON_CLOSE != 0 {
                    return STATUS_MEDIA_WRITE_PROTECTED;
                }
                match v.getattr(vfs::ROOT) {
                    Ok(a) => {
                        unsafe { *p_ctx = alloc_handle(vfs::ROOT, false) };
                        if !info.is_null() {
                            unsafe { *info = fill_info(a) };
                        }
                        STATUS_SUCCESS
                    }
                    Err(e) => status(e),
                }
            }
        };
    }
    let Some(&base) = parts.last() else {
        return STATUS_INVALID_PARAMETER;
    };
    let parent = if parts.len() > 1 {
        match resolve(&mut v, &parts[..parts.len() - 1].join("\\")) {
            Ok(Some(id)) => match v.getattr(id) {
                Ok(pa) if pa.dir => id,
                Ok(_) => return STATUS_NOT_A_DIRECTORY,
                Err(_) => return STATUS_OBJECT_PATH_NOT_FOUND,
            },
            _ => return STATUS_OBJECT_PATH_NOT_FOUND,
        }
    } else {
        vfs::ROOT
    };
    let r = match create_new {
        Some(dir) => v
            .create(parent, base, dir)
            .and_then(|id| v.getattr(id).map(|a| (id, a))),
        None => match v.find(parent, base) {
            Ok(Some(id)) => v.getattr(id).map(|a| (id, a)),
            Ok(None) => Err(VErr::NotFound),
            Err(e) => Err(e),
        },
    };
    match r {
        Ok((id, a)) => {
            if create_new.is_none() {
                if create_options & FILE_DIRECTORY_FILE != 0 && !a.dir {
                    return STATUS_NOT_A_DIRECTORY;
                }
                if create_options & FILE_NON_DIRECTORY_FILE != 0 && a.dir {
                    return STATUS_FILE_IS_A_DIRECTORY;
                }
                if !a.writable {
                    if create_options & FILE_DELETE_ON_CLOSE != 0 {
                        return STATUS_MEDIA_WRITE_PROTECTED;
                    }
                    if !a.dir && granted & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0 {
                        return STATUS_MEDIA_WRITE_PROTECTED;
                    }
                }
            }
            let write_intent = create_new.is_some()
                || (create_options & FILE_DELETE_ON_CLOSE != 0)
                || (granted & (FILE_WRITE_DATA | FILE_APPEND_DATA | DELETE_ACCESS) != 0);
            let tracked = match v.open_handle_mode(id, write_intent) {
                Ok(t) => t,
                Err(e) => {
                    if create_new.is_some() {
                        let _ = v.remove(id);
                    }
                    return status(e);
                }
            };
            unsafe { *p_ctx = alloc_handle(id, tracked) };
            if !info.is_null() {
                unsafe { *info = fill_info(a) };
            }
            STATUS_SUCCESS
        }
        Err(e) => status(e),
    }
}

extern "C" fn cleanup(fs: *mut c_void, fctx: *mut c_void, _name: *const u16, flags: u32) {
    guard_void(|| {
        if fctx.is_null() {
            return;
        }
        let h = unsafe { &*(fctx as *const Handle) };
        if let Some(c) = ctx(fs) {
            if let Ok(mut v) = lock_vfs(c) {
                if h.active.swap(false, Ordering::AcqRel) {
                    v.close_handle(h.id);
                }
                if flags & 0x1 != 0 {
                    // FspCleanupDelete: delete on last close.
                    let _ = v.remove(h.id);
                }
            }
        }
    });
}

extern "C" fn close(fs: *mut c_void, fctx: *mut c_void) {
    guard_void(|| {
        if fctx.is_null() {
            return;
        }
        let h = unsafe { Box::from_raw(fctx as *mut Handle) };
        if h.active.swap(false, Ordering::AcqRel) {
            if let Some(c) = ctx(fs) {
                if let Ok(mut v) = lock_vfs(c) {
                    v.close_handle(h.id);
                }
            }
        }
    });
}

extern "C" fn read(
    fs: *mut c_void,
    fctx: *mut c_void,
    buf: *mut c_void,
    offset: u64,
    length: u32,
    done: *mut u32,
) -> NTSTATUS {
    guard_status(|| {
        let Some(c) = ctx(fs) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Some(id) = node_id(fctx) else {
            return STATUS_INVALID_PARAMETER;
        };
        if done.is_null() || (length > 0 && buf.is_null()) {
            return STATUS_INVALID_PARAMETER;
        }
        let out = if length == 0 {
            &mut [][..]
        } else {
            unsafe { std::slice::from_raw_parts_mut(buf as *mut u8, length as usize) }
        };
        let result = (|| {
            let mut v = lock_vfs(c).map_err(|_| VErr::Other)?;
            let reader = match v.read_local(id, offset, out)? {
                Ok(n) => return Ok(n),
                Err(reader) => reader,
            };
            drop(v);
            Vfs::read_core(&reader, offset, out, Some(c.stop.clone()))
        })();
        match result {
            Ok(0) if length > 0 => {
                unsafe { *done = 0 };
                STATUS_END_OF_FILE
            }
            Ok(n) => {
                unsafe { *done = n as u32 };
                STATUS_SUCCESS
            }
            Err(e) => status(e),
        }
    })
}

extern "C" fn write(
    fs: *mut c_void,
    fctx: *mut c_void,
    buf: *const c_void,
    offset: u64,
    length: u32,
    write_to_end: u8,
    constrained: u8,
    done: *mut u32,
    info: *mut FileInfo,
) -> NTSTATUS {
    guard_status(|| {
        let Some(c) = ctx(fs) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Some(id) = node_id(fctx) else {
            return STATUS_INVALID_PARAMETER;
        };
        if done.is_null() || (length > 0 && buf.is_null()) {
            return STATUS_INVALID_PARAMETER;
        }
        let Ok(mut v) = lock_vfs(c) else {
            return STATUS_INTERNAL_ERROR;
        };
        let cur = match v.getattr(id) {
            Ok(a) => a,
            Err(e) => return status(e),
        };
        let (at, actual_len) = if constrained != 0 {
            if !cur.writable {
                return STATUS_MEDIA_WRITE_PROTECTED;
            }
            if cur.dir {
                return STATUS_FILE_IS_A_DIRECTORY;
            }
            if offset >= cur.size {
                unsafe {
                    *done = 0;
                    if !info.is_null() {
                        *info = fill_info(cur);
                    }
                }
                return STATUS_SUCCESS;
            }
            let clamp = (length as u64).min(cur.size - offset) as usize;
            (offset, clamp)
        } else {
            let at = if write_to_end != 0 { cur.size } else { offset };
            (at, length as usize)
        };
        let input = if actual_len == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(buf as *const u8, actual_len) }
        };
        match v.write(id, at, input).and_then(|_| v.getattr(id)) {
            Ok(a) => {
                unsafe {
                    *done = actual_len as u32;
                    if !info.is_null() {
                        *info = fill_info(a);
                    }
                }
                STATUS_SUCCESS
            }
            Err(e) => status(e),
        }
    })
}

extern "C" fn flush(fs: *mut c_void, fctx: *mut c_void, info: *mut FileInfo) -> NTSTATUS {
    guard_status(|| {
        if fctx.is_null() {
            // Whole-volume flush (`FileContext == NULL`).
            return STATUS_SUCCESS;
        }
        get_file_info(fs, fctx, info)
    })
}

extern "C" fn get_file_info(fs: *mut c_void, fctx: *mut c_void, info: *mut FileInfo) -> NTSTATUS {
    guard_status(|| {
        let Some(c) = ctx(fs) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Some(id) = node_id(fctx) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Ok(mut v) = lock_vfs(c) else {
            return STATUS_INTERNAL_ERROR;
        };
        match v.getattr(id) {
            Ok(a) => {
                if !info.is_null() {
                    unsafe { *info = fill_info(a) };
                }
                STATUS_SUCCESS
            }
            Err(e) => status(e),
        }
    })
}

extern "C" fn set_basic_info(
    fs: *mut c_void,
    fctx: *mut c_void,
    _attrs: u32,
    _c: u64,
    _a: u64,
    _w: u64,
    _ch: u64,
    info: *mut FileInfo,
) -> NTSTATUS {
    // Times and attributes are not persisted; report the node unchanged.
    get_file_info(fs, fctx, info)
}

extern "C" fn set_file_size(
    fs: *mut c_void,
    fctx: *mut c_void,
    size: u64,
    set_alloc: u8,
    info: *mut FileInfo,
) -> NTSTATUS {
    guard_status(|| {
        let Some(c) = ctx(fs) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Some(id) = node_id(fctx) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Ok(mut v) = lock_vfs(c) else {
            return STATUS_INTERNAL_ERROR;
        };
        let r = if set_alloc != 0 {
            match v.getattr(id) {
                Ok(a) if a.dir => Err(VErr::IsDirectory),
                Ok(a) if !a.writable => Err(VErr::ReadOnly),
                Ok(a) if size < a.size => v.truncate(id, size),
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            }
        } else {
            v.truncate(id, size)
        };
        match r.and_then(|_| v.getattr(id)) {
            Ok(a) => {
                if !info.is_null() {
                    unsafe { *info = fill_info(a) };
                }
                STATUS_SUCCESS
            }
            Err(e) => status(e),
        }
    })
}

extern "C" fn can_delete(fs: *mut c_void, fctx: *mut c_void, _name: *const u16) -> NTSTATUS {
    guard_status(|| {
        let Some(c) = ctx(fs) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Some(id) = node_id(fctx) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Ok(mut v) = lock_vfs(c) else {
            return STATUS_INTERNAL_ERROR;
        };
        let r = v.getattr(id).and_then(|a| {
            if a.dir && !v.readdir(id, None)?.is_empty() {
                Err(VErr::NotEmpty)
            } else {
                Ok(a)
            }
        });
        match r {
            Ok(a) if a.writable => STATUS_SUCCESS,
            Ok(_) => STATUS_MEDIA_WRITE_PROTECTED,
            Err(e) => status(e),
        }
    })
}

extern "C" fn rename(
    fs: *mut c_void,
    fctx: *mut c_void,
    _name: *const u16,
    new_name: *const u16,
    replace: u8,
) -> NTSTATUS {
    guard_status(|| {
        let Some(c) = ctx(fs) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Some(id) = node_id(fctx) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Some(path) = file_name(new_name) else {
            return STATUS_INVALID_PARAMETER;
        };
        if c.events.read_only() {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        let mut v = match lock_vfs(c) {
            Ok(v) => v,
            Err(st) => return st,
        };
        if v.is_publishing_dir(id) {
            // Wait briefly for the in-flight background directory publish to settle so
            // Explorer's inline "New folder" rename seamlessly hits the committed rename path.
            let lane = v.flush_lane.clone();
            drop(v);
            let _settled = lane.lock();
            drop(_settled);
            v = match lock_vfs(c) {
                Ok(v) => v,
                Err(st) => return st,
            };
        }
        let parts: Vec<&str> = path
            .trim_start_matches('\\')
            .split('\\')
            .filter(|p| !p.is_empty())
            .collect();
        let Some((&base, dirs)) = parts.split_last() else {
            return STATUS_INVALID_PARAMETER;
        };
        let parent = if dirs.is_empty() {
            vfs::ROOT
        } else {
            match resolve(&mut v, &dirs.join("\\")) {
                Ok(Some(pid)) => pid,
                _ => return STATUS_OBJECT_PATH_NOT_FOUND,
            }
        };
        let was_committed = v.committed_head_seq(id).is_some();
        match v.rename(id, parent, base, replace != 0) {
            Ok(()) => {
                if was_committed
                    && let Some(head) = v.committed_head_seq(id)
                {
                    drop(v);
                    c.events.synced_for_epoch(
                        c.events.credential_epoch(),
                        &ssync_core::SyncResult {
                            head_seq: head,
                            applied_records: 1,
                            changed: true,
                            ..Default::default()
                        },
                    );
                }
                STATUS_SUCCESS
            }
            Err(e) => status(e),
        }
    })
}

extern "C" fn get_security(
    fs: *mut c_void,
    _fctx: *mut c_void,
    sd: *mut c_void,
    sd_size: *mut usize,
) -> NTSTATUS {
    guard_status(|| {
        let Some(c) = ctx(fs) else {
            return STATUS_INVALID_PARAMETER;
        };
        copy_sd(c, sd, sd_size)
    })
}

extern "C" fn set_security(
    _fs: *mut c_void,
    _fctx: *mut c_void,
    _info: u32,
    _sd: *mut c_void,
) -> NTSTATUS {
    // The mount is current-user-only; no ACL changes are accepted.
    STATUS_ACCESS_DENIED
}

extern "C" fn read_directory(
    fs: *mut c_void,
    fctx: *mut c_void,
    _pattern: *const u16,
    marker: *const u16,
    buf: *mut c_void,
    length: u32,
    done: *mut u32,
) -> NTSTATUS {
    guard_status(|| {
        let Some(c) = ctx(fs) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Some(id) = node_id(fctx) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Some(api) = API.get() else {
            return STATUS_INTERNAL_ERROR;
        };
        if done.is_null() || (length > 0 && buf.is_null()) {
            return STATUS_INVALID_PARAMETER;
        }
        let marker = file_name(marker);
        let (dots, entries) = {
            let Ok(mut v) = lock_vfs(c) else {
                return STATUS_INTERNAL_ERROR;
            };
            let dir_attr = match v.getattr(id) {
                Ok(a) if a.dir => a,
                Ok(_) => return STATUS_NOT_A_DIRECTORY,
                Err(e) => return status(e),
            };
            let (dots, real_marker): (Vec<(&str, Attr)>, Option<&str>) = if id != vfs::ROOT {
                let parent_attr = v.parent_attr(id);
                match marker.as_deref() {
                    None => (vec![(".", dir_attr), ("..", parent_attr)], None),
                    Some(".") => (vec![("..", parent_attr)], None),
                    Some("..") => (Vec::new(), None),
                    Some(m) => (Vec::new(), Some(m)),
                }
            } else {
                (Vec::new(), marker.as_deref())
            };
            match v.readdir(id, real_marker) {
                Ok(e) => (dots, e),
                Err(e) => return status(e),
            }
        };
        for (dot_name, a) in dots {
            if let Some(mut words) = pack_dir_info(dot_name, fill_info(a)) {
                let info = words.as_mut_ptr() as *mut DirInfo;
                if (api.add_dir_info)(info, buf, length, done) == 0 {
                    return STATUS_SUCCESS;
                }
            }
        }
        for (_id, name, a) in entries {
            let Some(mut words) = pack_dir_info(&name, fill_info(a)) else {
                continue;
            };
            let info = words.as_mut_ptr() as *mut DirInfo;
            if (api.add_dir_info)(info, buf, length, done) == 0 {
                return STATUS_SUCCESS;
            }
        }
        // A null entry signals end of directory.
        (api.add_dir_info)(ptr::null_mut(), buf, length, done);
        STATUS_SUCCESS
    })
}

extern "C" fn overwrite(
    fs: *mut c_void,
    fctx: *mut c_void,
    _attrs: u32,
    _replace: u8,
    _allocation: u64,
    info: *mut FileInfo,
) -> NTSTATUS {
    guard_status(|| {
        let Some(c) = ctx(fs) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Some(id) = node_id(fctx) else {
            return STATUS_INVALID_PARAMETER;
        };
        let Ok(mut v) = lock_vfs(c) else {
            return STATUS_INTERNAL_ERROR;
        };
        match v.truncate(id, 0).and_then(|_| v.getattr(id)) {
            Ok(a) => {
                if !info.is_null() {
                    unsafe { *info = fill_info(a) };
                }
                STATUS_SUCCESS
            }
            Err(e) => status(e),
        }
    })
}

/// A live WinFsp mount. Dropping it unmounts and wipes the staged overlay.
pub struct Mount {
    fs: *mut c_void,
    api: &'static Api,
    ctx: *mut Ctx,
    mount_point: String,
}

// SAFETY: `Mount` exclusively owns its WinFsp filesystem handle and `Ctx` allocation,
// and WinFsp's stop/remove/delete APIs may be invoked from any thread.
unsafe impl Send for Mount {}

impl Mount {
    pub fn mount_point(&self) -> &str {
        &self.mount_point
    }

    pub fn start(
        vfs: Arc<Mutex<Vfs>>,
        mount_point: String,
        stop: Arc<ssync_net::TransportInterrupt>,
        events: crate::events::Events,
    ) -> Result<Self, NTSTATUS> {
        let api = load_api()?;
        let sd = user_sd().ok_or(STATUS_INVALID_PARAMETER)?;
        let ctx = Box::into_raw(Box::new(Ctx {
            vfs,
            stop,
            events,
            sd: sd.0,
            sd_len: sd.1,
        }));
        let mut params = VolumeParams::default();
        params.version = size_of::<VolumeParams>() as u16;
        params.sector_size = 512;
        params.sectors_per_alloc = 64;
        params.max_component = vfs::MAX_COMPONENT_LEN as u16;
        // CasePreservedNames | UnicodeOnDisk | PersistentAcls |
        // UmFileContextIsUserContext2 | FlushAndPurgeOnCleanup
        params.flags0 = (1 << 1) | (1 << 2) | (1 << 3) | (1 << 16) | (1 << 18);
        let fs_name = "ssync".encode_utf16().collect::<Vec<u16>>();
        params.fs_name[..fs_name.len()].copy_from_slice(&fs_name);
        let mut fs: *mut c_void = ptr::null_mut();
        let r = (api.create)(
            FSP_FSCTL_DISK_DEVICE_NAME.as_ptr(),
            &params,
            &INTERFACE,
            &mut fs,
        );
        if r != STATUS_SUCCESS {
            // `Ctx::drop` frees `sd`.
            unsafe { drop(Box::from_raw(ctx)) };
            return Err(r);
        }
        unsafe { (*(fs as *mut FsHead)).user_context = ctx as *mut c_void };
        let w = wide(&mount_point);
        let r = (api.set_mount_point_ex)(fs, w.as_ptr(), sd.0);
        if r != STATUS_SUCCESS {
            unsafe {
                (api.delete)(fs);
                // `Ctx::drop` frees `sd`.
                drop(Box::from_raw(ctx));
            }
            return Err(r);
        };
        let r = (api.start_dispatcher)(fs, 0);
        if r != STATUS_SUCCESS {
            unsafe {
                (api.remove_mount_point)(fs);
                (api.delete)(fs);
                // `Ctx::drop` frees `sd`.
                drop(Box::from_raw(ctx));
            }
            return Err(r);
        }
        Ok(Self {
            fs,
            api,
            ctx,
            mount_point,
        })
    }

    fn teardown(&mut self) {
        if self.fs.is_null() {
            return;
        }
        let fs = std::mem::replace(&mut self.fs, ptr::null_mut());
        let ctx = std::mem::replace(&mut self.ctx, ptr::null_mut());
        (self.api.stop_dispatcher)(fs);
        (self.api.remove_mount_point)(fs);
        (self.api.delete)(fs);
        if !ctx.is_null() {
            unsafe {
                let c = Box::from_raw(ctx);
                c.vfs.lock().unwrap_or_else(|e| e.into_inner()).wipe();
                // `Ctx::drop` frees `c.sd`.
            }
        }
    }

    /// Immediate unmount and wipe: dispatcher stops, mount point goes away, and
    /// every staged sealed block and key is destroyed before returning.
    pub fn unmount(mut self) {
        self.teardown();
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        self.teardown();
    }
}

pub fn spawn_flush(
    vfs: Arc<Mutex<Vfs>>,
    state: crate::state::State,
    events: crate::events::Events,
    stop: Arc<ssync_net::TransportInterrupt>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut previous_error = None;
        while !stop.wait_timeout(Duration::from_millis(200)) {
            if events.is_locking() || events.read_only() || vfs.lock().unwrap().pending() == 0 {
                continue;
            }
            let epoch = events.credential_epoch();
            let result = vfs::flush_shared(
                &vfs,
                || crate::rpc::flush_endpoint(&state, &stop),
                false,
                &stop,
            );
            if stop.is_interrupted() || events.is_locking() || events.credential_epoch() != epoch {
                continue;
            }
            let pending = vfs.lock().unwrap().pending();
            let patch = serde_json::json!({"pending_uploads":pending});
            if events.status()["pending_uploads"] != patch["pending_uploads"] {
                events.update_for_epoch(epoch, patch);
            }
            match result {
                Ok(n) if n > 0 => {
                    previous_error = None;
                    if let Ok(head) = state.head() {
                        events.synced_for_epoch(
                            epoch,
                            &ssync_core::SyncResult {
                                head_seq: head,
                                changed: true,
                                ..Default::default()
                            },
                        );
                    }
                }
                Err(e) => {
                    if crate::error::forbidden(&e) {
                        events.set_read_only(epoch);
                    }
                    let data = crate::error::safe(&e);
                    if previous_error.as_ref() != Some(&data) {
                        crate::events::event("error", data.clone());
                        previous_error = Some(data);
                    }
                    if stop.wait_timeout(Duration::from_secs(1)) {
                        break;
                    }
                }
                _ => (),
            }
        }
    })
}
