use super::{
    ApplyError, EditCode, EditRefusal, EditSession, EditSink, Failure, Result, compile, diff,
    error,
    input::{self, Feedback},
    outcome::{Channel, EditOutcome, Success, UnverifiedReason},
    preview,
    registry::{self, Registry},
};
use crate::{
    CallContext, ReadNode, ReadSource, Tool, ToolError, ToolOutput, ToolSpec, async_trait,
};
use serde_json::Value;

/// Snapshot-referenced edit tool. The host supplies both read and commit
/// capabilities. Use the same workspace and session as [crate::ReadTool].
pub struct EditTool<H> {
    host: H,
    session: EditSession,
    spec: ToolSpec,
}
impl<H: ReadSource + EditSink> EditTool<H> {
    /// Build the tool and its strict input schema.
    pub fn new(host: H, session: EditSession) -> std::result::Result<Self, ToolError> {
        let spec = ToolSpec::new(
            "edit",
            r#"Atomically edit an existing UTF-8 file: one call applies the whole `edits` batch. Run separately requested steps in order, one real call each. Limit every operation to authorized work still requested; preserve unrelated text.
Read first. Use its Revision as `rev` and that snapshot's original 1-based inclusive line numbers for every op. Never pair old coordinates with a new `rev`: keep the original `rev` and coordinates for unchanged targets (nonconflicting edits rebase by default), or reread for fresh coordinates.
Generate only new text; reference existing lines. Combine blocks with one `compose`. Check both ends of the replaced range and each copied ref separately; exclude unrelated lines.
Find the first and last requested lines in the numbered read. Check that the immediate neighbors are excluded; don't default to the whole file. For one enclosure use one `compose` with `join:"lines"`, one requested opener and one closer only if requested. For an unchanged contiguous body, use one `ref` matching the entire `range`; never split at blank lines or nested indentation. If also reordering intact groups, use one complete `ref` per retained group in requested order, all inside that same enclosure. Apply the requested `indent` to each ref (0–256 spaces on nonblank lines). A leading LF or CRLF in the ref serves as the separator; end the opener with a newline to preserve that blank line.
Refs keep endings. `join:"exact"` (default) adds nothing; supply missing separators. For EOF without newline use exact and unterminated final text as needed. `join:"lines"` fills missing separators between nonempty parts and restores a missing target terminator; it never strips a final ref's newline. Extra separators add blank lines.
`copy` duplicates; `move` relocates (e.g. {"op":"move","source":[2,5],"after":8}). Moving inside the source is invalid; just before it or at its end is a validated no-op. Keep both source and destination disjoint from other targets. `substitute` needs exactly `expect` literal matches (default 1); `replace` uses new content and preserves a final terminator.
Only match spans are written. Searches may overlap but their matches must not. Without `range`, substitute requires host permission to search the whole file and exactly one match (`expect` omitted or 1). The batch allows 4096 splices including identities: one per match, two per move, one per other edit.
Optional `guard`: all conditions must match exactly (case and whitespace); each value ≤4096 UTF-8 bytes. No uniqueness guarantee. For replace/delete/compose, `first`/`last` match full boundary lines without endings; `contains` matches a nonempty literal within the target. For insert/copy, `prev` matches the full destination line numbered `after` without its ending; requires `after>0`. No guard on substitute/move.
Keep targets disjoint. Insert/copy before N with `after:N-1` (0 at start). By default (`boundary:"strict"`), each point must be unique and outside all targets including boundaries: [2,5] conflicts with after 1–5. `boundary:"ordered"` allows insert/copy points together in input order and at replace/delete/compose endpoints, never touching moves or substitute matches. Rebase stays strict. For mixed endings specify `newline` when generating separators.

Syntax examples only (values are not defaults):
{"op":"compose","range":[2,5],"join":"lines","parts":[{"text":"{"},{"ref":[2,5],"indent":2},{"text":"}"}]}
{"op":"compose","range":[2,5],"parts":[{"ref":[4,5]},{"ref":[2,3]}]}

Bounded `changes`: `read_required:true` means new coordinates are uncertain; `changes_truncated:true` or `unchanged_truncated:true` mean omissions. Never infer unreported coordinates; reread for exact lines.
For a requested patch/diff, set `feedback:"diff"` on the modifying call; success returns a bounded unified patch or `diff_notice`. `summary` (default) and `minimal` (no position metadata) return no patch. `preview` gives limited verified excerpts if allowed. Never combine `feedback` and legacy `include_diff`.
On conflict/error follow `next`: `revise` corrects the whole batch in the named rev's coordinates; `read_target`/`read_file` require rereading before deciding; `stop` forbids retry or advancement. Optional `field` is relative to `edits[edit_index]` or the request root (`""` is the object). For substitute, narrow the range; never raise `expect` just to fit. `committed_unverified` means the write succeeded: `next:verify` requires fresh read confirmation before proceeding; never blindly resend.
Consider the next distinct step after `status:"ok"` or confirmed `committed_unverified`. After definite no-write rejection, complete required reads and reassess; only steps independent of that write qualify. Always enforce permissions, user conditions and snapshot rules. Never retry automatically or relabel retries or forbidden actions as new steps.
`ok` confirms application, not the goal. Check against the request; if asked to inspect, reread after writing. Inspection grants no write. Correct only demonstrated discrepancies within the same goal. Finish when all requested work is complete."#,
            input::schema(&session.config),
        )?;
        Ok(Self {
            host,
            session,
            spec,
        })
    }
    /// Tool schema for registration.
    pub fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    /// Execute a transaction, returning the compact JSON result, including
    /// structured errors. Never retry committed_unverified without rereading.
    pub async fn execute(&self, input: &Value) -> Value {
        self.outcome(input).await.render()
    }
    async fn outcome(&self, input: &Value) -> EditOutcome {
        self.transaction(input)
            .await
            .unwrap_or_else(EditOutcome::from)
    }
    async fn load(&self, path: &str, registry: &Registry) -> Result<(crate::FileVersion, String)> {
        match self.host.lookup(path).await {
            Ok(ReadNode::File(file)) => {
                registry
                    .load(&*file.body, file.byte_len, 64 * 1024, Vec::new())
                    .await
            }
            Ok(ReadNode::Absent) => Err(error(EditCode::NotFound, "path not found")),
            Ok(ReadNode::Forbidden) => Err(error(EditCode::Forbidden, "permission denied")),
            Err(_) => Err(error(EditCode::IoError, "Cannot open file")),
            Ok(ReadNode::Directory | ReadNode::OutsideWorkspace) => Err(error(
                EditCode::UnsafePath,
                "Expected an authorized regular file",
            )),
        }
    }
    async fn transaction(&self, input: &Value) -> Result<EditOutcome> {
        let config = &self.session.config;
        let req = input::parse(input, config)?;
        let mut registry = self.session.lock().await;
        let stale = || {
            error(
                EditCode::StaleRevision,
                "Unknown, expired or wrong-file revision",
            )
        };
        let base = registry.get(req.rev).cloned().ok_or_else(stale)?;
        let (version, data) = self.load(req.path, &registry).await?;
        if version.canonical_path != base.version.canonical_path {
            return Err(stale());
        }
        let current = registry.observe(version, data);
        let rebased = current.rev != base.rev;
        if rebased && !req.rebase {
            return Err(registry::with_rev(
                EditCode::StaleRevision,
                "File revision changed",
                &current,
            ));
        }
        let events = registry.chain(&base, &current)?;
        // One authorization covers this immutable head only. Check before
        // compiling *any* edit, including earlier searches in the same batch.
        if let Some(index) = req
            .edits
            .iter()
            .position(|e| matches!(e.op, input::Op::Substitute { range: None, .. }))
        {
            if !self.host.allow_global_search(req.path, &current.version) {
                return Err(error(EditCode::Forbidden, "permission denied"));
            }
            // Every journal event touches the whole-body dependency, even
            // insertion into an empty body or a change subsequently reverted.
            if !events.is_empty() {
                let mut e = registry::with_rev(
                    EditCode::TargetModified,
                    "Target or dependency changed",
                    &current,
                );
                e.diagnostic.edit_index = Some(index);
                return Err(super::at(e, "range"));
            }
        }
        let compiled = compile::batch(&base, &current, &events, &req, config)?;
        let new = compile::apply(&current.data, &compiled.splices, config.max_file_bytes)?;
        let applied = req.edits.len();
        let noop = new == current.data;
        // Projection is strictly downstream of the transaction, including
        // readback. No error or unverified outcome can reach a content channel.
        let committed = if noop {
            None
        } else {
            match self.commit(req.path, &current, &new, &registry).await? {
                Ok(version) => Some(version),
                Err(reason) => return Ok(EditOutcome::CommittedUnverified { applied, reason }),
            }
        };
        let metadata = (req.feedback != Feedback::Minimal)
            .then(|| compile::metadata(&new, &compiled, rebased, noop));
        let channel = match req.feedback {
            Feedback::Minimal | Feedback::Summary => None,
            Feedback::Preview => Some(
                if !self
                    .host
                    .allow_preview(req.path, committed.as_ref().unwrap_or(&current.version))
                {
                    Channel::PreviewNotice("Preview not authorized by host.")
                } else if noop {
                    Channel::Preview(preview::Preview::default())
                } else {
                    Channel::Preview(preview::render(&new, &compiled.splices))
                },
            ),
            Feedback::Diff => Some(
                match diff::unified(
                    req.path,
                    &current.data,
                    &new,
                    &compiled.splices,
                    config.max_diff_bytes,
                ) {
                    Ok(diff) => Channel::Diff(diff),
                    Err(notice) => {
                        let reason = match notice {
                            diff::Notice::TooLong => {
                                format!("Diff exceeds {} bytes.", config.max_diff_bytes)
                            }
                            diff::Notice::Unrepresentable => {
                                "Diff path cannot be represented unambiguously.".to_owned()
                            }
                        };
                        Channel::DiffNotice(format!(
                            "{reason} Before: {} bytes. After: {} bytes.",
                            current.data.len(),
                            new.len()
                        ))
                    }
                },
            ),
        };
        let lines = super::data_lines(&new);
        let head = if let Some(version) = committed {
            registry.store(version, new, Some(current.rev.clone()), compiled.splices)
        } else {
            current
        };
        Ok(EditOutcome::Ok(Success {
            rev: head.rev.clone(),
            applied,
            changed: compiled.changed.len(),
            rebased,
            lines,
            noop,
            metadata,
            channel,
        }))
    }

    async fn commit(
        &self,
        path: &str,
        current: &registry::Snapshot,
        new: &str,
        registry: &Registry,
    ) -> Result<std::result::Result<crate::FileVersion, UnverifiedReason>> {
        if !registry::valid(new)
            || new.starts_with('\u{feff}') != current.data.starts_with('\u{feff}')
        {
            let mut e = error(
                EditCode::PreconditionFailed,
                "Candidate changes encoding or BOM",
            );
            e.diagnostic.reason = Some("bom_changed");
            return Err(e);
        }
        let committed = self
            .host
            .compare_and_swap(path, &current.version, &current.data, new)
            .await
            .map_err(|e| match e {
                ApplyError::Refusal(reason) => refusal_error(reason),
                ApplyError::ConcurrentChange => {
                    error(EditCode::ConcurrentChange, "File changed before commit")
                }
                ApplyError::UnsafePath => {
                    error(EditCode::UnsafePath, "Expected an authorized regular file")
                }
                ApplyError::Metadata => {
                    error(EditCode::MetadataError, "Cannot preserve file metadata")
                }
                ApplyError::Io => error(EditCode::IoError, "Commit failed"),
            })?;
        // F1.5: the single successful CAS is verified once. Causes 1-2 are
        // decided from the CAS result before any readback lookup; only a
        // matching readback publishes a revision.
        let failure = if committed.canonical_path != current.version.canonical_path {
            Some(UnverifiedReason::CanonicalPathChanged)
        } else if committed == current.version {
            Some(UnverifiedReason::StampUnchanged)
        } else {
            match self.load(path, registry).await {
                Ok((version, data)) => {
                    if version != committed {
                        Some(UnverifiedReason::VersionMismatch)
                    } else if data != new {
                        Some(UnverifiedReason::ContentMismatch)
                    } else {
                        None
                    }
                }
                Err(_) => Some(UnverifiedReason::ReadbackFailed),
            }
        };
        Ok(match failure {
            Some(reason) => Err(reason),
            None => Ok(committed),
        })
    }
}

fn refusal_error(reason: EditRefusal) -> Failure {
    let (code, message, fallback) = match reason {
        EditRefusal::Forbidden => return error(EditCode::Forbidden, "permission denied"),
        EditRefusal::NotFound { message } => (EditCode::NotFound, message, "path not found"),
        EditRefusal::Rejected { message } => (EditCode::Rejected, message, "edit rejected"),
    };
    let message = message.trim();
    error(
        code,
        if message.is_empty() {
            fallback
        } else {
            message
        },
    )
}

#[test]
fn diff_limit_counts_utf8_bytes_including_headers() {
    for old in ["é".to_owned(), "é\n".repeat(8192)] {
        let splices = [super::compile::Splice {
            span: 0..old.len(),
            text: "new".to_owned(),
        }];
        let diff = diff::unified("file", &old, "new", &splices, usize::MAX).unwrap();
        assert!(matches!(
            diff::unified("file", &old, "new", &splices, diff.len() - 1),
            Err(diff::Notice::TooLong)
        ));
        assert_eq!(
            diff::unified("file", &old, "new", &splices, diff.len()).unwrap(),
            diff
        );
    }
}

#[test]
fn large_diff_separates_unterminated_lines() {
    let old = "a\n".repeat(8192) + "old";
    let splices = [super::compile::Splice {
        span: 0..old.len(),
        text: "new".to_owned(),
    }];
    let diff = diff::unified("file", &old, "new", &splices, usize::MAX).unwrap();
    assert!(
        diff.ends_with("-old\n\\ No newline at end of file\n+new\n\\ No newline at end of file\n")
    );
}

#[async_trait]
impl<H: ReadSource + EditSink + 'static> Tool for EditTool<H> {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    async fn call(
        &self,
        _ctx: &CallContext,
        input: Value,
    ) -> std::result::Result<ToolOutput, ToolError> {
        let result = self.outcome(&input).await;
        let is_error = result.is_error();
        let body = result.render().to_string();
        Ok(if !is_error {
            ToolOutput::text(body)
        } else {
            ToolOutput::error_text(body)
        })
    }
}
