use super::*;
use frank_config::isolation::IsolationSettings;

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "isolation.backend",
        category: Category::Lanes,
        ty: SettingTy::Enum(&["auto", "apfs", "zfs", "ssh", "rcopy"]),
        default: "auto",
        doc: "Copy-on-write backend for agent worktrees. `auto`, the default, tries the host's backends in order and ends at `rcopy`, a plain copy that works everywhere. A named backend is tried first, then the same host order.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "isolation.laneRoot",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "",
        doc: "Directory the isolation lanes are created in. Empty, the default, means the `lanes` directory of the agent directory. `~` expands to the home directory; a relative path resolves against the agent directory.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "isolation.boundedExcludes",
        category: Category::Lanes,
        ty: SettingTy::List("str"),
        default: r#"["target", "wt", "node_modules", ".git"]"#,
        doc: "Names the bounded workspace copy leaves out, so build output, nested worktrees and VCS metadata are not copied. The default is `target`, `wt`, `node_modules` and `.git`. An empty list copies everything.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "isolation.connectTimeoutSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "5",
        doc: "Seconds an SSH guest connection may take before the guest counts as unreachable. The default is `5`. Only the `ssh` backend reads it.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "isolation.execCapSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "120",
        doc: "Seconds one command run on the SSH guest may take before it is cut off. The default is `120`. Only the `ssh` backend reads it.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "isolation.probeGraceSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "2",
        doc: "Seconds added to isolation.connectTimeoutSecs for the local ceiling of an SSH reachability probe, covering the handshake and the remote `true`. The default is 2. Only the `ssh` backend reads it.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "isolation.controlGraceSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "2",
        doc: "Seconds `ssh -O check` may take when it talks to the local control socket and opens no connection. The default is 2. Only the `ssh` backend reads it.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "isolation.ssh.user",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "Login name on the SSH guest. Empty by default. It matters only once `isolation.ssh.host` is set.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "isolation.ssh.host",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "Host the `ssh` backend runs lanes on. Empty, the default, means no SSH guest is configured, and the backend reports itself unavailable.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "isolation.ssh.key",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "",
        doc: "Identity file for the SSH guest connection. Empty, the default, names none.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "isolation.ssh.base",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "",
        doc: "Directory on the SSH guest that holds the lane directories. Empty by default.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "isolation.ssh.controlPath",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "~/.ssh/cm-%r@%h:%p",
        doc: "ssh ControlPath of the connection-sharing socket for the SSH guest. A leading `~` expands to the home directory and ssh expands `%r`, `%h` and `%p`. Empty turns connection sharing off for the guest: ssh gets `ControlPath=none` and no `ControlMaster`, so a ControlPath in your own ssh_config is not used either. Only the `ssh` backend reads it.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "isolation.ssh.port",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "22",
        doc: "TCP port of the SSH guest. The default is `22`.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let isolation = &settings.get::<IsolationSettings>();
    Some(match id {
        "isolation.backend" => isolation.backend.clone(),
        "isolation.laneRoot" => isolation.lane_root.clone().unwrap_or_default(),
        "isolation.boundedExcludes" => {
            if isolation.bounded_excludes.is_empty() {
                "[]".to_owned()
            } else {
                isolation.bounded_excludes.join(",")
            }
        }
        "isolation.connectTimeoutSecs" => isolation.connect_timeout_secs.to_string(),
        "isolation.execCapSecs" => isolation.exec_cap_secs.to_string(),
        "isolation.probeGraceSecs" => isolation.probe_grace_secs.to_string(),
        "isolation.controlGraceSecs" => isolation.control_grace_secs.to_string(),
        "isolation.ssh.user" => isolation.ssh.user.clone(),
        "isolation.ssh.host" => isolation.ssh.host.clone(),
        "isolation.ssh.key" => isolation.ssh.key.clone().unwrap_or_default(),
        "isolation.ssh.base" => isolation.ssh.base.clone(),
        "isolation.ssh.controlPath" => isolation.ssh.control_path.clone(),
        "isolation.ssh.port" => isolation.ssh.port.to_string(),
        _ => return None,
    })
}

impl Group for IsolationSettings {
    type Doc = Settings;
    const KEY: &'static str = "isolation";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Isolation for agent worktrees. `backend` picks the copy-on-write view; `auto` tries the host's
# backends in order and ends at `rcopy`. The transport defaults (5s connect, 120s exec cap, 2s probe grace,
# 2s control grace) come from
# old Frank crates/frank_iso/src/ssh.rs@362917b0. The clone and copy flags are Frank's own.
backend = "auto"
laneRoot = ""
boundedExcludes = ["target", "wt", "node_modules", ".git"]
connectTimeoutSecs = 5
execCapSecs = 120
probeGraceSecs = 2
controlGraceSecs = 2

[ssh]
user = ""
host = ""
key = ""
base = ""
controlPath = "~/.ssh/cm-%r@%h:%p"
port = 22
"#;
}
