use crate::{BlobId, MAX_MISSING_IDS};
use serde::{
    Deserializer,
    de::{Error, IgnoredAny, SeqAccess, Visitor},
};
use std::fmt;

/// Shared wire grammar for the missing request and its answer. None means the
/// array overflowed, not that it was malformed. Finish checking JSON syntax
/// without allocating strings or vector entries for the overflow.
#[doc(hidden)]
pub fn deserialize_id_list<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<BlobId>>, D::Error> {
    struct Ids;
    impl<'de> Visitor<'de> for Ids {
        type Value = Option<Vec<BlobId>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("array of blob ids")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut ids = Vec::new();
            while ids.len() < MAX_MISSING_IDS {
                let Some(name) = seq.next_element::<String>()? else {
                    return Ok(Some(ids));
                };
                let mut id = [0; 32];
                if name.bytes().any(|b| b.is_ascii_uppercase())
                    || hex::decode_to_slice(name, &mut id).is_err()
                {
                    return Err(Error::custom("invalid blob id"));
                }
                ids.push(id);
            }
            let mut overflow = false;
            while seq.next_element::<IgnoredAny>()?.is_some() {
                overflow = true;
            }
            Ok((!overflow).then_some(ids))
        }
    }
    d.deserialize_seq(Ids)
}
