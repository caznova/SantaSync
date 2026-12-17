//! The Darwin ACL and mount-flag C API, declared locally: `libc` does not
//! expose the Apple `acl_*` functions. Signatures mirror
//! `<sys/acl.h>`/`<membership.h>` exactly. This is the only module in the
//! workspace that contains `unsafe`, confined to these declarations and
//! their call sites in `darwin.rs`.

#![allow(unsafe_code)]

use std::os::raw::{c_int, c_void};

pub type Acl = *mut c_void;
pub type AclEntry = *mut c_void;

// <sys/acl.h>: an acl_t/acl_entry_t is an opaque malloc'd handle.
unsafe extern "C" {
    /// Read a file's or directory's explicit ACL of the given type from an
    /// already-open descriptor. Returns NULL with `ENOENT` when the object
    /// carries no explicit ACL (the mode bits then carry the entire
    /// grant); other NULL cases are errors.
    pub fn acl_get_fd_np(fd: c_int, acl_type: c_int) -> Acl;
    /// Release an acl_t.
    pub fn acl_free(acl: Acl) -> c_int;
    /// Walk the entries of a fully materialized (userspace) ACL: 0 on
    /// success, non-zero after the last entry. There is no kernel
    /// round-trip per entry, so a non-zero return after the first
    /// `ACL_FIRST_ENTRY` is the documented end-of-list, not an I/O error.
    pub fn acl_get_entry(acl: Acl, entry_id: c_int, entry: *mut AclEntry) -> c_int;
    /// `ACL_EXTENDED_ALLOW` / `ACL_EXTENDED_DENY`.
    pub fn acl_get_tag_type(entry: AclEntry, tag_type: *mut c_int) -> c_int;
    /// The raw 64-bit right mask of an entry (macOS 10.7+), including any
    /// right this build does not know.
    pub fn acl_get_permset_mask_np(entry: AclEntry, mask: *mut u64) -> c_int;
    /// The entry's flag set (inheritance flags).
    pub fn acl_get_flagset_np(obj: *mut c_void, flagset: *mut *mut c_void) -> c_int;
    /// 1 when the flag is set, 0 when not, -1 on error.
    pub fn acl_get_flag_np(flagset: *mut c_void, flag: c_int) -> c_int;
    /// The entry's subject UUID (16 bytes, malloc'd; released with
    /// `free(3)`), or NULL when the entry has no qualifier.
    pub fn acl_get_qualifier(entry: AclEntry) -> *mut c_void;

    /// <membership.h>: the current directory-record or synthesized UUID
    /// of a uid. Synthesized form: `ffffeeee-dddd-cccc-bbbb-aaaa` +
    /// big-endian id.
    pub fn mbr_uid_to_uuid(uid: u32, uuid: *mut [u8; 16]) -> c_int;
}

// Test support only (used to build disposable-fixture ACLs in the tests
// below): writing an explicit ACL back to an open descriptor, entry
// construction, and the raw right-mask setter the kernel rejects for
// undefined bits.
#[cfg(test)]
unsafe extern "C" {
    /// Write an explicit ACL back to an open descriptor.
    pub fn acl_set_fd_np(fd: c_int, acl: Acl, acl_type: c_int) -> c_int;
    /// Create an empty ACL with room for `count` entries.
    pub fn acl_init(count: c_int) -> Acl;
    /// Append a new entry to an ACL (`acl_t *` takes the handle's address).
    pub fn acl_create_entry(acl: *mut Acl, entry: *mut AclEntry) -> c_int;
    /// Set an entry's allow/deny tag.
    pub fn acl_set_tag_type(entry: AclEntry, tag_type: c_int) -> c_int;
    /// Set an entry's raw right mask.
    pub fn acl_set_permset_mask_np(entry: AclEntry, mask: u64) -> c_int;
    /// Set an entry's 16-byte subject UUID.
    pub fn acl_set_qualifier(entry: AclEntry, qualifier: *const c_void) -> c_int;
}
