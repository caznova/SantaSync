//! WinFsp ABI structs (`inc/winfsp/fsctl.h`) and safe `FSP_FSCTL_DIR_INFO` packing.
//! Kept platform-independent so layout assertions and bounds tests run on every host.
use crate::vfs::MAX_COMPONENT_LEN;
use std::mem::{align_of, offset_of, size_of};
use std::ptr;

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileInfo {
    pub file_attributes: u32,
    pub reparse_tag: u32,
    pub allocation_size: u64,
    pub file_size: u64,
    pub creation_time: u64,
    pub last_access_time: u64,
    pub last_write_time: u64,
    pub change_time: u64,
    pub index_number: u64,
    pub hard_links: u32,
    pub ea_size: u32,
}
const _: () = assert!(size_of::<FileInfo>() == 72);
const _: () = assert!(align_of::<FileInfo>() == 8);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VolumeInfo {
    pub total_size: u64,
    pub free_size: u64,
    pub volume_label_length: u16,
    pub volume_label: [u16; 32],
}
const _: () = assert!(size_of::<VolumeInfo>() == 88);
const _: () = assert!(offset_of!(VolumeInfo, volume_label_length) == 16);
const _: () = assert!(offset_of!(VolumeInfo, volume_label) == 18);

#[repr(C)]
pub struct DirInfo {
    pub size: u16,
    pub _pad: [u8; 6],
    pub file_info: FileInfo,
    pub next_offset: [u8; 24],
    pub name: [u16; 0],
}
pub const DIR_INFO_HEADER_SIZE: usize = offset_of!(DirInfo, name);
const _: () = assert!(size_of::<DirInfo>() == 104);
const _: () = assert!(align_of::<DirInfo>() == 8);
const _: () = assert!(offset_of!(DirInfo, file_info) == 8);
const _: () = assert!(offset_of!(DirInfo, next_offset) == 80);
const _: () = assert!(DIR_INFO_HEADER_SIZE == 104);

#[repr(C)]
pub struct VolumeParams {
    pub version: u16,
    pub sector_size: u16,
    pub sectors_per_alloc: u16,
    pub max_component: u16,
    pub volume_creation_time: u64,
    pub volume_serial: u32,
    pub transact_timeout: u32,
    pub irp_timeout: u32,
    pub irp_capacity: u32,
    pub file_info_timeout: u32,
    pub flags0: u32,
    pub prefix: [u16; 192],
    pub fs_name: [u16; 16],
    pub v1_flags: u32,
    pub volume_info_timeout: u32,
    pub dir_info_timeout: u32,
    pub security_timeout: u32,
    pub stream_info_timeout: u32,
    pub ea_timeout: u32,
    pub fsext_control_code: u32,
    pub reserved32: u32,
    pub reserved64: [u64; 2],
}
const _: () = assert!(size_of::<VolumeParams>() == 504);

impl Default for VolumeParams {
    fn default() -> Self {
        Self {
            version: 0,
            sector_size: 0,
            sectors_per_alloc: 0,
            max_component: 0,
            volume_creation_time: 0,
            volume_serial: 0,
            transact_timeout: 0,
            irp_timeout: 0,
            irp_capacity: 0,
            file_info_timeout: 0,
            flags0: 0,
            prefix: [0; 192],
            fs_name: [0; 16],
            v1_flags: 0,
            volume_info_timeout: 0,
            dir_info_timeout: 0,
            security_timeout: 0,
            stream_info_timeout: 0,
            ea_timeout: 0,
            fsext_control_code: 0,
            reserved32: 0,
            reserved64: [0; 2],
        }
    }
}

/// Packs one `FSP_FSCTL_DIR_INFO` into an 8-byte-aligned buffer (`Vec<u64>`).
/// Matches WinFsp `memfs`: `Size = sizeof(FSP_FSCTL_DIR_INFO) + wcslen(name) * 2`
/// with no trailing NUL. Rejects empty names or names exceeding `MAX_COMPONENT_LEN` (255)
/// UTF-16 code units, preventing `u16` truncation or heap buffer overflow.
pub fn pack_dir_info(name: &str, file_info: FileInfo) -> Option<Vec<u64>> {
    let wide_name: Vec<u16> = name.encode_utf16().collect();
    if wide_name.is_empty() || wide_name.len() > MAX_COMPONENT_LEN {
        return None;
    }
    let name_bytes = wide_name.len().checked_mul(2)?;
    let byte_len = DIR_INFO_HEADER_SIZE.checked_add(name_bytes)?;
    let size = u16::try_from(byte_len).ok()?;
    let words_len = byte_len.div_ceil(size_of::<u64>());
    let mut words = vec![0u64; words_len];
    let info = words.as_mut_ptr() as *mut DirInfo;
    unsafe {
        (*info).size = size;
        (*info).file_info = file_info;
        (*info).next_offset = [0; 24];
        ptr::copy_nonoverlapping(
            wide_name.as_ptr(),
            (*info).name.as_mut_ptr(),
            wide_name.len(),
        );
    }
    Some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_packed_name(words: &[u64]) -> (u16, FileInfo, Vec<u16>) {
        let info = words.as_ptr() as *const DirInfo;
        assert_eq!((info as usize) % align_of::<DirInfo>(), 0);
        let size = unsafe { (*info).size };
        let file_info = unsafe { (*info).file_info };
        let name_bytes = usize::from(size) - DIR_INFO_HEADER_SIZE;
        assert_eq!(name_bytes % 2, 0);
        let units = name_bytes / 2;
        let name_ptr = unsafe { (*info).name.as_ptr() };
        let name = unsafe { std::slice::from_raw_parts(name_ptr, units) }.to_vec();
        (size, file_info, name)
    }

    #[test]
    fn dir_info_packing_bounds_and_roundtrip() {
        let fi = FileInfo {
            file_attributes: 0x2000,
            file_size: 42,
            index_number: 7,
            ..Default::default()
        };

        // Empty name is refused.
        assert!(pack_dir_info("", fi).is_none());

        // 1 UTF-16 unit: exact size 106, no trailing NUL.
        let one = pack_dir_info("a", fi).expect("1-unit name must pack");
        let (sz1, fi1, u1) = decode_packed_name(&one);
        assert_eq!(sz1, 104 + 2);
        assert_eq!(fi1, fi);
        assert_eq!(u1, vec!['a' as u16]);

        // 255 UTF-16 units (max_component): exact size 104 + 510 = 614, no trailing NUL.
        let max_name = "x".repeat(255);
        let max = pack_dir_info(&max_name, fi).expect("255-unit name must pack");
        let (sz255, fi255, u255) = decode_packed_name(&max);
        assert_eq!(sz255, 104 + 255 * 2);
        assert_eq!(fi255, fi);
        assert_eq!(u255.len(), 255);
        assert!(u255.iter().all(|&c| c == 'x' as u16));

        // 256 and 40,000 UTF-16 units: refused (no u16 truncation or overflow).
        assert!(pack_dir_info(&"y".repeat(256), fi).is_none());
        assert!(pack_dir_info(&"z".repeat(40_000), fi).is_none());
    }
}
