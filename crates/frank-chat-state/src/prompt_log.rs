//! The prompt history file: every sent prompt, kept across runs so Up and the history search reach
//! earlier sessions' prompts. One file in the agent directory holds every project's prompts, as
//! oh-my-pi's history database (`packages/coding-agent/src/session/history-storage.ts`) and
//! jcode's `prompt_history.rs` do, and each line is one JSON string, as jcode's is.
//!
//! A write never waits on the disk: `record` hands the prompt to one writer thread, which appends
//! the line with a single `write` and syncs it before it takes the next. A crash in the middle of
//! an append leaves at most a torn last line. The load skips a line that does not parse, and the
//! next append starts a fresh line first, so one torn line never costs the entry after it.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

pub const FILE: &str = "history.jsonl";

enum Job {
    Append(String),
    Rewrite(Vec<String>),
}

#[derive(Debug)]
pub struct PromptLog {
    jobs: Option<Sender<Job>>,
    failures: Receiver<String>,
    writer: Option<JoinHandle<()>>,
    last: Option<String>,
    max_bytes: usize,
}

impl PromptLog {
    /// Reads the history file and starts its writer. Returns the prompts oldest first, each kept at
    /// its newest place, capped to the newest `limit`. A `limit` of 0 turns the file off: nothing is
    /// read or written and the result is `None`.
    ///
    /// A file with more than twice `limit` lines is rewritten to the kept prompts, by the writer
    /// thread, through a temporary file and a rename, so a crash leaves the old file or the new
    /// one. Another frank appending in the same moment can lose that one line.
    pub fn open(path: &Path, limit: usize, max_bytes: usize) -> (Option<Self>, Vec<String>) {
        if limit == 0 {
            return (None, Vec::new());
        }
        let text = fs::read(path)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        let lines = text.lines().count();
        let mut prompts = parse(&text);
        let skip = prompts.len().saturating_sub(limit);
        prompts.drain(..skip);
        let (jobs, queue) = mpsc::channel();
        let (failed, failures) = mpsc::channel();
        if lines > limit.saturating_mul(2) {
            let _ = jobs.send(Job::Rewrite(prompts.clone()));
        }
        let path = path.to_path_buf();
        let writer = thread::spawn(move || run(&path, &queue, &failed));
        let log = Self {
            jobs: Some(jobs),
            failures,
            writer: Some(writer),
            last: prompts.last().cloned(),
            max_bytes,
        };
        (Some(log), prompts)
    }

    /// Queues `prompt` for the file. A blank prompt, one over the size cap, and one equal to the
    /// newest entry are not stored.
    pub fn record(&mut self, prompt: &str) {
        let prompt = prompt.trim();
        if prompt.is_empty() || prompt.len() > self.max_bytes {
            return;
        }
        if self.last.as_deref() == Some(prompt) {
            return;
        }
        self.last = Some(prompt.to_owned());
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(Job::Append(prompt.to_owned()));
        }
    }

    /// The first write failure since the last call, so the chat can tell the user once per outage.
    pub fn failure(&self) -> Option<String> {
        let first = self.failures.try_recv().ok()?;
        while self.failures.try_recv().is_ok() {}
        Some(first)
    }
}

impl Drop for PromptLog {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

/// The prompts of `text`, oldest first, each kept at its newest place. A line that is not a JSON
/// string, such as a torn last line, is skipped, and so is a blank prompt.
fn parse(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut newest_first: Vec<String> = text
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<String>(line).ok())
        .filter(|prompt| !prompt.trim().is_empty())
        .filter(|prompt| seen.insert(prompt.clone()))
        .collect();
    newest_first.reverse();
    newest_first
}

fn run(path: &Path, queue: &Receiver<Job>, failed: &Sender<String>) {
    for job in queue {
        let done = match job {
            Job::Append(prompt) => append(path, &prompt),
            Job::Rewrite(prompts) => rewrite(path, &prompts),
        };
        if let Err(error) = done {
            let _ = failed.send(format!(
                "Prompt history could not be saved to {}: {error}",
                path.display()
            ));
        }
    }
}

fn append(path: &Path, prompt: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)?;
    let mut line = String::new();
    if !ends_a_line(&mut file)? {
        line.push('\n');
    }
    line.push_str(&serde_json::to_string(prompt).map_err(io::Error::other)?);
    line.push('\n');
    file.write_all(line.as_bytes())?;
    file.sync_data()
}

/// Whether the file is empty or ends in a newline, so the next entry starts a line of its own.
fn ends_a_line(file: &mut File) -> io::Result<bool> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(true);
    }
    file.seek(SeekFrom::Start(len - 1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    Ok(last[0] == b'\n')
}

fn rewrite(path: &Path, prompts: &[String]) -> io::Result<()> {
    let mut text = String::new();
    for prompt in prompts {
        text.push_str(&serde_json::to_string(prompt).map_err(io::Error::other)?);
        text.push('\n');
    }
    let mut staged: PathBuf = path.to_path_buf();
    staged.as_mut_os_string().push(".tmp");
    let mut file = File::create(&staged)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&staged, path)?;
    if let Some(dir) = path.parent()
        && let Ok(dir) = File::open(dir)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}
