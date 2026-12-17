//! Process-wide upload admission deadline. Only a monotonic timestamp is retained:
//! no credentials, endpoint, source path, or vault key survives lock in this state.
//! Conservatively shared across sessions (even reset) so a retired request's denial
//! cannot be lost. Already admitted requests may finish; later calls cannot bypass it.
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct UploadCooldown(Mutex<Option<Instant>>);

impl UploadCooldown {
    #[cfg(test)]
    pub(crate) fn check(&self) -> anyhow::Result<()> {
        self.check_with(None)
    }

    pub(crate) fn check_state(&self, state: &crate::state::State) -> anyhow::Result<()> {
        use ssync_writer::WriterTransport;
        let admission = state
            .credentials()
            .ok()
            .and_then(|c| c.remote.requests().upload_admission());
        self.check_with(admission.as_deref())
    }

    pub(crate) fn check_with(
        &self,
        admission: Option<&ssync_net::UploadAdmission>,
    ) -> anyhow::Result<()> {
        let now = Instant::now();
        self.check_at(now, admission.and_then(|a| a.live_floor()))
    }

    fn check_at(
        &self,
        now: Instant,
        shared: Option<(Duration, Option<String>)>,
    ) -> anyhow::Result<()> {
        let mut deadline = self.0.lock().unwrap();
        let local = deadline
            .and_then(|d| d.checked_duration_since(now))
            .unwrap_or(Duration::ZERO);
        if local.is_zero() {
            *deadline = None;
        }
        let (shared, source) = shared.unwrap_or_default();
        let remaining = local.max(shared);
        if !remaining.is_zero() {
            // Round UP for IPC; truncation would invite a premature retry.
            let ms = u64::try_from(remaining.as_millis())
                .unwrap_or(u64::MAX)
                .saturating_add(u64::from(
                    !remaining.subsec_nanos().is_multiple_of(1_000_000),
                ));
            let retry_after = Some(Duration::from_millis(ms));
            return Err(
                if shared >= local && source.as_deref() == Some("rate_limited") {
                    ssync_core::SsyncError::RateLimited { retry_after }
                } else {
                    ssync_core::SsyncError::UploadBusy { retry_after }
                }
                .into(),
            );
        }
        Ok(())
    }

    pub(crate) fn observe<T>(&self, result: &anyhow::Result<T>) {
        if let Err(e) = result {
            let wire = crate::error::safe(e);
            if wire["code"] == "upload_busy" {
                self.extend_at(Instant::now(), wire["retry_after_ms"].as_u64());
            }
        }
        // A success from an already admitted concurrent request must not erase a
        // newer denial. Expired deadlines are cleared at admission instead.
    }

    fn extend_at(&self, now: Instant, ms: Option<u64>) {
        if let Some(ms) = ms {
            // Same upper bound as ssync-net's Retry-After parser.
            let next = now + Duration::from_millis(ms.min(3_600_000));
            let mut deadline = self.0.lock().unwrap();
            *deadline = Some(deadline.map_or(next, |old| old.max(next)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_shared_floor_still_reports_busy() {
        let admission = ssync_net::UploadAdmission::default();
        admission.record(Some(Duration::from_secs(3)));
        let err = UploadCooldown::default()
            .check_with(Some(&admission))
            .unwrap_err();
        assert_eq!(crate::error::safe(&err)["code"], "upload_busy");
    }

    #[test]
    fn deadline_is_monotonic_and_never_shortened() {
        let gate = UploadCooldown::default();
        let now = Instant::now();
        gate.extend_at(now, Some(60_000));
        gate.extend_at(now + Duration::from_secs(1), None);
        gate.extend_at(now + Duration::from_secs(2), Some(1));
        gate.observe(&Ok::<_, anyhow::Error>(()));
        let e = gate
            .check_at(now + Duration::from_micros(59_999_999), None)
            .unwrap_err();
        assert_eq!(crate::error::safe(&e)["retry_after_ms"], 1);
        assert!(gate.check_at(now + Duration::from_secs(60), None).is_ok());
        assert!(gate.0.lock().unwrap().is_none());
    }

    #[test]
    fn bounded_and_zero_or_missing_delay_does_not_invent_wait() {
        let gate = UploadCooldown::default();
        let now = Instant::now();
        gate.extend_at(now, None);
        gate.extend_at(now, Some(0));
        assert!(gate.check_at(now, None).is_ok());
        gate.extend_at(now, Some(u64::MAX));
        assert!(
            gate.check_at(now + Duration::from_secs(3599), None)
                .is_err()
        );
        assert!(gate.check_at(now + Duration::from_secs(3600), None).is_ok());
    }
}
