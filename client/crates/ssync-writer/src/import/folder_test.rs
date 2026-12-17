use super::*;
use crate::source::{Entry, Tree};
use std::ffi::OsStr;

// Exercise the real directory batching path with the scanner's output, without spending
// millions of openat/fstat calls setting up the prefix. Stop just before the leaf batch POST.
#[test]
fn deep_folder_batch_shares_source_witnesses() {
    let depth: usize = std::env::var("SSYNC_TEST_FOLDER_DEPTH")
        .ok()
        .map(|s| s.parse().unwrap())
        .unwrap_or(128);
    let root = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = Source::new(root.path()).unwrap();
    let remote = ssync_net::MemoryRemote::new();
    let (writer, _) = Writer::create(&remote, "test").unwrap();
    let mut state = State::open(dir.path(), writer.vault, &writer.local_key).unwrap();
    let mut tree = Tree::default();
    let entry = |parent, name: &str| Entry {
        parent,
        base: OsStr::new(name).into(),
        stamp: crate::state::Stamp {
            size: 0,
            ns: 0,
            change_ns: 0,
            dev: 1,
            ino: 1,
        },
    };
    for parent in 0..depth {
        tree.push_dir(entry(parent, &"x".repeat(255))).unwrap();
    }
    for leaf in 0..1000 {
        tree.push_dir(entry(depth, &format!("{leaf:08}"))).unwrap();
    }
    let opts = ImportOptions::default();
    measured(&|_| {}, |meter| {
        let mut batch = Batch::new(
            &writer,
            &mut state,
            &opts,
            History {
                head: 0,
                counter: 0,
                names: Names::default(),
                store: ReplayStore::memory().unwrap(),
            },
            meter,
            FolderPaths::new(&source, &tree, &[]),
        )
        .unwrap();
        let parent = Branch {
            id: [8; 16],
            route: [0; 32],
            scope: [8; 16],
            blocked: None,
        };
        for i in depth..tree.dir_count() {
            batch
                .directory(
                    parent,
                    &tree.dir(i).unwrap().name(),
                    Place::Scanned(i + 1),
                    0,
                    None,
                )
                .unwrap();
        }
        let bytes = batch.folders.capacity() * size_of::<Folder>()
            + batch
                .folders
                .iter()
                .map(|f| f.name.capacity())
                .sum::<usize>();
        eprintln!("prefix depth={depth}, 1000 pending folders retain {bytes} bytes");
        assert!(
            bytes < 1 << 20,
            "expanded witnesses in batch: {bytes} bytes"
        );
    });
}
