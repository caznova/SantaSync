//! A bind of a *child* of the data directory need not expose the data root
//! among its ancestors. Resolve Linux mount roots in filesystem coordinates.
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    fs,
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
};

fn path_field(bytes: &[u8]) -> Result<PathBuf> {
    let mut raw = Vec::new();
    let mut it = bytes.iter().copied();
    while let Some(b) = it.next() {
        if b == b'\\' {
            let mut value = 0u16;
            for _ in 0..3 {
                let digit = it.next().context("truncated mountinfo escape")?;
                ensure!((b'0'..=b'7').contains(&digit), "invalid mountinfo escape");
                value = value * 8 + u16::from(digit - b'0');
            }
            raw.push(value.try_into()?);
        } else {
            raw.push(b);
        }
    }
    Ok(OsString::from_vec(raw).into())
}

fn location(path: &Path, table: &[u8]) -> Result<PathBuf> {
    let id = crate::directory::mount_id(path)?.to_string();
    for line in table.split(|b| *b == b'\n') {
        let mut fields = line.split(|b| *b == b' ');
        if fields.next() != Some(id.as_bytes()) {
            continue;
        }
        let root = path_field(fields.nth(2).context("missing mount root")?)?;
        let mounted = path_field(fields.next().context("missing mount point")?)?;
        return Ok(root.join(path.strip_prefix(mounted)?));
    }
    anyhow::bail!("cannot resolve mount containing {}", path.display());
}

pub(super) fn check(root: &Path, temp: &Path) -> Result<()> {
    let root = root.canonicalize()?;
    let table = fs::read("/proc/self/mountinfo")?;
    let mut sources = vec![(
        crate::directory::identity(&root)?.0,
        location(&root, &table)?,
    )];
    for line in table.split(|&b| b == b'\n').filter(|s| !s.is_empty()) {
        let field = line
            .split(|&b| b == b' ')
            .nth(4)
            .context("missing mount point")?;
        let mount = path_field(field)?;
        if mount.starts_with(&root) {
            sources.push((
                crate::directory::identity(&mount)?.0,
                location(&mount, &table)?,
            ));
        }
    }
    for parent in temp.ancestors() {
        let device = crate::directory::identity(parent)?.0;
        let loc = location(parent, &table)?;
        ensure!(
            !sources
                .iter()
                .any(|(dev, source)| device == *dev && loc.starts_with(source)),
            "temporary directory inside data directory"
        );
    }
    Ok(())
}
