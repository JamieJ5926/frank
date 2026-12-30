//! The Agents tab's machine tag: the label a lane row ends with (`machine_tag`), its column two cells right of the
//! model (`model_end`), and its cut: a machine name is cut to `MACHINE_MIN` before the model is cut, both by
//! `cut_labels`. `agents.rs` declares this module and draws the tag on each row (`row_parts`, `fit_body`, `draw_row`).
//! `machines_text` is the per-machine breakdown of the running count that the Agents header and Home draw.

use std::collections::{BTreeMap, BTreeSet};

use frank_fmt::Running;

use super::Columns;
use crate::ui::devices::{DeviceSnapshot, Transport};

/// The machine id the feed gives a lane that runs on this machine (`frank_settings::devices::LOCAL_ID`).
const LOCAL_MACHINE: &str = "local";

/// This machine in the devices reading: the device the feed reaches over its socket, not over ssh. Its `name` is the
/// daemon's `machine.name`, or `local` when that is unset. `None` until a reading has landed.
pub(super) fn local_device() -> Option<DeviceSnapshot> {
    let snapshots = crate::ui::devices::cache()?.snapshot_now();
    snapshots.into_iter().find(|snapshot| matches!(snapshot.config.transport, Transport::Socket))
}

/// The machine tag a row ends with: `⌂` for this machine, the machine's name for another, empty when the machine is
/// unknown (empty). A lane on this machine carries `local`, or `here`, the name the devices reading gives this machine:
/// the daemon names its own lanes by `machine.name` once that is set.
pub(super) fn machine_tag(machine: &str, here: Option<&str>) -> String {
    match machine {
        "" => String::new(),
        name if name == LOCAL_MACHINE || Some(name) == here => "⌂".to_owned(),
        name => name.to_owned(),
    }
}

/// Where the running lanes run, ` · 12 here · 16 build-host`: this machine first, the others by name. Empty when nothing
/// runs or when a running lane names no machine, never a partial figure.
pub(crate) fn machines_text(count: &Running) -> String {
    if count.machines.is_empty() || count.machines.values().sum::<usize>() != count.total() {
        return String::new();
    }
    let device = local_device();
    let here = device.as_ref().map(|device| device.name.as_str());
    let is_here = |name: &str| name == LOCAL_MACHINE || Some(name) == here;
    let local: usize = count.machines.iter().filter(|(name, _)| is_here(name)).map(|(_, lanes)| lanes).sum();
    let others = count.machines.iter().filter(|(name, _)| !is_here(name));
    (local > 0)
        .then(|| format!(" · {local} here"))
        .into_iter()
        .chain(others.map(|(name, lanes)| format!(" · {lanes} {name}")))
        .collect()
}

/// The narrowest a machine name is cut to, once the model is shortened and before the model is cut. A machine tag is never
/// dropped.
pub(super) const MACHINE_MIN: usize = 5;

/// The forms a label can be cut to `cells` cells in, shortest first: the label cut by graphemes (the fallback when no `-`
/// boundary fits), each prefix that ends before a `-` with `…`, then the label whole. `cut_labels` takes the last that fits.
fn label_forms(label: &str, cells: usize) -> Vec<String> {
    if crate::ui::kit::cell_width(label) <= cells {
        return vec![label.to_owned()];
    }
    let mut options = vec![crate::ui::kit::cut(label, cells)];
    options.extend(label.match_indices('-').map(|(at, _)| format!("{}…", &label[..at])));
    options.push(label.to_owned());
    options
}

/// Every label cut to at most `cells` cells, as `label_forms` cuts it. Two different labels cut to one form each keep one
/// more segment, so no two models draw the same label.
pub(super) fn cut_labels(labels: &[String], cells: usize) -> Vec<String> {
    let sources: Vec<&str> = labels.iter().map(String::as_str).collect::<BTreeSet<_>>().into_iter().collect();
    let options: Vec<Vec<String>> = sources.iter().map(|source| label_forms(source, cells)).collect();
    let mut pick: Vec<usize> = options
        .iter()
        .map(|forms| forms.iter().rposition(|form| crate::ui::kit::cell_width(form) <= cells).unwrap_or(0))
        .collect();
    let cut: Vec<String> = loop {
        let forms: Vec<&str> = options.iter().zip(&pick).map(|(forms, &at)| forms[at].as_str()).collect();
        let mut bumped = false;
        for i in 0..forms.len() {
            for j in i + 1..forms.len() {
                if forms[i] == forms[j] {
                    for k in [i, j] {
                        if pick[k] + 1 < options[k].len() {
                            pick[k] += 1;
                            bumped = true;
                        }
                    }
                }
            }
        }
        if !bumped {
            break forms.into_iter().map(str::to_owned).collect();
        }
    };
    let by_source: BTreeMap<&str, String> = sources.into_iter().zip(cut).collect();
    labels.iter().map(|label| by_source[label.as_str()].clone()).collect()
}

/// The cell the model column ends at: two cells short of the machine column when a row draws a machine tag, else the
/// bar's edge.
pub(super) fn model_end(frame: &Columns, width: usize) -> usize {
    let tail = width.saturating_sub(frame.bar);
    if frame.machine > 0 { tail.saturating_sub(frame.machine + 2) } else { tail }
}

