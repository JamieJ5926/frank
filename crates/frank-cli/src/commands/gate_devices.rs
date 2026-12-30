use std::path::Path;

use anyhow::Result;
use frank_loadbalance::local::{
    accepts_gate, first_available, gate_capacity, gate_occupancy, load_average,
};
use frank_loadbalance::disk::free_disk_bytes;
use frank_settings::{self, devices};
use serde_json::json;

use frank_tui::table::{Align, lines};

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

pub fn run(settings: &frank_settings::Settings, agent_dir: &Path, json: bool) -> Result<()> {
    let roster = devices::roster(settings, agent_dir)?;
    // The held count reads the same slot records the Gates tab reads, so a held slot is one
    // `tools/build-slot.sh` claim, local or remote.
    let slot_dir = frank_settings::gate::slot_dir(settings, agent_dir)?;
    let disk_bytes = free_disk_bytes(roster.lock_dir()).or_else(|| free_disk_bytes(Path::new("/")));
    let disk = one_decimal(disk_bytes.map(|bytes| bytes as f64 / GIB))?;
    let load = one_decimal(load_average())?;

    let mut text_rows = Vec::new();
    let mut json_devices = Vec::new();
    for device in roster.devices() {
        let capacity = gate_capacity(device.slots);
        let held = gate_occupancy(&slot_dir);
        let name = roster.row_name(device);
        text_rows.push(vec![
            name.to_owned(),
            format!("slots {held}/{capacity}"),
            match &disk {
                Some((text, _)) => format!("disk {text} GiB free"),
                None => "disk - GiB free".to_owned(),
            },
            match &load {
                Some((text, _)) => format!("load {text}"),
                None => "load -".to_owned(),
            },
        ]);
        json_devices.push(json!({
            "name": name,
            "held": held,
            "capacity": capacity,
            "diskFreeGib": disk.as_ref().map(|(_, value)| value),
            "load": load.as_ref().map(|(_, value)| value),
            "accepts": accepts_gate(held, capacity),
        }));
    }

    let next = first_available(roster.devices(), |device| {
        let capacity = gate_capacity(device.slots);
        let held = gate_occupancy(&slot_dir);
        Some((held, capacity))
    });
    let next_name = next.map(|device| roster.row_name(device));

    if json {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "devices": json_devices,
                "next": next_name,
            }))?
        );
    } else {
        for line in lines(&text_rows, &[Align::Left; 4]) {
            println!("{line}");
        }
    }
    Ok(())
}

/// The value formatted to one decimal, with the parsed token so JSON matches the text exactly.
fn one_decimal(value: Option<f64>) -> Result<Option<(String, f64)>> {
    value
        .map(|value| {
            let text = format!("{value:.1}");
            let parsed: f64 = text.parse()?;
            Ok((text, parsed))
        })
        .transpose()
}
