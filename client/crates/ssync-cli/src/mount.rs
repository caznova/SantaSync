//! Pure-Rust FUSE (`7.31` wire protocol) encrypted vault mount for Linux (`ssync mount`),
//! with a host-portable `VaultFuseFs` state machine tested across macOS and Linux.
//!
//! Zero plaintext temporary files are written to disk: read handles stream decrypted ranges
//! from `Vault::open_file`, and write handles stage modifications inside bounded `Zeroizing`
//! memory buffers committed via `Vault::upload_stream` on `FLUSH` / `FSYNC` / `RELEASE`.
#![cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]

use crate::{browse, state::State};
use anyhow::{Context, Result, bail, ensure};
use ssync_core::{
    ByteSource, CancelToken, ConflictPolicy, FileReader, Node, NodeKind, SortKey, SsyncError,
    TransferProgress, UploadRequest, Vault,
};
use std::{
    collections::HashMap,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

// Linux FUSE ABI 7.31 constants (`include/uapi/linux/fuse.h`).
const FUSE_KERNEL_VERSION: u32 = 7;
const FUSE_KERNEL_MINOR_VERSION: u32 = 31;
const FUSE_ROOT_ID: u64 = 1;

const FUSE_LOOKUP: u32 = 1;
const FUSE_FORGET: u32 = 2;
const FUSE_GETATTR: u32 = 3;
const FUSE_SETATTR: u32 = 4;
const FUSE_MKDIR: u32 = 9;
const FUSE_UNLINK: u32 = 10;
const FUSE_RMDIR: u32 = 11;
const FUSE_RENAME: u32 = 12;
const FUSE_OPEN: u32 = 14;
const FUSE_READ: u32 = 15;
const FUSE_WRITE: u32 = 16;
const FUSE_STATFS: u32 = 17;
const FUSE_RELEASE: u32 = 18;
const FUSE_FSYNC: u32 = 20;
const FUSE_FLUSH: u32 = 25;
const FUSE_INIT: u32 = 26;
const FUSE_OPENDIR: u32 = 27;
const FUSE_READDIR: u32 = 28;
const FUSE_RELEASEDIR: u32 = 29;
const FUSE_FSYNCDIR: u32 = 30;
const FUSE_ACCESS: u32 = 34;
const FUSE_CREATE: u32 = 35;
const FUSE_DESTROY: u32 = 38;
const FUSE_BATCH_FORGET: u32 = 42;
const FUSE_RENAME2: u32 = 45;

const FUSE_ASYNC_READ: u32 = 1;
const FUSE_BIG_WRITES: u32 = 1 << 5;

const FATTR_SIZE: u32 = 1 << 3;
const FATTR_MTIME: u32 = 1 << 5;
const FATTR_MTIME_NOW: u32 = 1 << 8;

const DT_DIR: u32 = 4;
const DT_REG: u32 = 8;

const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;

// Linux open(2) flags.
const O_ACCMODE: u32 = 0o3;
const O_WRONLY: u32 = 0o1;
const O_RDWR: u32 = 0o2;
const O_TRUNC: u32 = 0o1000;
const O_APPEND: u32 = 0o2000;

// Linux negative errno values for `fuse_out_header.error`.
const ENOENT: i32 = -2;
const EIO: i32 = -5;
const EACCES: i32 = -13;
const EEXIST: i32 = -17;
const ENOTDIR: i32 = -20;
const EISDIR: i32 = -21;
const EINVAL: i32 = -22;
const EFBIG: i32 = -27;
const EROFS: i32 = -30;
const ENOSYS: i32 = -38;
const ENOTEMPTY: i32 = -39;

/// Maximum in-memory write staging buffer per open FUSE handle (256 MiB).
const MAX_STAGED_WRITE_BYTES: usize = 256 * 1024 * 1024;
const MAX_FUSE_WRITE: u32 = 1024 * 1024;

struct MemoryByteSource<'a>(&'a [u8]);

impl ByteSource for MemoryByteSource<'_> {
    fn len(&self) -> ssync_core::Result<u64> {
        Ok(self.0.len() as u64)
    }

    fn read(&self, offset: u64, len: u32) -> ssync_core::Result<Vec<u8>> {
        let start = usize::try_from(offset).unwrap_or(self.0.len()).min(self.0.len());
        let end = start.saturating_add(len as usize).min(self.0.len());
        Ok(self.0[start..end].to_vec())
    }
}

struct NoopProgress;
impl TransferProgress for NoopProgress {
    fn on_progress(&self, _bytes_done: u64, _total_bytes: u64) {}
}

enum OpenFileState {
    ReadOnly {
        node_id: String,
        reader: FileReader,
        cursor: u64,
    },
    WriteStaged {
        ino: u64,
        parent_id: String,
        name: String,
        buf: Zeroizing<Vec<u8>>,
        mtime_ms: i64,
        dirty: bool,
        append: bool,
    },
}

/// Host-portable FUSE `7.31` filesystem engine backed by an unlocked [`Vault`].
pub struct VaultFuseFs {
    vault: Vault,
    root_node_id: String,
    read_only: bool,
    uid: u32,
    gid: u32,
    next_ino: u64,
    next_fh: u64,
    ino_to_node: HashMap<u64, String>,
    node_to_ino: HashMap<String, u64>,
    open_files: HashMap<u64, OpenFileState>,
    open_dirs: HashMap<u64, String>,
    destroyed: bool,
}

impl VaultFuseFs {
    pub fn new(vault: Vault, root_node_id: String, read_only: bool, uid: u32, gid: u32) -> Self {
        let mut ino_to_node = HashMap::new();
        let mut node_to_ino = HashMap::new();
        ino_to_node.insert(FUSE_ROOT_ID, root_node_id.clone());
        node_to_ino.insert(root_node_id.clone(), FUSE_ROOT_ID);
        Self {
            vault,
            root_node_id,
            read_only,
            uid,
            gid,
            next_ino: 2,
            next_fh: 1,
            ino_to_node,
            node_to_ino,
            open_files: HashMap::new(),
            open_dirs: HashMap::new(),
            destroyed: false,
        }
    }

    pub fn is_destroyed(&self) -> bool {
        self.destroyed
    }

    fn intern_node(&mut self, node_id: &str) -> u64 {
        if let Some(&ino) = self.node_to_ino.get(node_id) {
            return ino;
        }
        let ino = self.next_ino;
        self.next_ino += 1;
        self.ino_to_node.insert(ino, node_id.to_owned());
        self.node_to_ino.insert(node_id.to_owned(), ino);
        ino
    }

    fn rebind_ino(&mut self, ino: u64, new_node_id: &str) {
        if let Some(old) = self.ino_to_node.insert(ino, new_node_id.to_owned()) {
            self.node_to_ino.remove(&old);
        }
        self.node_to_ino.insert(new_node_id.to_owned(), ino);
    }

    fn node_id_for_ino(&self, ino: u64) -> std::result::Result<&str, i32> {
        self.ino_to_node
            .get(&ino)
            .map(String::as_str)
            .ok_or(ENOENT)
    }

    fn map_err(err: SsyncError) -> i32 {
        match err {
            SsyncError::NotFound => ENOENT,
            SsyncError::Unauthorized | SsyncError::Locked => EACCES,
            SsyncError::Conflict(_) => EEXIST,
            SsyncError::InvalidArgument(_) => EINVAL,
            _ => EIO,
        }
    }

    fn staged_overlay_for_ino(&self, ino: u64) -> Option<(u64, i64)> {
        self.open_files.values().find_map(|st| match st {
            OpenFileState::WriteStaged {
                ino: st_ino,
                buf,
                mtime_ms,
                ..
            } if *st_ino == ino => Some((buf.len() as u64, *mtime_ms)),
            _ => None,
        })
    }

    fn encode_attr(&self, ino: u64, node: &Node) -> [u8; 88] {
        let (mut size, mut mtime_ms) = if node.kind == NodeKind::Dir {
            (4096, node.mtime_ms)
        } else {
            (node.size, node.mtime_ms)
        };
        if let Some((staged_len, staged_mtime)) = self.staged_overlay_for_ino(ino) {
            size = staged_len;
            mtime_ms = staged_mtime;
        }
        let secs = u64::try_from(mtime_ms.max(0) / 1000).unwrap_or(0);
        let nsecs = u32::try_from((mtime_ms.max(0) % 1000) * 1_000_000).unwrap_or(0);
        let mode = match (node.kind, self.read_only) {
            (NodeKind::Dir, true) => S_IFDIR | 0o500,
            (NodeKind::Dir, false) => S_IFDIR | 0o700,
            (NodeKind::File, true) => S_IFREG | 0o400,
            (NodeKind::File, false) => S_IFREG | 0o600,
        };
        let nlink: u32 = if node.kind == NodeKind::Dir { 2 } else { 1 };
        let blocks = size.div_ceil(512);
        let mut out = [0u8; 88];
        out[0..8].copy_from_slice(&ino.to_ne_bytes());
        out[8..16].copy_from_slice(&size.to_ne_bytes());
        out[16..24].copy_from_slice(&blocks.to_ne_bytes());
        out[24..32].copy_from_slice(&secs.to_ne_bytes());
        out[32..40].copy_from_slice(&secs.to_ne_bytes());
        out[40..48].copy_from_slice(&secs.to_ne_bytes());
        out[48..52].copy_from_slice(&nsecs.to_ne_bytes());
        out[52..56].copy_from_slice(&nsecs.to_ne_bytes());
        out[56..60].copy_from_slice(&nsecs.to_ne_bytes());
        out[60..64].copy_from_slice(&mode.to_ne_bytes());
        out[64..68].copy_from_slice(&nlink.to_ne_bytes());
        out[68..72].copy_from_slice(&self.uid.to_ne_bytes());
        out[72..76].copy_from_slice(&self.gid.to_ne_bytes());
        out[76..80].copy_from_slice(&0u32.to_ne_bytes());
        out[80..84].copy_from_slice(&4096u32.to_ne_bytes());
        out[84..88].copy_from_slice(&0u32.to_ne_bytes());
        out
    }

    fn encode_attr_out(&self, ino: u64, node: &Node) -> Vec<u8> {
        let mut out = Vec::with_capacity(104);
        out.extend_from_slice(&1u64.to_ne_bytes()); // attr_valid
        out.extend_from_slice(&0u32.to_ne_bytes()); // attr_valid_nsec
        out.extend_from_slice(&0u32.to_ne_bytes()); // dummy
        out.extend_from_slice(&self.encode_attr(ino, node));
        out
    }

    fn encode_entry_out(&self, ino: u64, node: &Node) -> Vec<u8> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(&ino.to_ne_bytes());
        out.extend_from_slice(&1u64.to_ne_bytes()); // generation
        out.extend_from_slice(&1u64.to_ne_bytes()); // entry_valid
        out.extend_from_slice(&1u64.to_ne_bytes()); // attr_valid
        out.extend_from_slice(&0u32.to_ne_bytes()); // entry_valid_nsec
        out.extend_from_slice(&0u32.to_ne_bytes()); // attr_valid_nsec
        out.extend_from_slice(&self.encode_attr(ino, node));
        out
    }

    fn list_all_children(&self, dir_id: &str) -> std::result::Result<Vec<Node>, i32> {
        let mut all = Vec::new();
        let mut offset = 0u32;
        const PAGE: u32 = 512;
        loop {
            let batch = self
                .vault
                .list_children(dir_id.to_owned(), SortKey::Name, false, offset, PAGE)
                .map_err(Self::map_err)?;
            let count = batch.len();
            all.extend(batch);
            if (count as u32) < PAGE {
                break;
            }
            offset = offset.saturating_add(PAGE);
        }
        Ok(all)
    }

    fn read_existing_file_bytes(&self, node_id: &str) -> std::result::Result<Zeroizing<Vec<u8>>, i32> {
        let reader = self
            .vault
            .open_file(node_id.to_owned())
            .map_err(Self::map_err)?;
        let size = reader.size().map_err(Self::map_err)?;
        let cap = usize::try_from(size).map_err(|_| EFBIG)?;
        if cap > MAX_STAGED_WRITE_BYTES {
            return Err(EFBIG);
        }
        let mut buf = Zeroizing::new(Vec::with_capacity(cap));
        let mut off = 0u64;
        while off < size {
            let chunk_len = (size - off).min(MAX_FUSE_WRITE as u64) as u32;
            let part = reader.read(off, chunk_len).map_err(Self::map_err)?;
            if part.is_empty() {
                break;
            }
            off += part.len() as u64;
            buf.extend_from_slice(&part);
        }
        Ok(buf)
    }

    fn flush_handle(&mut self, fh: u64) -> std::result::Result<(), i32> {
        let commit_data = match self.open_files.get(&fh) {
            Some(OpenFileState::WriteStaged {
                ino,
                parent_id,
                name,
                buf,
                mtime_ms,
                dirty: true,
                ..
            }) => Some((*ino, parent_id.clone(), name.clone(), buf.clone(), *mtime_ms)),
            Some(_) => return Ok(()),
            None => return Err(EINVAL),
        };
        if let Some((ino, parent_id, name, buf, mtime_ms)) = commit_data {
            let req = UploadRequest {
                parent_id,
                name,
                mime: "application/octet-stream".into(),
                size: buf.len() as u64,
                mtime_ms,
                taken_at_ms: 0,
                width: 0,
                height: 0,
                duration_ms: 0,
                thumb: None,
                conflict_policy: ConflictPolicy::Overwrite,
            };
            let source = MemoryByteSource(&buf);
            let cancel = CancelToken::new();
            let uploaded = self
                .vault
                .upload_stream(req, &source, &NoopProgress, &cancel)
                .map_err(Self::map_err)?;
            self.rebind_ino(ino, &uploaded.node.id);
            if let Some(OpenFileState::WriteStaged { dirty, .. }) = self.open_files.get_mut(&fh) {
                *dirty = false;
            }
        }
        Ok(())
    }

    pub fn flush_all(&mut self) {
        let fhs: Vec<u64> = self.open_files.keys().copied().collect();
        for fh in fhs {
            let _ = self.flush_handle(fh);
        }
    }

    /// Process one raw `/dev/fuse` request packet and return the raw response packet
    /// (`None` for one-way `FUSE_FORGET` / `FUSE_BATCH_FORGET` notifications).
    pub fn handle_packet(&mut self, packet: &[u8]) -> Option<Vec<u8>> {
        if packet.len() < 40 {
            return None;
        }
        let opcode = u32::from_ne_bytes(packet[4..8].try_into().unwrap());
        let unique = u64::from_ne_bytes(packet[8..16].try_into().unwrap());
        let nodeid = u64::from_ne_bytes(packet[16..24].try_into().unwrap());
        let body = &packet[40..];

        if matches!(opcode, FUSE_FORGET | FUSE_BATCH_FORGET) {
            return None;
        }

        let res = self.dispatch(opcode, nodeid, body);
        Some(match res {
            Ok(payload) => {
                let total_len = (16 + payload.len()) as u32;
                let mut out = Vec::with_capacity(total_len as usize);
                out.extend_from_slice(&total_len.to_ne_bytes());
                out.extend_from_slice(&0i32.to_ne_bytes());
                out.extend_from_slice(&unique.to_ne_bytes());
                out.extend_from_slice(&payload);
                out
            }
            Err(errno) => {
                let mut out = Vec::with_capacity(16);
                out.extend_from_slice(&16u32.to_ne_bytes());
                out.extend_from_slice(&errno.to_ne_bytes());
                out.extend_from_slice(&unique.to_ne_bytes());
                out
            }
        })
    }

    fn dispatch(
        &mut self,
        opcode: u32,
        nodeid: u64,
        body: &[u8],
    ) -> std::result::Result<Vec<u8>, i32> {
        match opcode {
            FUSE_INIT => {
                if body.len() < 16 {
                    return Err(EINVAL);
                }
                let major = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                let minor = u32::from_ne_bytes(body[4..8].try_into().unwrap());
                if major < FUSE_KERNEL_VERSION {
                    return Err(EINVAL);
                }
                let negotiated_minor = minor.min(FUSE_KERNEL_MINOR_VERSION);
                let mut out = Vec::with_capacity(64);
                out.extend_from_slice(&FUSE_KERNEL_VERSION.to_ne_bytes());
                out.extend_from_slice(&negotiated_minor.to_ne_bytes());
                out.extend_from_slice(&131_072u32.to_ne_bytes()); // max_readahead
                out.extend_from_slice(&(FUSE_ASYNC_READ | FUSE_BIG_WRITES).to_ne_bytes());
                out.extend_from_slice(&16u16.to_ne_bytes()); // max_background
                out.extend_from_slice(&12u16.to_ne_bytes()); // congestion_threshold
                out.extend_from_slice(&MAX_FUSE_WRITE.to_ne_bytes()); // max_write
                out.extend_from_slice(&1_000_000u32.to_ne_bytes()); // time_gran (1ms)
                out.extend_from_slice(&256u16.to_ne_bytes()); // max_pages
                out.extend_from_slice(&0u16.to_ne_bytes()); // map_alignment
                out.extend_from_slice(&[0u8; 32]); // unused[8]
                Ok(out)
            }
            FUSE_DESTROY => {
                self.flush_all();
                self.destroyed = true;
                Ok(Vec::new())
            }
            FUSE_STATFS => {
                let stats = self
                    .vault
                    .folder_stats(self.root_node_id.clone())
                    .map_err(Self::map_err)?;
                let bsize: u64 = 4096;
                let used_blocks = stats.total_bytes.div_ceil(bsize);
                let free_blocks: u64 = 1024 * 1024 * 64; // 256 GiB logical headroom
                let total_blocks = used_blocks.saturating_add(free_blocks);
                let files = stats.file_count.saturating_add(stats.dir_count).saturating_add(1);
                let mut out = Vec::with_capacity(80);
                out.extend_from_slice(&total_blocks.to_ne_bytes());
                out.extend_from_slice(&free_blocks.to_ne_bytes());
                out.extend_from_slice(&free_blocks.to_ne_bytes());
                out.extend_from_slice(&files.to_ne_bytes());
                out.extend_from_slice(&1_000_000u64.to_ne_bytes());
                out.extend_from_slice(&(bsize as u32).to_ne_bytes());
                out.extend_from_slice(&255u32.to_ne_bytes());
                out.extend_from_slice(&(bsize as u32).to_ne_bytes());
                out.extend_from_slice(&0u32.to_ne_bytes());
                out.extend_from_slice(&[0u8; 24]);
                Ok(out)
            }
            FUSE_ACCESS => Ok(Vec::new()),
            FUSE_GETATTR => {
                let node_id = self.node_id_for_ino(nodeid)?.to_owned();
                let node = self.vault.get_node(node_id).map_err(Self::map_err)?;
                Ok(self.encode_attr_out(nodeid, &node))
            }
            FUSE_LOOKUP => {
                let name = parse_cstr(body)?;
                let parent_id = self.node_id_for_ino(nodeid)?.to_owned();
                let matches = self
                    .vault
                    .lookup_children(&parent_id, name)
                    .map_err(Self::map_err)?;
                let child = matches.into_iter().next().ok_or(ENOENT)?;
                let child_ino = self.intern_node(&child.id);
                Ok(self.encode_entry_out(child_ino, &child))
            }
            FUSE_OPENDIR => {
                let dir_id = self.node_id_for_ino(nodeid)?.to_owned();
                let node = self.vault.get_node(dir_id.clone()).map_err(Self::map_err)?;
                if node.kind != NodeKind::Dir {
                    return Err(ENOTDIR);
                }
                let fh = self.next_fh;
                self.next_fh += 1;
                self.open_dirs.insert(fh, dir_id);
                Ok(encode_open_out(fh))
            }
            FUSE_READDIR => {
                if body.len() < 24 {
                    return Err(EINVAL);
                }
                let fh = u64::from_ne_bytes(body[0..8].try_into().unwrap());
                let offset = u64::from_ne_bytes(body[8..16].try_into().unwrap()) as usize;
                let max_size = u32::from_ne_bytes(body[16..20].try_into().unwrap()) as usize;
                let dir_id = self
                    .open_dirs
                    .get(&fh)
                    .cloned()
                    .or_else(|| self.ino_to_node.get(&nodeid).cloned())
                    .ok_or(ENOENT)?;
                let children = self.list_all_children(&dir_id)?;
                let mut entries: Vec<(u64, u32, String)> = Vec::with_capacity(children.len() + 2);
                entries.push((nodeid, DT_DIR, ".".into()));
                entries.push((nodeid, DT_DIR, "..".into()));
                for child in children {
                    let ino = self.intern_node(&child.id);
                    let dtype = if child.kind == NodeKind::Dir {
                        DT_DIR
                    } else {
                        DT_REG
                    };
                    entries.push((ino, dtype, child.display_name));
                }
                let mut out = Vec::new();
                for (idx, (ino, dtype, name)) in entries.into_iter().enumerate().skip(offset) {
                    let name_bytes = name.as_bytes();
                    let rec_len = (24 + name_bytes.len() + 7) & !7;
                    if out.len() + rec_len > max_size {
                        break;
                    }
                    let next_off = (idx + 1) as u64;
                    out.extend_from_slice(&ino.to_ne_bytes());
                    out.extend_from_slice(&next_off.to_ne_bytes());
                    out.extend_from_slice(&(name_bytes.len() as u32).to_ne_bytes());
                    out.extend_from_slice(&dtype.to_ne_bytes());
                    out.extend_from_slice(name_bytes);
                    let pad = rec_len - (24 + name_bytes.len());
                    if pad > 0 {
                        out.extend_from_slice(&[0u8; 8][..pad]);
                    }
                }
                Ok(out)
            }
            FUSE_RELEASEDIR | FUSE_FSYNCDIR => {
                if body.len() >= 8 {
                    let fh = u64::from_ne_bytes(body[0..8].try_into().unwrap());
                    if opcode == FUSE_RELEASEDIR {
                        self.open_dirs.remove(&fh);
                    }
                }
                Ok(Vec::new())
            }
            FUSE_OPEN => {
                if body.len() < 8 {
                    return Err(EINVAL);
                }
                let flags = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                let writable = matches!(flags & O_ACCMODE, O_WRONLY | O_RDWR)
                    || (flags & O_TRUNC) != 0;
                if writable && self.read_only {
                    return Err(EROFS);
                }
                let node_id = self.node_id_for_ino(nodeid)?.to_owned();
                let node = self.vault.get_node(node_id.clone()).map_err(Self::map_err)?;
                if node.kind == NodeKind::Dir {
                    return Err(EISDIR);
                }
                let fh = self.next_fh;
                self.next_fh += 1;
                if writable {
                    let truncate = (flags & O_TRUNC) != 0;
                    let buf = if truncate {
                        Zeroizing::new(Vec::new())
                    } else {
                        self.read_existing_file_bytes(&node_id)?
                    };
                    self.open_files.insert(
                        fh,
                        OpenFileState::WriteStaged {
                            ino: nodeid,
                            parent_id: node.parent_id,
                            name: node.name,
                            buf,
                            mtime_ms: now_ms(),
                            dirty: truncate,
                            append: (flags & O_APPEND) != 0,
                        },
                    );
                } else {
                    let reader = self
                        .vault
                        .open_file(node_id.clone())
                        .map_err(Self::map_err)?;
                    self.open_files.insert(
                        fh,
                        OpenFileState::ReadOnly {
                            node_id,
                            reader,
                            cursor: 0,
                        },
                    );
                }
                Ok(encode_open_out(fh))
            }
            FUSE_CREATE => {
                if self.read_only {
                    return Err(EROFS);
                }
                if body.len() < 17 {
                    return Err(EINVAL);
                }
                let flags = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                let name = parse_cstr(&body[16..])?.to_owned();
                let parent_id = self.node_id_for_ino(nodeid)?.to_owned();
                let now = now_ms();
                let empty_req = UploadRequest {
                    parent_id: parent_id.clone(),
                    name: name.clone(),
                    mime: "application/octet-stream".into(),
                    size: 0,
                    mtime_ms: now,
                    taken_at_ms: 0,
                    width: 0,
                    height: 0,
                    duration_ms: 0,
                    thumb: None,
                    conflict_policy: ConflictPolicy::Overwrite,
                };
                let cancel = CancelToken::new();
                let uploaded = self
                    .vault
                    .upload_stream(empty_req, &MemoryByteSource(&[]), &NoopProgress, &cancel)
                    .map_err(Self::map_err)?;
                let ino = self.intern_node(&uploaded.node.id);
                let fh = self.next_fh;
                self.next_fh += 1;
                self.open_files.insert(
                    fh,
                    OpenFileState::WriteStaged {
                        ino,
                        parent_id,
                        name,
                        buf: Zeroizing::new(Vec::new()),
                        mtime_ms: now,
                        dirty: false,
                        append: (flags & O_APPEND) != 0,
                    },
                );
                let mut out = self.encode_entry_out(ino, &uploaded.node);
                out.extend_from_slice(&encode_open_out(fh));
                Ok(out)
            }
            FUSE_READ => {
                if body.len() < 24 {
                    return Err(EINVAL);
                }
                let fh = u64::from_ne_bytes(body[0..8].try_into().unwrap());
                let offset = u64::from_ne_bytes(body[8..16].try_into().unwrap());
                let size = u32::from_ne_bytes(body[16..20].try_into().unwrap());
                match self.open_files.get_mut(&fh) {
                    Some(OpenFileState::ReadOnly {
                        node_id,
                        reader,
                        cursor,
                    }) => {
                        if *cursor != offset {
                            *reader = self
                                .vault
                                .open_file(node_id.clone())
                                .map_err(Self::map_err)?;
                        }
                        let bytes = reader.read(offset, size).map_err(Self::map_err)?;
                        *cursor = offset.saturating_add(bytes.len() as u64);
                        Ok(bytes)
                    }
                    Some(OpenFileState::WriteStaged { buf, .. }) => {
                        let start = usize::try_from(offset).unwrap_or(buf.len()).min(buf.len());
                        let end = start.saturating_add(size as usize).min(buf.len());
                        Ok(buf[start..end].to_vec())
                    }
                    None => {
                        let node_id = self.node_id_for_ino(nodeid)?.to_owned();
                        let reader = self.vault.open_file(node_id).map_err(Self::map_err)?;
                        reader.read(offset, size).map_err(Self::map_err)
                    }
                }
            }
            FUSE_WRITE => {
                if self.read_only {
                    return Err(EROFS);
                }
                if body.len() < 40 {
                    return Err(EINVAL);
                }
                let fh = u64::from_ne_bytes(body[0..8].try_into().unwrap());
                let offset = u64::from_ne_bytes(body[8..16].try_into().unwrap());
                let size = u32::from_ne_bytes(body[16..20].try_into().unwrap()) as usize;
                if body.len() < 40 + size {
                    return Err(EINVAL);
                }
                let data = &body[40..40 + size];
                let Some(OpenFileState::WriteStaged {
                    buf,
                    mtime_ms,
                    dirty,
                    append,
                    ..
                }) = self.open_files.get_mut(&fh)
                else {
                    return Err(EACCES);
                };
                let start = if *append {
                    buf.len()
                } else {
                    usize::try_from(offset).map_err(|_| EFBIG)?
                };
                let end = start.checked_add(size).ok_or(EFBIG)?;
                if end > MAX_STAGED_WRITE_BYTES {
                    return Err(EFBIG);
                }
                if buf.len() < end {
                    buf.resize(end, 0);
                }
                buf[start..end].copy_from_slice(data);
                *mtime_ms = now_ms();
                *dirty = true;
                let mut out = Vec::with_capacity(8);
                out.extend_from_slice(&(size as u32).to_ne_bytes());
                out.extend_from_slice(&0u32.to_ne_bytes());
                Ok(out)
            }
            FUSE_SETATTR => {
                if self.read_only {
                    return Err(EROFS);
                }
                if body.len() < 56 {
                    return Err(EINVAL);
                }
                let valid = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                let new_size = u64::from_ne_bytes(body[16..24].try_into().unwrap());
                let new_mtime_s = u64::from_ne_bytes(body[40..48].try_into().unwrap());
                if (valid & FATTR_SIZE) != 0 {
                    let target_len = usize::try_from(new_size).map_err(|_| EFBIG)?;
                    if target_len > MAX_STAGED_WRITE_BYTES {
                        return Err(EFBIG);
                    }
                    let mut staged_fh = None;
                    for (&fh, st) in &mut self.open_files {
                        if let OpenFileState::WriteStaged {
                            ino,
                            buf,
                            mtime_ms,
                            dirty,
                            ..
                        } = st
                            && *ino == nodeid
                        {
                            buf.resize(target_len, 0);
                            *mtime_ms = now_ms();
                            *dirty = true;
                            staged_fh = Some(fh);
                            break;
                        }
                    }
                    if staged_fh.is_none() {
                        let node_id = self.node_id_for_ino(nodeid)?.to_owned();
                        let node = self.vault.get_node(node_id.clone()).map_err(Self::map_err)?;
                        if node.kind == NodeKind::Dir {
                            return Err(EISDIR);
                        }
                        let mut buf = if target_len == 0 {
                            Zeroizing::new(Vec::new())
                        } else {
                            self.read_existing_file_bytes(&node_id)?
                        };
                        buf.resize(target_len, 0);
                        let mtime_ms = if (valid & FATTR_MTIME_NOW) != 0 {
                            now_ms()
                        } else if (valid & FATTR_MTIME) != 0 {
                            (new_mtime_s as i64).saturating_mul(1000)
                        } else {
                            now_ms()
                        };
                        let req = UploadRequest {
                            parent_id: node.parent_id,
                            name: node.name,
                            mime: node.mime,
                            size: buf.len() as u64,
                            mtime_ms,
                            taken_at_ms: node.taken_at_ms,
                            width: 0,
                            height: 0,
                            duration_ms: 0,
                            thumb: None,
                            conflict_policy: ConflictPolicy::Overwrite,
                        };
                        let cancel = CancelToken::new();
                        let uploaded = self
                            .vault
                            .upload_stream(req, &MemoryByteSource(&buf), &NoopProgress, &cancel)
                            .map_err(Self::map_err)?;
                        self.rebind_ino(nodeid, &uploaded.node.id);
                    }
                }
                let node_id = self.node_id_for_ino(nodeid)?.to_owned();
                let node = self.vault.get_node(node_id).map_err(Self::map_err)?;
                Ok(self.encode_attr_out(nodeid, &node))
            }
            FUSE_FLUSH | FUSE_FSYNC => {
                if body.len() >= 8 {
                    let fh = u64::from_ne_bytes(body[0..8].try_into().unwrap());
                    self.flush_handle(fh)?;
                }
                Ok(Vec::new())
            }
            FUSE_RELEASE => {
                if body.len() >= 8 {
                    let fh = u64::from_ne_bytes(body[0..8].try_into().unwrap());
                    let res = self.flush_handle(fh);
                    self.open_files.remove(&fh);
                    res?;
                }
                Ok(Vec::new())
            }
            FUSE_MKDIR => {
                if self.read_only {
                    return Err(EROFS);
                }
                if body.len() < 9 {
                    return Err(EINVAL);
                }
                let name = parse_cstr(&body[8..])?.to_owned();
                let parent_id = self.node_id_for_ino(nodeid)?.to_owned();
                let created = self
                    .vault
                    .create_folder(parent_id, name)
                    .map_err(Self::map_err)?;
                let ino = self.intern_node(&created.id);
                Ok(self.encode_entry_out(ino, &created))
            }
            FUSE_UNLINK | FUSE_RMDIR => {
                if self.read_only {
                    return Err(EROFS);
                }
                let name = parse_cstr(body)?;
                let parent_id = self.node_id_for_ino(nodeid)?.to_owned();
                let matches = self
                    .vault
                    .lookup_children(&parent_id, name)
                    .map_err(Self::map_err)?;
                let target = matches.into_iter().next().ok_or(ENOENT)?;
                if opcode == FUSE_RMDIR {
                    if target.kind != NodeKind::Dir {
                        return Err(ENOTDIR);
                    }
                    let children = self
                        .vault
                        .list_children(target.id.clone(), SortKey::Name, false, 0, 1)
                        .map_err(Self::map_err)?;
                    if !children.is_empty() {
                        return Err(ENOTEMPTY);
                    }
                } else if target.kind == NodeKind::Dir {
                    return Err(EISDIR);
                }
                self.vault
                    .trash_nodes(vec![target.id.clone()])
                    .map_err(Self::map_err)?;
                if let Some(ino) = self.node_to_ino.remove(&target.id) {
                    self.ino_to_node.remove(&ino);
                }
                Ok(Vec::new())
            }
            FUSE_RENAME | FUSE_RENAME2 => {
                if self.read_only {
                    return Err(EROFS);
                }
                let (newdir_ino, names_buf) = if opcode == FUSE_RENAME2 {
                    if body.len() < 18 {
                        return Err(EINVAL);
                    }
                    (
                        u64::from_ne_bytes(body[0..8].try_into().unwrap()),
                        &body[16..],
                    )
                } else {
                    if body.len() < 10 {
                        return Err(EINVAL);
                    }
                    (
                        u64::from_ne_bytes(body[0..8].try_into().unwrap()),
                        &body[8..],
                    )
                };
                let (old_name, new_name) = parse_two_cstrs(names_buf)?;
                let old_parent_id = self.node_id_for_ino(nodeid)?.to_owned();
                let new_parent_id = self.node_id_for_ino(newdir_ino)?.to_owned();
                let matches = self
                    .vault
                    .lookup_children(&old_parent_id, old_name)
                    .map_err(Self::map_err)?;
                let src = matches.into_iter().next().ok_or(ENOENT)?;
                if let Ok(existing) = self.vault.lookup_children(&new_parent_id, new_name)
                    && let Some(dst) = existing.into_iter().next()
                    && dst.id != src.id
                {
                    if dst.kind == NodeKind::Dir {
                        let non_empty = !self
                            .vault
                            .list_children(dst.id.clone(), SortKey::Name, false, 0, 1)
                            .map_err(Self::map_err)?
                            .is_empty();
                        if non_empty {
                            return Err(ENOTEMPTY);
                        }
                    }
                    self.vault
                        .trash_nodes(vec![dst.id.clone()])
                        .map_err(Self::map_err)?;
                    if let Some(ino) = self.node_to_ino.remove(&dst.id) {
                        self.ino_to_node.remove(&ino);
                    }
                }
                if old_parent_id != new_parent_id {
                    self.vault
                        .move_nodes(vec![src.id.clone()], new_parent_id)
                        .map_err(Self::map_err)?;
                }
                if old_name != new_name {
                    self.vault
                        .rename_node(src.id, new_name.to_owned())
                        .map_err(Self::map_err)?;
                }
                Ok(Vec::new())
            }
            _ => Err(ENOSYS),
        }
    }
}

fn encode_open_out(fh: u64) -> Vec<u8> {
    let mut out = vec![0u8; 16];
    out[0..8].copy_from_slice(&fh.to_ne_bytes());
    out
}

fn parse_cstr(buf: &[u8]) -> std::result::Result<&str, i32> {
    let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let slice = &buf[..nul];
    if slice.is_empty() || slice.contains(&b'/') {
        return Err(EINVAL);
    }
    std::str::from_utf8(slice).map_err(|_| EINVAL)
}

fn parse_two_cstrs(buf: &[u8]) -> std::result::Result<(&str, &str), i32> {
    let first_nul = buf.iter().position(|&b| b == 0).ok_or(EINVAL)?;
    let first = parse_cstr(&buf[..=first_nul])?;
    let second = parse_cstr(&buf[first_nul + 1..])?;
    Ok((first, second))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub fn run(state: &State, remote_path: &str, mountpoint: &Path, read_only: bool) -> Result<()> {
    let synced = state.sync_now()?;
    ensure!(
        synced.rejected_records == 0,
        "one or more log records rejected"
    );
    let target = browse::resolve(&state.vault, remote_path)?;
    ensure!(
        target.kind == NodeKind::Dir,
        "mount source must be a vault directory"
    );
    ensure!(
        mountpoint.is_dir(),
        "mountpoint {} does not exist or is not a directory",
        mountpoint.display()
    );
    let mountpoint = mountpoint
        .canonicalize()
        .context("cannot canonicalize mountpoint")?;
    mount_platform(state, target.id, &mountpoint, read_only)
}

#[cfg(not(target_os = "linux"))]
fn mount_platform(
    _state: &State,
    _root_node_id: String,
    _mountpoint: &Path,
    _read_only: bool,
) -> Result<()> {
    bail!(
        "`ssync mount` uses Linux /dev/fuse (`fusermount3`) and is supported on Linux hosts; on macOS/iOS use the sSync app FileProvider Cloud Drive or Finder mount"
    )
}

#[cfg(target_os = "linux")]
fn mount_platform(
    state: &State,
    root_node_id: String,
    mountpoint: &Path,
    read_only: bool,
) -> Result<()> {
    use rustix::{
        fd::{AsRawFd, OwnedFd},
        io::{Errno, FdFlags, fcntl_setfd, read as fd_read, write as fd_write},
        net::{
            AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SocketFlags,
            SocketType, recvmsg, socketpair,
        },
    };
    use std::{
        io::IoSliceMut,
        process::Command,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    let (parent_sock, child_sock) = socketpair(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::empty(),
        None,
    )
    .context("cannot create _FUSE_COMMFD Unix socket pair")?;
    // Clear FD_CLOEXEC on child_sock so fusermount3 inherits `_FUSE_COMMFD`.
    fcntl_setfd(&child_sock, FdFlags::empty()).context("cannot clear CLOEXEC on _FUSE_COMMFD")?;
    let comm_fd = child_sock.as_raw_fd().to_string();

    let opts = if read_only {
        "ro,nosuid,nodev,default_permissions,fsname=ssync,subtype=ssync"
    } else {
        "rw,nosuid,nodev,default_permissions,fsname=ssync,subtype=ssync"
    };

    let helper = ["fusermount3", "fusermount"]
        .into_iter()
        .find(|bin| {
            Command::new(bin)
                .arg("-V")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok()
        })
        .unwrap_or("fusermount3");

    let status = Command::new(helper)
        .env("_FUSE_COMMFD", &comm_fd)
        .args(["-o", opts, "--"])
        .arg(mountpoint)
        .status()
        .with_context(|| format!("failed to launch {helper}; install fuse3"))?;
    drop(child_sock);
    ensure!(
        status.success(),
        "{helper} failed to mount {} (status: {status})",
        mountpoint.display()
    );

    // Receive the `/dev/fuse` OwnedFd via SCM_RIGHTS ancillary message.
    let mut byte_buf = [0u8; 16];
    let mut cmsg_space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut cmsg_buf = RecvAncillaryBuffer::new(&mut cmsg_space);
    let mut iov = [IoSliceMut::new(&mut byte_buf)];
    let _ = recvmsg(&parent_sock, &mut iov, &mut cmsg_buf, RecvFlags::empty())
        .context("failed to receive /dev/fuse descriptor from fusermount")?;
    drop(parent_sock);

    let mut fuse_fd: Option<OwnedFd> = None;
    for msg in cmsg_buf.drain() {
        if let RecvAncillaryMessage::ScmRights(mut fds) = msg
            && let Some(fd) = fds.next()
        {
            fuse_fd = Some(fd);
            break;
        }
    }
    let fuse_fd = fuse_fd.context("fusermount returned no /dev/fuse file descriptor")?;

    let uid = rustix::process::geteuid().as_raw();
    let gid = rustix::process::getegid().as_raw();
    let mut fs = VaultFuseFs::new(state.vault.clone(), root_node_id, read_only, uid, gid);

    let stopping = Arc::new(AtomicBool::new(false));
    let stop_flag = stopping.clone();
    let unmount_target = mountpoint.to_path_buf();
    let unmount_helper = helper.to_owned();
    let _ = ctrlc::set_handler(move || {
        stop_flag.store(true, Ordering::Release);
        let _ = Command::new(&unmount_helper)
            .args(["-u", "-z", "--"])
            .arg(&unmount_target)
            .status();
    });

    println!(
        "mounted {} at {} (mode={})",
        if read_only { "read-only" } else { "read-write" },
        mountpoint.display(),
        helper
    );

    let mut req_buf = vec![0u8; (MAX_FUSE_WRITE as usize) + 65_536];
    while !stopping.load(Ordering::Acquire) && !fs.is_destroyed() {
        match fd_read(&fuse_fd, &mut req_buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(reply) = fs.handle_packet(&req_buf[..n]) {
                    let _ = fd_write(&fuse_fd, &reply);
                }
            }
            Err(Errno::INTR) | Err(Errno::AGAIN) => continue,
            // ENODEV means the filesystem was unmounted cleanly (`fusermount3 -u`).
            Err(Errno::NODEV) => break,
            // ENOENT on `/dev/fuse` read means the kernel invalidated an interrupted request.
            Err(Errno::NOENT) => continue,
            Err(e) => {
                fs.flush_all();
                let _ = Command::new(helper)
                    .args(["-u", "--"])
                    .arg(mountpoint)
                    .status();
                bail!("/dev/fuse read failed: {e}");
            }
        }
    }

    fs.flush_all();
    drop(fuse_fd);
    let _ = Command::new(helper)
        .args(["-u", "--"])
        .arg(mountpoint)
        .status();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssync_core::ROOT_ID;
    use ssync_testserver::{TEST_TOKEN, TestServer};

    fn make_packet(opcode: u32, unique: u64, nodeid: u64, body: &[u8]) -> Vec<u8> {
        let total_len = (40 + body.len()) as u32;
        let mut pkt = Vec::with_capacity(total_len as usize);
        pkt.extend_from_slice(&total_len.to_ne_bytes());
        pkt.extend_from_slice(&opcode.to_ne_bytes());
        pkt.extend_from_slice(&unique.to_ne_bytes());
        pkt.extend_from_slice(&nodeid.to_ne_bytes());
        pkt.extend_from_slice(&1000u32.to_ne_bytes()); // uid
        pkt.extend_from_slice(&1000u32.to_ne_bytes()); // gid
        pkt.extend_from_slice(&4242u32.to_ne_bytes()); // pid
        pkt.extend_from_slice(&0u32.to_ne_bytes()); // padding
        pkt.extend_from_slice(body);
        pkt
    }

    fn decode_reply(reply: &[u8]) -> (i32, u64, &[u8]) {
        assert!(reply.len() >= 16);
        let len = u32::from_ne_bytes(reply[0..4].try_into().unwrap()) as usize;
        assert_eq!(len, reply.len());
        let err = i32::from_ne_bytes(reply[4..8].try_into().unwrap());
        let unique = u64::from_ne_bytes(reply[8..16].try_into().unwrap());
        (err, unique, &reply[16..])
    }

    #[test]
    fn fuse_7_31_vfs_roundtrips_mkdir_create_write_flush_lookup_read_rename_and_unlink() {
        let srv = TestServer::start().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state");
        std::fs::create_dir_all(&state_path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&state_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let (vh, _mk, rk) =
            ssync_format::VaultHeader::create("correct-horse-battery-staple").unwrap();
        use ssync_net::Remote as _;
        srv.store().create_vault(&vh.to_json().unwrap()).unwrap();
        let p = state_path.to_str().unwrap().to_owned();
        let vault = Vault::open(p.clone(), p).unwrap();
        vault
            .configure(
                srv.url().to_owned(),
                TEST_TOKEN.to_owned(),
                "linux-box".into(),
            )
            .unwrap();
        vault
            .unlock_with_recovery_key(rk.to_text().to_string())
            .unwrap();

        let mut fs = VaultFuseFs::new(vault.clone(), ROOT_ID.into(), false, 1000, 1000);

        // 1. FUSE_INIT (7.38 -> negotiates 7.31)
        let mut init_in = Vec::new();
        init_in.extend_from_slice(&7u32.to_ne_bytes());
        init_in.extend_from_slice(&38u32.to_ne_bytes());
        init_in.extend_from_slice(&131_072u32.to_ne_bytes());
        init_in.extend_from_slice(&0u32.to_ne_bytes());
        let reply = fs
            .handle_packet(&make_packet(FUSE_INIT, 1, FUSE_ROOT_ID, &init_in))
            .unwrap();
        let (err, uniq, payload) = decode_reply(&reply);
        assert_eq!((err, uniq, payload.len()), (0, 1, 64));
        assert_eq!(u32::from_ne_bytes(payload[0..4].try_into().unwrap()), 7);
        assert_eq!(u32::from_ne_bytes(payload[4..8].try_into().unwrap()), 31);

        // 2. FUSE_FORGET produces no response packet!
        assert!(
            fs.handle_packet(&make_packet(FUSE_FORGET, 2, FUSE_ROOT_ID, &[0u8; 8]))
                .is_none()
        );

        // 3. FUSE_MKDIR "docs"
        let mut mkdir_in = Vec::new();
        mkdir_in.extend_from_slice(&0o755u32.to_ne_bytes());
        mkdir_in.extend_from_slice(&0o022u32.to_ne_bytes());
        mkdir_in.extend_from_slice(b"docs\0");
        let reply = fs
            .handle_packet(&make_packet(FUSE_MKDIR, 3, FUSE_ROOT_ID, &mkdir_in))
            .unwrap();
        let (err, _, entry_out) = decode_reply(&reply);
        assert_eq!((err, entry_out.len()), (0, 128));
        let docs_ino = u64::from_ne_bytes(entry_out[0..8].try_into().unwrap());
        assert!(docs_ino >= 2);

        // 4. FUSE_CREATE "hello.txt" inside "docs"
        let mut create_in = Vec::new();
        create_in.extend_from_slice(&O_RDWR.to_ne_bytes());
        create_in.extend_from_slice(&0o600u32.to_ne_bytes());
        create_in.extend_from_slice(&0u32.to_ne_bytes());
        create_in.extend_from_slice(&0u32.to_ne_bytes());
        create_in.extend_from_slice(b"hello.txt\0");
        let reply = fs
            .handle_packet(&make_packet(FUSE_CREATE, 4, docs_ino, &create_in))
            .unwrap();
        let (err, _, create_out) = decode_reply(&reply);
        assert_eq!((err, create_out.len()), (0, 144));
        let file_ino = u64::from_ne_bytes(create_out[0..8].try_into().unwrap());
        let fh = u64::from_ne_bytes(create_out[128..136].try_into().unwrap());

        // 5. FUSE_WRITE + FUSE_FLUSH + FUSE_RELEASE
        let content = b"Encrypted Linux FUSE mount works!";
        let mut write_in = Vec::new();
        write_in.extend_from_slice(&fh.to_ne_bytes());
        write_in.extend_from_slice(&0u64.to_ne_bytes());
        write_in.extend_from_slice(&(content.len() as u32).to_ne_bytes());
        write_in.extend_from_slice(&0u32.to_ne_bytes());
        write_in.extend_from_slice(&0u64.to_ne_bytes());
        write_in.extend_from_slice(&0u32.to_ne_bytes());
        write_in.extend_from_slice(&0u32.to_ne_bytes());
        write_in.extend_from_slice(content);
        let reply = fs
            .handle_packet(&make_packet(FUSE_WRITE, 5, file_ino, &write_in))
            .unwrap();
        let (err, _, write_out) = decode_reply(&reply);
        assert_eq!(err, 0);
        assert_eq!(
            u32::from_ne_bytes(write_out[0..4].try_into().unwrap()) as usize,
            content.len()
        );

        let mut flush_in = [0u8; 24];
        flush_in[0..8].copy_from_slice(&fh.to_ne_bytes());
        assert_eq!(
            decode_reply(
                &fs.handle_packet(&make_packet(FUSE_FLUSH, 6, file_ino, &flush_in))
                    .unwrap()
            )
            .0,
            0
        );
        assert_eq!(
            decode_reply(
                &fs.handle_packet(&make_packet(FUSE_RELEASE, 7, file_ino, &flush_in))
                    .unwrap()
            )
            .0,
            0
        );

        // 6. FUSE_LOOKUP + FUSE_OPEN (read-only) + FUSE_READ verifies round-trip decryption!
        let reply = fs
            .handle_packet(&make_packet(FUSE_LOOKUP, 8, docs_ino, b"hello.txt\0"))
            .unwrap();
        let (err, _, lookup_out) = decode_reply(&reply);
        assert_eq!(err, 0);
        let looked_up_ino = u64::from_ne_bytes(lookup_out[0..8].try_into().unwrap());
        let looked_up_size = u64::from_ne_bytes(lookup_out[48..56].try_into().unwrap());
        assert_eq!(looked_up_size, content.len() as u64);

        let open_in = [0u8; 8];
        let reply = fs
            .handle_packet(&make_packet(FUSE_OPEN, 9, looked_up_ino, &open_in))
            .unwrap();
        let (err, _, open_out) = decode_reply(&reply);
        assert_eq!(err, 0);
        let read_fh = u64::from_ne_bytes(open_out[0..8].try_into().unwrap());

        let mut read_in = [0u8; 40];
        read_in[0..8].copy_from_slice(&read_fh.to_ne_bytes());
        read_in[8..16].copy_from_slice(&10u64.to_ne_bytes()); // offset 10
        read_in[16..20].copy_from_slice(&10u32.to_ne_bytes()); // len 10 ("Linux FUSE")
        let reply = fs
            .handle_packet(&make_packet(FUSE_READ, 10, looked_up_ino, &read_in))
            .unwrap();
        let (err, _, read_bytes) = decode_reply(&reply);
        assert_eq!(err, 0);
        assert_eq!(read_bytes, b"Linux FUSE");

        // 7. FUSE_RENAME "hello.txt" -> "renamed.txt", then FUSE_UNLINK
        let mut rename_in = Vec::new();
        rename_in.extend_from_slice(&docs_ino.to_ne_bytes());
        rename_in.extend_from_slice(b"hello.txt\0renamed.txt\0");
        assert_eq!(
            decode_reply(
                &fs.handle_packet(&make_packet(FUSE_RENAME, 11, docs_ino, &rename_in))
                    .unwrap()
            )
            .0,
            0
        );
        assert_eq!(
            decode_reply(
                &fs.handle_packet(&make_packet(FUSE_UNLINK, 12, docs_ino, b"renamed.txt\0"))
                    .unwrap()
            )
            .0,
            0
        );
        assert_eq!(
            decode_reply(
                &fs.handle_packet(&make_packet(FUSE_LOOKUP, 13, docs_ino, b"renamed.txt\0"))
                    .unwrap()
            )
            .0,
            ENOENT
        );
        assert!(!fs.is_destroyed());
        assert_eq!(
            decode_reply(
                &fs.handle_packet(&make_packet(FUSE_DESTROY, 14, FUSE_ROOT_ID, &[]))
                    .unwrap()
            )
            .0,
            0
        );
        assert!(fs.is_destroyed());
    }
}
