//! Does a borrowed protobuf input require another, unguarded FK allocation?
use std::cell::Cell;

use prost::{
    Message,
    bytes::{Buf, Bytes},
};
use ssync_format::record::FileInfo;
use zeroize::Zeroizing;

// Behaves like Buf for &[u8], but counts allocating copy_to_bytes calls.
struct Borrowed<'a> {
    rest: &'a [u8],
    copies: &'a Cell<usize>,
}

impl Buf for Borrowed<'_> {
    fn remaining(&self) -> usize {
        self.rest.len()
    }
    fn chunk(&self) -> &[u8] {
        self.rest
    }
    fn advance(&mut self, len: usize) {
        self.rest.advance(len);
    }
    fn copy_to_bytes(&mut self, len: usize) -> Bytes {
        let start = self.rest.as_ptr();
        let owned = self.rest.copy_to_bytes(len);
        if len != 0 && start != owned.as_ptr() {
            self.copies.set(self.copies.get() + 1);
        }
        owned
    }
}

#[test]
fn decoding_file_key_from_a_borrow_does_not_allocate_ordinary_bytes() {
    // Only field 3 (FK), so any intermediate payload copied is a secret.
    let mut plain = Zeroizing::new([0x55; 34]);
    plain[..2].copy_from_slice(&[0x1a, 32]);
    let copies = Cell::new(0);
    let decoded = FileInfo::decode(Borrowed {
        rest: plain.as_slice(),
        copies: &copies,
    })
    .unwrap();
    assert_eq!(decoded.file_key.as_slice(), &plain[2..]);
    assert_eq!(copies.get(), 0, "extra owning Bytes allocations for one FK");
}
