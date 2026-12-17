//! A write count is not a content check. Witness the source, then read the
//! independent destination to EOF (including any unexpected extra byte).
use std::io::{self, Read, Write};

/// Compare under the deploy tool's source locks. Include evidence, empty
/// directories and unexpected names: an independently valid vault can still
/// be missing data. Never follow a copied symlink.
pub fn compare_copy(source: &std::path::Path, copy: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use std::{collections::BTreeSet, fs, os::unix::fs::MetadataExt};
    let compare = || -> anyhow::Result<()> {
        let a = fs::symlink_metadata(source)?;
        let b = fs::symlink_metadata(copy)?;
        ensure!(a.file_type() == b.file_type(), "entry type differs");
        ensure!(
            (a.dev(), a.ino()) != (b.dev(), b.ino()),
            "copy aliases source"
        );
        if a.is_dir() {
            let names = |p| {
                fs::read_dir(p)?
                    .map(|e| e.map(|v| v.file_name()))
                    .collect::<io::Result<BTreeSet<_>>>()
            };
            let entries = names(source)?;
            ensure!(entries == names(copy)?, "directory entries differ");
            for name in entries {
                compare_copy(&source.join(&name), &copy.join(&name))?;
            }
        } else if a.is_file() {
            let expected = Receipt::copy(fs::File::open(source)?, io::sink())?;
            ensure!(expected.matches(fs::File::open(copy)?)?, "content differs");
        } else {
            ensure!(
                a.is_symlink() && fs::read_link(source)? == fs::read_link(copy)?,
                "unsupported entry or symlink target differs"
            );
        }
        Ok(())
    };
    compare().with_context(|| format!("check copy {}", copy.display()))
}

/// When the source is still in memory, compare the destination range directly.
/// Positional reads neither move the append cursor nor need a second frame-sized buffer.
pub(crate) fn matches_bytes_at(
    file: &std::fs::File,
    mut off: u64,
    bytes: &[u8],
) -> io::Result<bool> {
    use std::os::unix::fs::FileExt;
    let mut buf = [0; 32768];
    for expected in bytes.chunks(buf.len()) {
        let actual = &mut buf[..expected.len()];
        file.read_exact_at(actual, off)?;
        if actual != expected {
            return Ok(false);
        }
        off += expected.len() as u64;
    }
    Ok(true)
}

#[derive(PartialEq, Eq)]
pub(crate) struct Receipt {
    pub length: u64,
    pub hash: blake3::Hash,
}

impl Receipt {
    pub fn copy(mut source: impl Read, mut out: impl Write) -> io::Result<Self> {
        let mut hash = blake3::Hasher::new();
        let mut buf = [0; 32768];
        loop {
            let n = match source.read(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        Ok(Self {
            length: hash.count(),
            hash: hash.finalize(),
        })
    }

    pub fn matches(&self, reader: impl Read) -> io::Result<bool> {
        Ok(Self::copy(reader, io::sink())? == *self)
    }
}
