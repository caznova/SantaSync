//! Linux verification.
//!
//! Linux stores POSIX access ACLs in the kernel and derives the stat mode
//! bits from them: the owner bits mirror `ACL_USER_OBJ`, the group bits
//! are the ACL mask that caps every group-class entry, and the other bits
//! are `ACL_OTHER`. A directory whose mode shows no group or other write
//! bit therefore cannot grant a write through its access ACL, and the
//! server's mode-bit check already covers it (pinned by the `setfacl`
//! evidence test below).
//!
//! What the mode bits cannot cover is a filesystem whose ACL protocol
//! exceeds the POSIX mode bits (NFSv4, SMB, Ceph, AFS, 9P, FUSE) or one
//! that ignores permission bits entirely (FAT, exFAT, NTFS). On those the
//! exclusivity guarantee could not be verified, so they refuse (fail
//! closed). Read-only: nothing is ever modified to make a check pass.
//
// The `unsafe` here is one fstatfs call per verification with an
// exclusively borrowed out-argument, mirroring `darwin.rs`.
#![allow(unsafe_code)]

use std::{io, mem, os::unix::io::RawFd};

/// `statfs` magic numbers whose ownership/ACL semantics can exceed the
/// POSIX mode bits the server's policy checks. From Linux's
/// `include/uapi/linux/magic.h` and the filesystem sources.
const REFUSED_TYPES: &[(u32, &str)] = &[
    (0x6969, "NFS"),
    (0xFF53_4D42, "CIFS/SMB"),
    (0xFE53_4D42, "SMB2"),
    (0x00C3_6400, "Ceph"),
    (0x6B46_5646, "AFS"),
    (0x0102_1997, "9P"),
    (0x6573_5546, "FUSE"),
    (0x4546_4353, "fusectl"),
    (0x4D44, "msdos/vfat"),
    (0x2011_BAB0, "exFAT"),
    (0x5346_544E, "NTFS"),
];

pub(super) fn verify(fd: RawFd) -> Result<(), String> {
    let mut st: libc::statfs = unsafe { mem::zeroed() };
    // SAFETY: st is a valid, exclusively borrowed out-argument; fstatfs
    // writes only into st and returns 0/-1.
    let rc = unsafe { libc::fstatfs(fd, &mut st) };
    if rc != 0 {
        return Err(format!(
            "the filesystem type cannot be read ({}); exclusive ownership cannot be verified",
            io::Error::last_os_error()
        ));
    }
    // f_type is c_long (64-bit) on 64-bit kernels and c_int on some
    // 32-bit ones; comparing the low 32 bits against the u32 magic is
    // exact on both.
    let f_type = st.f_type as u32;
    if let Some((_, name)) = REFUSED_TYPES.iter().find(|(magic, _)| *magic == f_type) {
        return Err(format!(
            "the {name} filesystem's ownership or ACL semantics are not reflected in the POSIX mode bits; exclusive ownership cannot be verified"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::REFUSED_TYPES;
    use crate::verify_descriptor;
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    /// The local filesystem of a normal run (ext4/tmpfs/btrfs/xfs in CI
    /// and deployment) is not in the refuse list and a fresh owner-only
    /// fixture verifies cleanly.
    #[test]
    fn a_fresh_owner_only_directory_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        verify_descriptor(&fs::File::open(dir.path()).unwrap()).unwrap();
    }

    /// The refuse list is pinned: the POSIX-ACL filesystems a deploy can
    /// actually use (ext4/tmpfs/btrfs/xfs/f2fs magics) must stay absent,
    /// the ACL-rich or permission-ignoring ones must stay present.
    #[test]
    fn the_refuse_list_is_pinned() {
        let refused = |magic: u32| REFUSED_TYPES.iter().any(|(m, _)| *m == magic);
        for magic in [0x6969, 0xFF53_4D42, 0x0102_1997, 0x4D44, 0x2011_BAB0] {
            assert!(refused(magic), "magic {magic:#x} must be refused");
        }
        for (magic, name) in [
            (0xEF53, "ext2/3/4"),
            (0x0102_1994, "tmpfs"),
            (0x9123_683E, "btrfs"),
            (0x5846_5342, "xfs"),
            (0xF2F5_2010, "f2fs"),
            (0x794C_7630, "overlayfs"),
        ] {
            assert!(!refused(magic), "{name} must not be refused");
        }
    }

    /// Evidence for the subsumption claim this module makes: on Linux the
    /// kernel reflects a POSIX access-ACL grant in the stat mode bits, so
    /// the server's `mode & 0o022` check rejects an ACL-granted write
    /// without any extra ACL reading. Runs only where `setfacl` exists;
    /// the fixture is a disposable tempdir and the grant is removed
    /// afterwards (non-destructive).
    #[test]
    fn posix_acl_grants_are_reflected_in_the_mode_bits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let have_setfacl = Command::new("setfacl")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !have_setfacl {
            eprintln!("setfacl unavailable; subsumption evidence skipped");
            return;
        }
        let run = |args: &[&str]| {
            Command::new("setfacl")
                .args(args)
                .status()
                .unwrap()
                .success()
        };
        // Grant another principal write through the access ACL.
        assert!(run(&["-m", "u:65534:wx", &path.to_string_lossy()]));
        let granted = fs::metadata(path).unwrap().permissions().mode();
        assert_ne!(
            granted & 0o022,
            0,
            "the ACL mask must surface in the group/other write bits"
        );
        // Revoke it: the mode bits return to owner-only.
        assert!(run(&["-x", "u:65534", &path.to_string_lossy()]));
        let revoked = fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(revoked & 0o022, 0);
        assert_eq!(revoked & 0o777, 0o700);
    }
}
