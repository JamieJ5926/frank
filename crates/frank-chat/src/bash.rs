//! The `!` and `!!` runs the chat input starts. A run's rows are the typed line, a notice row
//! that holds the output as it arrives, then warning rows for a failed or cancelled run.

use frank_session::session::entries::BashRun;
use frank_tui_chat::chat::Entry;
use frank_fmt::text::fill;

use super::state::ChatState;

/// A terminal pane shows far fewer characters; the entry keeps the full head and tail.
const OUTPUT_ROW_CHARS: usize = 4096;

/// A bash run the user typed: `!command` keeps its output in the context, `!!command` does not.
pub struct Run {
    pub command: String,
    pub exclude_from_context: bool,
}

/// The run `text` starts, or `None` when it is an ordinary message. `!!` is tested first, as in
/// pi's interactive input (interactive-mode.ts:3347-3352), and an empty command is not a run.
pub fn parse(text: &str) -> Option<Run> {
    let line = text.trim();
    let (exclude_from_context, rest) = match line.strip_prefix("!!") {
        Some(rest) => (true, rest),
        None => (false, line.strip_prefix('!')?),
    };
    let command = rest.trim();
    (!command.is_empty()).then(|| Run {
        command: command.to_owned(),
        exclude_from_context,
    })
}

pub fn start(state: &mut ChatState, typed: &str) {
    state.set_input_text(typed);
    state.submit();
}

pub fn chunk(state: &mut ChatState, output: &str) {
    if let Some(Entry::Notice(text)) = state.last_row_mut() {
        text.push_str(output);
        keep_tail(text);
    } else {
        let mut text = output.to_owned();
        keep_tail(&mut text);
        state.push_row_notice(text);
    }
}

/// The byte index where the last `OUTPUT_ROW_CHARS` characters of `text` start; 0 when it is shorter.
fn tail_cut(text: &str) -> usize {
    text.char_indices()
        .rev()
        .nth(OUTPUT_ROW_CHARS - 1)
        .map_or(0, |(cut, _)| cut)
}

fn keep_tail(text: &mut String) {
    let cut = tail_cut(text);
    text.drain(..cut);
}

pub fn finish(state: &mut ChatState, run: &BashRun) {
    let text = if run.output.is_empty() {
        state.texts().bash_no_output_text.clone()
    } else {
        run.output[tail_cut(&run.output)..].to_owned()
    };
    match state.last_row_mut() {
        Some(Entry::Notice(row)) => *row = text,
        _ => state.push_row_notice(text),
    }
    if let Some(code) = run.exit_code.filter(|&code| code != 0) {
        let notice = fill(
            &state.texts().bash_exit_code_notice,
            &[("code", &code.to_string())],
        );
        state.push_warning(notice);
    }
    if run.cancelled {
        let notice = state.texts().bash_cancelled_notice.clone();
        state.push_warning(notice);
    }
}
