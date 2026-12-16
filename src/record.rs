//! The value a key maps to within one source.
//!
//! A key's state at any one level — the memtable or a single sorted run — is a
//! [`Record`]: either live data, or a *tombstone* that records a deletion. When
//! several sources disagree, the newest source's record wins; a tombstone there
//! hides any older value, and only the oldest level may drop tombstones during
//! compaction. In a store that separates values (since 1.13) a run may hold a
//! [`Record::Pointer`] instead of a large value: where the value lies in a
//! value file.

use crate::format::{Entry, Stored, ValuePtr};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Record {
    Value(Vec<u8>),
    /// A value kept in a value file.
    Pointer(ValuePtr),
    Tombstone,
}

impl Record {
    /// The bytes the record holds in memory, for the block cache's charge.
    #[inline]
    pub(crate) fn value_len(&self) -> usize {
        match self {
            Record::Value(v) => v.len(),
            Record::Pointer(_) => crate::format::POINTER_LEN,
            Record::Tombstone => 0,
        }
    }

    /// The record as a run stores it.
    #[inline]
    pub(crate) fn as_stored(&self) -> Stored<'_> {
        match self {
            Record::Value(v) => Stored::Value(v),
            Record::Pointer(p) => Stored::Pointer(*p),
            Record::Tombstone => Stored::Tombstone,
        }
    }
}

impl Record {
    /// `entry` without its value: what a read of keys alone needs to know.
    #[inline]
    pub(crate) fn without_value(entry: Stored<'_>) -> Self {
        match entry {
            Stored::Value(_) => Record::Value(Vec::new()),
            Stored::Pointer(p) => Record::Pointer(p),
            Stored::Tombstone => Record::Tombstone,
        }
    }
}

impl From<Entry<'_>> for Record {
    #[inline]
    fn from(entry: Entry<'_>) -> Self {
        match entry {
            Entry::Value(v) => Record::Value(v.to_vec()),
            Entry::Tombstone => Record::Tombstone,
        }
    }
}

impl From<Stored<'_>> for Record {
    #[inline]
    fn from(entry: Stored<'_>) -> Self {
        match entry {
            Stored::Value(v) => Record::Value(v.to_vec()),
            Stored::Pointer(p) => Record::Pointer(p),
            Stored::Tombstone => Record::Tombstone,
        }
    }
}
