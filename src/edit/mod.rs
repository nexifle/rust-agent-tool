//! Snapshot-referenced transactional edits. Share one [EditSession] between a
//! [crate::ReadTool] and an [EditTool] for a single workspace and principal.
mod compile;
mod config;
mod diff;
mod input;
mod preview;
mod registry;
mod sink;
mod tool;

pub use config::EditConfig;
pub use registry::EditSession;
use serde_json::{Value, json};
pub use sink::{ApplyError, EditRefusal, EditSink, FileVersion};
pub use tool::EditTool;
type Result<T> = std::result::Result<T, Value>;
/// Next action suggested for a code whose cause does not refine it.
fn default_next(code: &str) -> &'static str {
    match code {
        "TARGET_MODIFIED" | "GUARD_MISMATCH" => "read_target",
        "STALE_REVISION" | "EXTERNAL_CHANGE" | "CONCURRENT_CHANGE" => "read_file",
        "INVALID_REQUEST"
        | "INVALID_RANGE"
        | "NEWLINE_POLICY"
        | "OVERLAP"
        | "PRECONDITION_FAILED" => "revise",
        // Everything else stops. A code without an enumerated revise default is
        // never a licence to resend the request; `LIMIT_EXCEEDED` refines itself
        // at the failing site (`stop` for `file`, `revise` for the others).
        _ => "stop",
    }
}
fn error(code: &str, message: &str) -> Value {
    let conflict = matches!(
        code,
        "STALE_REVISION"
            | "TARGET_MODIFIED"
            | "GUARD_MISMATCH"
            | "EXTERNAL_CHANGE"
            | "OVERLAP"
            | "CONCURRENT_CHANGE"
            | "PRECONDITION_FAILED"
    );
    json!({"status":if conflict {"conflict"}else{"error"},"code":format!("AGT_EDIT_{code}"),"message":message,"next":default_next(code)})
}
fn invalid(message: &str) -> Value {
    error("INVALID_REQUEST", message)
}
/// Close a diagnostic on a closed field path (never an untrusted token).
fn at(mut e: Value, field: &str) -> Value {
    e["field"] = json!(field);
    e
}
/// Bounded compose part field path; `k` is a validated part index.
fn part_path(k: usize, key: &str) -> String {
    format!("parts[{k}].{key}")
}
fn part_here(k: usize) -> String {
    format!("parts[{k}]")
}
/// `LIMIT_EXCEEDED` on a measured size (`file`, `output`, `literal`).
fn limit_exceeded(reason: &str, limit: usize, actual: u64, next: &str) -> Value {
    let mut e = error("LIMIT_EXCEEDED", "File or replacement exceeds byte limit");
    e["reason"] = json!(reason);
    e["limit_bytes"] = json!(limit);
    e["actual_bytes"] = json!(actual);
    e["next"] = json!(next);
    e
}
/// `LIMIT_EXCEEDED` on the running batch budget (running sum, no measurement).
fn limit_batch(limit: usize, field: &str) -> Value {
    let mut e = error("LIMIT_EXCEEDED", "File or replacement exceeds byte limit");
    e["reason"] = json!("batch");
    e["limit_bytes"] = json!(limit);
    e["field"] = json!(field);
    e["next"] = json!("revise");
    e
}

/// `LIMIT_EXCEEDED` on the separate raw-span scan budget for `guard.contains`.
fn guard_scan_limit(limit: usize) -> Value {
    let mut e = error(
        "LIMIT_EXCEEDED",
        "Guard contains scan exceeds the byte budget",
    );
    e["reason"] = json!("batch");
    e["limit_bytes"] = json!(limit);
    e["field"] = json!("guard.contains");
    e["next"] = json!("revise");
    e
}

/// Line count of an editable body (the body has no leading BOM).
fn body_lines(body: &str) -> usize {
    if body.is_empty() {
        return 0;
    }
    let lf = body.bytes().filter(|b| *b == b'\n').count();
    if body.ends_with('\n') { lf } else { lf + 1 }
}
/// Line count of raw snapshot bytes, ignoring one leading UTF-8 BOM.
fn data_lines(data: &str) -> usize {
    body_lines(data.strip_prefix('\u{feff}').unwrap_or(data))
}
