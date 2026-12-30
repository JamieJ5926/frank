use rusqlite::Connection;

use super::asks::ask_round;

/// Where one ask stands. It is derived at read time from the lane run that serves the ask, then its
/// reply, and is never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskState {
    Open,
    Launched { lane: String },
    /// The last lane to end failed, or `budget` when it stopped on its budget.
    Failed { lane: String, reason: String, budget: bool },
    Cancelled { lane: String, reason: String },
    Landed { lane: String, sha: String },
    Answered { reply: String },
}

impl AskState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Open => "OPEN",
            Self::Launched { .. } => "LAUNCHED",
            Self::Failed { .. } => "FAILED",
            Self::Cancelled { .. } => "CANCELLED",
            Self::Landed { .. } => "LANDED",
            Self::Answered { .. } => "ANSWERED",
        }
    }

    pub fn shown(&self) -> String {
        match self {
            Self::Open => "OPEN".to_owned(),
            Self::Launched { lane } => format!("LAUNCHED {lane}"),
            Self::Failed { lane, reason, budget } => {
                let budget = if *budget { " (budget)" } else { "" };
                format!("FAILED {lane}{budget}: {reason}")
            }
            Self::Cancelled { lane, reason } => format!("CANCELLED {lane}: {reason}"),
            Self::Landed { sha, .. } => format!("LANDED {sha}"),
            Self::Answered { reply } => format!("ANSWERED {reply}"),
        }
    }

    pub fn unit(&self) -> Option<&str> {
        self.lane()
    }

    pub fn evidence(&self) -> Option<&str> {
        match self {
            Self::Landed { sha, .. } => Some(sha),
            Self::Answered { reply } => Some(reply),
            Self::Failed { reason, .. } | Self::Cancelled { reason, .. } => Some(reason),
            Self::Open | Self::Launched { .. } => None,
        }
    }

    pub fn lane(&self) -> Option<&str> {
        match self {
            Self::Launched { lane }
            | Self::Failed { lane, .. }
            | Self::Cancelled { lane, .. }
            | Self::Landed { lane, .. } => Some(lane),
            Self::Open | Self::Answered { .. } => None,
        }
    }
}

/// One tracked ask: its id, derived state, mention count and own text.
#[derive(Debug, Clone)]
pub struct TrackedAsk {
    pub ask: i64,
    pub state: AskState,
    pub mentions: i64,
    pub words: String,
}

/// The tracked asks, newest id first, and how many ask rows the source filter dropped.
#[derive(Debug, Clone)]
pub struct Tracked {
    pub asks: Vec<TrackedAsk>,
    pub no_source: i64,
}

/// Every ask or complaint that is not obsolete, newest id first, with the lane run that decides it: a
/// landed one, else one still going (the newest start), else the one that ended last. A run that finished before the ask's newest message does not serve it,
/// and neither does a reply sent before that message. A running run, or one with no known finish
/// time, still counts. `sourced` is whether one of its message ids is a root-chat message that is not an ask round.
const TRACKED: &str = concat!("WITH newest AS (
  SELECT a.id AS ask, max(m.timestamp_ms) AS ms
  FROM user_asks a, json_each('[' || a.msg_ids || ']') j JOIN session_messages m ON m.id = j.value
  GROUP BY a.id),
served AS (
  SELECT l.ask, l.lane, l.landed, l.landed_sha, l.ready_sha, l.state, l.error, l.failure_class,
    CASE WHEN l.landed = 0 AND l.state IN ('completed','failed','cancelled','budget')
      THEN coalesce(l.started_ms + l.wall_ms, l.ready_at_ms, l.started_ms) END AS ended_ms,
    ROW_NUMBER() OVER (PARTITION BY l.ask ORDER BY l.landed DESC,
      coalesce(l.state IN ('completed','failed','cancelled','budget'), 0),
      CASE WHEN l.state IN ('completed','failed','cancelled','budget')
        THEN coalesce(l.started_ms + l.wall_ms, l.ready_at_ms, l.started_ms) END DESC,
      l.started_ms DESC, l.rowid DESC) AS rank
  FROM lane_runs l LEFT JOIN newest n ON n.ask = l.ask
  WHERE l.ask IS NOT NULL AND coalesce(CASE
    WHEN l.landed = 1 AND l.landed_at_ms IS NOT NULL THEN l.landed_at_ms
    WHEN l.state = 'running' THEN NULL
    ELSE coalesce(l.ready_at_ms, l.started_ms + l.wall_ms) END >= n.ms, 1))
SELECT a.id, coalesce(a.text,''), coalesce(a.mentions,0), a.status,
  CASE WHEN coalesce(a.outcome_ms >= newest.ms, 1) THEN a.outcome_reply END,
  served.lane, served.landed,
  coalesce(nullif(served.landed_sha,''), substr(served.ready_sha,1,7)),
  EXISTS (SELECT 1 FROM json_each('[' || a.msg_ids || ']') j JOIN session_messages m ON m.id = j.value
    WHERE coalesce(m.lane,'') = '' AND m.role = 'user'
    AND instr(m.session_file,'/sessions/')>0 AND (length(substr(m.session_file,instr(m.session_file,'/sessions/')+10)) - length(replace(substr(m.session_file,instr(m.session_file,'/sessions/')+10),'/','')))=1
    AND NOT ", ask_round!("m.text"), ")
  , served.state, served.error, served.failure_class, coalesce(a.outcome_ms > served.ended_ms, 0)
FROM user_asks a LEFT JOIN served ON served.ask = a.id AND served.rank = 1
  LEFT JOIN newest ON newest.ask = a.id
WHERE a.kind IN ('ask','complaint') AND a.status <> 'obsolete'
ORDER BY a.id DESC");

/// The most characters of a lane's recorded reason a state shows.
const REASON_CHARS: usize = 60;

/// The first non-blank line of a lane's recorded error, cut to `REASON_CHARS`.
fn reason(error: Option<String>) -> String {
    let error = error.unwrap_or_default();
    match error.lines().map(str::trim).find(|line| !line.is_empty()) {
        Some(line) => line.chars().take(REASON_CHARS).collect(),
        None => "no reason recorded".to_owned(),
    }
}

/// The tracked asks of the record. A landed lane run decides an ask's state, else one still going, else an answer
/// newer than the last ended run, else that run: `Failed` or `Cancelled` by how it ended, `Launched` when it
/// completed. An ask with no serving lane run is `Answered` when its status is `done` with a reply, else `Open`. An ask with no root user message among its messages is not listed; an `Open` one of them is
/// counted in `no_source`.
pub fn tracked(conn: &Connection) -> anyhow::Result<Tracked> {
    let mut statement = conn.prepare(TRACKED)?;
    let mut out = Tracked {
        asks: Vec::new(),
        no_source: 0,
    };
    for row in statement.query_map([], |row| {
        let status: Option<String> = row.get(3)?;
        let reply: Option<String> = row.get(4)?;
        let lane: Option<String> = row.get(5)?;
        let landed: Option<i64> = row.get(6)?;
        let lane_state: Option<String> = row.get(9)?;
        let answered_later: bool = row.get(12)?;
        let answer = reply.filter(|reply| status.as_deref() == Some("done") && !reply.is_empty());
        let state = match (lane, landed) {
            (Some(lane), Some(1)) => AskState::Landed {
                lane,
                sha: row.get(7)?,
            },
            (Some(lane), _) => match (answer, lane_state.as_deref()) {
                (Some(reply), _) if answered_later => AskState::Answered { reply },
                (_, Some("cancelled")) => AskState::Cancelled {
                    lane,
                    reason: reason(row.get(10)?),
                },
                (_, Some(ended @ ("failed" | "budget"))) => AskState::Failed {
                    lane,
                    budget: ended == "budget"
                        || row.get::<_, Option<String>>(11)?.as_deref() == Some("BUDGET"),
                    reason: reason(row.get(10)?),
                },
                _ => AskState::Launched { lane },
            },
            (None, _) => answer.map_or(AskState::Open, |reply| AskState::Answered { reply }),
        };
        let sourced: bool = row.get(8)?;
        Ok((
            sourced,
            TrackedAsk {
                ask: row.get(0)?,
                state,
                mentions: row.get(2)?,
                words: row.get(1)?,
            },
        ))
    })? {
        let (sourced, ask) = row?;
        if sourced {
            out.asks.push(ask);
        } else if ask.state == AskState::Open {
            out.no_source += 1;
        }
    }
    Ok(out)
}
