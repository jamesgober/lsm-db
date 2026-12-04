//! The in-memory write buffer.
//!
//! Every write lands first in a [`MemTable`]: a sorted map from key to the most
//! recent value, or to a *tombstone* that masks any older value for that key in
//! an on-disk run. The map is ordered, so flushing it produces a sorted run in
//! a single pass, and range scans walk it in key order without a sort.
//!
//! # Layout
//!
//! Keys and values are copied into chunks (from [`MIN_CHUNK`] growing to
//! [`CHUNK`] bytes) instead of being held as an allocation each, and the order
//! is a B+ tree whose records and nodes live in three vectors. Each node keeps
//! its keys' first eight bytes side by side, so a search reads a node's
//! prefixes and compares whole keys only where the prefixes tie. A buffer of
//! any size is a few dozen allocations, freed together at a flush, so a store
//! that writes steadily does not leave the allocator thousands of small freed
//! blocks between longer-lived ones at every flush. A key or value of
//! [`LARGE`] bytes or more gets an allocation of its own, freed when it is
//! replaced.
//!
//! A flush keeps nothing for the next fill: measured over thousands of
//! flushes on glibc and musl, keeping the chunks raised resident memory by
//! about what they hold and saved nothing.
//!
//! Overwriting a key with a value no longer than the old one writes it in
//! place. A longer value goes to the end of the chunks and the old bytes are
//! left dead; once the dead bytes are more than half of the bytes written to
//! the chunks (and at least a chunk), the live records are copied to fresh
//! chunks. The chunks so stay within about twice the live bytes whatever the
//! write pattern, and the copying is at most one byte per dead byte.
//!
//! The table tracks the live key and value bytes so the engine can decide when
//! it is full and should be flushed. That figure ignores the layout's own
//! overhead; [`MemTable::heap_bytes`] and [`MemTable::reserved_bytes`] report
//! the heap.

use std::cmp::Ordering;
use std::ops::Bound;

use crate::format::Entry;

/// The size of the largest chunks of key and value bytes. Chunks start at
/// [`MIN_CHUNK`] and each new one is as large as those in use together, up to
/// this, so a buffer that holds a few records takes a few kilobytes.
pub(crate) const CHUNK: usize = 256 * 1024;

/// The size of a buffer's first chunk.
pub(crate) const MIN_CHUNK: usize = 4 * 1024;

/// Keys and values this long or longer get an allocation of their own: a
/// chunk wastes at most this much at its end.
pub(crate) const LARGE: usize = CHUNK / 8;

/// Keys per tree node at most. A node's key prefixes fill four cache
/// lines, and a search compares whole keys only where prefixes tie.
const FANOUT: usize = 32;

/// Inner levels at most: a split node keeps at least 17 children, so ten
/// levels hold more records than a `u32` counts.
const MAX_DEPTH: usize = 10;

/// No leaf: the end of the leaf chain.
const NONE: u32 = u32::MAX;

/// [`Span::chunk`] of a value that is a tombstone.
const TOMBSTONE: u32 = u32::MAX;
/// [`Span::chunk`] of bytes with an allocation of their own; `off` is the
/// slot in [`Arena::large`].
const OWN: u32 = u32::MAX - 1;

/// Where a key's or value's bytes are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Span {
    chunk: u32,
    off: u32,
    len: u32,
}

impl Span {
    const TOMBSTONE: Span = Span {
        chunk: TOMBSTONE,
        off: 0,
        len: 0,
    };

    /// Whether the bytes are in a chunk (and so can be written in place).
    #[inline]
    fn in_chunk(self) -> bool {
        self.chunk < OWN
    }
}

/// One record: where its key and its value (or a tombstone) are.
#[derive(Clone, Copy, Debug)]
struct Rec {
    key: Span,
    value: Span,
}

/// A key's first eight bytes, big-endian and zero-padded. Two keys whose
/// prefixes differ compare as their prefixes do; equal prefixes need the
/// keys themselves.
#[inline]
fn prefix(key: &[u8]) -> u64 {
    let mut bytes = [0u8; 8];
    let n = key.len().min(8);
    bytes[..n].copy_from_slice(&key[..n]);
    u64::from_be_bytes(bytes)
}

/// A leaf: up to [`FANOUT`] records in key order (one slot more while it
/// splits), with each key's prefix beside it.
#[derive(Clone, Debug)]
struct Leaf {
    len: usize,
    prefix: [u64; FANOUT + 1],
    rec: [u32; FANOUT + 1],
    /// The next leaf in key order.
    next: u32,
}

impl Leaf {
    const EMPTY: Leaf = Leaf {
        len: 0,
        prefix: [0; FANOUT + 1],
        rec: [0; FANOUT + 1],
        next: NONE,
    };
}

/// An inner node: `len` separators, each the first key of the child to its
/// right, and `len + 1` children.
#[derive(Clone, Debug)]
struct Inner {
    len: usize,
    prefix: [u64; FANOUT + 1],
    sep: [u32; FANOUT + 1],
    child: [u32; FANOUT + 2],
}

impl Inner {
    const EMPTY: Inner = Inner {
        len: 0,
        prefix: [0; FANOUT + 1],
        sep: [0; FANOUT + 1],
        child: [0; FANOUT + 2],
    };
}

/// The bytes of the buffer's keys and values.
#[derive(Debug, Default)]
struct Arena {
    /// Chunks in use, each with a capacity of [`CHUNK`]; the last is filling.
    chunks: Vec<Vec<u8>>,
    /// Empty chunks kept for reuse.
    spare: Vec<Vec<u8>>,
    /// Bytes with an allocation of their own; an empty vector is a free slot.
    large: Vec<Vec<u8>>,
    free_large: Vec<u32>,
    /// The capacity of the vectors in `large`.
    large_bytes: usize,
    /// Bytes written to the chunks in use.
    used: usize,
}

impl Arena {
    #[inline]
    fn get(&self, span: Span) -> &[u8] {
        let (off, len) = (span.off as usize, span.len as usize);
        if len == 0 {
            &[]
        } else if span.chunk == OWN {
            &self.large[off][..len]
        } else {
            &self.chunks[span.chunk as usize][off..off + len]
        }
    }

    /// Copy `bytes` in and say where they are.
    fn alloc(&mut self, bytes: &[u8]) -> Span {
        let len = bytes.len() as u32;
        if bytes.is_empty() {
            return Span::default();
        }
        if bytes.len() >= LARGE {
            let own = bytes.to_vec();
            self.large_bytes += own.capacity();
            let slot = match self.free_large.pop() {
                Some(slot) => {
                    self.large[slot as usize] = own;
                    slot
                }
                None => {
                    self.large.push(own);
                    (self.large.len() - 1) as u32
                }
            };
            return Span {
                chunk: OWN,
                off: slot,
                len,
            };
        }
        let fits = self
            .chunks
            .last()
            .is_some_and(|c| c.capacity() - c.len() >= bytes.len());
        if !fits {
            let chunk = match self.spare.last() {
                Some(spare) if spare.capacity() >= bytes.len() => self.spare.pop(),
                _ => None,
            };
            let chunk = chunk.unwrap_or_else(|| {
                let size = self.chunk_bytes().clamp(MIN_CHUNK, CHUNK);
                Vec::with_capacity(size.max(bytes.len()))
            });
            self.chunks.push(chunk);
        }
        let index = self.chunks.len() - 1;
        let chunk = &mut self.chunks[index];
        let off = chunk.len() as u32;
        chunk.extend_from_slice(bytes);
        self.used += bytes.len();
        Span {
            chunk: index as u32,
            off,
            len,
        }
    }

    /// Write `bytes` over the start of `span`, which is in a chunk and at
    /// least as long.
    #[inline]
    fn overwrite(&mut self, span: Span, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let off = span.off as usize;
        self.chunks[span.chunk as usize][off..off + bytes.len()].copy_from_slice(bytes);
    }

    /// Let go of `span`'s bytes: an allocation of their own is freed, and
    /// bytes in a chunk become dead. Returns the dead bytes.
    fn release(&mut self, span: Span) -> usize {
        if span.chunk == OWN && span.len > 0 {
            let own = std::mem::take(&mut self.large[span.off as usize]);
            self.large_bytes -= own.capacity();
            self.free_large.push(span.off);
            0
        } else if span.in_chunk() {
            span.len as usize
        } else {
            0
        }
    }

    /// The capacity of the chunks in use.
    fn chunk_bytes(&self) -> usize {
        self.chunks.iter().map(Vec::capacity).sum()
    }

    /// The capacity of the spare chunks.
    fn spare_bytes(&self) -> usize {
        self.spare.iter().map(Vec::capacity).sum()
    }

    /// Put `chunks` with the spare ones while the spare ones stay within
    /// `keep_bytes`, the largest last (the next to be used); free the rest.
    fn retire_chunks(&mut self, mut chunks: Vec<Vec<u8>>, keep_bytes: usize) {
        chunks.sort_by_key(Vec::capacity);
        let mut spare = self.spare_bytes();
        for mut chunk in chunks {
            if spare + chunk.capacity() > keep_bytes {
                continue;
            }
            spare += chunk.capacity();
            chunk.clear();
            self.spare.push(chunk);
        }
        self.spare.sort_by_key(Vec::capacity);
    }
}

/// A sorted, in-memory buffer of the most recent write per key.
#[derive(Debug)]
pub(crate) struct MemTable {
    arena: Arena,
    /// The records, in the order they were first written.
    recs: Vec<Rec>,
    /// The tree's leaves; `leaves[0]` is the leftmost.
    leaves: Vec<Leaf>,
    inners: Vec<Inner>,
    /// The root: a leaf when `depth` is 0, else an inner node.
    root: u32,
    /// Levels of inner nodes above the leaves.
    depth: usize,
    /// Approximate live size: the sum of key and value byte lengths currently
    /// held. Updated on every insert so the engine can check it in O(1).
    approx_size: usize,
    /// Bytes in the chunks that no record points at any more.
    dead: usize,
}

impl Default for MemTable {
    fn default() -> Self {
        MemTable::new()
    }
}

/// Insert `value` at `pos` among the first `len` slots of `slots`.
#[inline]
fn insert_slot<T: Copy>(slots: &mut [T], len: usize, pos: usize, value: T) {
    slots.copy_within(pos..len, pos + 1);
    slots[pos] = value;
}

impl MemTable {
    /// Create an empty buffer.
    pub(crate) fn new() -> Self {
        MemTable {
            arena: Arena::default(),
            recs: Vec::new(),
            leaves: vec![Leaf::EMPTY],
            inners: Vec::new(),
            root: 0,
            depth: 0,
            approx_size: 0,
            dead: 0,
        }
    }

    #[inline]
    fn key(&self, rec: u32) -> &[u8] {
        self.arena.get(self.recs[rec as usize].key)
    }

    #[inline]
    fn entry(&self, rec: u32) -> Entry<'_> {
        let value = self.recs[rec as usize].value;
        if value.chunk == TOMBSTONE {
            Entry::Tombstone
        } else {
            Entry::Value(self.arena.get(value))
        }
    }

    /// Search a node's keys (their prefixes and records) for `key`.
    #[inline]
    fn search(&self, prefixes: &[u64], recs: &[u32], kp: u64, key: &[u8]) -> Result<usize, usize> {
        let (mut lo, mut hi) = (0, prefixes.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            let ord = match prefixes[mid].cmp(&kp) {
                Ordering::Equal => self.key(recs[mid]).cmp(key),
                other => other,
            };
            match ord {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Ok(mid),
            }
        }
        Err(lo)
    }

    /// Find `key`: its record, or the leaf and position it would take and
    /// the inner nodes (with the child taken) on the way down.
    fn find(&self, kp: u64, key: &[u8], path: &mut [(u32, usize); MAX_DEPTH]) -> Found {
        let mut node = self.root;
        for step in path.iter_mut().take(self.depth) {
            let inner = &self.inners[node as usize];
            let len = inner.len;
            match self.search(&inner.prefix[..len], &inner.sep[..len], kp, key) {
                // A separator is its right subtree's first key.
                Ok(i) => return Found::Rec(inner.sep[i]),
                Err(i) => {
                    *step = (node, i);
                    node = inner.child[i];
                }
            }
        }
        let leaf = &self.leaves[node as usize];
        match self.search(&leaf.prefix[..leaf.len], &leaf.rec[..leaf.len], kp, key) {
            Ok(i) => Found::Rec(leaf.rec[i]),
            Err(pos) => Found::Gap(node, pos),
        }
    }

    fn store(&mut self, entry: Entry<'_>) -> Span {
        match entry {
            Entry::Value(value) => self.arena.alloc(value),
            Entry::Tombstone => Span::TOMBSTONE,
        }
    }

    /// Apply a record (value or tombstone) for `key`, replacing any previous
    /// record. This is the single mutation entry point.
    pub(crate) fn apply(&mut self, key: &[u8], entry: Entry<'_>) {
        let kp = prefix(key);
        let mut path = [(0u32, 0usize); MAX_DEPTH];
        match self.find(kp, key, &mut path) {
            Found::Rec(rec) => self.replace(rec, entry),
            Found::Gap(leaf, pos) => {
                let rec = self.recs.len() as u32;
                let key_span = self.arena.alloc(key);
                let value = self.store(entry);
                self.recs.push(Rec {
                    key: key_span,
                    value,
                });
                self.approx_size += key.len() + entry.value().map_or(0, <[u8]>::len);
                self.insert(leaf, pos, kp, rec, &path[..self.depth]);
            }
        }
    }

    /// Give record `rec` a new value or a tombstone.
    fn replace(&mut self, rec: u32, entry: Entry<'_>) {
        let old = self.recs[rec as usize].value;
        let old_len = if old.chunk == TOMBSTONE {
            0
        } else {
            old.len as usize
        };
        let new_len = entry.value().map_or(0, <[u8]>::len);
        // The key bytes are already counted; swap only the value cost.
        self.approx_size = self.approx_size - old_len + new_len;
        match entry {
            Entry::Value(value) if old.in_chunk() && value.len() <= old_len => {
                self.arena.overwrite(old, value);
                self.dead += old_len - value.len();
                self.recs[rec as usize].value.len = value.len() as u32;
            }
            _ => {
                self.dead += self.arena.release(old);
                let span = self.store(entry);
                self.recs[rec as usize].value = span;
            }
        }
        if self.dead >= CHUNK && self.dead * 2 > self.arena.used {
            self.compact();
        }
    }

    /// Put record `rec` (key prefix `kp`) at `pos` in leaf `leaf`, splitting
    /// the leaf and its ancestors on `path` as they fill.
    fn insert(&mut self, leaf: u32, pos: usize, kp: u64, rec: u32, path: &[(u32, usize)]) {
        let right_index = self.leaves.len() as u32;
        let node = &mut self.leaves[leaf as usize];
        insert_slot(&mut node.prefix, node.len, pos, kp);
        insert_slot(&mut node.rec, node.len, pos, rec);
        node.len += 1;
        if node.len <= FANOUT {
            return;
        }
        // Split: the upper half moves to a new leaf after this one.
        let mid = node.len / 2;
        let n = node.len - mid;
        let mut right = Leaf::EMPTY;
        right.prefix[..n].copy_from_slice(&node.prefix[mid..node.len]);
        right.rec[..n].copy_from_slice(&node.rec[mid..node.len]);
        right.len = n;
        right.next = node.next;
        node.len = mid;
        node.next = right_index;
        let (mut sep_prefix, mut sep) = (right.prefix[0], right.rec[0]);
        self.leaves.push(right);

        let mut right_child = right_index;
        for &(parent, i) in path.iter().rev() {
            let next_index = self.inners.len() as u32;
            let node = &mut self.inners[parent as usize];
            insert_slot(&mut node.prefix, node.len, i, sep_prefix);
            insert_slot(&mut node.sep, node.len, i, sep);
            insert_slot(&mut node.child, node.len + 1, i + 1, right_child);
            node.len += 1;
            if node.len <= FANOUT {
                return;
            }
            // Split: the middle separator moves up, the ones above it to a
            // new node.
            let mid = node.len / 2;
            let n = node.len - mid - 1;
            let mut right = Inner::EMPTY;
            right.prefix[..n].copy_from_slice(&node.prefix[mid + 1..node.len]);
            right.sep[..n].copy_from_slice(&node.sep[mid + 1..node.len]);
            right.child[..=n].copy_from_slice(&node.child[mid + 1..=node.len]);
            right.len = n;
            (sep_prefix, sep) = (node.prefix[mid], node.sep[mid]);
            node.len = mid;
            right_child = next_index;
            self.inners.push(right);
        }
        // The root split: a new root above it.
        let mut root = Inner::EMPTY;
        root.len = 1;
        root.prefix[0] = sep_prefix;
        root.sep[0] = sep;
        root.child[0] = self.root;
        root.child[1] = right_child;
        self.root = self.inners.len() as u32;
        self.inners.push(root);
        self.depth += 1;
    }

    /// Copy every live key and value in a chunk to fresh chunks, dropping
    /// the dead bytes. The old chunks become spare ones, as many as are in
    /// use after the copy at most.
    fn compact(&mut self) {
        let old = std::mem::take(&mut self.arena.chunks);
        self.arena.used = 0;
        for i in 0..self.recs.len() {
            let Rec { key, value } = self.recs[i];
            if key.in_chunk() && key.len > 0 {
                let (off, len) = (key.off as usize, key.len as usize);
                self.recs[i].key = self.arena.alloc(&old[key.chunk as usize][off..off + len]);
            }
            if value.in_chunk() && value.len > 0 {
                let (off, len) = (value.off as usize, value.len as usize);
                self.recs[i].value = self.arena.alloc(&old[value.chunk as usize][off..off + len]);
            }
        }
        let keep = self.arena.chunk_bytes();
        self.arena.retire_chunks(old, keep);
        self.dead = 0;
    }

    /// Look up the current record for `key`, if the buffer holds one.
    ///
    /// A returned [`Entry::Tombstone`] means the key was deleted and the
    /// caller must not fall through to an on-disk run.
    #[inline]
    pub(crate) fn get(&self, key: &[u8]) -> Option<Entry<'_>> {
        let mut path = [(0u32, 0usize); MAX_DEPTH];
        match self.find(prefix(key), key, &mut path) {
            Found::Rec(rec) => Some(self.entry(rec)),
            Found::Gap(..) => None,
        }
    }

    /// The approximate live size in bytes (sum of key and value lengths held).
    #[inline]
    pub(crate) fn approx_size(&self) -> usize {
        self.approx_size
    }

    /// The heap the buffer's records hold: the chunks in use, the keys and
    /// values with allocations of their own, the records, and the tree
    /// nodes past the first leaf. Zero when the buffer is empty.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.arena.chunk_bytes()
            + self.arena.large_bytes
            + self.recs.len() * size_of::<Rec>()
            + (self.leaves.len() - 1) * size_of::<Leaf>()
            + self.inners.len() * size_of::<Inner>()
    }

    /// The heap the buffer has allocated but not filled: spare chunks a
    /// compaction left, and the unused capacity of its vectors. Zero after a
    /// flush.
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.arena.spare_bytes()
            + (self.recs.capacity() - self.recs.len()) * size_of::<Rec>()
            + (self.leaves.capacity() - self.leaves.len()) * size_of::<Leaf>()
            + (self.inners.capacity() - self.inners.len()) * size_of::<Inner>()
    }

    /// How many records the buffer holds.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.recs.len()
    }

    /// Whether the buffer holds no records at all.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.recs.is_empty()
    }

    /// Iterate the buffered records in ascending key order.
    #[inline]
    pub(crate) fn iter(&self) -> Iter<'_> {
        self.range(Bound::Unbounded, Bound::Unbounded)
    }

    /// Iterate the buffered records within `(start, end)`, in ascending key
    /// order, by seeking: the cost is the records in the range, not the
    /// records before it. A range whose start lies past its end is empty.
    pub(crate) fn range<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&'a [u8]>) -> Iter<'a> {
        let (key, inclusive) = match start {
            Bound::Unbounded => (None, true),
            Bound::Included(key) => (Some(key), true),
            Bound::Excluded(key) => (Some(key), false),
        };
        let (leaf, pos) = match key {
            None => (0, 0),
            Some(key) => {
                let kp = prefix(key);
                let mut node = self.root;
                for _ in 0..self.depth {
                    let inner = &self.inners[node as usize];
                    let len = inner.len;
                    let i = match self.search(&inner.prefix[..len], &inner.sep[..len], kp, key) {
                        Ok(i) => i + 1,
                        Err(i) => i,
                    };
                    node = inner.child[i];
                }
                let leaf = &self.leaves[node as usize];
                let pos =
                    match self.search(&leaf.prefix[..leaf.len], &leaf.rec[..leaf.len], kp, key) {
                        Ok(i) if !inclusive => i + 1,
                        Ok(i) | Err(i) => i,
                    };
                (node, pos)
            }
        };
        Iter {
            table: self,
            leaf,
            pos,
            end,
        }
    }

    /// Empty the buffer after a flush, freeing everything it held.
    pub(crate) fn clear(&mut self) {
        *self = MemTable::new();
    }
}

/// The result of [`MemTable::find`].
enum Found {
    /// The key's record.
    Rec(u32),
    /// The leaf and position where the key would go.
    Gap(u32, usize),
}

/// The buffer's records in key order, up to an end bound.
#[derive(Debug)]
pub(crate) struct Iter<'a> {
    table: &'a MemTable,
    leaf: u32,
    pos: usize,
    end: Bound<&'a [u8]>,
}

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a [u8], Entry<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.leaf == NONE {
                return None;
            }
            let leaf = &self.table.leaves[self.leaf as usize];
            if self.pos >= leaf.len {
                self.leaf = leaf.next;
                self.pos = 0;
                continue;
            }
            let rec = leaf.rec[self.pos];
            let key = self.table.key(rec);
            let past = match self.end {
                Bound::Unbounded => false,
                Bound::Included(end) => key > end,
                Bound::Excluded(end) => key >= end,
            };
            if past {
                self.leaf = NONE;
                return None;
            }
            self.pos += 1;
            return Some((key, self.table.entry(rec)));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::*;

    impl MemTable {
        fn put(&mut self, key: &[u8], value: &[u8]) {
            self.apply(key, Entry::Value(value));
        }
        fn delete(&mut self, key: &[u8]) {
            self.apply(key, Entry::Tombstone);
        }
        fn pairs(&self) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
            self.iter()
                .map(|(k, e)| (k.to_vec(), e.value().map(<[u8]>::to_vec)))
                .collect()
        }
    }

    #[test]
    fn test_put_then_get_returns_value() {
        let mut m = MemTable::new();
        m.put(b"a", b"1");
        assert_eq!(m.get(b"a"), Some(Entry::Value(b"1")));
    }

    #[test]
    fn test_delete_records_tombstone() {
        let mut m = MemTable::new();
        m.put(b"a", b"1");
        m.delete(b"a");
        assert_eq!(m.get(b"a"), Some(Entry::Tombstone));
    }

    #[test]
    fn test_missing_key_returns_none() {
        let m = MemTable::new();
        assert_eq!(m.get(b"absent"), None);
        assert_eq!(m.iter().count(), 0);
        // An empty key and value need no chunk, and rewriting them is fine.
        let mut e = MemTable::new();
        e.put(b"", b"");
        e.put(b"", b"");
        assert_eq!(e.get(b""), Some(Entry::Value(b"".as_slice())));
        assert_eq!(e.arena.chunks.len(), 0);
    }

    #[test]
    fn test_approx_size_tracks_inserts() {
        let mut m = MemTable::new();
        assert_eq!(m.approx_size(), 0);
        m.put(b"ab", b"xyz"); // 2 + 3
        assert_eq!(m.approx_size(), 5);
        m.put(b"k", b"v"); // + 1 + 1
        assert_eq!(m.approx_size(), 7);
    }

    #[test]
    fn test_approx_size_replaces_value_not_key() {
        let mut m = MemTable::new();
        m.put(b"k", b"short"); // 1 + 5 = 6
        assert_eq!(m.approx_size(), 6);
        m.put(b"k", b"longer!"); // key already counted: 1 + 7 = 8
        assert_eq!(m.approx_size(), 8);
        m.delete(b"k"); // value drops to 0: 1 + 0 = 1
        assert_eq!(m.approx_size(), 1);
    }

    #[test]
    fn test_iter_is_sorted() {
        let mut m = MemTable::new();
        m.put(b"c", b"3");
        m.put(b"a", b"1");
        m.put(b"b", b"2");
        let keys: Vec<&[u8]> = m.iter().map(|(k, _)| k).collect();
        assert_eq!(keys, vec![b"a".as_slice(), b"b", b"c"]);
    }

    #[test]
    fn test_range_bounds() {
        let mut m = MemTable::new();
        for k in [b"a", b"b", b"c", b"d"] {
            m.put(k, k);
        }
        let keys = |s: Bound<&[u8]>, e: Bound<&[u8]>| -> Vec<Vec<u8>> {
            m.range(s, e).map(|(k, _)| k.to_vec()).collect()
        };
        let b: &[u8] = b"b";
        let c: &[u8] = b"c";
        assert_eq!(keys(Bound::Included(b), Bound::Included(c)), [b"b", b"c"]);
        assert_eq!(keys(Bound::Excluded(b), Bound::Included(c)), [b"c"]);
        assert_eq!(keys(Bound::Included(b), Bound::Excluded(c)), [b"b"]);
        assert_eq!(keys(Bound::Excluded(b), Bound::Excluded(c)).len(), 0);
        assert_eq!(keys(Bound::Included(c), Bound::Included(b)).len(), 0);
        assert_eq!(keys(Bound::Unbounded, Bound::Excluded(b)), [b"a"]);
        assert_eq!(keys(Bound::Excluded(c), Bound::Unbounded), [b"d"]);
        let between: &[u8] = b"bb";
        assert_eq!(
            keys(Bound::Included(between), Bound::Unbounded),
            [b"c", b"d"]
        );
    }

    #[test]
    fn test_clear_empties_and_frees() {
        let mut m = MemTable::new();
        m.put(b"a", b"1");
        assert_eq!(m.heap_bytes(), MIN_CHUNK + size_of::<Rec>());
        m.clear();
        assert!(m.is_empty());
        assert_eq!(m.approx_size(), 0);
        assert_eq!((m.heap_bytes(), m.reserved_bytes()), (0, 0));
        assert_eq!(m.get(b"a"), None);
        m.put(b"b", b"2");
        assert_eq!(m.pairs(), [(b"b".to_vec(), Some(b"2".to_vec()))]);
    }

    #[test]
    fn test_chunks_grow_to_the_largest_size() {
        let mut m = MemTable::new();
        for i in 0..20_000u32 {
            m.put(&i.to_be_bytes(), &[1u8; 100]);
        }
        let sizes: Vec<usize> = m.arena.chunks.iter().map(Vec::capacity).collect();
        assert_eq!(sizes[..3], [MIN_CHUNK, MIN_CHUNK, 2 * MIN_CHUNK]);
        assert!(sizes.windows(2).all(|w| w[0] <= w[1]), "{sizes:?}");
        assert_eq!(sizes.last(), Some(&CHUNK));
        // The chunks hold the records with little room to spare.
        assert!(m.arena.chunk_bytes() < m.approx_size() + CHUNK);
    }

    #[test]
    fn test_large_values_have_their_own_allocation() {
        let mut m = MemTable::new();
        let big = vec![5u8; LARGE + 10];
        m.put(b"k", &big[..LARGE]);
        assert_eq!(m.arena.chunks.len(), 1); // the key
        assert_eq!(m.arena.large_bytes, LARGE);
        m.put(b"k", &big); // replaced, and the freed slot used again
        assert_eq!(m.get(b"k"), Some(Entry::Value(big.as_slice())));
        assert_eq!((m.arena.large.len(), m.arena.large_bytes), (1, LARGE + 10));
        m.put(b"k", &big[..LARGE - 1]); // short enough for a chunk
        assert_eq!(m.arena.large_bytes, 0);
        assert_eq!(m.get(b"k"), Some(Entry::Value(&big[..LARGE - 1])));
        m.put(b"", &big); // a large value under an empty key
        m.clear();
        assert_eq!((m.arena.large.len(), m.arena.large_bytes), (0, 0));
    }

    #[test]
    fn test_overwrites_stay_within_twice_the_live_bytes() {
        let mut m = MemTable::new();
        // 64 keys, each rewritten with a value one byte longer every time:
        // never in place, so every rewrite leaves its old value dead.
        let mut most = 0;
        for round in 0..2_000usize {
            for k in 0..64u32 {
                let value = vec![k as u8; 100 + round];
                m.put(&k.to_be_bytes(), &value);
            }
            most = most.max(m.arena.chunk_bytes());
        }
        let live = m.approx_size();
        assert!(
            most <= 2 * live + 3 * CHUNK,
            "{most} chunk bytes for {live} live bytes"
        );
        for k in 0..64u32 {
            let value = vec![k as u8; 100 + 1_999];
            assert_eq!(
                m.get(&k.to_be_bytes()),
                Some(Entry::Value(value.as_slice()))
            );
        }
    }

    #[test]
    fn test_in_place_overwrite_leaves_no_new_bytes() {
        let mut m = MemTable::new();
        m.put(b"k", b"0123456789");
        let used = m.arena.used;
        m.put(b"k", b"abcdefghij");
        m.put(b"k", b"xyz");
        assert_eq!(m.arena.used, used);
        assert_eq!(m.get(b"k"), Some(Entry::Value(b"xyz".as_slice())));
        m.put(b"k", b"");
        assert_eq!(m.get(b"k"), Some(Entry::Value(b"".as_slice())));
        m.put(b"k", b"");
        m.put(b"", b"");
        m.put(b"", b"");
        assert_eq!(m.get(b""), Some(Entry::Value(b"".as_slice())));
        m.put(b"k", b"again");
        assert_eq!(m.get(b"k"), Some(Entry::Value(b"again".as_slice())));
    }

    /// Enough keys for a tree three inner levels deep, half of them sharing
    /// their first eight bytes, in a scattered order: every read agrees
    /// with a sorted map.
    #[test]
    fn test_many_keys_match_a_btreemap() {
        let mut m = MemTable::new();
        let mut model = BTreeMap::new();
        let mut x: u64 = 7;
        for i in 0..60_000u32 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let key = if i % 2 == 0 {
                format!("shared:/{:x}", x % 40_000).into_bytes()
            } else {
                (x % 40_000).to_be_bytes()[5..].to_vec()
            };
            let value = i.to_le_bytes();
            m.put(&key, &value);
            let _ = model.insert(key, value.to_vec());
        }
        assert!(m.depth >= 2, "depth {}", m.depth);
        assert_eq!(m.len(), model.len());
        let pairs: Vec<_> = model
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect();
        assert_eq!(m.pairs(), pairs);
        for (k, v) in &model {
            assert_eq!(m.get(k), Some(Entry::Value(v.as_slice())));
            let mut after = k.clone();
            after.push(0);
            assert_eq!(m.get(&after).is_some(), model.contains_key(&after));
        }
        let start: &[u8] = b"shared:/2";
        let end: &[u8] = b"shared:/3";
        let got: Vec<Vec<u8>> = m
            .range(Bound::Excluded(start), Bound::Included(end))
            .map(|(k, _)| k.to_vec())
            .collect();
        let want: Vec<Vec<u8>> = model
            .range::<[u8], _>((Bound::Excluded(start), Bound::Included(end)))
            .map(|(k, _)| k.clone())
            .collect();
        assert!(!want.is_empty());
        assert_eq!(got, want);
    }

    #[derive(Clone, Debug)]
    enum Op {
        Put(Vec<u8>, Vec<u8>),
        Delete(Vec<u8>),
        Clear,
    }

    /// Keys built to stress the prefix comparison: stems that tie in their
    /// first eight bytes (or are shorter, or run on past them), followed by
    /// a short tail with zero and 0xff bytes, so keys share or differ only
    /// past the eighth byte and some keys are prefixes of others.
    fn key() -> impl Strategy<Value = Vec<u8>> {
        let stem = prop_oneof![
            Just(Vec::new()),
            Just(b"a".to_vec()),
            Just(b"shared:/".to_vec()),
            Just(b"shared:/same-long-prefix/".to_vec()),
            Just(b"shared:/same-long-prefiy".to_vec()),
            Just(vec![0u8; 8]),
            Just(vec![0xffu8; 9]),
        ];
        let tail = prop::collection::vec(
            prop_oneof![Just(0u8), Just(1u8), Just(b'a'), Just(0xffu8)],
            0..4,
        );
        (stem, tail).prop_map(|(mut stem, tail)| {
            stem.extend(tail);
            stem
        })
    }

    /// `n` bytes that differ from any other seed's at every position, so a
    /// read from stale bytes shows.
    fn patterned(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| seed ^ (i as u8) ^ ((i >> 8) as u8))
            .collect()
    }

    fn value() -> impl Strategy<Value = Vec<u8>> {
        prop_oneof![
            6 => prop::collection::vec(any::<u8>(), 0..64),
            // In a chunk but long: overwrites leave dead bytes fast enough
            // for the chunks to compact within a case.
            3 => (1_000usize..LARGE, any::<u8>()).prop_map(|(n, seed)| patterned(n, seed)),
            1 => (LARGE - 1..LARGE + 2, any::<u8>()).prop_map(|(n, seed)| patterned(n, seed)),
        ]
    }

    fn op() -> impl Strategy<Value = Op> {
        // Rewrites of four hot keys with long values, as a bucket rewritten
        // on every message is: they leave dead bytes and make the chunks
        // compact.
        let hot = (0u8..4, 1_000usize..LARGE, any::<u8>()).prop_map(|(k, n, seed)| {
            Op::Put(format!("shared:/hot-{k}").into_bytes(), patterned(n, seed))
        });
        prop_oneof![
            12 => (key(), value()).prop_map(|(k, v)| Op::Put(k, v)),
            6 => hot,
            4 => key().prop_map(Op::Delete),
            1 => Just(Op::Clear),
        ]
    }

    fn bound() -> impl Strategy<Value = Bound<Vec<u8>>> {
        prop_oneof![
            1 => Just(Bound::Unbounded),
            3 => key().prop_map(Bound::Included),
            3 => key().prop_map(Bound::Excluded),
        ]
    }

    fn as_slice(b: &Bound<Vec<u8>>) -> Bound<&[u8]> {
        match b {
            Bound::Included(k) => Bound::Included(k.as_slice()),
            Bound::Excluded(k) => Bound::Excluded(k.as_slice()),
            Bound::Unbounded => Bound::Unbounded,
        }
    }

    /// The least key above every key that starts with `prefix`, if any.
    fn prefix_end(prefix: &[u8]) -> Bound<Vec<u8>> {
        let mut end = prefix.to_vec();
        while let Some(last) = end.pop() {
            if last < 0xff {
                end.push(last + 1);
                return Bound::Excluded(end);
            }
        }
        Bound::Unbounded
    }

    type Model = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

    fn model_range(
        model: &Model,
        start: &Bound<Vec<u8>>,
        end: &Bound<Vec<u8>>,
    ) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        // `BTreeMap::range` panics on a start past the end; the buffer
        // returns nothing for it.
        let empty = match (start, end) {
            (Bound::Included(s), Bound::Included(e)) => s > e,
            (Bound::Included(s) | Bound::Excluded(s), Bound::Excluded(e))
            | (Bound::Excluded(s), Bound::Included(e)) => s >= e,
            _ => false,
        };
        if empty {
            return Vec::new();
        }
        model
            .range::<[u8], _>((as_slice(start), as_slice(end)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    fn buffer_range(
        m: &MemTable,
        start: &Bound<Vec<u8>>,
        end: &Bound<Vec<u8>>,
    ) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        m.range(as_slice(start), as_slice(end))
            .map(|(k, e)| (k.to_vec(), e.value().map(<[u8]>::to_vec)))
            .collect()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// The buffer answers every read as a sorted map does, through
        /// puts, deletes, overwrites (in place, longer, and across the
        /// own-allocation size), compactions, and clears: point reads of
        /// present and absent keys, the whole order, ranges with every kind
        /// of bound, and prefix scans.
        #[test]
        fn prop_matches_a_btreemap(
            ops in prop::collection::vec(op(), 0..400),
            probes in prop::collection::vec(key(), 0..16),
            ranges in prop::collection::vec((bound(), bound()), 0..8),
        ) {
            let mut m = MemTable::new();
            let mut model = Model::new();
            for op in ops {
                match op {
                    Op::Put(k, v) => {
                        m.put(&k, &v);
                        let _ = model.insert(k, Some(v));
                    }
                    Op::Delete(k) => {
                        m.delete(&k);
                        let _ = model.insert(k, None);
                    }
                    Op::Clear => {
                        m.clear();
                        model.clear();
                    }
                }
                let size: usize = model
                    .iter()
                    .map(|(k, v)| k.len() + v.as_ref().map_or(0, Vec::len))
                    .sum();
                prop_assert_eq!(m.approx_size(), size);
                prop_assert_eq!(m.len(), model.len());
            }
            let all = model_range(&model, &Bound::Unbounded, &Bound::Unbounded);
            prop_assert_eq!(m.pairs(), all);
            for k in model.keys().chain(probes.iter()) {
                let want = model.get(k).cloned();
                prop_assert_eq!(m.get(k).map(|e| e.value().map(<[u8]>::to_vec)), want);
            }
            for (start, end) in &ranges {
                prop_assert_eq!(buffer_range(&m, start, end), model_range(&model, start, end));
            }
            let prefixes: [&[u8]; 6] = [b"", b"shared:/", b"shared:/same-long-prefi", b"shared:/same-long-prefix/", &[0; 8], &[0xff; 9]];
            for prefix in prefixes.iter().copied().chain(probes.iter().map(Vec::as_slice)) {
                let start = Bound::Included(prefix.to_vec());
                let end = prefix_end(prefix);
                let scanned = buffer_range(&m, &start, &end);
                let want: Vec<_> = model
                    .iter()
                    .filter(|(k, _)| k.starts_with(prefix))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                prop_assert!(scanned.iter().all(|(k, _)| k.starts_with(prefix)));
                prop_assert_eq!(scanned, want);
            }
        }
    }
}
