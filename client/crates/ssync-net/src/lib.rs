//! Client side of `docs/PROTOCOL.md`.

#[cfg(feature = "async-fixture")]
#[doc(hidden)]
pub mod dial_fixture;
pub mod remote;

pub use remote::*;
mod address;
mod http;
mod interrupt;
pub mod mtls;
pub use http::HttpRemote;
pub use interrupt::TransportInterrupt;
pub use mtls::{
    MtlsClientIdentity, has_embedded_private_mtls, private_mtls_default_url, private_mtls_hosts,
};
mod id_list;
pub use id_list::deserialize_id_list;
mod memory;
mod object;
mod retry;
pub use memory::{CallKind, MemoryRemote};
pub use retry::{RateLimitRetry, RetryRemote};

pub const MAX_LOG_PAGE_BYTES: u64 = 268_435_456;
pub const MAX_WAIT_SECONDS: u32 = 60;

fn check_size(len: usize, max: usize) -> RemoteResult<()> {
    if !(1..=max).contains(&len) {
        Err(RemoteError::TooLarge)
    } else {
        Ok(())
    }
}
fn check_hash(id: &BlobId, bytes: &[u8]) -> RemoteResult<()> {
    if blake3::hash(bytes).as_bytes() == id {
        Ok(())
    } else {
        Err(RemoteError::HashMismatch)
    }
}
// A failed attempt returns no body, even if a prefix (or all) arrived.
// Accumulate those discarded bytes across synchronous retries; count a
// successful body once, from the returned Vec, outside the retry loop.
thread_local! {
    static BAD_BODY: std::cell::Cell<Option<(BlobId, u64)>> = const { std::cell::Cell::new(None) };
}
fn count_blob_body(
    id: &BlobId,
    get: impl FnOnce() -> RemoteResult<Vec<u8>>,
) -> (RemoteResult<Vec<u8>>, u64) {
    struct Restore(Option<(BlobId, u64)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let child = BAD_BODY.replace(self.0);
            if let (Some((parent, before)), Some((id, spent))) = (self.0, child)
                && parent == id
            {
                BAD_BODY.set(Some((id, before.saturating_add(spent))));
            }
        }
    }
    let _restore = Restore(BAD_BODY.replace(Some((*id, 0))));
    let result = get();
    let bad = BAD_BODY.get().map_or(0, |(_, n)| n);
    let received = bad.saturating_add(result.as_ref().map_or(0, |body| body.len() as u64));
    (result, received)
}
#[test]
fn a_metered_decorator_does_not_swallow_the_outer_bad_body_count() {
    let id = [0; 32];
    let (result, outer) = count_blob_body(&id, || {
        let (r, inner) = count_blob_body(&id, || {
            check_download_hash(&id, b"bad")?;
            Ok(b"bad".to_vec())
        });
        assert_eq!(inner, 3);
        r
    });
    assert_eq!((result, outer), (Err(RemoteError::HashMismatch), 3));
}
fn check_download_hash(id: &BlobId, bytes: &[u8]) -> RemoteResult<()> {
    check_hash(id, bytes).map_err(|_| RemoteError::downloaded_hash_mismatch(id, bytes.len()))
}
fn record_rejected_body(id: &BlobId, received: usize) {
    if let Some((target, spent)) = BAD_BODY.get()
        && target == *id
    {
        BAD_BODY.set(Some((target, spent.saturating_add(received as u64))));
    }
}
thread_local! {
    static BAD_BATCH_BODY: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}
fn record_rejected_batch_body(received: u64) {
    if let Some(bytes) = BAD_BATCH_BODY.get() {
        BAD_BATCH_BODY.set(Some(bytes.saturating_add(received)));
    }
}
fn count_batch_body(
    fetch: impl FnOnce() -> RemoteResult<BatchFetchResult>,
) -> (RemoteResult<BatchFetchResult>, u64) {
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let child = BAD_BATCH_BODY.replace(self.0).unwrap_or_default();
            record_rejected_batch_body(child);
        }
    }
    let _restore = Restore(BAD_BATCH_BODY.replace(Some(0)));
    let reply = fetch();
    let failed = BAD_BATCH_BODY.get().unwrap_or_default();
    let received = reply.as_ref().map_or(failed, |reply| {
        reply.items.iter().fold(failed, |n, item| {
            n.saturating_add(BATCH_FETCH_FRAME_BYTES as u64)
                .saturating_add(item.bytes.as_ref().map_or(0, |b| b.len() as u64))
        })
    });
    (reply, received)
}
fn check_blob(id: &BlobId, bytes: &[u8], max: usize) -> RemoteResult<()> {
    check_size(bytes.len(), max)?;
    check_hash(id, bytes)
}
fn upload_size(blobs: &[(BlobId, &[u8])], max: usize) -> RemoteResult<usize> {
    if blobs.is_empty() {
        return Err(RemoteError::BadRequest("empty batch".into()));
    }
    check_size(blobs.len(), MAX_BATCH_UPLOAD_BLOBS)?;
    let mut size = 0;
    for (_, bytes) in blobs {
        check_size(bytes.len(), max)?;
        size += 36 + bytes.len();
        check_size(size, MAX_BATCH_UPLOAD_BYTES)?;
    }
    Ok(size)
}
fn check_etag(etag: &str) -> RemoteResult<()> {
    if etag.len() == 64
        && etag
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(RemoteError::BadRequest("invalid etag".into()))
    }
}
/// A server-defined 32-lowercase-hex plan id or client request id.
pub(crate) fn check_plan_id(plan: &str) -> RemoteResult<()> {
    if plan.len() == 32
        && plan
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(RemoteError::BadRequest("invalid plan id".into()))
    }
}
fn check_page(limit: u32, max_bytes: u64) -> RemoteResult<()> {
    if !(1..=MAX_LOG_LIMIT).contains(&limit) || max_bytes > MAX_LOG_PAGE_BYTES {
        Err(RemoteError::BadRequest("invalid log page bounds".into()))
    } else {
        Ok(())
    }
}
fn check_timeout(timeout_s: u32) -> RemoteResult<()> {
    if timeout_s > MAX_WAIT_SECONDS {
        Err(RemoteError::BadRequest("invalid long-poll timeout".into()))
    } else {
        Ok(())
    }
}
