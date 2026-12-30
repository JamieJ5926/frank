//! Bounded HTML-to-markdown converter in `std` only.
//!
//! Source: old Frank 362917b0, crates/frank_natives/src/html.rs.
//!
//! Content choice runs on the token stream, never on raw text. The container is
//! the first `article` start tag (else the first `main`), its content runs to the
//! matching end tag (nested same-name tags counted), else the whole input is used.
//! With a container only `script`, `style`, `noscript`, `svg` and `template` are
//! dropped with their content, so the container's `header`, `footer`, `form`,
//! `button`, `nav` and `aside` text is kept. Without a container the whole input
//! is used and `DROPPED_ELEMENTS` applies: `nav`, `header`, `footer`, `aside`,
//! `form`, `noscript`, `svg`, `button`, `template`, `script`, `style`. A dropped
//! start tag with no matching end tag is kept as a plain tag. Comments, `script`
//! and `style` bodies, and attribute values are never markup.
//!
//! Supported tag set: headings `h1`-`h6`, paragraphs `p`, links `a[href]`
//! (rendered `[text](href)`; anchors without `href` degrade to plain text),
//! inline `code` (backticks), fenced `pre` blocks (inner tags stripped,
//! whitespace preserved), list items (`ul`/`ol` degrade to `- ` lines;
//! ordered numbers are not preserved; nested lists flatten to the same
//! level), `br` line breaks, and `hr` rules (`---`). Entity decoding covers
//! `&amp;` `&lt;` `&gt;` `&quot;` `&#39;` plus decimal (`&#65;`) and hex
//! (`&#x41;`) numeric references; anything else stays literal. Every other
//! tag is stripped with its inner text kept, except the tags dropped with their content
//! (below), comments, and `<!...>` / `<?...>` declarations (dropped). Bold/italic markup is NOT preserved:
//! `b`/`strong`/`em`/`i` degrade to plain text. Tables degrade to run-in
//! text. Blocks join with blank lines; the result carries no trailing
//! newline.

use std::collections::HashMap;

#[derive(Debug, Clone)]
enum Token {
    StartTag {
        name: String,
        href: Option<String>,
        self_close: bool,
    },
    EndTag {
        name: String,
    },
    Text(String),
}

/// Convert `html` to markdown per the bounded set above.
pub fn html_to_markdown(html: &str) -> String {
    let toks = tokenize(html);
    let ends = match_ends(&toks);
    let first = |name: &str| {
        toks.iter()
            .position(|t| matches!(t, Token::StartTag { name: n, .. } if n == name))
    };
    let content = match first("article").or_else(|| first("main")) {
        Some(open) => select(
            &toks,
            &ends,
            open + 1,
            ends[open].unwrap_or(toks.len()),
            &CONTAINER_DROPPED,
        ),
        None => select(&toks, &ends, 0, toks.len(), &DROPPED_ELEMENTS),
    };
    let mut r = Renderer {
        toks: content,
        pos: 0,
        depth: 0,
    };
    let mut out = String::new();
    r.blocks_until(None, &mut out);
    collapse_blank_lines(&out).trim().to_string()
}

fn tokenize(html: &str) -> Vec<Token> {
    let b = html.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    let mut text_start = 0;
    while i < b.len() {
        if b[i] != b'<' {
            i += 1;
            continue;
        }
        if html[i..].starts_with("<!--") {
            flush_text(&mut toks, html, text_start, i);
            i += 4;
            if let Some(end) = html[i..].find("-->") {
                i += end + 3;
            } else {
                i = b.len();
            }
            text_start = i;
            continue;
        }
        if i + 1 < b.len() && (b[i + 1] == b'!' || b[i + 1] == b'?') {
            flush_text(&mut toks, html, text_start, i);
            i = html[i..].find('>').map(|k| i + k + 1).unwrap_or(b.len());
            text_start = i;
            continue;
        }
        if i + 1 < b.len() && b[i + 1] == b'/' {
            let mut j = i + 2;
            while j < b.len() && (b[j].is_ascii_alphanumeric()) {
                j += 1;
            }
            let name = html[i + 2..j].to_ascii_lowercase();
            if name.is_empty() {
                i += 1;
                continue;
            }
            flush_text(&mut toks, html, text_start, i);
            let (_, _, next) = parse_tag_rest(html, j);
            i = next;
            toks.push(Token::EndTag { name });
            text_start = i;
            continue;
        }
        if i + 1 >= b.len() || !b[i + 1].is_ascii_alphabetic() {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < b.len() && (b[j].is_ascii_alphanumeric()) {
            j += 1;
        }
        let name = html[i + 1..j].to_ascii_lowercase();
        if name == "script" || name == "style" {
            flush_text(&mut toks, html, text_start, i);
            i = skip_raw_element(html, j, &name);
            text_start = i;
            continue;
        }
        let (href, self_close, next) = parse_tag_rest(html, j);
        flush_text(&mut toks, html, text_start, i);
        let self_close = self_close
            || matches!(
                name.as_str(),
                "br" | "hr" | "img" | "meta" | "link" | "input" | "wbr"
            );
        toks.push(Token::StartTag {
            name,
            href,
            self_close,
        });
        i = next;
        text_start = i;
    }
    flush_text(&mut toks, html, text_start, b.len());
    toks
}

fn flush_text(toks: &mut Vec<Token>, html: &str, start: usize, end: usize) {
    if end > start {
        toks.push(Token::Text(html[start..end].to_string()));
    }
}

/// Skip from just past `<script`/`<style` to just past its close tag.
fn skip_raw_element(html: &str, mut j: usize, name: &str) -> usize {
    let b = html.as_bytes();
    let mut in_q = None::<u8>;
    while j < b.len() {
        let c = b[j];
        if let Some(q) = in_q {
            if c == q {
                in_q = None;
            }
        } else if c == b'"' || c == b'\'' {
            in_q = Some(c);
        } else if c == b'>' {
            j += 1;
            break;
        }
        j += 1;
    }
    let lower = html[j..].to_ascii_lowercase();
    let needle = format!("</{name}");
    let mut k = 0;
    while let Some(m) = lower[k..].find(needle.as_str()) {
        let t = j + k + m + needle.len();
        let mut u = t;
        while u < b.len() && (b[u] == b' ' || b[u] == b'\t' || b[u] == b'\n' || b[u] == b'\r') {
            u += 1;
        }
        if u < b.len() && b[u] == b'>' {
            return u + 1;
        }
        k += m + 1;
    }
    b.len()
}

/// Tags dropped with their whole content when there is no container.
const DROPPED_ELEMENTS: [&str; 11] = [
    "nav", "header", "footer", "aside", "form", "noscript", "svg", "button", "template", "script",
    "style",
];

/// Tags dropped with their content inside a container; the rest of the container is page content.
const CONTAINER_DROPPED: [&str; 5] = ["script", "style", "noscript", "svg", "template"];

/// For each start tag, the index of its matching end tag. A per-name stack pairs
/// each end tag with the nearest open same-name start, so nested same-name tags
/// pair up. `None` when the start tag is never closed.
fn match_ends(toks: &[Token]) -> Vec<Option<usize>> {
    let mut ends = vec![None; toks.len()];
    let mut open: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, tok) in toks.iter().enumerate() {
        match tok {
            Token::StartTag { name, .. } => open.entry(name.as_str()).or_default().push(i),
            Token::EndTag { name } => {
                if let Some(start) = open.get_mut(name.as_str()).and_then(Vec::pop) {
                    ends[start] = Some(i);
                }
            }
            Token::Text(_) => {}
        }
    }
    ends
}

/// Tokens `lo..hi` with the `dropped` elements removed. A dropped element goes
/// with its content through its matching end tag. A dropped start tag with no
/// end tag is kept as a plain tag, unless it is self-closing.
fn select(
    toks: &[Token],
    ends: &[Option<usize>],
    lo: usize,
    hi: usize,
    dropped: &[&str],
) -> Vec<Token> {
    let mut out = Vec::new();
    let mut i = lo;
    while i < hi {
        if let Token::StartTag {
            name, self_close, ..
        } = &toks[i]
            && dropped.contains(&name.as_str())
        {
            match ends[i] {
                Some(end) => {
                    i = end + 1;
                    continue;
                }
                None if *self_close => {
                    i += 1;
                    continue;
                }
                None => {}
            }
        }
        out.push(toks[i].clone());
        i += 1;
    }
    out
}

/// Parse attributes from `j` to the tag's `>`; returns `(href, self_close, next)`.
fn parse_tag_rest(html: &str, mut j: usize) -> (Option<String>, bool, usize) {
    let b = html.as_bytes();
    let mut href = None::<String>;
    let mut self_close = false;
    while j < b.len() {
        while j < b.len() && (b[j] == b' ' || b[j] == b'\t' || b[j] == b'\n' || b[j] == b'\r') {
            j += 1;
        }
        if j >= b.len() {
            break;
        }
        if b[j] == b'>' {
            j += 1;
            break;
        }
        if b[j] == b'/' {
            self_close = true;
            j += 1;
            continue;
        }
        if b[j] == b'"' || b[j] == b'\'' {
            let q = b[j];
            j += 1;
            while j < b.len() && b[j] != q {
                j += 1;
            }
            j = (j + 1).min(b.len());
            continue;
        }
        let ns = j;
        while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'-' || b[j] == b'_') {
            j += 1;
        }
        if ns == j {
            j += 1;
            continue;
        }
        let attr = html[ns..j].to_ascii_lowercase();
        while j < b.len() && (b[j] == b' ' || b[j] == b'\t' || b[j] == b'\n' || b[j] == b'\r') {
            j += 1;
        }
        let mut value = None::<String>;
        if j < b.len() && b[j] == b'=' {
            j += 1;
            while j < b.len() && (b[j] == b' ' || b[j] == b'\t' || b[j] == b'\n' || b[j] == b'\r') {
                j += 1;
            }
            if j < b.len() && (b[j] == b'"' || b[j] == b'\'') {
                let q = b[j];
                j += 1;
                let vs = j;
                while j < b.len() && b[j] != q {
                    j += 1;
                }
                value = Some(html[vs..j].to_string());
                j = (j + 1).min(b.len());
            } else {
                let vs = j;
                while j < b.len()
                    && b[j] != b'>'
                    && b[j] != b' '
                    && b[j] != b'\t'
                    && b[j] != b'\n'
                    && b[j] != b'\r'
                {
                    j += 1;
                }
                value = Some(html[vs..j].to_string());
            }
        }
        if attr == "href" && href.is_none() {
            href = value.map(|v| decode_entities(&v));
        }
    }
    (href, self_close, j)
}

fn is_block(name: &str) -> bool {
    matches!(
        name,
        "h1" | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "p"
            | "pre"
            | "ul"
            | "ol"
            | "li"
            | "hr"
            | "div"
            | "section"
            | "article"
            | "main"
            | "blockquote"
            | "table"
            | "thead"
            | "tbody"
            | "tr"
            | "td"
            | "th"
            | "figure"
            | "figcaption"
            | "fieldset"
    )
}

/// Parsing recurses once per open element, so a page nested deep enough would overflow the stack.
/// Past this depth a start tag is dropped and its content is read at the current level as text.
const MAX_NESTING: usize = 256;

struct Renderer {
    toks: Vec<Token>,
    pos: usize,
    /// Recursive methods currently open.
    depth: usize,
}

impl Renderer {
    fn peek_name(&self) -> Option<(&str, bool)> {
        match self.toks.get(self.pos) {
            Some(Token::StartTag { name, .. }) => Some((name.as_str(), true)),
            Some(Token::EndTag { name }) => Some((name.as_str(), false)),
            _ => None,
        }
    }

    fn push_block(out: &mut String, content: &str) {
        let t = content.trim();
        if t.is_empty() {
            return;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(t);
    }

    fn flush_para(out: &mut String, para: &mut String) {
        let t = normalize_block(para);
        para.clear();
        Self::push_block(out, &t);
    }
    fn blocks_until(&mut self, stop: Option<&str>, out: &mut String) {
        self.depth += 1;
        let mut para = String::new();
        loop {
            let tok = match self.toks.get(self.pos) {
                None => break,
                Some(t) => t,
            };
            match tok {
                Token::EndTag { name } => {
                    let is_stop = stop == Some(name.as_str());
                    self.pos += 1;
                    if is_stop {
                        break;
                    }
                }
                Token::Text(t) => {
                    let t = decode_entities(t);
                    self.pos += 1;
                    let c = collapse_ws(&t);
                    if !c.trim().is_empty() {
                        push_inline(&mut para, c.trim());
                    }
                }
                Token::StartTag {
                    name,
                    href,
                    self_close,
                } => {
                    let name = name.clone();
                    let href = href.clone();
                    let self_close = *self_close;
                    if self.depth >= MAX_NESTING {
                        self.pos += 1;
                        continue;
                    }
                    match name.as_str() {
                        "br" => {
                            self.pos += 1;
                            if !para.trim().is_empty() {
                                para.push('\n');
                            }
                        }
                        "hr" => {
                            self.pos += 1;
                            Self::flush_para(out, &mut para);
                            Self::push_block(out, "---");
                        }
                        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                            self.pos += 1;
                            let level = name.as_bytes()[1] - b'0';
                            let inner = self.inline_until(Some(&name)).trim().to_string();
                            Self::flush_para(out, &mut para);
                            if !inner.is_empty() {
                                let hashes = "#".repeat(level as usize);
                                Self::push_block(out, &format!("{hashes} {inner}"));
                            }
                        }
                        "p" => {
                            self.pos += 1;
                            let inner = self.inline_until(Some("p"));
                            Self::flush_para(out, &mut para);
                            Self::push_block(out, &normalize_block(&inner));
                        }
                        "pre" => {
                            self.pos += 1;
                            let raw = self.pre_until();
                            Self::flush_para(out, &mut para);
                            let body = raw.trim();
                            if !body.is_empty() {
                                Self::push_block(out, &format!("```\n{body}\n```"));
                            }
                        }
                        "ul" | "ol" => {
                            self.pos += 1;
                            let items = self.list_items(&name);
                            Self::flush_para(out, &mut para);
                            if !items.is_empty() {
                                let block = items
                                    .iter()
                                    .map(|it| format!("- {it}"))
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                Self::push_block(out, &block);
                            }
                        }
                        "li" => {
                            // Stray `li` outside any list: same `- ` rendering.
                            self.pos += 1;
                            let items = self.list_item_vec();
                            Self::flush_para(out, &mut para);
                            if !items.is_empty() {
                                let block = items
                                    .iter()
                                    .map(|it| format!("- {it}"))
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                Self::push_block(out, &block);
                            }
                        }
                        "a" => {
                            self.pos += 1;
                            let inner = self.inline_until(Some("a")).trim().to_string();
                            Self::link_into(&mut para, &inner, href.as_deref());
                        }
                        "code" => {
                            self.pos += 1;
                            let inner =
                                collapse_ws(&decode_entities(&self.inline_until(Some("code"))));
                            let inner = inner.trim();
                            if !inner.is_empty() {
                                push_inline(&mut para, &format!("`{inner}`"));
                            }
                        }
                        _ => {
                            self.pos += 1;
                            if self_close {
                            } else if is_block(&name) {
                                Self::flush_para(out, &mut para);
                                self.blocks_until(Some(&name), out);
                            } else {
                                let inner = self.inline_until(Some(&name));
                                let c = collapse_ws(&decode_entities(&inner));
                                if !c.trim().is_empty() {
                                    push_inline(&mut para, c.trim());
                                }
                            }
                        }
                    }
                }
            }
        }
        Self::flush_para(out, &mut para);
        self.depth -= 1;
    }

    fn link_into(para: &mut String, inner: &str, href: Option<&str>) {
        if inner.is_empty() {
            return;
        }
        match href {
            Some(h) if !h.is_empty() => push_inline(para, &format!("[{inner}]({h})")),
            _ => push_inline(para, inner),
        }
    }

    /// Inline content until the matching end tag (consumed), EOF, a
    /// block-level start tag (left unconsumed), or a foreign end tag (left).
    fn inline_until(&mut self, stop: Option<&str>) -> String {
        self.depth += 1;
        let mut s = String::new();
        loop {
            let tok = match self.toks.get(self.pos) {
                None => break,
                Some(t) => t,
            };
            match tok {
                Token::EndTag { name } => {
                    if stop == Some(name.as_str()) {
                        self.pos += 1;
                        break;
                    }
                    break;
                }
                Token::Text(t) => {
                    let t = decode_entities(t);
                    self.pos += 1;
                    let c = collapse_ws(&t);
                    if !c.trim().is_empty() {
                        push_inline(&mut s, c.trim());
                    }
                }
                Token::StartTag {
                    name,
                    href,
                    self_close,
                } => {
                    let name = name.clone();
                    let href = href.clone();
                    let self_close = *self_close;
                    if is_block(&name) {
                        break;
                    }
                    self.pos += 1;
                    if self.depth >= MAX_NESTING {
                        continue;
                    }
                    match name.as_str() {
                        "br" => s.push('\n'),
                        "a" => {
                            let inner = self.inline_until(Some("a")).trim().to_string();
                            if inner.is_empty() {
                                continue;
                            }
                            match href {
                                Some(h) if !h.is_empty() => {
                                    push_inline(&mut s, &format!("[{inner}]({h})"))
                                }
                                _ => push_inline(&mut s, &inner),
                            }
                        }
                        "code" => {
                            let inner =
                                collapse_ws(&decode_entities(&self.inline_until(Some("code"))));
                            let inner = inner.trim();
                            if !inner.is_empty() {
                                push_inline(&mut s, &format!("`{inner}`"));
                            }
                        }
                        _ => {
                            if self_close {
                                continue;
                            }
                            let inner = self.inline_until(Some(&name));
                            let c = collapse_ws(&decode_entities(&inner));
                            if !c.trim().is_empty() {
                                push_inline(&mut s, c.trim());
                            }
                        }
                    }
                }
            }
        }
        self.depth -= 1;
        s
    }

    /// Raw text of a `pre` block: tags stripped, entities decoded,
    /// whitespace preserved.
    fn pre_until(&mut self) -> String {
        let mut s = String::new();
        loop {
            let tok = match self.toks.get(self.pos) {
                None => break,
                Some(t) => t,
            };
            match tok {
                Token::EndTag { name } => {
                    self.pos += 1;
                    if name == "pre" {
                        break;
                    }
                }
                Token::Text(t) => {
                    let t = decode_entities(t);
                    self.pos += 1;
                    s.push_str(&t);
                }
                Token::StartTag { .. } => {
                    self.pos += 1;
                }
            }
        }
        s
    }

    /// Items of the list opened by `ul`/`ol` (opener consumed by caller).
    /// Returns bare item strings; the caller adds `- `.
    fn list_items(&mut self, stop: &str) -> Vec<String> {
        self.depth += 1;
        let mut items = Vec::new();
        loop {
            let tok = match self.toks.get(self.pos) {
                None => break,
                Some(t) => t,
            };
            match tok {
                Token::EndTag { name } => {
                    self.pos += 1;
                    if name == stop {
                        break;
                    }
                }
                Token::StartTag { .. } if self.depth >= MAX_NESTING => {
                    self.pos += 1;
                }
                Token::StartTag { name, .. } if name == "li" => {
                    self.pos += 1;
                    items.extend(self.list_item_vec());
                }
                Token::StartTag { name, .. } if name == "ul" || name == "ol" => {
                    let nested = name.clone();
                    self.pos += 1;
                    items.extend(self.list_items(&nested));
                }
                // Lists whose children are not `li` (docs sites wrap each entry in
                // a `div`) must keep that content instead of skipping it.
                Token::StartTag {
                    name,
                    self_close: false,
                    ..
                } => {
                    let wrapper = name.clone();
                    self.pos += 1;
                    let mut block = String::new();
                    self.blocks_until(Some(&wrapper), &mut block);
                    let text = block.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !text.is_empty() {
                        items.push(text);
                    }
                }
                Token::Text(t) => {
                    let text = collapse_ws(&decode_entities(t)).trim().to_string();
                    self.pos += 1;
                    if !text.is_empty() {
                        items.push(text);
                    }
                }
                _ => {
                    self.pos += 1;
                }
            }
        }
        self.depth -= 1;
        items
    }

    /// One `li` (opener consumed by caller): own inline text first, then any
    /// nested list flattened after it.
    fn list_item_vec(&mut self) -> Vec<String> {
        self.depth += 1;
        let mut items = Vec::new();
        let own = self.inline_until(Some("li")).trim().to_string();
        if !own.is_empty() {
            items.push(own.replace('\n', " "));
        }
        loop {
            match self.peek_name() {
                Some((n, true)) if n == "ul" || n == "ol" => {
                    let nested = n.to_string();
                    self.pos += 1;
                    items.extend(self.list_items(&nested));
                    // Consume a trailing `</li>` if the nested list sat
                    // inside this item.
                    if matches!(self.peek_name(), Some(("li", false))) {
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
        self.depth -= 1;
        items
    }
}

fn push_inline(s: &mut String, frag: &str) {
    if frag.is_empty() {
        return;
    }
    if !s.is_empty() && !s.ends_with('\n') && !s.ends_with(' ') {
        s.push(' ');
    }
    s.push_str(frag);
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
/// Collapse whitespace per line but keep `<br>` line breaks: each line is
/// collapsed and trimmed, empty lines drop out.
fn normalize_block(s: &str) -> String {
    s.split('\n')
        .map(|line| collapse_ws(line).trim().to_string())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn collapse_blank_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blanks = 0;
    for line in s.split('\n') {
        if line.trim().is_empty() {
            blanks += 1;
            if blanks <= 1 {
                out.push('\n');
            }
        } else {
            blanks = 0;
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    // Drops the trailing newline the loop above leaves.
    out.trim_end_matches('\n').to_string()
}

/// Decode the documented entity set plus decimal/hex numeric references.
/// Anything else (including `&nbsp;`) stays literal.
fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let bound = tail.len().min(13);
        let semi = tail.as_bytes()[..bound].iter().position(|&b| b == b';');
        match semi.map(|j| (j, &tail[1..j])) {
            Some((j, "amp")) => {
                out.push('&');
                rest = &tail[j + 1..];
            }
            Some((j, "lt")) => {
                out.push('<');
                rest = &tail[j + 1..];
            }
            Some((j, "gt")) => {
                out.push('>');
                rest = &tail[j + 1..];
            }
            Some((j, "quot")) => {
                out.push('"');
                rest = &tail[j + 1..];
            }
            Some((j, "#39")) => {
                out.push('\'');
                rest = &tail[j + 1..];
            }
            Some((j, body)) if body.starts_with('#') => {
                if let Some(c) = decode_numeric(body) {
                    out.push(c);
                    rest = &tail[j + 1..];
                } else {
                    out.push_str(&tail[..j + 1]);
                    rest = &tail[j + 1..];
                }
            }
            Some((j, _)) => {
                out.push_str(&tail[..j + 1]);
                rest = &tail[j + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn decode_numeric(body: &str) -> Option<char> {
    let digits = &body[1..];
    if digits.is_empty() {
        return None;
    }
    let n = if let Some(hex) = digits
        .strip_prefix('x')
        .or_else(|| digits.strip_prefix('X'))
    {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        digits.parse::<u32>().ok()?
    };
    if n == 0 {
        return None;
    }
    char::from_u32(n)
}
