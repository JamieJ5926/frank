use anyhow::{Result, ensure};

use super::{Machine, MachinesSettings, RemoteSettings};
use crate::Settings;
use crate::build::MAX_BUILD_SLOTS;

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let machines = settings.get::<MachinesSettings>();
    let remote = settings.get::<RemoteSettings>();
    Some(match id {
        "machines" => {
            let names: Vec<String> = machines
                .list()
                .iter()
                .map(|m| {
                    let build_only = if m.build_only { " buildOnly true" } else { "" };
                    let build_slots = m.build_slots.map_or(String::new(), |n| format!(" buildSlots {n}"));
                    let memory_max = m.build_memory_max_gb.map_or(String::new(), |n| format!(" buildMemoryMaxGb {n}"));
                    let target_max = m.build_target_max_gb.map_or(String::new(), |n| format!(" buildTargetMaxGb {n}"));
                    let cache = m.build_cache_gb.map_or(String::new(), |n| format!(" buildCacheGb {n}"));
                    let disk_floor = m.build_disk_floor_gb.map_or(String::new(), |n| format!(" buildDiskFloorGb {n}"));
                    format!(
                        "{} priority {}{build_only}{build_slots}{memory_max}{target_max}{cache}{disk_floor}",
                        m.name, m.priority
                    )
                })
                .collect();
            if names.is_empty() {
                "{}".to_owned()
            } else {
                names.join(", ")
            }
        }
        "remote.unreachableGrace" => remote.unreachable_grace.to_string(),
        "remote.startTimeoutSecs" => remote.start_timeout_secs.to_string(),
        "remote.connectTimeoutSecs" => remote.connect_timeout_secs.to_string(),
        "remote.fallbackLocal" => remote.fallback_local.to_string(),
        "remote.autoPlace" => remote.auto_place.to_string(),
        "remote.localPriority" => remote.local_priority.to_string(),
        "remote.localMax" => remote.local_max.to_string(),
        "remote.placeLoadFactor" => remote.place_load_factor.to_string(),
        "remote.refusalCooldownSecs" => remote.refusal_cooldown_secs.to_string(),
        "remote.followWaitSecs" => remote.follow_wait_secs.to_string(),
        "remote.helloIntervalSecs" => remote.hello_interval_secs.to_string(),
        "remote.helloTimeoutSecs" => remote.hello_timeout_secs.to_string(),
        "remote.helloFailures" => remote.hello_failures.to_string(),
        _ => return None,
    })
}

pub fn check(settings: &Settings) -> Result<()> {
    for (name, row) in &settings.get::<MachinesSettings>().0 {
        Machine::new(name, &row.ssh, &row.socket, row.slots)?;
        Machine::validate_optional(name, row)?;
        if let Some(priority) = row.priority {
            ensure!(priority <= 1000, "machines.{name}.priority must be from 0 to 1000, got {priority}");
        }
        if let Some(build_slots) = row.build_slots {
            ensure!(
                (1..=MAX_BUILD_SLOTS).contains(&build_slots),
                "machines.{name}.buildSlots must be from 1 to {MAX_BUILD_SLOTS}, got {build_slots}"
            );
        }
        if let Some(build_memory_max_gb) = row.build_memory_max_gb {
            ensure!(
                build_memory_max_gb >= 1,
                "machines.{name}.buildMemoryMaxGb must be at least 1, got {build_memory_max_gb}"
            );
        }
        if let Some(build_target_max_gb) = row.build_target_max_gb {
            ensure!(
                build_target_max_gb >= 1,
                "machines.{name}.buildTargetMaxGb must be at least 1, got {build_target_max_gb}"
            );
        }
        if let Some(metadata_max_percent) = row.metadata_max_percent {
            ensure!(
                (1..=100).contains(&metadata_max_percent),
                "machines.{name}.metadataMaxPercent must be from 1 to 100, got {metadata_max_percent}"
            );
        }
    }
    let remote = settings.get::<RemoteSettings>();
    ensure!(remote.local_max <= 100_000, "remote.localMax must be from 0 to 100000, got {}", remote.local_max);
    ensure!(remote.local_priority <= 1000, "remote.localPriority must be from 0 to 1000, got {}", remote.local_priority);
    ensure!(
        remote.place_load_factor.is_finite() && (0.0..=64.0).contains(&remote.place_load_factor),
        "remote.placeLoadFactor must be from 0 to 64, got {}",
        remote.place_load_factor
    );
    ensure!(
        (1..=86_400).contains(&remote.unreachable_grace),
        "remote.unreachableGrace must be from 1 to 86400, got {}",
        remote.unreachable_grace
    );
    ensure!(
        (1..=86_400).contains(&remote.start_timeout_secs),
        "remote.startTimeoutSecs must be from 1 to 86400, got {}",
        remote.start_timeout_secs
    );
    ensure!(
        (1..=86_400).contains(&remote.follow_wait_secs),
        "remote.followWaitSecs must be from 1 to 86400, got {}",
        remote.follow_wait_secs
    );
    ensure!(
        remote.connect_timeout_secs >= 1,
        "remote.connectTimeoutSecs must be at least 1, got {}",
        remote.connect_timeout_secs
    );
    ensure!(
        (1..=3600).contains(&remote.hello_interval_secs),
        "remote.helloIntervalSecs must be from 1 to 3600, got {}",
        remote.hello_interval_secs
    );
    ensure!(
        (1..=600).contains(&remote.hello_timeout_secs),
        "remote.helloTimeoutSecs must be from 1 to 600, got {}",
        remote.hello_timeout_secs
    );
    ensure!(
        (1..=100).contains(&remote.hello_failures),
        "remote.helloFailures must be from 1 to 100, got {}",
        remote.hello_failures
    );
    Ok(())
}
