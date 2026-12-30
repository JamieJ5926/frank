use super::*;
use frank_fs::path_utils::resolve_under;

pub const LOCAL_ID: &str = "local";
pub const LOCK_DIR_KEY: &str = "lockDir";
pub const LOCK_DIR_NAME: &str = "gate-locks";

/// The `[machine]` table: this machine's name.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MachineSettings {
    pub name: String,
    pub glyph: String,
    pub remote_glyph: String,
}

impl Group for MachineSettings {
    type Doc = Settings;
    const KEY: &'static str = "machine";
    const ROWS: &'static [SettingMeta] = MACHINE_ROWS;
    const DEFAULTS: &'static str = r#"name = ""
glyph = "💻"
remoteGlyph = "🖥"
"#;
}

/// The `[devices]` table: device id to slot count, with `lockDir` as the lock directory.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct DevicesSettings(BTreeMap<String, String>);

impl Group for DevicesSettings {
    type Doc = Settings;
    const KEY: &'static str = "devices";
    const ROWS: &'static [SettingMeta] = DEVICES_ROWS;
    const DEFAULTS: &'static str = r#"local = "2"
"#;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub slots: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roster {
    machine_name: String,
    lock_dir: PathBuf,
    devices: Vec<Device>,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "machine.name",
        category: Category::Daemon,
        ty: SettingTy::Str,
        default: "",
        doc: "This machine's name. The `local` device row prints this string when it is non-empty, and prints `local` when it is empty. Frank never reads `HOSTNAME` and never runs `hostname`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "machine.glyph",
        category: Category::Daemon,
        ty: SettingTy::Str,
        default: "💻",
        doc: "The glyph `frank lane list` draws before the host of a lane that runs on this machine: the `local` host, or the host named by `machine.name`. Set it to one character. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "machine.remoteGlyph",
        category: Category::Daemon,
        ty: SettingTy::Str,
        default: "🖥",
        doc: "The glyph `frank lane list` draws before the host of a lane on another machine whose `[machines.<name>]` row sets no `glyph`. Set it to one character. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "devices",
        category: Category::Daemon,
        ty: SettingTy::Table("str"),
        default: r#"{"local" = "2"}"#,
        doc: "Device id to slot count. Each value is a decimal string from 1 to 1024. The built-in row `local` is this machine, with 2 slots. `lockDir` in this table is the lock directory, not a device id, and is printed as `devices.lockDir`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "devices.lockDir",
        category: Category::Daemon,
        ty: SettingTy::Path,
        default: "unset",
        doc: "Unset means `<agent_dir>/gate-locks`. A set path is used as written. `~` expands, and a relative path resolves against the agent directory. The free-disk figure of `frank gate devices` and `frank doctor` reads this directory. Held build slots are not counted here: they are the `.local-slots/slot-N` records the build-slot script keeps in `gate.slotDir`, which `frank gate devices` counts. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

/// The `machine.*` rows: the first three of `ROWS`.
const MACHINE_ROWS: &[SettingMeta] = ROWS.split_at(3).0;
/// The `devices` and `devices.lockDir` rows: the rest of `ROWS`.
const DEVICES_ROWS: &[SettingMeta] = ROWS.split_at(3).1;

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let machine = settings.get::<MachineSettings>();
    let table = settings.get::<DevicesSettings>();
    Some(match id {
        "machine.name" => machine.name.clone(),
        "machine.glyph" => machine.glyph.clone(),
        "machine.remoteGlyph" => machine.remote_glyph.clone(),
        "devices" => {
            let pairs: Vec<String> = table
                .0
                .iter()
                .filter(|(key, _)| key.as_str() != LOCK_DIR_KEY)
                .map(|(key, slots)| format!("{key}={slots}"))
                .collect();
            if pairs.is_empty() {
                "{}".to_owned()
            } else {
                pairs.join(", ")
            }
        }
        "devices.lockDir" => match table.0.get(LOCK_DIR_KEY) {
            Some(path) if !path.is_empty() => path.clone(),
            _ => "unset".to_owned(),
        },
        _ => return None,
    })
}

pub fn check(settings: &Settings) -> Result<()> {
    for (id, slots) in &settings.get::<DevicesSettings>().0 {
        if id == LOCK_DIR_KEY {
            continue;
        }
        ensure!(!id.is_empty(), "devices has an empty device id");
        ensure!(
            parse_slots(slots).is_some(),
            "devices.{id} must be a decimal slot count from 1 to 1024, got {slots:?}"
        );
    }
    Ok(())
}

pub fn roster(settings: &Settings, agent_dir: &Path) -> Result<Roster> {
    let table = settings.get::<DevicesSettings>();
    let lock_dir = resolve_under(
        agent_dir,
        table.0.get(LOCK_DIR_KEY).map_or("", String::as_str),
        LOCK_DIR_NAME,
        "devices.lockDir",
    )?;
    let mut devices = Vec::new();
    for (id, slots) in &table.0 {
        if id == LOCK_DIR_KEY {
            continue;
        }
        let Some(slots) = parse_slots(slots) else {
            bail!("devices.{id} must be a decimal slot count from 1 to 1024, got {slots:?}");
        };
        devices.push(Device {
            id: id.clone(),
            slots,
        });
    }
    Ok(Roster {
        machine_name: settings.get::<MachineSettings>().name.clone(),
        lock_dir,
        devices,
    })
}

const MAX_SLOTS: u32 = 1024;

fn parse_slots(value: &str) -> Option<u32> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value
        .parse::<u32>()
        .ok()
        .filter(|slots| (1..=MAX_SLOTS).contains(slots))
}

impl Roster {
    pub fn lock_dir(&self) -> &Path {
        &self.lock_dir
    }

    pub fn devices(&self) -> &[Device] {
        &self.devices
    }

    pub fn row_name<'a>(&'a self, device: &'a Device) -> &'a str {
        if device.id == LOCAL_ID && !self.machine_name.is_empty() {
            &self.machine_name
        } else {
            &device.id
        }
    }
}
