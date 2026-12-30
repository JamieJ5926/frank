//! The home page: the questions that need him, the projects with what each is doing, the things
//! to try, and the allowance.

use frank_rpc::panel::wire::PanelState;
use serde::Serialize;

use super::shape::{self, Project};
use super::{Ask, Portal, Refusal, Reply, TABS, Tab, calls, costs, plan, research, today};

pub const TAB: Tab = Tab {
    name: "home",
    read: Some(read),
    acts: &[],
    rows: Some(rows),
    line: None,
    find: None,
    start: Some(today::start),
};

pub const PROJECTS: Tab = Tab {
    name: "projects",
    read: Some(read_projects),
    acts: &[],
    rows: None,
    line: None,
    find: None,
    start: None,
};

/// A project as the home table shows it: its fields, what it got done today, the next step of its plan and its one
/// line about.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Line<'a> {
    #[serde(flatten)]
    project: &'a Project,
    done_today: String,
    next: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    about: Option<String>,
    /// The plan steps that wait for him: Home's Decisions in plans block.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    decisions: Vec<plan::Decision>,
    #[serde(skip_serializing_if = "Option::is_none")]
    paid_today_nano: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    list_today_nano: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    paid_week_nano: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    list_week_nano: Option<i64>,
}

fn read(portal: &Portal, ask: &Ask) -> Result<Reply, Refusal> {
    let since = ask.query.get("since").and_then(|s| s.parse::<u64>().ok());
    let projects = shape::projects(portal);
    let mut open = calls::open(portal);
    for call in &mut open {
        calls::shown_call(call);
    }
    let mut answers = since.map_or_else(Vec::new, |at| calls::answered_since(portal, at));
    for call in &mut answers {
        calls::shown_call(call);
    }
    let done = today::labels(portal, &projects);
    let notes = research::abouts(portal);
    let lines: Vec<Line<'_>> = projects
        .iter()
        .zip(done)
        .map(|(project, done_today)| {
            let paid = costs::paid_week_parts(&project.key);
            Line {
                project,
                done_today,
                next: plan::next(portal, project),
                about: notes.get(&project.key).cloned(),
                decisions: plan::decisions(portal, project),
                paid_today_nano: paid.map(|p| p.0),
                list_today_nano: paid.map(|p| p.1),
                paid_week_nano: paid.map(|p| p.2),
                list_week_nano: paid.map(|p| p.3),
            }
        })
        .collect();
    let tries = super::tries::home(portal);
    let working: u64 = projects.iter().map(|project| project.running).sum();
    // The live asks every loaded root chat carries, newest first, split by whether they need the user:
    // only a waiting ask (its question is in the inbox) belongs under NEEDS YOU; asks Frank is still
    // working on (open or paused) stay in sight in their own section, with their chat and counts.
    let live = portal
        .feed
        .now()
        .and_then(|state| state.asks.clone())
        .unwrap_or_default();
    let waiting: Vec<serde_json::Value> = live
        .iter()
        .rev()
        .filter(|ask| ask.phase == "waiting")
        .map(|ask| {
            serde_json::json!({
                "id": ask.id,
                "text": ask.text,
                "phase": ask.phase,
                "timesAsked": ask.times_asked,
                "note": ask.note,
                "chat": ask.chat,
            })
        })
        .collect();
    let working_asks: Vec<serde_json::Value> = live
        .iter()
        .rev()
        .filter(|ask| ask.phase != "waiting")
        .map(|ask| {
            serde_json::json!({
                "id": ask.id,
                "text": ask.text,
                "phase": ask.phase,
                "timesAsked": ask.times_asked,
                "note": ask.note,
                "chat": ask.chat,
            })
        })
        .collect();
    Ok(Reply::Json(serde_json::json!({
        "calls": open,
        "projects": lines,
        "tries": tries,
        "working": working,
        "answers": answers,
        "asks": waiting,
        "workingAsks": working_asks,
    })))
}

fn rows(portal: &Portal, _state: &PanelState) -> Vec<(String, serde_json::Value)> {
    let projects = shape::projects(portal);
    let done = today::labels(portal, &projects);
    let notes = research::abouts(portal);
    projects
        .iter()
        .zip(done)
        .map(|(project, done_today)| {
            let paid = costs::paid_week_parts(&project.key);
            let line = Line {
                project,
                done_today,
                next: plan::next(portal, project),
                about: notes.get(&project.key).cloned(),
                decisions: plan::decisions(portal, project),
                paid_today_nano: paid.map(|p| p.0),
                list_today_nano: paid.map(|p| p.1),
                paid_week_nano: paid.map(|p| p.2),
                list_week_nano: paid.map(|p| p.3),
            };
            (format!("project:{}", project.key), serde_json::json!(line))
        })
        .collect()
}

fn read_projects(portal: &Portal, ask: &Ask) -> Result<Reply, Refusal> {
    let projects = shape::projects(portal);
    let with_paid = |project: &Project| {
        let mut value = serde_json::json!(project);
        if let Some(paid) = costs::paid_today(&project.key) {
            value["paidTodayNano"] = serde_json::json!(paid);
        }
        value
    };
    let Some(key) = ask.project else {
        return Ok(Reply::Json(serde_json::Value::Array(
            projects.iter().map(with_paid).collect(),
        )));
    };
    let Some(project) = projects.iter().find(|project| project.key == key) else {
        return Err(Refusal::Missing("There is no such project.".to_owned()));
    };
    let lines: std::collections::BTreeMap<&str, String> = TABS
        .iter()
        .filter_map(|tab| {
            let line = tab.line?;
            let answer = line(portal, project);
            (!answer.is_empty()).then_some((tab.name, answer))
        })
        .collect();
    Ok(Reply::Json(serde_json::json!({
        "project": with_paid(project),
        "lines": lines,
    })))
}
