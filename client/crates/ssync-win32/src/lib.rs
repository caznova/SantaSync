//! Every Win32 FFI call sSync needs, behind a safe API, so `ssync-core` and the
//! Windows daemon keep `#![forbid(unsafe_code)]`. Non-Windows builds get
//! portable fallbacks so the safe surface stays testable everywhere.
#![deny(unsafe_op_in_unsafe_fn)]
#![cfg_attr(not(windows), forbid(unsafe_code))]

use std::{
    ffi::{OsStr, OsString},
    fs::{File, FileType},
    io::{self, ErrorKind},
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
};
use zeroize::{Zeroize, Zeroizing};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub size: u64,
    pub is_dir: bool,
    pub is_file: bool,
    pub is_reparse: bool,
    pub mtime_100ns: i64,
    pub ctime_100ns: i64,
}

fn refused() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidInput,
        "symbolic link or reparse point refused",
    )
}

/// A single normal path component: no separators, drive/stream colons, NUL, `.` or `..`.
pub fn check_name(name: &str) -> io::Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', ':', '\0']) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid path component",
        ));
    }
    Ok(())
}

pub fn free_bytes(path: &Path) -> io::Result<u64> {
    sys::free_bytes(path)
}

pub fn file_info(file: &File) -> io::Result<FileIdentity> {
    sys::file_info(file)
}

pub fn handle_path(dir: &File) -> io::Result<PathBuf> {
    sys::handle_path(dir)
}

pub fn open_dir_nofollow(path: &Path) -> io::Result<File> {
    let f = sys::open_dir(path)?;
    let i = file_info(&f)?;
    if i.is_reparse {
        return Err(refused());
    }
    if !i.is_dir {
        return Err(io::Error::new(ErrorKind::NotADirectory, "not a directory"));
    }
    Ok(f)
}

fn regular(f: File) -> io::Result<File> {
    let i = file_info(&f)?;
    if i.is_reparse {
        return Err(refused());
    }
    if i.is_dir || !i.is_file {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(f)
}

pub fn open_file_nofollow_ro(path: &Path) -> io::Result<File> {
    regular(sys::open_file(path, sys::Mode::Read)?)
}

/// Opens an existing read-write file without following a reparse point.
pub fn open_file_nofollow_rw(path: &Path) -> io::Result<File> {
    regular(sys::open_file(path, sys::Mode::ReadWrite)?)
}

/// WTF-8 name bytes to `OsStr`, the windows peer of unix `OsStr::from_bytes`.
/// SAFETY contract matches `OsString::from_encoded_bytes_unchecked`: callers
/// pass bytes that came from `OsStr::as_encoded_bytes`.
pub fn os_from_bytes(b: &[u8]) -> &OsStr {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        OsStr::from_bytes(b)
    }
    #[cfg(windows)]
    {
        // SAFETY: journal bytes round-trip through `as_encoded_bytes`.
        unsafe { OsStr::from_encoded_bytes_unchecked(b) }
    }
}

pub fn os_from_vec(v: Vec<u8>) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(v)
    }
    #[cfg(windows)]
    {
        // SAFETY: same round-trip contract as `os_from_bytes`.
        unsafe { OsString::from_encoded_bytes_unchecked(v) }
    }
}

/// Opens (creating if needed) a read-write, owner-only lock file.
pub fn open_lock_file_nofollow(path: &Path) -> io::Result<File> {
    regular(sys::open_file(path, sys::Mode::Lock)?)
}

/// `parent`'s current path joined with a validated single component.
fn at(parent: &File, name: &str) -> io::Result<PathBuf> {
    check_name(name)?;
    if file_info(parent)?.is_reparse {
        return Err(refused());
    }
    Ok(handle_path(parent)?.join(name))
}

pub fn openat_dir_nofollow(parent: &File, name: &str) -> io::Result<File> {
    open_dir_nofollow(&at(parent, name)?)
}

pub fn mkdirat_nofollow(parent: &File, name: &str) -> io::Result<()> {
    std::fs::create_dir(at(parent, name)?)
}

pub fn openat_file_nofollow_ro(parent: &File, name: &str) -> io::Result<File> {
    open_file_nofollow_ro(&at(parent, name)?)
}

/// Exclusive creation: fails with `AlreadyExists` on any existing entry, link or not.
pub fn create_new_at_nofollow(parent: &File, name: &str) -> io::Result<File> {
    regular(sys::open_file(&at(parent, name)?, sys::Mode::CreateNew)?)
}

/// Identity of the entry at `path`; on Windows links are reported, not followed.
pub fn stat(path: &Path) -> io::Result<FileIdentity> {
    sys::stat(path)
}

/// Identity of `name` itself (links are reported, not followed); `None` if absent.
pub fn statat_nofollow(parent: &File, name: &str) -> io::Result<Option<FileIdentity>> {
    match sys::stat(&at(parent, name)?) {
        Ok(i) => Ok(Some(i)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntryMeta {
    pub name: OsString,
    pub size: u64,
    pub is_file: bool,
    pub is_reparse: bool,
}

pub fn read_dir_nofollow(dir: &File) -> io::Result<Vec<(OsString, FileType)>> {
    if file_info(dir)?.is_reparse {
        return Err(refused());
    }
    std::fs::read_dir(handle_path(dir)?)?
        .map(|e| {
            let e = e?;
            Ok((e.file_name(), e.file_type()?))
        })
        .collect()
}

/// Enumerates `dir` without following reparse points, returning size and entry
/// classification directly from directory metadata (`WIN32_FIND_DATAW` on Windows;
/// note NTFS directory-index sizes reflect the entry in `dir`, while blob reads
/// always verify full BLAKE3/AEAD integrity).
pub fn read_dir_meta_nofollow(dir: &File) -> io::Result<Vec<DirEntryMeta>> {
    if file_info(dir)?.is_reparse {
        return Err(refused());
    }
    std::fs::read_dir(handle_path(dir)?)?
        .map(|e| sys::dir_entry_meta(&e?))
        .collect()
}

pub fn unlinkat_file(parent: &File, name: &str) -> io::Result<()> {
    std::fs::remove_file(at(parent, name)?)
}

pub fn rmdir_at(parent: &File, name: &str) -> io::Result<()> {
    std::fs::remove_dir(at(parent, name)?)
}

/// Never replaces an existing `to`.
pub fn rename_noreplace_at(from_dir: &File, from: &str, to_dir: &File, to: &str) -> io::Result<()> {
    sys::rename_noreplace(&at(from_dir, from)?, &at(to_dir, to)?)
}

/// Owner-only access (Windows: protected DACL for the current user's SID, `chmod 0700` elsewhere).
pub fn lock_private_dacl(path: &Path) -> io::Result<()> {
    sys::lock_private_dacl(path)
}

/// No error dialogs and no local crash dumps of decrypted memory.
pub fn harden_process() -> io::Result<()> {
    sys::harden_process()
}

/// Self-relative security descriptor: owner/group = current user, protected DACL `(A;;FA;;;user)`.
pub fn current_user_sddl_bytes() -> io::Result<Vec<u8>> {
    sys::current_user_sddl_bytes()
}

/// Zeroed secret buffer, best-effort locked out of the pagefile; wiped then unlocked on drop.
pub struct LockedSecret(Zeroizing<Vec<u8>>, bool);

impl LockedSecret {
    pub fn new(len: usize) -> Self {
        let buf = Zeroizing::new(vec![0u8; len]);
        let locked = !buf.is_empty() && sys::lock(&buf);
        Self(buf, locked)
    }
    pub fn is_page_locked(&self) -> bool {
        self.1
    }
}

impl Deref for LockedSecret {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl DerefMut for LockedSecret {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

impl Drop for LockedSecret {
    fn drop(&mut self) {
        self.0.zeroize();
        if self.1 {
            sys::unlock(&self.0);
        }
    }
}

#[cfg(windows)]
mod sys {
    use super::FileIdentity;
    use std::{
        ffi::OsStr,
        fs::{File, OpenOptions},
        io,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            fs::OpenOptionsExt,
            io::AsRawHandle,
        },
        path::{Path, PathBuf},
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, LocalFree},
        Security::{
            ACL,
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
            },
            DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation,
            PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FILE_TRAVERSE, FileBasicInfo, GetDiskFreeSpaceExW,
            GetFileInformationByHandle, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
            MOVEFILE_WRITE_THROUGH, MoveFileExW, SYNCHRONIZE, VOLUME_NAME_DOS,
        },
        System::{
            Diagnostics::Debug::{
                SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
            },
            ErrorReporting::{
                WER_FAULT_REPORTING_DISABLE_SNAPSHOT_CRASH, WER_FAULT_REPORTING_NO_UI, WerSetFlags,
            },
            Memory::{VirtualLock, VirtualUnlock},
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }
    fn check(ok: i32) -> io::Result<()> {
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn free_bytes(path: &Path) -> io::Result<u64> {
        let p = wide(path.as_os_str());
        let mut avail = 0u64;
        // SAFETY: NUL-terminated path; out-pointer to a live local; others may be null.
        check(unsafe { GetDiskFreeSpaceExW(p.as_ptr(), &mut avail, null_mut(), null_mut()) })?;
        Ok(avail)
    }

    fn join(high: u32, low: u32) -> u64 {
        (u64::from(high) << 32) | u64::from(low)
    }

    pub fn file_info(file: &File) -> io::Result<FileIdentity> {
        // SAFETY: plain-old-data struct; all-zero is a valid value.
        let mut i: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `file` owns a live handle for the call; out-pointer to a live local.
        check(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut i) })?;
        let mut basic = FILE_BASIC_INFO::default();
        check(unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                (&mut basic as *mut FILE_BASIC_INFO).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        })?;
        let is_dir = i.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let is_reparse = i.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        let t = |f: windows_sys::Win32::Foundation::FILETIME| {
            join(f.dwHighDateTime, f.dwLowDateTime) as i64
        };
        Ok(FileIdentity {
            dev: u64::from(i.dwVolumeSerialNumber),
            ino: join(i.nFileIndexHigh, i.nFileIndexLow),
            nlink: u64::from(i.nNumberOfLinks),
            size: join(i.nFileSizeHigh, i.nFileSizeLow),
            is_dir,
            is_file: !is_dir && !is_reparse,
            is_reparse,
            mtime_100ns: t(i.ftLastWriteTime),
            ctime_100ns: basic.ChangeTime,
        })
    }

    pub fn handle_path(dir: &File) -> io::Result<PathBuf> {
        let mut buf = vec![0u16; 512];
        loop {
            // SAFETY: live handle; buffer pointer/length describe `buf`.
            let n = unsafe {
                GetFinalPathNameByHandleW(
                    dir.as_raw_handle(),
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    VOLUME_NAME_DOS,
                )
            } as usize;
            if n == 0 {
                return Err(io::Error::last_os_error());
            }
            if n < buf.len() {
                buf.truncate(n);
                return Ok(std::ffi::OsString::from_wide(&buf).into());
            }
            buf.resize(n + 1, 0);
        }
    }

    pub fn open_dir(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }

    pub enum Mode {
        Read,
        ReadWrite,
        Lock,
        CreateNew,
    }
    pub fn open_file(path: &Path, mode: Mode) -> io::Result<File> {
        let mut o = OpenOptions::new();
        o.share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        match mode {
            Mode::Read => o.read(true),
            Mode::ReadWrite => o.read(true).write(true),
            Mode::Lock => o.read(true).write(true).create(true),
            Mode::CreateNew => o.read(true).write(true).create_new(true),
        };
        o.open(path)
    }

    pub fn stat(path: &Path) -> io::Result<FileIdentity> {
        file_info(
            &OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(SHARE_ALL)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)?,
        )
    }

    pub fn dir_entry_meta(entry: & std::fs::DirEntry) -> io::Result<super::DirEntryMeta> {
        use std::os::windows::fs::MetadataExt;
        let m = entry.metadata()?;
        let attrs = m.file_attributes();
        let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
        let is_reparse = attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        Ok(super::DirEntryMeta {
            name: entry.file_name(),
            size: m.file_size(),
            is_file: !is_dir && !is_reparse,
            is_reparse,
        })
    }

    pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
        let (a, b) = (wide(from.as_os_str()), wide(to.as_os_str()));
        // SAFETY: NUL-terminated paths; no MOVEFILE_REPLACE_EXISTING.
        check(unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), MOVEFILE_WRITE_THROUGH) })
    }

    struct Handle(HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: we own this handle.
            unsafe { CloseHandle(self.0) };
        }
    }
    /// A `LocalAlloc`ed block freed on drop.
    struct Local(*mut core::ffi::c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            // SAFETY: allocated by the API that returned it; freed once.
            unsafe { LocalFree(self.0) };
        }
    }

    fn user_sid() -> io::Result<String> {
        let mut token: HANDLE = null_mut();
        // SAFETY: pseudo-handle for this process; out-pointer to a live local.
        check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
        let token = Handle(token);
        let mut len = 0u32;
        // SAFETY: size query with a null buffer; expected to fail with the needed length.
        unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut len) };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `buf` is 8-aligned and at least `len` bytes.
        check(unsafe {
            GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len)
        })?;
        // SAFETY: the call filled `buf` with a TOKEN_USER whose SID lives inside `buf`.
        let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let mut s = null_mut();
        // SAFETY: valid SID; output is LocalAlloc'ed, NUL-terminated.
        check(unsafe { ConvertSidToStringSidW(sid, &mut s) })?;
        let s = Local(s.cast());
        let p = s.0.cast::<u16>();
        let mut n = 0;
        // SAFETY: NUL-terminated string owned by `s`.
        while unsafe { *p.add(n) } != 0 {
            n += 1;
        }
        // SAFETY: `n` u16s initialised above.
        let w = unsafe { std::slice::from_raw_parts(p, n) };
        Ok(String::from_utf16_lossy(w))
    }

    fn descriptor(sddl: &str) -> io::Result<(Local, u32)> {
        let w: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        let mut size = 0u32;
        // SAFETY: NUL-terminated SDDL; out-pointers to live locals.
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                &mut size,
            )
        })?;
        Ok((Local(sd), size))
    }

    pub fn current_user_sddl_bytes() -> io::Result<Vec<u8>> {
        let sid = user_sid()?;
        let (sd, size) = descriptor(&format!("O:{sid}G:{sid}D:P(A;;FA;;;{sid})"))?;
        // SAFETY: self-relative descriptor of `size` bytes owned by `sd`.
        Ok(unsafe { std::slice::from_raw_parts(sd.0.cast::<u8>(), size as usize) }.to_vec())
    }

    pub fn lock_private_dacl(path: &Path) -> io::Result<()> {
        let sid = user_sid()?;
        let (sd, _) = descriptor(&format!("D:P(A;OICI;GA;;;{sid})"))?;
        let (mut present, mut defaulted, mut dacl) = (0, 0, null_mut::<ACL>());
        // SAFETY: valid descriptor; the DACL pointer borrows from `sd`, alive below.
        check(unsafe { GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) })?;
        if present == 0 || dacl.is_null() {
            return Err(io::Error::other("descriptor without DACL"));
        }
        let p = wide(path.as_os_str());
        // SAFETY: NUL-terminated path; `dacl` is valid while `sd` lives.
        let r = unsafe {
            SetNamedSecurityInfoW(
                p.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                dacl,
                std::ptr::null(),
            )
        };
        drop(sd);
        if r != 0 {
            return Err(io::Error::from_raw_os_error(r as i32));
        }
        Ok(())
    }

    pub fn harden_process() -> io::Result<()> {
        // SAFETY: process-wide flag setters with no pointer arguments.
        unsafe {
            SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
            // Best effort: WER may be disabled or unavailable.
            let _ =
                WerSetFlags(WER_FAULT_REPORTING_NO_UI | WER_FAULT_REPORTING_DISABLE_SNAPSHOT_CRASH);
        }
        Ok(())
    }

    pub fn lock(buf: &[u8]) -> bool {
        // SAFETY: the range is a live, owned allocation.
        unsafe { VirtualLock(buf.as_ptr().cast(), buf.len()) != 0 }
    }
    pub fn unlock(buf: &[u8]) {
        // SAFETY: same range previously locked.
        unsafe { VirtualUnlock(buf.as_ptr().cast(), buf.len()) };
    }
}

#[cfg(not(windows))]
mod sys {
    use super::{FileIdentity, refused};
    use std::{
        fs::{self, File, Metadata, OpenOptions},
        io,
        os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        path::{Path, PathBuf},
    };

    fn unsupported() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, "not available on this platform")
    }
    // ponytail: no statvfs/F_GETPATH without libc; ssync-core uses rustix on Unix.
    pub fn free_bytes(_: &Path) -> io::Result<u64> {
        Err(unsupported())
    }
    pub fn handle_path(_: &File) -> io::Result<PathBuf> {
        Err(unsupported())
    }

    fn identity(m: &Metadata) -> FileIdentity {
        // Unix epoch in 100ns ticks, like FILETIME deltas.
        let t = |s: i64, ns: i64| s.saturating_mul(10_000_000).saturating_add(ns / 100);
        FileIdentity {
            dev: m.dev(),
            ino: m.ino(),
            nlink: m.nlink(),
            size: m.size(),
            is_dir: m.is_dir(),
            is_file: m.is_file(),
            is_reparse: m.file_type().is_symlink(),
            mtime_100ns: t(m.mtime(), m.mtime_nsec()),
            ctime_100ns: t(m.ctime(), m.ctime_nsec()),
        }
    }
    pub fn file_info(f: &File) -> io::Result<FileIdentity> {
        Ok(identity(&f.metadata()?))
    }
    pub fn stat(path: &Path) -> io::Result<FileIdentity> {
        Ok(identity(&fs::symlink_metadata(path)?))
    }
    pub fn dir_entry_meta(entry: &fs::DirEntry) -> io::Result<super::DirEntryMeta> {
        let m = fs::symlink_metadata(entry.path())?;
        let is_reparse = m.file_type().is_symlink();
        Ok(super::DirEntryMeta {
            name: entry.file_name(),
            size: m.size(),
            is_file: m.is_file() && !is_reparse,
            is_reparse,
        })
    }

    // ponytail: lstat-open-lstat identity check, not O_NOFOLLOW; Unix callers use rustix.
    fn open_checked(path: &Path, o: &OpenOptions) -> io::Result<File> {
        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(refused());
        }
        let f = o.open(path)?;
        let (a, b) = (f.metadata()?, fs::symlink_metadata(path)?);
        if b.file_type().is_symlink() || (a.dev(), a.ino()) != (b.dev(), b.ino()) {
            return Err(refused());
        }
        Ok(f)
    }
    pub fn open_dir(path: &Path) -> io::Result<File> {
        open_checked(path, OpenOptions::new().read(true))
    }
    pub enum Mode {
        Read,
        ReadWrite,
        Lock,
        CreateNew,
    }
    pub fn open_file(path: &Path, mode: Mode) -> io::Result<File> {
        let mut o = OpenOptions::new();
        o.mode(0o600);
        match mode {
            Mode::Read => o.read(true),
            Mode::ReadWrite => o.read(true).write(true),
            Mode::Lock => o.read(true).write(true).create(true),
            Mode::CreateNew => o.read(true).write(true).create_new(true),
        };
        open_checked(path, &o)
    }
    pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
        fs::hard_link(from, to)?;
        fs::remove_file(from)
    }
    pub fn lock_private_dacl(path: &Path) -> io::Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
    }
    pub fn harden_process() -> io::Result<()> {
        Ok(())
    }
    pub fn current_user_sddl_bytes() -> io::Result<Vec<u8>> {
        Err(unsupported())
    }
    pub fn lock(_: &[u8]) -> bool {
        false
    }
    pub fn unlock(_: &[u8]) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_single_components() {
        for bad in ["", ".", "..", "a/b", "a\\b", "C:", "x\0", "f:stream"] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
        check_name("blob.part").unwrap();
    }

    #[test]
    fn nofollow_opens_refuse_links_and_wrong_kinds() {
        let t = std::env::temp_dir().join(format!("ssync-win32-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir(&t).unwrap();
        let f = t.join("f");
        std::fs::write(&f, b"x").unwrap();
        assert!(open_dir_nofollow(&t).unwrap().metadata().unwrap().is_dir());
        assert!(open_dir_nofollow(&f).is_err());
        assert!(open_file_nofollow_ro(&t).is_err());
        let i = file_info(&open_file_nofollow_ro(&f).unwrap()).unwrap();
        assert!(i.is_file && !i.is_dir && !i.is_reparse && i.size == 1 && i.nlink == 1);
        let lock = file_info(&open_lock_file_nofollow(&t.join("l")).unwrap()).unwrap();
        assert!(lock.is_file);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&t, t.join("d")).unwrap();
            std::os::unix::fs::symlink(&f, t.join("s")).unwrap();
            assert_eq!(
                open_dir_nofollow(&t.join("d")).unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
            assert!(open_file_nofollow_ro(&t.join("s")).is_err());
        }
        std::fs::create_dir(t.join("sub")).unwrap();
        #[cfg(windows)]
        {
            let entries = read_dir_meta_nofollow(&open_dir_nofollow(&t).unwrap()).unwrap();
            let file_entry = entries.iter().find(|e| e.name == "f").unwrap();
            assert!(file_entry.is_file && !file_entry.is_reparse && file_entry.size == 1);
            let dir_entry = entries.iter().find(|e| e.name == "sub").unwrap();
            assert!(!dir_entry.is_file && !dir_entry.is_reparse);
        }
        #[cfg(not(windows))]
        {
            let entries: Vec<_> = std::fs::read_dir(&t)
                .unwrap()
                .map(|e| sys::dir_entry_meta(&e.unwrap()).unwrap())
                .collect();
            let file_entry = entries.iter().find(|e| e.name == "f").unwrap();
            assert!(file_entry.is_file && !file_entry.is_reparse && file_entry.size == 1);
            let dir_entry = entries.iter().find(|e| e.name == "sub").unwrap();
            assert!(!dir_entry.is_file && !dir_entry.is_reparse);
            #[cfg(unix)]
            {
                let link_entry = entries.iter().find(|e| e.name == "s").unwrap();
                assert!(link_entry.is_reparse && !link_entry.is_file);
            }
        }
        lock_private_dacl(&t).unwrap();
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn locked_secret_is_zeroed_and_writable() {
        let mut s = LockedSecret::new(32);
        assert!(s.iter().all(|&b| b == 0));
        s[0] = 7;
        assert_eq!(s[0], 7);
        assert!(!LockedSecret::new(0).is_page_locked());
        harden_process().unwrap();
    }
}
