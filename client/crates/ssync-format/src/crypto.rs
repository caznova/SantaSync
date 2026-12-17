use chacha20poly1305::{AeadInOut, KeyInit, XChaCha20Poly1305};
use rand::{TryRng, rngs::SysRng};
use zeroize::Zeroizing;

use crate::{Error, Result};

/// Not Clone/Copy. The only production constructor draws directly from the OS.
pub(crate) struct FreshNonce([u8; 24]);

impl FreshNonce {
    pub(crate) fn new() -> Result<Self> {
        Self::draw_with(|bytes| SysRng.try_fill_bytes(bytes))
    }

    fn draw_with<E>(
        draw: impl FnOnce(&mut [u8; 24]) -> std::result::Result<(), E>,
    ) -> Result<Self> {
        let mut bytes = [0; 24];
        draw(&mut bytes).map_err(|_| Error::Random)?;
        Ok(Self(bytes))
    }

    #[cfg(test)]
    pub(crate) fn fixed(value: [u8; 24]) -> Self {
        Self(value)
    }
}

pub(crate) const OVERHEAD: usize = 1 + 24 + 16;

/// Append ciphertext and tag without allocating a second plaintext buffer.
fn append_encrypted(
    key: &[u8; 32],
    nonce: &[u8; 24],
    aad: &[u8],
    plain: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    let offset = out.len();
    out.reserve(plain.len() + 16);
    out.extend_from_slice(plain);
    let tag = XChaCha20Poly1305::new(key.into())
        .encrypt_inout_detached(nonce.into(), aad, (&mut out[offset..]).into())
        .map_err(|_| Error::Authentication)?;
    out.extend_from_slice(&tag);
    Ok(())
}

pub(crate) fn wrap(
    key: &[u8; 32],
    nonce: FreshNonce,
    aad: &[u8],
    plain: &[u8; 32],
) -> Result<([u8; 24], [u8; 48])> {
    let mut ct = Zeroizing::new([0u8; 48]);
    ct[..32].copy_from_slice(plain);
    let tag = XChaCha20Poly1305::new(key.into())
        .encrypt_inout_detached((&nonce.0).into(), aad, (&mut ct[..32]).into())
        .map_err(|_| Error::Authentication)?;
    ct[32..].copy_from_slice(&tag);
    Ok((nonce.0, *ct))
}

pub(crate) fn decrypt(
    key: &[u8; 32],
    nonce: &[u8; 24],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>> {
    let (ct, tag) = ciphertext
        .split_at_checked(
            ciphertext
                .len()
                .checked_sub(16)
                .ok_or(Error::Authentication)?,
        )
        .ok_or(Error::Authentication)?;
    let tag: &[u8; 16] = tag.try_into().map_err(|_| Error::Authentication)?;
    let mut plain = Zeroizing::new(ct.to_vec());
    XChaCha20Poly1305::new(key.into())
        .decrypt_inout_detached(nonce.into(), aad, plain.as_mut_slice().into(), tag.into())
        .map_err(|_| Error::Authentication)?;
    Ok(std::mem::take(&mut *plain))
}

pub(crate) fn seal_frame(
    key: &[u8; 32],
    nonce: FreshNonce,
    aad: &[u8],
    plain: &[u8],
) -> Result<Vec<u8>> {
    seal_prefixed(key, nonce, aad, plain, &[1])
}

pub(crate) fn seal_prefixed(
    key: &[u8; 32],
    nonce: FreshNonce,
    aad: &[u8],
    plain: &[u8],
    prefix: &[u8],
) -> Result<Vec<u8>> {
    let mut frame = Zeroizing::new(Vec::with_capacity(prefix.len() + 24 + 16 + plain.len()));
    frame.extend_from_slice(prefix);
    frame.extend_from_slice(&nonce.0);
    append_encrypted(key, &nonce.0, aad, plain, &mut frame)?;
    Ok(std::mem::take(&mut *frame))
}

pub(crate) fn open_frame(key: &[u8; 32], aad: &[u8], frame: &[u8]) -> Result<Vec<u8>> {
    if frame.first() != Some(&1) || frame.len() < OVERHEAD {
        return Err(Error::Invalid("v1 envelope"));
    }
    let nonce = frame[1..25]
        .try_into()
        .map_err(|_| Error::Invalid("nonce"))?;
    decrypt(key, nonce, aad, &frame[25..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_nonce_draw_failure_returns_no_frame() {
        let nonce = FreshNonce::draw_with(|bytes| {
            bytes[..8].fill(0xab);
            Err(())
        });
        let frame = nonce.and_then(|n| seal_frame(&[1; 32], n, b"aad", b"data"));
        assert_eq!(frame, Err(Error::Random));
    }
}
