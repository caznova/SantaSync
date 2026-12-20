//! Reader for the derived pack index, format `ssync-pack-index 2`.
//!
//! The file is a header line followed by append-only blocks. A block is up to
//! [`BLOCK_ROWS`] rows in pack order (ascending segment, then offset), closed
//! by a `checksum <BLAKE3 of the block's row bytes>` line. Publication appends
//! one block per fence, so steady-state index work is proportional to the
//! records appended, never to the store size. A full rewrite happens only on
//! the first fence after startup, when the previous process may have left a
//! stale, torn or older-format file behind.
//!
//! Rows are derived from pack bytes and never authority over them. The reader
//! holds one block at a time and reports a torn or corrupt block as an error
//! rather than silently truncating it; rows before it remain usable.
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
};

use anyhow::Context;

use super::{Id, Location, MICRO_BLOB};

pub(crate) const HEADER: &[u8] = b"ssync-pack-index 2\n";
/// Rows per block; bounds the reader's memory and the writer's checksum span.
pub(crate) const BLOCK_ROWS: usize = 1024;
const LINE_CAP: usize = 4096;

pub(crate) struct IndexScan {
    reader: BufReader<File>,
    rows: VecDeque<(Id, Location)>,
    verified_bytes: u64,
    verified_blocks: u64,
}

fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> anyhow::Result<usize> {
    line.clear();
    let n = reader
        .take(LINE_CAP as u64)
        .read_until(b'\n', line)
        .map_err(io::Error::other)?;
    anyhow::ensure!(n <= LINE_CAP, "oversized pack index line");
    anyhow::ensure!(
        n == 0 || line.last() == Some(&b'\n'),
        "pack index line is torn"
    );
    Ok(n)
}

fn parse_row(line: &[u8]) -> anyhow::Result<(Id, Location)> {
    let text = std::str::from_utf8(line)?;
    let mut fields = text.split_whitespace();
    let id = fields.next().context("pack index row without id")?.trim();
    anyhow::ensure!(id.len() == 64 && id.is_ascii(), "invalid pack index id");
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(id, &mut bytes).context("invalid pack index id hex")?;
    let segment = fields.next().context("pack index row without segment")?;
    let offset = fields.next().context("pack index row without offset")?;
    let length = fields.next().context("pack index row without length")?;
    anyhow::ensure!(fields.next().is_none(), "pack index row has extra fields");
    let location = Location {
        segment: segment.parse()?,
        offset: offset.parse()?,
        length: length.parse()?,
    };
    anyhow::ensure!(
        (1..MICRO_BLOB).contains(&location.length) && location.offset >= super::HEADER as u64,
        "invalid pack index location"
    );
    Ok((bytes, location))
}

impl IndexScan {
    /// Start at the header of a complete index file.
    pub(crate) fn new(mut file: File) -> anyhow::Result<Self> {
        file.rewind()?;
        let mut reader = BufReader::with_capacity(16 * 1024, file);
        let mut line = Vec::new();
        read_line(&mut reader, &mut line)?;
        anyhow::ensure!(line == HEADER, "unsupported pack index header");
        Ok(Self {
            reader,
            rows: VecDeque::new(),
            verified_bytes: HEADER.len() as u64,
            verified_blocks: 0,
        })
    }

    /// Start at a block boundary: the position a previous writer stopped at.
    pub(crate) fn at_block_boundary(mut file: File, offset: u64) -> anyhow::Result<Self> {
        file.seek(SeekFrom::Start(offset))?;
        Ok(Self {
            reader: BufReader::with_capacity(16 * 1024, file),
            rows: VecDeque::new(),
            verified_bytes: offset,
            verified_blocks: 0,
        })
    }

    /// Verified `(byte_length, block_count)` consumed so far.
    pub(crate) fn verified_progress(&self) -> (u64, u64) {
        (self.verified_bytes, self.verified_blocks)
    }

    /// Next row in pack order. `Ok(None)` only after a complete block at EOF.
    pub(crate) fn next(&mut self) -> anyhow::Result<Option<(Id, Location)>> {
        loop {
            if let Some(row) = self.rows.pop_front() {
                return Ok(Some(row));
            }
            if !self.load_block()? {
                return Ok(None);
            }
        }
    }

    /// Read one block: rows until its checksum line, verified before any row
    /// of the block is handed out. Returns `false` at a clean EOF.
    fn load_block(&mut self) -> anyhow::Result<bool> {
        let mut block = Vec::new();
        let mut line = Vec::new();
        loop {
            let n = read_line(&mut self.reader, &mut line)?;
            if n == 0 {
                anyhow::ensure!(
                    block.is_empty(),
                    "pack index ends inside a block (torn tail)"
                );
                return Ok(false);
            }
            if let Some(digest) = line.strip_prefix(b"checksum ") {
                anyhow::ensure!(!self.rows.is_empty(), "empty pack index block");
                let digest = std::str::from_utf8(digest)?.trim();
                anyhow::ensure!(digest.len() == 64, "invalid pack index checksum");
                anyhow::ensure!(
                    blake3::hash(&block).to_hex().as_str() == digest,
                    "pack index block checksum mismatch"
                );
                self.verified_bytes += (block.len() + n) as u64;
                self.verified_blocks += 1;
                return Ok(true);
            }
            anyhow::ensure!(self.rows.len() < BLOCK_ROWS, "oversized pack index block");
            let row = parse_row(&line)?;
            block.extend_from_slice(&line);
            self.rows.push_back(row);
        }
    }
}
