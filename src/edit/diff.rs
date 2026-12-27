//! Unified diffs from verified snapshots. On the local path, only whole rows
//! of the unchanged gaps between physical events may be copied as context.
use super::{
    body_lines,
    compile::{Splice, placements},
};
use std::fmt::{self, Write};

#[derive(Debug)]
pub(super) enum Notice {
    TooLong,
    Unrepresentable,
}
impl From<fmt::Error> for Notice {
    fn from(_: fmt::Error) -> Self {
        Self::TooLong
    }
}

struct Buffer {
    text: String,
    limit: usize,
}
impl Write for Buffer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if s.len() > self.limit - self.text.len() {
            return Err(fmt::Error);
        }
        self.text.push_str(s);
        Ok(())
    }
}

pub(super) fn unified(
    path: &str,
    old: &str,
    new: &str,
    splices: &[Splice],
    limit: usize,
) -> Result<String, Notice> {
    if old == new {
        return Ok(String::new());
    }
    if path.starts_with('"') || path.contains(['\r', '\n', '\t', '\0']) {
        return Err(Notice::Unrepresentable);
    }
    let mut out = Buffer {
        text: String::new(),
        limit,
    };
    let terminated = |s: &str| s.is_empty() || s.ends_with('\n');
    if terminated(old) && terminated(new) && body_lines(old).saturating_add(body_lines(new)) <= 8192
    {
        write!(
            out,
            "{}",
            similar::TextDiff::from_lines(old, new)
                .unified_diff()
                .header(path, path)
                .missing_newline_hint(false)
        )?;
    } else {
        write!(out, "--- {path}\n+++ {path}\n")?;
        local(&mut out, old, new, splices)?;
    }
    Ok(out.text)
}

fn range(prior: usize, count: usize) -> String {
    match count {
        0 => format!("{prior},0"),
        1 => (prior + 1).to_string(),
        _ => format!("{},{count}", prior + 1),
    }
}

/// Keep unrendered runs as borrowed slices, one per change side/context run,
/// not one per physical row. The header needs both totals before the body.
#[derive(Default)]
struct Hunk<'a> {
    prior: [usize; 2],
    count: [usize; 2],
    runs: Vec<(char, &'a str)>,
}
impl<'a> Hunk<'a> {
    fn push(&mut self, tag: char, text: &'a str) {
        if text.is_empty() {
            return;
        }
        let rows = body_lines(text);
        if tag != '+' {
            self.count[0] += rows;
        }
        if tag != '-' {
            self.count[1] += rows;
        }
        self.runs.push((tag, text));
    }
    fn flush(&mut self, out: &mut Buffer) -> fmt::Result {
        if self.runs.is_empty() {
            return Ok(());
        }
        writeln!(
            out,
            "@@ -{} +{} @@",
            range(self.prior[0], self.count[0]),
            range(self.prior[1], self.count[1])
        )?;
        for (tag, text) in self.runs.drain(..) {
            for row in text.split_inclusive('\n') {
                write!(out, "{tag}{row}")?;
                if !row.ends_with('\n') {
                    out.write_str("\n\\ No newline at end of file\n")?;
                }
            }
        }
        for (prior, count) in self.prior.iter_mut().zip(self.count) {
            *prior += count;
        }
        self.count = [0, 0];
        Ok(())
    }
    fn context(&mut self, out: &mut Buffer, same: &'a str, first: bool, last: bool) -> fmt::Result {
        let n = body_lines(same);
        let left = if first { 0 } else { n.min(3) };
        let right = if last { 0 } else { n.min(3) };
        if n <= left + right {
            self.push(' ', same);
        } else {
            let cut = |count| {
                same.split_inclusive('\n')
                    .take(count)
                    .map(str::len)
                    .sum::<usize>()
            };
            self.push(' ', &same[..cut(left)]);
            self.flush(out)?;
            for p in &mut self.prior {
                *p += n - left - right;
            }
            self.push(' ', &same[cut(n - right)..]);
        }
        Ok(())
    }
}

fn local(out: &mut Buffer, old: &str, new: &str, splices: &[Splice]) -> fmt::Result {
    let mut hunk = Hunk::default();
    // Gap cursors advance with every splice. Block cursors advance only at
    // shared row boundaries, so any torn row stays in the surrounding change.
    let (mut old_gap, mut new_gap) = (0, 0);
    let (mut old_block, mut new_block) = (0, 0);
    let gaps = placements(splices)
        .map(|(s, result)| (s.span.clone(), result))
        .chain(std::iter::once((
            old.len()..old.len(),
            new.len()..new.len(),
        )));
    for (a, b) in gaps {
        let gap = &old[old_gap..a.start];
        // apply() copied exactly this gap to new[new_gap..b.start].
        let shared_start = (old_gap == 0 || old.as_bytes()[old_gap - 1] == b'\n')
            && (new_gap == 0 || new.as_bytes()[new_gap - 1] == b'\n');
        let last = a.start == old.len() && b.start == new.len();
        let start = if shared_start {
            0
        } else {
            gap.find('\n').map_or(gap.len(), |i| i + 1)
        };
        let end = if last {
            gap.len()
        } else {
            gap.rfind('\n').map_or(0, |i| i + 1)
        };
        if start < end {
            let first = old_gap + start == 0 && new_gap + start == 0;
            hunk.push('-', &old[old_block..old_gap + start]);
            hunk.push('+', &new[new_block..new_gap + start]);
            hunk.context(out, &gap[start..end], first, last)?;
            old_block = old_gap + end;
            new_block = new_gap + end;
        }
        old_gap = a.end;
        new_gap = b.end;
    }
    hunk.push('-', &old[old_block..]);
    hunk.push('+', &new[new_block..]);
    hunk.flush(out)
}
