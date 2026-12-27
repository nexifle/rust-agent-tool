use super::{
    EditConfig, Result, at, error, guard_scan_limit,
    input::{Edit, Guard, Join, Lines, Newline, Op, Part, Request},
    invalid, limit_batch, limit_exceeded, part_path,
    registry::{Snapshot, with_rev},
};
use serde_json::{Value, json};
use std::ops::Range;
type Span = Range<usize>;
#[derive(Clone)]
pub(super) struct Splice {
    pub span: Span,
    pub text: String,
}

/// Project every physical event into candidate bytes, in ascending order.
/// A move contributes both events even though only the insertion is reported.
pub(super) fn placements(events: &[Splice]) -> impl Iterator<Item = (&Splice, Span)> {
    let (mut old, mut new) = (0, 0);
    events.iter().rev().map(move |s| {
        let start = new + (s.span.start - old);
        old = s.span.end;
        new = start + s.text.len();
        (s, start..new)
    })
}

/// A single logical operation. A move reserves a second footprint even when
/// stationary; only an active move executes its deletion and insertion.
struct Plan {
    result: Splice,
    source: Option<Span>,
    stationary: bool,
    closing_bytes: usize,
}
impl Plan {
    fn footprints(&self) -> impl Iterator<Item = (&Span, &'static str)> {
        let span = &self.result.span;
        self.source
            .iter()
            .map(|s| (s, "source"))
            .chain(std::iter::once((
                span,
                if span.is_empty() { "after" } else { "range" },
            )))
    }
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
// The output limit reports the whole candidate (`base - replaced + inserted`
// over every splice, a synthesized separator included), measured widened and
// before the output buffer is reserved: never a running partial sum at the
// splice that trips the check. The decision itself is the same candidate bound.
pub(super) fn apply(data: &str, events: &[Splice], max: usize) -> Result<String> {
    let mut removed = 0u64;
    let mut inserted = 0u64;
    for s in events {
        removed = removed.saturating_add(s.span.len() as u64);
        inserted = inserted.saturating_add(s.text.len() as u64);
    }
    let candidate = (data.len() as u64)
        .saturating_sub(removed)
        .saturating_add(inserted);
    if candidate > max as u64 {
        return Err(limit_exceeded("output", max, candidate, "revise"));
    }
    let mut out = String::with_capacity(candidate as usize);
    let mut pos = 0;
    for s in events.iter().rev() {
        out.push_str(&data[pos..s.span.start]);
        out.push_str(&s.text);
        pos = s.span.end
    }
    out.push_str(&data[pos..]);
    Ok(out)
}

/// Widened length of the replacement a substitute expands to: the target with
/// every match replaced (`old - count*from + count*to`). Matches are
/// non-overlapping inside the target, so `count * from` never exceeds the target
/// and the subtraction is exact; `saturating_*` only guards the arithmetic (it
/// cannot bind for any `EditConfig`, where `max_file_bytes <= u32::MAX`).
fn expansion_bytes(old: usize, from: usize, to: usize, count: usize) -> u64 {
    let replaced = (count as u64).saturating_mul(from as u64);
    let kept = (old as u64).saturating_sub(replaced);
    kept.saturating_add((count as u64).saturating_mul(to as u64))
}

fn wrapper_line<'a>(raw: &'a str, field: &str) -> Result<&'a str> {
    let line = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(raw);
    if line.is_empty() || line.contains(['\r', '\n', '\0']) {
        return Err(at(
            invalid("Wrap requires nonempty single lines without NUL"),
            field,
        ));
    }
    Ok(line)
}

fn without_terminator(raw: &str) -> &str {
    raw.strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(raw)
}

fn guard_mismatch(field: &'static str) -> Value {
    at(
        error("GUARD_MISMATCH", "Guard does not match the base snapshot"),
        field,
    )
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
    /// Compile-phase `INVALID_RANGE`: carries the base snapshot line count
    /// (the snapshot named by `rev`), the closed field path and, for a ranged
    /// target, the request pair; `after` causes echo the request integer.
    fn invalid_range(
        &self,
        message: &str,
        field: &str,
        range: Option<Lines>,
        after: Option<i64>,
    ) -> Value {
        let mut e = error("INVALID_RANGE", message);
        e["field"] = json!(field);
        e["lines"] = json!(super::body_lines(self.base.body()));
        if let Some([a, b]) = range {
            e["range"] = json!([a, b]);
        }
        if let Some(n) = after {
            e["after"] = json!(n);
        }
        e
    }
    fn span(&self, pair @ [a, b]: Lines, field: &str) -> Result<Span> {
        if a < 1 || b < a || b as u64 >= self.offsets.len() as u64 {
            return Err(self.invalid_range("Range outside revision", field, Some(pair), None));
        }
        Ok(self.offsets[a as usize - 1] as usize..self.offsets[b as usize] as usize)
    }
    /// Insertion point of `after`; a point outside the base is `INVALID_RANGE`
    /// on `after` with `lines` and the request integer, never a clamp.
    fn after_span(&self, after: i64) -> Result<Span> {
        match usize::try_from(after)
            .ok()
            .and_then(|i| self.offsets.get(i))
            .copied()
        {
            Some(at) => Ok(at as usize..at as usize),
            None => Err(self.invalid_range("After outside revision", "after", None, Some(after))),
        }
    }
    /// Target/dependency freshness against the current snapshot. The reported
    /// field is the validated target, and a ranged target keeps its base pair.
    fn map(&self, span: Span, field: &str, range: Option<Lines>) -> Result<Span> {
        let mut mapped = span.clone();
        if !self
            .events
            .iter()
            .all(|event| transform(&mut mapped, event))
            || !self.current.boundary(mapped.start)
            || !self.current.boundary(mapped.end)
            || self.current.data.get(mapped.clone()) != Some(&self.base.data[span])
        {
            let mut e = with_rev(
                "TARGET_MODIFIED",
                "Target or dependency changed",
                self.current,
            );
            e["field"] = json!(field);
            if let Some([a, b]) = range {
                e["range"] = json!([a, b]);
            }
            return Err(e);
        }
        Ok(mapped)
    }
    fn source(&self, pair @ [a, b]: Lines, field: &str) -> Result<&str> {
        let span = self.span(pair, field)?;
        self.map(span.clone(), field, Some([a, b]))?;
        Ok(&self.base.data[span])
    }
    /// Mixed-newline files need an explicit policy; the field names what needed
    /// it and the request range is echoed whenever the operation has one.
    fn newline(&self, field: &str, echo: Option<Lines>) -> Result<&str> {
        self.eol.ok_or_else(|| {
            let mut e = error(
                "NEWLINE_POLICY",
                "Mixed newline file requires explicit lf or crlf",
            );
            e["field"] = json!(field);
            if let Some([a, b]) = echo {
                e["range"] = json!([a, b]);
            }
            e
        })
    }
    /// Compiled literal. Parse already rejected bare CR and NUL in every literal
    /// field. The raw length pre-check (`2 * max_file_bytes`) keeps its baseline
    /// position ahead of newline resolution; every limit reports the measured
    /// size at its failing check, and the size is checked before any byte is
    /// appended or reserved.
    fn literal(&self, value: &str, field: &str, echo: Option<Lines>) -> Result<String> {
        let max = self.config.max_file_bytes;
        if value.len() > max.saturating_mul(2) {
            return Err(at(
                limit_exceeded("literal", max, value.len() as u64, "revise"),
                field,
            ));
        }
        if !value.contains('\n') {
            if value.len() > max {
                return Err(at(
                    limit_exceeded("literal", max, value.len() as u64, "revise"),
                    field,
                ));
            }
            return Ok(value.to_owned());
        }
        let eol = self.newline(field, echo)?;
        let mut out = String::with_capacity(value.len().min(max));
        for line in value.split_inclusive('\n') {
            let (body, terminator) = match line.strip_suffix('\n') {
                Some(body) => (body.strip_suffix('\r').unwrap_or(body), eol),
                None => (line, ""),
            };
            // Measure the line before appending it: no byte is written past max.
            let size = out
                .len()
                .saturating_add(body.len())
                .saturating_add(terminator.len());
            if size > max {
                return Err(at(
                    limit_exceeded("literal", max, size as u64, "revise"),
                    field,
                ));
            }
            out.push_str(body);
            out.push_str(terminator);
        }
        Ok(out)
    }
    /// Indentation: padding is added only to a non-zero indent on a line that
    /// is not all ASCII whitespace/VT, and the failing check reports the
    /// cumulative padded bytes through that line. The padded line is measured
    /// before either the padding or the line is appended.
    fn indent(
        &self,
        out: &mut String,
        source: &str,
        n: usize,
        padded: &str,
        unpadded: &str,
    ) -> Result<()> {
        // `indent` is parse-validated to `0..=256`.
        let max = self.config.max_file_bytes;
        let pad = " ".repeat(n);
        for line in source.split_inclusive('\n') {
            let applied = n > 0 && !line.bytes().all(|b| b.is_ascii_whitespace() || b == 11);
            let size = out.len() + if applied { n } else { 0 };
            if line.len() > max.saturating_sub(size) {
                let field = if applied { padded } else { unpadded };
                return Err(at(
                    limit_exceeded("literal", max, (size + line.len()) as u64, "revise"),
                    field,
                ));
            }
            if applied {
                out.push_str(&pad)
            }
            out.push_str(line)
        }
        Ok(())
    }
    /// Match diagnostics in one forward pass over the target: the exact count
    /// and the base snapshot start line of the first five matches. The line
    /// walk is the F1.4.8 projection (`1 + LF bytes strictly before` the match)
    /// restricted to the target: the range starts on line `range[0]`, so each
    /// match start line is `range[0]` plus the LF bytes between it and the
    /// previous match start. It never scans the file prefix and stops advancing
    /// after the fifth match.
    fn match_scan(&self, old: &str, base_line: usize, from: &str) -> (usize, Vec<usize>) {
        let mut lines: Vec<usize> = Vec::with_capacity(5);
        let mut lfs = 0usize;
        let mut scanned = 0usize;
        let mut actual = 0usize;
        for (offset, _) in old.match_indices(from) {
            actual += 1;
            if lines.len() < 5 {
                lfs += old[scanned..offset].bytes().filter(|b| *b == b'\n').count();
                scanned = offset;
                lines.push(base_line + lfs);
            }
        }
        (actual, lines)
    }
    fn line_text(&self, row: i64) -> &str {
        // The edit's bounds have already established that this row exists.
        let row = row as usize;
        let start = self.offsets[row - 1] as usize;
        let end = self.offsets[row] as usize;
        without_terminator(&self.base.data[start..end])
    }

    fn separator(&self, out: &mut String, eol: &str) -> Result<()> {
        let max = self.config.max_file_bytes;
        if eol.len() > max - out.len() {
            return Err(at(
                limit_exceeded(
                    "literal",
                    max,
                    out.len() as u64 + eol.len() as u64,
                    "revise",
                ),
                "join",
            ));
        }
        out.push_str(eol);
        Ok(())
    }

    fn between(&self, out: &mut String, join: Join, right: &str, range: Lines) -> Result<()> {
        if join == Join::Lines
            && !out.is_empty()
            && !out.ends_with('\n')
            && !right.is_empty()
            && !right.starts_with('\n')
            && !right.starts_with("\r\n")
        {
            self.separator(out, self.newline("join", Some(range))?)?;
        }
        Ok(())
    }

    fn move_block(&self, source @ [a, b]: Lines, after: i64, remaining: usize) -> Result<Plan> {
        let block = self.span(source, "source")?;
        let point = self.after_span(after)?;
        if (a..b).contains(&after) {
            return Err(self.invalid_range(
                "Move destination inside source",
                "after",
                None,
                Some(after),
            ));
        }
        let mut delete = self.map(block, "source", Some(source))?;
        let dest = self.map(point, "after", None)?;
        if after == a - 1 || after == b {
            return Ok(Plan {
                result: Splice {
                    span: dest,
                    text: String::new(),
                },
                source: Some(delete),
                stationary: true,
                closing_bytes: 0,
            });
        }
        let data = &self.current.data;
        let moved = &data[delete.clone()];
        let invalid_last = || {
            self.invalid_range(
                "Move would leave an empty unterminated last row",
                "source",
                Some(source),
                None,
            )
        };
        let (prefix, payload, suffix) = if !data.ends_with('\n') && delete.end == data.len() {
            // Moving away from open EOF consumes the actual predecessor EOL.
            // Validate that extra read before extending the write footprint.
            let prev = [a - 1, a - 1];
            let bounds = self.span(prev, "source")?;
            let mapped = self.map(bounds, "source", Some(source))?;
            if mapped.end != delete.start {
                let mut e = with_rev("TARGET_MODIFIED", "Move predecessor changed", self.current);
                e["field"] = json!("source");
                e["range"] = json!(source);
                return Err(e);
            }
            let row = &data[mapped];
            let body = without_terminator(row);
            if body.is_empty() {
                return Err(invalid_last());
            }
            delete.start -= row.len() - body.len();
            ("", moved, self.newline("source", Some(source))?)
        } else if !data.ends_with('\n') && dest.start == data.len() {
            let payload = without_terminator(moved);
            if payload.is_empty() || payload.ends_with('\n') {
                return Err(invalid_last());
            }
            (self.newline("after", Some(source))?, payload, "")
        } else {
            ("", moved, "")
        };
        let size = payload
            .len()
            .checked_add(prefix.len() + suffix.len())
            .filter(|&n| n <= remaining)
            .ok_or_else(|| limit_batch(self.config.max_file_bytes, "source"))?;
        let mut text = String::with_capacity(size);
        text.push_str(prefix);
        text.push_str(payload);
        text.push_str(suffix);
        Ok(Plan {
            result: Splice { span: dest, text },
            source: Some(delete),
            stationary: false,
            closing_bytes: prefix.len(),
        })
    }

    fn compile(&self, edit: &Edit, scan_remaining: &mut usize, remaining: usize) -> Result<Plan> {
        let op = &edit.op;
        let max = self.config.max_file_bytes;
        // 1. range / `after` resolution against the base offsets.
        let (span, target, target_pair) = match *op {
            Op::Move { source, after } => return self.move_block(source, after, remaining),
            Op::Insert { after, .. } | Op::Copy { after, .. } => {
                (self.after_span(after)?, "after", None)
            }
            Op::Replace { range, .. }
            | Op::Delete { range }
            | Op::Substitute { range, .. }
            | Op::Wrap { range, .. }
            | Op::Compose { range, .. } => (self.span(range, "range")?, "range", Some(range)),
        };
        let old = &self.base.data[span.clone()];
        // Only guarded edits move dependency mapping before replacement work.
        // Keep borrowed sources so neither mapping nor copying is repeated.
        let mut guarded_copy = None;
        let mut guarded_refs = Vec::new();
        let guarded_target = if let Some(guard) = edit.guard() {
            match op {
                Op::Copy { source, .. } => {
                    guarded_copy = Some(self.source(*source, "source")?);
                }
                Op::Compose { parts, .. } => {
                    for (k, part) in parts.iter().enumerate() {
                        if let Part::Reference { r#ref, .. } = part {
                            guarded_refs.push(self.source(*r#ref, &part_path(k, "ref"))?);
                        }
                    }
                }
                _ => {}
            }
            let mapped = self.map(span.clone(), target, target_pair)?;
            match *guard {
                Guard::Range {
                    first,
                    last,
                    contains,
                } => {
                    let [a, b] = target_pair.expect("range guard has a ranged target");
                    if first.is_some_and(|expected| self.line_text(a) != expected) {
                        return Err(guard_mismatch("guard.first"));
                    }
                    if last.is_some_and(|expected| self.line_text(b) != expected) {
                        return Err(guard_mismatch("guard.last"));
                    }
                    if let Some(needle) = contains {
                        *scan_remaining = scan_remaining
                            .checked_sub(old.len())
                            .ok_or_else(|| guard_scan_limit(max))?;
                        if !old.contains(needle) {
                            return Err(guard_mismatch("guard.contains"));
                        }
                    }
                }
                Guard::Prev { prev } => {
                    let after = match *op {
                        Op::Insert { after, .. } | Op::Copy { after, .. } => after,
                        _ => unreachable!("prev guard has a point target"),
                    };
                    let row = self.source([after, after], "guard.prev")?;
                    if without_terminator(row) != prev {
                        return Err(guard_mismatch("guard.prev"));
                    }
                }
            }
            Some(mapped)
        } else {
            None
        };
        let guarded = guarded_target.is_some();
        let mut guarded_refs = guarded_refs.into_iter();
        // The unguarded branches call this at their exact original positions.
        let map_target = || match guarded_target {
            Some(mapped) => Ok(mapped),
            None => self.map(span.clone(), target, target_pair),
        };
        let (mapped, mut text) = match *op {
            Op::Move { .. } => unreachable!("move has its own two-footprint plan"),
            Op::Delete { .. } => (map_target()?, String::new()),
            Op::Replace { range, text, .. } => {
                let text = self.literal(text, "text", Some(range))?;
                (map_target()?, text)
            }
            Op::Insert { text, .. } => {
                let text = self.literal(text, "text", None)?;
                // Freshness before the synthesized separator policy.
                (map_target()?, text)
            }
            Op::Copy { source, .. } => {
                let text = match guarded_copy {
                    Some(source) => source,
                    None => self.source(source, "source")?,
                }
                .to_owned();
                // Freshness before the synthesized separator policy.
                (map_target()?, text)
            }
            Op::Substitute {
                range,
                from,
                to,
                expect,
            } => {
                // `from` nonempty and `expect > 0` are parse guarantees.
                let from = self.literal(from, "from", Some(range))?;
                let to = self.literal(to, "to", Some(range))?;
                // Freshness before the match count: a stale or modified target
                // never leaks expected/actual/matches from the superseded base.
                let mapped = map_target()?;
                let (actual, lines) = self.match_scan(old, range[0] as usize, &from);
                if actual != expect {
                    return Err(match_error(lines, actual, expect));
                }
                // The expansion bound can only run after the count: it reports
                // the would-be replacement length, never the `to` operand.
                let expanded = expansion_bytes(old.len(), from.len(), to.len(), actual);
                if expanded > max as u64 {
                    return Err(at(limit_exceeded("literal", max, expanded, "revise"), "to"));
                }
                (mapped, old.replace(&from, &to))
            }
            Op::Wrap {
                range,
                before,
                after,
                indent,
            } => {
                let before = wrapper_line(before, "before")?;
                let after = wrapper_line(after, "after")?;
                let eol = self.newline("range", Some(range))?;
                if before.len() > max {
                    return Err(at(
                        limit_exceeded("literal", max, before.len() as u64, "revise"),
                        "before",
                    ));
                }
                if after.len() > max - before.len() {
                    let actual = if after.len() > max {
                        after.len()
                    } else {
                        before.len() + after.len()
                    };
                    return Err(at(
                        limit_exceeded("literal", max, actual as u64, "revise"),
                        "after",
                    ));
                }
                // Freshness before the indentation measurement of this target.
                let mapped = map_target()?;
                let mut out = String::with_capacity((before.len() + eol.len()).min(max));
                out.push_str(before);
                out.push_str(eol);
                self.indent(&mut out, old, indent, "indent", "range")?;
                if !old.ends_with('\n') {
                    out.push_str(eol);
                }
                if after.len() > max.saturating_sub(out.len()) {
                    return Err(at(
                        limit_exceeded("literal", max, (out.len() + after.len()) as u64, "revise"),
                        "after",
                    ));
                }
                out.push_str(after);
                (mapped, out)
            }
            Op::Compose {
                range,
                ref parts,
                join,
            } => {
                let mut out = String::new();
                for (k, part) in parts.iter().enumerate() {
                    match *part {
                        Part::Literal { text } => {
                            let text = self.literal(text, &part_path(k, "text"), Some(range))?;
                            self.between(&mut out, join, &text, range)?;
                            // Measure the part before appending it: the running
                            // total never passes max, not even transiently.
                            if text.len() > max.saturating_sub(out.len()) {
                                return Err(at(
                                    limit_exceeded(
                                        "literal",
                                        max,
                                        (out.len() + text.len()) as u64,
                                        "revise",
                                    ),
                                    &part_path(k, "text"),
                                ));
                            }
                            out.push_str(&text)
                        }
                        Part::Reference { r#ref, indent } => {
                            let source = if guarded {
                                guarded_refs.next().expect("guarded reference was mapped")
                            } else {
                                self.source(r#ref, &part_path(k, "ref"))?
                            };
                            // Indentation never changes a leading EOL-only row.
                            self.between(&mut out, join, source, range)?;
                            self.indent(
                                &mut out,
                                source,
                                indent,
                                &part_path(k, "indent"),
                                &part_path(k, "ref"),
                            )?
                        }
                    }
                }
                debug_assert!(out.len() <= max);
                // Unguarded only: the target maps after the part loop.
                let mapped = map_target()?;
                if join == Join::Lines
                    && !out.is_empty()
                    && !out.ends_with('\n')
                    && old.ends_with('\n')
                {
                    self.separator(&mut out, if old.ends_with("\r\n") { "\r\n" } else { "\n" })?;
                }
                (mapped, out)
            }
        };
        if !text.is_empty() {
            if span.is_empty() {
                // The synthesized separator belongs to the insertion point: an
                // insert names its text, a copy names `after`.
                let field = match *op {
                    Op::Copy { .. } => "after",
                    _ => "text",
                };
                let at = span.start;
                let prev_lf = self.base.data[..at].ends_with('\n');
                if at > self.base.bom() && !prev_lf {
                    text.insert_str(0, self.newline(field, None)?)
                }
                if (at < self.base.data.len() || prev_lf) && !text.ends_with('\n') {
                    text.push_str(self.newline(field, None)?)
                }
            } else if matches!(op, Op::Replace { .. } | Op::Wrap { .. })
                && old.ends_with('\n')
                && !text.ends_with('\n')
            {
                text.push_str(if old.ends_with("\r\n") { "\r\n" } else { "\n" })
            }
        }
        Ok(Plan {
            result: Splice { span: mapped, text },
            source: None,
            stationary: false,
            closing_bytes: 0,
        })
    }
}
/// Match-count diagnostics: the exact total and the first five base start
/// lines. Zero matches must read the target; any other mismatch revises.
fn match_error(lines: Vec<usize>, actual: usize, expect: usize) -> Value {
    let mut e = error("PRECONDITION_FAILED", "Unexpected match count");
    e["reason"] = json!("match_count");
    e["field"] = json!("range");
    e["expected"] = json!(expect);
    e["actual"] = json!(actual);
    e["matches"] = json!(lines);
    if actual > 5 {
        e["matches_truncated"] = json!(true);
    }
    e["next"] = json!(if actual == 0 { "read_target" } else { "revise" });
    e
}
/// Overlap geometry of two conflicting targets: two points at one offset, a
/// point on either boundary of a range, or any other conflict.
fn overlap_kind(a: &Span, b: &Span) -> &'static str {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => "same_point",
        (true, false) if a.start == b.start || a.start == b.end => "touching_boundary",
        (false, true) if b.start == a.start || b.start == a.end => "touching_boundary",
        _ => "intersection",
    }
}
/// Field named by a batch charge: the edit's last text-bearing schema field,
/// the one whose compiled contribution completes the charged replacement.
fn batch_field(op: &Op) -> String {
    match *op {
        Op::Replace { .. } | Op::Insert { .. } => "text".to_owned(),
        Op::Copy { .. } | Op::Move { .. } => "source".to_owned(),
        Op::Substitute { .. } => "to".to_owned(),
        Op::Wrap { .. } => "after".to_owned(),
        Op::Compose { ref parts, .. } => match parts.last() {
            Some(Part::Literal { .. }) => part_path(parts.len() - 1, "text"),
            Some(Part::Reference { .. }) => part_path(parts.len() - 1, "ref"),
            None => "range".to_owned(),
        },
        Op::Delete { .. } => "range".to_owned(),
    }
}
/// Old side of an operation in base coordinates. Moves report their source.
#[derive(Clone, Copy)]
pub(super) enum OldSide {
    Range { a: u64, b: u64 },
    After { n: u64 },
}
/// One locally changed operation in request (input-index) order plus the byte
/// facts of its compiled result. The replacement text itself stays only in the
/// execution splices (no second copy).
pub(super) struct Changed {
    pub index: usize,
    pub old: OldSide,
    closing_bytes: usize,
    is_move: bool,
    pub result_len: usize,
    pub lfs: usize,
    pub ends_lf: bool,
}
/// Compiled batch: execution splices (journaled unchanged, descending order),
/// changed operations in input-index order, and the input indices of locally
/// identical operations (at most `UNCHANGED_LIMIT`) with their total count.
pub(super) struct Batch {
    pub splices: Vec<Splice>,
    // One changed-record index per physical splice. Both halves of a move
    // resolve to the same original input index, independently of sort order.
    report: Vec<usize>,
    pub changed: Vec<Changed>,
    pub unchanged: Vec<usize>,
    pub unchanged_total: usize,
}
const UNCHANGED_LIMIT: usize = 8;
const CHANGES_LIMIT: usize = 8;
const META_BUDGET: usize = 2048;
fn old_side(op: &Op) -> OldSide {
    match *op {
        Op::Insert { after, .. } | Op::Copy { after, .. } => OldSide::After { n: after as u64 },
        Op::Replace { range, .. }
        | Op::Move { source: range, .. }
        | Op::Delete { range }
        | Op::Substitute { range, .. }
        | Op::Wrap { range, .. }
        | Op::Compose { range, .. } => OldSide::Range {
            a: range[0] as u64,
            b: range[1] as u64,
        },
    }
}
pub(super) fn batch(
    base: &Snapshot,
    current: &Snapshot,
    events: &[&Splice],
    request: &Request,
    config: &EditConfig,
) -> Result<Batch> {
    let compiler = Compiler::new(base, current, events, request.newline, config);
    let mut plans = Vec::with_capacity(request.edits.len());
    let mut remaining = config.max_file_bytes;
    let mut scan_remaining = config.max_file_bytes;
    for (i, edit) in request.edits.iter().enumerate() {
        let plan = compiler
            .compile(edit, &mut scan_remaining, remaining)
            .and_then(|s| {
                remaining = remaining
                    .checked_sub(s.result.text.len())
                    .ok_or_else(|| limit_batch(config.max_file_bytes, &batch_field(&edit.op)))?;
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
            for (left, field) in a.footprints() {
                let Some((right, _)) = b.footprints().find(|(right, _)| overlap(left, right))
                else {
                    continue;
                };
                let mut e = error(
                    "OVERLAP",
                    "Overlapping edits or ambiguous insertion boundary",
                );
                e["reason"] = json!(overlap_kind(left, right));
                e["field"] = json!(field);
                e["edit_index"] = json!(i);
                e["other_index"] = json!(j);
                e["lines"] = json!(super::body_lines(base.body()));
                return Err(e);
            }
        }
    }
    // Local identity is byte equality of the compiled replacement and the
    // current snapshot bytes at its mapped span; identical operations are
    // dropped from execution but keep their input index for reporting.
    let mut changed = Vec::new();
    let mut unchanged = Vec::new();
    let mut unchanged_total = 0usize;
    let mut execute = Vec::with_capacity(plans.len());
    for (i, plan) in plans.into_iter().enumerate() {
        let Plan {
            result,
            source,
            stationary,
            closing_bytes,
        } = plan;
        if stationary || (source.is_none() && current.data[result.span.clone()] == result.text) {
            unchanged_total += 1;
            if unchanged.len() < UNCHANGED_LIMIT {
                unchanged.push(i);
            }
        } else {
            let report = changed.len();
            let payload = &result.text[closing_bytes..];
            changed.push(Changed {
                index: i,
                old: old_side(&request.edits[i].op),
                closing_bytes,
                is_move: source.is_some(),
                result_len: payload.len(),
                lfs: payload.bytes().filter(|&b| b == b'\n').count(),
                ends_lf: payload.ends_with('\n'),
            });
            if let Some(span) = source {
                execute.push((
                    Splice {
                        span,
                        text: String::new(),
                    },
                    report,
                ));
            }
            execute.push((result, report));
        }
    }
    execute.sort_unstable_by_key(|(p, _)| std::cmp::Reverse(p.span.start));
    let (splices, report) = execute.into_iter().unzip();
    Ok(Batch {
        splices,
        report,
        changed,
        unchanged,
        unchanged_total,
    })
}
/// Result side of one changed operation, measured in actual result rows.
#[derive(Clone, Copy)]
enum NewSide {
    Range(u64, u64),
    After(u64),
    Read,
}
fn stationary(old: OldSide, side: &NewSide) -> bool {
    match (old, side) {
        (OldSide::Range { a, b }, NewSide::Range(c, d)) => a == *c && b == *d,
        (OldSide::After { n }, NewSide::After(m)) => n == *m,
        _ => false,
    }
}
fn entry_value(index: usize, old: OldSide, side: &NewSide) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("i".into(), json!(index));
    match old {
        OldSide::Range { a, b } => {
            m.insert("old".into(), json!([a, b]));
        }
        OldSide::After { n } => {
            m.insert("old_after".into(), json!(n));
        }
    }
    match *side {
        NewSide::Range(c, d) => {
            m.insert("new".into(), json!([c, d]));
        }
        NewSide::After(after) => {
            m.insert("new_after".into(), json!(after));
        }
        NewSide::Read => {
            m.insert("read_required".into(), json!(true));
        }
    }
    Value::Object(m)
}
/// The single shaper for F1.3 metadata fields: budget measurement and the tool
/// response both use it, so field names and markers cannot drift apart.
fn meta_fields(
    changes: &[Value],
    changes_truncated: bool,
    unchanged: &[usize],
    unchanged_truncated: bool,
) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    if !changes.is_empty() {
        m.insert("changes".into(), Value::Array(changes.to_vec()));
    }
    if changes_truncated {
        m.insert("changes_truncated".into(), json!(true));
    }
    if !unchanged.is_empty() {
        m.insert("unchanged".into(), json!(unchanged));
    }
    if unchanged_truncated {
        m.insert("unchanged_truncated".into(), json!(true));
    }
    m
}
fn meta_len(changes: &[Value], ct: bool, unchanged: &[usize], ut: bool) -> usize {
    let m = meta_fields(changes, ct, unchanged, ut);
    if m.is_empty() {
        return 0;
    }
    serde_json::to_string(&Value::Object(m)).map_or(usize::MAX, |s| s.len())
}
/// New side for a changed operation whose result slice starts at `s`, with
/// `before` terminators emitted in the result prefix. `Read` whenever the
/// slice does not cover whole result rows: payload merged with a neighbour, an
/// unterminated preceding row, or an insert that does not close that row.
fn side_at(
    new_len: usize,
    bytes: &[u8],
    body_start: usize,
    s: usize,
    c: &Changed,
    before: usize,
) -> NewSide {
    let e = s + c.result_len;
    let clean_prev = s == body_start || bytes[s - 1] == b'\n';
    if c.result_len == 0 {
        return if clean_prev {
            NewSide::After(before as u64)
        } else {
            NewSide::Read
        };
    }
    if clean_prev {
        if c.ends_lf || e == new_len {
            let rows = c.lfs + usize::from(!c.ends_lf);
            return NewSide::Range(before as u64 + 1, (before + rows) as u64);
        }
        return NewSide::Read;
    }
    // Only insert/copy (`OldSide::After`) may consume the EOF separator that
    // compile prepends after an unterminated previous row. A replacement that
    // merely begins with LF gets no such exemption.
    if !matches!(c.old, OldSide::After { .. }) {
        return NewSide::Read;
    }
    let term = if bytes[s] == b'\r' && bytes.get(s + 1) == Some(&b'\n') {
        2
    } else if bytes[s] == b'\n' {
        1
    } else {
        0
    };
    if term == 0 {
        NewSide::Read
    } else if c.result_len == term {
        NewSide::After(before as u64 + 1)
    } else if c.ends_lf || e == new_len {
        let p1 = before + 1;
        let rows = (c.lfs - 1) + usize::from(!c.ends_lf);
        NewSide::Range(p1 as u64 + 1, (p1 + rows) as u64)
    } else {
        NewSide::Read
    }
}
/// Change map metadata for one ok result: eligible entries in input-index
/// order, cap 8 (only the retained entries are allocated), exact omission
/// markers, shared 2048-byte compact JSON budget with tail drops from `changes`
/// first and `unchanged` only after changes are empty. Byte work is one
/// forward pass over disjoint result slices, O(ops) memory, never O(file *
/// edits): `before` is the cumulative terminator count of `new[body_start..s]`,
/// the model's `present` prefix count (law `runState_present_prefix`).
pub(super) fn metadata(
    new: &str,
    batch: &Batch,
    rebased: bool,
    noop: bool,
) -> serde_json::Map<String, Value> {
    let changed = &batch.changed;
    let unchanged = &batch.unchanged;
    let unchanged_total = batch.unchanged_total;
    let mut entries: Vec<Value> = Vec::with_capacity(changed.len().min(CHANGES_LIMIT));
    let mut total = 0usize;
    if !noop {
        let bytes = new.as_bytes();
        let body_start = if new.starts_with('\u{feff}') { 3 } else { 0 };
        let mut sides = vec![NewSide::Read; changed.len()];
        let mut scanned = body_start;
        let mut present = 0usize;
        for ((_, span), &i) in placements(&batch.splices).zip(batch.report.iter().rev()) {
            let c = &changed[i];
            if c.is_move && span.is_empty() {
                // The deletion advances physical coordinates, but only the
                // insertion (always nonempty) defines the logical result.
                continue;
            }
            // A move's leading EOF separator closes the preceding result row.
            let s = span.start + c.closing_bytes;
            let e = span.end;
            if s < body_start || e > new.len() {
                continue;
            }
            // Spans are disjoint and walked in position order, so the gaps
            // partition the result prefix; `s >= scanned` holds by induction.
            present += bytes[scanned..s].iter().filter(|&&b| b == b'\n').count();
            scanned = e;
            sides[i] = side_at(new.len(), bytes, body_start, s, c, present);
            present += c.lfs;
        }
        for (i, c) in changed.iter().enumerate() {
            let side = sides[i];
            if c.is_move || rebased || matches!(side, NewSide::Read) || !stationary(c.old, &side) {
                total += 1;
                if entries.len() < CHANGES_LIMIT {
                    entries.push(entry_value(c.index, c.old, &side));
                }
            }
        }
    }
    let cap_c = entries.len();
    let mut pick_c = 0usize;
    let mut pick_u = 0usize;
    let mut found = false;
    for kc in (1..=cap_c).rev() {
        if meta_len(
            &entries[..kc],
            kc < total,
            unchanged,
            unchanged.len() < unchanged_total,
        ) <= META_BUDGET
        {
            pick_c = kc;
            pick_u = unchanged.len();
            found = true;
            break;
        }
    }
    if !found {
        for ku in (0..=unchanged.len()).rev() {
            if meta_len(&[], total > 0, &unchanged[..ku], ku < unchanged_total) <= META_BUDGET {
                pick_u = ku;
                break;
            }
        }
    }
    meta_fields(
        &entries[..pick_c],
        pick_c < total,
        &unchanged[..pick_u],
        pick_u < unchanged_total,
    )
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
