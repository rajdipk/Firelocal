/// Statistics from a compaction run. The merge itself is implemented by
/// `FireLocal::compact`, which owns the SST readers and storage handle.
#[derive(Debug, Default, Clone)]
pub struct CompactionStats {
    pub files_before: usize,
    pub files_after: usize,
    pub entries_before: usize,
    pub entries_after: usize,
    pub tombstones_removed: usize,
    pub size_before: u64,
    pub size_after: u64,
}

impl CompactionStats {
    pub fn size_reduction(&self) -> u64 {
        self.size_before.saturating_sub(self.size_after)
    }

    pub fn size_reduction_percent(&self) -> f64 {
        if self.size_before == 0 {
            0.0
        } else {
            (self.size_reduction() as f64 / self.size_before as f64) * 100.0
        }
    }
}
