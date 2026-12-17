//! Managed store format, foundation slice: explicit creation and reopen
//! validation only.
//!
//! A managed directory is a *new, previously absent* path on which [`init`]
//! wrote a durable, versioned format marker: a root entry named [`FORMAT_FILE`]
//! holding the single line `ssync-managed 1\n`. This slice implements no
//! managed serving and no sweep — there is no managed writer protocol here.
//! The marker exists so a future managed runtime and this build's v1 server
//! (`Directory::check_shape` refuses any directory containing the reserved
//! `format` entry) can tell managed directories apart from version 1 vaults.
//!
//! Nothing ever converts an existing directory: [`init`] requires the path to
//! be absent and refuses every existing entry — empty, legacy v1, file or
//! symlink. An `init` interrupted before the marker is complete leaves a
//! directory that stays refused (`validate` names it an interrupted init;
//! `init` still refuses the now-existing path) until the owner removes it by
//! hand. It held no data, so removal is the owner's explicit choice, never an
//! automatic conversion.
#![forbid(unsafe_code)]

use anyhow::{Context, bail, ensure};
use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::FileExt,
    path::Path,
};

/// Name of the versioned format marker file at the root of a managed
/// directory. Reserved: a version 1 data directory must not contain it
/// (see `Directory::check_shape`).
pub const FORMAT_FILE: &str = "format";
/// The only managed format version this build writes and accepts.
pub const FORMAT_VERSION: u32 = 1;

const PREFIX: &[u8] = b"ssync-managed ";
/// Largest accepted marker line: `PREFIX` plus a u32 plus a newline.
/// Anything longer is not a line this format family wrote.
const MAX_MARKER: usize = PREFIX.len() + 10 + 1;

fn marker_line(version: u32) -> Vec<u8> {
    format!("ssync-managed {version}\n").into_bytes()
}

/// Parse a complete marker line into its version. Distinguishes an
/// interrupted init (empty or truncated line) from an unknown marker.
fn parse_marker(bytes: &[u8]) -> anyhow::Result<u32> {
    ensure!(!bytes.is_empty(), "empty {FORMAT_FILE}: interrupted init");
    // A truncated write can stop inside the fixed prefix; only a divergence
    // is an unknown marker.
    let overlap = bytes.len().min(PREFIX.len());
    ensure!(
        bytes[..overlap] == PREFIX[..overlap],
        "unknown managed format marker in {FORMAT_FILE}"
    );
    ensure!(
        bytes.len() >= PREFIX.len(),
        "truncated managed format marker: interrupted init"
    );
    let line = &bytes[PREFIX.len()..];
    ensure!(
        line.ends_with(b"\n"),
        "truncated managed format marker: interrupted init"
    );
    let digits = &line[..line.len() - 1];
    ensure!(
        !digits.is_empty() && digits.iter().all(u8::is_ascii_digit),
        "unknown managed format marker in {FORMAT_FILE}"
    );
    let text = std::str::from_utf8(digits).expect("digits checked");
    let version: u32 = text.parse().context("unknown managed format marker")?;
    Ok(version)
}

/// Create a managed-format directory at a previously absent path and write
/// the versioned format marker durably. Returns the format version.
///
/// The path must not exist in any form: an existing directory (empty or a
/// legacy v1 vault), file or symlink is refused, and the directory is never
/// modified. Each parent that does not exist yet is created as a directory
/// and synced. The marker is written with `create_new` (a racing creator
/// loses), the file is fsynced, and then the directory is fsynced so the
/// marker entry is durable before `init` returns.
pub fn init(path: &Path) -> anyhow::Result<u32> {
    let path = std::path::absolute(path).context("cannot resolve the target path")?;
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            let what = if meta.is_symlink() {
                "a symlink"
            } else if meta.is_dir() {
                "an existing directory"
            } else {
                "an existing file"
            };
            bail!(
                "refusing to init a managed store at {}: {} is already there; \
                 init requires a previously absent directory and never converts \
                 an existing one",
                path.display(),
                what
            );
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        // A parent component is not a directory: the path cannot exist;
        // the parent walk below names the offending entry.
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => {}
        Err(e) => {
            return Err(e).with_context(|| format!("cannot inspect {}", path.display()));
        }
    }
    create_absent_dir(&path)?;
    let marker = path.join(FORMAT_FILE);
    let mut file = match File::create_new(&marker) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => bail!(
            "refusing to init a managed store at {}: {} appeared while \
             initializing; init never overwrites an existing marker",
            path.display(),
            FORMAT_FILE
        ),
        Err(e) => {
            return Err(e).with_context(|| format!("cannot create {}", marker.display()));
        }
    };
    file.write_all(&marker_line(FORMAT_VERSION))
        .and_then(|()| file.sync_all())
        .with_context(|| format!("cannot write {}", marker.display()))?;
    drop(file);
    crate::directory::sync_dir(&path).with_context(|| format!("cannot sync {}", path.display()))?;
    // Read-back rule: what was written must be what a reopen validates.
    let version = validate(&path).context("format marker read-back after init failed")?;
    ensure!(
        version == FORMAT_VERSION,
        "format marker read-back version mismatch"
    );
    Ok(version)
}

/// Validate a managed directory on reopen without changing it. Returns the
/// format version when the marker is complete and understood. A directory
/// that an interrupted init left without a complete marker, a symlinked or
/// non-regular marker, and unknown format versions are all refused.
pub fn validate(path: &Path) -> anyhow::Result<u32> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e)
            if e.kind() == io::ErrorKind::NotFound || e.kind() == io::ErrorKind::NotADirectory =>
        {
            bail!("no directory at {}: not a managed store", path.display());
        }
        Err(e) => {
            return Err(e).with_context(|| format!("cannot inspect {}", path.display()));
        }
    };
    ensure!(
        !meta.is_symlink(),
        "managed directory path {} is a symlink; refusing to follow it",
        path.display()
    );
    ensure!(meta.is_dir(), "{} is not a directory", path.display());
    let marker = path.join(FORMAT_FILE);
    let marker_meta = match fs::symlink_metadata(&marker) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => bail!(
            "no {FORMAT_FILE} marker in {}: interrupted init, or not a managed store",
            path.display()
        ),
        Err(e) => {
            return Err(e).with_context(|| format!("cannot inspect {}", marker.display()));
        }
    };
    // No follow: the marker is ours only if the name itself is a regular
    // file in the managed directory.
    ensure!(
        !marker_meta.is_symlink(),
        "{FORMAT_FILE} in {} is a symlink; refusing to follow it",
        path.display()
    );
    ensure!(
        marker_meta.is_file(),
        "{FORMAT_FILE} in {} is not a regular file",
        path.display()
    );
    let length = usize::try_from(marker_meta.len()).context("oversized marker length")?;
    ensure!(
        length <= MAX_MARKER,
        "oversized {FORMAT_FILE} in {}: unknown managed format",
        path.display()
    );
    // Opened no-follow so a racing rename cannot redirect the read into
    // another inode.
    let file = match rustix::fs::open(
        &marker,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW,
        rustix::fs::Mode::empty(),
    ) {
        Ok(file) => File::from(file),
        Err(rustix::io::Errno::NOENT) => bail!(
            "no {FORMAT_FILE} marker in {}: interrupted init, or not a managed store",
            path.display()
        ),
        Err(rustix::io::Errno::NOLINK) => bail!(
            "{FORMAT_FILE} in {} is a symlink; refusing to follow it",
            path.display()
        ),
        Err(e) => {
            return Err(io::Error::from(e))
                .with_context(|| format!("cannot open {}", marker.display()));
        }
    };
    let mut bytes = vec![0; length];
    file.read_exact_at(&mut bytes, 0)
        .with_context(|| format!("cannot read {}", marker.display()))?;
    let version = parse_marker(&bytes)?;
    ensure!(
        version == FORMAT_VERSION,
        "unknown managed format version {version} in {}: this build writes and \
         accepts version {FORMAT_VERSION} only",
        path.display()
    );
    Ok(version)
}

fn create_absent_dir(path: &Path) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("{} has no parent directory", path.display()))?;
    ensure_parent(parent)?;
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => bail!(
            "refusing to init a managed store at {}: it appeared while \
             initializing; init never converts an existing directory",
            path.display()
        ),
        Err(e) => {
            return Err(e).with_context(|| format!("cannot create {}", path.display()));
        }
    }
    crate::directory::sync_dir(parent)
        .with_context(|| format!("cannot sync {}", parent.display()))?;
    Ok(())
}

/// Ensure the parent chain of the new directory exists, is a directory and is
/// durable. Existing parents may be symlinked directories (a plain path
/// walk), only the final path must be genuinely absent.
fn ensure_parent(parent: &Path) -> anyhow::Result<()> {
    match fs::metadata(parent) {
        Ok(meta) => {
            ensure!(
                meta.is_dir(),
                "parent {} of the managed directory is not a directory",
                parent.display()
            );
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let grand = parent
                .parent()
                .ok_or_else(|| anyhow::anyhow!("{} has no parent directory", parent.display()))?;
            if grand != parent {
                ensure_parent(grand)?;
            }
            match fs::create_dir(parent) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    // A racing creator won; accept it only as a directory.
                    ensure!(
                        fs::metadata(parent)?.is_dir(),
                        "parent {} of the managed directory is not a directory",
                        parent.display()
                    );
                    return Ok(());
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("cannot create {}", parent.display()));
                }
            }
            crate::directory::sync_dir(grand)
                .with_context(|| format!("cannot sync {}", grand.display()))?;
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("cannot inspect {}", parent.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn init_ok(base: &Path, name: &str) -> std::path::PathBuf {
        let path = base.join(name);
        let version = init(&path).unwrap();
        assert_eq!(version, FORMAT_VERSION);
        path
    }

    fn err_of(result: anyhow::Result<u32>) -> String {
        format!("{:#}", result.unwrap_err())
    }

    /// A synthetic version 1 vault fixture: nothing here may be touched by
    /// init or validation.
    fn v1_fixture(base: &Path, name: &str) -> std::path::PathBuf {
        let path = base.join(name);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("journal"), b"v1 journal bytes").unwrap();
        fs::write(path.join("LOCK"), b"ssync-data 1\n").unwrap();
        fs::create_dir(path.join("blobs")).unwrap();
        path
    }

    #[test]
    fn init_on_absent_path_writes_exact_versioned_marker() {
        let base = tempfile::tempdir().unwrap();
        // Absent final path with absent parents exercises the parent walk.
        let path = init_ok(base.path(), "parents/child/store");
        let marker = path.join(FORMAT_FILE);
        let meta = fs::symlink_metadata(&marker).unwrap();
        assert!(meta.is_file() && !meta.is_symlink());
        assert_eq!(fs::read(&marker).unwrap(), b"ssync-managed 1\n");
        assert_eq!(validate(&path).unwrap(), 1);
        // Reopening the same store validates again, unchanged.
        assert_eq!(validate(&path).unwrap(), 1);
    }

    #[test]
    fn reinit_and_existing_paths_are_never_converted() {
        let base = tempfile::tempdir().unwrap();
        // A completed managed init: rerunning init on the now-existing
        // directory must refuse, not repair or touch it.
        let path = init_ok(base.path(), "store");
        let before = fs::read(path.join(FORMAT_FILE)).unwrap();
        let refused = err_of(init(&path));
        assert!(refused.contains("already there"), "{refused}");
        assert_eq!(fs::read(path.join(FORMAT_FILE)).unwrap(), before);

        // An existing empty directory is refused and left untouched.
        let empty = base.path().join("empty");
        fs::create_dir(&empty).unwrap();
        let refused = err_of(init(&empty));
        assert!(refused.contains("never converts"), "{refused}");
        assert!(!empty.join(FORMAT_FILE).try_exists().unwrap());

        // A legacy v1 vault is refused with its contents unchanged.
        let v1 = v1_fixture(base.path(), "v1");
        let refused = err_of(init(&v1));
        assert!(refused.contains("never converts"), "{refused}");
        assert_eq!(fs::read(v1.join("journal")).unwrap(), b"v1 journal bytes");
        assert_eq!(fs::read(v1.join("LOCK")).unwrap(), b"ssync-data 1\n");
        assert!(!v1.join(FORMAT_FILE).try_exists().unwrap());

        // An existing regular file and a dangling symlink are refused;
        // neither the file nor the symlink target is created through.
        let file = base.path().join("afile");
        fs::write(&file, b"x").unwrap();
        let refused = err_of(init(&file));
        assert!(refused.contains("existing file"), "{refused}");
        let dangling = base.path().join("dangling");
        std::os::unix::fs::symlink(base.path().join("nowhere"), &dangling).unwrap();
        let refused = err_of(init(&dangling));
        assert!(refused.contains("symlink"), "{refused}");
        assert!(!base.path().join("nowhere").try_exists().unwrap());
    }

    #[test]
    fn absent_parent_that_is_a_file_is_refused() {
        let base = tempfile::tempdir().unwrap();
        let blocker = base.path().join("blocker");
        fs::write(&blocker, b"not a directory").unwrap();
        let refused = err_of(init(&blocker.join("store")));
        assert!(refused.contains("not a directory"), "{refused}");
        // Nothing was created; probing through the file parent only yields
        // "absent" or ENOTDIR.
        assert!(!blocker.join("store").try_exists().unwrap_or(false));
    }

    #[test]
    fn validation_rejects_wrong_marker_types_and_follows_nothing() {
        let base = tempfile::tempdir().unwrap();
        let path = init_ok(base.path(), "store");
        let marker = path.join(FORMAT_FILE);

        // Wrong type: the marker replaced by a directory.
        fs::remove_file(&marker).unwrap();
        fs::create_dir(&marker).unwrap();
        let refused = err_of(validate(&path));
        assert!(refused.contains("not a regular file"), "{refused}");

        // Symlinked marker: refused without following, even when the target
        // holds a perfectly valid marker line.
        fs::remove_dir(&marker).unwrap();
        let target = base.path().join("elsewhere");
        fs::create_dir(&target).unwrap();
        fs::write(target.join(FORMAT_FILE), b"ssync-managed 1\n").unwrap();
        std::os::unix::fs::symlink(target.join(FORMAT_FILE), &marker).unwrap();
        let refused = err_of(validate(&path));
        assert!(refused.contains("symlink"), "{refused}");

        // A symlinked directory path itself is refused.
        let alias = base.path().join("alias");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        let refused = err_of(validate(&alias));
        assert!(refused.contains("symlink"), "{refused}");

        // An oversized entry named format is an unknown format, not a read.
        fs::remove_file(&marker).unwrap();
        fs::write(&marker, [b'a'; MAX_MARKER + 1]).unwrap();
        let refused = err_of(validate(&path));
        assert!(refused.contains("oversized"), "{refused}");
    }

    #[test]
    fn validation_rejects_wrong_marker_content() {
        let base = tempfile::tempdir().unwrap();
        let path = init_ok(base.path(), "store");
        let marker = path.join(FORMAT_FILE);
        fs::remove_file(&marker).unwrap();

        for (content, needle) in [
            (&b""[..], "empty"),
            (b"ssync-manag", "truncated"),
            (b"ssync-managed 1", "truncated"),
            (b"ssync-managed x\n", "unknown"),
            (b"ssync-managed 0\n", "version 0"),
            (b"ssync-managed 2\n", "version 2"),
            (b"ssync-data 1\n", "unknown managed format marker"),
            (b"garbage\n", "unknown managed format marker"),
        ] {
            fs::write(&marker, content).unwrap();
            let refused = err_of(validate(&path));
            assert!(refused.contains(needle), "{content:?}: {refused}");
        }
    }

    #[test]
    fn interrupted_init_stays_refused_for_init_and_validation() {
        let base = tempfile::tempdir().unwrap();
        // Crash fixture A: directory created, marker not yet written.
        let crashed = base.path().join("crashed");
        fs::create_dir(&crashed).unwrap();
        let refused = err_of(validate(&crashed));
        assert!(refused.contains("interrupted init"), "{refused}");
        let refused = err_of(init(&crashed));
        assert!(refused.contains("never converts"), "{refused}");
        assert!(!crashed.join(FORMAT_FILE).try_exists().unwrap());

        // Crash fixture B: marker file created, line not yet complete.
        let torn = base.path().join("torn");
        fs::create_dir(&torn).unwrap();
        fs::write(torn.join(FORMAT_FILE), b"ssync-managed 1").unwrap();
        let refused = err_of(validate(&torn));
        assert!(refused.contains("interrupted init"), "{refused}");
        let refused = err_of(init(&torn));
        assert!(refused.contains("never converts"), "{refused}");

        // A path with nothing at all is not a managed store either.
        let refused = err_of(validate(&base.path().join("missing")));
        assert!(refused.contains("not a managed store"), "{refused}");
    }
}
