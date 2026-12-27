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
/// An expected host refusal. Messages are shown to the model, so include
/// only guidance that the current principal is allowed to see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditRefusal {
    /// The requested file does not exist.
    NotFound {
        /// A blank reason defaults to "path not found".
        message: String,
    },
    /// The principal lacks permission.
    Forbidden,
    /// A host policy prevents this edit, for example a pending approval.
    Rejected {
        /// A blank reason defaults to "edit rejected".
        message: String,
    },
}

/// A rejected commit. The host must leave the file untouched on error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    /// Report a policy decision or permission denial to the model.
    Refusal(EditRefusal),
    /// The expected file, bytes or generation changed.
    ConcurrentChange,
    /// Containment, symlink or file-type checks failed.
    UnsafePath,
    /// Owner, group or mode could not be preserved.
    Metadata,
    /// An I/O operation failed before commit.
    Io,
}
/// Atomic commit capability, paired with [crate::ReadSource] on the same host.
#[crate::async_trait]
pub trait EditSink: Send + Sync {
    /// Explicitly authorize a range-free substitute for this principal, path
    /// and exact current version, including search and disclosure of match
    /// locations throughout the file. Defaults to denial (FORBIDDEN). Neither
    /// a read (even a full one), preview nor diff permission implies this grant.
    /// Decide synchronously without I/O or re-entering the session. This does
    /// not replace authorization in compare_and_swap.
    fn allow_global_search(&self, _path: &str, _version: &FileVersion) -> bool {
        false
    }
    /// May this principal see bounded excerpts of the verified result at
    /// `path` and this exact `version`? Defaults to denial, which returns a
    /// summary with a notice and does not cancel the edit. Called only for
    /// preview on success, including byte-identical no-ops (current version).
    /// Decide synchronously without I/O or re-entering this session. This
    /// does not control the separate, existing unified diff channel.
    fn allow_preview(&self, _path: &str, _version: &FileVersion) -> bool {
        false
    }
    /// Re-resolve and authorize an existing regular non-symlink file inside the
    /// workspace with exactly one hard link. Under writer coordination, compare
    /// canonical identity, stamp and raw UTF-8 bytes (including BOM) with
    /// `expected` and `before`. Only on a match, atomically replace the file
    /// with `after`, preserving ownership and permissions. A separate check
    /// and rename cannot guarantee atomicity if other writers can intervene.
    ///
    /// Return the same canonical path and a fresh stamp. Until the next write,
    /// [`FileBody::version`](crate::FileBody::version) must return that exact
    /// version. A mismatch on readback yields `committed_unverified` even if
    /// the bytes match.
    async fn compare_and_swap(
        &self,
        path: &str,
        expected: &FileVersion,
        before: &str,
        after: &str,
    ) -> Result<FileVersion, ApplyError>;
}
