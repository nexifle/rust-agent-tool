use super::{
    EditConfig, Result, error,
    input::{Lines, Newline, Op, Part, Request},
    invalid, limit,
    registry::{Snapshot, valid, with_rev},
};
use serde_json::json;
use std::ops::Range;
type Span = Range<usize>;
#[derive(Clone)]
pub(super) struct Splice {
    span: Span,
    pub text: String,
}

fn overlap(a: &Span, b: &Span) -> bool {
    if a.is_empty() || b.is_empty() {
        a.start <= b.end && b.start <= a.end
    } else {
        a.start < b.end && b.start < a.end
    }
}
fn transform(span: &mut Span, event: &Splice) -> bool {
    if overlap(span, &event.span) {
        return false;
    }
    if event.span.end <= span.start {
        span.start = span.start - event.span.len() + event.text.len();
        span.end = span.end - event.span.len() + event.text.len();
    }
    true
}

// Splices are journaled in descending order, so each event remains in the
// coordinates produced by the preceding event. Build output in one pass.
pub(super) fn apply(data: &str, events: &[Splice], max: usize) -> Result<String> {
    let mut size = data.len();
    for s in events {
        size -= s.span.len()
    }
    for s in events {
        if s.text.len() > max - size {
            return Err(limit());
        }
        size += s.text.len()
    }
    let mut out = String::with_capacity(size);
    let mut pos = 0;
    for s in events.iter().rev() {
        out.push_str(&data[pos..s.span.start]);
        out.push_str(&s.text);
        pos = s.span.end
    }
    out.push_str(&data[pos..]);
    Ok(out)
}

fn wrapper_line(raw: &str) -> Result<&str> {
    let line = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(raw);
    if line.is_empty() || line.contains(['\r', '\n', '\0']) {
        return Err(invalid("Wrap requires nonempty single lines without NUL"));
    }
    Ok(line)
}

struct Compiler<'a> {
    base: &'a Snapshot,
    current: &'a Snapshot,
    events: &'a [&'a Splice],
    offsets: Vec<u32>,
    eol: Option<&'static str>,
    config: &'a EditConfig,
}
impl<'a> Compiler<'a> {
    fn new(
        base: &'a Snapshot,
        current: &'a Snapshot,
        events: &'a [&'a Splice],
        policy: Newline,
        config: &'a EditConfig,
    ) -> Self {
        // Keep the potentially large index only while compiling the transaction.
        let mut offsets = vec![base.bom() as u32];
        let (mut lf, mut crlf) = (false, false);
        for (i, _) in base.data.match_indices('\n') {
            if i > 0 && base.data.as_bytes()[i - 1] == b'\r' {
                crlf = true
            } else {
                lf = true
            }
            offsets.push((i + 1) as u32);
        }
        if offsets.last() != Some(&(base.data.len() as u32)) {
            offsets.push(base.data.len() as u32)
        }
        let eol = match policy {
            Newline::Auto if lf && crlf => None,
            Newline::Auto if crlf => Some("\r\n"),
            Newline::Crlf => Some("\r\n"),
            _ => Some("\n"),
        };
        Self {
            base,
            current,
            events,
            offsets,
            eol,
            config,
        }
    }
    fn span(&self, [a, b]: Lines) -> Result<Span> {
        if a < 1 || b < a || b as u64 >= self.offsets.len() as u64 {
            let mut e = error("INVALID_RANGE", "Range outside revision");
            e["range"] = json!([a, b]);
            return Err(e);
        }
        Ok(self.offsets[a as usize - 1] as usize..self.offsets[b as usize] as usize)
    }
    fn map(&self, span: Span) -> Result<Span> {
        let mut mapped = span.clone();
        if !self
            .events
            .iter()
            .all(|event| transform(&mut mapped, event))
            || !self.current.boundary(mapped.start)
            || !self.current.boundary(mapped.end)
            || self.current.data.get(mapped.clone()) != Some(&self.base.data[span])
        {
            return Err(with_rev(
                "TARGET_MODIFIED",
                "Target or dependency changed",
                self.current,
            ));
        }
        Ok(mapped)
    }
    fn source(&self, lines: Lines) -> Result<&str> {
        let span = self.span(lines)?;
        self.map(span.clone())?;
        Ok(&self.base.data[span])
    }
    fn newline(&self) -> Result<&str> {
        self.eol.ok_or_else(|| {
            error(
                "NEWLINE_POLICY",
                "Mixed newline file requires explicit lf or crlf",
            )
        })
    }
    fn literal(&self, value: &str) -> Result<String> {
        if !valid(value) {
            return Err(invalid("Bare CR and NUL are unsupported"));
        }
        let max = self.config.max_file_bytes;
        if value.len() > max.saturating_mul(2) {
            return Err(limit());
        }
        if !value.contains('\n') {
            if value.len() > max {
                return Err(limit());
            }
            return Ok(value.to_owned());
        }
        let eol = self.newline()?;
        let mut out = String::new();
        for line in value.split_inclusive('\n') {
            if let Some(s) = line.strip_suffix('\n') {
                out.push_str(s.strip_suffix('\r').unwrap_or(s));
                out.push_str(eol)
            } else {
                out.push_str(line)
            }
            if out.len() > self.config.max_file_bytes {
                return Err(limit());
            }
        }
        Ok(out)
    }
    fn indent(&self, out: &mut String, source: &str, n: usize) -> Result<()> {
        if n > 256 {
            return Err(invalid("Indent must be 0..256"));
        }
        let pad = " ".repeat(n);
        for line in source.split_inclusive('\n') {
            if n > 0 && !line.bytes().all(|b| b.is_ascii_whitespace() || b == 11) {
                out.push_str(&pad)
            }
            if line.len() > self.config.max_file_bytes.saturating_sub(out.len()) {
                return Err(limit());
            }
            out.push_str(line)
        }
        Ok(())
    }
    fn compile(&self, op: &Op) -> Result<Splice> {
        let span = match *op {
            Op::Insert { after, .. } | Op::Copy { after, .. } => {
                let at = usize::try_from(after)
                    .ok()
                    .and_then(|i| self.offsets.get(i))
                    .copied()
                    .ok_or_else(|| error("INVALID_RANGE", "After outside revision"))?
                    as usize;
                at..at
            }
            Op::Replace { range, .. }
            | Op::Delete { range }
            | Op::Substitute { range, .. }
            | Op::Wrap { range, .. }
            | Op::Compose { range, .. } => self.span(range)?,
        };
        let old = &self.base.data[span.clone()];
        let max = self.config.max_file_bytes;
        let mut text = match *op {
            Op::Delete { .. } => String::new(),
            Op::Replace { text, .. } | Op::Insert { text, .. } => self.literal(text)?,
            Op::Copy { source, .. } => self.source(source)?.to_owned(),
            Op::Substitute {
                from, to, expect, ..
            } => {
                let from = self.literal(from)?;
                let to = self.literal(to)?;
                if from.is_empty() || expect == 0 {
                    return Err(invalid(
                        "Substitute requires nonempty from and positive expect",
                    ));
                }
                let actual = old.matches(&from).count();
                if actual != expect {
                    let mut e = error("PRECONDITION_FAILED", "Unexpected match count");
                    e["expected"] = json!(expect);
                    e["actual"] = json!(actual);
                    return Err(e);
                }
                if to.len() > (max - (old.len() - actual * from.len())) / actual {
                    return Err(limit());
                }
                old.replace(&from, &to)
            }
            Op::Wrap {
                before,
                after,
                indent,
                ..
            } => {
                let before = wrapper_line(before)?;
                let after = wrapper_line(after)?;
                let eol = self.newline()?;
                if before.len() > max || after.len() > max - before.len() {
                    return Err(limit());
                }
                let mut out = before.to_owned();
                out.push_str(eol);
                self.indent(&mut out, old, indent)?;
                if !old.ends_with('\n') {
                    out.push_str(eol);
                }
                if after.len() > max.saturating_sub(out.len()) {
                    return Err(limit());
                }
                out.push_str(after);
                out
            }
            Op::Compose { ref parts, .. } => {
                let mut out = String::new();
                for part in parts {
                    match *part {
                        Part::Literal { text } => out.push_str(&self.literal(text)?),
                        Part::Reference { r#ref, indent } => {
                            self.indent(&mut out, self.source(r#ref)?, indent)?
                        }
                    }
                    if out.len() > max {
                        return Err(limit());
                    }
                }
                out
            }
        };
        if !text.is_empty() {
            if span.is_empty() {
                let at = span.start;
                let prev_lf = self.base.data[..at].ends_with('\n');
                if at > self.base.bom() && !prev_lf {
                    text.insert_str(0, self.newline()?)
                }
                if (at < self.base.data.len() || prev_lf) && !text.ends_with('\n') {
                    text.push_str(self.newline()?)
                }
            } else if matches!(op, Op::Replace { .. } | Op::Wrap { .. })
                && old.ends_with('\n')
                && !text.ends_with('\n')
            {
                text.push_str(if old.ends_with("\r\n") { "\r\n" } else { "\n" })
            }
        }
        Ok(Splice {
            span: self.map(span)?,
            text,
        })
    }
}
pub(super) fn batch(
    base: &Snapshot,
    current: &Snapshot,
    events: &[&Splice],
    request: &Request,
    config: &EditConfig,
) -> Result<Vec<Splice>> {
    let compiler = Compiler::new(base, current, events, request.newline, config);
    let mut plans = Vec::new();
    let mut remaining = config.max_file_bytes;
    for (i, op) in request.edits.iter().enumerate() {
        let plan = compiler
            .compile(op)
            .and_then(|s| {
                remaining = remaining.checked_sub(s.text.len()).ok_or_else(limit)?;
                Ok(s)
            })
            .map_err(|mut e| {
                e["edit_index"] = json!(i);
                e
            })?;
        plans.push(plan)
    }
    for (i, a) in plans.iter().enumerate() {
        for (j, b) in plans.iter().enumerate().skip(i + 1) {
            if overlap(&a.span, &b.span) {
                let mut e = error(
                    "OVERLAP",
                    "Overlapping edits or ambiguous insertion boundary",
                );
                e["edit_index"] = json!(i);
                e["other_index"] = json!(j);
                return Err(e);
            }
        }
    }
    plans.retain(|p| current.data[p.span.clone()] != p.text);
    plans.sort_unstable_by_key(|p| std::cmp::Reverse(p.span.start));
    Ok(plans)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exhaustive_interval_mapping_preserves_target_identity() {
        let mut accepted = 0;
        let mut total = 0;
        for a in 0..7 {
            for b in a + 1..=7 {
                for p in 0..=7 {
                    for q in p..=7 {
                        for k in 0..=3 {
                            let mut span = a..b;
                            let event = Splice {
                                span: p..q,
                                text: "X".repeat(k),
                            };
                            let ok = transform(&mut span, &event);
                            assert_eq!(
                                ok,
                                if p == q {
                                    p < a || p > b
                                } else {
                                    q <= a || p >= b
                                }
                            );
                            if ok {
                                let mut doc = String::from("abcdefg");
                                doc.replace_range(p..q, &event.text);
                                assert_eq!(doc[span], "abcdefg"[a..b]);
                                accepted += 1;
                            }
                            total += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(total, 4032);
        assert!(accepted > 0);
    }
}
