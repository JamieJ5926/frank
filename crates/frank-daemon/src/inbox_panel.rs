//! The inbox lines of the panel document, and the unit reports joined into them: one item per unit, keyed by the
//! unit's lane, with its report, review, verifier verdict, gate result, landing and failure. The parts come from
//! records the daemon already holds: the lane roster, the reviewer and verifier transcripts, the gate step file and
//! the landings the fleet section lists.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use chrono::{Local, NaiveDateTime};
use frank_archive::claim_check::{landing_sha, parse_ready_line};
use frank_archive::session_archive::transcript_head;
use frank_panel_wire::{
    InboxFrom, InboxLine, InboxLineState, InboxView, Landing, LaneInfo, MailView, UnitReport, UnitResult, UnitVerdict,
    person_blocked,
};
use frank_session::session::lane_report::{report_of, reviewer_verdict_line_at, verdict_word, verifier_verdict_word};
use frank_settings::Settings;
use frank_settings::lanes::LanesSettings;
use frank_settings::panel::PanelSettings;
use frank_types::LaneState;
use frank_types::inbox::{AttachmentKind, InboxItem, InboxKind, InboxState, NewItem, Source};

/// The key of the item a lane's BLOCKED report posts, before the lane id.
pub(super) const BLOCKED_KEY: &str = "lane-blocked:";
/// The key of the item a lane's refused or unconfirmed landing posts, before the lane id.
pub(super) const REFUSED_KEY: &str = "lane-landing-refused:";
/// The id of an item built from the roster and not stored, before the lane id.
const UNIT_ID: &str = "unit:";

/// The most transcripts one panel document reads. The rest are read by the next documents, so a daemon that just
/// started does not hold its first one back.
const READS_PER_DOCUMENT: usize = 8;

/// The gate steps that are not the gate's own: the build slot's timings, the lander's load rows and the trunk's
/// test runs.
const OTHER_STEPS: [&str; 6] = ["slot-seed", "slot-remote", "slot-copy", "slot-tail", "load", "master-tests"];

/// The label the spawn gave the lane `id`, when that lane is listed and has one.
pub(super) fn lane_label(lanes: &[LaneInfo], id: &str) -> Option<String> {
    lanes
        .iter()
        .find(|lane| lane.id == id)
        .and_then(|lane| lane.label.clone())
}

pub(super) fn panel_line(item: &InboxItem, lanes: &[LaneInfo], excerpt_chars: usize) -> InboxLine {
    let kind = match item.kind {
        InboxKind::Decision => "decision",
        InboxKind::Question => "question",
        InboxKind::Demo => "demo",
        InboxKind::Report => "report",
        InboxKind::Setting => "setting",
    };
    let (from_kind, from_id, from_label) = match &item.from {
        Source::Root => (InboxFrom::Root, None, None),
        Source::Session(id) => (InboxFrom::Session, Some(id.clone()), None),
        Source::Lane(id) => (InboxFrom::Lane, Some(id.clone()), lane_label(lanes, id)),
    };
    let (state, answer, answered_at_ms) = match &item.state {
        InboxState::Open => (InboxLineState::Open, None, None),
        InboxState::Answered {
            answer,
            answered_at,
        } => (
            InboxLineState::Answered,
            Some(answer.clone()),
            Some(*answered_at),
        ),
        InboxState::Defaulted {
            answer,
            answered_at,
        } => (
            InboxLineState::Defaulted,
            answer.clone(),
            Some(*answered_at),
        ),
        InboxState::Dismissed { answered_at } => {
            (InboxLineState::Dismissed, None, Some(*answered_at))
        }
    };
    let stop = stop_of(item);
    // A refused landing's text is the unit's landing part; the body is the lane's own report.
    let body = match &stop {
        Some((_, Some(_))) => "",
        _ => item.body.as_str(),
    };
    let person = kind != "report" || person_blocked(body);
    let picture = item
        .attachments
        .iter()
        .find(|attachment| attachment.kind == AttachmentKind::Image);
    InboxLine {
        id: item.id.clone(),
        kind: kind.to_owned(),
        title: item.title.clone(),
        urgent: item.urgent,
        options: item
            .options
            .iter()
            .map(|option| option.label.clone())
            .collect(),
        option_notes: item
            .options
            .iter()
            .map(|option| option.note.clone())
            .collect(),
        default_option: item.default_option.clone(),
        multi: item.multi,
        decide_by_ms: item.decide_by,
        from_kind,
        from_id,
        from_label,
        project: (!item.project.is_empty()).then(|| item.project.clone()),
        created_ms: item.created,
        body: frank_tools_lanes::msg::excerpt(body, excerpt_chars),
        picture: picture.map(|attachment| attachment.path.clone()),
        picture_caption: picture.and_then(|attachment| attachment.caption.clone()),
        replies: item.replies.len(),
        state,
        answer,
        answered_at_ms,
        closed_by: item.closed_by.clone(),
        undelivered: item.undelivered.clone(),
        read: None,
        unit: stop.map(|(_, landing)| Box::new(cut(stop_report(landing), excerpt_chars))),
        person,
    }
}

/// The lane of an item a lane's stop posted, and the refused landing when that is what stopped it.
fn stop_of(item: &InboxItem) -> Option<(&str, Option<UnitResult>)> {
    let key = item.key.as_deref()?;
    if let Some(lane) = key.strip_prefix(BLOCKED_KEY) {
        return Some((lane, None));
    }
    let lane = key.strip_prefix(REFUSED_KEY)?;
    Some((
        lane,
        Some(UnitResult {
            word: "stopped".to_owned(),
            text: item.body.clone(),
        }),
    ))
}

/// What a stop's own item says about its unit, for a lane the roster no longer lists.
fn stop_report(landing: Option<UnitResult>) -> UnitReport {
    UnitReport {
        outcome: landing.is_none().then(|| "BLOCKED".to_owned()),
        landing,
        ..UnitReport::default()
    }
}

/// `report` with every text cut to its excerpt.
fn cut(mut report: UnitReport, excerpt_chars: usize) -> UnitReport {
    let texts = report
        .failure
        .iter_mut()
        .chain(report.reviews.iter_mut().map(|verdict| &mut verdict.text))
        .chain(report.verifiers.iter_mut().map(|verdict| &mut verdict.text))
        .chain(report.gate.iter_mut().map(|result| &mut result.text))
        .chain(report.landing.iter_mut().map(|result| &mut result.text));
    for text in texts {
        *text = frank_tools_lanes::msg::excerpt(text, excerpt_chars);
    }
    report
}

/// The records the units are joined from.
struct Records<'a> {
    lanes: &'a [LaneInfo],
    landings: &'a [Landing],
    gates: Arc<Vec<GateRun>>,
    review_seat: &'a str,
    verifier_seat: &'a str,
}

/// One settled lane that is not a joined reviewer or verifier.
struct Unit<'a> {
    lane: &'a LaneInfo,
    /// The lane's own report, empty when it left none.
    report: String,
    parts: UnitReport,
    /// When the unit last got something that needs reading: a failure, a BLOCKED report or a verdict that is not a
    /// pass. A dismissal older than this no longer holds.
    bad_news_ms: Option<u64>,
    /// When the landing the unit's parts name was recorded, unix milliseconds.
    landed_ms: Option<u64>,
}

impl Unit<'_> {
    /// Whether the unit has an item without a stored one: it failed, or it finished with a report that opens with
    /// a verdict word at the top level, or with a verdict on it. A finished unit that closed on its landing has none.
    fn listed(&self, ids: &HashSet<&str>) -> bool {
        self.reported(ids) && !self.closed()
    }

    /// Whether the unit's report is one its item tells, landed or not.
    fn reported(&self, ids: &HashSet<&str>) -> bool {
        match self.lane.state {
            LaneState::Failed | LaneState::Budget => true,
            LaneState::Completed => {
                let top_level = self.lane.parent.as_deref().is_none_or(|parent| !ids.contains(parent));
                let judged = !self.parts.reviews.is_empty() || !self.parts.verifiers.is_empty();
                judged || (top_level && opener(&self.report).is_some())
            }
            LaneState::Running | LaneState::Cancelled | LaneState::Unknown => false,
        }
    }

    /// Whether the unit finished and its landing is recorded, with nothing rejecting it since: its item closes.
    fn closed(&self) -> bool {
        self.lane.state == LaneState::Completed
            && self
                .landed_ms
                .is_some_and(|landed_ms| self.bad_news_ms.is_none_or(|news_ms| news_ms <= landed_ms))
    }

    /// The unit as an inbox item, open for `decide_by_secs` from its settle as a stored report is. A dismissed one
    /// is dismissed until worse news comes, and is then open for as long from that news.
    fn item(&self, sources: &Sources<'_>, now_ms: u64) -> Option<InboxItem> {
        let id = &self.lane.id;
        let outcome = self.parts.outcome.as_deref().unwrap_or_default();
        let title = match self.lane.state {
            LaneState::Failed => format!("Lane {id} failed"),
            LaneState::Budget => format!("Lane {id} ran out of budget"),
            _ if outcome == "COMPLETED" => format!("Lane {id} finished"),
            _ => format!("Lane {id} reported {outcome}"),
        };
        let new = NewItem {
            key: None,
            kind: InboxKind::Report,
            from: Source::Lane(id.clone()),
            project: String::new(),
            title,
            body: self.report.clone(),
            options: Vec::new(),
            default_option: None,
            question_id: None,
            multi: false,
            urgent: self.lane.state != LaneState::Completed || outcome == "BLOCKED",
            decide_by_secs: None,
            attachments: Vec::new(),
        };
        let settled_ms = self.lane.settled_ms.unwrap_or_default();
        let mut item =
            InboxItem::new(format!("{UNIT_ID}{id}"), new, settled_ms, sources.decide_by_secs).ok()?;
        if let Some(&answered_at) = sources.dismissed.get(&item.id) {
            match self.bad_news_ms.filter(|&news_ms| news_ms > answered_at) {
                Some(news_ms) => item.decide_by = news_ms.saturating_add(item.decide_by - item.created),
                None => item.state = InboxState::Dismissed { answered_at },
            }
        }
        // Stamped with its deadline, so an expired item is the same in every document.
        item.expire(now_ms.min(item.decide_by));
        Some(item)
    }
}

/// Every unit by its lane, and the unit each reviewer or verifier lane was joined to.
struct Units<'a> {
    by_lane: BTreeMap<&'a str, Unit<'a>>,
    joined: HashMap<&'a str, &'a str>,
}

/// The report's opening line: the first non-blank line, after at most one leading `Playbook:` line, as the lane's
/// settle reads it.
fn opening_line(report: &str) -> Option<&str> {
    let mut lines = report.lines().filter(|line| !line.trim().is_empty());
    let first = lines.next()?;
    if first.trim_start().starts_with("Playbook:") {
        lines.next()
    } else {
        Some(first)
    }
}

/// The verdict word a report opens with: the leading letters of its first word, so `BLOCKED(reason)` is
/// `BLOCKED` and `BLOCKEDNESS` is none. `BLOCKED` counts only in capitals, as the lane's own verdict word does.
pub(super) fn opener(report: &str) -> Option<&'static str> {
    let (word, _) = parse_ready_line(opening_line(report)?)?;
    let letters = word.split(|c: char| !c.is_alphabetic()).next()?;
    if letters == "BLOCKED" {
        return Some("BLOCKED");
    }
    ["READY", "ROUTINE"].into_iter().find(|known| letters.eq_ignore_ascii_case(known))
}

/// The same commit, when one of the two is a prefix of the other.
fn same_commit(a: &str, b: &str) -> bool {
    let len = a.len().min(b.len());
    len >= 7 && a.is_char_boundary(len) && b.is_char_boundary(len) && a[..len].eq_ignore_ascii_case(&b[..len])
}

/// Whether the lane ended without finishing its work.
fn failed(lane: &LaneInfo) -> bool {
    matches!(lane.state, LaneState::Failed | LaneState::Budget)
}

/// The unit of `lane` with the parts its own row holds.
fn unit_of(lane: &LaneInfo) -> Unit<'_> {
    let report = lane.report.clone().unwrap_or_default();
    let claimed = opening_line(&report).and_then(landing_sha);
    let branch = lane.head.clone();
    let head = match claimed {
        Some(sha) => branch.filter(|head| same_commit(head, &sha)).or(Some(sha)),
        None => branch,
    };
    let outcome = match lane.state {
        LaneState::Failed => "FAILED",
        LaneState::Budget => "OUT OF BUDGET",
        LaneState::Cancelled => "CANCELLED",
        _ => opener(&report).unwrap_or("COMPLETED"),
    };
    let failure = match lane.state {
        LaneState::Completed => None,
        _ => Some(lane.error.clone().unwrap_or_else(|| "the lane recorded no reason".to_owned())),
    };
    let bad = failed(lane) || opener(&report) == Some("BLOCKED");
    Unit {
        lane,
        bad_news_ms: lane.settled_ms.filter(|_| bad),
        landed_ms: None,
        report,
        parts: UnitReport {
            outcome: Some(outcome.to_owned()),
            head,
            failure,
            ..UnitReport::default()
        },
    }
}

/// Joins the records into one unit per settled lane of this daemon. A reviewer or verifier belongs to the unit whose
/// head it names, else to the lane that started it when the verdict names no head or that lane records none; one that
/// belongs to neither is a unit of its own when it failed.
/// A lane a revive replaced is left out, and its reviewers go to the lane that continues it.
fn units<'a>(records: &Records<'a>, reads: usize) -> Units<'a> {
    let continued: HashMap<&str, &str> = records
        .lanes
        .iter()
        .filter_map(|lane| Some((lane.revived_from.as_deref()?, lane.id.as_str())))
        .collect();
    let (mut judges, workers): (Vec<&'a LaneInfo>, Vec<&'a LaneInfo>) = records
        .lanes
        .iter()
        .filter(|lane| {
            lane.state.is_settled() && !lane.is_peer() && !continued.contains_key(lane.id.as_str())
        })
        .partition(|lane| lane.seat == records.review_seat || lane.seat == records.verifier_seat);
    let mut by_lane: BTreeMap<&'a str, Unit<'a>> =
        workers.into_iter().map(|lane| (lane.id.as_str(), unit_of(lane))).collect();
    judges.sort_by_key(|lane| std::cmp::Reverse(lane.settled_ms));
    let verdicts = read_verdicts(&judges, records.review_seat, reads);
    let mut joined = HashMap::new();
    for judge in judges {
        // A verdict not read yet is joined by a later document.
        let Some(verdict) = verdicts.get(judge.id.as_str()) else {
            continue;
        };
        let mut parent = judge.parent.as_deref();
        // A revive names an older lane, so the walk ends; the bound covers a roster that says otherwise.
        for _ in 0..continued.len() {
            let Some(next) = parent.and_then(|id| continued.get(id).copied()) else {
                break;
            };
            parent = Some(next);
        }
        let parent = parent.and_then(|id| by_lane.get_key_value(id)).map(|(id, _)| *id);
        let judged = |id: &str| {
            by_lane
                .get(id)
                .and_then(|unit| unit.parts.head.as_deref())
                .zip(verdict.head.as_deref())
                .is_some_and(|(head, named)| same_commit(head, named))
        };
        let target = parent
            .filter(|id| judged(*id))
            .or_else(|| by_lane.keys().copied().find(|id| judged(*id)))
            .or_else(|| {
                // A verdict on a head the parent does not have is not a verdict on the parent.
                parent.filter(|id| {
                    verdict.head.is_none() || by_lane.get(id).is_some_and(|unit| unit.parts.head.is_none())
                })
            });
        let unit = match target {
            Some(id) => by_lane.get_mut(id),
            None => None,
        };
        if let Some(unit) = unit {
            joined.insert(judge.id.as_str(), unit.lane.id.as_str());
            let rejected = matches!(verdict.word.as_deref(), Some("FAIL" | "FINDINGS" | "INCORRECT" | "BLOCKED"));
            if rejected || failed(judge) {
                unit.bad_news_ms = unit.bad_news_ms.max(judge.settled_ms);
            }
            if judge.seat == records.review_seat {
                unit.parts.reviews.push((**verdict).clone());
            } else {
                unit.parts.verifiers.push((**verdict).clone());
            }
        } else if failed(judge) {
            by_lane.insert(judge.id.as_str(), unit_of(judge));
        }
    }
    for unit in by_lane.values_mut() {
        let head = unit.parts.head.as_deref();
        // A lane that committed nothing sits on the trunk's commit, whose older gate and landing are not its own.
        let lane = unit.lane;
        let since_start = |at_ms: u64| lane.started_ms.is_some_and(|started| at_ms >= started);
        let gate = head.and_then(|head| {
            records
                .gates
                .iter()
                .rev()
                .find(|run| since_start(run.at_ms) && same_commit(&run.head, head))
        });
        unit.parts.gate = gate.map(GateRun::result);
        let gate_failed_ms = gate.filter(|run| run.failed.is_some()).map(|run| run.at_ms);
        unit.bad_news_ms = unit.bad_news_ms.max(gate_failed_ms);
        // A landing counts only once the lane's latest report settled: an older landing does not land a newer report.
        // It names the unit by its head, by a READY head its batch merged, by its lane (cell 18) or by its label.
        let settled_ms = lane.settled_ms.unwrap_or_default();
        let landed = records.landings.iter().find(|landing| {
            since_start(landing.at_ms)
                && landing.at_ms >= settled_ms
                && (head.is_some_and(|head| {
                    same_commit(head, &landing.head) || landing.heads.iter().any(|named| same_commit(head, named))
                }) || landing.lanes.contains(&lane.id)
                    || lane.label.as_deref() == Some(landing.unit.as_str()))
        });
        unit.landed_ms = landed.map(|landing| landing.at_ms);
        // A failed run on the head since the landing is bad news, even when a passing retry came after it.
        if let Some(landed_ms) = unit.landed_ms {
            let failed_ms = records
                .gates
                .iter()
                .filter(|run| {
                    run.failed.is_some()
                        && run.at_ms >= landed_ms
                        && head.is_some_and(|head| same_commit(&run.head, head))
                })
                .map(|run| run.at_ms)
                .max();
            unit.bad_news_ms = unit.bad_news_ms.max(failed_ms);
        }
        unit.parts.landing = landed.map(|landing| UnitResult {
            word: "landed".to_owned(),
            text: format!("as {}", landing.head),
        });
    }
    Units { by_lane, joined }
}

/// The verdicts read so far, by lane, with the settle time each was read at. A settled lane's transcript does not
/// change, so each is read once; a lane that left the roster is dropped.
static VERDICTS: Mutex<BTreeMap<String, (Option<u64>, Arc<UnitVerdict>)>> = Mutex::new(BTreeMap::new());

/// The verdicts of `judges`, reading at most `reads` transcripts not read before. The word and the head are the ones
/// the archive's readers take from the same transcript.
fn read_verdicts<'a>(judges: &[&'a LaneInfo], review_seat: &str, mut reads: usize) -> HashMap<&'a str, Arc<UnitVerdict>> {
    let mut held = VERDICTS.lock().unwrap_or_else(PoisonError::into_inner);
    let listed: HashSet<&str> = judges.iter().map(|lane| lane.id.as_str()).collect();
    held.retain(|lane, _| listed.contains(lane.as_str()));
    let mut verdicts = HashMap::with_capacity(judges.len());
    for lane in judges {
        let known = held
            .get(&lane.id)
            .filter(|(settled_ms, _)| *settled_ms == lane.settled_ms)
            .map(|(_, verdict)| Arc::clone(verdict));
        let verdict = match known {
            Some(verdict) => verdict,
            None if reads == 0 => continue,
            None => {
                reads -= 1;
                let verdict = Arc::new(read_verdict(lane, lane.seat == review_seat));
                held.insert(lane.id.clone(), (lane.settled_ms, Arc::clone(&verdict)));
                verdict
            }
        };
        verdicts.insert(lane.id.as_str(), verdict);
    }
    verdicts
}

fn read_verdict(lane: &LaneInfo, reviewer: bool) -> UnitVerdict {
    let path = lane.transcript.as_deref();
    let word = path.and_then(|path| {
        if reviewer {
            reviewer_verdict_line_at(path, lane.settled_ms.map(|ms| ms / 1000))
                .and_then(|line| verdict_word(&line))
        } else {
            verifier_verdict_word(path)
        }
    });
    let report = path.and_then(report_of).or_else(|| lane.report.clone());
    let text = match (&lane.error, report) {
        (Some(error), Some(report)) => format!("{error}\n{report}"),
        (Some(error), None) => error.clone(),
        (None, report) => report.unwrap_or_default(),
    };
    UnitVerdict {
        lane: lane.id.clone(),
        word: word.filter(|word| !word.is_empty()),
        head: path.and_then(transcript_head),
        text,
    }
}

/// One gate run's steps on one head, from the gate step file.
#[derive(Debug)]
struct GateRun {
    id: String,
    head: String,
    /// When the run's last row on this head was written, unix milliseconds.
    at_ms: u64,
    /// The last step the run recorded on this head.
    last: String,
    /// The first step that failed, with its note.
    failed: Option<(String, String)>,
    /// The `push` step passed, which is what the landing check reads as a green gate.
    pushed: bool,
}

impl GateRun {
    fn result(&self) -> UnitResult {
        let (word, text) = match &self.failed {
            Some((step, note)) if note.is_empty() => ("FAIL", format!("step {step} failed")),
            Some((step, note)) => ("FAIL", format!("step {step} failed: {note}")),
            None if self.pushed => ("PASS", "the gate passed and pushed this head".to_owned()),
            None => ("UNFINISHED", format!("the last step recorded is {}", self.last)),
        };
        UnitResult {
            word: word.to_owned(),
            text,
        }
    }
}

/// What the gate step file was when it was last parsed, and its runs, oldest first.
type GateRuns = ((SystemTime, u64), Arc<Vec<GateRun>>);

static GATE_RUNS: Mutex<Option<GateRuns>> = Mutex::new(None);

/// The gate runs in the last `tail` bytes of the gate step file, parsed again only when the file moved. A missing
/// file holds none; a file that cannot be read is logged once per version of it and holds none.
fn gate_runs(path: &Path, tail: u64) -> Arc<Vec<GateRun>> {
    let mut held = GATE_RUNS.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(stamp) = std::fs::metadata(path)
        .ok()
        .and_then(|meta| Some((meta.modified().ok()?, meta.len())))
    else {
        *held = None;
        return Arc::default();
    };
    if let Some((seen, runs)) = held.as_ref()
        && *seen == stamp
    {
        return Arc::clone(runs);
    }
    let start = stamp.1.saturating_sub(tail);
    let read = std::fs::File::open(path).and_then(|mut file| {
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    });
    let runs = match read {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            // A tail that starts inside a line drops that line.
            let whole = if start == 0 {
                &*text
            } else {
                text.split_once('\n').map_or("", |(_, rest)| rest)
            };
            Arc::new(parse_gate_runs(whole))
        }
        Err(error) => {
            eprintln!("frank-daemon: inbox: gate results: {}: {error}", path.display());
            Arc::default()
        }
    };
    *held = Some((stamp, Arc::clone(&runs)));
    runs
}

/// The gate step file's local `YYYY-MM-DDTHH:MM:SS` as epoch milliseconds.
fn local_ms(text: &str) -> Option<u64> {
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").ok()?;
    u64::try_from(naive.and_local_timezone(Local).earliest()?.timestamp_millis()).ok()
}

/// Rows of the gate step file: run id, branch, sha, step, seconds, status, local time, and the step's note when the
/// row has one.
fn parse_gate_runs(text: &str) -> Vec<GateRun> {
    let mut runs: Vec<GateRun> = Vec::new();
    for line in text.lines() {
        let cells: Vec<&str> = line.split('\t').collect();
        let [id, _, head, step, _, status, time, ..] = cells[..] else {
            continue;
        };
        if OTHER_STEPS.contains(&step) {
            continue;
        }
        let Some(at_ms) = local_ms(time) else {
            continue;
        };
        let at = match runs.iter().rposition(|run| run.id == id && run.head == head) {
            Some(at) => at,
            None => {
                runs.push(GateRun {
                    id: id.to_owned(),
                    head: head.to_owned(),
                    at_ms,
                    last: String::new(),
                    failed: None,
                    pushed: false,
                });
                runs.len() - 1
            }
        };
        let run = &mut runs[at];
        run.at_ms = at_ms;
        run.last = step.to_owned();
        match status {
            "FAIL" | "TIMEOUT" if run.failed.is_none() => {
                let note = cells.get(7).copied().unwrap_or_default().trim();
                run.failed = Some((step.to_owned(), note.to_owned()));
            }
            "PASS" if step == "push" => run.pushed = true,
            _ => {}
        }
    }
    runs
}

/// What the join reads beside the roster.
pub(super) struct Sources<'a> {
    pub settings: &'a Settings,
    pub gate_steps: &'a Path,
    pub landings: &'a [Landing],
    /// When each dismissed unit report was dismissed, by the item's id.
    pub dismissed: &'a BTreeMap<String, u64>,
    /// How long a report stays open, `inbox.defaultDecideBySecs`.
    pub decide_by_secs: u64,
}

impl<'a> Sources<'a> {
    fn records(&self, lanes: &'a [LaneInfo]) -> Records<'a> {
        let seats = self.settings.get::<LanesSettings>();
        Records {
            lanes,
            landings: self.landings,
            gates: gate_runs(self.gate_steps, self.settings.get::<PanelSettings>().fleet_tail_bytes),
            review_seat: &seats.review_seat,
            verifier_seat: &seats.verifier_seat,
        }
    }
}

/// What follows the lane count in the one mail that carries the reports of several lanes.
const COMBINED_HEADER: &str = " lanes settled in the same second:";

/// Each lane the combined mail's `count` and `rest` name, with the text after its id. `None` when the excerpt does
/// not show all of them. The excerpt folds the mail's lines into one, so an entry is found by its `lane-<n>: `.
fn combined_entries<'a>(count: &str, rest: &'a str) -> Option<Vec<(&'a str, &'a str)>> {
    let entries: Vec<_> = rest
        .match_indices(": ")
        .filter_map(|(at, mark)| {
            let lane = rest[..at].rsplit(char::is_whitespace).next()?;
            let number = lane.strip_prefix("lane-")?;
            (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| (lane, &rest[at + mark.len()..]))
        })
        .collect();
    (count.parse() == Ok(entries.len())).then_some(entries)
}

/// Folds the units of `lanes` into the inbox and mail sections: each unit is one item. A stop's stored item takes its
/// unit's parts, a unit with no stored item gets one of its own, and a lane's report mail goes once its unit's item
/// tells it, its id kept in the view. A BLOCKED lane keeps its mail, which takes a reply; only the combined mail goes
/// when an open item stands for it.
pub(super) fn join_units(
    inbox: Option<InboxView>,
    mail: Option<MailView>,
    lanes: &[LaneInfo],
    sources: &Sources<'_>,
    excerpt_chars: usize,
    now_ms: u64,
) -> (Option<InboxView>, Option<MailView>) {
    let Units { by_lane, joined } = units(&sources.records(lanes), READS_PER_DOCUMENT);
    let mut view = inbox.unwrap_or_default();
    // The open items come first, so a lane's settled stop folds into its open one.
    let stored = std::mem::take(&mut view.items).into_iter().chain(std::mem::take(&mut view.settled));
    let mut lines: Vec<InboxLine> = Vec::new();
    let mut line_of: HashMap<String, usize> = HashMap::new();
    for mut line in stored {
        let lane = line.from_id.clone().filter(|_| line.unit.is_some());
        let Some(lane) = lane else {
            lines.push(line);
            continue;
        };
        if let Some(&at) = line_of.get(&lane) {
            let first = &mut lines[at];
            if first.body.is_empty() {
                first.body = std::mem::take(&mut line.body);
            }
            if let (Some(kept), Some(other)) = (&mut first.unit, line.unit) {
                kept.landing = kept.landing.take().or(other.landing);
                kept.outcome = kept.outcome.take().or(other.outcome);
            }
            continue;
        }
        line_of.insert(lane, lines.len());
        lines.push(line);
    }
    let ids: HashSet<&str> = lanes.iter().map(|lane| lane.id.as_str()).collect();
    for (&lane, unit) in &by_lane {
        let parts = cut(unit.parts.clone(), excerpt_chars);
        if let Some(&at) = line_of.get(lane) {
            let line = &mut lines[at];
            if line.body.is_empty() {
                line.body = frank_tools_lanes::msg::excerpt(&unit.report, excerpt_chars);
            }
            let stopped = line.unit.take().and_then(|stop| stop.landing);
            line.unit = Some(Box::new(UnitReport {
                landing: parts.landing.or(stopped),
                ..parts
            }));
        } else if unit.listed(&ids)
            && let Some(item) = unit.item(sources, now_ms)
        {
            let mut line = panel_line(&item, lanes, excerpt_chars);
            line.unit = Some(Box::new(parts));
            line_of.insert(lane.to_owned(), lines.len());
            lines.push(line);
        }
    }
    let open: HashSet<String> = line_of
        .iter()
        .filter(|&(_, &at)| lines[at].state == InboxLineState::Open)
        .map(|(lane, _)| lane.clone())
        .collect();
    (view.items, view.settled) = lines.into_iter().partition(|line| line.state == InboxLineState::Open);
    view.items.sort_by_key(|line| (!line.urgent, line.decide_by_ms));
    view.settled.sort_by_key(|line| std::cmp::Reverse(line.answered_at_ms));
    view.open = view.items.len();
    view.urgent = view.items.iter().filter(|line| line.urgent).count();

    let blocked = |lane: &LaneInfo| lane.report.as_deref().and_then(opener) == Some("BLOCKED");
    let roster: HashMap<&str, &LaneInfo> = lanes.iter().map(|lane| (lane.id.as_str(), lane)).collect();
    // A unit that closed on its landing has no item, but its lane's report mail stays told, as it was while the item
    // was open.
    let tells = |id: &str| {
        line_of.contains_key(id)
            || by_lane
                .get(id)
                .is_some_and(|unit| unit.closed() && unit.reported(&ids))
    };
    // When each lane whose report an item now tells settled: what it sent from then on is that report.
    let told: HashMap<&str, u64> = lanes
        .iter()
        .filter(|lane| {
            let id = lane.id.as_str();
            !blocked(lane)
                && match joined.get(id) {
                    Some(unit) => tells(*unit),
                    None => tells(id) && by_lane.contains_key(id),
                }
        })
        .filter_map(|lane| Some((lane.id.as_str(), lane.settled_ms?)))
        .collect();
    let mail = mail.and_then(|mut mail| {
        mail.items.retain(|line| {
            let repeated = match line.text.split_once(COMBINED_HEADER) {
                // Every lane it names has its own line, and a BLOCKED one's is still open.
                Some((count, rest)) => combined_entries(count, rest).is_some_and(|entries| {
                    entries.iter().all(|&(id, text)| {
                        tells(id)
                            && roster.get(id).is_some_and(|lane| {
                                lane.settled_ms.is_some_and(|settled_ms| line.time_ms >= settled_ms)
                                    && (open.contains(id) || !(blocked(lane) || opener(text) == Some("BLOCKED")))
                            })
                    })
                }),
                None => {
                    let settled_ms = line.from.as_deref().and_then(|from| told.get(from));
                    settled_ms.is_some_and(|settled_ms| line.time_ms >= *settled_ms)
                        && opener(&line.text) != Some("BLOCKED")
                }
            };
            if repeated {
                view.told_mail.push(line.id.clone());
            }
            !repeated
        });
        (!mail.items.is_empty()).then_some(mail)
    });
    // A view that carries only told mail ids is kept, so the Work tab still skips those mails.
    let empty = view.items.is_empty()
        && view.settled.is_empty()
        && view.replies.is_empty()
        && view.told_mail.is_empty();
    ((!empty).then_some(view), mail)
}

/// The items [`join_units`] builds from the roster: one for each listed unit that no item of `stored` tells. Their
/// bodies are the lanes' own reports.
pub(super) fn unstored_units(
    stored: &[InboxItem],
    lanes: &[LaneInfo],
    sources: &Sources<'_>,
    now_ms: u64,
) -> Vec<InboxItem> {
    let told: HashSet<&str> = stored.iter().filter_map(stop_of).map(|(lane, _)| lane).collect();
    let ids: HashSet<&str> = lanes.iter().map(|lane| lane.id.as_str()).collect();
    units(&sources.records(lanes), usize::MAX)
        .by_lane
        .values()
        .filter(|unit| !told.contains(unit.lane.id.as_str()) && unit.listed(&ids))
        .filter_map(|unit| unit.item(sources, now_ms))
        .collect()
}

/// The lane whose unit the item `id` reports: the one its stop names, or the one an unstored item's id names.
pub(super) fn unit_lane<'a>(id: &'a str, stored: Option<&'a InboxItem>) -> Option<&'a str> {
    match stored {
        Some(item) => stop_of(item).map(|(lane, _)| lane),
        None => id.strip_prefix(UNIT_ID),
    }
}

/// The item that reports `lane`'s unit with the unit's whole story as its body, for a `Show` call: `stored` when the
/// lane's stop posted one, else the one built from the roster. `stopped` is the lane's stored refused landing.
/// `None` when there is neither.
pub(super) fn whole_unit(
    lane: &str,
    stored: Option<InboxItem>,
    stopped: Option<&InboxItem>,
    lanes: &[LaneInfo],
    sources: &Sources<'_>,
    now_ms: u64,
) -> Option<InboxItem> {
    let mut units = units(&sources.records(lanes), usize::MAX);
    let unit = units.by_lane.remove(lane);
    let stopped = stopped.and_then(stop_of).and_then(|(_, landing)| landing);
    let own = stored.as_ref().and_then(stop_of).filter(|(_, landing)| landing.is_none()).is_some();
    let mut item = match stored {
        Some(item) => item,
        None => unit.as_ref()?.item(sources, now_ms)?,
    };
    let (mut parts, mut report) = match unit {
        Some(unit) => (unit.parts, unit.report),
        None if own => (stop_report(None), String::new()),
        None => (stop_report(stopped.clone()), String::new()),
    };
    if own {
        report = std::mem::take(&mut item.body);
    }
    parts.landing = parts.landing.take().or(stopped);
    item.body = parts.story(&report);
    Some(item)
}

/// The stored item of `lane`'s refused landing among `items`, the open one first.
pub(super) fn refused_landing<'a>(lane: &str, items: &'a [InboxItem]) -> Option<&'a InboxItem> {
    let refused = |item: &&InboxItem| {
        item.key.as_deref().and_then(|key| key.strip_prefix(REFUSED_KEY)) == Some(lane)
    };
    items
        .iter()
        .filter(refused)
        .find(|item| item.is_open())
        .or_else(|| items.iter().filter(refused).next_back())
}
