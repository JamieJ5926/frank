use chrono::{DateTime, Local, NaiveDate, TimeZone};
use frank_rpc::protocol::LaneRow;
use frank_types::WorkflowVerdict;

/// One local calendar day's workflow verdicts over the settled lanes: `checked` counts the lanes
/// whose verdict is `Pass`, `Gaps` or `Unread`, `read` the lanes whose transcript read the playbook
/// (`Pass` or `Gaps`), and `honoured` the `Pass` ones. `no_playbook` and `unchecked` are counted apart.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct DayTally {
    checked: usize,
    read: usize,
    honoured: usize,
    pass: usize,
    gaps: usize,
    unread: usize,
    no_playbook: usize,
    unchecked: usize,
}

/// The verdicts of the rows that settled on `now`'s local calendar day.
pub(crate) fn honoured_day_tally<'a>(
    rows: impl IntoIterator<Item = &'a LaneRow>,
    now: DateTime<Local>,
) -> DayTally {
    let today = now.date_naive();
    let mut tally = DayTally::default();
    for row in rows {
        let Some(settled) = row.settled_at else {
            continue;
        };
        let Some(settled) = Local.timestamp_opt(settled as i64, 0).earliest() else {
            continue;
        };
        if settled.date_naive() != today {
            continue;
        }
        match row.workflow.as_ref() {
            Some(WorkflowVerdict::Pass) => {
                tally.checked += 1;
                tally.read += 1;
                tally.honoured += 1;
                tally.pass += 1;
            }
            Some(WorkflowVerdict::Gaps { .. }) => {
                tally.checked += 1;
                tally.read += 1;
                tally.gaps += 1;
            }
            Some(WorkflowVerdict::Unread) => {
                tally.checked += 1;
                tally.unread += 1;
            }
            Some(WorkflowVerdict::NoPlaybook) => tally.no_playbook += 1,
            Some(WorkflowVerdict::Unchecked { .. }) => tally.unchecked += 1,
            None => {}
        }
    }
    tally
}

/// The plain-mode line after the table: `workflow <date>: ...`, or the no-checked-lanes form.
pub(crate) fn day_tally_line(tally: &DayTally, today: NaiveDate) -> String {
    if tally.checked == 0 {
        return format!(
            "workflow {today}: no checked lanes today; {} no-playbook, {} unchecked",
            tally.no_playbook, tally.unchecked
        );
    }
    // Truncated, not rounded: 199 of 200 reads 99%, never 100%.
    let read_pct = tally.read * 100 / tally.checked;
    let pct = tally.honoured * 100 / tally.checked;
    format!(
        "workflow {today}: {} of {} read ({read_pct}%), {} of {} honoured clean ({pct}%); {} pass, {} gaps, {} unread; {} no-playbook, {} unchecked",
        tally.read,
        tally.checked,
        tally.honoured,
        tally.checked,
        tally.pass,
        tally.gaps,
        tally.unread,
        tally.no_playbook,
        tally.unchecked
    )
}
