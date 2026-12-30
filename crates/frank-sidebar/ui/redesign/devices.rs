//! The docked Devices body: the mock's Devices layout, fed from the live device cache, the build queue and the
//! cli-proxy snapshot. Each machine's block shows what runs on it (its running lanes and running builds) and what
//! waits for it (the waiting builds attributed to it). Running items take the body height left after everything
//! else, and a trimmed list ends in a `+N more` note. A reading the feed does not carry draws the mock's `n/a` or
//! `-`. No fixture is read on this path, and paint does no I/O of its own.

use std::cmp::Reverse;

use frank_types::protocol::DeviceReport;
use ratatui::Frame;
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::cpamp::{self, CpampSnapshot};
use crate::mock_design::{
    Row, Slot, Theme, build_rows, clip, count_text, device_slot, distinct_name_w, gate_text, lane_more_rows,
    lane_table, meter, paint as paint_row, queue_rows, section, with_docked_theme,
};
use crate::timestamp_label::clock_label;
use crate::ui::devices::{DeviceSnapshot, Transport};
use crate::ui::tabs::devices::{BuildRow, build_queue, keeps, queue_filter};
use crate::ui::tabs::home::{HomeBuild, HomeData, HomeDevice, HomeLane};

/// The mock's eighth-block glyphs, lowest first.
const SPARK: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

/// The machine id the feed gives a lane or build that runs on this daemon's own socket.
const LOCAL_MACHINE: &str = "local";

/// Paints the Devices body into `area`, from the tab's scroll offset.
pub(super) fn paint(frame: &mut Frame<'_>, area: Rect) {
    let mut roster = crate::ui::devices::cache().map(|cache| cache.snapshot_now()).unwrap_or_default();
    // Home is the Socket transport. The sort is stable, so the feed's order holds for the other machines.
    roster.sort_by_key(|device| !matches!(device.config.transport, Transport::Socket));
    let mut queue = crate::ui::tabs::home::live_data().unwrap_or_default();
    let tickets = build_queue();
    // The feed's own builds carry each build's owner; only a queue the feed did not send is mapped from its tickets.
    if queue.builds.is_none() {
        queue.builds = tickets.as_ref().map(|rows| rows.iter().cloned().map(|row| build_ticket(row, &queue.lanes)).collect());
    }
    queue.devices = roster.iter().map(|device| home_device(device, queue.builds.as_deref())).collect();
    let proxy = cpamp::shared();
    let w = usize::from(area.width);
    with_docked_theme(|th| {
        let (summary, blocks) = device_blocks(th, &roster, &queue, w);
        let queue_part = filtered_queue_rows(th, &queue, tickets.as_deref(), w);
        // The snapshot is read from the usage log database, which says neither whether the proxy process is up
        // nor how many requests are in flight, so both are `-`. With no snapshot there is no PROXY section at all.
        let proxy_part = match proxy.as_deref() {
            Some(snapshot) => vec![
                Row::new(),
                section(th, "PROXY", &format!("cli-proxy - · - requests in flight · {} today", snapshot.today.calls)),
                last_error_row(th, proxy.as_deref()),
            ],
            None => Vec::new(),
        };
        // Every fixed row is counted first; each machine then takes a fair share of the body height left, with the
        // share it does not use rolling to the next machine.
        let fixed = 1
            + queue_part.len()
            + proxy_part.len()
            + blocks.iter().map(|block| block.head.len() + block.tail.len()).sum::<usize>();
        let mut budget = usize::from(area.height).saturating_sub(fixed);
        let mut rows = vec![summary];
        let block_count = blocks.len();
        for (index, block) in blocks.into_iter().enumerate() {
            let left = block_count - index;
            let mut share = if left > 0 { budget / left } else { 0 };
            let before = share;
            let items = running_rows(th, &block.lanes, block.builds, &mut share, w);
            budget = budget.saturating_sub(before - share);
            rows.extend(block.head);
            rows.extend(items);
            rows.extend(block.tail);
        }
        rows.extend(queue_part);
        rows.extend(proxy_part);
        let Some(active) = crate::ui::strip::index_of("devices") else {
            return;
        };
        // Every row is painted off screen, so the tab's shared scroll can show any window of them.
        let height = u16::try_from(rows.len()).unwrap_or(u16::MAX);
        let page = Rect::new(0, 0, area.width, height);
        let mut scratch = Buffer::empty(page);
        for (y, row) in (0..height).zip(&rows) {
            paint_row(&mut scratch, th, page, y, row);
        }
        let lines: Vec<Line<'static>> = scratch.content.chunks(w.max(1)).map(owned_line).collect();
        crate::ui::tabs::paint_rows(frame, area, active, &lines);
    });
}

/// The QUEUE box under the Devices tab's filter. While the filter line is open or holds text it is drawn under
/// the header and only the tickets it keeps are listed; the header still counts every ticket, as classic does.
fn filtered_queue_rows(th: &Theme, queue: &HomeData, tickets: Option<&[BuildRow]>, w: usize) -> Vec<Row> {
    let mut rows = queue_rows(th, queue, w);
    let (typed, editing) = queue_filter();
    if !editing && typed.is_empty() {
        return rows;
    }
    if !typed.is_empty() {
        let needle = typed.to_lowercase();
        // The feed's resolved builds keep their owner, so they are filtered as they are. Tickets are mapped only when
        // no resolved builds exist.
        let kept: Option<Vec<HomeBuild>> = match (&queue.builds, tickets) {
            (Some(builds), _) => Some(
                builds
                    .iter()
                    .filter(|build| {
                        let text = format!("{} {} {}", build.lane, build.command, build.machine.as_deref().unwrap_or_default())
                            .to_lowercase();
                        text.contains(&needle)
                    })
                    .cloned()
                    .collect(),
            ),
            (None, Some(tickets)) => Some(
                tickets.iter().filter(|row| keeps(row, &needle)).cloned().map(|row| build_ticket(row, &queue.lanes)).collect(),
            ),
            (None, None) => None,
        };
        if let Some(kept) = kept {
            let none = kept.is_empty();
            let mut shown = queue_rows(th, &HomeData { builds: Some(kept), ..queue.clone() }, w);
            // The first row is the section header.
            shown[0] = rows.swap_remove(0);
            if none {
                shown.push(Row::new().s(" no live build tickets", th.fg(Slot::Faint)));
            }
            rows = shown;
        }
    }
    let cursor = if editing { "_" } else { "" };
    rows.insert(1, Row::new().s(" filter ", th.fg(Slot::Label)).s(format!("{typed}{cursor}"), th.fg(Slot::Value)));
    rows
}

/// One painted buffer row as an owned line: neighbouring cells of one style share a span, and the cells a wide
/// glyph covers are skipped. A `Reset` colour stays unset, so the frame's own colour shows through.
fn owned_line(cells: &[Cell]) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut x = 0;
    while let Some(cell) = cells.get(x) {
        let mut style = Style::default().add_modifier(cell.modifier);
        if cell.fg != Color::Reset {
            style = style.fg(cell.fg);
        }
        if cell.bg != Color::Reset {
            style = style.bg(cell.bg);
        }
        let symbol = cell.symbol();
        match spans.last_mut() {
            Some(span) if span.style == style => span.content.to_mut().push_str(symbol),
            _ => spans.push(Span::styled(symbol.to_owned(), style)),
        }
        x += symbol.width().max(1);
    }
    Line::from(spans)
}

/// One machine's rows on the Devices tab: its header, meters and any error (`head`), its running lanes and builds
/// (`lanes`, `builds`, shown as the body height allows), and its waiting builds with the blank row after them
/// (`tail`).
struct Block<'a> {
    head: Vec<Row>,
    /// This machine's running lanes, longest running first.
    lanes: Vec<&'a HomeLane>,
    /// This machine's running builds, longest held first.
    builds: Vec<HomeBuild>,
    tail: Vec<Row>,
}

/// The DEVICES section's summary row, then each machine's block in the roster's order. A machine's header counts its
/// running lanes and its gate builds; an empty roster draws the waiting line instead.
fn device_blocks<'a>(th: &Theme, devices: &[DeviceSnapshot], queue: &'a HomeData, w: usize) -> (Row, Vec<Block<'a>>) {
    if devices.is_empty() {
        return (section(th, "DEVICES", "waiting for the daemon feed"), Vec::new());
    }
    // The daemon always marks this machine reachable, so it is up only once its report is in.
    let up = devices.iter().filter(|device| device.reachable && device.report.is_some()).count();
    let hot = devices.iter().filter(|device| cpu_percent(device).is_some_and(|pct| pct >= 85.0)).count();
    let summary = section(th, "DEVICES", &format!("{up} up · {hot} hot"));
    let bar_w = w.saturating_sub(34).clamp(6, 40);
    // Each machine's running agent lanes (the daemon's running-lane predicate, not Home's presentation state): its
    // header counts them and its block lists them.
    let here: Vec<Vec<&'a HomeLane>> = devices
        .iter()
        .map(|device| {
            if !device.reachable {
                return Vec::new();
            }
            queue
                .lanes
                .iter()
                .filter(|lane| lane.running && lane.counted && on_machine(lane.machine.as_deref(), device))
                .collect()
        })
        .collect();
    // Each header's running and gate counts. An unreachable machine's are absent and draw `-`.
    let counts: Vec<(String, String)> = devices
        .iter()
        .zip(&here)
        .map(|(device, lanes)| {
            let home = matches!(device.config.transport, Transport::Socket);
            let running = device.reachable.then_some(lanes.len()).and_then(|n| u32::try_from(n).ok());
            let gate_slots = device.report.as_ref().filter(|_| device.reachable).and_then(|report| report.gate_slots);
            let gate = gate_text(
                gate_slots.map(|(used, _)| used),
                gate_slots.map(|(_, total)| total),
                HomeBuild::gate_queued(queue.builds.as_deref(), &device.config.name, home),
            );
            (format!("{} running · {gate}", count_text(running)), gate)
        })
        .collect();
    // As on Home, names stay telling their machines apart: the gap before the counts narrows first, then the
    // running count is dropped from every header, and only then is a name cut further.
    let names: Vec<&str> = devices.iter().map(|device| device.name.as_str()).collect();
    let name_w = names.iter().map(|name| name.width() + 1).max().unwrap_or(0);
    let floor = distinct_name_w(&names, name_w).saturating_sub(1);
    let fits = |gap: usize| {
        devices.iter().zip(&counts).all(|(device, (full, _))| {
            let mark = if matches!(device.config.transport, Transport::Socket) { " ⌂".width() } else { 0 };
            device.name.width().min(floor) + mark + gap + full.width() <= w
        })
    };
    let gap = if fits(2) { 2 } else { 1 };
    let show_running = fits(gap);
    // Each waiting build's one owning device, decided once across the roster; a build no device owns draws under none.
    let waiting_claims: Vec<(Option<usize>, &HomeBuild)> = queue
        .builds
        .iter()
        .flatten()
        .filter(|build| !build.running)
        .map(|build| (waiting_owner(build, &queue.lanes, devices), build))
        .collect();
    let mut blocks = Vec::new();
    let mut peers = 0;
    for (index, ((device, (full, gate)), mut lanes)) in devices.iter().zip(counts).zip(here).enumerate() {
        let home = matches!(device.config.transport, Transport::Socket);
        let slot = device_slot(home, &mut peers);
        // An unreachable machine's readings are absent: its meters draw `n/a`.
        let report = device.report.as_ref().filter(|_| device.reachable);
        let cpu = cpu_percent(device).map(|pct| pct as u32);
        let mem = report.and_then(mem_percent);
        let gpu = report.and_then(|report| report.gpu.as_ref()).and_then(|gpu| gpu.util_pct.map(|pct| pct.clamp(0.0, 100.0) as u32));
        let disk = report.and_then(disk_percent);
        let counts = if show_running { full } else { gate };
        // The counts stay whole: this machine's label drops its words first, then the device name is cut.
        let room = w.saturating_sub(gap + counts.width());
        let label = match home {
            true if device.name.width() + " ⌂ this machine".width() <= room => " ⌂ this machine",
            true => " ⌂",
            false => "",
        };
        let name = format!("{}{label}", clip(&device.name, room.saturating_sub(label.width())));
        let mut head = vec![
            Row::new()
                .s(name, th.bold(slot))
                .sp(gap)
                .s(counts, th.fg(Slot::Label))
                .sp(1)
                .rule(th.fg(Slot::Border)),
        ];
        let mut spark = (w >= 60 && cpu.is_some()).then(|| sparkline(&device.history.cpu)).flatten();
        for (label, pct) in [("cpu", cpu), ("mem", mem), ("gpu", gpu), ("dsk", disk)] {
            let mut row = Row::new().sp(2).join(meter(th, label, pct, bar_w));
            if label == "cpu" && let Some(glyphs) = spark.take() {
                row = row.s(glyphs, th.fg(Slot::MeterCool));
            }
            head.push(row);
        }
        head.extend(top_process_row(th, device));
        if !device.reachable {
            if let Some(error) = &device.error {
                head.push(Row::new().s(format!("  {error}"), th.fg(Slot::StFail)));
            }
            if let Some(clock) = clock_label(device.last_ok_ms) {
                head.push(Row::new().s(format!("  last ok {clock}"), th.fg(Slot::Label)));
            }
            blocks.push(Block { head, lanes: Vec::new(), builds: Vec::new(), tail: vec![Row::new()] });
            continue;
        }
        lanes.sort_by_key(|lane| Reverse(lane.running_secs.unwrap_or(0)));
        // A machine's own rows leave its name out: each build's machine is cleared before the build rows draw it.
        let mut builds: Vec<HomeBuild> = queue
            .builds
            .iter()
            .flatten()
            .filter(|build| build.running && on_machine(build.machine.as_deref(), device))
            .cloned()
            .map(|build| HomeBuild { machine: None, ..build })
            .collect();
        builds.sort_by_key(|build| Reverse(build.held_secs.unwrap_or(0)));
        let waiting: Vec<HomeBuild> = waiting_claims
            .iter()
            .filter(|(owner, _)| *owner == Some(index))
            .map(|(_, build)| HomeBuild { machine: None, ..(*build).clone() })
            .collect();
        let mut tail = Vec::new();
        if !waiting.is_empty() {
            tail = build_rows(th, &HomeData { builds: Some(waiting), ..HomeData::default() }, w, 16, |_| true);
        }
        tail.push(Row::new());
        blocks.push(Block { head, lanes, builds, tail });
    }
    (summary, blocks)
}

/// The rendered rows of `builds`, as the QUEUE draws them: each ticket whole, in order, one or two rows apiece.
fn build_rows_of(th: &Theme, builds: &[HomeBuild], w: usize) -> Vec<Row> {
    build_rows(th, &HomeData { builds: Some(builds.to_vec()), ..HomeData::default() }, w, 16, |_| true)
}

/// A machine's running items: its lanes as the lane table, then its builds, within `budget` rows. A list that does
/// not fit keeps the lanes first, then the builds in order, each build ticket whole; the `+N more` note for what is
/// left out takes one row. A machine with no room for a lane and its header, or for one build ticket, draws nothing.
/// The rows never exceed `budget`, and `budget` is left with the rows this call did not use.
fn running_rows(th: &Theme, lanes: &[&HomeLane], builds: Vec<HomeBuild>, budget: &mut usize, w: usize) -> Vec<Row> {
    let cap = *budget;
    if cap == 0 || (lanes.is_empty() && builds.is_empty()) {
        return Vec::new();
    }
    // A lane table is its header plus one row per shown lane; no lane means no header.
    let table_rows = |shown: usize| if shown == 0 { 0 } else { 1 + shown };
    let all_builds = build_rows_of(th, &builds, w);
    if table_rows(lanes.len()) + all_builds.len() <= cap {
        let mut rows = if lanes.is_empty() { Vec::new() } else { lane_table(th, lanes, lanes.len(), w, true).0 };
        rows.extend(all_builds);
        *budget = cap - rows.len();
        return rows;
    }
    // The `+N more` note takes one row; the lanes and their header take the next, then the builds.
    let room = cap - 1;
    let shown_lanes = if lanes.is_empty() || room < 2 { 0 } else { lanes.len().min(room - 1) };
    let (table, columns) =
        if lanes.is_empty() { (Vec::new(), Vec::new()) } else { lane_table(th, lanes, shown_lanes, w, true) };
    let mut rows = if shown_lanes > 0 { table } else { Vec::new() };
    let room = room - rows.len();
    let (mut shown_builds, mut built) = (0, Vec::new());
    for count in 1..=builds.len() {
        let next = build_rows_of(th, &builds[..count], w);
        if next.len() > room {
            break;
        }
        shown_builds = count;
        built = next;
    }
    rows.extend(built);
    let hidden = lanes.len() - shown_lanes + builds.len() - shown_builds;
    rows.extend(lane_more_rows(th, hidden, &columns, w, true));
    *budget = cap - rows.len();
    rows
}

/// The names a machine answers to in the feed: its display name, its config name, its ssh host and its configured
/// `[machines.<name>]` key, and `local` for the Socket transport. An empty name matches nothing.
fn device_names(device: &DeviceSnapshot) -> impl Iterator<Item = &str> {
    let local = matches!(device.config.transport, Transport::Socket).then_some(LOCAL_MACHINE);
    [
        Some(device.name.as_str()),
        Some(device.config.name.as_str()),
        device.config.ssh_host.as_deref(),
        device.machine_key.as_deref(),
        local,
    ]
        .into_iter()
        .flatten()
        .filter(|name| !name.is_empty())
}

/// Whether a machine field the feed sends names `device`.
fn on_machine(machine: Option<&str>, device: &DeviceSnapshot) -> bool {
    machine.is_some_and(|machine| device_names(device).any(|name| name == machine))
}

/// The index of the one roster device a waiting build belongs to: the machine the ticket names, else the machine its
/// reason names, else the machine of the lane that owns it. The reason check runs across the whole roster before the
/// owner lookup, so a routed build whose reason names its target (before the ticket has a machine) belongs only to
/// that machine; the owner applies only when the reason names no device. None when none of those is on the roster.
fn waiting_owner(build: &HomeBuild, lanes: &[HomeLane], devices: &[DeviceSnapshot]) -> Option<usize> {
    if build.machine.is_some() {
        return devices.iter().position(|device| on_machine(build.machine.as_deref(), device));
    }
    if let Some(reason) = build.reason.as_deref()
        && let Some(index) = devices.iter().position(|device| device_names(device).any(|name| reason.contains(name)))
    {
        return Some(index);
    }
    let lane = build.owner.as_deref().and_then(|owner| lanes.iter().find(|lane| lane.name == owner))?;
    devices.iter().position(|device| on_machine(lane.machine.as_deref(), device))
}

/// A hot machine's busiest process under its meters: `top` and the process name, then its CPU percent. None unless
/// the CPU is at 85% or more and the report's first process has a name and a positive CPU reading.
fn top_process_row(th: &Theme, device: &DeviceSnapshot) -> Option<Row> {
    if !cpu_percent(device).is_some_and(|pct| pct >= 85.0) {
        return None;
    }
    let process = device
        .report
        .as_ref()?
        .processes
        .first()
        .filter(|process| !process.name.is_empty() && process.cpu_pct.is_finite() && process.cpu_pct > 0.0)?;
    Some(
        Row::new()
            .sp(2)
            .s("top ", th.fg(Slot::Label))
            .s(process.name.as_str(), th.fg(Slot::Value))
            .s(format!(" {:.0}%", process.cpu_pct), th.fg(Slot::Label)),
    )
}

/// A machine's CPU percent from its live reading; `None` while it is unreachable or no reading has come in.
fn cpu_percent(device: &DeviceSnapshot) -> Option<f64> {
    if !device.reachable {
        return None;
    }
    device.history.cpu.last().map(|fraction| fraction.clamp(0.0, 1.0) * 100.0)
}

/// The last 16 CPU samples as eighth-block glyphs, oldest first; `None` when there is no sample.
fn sparkline(samples: &[f64]) -> Option<String> {
    if samples.is_empty() {
        return None;
    }
    let recent = &samples[samples.len().saturating_sub(16)..];
    Some(
        recent
            .iter()
            .map(|fraction| {
                let pct = (fraction.clamp(0.0, 1.0) * 100.0) as usize;
                SPARK[(pct * 8 / 100).min(7)]
            })
            .collect(),
    )
}

/// `used` as a percent of `total`, rounded down and never above 100.
fn percent_of(used: u64, total: u64) -> u32 {
    (used.saturating_mul(100) / total).min(100) as u32
}

fn mem_percent(report: &DeviceReport) -> Option<u32> {
    (report.mem_total_bytes > 0).then(|| percent_of(report.mem_used_bytes, report.mem_total_bytes))
}

/// The disk the device view reads: the `/` mount, else the largest disk.
fn disk_percent(report: &DeviceReport) -> Option<u32> {
    let disk = report
        .disks
        .iter()
        .find(|disk| disk.mount == "/")
        .or_else(|| report.disks.iter().max_by_key(|disk| disk.total_bytes))?;
    (disk.total_bytes > 0).then(|| percent_of(disk.total_bytes.saturating_sub(disk.free_bytes), disk.total_bytes))
}

/// One device as the Home queue's capacity reads it: its gate slots, its queued gate builds and whether it is
/// this machine.
fn home_device(device: &DeviceSnapshot, builds: Option<&[HomeBuild]>) -> HomeDevice {
    let home = matches!(device.config.transport, Transport::Socket);
    let gate_slots = device.report.as_ref().filter(|_| device.reachable).and_then(|report| report.gate_slots);
    HomeDevice {
        name: device.name.clone(),
        home,
        reachable: device.reachable,
        reported: device.report.is_some(),
        cpu: None,
        mem: None,
        gpu: None,
        disk: None,
        gate_run: gate_slots.map(|(used, _)| used),
        gate_total: gate_slots.map(|(_, total)| total),
        gate_queued: HomeBuild::gate_queued(builds, &device.config.name, home),
    }
}

/// One build-slot ticket as a QUEUE row: a held ticket shows its run time, a waiting one its wait. Its owner is the
/// lane the holder names, found in `lanes` by id or by name; None when no lane does.
fn build_ticket(row: BuildRow, lanes: &[HomeLane]) -> HomeBuild {
    let running = row.held_secs.is_some();
    let status = match (row.held_secs, row.waited_secs) {
        (Some(held), _) => format!("running {}", duration(held)),
        (None, Some(waited)) => match &row.reason {
            Some(reason) => format!("waiting {}, {reason}", duration(waited)),
            None => format!("waiting {}", duration(waited)),
        },
        (None, None) => "-".to_owned(),
    };
    let owner = lanes.iter().find(|lane| lane.id == row.holder || lane.name == row.holder).map(|lane| lane.name.clone());
    HomeBuild {
        lane: row.holder,
        command: row.command,
        status,
        running,
        machine: row.machine,
        owner,
        held_secs: row.held_secs,
        reason: row.reason,
        waited_secs: row.waited_secs,
    }
}

/// A ticket's time in Home's form: `2.0s` under ten seconds, else `m:ss`, or `h:mm:ss` from an hour. A copy of
/// `duration` in frank-chat's `sidebar_feed/home.rs`, which this crate cannot reach.
fn duration(secs: u64) -> String {
    if secs < 10 {
        return format!("{secs}.0s");
    }
    match secs / 3600 {
        0 => format!("{}:{:02}", secs / 60, secs % 60),
        hours => format!("{hours}:{:02}:{:02}", secs / 60 % 60, secs % 60),
    }
}

/// The newest cli-proxy request whose status is not 2xx, as its clock, provider, status and model; `-` when none.
fn last_error_row(th: &Theme, proxy: Option<&CpampSnapshot>) -> Row {
    let failed = proxy.and_then(|snapshot| snapshot.requests.iter().find(|request| !(200..=299).contains(&request.status)));
    let label = Row::new().s(" last error  ", th.fg(Slot::Label));
    match failed {
        Some(request) => {
            let clock = clock_label(u64::try_from(request.ts_ms).ok()).unwrap_or_else(|| "-".to_owned());
            label.s(format!("{clock} {} {} {}", request.provider, request.status, request.model), th.fg(Slot::StFail))
        }
        None => label.s("-", th.fg(Slot::Faint)),
    }
}
