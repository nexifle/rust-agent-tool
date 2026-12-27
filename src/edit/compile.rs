use super::{EditCode, Failure};
use super::{
    EditConfig, Result, at, error, guard_scan_limit,
    input::{Edit, Guard, Join, Lines, Newline, Op, Part, Request},
    limit_batch, limit_exceeded, part_path,
    registry::{Snapshot, with_rev},
};
use serde::Serialize;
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

/// The read set is validated eagerly against the immutable snapshots in
/// Compiler::map. Only physical writes are retained for batch collision checks.
struct Plan {
    writes: Vec<Splice>,
    // Candidate for the legacy F1.3 logical row projection, never a write.
    single_area: Option<Span>,
    stationary: bool,
    closing_bytes: usize,
    // Search operations are charged for the full expansion, including gaps.
    charge: usize,
}
const MAX_SPLICES: usize = 4096;
fn reserve(remaining: &mut usize, count: usize) -> Result<()> {
    *remaining = remaining.checked_sub(count).ok_or_else(|| {
        let mut e = error(EditCode::LimitExceeded, "Too many splices in batch");
        e.diagnostic.reason = Some("splices");
        e.diagnostic.limit = Some(MAX_SPLICES);
        e
    })?;
    Ok(())
}
fn key(span: &Span, index: usize) -> (usize, bool, usize) {
    (span.start, !span.is_empty(), index)
}
fn ordinary(op: &Op) -> bool {
    !matches!(op, Op::Move { .. } | Op::Substitute { .. })
}
fn batch_conflict(a: &Span, b: &Span, ordered_pair: bool) -> bool {
    if ordered_pair {
        // Strict inequalities keep interior points and positive intersections
        // conflicting, while admitting equal points and endpoint contact.
        a.start < b.end && b.start < a.end
    } else {
        overlap(a, b)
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
        // A descending journal can transiently be longer than the final head.
        let Some(end) = (span.end - event.span.len()).checked_add(event.text.len()) else {
            return false;
        };
        span.start = end - span.len();
        span.end = end;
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
        return Err(limit_exceeded("output", max, candidate));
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

fn without_terminator(raw: &str) -> &str {
    raw.strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(raw)
}

fn guard_mismatch(field: &'static str) -> Failure {
    at(
        error(
            EditCode::GuardMismatch,
            "Guard does not match the base snapshot",
        ),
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
    ) -> Failure {
        let mut e = at(error(EditCode::InvalidRange, message), field);
        e.diagnostic.lines = Some(self.offsets.len() - 1);
        e.diagnostic.range = range;
        e.diagnostic.after = after.map(i128::from);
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
                EditCode::TargetModified,
                "Target or dependency changed",
                self.current,
            );
            e.diagnostic.field = Some(field.into());
            e.diagnostic.range = range;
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
                EditCode::NewlinePolicy,
                "Mixed newline file requires explicit lf or crlf",
            );
            e.diagnostic.field = Some(field.into());
            e.diagnostic.range = echo;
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
                limit_exceeded("literal", max, value.len() as u64),
                field,
            ));
        }
        if !value.contains('\n') {
            if value.len() > max {
                return Err(at(
                    limit_exceeded("literal", max, value.len() as u64),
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
                return Err(at(limit_exceeded("literal", max, size as u64), field));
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
                    limit_exceeded("literal", max, (size + line.len()) as u64),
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
                limit_exceeded("literal", max, out.len() as u64 + eol.len() as u64),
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
                single_area: None,
                writes: vec![
                    Splice {
                        span: delete,
                        text: String::new(),
                    },
                    Splice {
                        span: dest,
                        text: String::new(),
                    },
                ],
                charge: 0,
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
                let mut e = with_rev(
                    EditCode::TargetModified,
                    "Move predecessor changed",
                    self.current,
                );
                e.diagnostic.field = Some("source".into());
                e.diagnostic.range = Some(source);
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
            single_area: None,
            writes: vec![
                Splice {
                    span: delete,
                    text: String::new(),
                },
                Splice { span: dest, text },
            ],
            charge: size,
            stationary: false,
            closing_bytes: prefix.len(),
        })
    }

    fn compile(
        &self,
        edit: &Edit,
        scan_remaining: &mut usize,
        remaining: usize,
        slots: &mut usize,
        ordered: bool,
    ) -> Result<Plan> {
        let op = &edit.op;
        let max = self.config.max_file_bytes;
        // 1. range / `after` resolution against the base offsets.
        let (span, target, target_pair) = match *op {
            Op::Move { source, after } => {
                reserve(slots, 2)?;
                return self.move_block(source, after, remaining);
            }
            Op::Substitute { range: None, .. } => {
                (self.base.bom()..self.base.data.len(), "range", None)
            }
            Op::Insert { after, .. } | Op::Copy { after, .. } => {
                (self.after_span(after)?, "after", None)
            }
            Op::Replace { range, .. }
            | Op::Delete { range }
            | Op::Substitute {
                range: Some(range), ..
            }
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
                let from = self.literal(from, "from", range)?;
                let to = self.literal(to, "to", range)?;
                // Freshness before the match count: a stale or modified target
                // never leaks expected/actual/matches from the superseded base.
                let mapped = map_target()?;
                // Full-body map includes both endpoints, so even a reverted
                // journal change fails before searching the authorized head.
                let old = &self.current.data[mapped.clone()];
                let (actual, lines) =
                    self.match_scan(old, range.map_or(1, |r| r[0] as usize), &from);
                if actual != expect {
                    return Err(match_error(lines, actual, expect));
                }
                // The expansion bound can only run after the count: it reports
                // the would-be replacement length, never the `to` operand.
                let expanded = expansion_bytes(old.len(), from.len(), to.len(), actual);
                if expanded > max as u64 {
                    return Err(at(limit_exceeded("literal", max, expanded), "to"));
                }
                reserve(slots, actual)?;
                let charge = expanded as usize;
                if charge > remaining {
                    return Err(limit_batch(max, "to"));
                }
                // Same immutable slice and normalized needle as match_scan.
                let mut writes = Vec::with_capacity(actual);
                for (offset, hit) in old.match_indices(&from) {
                    // Both sums are bounded by mapped.end, at UTF-8 cuts.
                    let start = mapped.start + offset;
                    writes.push(Splice {
                        span: start..start + hit.len(),
                        text: to.clone(),
                    });
                }
                return Ok(Plan {
                    single_area: (range.is_some() && actual == 1).then_some(mapped),
                    writes,
                    charge,
                    stationary: false,
                    closing_bytes: 0,
                });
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
                                    limit_exceeded("literal", max, (out.len() + text.len()) as u64),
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
            if span.is_empty() && !ordered {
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
            } else if matches!(op, Op::Replace { .. })
                && old.ends_with('\n')
                && !text.ends_with('\n')
            {
                text.push_str(if old.ends_with("\r\n") { "\r\n" } else { "\n" })
            }
        }
        reserve(slots, 1)?;
        Ok(Plan {
            single_area: None,
            charge: text.len(),
            writes: vec![Splice { span: mapped, text }],
            stationary: false,
            closing_bytes: 0,
        })
    }
}
/// Match-count diagnostics: the exact total and the first five base start
/// lines. Zero matches must read the target; any other mismatch revises.
fn match_error(lines: Vec<usize>, actual: usize, expect: usize) -> Failure {
    let mut e = at(
        error(EditCode::PreconditionFailed, "Unexpected match count"),
        "range",
    );
    e.diagnostic.reason = Some("match_count");
    e.diagnostic.expected = Some(expect);
    e.diagnostic.actual = Some(actual);
    e.diagnostic.matches = Some(lines);
    e.diagnostic.matches_truncated = actual > 5;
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
    leading_gap: usize,
    is_move: bool,
    contiguous: bool,
    pub result_len: usize,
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
fn old_side(op: &Op, lines: usize) -> OldSide {
    match *op {
        Op::Insert { after, .. } | Op::Copy { after, .. } => OldSide::After { n: after as u64 },
        Op::Replace { range, .. }
        | Op::Move { source: range, .. }
        | Op::Delete { range }
        | Op::Substitute {
            range: Some(range), ..
        }
        | Op::Compose { range, .. } => OldSide::Range {
            a: range[0] as u64,
            b: range[1] as u64,
        },
        Op::Substitute { range: None, .. } => OldSide::Range {
            a: 1,
            b: lines as u64,
        },
    }
}
fn collision(lines: usize, i: usize, j: usize, field: &str, reason: &'static str) -> Failure {
    let mut e = at(
        error(
            EditCode::Overlap,
            "Overlapping edits or ambiguous insertion boundary",
        ),
        field,
    );
    e.diagnostic.reason = Some(reason);
    e.diagnostic.edit_index = Some(i);
    e.diagnostic.other_index = Some(j);
    e.diagnostic.lines = Some(lines);
    e
}
fn footprint_field(op: &Op, span: &Span) -> &'static str {
    if span.is_empty() {
        "after"
    } else if matches!(op, Op::Move { .. }) {
        "source"
    } else {
        "range"
    }
}

/// Walk the surviving output once, before materializing any separators. A
/// deleted run (including empty point blocks) does not reset the left edge.
fn ordered_edges(compiler: &Compiler, plans: &mut [Plan], request: &Request) -> Result<()> {
    enum Left {
        Closed,
        OpenBase,
        OpenTarget(usize),
        OpenBlock(usize),
    }
    let mut order: Vec<_> = plans
        .iter()
        .enumerate()
        .filter(|(_, p)| !p.stationary)
        .flat_map(|(i, p)| p.writes.iter().map(move |s| (i, s)))
        .collect();
    order.sort_unstable_by_key(|(i, s)| key(&s.span, *i));
    let head = &compiler.current.data;
    let mut left = Left::Closed;
    let mut pos = compiler.current.bom();
    let mut edges = vec![(false, false); plans.len()];
    for (i, s) in order {
        if pos < s.span.start {
            if let Left::OpenBlock(j) = left {
                edges[j].1 = true;
            }
            left = if head.as_bytes()[s.span.start - 1] == b'\n' {
                Left::Closed
            } else if s.span.start == head.len() {
                Left::OpenBase
            }
            // An interior cut can expose a torn row after a match deletion.
            else {
                Left::OpenTarget(i)
            };
        }
        pos = s.span.end;
        if s.text.is_empty() {
            continue;
        }
        let point = s.span.is_empty() && ordinary(&request.edits[i].op);
        match left {
            Left::OpenBlock(j) => edges[j].1 = true,
            Left::OpenBase if point => edges[i].0 = true,
            Left::OpenTarget(j) if point => {
                let (a, b) = (i.min(j), i.max(j));
                let field = footprint_field(&request.edits[a].op, &plans[a].writes[0].span);
                return Err(collision(
                    compiler.offsets.len() - 1,
                    a,
                    b,
                    field,
                    "touching_boundary",
                ));
            }
            _ => {}
        }
        left = if s.text.ends_with('\n') {
            Left::Closed
        } else if point {
            Left::OpenBlock(i)
        } else {
            Left::OpenTarget(i)
        };
    }
    if let Left::OpenBlock(i) = left
        && (pos < head.len() || head.ends_with('\n'))
    {
        edges[i].1 = true;
    }
    let max = compiler.config.max_file_bytes;
    let mut remaining = max;
    for (i, (plan, (prefix, suffix))) in plans.iter_mut().zip(edges).enumerate() {
        let op = &request.edits[i].op;
        let charge = || limit_batch(max, &batch_field(op));
        let with_index = |mut e: Failure| {
            e.diagnostic.edit_index = Some(i);
            e
        };
        let eol = if prefix || suffix {
            let field = if matches!(op, Op::Copy { .. }) {
                "after"
            } else {
                "text"
            };
            let eol = compiler.newline(field, None).map_err(with_index)?;
            let size =
                plan.charge as u64 + eol.len() as u64 * (u64::from(prefix) + u64::from(suffix));
            if size > max as u64 {
                return Err(with_index(at(limit_exceeded("literal", max, size), field)));
            }
            plan.charge = size as usize;
            eol
        } else {
            ""
        };
        remaining = remaining
            .checked_sub(plan.charge)
            .ok_or_else(|| with_index(charge()))?;
        if prefix {
            plan.writes[0].text.insert_str(0, eol);
        }
        if suffix {
            plan.writes[0].text.push_str(eol);
        }
    }
    Ok(())
}
pub(super) fn batch(
    base: &Snapshot,
    current: &Snapshot,
    events: &[&Splice],
    request: &Request,
    config: &EditConfig,
) -> Result<Batch> {
    let compiler = Compiler::new(base, current, events, request.newline, config);
    let mut plans = Vec::with_capacity(request.edits.len().min(MAX_SPLICES));
    let mut slots = MAX_SPLICES;
    let mut remaining = config.max_file_bytes;
    let mut scan_remaining = config.max_file_bytes;
    for (i, edit) in request.edits.iter().enumerate() {
        let plan = compiler
            .compile(
                edit,
                &mut scan_remaining,
                remaining,
                &mut slots,
                request.ordered,
            )
            .and_then(|s| {
                remaining = remaining
                    .checked_sub(s.charge)
                    .ok_or_else(|| limit_batch(config.max_file_bytes, &batch_field(&edit.op)))?;
                Ok(s)
            })
            .map_err(|mut e| {
                e.diagnostic.edit_index = Some(i);
                e
            })?;
        plans.push(plan)
    }
    let mut isolated = vec![true; plans.len()];
    for (i, a) in plans.iter().enumerate() {
        // Preserve the legacy first conflicting input pair and move-side
        // precedence. Across all owners this is bounded by C(4096, 2).
        for (j, b) in plans.iter().enumerate().skip(i + 1) {
            let op = &request.edits[i].op;
            let relax = request.ordered && ordinary(op) && ordinary(&request.edits[j].op);
            // F1.3 projected the entire ranged substitution. Reuse that
            // partition only when no other write (or projected area) overlaps
            // it, including shared untouched gaps and boundary points.
            for (owner, plan, other) in [(i, a, b), (j, b, a)] {
                if let Some(area) = &plan.single_area
                    && (other.single_area.as_ref().is_some_and(|b| overlap(area, b))
                        || other.writes.iter().any(|s| overlap(area, &s.span)))
                {
                    isolated[owner] = false;
                }
            }
            for left in &a.writes {
                if let Some(right) = b
                    .writes
                    .iter()
                    .find(|r| batch_conflict(&left.span, &r.span, relax))
                {
                    return Err(collision(
                        compiler.offsets.len() - 1,
                        i,
                        j,
                        footprint_field(op, &left.span),
                        overlap_kind(&left.span, &right.span),
                    ));
                }
            }
        }
    }
    if request.ordered {
        ordered_edges(&compiler, &mut plans, request)?;
    }
    // Local identity is byte equality of the compiled replacement and the
    // current snapshot bytes at its mapped span; identical operations are
    // dropped from execution but keep their input index for reporting.
    let mut changed = Vec::new();
    let mut unchanged = Vec::new();
    let mut unchanged_total = 0usize;
    let mut execute = Vec::with_capacity(MAX_SPLICES - slots);
    for (i, plan) in plans.into_iter().enumerate() {
        let Plan {
            writes,
            stationary,
            closing_bytes,
            ..
        } = plan;
        let op = &request.edits[i].op;
        let is_move = matches!(op, Op::Move { .. });
        if stationary
            || (!is_move
                && writes
                    .iter()
                    .all(|s| current.data[s.span.clone()] == s.text))
        {
            unchanged_total += 1;
            if unchanged.len() < UNCHANGED_LIMIT {
                unchanged.push(i);
            }
        } else {
            let report = changed.len();
            // Only adjacent hits form a single physical result. Separated
            // matches cannot honestly describe intervening bytes as rewritten.
            let contiguous = is_move || writes.windows(2).all(|p| p[0].span.end == p[1].span.start);
            let (leading_gap, result_len) = match plan.single_area {
                Some(area) if isolated[i] => (writes[0].span.start - area.start, plan.charge),
                _ => (
                    0,
                    writes.iter().map(|s| s.text.len()).sum::<usize>() - closing_bytes,
                ),
            };
            changed.push(Changed {
                index: i,
                old: old_side(op, compiler.offsets.len() - 1),
                closing_bytes,
                is_move,
                contiguous,
                leading_gap,
                result_len,
            });
            execute.extend(writes.into_iter().map(|s| (s, report)));
        }
    }
    execute.sort_unstable_by_key(|(p, r)| std::cmp::Reverse(key(&p.span, changed[*r].index)));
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
#[derive(Clone, Serialize)]
struct Entry {
    i: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    old: Option<[u64; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    old_after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new: Option<[u64; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_after: Option<u64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    read_required: bool,
}
fn entry_value(i: usize, old: OldSide, side: &NewSide) -> Entry {
    let (old, old_after) = match old {
        OldSide::Range { a, b } => (Some([a, b]), None),
        OldSide::After { n } => (None, Some(n)),
    };
    let (new, new_after) = match *side {
        NewSide::Range(a, b) => (Some([a, b]), None),
        NewSide::After(n) => (None, Some(n)),
        NewSide::Read => (None, None),
    };
    Entry {
        i,
        old,
        old_after,
        new,
        new_after,
        read_required: matches!(side, NewSide::Read),
    }
}
/// Use the same typed shape for compact-JSON measurement and publication.
#[derive(Serialize)]
pub(super) struct Metadata {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changes: Vec<Entry>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    changes_truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unchanged: Vec<usize>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unchanged_truncated: bool,
}
fn meta_fields(
    changes: &[Entry],
    changes_truncated: bool,
    unchanged: &[usize],
    unchanged_truncated: bool,
) -> Metadata {
    Metadata {
        changes: changes.to_vec(),
        changes_truncated,
        unchanged: unchanged.to_vec(),
        unchanged_truncated,
    }
}
fn meta_len(changes: &[Entry], ct: bool, unchanged: &[usize], ut: bool) -> usize {
    serde_json::to_string(&meta_fields(changes, ct, unchanged, ut)).map_or(usize::MAX, |s| s.len())
}
/// New side for a changed operation whose result slice starts at `s`, with
/// `before` terminators emitted in the result prefix. `Read` whenever the
/// slice does not cover whole result rows: payload merged with a neighbour, an
/// unterminated preceding row, or an insert that does not close that row.
fn side_at(
    lfs: usize,
    bytes: &[u8],
    body_start: usize,
    s: usize,
    c: &Changed,
    before: usize,
) -> NewSide {
    let e = s + c.result_len;
    let ends_lf = c.result_len > 0 && bytes[e - 1] == b'\n';
    let clean_prev = s == body_start || bytes[s - 1] == b'\n';
    if c.result_len == 0 {
        return if clean_prev {
            NewSide::After(before as u64)
        } else {
            NewSide::Read
        };
    }
    if clean_prev {
        if ends_lf || e == bytes.len() {
            let rows = lfs + usize::from(!ends_lf);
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
    } else if ends_lf || e == bytes.len() {
        let p1 = before + 1;
        let rows = (lfs - 1) + usize::from(!ends_lf);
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
pub(super) fn metadata(new: &str, batch: &Batch, rebased: bool, noop: bool) -> Metadata {
    let changed = &batch.changed;
    let unchanged = &batch.unchanged;
    let unchanged_total = batch.unchanged_total;
    let mut entries: Vec<Entry> = Vec::with_capacity(changed.len().min(CHANGES_LIMIT));
    let mut total = 0usize;
    if !noop {
        let bytes = new.as_bytes();
        let body_start = if new.starts_with('\u{feff}') { 3 } else { 0 };
        let mut sides = vec![NewSide::Read; changed.len()];
        let mut scanned = body_start;
        let mut present = 0usize;
        let mut projected = vec![false; changed.len()];
        for ((_, span), &i) in placements(&batch.splices).zip(batch.report.iter().rev()) {
            let c = &changed[i];
            // Project adjacent hits together once; skip separated hits entirely
            // (Read). Their LFs are counted in the next gap exactly once.
            if projected[i] || !c.contiguous || (c.is_move && span.is_empty()) {
                continue;
            }
            projected[i] = true;
            // A move's leading EOF separator closes the preceding result row.
            // The unchanged left gap of an isolated hit precedes its shifted
            // physical placement. The F3.2 expansion includes both gaps.
            let Some(s) = (span.start + c.closing_bytes).checked_sub(c.leading_gap) else {
                continue;
            };
            let Some(e) = s.checked_add(c.result_len) else {
                continue;
            };
            if s < scanned || e > new.len() {
                continue;
            }
            // Spans are disjoint and walked in position order, so the gaps
            // partition the result prefix; `s >= scanned` holds by induction.
            present += bytes[scanned..s].iter().filter(|&&b| b == b'\n').count();
            scanned = e;
            let lfs = bytes[s..e].iter().filter(|&&b| b == b'\n').count();
            sides[i] = side_at(lfs, bytes, body_start, s, c, present);
            present += lfs;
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
