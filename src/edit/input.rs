use super::{EditConfig, Result, invalid};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request<'a> {
    pub path: &'a str,
    pub rev: &'a str,
    #[serde(borrow)]
    pub edits: Vec<Op<'a>>,
    #[serde(default = "yes")]
    pub rebase: bool,
    #[serde(default)]
    pub include_diff: bool,
    #[serde(default)]
    pub newline: Newline,
}
fn yes() -> bool {
    true
}
#[derive(Default, Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub(super) enum Newline {
    #[default]
    Auto,
    Lf,
    Crlf,
}
pub(super) type Lines = [i64; 2];
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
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
    Substitute {
        range: Lines,
        from: &'a str,
        to: &'a str,
        expect: usize,
    },
    Wrap {
        range: Lines,
        before: &'a str,
        after: &'a str,
        #[serde(default)]
        indent: usize,
    },
    Compose {
        range: Lines,
        #[serde(borrow)]
        parts: Vec<Part<'a>>,
    },
}
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Part<'a> {
    Literal {
        text: &'a str,
    },
    Reference {
        r#ref: Lines,
        #[serde(default)]
        indent: usize,
    },
}

// Tagged and untagged serde enums buffer nested values before rejecting unknown
// fields. Bound the containers first, including those in malformed requests.
fn check_fields(value: &Value, config: &EditConfig, part: bool) -> Result<()> {
    let malformed = || invalid("Invalid edit operation or fields");
    let fields = value.as_object().ok_or_else(malformed)?;
    if fields.len() > if part { 2 } else { 5 } {
        return Err(malformed());
    }
    let has_after = match value.get("op").and_then(Value::as_str) {
        Some("insert") => fields.contains_key("text"),
        Some("copy") => fields.contains_key("source"),
        _ => false,
    };
    if has_after && fields.len() == 3 && fields.get("after").is_some_and(|v| !v.is_i64()) {
        return Err(super::error("INVALID_RANGE", "After outside revision"));
    }
    for (key, field) in fields {
        match (part, key.as_str()) {
            (false, "parts") => {
                let parts = field
                    .as_array()
                    .filter(|p| p.len() <= config.max_parts)
                    .ok_or_else(malformed)?;
                for item in parts {
                    check_fields(item, config, true)?;
                }
            }
            (false, "range" | "source") | (true, "ref") => {
                let pair = field
                    .as_array()
                    .filter(|p| p.len() == 2)
                    .ok_or_else(malformed)?;
                if !pair.iter().all(|n| n.is_i64() || n.is_u64()) {
                    return Err(malformed());
                }
                if !pair.iter().all(Value::is_i64) {
                    return Err(super::error("INVALID_RANGE", "Range outside revision"));
                }
            }
            _ if field.is_array() || field.is_object() => return Err(malformed()),
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn parse<'a>(input: &'a Value, config: &EditConfig) -> Result<Request<'a>> {
    let edits = input
        .get("edits")
        .and_then(Value::as_array)
        .filter(|ops| !ops.is_empty() && ops.len() <= config.max_edits)
        .ok_or_else(|| invalid("Invalid or too many edits"))?;
    for (index, op) in edits.iter().enumerate() {
        if let Err(mut err) = check_fields(op, config, false) {
            err["edit_index"] = json!(index);
            return Err(err);
        }
    }
    let req = Request::deserialize(input).map_err(|_| {
        if let Some(i) = edits.iter().position(|op| Op::deserialize(op).is_err()) {
            let mut err = invalid("Invalid edit operation or fields");
            err["edit_index"] = json!(i);
            err
        } else {
            invalid("Expected path, rev, edits and optional rebase, newline, include_diff")
        }
    })?;
    crate::path::check_model_path(req.path).map_err(|_| invalid("Invalid path"))?;
    Ok(req)
}

pub(super) fn schema(config: &EditConfig) -> Value {
    let lines =
        json!({"type":"array","minItems":2,"maxItems":2,"items":{"type":"integer","minimum":1}});
    let string = json!({"type":"string"});
    let wrapper = json!({"type":"string","minLength":1,"pattern":r"^[^\r\n\u0000]+(?:\r?\n)?$"});
    let after = json!({"type":"integer","minimum":0});
    let indent = json!({"type":"integer","minimum":0,"maximum":256});
    let object = |fields: Value| {
        let required: Vec<_> = fields
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| *k != "indent")
            .collect();
        json!({"type":"object","properties":fields,"required":required,"additionalProperties":false})
    };
    let op = |kind: &str, mut fields: Value| {
        fields["op"] = json!({"const":kind,"type":"string"});
        object(fields)
    };
    let parts = json!({"type":"array","maxItems":config.max_parts,"items":{"oneOf":[object(json!({"text":string})),object(json!({"ref":lines,"indent":indent}))]}});
    let operations = [
        op("replace", json!({"range":lines,"text":string})),
        op("delete", json!({"range":lines})),
        op("insert", json!({"after":after,"text":string})),
        op("copy", json!({"after":after,"source":lines})),
        op(
            "substitute",
            json!({"range":lines,"from":{"type":"string","minLength":1},"to":string,"expect":{"type":"integer","minimum":1}}),
        ),
        op(
            "wrap",
            json!({"range":lines,"before":wrapper,"after":wrapper,"indent":indent}),
        ),
        op("compose", json!({"range":lines,"parts":parts})),
    ];
    json!({"type":"object","additionalProperties":false,"required":["path","rev","edits"],"properties":{
"path":{"type":"string","minLength":1},"rev":{"type":"string","minLength":1},"edits":{"type":"array","minItems":1,"maxItems":config.max_edits,"items":{"oneOf":operations}},"rebase":{"type":"boolean","default":true},"newline":{"type":"string","enum":["auto","lf","crlf"]},"include_diff":{"type":"boolean","default":false}}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::MAX_MODEL_PATH_BYTES;

    fn validate(path: &str) -> Result<()> {
        let input = json!({"path":path,"rev":"r","edits":[{"op":"delete","range":[1,1]}]});
        parse(&input, &EditConfig::default()).map(|_| ())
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
