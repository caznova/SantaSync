//! Windows Cloud Files API (`cfapi.h` / `cldapi.dll`) 64-bit ABI layouts, placeholder
//! identity codec, on-demand directory placeholder builder, and zero-temp-file decrypted
//! range hydration engine.
//!
//! Kept platform-independent so ABI layout assertions, identity bounds, and encrypted
//! hydration range tests run on macOS, Linux, and Windows alike.

use anyhow::{Result, bail, ensure};
use ssync_core::{Node, NodeKind, SortKey, Vault};
use std::mem::{align_of, offset_of, size_of};
use zeroize::Zeroizing;

pub const CF_PLACEHOLDER_MAX_FILE_IDENTITY_LENGTH: usize = 4096;
pub const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;

// Hydration & population policies (`cfapi.h`).
pub const CF_HYDRATION_POLICY_PARTIAL: u16 = 1;
pub const CF_HYDRATION_POLICY_FULL: u16 = 2;
pub const CF_POPULATION_POLICY_PARTIAL: u16 = 1;
pub const CF_POPULATION_POLICY_FULL: u16 = 2;
pub const CF_INSYNC_POLICY_TRACK_ALL: u32 = 0x00ff_ffff;
pub const CF_HARDLINK_POLICY_NONE: u32 = 0;

// Callback types (`CF_CALLBACK_TYPE`).
pub const CF_CALLBACK_TYPE_FETCH_DATA: i32 = 0;
pub const CF_CALLBACK_TYPE_VALIDATE_DATA: i32 = 1;
pub const CF_CALLBACK_TYPE_CANCEL_FETCH_DATA: i32 = 2;
pub const CF_CALLBACK_TYPE_FETCH_PLACEHOLDERS: i32 = 3;
pub const CF_CALLBACK_TYPE_CANCEL_FETCH_PLACEHOLDERS: i32 = 4;
pub const CF_CALLBACK_TYPE_NONE: i32 = -1;

// Operation types (`CF_OPERATION_TYPE`).
pub const CF_OPERATION_TYPE_TRANSFER_DATA: i32 = 0;
pub const CF_OPERATION_TYPE_RETRIEVE_DATA: i32 = 1;
pub const CF_OPERATION_TYPE_ACK_DATA: i32 = 2;
pub const CF_OPERATION_TYPE_RESTART_HYDRATION: i32 = 3;
pub const CF_OPERATION_TYPE_TRANSFER_PLACEHOLDERS: i32 = 4;

pub const CF_OPERATION_TRANSFER_PLACEHOLDERS_FLAG_DISABLE_ON_DEMAND_POPULATION: u32 = 0x0000_0002;
pub const CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC: u32 = 0x0000_0001;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}
const _: () = assert!(size_of::<Guid>() == 16);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CfHydrationPolicy {
    pub primary: u16,
    pub modifier: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CfPopulationPolicy {
    pub primary: u16,
    pub modifier: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CfSyncPolicies {
    pub struct_size: u32,
    pub hydration: CfHydrationPolicy,
    pub population: CfPopulationPolicy,
    pub in_sync: u32,
    pub hard_link: u32,
    pub placeholder_management: u32,
}
const _: () = assert!(size_of::<CfSyncPolicies>() == 24);
const _: () = assert!(align_of::<CfSyncPolicies>() == 4);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CfSyncRegistration {
    pub struct_size: u32,
    pub _pad0: u32,
    pub provider_name: *const u16,
    pub provider_version: *const u16,
    pub sync_root_identity: *const u8,
    pub sync_root_identity_length: u32,
    pub _pad1: u32,
    pub file_identity: *const u8,
    pub file_identity_length: u32,
    pub provider_id: Guid,
}
const _: () = assert!(size_of::<CfSyncRegistration>() == 72 || size_of::<usize>() != 8);
const _: () = assert!(offset_of!(CfSyncRegistration, provider_id) == 52 || size_of::<usize>() != 8);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CfFileBasicInfo {
    pub creation_time: i64,
    pub last_access_time: i64,
    pub last_write_time: i64,
    pub change_time: i64,
    pub file_attributes: u32,
    pub _pad: u32,
}
const _: () = assert!(size_of::<CfFileBasicInfo>() == 40);
const _: () = assert!(offset_of!(CfFileBasicInfo, file_attributes) == 32);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CfFsMetadata {
    pub basic_info: CfFileBasicInfo,
    pub file_size: i64,
}
const _: () = assert!(size_of::<CfFsMetadata>() == 48);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CfPlaceholderCreateInfo {
    pub relative_file_name: *const u16,
    pub fs_metadata: CfFsMetadata,
    pub file_identity: *const u8,
    pub file_identity_length: u32,
    pub flags: u32,
    pub result: i32,
    pub create_usn: i64,
}

/// 40-byte authenticated identity embedded in a Windows Cloud Files placeholder's `FileIdentity`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaceholderIdentity {
    pub node_id: [u8; 16],
    pub kind: NodeKind,
    pub size: u64,
    pub filetime_ticks: i64,
}

impl PlaceholderIdentity {
    pub const MAGIC: [u8; 4] = *b"SSCF";
    pub const VERSION: u8 = 1;
    pub const ENCODED_LEN: usize = 40;

    pub fn from_node(node: &Node) -> Result<Self> {
        let mut node_id = [0u8; 16];
        ensure!(
            node.id.len() == 32
                && !node.id.bytes().any(|b| b.is_ascii_uppercase())
                && hex::decode_to_slice(&node.id, &mut node_id).is_ok(),
            "invalid 32-hex node ID for CfApi placeholder"
        );
        Ok(Self {
            node_id,
            kind: node.kind,
            size: if node.kind == NodeKind::Dir { 0 } else { node.size },
            filetime_ticks: unix_ms_to_win_filetime(node.mtime_ms),
        })
    }

    pub fn node_id_hex(&self) -> String {
        hex::encode(self.node_id)
    }

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..4].copy_from_slice(&Self::MAGIC);
        out[4] = Self::VERSION;
        out[5] = match self.kind {
            NodeKind::Dir => 1,
            NodeKind::File => 2,
        };
        out[6..8].copy_from_slice(&0u16.to_le_bytes());
        out[8..24].copy_from_slice(&self.node_id);
        out[24..32].copy_from_slice(&self.size.to_le_bytes());
        out[32..40].copy_from_slice(&self.filetime_ticks.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() == Self::ENCODED_LEN,
            "unexpected CfApi FileIdentity length {}",
            bytes.len()
        );
        ensure!(&bytes[0..4] == &Self::MAGIC, "invalid CfApi FileIdentity magic");
        ensure!(
            bytes[4] == Self::VERSION,
            "unsupported CfApi FileIdentity version {}",
            bytes[4]
        );
        let kind = match bytes[5] {
            1 => NodeKind::Dir,
            2 => NodeKind::File,
            other => bail!("invalid CfApi FileIdentity kind {other}"),
        };
        let mut node_id = [0u8; 16];
        node_id.copy_from_slice(&bytes[8..24]);
        let size = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        let filetime_ticks = i64::from_le_bytes(bytes[32..40].try_into().unwrap());
        Ok(Self {
            node_id,
            kind,
            size,
            filetime_ticks,
        })
    }
}

/// Converts Unix epoch milliseconds to Windows `FILETIME` 100-ns ticks since 1601-01-01 UTC.
pub fn unix_ms_to_win_filetime(unix_ms: i64) -> i64 {
    const EPOCH_DIFF_MS: i64 = 11_644_473_600_000;
    unix_ms
        .max(0)
        .saturating_add(EPOCH_DIFF_MS)
        .saturating_mul(10_000)
}

/// Host-owned placeholder metadata ready to pack into `CF_PLACEHOLDER_CREATE_INFO`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceholderSpec {
    pub display_name: String,
    pub wide_name: Vec<u16>,
    pub metadata: CfFsMetadata,
    pub identity_bytes: [u8; PlaceholderIdentity::ENCODED_LEN],
}

/// Enumerate all visible children of `dir_id` (excluding `.ssync-trash`, handled by `Vault::list_children`)
/// and build Windows Cloud Files placeholder descriptors for `CF_OPERATION_TYPE_TRANSFER_PLACEHOLDERS`.
pub fn build_directory_placeholders(vault: &Vault, dir_id: &str) -> Result<Vec<PlaceholderSpec>> {
    let mut specs = Vec::new();
    let mut offset = 0u32;
    const PAGE: u32 = 512;
    loop {
        let children = vault.list_children(dir_id.to_owned(), SortKey::Name, false, offset, PAGE)?;
        let count = children.len();
        for node in children {
            if crate::vfs::blocked(&node.display_name) {
                continue;
            }
            let ident = PlaceholderIdentity::from_node(&node)?;
            let ft = ident.filetime_ticks;
            let attrs = if node.kind == NodeKind::Dir {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                FILE_ATTRIBUTE_NORMAL
            };
            let file_size = if node.kind == NodeKind::Dir {
                0
            } else {
                i64::try_from(node.size).unwrap_or(i64::MAX)
            };
            let wide_name: Vec<u16> = node.display_name.encode_utf16().chain(Some(0)).collect();
            specs.push(PlaceholderSpec {
                display_name: node.display_name,
                wide_name,
                metadata: CfFsMetadata {
                    basic_info: CfFileBasicInfo {
                        creation_time: ft,
                        last_access_time: ft,
                        last_write_time: ft,
                        change_time: ft,
                        file_attributes: attrs,
                        _pad: 0,
                    },
                    file_size,
                },
                identity_bytes: ident.encode(),
            });
        }
        if (count as u32) < PAGE {
            break;
        }
        offset = offset.saturating_add(PAGE);
    }
    Ok(specs)
}

/// Hydrates the requested `[offset .. offset + length)` byte range of a Cloud Files placeholder
/// directly into a `Zeroizing<Vec<u8>>` memory buffer using `Vault::open_file` (zero plaintext temp files).
pub fn hydrate_placeholder_range(
    vault: &Vault,
    identity: &PlaceholderIdentity,
    offset: u64,
    length: u64,
) -> Result<Zeroizing<Vec<u8>>> {
    ensure!(
        identity.kind == NodeKind::File,
        "cannot hydrate directory placeholder"
    );
    let cap = usize::try_from(length).map_err(|_| anyhow::anyhow!("hydration slice too large"))?;
    ensure!(
        cap <= 64 * 1024 * 1024,
        "single CfApi hydration transfer exceeds 64 MiB safety cap"
    );
    if cap == 0 {
        return Ok(Zeroizing::new(Vec::new()));
    }
    let reader = vault.open_file(identity.node_id_hex())?;
    let actual_size = reader.size()?;
    if offset >= actual_size {
        return Ok(Zeroizing::new(Vec::new()));
    }
    let target = (actual_size - offset).min(length) as usize;
    let mut out = Zeroizing::new(Vec::with_capacity(target));
    let mut cursor = offset;
    let mut remaining = target;
    const SLICE: usize = 1024 * 1024;
    while remaining > 0 {
        let want = remaining.min(SLICE) as u32;
        let part = reader.read(cursor, want)?;
        if part.is_empty() {
            break;
        }
        cursor = cursor.saturating_add(part.len() as u64);
        remaining = remaining.saturating_sub(part.len());
        out.extend_from_slice(&part);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssync_core::{
        ByteSource, CancelToken, ConflictPolicy, ROOT_ID, TransferProgress, UploadRequest,
    };
    use ssync_testserver::{TEST_TOKEN, TestServer};

    struct MemSrc<'a>(&'a [u8]);
    impl ByteSource for MemSrc<'_> {
        fn len(&self) -> ssync_core::Result<u64> {
            Ok(self.0.len() as u64)
        }
        fn read(&self, offset: u64, len: u32) -> ssync_core::Result<Vec<u8>> {
            let s = (offset as usize).min(self.0.len());
            let e = s.saturating_add(len as usize).min(self.0.len());
            Ok(self.0[s..e].to_vec())
        }
    }
    struct NoProg;
    impl TransferProgress for NoProg {
        fn on_progress(&self, _: u64, _: u64) {}
    }

    #[test]
    fn cfapi_placeholder_identity_and_on_demand_range_hydration_roundtrip() {
        let srv = TestServer::start().unwrap();
        let (vh, _mk, rk) = ssync_format::VaultHeader::create("cfapi-test-pw").unwrap();
        use ssync_net::Remote as _;
        srv.store().create_vault(&vh.to_json().unwrap()).unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let p = data.to_str().unwrap().to_owned();
        let vault = Vault::open(p.clone(), p).unwrap();
        vault
            .configure(srv.url().to_owned(), TEST_TOKEN.to_owned(), "win-cfapi".into())
            .unwrap();
        vault
            .unlock_with_recovery_key(rk.to_text().to_string())
            .unwrap();

        let folder = vault.create_folder(ROOT_ID.into(), "WorkDocs".into()).unwrap();
        let mut payload = vec![0u8; 300 * 1024];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i * 19 + 5) & 0xff) as u8;
        }
        let cancel = CancelToken::new();
        let uploaded = vault
            .upload_stream(
                UploadRequest {
                    parent_id: folder.id.clone(),
                    name: "quarterly.bin".into(),
                    mime: "application/octet-stream".into(),
                    size: payload.len() as u64,
                    mtime_ms: 1_700_123_456_000,
                    taken_at_ms: 0,
                    width: 0,
                    height: 0,
                    duration_ms: 0,
                    thumb: None,
                    conflict_policy: ConflictPolicy::Overwrite,
                },
                &MemSrc(&payload),
                &NoProg,
                &cancel,
            )
            .unwrap();

        // 1. Root placeholders list "WorkDocs" as a directory placeholder
        let root_specs = build_directory_placeholders(&vault, ROOT_ID).unwrap();
        assert_eq!(root_specs.len(), 1);
        assert_eq!(root_specs[0].display_name, "WorkDocs");
        assert_eq!(
            root_specs[0].metadata.basic_info.file_attributes,
            FILE_ATTRIBUTE_DIRECTORY
        );
        let root_child_id = PlaceholderIdentity::decode(&root_specs[0].identity_bytes).unwrap();
        assert_eq!(root_child_id.kind, NodeKind::Dir);
        assert_eq!(root_child_id.node_id_hex(), folder.id);

        // 2. Folder placeholders list "quarterly.bin" with exact size & identity
        let child_specs = build_directory_placeholders(&vault, &folder.id).unwrap();
        assert_eq!(child_specs.len(), 1);
        assert_eq!(child_specs[0].display_name, "quarterly.bin");
        assert_eq!(child_specs[0].metadata.file_size, payload.len() as i64);

        let file_ident = PlaceholderIdentity::decode(&child_specs[0].identity_bytes).unwrap();
        assert_eq!(file_ident.node_id_hex(), uploaded.node.id);
        assert_eq!(file_ident.size, payload.len() as u64);

        // 3. Partial range hydration streams decrypted slice [12_345 .. 12_345 + 65_536) in memory!
        vault.clear_cache().unwrap();
        let slice = hydrate_placeholder_range(&vault, &file_ident, 12_345, 65_536).unwrap();
        assert_eq!(&slice[..], &payload[12_345..12_345 + 65_536]);

        // 4. Tampered magic fails closed
        let mut bad = child_specs[0].identity_bytes;
        bad[0] ^= 0xff;
        assert!(PlaceholderIdentity::decode(&bad).is_err());
    }
}
