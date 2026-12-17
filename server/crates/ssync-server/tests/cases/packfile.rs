use super::*;

fn frame(bytes: &[u8]) -> Vec<u8> {
    let mut v = blake3::hash(bytes).as_bytes().to_vec();
    v.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    v.extend_from_slice(bytes);
    v
}

/// Finding 6 on a live server: one grouped pack fence per batch whatever the
/// leaf count, one derived-index block per batch, and the same bytes after a
/// restart and an offline verify.
#[tokio::test]
async fn batch_group_fence_writes_one_index_block_per_batch_across_many_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("data");
    let s = Running::start(&root).await;
    let index = root.join("packs/index");
    let committed = root.join("packs/committed");
    let bodies: Vec<Vec<u8>> = (0..512u32)
        .map(|n| {
            let mut body = format!("live-group-fence-{n:06}").into_bytes();
            body.extend_from_slice(blake3::hash(&n.to_le_bytes()).as_bytes());
            body
        })
        .collect();
    let leaves = bodies
        .iter()
        .map(|b| hash(b)[..4].to_owned())
        .collect::<std::collections::HashSet<_>>()
        .len();
    assert!(
        leaves > 200,
        "expected a spread-out batch, got {leaves} leaves"
    );
    let mut wire = Vec::new();
    for body in &bodies {
        wire.extend(frame(body));
    }
    assert!(!index.exists() && !committed.exists(), "fresh store");
    assert_eq!(
        json_ok(
            s.post("blobs/batch")
                .header("content-type", "application/vnd.ssync.blob-batch")
                .header("content-length", wire.len())
                .body(wire.clone()),
            200
        )
        .await,
        json!({"created":512,"existing":0,"bytes_stored": bodies.iter().map(|b| b.len() as u64).sum::<u64>()})
    );
    assert_eq!(json_ok(s.get("stats"), 200).await["blob_count"], 512);
    // Exactly one boundary publication (header, one segment row, checksum)
    // and one index block (header, 512 rows, one checksum) for the whole batch.
    let committed_after = std::fs::read(&committed).unwrap();
    assert_eq!(committed_after.iter().filter(|b| **b == b'\n').count(), 3);
    let text = String::from_utf8(std::fs::read(&index).unwrap()).unwrap();
    assert!(text.starts_with("ssync-pack-index 2\n"));
    let index_len = text.len() as u64;
    assert_eq!(
        text.lines().filter(|l| l.starts_with("checksum ")).count(),
        1
    );
    assert_eq!(
        text.lines()
            .filter(|l| !l.starts_with("ssync") && !l.starts_with("checksum"))
            .count(),
        512
    );

    // Every record reads back with its exact bytes, by fetch and by range.
    let ids: Vec<String> = bodies.iter().map(|b| hash(b)).collect();
    for (c, chunk) in ids.chunks(256).enumerate() {
        let r = send(s.post("blobs/fetch-batch").json(&json!({"ids":chunk})), 200).await;
        assert_eq!(
            r.headers()["x-ssync-batch-returned"],
            chunk.len().to_string()
        );
        let bytes = r.bytes().await.unwrap();
        let mut at = 0;
        for body in &bodies[c * 256..c * 256 + chunk.len()] {
            assert_eq!(bytes[at], 0);
            at += 37;
            assert_eq!(&bytes[at..at + body.len()], body.as_slice());
            at += body.len();
        }
    }
    let one = &bodies[7];
    let ranged = s
        .get(&format!("blobs/{}", hash(one)))
        .header("range", "bytes=5-9")
        .send()
        .await
        .unwrap();
    assert_eq!(ranged.status(), 206);
    assert_eq!(ranged.bytes().await.unwrap(), &one[5..10]);

    // A second batch appends exactly one more block; the first is untouched.
    let more: Vec<Vec<u8>> = (1000..1536u32)
        .map(|n| format!("second-{n}").into_bytes())
        .collect();
    let mut wire2 = Vec::new();
    for body in &more {
        wire2.extend(frame(body));
    }
    assert_eq!(
        json_ok(
            s.post("blobs/batch")
                .header("content-type", "application/vnd.ssync.blob-batch")
                .header("content-length", wire2.len())
                .body(wire2),
            200
        )
        .await["created"],
        536
    );
    let after = std::fs::read(&index).unwrap();
    assert_eq!(
        &after[..index_len as usize],
        text.as_bytes(),
        "earlier block untouched"
    );
    let text2 = String::from_utf8(after).unwrap();
    assert_eq!(
        text2.lines().filter(|l| l.starts_with("checksum ")).count(),
        2
    );
    let r = send(
        s.post("blobs/fetch-batch")
            .json(&json!({"ids": more.iter().map(|b| hash(b)).collect::<Vec<_>>()[..256]})),
        200,
    )
    .await;
    assert_eq!(r.headers()["x-ssync-batch-returned"], "256");
    assert_eq!(json_ok(s.get("stats"), 200).await["blob_count"], 512 + 536);
    s.stop().await;

    // Offline verify accepts the store; a restart serves identical bytes.
    assert!(ssync_server::verify(&root));
    let s = Running::start(&root).await;
    assert_eq!(json_ok(s.get("stats"), 200).await["blob_count"], 512 + 536);
    for id in [&ids[0], &ids[511], &hash(&more[535])] {
        assert_eq!(
            s.get(&format!("blobs/{id}"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            200
        );
    }
    let r = send(
        s.post("blobs/fetch-batch").json(&json!({"ids": ids[..64]})),
        200,
    )
    .await;
    let bytes = r.bytes().await.unwrap();
    assert_eq!(&bytes[37..37 + bodies[0].len()], bodies[0].as_slice());
    s.stop().await;
}

#[tokio::test]
async fn packed_offline_verify_detects_damage_without_mutating_evidence() {
    use std::{fs, os::unix::fs::FileExt};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let server = Running::start(root).await;
    let bytes = b"offline packed integrity";
    send(
        server
            .put(&format!("blobs/{}", hash(bytes)))
            .body(bytes.as_slice()),
        201,
    )
    .await;
    server.stop().await;
    assert!(ssync_server::verify(root));
    let pack = root.join("packs/00000000.pack");
    fs::OpenOptions::new()
        .write(true)
        .open(&pack)
        .unwrap()
        .write_all_at(b"X", 40)
        .unwrap();
    let before = fs::read(&pack).unwrap();
    assert!(!ssync_server::verify(root));
    assert_eq!(fs::read(&pack).unwrap(), before);
}

#[tokio::test]
async fn packed_truncation_is_absent_in_head_missing_and_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let server = Running::start(dir.path()).await;
    let bytes = b"truncated packed integrity";
    let id = hash(bytes);
    let route = format!("blobs/{id}");
    send(server.put(&route).body(bytes.as_slice()), 201).await;
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join("packs/00000000.pack"))
        .unwrap()
        .set_len(40)
        .unwrap();
    send(server.req(Method::HEAD, &route), 404).await;
    assert_eq!(
        json_ok(server.post("blobs/missing").json(&json!({"ids":[id]})), 200).await["missing"],
        json!([id])
    );
    let frame = send(
        server.post("blobs/fetch-batch").json(&json!({"ids":[id]})),
        200,
    )
    .await
    .bytes()
    .await
    .unwrap();
    assert_eq!(frame.len(), 37);
    assert_eq!(frame[0], 1);
    server.stop().await;
}

#[tokio::test]
async fn micro_blob_pack_reads_ranges_missing_and_fetch_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("data");
    let bytes = b"opaque micro payload";
    let id = hash(bytes);
    let route = format!("blobs/{id}");
    let server = Running::start(&root).await;
    send(server.put(&route).body(bytes.as_slice()), 201).await;
    let packed = root.join("packs/00000000.pack");
    assert!(packed.is_file());
    assert!(
        !root
            .join("blobs")
            .join(&id[..2])
            .join(&id[2..4])
            .join(&id)
            .exists()
    );
    let full = send(server.get(&route), 200).await;
    assert_eq!(full.bytes().await.unwrap(), bytes.as_slice());
    let ranged = server
        .get(&route)
        .header("range", "bytes=2-5")
        .send()
        .await
        .unwrap();
    assert_eq!(ranged.status(), 206);
    assert_eq!(ranged.bytes().await.unwrap(), &bytes[2..6]);
    let head = server.req(Method::HEAD, &route).send().await.unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["content-length"], bytes.len().to_string());
    assert_eq!(
        json_ok(
            server
                .post("blobs/missing")
                .json(&json!({"ids":[id, hash(b"missing")]})),
            200
        )
        .await["missing"],
        json!([hash(b"missing")])
    );
    let fetched = send(
        server
            .post("blobs/fetch-batch")
            .json(&json!({"ids":[id, hash(b"missing")]})),
        200,
    )
    .await;
    let framed = fetched.bytes().await.unwrap();
    assert_eq!(framed.len(), 37 + bytes.len() + 37);
    assert_eq!(framed[0], 0);
    assert_eq!(&framed[37..37 + bytes.len()], bytes);
    assert_eq!(framed[37 + bytes.len()], 1);
    server.stop().await;

    let server = Running::start(&root).await;
    assert_eq!(
        send(server.get(&route), 200).await.bytes().await.unwrap(),
        bytes.as_slice()
    );
    assert_eq!(json_ok(server.get("stats"), 200).await["blob_count"], 1);
    server.stop().await;
}

#[tokio::test]
async fn packed_same_length_corruption_is_repaired_by_put_and_survives_restart() {
    use std::{fs, os::unix::fs::FileExt};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bytes = b"packed repair parity payload";
    let neighbour = b"untouched packed neighbour";
    let id = hash(bytes);
    let route = format!("blobs/{id}");
    let server = Running::start(root).await;
    send(server.put(&route).body(bytes.as_slice()), 201).await;
    send(
        server
            .put(&format!("blobs/{}", hash(neighbour)))
            .body(neighbour.as_slice()),
        201,
    )
    .await;
    let pack = root.join("packs/00000000.pack");
    fs::OpenOptions::new()
        .write(true)
        .open(&pack)
        .unwrap()
        .write_all_at(b"X", 40)
        .unwrap();
    let _damaged = fs::read(&pack).unwrap();
    // Duplicate PUT finds the mismatch, durably records it, then repairs.
    send(server.put(&route).body(bytes.as_slice()), 200).await;
    assert_eq!(
        send(server.get(&route), 200).await.bytes().await.unwrap(),
        bytes.as_slice()
    );
    // Idempotent afterwards: the repaired record verifies as existing.
    send(server.put(&route).body(bytes.as_slice()), 200).await;
    server.stop().await;
    // The repair itself was append-only: it never touched the damaged record
    // in place. The fence after that acknowledged PUT then applied the pack
    // lifecycle (PACK_STORAGE.md, "Pack lifecycle"): a record the server
    // recorded damaged and a later verified record superseded is the only
    // dead byte it may drop, and one among three records is more than 30%.
    // Segment 0 was rewritten into segment 1 (the neighbour verbatim, the
    // repair at its end) and retired; the committed row `0 0` is the
    // authority that says so.
    assert!(!pack.exists(), "the retired segment file is unlinked");
    let framed = |payload: usize| 40 + payload + 32;
    let live = fs::read(root.join("packs/00000001.pack")).unwrap();
    assert_eq!(live.len(), framed(neighbour.len()) + framed(bytes.len()));
    let repair = framed(neighbour.len()) + 40;
    assert_eq!(&live[repair..repair + bytes.len()], bytes.as_slice());
    let committed = fs::read_to_string(root.join("packs/committed")).unwrap();
    assert!(committed.contains("\n0 0\n"), "{committed}");
    assert!(root.join("packs/damaged").is_file());
    assert!(ssync_server::verify(root), "reclaimed store verifies clean");

    // Previously a committed damaged record refused restart; recorded damage
    // with a later repair reopens and serves the repaired bytes.
    let server = Running::start(root).await;
    assert_eq!(
        send(server.get(&route), 200).await.bytes().await.unwrap(),
        bytes.as_slice()
    );
    assert_eq!(
        send(server.get(&format!("blobs/{}", hash(neighbour))), 200)
            .await
            .bytes()
            .await
            .unwrap(),
        neighbour.as_slice()
    );
    assert_eq!(
        json_ok(server.post("blobs/missing").json(&json!({"ids":[id]})), 200).await["missing"],
        json!([])
    );
    assert_eq!(json_ok(server.get("stats"), 200).await["blob_count"], 2);
    server.stop().await;
}

#[tokio::test]
async fn batch_does_not_repair_or_overwrite_corrupt_packed_record() {
    use std::{fs, os::unix::fs::FileExt};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bytes = b"batch never overwrites";
    let id = hash(bytes);
    let server = Running::start(root).await;
    send(
        server.put(&format!("blobs/{id}")).body(bytes.as_slice()),
        201,
    )
    .await;
    let pack = root.join("packs/00000000.pack");
    fs::OpenOptions::new()
        .write(true)
        .open(&pack)
        .unwrap()
        .write_all_at(b"X", 40)
        .unwrap();
    let before = fs::read(&pack).unwrap();
    let mut wire = blake3::hash(bytes).as_bytes().to_vec();
    wire.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    wire.extend_from_slice(bytes);
    let reply = server
        .post("blobs/batch")
        .header("content-type", "application/vnd.ssync.blob-batch")
        .body(wire)
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status().as_u16(), 500);
    assert_eq!(fs::read(&pack).unwrap(), before);
    assert!(!root.join("packs/damaged").exists());
    server.stop().await;
}

#[tokio::test]
async fn legacy_loose_micro_corruption_is_repaired_into_pack_with_marker_removed() {
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    Running::start(root).await.stop().await;
    let bytes = b"legacy loose micro";
    let id = hash(bytes);
    let leaf = root.join("blobs").join(&id[..2]).join(&id[2..4]);
    fs::create_dir_all(&leaf).unwrap();
    // A pre-pack server stored this micro blob loose; it was then damaged.
    fs::write(leaf.join(&id), b"legacy loose micrX").unwrap();
    let route = format!("blobs/{id}");
    let server = Running::start(root).await;
    send(server.put(&route).body(bytes.as_slice()), 200).await;
    assert!(!leaf.join(&id).exists());
    assert!(!leaf.join(format!("{id}.bad")).exists());
    assert_eq!(
        send(server.get(&route), 200).await.bytes().await.unwrap(),
        bytes.as_slice()
    );
    server.stop().await;
    assert!(ssync_server::verify(root));
    let server = Running::start(root).await;
    assert_eq!(
        send(server.get(&route), 200).await.bytes().await.unwrap(),
        bytes.as_slice()
    );
    // An intact legacy loose duplicate keeps its loose representation.
    let other = b"intact legacy loose";
    let other_id = hash(other);
    server.stop().await;
    let other_leaf = root
        .join("blobs")
        .join(&other_id[..2])
        .join(&other_id[2..4]);
    fs::create_dir_all(&other_leaf).unwrap();
    fs::write(other_leaf.join(&other_id), other).unwrap();
    let server = Running::start(root).await;
    send(
        server
            .put(&format!("blobs/{other_id}"))
            .body(other.as_slice()),
        200,
    )
    .await;
    assert!(other_leaf.join(&other_id).is_file());
    server.stop().await;
}

/// Writes the pack damage ledger exactly as the server publishes it.
fn damage_ledger(rows: &[(u32, u64, u64, &str)]) -> Vec<u8> {
    let mut body = String::from("ssync-pack-damaged 1\n");
    for (segment, offset, length, id) in rows {
        body.push_str(&format!("{segment} {offset} {length} {id}\n"));
    }
    let digest = blake3::hash(body.as_bytes()).to_hex().to_string();
    body.push_str(&format!("checksum {digest}\n"));
    body.into_bytes()
}

#[tokio::test]
async fn recorded_packed_damage_stays_absent_across_restart_until_put_repairs() {
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bytes = b"finding kept across restarts";
    let id = hash(bytes);
    let route = format!("blobs/{id}");
    let server = Running::start(root).await;
    send(server.put(&route).body(bytes.as_slice()), 201).await;
    server.stop().await;
    // State left by a damage mark whose repair never happened.
    fs::write(
        root.join("packs/damaged"),
        damage_ledger(&[(0, 40, bytes.len() as u64, &id)]),
    )
    .unwrap();
    let pack = root.join("packs/00000000.pack");
    let _before = fs::read(&pack).unwrap();
    assert!(
        !ssync_server::verify(root),
        "waiting-for-repair is a verify problem"
    );
    let server = Running::start(root).await;
    send(server.req(Method::HEAD, &route), 404).await;
    send(server.get(&route), 404).await;
    assert_eq!(
        json_ok(server.post("blobs/missing").json(&json!({"ids":[id]})), 200).await["missing"],
        json!([id])
    );
    assert_eq!(json_ok(server.get("stats"), 200).await["blob_count"], 0);
    server.stop().await;
    let server = Running::start(root).await;
    send(server.get(&route), 404).await;
    send(server.put(&route).body(bytes.as_slice()), 201).await;
    assert_eq!(
        send(server.get(&route), 200).await.bytes().await.unwrap(),
        bytes.as_slice()
    );
    server.stop().await;
    // The PUT appended the repair; the fence's pack lifecycle then retired
    // segment 0 (one superseded record of two: more than 30% dead) into
    // segment 1, which now holds exactly the verified repair.
    assert!(!pack.exists(), "the retired segment file is unlinked");
    assert_eq!(
        fs::read(root.join("packs/00000001.pack")).unwrap().len(),
        40 + bytes.len() + 32
    );
    let committed = fs::read_to_string(root.join("packs/committed")).unwrap();
    assert!(committed.contains("\n0 0\n"), "{committed}");
    // The retired segment's ledger row went with it: nothing waits for repair.
    assert!(
        !fs::read_to_string(root.join("packs/damaged"))
            .unwrap()
            .contains("0 40 ")
    );
    assert!(ssync_server::verify(root));
}
