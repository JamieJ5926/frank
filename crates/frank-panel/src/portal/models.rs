//! The models part of the setup page: which model each job uses, and changing one.

use std::sync::{Mutex, PoisonError};

use serde_json::{Value, json};

use super::settings_page::config;
use super::{Ask, Portal, Refusal, Reply, Say, Tab};
use crate::tabs::portal::models::{Job, MAIN_CHAT, jobs, models};

pub const TAB: Tab = Tab {
    name: "models",
    read: Some(read),
    acts: &[("setModel", act_set_model)],
    rows: None,
    line: None,
    find: None,
    start: None,
};

/// One change at a time, so the answer reads back its own write.
static WRITING: Mutex<()> = Mutex::new(());

/// `GET /api/models`: `{jobs: […], models: [{id, why}]}`; a model with a `why` can't be chosen.
fn read(portal: &Portal, _ask: &Ask<'_>) -> Result<Reply, Refusal> {
    let jobs: Vec<Value> = all_jobs(portal)?.iter().map(job_json).collect();
    let models: Vec<Value> = models(&portal.agent_dir)
        .map_err(unreadable)?
        .into_iter()
        .map(|model| json!({ "id": model.id, "why": model.why }))
        .collect();
    Ok(Reply::Json(json!({ "jobs": jobs, "models": models })))
}

/// `setModel` {role, model}: writes `modelRoles.<role>` the way `frank config set` does, and
/// answers with the job as it is read back.
fn act_set_model(portal: &Portal, say: &Say<'_>) -> Result<Value, Refusal> {
    let text = |key: &str| {
        say.body
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| Refusal::Bad(format!("The request names no {key}.")))
    };
    let (role, model) = (text("role")?, text("model")?);
    let _one = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    // `frank config set` takes any row name, so an unknown job is refused here, in the words
    // `frank role show` uses.
    match all_jobs(portal)?.into_iter().find(|job| job.role == role) {
        None => return Err(Refusal::Bad(format!("unknown role: {role}"))),
        Some(Job {
            fixed: Some(why), ..
        }) => return Err(Refusal::Bad(why)),
        Some(_) => {}
    }
    config(portal, &["set", "--", &format!("modelRoles.{role}"), model])?;
    portal.changes.touch("models");
    let job = all_jobs(portal)?
        .into_iter()
        .find(|job| job.role == role)
        .ok_or_else(|| Refusal::Down("Frank could not read that job back.".to_owned()))?;
    Ok(json!({ "job": job_json(&job) }))
}

fn all_jobs(portal: &Portal) -> Result<Vec<Job>, Refusal> {
    jobs(&portal.agent_dir).map_err(unreadable)
}

fn unreadable(error: anyhow::Error) -> Refusal {
    Refusal::Down(format!(
        "Frank could not read its model settings: {error:#}"
    ))
}

fn job_json(job: &Job) -> Value {
    json!({
        "role": job.role,
        "name": job.name,
        "what": job.what,
        "model": job.model,
        "modelDefault": job.model_default,
        "thinking": job.thinking,
        "thinkingDefault": job.thinking_default,
        "fallback": job.fallback,
        "also": job.also,
        "spare": job.spare,
        "fixed": job.fixed,
        "mainChat": job.role == MAIN_CHAT,
    })
}
