use std::fmt::{self, Display};
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelKey {
    pub provider: String,
    pub model: String,
}

/// The text a `ModelKey` could not be parsed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseModelKeyError(pub String);

impl Display for ModelKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)
    }
}

impl FromStr for ModelKey {
    type Err = ParseModelKeyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let Some((provider, model)) = s.split_once('/') else {
            return Err(ParseModelKeyError(s.to_string()));
        };
        let (provider, model) = (provider.trim(), model.trim());
        if provider.is_empty() || model.is_empty() {
            return Err(ParseModelKeyError(s.to_string()));
        }
        Ok(Self {
            provider: provider.to_string(),
            model: model.to_string(),
        })
    }
}

impl Display for ParseModelKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not a provider/model key: {}", self.0)
    }
}

impl std::error::Error for ParseModelKeyError {}
