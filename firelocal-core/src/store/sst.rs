use crate::store::bloom::BloomFilter;
use crate::store::io::{FileHandle, Storage};
use crate::store::memtable::{Entry, Memtable};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

// SST format v2:
//
//   [records...]     each: [flag: u8][k_len: u32][key][v_len: u32][value]
//                    flag: 0 = Put, 1 = Delete; records are key-sorted
//   [sparse index]   count: u32, then per entry: [k_len: u32][key][offset: u64]
//                    (one entry every INDEX_INTERVAL records)
//   [bloom filter]   see BloomFilter::to_bytes
//   [footer]         [index_offset: u64][bloom_offset: u64]
//                    [record_count: u64][magic: u64]
//
// v1 files are the record section alone (no footer). The reader detects the
// magic number and falls back to a full linear scan for v1 files.

const FLAG_PUT: u8 = 0;
const FLAG_DELETE: u8 = 1;

const MAX_KEY_LEN: usize = 1024 * 1024; // 1MB
const MAX_VALUE_LEN: usize = 100 * 1024 * 1024; // 100MB

const MAGIC_V2: u64 = 0x4649_5245_5353_5432; // "FIRESST2"
const FOOTER_LEN: u64 = 32;
/// One sparse-index entry per this many records.
const INDEX_INTERVAL: usize = 16;

pub struct SstBuilder<F: FileHandle> {
    writer: BufWriter<F>,
    offset: u64,
    record_count: u64,
    sparse_index: Vec<(String, u64)>,
    keys: Vec<Vec<u8>>,
}

impl<F: FileHandle> SstBuilder<F> {
    pub fn new<S: Storage<File = F>>(storage: &S, path: impl AsRef<Path>) -> io::Result<Self> {
        let file = storage.create(path.as_ref())?;
        Ok(Self {
            writer: BufWriter::new(file),
            offset: 0,
            record_count: 0,
            sparse_index: Vec::new(),
            keys: Vec::new(),
        })
    }

    /// Entries must be supplied in ascending key order (memtable iteration
    /// and compaction merges both provide this).
    pub fn build(mut self, memtable: &Memtable) -> io::Result<()> {
        for (key, entry) in memtable.iter() {
            self.append(key, entry)?;
        }
        self.finish()
    }

    /// Write entries from an arbitrary ascending-key iterator (compaction).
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

        if (self.record_count as usize).is_multiple_of(INDEX_INTERVAL) {
            self.sparse_index.push((key.to_string(), self.offset));
        }
        self.keys.push(key_bytes.to_vec());

        let record_len = match entry {
            Entry::Put(val) => {
                self.writer.write_all(&[FLAG_PUT])?;
                self.writer.write_all(&k_len.to_le_bytes())?;
                self.writer.write_all(key_bytes)?;

                let v_len = val.len() as u32;
                self.writer.write_all(&v_len.to_le_bytes())?;
                self.writer.write_all(val)?;
                1 + 4 + key_bytes.len() + 4 + val.len()
            }
            Entry::Delete => {
                self.writer.write_all(&[FLAG_DELETE])?;
                self.writer.write_all(&k_len.to_le_bytes())?;
                self.writer.write_all(key_bytes)?;
                self.writer.write_all(&0u32.to_le_bytes())?;
                1 + 4 + key_bytes.len() + 4
            }
        };

        self.offset += record_len as u64;
        self.record_count += 1;
        Ok(())
    }

    /// Write index, bloom filter and footer, then flush + fsync so the SST
    /// is durable before the caller truncates the WAL.
    fn finish(mut self) -> io::Result<()> {
        let index_offset = self.offset;

        // Sparse index
        self.writer
            .write_all(&(self.sparse_index.len() as u32).to_le_bytes())?;
        let mut written = 4u64;
        for (key, offset) in &self.sparse_index {
            let key_bytes = key.as_bytes();
            self.writer
                .write_all(&(key_bytes.len() as u32).to_le_bytes())?;
            self.writer.write_all(key_bytes)?;
            self.writer.write_all(&offset.to_le_bytes())?;
            written += 4 + key_bytes.len() as u64 + 8;
        }

        // Bloom filter
        let bloom_offset = index_offset + written;
        let mut bloom = BloomFilter::with_capacity(self.keys.len());
        for key in &self.keys {
            bloom.insert(key);
        }
        self.writer.write_all(&bloom.to_bytes())?;

        // Footer
        self.writer.write_all(&index_offset.to_le_bytes())?;
        self.writer.write_all(&bloom_offset.to_le_bytes())?;
        self.writer.write_all(&self.record_count.to_le_bytes())?;
        self.writer.write_all(&MAGIC_V2.to_le_bytes())?;

        self.writer.flush()?;
        self.writer.get_mut().sync_all()?;
        Ok(())
    }
}

pub struct SstReader<F: Read + Seek> {
    file: BufReader<F>,
    /// End of the record section (== file length for v1 files).
    data_end: u64,
    /// Sorted (key, offset) samples; empty for v1 files.
    sparse_index: Vec<(String, u64)>,
    bloom: Option<BloomFilter>,
}

impl<F: Read + Seek> SstReader<F> {
    pub fn open<S: Storage<File = F>>(storage: &S, path: impl AsRef<Path>) -> io::Result<Self> {
        let file = storage.open(path.as_ref())?;
        let mut reader = Self {
            file: BufReader::new(file),
            data_end: u64::MAX,
            sparse_index: Vec::new(),
            bloom: None,
        };
        reader.load_footer()?;
        Ok(reader)
    }

    fn load_footer(&mut self) -> io::Result<()> {
        let file_len = self.file.seek(SeekFrom::End(0))?;
        if file_len < FOOTER_LEN {
            self.data_end = file_len; // v1 (or empty) file
            return Ok(());
        }

        self.file.seek(SeekFrom::End(-(FOOTER_LEN as i64)))?;
        let mut footer = [0u8; FOOTER_LEN as usize];
        self.file.read_exact(&mut footer)?;

        let magic = u64::from_le_bytes(footer[24..32].try_into().unwrap());
        if magic != MAGIC_V2 {
            self.data_end = file_len; // v1 file: full linear scans
            return Ok(());
        }

        let index_offset = u64::from_le_bytes(footer[0..8].try_into().unwrap());
        let bloom_offset = u64::from_le_bytes(footer[8..16].try_into().unwrap());
        if index_offset > bloom_offset || bloom_offset > file_len - FOOTER_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "corrupt SST footer offsets",
            ));
        }
        self.data_end = index_offset;

        // Load sparse index
        self.file.seek(SeekFrom::Start(index_offset))?;
        let mut u32_buf = [0u8; 4];
        let mut u64_buf = [0u8; 8];
        self.file.read_exact(&mut u32_buf)?;
        let count = u32::from_le_bytes(u32_buf) as usize;
        let mut index = Vec::with_capacity(count);
        for _ in 0..count {
            self.file.read_exact(&mut u32_buf)?;
            let k_len = u32::from_le_bytes(u32_buf) as usize;
            if k_len > MAX_KEY_LEN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "corrupt SST index entry",
                ));
            }
            let mut key = vec![0u8; k_len];
            self.file.read_exact(&mut key)?;
            self.file.read_exact(&mut u64_buf)?;
            let offset = u64::from_le_bytes(u64_buf);
            let key = String::from_utf8(key).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "SST index key not UTF-8")
            })?;
            index.push((key, offset));
        }
        self.sparse_index = index;

        // Load bloom filter
        self.file.seek(SeekFrom::Start(bloom_offset))?;
        let bloom_len = (file_len - FOOTER_LEN - bloom_offset) as usize;
        let mut bloom_bytes = vec![0u8; bloom_len];
        self.file.read_exact(&mut bloom_bytes)?;
        self.bloom = BloomFilter::from_bytes(&bloom_bytes);

        Ok(())
    }

    /// Validate the structural integrity of the record section.
    pub fn validate_integrity(&mut self) -> io::Result<()> {
        self.scan_internal(0, |_, _| {}).map(|_| ())
    }

    /// Read every record in key order.
    pub fn scan(&mut self) -> io::Result<Vec<(String, Entry)>> {
        let mut out = Vec::new();
        self.scan_internal(0, |key, entry| out.push((key, entry)))?;
        Ok(out)
    }

    fn scan_internal(
        &mut self,
        start: u64,
        mut visit: impl FnMut(String, Entry),
    ) -> io::Result<usize> {
        let mut pos = self.file.seek(SeekFrom::Start(start))?;

        let mut flag_buf = [0u8; 1];
        let mut len_buf = [0u8; 4];
        let mut count = 0usize;

        while pos < self.data_end {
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
                self.file.seek(SeekFrom::Current(v_len as i64))?;
                visit(key, Entry::Delete);
            } else {
                let mut val_buf = vec![0u8; v_len];
                self.file.read_exact(&mut val_buf)?;
                visit(key, Entry::Put(val_buf));
            }
            pos += (1 + 4 + k_len + 4 + v_len) as u64;
            count += 1;
        }

        Ok(count)
    }

    /// Point lookup. For v2 files: bloom filter check (definitive negative),
    /// then a binary search of the sparse index and a bounded scan of at
    /// most INDEX_INTERVAL records. v1 files fall back to a full scan.
    pub fn get(&mut self, search_key: &str) -> io::Result<SstSearchResult> {
        if let Some(bloom) = &self.bloom {
            if !bloom.contains(search_key.as_bytes()) {
                return Ok(SstSearchResult::NotFound);
            }
        }

        // Find the greatest indexed key <= search_key; keys are sorted, so
        // the record (if present) lives in that block.
        let start = if self.sparse_index.is_empty() {
            0
        } else {
            match self
                .sparse_index
                .binary_search_by(|(key, _)| key.as_str().cmp(search_key))
            {
                Ok(i) => self.sparse_index[i].1,
                Err(0) => return Ok(SstSearchResult::NotFound), // key < first record
                Err(i) => self.sparse_index[i - 1].1,
            }
        };

        let sorted = !self.sparse_index.is_empty();
        let mut result = SstSearchResult::NotFound;
        let mut found = false;

        let mut pos = self.file.seek(SeekFrom::Start(start))?;
        let mut flag_buf = [0u8; 1];
        let mut len_buf = [0u8; 4];

        while pos < self.data_end && !found {
            if self.file.read(&mut flag_buf)? == 0 {
                break;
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
                    result = SstSearchResult::Deleted;
                } else {
                    let mut val_buf = vec![0u8; v_len];
                    self.file.read_exact(&mut val_buf)?;
                    result = SstSearchResult::Found(val_buf);
                }
                found = true;
            } else {
                // Records are sorted in v2 files: passing the search key
                // means it is absent.
                if sorted && key.as_ref() > search_key {
                    break;
                }
                self.file.seek(SeekFrom::Current(v_len as i64))?;
                pos += (1 + 4 + k_len + 4 + v_len) as u64;
            }
        }

        Ok(result)
    }
}

pub enum SstSearchResult {
    Found(Vec<u8>),
    Deleted,
    NotFound,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::io::MemoryStorage;

    fn build_sst(entries: &[(&str, Option<&[u8]>)]) -> SstReader<crate::store::io::MemFile> {
        let storage = MemoryStorage::new();
        let mut memtable = Memtable::new();
        for (key, value) in entries {
            match value {
                Some(v) => memtable.put(key.to_string(), v.to_vec()),
                None => memtable.delete(key.to_string()),
            }
        }
        let builder = SstBuilder::new(&storage, "test.sst").unwrap();
        builder.build(&memtable).unwrap();
        SstReader::open(&storage, "test.sst").unwrap()
    }

    #[test]
    fn v2_point_lookups() {
        let entries: Vec<(String, Option<Vec<u8>>)> = (0..100)
            .map(|i| (format!("users/{i:03}"), Some(format!("v{i}").into_bytes())))
            .collect();
        let refs: Vec<(&str, Option<&[u8]>)> = entries
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_deref()))
            .collect();
        let mut reader = build_sst(&refs);

        assert!(!reader.sparse_index.is_empty());
        assert!(reader.bloom.is_some());

        for i in [0usize, 1, 15, 16, 17, 50, 98, 99] {
            match reader.get(&format!("users/{i:03}")).unwrap() {
                SstSearchResult::Found(v) => assert_eq!(v, format!("v{i}").into_bytes()),
                _ => panic!("users/{i:03} should be found"),
            }
        }
        assert!(matches!(
            reader.get("users/999").unwrap(),
            SstSearchResult::NotFound
        ));
        assert!(matches!(
            reader.get("aaa").unwrap(),
            SstSearchResult::NotFound
        ));
    }

    #[test]
    fn v2_tombstones_and_scan() {
        let mut reader = build_sst(&[
            ("a", Some(b"1".as_ref())),
            ("b", None),
            ("c", Some(b"3".as_ref())),
        ]);

        assert!(matches!(reader.get("b").unwrap(), SstSearchResult::Deleted));

        let scanned = reader.scan().unwrap();
        assert_eq!(scanned.len(), 3);
        assert_eq!(scanned[1], ("b".to_string(), Entry::Delete));

        reader.validate_integrity().unwrap();
    }

    #[test]
    fn v1_files_still_readable() {
        // Simulate a v1 file: records only, no footer.
        let storage = MemoryStorage::new();
        {
            use std::io::Write;
            let mut file = storage.create(std::path::Path::new("v1.sst")).unwrap();
            for (key, value) in [("a", b"1"), ("b", b"2")] {
                file.write_all(&[FLAG_PUT]).unwrap();
                file.write_all(&(key.len() as u32).to_le_bytes()).unwrap();
                file.write_all(key.as_bytes()).unwrap();
                file.write_all(&(value.len() as u32).to_le_bytes()).unwrap();
                file.write_all(value).unwrap();
            }
        }

        let mut reader = SstReader::open(&storage, "v1.sst").unwrap();
        assert!(reader.sparse_index.is_empty());
        match reader.get("b").unwrap() {
            SstSearchResult::Found(v) => assert_eq!(v, b"2".to_vec()),
            _ => panic!("v1 lookup failed"),
        }
        assert_eq!(reader.scan().unwrap().len(), 2);
    }
}
