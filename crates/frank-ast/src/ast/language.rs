use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::Path;

use anyhow::{Result, bail};
use ast_grep_core::{
    Language as GrepLanguage, Node as GrepNode,
    matcher::{Pattern, PatternBuilder, PatternError},
    meta_var::MetaVariable,
    tree_sitter::{LanguageExt as GrepLanguageExt, StrDoc, TSLanguage, TSRange},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    JavaScript,
    TypeScript,
    Tsx,
    Python,
    Bash,
    Json,
    Toml,
    Yaml,
}

impl Language {
    pub const ALL: [Language; 9] = [
        Self::Rust,
        Self::JavaScript,
        Self::TypeScript,
        Self::Tsx,
        Self::Python,
        Self::Bash,
        Self::Json,
        Self::Toml,
        Self::Yaml,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::JavaScript => "javascript",
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::Python => "python",
            Self::Bash => "bash",
            Self::Json => "json",
            Self::Toml => "toml",
            Self::Yaml => "yaml",
        }
    }

    pub fn from_name(value: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|language| language.name().eq_ignore_ascii_case(value))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotConfigured {
    asked: String,
    configured: Vec<&'static str>,
}

impl fmt::Display for NotConfigured {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Language not configured: {}. Configured in ast.languages: {}",
            self.asked,
            self.configured.join(", ")
        )
    }
}

impl std::error::Error for NotConfigured {}

#[derive(Debug, Clone)]
pub struct LanguageTable {
    extensions: BTreeMap<String, Language>,
    grammars: BTreeMap<&'static str, Language>,
}

impl LanguageTable {
    pub fn parse(pairs: &BTreeMap<String, String>) -> Result<Self> {
        let mut extensions = BTreeMap::new();
        let mut grammars = BTreeMap::new();
        for (key, value) in pairs {
            let key = key.to_ascii_lowercase();
            let value = value.to_ascii_lowercase();
            let Some(language) = Language::from_name(&value) else {
                let names: Vec<&str> = Language::ALL.iter().map(|l| l.name()).collect();
                bail!(
                    "ast.languages: {key} = \"{value}\" names no grammar. Grammars: {}",
                    names.join(", ")
                );
            };
            grammars.insert(language.name(), language);
            extensions.insert(key, language);
        }
        Ok(Self {
            extensions,
            grammars,
        })
    }

    pub fn for_path(&self, path: &Path) -> Option<Language> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        self.extensions.get(extension.as_str()).copied()
    }

    pub fn resolve(&self, asked: &str) -> Result<Language, NotConfigured> {
        let trimmed = asked.trim();
        let lowered = trimmed.to_ascii_lowercase();
        self.grammars
            .get(lowered.as_str())
            .or_else(|| self.extensions.get(lowered.as_str()))
            .copied()
            .ok_or_else(|| NotConfigured {
                asked: trimmed.to_string(),
                configured: self.grammars.keys().copied().collect(),
            })
    }
}

// Rust and Python use the expando character `µ` because `$` is not a valid
// identifier start in their grammars; the rest accept `$` directly.
macro_rules! impl_grep_lang {
    ($lang:ident, $func:ident) => {
        #[derive(Clone, Copy, Debug)]
        struct $lang;
        impl GrepLanguage for $lang {
            fn kind_to_id(&self, kind: &str) -> u16 {
                self.get_ts_language().id_for_node_kind(kind, true)
            }
            fn field_to_id(&self, field: &str) -> Option<u16> {
                self.get_ts_language()
                    .field_id_for_name(field)
                    .map(|f| f.get())
            }
            fn build_pattern(&self, builder: &PatternBuilder) -> Result<Pattern, PatternError> {
                builder.build(|src| StrDoc::try_new(src, *self))
            }
        }
        impl GrepLanguageExt for $lang {
            fn get_ts_language(&self) -> TSLanguage {
                $func().into()
            }
        }
    };
}
macro_rules! impl_grep_lang_expando {
    ($lang:ident, $func:ident, $char:expr) => {
        #[derive(Clone, Copy, Debug)]
        struct $lang;
        impl GrepLanguage for $lang {
            fn kind_to_id(&self, kind: &str) -> u16 {
                self.get_ts_language().id_for_node_kind(kind, true)
            }
            fn field_to_id(&self, field: &str) -> Option<u16> {
                self.get_ts_language()
                    .field_id_for_name(field)
                    .map(|f| f.get())
            }
            fn expando_char(&self) -> char {
                $char
            }
            fn pre_process_pattern<'q>(&self, query: &'q str) -> Cow<'q, str> {
                grep_pre_process_pattern(self.expando_char(), query)
            }
            fn build_pattern(&self, builder: &PatternBuilder) -> Result<Pattern, PatternError> {
                builder.build(|src| StrDoc::try_new(src, *self))
            }
        }
        impl GrepLanguageExt for $lang {
            fn get_ts_language(&self) -> TSLanguage {
                $func().into()
            }
        }
    };
}
fn grep_pre_process_pattern(expando: char, query: &str) -> Cow<'_, str> {
    let mut ret = Vec::with_capacity(query.len());
    let mut dollar_count = 0;
    for c in query.chars() {
        if c == '$' {
            dollar_count += 1;
            continue;
        }
        let need_replace = matches!(c, 'A'..='Z' | '_') || dollar_count == 3;
        let sigil = if need_replace { expando } else { '$' };
        ret.extend(std::iter::repeat_n(sigil, dollar_count));
        dollar_count = 0;
        ret.push(c);
    }
    let sigil = if dollar_count == 3 { expando } else { '$' };
    ret.extend(std::iter::repeat_n(sigil, dollar_count));
    Cow::Owned(ret.into_iter().collect())
}
fn lang_rust_ts() -> TSLanguage {
    tree_sitter::Language::from(tree_sitter_rust::LANGUAGE)
}
fn lang_javascript_ts() -> TSLanguage {
    tree_sitter::Language::from(tree_sitter_javascript::LANGUAGE)
}
fn lang_typescript_ts() -> TSLanguage {
    tree_sitter::Language::from(tree_sitter_typescript::LANGUAGE_TYPESCRIPT)
}
fn lang_tsx_ts() -> TSLanguage {
    tree_sitter::Language::from(tree_sitter_typescript::LANGUAGE_TSX)
}
fn lang_python_ts() -> TSLanguage {
    tree_sitter::Language::from(tree_sitter_python::LANGUAGE)
}
fn lang_bash_ts() -> TSLanguage {
    tree_sitter::Language::from(tree_sitter_bash::LANGUAGE)
}
fn lang_json_ts() -> TSLanguage {
    tree_sitter::Language::from(tree_sitter_json::LANGUAGE)
}
fn lang_toml_ts() -> TSLanguage {
    tree_sitter::Language::from(tree_sitter_toml_ng::LANGUAGE)
}
fn lang_yaml_ts() -> TSLanguage {
    tree_sitter::Language::from(tree_sitter_yaml::LANGUAGE)
}
impl_grep_lang_expando!(RustGrep, lang_rust_ts, 'µ');
impl_grep_lang_expando!(PythonGrep, lang_python_ts, 'µ');
impl_grep_lang!(JavaScriptGrep, lang_javascript_ts);
impl_grep_lang!(TypeScriptGrep, lang_typescript_ts);
impl_grep_lang!(TsxGrep, lang_tsx_ts);
impl_grep_lang!(BashGrep, lang_bash_ts);
impl_grep_lang!(JsonGrep, lang_json_ts);
impl_grep_lang!(TomlGrep, lang_toml_ts);
impl_grep_lang!(YamlGrep, lang_yaml_ts);
macro_rules! dispatch_grep {
    ($me:expr, $method:ident, $($pname:tt),*) => {
        match *$me {
            Language::Rust => RustGrep.$method($($pname,)*),
            Language::JavaScript => JavaScriptGrep.$method($($pname,)*),
            Language::TypeScript => TypeScriptGrep.$method($($pname,)*),
            Language::Tsx => TsxGrep.$method($($pname,)*),
            Language::Python => PythonGrep.$method($($pname,)*),
            Language::Bash => BashGrep.$method($($pname,)*),
            Language::Json => JsonGrep.$method($($pname,)*),
            Language::Toml => TomlGrep.$method($($pname,)*),
            Language::Yaml => YamlGrep.$method($($pname,)*),
        }
    };
}
impl GrepLanguage for Language {
    fn kind_to_id(&self, kind: &str) -> u16 {
        dispatch_grep!(self, kind_to_id, kind)
    }
    fn field_to_id(&self, field: &str) -> Option<u16> {
        dispatch_grep!(self, field_to_id, field)
    }
    fn meta_var_char(&self) -> char {
        dispatch_grep!(self, meta_var_char,)
    }
    fn expando_char(&self) -> char {
        dispatch_grep!(self, expando_char,)
    }
    fn extract_meta_var(&self, source: &str) -> Option<MetaVariable> {
        dispatch_grep!(self, extract_meta_var, source)
    }
    fn build_pattern(&self, builder: &PatternBuilder) -> Result<Pattern, PatternError> {
        dispatch_grep!(self, build_pattern, builder)
    }
    fn pre_process_pattern<'q>(&self, query: &'q str) -> Cow<'q, str> {
        dispatch_grep!(self, pre_process_pattern, query)
    }
}
impl GrepLanguageExt for Language {
    fn get_ts_language(&self) -> TSLanguage {
        dispatch_grep!(self, get_ts_language,)
    }
    fn injectable_languages(&self) -> Option<&'static [&'static str]> {
        None
    }
    fn extract_injections<L: GrepLanguageExt>(
        &self,
        _root: GrepNode<StrDoc<L>>,
    ) -> HashMap<String, Vec<TSRange>> {
        HashMap::new()
    }
}
