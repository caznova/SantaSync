use super::*;

impl TryFrom<ssync_net::ServerStats> for ServerInfo {
    type Error = SsyncError;
    fn try_from(s: ssync_net::ServerStats) -> Result<Self> {
        if s.protocol != 1 {
            return Err(SsyncError::Protocol("unsupported protocol".into()));
        }
        Ok(Self {
            protocol: s.protocol,
            server_version: s.server_version,
            vault_initialized: s.vault_initialized,
            blob_count: s.blob_count,
            blob_bytes: s.blob_bytes,
            log_head: s.log_head,
            log_bytes: s.log_bytes,
            disk_free_bytes: s.disk_free_bytes,
            disk_total_bytes: s.disk_total_bytes,
            disk_warning: s.disk_warning,
            last_scrub_ms: s.last_scrub_ms,
            scrub_corrupt_count: s.scrub_corrupt_count,
            quota_bytes: s.quota_bytes,
            used_bytes: s.used_bytes,
        })
    }
}

/// A failed conditional PUT is never repeated blindly. Only the identical wire header
/// establishes that an unacknowledged write reached the server (PROTOCOL section 3).
fn confirmed(
    remote: &dyn Remote,
    bytes: &[u8],
    put: RemoteResult<()>,
    check: impl Fn() -> Result<()>,
) -> Result<()> {
    match put {
        Err(
            e @ (RemoteError::Network(_)
            | RemoteError::Protocol(_)
            | RemoteError::InsufficientStorage),
        ) => {
            check()?;
            if remote.get_vault()?.is_some_and(|h| h.bytes == bytes) {
                Ok(())
            } else {
                Err(e.into())
            }
        }
        other => Ok(other?),
    }
}

impl Vault {
    pub fn server_stats(&self) -> Result<ServerInfo> {
        let request = self.unlocked()?.request()?;
        self.remote_read(
            || self.resume(&request).map(drop),
            || request.remote.stats(),
        )??
        .try_into()
    }

    pub fn create_vault(
        &self,
        url: String,
        token: String,
        device_name: String,
        password: String,
    ) -> Result<String> {
        let token = Zeroizing::new(token);
        let password = Zeroizing::new(password);
        let epoch = {
            let g = self.guard()?;
            if g.state() != VaultState::NotConfigured {
                return Err(SsyncError::AlreadyInitialized);
            }
            g.epoch
        };
        let check = || {
            if self.guard()?.epoch == epoch {
                Ok(())
            } else {
                Err(SsyncError::Cancelled)
            }
        };
        let (remote, url) = endpoint(&self.injected, url, &token, self.strict_h2c)?;
        let stats: ServerInfo = self.remote_read(check, || remote.stats())??.try_into()?;
        if stats.vault_initialized {
            return Err(SsyncError::AlreadyInitialized);
        }
        if stats.blob_count != 0 || stats.log_head != 0 {
            return Err(SsyncError::Conflict("server is not empty".into()));
        }
        let (header, master, recovery) = VaultHeader::create(&password)?;
        drop(password);
        let bytes = header.to_json()?;
        check()?;
        match remote.create_vault(&bytes) {
            Err(RemoteError::PreconditionFailed) => return Err(SsyncError::AlreadyInitialized),
            put => confirmed(&*remote, &bytes, put, check)?,
        }
        let session_id = {
            let _lane = self.lane()?;
            let mut g = self.opening()?;
            if g.epoch != epoch {
                return Err(SsyncError::Cancelled);
            }
            // As in first configure, clear only an incomplete, unconfigured local pair.
            remove_file(&g.data.join(HEADER))?;
            remove_store(&g.data)?;
            g.epoch += 1;
            g.pending = Some(Pending {
                url,
                token,
                device: device_name,
                header: bytes,
            });
            g.unlock(&self.injected, master, true, self.strict_h2c)?;
            space::reset_reserve(&self.space);
            g.session
                .as_ref()
                .ok_or(SsyncError::Locked)?
                .session_id
                .clone()
        };
        self.recover(session_id)?;
        Ok(recovery.to_text().to_string())
    }

    pub fn change_password(&self, auth: PasswordAuth, new_password: String) -> Result<()> {
        let _gc = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let (old, recovery) = match auth {
            PasswordAuth::CurrentPassword { old } => (Zeroizing::new(old), false),
            PasswordAuth::RecoveryKey { key } => (Zeroizing::new(key), true),
        };
        let new = Zeroizing::new(new_password);
        let request = self.unlocked()?.request()?;
        let lane = self.resume(&request)?.append_lane.clone();
        let _writer = lane
            .lock()
            .map_err(|_| SsyncError::Io("append lane poisoned".into()))?;
        let check = || self.resume(&request).map(drop);
        let wire = self
            .remote_read(check, || request.remote.get_vault())??
            .ok_or(SsyncError::NotFound)?;
        let current = VaultHeader::from_json(&wire.bytes)?;
        let rewrap = {
            let g = self.resume(&request)?;
            current.verify_with_master_key(g.master()?, g.header()?.vault_id())?;
            // The KDF briefly holds an unwrapped MK. Join only this local work at lock(),
            // never the conditional PUT or its readback.
            g.queries.track(())
        };
        let next = if recovery {
            current.reset_password(&RecoveryKey::parse(&old)?, &new)?
        } else {
            current.change_password(&old, &new)?
        };
        drop(old);
        drop(new);
        drop(rewrap);
        let bytes = next.to_json()?;
        check()?;
        match request.remote.replace_vault(&bytes, &wire.etag) {
            Err(RemoteError::PreconditionFailed) => {
                return Err(SsyncError::Conflict("vault header changed".into()));
            }
            put => confirmed(&*request.remote, &bytes, put, check)?,
        }
        let _lane = self.lane()?;
        let mut g = self.resume(&request)?;
        write_header(&g.0.data, &bytes)?;
        g.0.configured = Some(bytes);
        g.config = Some((next, request.remote.clone()));
        g.0.epoch += 1;
        Ok(())
    }

    pub fn rotate_recovery_key(&self, auth: PasswordAuth) -> Result<String> {
        let _gc = self
            .gc_declaration
            .lock()
            .map_err(|_| SsyncError::Io("GC declaration mutex poisoned".into()))?;
        let (secret, use_recovery) = match auth {
            PasswordAuth::CurrentPassword { old } => (Zeroizing::new(old), false),
            PasswordAuth::RecoveryKey { key } => (Zeroizing::new(key), true),
        };
        let request = self.unlocked()?.request()?;
        let lane = self.resume(&request)?.append_lane.clone();
        let _writer = lane
            .lock()
            .map_err(|_| SsyncError::Io("append lane poisoned".into()))?;
        let check = || self.resume(&request).map(drop);
        let wire = self
            .remote_read(check, || request.remote.get_vault())??
            .ok_or(SsyncError::NotFound)?;
        let current = VaultHeader::from_json(&wire.bytes)?;
        let rewrap = {
            let g = self.resume(&request)?;
            current.verify_with_master_key(g.master()?, g.header()?.vault_id())?;
            g.queries.track(())
        };
        let (next, new_key) = if use_recovery {
            let parsed = RecoveryKey::parse(&secret)?;
            current.rotate_recovery_key_with_recovery(&parsed)?
        } else {
            current.rotate_recovery_key(&secret)?
        };
        drop(secret);
        drop(rewrap);
        let bytes = next.to_json()?;
        check()?;
        match request.remote.replace_vault(&bytes, &wire.etag) {
            Err(RemoteError::PreconditionFailed) => {
                return Err(SsyncError::Conflict("vault header changed".into()));
            }
            put => confirmed(&*request.remote, &bytes, put, check)?,
        }
        // Remote replacement is committed. Refresh local state best-effort without
        // ever discarding the newly minted one-time recovery key.
        if let Ok(_lane) = self.lane()
            && let Ok(mut g) = self.resume(&request)
        {
            let _ = write_header(&g.0.data, &bytes);
            g.0.configured = Some(bytes);
            g.config = Some((next, request.remote.clone()));
            g.0.epoch += 1;
        }
        Ok(std::mem::take(&mut *new_key.to_text()))
    }

    pub fn read_file_range(&self, id: String, offset: u64, len: u32) -> Result<Vec<u8>> {
        self.read_file(id, offset, len)
    }
}
