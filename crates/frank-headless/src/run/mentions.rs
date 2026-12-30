use super::{Attached, assemble_message, chat_mentions};
use frank_fs::path_utils::resolve_read_path;
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

struct FolderListing {
    entries: Vec<String>,
    omitted: usize,
}

/// Lists one folder's direct entries: those git tracks or does not ignore when `dir` is in a git
/// working tree, else every entry `std::fs::read_dir` reports. Directories end in `/`.
fn list_folder(dir: &Path, max: usize) -> std::io::Result<FolderListing> {
    let entries = match git_folder_entries(dir) {
        Some(entries) => entries,
        None => fs_folder_entries(dir)?,
    };
    let total = entries.len();
    Ok(FolderListing {
        entries: entries.into_iter().take(max).collect(),
        omitted: total.saturating_sub(max),
    })
}

fn git_folder_entries(dir: &Path) -> Option<BTreeSet<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            ".",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut entries = BTreeSet::new();
    for raw in output.stdout.split(|byte| *byte == 0) {
        if raw.is_empty() {
            continue;
        }
        let path = String::from_utf8_lossy(raw);
        let mut parts = path.split('/');
        let first = parts.next().unwrap_or("");
        if first.is_empty() {
            continue;
        }
        if parts.next().is_some() {
            entries.insert(format!("{first}/"));
        } else {
            entries.insert(first.to_owned());
        }
    }
    Some(entries)
}

fn fs_folder_entries(dir: &Path) -> std::io::Result<BTreeSet<String>> {
    let mut entries = BTreeSet::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let mut name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir() {
            name.push('/');
        }
        entries.insert(name);
    }
    Ok(entries)
}

/// Attach readable mentions using the same file blocks as print mode, and list each unique
/// `@dir/` folder ahead of them.
pub fn expand_chat_mentions(
    message: &str,
    folder_max: usize,
    read: &frank_settings::tool_tuning::ReadToolSettings,
    limits: frank_runtime::truncate::ToolLimits,
) -> Attached {
    let Ok(cwd) = std::env::current_dir() else {
        return Attached {
            text: message.to_owned(),
            images: Vec::new(),
        };
    };
    let mut files: Vec<String> = Vec::new();
    let mut folders: Vec<String> = Vec::new();
    for mention in chat_mentions(message, &cwd) {
        let list = if mention.folder {
            &mut folders
        } else {
            &mut files
        };
        if !list.contains(&mention.path) {
            list.push(mention.path);
        }
    }
    let assembled = assemble_message(Some(message), &files, None, read, limits).unwrap_or_else(|_| {
        Attached {
            text: message.to_owned(),
            images: Vec::new(),
        }
    });
    if folders.is_empty() {
        return assembled;
    }
    let mut blocks = Vec::new();
    for folder in folders {
        let Ok(path) = resolve_read_path(&folder, &cwd) else {
            return Attached {
                text: message.to_owned(),
                images: Vec::new(),
            };
        };
        let Ok(listing) = list_folder(&path, folder_max) else {
            continue;
        };
        let mut name = path.display().to_string();
        if !name.ends_with('/') {
            name.push('/');
        }
        let mut block = format!("<folder name=\"{name}\">");
        for entry in listing.entries {
            block.push('\n');
            block.push_str(&entry);
        }
        if listing.omitted > 0 {
            block.push_str(&format!(
                "\n({} more entries not shown; chat.folderMentionMaxEntries is {folder_max})",
                listing.omitted
            ));
        }
        block.push_str("\n</folder>");
        blocks.push(block);
    }
    blocks.push(assembled.text);
    Attached {
        text: blocks.join("\n\n"),
        images: assembled.images,
    }
}
