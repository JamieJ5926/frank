//! Shared text shortening for tool output and session text: the marker that stands in for an
//! omitted middle, and the head and tail kept from an output over a byte budget.

/// Written in place of the middle of an output that the spill file could not hold in full.
pub const OMISSION_MARKER: &str = "\n[... output omitted ...]\n";

pub fn split_lines_for_counting(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = content.split('\n').collect();
    if content.ends_with('\n') {
        lines.pop();
    }
    lines
}

/// The longest suffix of `text` within `max_bytes`, starting on a character boundary.
pub fn suffix_within_bytes(text: &str, max_bytes: usize) -> &str {
    let bytes = text.as_bytes();
    if bytes.len() <= max_bytes {
        return text;
    }
    let mut start = bytes.len() - max_bytes;
    while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
        start += 1;
    }
    &text[start..]
}

/// The head and the tail kept from a result over a byte budget, each end half the budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadTail {
    pub head: String,
    pub tail: String,
    pub head_lines: usize,
    pub tail_lines: usize,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub omitted_bytes: usize,
}

/// `None` when `content` fits `budget_bytes`. Otherwise whole-line head and tail ends, the head
/// taking `budget_bytes / 2` and the tail the rest. When no whole line fits either end, the tail
/// is the end of the last line.
pub fn truncate_head_tail(content: &str, budget_bytes: usize) -> Option<HeadTail> {
    if content.len() <= budget_bytes {
        return None;
    }
    let lines = split_lines_for_counting(content);
    let total_lines = lines.len();
    let head_budget = budget_bytes / 2;
    let tail_budget = budget_bytes - head_budget;

    let mut head_lines = 0;
    let mut head_bytes = 0;
    for (index, line) in lines.iter().enumerate() {
        let line_bytes = line.len() + usize::from(index > 0);
        if head_bytes + line_bytes > head_budget {
            break;
        }
        head_bytes += line_bytes;
        head_lines += 1;
    }

    let mut tail_start = total_lines;
    let mut tail_bytes = 0;
    while tail_start > head_lines {
        let line_bytes = lines[tail_start - 1].len() + usize::from(tail_start < total_lines);
        if tail_bytes + line_bytes > tail_budget {
            break;
        }
        tail_bytes += line_bytes;
        tail_start -= 1;
    }
    let tail_lines = total_lines - tail_start;

    if head_lines == 0 && tail_lines == 0 {
        let tail = suffix_within_bytes(lines[total_lines - 1], tail_budget).to_owned();
        let omitted_bytes = content.len() - tail.len();
        return Some(HeadTail {
            head: String::new(),
            tail,
            head_lines: 0,
            tail_lines: 1,
            total_lines,
            total_bytes: content.len(),
            omitted_bytes,
        });
    }

    let head = lines[..head_lines].join("\n");
    let tail = lines[tail_start..].join("\n");
    let omitted_bytes = content.len() - head.len() - tail.len();
    Some(HeadTail {
        head,
        tail,
        head_lines,
        tail_lines,
        total_lines,
        total_bytes: content.len(),
        omitted_bytes,
    })
}
