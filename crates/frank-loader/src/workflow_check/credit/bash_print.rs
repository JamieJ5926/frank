//! Bash print-pipeline detection, moved verbatim from credit.rs.

use std::path::Path;

use super::super::{Call, ToolResult};

/// Whether `command` names `path` after a token boundary (the checker's own test).
fn names_path(command: &str, path: &str) -> bool {
    command.match_indices(path).any(|(start, _)| {
        let before_ok = command[..start].chars().next_back().is_none_or(|before| {
            before.is_whitespace()
                || matches!(before, '"' | '\'' | '/' | '~' | '<' | '=' | '(' | '`')
        });
        let after_ok = command[start + path.len()..].chars().next().is_none_or(|after| {
            after.is_whitespace()
                || matches!(after, '"' | '\'' | ':' | ';' | '|' | '&' | ')' | '>' | '`')
        });
        before_ok && after_ok
    })
}

/// Whether a multi-path read call names `path`. `;` also ends the token before a
/// path, so `a;pause-safely.md` names it as `; pause-safely.md` does; an escaped
/// `\;` splits the same way. `names_path` itself is unchanged for bash commands.
pub(super) fn names_path_in_call(call: &str, path: &str) -> bool {
    call.split(';').any(|segment| names_path(segment, path))
}

/// The lines a successful bash result proves, when its command named this playbook
/// and printed file text: a whole-file print stage (`cat`, an unbounded
/// `head`/`tail`, a whole-file `sed -n`), or any command whose output covers the
/// whole body from line 1 (settled by the caller against the body). A command that
/// merely names the file proves nothing, because its output will not match the body
/// at line 1.
pub(super) fn bash_segment<'a>(
    calls: &[Call],
    result: &'a ToolResult,
    playbook_path: &Path,
) -> Option<Vec<&'a str>> {
    let command = calls.iter().find_map(|call| match call {
        Call::Bash { id, command } if *id == result.id => Some(command.as_str()),
        _ => None,
    })?;
    let names = names_path(command, &playbook_path.to_string_lossy())
        || playbook_path.file_name().is_some_and(|file| {
            names_path(
                command,
                &format!("playbooks/{}", file.to_string_lossy()),
            )
        });
    if !names {
        return None;
    }
    if is_whole_file_print(command) {
        return Some(result.text.lines().collect());
    }
    None
}

fn is_whole_file_print(command: &str) -> bool {
    let stages = split_pipeline(command);
    let Some(stages) = stages else {
        return false;
    };
    !stages.is_empty() && stages.iter().all(|stage| is_print_stage(stage))
}

fn split_pipeline(command: &str) -> Option<Vec<&str>> {
    let mut stages = Vec::new();
    let mut rest = command;
    loop {
        match find_unquoted(rest, '|') {
            Some(at) if !rest[at..].starts_with("||") => {
                stages.push(rest[..at].trim());
                rest = rest[at + 1..].trim_start();
                if rest.is_empty() {
                    return None;
                }
            }
            _ => {
                stages.push(rest.trim());
                break;
            }
        }
    }
    Some(stages)
}

fn find_unquoted(s: &str, ch: char) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (index, c) in s.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == ch => return Some(index),
            _ => {}
        }
    }
    None
}

fn is_print_stage(stage: &str) -> bool {
    let stage = strip_redirections(stage).trim();
    let mut words: Vec<String> = split_words(stage);
    while words.len() > 1 {
        match words[0].as_str() {
            "command" | "time" | "nice" => {
                words.remove(0);
            }
            "stdbuf" => {
                // `stdbuf -oL` and friends: drop the prefix and its option words.
                words.remove(0);
                while words.len() > 1 && words[0].starts_with('-') {
                    words.remove(0);
                }
            }
            "-n" | "--" => {
                words.remove(0);
            }
            _ => break,
        }
    }
    let Some(program) = words.first() else {
        return false;
    };
    let program = program.rsplit('/').next().unwrap_or(program.as_str());
    match program {
        "cat" => words[1..].iter().all(|w| !w.starts_with('-') || w == "--"),
        "head" => head_args_print_from_line_one(&words[1..]),
        "tail" => words[1..].iter().all(|w| is_unbounded_cap(w)),
        "sed" => sed_is_whole_print(&words[1..]),
        _ => false,
    }
}

fn is_unbounded_cap(word: &str) -> bool {
    if word == "--" {
        return true;
    }
    word.starts_with('-')
        && word.len() > 1
        && word[1..].chars().all(|c| c.is_ascii_alphabetic())
        && !word[1..].chars().any(|c| matches!(c, 'c' | 'l' | 'n' | 'f'))
}

fn is_line_count(word: &str) -> bool {
    !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit())
}

/// Whether a `head` stage's arguments print the file from line 1: a file operand, a line
/// count (`-n 200`, `-n200`, `-200`), or a flag `is_unbounded_cap` accepts. Head starts at
/// line 1, so the lines it prints sit at their own source lines, and the coverage check
/// decides how much of the body they cover. Byte counts (`-c`) and `-f` stay rejected.
fn head_args_print_from_line_one(args: &[String]) -> bool {
    let mut words = args.iter().map(String::as_str);
    while let Some(word) = words.next() {
        let ok = match word.strip_prefix('-') {
            None => true,
            Some("n") => words.next().is_some_and(is_line_count),
            Some(rest) => {
                rest.strip_prefix('n').is_some_and(is_line_count)
                    || is_line_count(rest)
                    || is_unbounded_cap(word)
            }
        };
        if !ok {
            return false;
        }
    }
    true
}

fn sed_is_whole_print(args: &[String]) -> bool {
    let mut script: Option<String> = None;
    let mut index = 0;
    let mut quiet = false;
    while index < args.len() {
        let arg = &args[index];
        if arg == "-n" || arg == "--quiet" || arg == "--silent" {
            quiet = true;
            index += 1;
            continue;
        }
        if arg == "-e" {
            if index + 1 >= args.len() {
                return false;
            }
            script = Some(args[index + 1].clone());
            index += 2;
            continue;
        }
        if arg.starts_with('-')
            && arg.len() > 1
            && arg[1..].chars().all(|c| c.is_ascii_alphabetic())
            && arg[1..].contains('n')
        {
            quiet = true;
            index += 1;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            return false;
        }
        if script.is_none() {
            script = Some(arg.clone());
        }
        index += 1;
    }
    quiet && script.is_some_and(|s| sed_script_is_whole(&s))
}

fn sed_script_is_whole(script: &str) -> bool {
    for part in script.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if part == "p" || part == "1,$p" {
            continue;
        }
        if part.ends_with('p') {
            // A bounded range or address prints a part, not the whole file.
            return false;
        }
        return false;
    }
    true
}

fn strip_redirections(stage: &str) -> &str {
    let mut quote: Option<char> = None;
    for (index, c) in stage.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == '>' || c == '<' => return stage[..index].trim_end(),
            _ => {}
        }
    }
    stage
}

fn split_words(stage: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in stage.chars() {
        match quote {
            Some(q) if c == q => {
                quote = None;
                in_word = true;
            }
            Some(_) => current.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                in_word = true;
            }
            None if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            None => {
                current.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(current);
    }
    words
}
