//! Platform ownership semantics behind the server's exclusive-directory
//! invariant (`crates/ssync-server/src/ownership.rs`).
//!
//! The POSIX mode-bit policy (owned by the server's effective user, no
//! group or other write bit) lives in the server; on the platforms where
//! the mode bits do not carry the whole grant this crate verifies the
//! remaining mechanisms on a pinned descriptor, and fails closed whenever
//! ownership semantics cannot be verified:
//!
//! - macOS/darwin: explicit ACLs are additive to the mode bits, so a
//!   `0700` directory can still be writable by other principals through an
//!   ACL such as `group:everyone allow add_file,delete_child`. The
//!   directory's explicit ACL is read from the pinned descriptor
//!   (`acl_get_fd_np(ACL_TYPE_EXTENDED)`) and any `allow` entry that
//!   grants write-class rights — creating, replacing or removing entries
//!   (`add_file`, `add_subdirectory`, `delete_child`, `delete`),
//!   modifying the directory itself (`write_attributes`,
//!   `write_extattributes`, `write_security`, `change_owner`) — is refused
//!   unless it names exactly the trusted owner (the server's effective
//!   user, resolved through `mbr_uid_to_uuid`, which covers both
//!   synthesized and directory-record UUIDs). Read-class grants and `deny`
//!   entries cannot enable a namespace write and are accepted, exactly as
//!   group/other read+execute bits are. Entries flagged inherit-only never
//!   apply to this object and are skipped. Unknown entry types, rights
//!   outside the known set, unreadable ACLs, and mounts that ignore
//!   ownership (`MNT_IGNORE_OWNERSHIP`, where every path appears owned by
//!   the caller and permission checks are skipped entirely) all refuse.
//! - Linux: the kernel derives the mode bits from the access ACL (the
//!   group bits carry the ACL mask, the other bits carry `ACL_OTHER`), so
//!   the mode-bit check already subsumes POSIX access ACLs. Filesystems
//!   whose ACL protocol can exceed the mode bits (NFSv4, SMB, Ceph, AFS,
//!   9P, FUSE) or that ignore permission bits entirely (FAT, exFAT, NTFS)
//!   are refused.
//! - Any other platform: refused — nothing is assumed.
//!
//! This crate never modifies a filesystem: verification is read-only, so
//! a real vault's permissions are never changed to make a check pass.
//! The failure for every unresolvable case is a refusal, never a repair.

#![deny(unsafe_code)]

use std::{fs::File, os::unix::io::AsRawFd};

#[cfg(target_vendor = "apple")]
mod darwin;
#[cfg(target_vendor = "apple")]
mod ffi;
#[cfg(target_os = "linux")]
mod linux;

/// Fixed ABI constants from Darwin's `<sys/acl.h>` (stable since 10.4), so
/// the accept/refuse matrix stays testable on any host. Darwin represents
/// subjects as 16-byte `kauth` UUIDs: a user/group UUID is either
/// synthesized (`ffffeeee-dddd-cccc-bbbb-aaaa` + big-endian id for users,
/// `abcdefab-cdef-abcd-efab-cdef` + big-endian id for groups) or the
/// directory-record UUID, which `mbr_uid_to_uuid`/`mbr_gid_to_uuid` return
/// either way. The well-known identities (`owner`, `group`, `everyone`,
/// `nobody`) use the same prefix family, so a qualifier comparison against
/// the trusted owner's exact UUID never accidentally matches a special
/// subject.
pub mod darwin_abi {
    /// `ACL_TYPE_EXTENDED`
    pub const ACL_TYPE_EXTENDED: i32 = 0x0000_0100;
    /// `ACL_FIRST_ENTRY`
    pub const ACL_FIRST_ENTRY: i32 = 0;
    /// `ACL_NEXT_ENTRY`
    pub const ACL_NEXT_ENTRY: i32 = -1;
    /// `ACL_EXTENDED_ALLOW`
    pub const ACL_EXTENDED_ALLOW: i32 = 1;
    /// `ACL_EXTENDED_DENY`
    pub const ACL_EXTENDED_DENY: i32 = 2;
    /// `ACL_MAX_ENTRIES`
    pub const ACL_MAX_ENTRIES: i32 = 128;
    /// `ACL_FLAG_ENTRY_ONLY_INHERIT`: the entry is placed on children and
    /// never evaluated on this object itself.
    pub const FLAG_ENTRY_ONLY_INHERIT: i32 = 1 << 8;

    /// `ACL_READ_DATA` / `ACL_LIST_DIRECTORY`
    pub const PERM_READ_DATA: u64 = 1 << 1;
    /// `ACL_WRITE_DATA` / `ACL_ADD_FILE`
    pub const PERM_WRITE_DATA: u64 = 1 << 2;
    /// `ACL_EXECUTE` / `ACL_SEARCH`
    pub const PERM_EXECUTE: u64 = 1 << 3;
    /// `ACL_DELETE` (this directory itself)
    pub const PERM_DELETE: u64 = 1 << 4;
    /// `ACL_APPEND_DATA` / `ACL_ADD_SUBDIRECTORY`
    pub const PERM_APPEND_DATA: u64 = 1 << 5;
    /// `ACL_DELETE_CHILD`
    pub const PERM_DELETE_CHILD: u64 = 1 << 6;
    /// `ACL_READ_ATTRIBUTES`
    pub const PERM_READ_ATTRIBUTES: u64 = 1 << 7;
    /// `ACL_WRITE_ATTRIBUTES`
    pub const PERM_WRITE_ATTRIBUTES: u64 = 1 << 8;
    /// `ACL_READ_EXTATTRIBUTES`
    pub const PERM_READ_EXTATTRIBUTES: u64 = 1 << 9;
    /// `ACL_WRITE_EXTATTRIBUTES`
    pub const PERM_WRITE_EXTATTRIBUTES: u64 = 1 << 10;
    /// `ACL_READ_SECURITY`
    pub const PERM_READ_SECURITY: u64 = 1 << 11;
    /// `ACL_WRITE_SECURITY`
    pub const PERM_WRITE_SECURITY: u64 = 1 << 12;
    /// `ACL_CHANGE_OWNER`
    pub const PERM_CHANGE_OWNER: u64 = 1 << 13;
    /// `ACL_SYNCHRONIZE`
    pub const PERM_SYNCHRONIZE: u64 = 1 << 20;

    /// Every right that lets a principal mutate the directory's namespace
    /// or the directory itself. A `group:everyone allow
    /// add_file,search,delete_child` entry carries exactly
    /// `PERM_WRITE_DATA | PERM_EXECUTE | PERM_DELETE_CHILD` plus nothing
    /// else, so `write_class` catches it through `add_file` and
    /// `delete_child` alone.
    pub const WRITE_CLASS: u64 = PERM_WRITE_DATA
        | PERM_DELETE
        | PERM_APPEND_DATA
        | PERM_DELETE_CHILD
        | PERM_WRITE_ATTRIBUTES
        | PERM_WRITE_EXTATTRIBUTES
        | PERM_WRITE_SECURITY
        | PERM_CHANGE_OWNER;

    /// Every right the current Darwin ABI defines. An `allow` entry with
    /// any bit outside this set was written by a kernel that understands
    /// rights this build does not; the policy refuses rather than guess
    /// (fail closed). `deny` entries cannot add rights, so unknown bits
    /// there are not a grant and do not refuse.
    pub const PERM_KNOWN: u64 = WRITE_CLASS
        | PERM_READ_DATA
        | PERM_EXECUTE
        | PERM_READ_ATTRIBUTES
        | PERM_READ_EXTATTRIBUTES
        | PERM_READ_SECURITY
        | PERM_SYNCHRONIZE;

    /// `sys/mount.h` `MNT_IGNORE_OWNERSHIP`: the VFS ignores all
    /// ownership information, so every path appears owned by the caller
    /// and permission bits are not enforced at all.
    pub const MNT_IGNORE_OWNERSHIP: u32 = 0x0020_0000;
}

/// A Darwin kauth subject UUID (`guid_t`), byte-exact as
/// `acl_get_qualifier`/`mbr_uid_to_uuid` produce it.
pub type Uuid = [u8; 16];

/// Verdict on one explicit Darwin ACL entry, from the facts read off a
/// descriptor. `Ok` is a violation reason, `None` accepts the entry:
///
/// - `deny` entries only subtract rights and can never enable a write.
/// - `allow` entries with rights outside the known set refuse before
///   anything else is considered.
/// - inherit-only entries never apply to this object, so whatever they
///   grant cannot be exercised here.
/// - read-class `allow` entries are accepted; the mode-bit policy
///   deliberately accepts group/other read+execute for the same reason.
/// - a write-class `allow` entry is accepted only when its subject is
///   exactly the trusted owner's own UUID; every other subject — named
///   users, owning group, named groups, `everyone`, well-known
///   identities, or an entry without a usable qualifier — refuses. This
///   is the check the mode bits cannot make: `group:everyone allow
///   add_file` leaves `st_mode` at `0700` while any principal can create
///   entries.
///
/// When `owner_uuid` cannot be resolved (`None`), every write-class grant
/// refuses: the policy never assumes a subject is safe.
pub fn darwin_entry_violation(
    tag: i32,
    perm_raw: u64,
    qualifier: Option<&Uuid>,
    owner_uuid: Option<&Uuid>,
    applies_to_this_object: bool,
) -> Option<&'static str> {
    if tag == darwin_abi::ACL_EXTENDED_DENY {
        return None;
    }
    if tag != darwin_abi::ACL_EXTENDED_ALLOW {
        return Some("has an entry type outside allow/deny");
    }
    if perm_raw & !darwin_abi::PERM_KNOWN != 0 {
        return Some("has an allow entry with rights outside the known set");
    }
    if !applies_to_this_object {
        return None;
    }
    if perm_raw & darwin_abi::WRITE_CLASS == 0 {
        return None;
    }
    match (qualifier, owner_uuid) {
        (Some(q), Some(o)) if q == o => None,
        _ => Some(
            "has an allow entry granting write-class rights to a principal other than the trusted owner",
        ),
    }
}

/// Verify the platform-specific half of the exclusive-ownership invariant
/// on a pinned descriptor (the mode-bit half lives in the server's
/// `ownership.rs`). Read-only: nothing is ever modified to make this pass.
/// Every unresolvable case is a refusal with the reason.
pub fn verify_descriptor(file: &File) -> Result<(), String> {
    verify_fd(file.as_raw_fd())
}

#[cfg(target_vendor = "apple")]
fn verify_fd(fd: std::os::unix::io::RawFd) -> Result<(), String> {
    darwin::verify(fd)
}

#[cfg(target_os = "linux")]
fn verify_fd(fd: std::os::unix::io::RawFd) -> Result<(), String> {
    linux::verify(fd)
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn verify_fd(_fd: std::os::unix::io::RawFd) -> Result<(), String> {
    Err("ownership semantics cannot be verified on this platform; refusing (fail closed)".into())
}

#[cfg(test)]
mod tests {
    use super::{Uuid, darwin_abi as abi, darwin_entry_violation};

    fn owner_uuid() -> Uuid {
        // The synthesized form for uid 4242: prefix + big-endian id.
        let mut u = [
            0xff, 0xee, 0xee, 0xee, 0xdd, 0xdd, 0xcc, 0xcc, 0xbb, 0xbb, 0xaa, 0xaa, 0, 0, 0, 0,
        ];
        u[12..].copy_from_slice(&4242u32.to_be_bytes());
        u
    }

    fn gate_probe_acl() -> u64 {
        // `group:everyone allow add_file,search,delete_child` — the exact
        // acceptance reproduced in the gate review: 0x4c on the single
        // entry, read back fresh from the kernel.
        abi::PERM_WRITE_DATA | abi::PERM_EXECUTE | abi::PERM_DELETE_CHILD
    }

    /// The M03 acceptance: an allow entry granting create/remove rights to
    /// a non-owner subject is a violation, while the same rights on the
    /// trusted owner's own entry are not.
    #[test]
    fn write_class_grants_to_any_principal_but_the_trusted_owner_refuse() {
        let owner = owner_uuid();
        let everyone: Uuid = [
            0xff, 0xee, 0xee, 0xee, 0xdd, 0xdd, 0xcc, 0xcc, 0xbb, 0xbb, 0xaa, 0xaa, 0xff, 0xff,
            0xff, 0xfe,
        ];
        assert_eq!(
            darwin_entry_violation(
                abi::ACL_EXTENDED_ALLOW,
                gate_probe_acl(),
                Some(&everyone),
                Some(&owner),
                true
            ),
            Some(
                "has an allow entry granting write-class rights to a principal other than the trusted owner"
            )
        );
        // No qualifier (unreadable subject), unresolvable owner, or a
        // well-known identity: all refuse.
        assert!(
            darwin_entry_violation(
                abi::ACL_EXTENDED_ALLOW,
                gate_probe_acl(),
                None,
                Some(&owner),
                true
            )
            .is_some()
        );
        assert!(
            darwin_entry_violation(
                abi::ACL_EXTENDED_ALLOW,
                gate_probe_acl(),
                Some(&everyone),
                None,
                true
            )
            .is_some()
        );
        // The trusted owner's own entry grants nothing a non-owner could
        // use: accepted.
        assert_eq!(
            darwin_entry_violation(
                abi::ACL_EXTENDED_ALLOW,
                gate_probe_acl(),
                Some(&owner),
                Some(&owner),
                true
            ),
            None
        );
        // A synthesized neighboring uid is never confused with the owner.
        let mut other = owner;
        other[15] = other[15].wrapping_add(1);
        assert!(
            darwin_entry_violation(
                abi::ACL_EXTENDED_ALLOW,
                gate_probe_acl(),
                Some(&other),
                Some(&owner),
                true
            )
            .is_some()
        );
    }

    /// Every write-class right alone is a namespace or directory
    /// modification; every read-class right alone is not. The exact bits
    /// of `WRITE_CLASS`/`PERM_KNOWN` are pinned here so a header drift
    /// cannot silently widen or narrow the policy.
    #[test]
    fn the_write_and_known_masks_are_exact_and_complete() {
        assert_eq!(abi::WRITE_CLASS, 0x3574);
        assert_eq!(abi::PERM_KNOWN, 0x103_FFE);
        let owner = owner_uuid();
        for (bit, name) in [
            (abi::PERM_WRITE_DATA, "add_file"),
            (abi::PERM_DELETE, "delete"),
            (abi::PERM_APPEND_DATA, "add_subdirectory"),
            (abi::PERM_DELETE_CHILD, "delete_child"),
            (abi::PERM_WRITE_ATTRIBUTES, "write_attributes"),
            (abi::PERM_WRITE_EXTATTRIBUTES, "write_extattributes"),
            (abi::PERM_WRITE_SECURITY, "write_security"),
            (abi::PERM_CHANGE_OWNER, "change_owner"),
        ] {
            assert!(
                darwin_entry_violation(abi::ACL_EXTENDED_ALLOW, bit, None, Some(&owner), true)
                    .is_some(),
                "{name} must refuse"
            );
            assert_eq!(abi::WRITE_CLASS & bit, bit, "{name} is write-class");
        }
        for (bit, name) in [
            (abi::PERM_READ_DATA, "read_data/list_directory"),
            (abi::PERM_EXECUTE, "execute/search"),
            (abi::PERM_READ_ATTRIBUTES, "read_attributes"),
            (abi::PERM_READ_EXTATTRIBUTES, "read_extattributes"),
            (abi::PERM_READ_SECURITY, "read_security"),
            (abi::PERM_SYNCHRONIZE, "synchronize"),
        ] {
            assert_eq!(
                darwin_entry_violation(abi::ACL_EXTENDED_ALLOW, bit, None, Some(&owner), true),
                None,
                "{name} must be accepted"
            );
            assert_eq!(abi::WRITE_CLASS & bit, 0, "{name} is read-class");
        }
        // The gate-probe combination is caught by the named bits.
        assert!(
            darwin_entry_violation(
                abi::ACL_EXTENDED_ALLOW,
                gate_probe_acl(),
                None,
                Some(&owner),
                true
            )
            .is_some()
        );
    }

    /// Deny entries can only subtract; inherit-only entries never apply to
    /// this object; unknown entry types and unknown rights refuse before
    /// anything else is considered.
    #[test]
    fn deny_and_inherit_only_accept_unknown_types_and_rights_refuse() {
        let owner = owner_uuid();
        let everyone: Uuid = [
            0xff, 0xee, 0xee, 0xee, 0xdd, 0xdd, 0xcc, 0xcc, 0xbb, 0xbb, 0xaa, 0xaa, 0xff, 0xff,
            0xff, 0xfe,
        ];
        // Deny write-class rights to everyone: cannot grant, accepted.
        assert_eq!(
            darwin_entry_violation(
                abi::ACL_EXTENDED_DENY,
                gate_probe_acl(),
                Some(&everyone),
                Some(&owner),
                true
            ),
            None
        );
        // Deny with rights outside the known set: still only a
        // restriction, accepted.
        assert_eq!(
            darwin_entry_violation(
                abi::ACL_EXTENDED_DENY,
                1 << 63,
                Some(&everyone),
                Some(&owner),
                true
            ),
            None
        );
        // An inherit-only allow entry is not evaluated on this object.
        assert_eq!(
            darwin_entry_violation(
                abi::ACL_EXTENDED_ALLOW,
                gate_probe_acl(),
                Some(&everyone),
                Some(&owner),
                false
            ),
            None
        );
        // Undefined and out-of-range tag types refuse.
        assert!(darwin_entry_violation(0, 0, None, Some(&owner), true).is_some());
        assert!(darwin_entry_violation(3, 0, None, Some(&owner), true).is_some());
        // Allow with an unknown right refuses even for the owner's own
        // subject: the policy refuses rather than guess.
        assert!(
            darwin_entry_violation(
                abi::ACL_EXTENDED_ALLOW,
                1 << 30,
                Some(&owner),
                Some(&owner),
                true
            )
            .is_some()
        );
        assert!(
            darwin_entry_violation(
                abi::ACL_EXTENDED_ALLOW,
                1 << 63,
                Some(&owner),
                Some(&owner),
                true
            )
            .is_some()
        );
    }
}
