use super::{
    ApplyError, EditRefusal, EditSession, EditSink, Result, compile, diff, error,
    input::{self, Feedback},
    preview,
    registry::{self, Registry},
};
use crate::{
    CallContext, ReadNode, ReadSource, Tool, ToolError, ToolOutput, ToolSpec, async_trait,
};
use serde_json::{Value, json};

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
            r#"Edit an existing UTF-8 file. One call applies all `edits` as one atomic batch. If the user requests separate changes, make separate calls in sequence. Follow `next` to recover from errors or conflicts. Move on to the next change only after `status:"ok"` or a fresh read confirms the change after `committed_unverified`.
Read first. Use its Revision as `rev`. All operations in a batch use that snapshot's original 1-based inclusive line numbers. Never pair old line numbers with a new `rev`. For unchanged targets, keep the original `rev` and coordinates (default rebase), or read again for fresh line numbers.
Generate only new text. Reference existing lines:
- To enclose a block, use ONE wrap with the full opening and closing lines. It handles line breaks and adds indent spaces to nonblank lines. Example:
{"op":"wrap","range":[2,5],"before":"try {","after":"}","indent":2}
- To combine blocks, use ONE compose. Check both ends of each ref. Refs retain line endings. Parts concatenate exactly by default; include needed newlines in text parts. With `join:"lines"`, insert missing separators between nonempty parts and restore a missing final terminator from the target. Example:
{"op":"compose","range":[2,5],"parts":[{"ref":[4,5]},{"ref":[2,3]}]}
- Use copy to duplicate lines or move to relocate them: {"op":"move","source":[2,5],"after":8}. For move, after inside the source is invalid; just before it or at its end is a validated no-op. Both source and destination must be disjoint from other targets.
- Use substitute for exactly `expect` literal matches (default 1), replace for new content (preserves a final terminator).
- Optional `guard`: all supplied conditions must match, with exact case and whitespace. For replace/delete/wrap/compose, `first` and `last` match full boundary lines without line endings, and `contains` matches a nonempty literal within the target. For insert/copy, `prev` matches the full destination line numbered `after` (without its line ending); `after` must be greater than 0. No guard on substitute or move. Each guard value is limited to 4096 UTF-8 bytes. Guards do not guarantee uniqueness.
Keep target ranges disjoint. To insert or copy before line N use after N-1 (0 at start). Each insertion point must be unique and outside every other target, including both boundaries. For target [2,5], after 1 through 5 conflict. Merge touching insertions into the target with wrap or compose.
For mixed line endings specify newline when generating separators. Nonconflicting changes rebase by default. On conflict reread and revise the batch. A result may include a bounded `changes` list: `read_required:true` means new coordinates cannot be stated safely, and `changes_truncated:true` or `unchanged_truncated:true` mean entries were omitted. Never infer coordinates that were not reported; read again for exact lines.
If the user wants a patch or diff, set `feedback:"diff"` on the call that changes the file. On success this returns a bounded unified patch or `diff_notice`. Neither `summary` (default) nor `minimal` (no position metadata) returns a patch. `preview` gives limited verified excerpts if allowed. Never combine `feedback` with the legacy `include_diff` alias.
For conflict/error results, follow `next`. `revise`: correct the whole batch using coordinates for the rev you name; `read_target`/`read_file`: reread before deciding; `stop`: do not retry. `field` is optional, relative to `edits[edit_index]` or the request root ("" means the object). For `substitute`, narrow the range; never raise `expect` just to fit. `committed_unverified` means the write succeeded: `next: verify` requires a fresh read before deciding; never blindly resend."#,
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
        self.transaction(input).await.unwrap_or_else(|e| e)
    }
    async fn load(&self, path: &str, registry: &Registry) -> Result<(crate::FileVersion, String)> {
        match self.host.lookup(path).await {
            Ok(ReadNode::File(file)) => {
                registry
                    .load(&*file.body, file.byte_len, 64 * 1024, Vec::new())
                    .await
            }
            Ok(ReadNode::Absent) => Err(error("NOT_FOUND", "path not found")),
            Ok(ReadNode::Forbidden) => Err(error("FORBIDDEN", "permission denied")),
            Err(_) => Err(error("IO_ERROR", "Cannot open file")),
            Ok(ReadNode::Directory | ReadNode::OutsideWorkspace) => {
                Err(error("UNSAFE_PATH", "Expected an authorized regular file"))
            }
        }
    }
    async fn transaction(&self, input: &Value) -> Result<Value> {
        let config = &self.session.config;
        let req = input::parse(input, config)?;
        let mut registry = self.session.lock().await;
        let stale = || error("STALE_REVISION", "Unknown, expired or wrong-file revision");
        let base = registry.get(req.rev).cloned().ok_or_else(stale)?;
        let (version, data) = self.load(req.path, &registry).await?;
        if version.canonical_path != base.version.canonical_path {
            return Err(stale());
        }
        let current = registry.observe(version, data);
        let rebased = current.rev != base.rev;
        if rebased && !req.rebase {
            return Err(registry::with_rev(
                "STALE_REVISION",
                "File revision changed",
                &current,
            ));
        }
        let events = registry.chain(&base, &current)?;
        let compiled = compile::batch(&base, &current, &events, &req, config)?;
        let new = compile::apply(&current.data, &compiled.splices, config.max_file_bytes)?;
        let applied = req.edits.len();
        let noop = new == current.data;
        // Projection is strictly downstream of the transaction, including
        // readback. No error or unverified outcome can reach a content channel.
        let committed = if noop {
            None
        } else {
            Some(
                self.commit(req.path, &current, &new, &registry, applied)
                    .await?,
            )
        };
        let mut result = json!({"status":"ok","rev":current.rev,"applied":applied,"changed":compiled.changed.len(),"rebased":rebased,"lines":super::data_lines(&new)});
        if noop {
            result["noop"] = json!(true);
        }
        if req.feedback != Feedback::Minimal {
            result
                .as_object_mut()
                .unwrap()
                .extend(compile::metadata(&new, &compiled, rebased, noop));
        }
        match req.feedback {
            Feedback::Minimal | Feedback::Summary => {}
            Feedback::Preview => {
                if !self
                    .host
                    .allow_preview(req.path, committed.as_ref().unwrap_or(&current.version))
                {
                    result["preview_notice"] = json!("Preview not authorized by host.");
                } else if noop {
                    result["preview"] = json!([]);
                } else {
                    preview::render(&mut result, &new, &compiled.splices);
                }
            }
            Feedback::Diff => match diff::unified(
                req.path,
                &current.data,
                &new,
                &compiled.splices,
                config.max_diff_bytes,
            ) {
                Ok(diff) => result["diff"] = Value::String(diff),
                Err(notice) => {
                    let reason = match notice {
                        diff::Notice::TooLong => {
                            format!("Diff exceeds {} bytes.", config.max_diff_bytes)
                        }
                        diff::Notice::Unrepresentable => {
                            "Diff path cannot be represented unambiguously.".to_owned()
                        }
                    };
                    result["diff_notice"] = json!(format!(
                        "{reason} Before: {} bytes. After: {} bytes.",
                        current.data.len(),
                        new.len()
                    ));
                }
            },
        }
        if let Some(version) = committed {
            let head = registry.store(version, new, Some(current.rev.clone()), compiled.splices);
            result["rev"] = json!(head.rev);
        }
        Ok(result)
    }

    async fn commit(
        &self,
        path: &str,
        current: &registry::Snapshot,
        new: &str,
        registry: &Registry,
        applied: usize,
    ) -> Result<crate::FileVersion> {
        if !registry::valid(new)
            || new.starts_with('\u{feff}') != current.data.starts_with('\u{feff}')
        {
            let mut e = error("PRECONDITION_FAILED", "Candidate changes encoding or BOM");
            e["reason"] = json!("bom_changed");
            e["next"] = json!("revise");
            return Err(e);
        }
        let committed = self
            .host
            .compare_and_swap(path, &current.version, &current.data, new)
            .await
            .map_err(|e| match e {
                ApplyError::Refusal(reason) => refusal_error(reason),
                ApplyError::ConcurrentChange => {
                    error("CONCURRENT_CHANGE", "File changed before commit")
                }
                ApplyError::UnsafePath => {
                    error("UNSAFE_PATH", "Expected an authorized regular file")
                }
                ApplyError::Metadata => error("METADATA_ERROR", "Cannot preserve file metadata"),
                ApplyError::Io => error("IO_ERROR", "Commit failed"),
            })?;
        // F1.5: the single successful CAS is verified once. Causes 1-2 are
        // decided from the CAS result before any readback lookup; only a
        // matching readback publishes a revision.
        let failure = if committed.canonical_path != current.version.canonical_path {
            Some("canonical_path_changed")
        } else if committed == current.version {
            Some("stamp_unchanged")
        } else {
            match self.load(path, registry).await {
                Ok((version, data)) => {
                    if version != committed {
                        Some("version_mismatch")
                    } else if data != new {
                        Some("content_mismatch")
                    } else {
                        None
                    }
                }
                Err(_) => Some("readback_failed"),
            }
        };
        if let Some(reason) = failure {
            return Err(json!({
                "status":"committed_unverified",
                "rev":null,
                "applied":applied,
                "warnings":["Commit succeeded but verification failed. Read again before editing."],
                "committed":true,
                "reason":reason,
                "next":"verify"
            }));
        }
        Ok(committed)
    }
}

fn refusal_error(reason: EditRefusal) -> Value {
    let (code, message, fallback) = match reason {
        EditRefusal::Forbidden => return error("FORBIDDEN", "permission denied"),
        EditRefusal::NotFound { message } => ("NOT_FOUND", message, "path not found"),
        EditRefusal::Rejected { message } => ("REJECTED", message, "edit rejected"),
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
        let result = self.execute(&input).await;
        let body = result.to_string();
        Ok(if result["status"] == "ok" {
            ToolOutput::text(body)
        } else {
            ToolOutput::error_text(body)
        })
    }
}
