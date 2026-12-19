//! Ephemeral RAM staging for the WinFsp mount. Nothing here touches disk or logs.
//!
//! File data lives as sealed 64 KiB blocks in a sparse map; holes and truncated tails read as
//! zeros. Each entry owns a fresh ephemeral [`FileKey`], zeroized on drop and redacted in
//! `Debug`, unrelated to the key later published with the file. Blocks use the format crate's
//! chunk envelope: XChaCha20-Poly1305, fresh random nonce per seal, block index inside the AAD.
//! A sealed block is therefore bound to its entry by the key and to its position by the AAD.
//!
//! WinFsp dispatcher threads share one overlay as a [`Shared`] and take the lock per operation.
use ssync_format::{Error as FormatError, FileKey, open_chunk, seal_chunk};
use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub const PAGE: usize = 65536;
const P: u64 = PAGE as u64;
/// An entry untouched for this long becomes eligible for upload.
pub const DIRTY_AFTER: Duration = Duration::from_millis(800);
pub const MAX_ENTRIES: usize = 4096;
/// Default whole-overlay budget for sealed pages and the longest file, 256 MiB.
pub const MAX_BYTES: usize = 256 << 20;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// Entry count or block budget exhausted, or an offset/length out of range.
    NoSpace,
    NotFound,
    IsDirectory,
    /// A staged sibling already has that name.
    Exists,
    /// Key generation failed, or a sealed block did not authenticate (damaged RAM).
    Format(FormatError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoSpace => "staging overlay is full",
            Self::NotFound => "staged entry not found",
            Self::IsDirectory => "staged entry is a directory",
            Self::Exists => "name already exists",
            Self::Format(e) => return write!(f, "staging block: {e}"),
        })
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Format(e) => Some(e),
            _ => None,
        }
    }
}

impl From<FormatError> for Error {
    fn from(e: FormatError) -> Self {
        Self::Format(e)
    }
}

pub struct Entry {
    /// Caller's handle for the parent directory.
    pub parent: u64,
    pub name: String,
    pub dir: bool,
    pub len: u64,
    /// Time of the last edit or creation.
    pub dirty: Instant,
    /// Active open file handles; an entry with open handles is not auto-flushed.
    pub open_handles: u32,
    generation: u64,
    key: FileKey,
    /// Sealed whole blocks by index; a missing index is a hole.
    pages: BTreeMap<u64, Vec<u8>>,
}

/// Block `i` is sealed as chunk `i` of a file ending here: a whole page, index in the AAD.
fn block_end(i: u64) -> u64 {
    (i + 1) * P
}

impl Entry {
    /// Decrypts block `i`, or zeros for a hole. Erased on drop.
    fn page(&self, i: u64) -> Result<Zeroizing<Vec<u8>>, Error> {
        Ok(match self.pages.get(&i) {
            Some(blob) => {
                Zeroizing::new(open_chunk(&self.key, i, block_end(i), PAGE as u32, blob)?)
            }
            None => Zeroizing::new(vec![0; PAGE]),
        })
    }

    fn seal(&mut self, i: u64, block: &[u8]) -> Result<(), Error> {
        self.pages.insert(
            i,
            seal_chunk(&self.key, i, block_end(i), PAGE as u32, block)?,
        );
        Ok(())
    }

    fn write(&mut self, at: u64, input: &[u8]) -> Result<(), Error> {
        let (mut at, mut rest) = (at, input);
        while !rest.is_empty() {
            let i = at / P;
            let off = (at % P) as usize;
            let n = rest.len().min(PAGE - off);
            let mut block = self.page(i)?;
            block[off..off + n].copy_from_slice(&rest[..n]);
            self.seal(i, &block)?;
            at += n as u64;
            rest = &rest[n..];
        }
        self.len = self.len.max(at);
        Ok(())
    }

    fn truncate(&mut self, len: u64) -> Result<(), Error> {
        self.pages.split_off(&len.div_ceil(P));
        let (i, off) = (len / P, (len % P) as usize);
        if off != 0 && self.pages.contains_key(&i) {
            let mut block = self.page(i)?;
            block[off..].fill(0);
            self.seal(i, &block)?;
        }
        self.len = len;
        Ok(())
    }

    fn read(&self, at: u64, out: &mut [u8]) -> Result<usize, Error> {
        let n = (out.len() as u64).min(self.len.saturating_sub(at)) as usize;
        let mut done = 0;
        while done < n {
            let pos = at + done as u64;
            let (i, off) = (pos / P, (pos % P) as usize);
            let take = (n - done).min(PAGE - off);
            match self.pages.get(&i) {
                Some(_) => out[done..done + take].copy_from_slice(&self.page(i)?[off..off + take]),
                None => out[done..done + take].fill(0),
            }
            done += take;
        }
        Ok(n)
    }
}

pub struct Overlay {
    entries: BTreeMap<u64, Entry>,
    next: u64,
    byte_limit: usize,
}

/// How WinFsp callbacks share an overlay.
pub type Shared = Arc<Mutex<Overlay>>;

impl Overlay {
    /// `first_id` must sit outside the caller's committed-node handle range, because an entry
    /// whose parent is not staged is treated as ready to upload. Ids never repeat.
    pub fn new(first_id: u64, byte_limit: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            next: first_id,
            byte_limit,
        }
    }

    pub fn insert(&mut self, parent: u64, name: String, dir: bool) -> Result<u64, Error> {
        if self.lookup(parent, &name).is_some() {
            return Err(Error::Exists);
        }
        if self.entries.len() >= MAX_ENTRIES {
            return Err(Error::NoSpace);
        }
        let key = FileKey::generate()?;
        let id = self.next;
        self.next = id.checked_add(1).ok_or(Error::NoSpace)?;
        self.entries.insert(
            id,
            Entry {
                parent,
                name,
                dir,
                len: 0,
                dirty: Instant::now(),
                open_handles: 0,
                generation: 0,
                key,
                pages: BTreeMap::new(),
            },
        );
        Ok(id)
    }

    /// Removes one entry. Callers remove a directory's children first.
    pub fn remove(&mut self, id: u64) {
        self.entries.remove(&id);
    }

    /// Discards everything staged (vault lock, unmount).
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Moves an entry inside the staging tree. A staged target name must be removed first.
    pub fn rename(&mut self, id: u64, parent: u64, name: String) -> Result<(), Error> {
        if self.lookup(parent, &name).is_some_and(|other| other != id) {
            return Err(Error::Exists);
        }
        let e = self.entry_mut(id)?;
        e.parent = parent;
        e.name = name;
        e.dirty = Instant::now();
        e.generation += 1;
        Ok(())
    }

    // ponytail: linear name lookup over at most MAX_ENTRIES entries; add a (parent, name) index.
    pub fn lookup(&self, parent: u64, name: &str) -> Option<u64> {
        let needle = name.to_lowercase();
        self.entries
            .iter()
            .find(|(_, e)| e.parent == parent && e.name.to_lowercase() == needle)
            .map(|(id, _)| *id)
    }

    pub fn open_handle(&mut self, id: u64) {
        if let Some(e) = self.entries.get_mut(&id) {
            e.open_handles = e.open_handles.saturating_add(1);
        }
    }

    pub fn close_handle(&mut self, id: u64) {
        if let Some(e) = self.entries.get_mut(&id) {
            e.open_handles = e.open_handles.saturating_sub(1);
        }
    }

    pub fn generation_matches(&self, id: u64, generation: u64) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|e| e.generation == generation && e.open_handles == 0)
    }

    pub fn get(&self, id: u64) -> Option<&Entry> {
        self.entries.get(&id)
    }

    pub fn entries(&self) -> impl Iterator<Item = (u64, &Entry)> {
        self.entries.iter().map(|(id, e)| (*id, e))
    }

    pub fn children(&self, parent: u64) -> impl Iterator<Item = (u64, &Entry)> {
        self.entries().filter(move |(_, e)| e.parent == parent)
    }

    pub fn write(&mut self, id: u64, at: u64, input: &[u8]) -> Result<(), Error> {
        let end = at.checked_add(input.len() as u64).ok_or(Error::NoSpace)?;
        if end > self.byte_limit as u64 {
            return Err(Error::NoSpace);
        }
        let (stored, fresh) = {
            let e = self.file(id)?;
            let fresh = if input.is_empty() {
                0
            } else {
                (at / P..=(end - 1) / P)
                    .filter(|i| !e.pages.contains_key(i))
                    .count()
            };
            let stored: usize = self.entries.values().map(|e| e.pages.len()).sum();
            (stored, fresh)
        };
        if stored + fresh > self.byte_limit / PAGE {
            return Err(Error::NoSpace);
        }
        let e = self.file_mut(id)?;
        e.write(at, input)?;
        e.dirty = Instant::now();
        e.generation += 1;
        Ok(())
    }

    pub fn truncate(&mut self, id: u64, len: u64) -> Result<(), Error> {
        if len > self.byte_limit as u64 {
            return Err(Error::NoSpace);
        }
        let e = self.file_mut(id)?;
        e.truncate(len)?;
        e.dirty = Instant::now();
        e.generation += 1;
        Ok(())
    }

    /// Fills `out` from `at`; returns the byte count, 0 at or past the end.
    pub fn read(&self, id: u64, at: u64, out: &mut [u8]) -> Result<usize, Error> {
        self.file(id)?.read(at, out)
    }

    /// First entry idle for at least [`DIRTY_AFTER`] (any age when `force`) whose parent is not
    /// itself staged, as `(id, generation)`. Entries with open handles wait until closed unless
    /// `force` is set. Entries in `skip` are bypassed so one failure never blocks others.
    pub fn due_excluding(
        &self,
        now: Instant,
        force: bool,
        skip: &std::collections::HashSet<u64>,
    ) -> Option<(u64, u64)> {
        self.entries
            .iter()
            .find(|(id, e)| {
                !skip.contains(id)
                    && (force
                        || (e.open_handles == 0 && now.duration_since(e.dirty) >= DIRTY_AFTER))
                    && !self.entries.contains_key(&e.parent)
            })
            .map(|(id, e)| (*id, e.generation))
    }

    /// First entry idle for at least [`DIRTY_AFTER`] (any age when `force`) whose parent is not
    /// itself staged, as `(id, generation)`. Report it with [`Self::complete`] once committed.
    pub fn due(&self, now: Instant, force: bool) -> Option<(u64, u64)> {
        self.due_excluding(now, force, &std::collections::HashSet::new())
    }

    /// Drops a committed entry. Returns `true` if removed; edits made while uploading keep it staged.
    pub fn complete(&mut self, id: u64, generation: u64) -> bool {
        if self
            .entries
            .get(&id)
            .is_some_and(|e| e.generation == generation)
        {
            self.entries.remove(&id);
            true
        } else {
            false
        }
    }

    fn file(&self, id: u64) -> Result<&Entry, Error> {
        match self.entries.get(&id) {
            Some(e) if !e.dir => Ok(e),
            Some(_) => Err(Error::IsDirectory),
            None => Err(Error::NotFound),
        }
    }

    fn file_mut(&mut self, id: u64) -> Result<&mut Entry, Error> {
        match self.entries.get_mut(&id) {
            Some(e) if !e.dir => Ok(e),
            Some(_) => Err(Error::IsDirectory),
            None => Err(Error::NotFound),
        }
    }

    fn entry_mut(&mut self, id: u64) -> Result<&mut Entry, Error> {
        self.entries.get_mut(&id).ok_or(Error::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARK: [u8; 16] = *b"PLAINTEXT-MARKER";
    const S: usize = PAGE;

    fn marked(n: usize) -> Vec<u8> {
        (0..n).map(|i| MARK[i % MARK.len()]).collect()
    }

    fn model_write(m: &mut Vec<u8>, at: usize, bytes: &[u8]) {
        if m.len() < at + bytes.len() {
            m.resize(at + bytes.len(), 0);
        }
        m[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn model_read(m: &[u8], at: usize, n: usize) -> Vec<u8> {
        m.get(at..(at + n).min(m.len())).unwrap_or(&[]).to_vec()
    }

    /// Reads the whole staged file, short reads allowed; `guard` proves the tail was untouched.
    fn read_all(o: &Overlay, id: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0xee; len];
        let n = o.read(id, 0, &mut out).unwrap();
        assert!(out[n..].iter().all(|&b| b == 0xee));
        out.truncate(n);
        out
    }

    fn read_auth_err(o: &Overlay, id: u64, at: u64) {
        assert_eq!(
            o.read(id, at, &mut [0; 16]),
            Err(Error::Format(FormatError::Authentication))
        );
    }

    fn slot(o: &mut Overlay, id: u64, i: u64) -> Vec<u8> {
        o.entries[&id].pages[&i].clone()
    }

    /// Plants a raw sealed block, bypassing every write path.
    fn put(o: &mut Overlay, id: u64, i: u64, blob: Vec<u8>) {
        o.entries.get_mut(&id).unwrap().pages.insert(i, blob);
    }

    #[test]
    fn random_access_sparse_truncate_roundtrip() {
        let mut o = Overlay::new(1, MAX_BYTES);
        let f = o.insert(0, "a".into(), false).unwrap();
        let mut m = Vec::new();
        let mut buf = [0; 8];
        assert_eq!(o.read(f, 0, &mut buf).unwrap(), 0);

        o.write(f, 0, &marked(100)).unwrap();
        model_write(&mut m, 0, &marked(100));
        let big = vec![2; 2 * S + 300];
        o.write(f, P + 50, &big).unwrap();
        model_write(&mut m, S + 50, &big);
        o.write(f, 2 * P + 10, &[3; 5]).unwrap();
        model_write(&mut m, 2 * S + 10, &[3; 5]);
        assert_eq!(read_all(&o, f, m.len()), m);
        assert_eq!(o.get(f).unwrap().len as usize, m.len());
        // Hole between the two writes.
        let mut hole = [0xaa; S - 150];
        assert_eq!(o.read(f, 100, &mut hole).unwrap(), hole.len());
        assert!(hole.iter().all(|&b| b == 0));

        // Truncation keeps a zeroed tail inside the last block and drops later blocks.
        o.truncate(f, 2 * P + 5).unwrap();
        m.truncate(2 * S + 5);
        assert_eq!(read_all(&o, f, m.len()), m);
        assert_eq!(o.entries[&f].pages.len(), 3);
        assert_eq!(o.read(f, m.len() as u64, &mut buf).unwrap(), 0);

        // Extending stays sparse: new blocks are holes until written.
        o.truncate(f, 10 * P).unwrap();
        m.resize(10 * S, 0);
        assert_eq!(o.entries[&f].pages.len(), 3);
        let mut tail = vec![0xcc; 2 * S];
        let n = o.read(f, 8 * P, &mut tail).unwrap();
        assert_eq!(n, tail.len());
        assert!(tail.iter().all(|&b| b == 0));
        assert_eq!(read_all(&o, f, m.len()), m);
    }

    #[test]
    fn matches_plain_model_under_random_operations() {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..6 {
            let mut o = Overlay::new(1, 256 * PAGE);
            let f = o.insert(0, "r".into(), false).unwrap();
            let (mut m, mut buf) = (Vec::new(), vec![0xaa; 70_000]);
            for _ in 0..200 {
                let at = next() % (100 * P);
                match next() % 4 {
                    0 | 1 => {
                        let bytes: Vec<u8> = (0..next() % 70_000).map(|_| next() as u8).collect();
                        o.write(f, at, &bytes).unwrap();
                        model_write(&mut m, at as usize, &bytes);
                    }
                    2 => {
                        let len = next() % (110 * P);
                        o.truncate(f, len).unwrap();
                        m.resize(len as usize, 0);
                    }
                    _ => {
                        buf.fill(0xaa);
                        let n = o.read(f, at, &mut buf).unwrap();
                        assert_eq!(&buf[..n], model_read(&m, at as usize, buf.len()).as_slice());
                        assert!(buf[n..].iter().all(|&b| b == 0xaa));
                    }
                }
            }
            assert_eq!(read_all(&o, f, m.len()), m);
        }
    }

    #[test]
    fn sealed_blocks_bind_entry_and_position() {
        let mut o = Overlay::new(1, MAX_BYTES);
        let (f, g) = (
            o.insert(0, "f".into(), false).unwrap(),
            o.insert(0, "g".into(), false).unwrap(),
        );
        for id in [f, g] {
            o.write(id, 0, &marked(PAGE)).unwrap();
        }
        o.write(f, P, &marked(PAGE)).unwrap();
        let (first, second, other) = (slot(&mut o, f, 0), slot(&mut o, f, 1), slot(&mut o, g, 0));
        // Same plaintext, different block or entry; never the same ciphertext.
        assert_ne!(first, second);
        assert_ne!(first, other);

        // Fresh nonce: resealing one block over identical plaintext changes its bytes.
        o.write(f, 1, &MARK).unwrap();
        let resealed = slot(&mut o, f, 0);
        assert_ne!(first, resealed);
        put(&mut o, f, 0, first.clone());

        // A relocated or damaged sealed block never opens.
        put(&mut o, f, 0, second.clone());
        read_auth_err(&o, f, 0);
        put(&mut o, f, 0, other);
        read_auth_err(&o, f, 0);
        put(&mut o, f, 0, first.clone());
        assert_eq!(o.read(f, 0, &mut [0; 16]).unwrap(), 16);
        o.entries.get_mut(&f).unwrap().pages.get_mut(&1).unwrap()[60] ^= 1;
        read_auth_err(&o, f, P);
        put(&mut o, f, 1, second);
        assert_eq!(o.read(f, P, &mut [0; 16]).unwrap(), 16);
    }

    #[test]
    fn stored_blocks_hold_no_plaintext() {
        let mut o = Overlay::new(1, MAX_BYTES);
        let f = o.insert(0, "f".into(), false).unwrap();
        o.write(f, 0, &marked(3 * PAGE)).unwrap();
        // Leaves a mostly-zero tail block, resealed.
        o.truncate(f, 2 * P + 100).unwrap();
        let pages = &o.entries[&f].pages;
        assert_eq!(pages.len(), 3);
        for blob in pages.values() {
            // version || nonce(24) || ciphertext || tag(16)
            assert_eq!(blob.len(), PAGE + 41);
            assert_eq!(blob[0], 1);
            assert!(!blob.windows(MARK.len()).any(|w| w == MARK.as_slice()));
            assert!(!blob.windows(64).any(|w| w.iter().all(|&b| b == 0)));
        }
    }

    #[test]
    fn inactive_entries_are_due_after_800ms() {
        let mut o = Overlay::new(1, MAX_BYTES);
        let d = o.insert(0, "d".into(), true).unwrap();
        let c = o.insert(d, "c".into(), false).unwrap();
        let now = Instant::now();
        assert_eq!(o.due(now, false), None);
        assert_eq!(o.due(now + Duration::from_millis(799), false), None);
        // Parents first: `c` waits until `d` has left the overlay.
        assert_eq!(o.due(now + DIRTY_AFTER, false), Some((d, 0)));
        assert_eq!(o.due(now, true), Some((d, 0)));
        o.complete(d, 0);

        // A write re-arms the timer.
        o.write(c, 0, &[1]).unwrap();
        let dirty = o.get(c).unwrap().dirty;
        assert_eq!(o.due(dirty + Duration::from_millis(799), false), None);
        assert_eq!(o.due(dirty + DIRTY_AFTER, false), Some((c, 1)));
        assert_eq!(o.due(dirty, true), Some((c, 1)));

        // An edit during the upload outlives the stale completion.
        let (id, generation) = o.due(dirty + DIRTY_AFTER, false).unwrap();
        o.write(c, 1, &[2]).unwrap();
        o.complete(id, generation);
        assert!(o.get(c).is_some());
        let dirty = o.get(c).unwrap().dirty;
        assert_eq!(o.due(dirty + DIRTY_AFTER, false), Some((c, 2)));
        o.complete(c, 2);
        assert!(o.entries.is_empty());
        assert_eq!(o.due(Instant::now(), true), None);
    }

    #[test]
    fn limits_refuse_before_changing_anything() {
        let mut o = Overlay::new(1, 3 * PAGE);
        let (f, g) = (
            o.insert(0, "f".into(), false).unwrap(),
            o.insert(0, "g".into(), false).unwrap(),
        );
        for i in [0, 2] {
            o.write(f, i * P, &[7; PAGE]).unwrap();
        }
        // Two stored blocks and a hole between them: filling the hole spends the last page.
        o.write(f, P - 1, &[8; PAGE + 2]).unwrap();
        assert_eq!(o.entries[&f].pages.len(), 3);
        // Rewriting stored blocks needs no new budget.
        o.write(f, P + 5, &[9; 10]).unwrap();

        // Budget spent: another entry, a longer file and wild offsets are refused untouched.
        let (len, blocks) = (o.get(f).unwrap().len, o.entries[&f].pages.len());
        assert_eq!(o.write(g, 0, &[1]), Err(Error::NoSpace));
        assert_eq!(o.get(g).unwrap().len, 0);
        assert_eq!(o.write(f, 3 * P, &[9]), Err(Error::NoSpace));
        assert_eq!(o.write(f, u64::MAX, &[9]), Err(Error::NoSpace));
        assert_eq!(o.truncate(f, 3 * P + 1), Err(Error::NoSpace));
        assert_eq!(
            (o.get(f).unwrap().len, o.entries[&f].pages.len()),
            (len, blocks)
        );

        // Truncation frees blocks; sparse length is not charged.
        o.truncate(f, P).unwrap();
        o.truncate(f, 3 * P).unwrap();
        assert_eq!(o.write(g, 0, &[1; PAGE]).unwrap(), ());

        let mut full = Overlay::new(1, PAGE);
        for i in 0..MAX_ENTRIES {
            full.insert(0, i.to_string(), false).unwrap();
        }
        assert_eq!(
            full.insert(0, "one too many".into(), false),
            Err(Error::NoSpace)
        );
    }

    #[test]
    fn names_lookup_rename_and_refusals() {
        let mut o = Overlay::new(1, MAX_BYTES);
        let d = o.insert(0, "dir".into(), true).unwrap();
        assert_eq!(o.insert(0, "dir".into(), false), Err(Error::Exists));
        let (a, b) = (
            o.insert(d, "a".into(), false).unwrap(),
            o.insert(d, "b".into(), true).unwrap(),
        );
        assert_eq!(o.lookup(d, "a"), Some(a));
        assert_eq!(o.lookup(0, "a"), None);
        assert_eq!(o.lookup(d, "dir"), None);
        assert_eq!(
            o.children(d)
                .map(|(_, e)| e.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(o.entries().count(), 3);

        o.rename(a, 0, "moved".into()).unwrap();
        assert_eq!(
            (o.get(a).unwrap().parent, o.get(a).unwrap().name.as_str()),
            (0, "moved")
        );
        assert_eq!(o.rename(a, 0, "moved".into()), Ok(()));
        assert_eq!(o.rename(b, 0, "moved".into()), Err(Error::Exists));
        assert_eq!(o.rename(99, 0, "x".into()), Err(Error::NotFound));

        assert_eq!(o.write(d, 0, &[1]), Err(Error::IsDirectory));
        assert_eq!(o.read(d, 0, &mut []), Err(Error::IsDirectory));
        assert_eq!(o.truncate(d, 0), Err(Error::IsDirectory));
        assert_eq!(o.write(99, 0, &[1]), Err(Error::NotFound));
        assert_eq!(o.truncate(99, 0), Err(Error::NotFound));
        assert_eq!(o.read(99, 0, &mut []), Err(Error::NotFound));

        o.remove(d);
        o.remove(a);
        o.remove(b);
        assert_eq!(o.entries().count(), 0);
        assert!(o.insert(0, "dir".into(), true).is_ok());
    }

    #[test]
    fn keys_never_render_and_ids_are_never_reused() {
        let mut o = Overlay::new(1, MAX_BYTES);
        let f = o.insert(0, "f".into(), false).unwrap();
        assert_eq!(format!("{:?}", o.entries[&f].key), "FileKey([REDACTED])");
        assert_eq!(
            Error::from(FormatError::Random).to_string(),
            "staging block: operating system random source unavailable"
        );
        o.remove(f);
        let g = o.insert(0, "f".into(), false).unwrap();
        o.clear();
        let h = o.insert(0, "f".into(), false).unwrap();
        assert!(f < g && g < h);
        fn send_sync<T: Send + Sync>() {}
        send_sync::<Overlay>();
        send_sync::<Error>();
    }
}
