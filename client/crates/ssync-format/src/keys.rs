use std::fmt;

use data_encoding::BASE32_NOPAD;
use rand::{TryRng, rngs::SysRng};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::{Error, Id, Result};

pub(crate) fn fill_random(out: &mut [u8]) -> Result<()> {
    SysRng.try_fill_bytes(out).map_err(|_| Error::Random)
}

pub(crate) fn random<const N: usize>() -> Result<[u8; N]> {
    let mut value = [0; N];
    fill_random(&mut value)?;
    Ok(value)
}

/// Fresh non-root ID, suitable for a node, device, record or vault.
pub fn random_id() -> Result<Id> {
    loop {
        let id = random()?;
        if id != [0; 16] {
            return Ok(id);
        }
    }
}

macro_rules! secret_type {
    ($name:ident) => {
        #[derive(Zeroize, ZeroizeOnDrop)]
        pub struct $name([u8; 32]);

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "([REDACTED])"))
            }
        }

        impl $name {
            pub fn from_bytes(bytes: &[u8; 32]) -> Self {
                Self(*bytes)
            }

            /// Copies made from this borrow are the caller's responsibility to erase.
            pub fn as_bytes(&self) -> &[u8; 32] {
                &self.0
            }
        }
    };
}

secret_type!(MasterKey);
secret_type!(FileKey);
secret_type!(RecoveryKey);
secret_type!(LogKey);
secret_type!(LocalKey);
// Keys the encrypted checkpoint cache a client publishes and bootstraps from.
// Derived from the master key with its own domain; servers never hold it.
secret_type!(CheckpointKey);

// Keep both the partially filled input block and the finalized XOF state under erase-on-drop
// guards; the one-shot derive_key API exposes neither. Write directly into the caller's key.
fn derive_into(context: &str, secret: &[u8; 32], out: &mut [u8; 32]) {
    let mut h = Zeroizing::new(blake3::Hasher::new_derive_key(context));
    h.update(secret);
    Zeroizing::new(h.finalize_xof()).fill(out);
}

impl FileKey {
    /// Generate one per encrypted file version, never per installation.
    pub fn generate() -> Result<Self> {
        let mut key = Self([0; 32]);
        fill_random(&mut key.0)?;
        Ok(key)
    }
}

impl MasterKey {
    pub(crate) fn generate() -> Result<Self> {
        let mut key = Self([0; 32]);
        fill_random(&mut key.0)?;
        Ok(key)
    }

    pub fn log_key(&self) -> LogKey {
        let mut key = LogKey([0; 32]);
        derive_into("sSync v1 log record key", &self.0, &mut key.0);
        key
    }

    /// `K_local`: keys the databases a client keeps on its own device. Never leaves the device.
    pub fn local_key(&self) -> LocalKey {
        let mut key = LocalKey([0; 32]);
        derive_into("sSync v1 local store key", &self.0, &mut key.0);
        key
    }

    pub(crate) fn header_key(&self) -> Zeroizing<[u8; 32]> {
        let mut key = Zeroizing::new([0; 32]);
        derive_into("sSync v1 header check key", &self.0, &mut key);
        key
    }

    /// Keys the encrypted checkpoint cache. A distinct domain from every other
    /// key, so checkpoint ciphertext cannot be replayed as anything else.
    pub fn checkpoint_key(&self) -> CheckpointKey {
        let mut key = CheckpointKey([0; 32]);
        derive_into("sSync v1 checkpoint key", &self.0, &mut key.0);
        key
    }
}

impl RecoveryKey {
    pub(crate) fn generate() -> Result<Self> {
        let mut key = Self([0; 32]);
        fill_random(&mut key.0)?;
        Ok(key)
    }

    pub(crate) fn kek(&self) -> Zeroizing<[u8; 32]> {
        let mut key = Zeroizing::new([0; 32]);
        derive_into("sSync v1 recovery kek", &self.0, &mut key);
        key
    }

    /// 13 groups of four uppercase base32 characters, without padding.
    pub fn to_text(&self) -> Zeroizing<String> {
        let mut chars = Zeroizing::new([0; 52]);
        BASE32_NOPAD.encode_mut(&self.0, chars.as_mut());
        let mut text = Zeroizing::new(String::with_capacity(64));
        for (i, c) in chars.iter().enumerate() {
            if i > 0 && i % 4 == 0 {
                text.push('-');
            }
            text.push(char::from(*c));
        }
        text
    }

    /// Ignores case, `-`, ASCII space, tab, CR and LF. Rejects padding and nonzero unused bits.
    pub fn parse(text: &str) -> Result<Self> {
        let mut chars = Zeroizing::new([0; 52]);
        let mut len = 0;
        for byte in text
            .bytes()
            .filter(|b| !matches!(b, b'-' | b' ' | b'\t' | b'\r' | b'\n'))
        {
            *chars.get_mut(len).ok_or(Error::InvalidRecoveryText)? = byte.to_ascii_uppercase();
            len += 1;
        }
        if len != chars.len() {
            return Err(Error::InvalidRecoveryText);
        }
        let mut key = Self([0; 32]);
        BASE32_NOPAD
            .decode_mut(chars.as_ref(), &mut key.0)
            .map_err(|_| Error::InvalidRecoveryText)?;
        Ok(key)
    }
}
