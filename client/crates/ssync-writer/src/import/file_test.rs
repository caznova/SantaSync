use super::*;
use crate::{
    source::{Entry, Tree},
    state::Stamp,
};
use std::ffi::OsStr;

#[test]
fn file_receipts_do_not_hold_an_expanded_location_per_op_either() {
    let root = tempfile::tempdir().unwrap();
    let source = Source::new(root.path()).unwrap();
    let stamp = Stamp {
        size: 0,
        ns: 0,
        change_ns: 1,
        dev: 1,
        ino: 1,
    };
    let mut tree = Tree::default();
    for parent in 0..128 {
        tree.push_dir(Entry {
            parent,
            base: OsStr::new(&"d".repeat(255)).into(),
            stamp,
        })
        .unwrap();
    }
    let mut receipts = Vec::new();
    for i in 0..1000 {
        tree.push_file(Entry {
            parent: 128,
            base: OsStr::new(&format!("{i:08}")).into(),
            stamp,
        })
        .unwrap();
        receipts.push(Receipt {
            src: i as i64,
            parent: [0; 16],
            route: [0; 32],
            stamp,
            node: [1; 16],
            index: i,
        });
    }
    let paths = FolderPaths::new(&source, &tree, &[]);
    assert!(
        paths
            .file(receipts[999].index)
            .unwrap()
            .rel
            .ends_with("00000999")
    );
    let bytes = receipts.capacity() * size_of::<Receipt>();
    assert!(bytes < 1 << 20, "expanded file witnesses: {bytes} bytes");
}
