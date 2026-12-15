//! Snapshot-referenced transactional edits. Share one [EditSession] between a
//! [crate::ReadTool] and an [EditTool] for a single workspace and principal.
mod compile;
mod config;
mod input;
mod registry;
mod sink;
mod tool;

pub use config::EditConfig;
pub use registry::EditSession;
use serde_json::{Value, json};
pub use sink::{ApplyError, EditRefusal, EditSink, FileVersion};
pub use tool::EditTool;
type Result<T> = std::result::Result<T, Value>;
fn error(code: &str, message: &str) -> Value {
    let conflict = matches!(
        code,
        "STALE_REVISION"
            | "TARGET_MODIFIED"
            | "EXTERNAL_CHANGE"
            | "OVERLAP"
            | "CONCURRENT_CHANGE"
            | "PRECONDITION_FAILED"
    );
    json!({"status":if conflict {"conflict"}else{"error"},"code":format!("AGT_EDIT_{code}"),"message":message})
}
fn invalid(message: &str) -> Value {
    error("INVALID_REQUEST", message)
}
fn limit() -> Value {
    error("LIMIT_EXCEEDED", "File or replacement exceeds byte limit")
}
