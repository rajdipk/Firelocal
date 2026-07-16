use crate::store::io::{FileHandle, Storage};
use crate::store::memtable::{Entry, Memtable};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

// Simple SST format:
// Record: [flag: u8] [k_len: u32] [key_bytes] [v_len: u32] [val_bytes]
// flag: 0 = Put, 1 = Delete

const FLAG_PUT: u8 = 0;
const FLAG_DELETE: u8 = 1;

const MAX_KEY_LEN: usize = 1024 * 1024; // 1MB
const MAX_VALUE_LEN: usize = 100 * 1024 * 1024; // 100MB

pub struct SstBuilder<F: FileHandle> {
    writer: BufWriter<F>,
}

impl<F: FileHandle> SstBuilder<F> {
    pub fn new<S: Storage<File = F>>(storage: &S, path: impl AsRef<Path>) -> io::Result<Self> {
        let file = storage.create(path.as_ref())?;
        Ok(Self {
            writer: BufWriter::new(file),
        })
    }

    pub fn build(mut self, memtable: &Memtable) -> io::Result<()> {
        for (key, entry) in memtable.iter() {
            self.append(key, entry)?;
        }
        self.finish()
    }

    /// Write entries from an arbitrary iterator (used by compaction).
    pub fn build_from_iter<'a, I>(mut self, entries: I) -> io::Result<()>
    where
        I: Iterator<Item = (&'a String, &'a Entry)>,
    {
        for (key, entry) in entries {
            self.append(key, entry)?;
        }
        self.finish()
    }

    fn append(&mut self, key: &str, entry: &Entry) -> io::Result<()> {
        let key_bytes = key.as_bytes();
        let k_len = key_bytes.len() as u32;

        match entry {
            Entry::Put(val) => {
                self.writer.write_all(&[FLAG_PUT])?;
                self.writer.write_all(&k_len.to_le_bytes())?;
                self.writer.write_all(key_bytes)?;

                let v_len = val.len() as u32;
                self.writer.write_all(&v_len.to_le_bytes())?;
                self.writer.write_all(val)?;
            }
            Entry::Delete => {
                self.writer.write_all(&[FLAG_DELETE])?;
                self.writer.write_all(&k_len.to_le_bytes())?;
                self.writer.write_all(key_bytes)?;
                self.writer.write_all(&0u32.to_le_bytes())?;
            }
        }
        Ok(())
    }

    /// Flush buffered data and fsync so the SST is durable before the caller
    /// truncates the WAL.
    fn finish(mut self) -> io::Result<()> {
        self.writer.flush()?;
        self.writer.get_mut().sync_all()?;
        Ok(())
    }
}

pub struct SstReader<F: Read + Seek> {
    file: BufReader<F>,
}

impl<F: Read + Seek> SstReader<F> {
    pub fn open<S: Storage<File = F>>(storage: &S, path: impl AsRef<Path>) -> io::Result<Self> {
        let file = storage.open(path.as_ref())?;
        Ok(Self {
            file: BufReader::new(file),
        })
    }

    /// Validate the structural integrity of the SST file.
    pub fn validate_integrity(&mut self) -> io::Result<()> {
        let original_pos = self.file.stream_position()?;
        let result = self.scan_internal(|_, _| {});
        self.file.seek(SeekFrom::Start(original_pos))?;
        result.map(|_| ())
    }

    /// Read every record in file order. Later records for the same key are
    /// newer only across files, not within one file (memtable iteration is
    /// key-ordered and deduplicated), so callers merge across files.
    pub fn scan(&mut self) -> io::Result<Vec<(String, Entry)>> {
        let mut out = Vec::new();
        self.scan_internal(|key, entry| out.push((key, entry)))?;
        Ok(out)
    }

    fn scan_internal(&mut self, mut visit: impl FnMut(String, Entry)) -> io::Result<usize> {
        self.file.seek(SeekFrom::Start(0))?;

        let mut flag_buf = [0u8; 1];
        let mut len_buf = [0u8; 4];
        let mut count = 0usize;

        loop {
            match self.file.read(&mut flag_buf) {
                Ok(0) => break, // EOF
                Ok(_) => {}
                Err(e) => return Err(e),
            }
            let flag = flag_buf[0];
            if flag != FLAG_PUT && flag != FLAG_DELETE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid SST flag byte: {flag}"),
                ));
            }

            self.file.read_exact(&mut len_buf)?;
            let k_len = u32::from_le_bytes(len_buf) as usize;
            if k_len > MAX_KEY_LEN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("SST key too long: {k_len} bytes"),
                ));
            }
            let mut key_buf = vec![0u8; k_len];
            self.file.read_exact(&mut key_buf)?;
            let key = String::from_utf8(key_buf).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "SST key is not valid UTF-8")
            })?;

            self.file.read_exact(&mut len_buf)?;
            let v_len = u32::from_le_bytes(len_buf) as usize;
            if v_len > MAX_VALUE_LEN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("SST value too long: {v_len} bytes"),
                ));
            }

            if flag == FLAG_DELETE {
                // v_len is always 0 for tombstones, but skip defensively.
                self.file.seek(SeekFrom::Current(v_len as i64))?;
                visit(key, Entry::Delete);
            } else {
                let mut val_buf = vec![0u8; v_len];
                self.file.read_exact(&mut val_buf)?;
                visit(key, Entry::Put(val_buf));
            }
            count += 1;
        }

        Ok(count)
    }

    // Linear scan; acceptable while SSTs are produced from bounded memtables.
    pub fn get(&mut self, search_key: &str) -> io::Result<SstSearchResult> {
        self.file.seek(SeekFrom::Start(0))?;

        let mut flag_buf = [0u8; 1];
        let mut len_buf = [0u8; 4];

        loop {
            if self.file.read(&mut flag_buf)? == 0 {
                return Ok(SstSearchResult::NotFound); // EOF
            }
            let flag = flag_buf[0];

            self.file.read_exact(&mut len_buf)?;
            let k_len = u32::from_le_bytes(len_buf) as usize;
            if k_len > MAX_KEY_LEN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("SST key too long: {k_len} bytes"),
                ));
            }

            let mut key_buf = vec![0u8; k_len];
            self.file.read_exact(&mut key_buf)?;
            let key = String::from_utf8_lossy(&key_buf);

            self.file.read_exact(&mut len_buf)?;
            let v_len = u32::from_le_bytes(len_buf) as usize;
            if v_len > MAX_VALUE_LEN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("SST value too long: {v_len} bytes"),
                ));
            }

            if key == search_key {
                if flag == FLAG_DELETE {
                    return Ok(SstSearchResult::Deleted);
                } else {
                    let mut val_buf = vec![0u8; v_len];
                    self.file.read_exact(&mut val_buf)?;
                    return Ok(SstSearchResult::Found(val_buf));
                }
            } else {
                // Skip value
                self.file.seek(SeekFrom::Current(v_len as i64))?;
            }
        }
    }
}

pub enum SstSearchResult {
    Found(Vec<u8>),
    Deleted,
    NotFound,
}
