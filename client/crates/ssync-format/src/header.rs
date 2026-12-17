use argon2::{Algorithm, Argon2, Block, Params, Version};
use serde::{Deserialize, Deserializer, Serialize, de};
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

use crate::{
    Error, Id, MasterKey, RecoveryKey, Result, crypto, crypto::FreshNonce, keys::random, random_id,
};

const MAX_HEADER_BYTES: usize = 4096;
const PASSWORD: &[u8] = b"sSync v1 wrap password";
const RECOVERY: &[u8] = b"sSync v1 wrap recovery";

mod fixed_hex {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer, const N: usize>(
        bytes: &[u8; N],
        ser: S,
    ) -> Result<S::Ok, S::Error> {
        ser.serialize_str(&hex::encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>, const N: usize>(
        de: D,
    ) -> Result<[u8; N], D::Error> {
        let mut bytes = [0; N];
        let s = String::deserialize(de)?;
        if s.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(D::Error::custom("expected lowercase hex"));
        }
        hex::decode_to_slice(s, &mut bytes).map_err(D::Error::custom)?;
        Ok(bytes)
    }
}

// Serde's derived struct visitor also accepts positional sequences. Only pass it
// a map, streaming the members so it still sees (and rejects) duplicate keys.
fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    de: D,
) -> std::result::Result<T, D::Error> {
    struct Object<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> std::result::Result<T, A::Error> {
            T::deserialize(de::value::MapAccessDeserializer::new(map))
        }
    }
    de.deserialize_map(Object(std::marker::PhantomData))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Kdf {
    alg: String,
    version: u32,
    m_kib: u32,
    t: u32,
    p: u32,
    #[serde(with = "fixed_hex")]
    salt: [u8; 16],
}

impl Kdf {
    fn fresh() -> Result<Self> {
        Ok(Self {
            alg: "argon2id".into(),
            version: 19,
            m_kib: 65536,
            t: 3,
            p: 1,
            salt: random()?,
        })
    }

    fn params(&self) -> Result<Params> {
        if self.alg != "argon2id"
            || self.version != 19
            || !(16384..=262144).contains(&self.m_kib)
            || !(1..=8).contains(&self.t)
            || !(1..=4).contains(&self.p)
        {
            return Err(Error::InvalidHeader);
        }
        Params::new(self.m_kib, self.t, self.p, Some(32)).map_err(|_| Error::InvalidHeader)
    }

    fn derive(&self, password: &str) -> Result<Zeroizing<[u8; 32]>> {
        let params = self.params()?;
        let mut blocks = Zeroizing::new(Vec::new());
        blocks
            .try_reserve_exact(params.block_count())
            .map_err(|_| Error::Kdf)?;
        blocks.resize_with(params.block_count(), Block::new);
        let mut normalized = Zeroizing::new(String::with_capacity(
            password.nfc().map(char::len_utf8).sum(),
        ));
        normalized.extend(password.nfc());
        let mut key = Zeroizing::new([0; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into_with_memory(
                normalized.as_bytes(),
                &self.salt,
                key.as_mut(),
                &mut **blocks,
            )
            .map_err(|_| Error::Kdf)?;
        Ok(key)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wrap {
    #[serde(with = "fixed_hex")]
    nonce: [u8; 24],
    #[serde(with = "fixed_hex")]
    ct: [u8; 48],
}

impl Wrap {
    fn seal(
        kek: &[u8; 32],
        nonce: FreshNonce,
        master: &MasterKey,
        label: &[u8],
        id: &Id,
    ) -> Result<Self> {
        let (nonce, ct) = crypto::wrap(kek, nonce, &[label, id].concat(), master.as_bytes())?;
        Ok(Self { nonce, ct })
    }

    fn open(&self, kek: &[u8; 32], label: &[u8], id: &Id, wrong_key: Error) -> Result<MasterKey> {
        let bytes = Zeroizing::new(
            crypto::decrypt(kek, &self.nonce, &[label, id].concat(), &self.ct)
                .map_err(|_| wrong_key)?,
        );
        Ok(MasterKey::from_bytes(
            bytes
                .as_slice()
                .try_into()
                .map_err(|_| Error::InvalidHeader)?,
        ))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    format: String,
    version: u32,
    #[serde(with = "fixed_hex")]
    vault_id: Id,
    #[serde(deserialize_with = "object")]
    kdf: Kdf,
    #[serde(deserialize_with = "object")]
    wrap_password: Wrap,
    #[serde(deserialize_with = "object")]
    wrap_recovery: Wrap,
    #[serde(with = "fixed_hex")]
    check: [u8; 32],
}

impl Wire {
    fn compute_check(&self, master: &MasterKey) -> blake3::Hash {
        let mut h = Zeroizing::new(blake3::Hasher::new_keyed(&master.header_key()));
        h.update(&self.vault_id);
        h.update(&self.kdf.m_kib.to_be_bytes());
        h.update(&self.kdf.t.to_be_bytes());
        h.update(&self.kdf.p.to_be_bytes());
        h.update(&self.kdf.salt);
        for wrap in [&self.wrap_password, &self.wrap_recovery] {
            h.update(&wrap.nonce);
            h.update(&wrap.ct);
        }
        h.finalize()
    }
}

/// A validated v1 vault header. Parsing never runs Argon2.
#[derive(Debug, Clone)]
pub struct VaultHeader(Wire);

impl VaultHeader {
    /// Create new vault secrets. Show `RecoveryKey::to_text()` once, then drop it.
    pub fn create(password: &str) -> Result<(Self, MasterKey, RecoveryKey)> {
        let master = MasterKey::generate()?;
        let recovery = RecoveryKey::generate()?;
        let header = Self::build(
            password,
            random_id()?,
            Kdf::fresh()?,
            &master,
            &recovery,
            [FreshNonce::new()?, FreshNonce::new()?],
        )?;
        Ok((header, master, recovery))
    }

    fn build(
        password: &str,
        vault_id: Id,
        kdf: Kdf,
        master: &MasterKey,
        recovery: &RecoveryKey,
        [pw_nonce, rec_nonce]: [FreshNonce; 2],
    ) -> Result<Self> {
        let wrap_password = Wrap::seal(
            &*kdf.derive(password)?,
            pw_nonce,
            master,
            PASSWORD,
            &vault_id,
        )?;
        let wrap_recovery = Wrap::seal(&recovery.kek(), rec_nonce, master, RECOVERY, &vault_id)?;
        let mut wire = Wire {
            format: "ssync-vault".into(),
            version: 1,
            vault_id,
            kdf,
            wrap_password,
            wrap_recovery,
            check: [0; 32],
        };
        wire.check = wire.compute_check(master).into();
        Ok(Self(wire))
    }

    /// Test seam: fixed ids, salt and nonces, with given KDF cost. Not part of the public API.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_fixed(
        password: &str,
        vault_id: Id,
        salt: [u8; 16],
        (m_kib, t, p): (u32, u32, u32),
        master: &MasterKey,
        recovery: &RecoveryKey,
        nonces: [[u8; 24]; 2],
    ) -> Result<Self> {
        let kdf = Kdf {
            alg: "argon2id".into(),
            version: 19,
            m_kib,
            t,
            p,
            salt,
        };
        Self::build(
            password,
            vault_id,
            kdf,
            master,
            recovery,
            nonces.map(FreshNonce::fixed),
        )
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_HEADER_BYTES {
            return Err(Error::InvalidHeader);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidHeader)?;
        let mut json = serde_json::Deserializer::from_str(text);
        let wire: Wire = object(&mut json).map_err(|_| Error::InvalidHeader)?;
        json.end().map_err(|_| Error::InvalidHeader)?;
        if wire.format != "ssync-vault" || wire.version != 1 {
            return Err(Error::InvalidHeader);
        }
        wire.kdf.params()?;
        Ok(Self(wire))
    }

    pub fn to_json(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(&self.0).map_err(|_| Error::InvalidHeader)
    }

    pub fn vault_id(&self) -> &Id {
        &self.0.vault_id
    }

    /// Authenticate a parsed header before refreshing the local copy. No Argon2 or unwrap.
    pub fn verify_with_master_key(&self, master: &MasterKey, expected_vault_id: &Id) -> Result<()> {
        // blake3::Hash's PartialEq checks the MAC in constant time (unlike byte-array equality).
        if self.vault_id() != expected_vault_id || self.0.compute_check(master) != self.0.check {
            return Err(Error::Authentication);
        }
        Ok(())
    }

    pub fn open_with_password(&self, password: &str) -> Result<MasterKey> {
        let master = self.0.wrap_password.open(
            &*self.0.kdf.derive(password)?,
            PASSWORD,
            self.vault_id(),
            Error::WrongPassword,
        )?;
        self.verify_with_master_key(&master, self.vault_id())?;
        Ok(master)
    }

    pub fn open_with_recovery_key(&self, key: &RecoveryKey) -> Result<MasterKey> {
        let master = self.0.wrap_recovery.open(
            &key.kek(),
            RECOVERY,
            self.vault_id(),
            Error::WrongRecoveryKey,
        )?;
        self.verify_with_master_key(&master, self.vault_id())?;
        Ok(master)
    }

    /// Authenticate first, then return a new header for conditional PUT with the old ETag.
    pub fn change_password(&self, old_password: &str, new_password: &str) -> Result<Self> {
        self.rewrap(&self.open_with_password(old_password)?, new_password)
    }

    pub fn reset_password(&self, recovery: &RecoveryKey, new_password: &str) -> Result<Self> {
        self.rewrap(&self.open_with_recovery_key(recovery)?, new_password)
    }

    /// Authenticate with the current password, mint a fresh recovery key, and re-wrap `MK` in
    /// `wrap_recovery` while keeping `kdf` and `wrap_password` unchanged.
    pub fn rotate_recovery_key(&self, password: &str) -> Result<(Self, RecoveryKey)> {
        self.rewrap_recovery(&self.open_with_password(password)?)
    }

    /// Authenticate with the current recovery key, mint a fresh recovery key, and re-wrap `MK` in
    /// `wrap_recovery` while keeping `kdf` and `wrap_password` unchanged.
    pub fn rotate_recovery_key_with_recovery(
        &self,
        recovery: &RecoveryKey,
    ) -> Result<(Self, RecoveryKey)> {
        self.rewrap_recovery(&self.open_with_recovery_key(recovery)?)
    }

    fn rewrap(&self, master: &MasterKey, password: &str) -> Result<Self> {
        self.rewrap_with(master, password, Kdf::fresh()?, FreshNonce::new()?)
    }

    fn rewrap_recovery(&self, master: &MasterKey) -> Result<(Self, RecoveryKey)> {
        let recovery = RecoveryKey::generate()?;
        let next = self.rewrap_recovery_with(master, &recovery, FreshNonce::new()?)?;
        Ok((next, recovery))
    }

    fn rewrap_recovery_with(
        &self,
        master: &MasterKey,
        recovery: &RecoveryKey,
        nonce: FreshNonce,
    ) -> Result<Self> {
        let mut next = self.clone();
        next.0.wrap_recovery = Wrap::seal(
            &recovery.kek(),
            nonce,
            master,
            RECOVERY,
            self.vault_id(),
        )?;
        next.0.check = next.0.compute_check(master).into();
        Ok(next)
    }

    fn rewrap_with(
        &self,
        master: &MasterKey,
        password: &str,
        kdf: Kdf,
        nonce: FreshNonce,
    ) -> Result<Self> {
        let mut next = self.clone();
        next.0.wrap_password = Wrap::seal(
            &*kdf.derive(password)?,
            nonce,
            master,
            PASSWORD,
            self.vault_id(),
        )?;
        next.0.kdf = kdf;
        next.0.check = next.0.compute_check(master).into();
        Ok(next)
    }
}

#[cfg(test)]
#[path = "../tests/oracle/known_answers.rs"]
mod known_answers;

#[cfg(test)]
mod tests {
    use super::*;

    const PW: &str = "pw \u{e9}";

    fn cheap(salt: u8) -> Kdf {
        Kdf {
            alg: "argon2id".into(),
            version: 19,
            m_kib: 16384,
            t: 1,
            p: 1,
            salt: [salt; 16],
        }
    }

    fn fixture() -> (VaultHeader, MasterKey, RecoveryKey) {
        let mk = MasterKey::from_bytes(&[1; 32]);
        let rk = RecoveryKey::from_bytes(&[2; 32]);
        let h = VaultHeader::create_fixed(
            PW,
            [3; 16],
            [4; 16],
            (16384, 1, 1),
            &mk,
            &rk,
            [[5; 24], [6; 24]],
        )
        .unwrap();
        (h, mk, rk)
    }

    fn reparse(h: &VaultHeader, edit: impl FnOnce(&mut serde_json::Value)) -> VaultHeader {
        let mut v: serde_json::Value = serde_json::from_slice(&h.to_json().unwrap()).unwrap();
        edit(&mut v);
        VaultHeader::from_json(&serde_json::to_vec(&v).unwrap()).unwrap()
    }

    fn flip_hex(v: &mut serde_json::Value, i: usize) {
        let mut b = hex::decode(v.as_str().unwrap()).unwrap();
        let i = i % b.len();
        b[i] ^= 1;
        *v = hex::encode(b).into();
    }

    #[test]
    fn opens_with_password_nfd_and_recovery() {
        let (h, mk, rk) = fixture();
        assert_eq!(h.open_with_password(PW).unwrap().as_bytes(), mk.as_bytes());
        assert_eq!(
            h.open_with_password("pw e\u{301}").unwrap().as_bytes(),
            mk.as_bytes()
        );
        assert_eq!(
            h.open_with_recovery_key(&rk).unwrap().as_bytes(),
            mk.as_bytes()
        );
        assert_eq!(
            h.open_with_password("pw e").unwrap_err(),
            Error::WrongPassword
        );
        assert_eq!(
            h.open_with_password("pw \u{e9} ").unwrap_err(),
            Error::WrongPassword
        );
        assert_eq!(h.open_with_password("").unwrap_err(), Error::WrongPassword);
        let wrong = RecoveryKey::from_bytes(&[9; 32]);
        assert_eq!(
            h.open_with_recovery_key(&wrong).unwrap_err(),
            Error::WrongRecoveryKey
        );
    }

    #[test]
    fn every_wrap_byte_is_authenticated() {
        let (h, _mk, rk) = fixture();
        for i in 0..48 {
            let t = reparse(&h, |v| flip_hex(&mut v["wrap_recovery"]["ct"], i));
            assert_eq!(
                t.open_with_recovery_key(&rk).unwrap_err(),
                Error::WrongRecoveryKey
            );
        }
        for i in 0..24 {
            let t = reparse(&h, |v| flip_hex(&mut v["wrap_recovery"]["nonce"], i));
            assert_eq!(
                t.open_with_recovery_key(&rk).unwrap_err(),
                Error::WrongRecoveryKey
            );
        }
        for i in 0..16 {
            let t = reparse(&h, |v| flip_hex(&mut v["vault_id"], i));
            assert_eq!(
                t.open_with_recovery_key(&rk).unwrap_err(),
                Error::WrongRecoveryKey
            );
        }
        // Password wrap: a sample of positions (each costs one Argon2 run).
        for i in [0, 31, 32, 47] {
            let t = reparse(&h, |v| flip_hex(&mut v["wrap_password"]["ct"], i));
            assert_eq!(t.open_with_password(PW).unwrap_err(), Error::WrongPassword);
        }
        for edit in [
            |v: &mut serde_json::Value| flip_hex(&mut v["wrap_password"]["nonce"], 7),
            |v: &mut serde_json::Value| flip_hex(&mut v["vault_id"], 0),
            |v: &mut serde_json::Value| flip_hex(&mut v["kdf"]["salt"], 3),
            |v: &mut serde_json::Value| v["kdf"]["t"] = 2.into(),
        ] {
            assert_eq!(
                reparse(&h, edit).open_with_password(PW).unwrap_err(),
                Error::WrongPassword
            );
        }
        // Swapping the two wraps fails: different AAD labels and keys.
        let t = reparse(&h, |v| {
            let p = v["wrap_password"].clone();
            v["wrap_password"] = v["wrap_recovery"].clone();
            v["wrap_recovery"] = p;
        });
        assert_eq!(
            t.open_with_recovery_key(&rk).unwrap_err(),
            Error::WrongRecoveryKey
        );
    }

    #[test]
    fn recovery_wrap_from_another_vault_is_detected_by_password_holder() {
        let (h, mk, rk) = fixture();
        let other = VaultHeader::create("other").unwrap().0;
        let swapped = reparse(&h, |v| {
            v["wrap_recovery"] = serde_json::to_value(other.0.wrap_recovery).unwrap();
        });
        assert_eq!(
            swapped.open_with_password(PW).unwrap_err(),
            Error::Authentication
        );
        assert_eq!(
            swapped.open_with_recovery_key(&rk).unwrap_err(),
            Error::WrongRecoveryKey
        );
        assert_eq!(
            swapped.verify_with_master_key(&mk, h.vault_id()),
            Err(Error::Authentication)
        );
    }

    #[test]
    fn recovery_holder_detects_altered_password_wrap_and_kdf() {
        let (h, mk, rk) = fixture();
        for edit in [
            |v: &mut serde_json::Value| v["kdf"]["m_kib"] = 16385.into(),
            |v: &mut serde_json::Value| v["kdf"]["t"] = 2.into(),
            |v: &mut serde_json::Value| v["kdf"]["p"] = 2.into(),
            |v: &mut serde_json::Value| flip_hex(&mut v["kdf"]["salt"], 3),
            |v: &mut serde_json::Value| flip_hex(&mut v["wrap_password"]["ct"], 2),
            |v: &mut serde_json::Value| flip_hex(&mut v["wrap_password"]["nonce"], 1),
        ] {
            let altered = reparse(&h, edit);
            assert_eq!(
                altered.open_with_recovery_key(&rk).unwrap_err(),
                Error::Authentication
            );
            assert_eq!(
                altered.open_with_password(PW).unwrap_err(),
                Error::WrongPassword
            );
            assert_eq!(
                altered.verify_with_master_key(&mk, h.vault_id()),
                Err(Error::Authentication)
            );
        }
        let altered = reparse(&h, |v| flip_hex(&mut v["check"], 31));
        assert_eq!(
            altered.open_with_password(PW).unwrap_err(),
            Error::Authentication
        );
        assert_eq!(
            altered.open_with_recovery_key(&rk).unwrap_err(),
            Error::Authentication
        );
        assert_eq!(
            h.verify_with_master_key(&mk, &[0; 16]),
            Err(Error::Authentication)
        );
        assert_eq!(
            h.verify_with_master_key(&MasterKey::from_bytes(&[42; 32]), h.vault_id()),
            Err(Error::Authentication)
        );
        assert_eq!(h.verify_with_master_key(&mk, h.vault_id()), Ok(()));
    }

    #[test]
    fn rewrap_uses_new_salt_and_nonce_and_keeps_recovery() {
        let (h, mk, rk) = fixture();
        let next = h
            .rewrap_with(&mk, "new", cheap(7), FreshNonce::fixed([8; 24]))
            .unwrap();
        assert_eq!(next.0.kdf.salt, [7; 16]);
        assert_eq!(next.0.wrap_password.nonce, [8; 24]);
        assert_eq!(next.0.wrap_recovery.ct, h.0.wrap_recovery.ct);
        assert_eq!(next.vault_id(), h.vault_id());
        assert_eq!(
            next.open_with_password("new").unwrap().as_bytes(),
            mk.as_bytes()
        );
        assert_eq!(
            next.open_with_password(PW).unwrap_err(),
            Error::WrongPassword
        );
        assert_eq!(
            next.open_with_recovery_key(&rk).unwrap().as_bytes(),
            mk.as_bytes()
        );
        // Survives JSON.
        let again = VaultHeader::from_json(&next.to_json().unwrap()).unwrap();
        assert_eq!(
            again.open_with_password("new").unwrap().as_bytes(),
            mk.as_bytes()
        );
    }

    #[test]
    fn change_password_requires_old_password_without_rewrapping() {
        let (h, _, rk) = fixture();
        assert_eq!(
            h.change_password("wrong", "new").unwrap_err(),
            Error::WrongPassword
        );
        let wrong = RecoveryKey::from_bytes(&[9; 32]);
        assert_eq!(
            h.reset_password(&wrong, "new").unwrap_err(),
            Error::WrongRecoveryKey
        );
        let _ = rk;
    }

    #[test]
    fn rotate_recovery_key_invalidates_old_key_and_preserves_password() {
        let (h, mk, rk) = fixture();
        assert_eq!(
            h.rotate_recovery_key("wrong").unwrap_err(),
            Error::WrongPassword
        );
        let wrong = RecoveryKey::from_bytes(&[9; 32]);
        assert_eq!(
            h.rotate_recovery_key_with_recovery(&wrong).unwrap_err(),
            Error::WrongRecoveryKey
        );

        let (next, rk2) = h.rotate_recovery_key(PW).unwrap();
        assert_eq!(next.vault_id(), h.vault_id());
        assert_eq!(next.0.kdf.salt, h.0.kdf.salt);
        assert_eq!(next.0.wrap_password.nonce, h.0.wrap_password.nonce);
        assert_eq!(next.0.wrap_password.ct, h.0.wrap_password.ct);
        assert_ne!(next.0.wrap_recovery.ct, h.0.wrap_recovery.ct);
        assert_eq!(next.verify_with_master_key(&mk, h.vault_id()), Ok(()));
        assert_eq!(
            next.open_with_password(PW).unwrap().as_bytes(),
            mk.as_bytes()
        );
        assert_eq!(
            next.open_with_recovery_key(&rk).unwrap_err(),
            Error::WrongRecoveryKey
        );
        assert_eq!(
            next.open_with_recovery_key(&rk2).unwrap().as_bytes(),
            mk.as_bytes()
        );

        let (next2, rk3) = next.rotate_recovery_key_with_recovery(&rk2).unwrap();
        assert_eq!(
            next2.open_with_recovery_key(&rk2).unwrap_err(),
            Error::WrongRecoveryKey
        );
        assert_eq!(
            next2.open_with_recovery_key(&rk3).unwrap().as_bytes(),
            mk.as_bytes()
        );
        let again = VaultHeader::from_json(&next2.to_json().unwrap()).unwrap();
        assert_eq!(
            again.open_with_password(PW).unwrap().as_bytes(),
            mk.as_bytes()
        );
        assert_eq!(
            again.open_with_recovery_key(&rk3).unwrap().as_bytes(),
            mk.as_bytes()
        );
    }
}
