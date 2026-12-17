//! macOS verification: the directory's explicit ACL read from the pinned
//! descriptor, plus the mount's ownership-enforcement flag. Read-only —
//! nothing is ever set, cleared or chmod'ed to make a check pass.
//
// The only `unsafe` outside `ffi.rs`: each block is one libc/ACL call on a
// descriptor or handle owned by the caller, with its out-arguments
// exclusively borrowed for the call.
#![allow(unsafe_code)]

use std::{
    io, mem,
    os::{
        raw::{c_int, c_void},
        unix::io::RawFd,
    },
};

use crate::{Uuid, darwin_abi as abi, darwin_entry_violation, ffi};

struct AclGuard(ffi::Acl);

impl Drop for AclGuard {
    fn drop(&mut self) {
        // SAFETY: self.0 is an acl_t from acl_get_fd_np, freed exactly once.
        unsafe { ffi::acl_free(self.0) };
    }
}

pub(super) fn verify(fd: RawFd) -> Result<(), String> {
    refuse_ownership_ignoring_mount(fd)?;
    verify_explicit_acl(fd)
}

/// A volume mounted with `MNT_IGNORE_OWNERSHIP` (the Finder's "ignore
/// ownership", the default for FAT/exFAT media) reports every object as
/// owned by the caller and does not enforce permission bits at all: the
/// mode-bit check would pass while any principal can write. Refuse.
fn refuse_ownership_ignoring_mount(fd: RawFd) -> Result<(), String> {
    let mut st: libc::statfs = unsafe { mem::zeroed() };
    // SAFETY: st is a valid, exclusively borrowed out-argument; fstatfs
    // writes only into st and returns 0/-1.
    let rc = unsafe { libc::fstatfs(fd, &mut st) };
    if rc != 0 {
        return Err(format!(
            "the mount flags cannot be read ({}); exclusive ownership cannot be verified",
            io::Error::last_os_error()
        ));
    }
    if st.f_flags & abi::MNT_IGNORE_OWNERSHIP != 0 {
        return Err("the filesystem ignores ownership (MNT_IGNORE_OWNERSHIP), so the mode bits are not enforced; exclusive ownership cannot hold".into());
    }
    Ok(())
}

fn verify_explicit_acl(fd: RawFd) -> Result<(), String> {
    let owner = trusted_owner_uuid();
    // SAFETY: fd is a valid open descriptor owned by the caller; the
    // returned acl_t is released by AclGuard.
    let acl = unsafe { ffi::acl_get_fd_np(fd, abi::ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let err = io::Error::last_os_error();
        return if err.kind() == io::ErrorKind::NotFound {
            // No explicit ACL: the mode bits carry the entire grant and
            // the caller's stat policy already checked them.
            Ok(())
        } else {
            Err(format!(
                "the directory ACL cannot be read ({err}); exclusive ownership cannot be verified"
            ))
        };
    }
    let _acl = AclGuard(acl);

    let mut first = abi::ACL_FIRST_ENTRY;
    let mut entries = 0;
    loop {
        let mut entry: ffi::AclEntry = std::ptr::null_mut();
        // SAFETY: acl is a valid ACL handle; entry is an exclusively
        // borrowed out-argument. A non-zero return is the end of the
        // (fully materialized userspace) entry list.
        let rc = unsafe { ffi::acl_get_entry(acl, first, &mut entry) };
        if rc != 0 {
            break;
        }
        entries += 1;
        if entries > abi::ACL_MAX_ENTRIES {
            return Err("the directory ACL reports more entries than Darwin allows".into());
        }
        first = abi::ACL_NEXT_ENTRY;

        let mut tag: c_int = 0;
        // SAFETY: entry is owned by acl; tag is an exclusively borrowed
        // out-argument.
        if unsafe { ffi::acl_get_tag_type(entry, &mut tag) } != 0 {
            return Err("an ACL entry's type cannot be read".into());
        }
        let mut perm: u64 = 0;
        // SAFETY: entry is owned by acl; perm is an exclusively borrowed
        // out-argument.
        if unsafe { ffi::acl_get_permset_mask_np(entry, &mut perm) } != 0 {
            return Err("an ACL entry's rights cannot be read".into());
        }
        let only_inherit = entry_is_only_inherit(entry)
            .ok_or_else(|| "an ACL entry's flags cannot be read".to_string())?;
        let qualifier = if tag == abi::ACL_EXTENDED_ALLOW {
            read_qualifier(entry)?
        } else {
            None
        };
        if let Some(reason) =
            darwin_entry_violation(tag, perm, qualifier.as_ref(), owner.as_ref(), !only_inherit)
        {
            return Err(format!("unsafe directory ACL: the entry {reason}"));
        }
    }
    Ok(())
}

/// The trusted owner's current kauth UUID: `mbr_uid_to_uuid` on the
/// server's effective uid, covering both the synthesized form and a real
/// directory-record UUID. A failure to resolve is `None`, which makes
/// every write-class grant refuse (fail closed).
fn trusted_owner_uuid() -> Option<Uuid> {
    let mut uuid: Uuid = [0u8; 16];
    // SAFETY: uuid is a valid, exclusively borrowed 16-byte out-argument;
    // mbr_uid_to_uuid writes only into it and returns 0/-1.
    let rc = unsafe { ffi::mbr_uid_to_uuid(libc::geteuid(), &mut uuid) };
    (rc == 0).then_some(uuid)
}

fn entry_is_only_inherit(entry: ffi::AclEntry) -> Option<bool> {
    let mut flags: *mut c_void = std::ptr::null_mut();
    // SAFETY: entry is owned by its acl; flags is an exclusively borrowed
    // out-argument.
    if unsafe { ffi::acl_get_flagset_np(entry, &mut flags) } != 0 || flags.is_null() {
        return None;
    }
    // SAFETY: flags came from acl_get_flagset_np for this entry.
    match unsafe { ffi::acl_get_flag_np(flags, abi::FLAG_ENTRY_ONLY_INHERIT) } {
        1 => Some(true),
        0 => Some(false),
        _ => None,
    }
}

fn read_qualifier(entry: ffi::AclEntry) -> Result<Option<Uuid>, String> {
    // SAFETY: entry is owned by its acl; the returned pointer is malloc'd
    // and released with free(3) exactly once, read before the free.
    let q = unsafe { ffi::acl_get_qualifier(entry) };
    if q.is_null() {
        return Ok(None);
    }
    // SAFETY: q points to 16 owned bytes (guid_t); the pointer from
    // malloc is aligned for any type.
    let bytes: Uuid = unsafe { (q as *const Uuid).read_unaligned() };
    // SAFETY: q was returned by acl_get_qualifier, documented to be
    // released with free(3).
    unsafe { libc::free(q) };
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::{fs::PermissionsExt, io::AsRawFd},
        process::{Command, Stdio},
    };

    use crate::{Uuid, darwin_abi as abi, ffi, verify_descriptor};

    struct Scratch(tempfile::TempDir);

    impl Scratch {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
            Scratch(dir)
        }
    }

    /// Test support: write one explicit allow/deny entry with the given
    /// raw right mask and subject UUID to the directory's ACL, replacing
    /// whatever ACL it had. The subject is `Some(uuid)` or no-qualifier.
    fn set_acl(dir: &std::path::Path, entries: &[(i32, u64, Option<Uuid>)]) {
        let fd = fs::File::open(dir).unwrap();
        let mut acl = unsafe { ffi::acl_init(entries.len() as i32) };
        assert!(!acl.is_null());
        for (tag, perm, subject) in entries {
            let mut entry: ffi::AclEntry = std::ptr::null_mut();
            assert_eq!(unsafe { ffi::acl_create_entry(&mut acl, &mut entry) }, 0);
            assert_eq!(unsafe { ffi::acl_set_tag_type(entry, *tag) }, 0);
            assert_eq!(unsafe { ffi::acl_set_permset_mask_np(entry, *perm) }, 0);
            if let Some(uuid) = subject {
                assert_eq!(
                    unsafe { ffi::acl_set_qualifier(entry, uuid.as_ptr().cast()) },
                    0
                );
            }
        }
        assert_eq!(
            unsafe { ffi::acl_set_fd_np(fd.as_raw_fd(), acl, abi::ACL_TYPE_EXTENDED) },
            0,
            "acl_set_fd_np on a directory"
        );
        assert_eq!(unsafe { ffi::acl_free(acl) }, 0);
    }

    fn clear_acl(dir: &std::path::Path) {
        assert!(
            Command::new("chmod")
                .arg("-N")
                .arg(dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success(),
            "chmod -N"
        );
    }

    fn owner_uuid() -> Option<Uuid> {
        // The same resolution the verification uses: the effective uid's
        // kauth UUID. A fixture created by this process is owned by it.
        let mut uuid: Uuid = [0u8; 16];
        let rc = unsafe { ffi::mbr_uid_to_uuid(libc::geteuid(), &mut uuid) };
        (rc == 0).then_some(uuid)
    }

    fn neighbor_uuid() -> Uuid {
        let mut u = owner_uuid().unwrap();
        u[15] = u[15].wrapping_add(1);
        u
    }

    /// A freshly created owner-only directory has no explicit ACL
    /// (`acl_get_fd_np` returns NULL/ENOENT) and is accepted: server-created
    /// sidecar directories keep passing whatever the operator's ambient
    /// environment does.
    #[test]
    fn a_fresh_owner_only_directory_is_accepted() {
        let dir = Scratch::new();
        verify_descriptor(&fs::File::open(dir.0.path()).unwrap()).unwrap();
    }

    /// The M03 acceptance, end to end on the real kernel: the exact
    /// gate-probe ACL — `group:everyone allow add_file,search,delete_child`
    /// — leaves `st_mode` at `0700` and used to pass the mode-bit-only
    /// policy; the descriptor verification now refuses it. Clearing the
    /// ACL restores acceptance without touching the directory's contents,
    /// mode or ownership (non-destructive).
    #[test]
    fn the_gate_probe_acl_refuses_and_clearing_restores() {
        let dir = Scratch::new();
        let path = dir.0.path();
        fs::write(path.join("payload"), b"disposable").unwrap();
        // Everyone's gid-12 kauth UUID: the qualifier `chmod +a 'everyone
        // allow ...'` actually writes (prefix abcdefab… + 12).
        let chmod_everyone: Uuid = [
            0xab, 0xcd, 0xef, 0xab, 0xcd, 0xef, 0xab, 0xcd, 0xef, 0xab, 0xcd, 0xef, 0, 0, 0, 12,
        ];
        set_acl(
            path,
            &[(
                abi::ACL_EXTENDED_ALLOW,
                abi::PERM_WRITE_DATA | abi::PERM_EXECUTE | abi::PERM_DELETE_CHILD,
                Some(chmod_everyone),
            )],
        );
        let before = fs::metadata(path).unwrap().permissions();
        let err = verify_descriptor(&fs::File::open(path).unwrap())
            .err()
            .unwrap();
        assert!(err.contains("write-class"), "{err}");
        // The directory was only inspected: same mode, contents intact.
        let after = fs::metadata(path).unwrap().permissions();
        assert_eq!(
            format!("{:o}", before.mode()),
            format!("{:o}", after.mode()),
            "permissions unchanged by verification"
        );
        assert_eq!(fs::read(path.join("payload")).unwrap(), b"disposable");

        clear_acl(path);
        verify_descriptor(&fs::File::open(path).unwrap()).unwrap();
        assert_eq!(
            fs::read(path.join("payload")).unwrap(),
            b"disposable",
            "contents intact after clearing"
        );
    }

    /// Read-class grants and deny entries mirror the mode-bit policy's
    /// acceptance of group/other read+execute; a write grant to the
    /// trusted owner itself is accepted; the same grant to a neighboring
    /// uid refuses.
    #[test]
    fn read_class_and_owner_only_grants_are_accepted_others_refuse() {
        let dir = Scratch::new();
        let path = dir.0.path();
        let everyone: Uuid = [
            0xff, 0xee, 0xee, 0xee, 0xdd, 0xdd, 0xcc, 0xcc, 0xbb, 0xbb, 0xaa, 0xaa, 0xff, 0xff,
            0xff, 0xfe,
        ];
        // `everyone allow read` (the mode 0755 analogue): accepted.
        set_acl(
            path,
            &[(abi::ACL_EXTENDED_ALLOW, abi::PERM_READ_DATA, Some(everyone))],
        );
        verify_descriptor(&fs::File::open(path).unwrap()).unwrap();
        // `everyone deny delete`: a restriction, accepted.
        set_acl(
            path,
            &[(abi::ACL_EXTENDED_DENY, abi::PERM_DELETE, Some(everyone))],
        );
        verify_descriptor(&fs::File::open(path).unwrap()).unwrap();
        // The trusted owner's own allow entry: accepted.
        set_acl(
            path,
            &[(
                abi::ACL_EXTENDED_ALLOW,
                abi::PERM_WRITE_DATA,
                Some(owner_uuid().unwrap()),
            )],
        );
        verify_descriptor(&fs::File::open(path).unwrap()).unwrap();
        // The same grant to another principal: refused.
        set_acl(
            path,
            &[(
                abi::ACL_EXTENDED_ALLOW,
                abi::PERM_WRITE_DATA,
                Some(neighbor_uuid()),
            )],
        );
        let err = verify_descriptor(&fs::File::open(path).unwrap())
            .err()
            .unwrap();
        assert!(err.contains("write-class"), "{err}");
        // `add_file` alone — the create-entry right the invariant exists
        // for — refuses on every non-owner subject.
        set_acl(
            path,
            &[(
                abi::ACL_EXTENDED_ALLOW,
                abi::PERM_WRITE_DATA,
                Some(everyone),
            )],
        );
        assert!(verify_descriptor(&fs::File::open(path).unwrap()).is_err());
    }

    /// A right bit the current kernel ABI does not define refuses (fail
    /// closed). The Darwin API refuses to create such bits itself
    /// (acl_set_permset_mask_np rejects unknown bits), so the raw-mask
    /// check guards a future kernel: if the set succeeds (a newer ABI),
    /// the full path must refuse; if it fails, the pure classifier's
    /// refusal is already pinned in the matrix tests.
    #[test]
    fn unknown_rights_fail_closed_when_the_kernel_allows_them() {
        let dir = Scratch::new();
        let path = dir.0.path();
        let mut acl = unsafe { ffi::acl_init(1) };
        assert!(!acl.is_null());
        let mut entry: ffi::AclEntry = std::ptr::null_mut();
        assert_eq!(unsafe { ffi::acl_create_entry(&mut acl, &mut entry) }, 0);
        assert_eq!(
            unsafe { ffi::acl_set_tag_type(entry, abi::ACL_EXTENDED_ALLOW) },
            0
        );
        let set = unsafe { ffi::acl_set_permset_mask_np(entry, 1u64 << 30) };
        if set == 0 {
            set_acl(path, &[(abi::ACL_EXTENDED_ALLOW, 1u64 << 30, None)]);
            let err = verify_descriptor(&fs::File::open(path).unwrap())
                .err()
                .unwrap();
            assert!(err.contains("outside the known set"), "{err}");
        }
        assert_eq!(unsafe { ffi::acl_free(acl) }, 0);
    }
}
