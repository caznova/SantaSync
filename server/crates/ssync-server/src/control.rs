use crate::ReloadAudit;
use crate::auth::{NamedPolicy, ReloadOutcome, ReloadRefusal};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::Semaphore,
};

const MAX_CONTROL_CMD_BYTES: usize = 256;
const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONTROL_CONNS: usize = 4;

fn refusal_reason(r: ReloadRefusal) -> &'static str {
    match r {
        ReloadRefusal::Busy => "busy",
        ReloadRefusal::Unreadable => "unreadable",
        ReloadRefusal::Malformed => "malformed",
        ReloadRefusal::StaleRevision => "stale_revision",
        ReloadRefusal::ConflictingContents => "conflicting_contents",
    }
}

pub fn handle_control_command(
    cmd: &str,
    named: Option<&NamedPolicy>,
    auditor: &ReloadAudit,
    scrub: Option<&ScrubHandle>,
) -> String {
    let cmd = cmd.trim();
    if cmd == "scrub" || cmd.starts_with("scrub ") {
        return match scrub {
            Some(handle) => handle.command(cmd),
            // The engine is off (`--enable-scrub` absent): nothing to drive.
            None => "{\"scrub\":\"disabled\"}\n".to_owned(),
        };
    }
    match cmd {
        "status" => match named {
            None => "{\"status\":\"legacy\",\"draining\":0}\n".to_owned(),
            Some(policy) => {
                let draining = policy.draining();
                let state = if draining > 0 {
                    "applied-draining"
                } else {
                    "complete"
                };
                format!("{{\"status\":\"{state}\",\"draining\":{draining}}}\n")
            }
        },
        "reload" => {
            let Some(policy) = named else {
                auditor.refused();
                return "{\"status\":\"refused\",\"reason\":\"legacy_mode\"}\n".to_owned();
            };
            if policy.draining() > 0 {
                auditor.refused();
                return format!(
                    "{{\"status\":\"busy\",\"draining\":{}}}\n",
                    policy.draining()
                );
            }
            match policy.reload() {
                Ok(outcome) => {
                    auditor.applied(&outcome);
                    match outcome {
                        ReloadOutcome::Applied {
                            revision,
                            draining: true,
                            ..
                        } => {
                            format!("{{\"status\":\"applied-draining\",\"revision\":{revision}}}\n")
                        }
                        ReloadOutcome::Applied {
                            revision,
                            draining: false,
                            ..
                        }
                        | ReloadOutcome::Idempotent { revision } => {
                            format!("{{\"status\":\"complete\",\"revision\":{revision}}}\n")
                        }
                    }
                }
                Err(ReloadRefusal::Busy) => {
                    auditor.refused();
                    "{\"status\":\"busy\"}\n".to_owned()
                }
                Err(refusal) => {
                    auditor.refused();
                    format!(
                        "{{\"status\":\"refused\",\"reason\":\"{}\"}}\n",
                        refusal_reason(refusal)
                    )
                }
            }
        }
        _ => "{\"status\":\"error\",\"reason\":\"unknown_command\"}\n".to_owned(),
    }
}

/// Local scrub control: the live bounded-integrity engine plus its data
/// root. Exposed by the server only when `--enable-scrub` is on; every
/// reply is sanitized JSON (counts and the random session handle, never
/// object IDs, names, paths or offsets). A live slice does bounded work
/// (at most 256 entries, 64 MiB, 2 s) inside the control IO timeout.
#[derive(Clone)]
pub struct ScrubHandle {
    engine: Arc<crate::scrub::Scrub>,
    root: PathBuf,
}

impl ScrubHandle {
    pub(crate) fn new(engine: Arc<crate::scrub::Scrub>, root: PathBuf) -> Self {
        Self { engine, root }
    }

    fn command(&self, cmd: &str) -> String {
        let mut parts = cmd.split_whitespace();
        match parts.next() {
            Some("scrub") => {}
            _ => return "{\"scrub\":\"refused\"}\n".to_owned(),
        }
        match (parts.next(), parts.next(), parts.next()) {
            (Some("status") | None, None, None) => self.status_reply(),
            (Some("start"), None, None) => self.start_reply(),
            (Some("next"), Some(id), None) => self.next_reply(id),
            (Some("cancel"), Some(id), None) => self.cancel_reply(id),
            _ => "{\"scrub\":\"refused\"}\n".to_owned(),
        }
    }

    fn status_reply(&self) -> String {
        let session = if self.engine.session_live() {
            "live"
        } else {
            "idle"
        };
        let cycle = match self.engine.cycle_snapshot() {
            Some((state, c)) => format!(
                "\"cycle\":{{\"state\":\"{}\",\"examined\":{},\"objects\":{},\"bytes\":{},\"problems\":{},\"unstable\":{}}}",
                state.name(),
                c.entries_examined,
                c.objects_checked,
                c.bytes_read,
                c.problems,
                c.unstable
            ),
            None => "\"cycle\":null".to_owned(),
        };
        format!("{{\"scrub\":\"enabled\",\"session\":\"{session}\",{cycle}}}\n")
    }

    fn start_reply(&self) -> String {
        if self.engine.session_live() {
            return "{\"scrub\":\"busy\"}\n".to_owned();
        }
        match self.engine.start(&self.root) {
            Ok(id) => format!("{{\"scrub\":\"started\",\"session\":\"{id}\"}}\n"),
            Err(_) => "{\"scrub\":\"refused\"}\n".to_owned(),
        }
    }

    fn next_reply(&self, id: &str) -> String {
        match self.engine.next(id, None, None) {
            Ok(slice) => format!(
                "{{\"scrub\":\"{}\",\"examined\":{},\"bytes\":{},\"problems\":{},\"unstable\":{},\"total\":{{\"examined\":{},\"objects\":{},\"bytes\":{},\"problems\":{},\"unstable\":{}}}}}\n",
                slice.state.name(),
                slice.counts.entries_examined,
                slice.counts.bytes_read,
                slice.counts.problems,
                slice.counts.unstable,
                slice.cumulative.entries_examined,
                slice.cumulative.objects_checked,
                slice.cumulative.bytes_read,
                slice.cumulative.problems,
                slice.cumulative.unstable
            ),
            Err(_) => "{\"scrub\":\"refused\"}\n".to_owned(),
        }
    }

    fn cancel_reply(&self, id: &str) -> String {
        match self.engine.cancel(id) {
            Ok(()) => "{\"scrub\":\"cancelled\"}\n".to_owned(),
            Err(_) => "{\"scrub\":\"refused\"}\n".to_owned(),
        }
    }
}

async fn handle_stream(
    mut stream: UnixStream,
    named: Option<Arc<NamedPolicy>>,
    auditor: ReloadAudit,
    scrub: Option<ScrubHandle>,
) {
    let mut buf = [0u8; MAX_CONTROL_CMD_BYTES];
    let read_res = tokio::time::timeout(CONTROL_IO_TIMEOUT, stream.read(&mut buf)).await;
    let n = match read_res {
        Ok(Ok(n)) if n > 0 => n,
        _ => return,
    };
    let cmd = String::from_utf8_lossy(&buf[..n]);
    let reply = handle_control_command(&cmd, named.as_deref(), &auditor, scrub.as_ref());
    let _ = tokio::time::timeout(CONTROL_IO_TIMEOUT, stream.write_all(reply.as_bytes())).await;
    let _ = stream.shutdown().await;
}

#[derive(Debug)]
pub struct ControlSocket {
    path: PathBuf,
    listener: UnixListener,
}

/// Outcome of establishing the local control surface at startup.
#[derive(Debug)]
pub enum ControlBind {
    /// The socket is bound and owner-only; the control surface is live.
    Bound(ControlSocket),
    /// The data filesystem could not allocate an inode for the socket
    /// (`ENOSPC`/`EDQUOT`). The surface is disabled by absence — nothing can
    /// connect to what does not exist — so an inode-exhausted filesystem
    /// still reaches the documented read-only degraded mode instead of
    /// dying at startup. A clean restart re-establishes the socket.
    Unavailable(std::io::Error),
}

/// Only the allocation shortfalls the storage capability probe already
/// treats as a degraded (read-only), not fatal, state. A permission,
/// namespace or any other bind failure keeps startup fatal.
fn resource_shortfall(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
    )
}

/// The control socket is only ever created under an owner-only directory.
/// Its `0600` mode is applied after the bind, and a group- or
/// world-accessible parent would expose the not-yet-chmodded socket in the
/// window between the two; the data directory must be `0700` (the
/// deployment note in `docs/DEPLOY.md`) before a socket is created. A
/// shared parent is a fatal refusal, never a degradation.
fn check_owner_only_parent(path: &Path) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mode = std::fs::metadata(parent)?.permissions().mode();
    if mode & 0o077 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the control socket directory must be owner-only (0700)",
        ));
    }
    Ok(())
}

/// A connected peer may operate the control surface only when it is the
/// service account itself or root. Every other uid — including one whose
/// credentials cannot be read — is dropped before any command is read.
fn peer_permitted(uid: u32) -> bool {
    uid == rustix::process::geteuid().as_raw() || uid == 0
}

impl ControlSocket {
    /// Bind the owner-only control socket at `path`.
    ///
    /// The socket lives inside the data directory, so a filesystem without a
    /// free inode cannot provide it. That shortfall must not defeat the
    /// degraded read-only startup: it degrades to
    /// [`ControlBind::Unavailable`]. Failing to establish the owner-only
    /// mode of an existing socket would leave a surface others may connect
    /// to, so that — like every non-shortfall failure — stays fatal, and the
    /// half-secured socket file is never left behind.
    pub fn bind(path: &Path) -> std::io::Result<ControlBind> {
        Self::bind_with(path, |p| UnixListener::bind(p))
    }

    fn bind_with<F>(path: &Path, bind: F) -> std::io::Result<ControlBind>
    where
        F: FnOnce(&Path) -> std::io::Result<UnixListener>,
    {
        check_owner_only_parent(path)?;
        let _ = std::fs::remove_file(path);
        let listener = match bind(path) {
            Ok(listener) => listener,
            Err(e) if resource_shortfall(&e) => {
                diagnostic!(
                    "control socket unavailable ({e}); serving without the local control surface"
                );
                return Ok(ControlBind::Unavailable(e));
            }
            Err(e) => return Err(e),
        };
        if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
            let _ = std::fs::remove_file(path);
            return Err(e);
        }
        Ok(ControlBind::Bound(Self {
            path: path.to_owned(),
            listener,
        }))
    }

    pub async fn run(
        self,
        named: Option<Arc<NamedPolicy>>,
        auditor: ReloadAudit,
        scrub: Option<ScrubHandle>,
    ) {
        let sem = Arc::new(Semaphore::new(MAX_CONTROL_CONNS));
        while let Ok((stream, _)) = self.listener.accept().await {
            // Fail closed: a peer whose credentials cannot be read, or one
            // that is neither the service account nor root, never reaches a
            // command.
            let permitted = stream
                .peer_cred()
                .map(|cred| peer_permitted(cred.uid()))
                .unwrap_or(false);
            if !permitted {
                continue;
            }
            let Ok(permit) = sem.clone().try_acquire_owned() else {
                continue;
            };
            let named = named.clone();
            let auditor = auditor.clone();
            let scrub = scrub.clone();
            tokio::spawn(async move {
                let _permit = permit;
                handle_stream(stream, named, auditor, scrub).await;
            });
        }
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_allocation_shortfalls_degrade_the_control_socket() {
        // 28 = ENOSPC on this platform: an inode-exhausted filesystem.
        let shortfalls = [
            std::io::Error::from_raw_os_error(28),
            std::io::Error::from(std::io::ErrorKind::StorageFull),
            std::io::Error::from(std::io::ErrorKind::QuotaExceeded),
        ];
        for err in &shortfalls {
            assert!(resource_shortfall(err), "{err}");
        }
        // Every other failure stays fatal: permission, absence, squatting.
        for code in [
            1,  /* EPERM */
            2,  /* ENOENT */
            13, /* EACCES */
            21, /* EISDIR */
        ] {
            let err = std::io::Error::from_raw_os_error(code);
            assert!(!resource_shortfall(&err), "{err}");
        }
        assert!(!resource_shortfall(&std::io::Error::other("unclassified")));
    }

    #[test]
    fn a_shortfall_at_bind_degrades_and_leaves_no_socket() {
        let dir = tempfile::tempdir().unwrap();
        // The data directory is owner-only, as the socket requires.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("control.sock");
        let outcome =
            ControlSocket::bind_with(&path, |_| Err(std::io::Error::from_raw_os_error(28)))
                .unwrap();
        assert!(matches!(outcome, ControlBind::Unavailable(_)));
        assert!(!path.exists());
    }

    #[test]
    fn any_other_bind_failure_stays_fatal() {
        let dir = tempfile::tempdir().unwrap();
        // The data directory is owner-only, as the socket requires.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("control.sock");
        // 13 = EACCES: a permission problem is never degraded away.
        let err = ControlSocket::bind_with(&path, |_| Err(std::io::Error::from_raw_os_error(13)))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(13));
        assert!(!path.exists());
    }

    #[test]
    fn the_control_socket_parent_must_be_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        let path = shared.join("control.sock");
        for mode in [0o755, 0o770, 0o707, 0o777] {
            std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(mode)).unwrap();
            // The parent check refuses fatally before the bind runs at all.
            let err = ControlSocket::bind_with(&path, |_| {
                panic!("the bind must not be reached under a shared parent")
            })
            .unwrap_err();
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied,
                "mode {mode:o} must refuse"
            );
            assert!(!path.exists());
        }
        // An owner-only parent reaches the bind (a shortfall here degrades).
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o700)).unwrap();
        let outcome =
            ControlSocket::bind_with(&path, |_| Err(std::io::Error::from_raw_os_error(28)))
                .unwrap();
        assert!(matches!(outcome, ControlBind::Unavailable(_)));
    }

    #[test]
    fn only_the_service_account_or_root_may_operate_the_control_surface() {
        let euid = rustix::process::geteuid().as_raw();
        assert!(peer_permitted(euid), "the service account itself");
        assert!(peer_permitted(0), "root");
        let other = if euid == 0 {
            1
        } else if euid == 1 {
            2
        } else {
            1
        };
        assert!(!peer_permitted(other), "uid {other} must refuse");
    }

    #[tokio::test]
    async fn a_squatted_socket_path_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        // The data directory is owner-only, as the socket requires.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("control.sock");
        std::fs::create_dir(&path).unwrap();
        assert!(ControlSocket::bind(&path).is_err());
        // The foreign namespace object is left untouched.
        assert!(path.is_dir());
    }

    #[tokio::test]
    async fn a_bound_socket_is_owner_only_and_removed_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        // The data directory is owner-only, as the socket requires.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("control.sock");
        let socket = match ControlSocket::bind(&path).unwrap() {
            ControlBind::Bound(socket) => socket,
            ControlBind::Unavailable(e) => panic!("unexpected degradation: {e}"),
        };
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        drop(socket);
        assert!(!path.exists());
    }

    #[test]
    fn control_commands_return_sanitized_json() {
        let auditor = ReloadAudit::noop();
        let status = handle_control_command("status\n", None, &auditor, None);
        assert!(status.contains("\"status\":\"legacy\""));
        let reload = handle_control_command("reload\n", None, &auditor, None);
        assert!(reload.contains("\"status\":\"refused\""));
        let unknown = handle_control_command("drop_table\n", None, &auditor, None);
        assert!(unknown.contains("\"reason\":\"unknown_command\""));
    }

    #[test]
    fn scrub_commands_answer_disabled_without_the_handle() {
        let auditor = ReloadAudit::noop();
        for cmd in [
            "scrub",
            "scrub status",
            "scrub start",
            "scrub next ab",
            "scrub cancel ab",
        ] {
            let reply = handle_control_command(cmd, None, &auditor, None);
            assert_eq!(reply, "{\"scrub\":\"disabled\"}\n", "{cmd}");
        }
        // Malformed scrub commands with a handle refuse instead of panicking.
        let handle = ScrubHandle::new(
            std::sync::Arc::new(crate::scrub::Scrub::new(false, 0)),
            std::path::PathBuf::from("/nonexistent"),
        );
        assert_eq!(
            handle_control_command("scrub frobnicate", None, &auditor, Some(&handle)),
            "{\"scrub\":\"refused\"}\n"
        );
    }

    #[test]
    fn scrub_handle_drives_a_real_session_sanitized() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("blobs")).unwrap();
        // Minimal real journal: header frame only.
        let id: crate::journal::Id = [7u8; 16];
        let header = crate::journal::encode(&id, 0, crate::journal::HEADER, &[&3u32.to_be_bytes()]);
        std::fs::write(root.join("journal"), &header).unwrap();
        let auditor = ReloadAudit::noop();
        let handle = ScrubHandle::new(
            std::sync::Arc::new(crate::scrub::Scrub::new(true, 0)),
            root.to_owned(),
        );
        let status = handle_control_command("scrub status", None, &auditor, Some(&handle));
        assert!(status.contains("\"scrub\":\"enabled\""), "{status}");
        assert!(status.contains("\"session\":\"idle\""), "{status}");
        assert!(status.contains("\"cycle\":null"), "{status}");
        let start = handle_control_command("scrub start", None, &auditor, Some(&handle));
        assert!(start.contains("\"scrub\":\"started\""), "{start}");
        // Extract the 16-hex session id for next/cancel round-trips.
        let id = start
            .split("\"session\":\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("session id")
            .to_owned();
        assert_eq!(id.len(), 16);
        let busy = handle_control_command("scrub start", None, &auditor, Some(&handle));
        assert_eq!(busy, "{\"scrub\":\"busy\"}\n");
        let next =
            handle_control_command(&format!("scrub next {id}"), None, &auditor, Some(&handle));
        assert!(next.contains("\"scrub\":\"complete\""), "{next}");
        assert!(next.contains("\"problems\":0"), "{next}");
        // Invalid session handles are refused, never detailed.
        let bad =
            handle_control_command("scrub next deadbeefdeadbeef", None, &auditor, Some(&handle));
        assert_eq!(bad, "{\"scrub\":\"refused\"}\n");
        let cancel =
            handle_control_command(&format!("scrub cancel {id}"), None, &auditor, Some(&handle));
        assert_eq!(cancel, "{\"scrub\":\"cancelled\"}\n");
    }
}
