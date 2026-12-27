//! Real filesystem host in a private, flat directory. All test writers share
//! the generation lock. As with any cooperating writer protocol, an unrelated
//! process ignoring that lock could race the final rename.
use rust_agent_tool::{
    ApplyError, CallContext, EditConfig, EditRefusal, EditSession, EditSink, EditTool, FileBody,
    FileMeta, FileVersion, ReadConfig, ReadNode, ReadOutcome, ReadSource, ReadTool, SourceFailure,
    Tool, async_trait,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
fn unique() -> u64 {
    static TICK: AtomicU64 = AtomicU64::new(0);
    TICK.fetch_add(1, Ordering::Relaxed)
}

fn workspace() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("rust-agent-tool-edit-{nanos}-{}", unique()));
    fs::create_dir_all(&path).expect("workspace");
    fs::canonicalize(&path).expect("workspace canonical")
}

struct TempWorkspace(PathBuf);

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run<F: std::future::Future>(future: F) -> F::Output {
    use std::task::{Context, Poll, Waker};
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    let mut future = std::pin::pin!(future);
    match future.as_mut().poll(&mut context) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("filesystem hooks should not wait"),
    }
}

struct Body(FileVersion, Vec<u8>);
#[async_trait]
impl FileBody for Body {
    fn version(&self) -> Option<FileVersion> {
        Some(self.0.clone())
    }
    async fn read_at(&self, at: u64, max: usize) -> Result<Vec<u8>, SourceFailure> {
        Ok(self.1[at as usize..at as usize + max].to_vec())
    }
}
#[derive(Clone)]
struct Host {
    root: Arc<TempWorkspace>,
    state: Arc<Mutex<State>>,
}
#[derive(Default)]
struct State {
    generation: u64,
    race: bool,
    refusal: Option<EditRefusal>,
    forbidden: bool,
    hide: bool,
    mismatched_stamp: bool,
}
impl Host {
    fn resolve(&self, path: &str) -> Option<PathBuf> {
        let mut parts = Path::new(path).components();
        let Component::Normal(name) = parts.next()? else {
            return None;
        };
        let file = self.root.0.join(name);
        (parts.next().is_none() && !file.is_symlink()).then_some(file)
    }
    fn version(file: &Path, state: &State) -> FileVersion {
        FileVersion::new(file.to_str().unwrap(), state.generation.to_string())
    }
}
#[async_trait]
impl ReadSource for Host {
    async fn lookup(&self, path: &str) -> Result<ReadNode, SourceFailure> {
        let state = self.state.lock().unwrap();
        let Some(file) = self.resolve(path) else {
            return Ok(ReadNode::OutsideWorkspace);
        };
        if state.forbidden {
            return Ok(ReadNode::Forbidden);
        }
        if file.is_dir() {
            return Ok(ReadNode::Directory);
        }
        if !file.exists() || state.hide && state.generation > 0 {
            return Ok(ReadNode::Absent);
        }
        let data = fs::read(&file).unwrap();
        Ok(ReadNode::File(FileMeta::new(
            data.len() as u64,
            Body(Self::version(&file, &state), data),
        )))
    }
}
#[async_trait]
impl EditSink for Host {
    async fn compare_and_swap(
        &self,
        path: &str,
        expected: &FileVersion,
        before: &str,
        after: &str,
    ) -> Result<FileVersion, ApplyError> {
        let mut state = self.state.lock().unwrap();
        let file = self.resolve(path).ok_or(ApplyError::UnsafePath)?;
        if let Some(reason) = state.refusal.take() {
            return Err(ApplyError::Refusal(reason));
        }
        if state.race {
            state.generation += 1;
            fs::write(&file, "other").unwrap()
        }
        if Self::version(&file, &state) != *expected
            || fs::read(&file).unwrap() != before.as_bytes()
        {
            return Err(ApplyError::ConcurrentChange);
        }
        let temp = self.root.0.join(format!(".tmp-{}", unique()));
        fs::write(&temp, after).unwrap();
        fs::set_permissions(&temp, fs::metadata(&file).unwrap().permissions()).unwrap();
        fs::rename(temp, &file).unwrap();
        state.generation += 1;
        let mut committed = Self::version(&file, &state);
        if state.mismatched_stamp {
            committed.stamp.push_str("-mismatch");
        }
        Ok(committed)
    }
}
struct Fixture {
    host: Host,
    read: ReadTool<Host>,
    edit: EditTool<Host>,
}
impl Fixture {
    fn new(data: &str) -> Self {
        Self::configured(data, EditConfig::default())
    }
    fn configured(data: &str, config: EditConfig) -> Self {
        let host = Host {
            root: Arc::new(TempWorkspace(workspace())),
            state: Arc::default(),
        };
        fs::write(host.root.0.join("a"), data).unwrap();
        let session = EditSession::new(config).unwrap();
        let read = ReadTool::new(host.clone(), ReadConfig::new())
            .unwrap()
            .with_session(session.clone());
        let edit = EditTool::new(host.clone(), session).unwrap();
        Self { host, read, edit }
    }
    fn data(&self) -> String {
        fs::read_to_string(self.host.root.0.join("a")).unwrap()
    }
    fn rev(&self) -> String {
        let ReadOutcome::Text {
            rev: Some(rev),
            body,
            ..
        } = run(self.read.execute(&json!({"path":"a","limit":1}))).unwrap()
        else {
            panic!()
        };
        assert!(body.starts_with(&format!("Revision: {rev}\n")));
        rev
    }
    fn apply(&self, rev: &str, edits: Value) -> Value {
        run(self
            .edit
            .execute(&json!({"path":"a","rev":rev,"edits":edits})))
    }
}
fn enclosure(range: [usize; 2], opening: &str, closing: &str, indent: usize) -> Value {
    json!({"op":"compose","range":range,"join":"lines","parts":[
        {"text":opening},{"ref":range,"indent":indent},{"text":closing}
    ]})
}

#[test]
fn session_preserves_readable_windows() {
    let input = json!({"path":"a","limit":1});
    let mut invalid = b"first\n".repeat(2000);
    invalid.push(0xff);
    for (data, cap) in [
        (b"abcde".to_vec(), 4),
        (b"a\rb".to_vec(), 4),
        (invalid, 16384),
    ] {
        let f = Fixture::configured(
            "",
            EditConfig {
                max_file_bytes: cap,
                ..Default::default()
            },
        );
        fs::write(f.host.root.0.join("a"), data).unwrap();
        let plain = ReadTool::new(f.host.clone(), ReadConfig::new()).unwrap();
        let ReadOutcome::Text { body: expected, .. } = run(plain.execute(&input)).unwrap() else {
            panic!()
        };
        match run(f.read.execute(&input)).unwrap() {
            ReadOutcome::Text {
                rev: None, body, ..
            } => {
                assert!(body.starts_with("Read only"));
                assert!(body.ends_with(&expected));
            }
            other => panic!("expected read-only window, got {other:?}"),
        }
    }
}

#[test]
fn oversized_diffs_keep_the_edit_result_bounded() {
    for data in ["x".repeat(300000), "abcdefghij\n".repeat(16000)] {
        let f = Fixture::new(&data);
        let result = run(f
            .edit
            .execute(&json!({"path":"a","rev":f.rev(),"include_diff":true,
            "edits":[{"op":"delete","range":[1,1]}]})));
        assert_eq!(result["status"], "ok");
        assert_eq!(f.data(), data.split_once('\n').map_or("", |(_, rest)| rest));
        if data.contains('\n') {
            assert_eq!(
                result["diff"],
                "--- a\n+++ a\n@@ -1,4 +1,3 @@\n-abcdefghij\n abcdefghij\n abcdefghij\n abcdefghij\n"
            );
            assert!(result.get("diff_notice").is_none());
        } else {
            assert!(result.get("diff").is_none());
            assert!(result["diff_notice"].is_string());
        }
        assert!(result.to_string().len() < 1024);
    }
}

#[test]
fn compact_edit_failures_keep_public_codes_and_status() {
    let f = Fixture::new("a");
    for (input, status, code) in [
        (json!({}), "error", "AGT_EDIT_INVALID_REQUEST"),
        (
            json!({"path":"a","rev":"missing","edits":[{"op":"delete","range":[1,1]}]}),
            "conflict",
            "AGT_EDIT_STALE_REVISION",
        ),
    ] {
        let output = run(f.edit.call(&CallContext::new(), input)).unwrap();
        assert!(output.is_error());
        let result: Value = serde_json::from_str(output.content()).unwrap();
        assert_eq!(output.content(), result.to_string());
        assert_eq!(result["status"], status);
        assert_eq!(result["code"], code);
    }
}

#[test]
fn session_window_reserves_revision_in_minimum_budget() {
    let f = Fixture::new(&"abc\n".repeat(100));
    let config = ReadConfig::new().with_max_output_bytes(320).unwrap();
    let tool = ReadTool::new(f.host.clone(), config)
        .unwrap()
        .with_session(EditSession::new(EditConfig::default()).unwrap());
    let ReadOutcome::Text {
        rev: Some(rev),
        body,
        truncated,
        end_line,
        ..
    } = run(tool.execute(&json!({"path":"a"}))).unwrap()
    else {
        panic!()
    };
    assert!(body.starts_with(&format!("Revision: {rev}\n")));
    assert!(truncated && end_line > 0 && body.len() <= 320);
}

#[test]
fn bounded_edit_fields_report_the_failing_index() {
    let f = Fixture::configured(
        "a\n",
        EditConfig {
            max_parts: 1,
            ..EditConfig::default()
        },
    );
    let rev = f.rev();
    for op in [
        json!({"op":"compose","range":[1,1],"parts":[{"text":"a"},{"text":"b"}]}),
        json!({"op":"compose","range":[1,1],"parts":[{"ref":[1,{}]}]}),
        json!({"op":"delete","range":[1,1],"extra":[[[{}]]]}),
    ] {
        let result = f.apply(&rev, json!([{"op":"insert","after":0,"text":"x"}, op]));
        assert_eq!(result["code"], "AGT_EDIT_INVALID_REQUEST");
        assert_eq!(result["edit_index"], 1);
    }
    assert_eq!(f.data(), "a\n");
}

#[test]
fn policy_refusal_reaches_model_without_mutating_file() {
    let f = Fixture::new("data");
    let rev = f.rev();
    for (reason, code, expected) in [
        (
            EditRefusal::Rejected {
                message: " Edit the template instead. ".into(),
            },
            "AGT_EDIT_REJECTED",
            "Edit the template instead.",
        ),
        (
            EditRefusal::Rejected {
                message: "  ".into(),
            },
            "AGT_EDIT_REJECTED",
            "edit rejected",
        ),
        (
            EditRefusal::Forbidden,
            "AGT_EDIT_FORBIDDEN",
            "permission denied",
        ),
        (
            EditRefusal::NotFound {
                message: String::new(),
            },
            "AGT_EDIT_NOT_FOUND",
            "path not found",
        ),
    ] {
        f.host.state.lock().unwrap().refusal = Some(reason);
        let input = json!({"path":"a","rev":rev,"edits":[{"op":"delete","range":[1,1]}]});
        let output = run(f.edit.call(&CallContext::new(), input)).unwrap();
        assert!(output.is_error());
        let result: Value = serde_json::from_str(output.content()).unwrap();
        assert_eq!(
            result,
            json!({"status":"error","code":code,"message":expected,"next":"stop"})
        );
        assert_eq!(f.data(), "data");
        assert_eq!(f.rev(), rev);
    }
}

#[test]
fn forbidden_lookup_reports_permission_denial() {
    let f = Fixture::new("data");
    let rev = f.rev();
    f.host.state.lock().unwrap().forbidden = true;
    let result = f.apply(&rev, json!([{"op":"delete","range":[1,1]}]));
    assert_eq!(result["code"], "AGT_EDIT_FORBIDDEN");
    assert_eq!(f.data(), "data");
}

#[test]
fn scopes_revisions_and_checks_paths() {
    let f = Fixture::new("data");
    let rev = f.rev();
    let root = &f.host.root.0;
    fs::write(root.join("other"), "data").unwrap();
    fs::create_dir(root.join("dir")).unwrap();
    let attempt = |path: &str| {
        run(f
            .edit
            .execute(&json!({"path":path,"rev":rev,"edits":[{"op":"delete","range":[1,1]}]})))
    };
    for (path, code) in [
        ("../a", "AGT_EDIT_UNSAFE_PATH"),
        ("dir", "AGT_EDIT_UNSAFE_PATH"),
        ("missing", "AGT_EDIT_NOT_FOUND"),
        ("other", "AGT_EDIT_STALE_REVISION"),
    ] {
        assert_eq!(attempt(path)["code"], code)
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("a"), root.join("link")).unwrap();
        assert_eq!(attempt("link")["code"], "AGT_EDIT_UNSAFE_PATH")
    }
    assert_eq!(
        Fixture::new("data").apply(&rev, json!([{"op":"delete","range":[1,1]}]))["code"],
        "AGT_EDIT_STALE_REVISION"
    );
    assert_eq!(f.data(), "data")
}
#[test]
fn partial_read_full_snapshot_and_rebase() {
    let f = Fixture::new("\u{feff}a\r\nb\r\nc\r\nd\r\ne\r\n");
    let rev = f.rev();
    let first=f.apply(&rev,json!([{"op":"insert","after":0,"text":"new"},{"op":"replace","range":[4,4],"text":"different"}]));
    assert_eq!(first["status"], "ok", "{first}");
    let second=f.apply(&rev,json!([{"op":"substitute","range":[2,2],"from":"b","to":"BB","expect":1},{"op":"delete","range":[5,5]}]));
    assert_eq!(second["rebased"], true, "{second}");
    assert_eq!(second["rev"], f.rev());
    assert_eq!(f.data(), "\u{feff}new\r\na\r\nBB\r\nc\r\ndifferent\r\n");
    for op in [
        json!({"op":"copy","source":[2,2],"after":3}),
        json!({"op":"compose","range":[3,3],"parts":[{"ref":[4,4]}]}),
        json!({"op":"delete","range":[1,1]}),
    ] {
        let err = f.apply(&rev, json!([op]));
        assert_eq!(err["code"], "AGT_EDIT_TARGET_MODIFIED", "{err}")
    }
    let delete = json!([{"op":"delete","range":[3,3]}]);
    let stale = run(f.edit.execute(&json!({
        "path":"a", "rev":rev, "edits":delete, "rebase":false
    })));
    assert_eq!(stale["code"], "AGT_EDIT_STALE_REVISION");
    assert_eq!(f.rev(), second["rev"]);
    assert_eq!(f.data(), "\u{feff}new\r\na\r\nBB\r\nc\r\ndifferent\r\n");

    let third = run(f.edit.execute(&json!({
        "path":"a", "rev":rev, "edits":delete, "include_diff":true
    })));
    assert_eq!(third["status"], "ok", "{third}");
    assert_eq!(third["rebased"], true);
    assert_eq!(third["rev"], f.rev());
    assert_eq!(f.data(), "\u{feff}new\r\na\r\nBB\r\ndifferent\r\n");
    let diff = third["diff"].as_str().unwrap();
    assert!(diff.contains(" BB\r\n-c\r\n different\r\n"), "{diff:?}");
}

#[test]
fn mismatched_commit_stamp_is_unverified_even_when_bytes_match() {
    let f = Fixture::new("original");
    f.host.state.lock().unwrap().mismatched_stamp = true;
    let result = f.apply(
        &f.rev(),
        json!([{"op":"replace","range":[1,1],"text":"updated"}]),
    );
    assert_eq!(result["status"], "committed_unverified");
    assert!(result["rev"].is_null());
    assert_eq!(f.data(), "updated");
}
#[test]
fn stale_and_unverified_commits() {
    let f = Fixture::new("data");
    let rev = f.rev();
    let ops = json!([{"op":"delete","range":[1,1]}]);
    f.host.state.lock().unwrap().race = true;
    assert_eq!(
        f.apply(&rev, ops.clone())["code"],
        "AGT_EDIT_CONCURRENT_CHANGE"
    );
    assert_eq!(f.data(), "other");
    fs::write(f.host.root.0.join("a"), "data").unwrap();
    assert_eq!(
        f.apply(&rev, ops.clone())["code"],
        "AGT_EDIT_EXTERNAL_CHANGE"
    );
    let f = Fixture::new("data");
    f.host.state.lock().unwrap().hide = true;
    let result = f.apply(&f.rev(), ops);
    assert_eq!(result["status"], "committed_unverified");
    assert!(result["rev"].is_null());
    assert_eq!(f.data(), "")
}
#[test]
fn composition_and_enclosure_preserve_source() {
    let f = Fixture::new("a\nb\nc\n");
    let rev = f.rev();
    let result=f.apply(&rev,json!([enclosure([1,1], "{", "}", 2),{"op":"compose","range":[2,2],"parts":[{"text":"literal\n"},{"ref":[1,1],"indent":1}]},{"op":"copy","source":[2,2],"after":3}]));
    assert_eq!(result["changed"], 3, "{result}");
    assert_eq!(f.data(), "{\n  a\n}\nliteral\n a\nc\nb\n")
}
#[test]
fn compose_enclosure_preserves_line_boundaries_and_blank_lines() {
    for (source, last, opening, expected) in [
        (
            "\u{feff}雪\r\n\r\n \t\r\nβ",
            4,
            "始",
            "\u{feff}始\r\n  雪\r\n\r\n \t\r\n  β\r\n終",
        ),
        ("α\r\nnext", 1, "始", "始\r\n  α\r\n終\r\nnext"),
        ("x\n", 1, "始", "始\n  x\n終\n"),
        ("x", 1, "始", "始\n  x\n終"),
        ("\n雪", 2, "始\n", "始\n\n  雪\n終"),
        ("\r\n雪\r\n", 2, "始\r\n", "始\r\n\r\n  雪\r\n終\r\n"),
    ] {
        let f = Fixture::new(source);
        let r = f.apply(&f.rev(), json!([enclosure([1, last], opening, "終", 2)]));
        assert_eq!(r["status"], "ok", "{r}");
        assert_eq!(f.data(), expected);
    }
}

#[test]
fn compose_enclosure_mixed_requires_policy_and_keeps_final_terminator() {
    let f = Fixture::new("x\ny\r\n");
    let rev = f.rev();
    let edits = json!([enclosure([1, 2], "{", "}", 0)]);
    assert_eq!(
        f.apply(&rev, edits.clone())["code"],
        "AGT_EDIT_NEWLINE_POLICY"
    );
    let r = run(f
        .edit
        .execute(&json!({"path":"a","rev":rev,"edits":edits,"newline":"lf"})));
    assert_eq!(r["status"], "ok", "{r}");
    assert_eq!(f.data(), "{\nx\ny\r\n}\r\n");
}

#[test]
fn legacy_wrap_and_invalid_compose_abort_batch() {
    let f = Fixture::new("a\nb");
    let rev = f.rev();
    let mut bad = vec![
        (json!({"op":"wrap"}), "op"),
        (
            json!({"op":"wrap","range":[2,2],"before":"{","after":"}"}),
            "",
        ),
        (enclosure([2, 2], "{", "}", 257), "parts[1].indent"),
        (
            json!({"op":"compose","range":[2,2],"join":"lines"}),
            "parts",
        ),
        (
            json!({"op":"compose","range":[2,2],"parts":[{"text":1}]}),
            "parts[0].text",
        ),
        (
            json!({"op":"wrap","range":[2,2],"prefix":"{","suffix":"}"}),
            "",
        ),
        (
            json!({"op":"wrap","range":[2,2],"before":"{","after":"}","prefix":"{"}),
            "",
        ),
        (
            json!({"op":"wrap","range":[2,2],"before":"{","after":"}","indent":257}),
            "",
        ),
        (json!({"op":"wrap","range":[2,2],"after":"}"}), "op"),
        (json!({"op":"wrap","range":[2,2],"before":"{"}), ""),
    ];
    for field in ["before", "after"] {
        let mut op = json!({"op":"wrap","range":[2,2],"before":"{","after":"}"});
        for value in [
            "",
            "\n",
            "\r\n",
            "a\nb",
            "a\rb",
            "a\r",
            "a\n\n",
            "a\r\n\r\n",
            "a\0b",
        ] {
            op[field] = json!(value);
            bad.push((op.clone(), ""));
        }
        op[field] = json!(1);
        bad.push((op, ""));
    }
    for (op, field) in bad {
        let r = f.apply(&rev, json!([{"op":"delete","range":[1,1]},op]));
        assert_eq!(r["code"], "AGT_EDIT_INVALID_REQUEST", "{op}: {r}");
        assert_eq!(r["edit_index"], 1, "{op}: {r}");
        assert_eq!(r["field"], field, "{op}: {r}");
        assert_eq!(f.host.state.lock().unwrap().generation, 0);
        assert_eq!(f.data(), "a\nb");
        assert_eq!(f.rev(), rev);
    }
}

#[test]
fn compose_enclosure_counts_generated_separators_and_final_terminator() {
    for source in ["a", "a\n"] {
        let expected = format!("{{\na\n}}{}", &source[1..]);
        for max_file_bytes in [expected.len() - 1, expected.len()] {
            let f = Fixture::configured(
                source,
                EditConfig {
                    max_file_bytes,
                    ..Default::default()
                },
            );
            let r = f.apply(&f.rev(), json!([enclosure([1, 1], "{", "}", 0)]));
            if max_file_bytes == expected.len() {
                assert_eq!(r["status"], "ok", "{r}");
                assert_eq!(f.data(), expected);
            } else {
                assert_eq!(r["code"], "AGT_EDIT_LIMIT_EXCEEDED", "{r}");
                assert_eq!(f.data(), source);
            }
        }
    }
}

#[test]
fn tool_spec_examples_execute_as_written() {
    let source = "head\na\nb\nc\nd\ntail\n";
    let f = Fixture::new(source);
    let examples: Vec<Value> = f
        .edit
        .spec()
        .description()
        .lines()
        .filter(|line| line.starts_with('{'))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let branches = f.edit.spec().input_schema()["properties"]["edits"]["items"]["oneOf"]
        .as_array()
        .unwrap();
    assert_eq!(branches.len(), 8);
    assert!(
        !branches
            .iter()
            .any(|branch| branch.to_string().contains("\"wrap\""))
    );
    for (part_count, expected) in [
        (3, "head\n{\n  a\n  b\n  c\n  d\n}\ntail\n"),
        (2, "head\nc\nd\na\nb\ntail\n"),
    ] {
        let example = examples
            .iter()
            .find(|e| {
                e["op"] == "compose"
                    && e["parts"]
                        .as_array()
                        .is_some_and(|parts| parts.len() == part_count)
            })
            .unwrap();
        let file = Fixture::new(source);
        let result = file.apply(&file.rev(), json!([example]));
        assert_eq!(result["status"], "ok", "{result}");
        assert_eq!(file.data(), expected);
    }
}

#[test]
fn insertion_points_cannot_touch_either_end_of_a_target_range() {
    let source = "head\na\nb\nc\nd\ntail\n";
    for after in 0..=6 {
        for insertion in [
            json!({"op":"insert","after":after,"text":"extra"}),
            json!({"op":"copy","after":after,"source":[1,1]}),
        ] {
            let file = Fixture::new(source);
            let rev = file.rev();
            let result = file.apply(&rev, json!([{"op":"delete","range":[2,5]},insertion]));
            if (1..=5).contains(&after) {
                assert_eq!(result["code"], "AGT_EDIT_OVERLAP", "{result}");
                assert_eq!(file.data(), source);
                assert_eq!(file.rev(), rev);
            } else {
                assert_eq!(result["status"], "ok", "{result}");
            }
        }
    }
}

#[test]
fn no_partial_application_or_legacy_requests() {
    let f = Fixture::new("a\nb");
    let rev = f.rev();
    for (op, code) in [
        (
            json!({"op":"insert","after":1,"text":"x"}),
            "AGT_EDIT_OVERLAP",
        ),
        (
            json!({"oldText":"b","newText":"B"}),
            "AGT_EDIT_INVALID_REQUEST",
        ),
        (
            json!({"op":"substitute","range":[2,2],"from":"b","to":"B","expect":2}),
            "AGT_EDIT_PRECONDITION_FAILED",
        ),
    ] {
        let r = f.apply(&rev, json!([{"op":"delete","range":[1,1]},op]));
        assert_eq!(r["code"], code, "{r}");
        assert_eq!(f.rev(), rev);
        assert_eq!(f.data(), "a\nb")
    }
}
#[test]
fn limit_and_fifo() {
    let f = Fixture::configured(
        "",
        EditConfig {
            max_file_bytes: 4,
            max_snapshots: 1,
            ..Default::default()
        },
    );
    let rev = f.rev();
    let ops = json!([{"op":"insert","after":0,"text":"a"}]);
    assert_eq!(f.apply(&rev, ops.clone())["status"], "ok");
    assert_eq!(f.apply(&rev, ops)["code"], "AGT_EDIT_STALE_REVISION");
    assert_eq!(
        f.apply(&f.rev(), json!([enclosure([1, 1], "{", "}", 256)]))["code"],
        "AGT_EDIT_LIMIT_EXCEEDED"
    );
    assert_eq!(f.data(), "a")
}
