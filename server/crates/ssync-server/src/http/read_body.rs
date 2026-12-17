//! Bounded, lossless storage for a read request, including one paused on
//! its last byte. Independent blocks need no compressor while awaiting I/O.
use super::*;
use futures_util::StreamExt;
use miniz_oxide::{deflate::compress_to_vec, inflate::decompress_to_vec_with_limit};

const BLOCK: usize = 32 << 10;
enum Block {
    Plain(Box<[u8]>),
    Packed(Box<[u8]>),
}
pub(super) struct ReadBody {
    blocks: Vec<Block>,
    last: Vec<u8>,
    len: usize,
}
impl ReadBody {
    pub(super) async fn receive(body: Body, len: usize) -> Result<Self> {
        let mut blocks = Vec::with_capacity(len / BLOCK);
        let mut last = Vec::with_capacity(len.min(BLOCK));
        let mut received = 0;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| Error::Bad("Incomplete body"))?;
            if chunk.len() > len - received {
                return Err(Error::TooLarge);
            }
            received += chunk.len();
            let mut bytes = chunk.as_ref();
            while !bytes.is_empty() {
                let n = bytes.len().min(BLOCK - last.len());
                last.extend_from_slice(&bytes[..n]);
                bytes = &bytes[n..];
                if last.len() == BLOCK {
                    let packed = compress_to_vec(&last, 1);
                    blocks.push(if packed.len() < BLOCK {
                        Block::Packed(packed.into_boxed_slice())
                    } else {
                        Block::Plain(last.as_slice().into())
                    });
                    last.clear();
                }
            }
        }
        if received != len {
            return Err(Error::Bad("Incomplete body"));
        }
        Ok(Self { blocks, last, len })
    }

    // Materialized only after parser admission, never in a paused upload.
    pub(super) fn into_bytes(self) -> Result<Vec<u8>> {
        if self.blocks.is_empty() {
            return Ok(self.last);
        }
        let mut bytes = Vec::with_capacity(self.len);
        for block in self.blocks {
            match block {
                Block::Plain(b) => bytes.extend_from_slice(&b),
                Block::Packed(b) => bytes
                    .extend(decompress_to_vec_with_limit(&b, BLOCK).map_err(|_| Error::Internal)?),
            }
        }
        bytes.extend(self.last);
        Ok(bytes)
    }
}
