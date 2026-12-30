/// Replaces each `{name}` in `template` with its value. One pass, so a value that itself holds
/// `{...}` is not filled again. A placeholder with no argument, and a `{` with no `}`, stay as
/// written.
pub fn fill(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let tail = &rest[open..];
        let filled = tail.find('}').and_then(|close| {
            let name = &tail[1..close];
            args.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (close, *value))
        });
        match filled {
            Some((close, value)) => {
                out.push_str(value);
                rest = &tail[close + 1..];
            }
            None => {
                out.push('{');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

pub const FLAG_FACTORY: &str = "factory";
pub const FLAG_PLAIN: &str = "plain";
pub const FLAG_RESEARCH_ONLINE: &str = "researchOnline";

/// Renders the `{{#if flag}}` blocks named in `flags`, dropping their tag lines, and keeps or drops
/// each body by its flag's value. Only the exact `{{#if flag}}` spelling (no extra inner spaces)
/// is recognized. Every other tag and line, braces included, stays literal, so a user file
/// quoting `${{ github.sha }}` or `{{name}}` is not a template error.
pub fn render_blocks(source: &str, flags: &[(&str, bool)]) -> String {
    let mut renderer = BlockRenderer::new(flags);
    let mut out = String::with_capacity(source.len());
    for line in source.split_inclusive('\n') {
        if renderer.keep(line) {
            out.push_str(line);
        }
    }
    out
}

/// Streams `render_blocks` over lines: feed each line (with its trailing newline, as
/// `split_inclusive('\n')` yields it) and keep it when `keep` returns true.
pub struct BlockRenderer<'a> {
    flags: &'a [(&'a str, bool)],
    // Each open block: whether its body is kept, and whether its tag line is one of ours to drop.
    stack: Vec<(bool, bool)>,
}

impl<'a> BlockRenderer<'a> {
    pub fn new(flags: &'a [(&'a str, bool)]) -> Self {
        Self {
            flags,
            stack: Vec::new(),
        }
    }

    /// Whether `line` is kept in the rendered output. A recognized tag line returns false.
    pub fn keep(&mut self, line: &str) -> bool {
        let active = |stack: &[(bool, bool)]| stack.iter().all(|(keep, _)| *keep);
        let trimmed = line.trim_end_matches(['\n', '\r']).trim();
        if let Some(name) = trimmed
            .strip_prefix("{{#if ")
            .and_then(|rest| rest.strip_suffix("}}"))
        {
            if let Some((_, on)) = self.flags.iter().find(|(flag, _)| *flag == name) {
                self.stack.push((*on, true));
                return false;
            }
        }
        if trimmed == "{{/if}}" {
            if let Some((_, own)) = self.stack.pop() {
                if !own && active(&self.stack) {
                    return true;
                }
            } else if active(&self.stack) {
                return true;
            }
            return false;
        }
        if trimmed.starts_with("{{#if ") && trimmed.ends_with("}}") {
            let keep = active(&self.stack);
            self.stack.push((true, false));
            return keep;
        }
        active(&self.stack)
    }
}

/// The first non-blank line of `text`, trimmed; `None` when every line is blank.
pub fn first_nonblank_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}
