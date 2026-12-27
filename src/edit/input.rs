use super::{EditCode, Failure};
use super::{EditConfig, Result, at, error, invalid, part_here, part_path, registry::valid};
use serde_json::{Map, Value, json};

pub(super) struct Request<'a> {
    pub path: &'a str,
    pub rev: &'a str,
    pub edits: Vec<Edit<'a>>,
    pub rebase: bool,
    pub ordered: bool,
    pub feedback: Feedback,
    pub newline: Newline,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Feedback {
    Minimal,
    Summary,
    Preview,
    Diff,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Join {
    Exact,
    Lines,
}

pub(super) struct Edit<'a> {
    pub op: Op<'a>,
    guard: Option<Guard<'a>>,
}
impl<'a> Edit<'a> {
    pub fn guard(&self) -> Option<&Guard<'a>> {
        self.guard.as_ref()
    }
}
pub(super) enum Guard<'a> {
    Range {
        first: Option<&'a str>,
        last: Option<&'a str>,
        contains: Option<&'a str>,
    },
    Prev {
        prev: &'a str,
    },
}
#[derive(Default, Clone, Copy)]
pub(super) enum Newline {
    #[default]
    Auto,
    Lf,
    Crlf,
}
pub(super) type Lines = [i64; 2];
pub(super) enum Op<'a> {
    Replace {
        range: Lines,
        text: &'a str,
    },
    Delete {
        range: Lines,
    },
    Insert {
        after: i64,
        text: &'a str,
    },
    Copy {
        source: Lines,
        after: i64,
    },
    Move {
        source: Lines,
        after: i64,
    },
    Substitute {
        range: Option<Lines>,
        from: &'a str,
        to: &'a str,
        expect: usize,
    },
    Compose {
        range: Lines,
        parts: Vec<Part<'a>>,
        join: Join,
    },
}
pub(super) enum Part<'a> {
    Literal { text: &'a str },
    Reference { r#ref: Lines, indent: usize },
}

const ROOT_KEYS: [&str; 8] = [
    "path",
    "rev",
    "edits",
    "rebase",
    "newline",
    "include_diff",
    "feedback",
    "boundary",
];
/// Keys that can appear in an edit object at all: `op` plus the union of every
/// op's content keys. A key outside this set is a container-shape defect that is
/// reported before the op name is read (an unknown op cannot decide which keys
/// are legal, but it can still be beaten by a key no op accepts).
const SHAPE_KEYS: [&str; 11] = [
    "op", "range", "text", "after", "source", "from", "to", "expect", "parts", "guard", "join",
];
/// Allowed content keys per operation, in schema order (the order that decides
/// the first failure inside one edit).
fn content_keys(op: &str) -> Option<&'static [&'static str]> {
    Some(match op {
        "replace" => &["range", "text"],
        "delete" => &["range"],
        "insert" => &["after", "text"],
        "copy" => &["after", "source"],
        "move" => &["source", "after"],
        "substitute" => &["range", "from", "to", "expect"],
        "compose" => &["range", "parts", "join"],
        _ => return None,
    })
}
fn bad(field: &str) -> Failure {
    at(invalid("Invalid edit operation or fields"), field)
}
/// Required string that is also a valid literal (no bare CR or NUL).
fn string<'a>(obj: &'a Map<String, Value>, key: &str, field: &str) -> Result<&'a str> {
    let value = obj
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| bad(field))?;
    if !valid(value) {
        return Err(at(invalid("Bare CR and NUL are unsupported"), field));
    }
    Ok(value)
}
/// `range`/`source`/`ref`: exactly two integers. A value outside i64 is
/// parse-phase `INVALID_RANGE` on the field, without a `range` echo.
fn lines(obj: &Map<String, Value>, key: &str, field: &str) -> Result<Lines> {
    let pair = obj
        .get(key)
        .and_then(Value::as_array)
        .filter(|pair| pair.len() == 2)
        .ok_or_else(|| bad(field))?;
    let mut out = [0i64; 2];
    for (slot, value) in pair.iter().enumerate() {
        match (value.as_i64(), value.as_u64()) {
            (Some(n), _) => out[slot] = n,
            (None, Some(_)) => {
                return Err(at(
                    error(EditCode::InvalidRange, "Range outside revision"),
                    field,
                ));
            }
            _ => return Err(bad(field)),
        }
    }
    Ok(out)
}
/// `after`: an i64 (a negative one is rejected in compile); a `u64` above
/// `i64::MAX` is parse-phase `INVALID_RANGE` echoing the request integer, and
/// any other type is `INVALID_REQUEST` on `after`.
fn after_of(obj: &Map<String, Value>) -> Result<i64> {
    match obj.get("after") {
        Some(value) => match (value.as_i64(), value.as_u64()) {
            (Some(n), _) => Ok(n),
            (None, Some(n)) => {
                let mut e = at(
                    error(EditCode::InvalidRange, "After outside revision"),
                    "after",
                );
                e.diagnostic.after = Some(n.into());
                Err(e)
            }
            _ => Err(bad("after")),
        },
        None => Err(bad("after")),
    }
}
/// `expect`: a positive `usize` (`1..=u64::MAX` on a 64-bit target). Zero, a
/// negative or fractional number and anything above `u64` are `INVALID_REQUEST`
/// on `expect`; a value above `i64::MAX` is accepted here and proceeds to the
/// compile phase, where it is echoed verbatim in `expected`.
fn expect_of(obj: &Map<String, Value>) -> Result<usize> {
    if !obj.contains_key("expect") {
        return Ok(1);
    }
    let refuse = || {
        at(
            invalid("Substitute requires nonempty from and positive expect"),
            "expect",
        )
    };
    match obj.get("expect").and_then(Value::as_u64) {
        Some(n) if n >= 1 => usize::try_from(n).map_err(|_| refuse()),
        _ => Err(refuse()),
    }
}
fn indent_of(obj: &Map<String, Value>, field: &str) -> Result<usize> {
    match obj.get("indent") {
        None => Ok(0),
        Some(value) => match value.as_i64() {
            Some(n) if (0..=256).contains(&n) => Ok(n as usize),
            _ => Err(at(invalid("Indent must be 0..256"), field)),
        },
    }
}
/// `compose.parts`: a non-empty array of at most `max_parts` parts (the empty
/// list is the approved F1.4.6 rejection), validated in index order.
fn parts_of<'a>(obj: &'a Map<String, Value>, config: &EditConfig) -> Result<Vec<Part<'a>>> {
    let list = match obj.get("parts").and_then(Value::as_array) {
        Some(list) if list.len() <= config.max_parts && !list.is_empty() => list,
        Some(list) if list.is_empty() => {
            return Err(at(
                invalid("compose.parts must not be empty; use delete for the same range"),
                "parts",
            ));
        }
        _ => return Err(bad("parts")),
    };
    let mut out = Vec::with_capacity(list.len());
    for (index, value) in list.iter().enumerate() {
        out.push(part_of(value, index)?);
    }
    Ok(out)
}
/// One compose part, in the fixed order object shape → text → ref → indent.
fn part_of<'a>(value: &'a Value, k: usize) -> Result<Part<'a>> {
    let here = part_here(k);
    let obj = value
        .as_object()
        .ok_or_else(|| at(invalid("Invalid compose part"), &here))?;
    if obj
        .keys()
        .any(|key| !matches!(key.as_str(), "text" | "ref" | "indent"))
    {
        return Err(at(invalid("Invalid compose part"), &here));
    }
    if let Some(text) = obj.get("text") {
        // A bad `text` wins over the text+ref presence conflict.
        let text = text
            .as_str()
            .ok_or_else(|| at(invalid("Invalid compose part"), &part_path(k, "text")))?;
        if !valid(text) {
            return Err(at(
                invalid("Bare CR and NUL are unsupported"),
                &part_path(k, "text"),
            ));
        }
        if obj.contains_key("ref") {
            return Err(at(
                invalid("A compose part has either text or ref"),
                &part_path(k, "ref"),
            ));
        }
        if obj.contains_key("indent") {
            return Err(at(
                invalid("A text compose part has no indent"),
                &part_path(k, "indent"),
            ));
        }
        return Ok(Part::Literal { text });
    }
    if obj.contains_key("ref") {
        let r#ref = lines(obj, "ref", &part_path(k, "ref"))?;
        let indent = indent_of(obj, &part_path(k, "indent"))?;
        return Ok(Part::Reference { r#ref, indent });
    }
    Err(at(invalid("A compose part needs text or ref"), &here))
}

const MAX_GUARD_BYTES: usize = 4096;

/// Check each borrowed string's byte length before scanning its contents.
fn guard_string<'a>(value: Option<&'a Value>, field: &str) -> Result<Option<&'a str>> {
    let Some(value) = value else { return Ok(None) };
    let text = value.as_str().ok_or_else(|| bad("guard"))?;
    if text.len() > MAX_GUARD_BYTES {
        let mut e = at(
            error(EditCode::LimitExceeded, "Guard string exceeds 4096 bytes"),
            field,
        );
        e.diagnostic.reason = Some("literal");
        e.diagnostic.limit_bytes = Some(MAX_GUARD_BYTES);
        e.diagnostic.actual_bytes = Some(text.len() as u64);
        return Err(e);
    }
    if (field == "guard.contains" && text.is_empty())
        || text.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
    {
        return Err(bad(field));
    }
    Ok(Some(text))
}

fn guard_of<'a>(value: &'a Value, op: &Op<'_>) -> Result<Guard<'a>> {
    let point = match op {
        Op::Insert { after, .. } | Op::Copy { after, .. } => Some(*after),
        _ => None,
    };
    let obj = value.as_object().ok_or_else(|| bad("guard"))?;
    let keys: &[&str] = if point.is_some() {
        &["prev"]
    } else {
        &["first", "last", "contains"]
    };
    // All keys and types must be valid before any string's length/content check.
    if obj.is_empty()
        || obj
            .iter()
            .any(|(key, value)| !keys.contains(&key.as_str()) || !value.is_string())
    {
        return Err(bad("guard"));
    }
    if let Some(after) = point {
        let prev = guard_string(obj.get("prev"), "guard.prev")?.ok_or_else(|| bad("guard"))?;
        if after == 0 {
            return Err(bad("guard.prev"));
        }
        Ok(Guard::Prev { prev })
    } else {
        Ok(Guard::Range {
            first: guard_string(obj.get("first"), "guard.first")?,
            last: guard_string(obj.get("last"), "guard.last")?,
            contains: guard_string(obj.get("contains"), "guard.contains")?,
        })
    }
}

/// One edit: object shape → op-specific shape → content fields → guard.
fn op_of<'a>(value: &'a Value, config: &EditConfig) -> Result<Edit<'a>> {
    let here = || at(invalid("Invalid edit operation or fields"), "");
    let obj = value.as_object().ok_or_else(here)?;
    let guard = obj.get("guard");
    if (guard.is_none() && obj.len() > 5)
        || obj.keys().any(|key| !SHAPE_KEYS.contains(&key.as_str()))
    {
        return Err(here());
    }
    let name = obj
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("op"))?;
    let keys = content_keys(name).ok_or_else(|| bad("op"))?;
    if guard.is_some() && matches!(name, "substitute" | "move") {
        return Err(bad("guard"));
    }
    if (guard.is_some() && obj.len() > keys.len() + 2)
        || obj
            .keys()
            .any(|key| key != "op" && key != "guard" && !keys.contains(&key.as_str()))
    {
        return Err(here());
    }
    let op = match name {
        "replace" => Op::Replace {
            range: lines(obj, "range", "range")?,
            text: string(obj, "text", "text")?,
        },
        "delete" => Op::Delete {
            range: lines(obj, "range", "range")?,
        },
        "insert" => Op::Insert {
            after: after_of(obj)?,
            text: string(obj, "text", "text")?,
        },
        "copy" => Op::Copy {
            after: after_of(obj)?,
            source: lines(obj, "source", "source")?,
        },
        "move" => Op::Move {
            source: lines(obj, "source", "source")?,
            after: after_of(obj)?,
        },
        "substitute" => {
            let range = obj
                .get("range")
                .map(|_| lines(obj, "range", "range"))
                .transpose()?;
            let from = string(obj, "from", "from")?;
            if from.is_empty() {
                return Err(at(
                    invalid("Substitute requires nonempty from and positive expect"),
                    "from",
                ));
            }
            let to = string(obj, "to", "to")?;
            let expect = expect_of(obj)?;
            if range.is_none() && expect != 1 {
                return Err(at(
                    invalid("Substitute without range requires expect 1"),
                    "expect",
                ));
            }
            Op::Substitute {
                range,
                from,
                to,
                expect,
            }
        }
        "compose" => Op::Compose {
            range: lines(obj, "range", "range")?,
            parts: parts_of(obj, config)?,
            join: match obj.get("join") {
                None => Join::Exact,
                Some(value) => match value.as_str() {
                    Some("exact") => Join::Exact,
                    Some("lines") => Join::Lines,
                    _ => return Err(bad("join")),
                },
            },
        },
        _ => return Err(bad("op")),
    };
    let guard = guard.map(|value| guard_of(value, &op)).transpose()?;
    Ok(Edit { op, guard })
}

pub(super) fn parse<'a>(input: &'a Value, config: &EditConfig) -> Result<Request<'a>> {
    let root = || {
        at(
            invalid(
                "Expected path, rev, edits and optional rebase, newline, feedback or include_diff",
            ),
            "",
        )
    };
    let obj = input.as_object().ok_or_else(root)?;
    if obj.keys().any(|key| !ROOT_KEYS.contains(&key.as_str())) {
        return Err(root());
    }
    let path = obj
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| at(invalid("Invalid path"), "path"))?;
    crate::path::check_model_path(path).map_err(|_| at(invalid("Invalid path"), "path"))?;
    let rev = obj
        .get("rev")
        .and_then(Value::as_str)
        .ok_or_else(|| at(invalid("Invalid rev"), "rev"))?;
    let edits_value = obj
        .get("edits")
        .and_then(Value::as_array)
        .filter(|ops| !ops.is_empty() && ops.len() <= config.max_edits)
        .ok_or_else(|| at(invalid("Invalid or too many edits"), "edits"))?;
    let rebase = match obj.get("rebase") {
        None => true,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| at(invalid("rebase must be a boolean"), "rebase"))?,
    };
    let newline = match obj.get("newline") {
        None => Newline::Auto,
        Some(value) => match value.as_str() {
            Some("auto") => Newline::Auto,
            Some("lf") => Newline::Lf,
            Some("crlf") => Newline::Crlf,
            _ => return Err(at(invalid("newline must be auto, lf or crlf"), "newline")),
        },
    };
    let feedback = match (obj.get("feedback"), obj.get("include_diff")) {
        (Some(_), Some(_)) => {
            return Err(at(
                invalid("Use feedback or include_diff, not both"),
                "feedback",
            ));
        }
        (Some(mode), None) => match mode.as_str() {
            Some("minimal") => Feedback::Minimal,
            Some("summary") => Feedback::Summary,
            Some("preview") => Feedback::Preview,
            Some("diff") => Feedback::Diff,
            _ => return Err(at(invalid("Invalid feedback mode"), "feedback")),
        },
        (None, Some(Value::Bool(true))) => Feedback::Diff,
        (None, None | Some(Value::Bool(false))) => Feedback::Summary,
        (None, Some(_)) => {
            return Err(at(
                invalid("include_diff must be a boolean"),
                "include_diff",
            ));
        }
    };
    let ordered = match obj.get("boundary") {
        None => false,
        Some(value) => match value.as_str() {
            Some("strict") => false,
            Some("ordered") => true,
            _ => {
                return Err(at(
                    invalid("boundary must be strict or ordered"),
                    "boundary",
                ));
            }
        },
    };
    let mut edits = Vec::with_capacity(edits_value.len());
    for (index, value) in edits_value.iter().enumerate() {
        let op = op_of(value, config).map_err(|mut e| {
            e.diagnostic.edit_index = Some(index);
            e
        })?;
        edits.push(op);
    }
    Ok(Request {
        path,
        rev,
        edits,
        rebase,
        ordered,
        feedback,
        newline,
    })
}

pub(super) fn schema(config: &EditConfig) -> Value {
    let lines =
        json!({"type":"array","minItems":2,"maxItems":2,"items":{"type":"integer","minimum":1}});
    let string = json!({"type":"string"});
    let after = json!({"type":"integer","minimum":0});
    let indent = json!({"type":"integer","minimum":0,"maximum":256});
    // JSON Schema counts characters; the parser enforces the UTF-8 byte limit.
    let guard_line =
        json!({"type":"string","maxLength":MAX_GUARD_BYTES,"pattern":r"^[^\r\n\u0000]*$"});
    let mut guard_contains = guard_line.clone();
    guard_contains["minLength"] = json!(1);
    let range_guard = json!({"type":"object","minProperties":1,"additionalProperties":false,"properties":{"first":guard_line,"last":guard_line,"contains":guard_contains}});
    let point_guard = json!({"type":"object","minProperties":1,"additionalProperties":false,"properties":{"prev":guard_line}});
    let object = |fields: Value| {
        let required: Vec<_> = fields
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| !matches!(k.as_str(), "indent" | "guard" | "expect" | "join"))
            .collect();
        json!({"type":"object","properties":fields,"required":required,"additionalProperties":false})
    };
    let op = |kind: &str, mut fields: Value| {
        fields["op"] = json!({"const":kind,"type":"string"});
        object(fields)
    };
    let parts = json!({"type":"array","minItems":1,"maxItems":config.max_parts,"items":{"oneOf":[object(json!({"text":string})),object(json!({"ref":lines,"indent":indent}))]}});
    let operations = [
        op(
            "replace",
            json!({"range":lines,"text":string,"guard":range_guard}),
        ),
        op("delete", json!({"range":lines,"guard":range_guard})),
        op(
            "insert",
            json!({"after":after,"text":string,"guard":point_guard}),
        ),
        op(
            "copy",
            json!({"after":after,"source":lines,"guard":point_guard}),
        ),
        op("move", json!({"source":lines,"after":after})),
        op(
            "substitute",
            json!({"range":lines,"from":{"type":"string","minLength":1},"to":string,"expect":{"type":"integer","minimum":1,"default":1}}),
        ),
        op(
            "compose",
            json!({"range":lines,"parts":parts,"join":{"type":"string","enum":["exact","lines"],"default":"exact"},"guard":range_guard}),
        ),
        op(
            "substitute",
            json!({"from":{"type":"string","minLength":1},"to":string,"expect":{"type":"integer","const":1,"default":1}}),
        ),
    ];
    json!({"type":"object","additionalProperties":false,"required":["path","rev","edits"],"not":{"required":["feedback","include_diff"]},"properties":{
"path":{"type":"string","minLength":1},"rev":{"type":"string","minLength":1},"edits":{"type":"array","description":"One atomic batch against rev. Run separately requested steps in order. Follow `next` and the tool's recovery rules.","minItems":1,"maxItems":config.max_edits,"items":{"oneOf":operations}},"rebase":{"type":"boolean","default":true},"boundary":{"type":"string","enum":["strict","ordered"],"default":"strict"},"newline":{"type":"string","enum":["auto","lf","crlf"]},"feedback":{"type":"string","enum":["minimal","summary","preview","diff"],"description":"For a patch, select diff on the modifying call. Summary (default) and minimal omit patches. Never combine with include_diff."},"include_diff":{"type":"boolean","description":"Legacy: true=diff, false=summary."}}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::MAX_MODEL_PATH_BYTES;

    fn validate(path: &str) -> std::result::Result<(), Value> {
        let input = json!({"path":path,"rev":"r","edits":[{"op":"delete","range":[1,1]}]});
        parse(&input, &EditConfig::default())
            .map(|_| ())
            .map_err(|e| super::super::outcome::EditOutcome::from(e).render())
    }

    #[test]
    fn rejects_whitespace_only_paths() {
        assert_eq!(
            validate("   ").unwrap_err()["code"],
            "AGT_EDIT_INVALID_REQUEST"
        );
    }

    #[test]
    fn rejects_padded_paths_without_trimming() {
        for path in [" a", "a\n"] {
            assert_eq!(
                validate(path).unwrap_err()["code"],
                "AGT_EDIT_INVALID_REQUEST"
            );
        }
        validate("a b").unwrap();
    }

    #[test]
    fn limits_paths_by_utf8_bytes() {
        let path = "é".repeat(MAX_MODEL_PATH_BYTES / 2);
        validate(&path).unwrap();
        assert_eq!(
            validate(&(path + "a")).unwrap_err()["code"],
            "AGT_EDIT_INVALID_REQUEST"
        );
    }
}
