use crate::store::io::Storage;
use crate::store::wal::WalOp;
use crate::FireLocal;
use std::collections::HashMap;
use std::io;
use uuid::Uuid;

/// WriteBatch allows batching multiple write operations into a single atomic commit
pub struct WriteBatch {
    operations: Vec<BatchOperation>,
    batch_id: String,
}

#[derive(Debug, Clone)]
pub enum BatchOperation {
    Set { path: String, data: Vec<u8> },
    Update { path: String, data: Vec<u8> },
    Delete { path: String },
}

impl BatchOperation {
    pub fn path(&self) -> &str {
        match self {
            BatchOperation::Set { path, .. } => path,
            BatchOperation::Update { path, .. } => path,
            BatchOperation::Delete { path } => path,
        }
    }

    pub fn data_len(&self) -> usize {
        match self {
            BatchOperation::Set { data, .. } | BatchOperation::Update { data, .. } => data.len(),
            BatchOperation::Delete { .. } => 0,
        }
    }

    pub(crate) fn to_wal_op(&self) -> WalOp {
        match self {
            BatchOperation::Set { path, data } | BatchOperation::Update { path, data } => {
                WalOp::Put {
                    key: path.clone(),
                    value: data.clone(),
                }
            }
            BatchOperation::Delete { path } => WalOp::Delete { key: path.clone() },
        }
    }
}

impl WriteBatch {
    /// Create a new write batch
    pub fn new() -> Self {
        Self {
            operations: Vec::new(),
            batch_id: Uuid::new_v4().to_string(),
        }
    }

    /// Add a set operation to the batch
    pub fn set(&mut self, path: String, data: Vec<u8>) -> &mut Self {
        self.operations.push(BatchOperation::Set { path, data });
        self
    }

    /// Add an update operation to the batch
    pub fn update(&mut self, path: String, data: Vec<u8>) -> &mut Self {
        self.operations.push(BatchOperation::Update { path, data });
        self
    }

    /// Add a delete operation to the batch
    pub fn delete(&mut self, path: String) -> &mut Self {
        self.operations.push(BatchOperation::Delete { path });
        self
    }

    /// Get the batch ID
    pub fn batch_id(&self) -> &str {
        &self.batch_id
    }

    /// Get the operations in this batch
    pub fn operations(&self) -> &[BatchOperation] {
        &self.operations
    }

    /// Get the number of operations
    pub fn len(&self) -> usize {
        self.operations.len()
    }

    /// Check if batch is empty
    pub fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }
}

impl Default for WriteBatch {
    fn default() -> Self {
        Self::new()
    }
}

/// A read-write transaction with optimistic concurrency control. Created by
/// [`FireLocal::run_transaction`]; reads record the document version they
/// observed, and the commit is rejected (and retried) if any read document
/// changed before commit.
pub struct Transaction<'a, S: Storage> {
    db: &'a FireLocal<S>,
    reads: HashMap<String, Option<u64>>, // path -> version observed at read
    writes: Vec<BatchOperation>,
}

impl<'a, S: Storage> Transaction<'a, S> {
    pub(crate) fn new(db: &'a FireLocal<S>) -> Self {
        Self {
            db,
            reads: HashMap::new(),
            writes: Vec::new(),
        }
    }

    /// Read a document inside the transaction. Reads-your-writes: data
    /// staged with `set`/`update`/`delete` in this transaction is visible.
    pub fn get(&mut self, path: &str) -> io::Result<Option<Vec<u8>>> {
        for op in self.writes.iter().rev() {
            match op {
                BatchOperation::Set { path: p, data }
                | BatchOperation::Update { path: p, data }
                    if p == path =>
                {
                    return Ok(Some(data.clone()));
                }
                BatchOperation::Delete { path: p } if p == path => return Ok(None),
                _ => {}
            }
        }

        let value = self.db.get(path)?;
        self.reads
            .insert(path.to_string(), self.db.version_of(path));
        Ok(value)
    }

    /// Stage a set operation.
    pub fn set(&mut self, path: String, data: Vec<u8>) {
        self.writes.push(BatchOperation::Set { path, data });
    }

    /// Stage an update operation.
    pub fn update(&mut self, path: String, data: Vec<u8>) {
        self.writes.push(BatchOperation::Update { path, data });
    }

    /// Stage a delete operation.
    pub fn delete(&mut self, path: String) {
        self.writes.push(BatchOperation::Delete { path });
    }

    pub(crate) fn into_parts(self) -> (HashMap<String, Option<u64>>, Vec<BatchOperation>) {
        (self.reads, self.writes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_write_batch() {
        let mut batch = WriteBatch::new();
        batch
            .set("users/alice".to_string(), b"alice_data".to_vec())
            .set("users/bob".to_string(), b"bob_data".to_vec())
            .delete("users/charlie".to_string());

        assert_eq!(batch.len(), 3);
        assert!(!batch.is_empty());
        assert!(!batch.batch_id().is_empty());
    }
}
