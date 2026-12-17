//! Phase 3 batch/fetch-batch checks against the frozen 7c0131c wire grammar.
use crate::{
    Checks,
    client::{Client, JSON, equal, exact_bytes, number},
    wire::{blob_id, random_bytes},
};
use serde_json::json;

const MEDIA: &str = "application/vnd.ssync.blob-batch";
fn frame(body: &[u8]) -> Vec<u8> {
    let mut wire = blake3::hash(body).as_bytes().to_vec();
    wire.extend_from_slice(&(body.len() as u32).to_be_bytes());
    wire.extend_from_slice(body);
    wire
}
pub fn run(c: &Client, t: &mut Checks) {
    let health = t.check("batch.discovery", || {
        c.get("/health")?
            .fields(200, &["protocol_revision", "capabilities"])
    });
    let Some(health) = health else {
        return;
    };
    let advertised = |cap: &str| {
        health["capabilities"]
            .as_array()
            .is_some_and(|caps| caps.iter().any(|c| c == cap))
    };
    if !advertised("batch_blobs") || !advertised("fetch_batch") {
        return;
    }
    t.check("batch.revision", || {
        equal(3, number(&health, "protocol_revision")?)
    });
    let bytes = random_bytes(127);
    let id = blob_id(&bytes);
    let mut wire = frame(&bytes);
    wire.extend(frame(&bytes));
    t.check("batch.validate_all_before_publication", || {
        let mut bad = wire.clone();
        *bad.last_mut().unwrap() ^= 1;
        c.upload("POST", "/blobs/batch", &[], MEDIA, &bad)?
            .error(422, "hash_mismatch")?;
        c.get(&format!("/blobs/{id}"))?.error(404, "not_found")
    });
    for (label, created, existing) in [("first", 1, 1), ("retry", 0, 2)] {
        t.check(format!("batch.{label}.counts"), || {
            let v = c
                .upload("POST", "/blobs/batch", &[], MEDIA, &wire)?
                .fields(200, &["created", "existing", "bytes_stored"])?;
            equal(created, number(&v, "created")?)?;
            equal(existing, number(&v, "existing")?)?;
            equal(created * bytes.len() as u64, number(&v, "bytes_stored")?)
        });
    }
    t.check("fetch_batch.ordered_duplicates_missing", || {
        let absent = blob_id(&random_bytes(31));
        let request = serde_json::to_vec(&json!({"ids":[id,absent,id]}))?;
        let reply = c.upload("POST", "/blobs/fetch-batch", &[], JSON, &request)?;
        reply.status(200)?;
        reply.media(MEDIA)?;
        equal("3", reply.header("x-ssync-batch-returned")?)?;
        let mut expected = vec![0];
        expected.extend(frame(&bytes));
        expected.push(1);
        expected.extend(hex::decode(absent)?);
        expected.extend([0; 4]);
        expected.push(0);
        expected.extend(frame(&bytes));
        equal(
            expected.len().to_string().as_str(),
            reply.header("content-length")?,
        )?;
        exact_bytes(&expected, &reply.body)
    });
    t.check("fetch_batch.empty_list", || {
        let reply = c.upload("POST", "/blobs/fetch-batch", &[], JSON, br#"{"ids":[]}"#)?;
        reply.status(200)?;
        equal("0", reply.header("x-ssync-batch-returned")?)?;
        exact_bytes(&[], &reply.body)
    });
}
