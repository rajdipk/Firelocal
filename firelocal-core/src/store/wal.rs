use crate::store::io::{FileHandle, Storage};
use crc32fast::Hasher;
use serde::{Deserialize, Serialize};
use std::io::{self, BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_KEY_LEN: usize = 1024 * 1024; // 1MB
const MAX_VALUE_LEN: usize = 100 * 1024 * 1024; // 100MB
const MAX_BATCH_OPS: usize = 100_000;

const TAG_PUT: u8 = 0;
const TAG_DELETE: u8 = 1;
const TAG_BATCH: u8 = 2;

/// A single operation inside a batch record.
#[derive(Debug, Clone, PartialEq)]
pub enum WalOp {
    Put { key: String, value: Vec<u8> },
    Delete { key: String },
}

/// A logical WAL record. Every record is stored as one CRC-framed physical
/// entry, so a `Batch` is atomic by construction: either the whole record
/// survives a crash (CRC valid) or none of it does.
#[derive(Debug, Clone, PartialEq)]
pub enum WalRecord {
    Put { key: String, value: Vec<u8> },
    Delete { key: String },
    Batch { ops: Vec<WalOp> },
}

/// Legacy JSON WAL entry format written by pre-1.0 batch commits. Kept only
/// so that existing WAL files written by the old code can be recovered.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyWalEntry {
    pub op: LegacyWalOp,
    pub key: String,
    pub value: Option<Vec<u8>>,
    pub batch_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LegacyWalOp {
    Put,
    Delete,
}

impl WalRecord {
    pub fn encode(&self) -> Vec<u8> {
        fn encode_op(buf: &mut Vec<u8>, key: &str, value: Option<&[u8]>) {
            let tag = if value.is_some() { TAG_PUT } else { TAG_DELETE };
            buf.push(tag);
            buf.extend_from_slice(&(key.len() as u32).to_le_bytes());
            buf.extend_from_slice(key.as_bytes());
            let value = value.unwrap_or(&[]);
            buf.extend_from_slice(&(value.len() as u32).to_le_bytes());
            buf.extend_from_slice(value);
        }

        match self {
            WalRecord::Put { key, value } => {
                let mut buf = Vec::with_capacity(1 + 4 + key.len() + 4 + value.len());
                encode_op(&mut buf, key, Some(value));
                buf
            }
            WalRecord::Delete { key } => {
                let mut buf = Vec::with_capacity(1 + 4 + key.len() + 4);
                encode_op(&mut buf, key, None);
                buf
            }
            WalRecord::Batch { ops } => {
                let mut buf = Vec::new();
                buf.push(TAG_BATCH);
                buf.extend_from_slice(&(ops.len() as u32).to_le_bytes());
                for op in ops {
                    match op {
                        WalOp::Put { key, value } => encode_op(&mut buf, key, Some(value)),
                        WalOp::Delete { key } => encode_op(&mut buf, key, None),
                    }
                }
                buf
            }
        }
    }

    /// Decode a record payload. Falls back to the legacy JSON format when the
    /// payload starts with `{`, recovering data written by old batch commits.
    pub fn decode(data: &[u8]) -> io::Result<WalRecord> {
        if data.is_empty() {
            return Err(invalid("empty WAL record"));
        }

        // Legacy JSON entry recovery (old batch format).
        if data[0] == b'{' {
            let legacy: LegacyWalEntry = serde_json::from_slice(data)
                .map_err(|e| invalid(format!("unrecognized WAL record: {e}")))?;
            return Ok(match legacy.op {
                LegacyWalOp::Put => WalRecord::Put {
                    key: legacy.key,
                    value: legacy.value.unwrap_or_default(),
                },
                LegacyWalOp::Delete => WalRecord::Delete { key: legacy.key },
            });
        }

        let mut cursor = 0usize;
        match data[0] {
            TAG_PUT | TAG_DELETE => {
                let op = decode_op(data, &mut cursor)?;
                if cursor != data.len() {
                    return Err(invalid("trailing bytes after WAL record"));
                }
                Ok(match op {
                    WalOp::Put { key, value } => WalRecord::Put { key, value },
                    WalOp::Delete { key } => WalRecord::Delete { key },
                })
            }
            TAG_BATCH => {
                cursor = 1;
                let count = read_u32(data, &mut cursor)? as usize;
                if count > MAX_BATCH_OPS {
                    return Err(invalid(format!("batch record with {count} ops")));
                }
                let mut ops = Vec::with_capacity(count);
                for _ in 0..count {
                    ops.push(decode_op(data, &mut cursor)?);
                }
                if cursor != data.len() {
                    return Err(invalid("trailing bytes after batch record"));
                }
                Ok(WalRecord::Batch { ops })
            }
            tag => Err(invalid(format!("unknown WAL record tag {tag}"))),
        }
    }
}

fn decode_op(data: &[u8], cursor: &mut usize) -> io::Result<WalOp> {
    if *cursor >= data.len() {
        return Err(invalid("truncated WAL op"));
    }
    let tag = data[*cursor];
    *cursor += 1;

    let k_len = read_u32(data, cursor)? as usize;
    if k_len > MAX_KEY_LEN {
        return Err(invalid(format!("WAL key length {k_len} exceeds maximum")));
    }
    let key_bytes = read_bytes(data, cursor, k_len)?;
    let key = std::str::from_utf8(key_bytes)
        .map_err(|_| invalid("WAL key is not valid UTF-8"))?
        .to_string();

    let v_len = read_u32(data, cursor)? as usize;
    if v_len > MAX_VALUE_LEN {
        return Err(invalid(format!("WAL value length {v_len} exceeds maximum")));
    }
    let value = read_bytes(data, cursor, v_len)?.to_vec();

    match tag {
        TAG_PUT => Ok(WalOp::Put { key, value }),
        TAG_DELETE => Ok(WalOp::Delete { key }),
        tag => Err(invalid(format!("unknown WAL op tag {tag}"))),
    }
}

fn read_u32(data: &[u8], cursor: &mut usize) -> io::Result<u32> {
    let bytes = read_bytes(data, cursor, 4)?;
    Ok(u32::from_le_bytes(bytes.try_into().expect("4-byte slice")))
}

fn read_bytes<'a>(data: &'a [u8], cursor: &mut usize, len: usize) -> io::Result<&'a [u8]> {
    let end = cursor
        .checked_add(len)
        .filter(|&end| end <= data.len())
        .ok_or_else(|| invalid("truncated WAL record"))?;
    let slice = &data[*cursor..end];
    *cursor = end;
    Ok(slice)
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// In relaxed durability, force an fsync after this many unsynced bytes so
/// the potential loss window stays bounded.
const RELAXED_SYNC_BYTES: u64 = 1024 * 1024;

pub struct WriteAheadLog<S: Storage> {
    file: S::File,
    path: PathBuf,
    storage: Arc<S>,
    unsynced_bytes: u64,
}

impl<S: Storage> WriteAheadLog<S> {
    pub fn open(storage: Arc<S>, path: impl AsRef<Path>) -> io::Result<Self> {
        let p = path.as_ref().to_path_buf();
        let mut file = if storage.exists(&p) {
            storage.open(&p)?
        } else {
            storage.create(&p)?
        };

        // Ensure we are at the end for appending
        file.seek(std::io::SeekFrom::End(0))?;

        Ok(Self {
            file,
            path: p,
            storage,
            unsynced_bytes: 0,
        })
    }

    pub fn append_record(&mut self, record: &WalRecord, sync: bool) -> io::Result<()> {
        self.append(&record.encode(), sync)
    }

    /// Append one CRC-framed record. When `sync` is false the data still
    /// reaches the OS page cache immediately, but fsync is deferred until
    /// `sync_all`, truncation, or RELAXED_SYNC_BYTES of unsynced data.
    pub fn append(&mut self, data: &[u8], sync: bool) -> io::Result<()> {
        let len = data.len() as u32;
        let mut hasher = Hasher::new();
        hasher.update(data);
        let crc = hasher.finalize();

        self.file.write_all(&len.to_le_bytes())?;
        self.file.write_all(&crc.to_le_bytes())?;
        self.file.write_all(data)?;

        self.unsynced_bytes += 8 + data.len() as u64;
        if sync || self.unsynced_bytes >= RELAXED_SYNC_BYTES {
            self.sync_all()?;
        }
        Ok(())
    }

    /// Force any buffered appends to stable storage.
    pub fn sync_all(&mut self) -> io::Result<()> {
        if self.unsynced_bytes > 0 {
            self.file.sync_all()?;
            self.unsynced_bytes = 0;
        }
        Ok(())
    }

    /// Discard all records. Called after the memtable has been durably
    /// persisted to an SST.
    pub fn truncate(&mut self) -> io::Result<()> {
        self.file.set_len(0)?;
        self.file.seek(std::io::SeekFrom::Start(0))?;
        self.file.sync_all()?;
        self.unsynced_bytes = 0;
        Ok(())
    }

    pub fn iter(&self) -> io::Result<WalIterator<S::File>> {
        let file = self.storage.open(&self.path)?;
        Ok(WalIterator {
            reader: BufReader::new(file),
        })
    }
}

pub struct WalIterator<F: Read> {
    reader: BufReader<F>,
}

impl<F: Read> Iterator for WalIterator<F> {
    type Item = io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        // Read LEN (4 bytes)
        let mut len_buf = [0u8; 4];
        match self.reader.read_exact(&mut len_buf) {
            Ok(_) => {}
            Err(ref e) if e.kind() == io::ErrorKind::UnexpectedEof => return None,
            Err(e) => return Some(Err(e)),
        }
        let len = u32::from_le_bytes(len_buf) as usize;

        // Read CRC (4 bytes)
        let mut crc_buf = [0u8; 4];
        if let Err(e) = self.reader.read_exact(&mut crc_buf) {
            return Some(Err(e));
        }
        let expected_crc = u32::from_le_bytes(crc_buf);

        // Read Data (len bytes)
        let mut data = vec![0u8; len];
        if let Err(e) = self.reader.read_exact(&mut data) {
            return Some(Err(e));
        }

        // Verify CRC
        let mut hasher = Hasher::new();
        hasher.update(&data);
        if hasher.finalize() != expected_crc {
            return Some(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "CRC mismatch",
            )));
        }

        Some(Ok(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_put_delete_batch() {
        let records = vec![
            WalRecord::Put {
                key: "users/a".into(),
                value: b"v1".to_vec(),
            },
            WalRecord::Delete {
                key: "users/b".into(),
            },
            WalRecord::Batch {
                ops: vec![
                    WalOp::Put {
                        key: "x".into(),
                        value: b"1".to_vec(),
                    },
                    WalOp::Delete { key: "y".into() },
                ],
            },
        ];
        for r in records {
            let decoded = WalRecord::decode(&r.encode()).unwrap();
            assert_eq!(decoded, r);
        }
    }

    #[test]
    fn decodes_legacy_json_entries() {
        let legacy = serde_json::to_vec(&LegacyWalEntry {
            op: LegacyWalOp::Put,
            key: "users/alice".into(),
            value: Some(b"{}".to_vec()),
            batch_id: Some("b1".into()),
        })
        .unwrap();

        match WalRecord::decode(&legacy).unwrap() {
            WalRecord::Put { key, value } => {
                assert_eq!(key, "users/alice");
                assert_eq!(value, b"{}".to_vec());
            }
            other => panic!("expected Put, got {other:?}"),
        }
    }

    #[test]
    fn rejects_garbage() {
        assert!(WalRecord::decode(&[]).is_err());
        assert!(WalRecord::decode(&[9, 1, 2, 3]).is_err());
        assert!(WalRecord::decode(&[TAG_PUT, 255, 255]).is_err());
    }
}
