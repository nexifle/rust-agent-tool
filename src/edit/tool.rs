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
            r#"Atomically edit an existing UTF-8 file: one call applies the whole `edits` batch. For separate user-requested changes, call sequentially; advance only on `status:"ok"` or a fresh read confirming a `committed_unverified` write.
Read first. Use its Revision as `rev` and that snapshot's original 1-based inclusive line numbers for every op. Never pair old coordinates with a new `rev`: keep the original `rev` and coordinates for unchanged targets (nonconflicting edits rebase by default), or reread for fresh coordinates.
Generate only new text; reference existing lines. Enclose a block with one `wrap` using full opening and closing lines (handles line breaks, adds indent spaces to nonblank lines).
{"op":"wrap","range":[2,5],"before":"try {","after":"}","indent":2}
Combine blocks with one `compose`. Check both ends of each ref. Refs keep line endings. `join:"exact"` (default) concatenates parts without separators; include needed newlines in text parts. `join:"lines"` fills missing separators between nonempty parts and restores a missing final terminator from the target.
{"op":"compose","range":[2,5],"parts":[{"ref":[4,5]},{"ref":[2,3]}]}
`copy` duplicates; `move` relocates (e.g. {"op":"move","source":[2,5],"after":8}). Moving inside the source is invalid; just before it or at its end is a validated no-op. Keep both source and destination disjoint from other targets. `substitute` needs exactly `expect` literal matches (default 1); `replace` uses new content and preserves a final terminator.
Optional `guard`: all conditions must match exactly (case and whitespace); each value ≤4096 UTF-8 bytes. No uniqueness guarantee. For replace/delete/wrap/compose, `first`/`last` match full boundary lines without endings; `contains` matches a nonempty literal within the target. For insert/copy, `prev` matches the full destination line numbered `after` without its ending; requires `after>0`. No guard on substitute/move.
Keep targets disjoint. Insert/copy before N with `after:N-1` (0 at start). Each insertion point must be unique and outside all other targets including boundaries: [2,5] conflicts with after 1–5. Merge touching insertions via wrap/compose. For mixed endings specify `newline` when generating separators.
Bounded `changes`: `read_required:true` means new coordinates are uncertain; `changes_truncated:true` or `unchanged_truncated:true` mean omissions. Never infer unreported coordinates; reread for exact lines.
For a requested patch/diff, set `feedback:"diff"` on the modifying call; success returns a bounded unified patch or `diff_notice`. `summary` (default) and `minimal` (no position metadata) return no patch. `preview` gives limited verified excerpts if allowed. Never combine `feedback` and legacy `include_diff`.
On conflict/error follow `next`: `revise` corrects the whole batch in the named rev's coordinates; `read_target`/`read_file` require rereading before deciding; `stop` forbids retry. Optional `field` is relative to `edits[edit_index]` or the request root (`""` is the object). For substitute, narrow the range; never raise `expect` just to fit. `committed_unverified` means the write succeeded: `next:verify` requires a fresh read before deciding; never blindly resend."#,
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
