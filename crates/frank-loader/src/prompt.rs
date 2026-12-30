//! The prompt's inputs and the context-budget plan: how a byte cap chooses which instruction files a
//! run keeps. Assembly (`build`) and the embedded asset text stay in frank-runtime. The loader never
//! renders the `project_context` section itself: callers pass a `measure` closure that returns its
//! rendered length. Source: moved from the old prompt.rs (pi resource-loader.ts budget
//! behaviour, 746d995).

use std::collections::HashMap;
use std::path::Path;

use crate::context::ContextFile;
use crate::rules::RuleFile;
use crate::skills::Skill;

/// The custom prompt text that stands in for the preamble. A literal (`--system-prompt`, `SYSTEM.md`)
/// also replaces the tools and rules blocks. A rendered template keeps them: its tools block follows
/// unless the rendered template already holds the tool list, and its rules block always follows.
pub enum CustomPrompt {
    Literal(String),
    /// `places_tools` is true when the rendered template already holds the tool list.
    Template {
        text: String,
        places_tools: bool,
    },
}

impl CustomPrompt {
    pub fn text(&self) -> &str {
        match self {
            Self::Literal(text) | Self::Template { text, .. } => text,
        }
    }
}

pub struct PromptInput<'a> {
    pub cwd: &'a Path,
    pub selected_tools: &'a [&'a str],
    /// The run delegates: its delegation level is above `off`. The `delegation` block is kept only then.
    pub delegates: bool,
    /// The tools that carry no schema in the request, so the prompt marks them `(device)`.
    pub device_tools: &'a [&'a str],
    pub tool_snippets: &'a HashMap<&'a str, &'a str>,
    pub prompt_guidelines: &'a [&'a str],
    /// The pages to embed, or `None` to leave the docs block out entirely.
    pub doc_pages: Option<&'a [&'a str]>,
    pub append_system_prompt: Option<&'a str>,
    pub custom_prompt: Option<&'a CustomPrompt>,
    pub context_files: &'a [ContextFile],
    pub context_max_bytes: usize,
    pub skills: &'a [Skill],
    /// `skillDescriptionChars`: the longest description the skills index prints per skill.
    pub skill_description_chars: usize,
    /// Every loaded playbook's file, so the prompt indexes each one by path; empty leaves the block
    /// out.
    pub playbook_files: &'a [std::path::PathBuf],
    /// The rule files the run loaded: an always-apply rule is a `generic_rules` index line, any
    /// other a `role_rules` line, and the body is read with `rule://<name>`.
    pub rules: &'a [RuleFile],
    /// The Memory Guidance block, from the memory store. Empty leaves the section out.
    pub memory: Option<&'a str>,
    /// The loaded seats a run offers, by name: the delegation text names only these agent types.
    pub offered_agents: &'a [String],
}

/// The instruction files a byte budget leaves, most specific last, plus the line naming what it cut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextPlan {
    pub files: Vec<ContextFile>,
    pub marker: Option<String>,
}

/// Fits the instruction files into `max_bytes` of section text. Over budget the least specific
/// files are dropped first, then the most specific one is cut at a character boundary.
pub fn plan_context(
    files: &[ContextFile],
    max_bytes: usize,
    measure: impl Fn(&[ContextFile], Option<&str>) -> usize,
) -> ContextPlan {
    if max_bytes == 0 || measure(files, None) <= max_bytes {
        return ContextPlan {
            files: files.to_vec(),
            marker: None,
        };
    }
    let fits = |kept: &[ContextFile], marker: &str| measure(kept, Some(marker)) <= max_bytes;
    for start in 1..files.len() {
        let marker = budget_marker(max_bytes, &files[..start], None);
        if fits(&files[start..], &marker) {
            return ContextPlan {
                files: files[start..].to_vec(),
                marker: Some(marker),
            };
        }
    }
    let Some((last, earlier)) = files.split_last() else {
        return ContextPlan {
            files: Vec::new(),
            marker: None,
        };
    };
    let cut = |content: &str| {
        let kept = [ContextFile {
            path: last.path.clone(),
            content: content.to_owned(),
        }];
        let marker = budget_marker(max_bytes, earlier, Some((last, content.len())));
        fits(&kept, &marker)
    };
    if let Some(content) = longest_fitting_prefix(&last.content, cut) {
        return ContextPlan {
            files: vec![ContextFile {
                path: last.path.clone(),
                content: content.to_owned(),
            }],
            marker: Some(budget_marker(
                max_bytes,
                earlier,
                Some((last, content.len())),
            )),
        };
    }
    let full = budget_marker(max_bytes, earlier, Some((last, 0)));
    let short = format!("Workspace instruction budget {max_bytes} bytes: instructions cut.");
    let marker = [full, short]
        .into_iter()
        .find(|text| measure(&[], Some(text.as_str())) <= max_bytes);
    ContextPlan {
        files: Vec::new(),
        marker,
    }
}

/// A prompt section whose text overran its byte budget, the budget, and the size the section
/// rendered at before the budget cut it. A run trims and carries on; `frank prompt dump` fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetOverflow {
    pub section: &'static str,
    pub budget: usize,
    pub actual: usize,
    /// False when the budget leaves the section out of the prompt instead of trimming it.
    pub trimmed: bool,
}

/// The over-budget section a run had to cut, or `None` when no instruction file was over budget: a
/// cap of 0, or a project with no context file to lose. A template that alone overruns a tiny cap
/// cuts nothing the model was going to get, so it is not an overflow either. `actual` is the
/// section's rendered length before the cut.
pub fn over_budget(
    files: &[ContextFile],
    plan: &ContextPlan,
    max_bytes: usize,
    measure: impl Fn(&[ContextFile], Option<&str>) -> usize,
) -> Option<BudgetOverflow> {
    if files.is_empty() || max_bytes == 0 {
        return None;
    }
    let actual = measure(files, None);
    (actual > max_bytes).then_some(BudgetOverflow {
        section: "project_context",
        budget: max_bytes,
        actual,
        trimmed: !plan.files.is_empty() || plan.marker.is_some(),
    })
}

/// Assumes that if a prefix fits, every shorter prefix fits too.
fn longest_fitting_prefix(text: &str, fits: impl Fn(&str) -> bool) -> Option<&str> {
    let (mut lo, mut hi) = (0, text.len());
    let mut best = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let cut = floor_char_boundary(text, mid);
        if fits(&text[..cut]) {
            best = Some(cut);
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    best.map(|cut| &text[..cut])
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn budget_marker(
    max_bytes: usize,
    omitted: &[ContextFile],
    truncated: Option<(&ContextFile, usize)>,
) -> String {
    let mut parts = Vec::new();
    if !omitted.is_empty() {
        let paths: Vec<String> = omitted
            .iter()
            .map(|file| file.path.display().to_string())
            .collect();
        parts.push(format!("omitted {}", paths.join(", ")));
    }
    if let Some((file, included)) = truncated {
        parts.push(format!(
            "truncated {} from {} to {included} bytes",
            file.path.display(),
            file.content.len()
        ));
    }
    format!(
        "Workspace instruction budget {max_bytes} bytes: {}",
        parts.join("; ")
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub name: &'static str,
    pub text: String,
}
