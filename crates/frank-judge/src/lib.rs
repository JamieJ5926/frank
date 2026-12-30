pub mod body_capture;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum Question {
    Noul {
        id: String,
        text: String,
    },
    Choice {
        id: String,
        text: String,
        options: Vec<String>,
    },
    Score {
        id: String,
        text: String,
        criteria: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum Answer {
    Noul {
        id: String,
        p_yes: f32,
    },
    Choice {
        id: String,
        choice: usize,
        probs: Vec<f32>,
        confidence: f32,
    },
    Score {
        id: String,
        value: f32,
        confidence: f32,
    },
}

/// Replaces secrets in the text a judge call sends: the session's masking rules applied to the
/// state and to each question's text before the request is built. `None` sends the text as given.
/// Lives at L0 so an L3 caller can hand a mask to an L1 backend without depending on it.
pub type Mask = std::sync::Arc<dyn Fn(&str) -> String + Send + Sync>;

pub trait Judge: Send + Sync {
    fn judge(&self, state: &str, questions: &[Question]) -> anyhow::Result<Vec<Answer>>;
}
