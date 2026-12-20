//! Ordinary upload writer settings and same-node fingerprint cache. Both tables live
//! only in the SQLCipher store. Cache misses (including a crash after publication)
//! safely cause a full rekey; no remote fingerprint discovery is attempted.
use super::*;
use fmt::delta::{
    CdcDeltaTarget, DeltaBase, DeltaTarget, FingerprintKey, MIN_DELTA_FILE_SIZE,
};
use zeroize::Zeroize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriterOptions {
    pub compression: bool,
    /// Allow server-visible equality between versions of the SAME node only.
    pub delta: bool,
}
impl Default for WriterOptions {
    fn default() -> Self {
        Self {
            compression: true,
            delta: true,
        }
    }
}
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS upload_writer_options(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1), compression INTEGER NOT NULL, delta INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS upload_cdc_options(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1), cdc INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS upload_fingerprints(
 node BLOB PRIMARY KEY, seq INTEGER NOT NULL, hashes BLOB NOT NULL) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS discard_upload_fingerprints AFTER UPDATE OF seq ON nodes BEGIN
 DELETE FROM upload_fingerprints WHERE node=new.id;
END;
CREATE TRIGGER IF NOT EXISTS delete_upload_fingerprints AFTER DELETE ON nodes BEGIN
 DELETE FROM upload_fingerprints WHERE node=old.id;
END;";

/// A candidate loaded from one authenticated catalog snapshot. Its keys are redacted
/// before it leaves the query; only metadata is needed while the source is read.
pub(crate) struct DeltaCandidate {
    key: FingerprintKey,
    file: FileInfo,
    cached: Vec<fmt::Hash>,
}

pub(crate) struct DeltaReuse {
    key: FingerprintKey,
    cached: Vec<fmt::Hash>,
    cdc: bool,
    pub ids: Vec<Option<fmt::Hash>>,
}

impl DeltaCandidate {
    pub fn plan(
        self,
        size: u64,
        chunk_size: u32,
        content_hash: fmt::Hash,
        fingerprints: &[fmt::Hash],
    ) -> Option<DeltaReuse> {
        let target = DeltaTarget {
            node_id: self.key.node_id,
            size,
            chunk_size,
            content_hash,
            fingerprints,
        };
        let base = DeltaBase {
            key: self.key,
            file: &self.file,
        };
        let plan =
            fmt::delta::plan_delta(true, target, Some(base), (self.key, &self.cached)).ok()?;
        let ids = plan
            .reuse()
            .iter()
            .map(|i| i.and_then(|i| self.file.chunk_id(i)))
            .collect();
        Some(DeltaReuse {
            key: self.key,
            cached: self.cached,
            cdc: false,
            ids,
        })
    }

    pub fn plan_cdc(
        self,
        size: u64,
        chunk_size: u32,
        content_hash: fmt::Hash,
        chunk_lengths: &[u32],
        fingerprints: &[fmt::Hash],
    ) -> Option<DeltaReuse> {
        let target = CdcDeltaTarget {
            node_id: self.key.node_id,
            size,
            chunk_size,
            content_hash,
            chunk_lengths,
            fingerprints,
        };
        let base = DeltaBase {
            key: self.key,
            file: &self.file,
        };
        let plan =
            fmt::delta::plan_delta_cdc(true, target, Some(base), (self.key, &self.cached)).ok()?;
        let ids = plan
            .reuse()
            .iter()
            .map(|i| i.and_then(|i| self.file.chunk_id(i)))
            .collect();
        Some(DeltaReuse {
            key: self.key,
            cached: self.cached,
            cdc: true,
            ids,
        })
    }
}

impl DeltaReuse {
    pub fn build(
        &self,
        original: &NodeSource,
        info: &FileInfo,
        fingerprints: &[fmt::Hash],
        fresh_key: &FileKey,
    ) -> Result<FileInfo> {
        let changed = || SsyncError::Conflict("delta upload base changed".into());
        if original.id != self.key.node_id || original.seq != self.key.node_seq {
            return Err(changed());
        }
        let original = original.file.as_ref().ok_or_else(changed)?;
        let base = DeltaBase {
            key: self.key,
            file: original,
        };
        let content_hash = info
            .content_hash
            .as_slice()
            .try_into()
            .map_err(|_| source_changed())?;
        let fresh: Vec<_> = self
            .ids
            .iter()
            .enumerate()
            .map(|(i, old)| {
                if old.is_none() {
                    info.chunk_id(i as u64)
                } else {
                    None
                }
            })
            .collect();
        let mut file = if self.cdc {
            let target = CdcDeltaTarget {
                node_id: self.key.node_id,
                size: info.size,
                chunk_size: info.chunk_size,
                content_hash,
                chunk_lengths: &info.chunk_lengths,
                fingerprints,
            };
            let plan =
                fmt::delta::plan_delta_cdc(true, target, Some(base), (self.key, &self.cached))
                    .map_err(|_| changed())?;
            if !plan
                .reuse()
                .iter()
                .map(|i| i.and_then(|i| original.chunk_id(i)))
                .eq(self.ids.iter().copied())
            {
                return Err(changed());
            }
            fmt::delta::build_delta_entry_cdc(base, target, &plan, &fresh, fresh_key)?
        } else {
            let target = DeltaTarget {
                node_id: self.key.node_id,
                size: info.size,
                chunk_size: info.chunk_size,
                content_hash,
                fingerprints,
            };
            let plan = fmt::delta::plan_delta(true, target, Some(base), (self.key, &self.cached))
                .map_err(|_| changed())?;
            if !plan
                .reuse()
                .iter()
                .map(|i| i.and_then(|i| original.chunk_id(i)))
                .eq(self.ids.iter().copied())
            {
                return Err(changed());
            }
            fmt::delta::build_delta_entry(base, target, &plan, &fresh, fresh_key)?
        };
        file.media = info.media.clone();
        Ok(file)
    }
}

impl Vault {
    pub(crate) fn upload_geometry(
        &self,
        request: &Request,
        size: u64,
        check: impl Fn() -> Result<()>,
    ) -> Result<(u32, u64)> {
        let framed = if (fmt::blob::MAX_FILE_SIZE_V2_1T + 1..=fmt::blob::MAX_FILE_SIZE_V2_2T)
            .contains(&size)
        {
            self.remote_read(check, || request.remote.stats())??
                .has_capability("blob_16m_framed")
        } else {
            false
        };
        let invalid = |e: fmt::Error| SsyncError::InvalidArgument(e.to_string());
        let chunk_size = fmt::blob::adaptive_chunk_size(size, framed).map_err(invalid)?;
        let count = fmt::blob::writer_chunk_count_v2(size, chunk_size, framed).map_err(invalid)?;
        Ok((chunk_size, count))
    }

    /// Persist vault-specific writer controls, encrypted at rest. Applies to uploads
    /// started after this call. Disabling delta clears previous fingerprints too.
    pub fn set_writer_options(&self, options: WriterOptions) -> Result<()> {
        let request = self.unlocked()?.request()?;
        self.queue_write(&request, move |db| {
            let tx = db.transaction()?;
            tx.execute(
                "INSERT OR REPLACE INTO upload_writer_options VALUES(1,?,?)",
                params![options.compression, options.delta],
            )?;
            if !options.delta {
                tx.execute("DELETE FROM upload_fingerprints", [])?;
            }
            tx.commit()?;
            Ok(())
        })
    }
    pub fn writer_options(&self) -> Result<WriterOptions> {
        let request = self.unlocked()?.request()?;
        self.upload_writer_options(&request)
    }
    pub(crate) fn upload_writer_options(&self, request: &Request) -> Result<WriterOptions> {
        self.query_for(request, |db, _| {
            Ok(db
                .query_row(
                    "SELECT compression,delta FROM upload_writer_options WHERE singleton=1",
                    [],
                    |r| {
                        Ok(WriterOptions {
                            compression: r.get(0)?,
                            delta: r.get(1)?,
                        })
                    },
                )
                .optional()?
                .unwrap_or_default())
        })
    }
    /// Toggle Content-Defined Chunking (`FileInfo` `format_version = 3` FastCDC) for delta-eligible
    /// files (`>= 8 MiB` when `WriterOptions.delta` is enabled). Enabled by default (`true`).
    pub fn set_cdc_chunking(&self, enabled: bool) -> Result<()> {
        let request = self.unlocked()?.request()?;
        self.queue_write(&request, move |db| {
            db.execute_batch(SCHEMA)?;
            db.execute(
                "INSERT OR REPLACE INTO upload_cdc_options(singleton,cdc) VALUES(1,?)",
                params![enabled],
            )?;
            Ok(())
        })
    }

    /// Whether FastCDC variable chunking (`format_version = 3`) is enabled for delta-eligible uploads.
    pub fn cdc_chunking(&self) -> Result<bool> {
        let request = self.unlocked()?.request()?;
        self.upload_cdc_enabled(&request)
    }

    pub(crate) fn upload_cdc_enabled(&self, request: &Request) -> Result<bool> {
        self.query_for(request, |db, _| {
            let has_table: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='upload_cdc_options')",
                [],
                |r| r.get(0),
            )?;
            if !has_table {
                return Ok(true);
            }
            Ok(db
                .query_row(
                    "SELECT cdc FROM upload_cdc_options WHERE singleton=1",
                    [],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(true))
        })
    }

    pub(crate) fn upload_delta_candidate(
        &self,
        request: &Request,
        node: Id,
        size: u64,
        chunk_size: u32,
        cdc: bool,
    ) -> Result<Option<DeltaCandidate>> {
        if size < MIN_DELTA_FILE_SIZE {
            return Ok(None);
        }
        let keys = {
            let g = self.resume(request)?;
            g.queries
                .track((g.master()?.log_key(), *g.header()?.vault_id()))
        };
        self.query_for(request, |db, _| {
            let receipt: Option<(u64, Vec<u8>)> = db
                .query_row(
                    "SELECT seq,hashes FROM upload_fingerprints WHERE node=?",
                    [node],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((seq, bytes)) = receipt else {
                return Ok(None);
            };
            if !bytes.len().is_multiple_of(32) {
                return Err(index::corrupt("upload fingerprints"));
            }
            let source = match preflight::source(db, &keys, &index::Sources::default(), node) {
                Err(SsyncError::NotFound) => return Ok(None),
                result => result?,
            };
            let Some(mut file) = source.file.filter(|file| {
                source.seq == seq
                    && if cdc {
                        file.uses_v2_envelope() && file.chunk_size <= chunk_size
                    } else {
                        file.is_v2() && file.chunk_size == chunk_size
                    }
                    && file.key_slots.len() < FileInfo::MAX_KEY_SLOTS
                    && file.chunk_id_count() == bytes.len() / 32
            }) else {
                return Ok(None);
            };
            file.file_key.as_mut_slice().zeroize();
            for key in &mut file.key_slots {
                key.as_mut_slice().zeroize();
            }
            Ok(Some(DeltaCandidate {
                key: FingerprintKey {
                    node_id: node,
                    node_seq: seq,
                },
                file,
                cached: bytes.as_chunks::<32>().0.to_vec(),
            }))
        })
    }
    pub(crate) fn remember_upload(
        &self,
        request: &Request,
        id: Id,
        hash: Vec<u8>,
        ids: Vec<u8>,
        fingerprints: Vec<fmt::Hash>,
    ) -> Result<()> {
        // Re-read authenticated publication: never attach a receipt to a racing version.
        let source = self.node_source(&hex::encode(id))?;
        if !source
            .file
            .as_ref()
            .is_some_and(|f| f.content_hash == hash && f.chunk_ids == ids)
        {
            return Ok(());
        }
        let seq = source.seq;
        drop(source);
        self.queue_write(request, move |db| {
            let bytes: Vec<u8> = fingerprints.into_iter().flatten().collect();
            db.execute(
                "INSERT OR REPLACE INTO upload_fingerprints(node,seq,hashes)
                SELECT id,seq,? FROM nodes WHERE id=? AND seq=? AND visible=1
                AND COALESCE((SELECT delta FROM upload_writer_options WHERE singleton=1),1)=1",
                params![bytes, id, seq],
            )?;
            Ok(())
        })
    }
}
