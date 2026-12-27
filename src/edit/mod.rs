//! Snapshot-referenced transactional edits. Share one [EditSession] between a
//! [crate::ReadTool] and an [EditTool] for a single workspace and principal.
mod compile;
mod config;
mod diff;
mod input;
mod outcome;
mod preview;
mod registry;
mod sink;
mod tool;

pub use config::EditConfig;
pub(crate) use outcome::{EditCode, Failure};
pub use registry::EditSession;
pub use sink::{ApplyError, EditRefusal, EditSink, FileVersion};
pub use tool::EditTool;
type Result<T> = std::result::Result<T, Failure>;
fn error(code: EditCode, message: &str) -> Failure {
    Failure {
        code,
        message: message.into(),
        diagnostic: Box::default(),
    }
}
fn invalid(message: &str) -> Failure {
    error(EditCode::InvalidRequest, message)
}
/// Close a diagnostic on a closed field path (never an untrusted token).
fn at(mut e: Failure, field: &str) -> Failure {
    e.diagnostic.field = Some(field.into());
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
fn limit_exceeded(reason: &'static str, limit: usize, actual: u64) -> Failure {
    let mut e = error(
        EditCode::LimitExceeded,
        "File or replacement exceeds byte limit",
    );
    e.diagnostic.reason = Some(reason);
    e.diagnostic.limit_bytes = Some(limit);
    e.diagnostic.actual_bytes = Some(actual);
    e
}
/// Batch budgets report no partial measurement.
fn limit_batch(limit: usize, field: &str) -> Failure {
    let mut e = at(
        error(
            EditCode::LimitExceeded,
            "File or replacement exceeds byte limit",
        ),
        field,
    );
    e.diagnostic.reason = Some("batch");
    e.diagnostic.limit_bytes = Some(limit);
    e
}
fn guard_scan_limit(limit: usize) -> Failure {
    let mut e = limit_batch(limit, "guard.contains");
    e.message = "Guard contains scan exceeds the byte budget".into();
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
