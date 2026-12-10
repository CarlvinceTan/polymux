//! How Go bounds and reports a tool's text: PiG's output buffer (tail
//! retention and its dropped counts), `truncate_head`, the escape-sequence
//! sanitiser, and the `<harness>` block the diagnostics render as.
use regex::Regex;
use std::sync::OnceLock;

/// Go's `DEFAULT_MAX_LINES` and `DEFAULT_MAX_BYTES`: how much of a file, a listing or a
/// command's output the model is shown.
pub(crate) const MAX_LINES: usize = 2000;
pub(crate) const MAX_BYTES: usize = 50 * 1024;

/// An error whose text is already what the model sees, so the caller adds no
/// `<harness>` block around it.
#[derive(Debug)]
pub(crate) struct Rendered(pub(crate) String);

impl std::fmt::Display for Rendered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Rendered {}

/// One tool diagnostic, rendered after the text as `[severity] message`.
pub(crate) struct Diagnostic {
    pub(crate) severity: &'static str,
    pub(crate) message: String,
}

impl Diagnostic {
    pub(crate) fn new(severity: &'static str, message: impl Into<String>) -> Self {
        Self {
            severity,
            message: message.into(),
        }
    }
}

/// Go's `renderDiagnostics`: the text, then one block holding every diagnostic.
pub(crate) fn render(text: &str, diagnostics: &[Diagnostic]) -> String {
    if diagnostics.is_empty() {
        return text.to_owned();
    }
    let lines: Vec<String> = diagnostics
        .iter()
        .map(|diagnostic| format!("[{}] {}", diagnostic.severity, diagnostic.message))
        .collect();
    let block = format!("<harness>\n{}\n</harness>", lines.join("\n"));
    if text.is_empty() {
        block
    } else {
        format!("{text}\n{block}")
    }
}

fn escapes() -> &'static Regex {
    static ESCAPES: OnceLock<Regex> = OnceLock::new();
    ESCAPES.get_or_init(|| {
        Regex::new(
            r"\x1b[\]PX^_][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]|\x1b[\x20-\x2f]*[\x30-\x7e]",
        )
        .unwrap()
    })
}

/// Go's `SanitizeOutput`: escape sequences and control characters go; tabs and
/// newlines stay.
pub(crate) fn sanitize(text: &str) -> String {
    let text = if text.contains('\u{1b}') {
        escapes().replace_all(text, "")
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    text.chars()
        .filter(|ch| {
            let code = *ch as u32;
            !(code <= 0x08 || (0x0b..=0x1f).contains(&code) || (0xfff9..=0xfffb).contains(&code))
        })
        .collect()
}

/// Go's `lineCount`: a final unterminated line counts.
fn line_count(data: &[u8]) -> usize {
    if data.is_empty() {
        return 0;
    }
    let newlines = data.iter().filter(|byte| **byte == b'\n').count();
    if data.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    }
}

fn last_newline_through(data: &[u8], from: isize) -> Option<usize> {
    if from < 0 {
        return None;
    }
    let end = (from as usize).min(data.len().saturating_sub(1)) + 1;
    data[..end].iter().rposition(|byte| *byte == b'\n')
}

fn character_start(data: &[u8], index: usize) -> usize {
    let mut start = index;
    while start < data.len() && data[start] & 0xc0 == 0x80 {
        start += 1;
    }
    start
}

/// What `bound_tail` kept and dropped.
pub(crate) struct Tail {
    pub(crate) text: String,
    pub(crate) dropped_lines: usize,
    pub(crate) dropped_bytes: usize,
}

/// Go's `BoundOutput` with tail retention over a whole output: whole lines
/// from the end within the limits, or the end of a last line that is itself
/// too long, cut on a character boundary.
pub(crate) fn bound_tail(text: &str) -> Tail {
    let data = text.as_bytes();
    let mut last = data.len() as isize - 1;
    if data.last() == Some(&b'\n') {
        last = data.len() as isize - 2;
    }
    let mut start = 0usize;
    let mut lines = 1usize;
    let mut index = if last >= 0 {
        last_newline_through(data, last)
    } else {
        None
    };
    while let Some(at) = index {
        if lines == MAX_LINES {
            start = at + 1;
            break;
        }
        lines += 1;
        index = if at == 0 {
            None
        } else {
            last_newline_through(data, at as isize - 1)
        };
    }
    if data.len() - start > MAX_BYTES {
        let from = data.len() - MAX_BYTES;
        let newline = data[from.saturating_sub(1)..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|at| at + from.saturating_sub(1));
        start = match newline {
            Some(newline) if newline + 1 < data.len() => newline + 1,
            _ => character_start(data, from),
        };
    }
    let kept = &data[start..];
    Tail {
        text: String::from_utf8_lossy(kept).into_owned(),
        dropped_lines: line_count(data) - line_count(kept),
        dropped_bytes: data.len() - kept.len(),
    }
}

/// Go's `FormatSize`: `123B`, `12.3KB`, `1.2MB`.
pub(crate) fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{}KB", fixed_one(bytes as f64 / 1024.0))
    } else {
        format!("{}MB", fixed_one(bytes as f64 / (1024.0 * 1024.0)))
    }
}

/// `toFixed(1)` as Go's `fmtFloat` computes it.
fn fixed_one(value: f64) -> String {
    let scaled = (value * 10.0 + 0.5) as i64;
    format!("{}.{}", scaled / 10, scaled % 10)
}

/// Go's `TruncateHeadOf` over a whole text.
pub(crate) struct Head {
    pub(crate) content: String,
    pub(crate) truncated: bool,
    pub(crate) by_lines: bool,
    pub(crate) output_lines: usize,
    pub(crate) first_line_exceeds: bool,
}

/// Go's `TruncateHead`: whole lines from the start within the limits.
/// The kept text excludes the trailing newline of its last line.
pub(crate) fn truncate_head(content: &str, max_bytes: usize, max_lines: usize) -> Head {
    let data = content.as_bytes();
    let total_bytes = data.len();
    let total_lines = if content.is_empty() {
        0
    } else {
        line_count(data)
    };
    if total_lines <= max_lines && total_bytes <= max_bytes {
        return Head {
            content: content.to_owned(),
            truncated: false,
            by_lines: false,
            output_lines: total_lines,
            first_line_exceeds: false,
        };
    }
    let first_line = data.iter().position(|b| *b == b'\n').unwrap_or(data.len());
    if !content.is_empty() && first_line > max_bytes {
        return Head {
            content: String::new(),
            truncated: true,
            by_lines: false,
            output_lines: 0,
            first_line_exceeds: true,
        };
    }
    // Go's CutHead: lines join with one newline each, within the byte budget.
    let mut last = data.len();
    if last > 0 && data[last - 1] == b'\n' {
        last -= 1;
    }
    let (mut end, mut lines, mut by_bytes) = (0usize, 0usize, false);
    while lines < max_lines {
        let (start, extra) = if lines > 0 {
            if end == last {
                break;
            }
            (end + 1, 1)
        } else {
            (0, 0)
        };
        let Some(budget) = max_bytes.checked_sub(end + extra) else {
            by_bytes = true;
            break;
        };
        let scan_end = if budget < last - start {
            start + budget + 1
        } else {
            last
        };
        let line_end = data[start..scan_end]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(scan_end, |at| start + at);
        if line_end - start > budget {
            by_bytes = true;
            break;
        }
        end = line_end;
        lines += 1;
    }
    Head {
        content: String::from_utf8_lossy(&data[..end]).into_owned(),
        truncated: true,
        by_lines: !by_bytes && lines < total_lines,
        output_lines: lines,
        first_line_exceeds: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_the_last_two_thousand_lines_and_counts_what_it_dropped() {
        let text: String = (1..=5000).map(|n| format!("{n}\n")).collect();
        let tail = bound_tail(&text);
        assert!(tail.text.starts_with("3001\n"));
        assert!(tail.text.ends_with("5000\n"));
        assert_eq!(tail.dropped_lines, 3000);
        assert_eq!(tail.dropped_bytes, 13893);
    }

    #[test]
    fn tail_cuts_one_long_line_to_the_byte_limit() {
        let tail = bound_tail(&"x".repeat(60000));
        assert_eq!(tail.text.len(), MAX_BYTES);
        assert_eq!(tail.dropped_lines, 0);
        assert_eq!(tail.dropped_bytes, 60000 - MAX_BYTES);
    }

    #[test]
    fn tail_keeps_short_output_whole() {
        let tail = bound_tail("hi\n");
        assert_eq!((tail.text.as_str(), tail.dropped_bytes), ("hi\n", 0));
    }

    #[test]
    fn sanitiser_drops_escapes_and_controls_but_not_tabs() {
        assert_eq!(sanitize("a\u{1b}[31mred\u{1b}[0m\tb\u{7}\n"), "ared\tb\n");
    }

    #[test]
    fn diagnostics_share_one_block() {
        let text = render(
            "out\n",
            &[
                Diagnostic::new("info", "one"),
                Diagnostic::new("warn", "two"),
            ],
        );
        assert_eq!(text, "out\n\n<harness>\n[info] one\n[warn] two\n</harness>");
        assert_eq!(
            render("", &[Diagnostic::new("error", "x")]),
            "<harness>\n[error] x\n</harness>"
        );
    }

    #[test]
    fn head_keeps_whole_lines_within_the_limits() {
        let text: String = (1..=3000).map(|n| format!("line {n}\n")).collect();
        let head = truncate_head(&text, MAX_BYTES, MAX_LINES);
        assert!(head.truncated && head.by_lines);
        assert_eq!(head.output_lines, 2000);
        assert!(head.content.ends_with("line 2000"));
        let long = format!("{}\nnext\n", "x".repeat(60000));
        let head = truncate_head(&long, MAX_BYTES, MAX_LINES);
        assert!(head.first_line_exceeds);
    }
}
