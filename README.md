# rust-agent-tool

[![crates.io](https://img.shields.io/crates/v/rust-agent-tool.svg)](https://crates.io/crates/rust-agent-tool)
[![docs.rs](https://docs.rs/rust-agent-tool/badge.svg)](https://docs.rs/rust-agent-tool)
[![MIT licensed](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Agent tool contract with host-injected read, exec, write, and edit tools.

A host describes a tool, calls it, and reports a contract failure through one shared boundary. Filesystem and process access stay on the host: this crate does not call `std::fs`, search `PATH`, read `std::env`, canonicalize paths, or pick an async runtime.

Expect breaking API changes before 1.0.

## Install

```toml
[dependencies]
rust-agent-tool = "0.3.0"
```

The optional `runner` feature adds `StdRunner`, a reference process runner:

```toml
rust-agent-tool = { version = "0.3.0", features = ["runner"] }
```

MSRV is 1.99.1 (edition 2024). The crate contains no `unsafe` code.

## Example

```rust
use rust_agent_tool::{async_trait, CallContext, Tool, ToolOutput, ToolSpec};
use serde_json::{json, Value};

struct Echo {
    spec: ToolSpec,
}

#[async_trait]
impl Tool for Echo {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(
        &self,
        _ctx: &CallContext,
        input: Value,
    ) -> Result<ToolOutput, rust_agent_tool::ToolError> {
        let text = input.get("text").and_then(Value::as_str).unwrap_or("");
        Ok(ToolOutput::text(text))
    }
}

let echo = Echo {
    spec: ToolSpec::new("echo", "Return the text field.", json!({"type": "object"}))
        .expect("valid spec"),
};
assert_eq!(echo.spec().name(), "echo");
```

`ToolSpec::new` rejects an empty name, whitespace in the name, an empty description, and an input schema that is not a JSON object. A host capability is stored on the tool at construction. It is not an argument of `Tool::call`.

`ToolOutput::error_text` is an operational failure the model should see. `Err(ToolError)` is a contract failure the host must handle (`AGT_INPUT_INVALID`, `AGT_SPEC_INVALID`). Operational codes (`AGT_READ_*`, `AGT_EXEC_*`, `AGT_WRITE_*`, `AGT_EDIT_*`) stay in the output text.

## Tools

| Tool | Host injects | SDK does not |
| --- | --- | --- |
| `ReadTool` | `ReadSource` | Open paths. The host canonicalizes and checks containment before `ReadNode::File`. |
| `ExecTool` | `ExecCwd`, `ExecRunner`, optional job, env, and spill hooks | Spawn a process, unless the `runner` feature is enabled. |
| `WriteTool` | `WriteSink` | Create directories or write bytes. |
| `EditTool` | `ReadSource` + `EditSink`, shared `EditSession` | Open or commit files. The host provides atomic compare-and-swap. |

`path_is_within` compares two already-canonical paths and does not touch the disk. The crate does not list directories, decode or resize images, or count tokens.

`async_trait` is re-exported. Implementors do not need their own dependency on that crate.

Full API: <https://docs.rs/rust-agent-tool>.

## Migrating to snapshot edits (breaking)

Replace `oldText`/`newText` requests with a read followed by a nonempty batch of line operations. Register the new tool schemas and parse edit results as JSON. Unknown fields are rejected. Keep `WriteTool` for whole-file writes.

### Host setup

```rust
use rust_agent_tool::{EditConfig, EditSession, EditSink, EditTool, ReadConfig,
                      ReadSource, ReadTool, ToolError};

fn tools<H: ReadSource + EditSink + Clone>(host: H)
    -> Result<(ReadTool<H>, EditTool<H>), ToolError>
{
    let session = EditSession::new(EditConfig::default())?;
    let read = ReadTool::new(host.clone(), ReadConfig::new())?.with_session(session.clone());
    let edit = EditTool::new(host, session)?;
    Ok((read, edit))
}
```

Share the same backing store and one session per workspace, principal and agent session. Calls serialize through the session, including host I/O. Hooks must not re-enter it.

1. In `ReadSource::lookup`, resolve, authorize and check containment. Return an immutable view whose size, bytes and `FileBody::version()` agree. Return `Some(FileVersion::new(canonical_path, stamp))` with one canonical key across aliases and a unique generation incorporating file identity. Change it even on a same-byte rewrite or restoration. A content hash is not enough.
2. Coordinate **all writers**, including `WriteSink` and other sessions, under the same generation and commit protocol. In `EditSink::compare_and_swap(path, expected, before, after)`, re-resolve and authorize an existing regular, non-symlink file inside the workspace with exactly one hard link. Compare canonical identity, generation and raw bytes including any UTF-8 BOM. On mismatch return `ApplyError::ConcurrentChange`. Only on a match, atomically replace the file, preserve owner, group and mode, and return a fresh version. Leave the file untouched on error.

For policy denials, keep using `ApplyError::Refusal(EditRefusal::Rejected { message })` in `compare_and_swap`. The model receives `AGT_EDIT_REJECTED` and the trimmed message, or `edit rejected` if blank. Include only guidance safe to show the model. Permission denials and missing files use `EditRefusal::Forbidden` and `EditRefusal::NotFound { message }`. Both lookup and commit report these as `AGT_EDIT_FORBIDDEN` and `AGT_EDIT_NOT_FOUND`. Use `ApplyError::UnsafePath` for containment, symlink and file-type failures, including the previous `OutsideWorkspace` and `IsDirectory` cases.

Until the next write, `FileBody::version()` must return the exact canonical path and stamp returned by `compare_and_swap`. A mismatch on readback yields `committed_unverified` even if the bytes match.

Preview is opt-in. Override `EditSink::allow_preview(&self, path: &str, version: &FileVersion) -> bool` only if the principal may see excerpts for that path and exact version. Decide synchronously without I/O or re-entering the session. The hook runs only for `feedback:"preview"` after successful readback, or on a no-op for the already read current version. Denial returns a summary and `preview_notice`, not a failed edit. This hook does **not** restrict the existing diff channel; authorize file access accordingly.

Whole-file search is separately opt-in. Override `EditSink::allow_global_search(&self, path: &str, version: &FileVersion) -> bool` only if the current principal may both search and learn match locations throughout this exact immutable version at this path. Decide synchronously without I/O or re-entering the session. The default denies range-free `substitute` with `AGT_EDIT_FORBIDDEN`, `next:"stop"` before searching, even after a complete read. Preview and diff access are not grants. Always reauthorize writes at CAS.

A session lock cannot exclude external writers. Checking and then renaming is not CAS if another process can write in between. Use storage with conditional updates or exclude uncoordinated writers; a post-commit read cannot prevent a lost update.

### Read, then edit

For a file containing `alpha\nbeta\n`, call `read` with `{"path":"notes.txt","limit":1}`. The text starts with `Revision: <rev>` (`ReadOutcome::Text.rev` in Rust). For editable files, even a partial window snapshots the full file. Pass that opaque value as `rev` to `edit`:

```json
{"path":"notes.txt","rev":"<rev>","edits":[{"op":"replace","range":[1,1],"text":"A"}]}
```

The result is `A\nbeta\n`. A compact success looks like this:

```json
{"status":"ok","rev":"<next-rev>","applied":1,"changed":1,"rebased":false,"lines":2}
```

The replace changed bytes inside the same row span `[1,1]`, so it is a stationary
equal-span change and `changes` is omitted; the edit still succeeds.

For an 11-line file, an edit that inserts 5 lines before old line 1 and a later edit that reuses the original revision for old line 11 (now result line 16):

```jsonl
{"path":"f","rev":"r0","edits":[{"op":"insert","after":0,"text":"x1\nx2\nx3\nx4\nx5"}]}
{"status":"ok","rev":"r1","applied":1,"changed":1,"rebased":false,"lines":16,"changes":[{"i":0,"old_after":0,"new":[1,5]}]}
{"path":"f","rev":"r0","edits":[{"op":"replace","range":[11,11],"text":"marker"}]}
{"status":"ok","rev":"r2","applied":1,"changed":1,"rebased":true,"lines":16,"changes":[{"i":0,"old":[11,11],"new":[16,16]}]}
```

A revision identifies the snapshot its line numbers refer to. After a successful edit, either read again to obtain line numbers for the new snapshot, or keep using the original revision for targets that the edit did not change: default rebase maps those old coordinates through the recorded changes. Never pair old line numbers with a new revision; an insertion before them would silently target different lines. `applied` counts requests in the batch. `changed` counts requests whose replacement differs from the bytes they target, measured per request before apply, so changes that cancel each other out still count. An active `move` counts once, even when duplicate rows leave the file byte-identical. A request whose replacement equals its targeted bytes is skipped and its 0-based batch index goes into `unchanged` (first 8 indices only, plus `unchanged_truncated:true` when more were skipped). `noop:true` means the batch left the file bytes unchanged, for example on `a\na\nb\n` deleting line 1 and inserting `a` after line 2: `changed` may still be positive, `rev` stays the head revision and nothing is written; a no-op omits `changes` entirely. `noop`, `unchanged`, `unchanged_truncated` and `changes_truncated` are omitted when not applicable. `lines` counts the result snapshot on success and the base snapshot (`rev`) on a compile-time `INVALID_RANGE`.

On a non-noop success, `changes` maps the eligible changed operations in 0-based input-index order (`i`). Each entry gives the old side (`old:[a,b]` in base rows, or `old_after:n` for an insert/copy point) and, when it is a whole result row span measured from the actual result bytes, the new side (`new:[c,d]` in result rows, or `new_after:m` for a deletion). If the payload merges with a neighbouring row or a previous edit left the preceding row unterminated, the entry reports only `i`, the old side and `read_required:true`, never a fabricated `new`/`new_after`. Stationary equal-span edits are omitted unless the batch was rebased (`rebased:true` includes all changed operations) or `read_required` applies. At most the first 8 eligible entries are reported; `changes_truncated:true` marks omitted eligible entries. `changes` and `unchanged` share a 2048-byte compact JSON budget including markers: entries are dropped from the tail of `changes` first, and from `unchanged` only once `changes` is empty, never cut mid-entry. An active move is eligible even if another edit offsets its displacement; it reports the original source and the new destination. `EditTool::execute` returns a JSON value; `Tool::call` returns JSON in the output text.

Choose one `feedback` mode. The legacy Boolean `include_diff` selects `diff` when true and `summary` when false; specifying both keys is invalid. Feedback never changes a valid edit's transaction. Errors and unverified commits return neither preview nor diff.

| Mode | Successful response |
| --- | --- |
| `minimal` | `status`, `rev`, `applied`, `changed`, `rebased`, `lines`, and `noop` when applicable. |
| `summary` (default) | Minimal plus the bounded position and unchanged-index metadata above. |
| `preview` | Summary plus authorized result windows `[{"start":1,"text":"A\nbeta\n"}]` (one-based, original terminators, no BOM). One context row on each side; deletions at a boundary show its neighbours. Touching windows merge. At most 3 windows, 12 whole rows and 2,048 bytes of compact JSON for the array; `preview_truncated:true` indicates a shortened prefix. Authorized no-op: `[]`. |
| `diff` | Summary plus a unified patch (empty on no-op). Files with an unterminated last row or over 8,192 combined rows use local splice-based hunks with three context rows per side and explicit missing-newline markers. Ambiguous paths or a patch larger than `EditConfig::max_diff_bytes` (default 256 KiB of UTF-8 before JSON escaping) yield `diff_notice` with reason and file sizes instead of a partial patch. |
Every operation uses the **same base revision**, not the previous operation's result. `range`, `source` and `ref` are 1-based inclusive whole lines including terminators. A final newline adds no empty line. `after` runs from 0 (start, after any BOM) through the line count.

| Example element of `edits` | Effect |
| --- | --- |
| `{"op":"replace","range":[1,2],"text":"A"}` | Replace lines 1–2. |
| `{"op":"delete","range":[2,2]}` | Remove line 2. |
| `{"op":"insert","after":0,"text":"title"}` | Insert at the start. |
| `{"op":"copy","source":[1,1],"after":2}` | Insert a copy of line 1 after line 2. |
| `{"op":"move","source":[20,35],"after":80}` | Relocate a block atomically; in isolation its new range is `[65,80]`. |
| `{"op":"substitute","range":[1,2],"from":"alpha","to":"A","expect":1}` | Replace literal, non-overlapping matches. `from` must be nonempty and the count must equal positive integer `expect` (default 1), or the precondition fails. |
| `{"op":"substitute","from":"alpha","to":"A"}` | Search the entire file body (excluding BOM) with explicit host permission. Exactly one match is required; `expect` must be omitted or 1. |
| `{"op":"compose","range":[1,2],"join":"lines","parts":[{"text":"{"},{"ref":[1,2],"indent":2},{"text":"}"}]}` | Enclose lines 1–2 and indent their nonblank rows. |
| `{"op":"compose","range":[1,2],"parts":[{"ref":[2,2],"indent":2},{"text":"end\n"}]}` | Replace with concatenated parts. The default `join:"exact"` supplies no implicit separators or final newline repair. |

On a `compose` reference, `indent` adds 0–256 spaces to nonblank source lines (default 0). References preserve source endings. `newline` normalizes LF and CRLF in literals, including `from` and `to`. Default `auto` uses CRLF for CRLF files and LF otherwise; for mixed endings specify `lf` or `crlf` when generating newlines. Files must be UTF-8; preserve the BOM and avoid NUL and bare CR.

`compose` with `join:"lines"` skips empty parts and adds a policy separator only when the accumulated text lacks a final LF and the next part starts with neither LF nor CRLF. Explicit blank lines remain. If a nonempty result still lacks a terminator and the target had one, it inherits that exact LF or CRLF.

To enclose a block, use one `compose` with `join:"lines"`. Set `range` and `ref` to the same complete body in the snapshot. Supply the opening and closing lines as separate text parts without terminators. For a header alone, omit the closing part. If the body starts with LF or CRLF, that break separates it from the header; end the header with a newline to preserve the leading blank line. A closer after an unterminated body gets a separator before it and no final newline. Neither join mode strips a final reference's newline.

`move` rejects `start <= after < end`; `start - 1` and `end` are no-ops that still validate and reserve both footprints. Moving to or from an unterminated EOF keeps the file unterminated, preserving internal line endings and using `newline` for a new separator. Moving away from open EOF also checks the predecessor and consumes its terminator. A move that would leave an empty unterminated last row is invalid. The BOM stays outside the block.

Optional `guard` is a nonempty object. For `replace`, `delete` and `compose`, combine `first` and `last` (whole boundary lines without terminators) and `contains` (nonempty literal anywhere in the target). For `insert` and `copy`, use `{"prev":"line contents"}` for the whole line numbered `after`, which must be positive. `move` and `substitute` reject guards. All conditions must match the base exactly, including case and whitespace; duplicates can still match. Each string is at most 4,096 UTF-8 bytes without CR, LF or NUL. `contains` checks share a separate `max_file_bytes` scan budget for raw target spans. A mismatch returns `AGT_EDIT_GUARD_MISMATCH` with `next:"read_target"` without revealing file text.

Nonempty `replace` results inherit the range's final terminator if missing. Nonempty `insert` and `copy` add a separator at unterminated EOF and supply a missing trailing newline before existing text or after a terminated line.

### Conflicts and retention

Batch writes must be disjoint (`AGT_EDIT_OVERLAP`), including local no-ops. Adjacent nonempty spans are allowed. Both `move` footprints are write targets. Read dependencies are not write reservations: a `copy` still reads the original source even when another edit replaces it.

`substitute` scans the original area left to right, without searching replacements. Only the matched bytes are reserved and journaled, so searches of the same area can coexist if their hits are disjoint. One operation counts once in `changed` or `unchanged`. In the change map `old` names the search area, not a claim that every row changed. Separated hits and results that do not occupy whole rows use `read_required:true`. Diff and preview can now be narrower.

By default (`boundary:"strict"`), insertion points conflict with one another at the same position and with a span touching the point, **including either endpoint**. Set `boundary:"ordered"` on the request to allow `insert` and `copy` together and at endpoints of `replace`, `delete` and `compose`. Order is left result, nonempty insertion blocks in input order, then right result. Missing separators are supplied between blocks; empty results do not create rows. For example, inserting `x` then `y` at the end of `A` yields `A\nx\ny`. A surviving unterminated left target result makes this seam ambiguous (`OVERLAP`). Points inside spans and points touching moves or substitute matches still conflict.

Rebase always uses strict boundaries for every target and read dependency, including each entire search area, `copy` source, `ref`, `guard.prev` and the predecessor consumed by a move. Even a reverted change invalidates a whole-file search. A later edit can rebase across earlier substitutions when its own dependencies were untouched.

For a batch containing a range-free search, parsing and revision/chain checks still run first. The tool then checks host permission once against the current version, and rejects any intervening journal event with `AGT_EDIT_TARGET_MODIFIED` at the first global search index. These checks precede compilation of **all** operations, even earlier ranged searches.

If the full snapshot exceeds the edit limit or cannot be loaded as editable text, `read` tries the requested window alone. Successful text starts with `Read only (no edit revision).` and has `rev: None`. Missing trusted version information still fails with `AGT_READ_UNSAFE_PATH`. Source I/O failures while reading the window use `AGT_READ_SOURCE_FAILED`.

`rebase` defaults to `true`. Only tracked changes can be replayed: each journal step must reproduce its child, and mapped spans must retain valid boundaries and identical bytes. There is no fuzzy search. Modified spans yield `AGT_EDIT_TARGET_MODIFIED`, untracked changes `AGT_EDIT_EXTERNAL_CHANGE`, and a lost CAS `AGT_EDIT_CONCURRENT_CHANGE`. Set `rebase:false` to reject any stale base. Unknown, expired, foreign or wrong-file revisions yield `AGT_EDIT_STALE_REVISION`.

`conflict` and `error` results include `code` (always prefixed with `AGT_EDIT_`), `message` and, when applicable, a zero-based `edit_index`. No partial batch is published. Read again and rebuild conflicting edits. **`committed_unverified` means the host committed but verification failed.** `rev` is null; inspect a fresh read before doing anything else. Do not retry blindly.

`EditConfig` defaults to 128 snapshots and 128 MiB of file and journal payload across the session. FIFO eviction drops unreachable journal entries and keeps the newest snapshot. The default limit is 16 MiB each for a file, expanded batch and result, 256 edits per batch and 1,024 parts per `compose`.

**Compatibility limit:** a transaction now allows at most 4,096 physical splices, counting one per substitution hit, two per move and one per other edit, including identities and stationary moves. Previously accepted larger requests can fail with `AGT_EDIT_LIMIT_EXCEEDED`, `reason:"splices"`, `limit:4096`, the zero-based `edit_index` and `next:"revise"`, before any CAS. Narrow the search or split the work using fresh coordinates. The byte budget still charges the full expanded search area per substitute, including unchanged gaps; output size is checked separately.

### Recovery diagnostics (F1.4)

Every `error` and `conflict` result carries `next`; the ambiguous codes also carry a `reason`, and a cause that names a place carries `field`:

| Field | Values |
| --- | --- |
| `next` | `revise` (fix the request and resend), `read_target` (the target changed: read it again), `read_file` (revision stale or the file changed outside the session), `stop` (do not resend: missing, forbidden, rejected, unsafe path, unsupported encoding, metadata or I/O failure, internal error, file over the limit) |
| `field` | Optional. The request path that failed, relative to `edits[edit_index]` when `edit_index` is present and to the request root otherwise. Closed tokens only: `""` (the containing object itself), `path`, `rev`, `edits`, `rebase`, `boundary`, `newline`, `include_diff`, `feedback`, then `guard`, `guard.first`, `guard.last`, `guard.contains`, `guard.prev`, `join`, `op`, `text`, `range`, `after`, `source`, `from`, `to`, `expect`, `before`, `indent`, `parts`, or a compose part `parts[k]`, `parts[k].text`, `parts[k].ref`, `parts[k].indent`. It never echoes an unknown key, a request value, a line or a message |
| `reason` | `OVERLAP`: `same_point`, `touching_boundary`, `intersection`; `PRECONDITION_FAILED`: `match_count`, `bom_changed`; `LIMIT_EXCEEDED`: `file`, `batch`, `output`, `literal`, `splices` |

Except for `splices`, `LIMIT_EXCEEDED` carries `limit_bytes` and, when the check measured one size, `actual_bytes` (`file`, `output`, `literal`). A `batch` overflow is a running budget: it reports `limit_bytes` and no `actual_bytes`.

`next` is a suggestion and **not retry permission**: a `stop` or read action means do not resend the same request. Repair the whole batch, not a fragment: every edit is re-validated against the one base snapshot. A request rejected **before commit** — parse, compile, overlap or candidate size — makes no CAS call and leaves the file and revision unchanged; keep the same base `rev` only when it is still valid and `next` is `revise`, since only a fresh read gives you new line numbers for a new snapshot. That guarantee ends at commit: a host CAS that finds the file already changed returns `AGT_EDIT_CONCURRENT_CHANGE`, an untracked external write returns `AGT_EDIT_EXTERNAL_CHANGE`, and a commit that could not be verified returns `committed_unverified` with `rev: null` — read again before anything else and never resend that request.

The `substitute` match diagnostics report `expected`, `actual`, the first five match start lines in `matches` (with `matches_truncated: true` when there are more) and `next: "read_target"` when nothing matched. Narrowing the range does not raise `expect` for you: read again and pass the count you mean rather than raising `expect` until it fits. A stale or modified target reports `AGT_EDIT_TARGET_MODIFIED` instead, and never leaks `expected`/`actual`/`matches` from the superseded base.

**Migration (breaking): `compose.parts` must not be empty.** `parts: []` used to **delete** the range; it is now rejected with `AGT_EDIT_INVALID_REQUEST`, `field: "parts"`, `next: "revise"` and a message that says to use `delete` for the same range, and the JSON schema carries `minItems: 1`. Send `{"op": "delete", "range": [a, b]}` instead. This ships as a breaking change in the next breaking release; nonempty `compose` parts are unchanged.

### Unverified commits (F1.5)

After one successful CAS the commit is verified once. A matching readback returns the normal `ok` result with a non-null `rev`; anything else returns one structured `committed_unverified` result carrying exactly these seven keys:

```json
{"status":"committed_unverified","rev":null,"applied":1,"warnings":["Commit succeeded but verification failed. Read again before editing."],"committed":true,"reason":"version_mismatch","next":"verify"}
```

`Tool::call` still reports it as an error output because `status != "ok"`. `applied` stays the request count, the `warnings` array keeps its existing text, `committed: true` records that the host already published the candidate bytes, and `rev` stays present with `null`. No speculative field is published: no non-null `rev`, `diff`, `diff_notice`, `changed`, `changes`, `unchanged` or line mapping. Verification adds no second CAS and no second write, and the tool never retries on its own.

`reason` is the first matching cause in this priority order:

| Priority | `reason` | Condition after the successful CAS |
| ---: | --- | --- |
| 1 | `canonical_path_changed` | the committed canonical path differs from the current head version immediately before the CAS (after any rebase), not the request's base revision |
| 2 | `stamp_unchanged` | canonical path equal and the committed version equals that current head version (stamp not advanced), again not the request's base revision |
| 3 | `readback_failed` | the verification readback cannot load an editable file (missing, forbidden, I/O, unsafe path) |
| 4 | `version_mismatch` | readback loaded and its version differs from the committed one, even when the bytes equal the candidate |
| 5 | `content_mismatch` | readback version equals the committed one and its bytes differ from the candidate |

Causes 1-2 are decided from the CAS result before any verification readback, so they add zero post-commit verification lookups (the pre-commit load of the current head already happened); causes 3-5 make exactly one verification lookup.

`next: "verify"` is advisory: read again before deciding anything, because `rev` is `null` and the unverified request is never resent. No rejection is a blanket retry: only `next: "revise"` invites resending, and then only the whole corrected batch with coordinates valid for the `rev` you name.

See the [edit integration tests](tests/edit_fs.rs).

## License

Copyright (c) 2026 [Nexifle Lab](https://nexifle.com). Licensed under the [MIT license](LICENSE).
