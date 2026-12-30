//! Source: donor repo crates/frank_ast/src/ops.rs at b134a9536, lines 123-163
//! (rewrite_source), 182-196 (reject_syntax_errors), 198-223 (apply_edits), 34-38 (SourceEdit).

use anyhow::{Result, anyhow};
use ast_grep_core::tree_sitter::LanguageExt;

use super::parse_tree;
use frank_ast::ast::language::Language;
use frank_ast::ast::ops::compile_search_patterns;

struct SourceEdit {
    start_byte: usize,
    end_byte: usize,
    replacement: String,
}

/// Applies `rules` in order, each to the output of the previous one.
/// Returns the rewritten source and the number of edits made.
pub(crate) fn rewrite_source(
    source: &str,
    lang: Language,
    rules: &[(String, String)],
) -> Result<(String, u32)> {
    let tree = parse_tree(source, lang).map_err(|err| anyhow!("Cannot rewrite: {err}"))?;
    if tree.root_node().has_error() {
        return Err(anyhow!(
            "Cannot rewrite: {} source has syntax errors",
            lang.name()
        ));
    }

    let mut current = source.to_owned();
    let mut replacements = 0_u32;
    for (pattern_src, replacement) in rules {
        let patterns = compile_search_patterns(pattern_src, lang)
            .map_err(|err| anyhow!("Invalid rewrite pattern '{pattern_src}': {err}"))?;
        for pattern in &patterns {
            let ast = lang.ast_grep(&current);
            let edits = ast
                .root()
                .replace_all(pattern.clone(), replacement.as_str());
            if edits.is_empty() {
                continue;
            }
            replacements = replacements.saturating_add(edits.len() as u32);
            let converted: Vec<SourceEdit> = edits
                .iter()
                .map(|edit| SourceEdit {
                    start_byte: edit.position,
                    end_byte: edit.position.saturating_add(edit.deleted_length),
                    replacement: String::from_utf8_lossy(&edit.inserted_text).into_owned(),
                })
                .collect();
            current = apply_edits(&current, converted)?;
        }
    }
    Ok((current, replacements))
}

fn apply_edits(content: &str, mut edits: Vec<SourceEdit>) -> Result<String> {
    edits.sort_by_key(|edit| (edit.start_byte, edit.end_byte));
    let mut previous_end = 0_usize;
    for edit in &edits {
        if edit.start_byte > edit.end_byte
            || edit.end_byte > content.len()
            || !content.is_char_boundary(edit.start_byte)
            || !content.is_char_boundary(edit.end_byte)
        {
            return Err(anyhow!("Computed edit range is out of bounds"));
        }
        if edit.start_byte < previous_end {
            return Err(anyhow!(
                "Overlapping replacements detected; refine pattern to avoid ambiguous edits"
            ));
        }
        previous_end = edit.end_byte;
    }

    let mut output = content.to_owned();
    for edit in edits.iter().rev() {
        output.replace_range(edit.start_byte..edit.end_byte, &edit.replacement);
    }
    Ok(output)
}
