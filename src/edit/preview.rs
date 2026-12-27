//! Authorized projection of verified result rows. No file-sized line index.
use super::compile::{Splice, placements};
use serde::Serialize;
use serde_json::json;

#[derive(Serialize)]
struct Window {
    start: usize,
    text: String,
}
#[derive(Default, Serialize)]
pub(super) struct Preview {
    preview: Vec<Window>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    preview_truncated: bool,
}

const WINDOWS: usize = 3;
const ROWS: usize = 12;
const BYTES: usize = 2048;

/// Return the largest prefix of whole selected rows that fits all three limits.
pub(super) fn render(new: &str, splices: &[Splice]) -> Preview {
    let body = new.strip_prefix('\u{feff}').unwrap_or(new);
    let mut pos = new.len() - body.len();
    let mut spans = placements(splices).map(|(_, span)| span).peekable();
    let mut deleted_before = false;
    // A nonempty span covers intersecting rows. A point inside a row covers
    // that row; one at a boundary marks the two neighbours without expansion.
    let mut marked = body
        .split_inclusive('\n')
        .enumerate()
        .map(|(i, row)| {
            let end = pos + row.len();
            let mut covered = false;
            let mut boundary = deleted_before;
            deleted_before = false;
            while let Some(span) = spans.peek() {
                if span.start > end || (span.start == end && !span.is_empty()) {
                    break;
                }
                if span.is_empty() && (span.start == pos || span.start == end) {
                    boundary = true;
                    deleted_before |= span.start == end;
                } else {
                    covered = true;
                }
                if span.end > end {
                    break;
                }
                spans.next();
            }
            pos = end;
            (i + 1, row, covered, boundary)
        })
        .peekable();

    let mut windows: Vec<Window> = Vec::new();
    let mut truncated = false;
    let (mut left, mut previous) = (false, false);
    let (mut remaining_rows, mut remaining_bytes) = (ROWS, BYTES - 2); // []
    while let Some((line, row, own, boundary)) = marked.next() {
        let selected = left || own || boundary || marked.peek().is_some_and(|r| r.2);
        left = own;
        if !selected {
            previous = false;
            continue;
        }
        // Even unescaped bytes must fit. Never serialize an unbounded row.
        if remaining_rows == 0
            || (!previous && windows.len() == WINDOWS)
            || row.len() > remaining_bytes
        {
            truncated = true;
            break;
        }
        // Extending a string leaves both quotes in place. A new object also
        // incurs its start, wrapper, and (except for the first) array comma.
        let cost = if previous {
            serde_json::to_string(row).expect("string serializes").len() - 2
        } else {
            json!({"start":line, "text":row}).to_string().len() + usize::from(!windows.is_empty())
        };
        if cost > remaining_bytes {
            truncated = true;
            break;
        }
        remaining_bytes -= cost;
        remaining_rows -= 1;
        if previous {
            windows.last_mut().unwrap().text.push_str(row);
        } else {
            windows.push(Window {
                start: line,
                text: row.into(),
            });
        }
        previous = true;
    }
    Preview {
        preview: windows,
        preview_truncated: truncated,
    }
}
