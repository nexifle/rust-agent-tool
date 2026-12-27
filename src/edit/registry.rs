use super::{EditCode, Failure};
use super::{
    EditConfig, FileVersion, Result,
    compile::{Splice, apply},
    error, limit_exceeded,
};
use crate::{FileBody, ToolError};
use async_lock::{Mutex, MutexGuard};
#[cfg(test)]
use serde_json::json;
use std::{collections::VecDeque, sync::Arc};

/// Share clones between read and edit tools. Do not reuse across principals,
/// workspaces or agent sessions. Calls serialize including host I/O: hooks must
/// not re-enter the same session.
#[derive(Clone)]
pub struct EditSession {
    pub(super) config: EditConfig,
    inner: Arc<Mutex<Registry>>,
}
impl std::fmt::Debug for EditSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EditSession")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}
impl EditSession {
    /// Creates an empty registry with a random revision namespace.
    /// Returns an error for invalid limits or if randomness is unavailable.
    pub fn new(config: EditConfig) -> std::result::Result<Self, ToolError> {
        if [
            config.max_file_bytes,
            config.max_diff_bytes,
            config.max_edits,
            config.max_parts,
            config.max_snapshots,
        ]
        .contains(&0)
            || config.max_snapshot_bytes < config.max_file_bytes
            || config.max_file_bytes > u32::MAX as usize
        {
            return Err(ToolError::spec_invalid(
                "Edit limits must be positive, file size must fit u32 and the snapshot budget",
            ));
        }
        let mut seed = [0; 8];
        getrandom::fill(&mut seed)
            .map_err(|_| ToolError::spec_invalid("Cannot initialize edit session"))?;
        let registry = Registry {
            config,
            prefix: u64::from_ne_bytes(seed),
            counter: 0,
            snapshots: VecDeque::new(),
            bytes: 0,
        };
        Ok(Self {
            config,
            inner: Arc::new(Mutex::new(registry)),
        })
    }
    pub(crate) async fn lock(&self) -> MutexGuard<'_, Registry> {
        self.inner.lock().await
    }
}

pub(crate) struct Registry {
    config: EditConfig,
    prefix: u64,
    counter: u64,
    snapshots: VecDeque<Arc<Snapshot>>,
    bytes: u128,
}
#[derive(Clone)]
pub(crate) struct Snapshot {
    pub rev: String,
    pub data: String,
    pub version: FileVersion,
    parent: Option<String>,
    journal: Vec<Splice>,
}
impl Snapshot {
    fn cost(&self) -> u128 {
        self.data.len() as u128
            + self
                .journal
                .iter()
                .map(|s| s.text.len() as u128)
                .sum::<u128>()
    }
    pub fn body(&self) -> &str {
        self.data.strip_prefix('\u{feff}').unwrap_or(&self.data)
    }
    pub fn bom(&self) -> usize {
        self.data.len() - self.body().len()
    }
    pub fn boundary(&self, i: usize) -> bool {
        i == self.bom()
            || i == self.data.len()
            || (i > 0 && self.data.as_bytes().get(i - 1) == Some(&b'\n'))
    }
}

pub(super) fn valid(text: &str) -> bool {
    !text.contains('\0')
        && text
            .match_indices('\r')
            .all(|(i, _)| text.as_bytes().get(i + 1) == Some(&b'\n'))
}
impl Registry {
    pub(super) fn get(&self, rev: &str) -> Option<&Arc<Snapshot>> {
        self.snapshots.iter().rev().find(|s| s.rev == rev)
    }
    pub(super) fn store(
        &mut self,
        version: FileVersion,
        data: String,
        parent: Option<String>,
        journal: Vec<Splice>,
    ) -> Arc<Snapshot> {
        self.counter += 1;
        let rev = format!("{:016x}-{:x}", self.prefix, self.counter);
        let snapshot = Arc::new(Snapshot {
            rev,
            data,
            version,
            parent,
            journal,
        });
        self.bytes += snapshot.cost();
        self.snapshots.push_back(snapshot);
        while self.snapshots.len() > 1
            && (self.snapshots.len() > self.config.max_snapshots
                || self.bytes > self.config.max_snapshot_bytes as u128)
        {
            let evicted = self.snapshots.pop_front().unwrap();
            self.bytes -= evicted.cost();
            // Other paths can be interleaved. A journal without its parent
            // cannot be replayed from any retained revision.
            for child in &mut self.snapshots {
                if child.parent.as_ref() == Some(&evicted.rev) {
                    let child = Arc::make_mut(child);
                    self.bytes -= child.cost() - child.data.len() as u128;
                    child.parent = None;
                    child.journal = Vec::new();
                }
            }
        }
        self.snapshots.back().unwrap().clone()
    }
    pub(super) fn chain<'a>(
        &'a self,
        base: &Snapshot,
        current: &'a Snapshot,
    ) -> Result<Vec<&'a Splice>> {
        let mut child = current;
        let mut batches = Vec::new();
        while child.rev != base.rev {
            let Some(parent) = &child.parent else {
                return Err(with_rev(
                    EditCode::ExternalChange,
                    "Untracked file change or unavailable journal",
                    current,
                ));
            };
            let parent = self.get(parent).ok_or_else(|| {
                with_rev(
                    EditCode::StaleRevision,
                    "Journal history was evicted",
                    current,
                )
            })?;
            if apply(&parent.data, &child.journal, self.config.max_file_bytes)? != child.data {
                return Err(error(EditCode::InternalError, "Journal integrity failure"));
            }
            batches.push(&child.journal);
            child = parent;
        }
        Ok(batches.into_iter().rev().flatten().collect())
    }
    pub(crate) async fn load(
        &self,
        body: &dyn FileBody,
        len: u64,
        chunk: usize,
        mut bytes: Vec<u8>,
    ) -> Result<(FileVersion, String)> {
        let version = body
            .version()
            .filter(|v| !v.canonical_path.is_empty() && !v.stamp.is_empty())
            .ok_or_else(|| error(EditCode::UnsafePath, "A trusted file version is required"))?;
        if len > self.config.max_file_bytes as u64 {
            return Err(limit_exceeded("file", self.config.max_file_bytes, len));
        }
        bytes.reserve_exact(len as usize - bytes.len());
        while bytes.len() < len as usize {
            let want = chunk.min(len as usize - bytes.len());
            let part = body
                .read_at(bytes.len() as u64, want)
                .await
                .map_err(|_| error(EditCode::IoError, "File read failed"))?;
            if part.len() != want {
                return Err(error(EditCode::IoError, "Incomplete file read"));
            }
            bytes.extend(part);
        }
        let data = String::from_utf8(bytes)
            .ok()
            .filter(|s| valid(s))
            .ok_or_else(|| {
                error(
                    EditCode::UnsupportedEncoding,
                    "Expected UTF-8 without bare CR or NUL",
                )
            })?;
        Ok((version, data))
    }
    pub(crate) fn observe(&mut self, version: FileVersion, data: String) -> Arc<Snapshot> {
        if let Some(head) = self
            .snapshots
            .iter()
            .rev()
            .find(|s| s.version.canonical_path == version.canonical_path)
            && head.version == version
            && head.data == data
        {
            return head.clone();
        }
        self.store(version, data, None, Vec::new())
    }
}
#[test]
fn eviction_drops_unreachable_journal_with_parent() {
    let config = EditConfig {
        max_file_bytes: 4,
        max_snapshot_bytes: 4,
        ..EditConfig::default()
    };
    let session = EditSession::new(config).unwrap();
    let mut registry = session.inner.try_lock().unwrap();
    let base = registry.observe(FileVersion::new("a", "1"), "a".into());
    let input = json!({"path":"a", "rev":base.rev,
        "edits":[{"op":"replace", "range":[1,1], "text":"abcd"}]});
    let request = super::input::parse(&input, &config).unwrap();
    let journal = super::compile::batch(&base, &base, &[], &request, &config)
        .unwrap()
        .splices;
    let head = registry.store(
        FileVersion::new("a", "2"),
        "abcd".into(),
        Some(base.rev.clone()),
        journal,
    );
    assert_eq!(registry.bytes, 4);
    assert!(registry.get(&base.rev).is_none());
    assert!(head.parent.is_none() && head.journal.is_empty());
    assert_eq!(registry.get(&head.rev).unwrap().data, "abcd");
}

pub(super) fn with_rev(code: EditCode, msg: &str, current: &Snapshot) -> Failure {
    let mut err = error(code, msg);
    err.diagnostic.rev = Some(current.rev.clone());
    err
}
