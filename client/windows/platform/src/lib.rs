//! Windows process and storage hardening for the sSync helper. Unix builds
//! provide equivalent behavior so the daemon's tests run on any developer host.
use std::{
    io,
    path::{Component, Path, PathBuf},
};
use zeroize::Zeroize;

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn normalized(path: &Path) -> io::Result<PathBuf> {
    if path.as_os_str().is_empty() || path.components().any(|c| c == Component::ParentDir) {
        return Err(invalid("invalid directory"));
    }
    Ok(path.components().collect())
}

/// `%LOCALAPPDATA%\sSync` on Windows, `$HOME/.local/share/sSync` elsewhere.
pub fn default_state_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("sSync"));
    #[cfg(not(windows))]
    return std::env::home_dir().map(|d| d.join(".local/share/sSync"));
}

/// Creates (or re-protects) a directory readable only by the current user:
/// owner must be the token user, reparse points are refused, and the DACL is
/// replaced by a protected, inheritable full-control ACE for that user only.
pub fn private_dir(path: &Path) -> io::Result<PathBuf> {
    let path = normalized(path)?;
    #[cfg(windows)]
    return imp::protect_dir(&path);
    #[cfg(unix)]
    {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::create_dir(&path) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => (),
        }
        let m = path.symlink_metadata()?;
        if !m.is_dir() {
            return Err(invalid("expected an owner-only directory"));
        }
        imp::protect_dir(&path, &m)?;
        path.canonicalize()
    }
}

/// A 32-byte secret pinned out of the pagefile and erased on drop.
pub struct LockedKey {
    bytes: Box<[u8; 32]>,
    locked: bool,
}
impl LockedKey {
    pub fn new(src: &mut [u8; 32]) -> Self {
        let mut bytes = Box::new([0u8; 32]);
        let locked = imp::lock(bytes.as_mut_ptr(), 32);
        bytes.copy_from_slice(src);
        src.zeroize();
        Self { bytes, locked }
    }
    pub fn expose(&self) -> &[u8; 32] {
        &self.bytes
    }
    /// Whether the OS honored the page lock (a failure leaves the key usable).
    pub fn is_locked(&self) -> bool {
        self.locked
    }
}
impl AsRef<[u8]> for LockedKey {
    fn as_ref(&self) -> &[u8] {
        self.expose()
    }
}
impl Drop for LockedKey {
    fn drop(&mut self) {
        self.bytes.zeroize();
        if self.locked {
            imp::unlock(self.bytes.as_mut_ptr(), 32);
        }
    }
}

/// Disables crash dialogs, Windows Error Reporting and heap capture in dumps
/// (WER would otherwise persist process memory, including keys, to disk).
pub fn harden_process() -> io::Result<()> {
    imp::harden()
}

#[cfg(windows)]
mod imp {
    use super::invalid;
    use std::{
        ffi::c_void,
        fs::{File, OpenOptions},
        io,
        os::windows::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
            io::AsRawHandle,
        },
        path::{Component, Path, PathBuf, Prefix},
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FALSE, HANDLE, LocalFree},
        Security::{
            ACL,
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
            },
            DACL_SECURITY_INFORMATION, EqualSid, GetSecurityDescriptorDacl, GetTokenInformation,
            OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL, WRITE_DAC,
        },
        System::{
            Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode},
            ErrorReporting::{
                WER_FAULT_REPORTING_FLAG_NOHEAP, WerAddExcludedApplication, WerSetFlags,
            },
            Memory::{VirtualLock, VirtualUnlock},
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }
    fn win32(code: u32) -> io::Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(code as i32))
        }
    }
    struct Local(*mut c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            unsafe { LocalFree(self.0) };
        }
    }

    /// Token user SID buffer (TOKEN_USER followed by its SID).
    fn token_user() -> io::Result<Vec<u64>> {
        unsafe {
            let mut token: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == FALSE {
                return Err(io::Error::last_os_error());
            }
            let mut buf = vec![0u64; 64];
            let mut len = 0u32;
            let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), 512, &mut len);
            CloseHandle(token);
            if ok == FALSE {
                return Err(io::Error::last_os_error());
            }
            Ok(buf)
        }
    }

    pub fn protect_dir(path: &Path) -> io::Result<PathBuf> {
        let path = std::path::absolute(path)?;
        let mut parts = path.components().peekable();
        if !matches!(parts.peek(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        {
            return Err(invalid("expected a local state directory"));
        }
        let mut current = PathBuf::new();
        let mut chain = Vec::<File>::new();
        while let Some(part) = parts.next() {
            current.push(part);
            let leaf = parts.peek().is_none();
            match part {
                Component::Prefix(_) => continue,
                Component::Normal(_) => match std::fs::create_dir(&current) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                    _ => (),
                },
                Component::RootDir if !leaf => (),
                _ => return Err(invalid("invalid state directory")),
            }
            let handle = OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES | if leaf { READ_CONTROL | WRITE_DAC } else { 0 })
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&current)?;
            let m = handle.metadata()?;
            if !m.is_dir() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(invalid("expected an owner-only directory"));
            }
            chain.push(handle);
        }
        let handle = chain
            .last()
            .ok_or_else(|| invalid("invalid state directory"))?
            .as_raw_handle();
        let user = token_user()?;
        unsafe {
            let sid: PSID = (*(user.as_ptr() as *const TOKEN_USER)).User.Sid;
            let mut owner: PSID = ptr::null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            win32(GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut sd,
            ))?;
            let _sd = Local(sd);
            if EqualSid(owner, sid) == FALSE {
                return Err(invalid("expected an owner-only directory"));
            }
            let mut text = ptr::null_mut();
            if ConvertSidToStringSidW(sid, &mut text) == FALSE {
                return Err(io::Error::last_os_error());
            }
            let _text = Local(text.cast());
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            let sddl = wide(format!("D:P(A;OICI;FA;;;{sid})").as_ref());
            let mut desc: PSECURITY_DESCRIPTOR = ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut desc,
                ptr::null_mut(),
            ) == FALSE
            {
                return Err(io::Error::last_os_error());
            }
            let _desc = Local(desc);
            let (mut present, mut defaulted, mut dacl) = (0, 0, ptr::null_mut::<ACL>());
            if GetSecurityDescriptorDacl(desc, &mut present, &mut dacl, &mut defaulted) == FALSE {
                return Err(io::Error::last_os_error());
            }
            win32(SetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                dacl,
                ptr::null(),
            ))?;
        }
        current.canonicalize()
    }

    pub fn lock(p: *mut u8, n: usize) -> bool {
        unsafe { VirtualLock(p.cast(), n) != FALSE }
    }
    pub fn unlock(p: *mut u8, n: usize) {
        unsafe { VirtualUnlock(p.cast(), n) };
    }

    pub fn harden() -> io::Result<()> {
        unsafe {
            SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
            WerSetFlags(WER_FAULT_REPORTING_FLAG_NOHEAP);
            let exe = std::env::current_exe()?;
            let name = wide(
                exe.file_name()
                    .ok_or_else(|| invalid("no executable name"))?,
            );
            let hr = WerAddExcludedApplication(name.as_ptr(), FALSE);
            if hr < 0 {
                return Err(io::Error::from_raw_os_error(hr));
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
mod imp {
    use super::invalid;
    use std::{
        io,
        os::unix::fs::{MetadataExt, PermissionsExt},
        path::Path,
    };

    pub fn protect_dir(path: &Path, m: &std::fs::Metadata) -> io::Result<()> {
        if m.uid() != rustix::process::geteuid().as_raw() {
            return Err(invalid("expected an owner-only directory"));
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    }
    pub fn lock(p: *mut u8, n: usize) -> bool {
        unsafe { rustix::mm::mlock(p.cast(), n).is_ok() }
    }
    pub fn unlock(p: *mut u8, n: usize) {
        unsafe { rustix::mm::munlock(p.cast(), n).ok() };
    }
    pub fn harden() -> io::Result<()> {
        rustix::process::setrlimit(
            rustix::process::Resource::Core,
            rustix::process::Rlimit {
                current: Some(0),
                maximum: Some(0),
            },
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_dir_and_locked_key() {
        let tmp = std::env::temp_dir().join(format!("ssync-win-platform-{}", std::process::id()));
        let dir = private_dir(&tmp.join("a/sSync")).unwrap();
        assert!(dir.is_dir());
        assert!(private_dir(&tmp.join("a/../b")).is_err());
        std::fs::write(tmp.join("file"), b"").unwrap();
        assert!(private_dir(&tmp.join("file")).is_err());
        std::fs::remove_dir_all(&tmp).unwrap();
        let mut src = [7u8; 32];
        let k = LockedKey::new(&mut src);
        assert_eq!(src, [0; 32]);
        assert_eq!(k.expose(), &[7; 32]);
        harden_process().unwrap();
    }
}
