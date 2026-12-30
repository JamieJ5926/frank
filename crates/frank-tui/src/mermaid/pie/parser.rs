use super::{PieChart, PieSlice};
use crate::mermaid::skip_directive;

/// Parse Mermaid `pie` source. `showData` and `title <text>` may follow `pie` on the header line or
/// stand on their own lines; slice lines are `"label" : value`. Blank lines, `%%` comments and
/// directives, `accTitle` and `accDescr` are skipped, as is a `%%` comment that ends a header,
/// `showData`, `title` or slice line. Any other line after the header stands where a slice does,
/// and sets `unread` when it is not one.
pub fn parse_pie(text: &str) -> PieChart {
    let mut chart = PieChart {
        title: None,
        show_data: false,
        slices: Vec::new(),
        unread: false,
    };
    let mut lines = text.split('\n').map(str::trim);
    let mut header_due = true;

    while let Some(line) = lines.next() {
        if line.is_empty() {
            continue;
        }
        if line.starts_with("%%") {
            skip_directive(line, &mut lines);
            continue;
        }
        if std::mem::take(&mut header_due)
            && let Some(rest) = line
                .get(..3)
                .filter(|word| word.eq_ignore_ascii_case("pie"))
                .map(|_| &line[3..])
                .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let mut rest = strip_comment(rest.trim_start());
            if let Some(after) = rest.strip_prefix("showData") {
                chart.show_data = true;
                rest = after.trim_start();
            }
            if let Some(title) = rest.strip_prefix("title") {
                set_title(&mut chart, title);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("accDescr").map(str::trim_start)
            && let Some(body) = rest.strip_prefix('{')
        {
            // The block ends at the first `}`; one that never does swallows the slices after it.
            if !body.contains('}') && !lines.by_ref().any(|next| next.contains('}')) {
                chart.unread = true;
            }
            continue;
        }
        if ["accTitle", "accDescr"].into_iter().any(|key| {
            line.strip_prefix(key)
                .is_some_and(|rest| rest.trim_start().starts_with(':'))
        }) {
            continue;
        }
        let mut statement = strip_comment(line);
        if let Some(rest) = keyword(statement, "showData") {
            chart.show_data = true;
            statement = rest;
        }
        if let Some(title) = keyword(statement, "title") {
            set_title(&mut chart, title);
        } else if let Some(slice) = parse_slice(statement) {
            chart.slices.push(slice);
        } else if !statement.is_empty() {
            chart.unread = true;
        }
    }
    chart
}

/// The text after `word` when `line` is that word alone or followed by whitespace.
fn keyword<'a>(line: &'a str, word: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(word)?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim_start())
}

/// `line` without the `%%` comment that ends it. A `%%` inside double quotes, or joined to the word
/// before it (`100%%`), is text.
fn strip_comment(line: &str) -> &str {
    let mut from = 0;
    while let Some(at) = line[from..].find(['"', '%']).map(|found| from + found) {
        let (before, rest) = line.split_at(at);
        if rest.starts_with("%%") && (before.is_empty() || before.ends_with(char::is_whitespace)) {
            return before.trim_end();
        }
        // A quote with no partner is a plain character.
        from = rest
            .strip_prefix('"')
            .and_then(|quoted| quoted.find('"'))
            .map_or(at + 1, |close| at + close + 2);
    }
    line
}

fn set_title(chart: &mut PieChart, title: &str) {
    let title = title.trim();
    if !title.is_empty() {
        chart.title = Some(title.to_owned());
    }
}

/// Parse one `"label" : value` line. The value must be a finite, non-negative number.
fn parse_slice(line: &str) -> Option<PieSlice> {
    let (label, rest) = line.strip_prefix('"')?.split_once('"')?;
    let value = rest.trim_start().strip_prefix(':')?;
    // Past the label no quote can open, so `%%` here always starts a comment.
    let value = value.split_once("%%").map_or(value, |(value, _)| value);
    let value = value.trim().parse::<f64>().ok()?;
    (value.is_finite() && value >= 0.0).then(|| PieSlice {
        label: label.to_owned(),
        value,
    })
}
