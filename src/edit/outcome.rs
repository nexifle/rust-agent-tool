//! Closed result vocabulary shared by execute and Tool::call. Only verified
//! outcomes carry metadata or content; diagnostics cannot add arbitrary keys.
use super::{compile::Metadata, preview::Preview};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum EditCode {
    StaleRevision,
    ExternalChange,
    ConcurrentChange,
    TargetModified,
    GuardMismatch,
    Overlap,
    PreconditionFailed,
    InvalidRange,
    InvalidRequest,
    NewlinePolicy,
    LimitExceeded,
    NotFound,
    Rejected,
    Forbidden,
    IoError,
    MetadataError,
    InternalError,
    UnsupportedEncoding,
    UnsafePath,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum EditNext {
    ReadTarget,
    ReadFile,
    Revise,
    Stop,
    Verify,
}

#[derive(Debug, Default, Serialize)]
pub(super) struct Diagnostic {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<[i64; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<i128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matches: Option<Vec<usize>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub matches_truncated: bool,
}

#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) code: EditCode,
    pub(crate) message: String,
    pub(super) diagnostic: Box<Diagnostic>,
}
impl Failure {
    fn next(&self) -> EditNext {
        use EditCode::*;
        match self.code {
            TargetModified | GuardMismatch => EditNext::ReadTarget,
            StaleRevision | ExternalChange | ConcurrentChange => EditNext::ReadFile,
            PreconditionFailed if self.diagnostic.actual == Some(0) => EditNext::ReadTarget,
            LimitExceeded if self.diagnostic.reason == Some("file") => EditNext::Stop,
            LimitExceeded | InvalidRequest | InvalidRange | NewlinePolicy | Overlap
            | PreconditionFailed => EditNext::Revise,
            NotFound | Rejected | Forbidden | IoError | MetadataError | InternalError
            | UnsupportedEncoding | UnsafePath => EditNext::Stop,
        }
    }
    fn render(&self, status: &str) -> Value {
        let mut value = json!(self.diagnostic);
        let code = json!(self.code);
        value["status"] = json!(status);
        value["code"] = json!(format!("AGT_EDIT_{}", code.as_str().expect("unit variant")));
        value["message"] = json!(self.message);
        value["next"] = json!(self.next());
        value
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum UnverifiedReason {
    CanonicalPathChanged,
    StampUnchanged,
    ReadbackFailed,
    VersionMismatch,
    ContentMismatch,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Channel {
    Diff(String),
    DiffNotice(String),
    PreviewNotice(&'static str),
    #[serde(untagged)]
    Preview(Preview),
}

#[derive(Serialize)]
pub(super) struct Success {
    pub rev: String,
    pub applied: usize,
    pub changed: usize,
    pub rebased: bool,
    pub lines: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub noop: bool,
    #[serde(flatten)]
    pub metadata: Option<Metadata>,
    #[serde(flatten)]
    pub channel: Option<Channel>,
}

pub(super) enum EditOutcome {
    Ok(Success),
    Conflict(Failure),
    Error(Failure),
    CommittedUnverified {
        applied: usize,
        reason: UnverifiedReason,
    },
}
impl From<Failure> for EditOutcome {
    fn from(failure: Failure) -> Self {
        use EditCode::*;
        match failure.code {
            StaleRevision | TargetModified | GuardMismatch | ExternalChange | Overlap
            | ConcurrentChange | PreconditionFailed => Self::Conflict(failure),
            InvalidRange | InvalidRequest | NewlinePolicy | LimitExceeded | NotFound | Rejected
            | Forbidden | IoError | MetadataError | InternalError | UnsupportedEncoding
            | UnsafePath => Self::Error(failure),
        }
    }
}
impl EditOutcome {
    pub fn is_error(&self) -> bool {
        !matches!(self, Self::Ok(_))
    }
    pub fn render(self) -> Value {
        match self {
            Self::Ok(success) => {
                let mut value = json!(success);
                value["status"] = json!("ok");
                value
            }
            Self::Conflict(failure) => failure.render("conflict"),
            Self::Error(failure) => failure.render("error"),
            Self::CommittedUnverified { applied, reason } => json!({
                "status":"committed_unverified", "rev":null, "applied":applied,
                "warnings":["Commit succeeded but verification failed. Read again before editing."],
                "committed":true, "reason":reason, "next":EditNext::Verify
            }),
        }
    }
}
