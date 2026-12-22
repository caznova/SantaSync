//! Self-contained ISO/IEC 18004 Byte-mode QR Code encoder.
//!
//! Versions 1..=10 at ECC level L/M with Reed-Solomon GF(256) error
//! correction, all eight data mask patterns with standard penalty selection,
//! format and version information. No external dependencies.
#![forbid(unsafe_code)]

use crate::{Result, SsyncError};

/// A rendered pairing QR code: raw modules plus clean SVG and terminal art.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrCodeData {
    pub uri: String,
    pub pairing_id: String,
    pub pairing_code: String,
    pub expires_at_ms: i64,
    pub role: String,
    pub width: u32,
    pub modules: Vec<bool>,
    pub svg: String,
    pub terminal: String,
}

impl QrCodeData {
    pub fn new(
        uri: String,
        pairing_id: String,
        pairing_code: String,
        expires_at_ms: i64,
        role: String,
    ) -> Result<Self> {
        let (width, modules) = encode(uri.as_bytes(), Ecl::M)?;
        let svg = render_svg(width, &modules);
        let terminal = render_terminal(width, &modules);
        Ok(Self {
            uri,
            pairing_id,
            pairing_code,
            expires_at_ms,
            role,
            width,
            modules,
            svg,
            terminal,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ecl {
    L,
    M,
}

impl Ecl {
    fn bits(self) -> u8 {
        match self {
            Ecl::L => 0b01,
            Ecl::M => 0b00,
        }
    }
}

/// (ec codewords per block, group-1 blocks, group-1 data, group-2 blocks, group-2 data).
#[derive(Clone, Copy)]
struct Ecc(u8, u8, u8, u8, u8);

const ECC: [[Ecc; 10]; 2] = [
    // L (version 1..=10)
    [
        Ecc(7, 1, 19, 0, 0),
        Ecc(10, 1, 34, 0, 0),
        Ecc(15, 1, 55, 0, 0),
        Ecc(20, 1, 80, 0, 0),
        Ecc(26, 1, 108, 0, 0),
        Ecc(18, 2, 68, 0, 0),
        Ecc(20, 2, 78, 0, 0),
        Ecc(24, 2, 97, 0, 0),
        Ecc(30, 2, 116, 0, 0),
        Ecc(18, 2, 68, 2, 69),
    ],
    // M (version 1..=10)
    [
        Ecc(10, 1, 16, 0, 0),
        Ecc(16, 1, 28, 0, 0),
        Ecc(26, 1, 44, 0, 0),
        Ecc(18, 2, 32, 0, 0),
        Ecc(24, 2, 43, 0, 0),
        Ecc(16, 4, 27, 0, 0),
        Ecc(18, 4, 31, 0, 0),
        Ecc(22, 2, 38, 2, 39),
        Ecc(22, 3, 36, 2, 37),
        Ecc(26, 4, 43, 1, 44),
    ],
];

impl Ecc {
    fn data_cw(self) -> usize {
        self.1 as usize * self.2 as usize + self.3 as usize * self.4 as usize
    }
}

#[cfg(test)]
fn spec(version: usize, ecl: Ecl) -> Ecc {
    let e = &ECC[match ecl {
        Ecl::L => 0,
        Ecl::M => 1,
    }][version - 1];
    Ecc(e.0, e.1, e.2, e.3, e.4)
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        a = if a & 0x80 != 0 {
            (a << 1) ^ 0x1D
        } else {
            a << 1
        };
        b >>= 1;
    }
    p
}

fn generator(n: usize) -> Vec<u8> {
    let mut g = vec![1u8];
    let mut root = 1u8;
    for _ in 0..n {
        let mut next = vec![0u8; g.len() + 1];
        for (j, &c) in g.iter().enumerate() {
            next[j] ^= c;
            next[j + 1] ^= gf_mul(c, root);
        }
        g = next;
        root = gf_mul(root, 2);
    }
    g
}

fn rs_ec(data: &[u8], n: usize) -> Vec<u8> {
    let g = generator(n);
    let mut rem = vec![0u8; n];
    for &b in data {
        let factor = b ^ rem[0];
        rem.rotate_left(1);
        rem[n - 1] = 0;
        for i in 0..n {
            rem[i] ^= gf_mul(g[i + 1], factor);
        }
    }
    rem
}

fn alignment_centers(version: usize) -> &'static [usize] {
    const C: [&[usize]; 10] = [
        &[],
        &[6, 18],
        &[6, 22],
        &[6, 26],
        &[6, 30],
        &[6, 34],
        &[6, 22, 38],
        &[6, 24, 42],
        &[6, 26, 46],
        &[6, 28, 50],
    ];
    C[version - 1]
}

/// Encode `data` in Byte mode at the smallest Version 1..=10 that fits.
/// Returns `(width, modules)` with `modules[y * width + x]`.
pub fn encode(data: &[u8], ecl: Ecl) -> Result<(u32, Vec<bool>)> {
    let row = match ecl {
        Ecl::L => 0,
        Ecl::M => 1,
    };
    let mut chosen = None;
    for version in 1..=10usize {
        let e = &ECC[row][version - 1];
        let cc = if version >= 10 { 16 } else { 8 };
        let need_bits = 4 + cc + 8 * data.len();
        if need_bits <= e.data_cw() * 8 {
            chosen = Some((version, Ecc(e.0, e.1, e.2, e.3, e.4)));
            break;
        }
    }
    let Some((version, ecc)) = chosen else {
        return Err(SsyncError::InvalidArgument(
            "qr payload exceeds Version 10 capacity".into(),
        ));
    };
    let size = 17 + 4 * version;

    // Bitstream: mode, count, data, terminator, pad bytes.
    let mut bits: Vec<bool> = Vec::with_capacity(ecc.data_cw() * 8);
    let push = |bits: &mut Vec<bool>, value: u32, len: usize| {
        for i in (0..len).rev() {
            bits.push((value >> i) & 1 != 0);
        }
    };
    push(&mut bits, 0b0100, 4);
    push(
        &mut bits,
        data.len() as u32,
        if version >= 10 { 16 } else { 8 },
    );
    for &b in data {
        push(&mut bits, b as u32, 8);
    }
    let capacity = ecc.data_cw() * 8;
    let terminator = (capacity - bits.len()).min(4);
    push(&mut bits, 0, terminator);
    while !bits.len().is_multiple_of(8) {
        bits.push(false);
    }
    let mut words: Vec<u8> = bits
        .chunks(8)
        .map(|c| c.iter().fold(0u8, |a, &b| (a << 1) | u8::from(b)))
        .collect();
    let pad = [0xECu8, 0x11];
    let mut i = 0;
    while words.len() < ecc.data_cw() {
        words.push(pad[i % 2]);
        i += 1;
    }

    // Split into blocks, Reed-Solomon each, interleave data then EC codewords.
    let mut data_blocks: Vec<Vec<u8>> = Vec::new();
    let mut ec_blocks: Vec<Vec<u8>> = Vec::new();
    let mut at = 0;
    for (count, len) in [
        (ecc.1 as usize, ecc.2 as usize),
        (ecc.3 as usize, ecc.4 as usize),
    ] {
        for _ in 0..count {
            let block = words[at..at + len].to_vec();
            at += len;
            ec_blocks.push(rs_ec(&block, ecc.0 as usize));
            data_blocks.push(block);
        }
    }
    let mut cw: Vec<u8> = Vec::with_capacity(words.len() + data_blocks.len() * ecc.0 as usize);
    for i in 0..data_blocks.iter().map(Vec::len).max().unwrap_or(0) {
        for b in &data_blocks {
            if i < b.len() {
                cw.push(b[i]);
            }
        }
    }
    for i in 0..ecc.0 as usize {
        for b in &ec_blocks {
            cw.push(b[i]);
        }
    }

    // Function patterns.
    let mut m: Vec<Option<bool>> = vec![None; size * size];
    let set = |m: &mut Vec<Option<bool>>, r: isize, c: isize, v: bool| {
        if r >= 0 && c >= 0 && (r as usize) < size && (c as usize) < size {
            m[r as usize * size + c as usize] = Some(v);
        }
    };
    for (fr, fc) in [(0isize, 0isize), (size as isize - 7, 0), (0, size as isize - 7)] {
        for dr in -1isize..=7 {
            for dc in -1isize..=7 {
                let dist = dr.abs_diff(3).max(dc.abs_diff(3)) as isize;
                let dark = dist <= 1 || dist == 3;
                set(&mut m, fr + dr, fc + dc, dark);
            }
        }
    }
    for i in 0..size {
        if m[6 * size + i].is_none() {
            m[6 * size + i] = Some(i % 2 == 0);
        }
        if m[i * size + 6].is_none() {
            m[i * size + 6] = Some(i % 2 == 0);
        }
    }
    let centers = alignment_centers(version);
    for &ar in centers {
        for &ac in centers {
            let overlaps = (ar <= 8 && ac <= 8)
                || (ar <= 8 && ac + 8 >= size)
                || (ar + 8 >= size && ac <= 8);
            if overlaps {
                continue;
            }
            for dr in -2isize..=2 {
                for dc in -2isize..=2 {
                    let dark = dr.abs().max(dc.abs()) != 1;
                    set(&mut m, ar as isize + dr, ac as isize + dc, dark);
                }
            }
        }
    }
    // Dark module + format information areas (written after masking).
    m[(size - 8) * size + 8] = Some(true);
    for i in 0..=8 {
        if m[8 * size + i].is_none() {
            m[8 * size + i] = Some(false);
        }
        if m[i * size + 8].is_none() {
            m[i * size + 8] = Some(false);
        }
    }
    for i in 0..8 {
        if m[8 * size + size - 1 - i].is_none() {
            m[8 * size + size - 1 - i] = Some(false);
        }
        if m[(size - 1 - i) * size + 8].is_none() {
            m[(size - 1 - i) * size + 8] = Some(false);
        }
    }
    if version >= 7 {
        for i in 0..18 {
            let (r, c) = (i / 3, size - 11 + i % 3);
            m[r * size + c] = Some(false);
            m[c * size + r] = Some(false);
        }
    }

    // Data placement (zigzag from bottom-right, column 6 skipped).
    let total_bits = cw.len() * 8;
    let mut placed: Vec<Option<bool>> = m.clone();
    {
        let mut idx = 0usize;
        let mut col = size as isize - 1;
        let mut upward = true;
        while col > 0 {
            if col == 6 {
                col -= 1;
            }
            for i in 0..size {
                let row = if upward { size - 1 - i } else { i };
                for c in [col, col - 1] {
                    if placed[row * size + c as usize].is_none() {
                        let bit = if idx < total_bits {
                            (cw[idx / 8] >> (7 - idx % 8)) & 1 != 0
                        } else {
                            false
                        };
                        placed[row * size + c as usize] = Some(bit);
                        idx += 1;
                    }
                }
            }
            upward = !upward;
            col -= 2;
        }
    }

    // Mask selection by standard penalty rules.
    let mut best: Option<(u64, Vec<Option<bool>>)> = None;
    for mask in 0..8u8 {
        let mut cand = placed.clone();
        for r in 0..size {
            for c in 0..size {
                if m[r * size + c].is_none() && mask_bit(mask, r, c) {
                    cand[r * size + c] = cand[r * size + c].map(|b| !b);
                }
            }
        }
        write_format(&mut cand, size, ecl, mask, version);
        let penalty = penalty(&cand, size);
        if best.as_ref().is_none_or(|(p, _)| penalty < *p) {
            best = Some((penalty, cand));
        }
    }
    let modules = best
        .expect("eight masks")
        .1
        .into_iter()
        .map(|b| b.unwrap_or(false))
        .collect();
    Ok((size as u32, modules))
}

fn mask_bit(mask: u8, r: usize, c: usize) -> bool {
    let (x, y) = (c, r);
    match mask {
        0 => (x + y) % 2 == 0,
        1 => y % 2 == 0,
        2 => x % 3 == 0,
        3 => (x + y) % 3 == 0,
        4 => (y / 2 + x / 3) % 2 == 0,
        5 => (x * y) % 2 + (x * y) % 3 == 0,
        6 => ((x * y) % 2 + (x * y) % 3) % 2 == 0,
        _ => ((x + y) % 2 + (x * y) % 3) % 2 == 0,
    }
}

fn format_bits(ecl: Ecl, mask: u8) -> u16 {
    let data = ((ecl.bits() as u16) << 3) | mask as u16;
    let mut rem = (data as u32) << 10;
    for i in (0..5).rev() {
        if rem & (1 << (i + 10)) != 0 {
            rem ^= 0x537 << i;
        }
    }
    ((data << 10) | rem as u16) ^ 0x5412
}

fn write_format(m: &mut [Option<bool>], size: usize, ecl: Ecl, mask: u8, version: usize) {
    let fmt = format_bits(ecl, mask);
    let bit = |i: usize| (fmt >> i) & 1 != 0;
    for i in 0..=5 {
        m[8 * size + i] = Some(bit(i));
    }
    m[8 * size + 7] = Some(bit(6));
    m[8 * size + 8] = Some(bit(7));
    m[7 * size + 8] = Some(bit(8));
    for i in 9..=14 {
        m[(14 - i) * size + 8] = Some(bit(i));
    }
    for i in 0..=6 {
        m[(size - 1 - i) * size + 8] = Some(bit(i));
    }
    for i in 7..=14 {
        m[8 * size + size - 15 + i] = Some(bit(i));
    }
    m[(size - 8) * size + 8] = Some(true);
    if version >= 7 {
        let mut v = (version as u32) << 12;
        for i in (0..6).rev() {
            if v & (1 << (i + 12)) != 0 {
                v ^= 0x1F25 << i;
            }
        }
        let v = (version as u32) << 12 | v;
        for i in 0..18 {
            let b = (v >> i) & 1 != 0;
            let (r, c) = (i / 3, size - 11 + i % 3);
            m[r * size + c] = Some(b);
            m[c * size + r] = Some(b);
        }
    }
}

fn penalty(m: &[Option<bool>], size: usize) -> u64 {
    let at = |r: usize, c: usize| m[r * size + c].unwrap_or(false);
    let mut score = 0u64;
    // Rule 1: runs of five or more same-colored modules.
    for line in 0..size {
        for axis in 0..2 {
            let (mut run, mut prev) = (0u32, false);
            for i in 0..size {
                let v = if axis == 0 { at(line, i) } else { at(i, line) };
                if i == 0 || v == prev {
                    run += 1;
                } else {
                    if run >= 5 {
                        score += 3 + (run - 5) as u64;
                    }
                    run = 1;
                }
                prev = v;
            }
            if run >= 5 {
                score += 3 + (run - 5) as u64;
            }
        }
    }
    // Rule 2: 2x2 blocks of one color.
    for r in 0..size - 1 {
        for c in 0..size - 1 {
            let v = at(r, c);
            if at(r, c + 1) == v && at(r + 1, c) == v && at(r + 1, c + 1) == v {
                score += 3;
            }
        }
    }
    // Rule 3: 1:1:3:1:1 finder-like patterns with four-module light margin.
    const PAT: [bool; 11] = [true, false, true, true, true, false, true, false, false, false, false];
    for line in 0..size {
        for axis in 0..2 {
            for s in 0..=size - 11 {
                let window: Vec<bool> = (0..11)
                    .map(|k| {
                        let i = s + k;
                        if axis == 0 {
                            at(line, i)
                        } else {
                            at(i, line)
                        }
                    })
                    .collect();
                if window == PAT || window.iter().rev().eq(PAT.iter()) {
                    score += 40;
                }
            }
        }
    }
    // Rule 4: dark-module proportion.
    let dark = m.iter().filter(|b| b.unwrap_or(false)).count() as u64;
    let total = (size * size) as u64;
    let percent = dark * 100 / total;
    score += percent.abs_diff(50) / 5 * 10;
    score
}

/// Clean scalable SVG (four-module quiet zone baked into the viewBox).
fn render_svg(width: u32, modules: &[bool]) -> String {
    let quiet = 4u32;
    let total = width + 2 * quiet;
    let mut path = String::new();
    for y in 0..width {
        for x in 0..width {
            if modules[y as usize * width as usize + x as usize] {
                path.push_str(&format!("M{} {}h1v1h-1z", x + quiet, y + quiet));
            }
        }
    }
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {total} {total}" shape-rendering="crispEdges"><rect width="{total}" height="{total}" fill="#fff"/><path d="{path}" fill="#000"/></svg>"##
    )
}

/// Terminal art using Unicode half blocks with a four-module quiet zone.
fn render_terminal(width: u32, modules: &[bool]) -> String {
    let quiet = 4u32;
    let total = width + 2 * quiet;
    let at = |x: u32, y: u32| {
        x >= quiet
            && y >= quiet
            && x < quiet + width
            && y < quiet + width
            && modules[((y - quiet) * width + (x - quiet)) as usize]
    };
    let mut out = String::new();
    let rows = total.div_ceil(2) * 2;
    for y in (0..rows).step_by(2) {
        for x in 0..total {
            let top = at(x, y);
            let bottom = y + 1 < total && at(x, y + 1);
            out.push(match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_format(m: &[bool], size: usize) -> (u8, u8, u16) {
        // Copy 1 only; BCH(15,5) verifies the unmasked format word.
        let mut fmt = 0u16;
        let mut bit = |i: usize, v: bool| {
            if v {
                fmt |= 1 << i;
            }
        };
        for i in 0..=5 {
            bit(i, m[8 * size + i]);
        }
        bit(6, m[8 * size + 7]);
        bit(7, m[8 * size + 8]);
        bit(8, m[7 * size + 8]);
        for i in 9..=14 {
            bit(i, m[(14 - i) * size + 8]);
        }
        let unmasked = fmt ^ 0x5412;
        let data = unmasked >> 10;
        let mut rem = u32::from(unmasked);
        for i in (10..15).rev() {
            if rem & (1 << i) != 0 {
                rem ^= 0x537 << (i - 10);
            }
        }
        ((data >> 3) as u8, (data & 7) as u8, rem as u16)
    }

    /// Extract the payload back out of the matrix the way a conformant reader
    /// would: validate format BCH, unmask, un-place, de-interleave, verify the
    /// Reed-Solomon syndromes and decode the Byte-mode segment.
    fn roundtrip(data: &[u8], ecl: Ecl) {
        let (width, m) = encode(data, ecl).unwrap();
        let size = width as usize;
        let (ecl_bits, mask, remainder) = read_format(&m, size);
        assert_eq!(remainder, 0, "format BCH remainder must vanish");
        assert_eq!(ecl_bits, ecl.bits());
        assert!(mask < 8);
        let version = (size - 17) / 4;

        let mut free: Vec<bool> = vec![true; size * size];
        let reserve = |free: &mut Vec<bool>, r: usize, c: usize| free[r * size + c] = false;
        for (fr, fc) in [(0usize, 0usize), (size - 7, 0), (0, size - 7)] {
            for dr in 0isize..9 {
                for dc in 0isize..9 {
                    let (r, c) = (fr as isize + dr - 1, fc as isize + dc - 1);
                    if r >= 0 && c >= 0 && (r as usize) < size && (c as usize) < size {
                        reserve(&mut free, r as usize, c as usize);
                    }
                }
            }
        }
        for i in 0..size {
            reserve(&mut free, 6, i);
            reserve(&mut free, i, 6);
        }
        for &ar in alignment_centers(version) {
            for &ac in alignment_centers(version) {
                let overlaps = (ar <= 8 && ac <= 8)
                    || (ar <= 8 && ac + 8 >= size)
                    || (ar + 8 >= size && ac <= 8);
                if overlaps {
                    continue;
                }
                for dr in -2isize..=2 {
                    for dc in -2isize..=2 {
                        reserve(&mut free, (ar as isize + dr) as usize, (ac as isize + dc) as usize);
                    }
                }
            }
        }
        for i in 0..=8 {
            reserve(&mut free, 8, i);
            reserve(&mut free, i, 8);
        }
        for i in 0..8 {
            reserve(&mut free, 8, size - 1 - i);
            reserve(&mut free, size - 1 - i, 8);
        }
        if version >= 7 {
            for i in 0..18 {
                let (r, c) = (i / 3, size - 11 + i % 3);
                reserve(&mut free, r, c);
                reserve(&mut free, c, r);
            }
        }

        let mut bits: Vec<bool> = Vec::new();
        let mut col = size as isize - 1;
        let mut upward = true;
        while col > 0 {
            if col == 6 {
                col -= 1;
            }
            for i in 0..size {
                let row = if upward { size - 1 - i } else { i };
                for c in [col, col - 1] {
                    if free[row * size + c as usize] {
                        bits.push(m[row * size + c as usize] ^ mask_bit(mask, row, c as usize));
                    }
                }
            }
            upward = !upward;
            col -= 2;
        }
        let cw: Vec<u8> = bits
            .chunks(8)
            .map(|c| c.iter().fold(0u8, |a, &b| (a << 1) | u8::from(b)))
            .collect();
        let ecc = spec(version, ecl);
        let total: usize = ecc.data_cw() + (ecc.1 as usize + ecc.3 as usize) * ecc.0 as usize;
        assert!(cw.len() >= total, "matrix holds every codeword");

        // De-interleave data codewords.
        let block_count = ecc.1 as usize + ecc.3 as usize;
        let mut blocks: Vec<Vec<u8>> = (0..block_count)
            .map(|b| {
                let len = if b < ecc.1 as usize {
                    ecc.2 as usize
                } else {
                    ecc.4 as usize
                };
                vec![0u8; len]
            })
            .collect();
        let mut at = 0usize;
        #[allow(clippy::needless_range_loop)] // column-major interleave order
        for i in 0..ecc.2.max(ecc.4) as usize {
            for b in 0..block_count {
                if i < blocks[b].len() {
                    blocks[b][i] = cw[at];
                    at += 1;
                }
            }
        }
        let mut ec_blocks: Vec<Vec<u8>> = vec![vec![0u8; ecc.0 as usize]; block_count];
        #[allow(clippy::needless_range_loop)] // column-major interleave order
        for i in 0..ecc.0 as usize {
            for b in 0..block_count {
                ec_blocks[b][i] = cw[at];
                at += 1;
            }
        }
        // Reed-Solomon syndromes of every block must vanish.
        let mut words: Vec<u8> = Vec::new();
        for (b, block) in blocks.iter().enumerate() {
            let mut full = block.clone();
            full.extend_from_slice(&ec_blocks[b]);
            for x in 0..ecc.0 as usize {
                let mut acc = 0u8;
                for &c in &full {
                    acc = gf_mul(acc, gf_pow(x as u8)) ^ c;
                }
                assert_eq!(acc, 0, "block {b} syndrome {x}");
            }
            words.extend_from_slice(block);
        }
        // Byte-mode header.
        let mut flat = Vec::new();
        for w in &words {
            for i in (0..8).rev() {
                flat.push((w >> i) & 1 != 0);
            }
        }
        let take = |flat: &[bool], at: usize, len: usize| -> u32 {
            (0..len).fold(0u32, |a, i| (a << 1) | u32::from(flat[at + i]))
        };
        assert_eq!(take(&flat, 0, 4), 0b0100, "byte mode indicator");
        let cc = if version >= 10 { 16 } else { 8 };
        let len = take(&flat, 4, cc) as usize;
        let mut out = Vec::new();
        for i in 0..len {
            out.push(take(&flat, 4 + cc + 8 * i, 8) as u8);
        }
        assert_eq!(out, data);
    }

    fn gf_pow(x: u8) -> u8 {
        let mut acc = 1u8;
        for _ in 0..x {
            acc = gf_mul(acc, 2);
        }
        acc
    }

    #[test]
    fn roundtrip_levels_and_versions() {
        // Lengths stay within each level's Version 10 ceiling (L=271, M=213)
        // while covering every block shape, including the two-group layouts.
        for (ecl, lens) in [
            (Ecl::L, [0usize, 1, 10, 50, 100, 150, 220, 260]),
            (Ecl::M, [0usize, 1, 10, 50, 100, 150, 170, 213]),
        ] {
            for len in lens {
                let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
                roundtrip(&data, ecl);
            }
        }
    }

    #[test]
    fn version_boundaries() {
        // Byte capacities at Version 10: L=271, M=213.
        // ponytail: encoder stops at Version 10; extend ECC, alignment_centers
        // and the 16-bit count threshold if pairing URIs ever outgrow it.
        let (w, _) = encode(&[b'x'; 213], Ecl::M).unwrap();
        assert_eq!(w, 57, "213 bytes is Version 10-M");
        assert!(encode(&[b'x'; 214], Ecl::M).is_err());
        assert!(encode(&[b'x'; 271], Ecl::L).is_ok());
        assert!(encode(&[b'x'; 272], Ecl::L).is_err());
    }

    #[test]
    fn terminal_and_svg_render() {
        let qr = QrCodeData::new(
            "ssync://pair?u=x&c=y".into(),
            "p".into(),
            "y".into(),
            0,
            "rw".into(),
        )
        .unwrap();
        assert!(qr.svg.starts_with("<svg "));
        assert!(qr.terminal.contains('█') || qr.terminal.contains('▀'));
        assert_eq!(qr.terminal.lines().count(), (qr.width + 8).div_ceil(2) as usize);
    }
}
