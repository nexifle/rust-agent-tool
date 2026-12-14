use super::{
    ApplyError, EditSession, EditSink, Result, compile, error, input,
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
            r#"Edit an existing UTF-8 file atomically. Read first. Use its Revision as rev and original 1-based inclusive line numbers throughout the batch.
Generate only new text. Reference existing lines:
- To enclose a block, use ONE wrap with the full opening and closing lines. It handles line breaks and adds indent spaces to nonblank lines. Example:
{"op":"wrap","range":[2,5],"before":"try {","after":"}","indent":2}
- To reorder or combine blocks, use ONE compose. Check both ends of each ref. Parts concatenate exactly. Refs retain line endings. Include needed newlines in text parts. Example:
{"op":"compose","range":[2,5],"parts":[{"ref":[4,5]},{"ref":[2,3]}]}
- Use copy to duplicate lines, substitute for exactly expect literal matches, replace for new content (preserves a final terminator).
Keep target ranges disjoint. To insert or copy before line N use after N-1 (0 at start). Each insertion point must be unique and outside every other target, including both boundaries. For target [2,5], after 1 through 5 conflict. Merge touching insertions into the target with wrap or compose.
For mixed line endings specify newline when wrapping. Nonconflicting changes rebase by default. On conflict reread and revise the batch. Keep include_diff off unless needed."#,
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
            Ok(ReadNode::Absent) | Err(_) => Err(error("IO_ERROR", "Cannot open file")),
            _ => Err(error("UNSAFE_PATH", "Expected an authorized regular file")),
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
        let splices = compile::batch(&base, &current, &events, &req, config)?;
        let new = compile::apply(&current.data, &splices, config.max_file_bytes)?;
        let applied = req.edits.len();
        let mut result = json!({"status":"ok","rev":current.rev,"applied":applied,"changed":splices.len(),"rebased":rebased});
        if req.include_diff {
            result["diff"] = Value::String(unified(req.path, &current.data, &new));
        }
        if new == current.data {
            return Ok(result);
        }
        if !registry::valid(&new)
            || new.starts_with('\u{feff}') != current.data.starts_with('\u{feff}')
        {
            return Err(error(
                "PRECONDITION_FAILED",
                "Candidate changes encoding or BOM",
            ));
        }
        let committed = self
            .host
            .compare_and_swap(req.path, &current.version, &current.data, &new)
            .await
            .map_err(|e| match e {
                ApplyError::ConcurrentChange => {
                    error("CONCURRENT_CHANGE", "File changed before commit")
                }
                ApplyError::UnsafePath => error("UNSAFE_PATH", "Commit not authorized"),
                ApplyError::Metadata => error("METADATA_ERROR", "Cannot preserve file metadata"),
                ApplyError::Io => error("IO_ERROR", "Commit failed"),
            })?;
        if committed.canonical_path != current.version.canonical_path
            || committed == current.version
            || !matches!(self.load(req.path,&registry).await,Ok((version,data)) if version==committed&&data==new)
        {
            return Ok(
                json!({"status":"committed_unverified","rev":null,"applied":applied,"warnings":["Commit succeeded but verification failed. Read again before editing."]}),
            );
        }
        let head = registry.store(committed, new, Some(current.rev.clone()), splices);
        result["rev"] = json!(head.rev);
        Ok(result)
    }
}
// Bound line-index memory and worst-case diff search on adversarial inputs.
// Above the threshold, use a deterministic whole-file hunk instead.
fn unified(path: &str, old: &str, new: &str) -> String {
    use std::fmt::Write;
    if old == new {
        return String::new();
    }
    let a = old.lines().count();
    let b = new.lines().count();
    if a.saturating_add(b) <= 8192 {
        return similar::TextDiff::from_lines(old, new)
            .unified_diff()
            .header(path, path)
            .missing_newline_hint(false)
            .to_string();
    }
    let range = |n: usize| {
        if n == 0 {
            "0,0".into()
        } else {
            format!("1,{n}")
        }
    };
    let mut out = format!(
        "--- {path}\n+++ {path}\n@@ -{} +{} @@\n",
        range(a),
        range(b)
    );
    for (sign, data) in [('-', old), ('+', new)] {
        for line in data.split_inclusive('\n') {
            let _ = write!(out, "{sign}{line}");
            if !line.ends_with('\n') {
                out.push('\n');
            }
        }
    }
    out
}
#[test]
fn large_diff_separates_unterminated_lines() {
    let old = "a\n".repeat(8192) + "old";
    let diff = unified("file", &old, "new");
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
