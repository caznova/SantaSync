//! Standalone typed checkpoint publication through the exported FFI surface,
//! over real loopback HTTP. Every case uses the identical benign fixture:
//! one imported file, the checkpoint capability enabled, the session synced
//! to the head. Only the server's answer to `PUT /v1/checkpoint` differs.
use ssync_ffi::{CheckpointPublishError, PublishOutcome, StorageFeatures, Vault};
use ssync_net::{Remote, StorageFeatures as WireFeatures};
use ssync_testserver::{TEST_TOKEN, TestServer};
use ssync_writer::{ImportOptions, Writer};
use std::fs;
use tempfile::TempDir;

const PASSWORD: &str = "checkpoint-typed-test-only";

struct Fixture {
    _tmp: TempDir,
    server: TestServer,
    vault: std::sync::Arc<Vault>,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start().unwrap();
    server.store().set_storage_features(Some(WireFeatures {
        checkpoint: true,
        max_checkpoint_bytes: Some(16 * 1024 * 1024),
        gc: None,
    }));
    let source = tmp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("note.txt"), b"benign fixture bytes").unwrap();
    let (writer, _recovery) = Writer::create(server.store(), PASSWORD).unwrap();
    let report = writer
        .import(
            &source,
            &tmp.path().join("writer"),
            &ImportOptions::default(),
            |_| {},
        )
        .unwrap();
    assert!(report.is_success());
    let vault = Vault::open(
        tmp.path().join("data").to_str().unwrap().into(),
        tmp.path().join("cache").to_str().unwrap().into(),
    )
    .unwrap();
    vault
        .configure(server.url().into(), TEST_TOKEN.into(), "typed".into())
        .unwrap();
    vault.unlock_with_password(PASSWORD.into()).unwrap();
    assert!(vault.sync_now().unwrap().changed);
    // The capability is advertised in every case.
    assert_eq!(
        vault.storage_features().unwrap(),
        Some(StorageFeatures {
            checkpoint: true,
            max_checkpoint_bytes: Some(16 * 1024 * 1024),
            gc: None,
        })
    );
    Fixture {
        _tmp: tmp,
        server,
        vault,
    }
}

#[test]
fn read_only_put_refusal_is_typed_forbidden() {
    let f = fixture();
    f.server.refuse_checkpoint_put(Some((403, "read_only")));
    assert_eq!(
        f.vault.publish_checkpoint_typed(),
        Err(CheckpointPublishError::Forbidden)
    );
    assert_eq!(f.server.store().checkpoint_slot(), None);
}

#[test]
fn forbidden_put_refusal_is_typed_forbidden() {
    let f = fixture();
    f.server.refuse_checkpoint_put(Some((403, "forbidden")));
    assert_eq!(
        f.vault.publish_checkpoint_typed(),
        Err(CheckpointPublishError::Forbidden)
    );
    assert_eq!(f.server.store().checkpoint_slot(), None);
}

#[test]
fn not_found_put_refusal_is_unsupported() {
    let f = fixture();
    f.server.refuse_checkpoint_put(Some((404, "not_found")));
    assert_eq!(
        f.vault.publish_checkpoint_typed(),
        Ok(PublishOutcome::Unsupported)
    );
    assert_eq!(f.server.store().checkpoint_slot(), None);
}

#[test]
fn the_fixture_is_benign_and_the_untyped_surface_is_unchanged() {
    let f = fixture();
    // The original call still folds a role refusal into Unsupported.
    f.server.refuse_checkpoint_put(Some((403, "read_only")));
    assert_eq!(
        f.vault.publish_checkpoint(),
        Ok(PublishOutcome::Unsupported)
    );
    assert_eq!(f.server.store().checkpoint_slot(), None);
    // Lifting the refusal publishes from the very same session and state.
    f.server.refuse_checkpoint_put(None);
    let head = f.server.store().log_head().unwrap();
    match f.vault.publish_checkpoint_typed() {
        Ok(PublishOutcome::Published { seq, etag }) => {
            assert_eq!(seq, head);
            assert_eq!(f.server.store().checkpoint_slot(), Some((etag, seq)));
        }
        other => panic!("expected a publication, got {other:?}"),
    }
}
