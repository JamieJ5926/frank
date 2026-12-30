//! The one rule that keeps a server's secrets out of what Frank shows about it: the transport lines
//! of `frank mcp list` and `frank ext list`, and the text of a connect failure.

use std::collections::BTreeMap;

use frank_config::app::McpConfig;
use frank_settings::mcp::McpSettings;
use frank_settings::secrets::SecretsSettings;

use super::config::{self, McpTransport};

/// What a report shows in place of a hidden value.
pub(super) const MASK: &str = "***";

/// The endings that make a word with no leading `/`, `./`, `../` or `~/` a file path.
const FILE_ENDINGS: [&str; 16] = [
    "bin", "cjs", "db", "gguf", "jar", "js", "json", "md", "mjs", "py", "rb", "sh", "sqlite",
    "toml", "ts", "yaml",
];

// A server's arguments are hidden by default, because no list of secret-looking names covers every
// way to write a secret. The command is shown. An argument, or the part of it named here, is shown
// only in these shapes:
//
// - a bare flag: `--`, `-x` (one letter), or `--name` in lowercase letters, digits, `-` and `_`;
// - the name of `--name=value`, shown as `--name=***`;
// - a file path: `.`, `..`, a word starting with `/`, `./`, `../` or `~/`, or a word ending in one
//   of `FILE_ENDINGS`, made of letters, digits and `._/@~-`;
// - a package name: `@scope/name`, `@scope/name@version` or `name@version`, in lowercase, where a
//   version is `latest`, `next` or starts with a digit and has a dot;
// - an http or https url that does not follow a bare flag: scheme, host and path, with user info,
//   query values and fragment hidden.
//
// The argument after a bare flag whose name contains one of `secrets.envNames` is always hidden.
// Every other word, a positional one such as `serve` or `8080` included, is `***`.

fn is_flag(word: &str) -> bool {
    if let Some(name) = word.strip_prefix("--") {
        return name.len() <= 40
            && !name.starts_with(['-', '_'])
            && name.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte)
            });
    }
    matches!(word.as_bytes(), [b'-', letter] if letter.is_ascii_alphabetic())
}

fn is_path(word: &str) -> bool {
    let rooted = matches!(word, "." | "..")
        || ["/", "./", "../", "~/"]
            .iter()
            .any(|start| word.starts_with(start));
    let ending = word
        .rsplit_once('.')
        .is_some_and(|(stem, ending)| !stem.is_empty() && FILE_ENDINGS.contains(&ending));
    (rooted || ending)
        && word
            .chars()
            .all(|c| c.is_alphanumeric() || "._/@~-".contains(c))
}

fn is_package(word: &str) -> bool {
    let name = |part: &str| {
        part.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
    };
    let version = |part: &str| {
        matches!(part, "latest" | "next")
            || (part.starts_with(|c: char| c.is_ascii_digit())
                && part.contains('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b)))
    };
    match word.strip_prefix('@') {
        Some(scoped) => scoped.split_once('/').is_some_and(|(scope, rest)| {
            let (package, wanted) = rest
                .split_once('@')
                .map_or((rest, None), |(package, wanted)| (package, Some(wanted)));
            name(scope) && name(package) && wanted.is_none_or(version)
        }),
        None => word
            .split_once('@')
            .is_some_and(|(package, wanted)| name(package) && version(wanted)),
    }
}

/// The `env` of a stdio server or the `headers` of an http one.
fn named_values(transport: &McpTransport) -> &BTreeMap<String, String> {
    match transport {
        McpTransport::Stdio { env, .. } => env,
        McpTransport::Http { headers, .. } => headers,
    }
}

/// The values that connecting resolves a server's `env` or `headers` to, and the variables they
/// name. A `!command` value is skipped: its command is not run a second time.
pub async fn resolved_values(
    transport: &McpTransport,
    app: &McpConfig,
    caps: &McpSettings,
) -> Vec<String> {
    let mut values = Vec::new();
    for value in named_values(transport).values() {
        if value.starts_with('!') {
            continue;
        }
        // A value that does not resolve failed the connect before it could reach the server.
        if let Ok(resolved) = config::resolve_value(value, "", None, app, caps).await {
            values.push(resolved);
        }
        for after in value.split('$').skip(1) {
            let after = after.strip_prefix('{').unwrap_or(after);
            let end = after
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(after.len());
            values.extend(std::env::var(&after[..end]).ok());
        }
    }
    values
}

/// What the text of a failed connect to `transport` is cleared with. A connect is not given the
/// `[secrets]` settings, so the default names say which flags and variables are secret.
pub(super) async fn for_connect(
    transport: &McpTransport,
    app: &McpConfig,
    caps: &McpSettings,
) -> Shown {
    let resolved = resolved_values(transport, app, caps).await;
    Mask::new(&SecretsSettings::default()).transport(transport, &resolved)
}

/// Keeps secrets out of the report. `secrets.envNames` says which flags and variables are secret,
/// and a value shorter than `secrets.minLength` is replaced in other text only as a whole word.
pub struct Mask {
    /// Lowercase.
    names: Vec<String>,
    min_length: usize,
    /// The values of the secret-named variables of this process.
    env: Vec<String>,
}

/// One transport as a report may show it.
pub struct Shown {
    /// `command arg...` for stdio, the URL for http.
    pub line: String,
    /// What to replace in text the server or the connect wrote, longest first.
    replace: Vec<(String, String)>,
    min_length: usize,
    /// The `env` or `headers` entry whose value a command prints. That value is not known here, so
    /// no text the server or the connect wrote can be cleared of it.
    from_command: Option<String>,
}

impl Shown {
    /// Whether [`Shown::scrub`] replaces a whole text, so only words outside it can be read.
    pub fn hides_all(&self) -> bool {
        self.from_command.is_some()
    }

    /// [`Shown::scrub`] for the end of a server's stderr, which may stop inside a secret: the
    /// server was stopped, or its stderr was not read to the end. An end that begins a secret is
    /// hidden when it starts a word or is at least `min_length` long.
    pub fn scrub_tail(&self, tail: &str) -> String {
        // The whole tail is cleared first, and after that the text is only cut short and masked at
        // the cut, so this can hide more than [`Shown::scrub`] and never less. Cutting first would
        // split a whole secret whose last characters begin another value.
        let mut cleared = self.scrub(tail);
        if self.hides_all() {
            return cleared;
        }
        let cut = self
            .replace
            .iter()
            .filter_map(|(raw, _)| {
                (1..raw.len())
                    .rev()
                    .filter(|&end| raw.is_char_boundary(end) && cleared.ends_with(&raw[..end]))
                    .map(|end| (cleared.len() - end, end))
                    .find(|&(at, length)| {
                        length >= self.min_length || !cleared[..at].ends_with(char::is_alphanumeric)
                    })
                    .map(|(at, _)| at)
            })
            .min();
        if let Some(at) = cut {
            cleared.truncate(at);
            cleared.push_str(MASK);
        }
        cleared
    }

    /// `text`, which a server or a connect wrote, without the transport's secrets.
    pub fn scrub(&self, text: &str) -> String {
        if let Some(entry) = &self.from_command {
            return format!("error text hidden: {entry} is the output of a command");
        }
        let mut out = text.to_owned();
        for (raw, shown) in &self.replace {
            out = if raw.len() < self.min_length {
                replace_word(&out, raw, shown)
            } else {
                out.replace(raw.as_str(), shown)
            };
        }
        // A url may come back rewritten, for example percent-encoded, so each one is masked again.
        out.split_inclusive(char::is_whitespace)
            .map(|word| {
                let at = word.find("http://").or_else(|| word.find("https://"));
                let Some(at) = at else {
                    return word.to_owned();
                };
                let url = word[at..].trim_end();
                let gap = &word[at + url.len()..];
                format!("{}{}{gap}", &word[..at], mask_url(url, &mut Vec::new()))
            })
            .collect()
    }
}

/// `text` with each `raw` that has no letter or digit on either side replaced by `shown`.
fn replace_word(text: &str, raw: &str, shown: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (at, found) in text.match_indices(raw) {
        let end = at + found.len();
        if text[..at].ends_with(char::is_alphanumeric)
            || text[end..].starts_with(char::is_alphanumeric)
        {
            continue;
        }
        out.push_str(&text[done..at]);
        out.push_str(shown);
        done = end;
    }
    out.push_str(&text[done..]);
    out
}

/// `value`, what follows each `=` or `:` in it, and its words between delimiters: a server may
/// echo any of them alone.
fn parts(value: &str) -> impl Iterator<Item = &str> {
    let tails = value
        .match_indices(['=', ':'])
        .map(move |(at, _)| value[at + 1..].trim_start());
    let words = value.split(|c: char| c.is_whitespace() || "=:;,&?@\"'{}[]()".contains(c));
    std::iter::once(value)
        .chain(tails)
        .chain(words)
        .filter(|part| !part.is_empty())
}

impl Mask {
    pub fn new(settings: &SecretsSettings) -> Self {
        let mut mask = Self {
            names: settings
                .env_names
                .iter()
                .map(|name| name.to_lowercase())
                .collect(),
            min_length: settings.min_length,
            env: Vec::new(),
        };
        mask.env = std::env::vars_os()
            .filter(|(name, _)| mask.secret_name(&name.to_string_lossy()))
            .filter_map(|(_, value)| value.into_string().ok())
            .collect();
        mask
    }

    fn secret_name(&self, name: &str) -> bool {
        let name = name.to_lowercase();
        self.names
            .iter()
            .any(|fragment| name.contains(fragment.as_str()))
    }

    /// `resolved` is what [`resolved_values`] answered for this transport.
    pub fn transport(&self, transport: &McpTransport, resolved: &[String]) -> Shown {
        let mut hidden = Vec::new();
        let mut replace = Vec::new();
        let mut line = match transport {
            McpTransport::Stdio { command, args, .. } => {
                let mut words = vec![command.clone()];
                // The bare flag before this argument.
                let mut flag = None;
                for arg in args {
                    let shown = self.arg(arg, &mut flag, &mut hidden);
                    if shown != *arg {
                        replace.push((arg.clone(), shown.clone()));
                    }
                    words.push(shown);
                }
                words.join(" ")
            }
            McpTransport::Http { url, .. } => {
                let shown = mask_url(url, &mut hidden);
                if shown != *url {
                    replace.push((url.clone(), shown.clone()));
                }
                shown
            }
        };
        let named = named_values(transport);
        // A secret this command knows by name is masked in a shown word too, such as a path.
        let secrets = named
            .iter()
            .filter(|(name, _)| self.secret_name(name))
            .map(|(_, value)| value)
            .chain(&self.env);
        for value in secrets.filter(|value| value.len() >= self.min_length) {
            line = line.replace(value.as_str(), MASK);
        }
        hidden.extend(named.values().cloned());
        hidden.extend_from_slice(resolved);
        hidden.extend_from_slice(&self.env);
        replace.extend(
            hidden
                .iter()
                .flat_map(|value| parts(value))
                .map(|part| (part.to_owned(), MASK.to_owned())),
        );
        replace.sort_by_key(|(raw, _)| std::cmp::Reverse(raw.len()));
        let from_command = named.iter().find(|(_, value)| value.starts_with('!')).map(
            |(name, _)| match transport {
                McpTransport::Stdio { .. } => format!("env {name}"),
                McpTransport::Http { .. } => format!("header {name}"),
            },
        );
        Shown {
            line,
            replace,
            min_length: self.min_length,
            from_command,
        }
    }

    /// One argument as shown, by the shapes above. What it hides goes to `hidden`.
    fn arg<'a>(
        &self,
        arg: &'a str,
        flag: &mut Option<&'a str>,
        hidden: &mut Vec<String>,
    ) -> String {
        let after = flag.take();
        if !after.is_some_and(|name| self.secret_name(name)) {
            if is_flag(arg) {
                *flag = Some(arg);
                return arg.to_owned();
            }
            if let Some((name, value)) = arg.split_once('=')
                && name != "--"
                && is_flag(name)
            {
                if value.is_empty() {
                    *flag = Some(name);
                    return arg.to_owned();
                }
                hidden.push(value.to_owned());
                return format!("{name}={MASK}");
            }
            if is_path(arg) || is_package(arg) {
                return arg.to_owned();
            }
            let http = arg.starts_with("http://") || arg.starts_with("https://");
            if after.is_none() && http && !arg.contains(char::is_whitespace) {
                return mask_url(arg, hidden);
            }
        }
        hidden.push(arg.to_owned());
        MASK.to_owned()
    }
}

/// The url with its user info, query values and fragment masked. The scheme, host, path and query
/// names stay. A url whose port is not a number is masked after the scheme, because a `/` or `?`
/// in a password ends the authority early. A word with no `://` is returned as it is.
fn mask_url(word: &str, hidden: &mut Vec<String>) -> String {
    let Some(at) = word.find("://") else {
        return word.to_owned();
    };
    let (head, rest) = word.split_at(at + 3);
    let (authority, rest) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    let mut out = head.to_owned();
    let (user, host) = authority
        .rsplit_once('@')
        .map_or((None, authority), |(user, host)| (Some(user), host));
    let port = host
        .rsplit(']')
        .next()
        .and_then(|tail| tail.split_once(':'));
    if port.is_some_and(|(_, port)| !port.bytes().all(|byte| byte.is_ascii_digit())) {
        hidden.push(word[head.len()..].to_owned());
        out.push_str(MASK);
        return out;
    }
    if let Some(user) = user {
        hidden.push(user.to_owned());
        hidden.extend(
            user.split_once(':')
                .map(|(_, password)| password.to_owned()),
        );
        out.push_str(MASK);
        out.push('@');
    }
    out.push_str(host);
    let (rest, fragment) = rest
        .split_once('#')
        .map_or((rest, None), |(rest, fragment)| (rest, Some(fragment)));
    let (path, query) = rest
        .split_once('?')
        .map_or((rest, None), |(path, query)| (path, Some(query)));
    out.push_str(path);
    if let Some(query) = query {
        let items: Vec<String> = query
            .split('&')
            .map(|item| {
                let (name, value) = item
                    .split_once('=')
                    .map_or((None, item), |(name, value)| (Some(name), value));
                if value.is_empty() {
                    return item.to_owned();
                }
                hidden.push(value.to_owned());
                name.map_or_else(|| MASK.to_owned(), |name| format!("{name}={MASK}"))
            })
            .collect();
        out.push('?');
        out.push_str(&items.join("&"));
    }
    if let Some(fragment) = fragment {
        hidden.push(fragment.to_owned());
        out.push('#');
        out.push_str(MASK);
    }
    out
}
