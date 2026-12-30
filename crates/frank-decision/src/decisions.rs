//! The Vercel gateway `/decisions` shape: request body and reply parsing. An endpoint whose path ends
//! in `/decisions` takes this shape; any other endpoint takes the TypeSafe shape in `lib.rs`.

use super::{
    DecisionError, DecisionRequest, parse_answers_map, probability_field, question_id,
    questions_to_api_map, string_field,
};
use frank_judge::{Answer, Question};
use serde_json::Value;

/// True when `endpoint` is a gateway `/decisions` route.
pub(crate) fn is_decisions_endpoint(endpoint: &str) -> bool {
    endpoint.trim_end_matches('/').ends_with("/decisions")
}

/// The request body for `request.endpoint`: the `/decisions` shape when the endpoint is one, else the
/// TypeSafe shape.
pub(crate) fn wire_body(request: &DecisionRequest) -> Result<Value, DecisionError> {
    if is_decisions_endpoint(&request.endpoint) {
        decisions_wire_body(request)
    } else {
        Ok(serde_json::json!({
            "model": request.model,
            "state": request.state,
            "questions": questions_to_api_map(&request.questions),
        }))
    }
}

/// Reads a reply in the shape `endpoint` takes.
pub(crate) fn parse_answers(
    endpoint: &str,
    questions: &[Question],
    raw: &Value,
) -> Result<Vec<Answer>, DecisionError> {
    if is_decisions_endpoint(endpoint) {
        parse_decisions_answers(questions, raw)
    } else {
        parse_answers_map(questions, raw)
    }
}

/// The `/decisions` body: `model`, `input` and one choice question per judge question. A yes/no
/// question offers `yes` and `no`; a choice question offers its options.
fn decisions_wire_body(request: &DecisionRequest) -> Result<Value, DecisionError> {
    let questions = request
        .questions
        .iter()
        .map(|q| match q {
            Question::Noul { id, text } => Ok(serde_json::json!({
                "name": id,
                "type": "choice",
                "instructions": format!("{text} Answer yes or no."),
                "choices": [{"value": "yes"}, {"value": "no"}],
            })),
            Question::Choice { id, text, options } => Ok(serde_json::json!({
                "name": id,
                "type": "choice",
                "instructions": text,
                "choices": options.iter().map(|o| serde_json::json!({"value": o})).collect::<Vec<_>>(),
            })),
            Question::Score { .. } => Err(DecisionError::UnsupportedQuestion),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(serde_json::json!({
        "model": request.model,
        "input": request.state,
        "questions": questions,
    }))
}

fn decisions_probability(body: &Value, option: &str) -> Result<f32, DecisionError> {
    body.get("probabilities")
        .and_then(Value::as_array)
        .ok_or(DecisionError::Malformed)?
        .iter()
        .find(|p| p.get("value").and_then(Value::as_str) == Some(option))
        .and_then(|p| p.get("probability"))
        .and_then(Value::as_f64)
        .map(|v| v as f32)
        .filter(|v| (0.0..=1.0).contains(v))
        .ok_or(DecisionError::Malformed)
}

/// Reads a `/decisions` reply: `answers` is a list, matched to the questions by `name`.
fn parse_decisions_answers(questions: &[Question], raw: &Value) -> Result<Vec<Answer>, DecisionError> {
    let answers = raw
        .get("answers")
        .and_then(Value::as_array)
        .ok_or(DecisionError::Malformed)?;
    questions
        .iter()
        .map(|q| {
            let id = question_id(q);
            let body = answers
                .iter()
                .find(|a| a.get("name").and_then(Value::as_str) == Some(id))
                .ok_or_else(|| DecisionError::MissingId(id.to_string()))?;
            match q {
                Question::Noul { .. } => Ok(Answer::Noul {
                    id: id.to_string(),
                    p_yes: decisions_probability(body, "yes")?,
                }),
                Question::Choice { options, .. } => {
                    let choice_name = string_field(body, "choice")?;
                    let choice = options
                        .iter()
                        .position(|option| option == choice_name)
                        .ok_or(DecisionError::Malformed)?;
                    let probs = options
                        .iter()
                        .map(|option| decisions_probability(body, option))
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok(Answer::Choice {
                        id: id.to_string(),
                        choice,
                        probs,
                        confidence: probability_field(body, "confidence")?,
                    })
                }
                Question::Score { .. } => Err(DecisionError::UnsupportedQuestion),
            }
        })
        .collect()
}
