//! Startup and owner recovery policy. Decisions use the same read-only scan as verify.
mod evidence;
use crate::{
    directory::{self, Directory, sync_dir},
    journal::{self, End, Journal, Scan},
    readback::Receipt,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

fn equal_range(file: &File, reader: impl Read, candidate: &File, length: u64) -> io::Result<bool> {
    let m = candidate.metadata()?;
    let source = file.metadata()?;
    // In particular, a hard link to journal would be truncated along with it.
    if m.len() != length || m.dev() != source.dev() || m.ino() == source.ino() {
        return Ok(false);
    }
    Receipt::copy(reader, io::sink())?.matches(candidate)
}

fn note_legacy_stages(root: &Path) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b"journal-evidence-")
            && name.as_encoded_bytes().ends_with(b".incomplete")
        {
            diagnostic!("leaving legacy incomplete journal evidence {name:?}");
        }
    }
    Ok(())
}

fn evidence(root: &Path, file: &File, tail: Option<&[u8]>) -> Result<PathBuf> {
    let (kind, length) = match tail {
        Some(bytes) => ("tail", bytes.len() as u64),
        None => ("damaged", file.metadata()?.len()),
    };
    let reader = || -> io::Result<Box<dyn Read + '_>> {
        Ok(match tail {
            Some(bytes) => Box::new(bytes),
            None => {
                let mut source = file;
                source.rewind()?;
                Box::new(source)
            }
        })
    };
    let copy = || -> Result<PathBuf> {
        let prefix = format!("journal.{kind}-");
        let mut newest = None;
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(stamp) = name
                .strip_prefix(&prefix)
                .and_then(|s| s.parse::<u64>().ok())
            else {
                continue;
            };
            if entry.file_type()?.is_file()
                && entry.metadata()?.len() == length
                && newest.as_ref().is_none_or(|(s, _)| stamp > *s)
            {
                newest = Some((stamp, entry.path()));
            }
        }
        let mut stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        if let Some((last, path)) = newest {
            match File::open(&path) {
                Ok(previous) if equal_range(file, reader()?, &previous, length)? => {
                    journal::sync(&previous)?;
                    sync_dir(root)?;
                    return Ok(path);
                }
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => (),
                Err(e) => return Err(e.into()),
            }
            // Even if the clock moved backwards, a retry compares THIS copy.
            stamp = stamp.max(
                last.checked_add(1)
                    .context("journal evidence timestamp overflow")?,
            );
        }
        evidence::copy(root, reader()?, length, kind, stamp)
    };
    copy().with_context(||format!("cannot save journal evidence in {}; check free space (need {length} bytes) and permissions",root.display()))
}
fn cut(file: &File, good: u64) -> Result<()> {
    file.set_len(good)?;
    journal::sync(file)?;
    Ok(())
}
fn inspect(root: &Path, writable: bool) -> Result<(File, Scan)> {
    let file = File::options()
        .read(true)
        .write(writable)
        .open(root.join("journal"))
        .context("open journal")?;
    let scan = journal::scan(&file).context("read journal")?;
    Ok((file, scan))
}
pub(crate) fn start(dir: &std::sync::Arc<Directory>) -> Result<(crate::blobs::Index, Journal)> {
    let root = &dir.root;
    note_legacy_stages(root)?;
    let (index, file, scan) = if dir.initialize {
        Directory::clean_tmp(root)?;
        dir.prepare_storage()?;
        let index = crate::Blobs::scan(dir)?;
        let temp = dir.temp_file()?;
        directory::init_step("staged");
        journal::initialize(temp.as_file())?;
        directory::init_step("committed");
        let scan = journal::scan(temp.as_file())?;
        ensure!(
            scan.end == End::Clean,
            "invalid initialized journal at offset {}",
            scan.good
        );
        let file = temp
            .persist_noclobber(root.join("journal"))
            .context("publish initialized journal")?;
        directory::init_step("published");
        sync_dir(root)?;
        (index, file, scan)
    } else {
        let (file, scan) = inspect(root, true)?;
        if let End::Refuse(reason) = scan.end {
            bail!("journal at offset {}: {reason}", scan.good)
        }
        let index = crate::Blobs::scan(dir)?;
        // Preserve the bytes under the existing locks before creating LOCK,
        // recreating tmp or running any probe. No estimate is a reservation.
        Directory::clean_tmp(root)?;
        let saved = if matches!(scan.end, End::Tail(_)) {
            Some(evidence(root, &file, Some(&scan.tail_bytes))?)
        } else {
            None
        };
        let tmp = root.join("tmp");
        let missing = !tmp.try_exists()?;
        let prepare = || -> Result<()> {
            dir.prepare_storage()?;
            if let (End::Tail(n), Some(saved)) = (&scan.end, saved) {
                journal::check_named_file(&file, &root.join("journal"))
                    .context("journal changed before cut")?;
                cut(&file, scan.good)?;
                diagnostic!(
                    "journal: cut {n} tail bytes at offset {}; saved in {}; log_head={}",
                    scan.good,
                    saved.display(),
                    scan.index.head()
                );
            }
            Ok(())
        };
        if let Err(e) = prepare() {
            if missing && tmp.try_exists()? {
                fs::remove_dir(tmp)?;
            }
            return Err(e);
        }
        (index, file, scan)
    };
    // Even on a clean scan the last complete frame may have reached the
    // kernel just before SIGKILL, before its original writer's sync. Fence it
    // before any client can receive an idempotent success for those bytes.
    journal::sync(&file)?;
    sync_dir(root)?;
    dir.mark_initialized()?;
    Ok((index, Journal::open_named(file, scan, dir.clone())?))
}

/// Called on the unpublished copy after offline verify and access checks.
/// Recheck the journal and packed data under the stage lock before completing its marker.
/// No truncation, initialization or degraded (out-of-space) probe success.
pub fn finish_restore(root: &Path) -> Result<()> {
    ensure!(root.join("journal").try_exists()?, "missing staged journal");
    let (dir, _lease) = Directory::open(root)?;
    ensure!(!dir.initialize, "missing staged journal");
    let (_, scan) = inspect(root, false)?;
    if let End::Refuse(reason) = scan.end {
        bail!("journal at offset {}: {reason}", scan.good);
    }
    crate::packfile::scan::verify(root, dir.clone_locked_root()?, |_| ())
        .context("staged packs")?;
    directory::ensure_child(root, "tmp")?;
    dir.probe_storage()
        .with_context(|| format!("scratch probe in {}", root.join("tmp").display()))?;
    dir.mark_initialized()?;
    sync_dir(root)?;
    Ok(())
}

pub fn recover(root: &Path) -> Result<()> {
    let _guard = directory::offline_lock(root, directory::OfflineMode::Recover)?;
    directory::check_shape(root)?;
    note_legacy_stages(root)?;
    let (file, scan) = inspect(root, false)?;
    let mut out = io::stdout().lock();
    let End::Refuse(reason) = scan.end else {
        writeln!(out, "journal accepted by start; nothing to recover")?;
        return Ok(());
    };
    ensure!(
        scan.good != 0,
        "journal at offset 0: {reason}; restore a checked backup"
    );
    writeln!(
        out,
        "journal at offset {}: {reason}; keeping log_head={} vault_versions={}",
        scan.good,
        scan.index.head(),
        scan.index.versions
    )?;
    let mut count = 0;
    let complete = scan.following(&file, |off, kind, n| {
        count += 1;
        writeln!(out, "not kept: offset={off} {kind}={n}")
    })?;
    let qualifier = if complete {
        ""
    } else {
        "search incomplete: at least "
    };
    writeln!(
        out,
        "{qualifier}{count} valid frames outside prefix. Records after this point may have been acknowledged and will be only in the evidence copy."
    )?;
    // LOCK is held throughout. Obtain a writable descriptor only after the
    // read-only decision, and before allocating an evidence copy.
    let name = root.join("journal");
    let writer = File::options().write(true).open(&name)?;
    let inspected = file.metadata()?;
    let opened = writer.metadata()?;
    ensure!(
        (inspected.dev(), inspected.ino()) == (opened.dev(), opened.ino()),
        "journal replaced since inspection"
    );
    journal::check_named_file(&writer, &name).context("journal changed before evidence copy")?;
    Directory::clean_tmp(root)?;
    let saved = evidence(root, &file, None)?;
    writeln!(out, "evidence copy: {}", saved.display())?;
    out.flush()?;
    journal::check_named_file(&writer, &name).context("journal changed before cut")?;
    cut(&writer, scan.good)?;
    writeln!(out, "recovered log_head={}", scan.index.head())?;
    Ok(())
}

/// Offline upgrade enabling physical v2 GC sweep on an existing data directory.
/// Requires an exclusive offline lock and a clean `verify` pass before stamping
/// the verified canonical journal prefix marker in `gc/sweep_v2`.
pub fn upgrade_gc(root: &Path) -> Result<()> {
    ensure!(
        crate::verify_with_options(root, true),
        "refusing to enable GC sweep: offline verify failed on {}",
        root.display()
    );
    let _guard = crate::directory::offline_lock(
        root,
        crate::directory::OfflineMode::Verify {
            source_stopped: true,
        },
    )?;
    directory::check_shape(root)?;
    let (head, prefix) = match File::open(root.join("journal")) {
        Ok(file) => {
            let scan = journal::scan(&file).context("read journal")?;
            ensure!(
                matches!(scan.end, End::Clean),
                "journal has unrecovered tail or damage; run recover first"
            );
            (scan.index.head(), scan.index.prefix)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (0, journal::initial_prefix()),
        Err(e) => return Err(e.into()),
    };
    crate::gc::write_upgraded_sweep_marker(root, head, &prefix)?;
    writeln!(
        io::stdout().lock(),
        "upgraded gc sweep v2 log_head={head} prefix={}",
        hex::encode(prefix)
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    #[test]
    fn evidence_is_independent_durable_content_not_a_filename() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = File::create_new(root.join("journal")).unwrap();
        let bytes = vec![5; 131_073];
        file.write_all_at(&bytes, 0).unwrap();
        for (kind, from) in [("damaged", 0), ("tail", 7)] {
            let alias = root.join(format!("journal.{kind}-1"));
            fs::hard_link(root.join("journal"), &alias).unwrap();
            let wrong = root.join(format!("journal.{kind}-2"));
            let mut different = bytes[from..].to_vec();
            *different.last_mut().unwrap() ^= 1;
            fs::write(&wrong, &different).unwrap();
            use std::os::unix::fs::PermissionsExt;
            let archived = root.join(format!("journal.{kind}-3"));
            fs::write(&archived, &different).unwrap();
            fs::set_permissions(&archived, fs::Permissions::from_mode(0o000)).unwrap();
            let tail = (kind == "tail").then_some(&bytes[from..]);
            let saved = evidence(root, &file, tail).unwrap();
            assert_ne!(saved, alias);
            assert_ne!(saved, wrong);
            let unfinished = root.join("journal-evidence-ABC123.incomplete");
            fs::write(&unfinished, b"partial").unwrap();
            let foreign = root.join("journal-evidence-owner-notes.incomplete");
            fs::write(&foreign, b"keep").unwrap();
            assert_eq!(evidence(root, &file, tail).unwrap(), saved);
            assert_eq!(fs::read(saved).unwrap(), bytes[from..]);
            assert_eq!(fs::read(unfinished).unwrap(), b"partial");
            assert!(foreign.exists());
            assert_eq!(fs::read(wrong).unwrap(), different);
        }
    }
}
