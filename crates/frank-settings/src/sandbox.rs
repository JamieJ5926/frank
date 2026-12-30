use super::*;

use frank_sandbox::SandboxMode;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxSettings {
    #[serde(default = "default_mode")]
    pub mode: SandboxMode,
    pub write_roots: Vec<String>,
    pub network_endpoints: Vec<String>,
    pub rewrite_ps: bool,
    pub rewrite_cat: bool,
}

fn default_mode() -> SandboxMode {
    SandboxMode::PLATFORM_DEFAULT
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "sandbox.mode",
        category: Category::Safety,
        ty: SettingTy::Enum(&["off", "workspace-write", "bubblewrap", "read-only"]),
        default: SandboxMode::PLATFORM_DEFAULT.as_str(),
        doc: "`workspace-write` confines a `bash` command's writes to the working directory and denies network egress, and refuses a `write` or `edit` path outside the working directory. On macOS a `bash` command may also write files in the per-user temp folder, except entries named `frank-*` or `frank_*`; `write` and `edit` may not write there. `bubblewrap` is the same confinement on Linux, run through `bwrap`: the whole filesystem is read-only except the write roots, and the network is unshared. It refuses a command while `bwrap` is not on `PATH`, and while `sandbox.networkEndpoints` grants a port. `read-only` refuses every write, including the `write` and `edit` tools. `off` runs commands unwrapped and turns the path-escape refusal off too. The default is `workspace-write` on macOS and `off` elsewhere, where commands run unwrapped unless `bubblewrap` is set.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sandbox.writeRoots",
        category: Category::Safety,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Additional existing directories writable by sandboxed shell, write, and edit calls. Relative paths resolve against the session working directory. Applies only in workspace-write mode.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sandbox.networkEndpoints",
        category: Category::Safety,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Loopback endpoints a sandboxed command may reach, as `host:port`, an `http://`, `https://` or `ssh://` URL (default ports 80, 443 and 22), or `[user@]host:path`. An entry in any other form grants nothing. Each distinct port becomes one rule on `localhost`, because Seatbelt accepts only `*` or `localhost` as a host, so a remote endpoint grants its port on loopback only. Sorted by port and deduped before emission. Empty denies network egress, except for a seat named on `lanes.loopbackListenSeats` (empty by default), which may accept TCP connections on any address of this Mac and connect to any TCP service on it.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sandbox.rewritePs",
        category: Category::Safety,
        ty: SettingTy::Bool,
        default: "true",
        doc: "A bare `ps` command runs as `pgrep -fl` under the sandbox and prints the rewrite note. Applies only while the sandbox is on. `false` does not restore `ps`: `ps` is a setuid binary Seatbelt cannot run, so every `ps` shape is refused with `unsupported-capability` (use `pgrep`). `ps` runs only with `sandbox.mode = \"off\"`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sandbox.rewriteCat",
        category: Category::Safety,
        ty: SettingTy::Bool,
        default: "true",
        doc: "On macOS, a `cat -A` command that uses the system `cat` runs as `cat -et` and prints a note line. Works with the sandbox off. `false` runs the command as written.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "sandbox.mode" => settings.get::<SandboxSettings>().mode.as_str().to_owned(),
        "sandbox.writeRoots" => {
            if settings.get::<SandboxSettings>().write_roots.is_empty() {
                "[]".to_owned()
            } else {
                settings.get::<SandboxSettings>().write_roots.join(",")
            }
        }
        "sandbox.networkEndpoints" => {
            if settings
                .get::<SandboxSettings>()
                .network_endpoints
                .is_empty()
            {
                "[]".to_owned()
            } else {
                settings
                    .get::<SandboxSettings>()
                    .network_endpoints
                    .join(",")
            }
        }
        "sandbox.rewritePs" => settings.get::<SandboxSettings>().rewrite_ps.to_string(),
        "sandbox.rewriteCat" => settings.get::<SandboxSettings>().rewrite_cat.to_string(),
        _ => return None,
    })
}

impl Group for SandboxSettings {
    type Doc = Settings;
    const KEY: &'static str = "sandbox";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# The macOS Seatbelt sandbox `bash` runs under. mode and networkEndpoints are Frank's own keys for
# old Frank's hardcoded profile (crates/frank_tools/src/privilege.rs at earlier Frank release 362917b0);
# rewritePs is old Frank's unbudgeted rewrite of a bare `ps` to `pgrep`. rewriteCat runs macOS's
# `cat -A` as `cat -et`, sandbox on or off. mode defaults per platform
# (SandboxMode::PLATFORM_DEFAULT): workspace-write where Seatbelt exists, off elsewhere.
writeRoots = []
networkEndpoints = []
rewritePs = true
rewriteCat = true
"#;
}

