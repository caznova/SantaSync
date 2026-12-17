//! FileInfo uses prost's normal derive and codecs, except when replacing a bytes field.
//! A second occurrence must not make Vec::reserve release the previous FK unwiped.
use super::FileInfo;
use bytes::{Buf, BufMut};
use prost::encoding::{DecodeContext, WireType};
pub(super) use prost::{DecodeError, alloc, bytes};

// Keep derive-generated wire handling, but intercept Message::clear: the derived
// Vec<Vec<u8>>::clear would free the inner key allocations without wiping them.
pub(super) trait MessageCodec {
    fn encode_raw(&self, buf: &mut impl BufMut);
    fn encoded_len(&self) -> usize;
    fn merge_field(
        &mut self,
        tag: u32,
        ty: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<(), DecodeError>;
    fn clear(&mut self);
}
pub(super) use MessageCodec as Message;

impl prost::Message for FileInfo {
    fn encode_raw(&self, buf: &mut impl BufMut) {
        MessageCodec::encode_raw(self, buf);
    }
    fn encoded_len(&self) -> usize {
        MessageCodec::encoded_len(self)
    }
    fn merge_field(
        &mut self,
        tag: u32,
        ty: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<(), DecodeError> {
        MessageCodec::merge_field(self, tag, ty, buf, ctx)
    }
    fn clear(&mut self) {
        self.wipe_keys();
        MessageCodec::clear(self);
    }
}

pub(super) mod encoding {
    pub use prost::encoding::{DecodeContext, message, skip_field, uint32, uint64, wire_type};

    pub mod bytes {
        pub use prost::encoding::bytes::{
            encode, encode_repeated, encoded_len, encoded_len_repeated,
        };
        use prost::{
            DecodeError,
            bytes::{Buf, BufMut},
            encoding::{DecodeContext, WireType, check_wire_type},
        };
        use zeroize::Zeroizing;

        pub fn merge_repeated(
            wire: WireType,
            values: &mut Vec<Vec<u8>>,
            buf: &mut impl Buf,
            ctx: DecodeContext,
        ) -> Result<(), DecodeError> {
            let mut value = Vec::new();
            merge(wire, &mut value, buf, ctx)?;
            values.push(value);
            Ok(())
        }

        pub fn merge(
            wire: WireType,
            value: &mut Vec<u8>,
            buf: &mut impl Buf,
            _ctx: DecodeContext,
        ) -> Result<(), DecodeError> {
            check_wire_type(WireType::LengthDelimited, wire)?;
            let len = prost::decode_length_delimiter(&mut *buf)?;
            if len > buf.remaining() {
                // prost 0.14 does not expose DecodeErrorKind::BufferUnderflow.
                #[expect(deprecated)]
                return Err(DecodeError::new("buffer underflow"));
            }
            // Only replace a field once its whole value is available. Wipe and release
            // the old allocation before put can grow the Vec and free it unwiped.
            drop(Zeroizing::new(std::mem::take(value)));
            // Vec's BufMut::put reserves the full length and copies the chunks directly.
            // prost's bytes::merge calls copy_to_bytes, which allocates for borrowed slices.
            value.put(buf.take(len));
            Ok(())
        }
    }
}
