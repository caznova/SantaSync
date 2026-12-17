use std::sync::Arc;

use super::storage_job;

#[test]
fn interrupted_first_start() {
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
    };
    if let Ok(path) = std::env::var("SSYNC_TEST_INIT_CHILD") {
        let (dir, _) = crate::directory::Directory::open(path.as_ref()).unwrap();
        crate::store::start(&dir).unwrap();
        panic!("missed init step");
    }
    for step in [
        "root",
        "lock",
        "blobs",
        "tmp",
        "staged",
        "committed",
        "published",
    ] {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("vault");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage_tests::interrupted_first_start",
                "--nocapture",
            ])
            .env("SSYNC_TEST_INIT_CHILD", &root)
            .env("SSYNC_TEST_INIT_STOP", step)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let marker = format!("at-init-step:{step}");
        let reached = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .any(|l| l.unwrap().contains(&marker));
        if reached {
            child.kill().unwrap();
        }
        let status = child.wait().unwrap();
        assert!(reached, "child exited {status} before {step}");
        assert_eq!(root.join("journal").exists(), step == "published");
        let (dir, _) = crate::directory::Directory::open(&root).unwrap();
        let (_, j) = crate::store::start(&dir).unwrap();
        let (db, closed) =
            crate::db::Db::open(dir, j, Arc::new(crate::gc::Epoch::default())).unwrap();
        drop(db);
        closed.blocking_recv().unwrap();
        assert!(crate::verify(&root));
    }
}

fn rw() -> crate::auth::Identity {
    crate::auth::Identity::legacy(0)
}

#[tokio::test]
async fn a_damaged_upload_spool_must_not_be_certified_by_the_journal() {
    use crate::spool::Spool;
    use axum::body::Body;
    use std::os::unix::fs::FileExt;

    let root = tempfile::tempdir().unwrap();
    let (dir, _) = crate::directory::Directory::open(root.path()).unwrap();
    let (_, journal) = crate::store::start(&dir).unwrap();
    let (db, closed) =
        crate::db::Db::open(dir.clone(), journal, Arc::new(crate::gc::Epoch::default())).unwrap();
    db.put_vault(&rw(), None, Spool::Small(vec![1]))
        .await
        .unwrap();
    let sent = vec![0xa5; 16384];
    let spooled = Spool::receive(Body::from(sent.clone()), dir, crate::db::MAX_RECORD)
        .await
        .unwrap();
    // A same-length media fault in the anonymous spool, AFTER body reception.
    if let Spool::File(f, _) = &spooled {
        f.write_all_at(&[0xa4], 0).unwrap();
    } else {
        panic!("fixture did not spill");
    }
    let ack = db.append(&rw(), [7; 16], None, spooled, None).await;
    let retry = db
        .append(&rw(), [7; 16], None, Spool::Small(sent), None)
        .await;
    drop(db);
    closed.await.unwrap();
    let offline = crate::verify(root.path());
    assert!(
        ack.is_err(),
        "append={ack:?} retry={retry:?} verified={offline}"
    );
}

#[tokio::test]
async fn damaged_vault_spool_leaves_original_version_unchanged() {
    use crate::spool::Spool;
    use std::os::unix::fs::FileExt;
    let root = tempfile::tempdir().unwrap();
    let (dir, _) = crate::directory::Directory::open(root.path()).unwrap();
    let (_, journal) = crate::store::start(&dir).unwrap();
    let (db, closed) =
        crate::db::Db::open(dir.clone(), journal, Arc::new(crate::gc::Epoch::default())).unwrap();
    let tag = db
        .put_vault(&rw(), None, Spool::Small(vec![1]))
        .await
        .unwrap();
    let path = root.path().join("journal");
    let before = std::fs::read(&path).unwrap();
    for expected in [tag.clone(), "stale".into()] {
        let spool = Spool::receive(vec![5; 16384].into(), dir.clone(), crate::db::MAX_VAULT)
            .await
            .unwrap();
        let Spool::File(f, _) = &spool else {
            panic!("fixture did not spill")
        };
        f.write_all_at(&[0], 8191).unwrap();
        // A precondition that became stale while the upload was arriving must
        // not misclassify a media error in a completed spool as a client error.
        assert!(matches!(
            db.put_vault(&rw(), Some(expected), spool).await,
            Err(crate::error::Error::Io(std::io::ErrorKind::InvalidData))
        ));
    }
    drop(dir);
    assert_eq!(db.get_vault().await.unwrap(), (tag, vec![1]));
    assert_eq!(std::fs::read(path).unwrap(), before);
    drop(db);
    closed.await.unwrap();
}

#[test]
fn cancelled_blocking_job_is_not_started() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (start, started) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let active = storage_job(move || {
            start.send(()).unwrap();
            blocked.recv().unwrap();
        });
        started.await.unwrap();
        let (ran, result) = tokio::sync::oneshot::channel();
        let queued = storage_job(move || ran.send(()).unwrap());
        drop(queued);
        release.send(()).unwrap();
        active.await.unwrap();
        assert!(result.await.is_err());
    });
}
