//! Value files: where a store that separates values keeps its large values
//! (since 1.13, [`LsmConfig::value_separation`](crate::LsmConfig::value_separation)).
//!
//! A flush writes each value at or above the store's threshold to a value
//! file and puts a pointer in the run in its place: the file's sequence
//! number and the offset and length of the value's record. A compaction
//! carries the pointers and leaves the values where they are, so a large
//! value is written once, not once per compaction.
//!
//! ## Format
//!
//! ```text
//! magic        "LSMVAL01"                       8 bytes
//! record*      key_len u32 | value_len u32 | key | value | crc32c u32
//! footer       record_count u64 | data_end u64 | crc32c u32 | "LSMVFT01"
//! ```
//!
//! A record's checksum covers its lengths, key, and value. The footer's
//! checksum covers `record_count` and `data_end`, and `data_end` is where
//! the footer starts. A record holds its key so that a read can check the
//! pointer led to the right record, and so that a value file can be read
//! without the runs.
//!
//! A value file is written to `val-<seq>.vlog.tmp`, synced, and renamed
//! before the run that points into it is installed; the manifest names the
//! live value files with their size and the bytes still referenced. A
//! compaction rewrites the live values of a file whose unreferenced share
//! has reached the store's bound into its own new value file, and the old
//! file goes once no read holds it.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::disk::{File, OpenOptions};
use crate::error::{Error, Result};
use crate::format::{MAX_KEY_LEN, MAX_VALUE_LEN, ValuePtr, crc32c};

/// The first 8 bytes of every value file.
pub(crate) const MAGIC: &[u8; 8] = b"LSMVAL01";
/// The last 8 bytes of every value file.
const FOOTER_MAGIC: &[u8; 8] = b"LSMVFT01";
/// The footer: record count, data end, checksum, magic.
pub(crate) const FOOTER_LEN: usize = 8 + 8 + 4 + 8;
/// A record's bytes besides its key and value: two lengths and a checksum.
pub(crate) const RECORD_FRAMING: usize = 4 + 4 + 4;

/// The name of the value file with sequence number `seq`.
pub(crate) fn file_name(seq: u64) -> String {
    format!("val-{seq:010}.vlog")
}

/// The sequence number of a value file's name, or `None` for any other name
/// (only the names [`file_name`] writes).
pub(crate) fn seq_of(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("val-")?.strip_suffix(".vlog")?;
    if digits.len() < 10 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seq = digits.parse::<u64>().ok()?;
    (file_name(seq) == name).then_some(seq)
}

/// The bytes of one record.
fn encode_record(buf: &mut Vec<u8>, key: &[u8], value: &[u8]) {
    let start = buf.len();
    buf.extend_from_slice(&(key.len() as u32).to_le_bytes());
    buf.extend_from_slice(&(value.len() as u32).to_le_bytes());
    buf.extend_from_slice(key);
    buf.extend_from_slice(value);
    let crc = crc32c(&buf[start..]);
    buf.extend_from_slice(&crc.to_le_bytes());
}

/// The key and value of the record that is exactly `bytes`, after checking
/// its lengths and checksum.
pub(crate) fn decode_record(bytes: &[u8]) -> Result<(&[u8], &[u8])> {
    if bytes.len() < RECORD_FRAMING {
        return Err(Error::corruption("value record shorter than its framing"));
    }
    let key_len = u32::from_le_bytes(arr(&bytes[..4])) as usize;
    let value_len = u32::from_le_bytes(arr(&bytes[4..8])) as usize;
    if key_len > MAX_KEY_LEN || value_len > MAX_VALUE_LEN {
        return Err(Error::corruption("value record length exceeds maximum"));
    }
    // Both lengths are at most 2^30, so the sum cannot overflow.
    if RECORD_FRAMING + key_len + value_len != bytes.len() {
        return Err(Error::corruption(
            "value record length does not match its pointer",
        ));
    }
    let body = bytes.len() - 4;
    if crc32c(&bytes[..body]) != u32::from_le_bytes(arr(&bytes[body..])) {
        return Err(Error::corruption("value record checksum mismatch"));
    }
    Ok((&bytes[8..8 + key_len], &bytes[8 + key_len..body]))
}

/// The footer of a value file holding `count` records that end at `data_end`.
fn encode_footer(count: u64, data_end: u64) -> [u8; FOOTER_LEN] {
    let mut out = [0u8; FOOTER_LEN];
    out[..8].copy_from_slice(&count.to_le_bytes());
    out[8..16].copy_from_slice(&data_end.to_le_bytes());
    let crc = crc32c(&out[..16]);
    out[16..20].copy_from_slice(&crc.to_le_bytes());
    out[20..].copy_from_slice(FOOTER_MAGIC);
    out
}

/// A value file's footer, checked against the file's length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Footer {
    pub(crate) count: u64,
    pub(crate) data_end: u64,
}

/// Parse and check the footer of a value file `file_len` bytes long: its
/// magic and checksum, that the data ends where it starts, and that the
/// count fits the data.
pub(crate) fn parse_footer(footer: &[u8; FOOTER_LEN], file_len: u64) -> Result<Footer> {
    if &footer[20..] != FOOTER_MAGIC {
        return Err(Error::corruption("value file footer magic mismatch"));
    }
    if crc32c(&footer[..16]) != u32::from_le_bytes(arr(&footer[16..20])) {
        return Err(Error::corruption("value file footer checksum mismatch"));
    }
    let count = u64::from_le_bytes(arr(&footer[..8]));
    let data_end = u64::from_le_bytes(arr(&footer[8..16]));
    if file_len < (MAGIC.len() + FOOTER_LEN) as u64 || data_end != file_len - FOOTER_LEN as u64 {
        return Err(Error::corruption(
            "value file footer does not match the file length",
        ));
    }
    let data = data_end - MAGIC.len() as u64;
    if count > data / RECORD_FRAMING as u64 || (count == 0) != (data == 0) {
        return Err(Error::corruption(
            "value file record count does not fit its data",
        ));
    }
    Ok(Footer { count, data_end })
}

/// An open value file.
///
/// Shared by every run that points into it, through the store's set of live
/// value files. Once a compaction has rewritten or dropped every pointer
/// into it, it is marked obsolete, and the file is removed (or, with secure
/// deletion, wiped) when the last handle goes.
#[derive(Debug)]
pub(crate) struct ValueFile {
    file: File,
    path: PathBuf,
    footer: Footer,
    obsolete: AtomicBool,
    graveyard: Option<Arc<crate::wipe::Graveyard>>,
}

/// Per-thread count of value-file opens and reads, so that a test can assert
/// that a read of keys makes none. Thread-local so parallel tests and the
/// compactor do not interfere.
#[cfg(test)]
pub(crate) mod value_reads {
    use std::cell::Cell;

    thread_local! {
        static COUNT: Cell<u64> = const { Cell::new(0) };
    }

    pub(super) fn record() {
        COUNT.with(|c| c.set(c.get() + 1));
    }

    /// The current thread's count since the last call.
    pub(crate) fn take() -> u64 {
        COUNT.with(|c| c.replace(0))
    }
}

impl ValueFile {
    /// Open the value file at `path` and check its magic and footer.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        #[cfg(test)]
        value_reads::record();
        let file = File::open(path).map_err(|e| Error::io("open value file", e))?;
        let len = file
            .metadata()
            .map_err(|e| Error::io("stat value file", e))?
            .len();
        if len < (MAGIC.len() + FOOTER_LEN) as u64 {
            return Err(Error::corruption("value file too short"));
        }
        let mut magic = [0u8; 8];
        crate::sstable::pread_exact(&file, &mut magic, 0)
            .map_err(|e| Error::io("read value file magic", e))?;
        if &magic != MAGIC {
            return Err(Error::corruption("value file magic mismatch"));
        }
        let mut footer = [0u8; FOOTER_LEN];
        crate::sstable::pread_exact(&file, &mut footer, len - FOOTER_LEN as u64)
            .map_err(|e| Error::io("read value file footer", e))?;
        let footer = parse_footer(&footer, len)?;
        Ok(ValueFile {
            file,
            path: path.to_path_buf(),
            footer,
            obsolete: AtomicBool::new(false),
            graveyard: None,
        })
    }

    /// The bytes of its records: what the manifest records as its size.
    pub(crate) fn size(&self) -> u64 {
        self.footer.data_end - MAGIC.len() as u64
    }

    /// The number of records in it.
    #[cfg(test)]
    pub(crate) fn count(&self) -> u64 {
        self.footer.count
    }

    /// Where the file goes when obsolete, to be wiped.
    pub(crate) fn attach_graveyard(&mut self, graveyard: Option<Arc<crate::wipe::Graveyard>>) {
        self.graveyard = graveyard;
    }

    /// Mark the file superseded: it is removed when the last handle goes.
    pub(crate) fn mark_obsolete(&self) {
        self.obsolete.store(true, Ordering::Release);
    }

    /// Read the value `ptr` points to, which a run holds for `key`: one
    /// positioned read of the record, whose checksum and key are checked.
    pub(crate) fn read(&self, ptr: ValuePtr, key: &[u8]) -> Result<Vec<u8>> {
        #[cfg(test)]
        value_reads::record();
        let len = ptr.len as usize;
        let inside = ptr.offset >= MAGIC.len() as u64
            && len >= RECORD_FRAMING
            && ptr
                .offset
                .checked_add(u64::from(ptr.len))
                .is_some_and(|end| end <= self.footer.data_end);
        if !inside {
            return Err(Error::corruption("value pointer outside its value file"));
        }
        let mut buf = vec![0u8; len];
        crate::sstable::pread_exact(&self.file, &mut buf, ptr.offset)
            .map_err(|e| Error::io("read value record", e))?;
        let (stored_key, value) = decode_record(&buf)?;
        if stored_key != key {
            return Err(Error::corruption("value record holds another key"));
        }
        Ok(value.to_vec())
    }
}

impl Drop for ValueFile {
    fn drop(&mut self) {
        if self.obsolete.load(Ordering::Acquire) {
            // Best effort, as for a run: a file left behind is not named by
            // the manifest, so the next open removes it.
            if let Some(graveyard) = &self.graveyard {
                graveyard.bury(self.path.clone());
                return;
            }
            let _ = crate::disk::remove_file(&self.path);
        }
    }
}

/// Streaming writer for a value file.
pub(crate) struct ValueWriter {
    out: BufWriter<File>,
    seq: u64,
    offset: u64,
    count: u64,
    record: Vec<u8>,
}

impl ValueWriter {
    /// Create the value file with sequence number `seq` at `path`, truncating
    /// any file there, and write its magic.
    pub(crate) fn create(path: &Path, seq: u64) -> Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(|e| Error::io("create value file", e))?;
        let mut out = BufWriter::with_capacity(256 * 1024, file);
        out.write_all(MAGIC)
            .map_err(|e| Error::io("write value file magic", e))?;
        Ok(ValueWriter {
            out,
            seq,
            offset: MAGIC.len() as u64,
            count: 0,
            record: Vec::new(),
        })
    }

    /// The heap the writer holds now.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.out.capacity() + self.record.capacity()
    }

    /// Append `key` and `value` and return the pointer to their record. The
    /// caller has checked both lengths against the format's limits.
    pub(crate) fn append(&mut self, key: &[u8], value: &[u8]) -> Result<ValuePtr> {
        self.record.clear();
        encode_record(&mut self.record, key, value);
        // At most 12 + 2 * 2^30 bytes, which fits a u32.
        let len = u32::try_from(self.record.len())
            .map_err(|_| Error::invalid_input("value record longer than u32"))?;
        self.out
            .write_all(&self.record)
            .map_err(|e| Error::io("write value record", e))?;
        let ptr = ValuePtr {
            file: self.seq,
            offset: self.offset,
            len,
        };
        self.offset += u64::from(len);
        self.count += 1;
        // A large record does not stay in the heap after it is written.
        if self.record.capacity() > 1 << 20 {
            self.record = Vec::new();
        }
        Ok(ptr)
    }

    /// Write the footer and sync the file.
    pub(crate) fn finish(self) -> Result<()> {
        let ValueWriter {
            mut out,
            offset,
            count,
            ..
        } = self;
        out.write_all(&encode_footer(count, offset))
            .map_err(|e| Error::io("write value file footer", e))?;
        let file = out
            .into_inner()
            .map_err(|e| Error::io("flush value file buffer", e.into_error()))?;
        file.sync_all()
            .map_err(|e| Error::io("flush value file to stable storage", e))?;
        Ok(())
    }
}

#[inline]
fn arr<const N: usize>(s: &[u8]) -> [u8; N] {
    let mut out = [0u8; N];
    out.copy_from_slice(s);
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn write(dir: &Path, seq: u64, pairs: &[(&[u8], &[u8])]) -> (PathBuf, Vec<ValuePtr>) {
        let path = dir.join(file_name(seq));
        let mut w = ValueWriter::create(&path, seq).unwrap();
        let ptrs = pairs.iter().map(|(k, v)| w.append(k, v).unwrap()).collect();
        w.finish().unwrap();
        (path, ptrs)
    }

    #[test]
    fn test_names_roundtrip_and_reject_others() {
        assert_eq!(file_name(7), "val-0000000007.vlog");
        assert_eq!(seq_of("val-0000000007.vlog"), Some(7));
        assert_eq!(seq_of(&file_name(u64::MAX)), Some(u64::MAX));
        for bad in [
            "val-7.vlog",
            "val-+000000007.vlog",
            "val-00000000007.vlog",
            "run-0000000007.sst",
            "../val-0000000007.vlog",
            "val-0000000007.vlog.tmp",
        ] {
            assert_eq!(seq_of(bad), None, "{bad}");
        }
    }

    #[test]
    fn test_records_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let big = vec![0xAB; 300_000];
        let pairs: [(&[u8], &[u8]); 3] = [(b"a", b"one"), (b"b", &big), (b"c", b"")];
        let (path, ptrs) = write(dir.path(), 3, &pairs);
        let file = ValueFile::open(&path).unwrap();
        assert_eq!(file.count(), 3);
        assert_eq!(
            file.size(),
            ptrs.iter().map(|p| u64::from(p.len)).sum::<u64>()
        );
        for ((k, v), p) in pairs.iter().zip(&ptrs) {
            assert_eq!(p.file, 3);
            assert_eq!(file.read(*p, k).unwrap(), v.to_vec());
        }
    }

    #[test]
    fn test_an_empty_file_opens() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = write(dir.path(), 1, &[]);
        let file = ValueFile::open(&path).unwrap();
        assert_eq!((file.count(), file.size()), (0, 0));
    }

    #[test]
    fn test_a_pointer_to_the_wrong_record_is_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let (path, ptrs) = write(dir.path(), 1, &[(b"a", b"1"), (b"b", b"2")]);
        let file = ValueFile::open(&path).unwrap();
        // Another key's record.
        assert!(matches!(
            file.read(ptrs[1], b"a"),
            Err(Error::Corruption { .. })
        ));
        // Off by one, too long, past the end, inside the magic.
        for ptr in [
            ValuePtr {
                offset: ptrs[0].offset + 1,
                ..ptrs[0]
            },
            ValuePtr {
                len: ptrs[0].len + 1,
                ..ptrs[0]
            },
            ValuePtr {
                offset: u64::MAX - 2,
                ..ptrs[0]
            },
            ValuePtr {
                offset: 0,
                ..ptrs[0]
            },
            ValuePtr { len: 3, ..ptrs[0] },
        ] {
            assert!(
                matches!(file.read(ptr, b"a"), Err(Error::Corruption { .. })),
                "{ptr:?}"
            );
        }
    }

    #[test]
    fn test_every_flipped_byte_is_caught() {
        let dir = tempfile::tempdir().unwrap();
        let (path, ptrs) = write(dir.path(), 1, &[(b"key", b"value"), (b"k2", b"v2")]);
        let good = std::fs::read(&path).unwrap();
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 0x01;
            std::fs::write(&path, &bad).unwrap();
            let read = ValueFile::open(&path).and_then(|f| {
                let _ = f.read(ptrs[0], b"key")?;
                f.read(ptrs[1], b"k2")
            });
            assert!(read.is_err(), "byte {i} flipped went unnoticed");
        }
    }

    #[test]
    fn test_truncated_or_extended_files_are_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = write(dir.path(), 1, &[(b"key", b"value")]);
        let good = std::fs::read(&path).unwrap();
        for len in 0..good.len() {
            std::fs::write(&path, &good[..len]).unwrap();
            assert!(ValueFile::open(&path).is_err(), "truncated to {len}");
        }
        let mut longer = good.clone();
        longer.push(0);
        std::fs::write(&path, &longer).unwrap();
        assert!(ValueFile::open(&path).is_err());
    }

    #[test]
    fn test_footer_counts_must_fit() {
        // A footer that claims more records than the data could hold.
        let footer = encode_footer(10, 8 + 12);
        assert!(parse_footer(&footer, 8 + 12 + FOOTER_LEN as u64).is_err());
        // Records but no data, data but no records.
        assert!(parse_footer(&encode_footer(1, 8), 8 + FOOTER_LEN as u64).is_err());
        assert!(parse_footer(&encode_footer(0, 20), 20 + FOOTER_LEN as u64).is_err());
        assert!(parse_footer(&encode_footer(1, 20), 20 + FOOTER_LEN as u64).is_ok());
    }

    #[test]
    fn test_decode_record_rejects_bad_lengths() {
        let mut rec = Vec::new();
        encode_record(&mut rec, b"k", b"v");
        assert_eq!(decode_record(&rec).unwrap(), (&b"k"[..], &b"v"[..]));
        assert!(decode_record(&rec[..rec.len() - 1]).is_err());
        let mut huge = rec.clone();
        huge[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_record(&huge).is_err());
        assert!(decode_record(&[]).is_err());
    }
}
