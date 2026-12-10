//! Read-only database attach.
//!
//! [`DbReader`] opens a database directory *without* taking the exclusive
//! process lock, building an in-memory view of the documents from the SST
//! files plus the WAL. [`DbReader::refresh`] tails the WAL and rescans the
//! SST set, so a reader attached to a live database sees every committed
//! write within one refresh. This powers `firelocal console` when another
//! process owns the database.
//!
//! The reader never writes: it opens the WAL read-only and never touches
//! the lock file, so it cannot corrupt or stall the owning process. The
//! trade-offs of attaching to a live database:
//!
//! - Writes buffered under `Durability::Relaxed` reach the reader when the
//!   OS file write happens (immediately in practice — the deferral is only
//!   of fsync), but a torn in-flight append is simply not visible until
//!   the writer completes it.
//! - A flush or compaction swaps files underneath the reader; refresh
//!   detects the change (SST set or WAL truncation) and rebuilds.

use crate::store::io::StdStorage;
use crate::store::memtable::Entry;
use crate::store::sst::SstReader;
use crate::store::wal::{WalOp, WalRecord};
use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// How many times a rebuild retries when files vanish mid-scan because the
/// live writer flushed or compacted at the same moment.
const REBUILD_RETRIES: usize = 3;

pub struct DbReader {
    path: PathBuf,
    storage: StdStorage,
    /// Tombstones kept as `None` so WAL deletes can shadow SST values
    /// between rebuilds; accessors skip them.
    docs: BTreeMap<String, Option<Vec<u8>>>,
    /// Fingerprint of the SST set the current view was built from.
    sst_fingerprint: Vec<(PathBuf, u64)>,
    /// Byte offset up to which the WAL has been applied.
    wal_offset: u64,
}

/// Statistics for a read-only view.
#[derive(Debug, Clone)]
pub struct ReaderStats {
    pub documents: usize,
    pub sst_files: usize,
    pub wal_bytes: u64,
}

impl DbReader {
    /// Attach to a database directory. Never blocks on and never acquires
    /// the process lock.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let mut reader = DbReader {
            path: path.as_ref().to_path_buf(),
            storage: StdStorage,
            docs: BTreeMap::new(),
            sst_fingerprint: Vec::new(),
            wal_offset: 0,
        };
        reader.rebuild()?;
        Ok(reader)
    }

    /// Bring the view up to date with the on-disk state. Returns `true`
    /// when anything changed. Cheap when nothing changed: one directory
    /// listing and one file-length check.
    pub fn refresh(&mut self) -> io::Result<bool> {
        if self.current_sst_fingerprint()? != self.sst_fingerprint {
            self.rebuild()?;
            return Ok(true);
        }

        let wal_len = match std::fs::metadata(self.wal_path()) {
            Ok(m) => m.len(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };
        if wal_len < self.wal_offset {
            // Truncated (flush) without an SST change we noticed yet;
            // rebuild from scratch.
            self.rebuild()?;
            return Ok(true);
        }
        if wal_len == self.wal_offset {
            return Ok(false);
        }
        let consumed = self.apply_wal_tail()?;
        Ok(consumed > 0)
    }

    /// Fetch one document. Tombstoned/missing keys return `None`.
    pub fn get(&self, key: &str) -> Option<&[u8]> {
        if crate::is_internal_key(key) {
            return None;
        }
        self.docs.get(key).and_then(|v| v.as_deref())
    }

    /// List documents whose key starts with `prefix`, in key order, up to
    /// `limit`. An empty prefix lists everything.
    pub fn scan_prefix(&self, prefix: &str, limit: usize) -> Vec<(&str, &[u8])> {
        self.docs
            .range(prefix.to_string()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .filter(|(k, _)| !crate::is_internal_key(k))
            .filter_map(|(k, v)| v.as_deref().map(|v| (k.as_str(), v)))
            .take(limit)
            .collect()
    }

    /// Number of live (non-tombstoned) documents in the view.
    pub fn len(&self) -> usize {
        self.docs
            .iter()
            .filter(|(k, v)| v.is_some() && !crate::is_internal_key(k))
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn stats(&self) -> ReaderStats {
        ReaderStats {
            documents: self.len(),
            sst_files: self.sst_fingerprint.len(),
            wal_bytes: std::fs::metadata(self.wal_path())
                .map(|m| m.len())
                .unwrap_or(0),
        }
    }

    fn wal_path(&self) -> PathBuf {
        self.path.join("wal.log")
    }

    /// The SST set identified by (path, length). Lengths change never
    /// (SSTs are immutable), so path+len identifies the set; sequence
    /// numbers in the names give the apply order.
    fn current_sst_fingerprint(&self) -> io::Result<Vec<(PathBuf, u64)>> {
        let mut set = Vec::new();
        let entries = match std::fs::read_dir(&self.path) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(set),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("sst") {
                // Files being renamed into place can vanish between
                // read_dir and metadata; skip them, the next refresh
                // sees the settled state.
                if let Ok(meta) = entry.metadata() {
                    set.push((p, meta.len()));
                }
            }
        }
        // Names are zero-padded sequence numbers, so lexicographic order
        // is apply order (oldest first).
        set.sort();
        Ok(set)
    }

    fn rebuild(&mut self) -> io::Result<()> {
        let mut last_err = None;
        for _ in 0..REBUILD_RETRIES {
            match self.try_rebuild() {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    // A flush/compaction swapped files mid-scan; retry
                    // against the new state.
                    last_err = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("rebuild failed")))
    }

    fn try_rebuild(&mut self) -> io::Result<()> {
        let fingerprint = self.current_sst_fingerprint()?;
        let mut docs: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();

        for (sst_path, _) in &fingerprint {
            let mut reader = SstReader::open(&self.storage, sst_path)?;
            for (key, entry) in reader.scan()? {
                match entry {
                    Entry::Put(value) => docs.insert(key, Some(value)),
                    Entry::Delete => docs.insert(key, None),
                };
            }
        }

        self.docs = docs;
        self.sst_fingerprint = fingerprint;
        self.wal_offset = 0;
        self.apply_wal_tail()?;
        Ok(())
    }

    /// Read WAL records from `wal_offset` to the end of the file and apply
    /// them. A trailing partial or torn frame (an append in flight from the
    /// live writer) is left unconsumed for the next refresh. Returns the
    /// number of bytes consumed.
    fn apply_wal_tail(&mut self) -> io::Result<u64> {
        let mut file = match std::fs::File::open(self.wal_path()) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        file.seek(SeekFrom::Start(self.wal_offset))?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;

        let mut cursor = 0usize;
        while buf.len() - cursor >= 8 {
            let len =
                u32::from_le_bytes(buf[cursor..cursor + 4].try_into().expect("4 bytes")) as usize;
            let crc = u32::from_le_bytes(buf[cursor + 4..cursor + 8].try_into().expect("4 bytes"));
            let Some(end) = cursor.checked_add(8 + len) else {
                break;
            };
            if end > buf.len() {
                break; // partial frame still being written
            }
            let payload = &buf[cursor + 8..end];
            let mut hasher = crc32fast::Hasher::new();
            hasher.update(payload);
            if hasher.finalize() != crc {
                break; // torn append in flight; retry next refresh
            }
            match WalRecord::decode(payload) {
                Ok(record) => self.apply_record(record),
                Err(_) => break,
            }
            cursor = end;
        }

        self.wal_offset += cursor as u64;
        Ok(cursor as u64)
    }

    fn apply_record(&mut self, record: WalRecord) {
        match record {
            WalRecord::Put { key, value } => {
                self.docs.insert(key, Some(value));
            }
            WalRecord::Delete { key } => {
                self.docs.insert(key, None);
            }
            WalRecord::Batch { ops } => {
                for op in ops {
                    match op {
                        WalOp::Put { key, value } => self.docs.insert(key, Some(value)),
                        WalOp::Delete { key } => self.docs.insert(key, None),
                    };
                }
            }
        }
    }
}
