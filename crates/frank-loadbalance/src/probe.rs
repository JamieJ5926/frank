//! The one-shot remote machine probe: one shell script that runs over ssh and reports keyed
//! records on Linux and Darwin, and the parser for the pause, anonymous memory, claim and live
//! build figures it carries.

use crate::state::{paused_now, MachineState};

/// The one-shot probe script. Linux reads `/proc`, `/sys/fs/cgroup` and `nproc`; Darwin reads
/// `sysctl` and `vm_stat`, because `/proc` and `nproc` do not exist there. `state_record` is the
/// machine's balance state as [`state_record`] renders it; the script prints it ahead of the host
/// samples. An empty record, as `remote::script` passes, prints no state line.
pub fn script(state_record: &str, gpu_query: &str) -> String {
    let state_record = shell_quote(state_record);
    SCRIPT
        .replace("__STATE_RECORD__", &state_record)
        .replace("__GPU_QUERY__", gpu_query)
}

/// The balance state lines the probe prints ahead of the host samples: `pause builds=<0|1>
/// lanes=<0|1>` when the machine is draining (both `1`) or holds a live pause (the pause's own
/// flags), and `claims <cpu> <ram_kb>` when it holds live claims (the summed cores and RAM in kB
/// of claims live at `now_unix`). An empty state gives an empty record.
pub fn state_record(state: &MachineState, now_unix: u64) -> String {
    let mut records = String::new();
    if state.drain.is_some() {
        records.push_str("pause builds=1 lanes=1\n");
    } else if paused_now(state, now_unix) {
        if let Some(pause) = &state.pause {
            records.push_str(&format!(
                "pause builds={} lanes={}\n",
                u8::from(pause.builds),
                u8::from(pause.lanes)
            ));
        }
    }
    let live = state.live_claims(now_unix);
    let cpu: u64 = live.iter().map(|claim| u64::from(claim.cpu)).sum();
    let ram_gb: u64 = live.iter().map(|claim| u64::from(claim.ram_gb)).sum();
    if cpu > 0 || ram_gb > 0 {
        records.push_str(&format!("claims {cpu} {}\n", ram_gb * 1024 * 1024));
    }
    records
}

/// What the probe adds beyond the host sampler's records. `anon_kb` is the anonymous memory of the
/// live build scopes in kB (on Darwin, which has no scopes, the footprint of the `cargo` and
/// `rustc` process trees); `live_builds` is how many scopes that is; `paused` is set for a live
/// pause that stops builds or for a drain (`builds=1`), so a lanes-only pause leaves builds
/// admitted; `claim_cpu` and `claim_ram_kb` are the summed claims' cores and RAM in kB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProbeFacts {
    pub paused: bool,
    pub anon_kb: u64,
    pub live_builds: u64,
    pub claim_cpu: u64,
    pub claim_ram_kb: u64,
}

/// Reads the `pause`, `claims`, `anon` and `builds` records out of one probe frame. Missing records
/// leave their field at zero; a `pause` record sets `paused` only when its `builds=1`.
pub fn parse(text: &str) -> ProbeFacts {
    let mut facts = ProbeFacts::default();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("pause") => {
                facts.paused = fields
                    .find_map(|field| field.strip_prefix("builds="))
                    .is_some_and(|value| value == "1");
            }
            Some("claims") => {
                if let Some(cpu) = fields.next().and_then(|value| value.parse().ok()) {
                    facts.claim_cpu = cpu;
                }
                if let Some(kb) = fields.next().and_then(|value| value.parse().ok()) {
                    facts.claim_ram_kb = kb;
                }
            }
            Some("anon") => {
                if let Some(kb) = fields.next().and_then(|value| value.parse().ok()) {
                    facts.anon_kb = kb;
                }
            }
            Some("builds") => {
                if let Some(count) = fields.next().and_then(|value| value.parse().ok()) {
                    facts.live_builds = count;
                }
            }
            _ => {}
        }
    }
    facts
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

// The cgroup scopes are found with `find` rather than a glob: an unmatched glob aborts a zsh
// remote shell, while `find` simply returns no files.
const SCRIPT: &str = r#"state=__STATE_RECORD__
if test -n "$state"; then printf '%s\n' "$state"; fi
case "$(uname -s)" in
  Darwin)
    sysctl -n vm.loadavg | awk '{printf "loadavg %s %s %s\n", $2, $3, $4}'
    echo "cores $(sysctl -n hw.ncpu)"
    sysctl -n hw.memsize | awk '{printf "mem MemTotal: %d kB\n", $1 / 1024}'
    vm_stat | awk '/page size of/ {ps = $8} /^Pages (free|inactive):/ {p += $NF} END {printf "mem MemAvailable: %d kB\n", p * ps / 1024}'
    top -l 2 -s 1 -o cpu -stats pid,ppid,mem,cpu,command | awk '
/^Processes:/ {s++}
/^CPU usage:/ && s == 2 {c = 100 - $7; have = 1}
$1 ~ /^[0-9]+$/ && s == 2 {v=$3; sub(/[+-]$/,"",v); u=substr(v,length(v)); k = u=="G" ? v*1048576 : u=="M" ? v*1024 : u=="K" ? v+0 : v/1024; par[$1]=$2; kb[$1]=k; name=$5; for (i=6; i<=NF; i++) name=name " " $i; if ($5=="cargo" || $5=="rustc") root[$1]=1; if (name != "top" && t < 4) {printf "top %s %s %s %d\n", $1, name, $4, k; t++}}
END {for (p in par) for (q=p; (q in par) && q>1; q=par[q]) if (q in root) {a+=kb[p]; break} printf "anon %d\n", a; if (have) printf "cpu %.1f\n", c}'
    netstat -ibn | awk '$3 ~ /^<Link#/ && $1 !~ /^lo/ {printf "net %s: %s 0 0 0 0 0 0 0 %s\n", $1, $(NF-4), $(NF-1)}'
    df -kP / | sed 's/^/df /'
    echo "procs $(ps -e | wc -l)"
    ;;
  *)
    grep '^cpu ' /proc/stat | sed 's/^/stat /'
    grep '^cpu[0-9]' /proc/stat | sed 's/^/core /'
    echo "loadavg $(cut -d' ' -f1-3 /proc/loadavg)"
    echo "cores $(nproc)"
    grep -E '^(MemTotal|MemAvailable|Cached|SwapTotal|SwapFree):' /proc/meminfo | sed 's/^/mem /'
    sed 's/^/psi /' /proc/pressure/cpu 2>/dev/null
    find /sys/fs/cgroup/user.slice -path '*/app.slice/frank-build-*.scope/memory.stat' -type f -exec awk '$1 == "anon" {s += $2} END {printf "%d\n", s / 1024}' {} + 2>/dev/null | awk '{s += $1} END {print "anon " (s + 0)}'
    find /sys/fs/cgroup/user.slice -path '*/app.slice/frank-build-*.scope/memory.stat' -type f 2>/dev/null | awk 'END {print "builds " NR}'
    tail -n +3 /proc/net/dev | sed 's/^/net /'
    df -kP / | sed 's/^/df /'
    echo "procs $(ps -e | wc -l)"
    ps -eo pid,comm,pcpu,rss --sort=-pcpu --no-headers | head -n 4 | sed 's/^/top /'
    if command -v nvidia-smi >/dev/null 2>&1; then nvidia-smi __GPU_QUERY__ --format=csv,noheader,nounits 2>/dev/null | sed 's/^/gpu /'; fi
    ;;
esac"#;
