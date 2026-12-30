use std::collections::HashMap;

use anyhow::{Result, anyhow};
use ast_grep_core::{
    AstGrep, MatchStrictness,
    matcher::{KindMatcher, Pattern, PatternNode},
    meta_var::MetaVariable,
    tree_sitter::{LanguageExt, StrDoc},
};

use super::language::Language;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AstMatch {
    pub line: usize,
    pub column: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    Pattern(String),
    Syntax(String),
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pattern(message) | Self::Syntax(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SourceError {}

pub struct Search {
    pattern: String,
    compiled: HashMap<Language, Vec<Pattern>>,
}

impl Search {
    pub fn new(pattern: &str) -> Result<Self, SourceError> {
        if pattern.is_empty() {
            return Err(SourceError::Pattern(
                "pattern must not be empty".to_string(),
            ));
        }
        Ok(Self {
            pattern: pattern.to_string(),
            compiled: HashMap::new(),
        })
    }

    pub fn compile(&mut self, lang: Language) -> Result<(), SourceError> {
        if !self.compiled.contains_key(&lang) {
            let patterns = compile_search_patterns(&self.pattern, lang)
                .map_err(|err| SourceError::Pattern(err.to_string()))?;
            self.compiled.insert(lang, patterns);
        }
        Ok(())
    }

    pub fn search_source(
        &mut self,
        source: &str,
        lang: Language,
    ) -> Result<Vec<AstMatch>, SourceError> {
        self.compile(lang)?;
        if source.is_empty() {
            return Ok(Vec::new());
        }
        let ast: AstGrep<StrDoc<Language>> = AstGrep::<StrDoc<Language>>::try_new(source, lang)
            .map_err(|_| {
                SourceError::Syntax(format!(
                    "Cannot search: failed to parse {} source",
                    lang.name()
                ))
            })?;
        if ast.root().get_inner_node().has_error() {
            return Err(SourceError::Syntax(format!(
                "Cannot search: {} source has syntax errors",
                lang.name()
            )));
        }
        Ok(collect_matches(&ast, &self.compiled[&lang]))
    }
}

/// ast-grep-core debug-asserts when a root node is a multi-variable, so a bare
/// anonymous ellipsis is rejected here instead of aborting on first use.
fn compile_pattern(pattern: &str, lang: Language) -> Result<Pattern> {
    // The TOML grammar hides string content from the tree, so any string would match any other,
    // and `$NAME` is not a TOML value, so it never matches one.
    if lang == Language::Toml && pattern.contains(['"', '\'', '$']) {
        return Err(anyhow!(
            "Invalid pattern '{pattern}': a TOML pattern cannot hold a string or a $ metavariable; \
             use grep to search or edit to change the text"
        ));
    }
    let mut compiled =
        Pattern::try_new(pattern, lang).map_err(|err| anyhow!("Invalid pattern: {err}"))?;
    if is_bare_anonymous_ellipsis(&compiled) {
        return Err(anyhow!(
            "Invalid pattern '{pattern}': a bare anonymous ellipsis cannot match; bind it \
             ($$$ARGS) or place it inside a larger pattern"
        ));
    }
    compiled.strictness = MatchStrictness::Smart;
    Ok(compiled)
}

fn is_bare_anonymous_ellipsis(pattern: &Pattern) -> bool {
    matches!(
        &pattern.node,
        PatternNode::MetaVar {
            meta_var: MetaVariable::Multiple
        }
    )
}

pub fn compile_search_patterns(pattern: &str, language: Language) -> Result<Vec<Pattern>> {
    let mut compiled = vec![compile_pattern(pattern, language)?];
    if language == Language::Rust {
        let trimmed = pattern.trim_end();
        if let Some(contextual) = compile_rust_contextual_pattern(trimmed) {
            compiled.push(contextual);
        }
    }
    Ok(compiled)
}

fn compile_rust_contextual_pattern(pattern: &str) -> Option<Pattern> {
    let language = Language::Rust;
    let context = format!("fn __rwp_wrapper() {{ {pattern}; }}");
    let ast = language.ast_grep(&context);
    let selector = ast
        .root()
        .find(KindMatcher::new("expression_statement", language))?;
    if selector.text() != format!("{pattern};").as_str() {
        return None;
    }
    let compiled = Pattern::contextual(pattern, selector.kind().as_ref(), language).ok()?;
    (!is_bare_anonymous_ellipsis(&compiled)).then_some(compiled)
}

fn collect_matches(ast: &AstGrep<StrDoc<Language>>, patterns: &[Pattern]) -> Vec<AstMatch> {
    let mut found: Vec<((usize, usize), AstMatch)> = Vec::new();
    for pattern in patterns {
        for matched in ast.root().find_all(pattern.clone()) {
            let start = matched.start_pos();
            let range = matched.range();
            let text = matched.text().replace(['\r', '\n'], " ");
            found.push((
                (range.start, range.end),
                AstMatch {
                    line: start.line() + 1,
                    column: start.column(matched.get_node()) + 1,
                    text: text.trim().to_string(),
                },
            ));
        }
    }
    found.sort_by_key(|(span, _)| *span);
    found.dedup_by_key(|(span, _)| *span);
    found.into_iter().map(|(_, found)| found).collect()
}

