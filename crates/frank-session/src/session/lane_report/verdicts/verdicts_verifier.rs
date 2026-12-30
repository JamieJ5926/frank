use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use frank_types::{AssistantContent, Message, ToolResultMessage};

use super::super::report_in;
use super::{has_torn_record, verdict_final_mark_word, verdict_mark_word};
use crate::session::entries::SessionEntry;
use crate::session::store::SessionManager;

/// The structured signals of one verifier yield data object (`status`, PASS/FAIL/BLOCKED), read in
/// `verdict_of_signals`' shape: `status` PASS is the correct field and the final-line PASS together;
/// `status` FAIL is a FAIL signal; BLOCKED is the blocked word. The data may be an object or a JSON
/// string holding one, and data with no `status` of its own is read through its nested `data`.
fn verifier_signals(data: &serde_json::Value) -> VerifierSignals {
    let parsed;
    let data = match data.as_str() {
        Some(text) => match serde_json::from_str::<serde_json::Value>(text) {
            Ok(value) => {
                parsed = value;
                &parsed
            }
            Err(_) => return VerifierSignals::default(),
        },
        None => data,
    };
    let Some(status) = data.get("status").filter(|status| !status.is_null()) else {
        return data.get("data").map_or_else(VerifierSignals::default, verifier_signals);
    };
    let status = status.as_str().map(|text| text.trim().to_uppercase());
    VerifierSignals {
        status_present: true,
        status_pass: status.as_deref() == Some("PASS"),
        status_fail: status.as_deref() == Some("FAIL"),
        status_blocked: status.as_deref() == Some("BLOCKED"),
        ..VerifierSignals::default()
    }
}

/// The signals a verifier verdict is decided from: its report's `VERDICT` word (the raw text the verifier
/// wrote, see `verifier_report_text`) and its newest yield's `status`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VerifierSignals {
    pub report_fail: bool,
    pub report_blocked: bool,
    pub status_pass: bool,
    pub status_fail: bool,
    pub status_blocked: bool,
    /// The yield carried a `status`, recognised or not.
    pub status_present: bool,
    /// The report's final line (see `verdict_final_mark_word`) says PASS.
    pub report_ends_pass: bool,
    /// The newest `yield` was not accepted (its result is an error, or it has none), so no PASS is given
    /// or kept.
    pub yield_refused: bool,
}

/// The signals of the verifier transcript's `entries`. The newest accepted yield gives the `status` and the
/// report. A yield newer than that one that was not accepted (refused: its result is an error; or it has no
/// result, the lane having died in it or its reply being cut) adds only the FAIL or BLOCKED of its `status`
/// and report text, and takes PASS away.
fn verifier_entry_signals(entries: &[Cow<'_, SessionEntry>]) -> VerifierSignals {
    let mut signals = VerifierSignals::default();
    let mut status_found = false;
    // The report text of the newest accepted yield call.
    let mut report: Option<Option<String>> = None;
    let mut accepted_ids: HashSet<&str> = HashSet::new();
    // The yield calls newer than that one.
    let mut unaccepted_calls = Vec::new();
    // Newest first, so a result is met before its call.
    for entry in entries.iter().rev() {
        let SessionEntry::Message(message) = &**entry else {
            continue;
        };
        match &message.message {
            Message::ToolResult(result) if result.tool_name == "yield" && !result.is_error => {
                accepted_ids.insert(&result.tool_call_id);
                if !status_found
                    && let Some(data) = result.details.as_ref().and_then(|details| details.get("data"))
                    && (data.is_object() || data.is_string())
                {
                    signals = VerifierSignals {
                        yield_refused: signals.yield_refused,
                        ..verifier_signals(data)
                    };
                    status_found = true;
                }
            }
            Message::Assistant(reply) => {
                for block in reply.content.iter().rev() {
                    let AssistantContent::ToolCall(call) = block else {
                        continue;
                    };
                    if call.name != "yield" {
                        continue;
                    }
                    if accepted_ids.remove(call.id.as_str()) {
                        report.get_or_insert_with(|| arguments_report_text(&call.arguments));
                    } else if report.is_none() {
                        signals.yield_refused = true;
                        unaccepted_calls.push(call);
                    }
                }
            }
            _ => {}
        }
        if status_found && report.is_some() {
            break;
        }
    }
    let report = match report {
        Some(report) => report,
        None if signals.yield_refused => None,
        None => report_in(entries),
    };
    signals.report_ends_pass = report.as_deref().and_then(verdict_final_mark_word).as_deref() == Some("PASS");
    add_report_word(&mut signals, report.as_deref());
    for call in unaccepted_calls {
        let arguments = serde_json::Value::Object(call.arguments.clone());
        for level in [Some(&arguments), call.arguments.get("data")].into_iter().flatten() {
            let status = verifier_signals(level);
            signals.status_fail |= status.status_fail;
            signals.status_blocked |= status.status_blocked;
        }
        add_report_word(&mut signals, arguments_report_text(&call.arguments).as_deref());
    }
    signals
}

/// Adds the FAIL or BLOCKED of the report's `VERDICT` word to `signals`.
fn add_report_word(signals: &mut VerifierSignals, report: Option<&str>) {
    match report.and_then(verdict_mark_word).as_deref() {
        Some("FAIL") => signals.report_fail = true,
        Some("BLOCKED") => signals.report_blocked = true,
        _ => {}
    }
}

/// The verdict word of a verifier lane. The yield's `status` decides it, and the report's last
/// `VERDICT` line may only lower it: FAIL from either gives FAIL, else BLOCKED from either gives
/// BLOCKED, else `status` PASS gives PASS. A yield with no `status` (a transcript from before the seat
/// required one) reads PASS only when the report ends on a PASS line, and an unrecognised `status`
/// never reads PASS. Neither does a transcript whose newest yield was not accepted.
pub fn verdict_of_verifier_signals(signals: &VerifierSignals) -> Option<&'static str> {
    if signals.report_fail || signals.status_fail {
        return Some("FAIL");
    }
    if signals.report_blocked || signals.status_blocked {
        return Some("BLOCKED");
    }
    if signals.yield_refused {
        return None;
    }
    if signals.status_pass || (signals.report_ends_pass && !signals.status_present) {
        return Some("PASS");
    }
    None
}

/// The verdict word of the lane whose transcript is at `path`: `verdict_of_verifier_signals` over its
/// report word and its yield's `status`. A PASS written in one place cannot cover a FAIL in the other,
/// so replay never turns a stored FAIL into PASS. A torn record in the transcript bytes gives `None`:
/// `SessionManager` swallows a torn line into a tombstone, so without this guard a torn verifier
/// transcript could still read PASS at landing. The byte check is only the torn guard; the status and
/// report still come through `SessionManager`, which decodes a compressed transcript.
pub fn verifier_verdict_word(path: &Path) -> Option<String> {
    let resolved = crate::session::store_caps::resolve_transcript(path).unwrap_or_else(|| path.to_path_buf());
    crate::session::store::flush_transcript_writer();
    if let Ok(bytes) = crate::session::store_caps::read_transcript(&resolved) {
        if has_torn_record(&String::from_utf8_lossy(&bytes)) {
            return None;
        }
    }
    // Through SessionManager like report_of, so a compressed (.zst) transcript decodes here too: reading
    // its bytes as plain UTF-8 lost the status and let replay flip a stored FAIL to the report's PASS.
    let session = SessionManager::open_read_only(path).ok()?;
    let entries = session.entries().ok()?;
    verdict_of_verifier_signals(&verifier_entry_signals(&entries)).map(str::to_owned)
}

/// The `details` key a yield result records the image files its report names under, as path strings.
/// The yield tool writes it when the files exist at yield time, so the record outlives the lane's temporary files.
pub const PICTURES_DETAIL: &str = "pictures";

/// The image files `report` names that exist on disk, a relative name taken under `cwd`.
fn image_files(report: &str, cwd: &Path) -> Vec<PathBuf> {
    report
        .split(|c: char| c.is_whitespace() || "`\"'()[]<>{},;=|".contains(c))
        .map(|word| word.trim_start_matches('*').trim_end_matches(['.', ':', '!', '?', '*']))
        .filter(|word| {
            Path::new(word)
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| {
                    ["png", "jpg", "jpeg", "gif", "webp"]
                        .iter()
                        .any(|image| extension.eq_ignore_ascii_case(image))
                })
        })
        .map(|word| cwd.join(word))
        .filter(|file| file.is_file())
        .collect()
}

/// The image files the arguments of a yield name that exist on disk, under `cwd`: the same report text
/// `verifier_report_text` reads from a yield call.
pub fn yield_report_images(
    arguments: &serde_json::Map<String, serde_json::Value>,
    cwd: &Path,
) -> Vec<PathBuf> {
    arguments_report_text(arguments).map_or_else(Vec::new, |report| image_files(&report, cwd))
}

/// The image files the verifier at `path` names: those its report names that exist on disk, else, when
/// none exist there (the lane's temporary files are gone, or another machine holds the transcript), the
/// paths its newest yield recorded under `PICTURES_DETAIL` at yield time. Empty when the transcript cannot be
/// read or names none.
pub fn verifier_report_images(path: &Path, cwd: &Path) -> Vec<PathBuf> {
    let Ok(session) = SessionManager::open_read_only(path) else {
        return Vec::new();
    };
    let Ok(entries) = session.entries() else {
        return Vec::new();
    };
    let on_disk = verifier_report_text(&entries)
        .map_or_else(Vec::new, |report| image_files(&report, cwd));
    if !on_disk.is_empty() {
        return on_disk;
    }
    recorded_pictures(&entries)
}

/// Every `bash` command the transcript at `path` records as finished, with its exit status and the Unix millisecond of
/// the record that gave it, in the order they finished: the call's `command` argument and the `exitCode` of the
/// recorded result, never anything the verifier wrote. A command moved to a background job takes its status from the
/// job's later `jobs` result or `background-job` notice. A run with no recorded status (aborted, timed out, still
/// running) is left out. Empty when the transcript cannot be read.
pub fn verifier_bash_runs(path: &Path) -> Vec<(String, i64, u64)> {
    crate::session::store::flush_transcript_writer();
    let Ok(session) = SessionManager::open_read_only(path) else {
        return Vec::new();
    };
    let Ok(entries) = session.entries() else {
        return Vec::new();
    };
    bash_runs(entries.iter().filter_map(|entry| match &**entry {
        SessionEntry::Message(message) => Some(&message.message),
        _ => None,
    }))
}

/// `verifier_bash_runs` over the transcript's messages, oldest first.
fn bash_runs<'a>(messages: impl Iterator<Item = &'a Message>) -> Vec<(String, i64, u64)> {
    let mut calls: HashMap<&str, &str> = HashMap::new();
    let mut jobs: HashMap<&str, &str> = HashMap::new();
    let mut runs = Vec::new();
    for message in messages {
        match message {
            Message::Assistant(reply) => {
                for block in &reply.content {
                    if let AssistantContent::ToolCall(call) = block
                        && call.name == "bash"
                        && let Some(command) = call.arguments.get("command").and_then(|value| value.as_str())
                    {
                        calls.insert(&call.id, command);
                    }
                }
            }
            Message::ToolResult(result) if result.tool_name == "bash" => {
                let Some(command) = calls.remove(result.tool_call_id.as_str()) else {
                    continue;
                };
                if let Some(code) = exit_code(result) {
                    runs.push((command.to_owned(), code, result.timestamp));
                } else if let Some(job) = detail(result, "jobId").and_then(|id| id.as_str()) {
                    jobs.insert(job, command);
                }
            }
            Message::ToolResult(result) if result.tool_name == "jobs" => {
                if let Some(code) = exit_code(result)
                    && let Some(job) = detail(result, "jobId").and_then(|id| id.as_str())
                    && let Some(command) = jobs.remove(job)
                {
                    runs.push((command.to_owned(), code, result.timestamp));
                }
            }
            Message::Custom(notice) if notice.custom_type == "background-job" => {
                let settled = notice.details.as_ref().and_then(|details| details.get("jobs")?.as_array());
                for job in settled.into_iter().flatten() {
                    if job["timedOut"] != true
                        && job["cancelled"] != true
                        && let Some(code) = job["exitCode"].as_i64()
                        && let Some(command) = job["id"].as_str().and_then(|id| jobs.remove(id))
                    {
                        runs.push((command.to_owned(), code, notice.timestamp));
                    }
                }
            }
            _ => {}
        }
    }
    runs
}

fn detail<'a>(result: &'a ToolResultMessage, key: &str) -> Option<&'a serde_json::Value> {
    result.details.as_ref()?.get(key)
}

/// The exit status a result records. A result marked as an error never reads as 0: a timed-out or cancelled job is
/// an error whatever status its process left.
fn exit_code(result: &ToolResultMessage) -> Option<i64> {
    detail(result, "exitCode")
        .and_then(serde_json::Value::as_i64)
        .filter(|code| *code != 0 || !result.is_error)
}

/// The paths the newest yield's successful result recorded under `PICTURES_DETAIL`.
fn recorded_pictures(entries: &[Cow<'_, SessionEntry>]) -> Vec<PathBuf> {
    let Some(call_id) = newest_yield_call_id(entries) else {
        return Vec::new();
    };
    entries
        .iter()
        .rev()
        .find_map(|entry| {
            let SessionEntry::Message(message) = &**entry else {
                return None;
            };
            let Message::ToolResult(result) = &message.message else {
                return None;
            };
            (result.tool_call_id == call_id && !result.is_error).then_some(result)
        })
        .and_then(|result| result.details.as_ref()?.get(PICTURES_DETAIL)?.as_array())
        .map(|paths| {
            paths
                .iter()
                .filter_map(|path| path.as_str())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default()
}

/// The call id of the newest `yield` call among `entries`.
fn newest_yield_call_id(entries: &[Cow<'_, SessionEntry>]) -> Option<String> {
    entries.iter().rev().find_map(|entry| {
        let SessionEntry::Message(message) = &**entry else {
            return None;
        };
        let Message::Assistant(reply) = &message.message else {
            return None;
        };
        reply.content.iter().rev().find_map(|block| match block {
            AssistantContent::ToolCall(call) if call.name == "yield" => Some(call.id.clone()),
            _ => None,
        })
    })
}

/// The text a verifier's report signal is read from: the raw authored text of the newest `yield` call
/// (`yield_argument_text`). `report_in`'s rendered text is not used: it renders `status` as a `VERDICT`
/// line, counting one signal twice. With no yield call, the last assistant text is the report.
fn verifier_report_text(entries: &[Cow<'_, SessionEntry>]) -> Option<String> {
    for entry in entries.iter().rev() {
        let SessionEntry::Message(message) = &**entry else {
            continue;
        };
        let Message::Assistant(reply) = &message.message else {
            continue;
        };
        if reply
            .content
            .iter()
            .any(|block| matches!(block, AssistantContent::ToolCall(call) if call.name == "yield"))
        {
            return yield_argument_text(&reply.content);
        }
    }
    report_in(entries)
}

/// The raw authored text of the newest `yield` call in `content`: top-level `report`/`explanation`, else the
/// `data` envelope's `report`/`explanation`/`details`. Its `status` is never rendered in, so one signal is not
/// counted twice. `None` when the call carries none of those texts.
fn yield_argument_text(content: &[AssistantContent]) -> Option<String> {
    let call = content.iter().rev().find_map(|block| match block {
        AssistantContent::ToolCall(call) if call.name == "yield" => Some(call),
        _ => None,
    })?;
    arguments_report_text(&call.arguments)
}

/// The report text of a yield's `arguments`: top-level `report`/`explanation`, else the `data` envelope's
/// `report`/`explanation`/`details`. `None` when neither carries one.
fn arguments_report_text(arguments: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let authored = |arguments: &serde_json::Map<String, serde_json::Value>, keys: &[&str]| {
        keys.iter().find_map(|key| {
            arguments
                .get(*key)?
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        })
    };
    if let Some(text) = authored(arguments, &["report", "explanation"]) {
        return Some(text);
    }
    let envelope = match arguments.get("data") {
        Some(serde_json::Value::String(text)) => {
            serde_json::from_str::<serde_json::Value>(text).ok()
        }
        Some(inner @ serde_json::Value::Object(_)) => Some(inner.clone()),
        _ => None,
    }
    .filter(serde_json::Value::is_object)?;
    authored(envelope.as_object()?, &["report", "explanation", "details"])
}
