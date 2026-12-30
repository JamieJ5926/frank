//! The `[machines.<name>]` tables: the other devices a root session may host lanes on.
//!
//! Each table names one machine: the ssh destination Frank reaches it by, the absolute path of that
//! machine's daemon socket (a path on that machine, never sent on the wire), and how many lanes it
//! runs at once. The tables are a closed set of typed `Machine` values; every consumer reads
//! `MachinesSettings::list` and never walks the raw table.
//!
//! Source: old Frank `crates/frank_daemon/src/peer_config.rs` (named peers with a socket and a
//! capacity); herdr's saved-machine registry (a name, an ssh target, no silent local fallback).

mod error;
pub use error::MachineError;

use super::*;

#[path = "remote_values.rs"]
mod remote_values;
pub use remote_values::{check, value};

/// The machine every placement may fall back to by name. A configured machine cannot take it.
pub const LOCAL: &str = "local";

/// The priority a `[machines.<name>]` row that sets none is ranked at. It ranks after this machine,
/// whose `remote.localPriority` defaults to 0, so an upgrade places exactly as before.
pub const DEFAULT_MACHINE_PRIORITY: u32 = 100;

/// Whether `host` is this machine: the `local` host, or the `machine.name` this machine goes by.
pub fn is_this_machine(settings: &Settings, host: &str) -> bool {
    let name = &settings.get::<super::devices::MachineSettings>().name;
    host == LOCAL || (!name.is_empty() && host == name)
}

/// The glyph a host draws: the `glyph` of its `[machines.<host>]` row, else `machine.glyph` for
/// this machine, else `machine.remoteGlyph`. The lane list's host column and the Agents tab use it.
pub fn host_glyph(settings: &Settings, host: &str) -> String {
    if let Some(glyph) = settings.get::<MachinesSettings>().glyph(host) {
        return glyph.to_owned();
    }
    let machine = settings.get::<super::devices::MachineSettings>();
    if is_this_machine(settings, host) {
        machine.glyph.clone()
    } else {
        machine.remote_glyph.clone()
    }
}

const MAX_NAME_BYTES: usize = 64;
const MAX_SLOTS: u32 = 1024;

/// One configured machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    pub name: String,
    pub ssh: String,
    pub socket: PathBuf,
    pub slots: u32,
    /// The `[machines.<name>]` row's `priority`: the machine chosen first has the lowest.
    pub priority: u32,
    /// The row's `buildOnly`: the machine takes builds and runs no Frank daemon, so `frank doctor`
    /// reports it as build-only and `frank host update` refuses it.
    pub build_only: bool,
    pub build_slots: Option<u32>,
    pub build_memory_max_gb: Option<u32>,
    pub build_target_max_gb: Option<u32>,
    pub build_cache_gb: Option<u32>,
    pub build_disk_floor_gb: Option<u32>,
    pub disk_floor_gb: Option<u32>,
    pub metadata_max_percent: Option<u32>,
    pub balance_command: Option<String>,
    /// The remote bin dir the row names (`binDir`), absolute or `~/`.
    pub bin_dir: Option<String>,
    /// The remote agent dir the row names (`agentDir`), absolute or `~/`.
    pub agent_dir: Option<String>,
    /// The relay socket the row names (`relaySocket`); unset or empty turns the relay off for this
    /// machine.
    pub relay_socket: Option<String>,
}

impl Machine {
    /// Validates the four fields. The name becomes a socket file name, so it is limited to ASCII
    /// letters, digits, `-` and `_`.
    pub fn new(
        name: &str,
        ssh: &str,
        socket: &str,
        slots: u32,
    ) -> std::result::Result<Self, MachineError> {
        let invalid = |field, reason: &str| MachineError::Invalid { name: name.to_owned(), field, reason: reason.to_owned() };
        if name.is_empty() || name.len() > MAX_NAME_BYTES {
            return Err(invalid("name", "must be 1 to 64 bytes"));
        }
        if !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_') {
            return Err(invalid("name", "may hold only ASCII letters, digits, `-` and `_`"));
        }
        if name == LOCAL {
            return Err(invalid("name", "`local` is this machine and cannot be configured"));
        }
        if ssh.is_empty() || ssh.starts_with('-') || ssh.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(invalid("ssh", "must be an ssh destination: not empty, no whitespace, not starting with `-`"));
        }
        if !Path::new(socket).is_absolute() || socket.chars().any(char::is_control) {
            return Err(invalid("socket", "must be an absolute path on the machine"));
        }
        if !(1..=MAX_SLOTS).contains(&slots) {
            return Err(invalid("slots", "must be from 1 to 1024"));
        }
        Ok(Self {
            name: name.to_owned(),
            ssh: ssh.to_owned(),
            socket: PathBuf::from(socket),
            slots,
            priority: DEFAULT_MACHINE_PRIORITY,
            build_only: false,
            build_slots: None,
            build_memory_max_gb: None,
            build_target_max_gb: None,
            build_cache_gb: None,
            build_disk_floor_gb: None,
            disk_floor_gb: None,
            metadata_max_percent: None,
            balance_command: None,
            bin_dir: None,
            agent_dir: None,
            relay_socket: None,
        })
    }

    /// Validates the optional keys a row carries: `listen` is an `ip:port` the daemon's TCP
    /// listener can bind, and `tokenFile`, `binDir` and `agentDir` are absolute paths on the machine,
    /// like `socket`.
    fn validate_optional(name: &str, row: &Row) -> std::result::Result<(), MachineError> {
        let Row { listen, token_file, bin_dir, agent_dir, .. } = row;
        let invalid = |field, reason: &str| MachineError::Invalid { name: name.to_owned(), field, reason: reason.to_owned() };
        if let Some(listen) = listen {
            if listen.is_empty() || listen.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(invalid("listen", "must be an ip:port address: not empty, no whitespace"));
            }
            if listen.parse::<std::net::SocketAddr>().is_err() {
                return Err(invalid("listen", "must be an ip:port address the daemon can bind"));
            }
        }
        if let Some(token_file) = token_file
            && (!token_file.is_absolute() || token_file.to_string_lossy().chars().any(char::is_control))
        {
            return Err(invalid("tokenFile", "must be an absolute path on the machine"));
        }
        for (field, dir) in [("binDir", bin_dir), ("agentDir", agent_dir)] {
            if let Some(dir) = dir && (!Path::new(dir).is_absolute() || dir.chars().any(char::is_control)) {
                return Err(invalid(field, "must be an absolute path on the machine"));
            }
        }
        Ok(())
    }

    /// The table `frank host add` writes under `machines.<name>`.
    pub fn to_table(&self) -> toml::Table {
        let mut table = toml::Table::new();
        table.insert("ssh".to_owned(), self.ssh.clone().into());
        table.insert("socket".to_owned(), self.socket.to_string_lossy().into_owned().into());
        table.insert("slots".to_owned(), i64::from(self.slots).into());
        if self.priority != DEFAULT_MACHINE_PRIORITY {
            table.insert("priority".to_owned(), i64::from(self.priority).into());
        }
        if self.build_only {
            table.insert("buildOnly".to_owned(), true.into());
        }
        if let Some(build_slots) = self.build_slots {
            table.insert("buildSlots".to_owned(), i64::from(build_slots).into());
        }
        if let Some(build_memory_max_gb) = self.build_memory_max_gb {
            table.insert("buildMemoryMaxGb".to_owned(), i64::from(build_memory_max_gb).into());
        }
        if let Some(build_target_max_gb) = self.build_target_max_gb {
            table.insert("buildTargetMaxGb".to_owned(), i64::from(build_target_max_gb).into());
        }
        if let Some(build_cache_gb) = self.build_cache_gb {
            table.insert("buildCacheGb".to_owned(), i64::from(build_cache_gb).into());
        }
        if let Some(build_disk_floor_gb) = self.build_disk_floor_gb {
            table.insert("buildDiskFloorGb".to_owned(), i64::from(build_disk_floor_gb).into());
        }
        if let Some(disk_floor_gb) = self.disk_floor_gb {
            table.insert("diskFloorGb".to_owned(), i64::from(disk_floor_gb).into());
        }
        if let Some(metadata_max_percent) = self.metadata_max_percent {
            table.insert("metadataMaxPercent".to_owned(), i64::from(metadata_max_percent).into());
        }
        if let Some(balance_command) = &self.balance_command {
            table.insert("balanceCommand".to_owned(), balance_command.clone().into());
        }
        if let Some(relay_socket) = &self.relay_socket {
            table.insert("relaySocket".to_owned(), relay_socket.clone().into());
        }
        table
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Row {
    ssh: String,
    socket: String,
    slots: u32,
    #[serde(default)]
    priority: Option<u32>,
    #[serde(default)]
    build_only: bool,
    #[serde(default)]
    build_slots: Option<u32>,
    #[serde(default)]
    build_memory_max_gb: Option<u32>,
    #[serde(default)]
    build_target_max_gb: Option<u32>,
    #[serde(default)]
    build_cache_gb: Option<u32>,
    #[serde(default)]
    build_disk_floor_gb: Option<u32>,
    #[serde(default)]
    disk_floor_gb: Option<u32>,
    #[serde(default)]
    metadata_max_percent: Option<u32>,
    #[serde(default)]
    balance_command: Option<String>,
    #[serde(default)]
    glyph: Option<String>,
    #[serde(default)]
    listen: Option<String>,
    #[serde(default)]
    token_file: Option<PathBuf>,
    #[serde(default)]
    bin_dir: Option<String>,
    #[serde(default)]
    agent_dir: Option<String>,
    #[serde(default)]
    relay_socket: Option<String>,
}

/// The keys one `[machines.<name>]` row holds, spelled as the settings file spells them.
pub const MACHINE_FIELDS: &[&str] = &[
    "ssh",
    "socket",
    "slots",
    "priority",
    "buildOnly",
    "buildSlots",
    "buildMemoryMaxGb",
    "buildTargetMaxGb",
    "buildCacheGb",
    "buildDiskFloorGb",
    "diskFloorGb",
    "metadataMaxPercent",
    "balanceCommand",
    "glyph",
    "listen",
    "tokenFile",
    "binDir",
    "agentDir",
    "relaySocket",
];

/// The pattern below stops compiling when a field is added to `Row` or renamed.
const _: fn(&Row) = |row| {
    let Row {
        ssh: _,
        socket: _,
        slots: _,
        priority: _,
        build_only: _,
        build_slots: _,
        build_memory_max_gb: _,
        build_target_max_gb: _,
        build_cache_gb: _,
        build_disk_floor_gb: _,
        disk_floor_gb: _,
        metadata_max_percent: _,
        balance_command: _,
        glyph: _,
        listen: _,
        token_file: _,
        bin_dir: _,
        agent_dir: _,
        relay_socket: _,
    } = row;
};

/// The `machines` settings table: machine name to its row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct MachinesSettings(BTreeMap<String, Row>);

/// What `add` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Added {
    Written,
    /// The same machine with the same values was already configured.
    Unchanged,
}

impl MachinesSettings {
    fn machine(name: &str, row: &Row) -> std::result::Result<Machine, MachineError> {
        Machine::validate_optional(name, row)?;
        let mut machine = Machine::new(name, &row.ssh, &row.socket, row.slots)?;
        machine.priority = row.priority.unwrap_or(DEFAULT_MACHINE_PRIORITY);
        machine.build_only = row.build_only;
        machine.build_slots = row.build_slots;
        machine.build_memory_max_gb = row.build_memory_max_gb;
        machine.build_target_max_gb = row.build_target_max_gb;
        machine.build_cache_gb = row.build_cache_gb;
        machine.build_disk_floor_gb = row.build_disk_floor_gb;
        machine.disk_floor_gb = row.disk_floor_gb;
        machine.metadata_max_percent = row.metadata_max_percent;
        machine.balance_command = row.balance_command.clone();
        machine.bin_dir = row.bin_dir.clone();
        machine.agent_dir = row.agent_dir.clone();
        machine.relay_socket = row.relay_socket.clone().filter(|socket| !socket.is_empty());
        Ok(machine)
    }

    /// Every configured machine, in name order.
    pub fn list(&self) -> Vec<Machine> {
        self.0
            .iter()
            .filter_map(|(name, row)| Self::machine(name, row).ok())
            .collect()
    }

    pub fn get(&self, name: &str) -> Option<Machine> {
        let row = self.0.get(name)?;
        Self::machine(name, row).ok()
    }

    /// The machine id `host` names: `local`, or the `[machines.<name>]` row whose name or ssh
    /// destination `host` equals. `None` when no row matches.
    pub fn host_id(&self, host: &str) -> Option<String> {
        if host == LOCAL {
            return Some(LOCAL.to_owned());
        }
        self.0
            .iter()
            .find(|(name, row)| name.as_str() == host || row.ssh == host)
            .map(|(name, _)| name.clone())
    }

    /// The `glyph` the row sets, `None` when the name is not configured or the row sets none.
    pub fn glyph(&self, name: &str) -> Option<&str> {
        self.0.get(name)?.glyph.as_deref()
    }

    /// The `listen` the row sets: the `ip:port` of that machine's daemon TCP listener, which the
    /// chat's `/attach` dials. `None` when the name is not configured or the row sets none.
    pub fn listen(&self, name: &str) -> Option<&str> {
        self.0.get(name)?.listen.as_deref()
    }

    /// The `tokenFile` the row names: the file on this machine holding that machine's host token.
    /// `None` when the name is not configured or the row sets none.
    pub fn token_file(&self, name: &str) -> Option<&Path> {
        self.0.get(name)?.token_file.as_deref()
    }

    /// Whether `machine` may be written: a different machine under its name refuses, the same
    /// machine is already there.
    pub fn plan_add(&self, machine: &Machine) -> std::result::Result<Added, MachineError> {
        match self.get(&machine.name) {
            Some(existing) if existing == *machine => Ok(Added::Unchanged),
            Some(existing) => Err(MachineError::Duplicate {
                existing: Box::new(existing),
            }),
            None => Ok(Added::Written),
        }
    }

    pub fn plan_remove(&self, name: &str) -> std::result::Result<(), MachineError> {
        if self.0.contains_key(name) {
            Ok(())
        } else {
            Err(MachineError::Unknown {
                name: name.to_owned(),
            })
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FactorNumber { Int(i64), Float(f64) }

/// `remote.placeLoadFactor` is a float, but a settings file may still hold the integer it was.
fn place_load_factor_of<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    Ok(match FactorNumber::deserialize(d)? { FactorNumber::Int(int) => int as f64, FactorNumber::Float(float) => float })
}

/// The `[remote]` table: what a root session does when a machine hosting its lane stops answering.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteSettings {
    /// Whole seconds a remote lane may stay unreachable before the root marks it failed.
    pub unreachable_grace: u64,
    /// Whole seconds a placed spawn waits for its machine to confirm the start. Past it the spawn fails with `unreachable` and the lane is written off.
    pub start_timeout_secs: u64,
    /// Whole seconds an ssh poll of a `[machines.<name>]` machine waits to connect before the machine counts as unreachable. It also times the build's remote-machine probe (`build.remote.machine`), and the daemon's `--ssh-connect-timeout-secs` flag carries it to the Devices tab's ssh polls of those same hosts.
    pub connect_timeout_secs: u64,
    /// Whether a spawn meant for an unreachable machine runs on this machine instead.
    pub fallback_local: bool,
    /// Whether a spawn that names no machine is placed on the least-loaded of this machine and the [machines] rows, ranked by priority, then capacity (lanes held, busy build slots and RAM in use), then cpu, within each one's slots.
    pub auto_place: bool,
    /// The placement priority of this machine itself, lower chosen first. A `[machines.<name>]` row's `priority` competes against it, and a row that sets none counts as `DEFAULT_MACHINE_PRIORITY`.
    pub local_priority: u32,
    /// The most lanes this daemon runs on this machine itself before an auto-placed spawn goes to the highest-priority machine with room. 0 leaves the count unchecked.
    pub local_max: u32,
    /// The load ceiling of this machine is its thread count times this factor, compared to its one-minute load average. 0 leaves the load unchecked.
    #[serde(deserialize_with = "place_load_factor_of")]
    pub place_load_factor: f64,
    /// Whole seconds a machine that refused or did not answer a placed spawn stays out of the placement ranking. An unmapped repository keeps it out until the daemon restarts.
    pub refusal_cooldown_secs: u64,
    /// Whole seconds a placed lane's mirror follows a lane its machine holds for an outage (a capacity hold, a pause, a queued revive) before it settles the lane failed. A credit pause is not bounded: it lasts as long as the credit does, as it does on this machine.
    pub follow_wait_secs: u64,
    /// Whole seconds between the hello probes a forward sends through its socket while it is up.
    pub hello_interval_secs: u64,
    /// Whole seconds one hello probe may take to answer before it counts as a miss.
    pub hello_timeout_secs: u64,
    /// Consecutive unanswered hello probes after which the forward's ssh is killed and started again.
    pub hello_failures: u32,
}

impl Group for MachinesSettings {
    type Doc = Settings;
    const KEY: &'static str = "machines";
    const ROWS: &'static [SettingMeta] = MACHINES_ROWS;
    const DEFAULTS: &'static str = "";
}

impl Group for RemoteSettings {
    type Doc = Settings;
    const KEY: &'static str = "remote";
    const ROWS: &'static [SettingMeta] = REMOTE_ROWS;
    const DEFAULTS: &'static str = r#"unreachableGrace = 120
startTimeoutSecs = 90
connectTimeoutSecs = 5
fallbackLocal = false
autoPlace = true
localPriority = 0
localMax = 0
placeLoadFactor = 4
refusalCooldownSecs = 300
followWaitSecs = 3600
helloIntervalSecs = 15
helloTimeoutSecs = 5
helloFailures = 3
"#;
}

pub const MACHINES_ROWS: &[SettingMeta] = &[SettingMeta {
    id: "machines",
    category: Category::Daemon,
    ty: SettingTy::Table("machine"),
    default: "{}",
    doc: "Other machines a root session may host lanes on, one `[machines.<name>]` table each with `ssh` (the ssh destination, passed to ssh as written), `socket` (the absolute path of that machine's daemon socket, on that machine) and `slots` (how many lanes it runs at once, 1 to 1024), an optional `glyph` (one string, drawn before that machine's host in `frank lane list`; unset, it draws `machine.remoteGlyph`), an optional `listen` (the `ip:port` of that machine's daemon TCP listener) and an optional `tokenFile` (the absolute path of that machine's host token file) and an optional `priority` (integer 0 to 1000; lower is chosen first; unset counts as `DEFAULT_MACHINE_PRIORITY`, 100; `frank config show` prints each row with its `priority`, the 100 default included). A name is 1 to 64 ASCII letters, digits, `-` or `_`, and `local` is taken. `frank host add`, `frank host rm` and `frank host status` manage it. Global layer only.",
    project_settable: false,
    apply: Apply::Live,
    scope: Scope::Machine,
}];

pub const REMOTE_ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "remote.unreachableGrace",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "120",
        doc: "Seconds a lane on another machine may stay unreachable before this daemon marks it failed with `unreachable` and the last head commit the machine reported. The lane keeps running on that machine and is never cancelled. A late result is sent to the lane's parent as a new message when the machine answers again: with the lane's report when the machine reports the lane completed or stopped at its budget, and as the one line naming the lane, the machine, the state and the reason alone when it failed or was cancelled. `frank lane fetch` still fetches its branch. 1 to 86400. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "remote.startTimeoutSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "90",
        doc: "Seconds a placed lane's machine may take to confirm the start before this daemon fails the spawn with `unreachable` and writes the lane off. Until the machine confirms, the lane's link reads `pending`. A confirmation that arrives later is cancelled on the machine. 1 to 86400. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "remote.connectTimeoutSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "5",
        doc: "Whole seconds the ssh poll of a `[machines.<name>]` machine waits to connect before the machine counts as unreachable. It also times the build's remote-machine probe (`build.remote.machine`), and the daemon's `--ssh-connect-timeout-secs` flag carries it to the Devices tab's ssh polls of those same hosts. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "remote.fallbackLocal",
        category: Category::Daemon,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Whether a lane spawned for a machine that does not answer runs on this machine instead. False refuses the spawn with `machine_unreachable`: a lane meant for another machine never runs here silently. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "remote.autoPlace",
        category: Category::Daemon,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether a lane spawn that names no `--machine` is placed on another machine when this one is busy. A spawn with no machine goes to the machine chosen first: each candidate is ranked by `priority` (this machine by `remote.localPriority`, a `[machines]` row by its `priority`, and a row that sets none by 100), then by capacity (lanes held, busy build slots and RAM in use), then by cpu. This machine leaves the ranking while it is at its `remote.localMax` or over its load ceiling (its thread count times `remote.placeLoadFactor`, compared to its one-minute load average), and a `[machines]` row whose `slots` are full is skipped; `lanes.maxTotal` applies here as usual. A spawn is never refused by placement: it runs here when no other machine has room. A machine is skipped for that spawn, and not cooled, when a lane there would start on a model whose enabled account it cannot read a credential for, and a spawn with no model to check is not placed there. The sender sends brief paths of the lane's repository tracked in that commit as repository-root-relative paths, which resolve in the lane's worktree on the peer and do not keep a lane here (paths of another repository stay local); uncommitted, untracked or gitignored brief paths, and paths only this machine holds, do (see `docs/loadbalance.md`). A write lane starts from the fetched tip of the checkout's default branch on its remote (its HEAD in a recognized lane worktree; otherwise the default-branch base must be fetched, and a placed write lane whose fetch fails is refused, never started at HEAD) and gets its own worktree of it; a read-only lane placed over the load ceiling starts at its review head, or the checkout's HEAD when it names none. A machine picked this way that refuses the spawn, or does not answer it, is skipped for `remote.refusalCooldownSecs` and the next ranked machine is tried (a machine that cannot map the spawn's repository is skipped for that repository only, until this daemon restarts); the lane runs here only when none is left. A spawn that names a machine is placed there as before. A spawn that resumes a session stays here. The placement is reported as `placed=<machine or local> why=<reason>` in `frank lane list` and in the task result, and the reason names the key and its live value, such as `remote.localMax=2`. A brief that names a path this machine has but the committed tree lacks (a gitignored or untracked file, such as a local notes folder) keeps the lane here as well, read-only or `--write`, since the peer's copy of the commit does not have it. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "remote.localPriority",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "0",
        doc: "The placement priority of this machine itself: `remote.autoPlace` chooses the lowest first, and a `[machines]` row's `priority` competes against it (a row that sets none counts as 100). Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "remote.localMax",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "0",
        doc: "The most lanes this daemon runs on this machine itself before an auto-placed spawn goes to the highest-priority machine with room. 0 leaves the count unchecked. 0 to 100000. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "remote.placeLoadFactor",
        category: Category::Daemon,
        ty: SettingTy::Float,
        default: "4",
        doc: "The load ceiling `remote.autoPlace` checks is this machine's thread count times this float fraction, compared to its one-minute load average: `0.5` is half the threads, so the machine is never filled, and `0` leaves the load unchecked. 0 to 64. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "remote.followWaitSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "3600",
        doc: "Seconds a placed lane's mirror on this machine follows a lane its `[machines]` peer holds for an outage: a capacity hold (`lanes.providerHoldSecs` ends that one on the peer), a pause until its provider answers, or a refused revive queued for `lanes.reviveRetryMs`. Past this the mirror settles the lane failed, and the peer's lane is left to its own revive. A credit pause is never bounded: it waits as long as the credit does, as a lane on this machine does. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "remote.refusalCooldownSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "300",
        doc: "Seconds a `[machines]` row that refuses a lane spawn placed on it, or does not answer it, stays out of `remote.autoPlace`'s ranking; the next ranked machine takes the spawn, and this machine only when none is left. A machine that cannot map a spawn's repository is skipped for spawns in that repository until this daemon restarts; its other repositories still place there. 0 ranks it again at once. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "remote.helloIntervalSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "15",
        doc: "Seconds between the hello probes a forward sends through its socket to the far daemon while the forward is up. A probe is a connection there, so while this daemon runs it keeps the far daemon's `daemon.idleExitSecs` clock from running. 1 to 3600. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "remote.helloTimeoutSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "5",
        doc: "Seconds one hello probe (`remote.helloIntervalSecs`) may take to answer before it counts as a miss. A far daemon busy past this bound counts as unanswered. 1 to 600. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "remote.helloFailures",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "3",
        doc: "Consecutive unanswered hello probes after which a forward kills its ssh and starts it again, when ssh is alive but the far daemon answers nothing through it. The restart waits by the forward's backoff: 1 s, doubling to 30 s, and the count resets only after a link that answered for 30 s. 1 to 100. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];


