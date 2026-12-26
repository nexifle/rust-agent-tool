use super::{
    ApplyError, EditRefusal, EditSession, EditSink, Result, compile, error, input,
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
            r#"Edit an existing UTF-8 file atomically. Read first. Use its Revision as rev and original 1-based inclusive line numbers throughout the batch. Every operation uses that one base snapshot. Each `rev` identifies a snapshot; its line numbers refer to that snapshot. After an edit, do not reuse the old line numbers with the new `rev`. Keep using the original `rev` for targets the other edits did not change (default rebase maps those coordinates), or read again to get fresh line numbers.
Generate only new text. Reference existing lines:
- To enclose a block, use ONE wrap with the full opening and closing lines. It handles line breaks and adds indent spaces to nonblank lines. Example:
{"op":"wrap","range":[2,5],"before":"try {","after":"}","indent":2}
- To reorder or combine blocks, use ONE compose. Check both ends of each ref. Parts concatenate exactly. Refs retain line endings. Include needed newlines in text parts. Example:
{"op":"compose","range":[2,5],"parts":[{"ref":[4,5]},{"ref":[2,3]}]}
- Use copy to duplicate lines, substitute for exactly expect literal matches, replace for new content (preserves a final terminator).
Keep target ranges disjoint. To insert or copy before line N use after N-1 (0 at start). Each insertion point must be unique and outside every other target, including both boundaries. For target [2,5], after 1 through 5 conflict. Merge touching insertions into the target with wrap or compose.
For mixed line endings specify newline when wrapping. Nonconflicting changes rebase by default. On conflict reread and revise the batch. A result may include a bounded `changes` list: `read_required:true` means new coordinates cannot be stated safely, and `changes_truncated:true` or `unchanged_truncated:true` mean entries were omitted. Never infer coordinates that were not reported; read again for exact lines. Keep include_diff off unless needed.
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
        let meta = compile::metadata(
            &new,
            &compiled.changed,
            rebased,
            noop,
            &compiled.unchanged,
            compiled.unchanged_total,
        );
        let changed_count = compiled.splices.len();
        let splices = compiled.splices;
        let mut result = json!({"status":"ok","rev":current.rev,"applied":applied,"changed":changed_count,"rebased":rebased,"lines":super::data_lines(&new)});
        if let Value::Object(map) = &mut result {
            map.extend(meta);
        }
        if noop {
            result["noop"] = json!(true);
        }
        if req.include_diff {
            match unified(req.path, &current.data, &new, config.max_diff_bytes) {
                Some(diff) => result["diff"] = Value::String(diff),
                None => {
                    result["diff_notice"] = json!(format!(
                        "Diff exceeds {} bytes. Before: {} bytes. After: {} bytes.",
                        config.max_diff_bytes,
                        current.data.len(),
                        new.len()
                    ))
                }
            }
        }
        if noop {
            return Ok(result);
        }
        if !registry::valid(&new)
            || new.starts_with('\u{feff}') != current.data.starts_with('\u{feff}')
        {
            let mut e = error("PRECONDITION_FAILED", "Candidate changes encoding or BOM");
            e["reason"] = json!("bom_changed");
            e["next"] = json!("revise");
            return Err(e);
        }
        let committed = self
            .host
            .compare_and_swap(req.path, &current.version, &current.data, &new)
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
            match self.load(req.path, &registry).await {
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
            return Ok(json!({
                "status":"committed_unverified",
                "rev":null,
                "applied":applied,
                "warnings":["Commit succeeded but verification failed. Read again before editing."],
                "committed":true,
                "reason":reason,
                "next":"verify"
            }));
        }
        let head = registry.store(committed, new, Some(current.rev.clone()), splices);
        result["rev"] = json!(head.rev);
        Ok(result)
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

// Stop both renderers before allocating an oversized diff.
struct DiffBuffer {
    text: String,
    limit: usize,
}

impl std::fmt::Write for DiffBuffer {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        if s.len() > self.limit - self.text.len() {
            return Err(std::fmt::Error);
        }
        self.text.push_str(s);
        Ok(())
    }
}

fn unified(path: &str, old: &str, new: &str, limit: usize) -> Option<String> {
    use std::fmt::Write;
    if old == new {
        return Some(String::new());
    }
    let mut out = DiffBuffer {
        text: String::new(),
        limit,
    };
    let a = old.lines().count();
    let b = new.lines().count();
    // Bound line-index memory and worst-case diff search on adversarial inputs.
    // Above the threshold, use a deterministic whole-file hunk instead.
    if a.saturating_add(b) <= 8192 {
        write!(
            out,
            "{}",
            similar::TextDiff::from_lines(old, new)
                .unified_diff()
                .header(path, path)
                .missing_newline_hint(false)
        )
        .ok()?;
        return Some(out.text);
    }
    let range = |n: usize| {
        if n == 0 {
            "0,0".into()
        } else {
            format!("1,{n}")
        }
    };
    write!(
        out,
        "--- {path}\n+++ {path}\n@@ -{} +{} @@\n",
        range(a),
        range(b)
    )
    .ok()?;
    for (sign, data) in [('-', old), ('+', new)] {
        for line in data.split_inclusive('\n') {
            write!(out, "{sign}{line}").ok()?;
            if !line.ends_with('\n') {
                out.write_char('\n').ok()?;
            }
        }
    }
    Some(out.text)
}
#[test]
fn diff_limit_counts_utf8_bytes_including_headers() {
    for old in ["é".to_owned(), "é\n".repeat(8192)] {
        let diff = unified("file", &old, "new", usize::MAX).unwrap();
        assert_eq!(unified("file", &old, "new", diff.len() - 1), None);
        assert_eq!(unified("file", &old, "new", diff.len()), Some(diff));
    }
}

#[test]
fn large_diff_separates_unterminated_lines() {
    let old = "a\n".repeat(8192) + "old";
    let diff = unified("file", &old, "new", usize::MAX).unwrap();
    assert!(diff.ends_with("-old\n+new\n"));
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
