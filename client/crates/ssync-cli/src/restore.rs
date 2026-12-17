//! All plaintext is built under a single exclusive sibling until the last rename.
use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{AtFlags, Mode, OFlags, mkdirat, openat, statat},
    io::Errno,
};
use ssync_core::NodeKind;
use std::{
    ffi::OsStr,
    fs::File,
    io::Write,
    os::unix::ffi::OsStrExt,
    path::{Component, Path},
};

use crate::{browse, state::State, ui::Ui};

const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW);

fn absent(dir: &File, name: &OsStr) -> rustix::io::Result<()> {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Err(Errno::EXIST),
        Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(e),
    }
}

fn publish(dir: &File, part: &OsStr, name: &OsStr) -> Result<()> {
    rename_new(dir, part, dir, name)
}

fn rename_new(from: &File, part: &OsStr, dir: &File, name: &OsStr) -> Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        rustix::fs::renameat_with(from, part, dir, name, rustix::fs::RenameFlags::NOREPLACE)
            .context("cannot publish restore; refusing to overwrite any destination")?;
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    anyhow::bail!("restore requires exclusive rename support")
}

// Resolve caller-supplied parent components, including symlink targets, without a
// whole-path syscall. Refuse crossing state even when a later `..` would leave it.
fn destination_parent(path: &Path, state_dir: &Path) -> Result<File> {
    let private = rustix::fs::stat(state_dir)?;
    fn walk(
        mut dir: File,
        path: &Path,
        private: &rustix::fs::Stat,
        links: &mut usize,
    ) -> Result<File> {
        for component in path.components() {
            match component {
                Component::RootDir => dir = File::open("/")?,
                Component::CurDir => continue,
                _ => {
                    let name = component.as_os_str();
                    match openat(&dir, name, DIR, Mode::empty()) {
                        Ok(next) => dir = next.into(),
                        Err(e @ (Errno::LOOP | Errno::NOTDIR)) => {
                            let target =
                                rustix::fs::readlinkat(&dir, name, Vec::new()).map_err(|_| e)?;
                            ensure!(*links < 40, "too many destination symlinks");
                            *links += 1;
                            dir = walk(
                                dir,
                                Path::new(OsStr::from_bytes(target.to_bytes())),
                                private,
                                links,
                            )?;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            let st = rustix::fs::fstat(&dir)?;
            ensure!(
                (st.st_dev, st.st_ino) != (private.st_dev, private.st_ino),
                "cannot restore inside vault state"
            );
        }
        Ok(dir)
    }
    walk(File::open("/")?, path, &private, &mut 0)
}

pub fn get(
    state: &State,
    remote: &str,
    local: &Path,
    jobs: usize,
    resume: bool,
    ui: &Ui,
) -> Result<()> {
    let indexed = (resume || jobs > 1)
        .then(|| parallel::cursor(state))
        .transpose()?;
    let node = browse::resolve(&state.vault, remote)?;
    let absolute = std::path::absolute(local)?;
    let name = absolute
        .file_name()
        .context("expected a local destination name")?;
    let parent = absolute
        .parent()
        .context("expected a local destination directory")?;
    let dir = destination_parent(parent, &state.dir)?;
    let mut part = name.to_owned();
    part.push(".ssync-part");
    if let Some(indexed) = indexed {
        return parallel::get(state, node, &dir, name, &part, (jobs, resume, indexed));
    }
    let stage = parent.join(&part);
    absent(&dir, &part).with_context(|| {
        format!(
            "cannot stage restore at {}; remove it before retrying",
            stage.display()
        )
    })?;
    absent(&dir, name).context("refusing to overwrite existing destination")?;
    let failed = match node.kind {
        NodeKind::File => {
            child_file(state, node.id, &dir, &part)
                .with_context(|| ui.field(&stage.to_string_lossy()))?;
            false
        }
        NodeKind::Dir => {
            mkdirat(&dir, &part, Mode::RWXU)?;
            let root = openat(&dir, &part, DIR, Mode::empty())?.into();
            let (failed, may_contain_partial) = tree(state, node.id, root, ui);
            ensure!(
                !may_contain_partial,
                "unverified file left in staging; restore kept at {}",
                ui.field(&stage.to_string_lossy())
            );
            failed
        }
    };
    publish(&dir, &part, name)?;
    ensure!(!failed, "one or more paths could not be restored");
    Ok(())
}

#[derive(Debug)]
struct Unverified;
impl std::fmt::Display for Unverified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cannot certify or safely remove staged file")
    }
}

fn child_file(state: &State, id: String, dir: &File, name: &OsStr) -> Result<()> {
    let flags = OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut out = File::from(openat(dir, name, flags, Mode::RUSR | Mode::WUSR)?);
    let result = (|| -> Result<()> {
        let reader = state.vault.open_file(id)?;
        loop {
            // Even an empty file needs the reader's final whole-content hash check.
            let chunk = reader.read_next(4 << 20)?;
            if chunk.is_empty() {
                break;
            }
            out.write_all(&chunk)?;
        }
        out.sync_all()?;
        Ok(())
    })();
    let finish = (|| -> Result<()> {
        let opened = rustix::fs::fstat(&out)?;
        let now = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        ensure!(
            (opened.st_dev, opened.st_ino) == (now.st_dev, now.st_ino),
            "restored file replaced"
        );
        if result.is_err() {
            rustix::fs::unlinkat(dir, name, AtFlags::empty())?;
        }
        Ok(())
    })();
    if let Err(e) = finish {
        let e = match result {
            Err(original) => original.context(format!("cleanup failed: {e:#}")),
            Ok(()) => e,
        };
        return Err(e.context(Unverified));
    }
    result
}

mod frontier;
mod parallel;
use frontier::Frontier;

fn tree(state: &State, id: String, root: File, ui: &Ui) -> (bool, bool) {
    let mut may_contain_partial = false;
    let mut pending = Frontier::new(id);
    let mut failed = false;
    while let Some((id, parent)) = pending.pop() {
        let rel = pending.relative(parent);
        let result = (|| -> Result<()> {
            let mut dir = root.try_clone()?;
            for component in &rel {
                dir = openat(&dir, component, DIR, Mode::empty())?.into();
            }
            browse::children(&state.vault, &id, |n| {
                let result = (|| -> Result<()> {
                    ensure!(
                        ssync_format::is_valid_name(&n.name)
                            && !matches!(n.display_name.as_str(), "" | "." | "..")
                            && !n.display_name.contains(['/', '\0']),
                        "unsafe restore name"
                    );
                    let mut write = |name: &str| -> Result<()> {
                        match n.kind {
                            NodeKind::File => {
                                child_file(state, n.id.clone(), &dir, name.as_ref())?;
                            }
                            NodeKind::Dir => {
                                mkdirat(&dir, name, Mode::RWXU)?;
                                pending.push(parent, name, n.id.clone());
                            }
                        }
                        Ok(())
                    };
                    match write(&n.display_name) {
                        Err(e)
                            if !e.is::<Unverified>()
                                && e.downcast_ref::<Errno>() == Some(&Errno::EXIST) =>
                        {
                            let alternate = format!("{} [{}]", n.display_name, &n.id[..8]);
                            write(&alternate)
                                .with_context(|| format!("alternate name {alternate}"))?;
                            println!(
                                "renamed\t{}\t{}",
                                ui.field(&rel.join(&n.display_name).to_string_lossy()),
                                ui.field(&alternate)
                            );
                            Ok(())
                        }
                        other => other,
                    }
                })();
                if let Err(e) = result {
                    may_contain_partial |= e.is::<Unverified>();
                    failed = true;
                    eprintln!(
                        "failed\t{}\t{}",
                        ui.field(&rel.join(&n.display_name).to_string_lossy()),
                        ui.field(&format!("{e:#}"))
                    );
                }
                Ok(())
            })
        })();
        if let Err(e) = result {
            failed = true;
            eprintln!(
                "failed\t{}\t{}",
                ui.field(&rel.to_string_lossy()),
                ui.field(&format!("{e:#}"))
            );
        }
    }
    (failed, may_contain_partial)
}
