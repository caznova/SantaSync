//! Reserve before fetching or encoding bulk response bytes. The lease follows
//! the bytes through Hyper's vectored write queue, not just the handler/body.
use axum::body::Bytes;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

// A larger legal log page (at most 256 MiB + 4096 wire headers)
// has exclusive admission, so even those pages cannot accumulate.
const SHARED_BYTES: usize = 72 << 20;

#[derive(Clone)]
pub(crate) struct Budget(Arc<Semaphore>);
impl Default for Budget {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(SHARED_BYTES)))
    }
}
impl Budget {
    pub async fn reserve(&self, bytes: usize) -> Lease {
        Lease(
            self.0
                .clone()
                .acquire_many_owned(bytes.min(SHARED_BYTES) as u32)
                .await
                .expect("reply budget never closes"),
        )
    }
}
pub(crate) struct Lease(OwnedSemaphorePermit);
impl Lease {
    pub fn attach(self, bytes: Vec<u8>) -> Bytes {
        struct Owned(Vec<u8>, #[allow(dead_code)] Lease);
        impl AsRef<[u8]> for Owned {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
        debug_assert!(bytes.len().min(SHARED_BYTES) <= self.0.num_permits());
        Bytes::from_owner(Owned(bytes, self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lease_survives_cancelled_blocking_worker_and_response_clones() {
        let budget = Budget::default();
        let lease = budget.reserve(SHARED_BYTES).await;
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            release_rx.recv().unwrap();
            lease
        });
        started_rx.await.unwrap();
        worker.abort();
        drop(worker);
        assert!(budget.0.clone().try_acquire_owned().is_err());
        release_tx.send(()).unwrap();
        // Aborting a started blocking task does not stop it; wait for its lease.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(permit) = budget.0.clone().try_acquire_many_owned(SHARED_BYTES as u32) {
                    drop(permit);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let bytes = budget.reserve(SHARED_BYTES).await.attach(vec![1]);
        let clone = bytes.clone();
        drop(bytes);
        assert!(budget.0.clone().try_acquire_owned().is_err());
        drop(clone);
        assert!(budget.0.clone().try_acquire_owned().is_ok());
    }
}
