#[path = "cases/encoding.rs"]
mod encoding;
#[path = "cases/faults.rs"]
mod faults;
#[path = "cases/media.rs"]
mod media;
#[path = "cases/recovery.rs"]
mod recovery;
mod support;

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::{
    fs::{PermissionsExt, symlink},
    net::UnixListener,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ssync_format::{VaultHeader, blob::WRITER_CHUNK_SIZE};
use ssync_net::{CallKind, MemoryRemote, Remote};
use ssync_writer::{Error, ImportOptions, Writer, change_password};
use support::*;
use tempfile::tempdir;

fn opts() -> ImportOptions {
    ImportOptions {
        thumbnails: false,
        ..Default::default()
    }
}

#[test]
fn conditional_init_join_password_change_and_recovery() {
    let r = MemoryRemote::new();
    assert!(matches!(Writer::join(&r, "p"), Err(Error::NotInitialized)));
    let (writer, rk) = Writer::create(&r, "old").unwrap();
    let first = r.get_vault().unwrap().unwrap();
    assert!(matches!(
        Writer::create(&r, "new"),
        Err(Error::AlreadyInitialized)
    ));
    assert_eq!(first, r.get_vault().unwrap().unwrap());
    assert!(matches!(
        Writer::join(&r, "bad"),
        Err(Error::Format(ssync_format::Error::WrongPassword))
    ));
    assert!(matches!(
        change_password(&r, "bad", "new"),
        Err(Error::Format(ssync_format::Error::WrongPassword))
    ));
    assert_eq!(first, r.get_vault().unwrap().unwrap());
    change_password(&r, "old", "new").unwrap();
    let next = r.get_vault().unwrap().unwrap();
    assert_ne!(first.etag, next.etag);
    assert_eq!(
        Writer::join(&r, "new").unwrap().vault_id(),
        writer.vault_id()
    );
    assert!(matches!(
        Writer::join(&r, "old"),
        Err(Error::Format(ssync_format::Error::WrongPassword))
    ));
    let header = VaultHeader::from_json(&first.bytes).unwrap();
    let master = header.open_with_recovery_key(&rk).unwrap();
    for bytes in [&first.bytes, &next.bytes] {
        let json: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(json["check"].as_str().unwrap().len(), 64);
        VaultHeader::from_json(bytes)
            .unwrap()
            .verify_with_master_key(&master, &writer.vault_id())
            .unwrap();
    }
    assert_eq!(
        VaultHeader::from_json(&next.bytes)
            .unwrap()
            .open_with_recovery_key(&rk)
            .unwrap()
            .as_bytes(),
        master.as_bytes()
    );
    assert_eq!(r.call_count(CallKind::ReplaceVault), 1);
    let r = MemoryRemote::new();
    r.put_blob(blake3::hash(b"blob").as_bytes(), b"blob")
        .unwrap();
    assert!(matches!(Writer::create(&r, "p"), Err(Error::NotEmpty)));
}

fn source_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, rel: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for e in fs::read_dir(root.join(rel)).unwrap() {
            let e = e.unwrap();
            let path = rel.join(e.file_name());
            let ft = e.file_type().unwrap();
            if ft.is_dir() {
                visit(root, &path, out);
            } else if ft.is_file() {
                out.insert(path, fs::read(e.path()).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    visit(root, Path::new(""), &mut out);
    out
}

#[test]
fn boundary_round_trip_nfc_and_thai_second_import_is_read_only() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let chunk = WRITER_CHUNK_SIZE as usize;
    let names = [
        ("zero", 0),
        ("one", 1),
        ("album/Cafe\u{301}.bin", chunk - 1),
        ("album/ภาพถ่าย", chunk),
        ("album/sub/large", chunk + 1),
    ];
    for (name, n) in names {
        let data: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
        put_files(src.path(), &[(name, &data)]);
    }
    let before = source_bytes(src.path());
    let mut options = opts();
    options.to = "/backup/A\u{308}".into();
    let updates = std::sync::Mutex::new(Vec::new());
    let report = w
        .import(src.path(), state.path(), &options, |p| {
            updates.lock().unwrap().push(p.clone())
        })
        .unwrap();
    assert!(report.is_success(), "{report:?}");
    assert_eq!(report.imported_files, 5);
    assert!(report.warnings.is_empty());
    let end = updates.lock().unwrap().last().unwrap().clone();
    assert_eq!(end.files_total, 5);
    assert_eq!(end.files_done, 5);
    assert_eq!(end.bytes_done, end.bytes_total);
    assert_eq!(end.bytes_total, 3 * chunk as u64 + 1);
    assert!(end.bytes_per_second > 0.0);
    let snap = snapshot(&r);
    assert_eq!(snap.len(), 9);
    for (name, _) in names {
        let path = PathBuf::from("/backup/\u{c4}").join(name.replace("e\u{301}", "\u{e9}"));
        assert_eq!(
            snap.get(&path),
            Some(&Item::File(fs::read(src.path().join(name)).unwrap()))
        );
    }
    assert_eq!(file_info(&r, "zero")[0].chunk_id_count(), 0);
    assert_eq!(file_info(&r, "large")[0].chunk_id_count(), 2);
    let puts = r.call_count(CallKind::PutBlob);
    let appends = r.call_count(CallKind::AppendLog);
    let again = w
        .import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    assert!(again.is_success());
    assert_eq!(
        (
            again.imported_files,
            again.created_directories,
            again.unchanged_files
        ),
        (0, 0, 5)
    );
    assert_eq!(r.call_count(CallKind::PutBlob), puts);
    assert_eq!(r.call_count(CallKind::AppendLog), appends);
    assert_eq!(source_bytes(src.path()), before);
}

#[test]
fn changed_source_gets_another_node_and_fresh_key() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("album/pic", b"first")]);
    let one = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert_eq!(one.created_directories, 1);
    put_files(src.path(), &[("album/pic", b"second")]);
    let two = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert_eq!(two.created_directories, 0);
    assert_eq!(two.imported_files, 1);
    let files = file_info(&r, "pic");
    assert_eq!(files.len(), 2);
    assert_ne!(files[0].file_key, files[1].file_key);
    assert_eq!(decrypt(&r, &files[0]), b"first");
    assert_eq!(decrypt(&r, &files[1]), b"second");
    // Even with a new installation (no import memory), replay finds the existing folder.
    let state2 = tempdir().unwrap();
    let three = w
        .import(src.path(), state2.path(), &opts(), |_| {})
        .unwrap();
    assert_eq!((three.created_directories, three.imported_files), (0, 1));
    let r = records(&r);
    assert_eq!(r[0].1.device_id, r[2].1.device_id);
    assert_ne!(r[0].1.device_id, r[3].1.device_id);
}

#[test]
fn scanned_unchanged_receipt_is_rechecked_against_the_open_file() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("b", b"one")]);
    w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    let changed = AtomicBool::new(false);
    let result = w
        .import(src.path(), state.path(), &opts(), |p| {
            if p.totals_known && !changed.swap(true, Ordering::SeqCst) {
                put_files(src.path(), &[("b", b"changed after scan")]);
            }
        })
        .unwrap();
    assert_eq!((result.imported_files, result.unchanged_files), (1, 0));
    let versions = file_info(&r, "b");
    assert_eq!(versions.len(), 2);
    assert_eq!(decrypt(&r, &versions[0]), b"one");
    assert_eq!(decrypt(&r, &versions[1]), b"changed after scan");
}

#[test]
fn a_replaced_root_must_not_receipt_the_detached_tree() {
    let r = server();
    let w = writer(&r);
    let lab = tempdir().unwrap();
    let state = tempdir().unwrap();
    let src = lab.path().join("photos");
    let next = lab.path().join("next");
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    for (dir, data) in [(&src, b"old"), (&next, b"new")] {
        put_files(dir, &[("p", data)]);
        fs::File::open(dir.join("p"))
            .unwrap()
            .set_modified(stamp)
            .unwrap();
    }
    let swapped = AtomicBool::new(false);
    // This callback runs after opening and scanning the source, before opening p.
    let first = w.import(&src, state.path(), &opts(), |p| {
        if p.totals_known && !swapped.swap(true, Ordering::SeqCst) {
            fs::rename(&src, lab.path().join("retired")).unwrap();
            fs::rename(&next, &src).unwrap();
        }
    });
    assert!(swapped.load(Ordering::SeqCst));
    let again = w.import(&src, state.path(), &opts(), |_| {}).unwrap();
    assert!(again.is_success());
    let versions: Vec<_> = file_info(&r, "p").iter().map(|f| decrypt(&r, f)).collect();
    assert!(
        versions.iter().any(|v| v == b"new"),
        "replacement missing: first={first:?}, second={again:?}, stored={versions:?}"
    );
}

#[test]
fn renamed_physical_root_must_not_receipt_another_tree_through_an_alias() {
    let r = server();
    let w = writer(&r);
    let lab = tempdir().unwrap();
    let state = tempdir().unwrap();
    let disk = lab.path().join("disk");
    let alias = lab.path().join("current");
    let retired = lab.path().join("retired");
    let next = lab.path().join("next");
    symlink(&disk, &alias).unwrap();
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    for (dir, bytes) in [(&disk, b"old"), (&next, b"new")] {
        put_files(dir, &[("photos/p", bytes)]);
        fs::File::open(dir.join("photos/p"))
            .unwrap()
            .set_modified(stamp)
            .unwrap();
    }
    let cut = AtomicBool::new(false);
    let first = w.import(&alias.join("photos"), state.path(), &opts(), |p| {
        if p.totals_known && !cut.swap(true, Ordering::SeqCst) {
            fs::rename(&disk, &retired).unwrap();
            fs::rename(&next, &disk).unwrap();
            fs::remove_file(&alias).unwrap();
            symlink(&retired, &alias).unwrap();
        }
    });
    assert!(cut.load(Ordering::SeqCst));
    let second = w
        .import(&disk.join("photos"), state.path(), &opts(), |_| {})
        .unwrap();
    let stored: Vec<_> = file_info(&r, "p").iter().map(|f| decrypt(&r, f)).collect();
    assert!(
        stored.iter().any(|v| v == b"new"),
        "first={first:?}, second={second:?}, stored={stored:?}"
    );
}

#[test]
fn swapped_ancestor_fails_both_before_skip_and_while_waiting_for_append() {
    for (skip, after_group) in [(false, true), (true, false), (true, true)] {
        let r = server();
        let w = writer(&r);
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let src = root.path().join("src");
        put_files(&src, &[("outer/inner/p", b"photo")]);
        // Identical file AND immediate parent in the replacement ancestry: checking
        // just the file or just its containing directory would miss the swap.
        let other = root.path().join("other");
        fs::create_dir(&other).unwrap();
        if skip {
            assert!(
                w.import(&src, state.path(), &opts(), |_| {})
                    .unwrap()
                    .is_success()
            );
        }
        let cut = AtomicBool::new(false);
        let report = w
            .import(&src, state.path(), &opts(), |p| {
                if (if after_group {
                    p.files_done == 1
                } else {
                    p.totals_known
                }) && !cut.swap(true, Ordering::SeqCst)
                {
                    fs::rename(src.join("outer/inner"), other.join("inner")).unwrap();
                    fs::rename(src.join("outer"), root.path().join("old")).unwrap();
                    fs::rename(&other, src.join("outer")).unwrap();
                }
            })
            .unwrap();
        assert!(cut.load(Ordering::SeqCst));
        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert_eq!(report.failed[0].path, Path::new("outer/inner/p"));
        assert_eq!((report.imported_files, report.unchanged_files), (0, 0));
        assert_eq!(file_info(&r, "p").len(), usize::from(skip));
    }
}

#[test]
fn replaced_regular_file_is_reopened_once() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("pic", b"old")]);
    let cut = AtomicBool::new(false);
    let report = w
        .import(src.path(), state.path(), &opts(), |p| {
            if p.totals_known && !cut.swap(true, Ordering::SeqCst) {
                put_files(src.path(), &[("replacement", b"new")]);
                fs::rename(src.path().join("replacement"), src.path().join("pic")).unwrap();
            }
        })
        .unwrap();
    assert!(report.is_success());
    assert_eq!(decrypt(&r, &file_info(&r, "pic")[0]), b"new");
}

#[test]
fn unstable_file_retried_once_and_other_files_still_committed() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(src.path(), &[("a", b"unstable"), ("z", b"stable")]);
    let changes = AtomicUsize::new(0);
    let armed = AtomicBool::new(false);
    let report = w
        .import(src.path(), state.path(), &opts(), |p| {
            if p.current_file.as_deref() != Some(Path::new("a")) {
                return;
            }
            if p.current_bytes == 0 {
                armed.store(true, Ordering::SeqCst);
            } else if armed.swap(false, Ordering::SeqCst) {
                changes.fetch_add(1, Ordering::SeqCst);
                OpenOptions::new()
                    .append(true)
                    .open(src.path().join("a"))
                    .unwrap()
                    .write_all(b"!")
                    .unwrap();
            }
        })
        .unwrap();
    assert!(!report.is_success());
    assert_eq!(changes.load(Ordering::SeqCst), 2);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].path, Path::new("a"));
    assert_eq!(report.imported_files, 1);
    assert!(file_info(&r, "a").is_empty());
    assert_eq!(decrypt(&r, &file_info(&r, "z")[0]), b"stable");
    let later = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert!(later.is_success());
    assert_eq!((later.imported_files, later.unchanged_files), (1, 1));
    assert_eq!(decrypt(&r, &file_info(&r, "a")[0]), b"unstable!!");
}

#[test]
fn in_place_update_preserving_mtime_must_not_receipt_a_mixed_file() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let chunk = WRITER_CHUNK_SIZE as usize;
    let path = src.path().join("movie");
    let size = chunk + 7;
    fs::write(&path, vec![1; size]).unwrap();
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    fs::File::open(&path).unwrap().set_modified(stamp).unwrap();
    let copied = AtomicBool::new(false);
    let options = ImportOptions { jobs: 1, ..opts() };
    // An in-place copy preserving source times finishes between two chunk reads.
    let report = w
        .import(src.path(), state.path(), &options, |p| {
            if p.current_bytes == chunk as u64 && !copied.swap(true, Ordering::SeqCst) {
                fs::write(&path, vec![2; size]).unwrap();
                fs::File::open(&path).unwrap().set_modified(stamp).unwrap();
            }
        })
        .unwrap();
    assert!(copied.load(Ordering::SeqCst));
    assert!(report.is_success()); // a single change succeeds on retry
    let rerun = w
        .import(src.path(), state.path(), &options, |_| {})
        .unwrap();
    assert_eq!(rerun.unchanged_files, 1);
    let files = file_info(&r, "movie");
    assert_eq!(files.len(), 1);
    let actual = decrypt(&r, &files[0]);
    assert_eq!(
        (actual[0], actual[chunk]),
        (2, 2),
        "stored chunks span different versions; rerun skipped"
    );
}

#[test]
fn never_follows_links_or_writes_inside_source() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let external = tempdir().unwrap();
    let state = tempdir().unwrap();
    put_files(external.path(), &[("private", b"private")]);
    symlink(external.path(), src.path().join("elsewhere")).unwrap();
    symlink(src.path(), src.path().join("cycle")).unwrap();
    symlink(
        external.path().join("private"),
        src.path().join("linked_file"),
    )
    .unwrap();
    // Use a short socket path on macOS (sockaddr_un has a small sun_path).
    let _socket = UnixListener::bind(src.path().join("s")).unwrap();
    put_files(src.path(), &[("ok", b"ok")]);
    assert!(
        w.import(src.path(), &src.path().join("state/new"), &opts(), |_| {})
            .is_err()
    );
    assert!(!src.path().join("state").exists());
    let report = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert!(report.is_success());
    assert_eq!(report.skipped.len(), 4);
    assert_eq!(
        report
            .skipped
            .iter()
            .filter(|i| i.reason == "symlink")
            .count(),
        3
    );
    assert_eq!(snapshot(&r).len(), 1);
    assert_eq!(
        fs::read_link(src.path().join("elsewhere")).unwrap(),
        external.path()
    );
    assert_eq!(
        fs::read(external.path().join("private")).unwrap(),
        b"private"
    );
}

#[test]
fn source_errors_and_link_aliases_are_reported_individually() {
    let r = server();
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    let root = src.path();
    put_files(
        root,
        &[
            ("linked", b"two paths"),
            ("blocked", b"unreadable"),
            ("ok", b"keep"),
            ("disappeared", b"gone"),
        ],
    );
    fs::hard_link(root.join("linked"), root.join("alias")).unwrap();
    symlink("ok", root.join("sym")).unwrap();
    let _socket = UnixListener::bind(root.join("sock")).unwrap();
    fs::set_permissions(root.join("blocked"), fs::Permissions::from_mode(0o000)).unwrap();
    let privileged = fs::File::open(root.join("blocked")).is_ok();
    let removed = AtomicBool::new(false);
    let report = writer(&r)
        .import(root, state.path(), &opts(), |p| {
            if p.totals_known && !removed.swap(true, Ordering::SeqCst) {
                fs::remove_file(root.join("disappeared")).unwrap();
            }
        })
        .unwrap();
    assert_eq!(report.imported_files, 3 + u64::from(privileged));
    assert_eq!(report.failed.len(), 1 + usize::from(!privileged));
    assert!(
        report
            .failed
            .iter()
            .any(|f| f.path == Path::new("disappeared"))
    );
    if !privileged {
        assert!(report.failed.iter().any(|f| f.path == Path::new("blocked")));
    }
    assert_eq!(report.skipped.len(), 2);
    for name in ["linked", "alias"] {
        assert_eq!(decrypt(&r, &file_info(&r, name)[0]), b"two paths");
    }
    for (path, reason) in [("sym", "symlink"), ("sock", "special file")] {
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.path == Path::new(path) && s.reason == reason)
        );
    }
    assert_eq!(decrypt(&r, &file_info(&r, "ok")[0]), b"keep");
}

#[test]
fn rolls_at_the_record_op_limit_and_handles_oversized_sparse_source() {
    let r = server();
    let w = writer(&r);
    let src = tempdir().unwrap();
    let state = tempdir().unwrap();
    for i in 0..1001 {
        fs::create_dir(src.path().join(i.to_string())).unwrap();
    }
    fs::File::create(src.path().join("too-large"))
        .unwrap()
        .set_len(ssync_format::blob::MAX_FILE_SIZE_V2_2T + 1)
        .unwrap();
    let report = w.import(src.path(), state.path(), &opts(), |_| {}).unwrap();
    assert_eq!(report.failed.len(), 1);
    assert!(
        report.failed[0].reason.contains("file size"),
        "{:?}",
        report.failed
    );
    assert_eq!(report.created_directories, 1001);
    let r = records(&r);
    assert_eq!(r.len(), 2);
    assert_eq!(r[0].1.ops.len(), 1000);
    assert_eq!(r[1].1.ops.len(), 1);
}

/// Merged q1+m13: the real encrypted scan and the replay scratch both cross a batch commit
/// boundary; a second import from another source with the same names lands every name as a
/// namesake under the same folders with fresh ids, NFC-folds a decomposed name, and a repeat
/// of that import is read-only. No scratch survives any run. (APFS folds NFC spellings, so a
/// real two-spelling tree is not creatable here; source::tests covers that collision.)
#[test]
fn merged_scan_and_replay_scratch_second_import_same_names_and_collisions() {
    let r = server();
    let w = writer(&r);
    let state = tempdir().unwrap();
    let mut options = opts();
    options.to = "/m".into();
    let wide = 4100; // > SCRATCH_BATCH stage rows and replay puts
    let srcs = [tempdir().unwrap(), tempdir().unwrap()];
    for (src, tag) in srcs.iter().zip([b"one".as_slice(), b"two"]) {
        fs::create_dir(src.path().join("wide")).unwrap();
        for i in 0..wide {
            fs::write(src.path().join(format!("wide/{i:05}")), []).unwrap();
        }
        put_files(src.path(), &[("dup/a.txt", tag), ("xe\u{301}", tag)]);
        let report = w
            .import(src.path(), state.path(), &options, |_| {})
            .unwrap();
        assert!(report.is_success(), "{report:?}");
        assert_eq!(report.imported_files, wide + 2);
        assert!(!state.path().join(".ssync-writer-work").exists());
    }
    let appends = r.call_count(CallKind::AppendLog);
    let again = w
        .import(srcs[1].path(), state.path(), &options, |_| {})
        .unwrap();
    assert!(again.is_success());
    assert_eq!((again.imported_files, again.unchanged_files), (0, wide + 2));
    assert_eq!(r.call_count(CallKind::AppendLog), appends);
    assert!(!state.path().join(".ssync-writer-work").exists());

    type PutEntry = (Vec<u8>, Option<Vec<u8>>);
    let mut ids = std::collections::HashSet::new();
    let mut by_name: BTreeMap<String, Vec<PutEntry>> = BTreeMap::new();
    for (_, rec) in records(&r) {
        for op in &rec.ops {
            let Some(ssync_format::record::op::Kind::Put(put)) = &op.kind else {
                panic!("not a put")
            };
            assert!(
                ids.insert(put.id.clone()),
                "minted id reused across imports"
            );
            let content = put.file.as_ref().map(|f| decrypt(&r, f));
            by_name
                .entry(put.name.clone())
                .or_default()
                .push((put.parent_id.clone(), content));
        }
    }
    for dir in ["m", "dup", "wide"] {
        assert_eq!(by_name[dir].len(), 1, "{dir} reused, not recreated");
    }
    for name in ["a.txt", "x\u{e9}"] {
        let v = &by_name[name];
        assert_eq!(v.len(), 2, "{name}");
        assert_eq!(v[0].0, v[1].0, "{name} namesakes share a parent");
        assert_eq!(
            [v[0].1.as_deref(), v[1].1.as_deref()],
            [Some(b"one".as_slice()), Some(b"two".as_slice())]
        );
    }
    assert!(!by_name.contains_key("xe\u{301}"));
    let wide_parent = &by_name["00000"][0].0;
    let wide_names: Vec<_> = by_name
        .iter()
        .filter(|(n, _)| n.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    assert_eq!(wide_names.len() as u64, wide);
    for (_, v) in wide_names {
        assert_eq!(v.len(), 2);
        assert!(
            v.iter()
                .all(|(p, c)| p == wide_parent && c.as_deref() == Some(&[][..]))
        );
    }
}
