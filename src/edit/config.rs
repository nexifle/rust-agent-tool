/// Resource bounds for one session. All limits must be positive.
#[derive(Debug, Clone, Copy)]
pub struct EditConfig {
    /// FIFO count bound.
    pub max_snapshots: usize,
    /// Total retained file and journal payload bytes (always keep newest snapshot).
    pub max_snapshot_bytes: usize,
    /// Per file, expanded batch, and output byte limit.
    pub max_file_bytes: usize,
    /// Maximum UTF-8 bytes in an optional unified diff, before JSON escaping.
    pub max_diff_bytes: usize,
    /// Operations per transaction.
    pub max_edits: usize,
    /// Parts per compose operation.
    pub max_parts: usize,
}
impl Default for EditConfig {
    fn default() -> Self {
        Self {
            max_snapshots: 128,
            max_snapshot_bytes: 128 << 20,
            max_file_bytes: 16 << 20,
            max_diff_bytes: 256 << 10,
            max_edits: 256,
            max_parts: 1024,
        }
    }
}
