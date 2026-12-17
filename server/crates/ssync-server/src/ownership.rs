//! Explicit trusted exclusive directory ownership for the namespaces the
//! server mutates by name.
//!
//! Checkpoint publication and cleanup mutate the namespace by name
//! (`renameat`, `unlinkat`) right after a validating lookup of the same
//! name. POSIX offers no atomic "operate on this entry only if it is inode
//! X", so the interval between the validating lookup and the syscall can
//! never be closed by identity checks alone: any principal able to create
//! or replace an entry in the mutated directory could change what the
//! syscall operates on. The invariant this module enforces makes that
//! interval unreachable for anyone outside the trust boundary: every
//! directory the checkpoint store creates, cleans or mutates must be owned
//! by the server's own effective user identity (the trusted owner) and
//! writable by no other principal — no group or other write bit. With only
//! the trusted owner able to create or replace entries, a name-based
//! mutation after the identity check operates on the verified inode; the
//! trust boundary is exactly the owning user.
//!
//! On platforms where the mode bits do not carry the whole grant the
//! invariant is enforced against the underlying mechanisms too, through
//! the `ssync-ownership` crate: macOS ACLs are additive to the mode bits,
//! so an explicit `group:everyone allow add_file,delete_child` entry
//! leaves `st_mode` at `0700` while any principal can create or remove
//! entries; every check therefore also reads the directory's explicit ACL
//! from the pinned descriptor and refuses any `allow` entry granting
//! write-class rights (create/replace/remove entries, delete or
//! re-attribute or re-own the directory) to any subject other than the
//! trusted owner, while read-class grants and `deny` entries remain
//! accepted exactly like group/other read+execute bits. Mounts that
//! ignore ownership (`MNT_IGNORE_OWNERSHIP`) refuse, because on them the
//! mode bits are not enforced at all. On Linux the kernel reflects the
//! access ACL in the mode bits, so the stat check subsumes it there;
//! filesystems whose ACL protocol can exceed the mode bits (NFSv4, SMB,
//! Ceph, AFS, 9P, FUSE) or that ignore permission bits (FAT, exFAT, NTFS)
//! refuse. Where ownership semantics cannot be verified the policy fails
//! closed and the root is rejected before use.
//!
//! The policy is enforced on supported platforms (Linux, macOS) before
//! first use — an unsafe root is rejected at open, before anything under it
//! is created, cleaned or written — and re-checked at the final boundary of
//! every namespace mutation. Nothing is ever chmod'ed or chown'ed to make
//! an unsafe root pass: a pre-existing directory that fails the policy is
//! rejected, never repaired, so a real vault's permissions and data are
//! never altered. Directories the server creates itself are owner-only
//! whatever the ambient umask.

use std::{fs::File, io, path::Path};

/// The single trusted namespace owner: the server's own effective user.
/// The owner is asserted explicitly on every check, never assumed.
pub(crate) fn trusted_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// The ownership policy core, over permission-relevant facts extracted from
/// a stat so the whole accept/reject matrix is deterministic and
/// synthetic-testable: the entry must be a directory owned by the trusted
/// identity and writable by no other principal. `perm` carries the low 9
/// permission bits of `st_mode` (`0o777`); directory-ness is passed as its
/// own fact so the matrix never depends on the platform width of
/// `st_mode` (u16 on macOS, u32 on Linux).
pub(crate) fn check_owner_exclusive(
    trusted: u32,
    owner: u32,
    is_dir: bool,
    perm: u32,
) -> Result<(), &'static str> {
    if !is_dir {
        return Err("not a directory");
    }
    if owner != trusted {
        return Err("not owned by the trusted identity");
    }
    // Exclusive means exclusive: read or execute by another principal is
    // harmless, write is what lets one create or replace entries in the
    // final interval between a validation and its namespace mutation.
    if perm & 0o022 != 0 {
        return Err("writable by group or other");
    }
    Ok(())
}

/// The exclusive-ownership invariant on one directory's exact stat (a
/// `fstat` of a pinned descriptor or a no-follow `statat` result, never a
/// followed symlink).
pub(crate) fn ensure_exclusive(stat: &rustix::fs::Stat) -> anyhow::Result<()> {
    // Extracted exactly like checkpoint.rs reads modes: the platform-native
    // `st_mode` goes straight to rustix, only the permission bits are
    // widened to u32 for the policy core.
    let is_dir =
        rustix::fs::FileType::from_raw_mode(stat.st_mode) == rustix::fs::FileType::Directory;
    #[cfg(target_os = "linux")]
    let permissions = stat.st_mode & 0o777;
    #[cfg(not(target_os = "linux"))]
    let permissions = u32::from(stat.st_mode & 0o777);
    check_owner_exclusive(trusted_uid(), stat.st_uid, is_dir, permissions)
        .map_err(|reason| anyhow::anyhow!("unsafe directory ownership: {reason}"))
}

/// The full invariant on a pinned descriptor: the stat policy above plus
/// every mechanism the platform can use to grant another principal write
/// access beyond the mode bits — macOS ACLs, ownership-ignoring mounts,
/// ACL-rich or permission-ignoring filesystems (see `ssync-ownership`).
/// The descriptor must be the pinned one (a `fstat` of it, never a fresh
/// path lookup), so the same inode that the namespace mutation will use is
/// the one that gets verified.
pub(crate) fn ensure_exclusive_fd(file: &File) -> anyhow::Result<()> {
    let stat = rustix::fs::fstat(file).map_err(io::Error::from)?;
    ensure_exclusive(&stat)?;
    ssync_ownership::verify_descriptor(file)
        .map_err(|reason| anyhow::anyhow!("unsafe directory ownership: {reason}"))
}

/// Reject an unsafe root before use: open the directory itself (never
/// following a final symlink) and check the invariant on the opened
/// descriptor. On failure the caller must not create, remove, read or
/// write anything under the path.
pub(crate) fn ensure_exclusive_dir(path: &Path) -> anyhow::Result<()> {
    let fd = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::NOFOLLOW,
        rustix::fs::Mode::empty(),
    )
    .map_err(io::Error::from)
    .map_err(|e| anyhow::anyhow!("cannot inspect directory ownership: {e}"))?;
    ensure_exclusive_fd(&File::from(fd))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The accept/reject matrix of the policy core, over synthetic facts so
    /// every combination is covered without needing a second uid: only a
    /// directory owned by the trusted identity and writable by no principal
    /// but that identity is accepted. Group/other read and execute are
    /// harmless; any group or other write bit is what the final interval
    /// must exclude.
    #[test]
    fn policy_accepts_only_the_trusted_owner_directory_without_group_or_other_write() {
        let trusted = 4242u32;
        let ok = [
            (true, 0o700),
            (true, 0o500),
            (true, 0o755),
            (true, 0o711),
            (true, 0o705),
        ];
        for (is_dir, perm) in ok {
            assert_eq!(
                check_owner_exclusive(trusted, trusted, is_dir, perm),
                Ok(()),
                "owner-only mode {perm:o} must be accepted"
            );
        }
        let refused = [
            (true, trusted + 1, 0o700, "foreign owner"),
            (true, trusted, 0o770, "group write"),
            (true, trusted, 0o702, "other write"),
            (true, trusted, 0o777, "group and other write"),
            (true, trusted + 1, 0o777, "foreign owner and world writable"),
            (false, trusted, 0o700, "not a directory"),
        ];
        for (is_dir, owner, perm, reason) in refused {
            let err = check_owner_exclusive(trusted, owner, is_dir, perm)
                .err()
                .unwrap();
            assert!(!err.is_empty(), "{reason}: {err}");
        }
        assert_eq!(
            check_owner_exclusive(trusted, trusted + 1, true, 0o700),
            Err("not owned by the trusted identity")
        );
        assert_eq!(
            check_owner_exclusive(trusted, trusted, true, 0o770),
            Err("writable by group or other")
        );
        assert_eq!(
            check_owner_exclusive(trusted, trusted, false, 0o700),
            Err("not a directory")
        );
    }

    /// The owner is the server's own effective identity at check time, not
    /// a compiled-in constant: two checks with the same stat under the same
    /// effective identity agree, and the returned trusted uid is a real uid
    /// value, so a fixture created by this process is owned by it.
    #[test]
    fn trusted_owner_is_the_effective_identity_and_matches_process_owned_fixtures() {
        let uid = trusted_uid();
        let dir = tempfile::tempdir().unwrap();
        let fd = rustix::fs::open(
            dir.path(),
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        let stat = rustix::fs::fstat(&fd).unwrap();
        assert_eq!(stat.st_uid, uid, "fixture owned by the effective user");
        // Freshly created test fixtures satisfy the invariant they will be
        // validated against — through the full descriptor path (platform
        // ACL and mount semantics included), like production checks do.
        ensure_exclusive(&stat).unwrap();
        assert!(ensure_exclusive_dir(dir.path()).is_ok());
    }

    /// A symlink at the inspected path is never followed: the invariant is
    /// checked on the link itself, which is not a directory, so the check
    /// fails and the link target is never opened or validated.
    #[cfg(unix)]
    #[test]
    fn ensure_exclusive_dir_never_follows_a_symlinked_root() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let link = dir.path().join("alias");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let err = ensure_exclusive_dir(&link).err().unwrap().to_string();
        assert!(err.contains("cannot inspect"), "{err}");
        // The target was never opened or touched.
        assert_eq!(fs_count(outside.path()), 0);
    }

    fn fs_count(path: &Path) -> usize {
        std::fs::read_dir(path).unwrap().count()
    }
}
