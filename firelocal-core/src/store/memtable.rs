use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    Put(Vec<u8>),
    Delete,
}

/// Result of a memtable lookup. A tombstone must be distinguishable from a
/// missing key: a tombstone shadows any older value stored in an SST, while a
/// missing key means the search must continue into the SSTs.
#[derive(Debug, PartialEq)]
pub enum LookupResult<'a> {
    Value(&'a [u8]),
    Tombstone,
    Missing,
}

pub struct Memtable {
    map: BTreeMap<String, Entry>,
    size_approx: usize,
}

impl Memtable {
    pub fn new() -> Self {
        Self {
            map: BTreeMap::new(),
            size_approx: 0,
        }
    }

    pub fn put(&mut self, key: String, value: Vec<u8>) {
        self.size_approx += key.len() + value.len();
        self.map.insert(key, Entry::Put(value));
    }

    pub fn lookup(&self, key: &str) -> LookupResult<'_> {
        match self.map.get(key) {
            Some(Entry::Put(val)) => LookupResult::Value(val),
            Some(Entry::Delete) => LookupResult::Tombstone,
            None => LookupResult::Missing,
        }
    }

    /// Value-only accessor. Returns `None` for both tombstones and missing
    /// keys; callers that need to distinguish them must use `lookup`.
    pub fn get(&self, key: &str) -> Option<&[u8]> {
        match self.map.get(key) {
            Some(Entry::Put(val)) => Some(val),
            _ => None,
        }
    }

    pub fn delete(&mut self, key: String) {
        self.size_approx += key.len(); // Tombstone size approximation
        self.map.insert(key, Entry::Delete);
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &Entry)> {
        self.map.iter()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn size_approx(&self) -> usize {
        self.size_approx
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.size_approx = 0;
    }
}

impl Default for Memtable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_distinguishes_tombstone_from_missing() {
        let mut mt = Memtable::new();
        mt.put("a".to_string(), b"1".to_vec());
        mt.delete("a".to_string());

        assert_eq!(mt.lookup("a"), LookupResult::Tombstone);
        assert_eq!(mt.lookup("b"), LookupResult::Missing);
        assert_eq!(mt.get("a"), None);
    }

    #[test]
    fn clear_resets_size() {
        let mut mt = Memtable::new();
        mt.put("a".to_string(), b"12345".to_vec());
        assert!(mt.size_approx() > 0);
        mt.clear();
        assert_eq!(mt.size_approx(), 0);
        assert!(mt.is_empty());
    }
}
