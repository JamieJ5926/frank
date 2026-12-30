use std::path::Path;
use std::time::Duration;

use frank_machine::machine::Sampler;
use frank_rpc::daemon::build_id;

use super::status_all::{MIB, clean_sha};

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// The landings after the last row written for the installed build. A build with no row in the
/// file says so, with the file's row count.
pub(super) fn landings_section(file: &Path) {
    let short: String = clean_sha(build_id().sha).chars().take(8).collect();
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let rows: Vec<Vec<&str>> = text
        .lines()
        .map(|line| line.split('\t').collect::<Vec<_>>())
        .filter(|fields| fields.len() >= 4)
        .collect();
    match rows
        .iter()
        .rposition(|fields| fields[2].starts_with(short.as_str()))
    {
        Some(at) => {
            let after = &rows[at + 1..];
            println!("landings since install {short}: {}", after.len());
            for fields in after {
                println!(
                    "  {}  {:<40} {}  {}",
                    fields[0], fields[1], fields[2], fields[3]
                );
            }
        }
        None => println!(
            "installed sha not in landings file: {} rows total",
            rows.len()
        ),
    }
}

pub(super) fn disk_section(agent_dir: &Path) {
    match frank_loadbalance::disk::free_disk_bytes(agent_dir) {
        Some(bytes) => println!(
            "disk free: {:.1} GiB on {}",
            bytes as f64 / GIB,
            agent_dir.display()
        ),
        None => println!("disk free: unavailable"),
    }
}

/// Swap comes from the host sampler's own reading, the one `Sampler::sample_both` makes.
pub(super) fn swap_section() {
    let host = Sampler::new(String::new(), Duration::MAX).sample_both().1;
    match (host.swap_used_bytes, host.swap_total_bytes) {
        (Some(used), Some(total)) => println!(
            "swap: {:.0} MiB used of {:.0} MiB",
            used as f64 / MIB,
            total as f64 / MIB
        ),
        _ => println!("swap: unavailable"),
    }
}
