/// Trusted host metadata for a stable, immutable file view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileVersion {
    /// Canonical workspace file key, identical across aliases.
    pub canonical_path: String,
    /// Unique generation incorporating file identity. Must change even on
    /// replacement or restoration to identical bytes; a content hash is insufficient.
    pub stamp: String,
}
impl FileVersion {
    /// Constructs a version from trusted host metadata, never from tool input.
    pub fn new(canonical_path: impl Into<String>, stamp: impl Into<String>) -> Self {
        Self {
            canonical_path: canonical_path.into(),
            stamp: stamp.into(),
        }
    }
}
/// A rejected commit. The host must leave the file untouched on error.
#[derive(Debug, Clone, Copy)]
pub enum ApplyError {
    /// The expected file, bytes or generation changed.
    ConcurrentChange,
    /// Containment, authorization, symlink or file-type checks failed.
    UnsafePath,
    /// Owner, group or mode could not be preserved.
    Metadata,
    /// An I/O operation failed before commit.
    Io,
}
/// Atomic commit capability, paired with [crate::ReadSource] on the same host.
#[crate::async_trait]
pub trait EditSink: Send + Sync {
    /// Re-resolve and authorize an existing regular non-symlink file inside the
    /// workspace with exactly one hard link. Under writer coordination, compare canonical identity, stamp and
    /// raw UTF-8 bytes (including BOM) with expected and before. Only on a match,
    /// atomically replace with after, preserving ownership and permissions, returning the new
    /// version. A standalone check followed by rename is NOT compare-and-swap.
    async fn compare_and_swap(
        &self,
        path: &str,
        expected: &FileVersion,
        before: &str,
        after: &str,
    ) -> Result<FileVersion, ApplyError>;
}
