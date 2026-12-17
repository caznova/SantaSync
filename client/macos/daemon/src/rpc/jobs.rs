use super::explorer::nonempty;
use crate::error::invalid;
use anyhow::Result;
use serde_json::Value;
use ssync_core::SsyncError;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
pub(super) struct TransferLimits {
    pub upload: Arc<AtomicU64>,
    pub download: Arc<AtomicU64>,
}
impl TransferLimits {
    pub fn set(&self, up: u64, down: u64) {
        self.upload.store(up, Ordering::Relaxed);
        self.download.store(down, Ordering::Relaxed);
    }
    pub fn get(&self) -> (u64, u64) {
        (
            self.upload.load(Ordering::Relaxed),
            self.download.load(Ordering::Relaxed),
        )
    }
}

// Charge each chunk against elapsed time at the current rate. Do not carry
// debt from previously unlimited chunks when the user lowers a live limit.
pub(super) struct Pacer<'a> {
    limit: &'a AtomicU64,
    last: Instant,
}
impl<'a> Pacer<'a> {
    pub fn new(limit: &'a AtomicU64) -> Self {
        Self {
            limit,
            last: Instant::now(),
        }
    }
    pub fn charge(&mut self, bytes: usize, job: &TransferJob) -> Result<()> {
        let mut remaining = bytes as f64;
        let mut rate = self.limit.load(Ordering::Relaxed);
        loop {
            job.check()?;
            let now = Instant::now();
            remaining -= (now - self.last).as_secs_f64() * rate as f64;
            self.last = now;
            rate = self.limit.load(Ordering::Relaxed);
            if rate == 0 || remaining <= 0.0 {
                return Ok(());
            }
            std::thread::sleep(Duration::from_secs_f64((remaining / rate as f64).min(0.05)));
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct CancelRegistry(Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>);
pub(crate) struct TransferJob {
    pub id: String,
    cancelled: Arc<AtomicBool>,
    registry: CancelRegistry,
}
impl CancelRegistry {
    pub fn register(&self, params: &Value) -> Result<TransferJob> {
        let id = match nonempty(params, "job_id")? {
            Some(s) => s.to_owned(),
            None => hex::encode(ssync_format::random_id()?),
        };
        let mut jobs = self.0.lock().unwrap();
        if jobs.contains_key(&id) {
            return Err(invalid());
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        jobs.insert(id.clone(), cancelled.clone());
        Ok(TransferJob {
            id,
            cancelled,
            registry: self.clone(),
        })
    }
    pub fn cancel(&self, id: Option<&str>) -> bool {
        let jobs = self.0.lock().unwrap();
        let mut matched = false;
        for (_, flag) in jobs
            .iter()
            .filter(|(job, _)| id.is_none_or(|id| id == job.as_str()))
        {
            flag.store(true, Ordering::Release);
            matched = true;
        }
        matched
    }
}
impl TransferJob {
    pub fn check(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(SsyncError::Cancelled.into());
        }
        Ok(())
    }
    // Linearize cancellation against the final append. Never acknowledge a cancel once
    // publication is irreversible, even while waiting for its network acknowledgement.
    pub fn finish(&self) -> Result<()> {
        let mut jobs = self.registry.0.lock().unwrap();
        self.check()?;
        jobs.remove(&self.id);
        Ok(())
    }
}
impl Drop for TransferJob {
    fn drop(&mut self) {
        let mut jobs = self.registry.0.lock().unwrap();
        if jobs
            .get(&self.id)
            .is_some_and(|f| Arc::ptr_eq(f, &self.cancelled))
        {
            jobs.remove(&self.id);
        }
    }
}
