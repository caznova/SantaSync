//! Opt-in pull replication: the read-only `/v1/replication/*` surface of a
//! primary, and the `replicate` client that keeps a bootable copy of it.
//! Only ciphertext and its public framing ever cross this interface.
use std::{
    collections::HashMap,
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, anyhow, bail, ensure};
use axum::{
    Extension, Json,
    body::{Body, Bytes},
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{
    App,
    auth::{Identity, Tokens},
    blobs::{Blobs, Id, MAX},
    checkpoint::{self, Bindings},
    db::{Closed, Db},
    directory::{Directory, sync_dir},
    error::{Error, Result},
    gc, journal as frames,
    packfile::MICRO_BLOB,
    parse_id,
    s3::{Client, Payload, Reply, read_private},
    store,
};

const PAGE: usize = 4096;
const CHUNK: u64 = 4 << 20;
/// Frame checksum length: the overlap that binds a replica to its primary.
const TAG: u64 = 32;

#[derive(Serialize, Deserialize)]
struct Entry {
    id: String,
    size: u64,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Manifest {
    blobs: Vec<Entry>,
    next_after: Option<String>,
    log_head: u64,
    journal_bytes: u64,
    vault_initialized: bool,
    vault_etag: Option<String>,
    has_checkpoint: bool,
}

#[derive(Deserialize)]
pub(crate) struct Page {
    after: Option<String>,
    limit: Option<usize>,
}

fn admitted(app: &App, identity: &Identity) -> Result<()> {
    if !app.config.enable_replication {
        return Err(Error::NotFound);
    }
    if !identity.valid() {
        return Err(Error::Unauthorized);
    }
    Ok(())
}

pub(crate) async fn manifest(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    query: std::result::Result<Query<Page>, QueryRejection>,
) -> Result<Json<Manifest>> {
    admitted(&app, &identity)?;
    let q = query.map_err(|_| Error::Bad("Invalid manifest query"))?.0;
    let after = q.after.as_deref().map(parse_id).transpose()?;
    let limit = q.limit.unwrap_or(PAGE);
    if !(1..=PAGE).contains(&limit) {
        return Err(Error::Bad("Manifest limit out of range"));
    }
    // The journal bound comes first: every blob it can refer to was already
    // committed, so the listing taken afterwards includes it.
    let state = app.db.committed().await?;
    let blobs = app.blobs.clone();
    let (page, more) = crate::storage_job(move || blobs.list(after, limit))
        .await
        .map_err(|_| Error::Internal)??;
    admitted(&app, &identity)?;
    Ok(Json(Manifest {
        next_after: page.last().filter(|_| more).map(|(id, _)| hex::encode(id)),
        blobs: page
            .into_iter()
            .map(|(id, size)| Entry {
                id: hex::encode(id),
                size,
            })
            .collect(),
        log_head: state.head,
        journal_bytes: state.bytes,
        vault_initialized: state.vault.is_some(),
        vault_etag: state.vault.map(|(etag, _)| hex::encode(etag)),
        has_checkpoint: app.config.enable_checkpoint && app.checkpoint.present(),
    }))
}

#[derive(Deserialize)]
pub(crate) struct Range {
    offset: u64,
    max_bytes: Option<u64>,
}

pub(crate) async fn journal(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    query: std::result::Result<Query<Range>, QueryRejection>,
) -> Result<Response> {
    admitted(&app, &identity)?;
    let q = query.map_err(|_| Error::Bad("Invalid journal query"))?.0;
    let max = q.max_bytes.unwrap_or(CHUNK);
    if !(1..=CHUNK).contains(&max) {
        return Err(Error::Bad("Journal max_bytes out of range"));
    }
    let lease = app.replies.reserve(max as usize).await;
    let (length, bytes) = app.db.journal_range(q.offset, max).await?;
    admitted(&app, &identity)?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (
                header::HeaderName::from_static("x-ssync-journal-len"),
                length.to_string(),
            ),
        ],
        lease.attach(bytes),
    )
        .into_response())
}

/// Storage errors deliberately have no Display (error.rs).
pub(crate) fn stored<T>(result: Result<T>) -> anyhow::Result<T> {
    result.map_err(|e| anyhow!("local storage: {e:?}"))
}

/// A v1 directory opened under its LOCK like a server start, without serving.
pub(crate) struct Local {
    pub blobs: Arc<Blobs>,
    pub db: Db,
    released: watch::Sender<()>,
    closed: Closed,
}

impl Local {
    pub fn open(root: &Path) -> anyhow::Result<Self> {
        let (dir, released) = Directory::open(root)?;
        ensure!(!dir.initialize, "missing journal in {}", root.display());
        let (index, journal) = store::start(&dir)?;
        let (db, closed) = Db::open(dir.clone(), journal, Arc::new(gc::Epoch::default()))?;
        let blobs = Blobs::new(dir, db.clone(), index, Arc::new(gc::Writers::default()))?;
        Ok(Self {
            blobs,
            db,
            released,
            closed,
        })
    }

    pub async fn close(self) -> anyhow::Result<()> {
        drop((self.blobs, self.db));
        self.released.closed().await;
        self.closed.await?;
        Ok(())
    }

    async fn put(&self, id: Id, bytes: Bytes) -> anyhow::Result<()> {
        // `put` checks the length and BLAKE3 before publishing, durably.
        let put = self.blobs.clone();
        let len = bytes.len() as u64;
        stored(
            put.put(&Identity::legacy(0), id, len, Body::from(bytes))
                .await,
        )
        .with_context(|| format!("replicated blob {}", hex::encode(id)))?;
        Ok(())
    }
}

/// `ssync-server replicate` options.
pub struct Replicate {
    pub from: String,
    pub token_file: PathBuf,
    pub data_dir: PathBuf,
    pub tls_ca: Option<PathBuf>,
    /// Repeat at this interval instead of stopping after one pass.
    pub follow: Option<Duration>,
}

struct Primary {
    client: Client,
    authorization: String,
}

impl Primary {
    async fn call(
        &self,
        method: Method,
        target: &str,
        body: Option<Vec<u8>>,
        limit: u64,
    ) -> anyhow::Result<Reply> {
        let headers = [
            ("authorization", self.authorization.as_str()),
            ("content-type", "application/json"),
        ];
        let sent = if body.is_some() { 2 } else { 1 };
        let payload = body.map_or_else(Payload::empty, |b| Payload::Bytes(b.into()));
        let r = self
            .client
            .send(&method, target, &headers[..sent], &payload, limit, None)
            .await?;
        ensure!(
            r.status == StatusCode::OK,
            "primary answered HTTP {} to {method} {target}",
            r.status
        );
        Ok(r)
    }

    async fn manifest(&self, after: Option<&str>, limit: usize) -> anyhow::Result<Manifest> {
        let after = after.map(|a| format!("&after={a}")).unwrap_or_default();
        let target = format!("/v1/replication/manifest?limit={limit}{after}");
        let r = self
            .call(Method::GET, &target, None, 4 << 20)
            .await
            .context("replication manifest (is --enable-replication on?)")?;
        serde_json::from_slice(&r.body).context("invalid replication manifest")
    }

    async fn journal(&self, offset: u64, max: u64) -> anyhow::Result<Bytes> {
        let target = format!("/v1/replication/journal?offset={offset}&max_bytes={max}");
        Ok(self.call(Method::GET, &target, None, max).await?.body)
    }

    /// Fetch and store one batch of blobs that are all below `MICRO_BLOB`.
    async fn small(&self, local: &Local, ids: &[Id]) -> anyhow::Result<()> {
        let mut wanted = ids.to_vec();
        while !wanted.is_empty() {
            let hexed: Vec<_> = wanted.iter().map(hex::encode).collect();
            let body = serde_json::to_vec(&serde_json::json!({ "ids": hexed }))?;
            let r = self
                .call(Method::POST, "/v1/blobs/fetch-batch", Some(body), 33 << 20)
                .await?;
            let mut rest = r.body;
            let mut got = Vec::new();
            while !rest.is_empty() {
                ensure!(rest.len() >= 37, "truncated fetch-batch frame");
                let head = rest.split_to(37);
                let id: Id = head[1..33].try_into()?;
                let len = u32::from_be_bytes(head[33..].try_into()?) as usize;
                ensure!(
                    head[0] == 0,
                    "blob {} vanished from the primary",
                    hex::encode(id)
                );
                ensure!(
                    wanted.contains(&id) && rest.len() >= len,
                    "invalid fetch-batch frame"
                );
                got.push((id, rest.split_to(len)));
            }
            ensure!(!got.is_empty(), "empty fetch-batch reply");
            wanted.retain(|id| !got.iter().any(|(g, _)| g == id));
            futures_util::stream::iter(got)
                .map(|(id, bytes)| local.put(id, bytes))
                .buffer_unordered(32)
                .try_collect::<()>()
                .await?;
        }
        Ok(())
    }

    async fn large(&self, local: &Local, id: Id) -> anyhow::Result<()> {
        let target = format!("/v1/blobs/{}", hex::encode(id));
        let r = self.call(Method::GET, &target, None, MAX).await?;
        local.put(id, r.body).await
    }

    /// The primary's slot, encoded for disk, unless `have` is already it.
    async fn checkpoint(
        &self,
        have: Option<checkpoint::Slot>,
    ) -> anyhow::Result<Option<(Bindings, Vec<u8>)>> {
        let parse = |h: &HeaderMap| -> anyhow::Result<(Bindings, Id)> {
            let text = |name: &str| -> anyhow::Result<&str> {
                let v = h.get(name).with_context(|| format!("no {name}"))?;
                Ok(v.to_str()?.trim_matches('"'))
            };
            let id = |name: &str| stored(parse_id(text(name)?)).context("checkpoint header");
            Ok((
                Bindings {
                    seq: text("x-ssync-checkpoint-seq")?.parse()?,
                    vault_etag: id("x-ssync-vault-etag")?,
                    prefix: id("x-ssync-prefix")?,
                },
                id("etag")?,
            ))
        };
        let r = self.call(Method::HEAD, "/v1/checkpoint", None, 0).await?;
        let (bindings, etag) = parse(&r.headers)?;
        if have.is_some_and(|s| s.bindings == bindings && s.etag == etag) {
            return Ok(None);
        }
        let r = self
            .call(Method::GET, "/v1/checkpoint", None, checkpoint::MAX)
            .await?;
        let (bindings, etag) = parse(&r.headers)?;
        ensure!(
            blake3::hash(&r.body).as_bytes() == &etag,
            "checkpoint BLAKE3 mismatch"
        );
        let object = checkpoint::encode(&bindings, &r.body);
        Ok(Some((bindings, object)))
    }

    /// Give an empty directory the primary's journal header frame. It refers
    /// to nothing, so an interrupted first pass is an ordinary short replica.
    async fn bootstrap(&self, root: &Path) -> anyhow::Result<()> {
        let bytes = self.journal(0, 4096).await?;
        let whole = bytes.get(..frames::PREFIX).and_then(frames::frame_whole);
        let header = whole
            .and_then(|n| bytes.get(..n as usize))
            .context("invalid primary journal header")?;
        let (dir, _released) = Directory::open(root)?;
        ensure!(dir.initialize, "journal appeared in {}", root.display());
        fs::set_permissions(&dir.root, fs::Permissions::from_mode(0o700))?;
        Directory::clean_tmp(&dir.root)?;
        dir.prepare_storage()?;
        let mut temp = dir.temp_file()?;
        temp.write_all(header)?;
        frames::sync(temp.as_file())?;
        let scan = frames::scan(temp.as_file())?;
        ensure!(
            scan.end == frames::End::Clean && scan.good == header.len() as u64,
            "invalid primary journal header"
        );
        temp.persist_noclobber(dir.root.join("journal"))?;
        sync_dir(&dir.root)?;
        dir.mark_initialized()
    }

    async fn pass(&self, local: &Local) -> anyhow::Result<String> {
        // Read the slot before the journal bound, which then covers its seq.
        let mut slot = None;
        if self.manifest(None, 1).await?.has_checkpoint {
            let root = local.blobs.directory().root.clone();
            let have = checkpoint::current(&root).unwrap_or_else(|e| {
                diagnostic!("replacing the damaged replica checkpoint: {e:#}");
                None
            });
            slot = self.checkpoint(have.map(|(slot, _)| slot)).await?;
        }
        let first = self.manifest(None, PAGE).await?;
        let before = stored(local.db.committed().await)?;
        self.check_lineage(local, before.bytes, first.journal_bytes)
            .await?;

        let have: HashMap<Id, u64> = stored(local.blobs.list(None, usize::MAX))?
            .0
            .into_iter()
            .collect();
        let mut fetched = 0;
        let (mut page, mut next) = (first.blobs, first.next_after);
        loop {
            let (mut small, mut large) = (Vec::new(), Vec::new());
            for b in page {
                let id: Id = stored(parse_id(&b.id)).context("manifest blob ID")?;
                ensure!((1..=MAX).contains(&b.size), "invalid manifest blob size");
                if have.get(&id) != Some(&b.size) {
                    if b.size < MICRO_BLOB {
                        small.push(id);
                    } else {
                        large.push(id);
                    }
                }
            }
            fetched += small.len() + large.len();
            for ids in small.chunks(256) {
                self.small(local, ids).await?;
            }
            futures_util::stream::iter(large)
                .map(|id| self.large(local, id))
                .buffer_unordered(4)
                .try_collect::<()>()
                .await?;
            let Some(after) = next else { break };
            let more = self.manifest(Some(&after), PAGE).await?;
            ensure!(
                more.next_after.as_ref().is_none_or(|n| *n > after),
                "manifest paging does not advance"
            );
            (page, next) = (more.blobs, more.next_after);
        }

        // Every blob is durable. Now advance the journal, but only to the
        // bound taken before the listing. The vault header is one of its
        // frames, so this also mirrors `/v1/vault`, at the same point.
        let mut at = before.bytes;
        let mut pending = Vec::new();
        while at < first.journal_bytes {
            let want = CHUNK.min(first.journal_bytes - at);
            let chunk = self.journal(at, want).await?;
            ensure!(!chunk.is_empty(), "primary journal ended early");
            at += chunk.len() as u64;
            pending.extend_from_slice(&chunk);
            pending = stored(local.db.extend_verified(pending).await)
                .context("primary journal does not extend this replica")?;
        }
        let now = stored(local.db.committed().await)?;
        ensure!(
            pending.is_empty()
                && now.bytes == first.journal_bytes
                && now.head == first.log_head
                && now.vault.map(|(etag, _)| hex::encode(etag)) == first.vault_etag,
            "replica journal differs from the primary manifest"
        );
        if let Some((bindings, object)) = slot {
            ensure!(
                bindings.seq <= now.head
                    && stored(local.db.checkpoint_prefix(bindings.seq).await)? == bindings.prefix,
                "primary checkpoint does not match the journal"
            );
            let root = local.blobs.directory().root.clone();
            crate::storage_job(move || checkpoint::install(&root, &object)).await??;
        }
        Ok(format!(
            "replicated log_head={} journal_bytes={} blobs_fetched={fetched}",
            now.head, now.bytes
        ))
    }

    /// The last local frame checksum is keyed by journal ID and offset, so an
    /// equal range on the primary means the same journal up to that frame.
    async fn check_lineage(&self, local: &Local, have: u64, bound: u64) -> anyhow::Result<()> {
        if have > bound {
            bail!("replica journal is longer than the primary's: refusing a diverged primary");
        }
        let ours = stored(local.db.journal_range(have - TAG, TAG).await)?.1;
        ensure!(
            self.journal(have - TAG, TAG).await? == ours,
            "replica journal belongs to a different or diverged primary"
        );
        Ok(())
    }
}

pub async fn replicate(options: Replicate) -> anyhow::Result<()> {
    let token = read_private(&options.token_file, "token file")?;
    let token = token.trim();
    Tokens::new([token])?;
    let primary = Primary {
        client: Client::new(&options.from, options.tls_ca.as_deref(), None)?,
        authorization: format!("Bearer {token}"),
    };
    if !options.data_dir.join("journal").try_exists()? {
        primary.bootstrap(&options.data_dir).await?;
    }
    let local = Local::open(&options.data_dir)?;
    let result = loop {
        let pass = primary.pass(&local).await;
        match (pass, options.follow) {
            (Ok(done), None) => {
                println!("{done}");
                break Ok(());
            }
            (Ok(done), Some(_)) => diagnostic!("{done}"),
            // A damaged local journal needs an operator, not another pass.
            (Err(e), Some(_)) if local.db.fence.admit().is_ok() => {
                diagnostic!("replication pass failed: {e:#}");
            }
            (Err(e), _) => break Err(e),
        }
        tokio::time::sleep(options.follow.unwrap_or_default()).await;
    };
    local.close().await?;
    result
}
