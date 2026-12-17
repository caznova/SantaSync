//! Incoming wire fixture for consumer tests. A conforming local writer cannot generate every
//! authenticated input a reader must handle, e.g. invalid node names (FORMAT 5.1, 5.2).
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, Generate, KeyInit, Payload},
};
use prost::Message;
use ssync_format::{Id, LogKey, LogRecord};
use zeroize::Zeroizing;

pub fn frame(key: &LogKey, vault: &Id, rid: &Id, rec: &LogRecord) -> Vec<u8> {
    let aad = [b"sSync v1 log record".as_slice(), vault, rid].concat();
    let nonce = XNonce::generate();
    let plain = Zeroizing::new(rec.encode_to_vec());
    let cipher = XChaCha20Poly1305::new(key.as_bytes().into());
    let ct = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: &plain,
                aad: &aad,
            },
        )
        .unwrap();
    [&[1], nonce.as_slice(), &ct].concat()
}
