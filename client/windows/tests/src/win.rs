//! Win32 probes, input and session controls for the interactive audit.
#![allow(clippy::missing_safety_doc)]
use std::{
    path::Path,
    process::Child,
    time::{Duration, Instant},
};
use windows_sys::Win32::Foundation::{HLOCAL, HWND, LPARAM, LocalFree, WPARAM};
use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION, EqualSid,
    GetAce, GetAclInformation, GetLengthSid, GetSecurityDescriptorControl,
    GetSecurityDescriptorDacl, GetTokenInformation, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSID, SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW, GetLogicalDrives, INVALID_FILE_ATTRIBUTES,
};
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
    WTSActive, WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSINFOEXW,
    WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows_sys::Win32::System::Shutdown::LockWorkStation;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, SendInput,
    VK_MENU, VK_RETURN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowDisplayAffinity, GetWindowTextW, GetWindowThreadProcessId,
    IsWindowVisible, PBT_APMSUSPEND, PostMessageW, SetForegroundWindow, WM_POWERBROADCAST,
    WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK,
};

pub const EXCLUDE_FROM_CAPTURE: u32 = 0x11;

pub fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(Some(0))
        .collect()
}

/// True for any reparse point (symlink, junction, cloud placeholder): the scanner never follows one.
pub fn reparse(path: &Path) -> bool {
    let a = unsafe { GetFileAttributesW(wide(path).as_ptr()) };
    a != INVALID_FILE_ATTRIBUTES && a & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

unsafe extern "system" fn collect(hwnd: HWND, l: LPARAM) -> i32 {
    unsafe {
        let out = &mut *(l as *mut (u32, Vec<HWND>));
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == out.0 {
            out.1.push(hwnd);
        }
    }
    1
}

/// Every top-level window of `pid`, visible or not.
pub fn windows_of(pid: u32) -> Vec<isize> {
    let mut out: (u32, Vec<HWND>) = (pid, Vec::new());
    unsafe { EnumWindows(Some(collect), &mut out as *mut _ as LPARAM) };
    out.1.iter().map(|h| *h as isize).collect()
}

pub fn visible(hwnd: isize) -> bool {
    unsafe { IsWindowVisible(hwnd as HWND) != 0 }
}

pub fn title(hwnd: isize) -> String {
    let mut buf = vec![0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd as HWND, buf.as_mut_ptr(), buf.len() as i32) } as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// `None` when the OS refuses the query; never treat that as protected.
pub fn affinity(hwnd: isize) -> Option<u32> {
    let mut a = 0u32;
    (unsafe { GetWindowDisplayAffinity(hwnd as HWND, &mut a) } != 0).then_some(a)
}

pub fn post(hwnd: isize, msg: u32, wparam: usize) -> bool {
    unsafe { PostMessageW(hwnd as HWND, msg, wparam as WPARAM, 0) != 0 }
}

pub fn console_lock_state() -> Result<(u32, u32), String> {
    let mut buffer = std::ptr::null_mut();
    let mut size = 0;
    unsafe {
        if WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut size,
        ) == 0
        {
            return Err(format!(
                "WTSSessionInfoEx: {}",
                std::io::Error::last_os_error()
            ));
        }
        let info = (!buffer.is_null() && size as usize >= size_of::<WTSINFOEXW>())
            .then(|| buffer.cast::<WTSINFOEXW>().read_unaligned());
        WTSFreeMemory(buffer.cast());
        let info = info
            .filter(|i| i.Level == 1)
            .ok_or("invalid WTSSessionInfoEx response")?;
        let data = info.Data.WTSInfoExLevel1;
        if data.SessionState != WTSActive || data.SessionId != WTSGetActiveConsoleSessionId() {
            return Err("audit is not on the active console".into());
        }
        Ok((data.SessionId, data.SessionFlags as u32))
    }
}

pub fn console_unlocked() -> Result<u32, String> {
    let (session, flags) = console_lock_state()?;
    if flags == WTS_SESSIONSTATE_UNLOCK {
        Ok(session)
    } else {
        Err(format!("console session {session} is locked"))
    }
}

pub fn real_lock(app: &mut Child, drive: &str, mask: u32) -> Result<String, String> {
    let mounted = || match unsafe { GetLogicalDrives() } {
        0 => Err(format!(
            "GetLogicalDrives: {}",
            std::io::Error::last_os_error()
        )),
        drives => Ok(drives & mask != 0),
    };
    let (session, state) = console_lock_state()?;
    if state != WTS_SESSIONSTATE_UNLOCK || !mounted()? {
        return Err(format!(
            "expected unlocked console session {session} with {drive} mounted"
        ));
    }
    let start = Instant::now();
    if unsafe { LockWorkStation() } == 0 {
        return Err(format!(
            "LockWorkStation: {}",
            std::io::Error::last_os_error()
        ));
    }
    let (mut locked_at, mut absent_at) = (None, None);
    loop {
        let state = console_lock_state()?;
        if state == (session, WTS_SESSIONSTATE_LOCK) {
            locked_at.get_or_insert(start.elapsed().as_millis());
        }
        let present = mounted()?;
        if !present {
            absent_at.get_or_insert(start.elapsed().as_millis());
        }
        if start.elapsed() > Duration::from_secs(2) {
            return Err(format!(
                "not locked and unmounted within 2 s (lock ms: {locked_at:?}, {drive} absent ms: {absent_at:?})"
            ));
        }
        if let (Some(lock_ms), Some(unmount_ms)) = (locked_at, absent_at)
            && state == (session, WTS_SESSIONSTATE_LOCK)
            && !present
        {
            if app
                .try_wait()
                .map_err(|e| format!("app status: {e}"))?
                .is_some()
            {
                return Err("app exited before unmount could be verified".into());
            }
            return Ok(format!(
                "LockWorkStation accepted; console session {session} WTS_SESSIONSTATE_UNLOCK -> WTS_SESSIONSTATE_LOCK in {lock_ms} ms; {drive} removed from GetLogicalDrives in {unmount_ms} ms with app still running (2 s limit)"
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn foreground(hwnd: isize) -> bool {
    unsafe { SetForegroundWindow(hwnd as HWND) != 0 }
}

fn key(vk: u16, scan: u16, flags: u32) {
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe { SendInput(1, &input, std::mem::size_of::<INPUT>() as i32) };
}

fn tap(vk: u16) {
    key(vk, 0, 0);
    key(vk, 0, KEYEVENTF_KEYUP);
}

/// Alt+`vk`: WPF access keys (Label `_Password` → the password box).
pub fn alt(vk: u16) {
    key(VK_MENU, 0, 0);
    tap(vk);
    key(VK_MENU, 0, KEYEVENTF_KEYUP);
}

pub fn enter() {
    tap(VK_RETURN);
}

pub fn type_text(s: &str) {
    for c in s.encode_utf16() {
        key(0, c, KEYEVENTF_UNICODE);
        key(0, c, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP);
    }
}

pub const SESSION_LOCK: (u32, u32) = (WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK);
pub const SLEEP: (u32, u32) = (WM_POWERBROADCAST, PBT_APMSUSPEND);

fn current_user_sid() -> Result<Vec<u64>, String> {
    unsafe {
        let mut token = std::ptr::null_mut::<_>();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err("OpenProcessToken failed".into());
        }
        let mut len = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len);
        let mut buf = vec![0u64; (len as usize + 7) / 8];
        if len == 0
            || GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) == 0
        {
            return Err("GetTokenInformation failed".into());
        }
        let sid = (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid;
        let n = GetLengthSid(sid) as usize;
        Ok(std::slice::from_raw_parts(sid as *const u64, (n + 7) / 8).to_vec())
    }
}

/// Passes only when `path` is owned by the current user and carries a protected DACL of
/// allow ACEs for that user alone (inherited or foreign ACEs fail).
pub fn owner_only(path: &Path) -> Result<String, String> {
    let name = wide(path);
    unsafe {
        let (mut owner, mut dacl, mut sd) = (
            std::ptr::null_mut::<_>(),
            std::ptr::null_mut::<ACL>(),
            std::ptr::null_mut::<core::ffi::c_void>(),
        );
        let e = GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        );
        if e != 0 {
            return Err(format!("GetNamedSecurityInfo error {e}"));
        }
        let r = (|| {
            let me = current_user_sid()?;
            let me: PSID = me.as_ptr() as *mut _;
            if owner.is_null() || EqualSid(owner, me) == 0 {
                return Err("owner is not the current user".into());
            }
            let (mut present, mut defaulted, mut control, mut revision) = (0i32, 0i32, 0u16, 0u32);
            GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted);
            GetSecurityDescriptorControl(sd, &mut control, &mut revision);
            if present == 0 || dacl.is_null() {
                return Err("no DACL (everyone access)".into());
            }
            if control & SE_DACL_PROTECTED == 0 {
                return Err("DACL inherits from its parent".into());
            }
            let mut info = ACL_SIZE_INFORMATION::default();
            GetAclInformation(
                dacl,
                &mut info as *mut _ as *mut _,
                std::mem::size_of_val(&info) as u32,
                AclSizeInformation,
            );
            for i in 0..info.AceCount {
                let mut ace = std::ptr::null_mut::<core::ffi::c_void>();
                if GetAce(dacl, i, &mut ace) == 0 {
                    return Err(format!("GetAce {i} failed"));
                }
                let header = &*(ace as *const ACE_HEADER);
                // ACCESS_ALLOWED_ACE = header(4) + mask(4) + SidStart
                if header.AceType != 0 {
                    return Err(format!("ACE {i} is not an allow ACE"));
                }
                if EqualSid(ace.add(8) as PSID, me) == 0 {
                    return Err(format!("ACE {i} grants another account"));
                }
            }
            Ok(format!(
                "{path:?}: owner-only protected DACL, {} allow ACE(s)",
                info.AceCount
            ))
        })();
        LocalFree(sd as HLOCAL);
        r
    }
}

/// Kills only a process this harness started.
pub fn terminate(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}
