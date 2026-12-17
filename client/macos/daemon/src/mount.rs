use crate::{
    error::{Code, invalid},
    nfs::{ReadCache, Shared, Vfs},
    state::State,
};
use anyhow::Result;
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use rustix::fs::{AtFlags, Mode, OFlags, fchmod, fstat, open, unlinkat};
use std::{
    ffi::OsString,
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::Ordering,
};
use tokio::runtime::Runtime;
/// How the NFS mount is presented by macOS: a plain folder (`nobrowse`) or a
/// drive-style mount that Finder treats as a volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountMode {
    Folder,
    Drive,
}
impl MountMode {
    /// JSON wire value; the Swift client matches on these exact strings.
    pub fn as_str(self) -> &'static str {
        match self {
            MountMode::Folder => "folder",
            MountMode::Drive => "drive",
        }
    }
    /// Parse the optional `mount_mode` RPC value. `None`/`null` defaults to `Folder`.
    pub fn parse(v: Option<&serde_json::Value>) -> Result<Self> {
        match v {
            None | Some(serde_json::Value::Null) => Ok(MountMode::Folder),
            Some(serde_json::Value::String(s)) if s == "folder" => Ok(MountMode::Folder),
            Some(serde_json::Value::String(s)) if s == "drive" => Ok(MountMode::Drive),
            _ => Err(invalid()),
        }
    }
    fn options(self, port: u16) -> String {
        let base = format!(
            "vers=3,tcp,nolocks,locallocks,port={port},mountport={port},soft,timeo=10,retrans=2"
        );
        match self {
            // `nobrowse` hides the mount from Finder's sidebar/drive list.
            MountMode::Folder => base + ",nobrowse",
            MountMode::Drive => base,
        }
    }
}
pub struct Mount {
    pub path: PathBuf,
    pub mode: MountMode,
    cache_guard: std::sync::Arc<ReadCache>,
    runtime: Option<Runtime>,
}
impl Drop for Mount {
    fn drop(&mut self) {
        // Cancel the listener and established sockets. A remote blob GET in
        // spawn_blocking must not delay vault.lock(); core invalidates its reader.
        self.purge_cache();
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_background()
        }
    }
}
fn quiet(cmd: &mut Command) -> bool {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
fn is_finder_metadata(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| s == ".DS_Store" || s == ".localized" || s.starts_with("._"))
}
fn prepare_mount_dir(path: &Path, state_dir: &Path) -> Result<PathBuf> {
    if !path.is_absolute()
        || path.as_os_str().is_empty()
        || path.components().any(|c| c == Component::ParentDir)
    {
        return Err(invalid());
    }
    let normalized: PathBuf = path.components().collect();
    if normalized.symlink_metadata().is_err() {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&normalized)
            .map_err(|_| invalid())?;
    }
    let fd = open(
        &normalized,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|_| invalid())?;
    let stat = fstat(&fd).map_err(|_| invalid())?;
    if stat.st_uid != rustix::process::geteuid().as_raw() {
        return Err(invalid());
    }
    let canonical = normalized.canonicalize().map_err(|_| invalid())?;
    if canonical.starts_with(state_dir) || state_dir.starts_with(&canonical) {
        return Err(invalid());
    }
    // Finder creates `.DS_Store` when viewing an unmounted mount point. Accept an empty
    // directory or one containing only non-symlink Finder metadata files; reject any real file.
    let mut metadata_files: Vec<OsString> = Vec::new();
    for entry in fs::read_dir(&canonical)? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_file() && is_finder_metadata(&name) {
            metadata_files.push(name);
        } else {
            return Err(invalid());
        }
    }
    // Tighten 0755 folders created by NSOpenPanel / Finder only after proving no user files exist.
    if stat.st_mode & 0o077 != 0 {
        fchmod(&fd, Mode::from_raw_mode(0o700)).map_err(|_| invalid())?;
    }
    for name in metadata_files {
        let _ = unlinkat(&fd, name.as_os_str(), AtFlags::empty());
    }
    Ok(canonical)
}
impl Mount {
    /// Starts the loopback NFSv3 mount. **Known local exposure: Q2 finding SHOULD-6 is OUTSTANDING.**
    ///
    /// The random 32-hex export capability is a bearer capability passed to `/sbin/mount_nfs` in
    /// argv, so other local accounts can read it via `ps` for the duration of the mount call, and
    /// the loopback `nfsserve` endpoint is plain TCP: it authenticates no peer UID (there is no
    /// `LOCAL_PEERCRED`-style check). A same-host process under another login account could
    /// therefore race the mount window, present the capability and obtain file handles to the
    /// unlocked vault. Disabling MNT once `mount_nfs` returns narrows the window; it does not
    /// close it, and a handle obtained inside the window stays usable for the life of the mount.
    ///
    /// No risk acceptance is authorized, including for a "single-user Mac" threat model.
    /// SHOULD-6 remains open until the exposure is mitigated, for example by replacing the
    /// mount with FileProvider or using an authenticated local transport with no argv-borne
    /// capability. See `macos/README.md`, "Local NFS mount exposure".
    pub fn start(state: &State, overlay: Shared, path: &Path, mode: MountMode) -> Result<Self> {
        let path = prepare_mount_dir(path, &state.dir)?;
        let export = hex::encode(ssync_format::random_id()?);
        // nfsserve advertises with_export_name via EXPORT. Keep the capability in the
        // unadvertised remainder of the MNT path, and disable MNT after mounting.
        let (prefix, suffix) = export.split_at(1);
        let vfs = Vfs::new(state.vault.clone(), overlay, suffix.to_owned())?;
        let gate = vfs.mounting.clone();
        let cache_guard = vfs.cache.clone();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()?;
        let mut listener = rt.block_on(NFSTcpListener::bind("127.0.0.1:0", vfs))?;
        listener.with_export_name(prefix);
        let port = listener.get_listen_port();
        rt.spawn(async move { listener.handle_forever().await });
        let opts = mode.options(port);
        let ok = quiet(
            Command::new("/sbin/mount_nfs")
                .args(["-o", &opts, &format!("127.0.0.1:/{export}")])
                .arg(&path),
        );
        gate.store(false, Ordering::Release);
        if !ok {
            return Err(Code("mount_failed").into());
        }
        Ok(Self {
            path,
            mode,
            cache_guard,
            runtime: Some(rt),
        })
    }
    pub fn purge_cache(&self) {
        self.cache_guard.purge_cache();
    }
    pub fn unmount(&self) -> Result<()> {
        self.purge_cache();
        if quiet(Command::new("/sbin/umount").arg(&self.path))
            || quiet(
                Command::new("/usr/sbin/diskutil")
                    .args(["unmount", "force"])
                    .arg(&self.path),
            )
        {
            Ok(())
        } else {
            Err(Code("mount_failed").into())
        }
    }
}
