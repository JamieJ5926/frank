use super::*;

/// The approval ticket store, from `[approvals]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovalsSettings {
    pub dir: String,
    pub poll_ms: u64,
    pub idle_poll_ms: u64,
}

impl ApprovalsSettings {
    /// The idle read period in milliseconds: `idle_poll_ms`, never shorter than `poll_ms` (at least 1).
    pub fn idle_period_ms(&self) -> u64 {
        self.idle_poll_ms.max(self.poll_ms.max(1))
    }
}

impl Default for ApprovalsSettings {
    fn default() -> Self {
        Self {
            dir: ".frank/approvals".to_owned(),
            poll_ms: 250,
            idle_poll_ms: 1000,
        }
    }
}

impl Group for ApprovalsSettings {
    type Doc = Settings;
    const KEY: &'static str = "approvals";
    const ROWS: &'static [SettingMeta] = APPROVALS_ROWS;
    const DEFAULTS: &'static str = r#"dir = ".frank/approvals"
pollMs = 250
idlePollMs = 1000
"#;
}

/// The `bashRefuse` entry for a `find` that starts at `/`: it walks the whole machine, other runs'
/// private directories included, and a model reaches for it only when nothing told it where a file
/// lives. It is not in `DEFAULTS`: [`with_root_find`] appends it to whichever list is in force,
/// because a list a user sets replaces the one there.
const ROOT_FIND_RULE: &str = r"(?:^|[;&|(\n])\s*find\s+(?:-[HLP]\s+)*/(?:\s|$) => `find /` walks the whole machine, including the private directories of other runs. Search the workspace, a skill directory or a directory the brief names. Read the `playbook: <file>` a brief names at the address `playbooks/<file>.md`.";

/// The configured `bashRefuse` list followed by [`ROOT_FIND_RULE`].
fn with_root_find<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let mut rules = Vec::<String>::deserialize(deserializer)?;
    rules.push(ROOT_FIND_RULE.to_owned());
    Ok(rules)
}

/// The safety gate's policy file, from `[safety]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SafetySettings {
    pub deny_file: String,
    #[serde(deserialize_with = "with_root_find")]
    pub bash_refuse: Vec<String>,
    /// Rules a project adds after the built-in `bash_refuse` list, in the same form (`bashRefuseExtra`).
    pub bash_refuse_extra: Vec<String>,
    /// In `project` mode, deleting more files than this asks first (`safety.manyDeletes`).
    pub many_deletes: usize,
}

impl Default for SafetySettings {
    fn default() -> Self {
        Self {
            deny_file: ".frank/deny.toml".to_owned(),
            bash_refuse: Vec::new(),
            bash_refuse_extra: Vec::new(),
            many_deletes: 10,
        }
    }
}

impl Group for SafetySettings {
    type Doc = Settings;
    const KEY: &'static str = "safety";
    const ROWS: &'static [SettingMeta] = SAFETY_ROWS;
    const DEFAULTS: &'static str = r#"# The deny rules below match masked command text; quoted spans and backslash pairs stay one word.
denyFile = ".frank/deny.toml"
manyDeletes = 10
bashRefuse = [
'(?:^|[;&|(\n`{]\s*)(?:(?:do|then|else|elif|if|while|until|time|exec|nohup)\s+)?(?:!\s+)?(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*(?:[^\s;&|()]*/)?git(?:(?:[^\S\n]|\\\n)+-\S+(?:(?:[^\S\n]|\\\n)+[^-\s;&|]\S*)?)*(?:[^\S\n]|\\\n)+add(?:(?:[^\S\n]|\\\n)+[^\s;&|]+)*(?:[^\S\n]|\\\n)+(?:-A|--all|\.)(?:\s|$|[;&|)\n<>#]) => git add <paths>: name each file, never -A or .',
'(?:^|[;&|(\n`{]\s*)(?:(?:do|then|else|elif|if|while|until|time|exec|nohup)\s+)?(?:!\s+)?(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*(?:[^\s;&|()]*/)?tmux(?:(?:[^\S\n]|\\\n)+-[fcTS](?:[^\S\n]|\\\n)+\S+|(?:[^\S\n]|\\\n)+-[^LVhfcTS\s;&|()]\S*)*(?:(?:[^\S\n]|\\\n)+(?:[^\s;&|()l\-]|l(?:[^s\s;&|()]|\s|$|[;&|)\n]))|(?:[^\S\n]|\\\n)*(?:$|[;&|)\n])) => use the tmux wrapper or tmux -L <lane name>, never bare tmux',
'(?:^|[;&|(\n`{]\s*)(?:(?:do|then|else|elif|if|while|until|time|exec|nohup)\s+)?(?:!\s+)?(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*(?:[^\s;&|()]*/)?git(?:(?:[^\S\n]|\\\n)+-\S+(?:(?:[^\S\n]|\\\n)+[^-\s;&|]\S*)?)*(?:[^\S\n]|\\\n)+stash(?:(?:[^\S\n]|\\\n)+(?:push|save|pop|apply|drop|clear|branch|create|store)\b|(?:[^\S\n]|\\\n)+-|(?:[^\S\n]|\\\n)*(?:$|[;&|)\n<>#])|(?:[^\S\n]|\\\n)+\d?[<>]) => never git stash: commit WIP or use git worktree',
'(?:^|[;&|(\n`{]\s*)(?:(?:do|then|else|elif|if|while|until|time|exec|nohup)\s+)?(?:!\s+)?(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*(?:[^\s;&|()]*/)?(?:(?:pkill|killall)\b|xargs(?:(?:[^\S\n]|\\\n)+(?:--\S*|-[0rtpxo]\S*|-[ILnPdEsa](?:(?:[^\S\n]|\\\n)+\S+|\S*)))*(?:[^\S\n]|\\\n)+(?:[^\s;&|()]*/)?kill\b|kill(?:(?:[^\S\n]|\\\n)+(?:-[sn](?:[^\S\n]|\\\n)+\S+|-\S+|--))*(?:(?:[^\S\n]|\\\n)+[^\s;&|()]+)*?(?:[^\S\n]|\\\n)+"?(?:\$\(|`|[+-]?(?:0+1?|1)(?:\s|$|[;&|)\n<>#"\x27]))) => use a pid you started and printed ($!) with kill, frank lane cancel <lane> for a lane the user named, or frank daemon stop under the scratch env; scratch files go to the clean verb of the script gate.scratchScript names; never pkill, killall, xargs kill, kill on a pid list built from a pattern, or kill of the literal target 0, 1 or -1',
'(?:(?:^|[\s;&|(`{$/"\x27])(?:ps|pgrep|pidof|pstree|lsof)\b[\s\S]*(?:^|[\s;&|(`{$/"\x27])(?:pkill|killall|kill)\b|(?:^|[\s;&|(`{$/"\x27])(?:pkill|killall|kill)\b[\s\S]*(?:^|[\s;&|(`{$/"\x27])(?:ps|pgrep|pidof|pstree|lsof)\b) => a process found by name cannot be signalled in the same command: kill a pid you started and printed ($!), frank lane cancel <lane> for a lane the user named, frank daemon stop under the scratch env, or the clean verb of the script gate.scratchScript names for a scratch unit; never ps, pgrep, pidof, lsof or pstree in a command that also runs kill, killall or pkill',
'(?:^|[;&|(\n`{]\s*)(?:(?:do|then|else|elif|if|while|until|time|exec|nohup)\s+)?(?:!\s+)?(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*(?:[^\s;&|()]*/)?python3?[\s\S]{0,600}(?:write_text\s*\(|write_bytes\s*\(|open\s*\((?:\((?:[^()]|\([^()]*\))*\)|[^)]){0,300},\s*(?:mode\s*=\s*)?(?:[wax]|[\x27\x22](?:r[bt]?\+|[wax](?:[A-Za-z+]{0,3}[\x27\x22\\%{$\x60:|]|[^\x27\x22\n]*[\x27\x22]\s*[.\[])))) => do not write a file from python: if this seat has write, save it with write {"path": "<file>", "content": "<text>"}; if it has the edit tool, change a file with that; to keep output in a temp file, print it and redirect it: python3 -c "print(...)" > /tmp/<file>; long output needs no scratch file, bash saves it to a file the result names',
'(?:^|[;&|(\n`{]\s*)(?:(?:do|then|else|elif|if|while|until|time|exec|nohup)\s+)?(?:!\s+)?(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*(?:[^\s;&|()]*/)?sed(?:(?:[^\S\n]|\\\n)+[^\s;&|()]+)*?(?:[^\S\n]|\\\n)+(?:--in-place(?:[=\s]|$|[;&|)\n<>#])|-i(?:\.\S+)?(?:\s|$|[;&|)\n<>#])) => use the edit tool instead of sed -i: edit {"path": "<file>", "edits": [{"oldText": "<old>", "newText": "<new>"}]}',
'(?:^|[;&|(\n`{]\s*)(?:(?:do|then|else|elif|if|while|until|time|exec|nohup)\s+)?(?:!\s+)?(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*(?:[^\s;&|()]*/)?perl(?:(?:[^\S\n]|\\\n)+[^\s;&|()]+)*?(?:[^\S\n]|\\\n)+-[pn]?i(?:\.\S+)?(?:\s|$|[;&|)\n<>#]) => use the edit tool instead of perl -i: edit {"path": "<file>", "edits": [{"oldText": "<old>", "newText": "<new>"}]}',
'(?:^|[;&|(\n`{]\s*)(?:(?:do|then|else|elif|if|while|until|time|exec|nohup)\s+)?(?:!\s+)?(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*(?:[^\s;&|()]*/)?tee(?:(?:[^\S\n]|\\\n)+-\S+)*(?:[^\S\n]|\\\n)+(?:[^/\s;&|)-]|/(?:[^d\s;&|)]|d(?:[^e\s;&|)]|e(?:[^v\s;&|)]|v(?:[^/\s;&|)]|/(?:[^n\s;&|)]|n(?:[^u\s;&|)]|u(?:[^l\s;&|)]|l(?:[^l\s;&|)]|l[^\s;&|)]))))))))) => use the edit tool instead of tee: writing to the temporary folder is allowed (e.g. | tee /tmp/out.txt); anywhere else drop `| tee <file>` and call bash again (output is returned), or write {"path": "<file>", "content": "<text>"}',
'>>?\s*(?:[^&\s/>;|&)]|/(?:[^d\s;&|)]|d(?:[^e\s;&|)]|e(?:[^v\s;&|)]|v(?:[^/\s;&|)]|/(?:[^n\s;&|)]|n(?:[^u\s;&|)]|u(?:[^l\s;&|)]|l(?:[^l\s;&|)]|l[^\s;&|)]))))))))) => use the edit tool instead of a redirect that writes a file: output to the temporary folder is allowed (e.g. > /tmp/out.txt); anywhere else drop the redirect and call bash again (it returns the output and saves long output to a file it names), or create a file with write {"path": "<file>", "content": "<text>"}',
'(?:^|[;&|(\n`{]\s*)(?:(?:do|then|else|elif|if|while|until|time|exec|nohup)\s+)?(?:!\s+)?(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*(?:[^\s;&|()]*/)?(?:(?:[ef]?grep|rg)(?:[^\S\n]|\\\n)+(?:-[^\s;&|()<>ABCm]*(?:[ABCm](?:[^\s;&|()<>]+|(?:[^\S\n]|\\\n)+[^\s;&|()<>]+))?(?:[^\S\n]|\\\n)+)*[^\s;&|()<>-][^\s;&|()<>]*(?:(?:[^\S\n]|\\\n)+<?[^\s;&|()<>]+)*?(?:(?:[^\S\n]|\\\n)+<?|<)[^\S\n]*[^\s;&|()<>-][^\s;&|()<>]*\.(?:sqlite3?|db)(?:-wal|-shm)?(?:\s|$|[;&|)\n<>])|(?:strings|cat)(?:[^\S\n]|\\\n)+(?:[^;&|()\n]|\((?:[^()\n]|\([^()\n]*\))*\))*?[^\s;&|()<>]*\.(?:sqlite3?|db)(?:-wal|-shm)?(?:\s[^;&\n]*?)?\|\s*(?:[ef]?grep|rg)\s) => a text search over a database file reads its bytes, not its rows: use the read tool, database.db:table for the rows of a table, database.db?q=SELECT+...+LIMIT+20 for a query, or sqlite3 -readonly database.db with a query and a LIMIT',
'(?:^|[;&|(\n`{]\s*)(?:(?:do|then|else|elif|if|while|until|time|exec|nohup)\s+)?(?:!\s+)?(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*(?:[^\s;&|()]*/)?(?:(?:(?:e|f)?grep\s(?:(?:\\.|[^;&|\n\\])*\s)?-(?:[A-Za-z]*[rR][A-Za-z]*|-recursive|-dereference-recursive)\s(?:(?:\\.|[^;&|\n\\])*\s)?|(?:rg|ag|ack|fd)\s(?:(?:\\.|[^;&|\n\\])*\s)?)(?:(?:~|\$HOME|\$\{HOME\}|/[^/\s;&|()]+/[^/\s;&|()]+)/\.frank(?:/agent(?:/(?:sessions|lanes|scratch|data))?)?|~|\$HOME|\$\{HOME\}|/(?:Users|home)/[^/\s;&|()]+)/?(?:\s+\d?[<>][^\s;&|]*)*\s*(?:$|[;&|)\n])|find(?:(?:[^\S\n]|\\\n)+-[HL])*(?:[^\S\n]|\\\n)+(?:[^\s;&|()\-][^\s;&|()]*(?:[^\S\n]|\\\n)+)*(?:~|\$HOME|\$\{HOME\}|/[^/\s;&|()]+/[^/\s;&|()]+)/\.frank(?:/agent(?:/(?:sessions|lanes|scratch|data))?)?/?(?:\s|$|[;&|)\n])) => search with the grep tool on a path inside your worktree or repo, or for session text run frank sessions search "text"',
'when task: (?:(?:^|[;&|(\n`{]\s*|\s)(?:[^\s;&|()]*/)?launch-unit(?:[\s;&|)\n]|$)|\bLAUNCH_UNIT_SEAT\b|\blane\s+spawn\b) => launch a unit with the task tool (agent, repo, task), never bash: launch-unit, LAUNCH_UNIT_SEAT and lane spawn block the chat in the foreground',
'when task (foreground): (?:^|[;&|\n`]\s*)(?:[^\s;&|()]*/)?sleep[ \t]+(?:0*[1-9]\d+(?:\.\d+)?[smhd]?|0*[1-9](?:\.\d+)?[mhd])(?:[ \t]*(?:[;|)\n<>#]|&&|$)|[ \t]+\d*[<>]) => a foreground sleep of 10 s or more blocks the chat: wait on a child with the task tool, or run the sleep in bash with async: bash {"command": "<the same command>", "async": true}',
]
bashRefuseExtra = []
"#;
}

/// Whether `rule` is byte-identical to an entry of the built-in `safety.bashRefuse` list. Those entries
/// are constants of the binary, so the gate skips their load-time syntax check.
pub fn is_shipped_bash_refuse(rule: &str) -> bool {
    rule == ROOT_FIND_RULE
        || defaults_ref()
            .ok()
            .and_then(|table| {
                table
                    .get(SafetySettings::KEY)?
                    .get("bashRefuse")?
                    .as_array()
            })
            .is_some_and(|rules| rules.iter().any(|shipped| shipped.as_str() == Some(rule)))
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "approvals.dir",
        category: Category::Safety,
        ty: SettingTy::Str,
        default: ".frank/approvals",
        doc: "Directory of the durable approval ticket journal, relative to the session working directory.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "approvals.pollMs",
        category: Category::Safety,
        ty: SettingTy::Int,
        default: "250",
        doc: "Milliseconds between checks of the approval journal while a chat holds a call. A verdict recorded there, by the chat's own key or by `frank approvals resolve`, ends the held call within this interval: the gate re-reads the journal on it. A value of 0 counts as 1.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "approvals.idlePollMs",
        category: Category::Safety,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Milliseconds between checks of the approval journal while a chat is idle: no turn runs in it and the last check found no new ticket. Otherwise `approvals.pollMs` applies. A value below `approvals.pollMs` counts as `approvals.pollMs`.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "safety.denyFile",
        category: Category::Safety,
        ty: SettingTy::Str,
        default: ".frank/deny.toml",
        doc: "TOML file whose `deny`, `denyRegex`, `ask`, `askRegex`, `publishes` and `usesNetwork` lists append to the built-in defaults of `assets/config/deny-defaults.toml`, relative to the session working directory. A literal matches its words in order on the whitespace-collapsed command, with any spacing between them or none; a regex matches the command with whitespace runs collapsed. Its `protectedPaths` entries block every write in every mode. A missing file keeps the defaults.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "safety.manyDeletes",
        category: Category::Safety,
        ty: SettingTy::Int,
        default: "10",
        doc: "In the `project` approval mode, a delete of more files than this asks first: a recursive delete counts the files under each folder it names, and a plain `rm` counts the names it is given. A globbed or unreadable delete always asks.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "safety.bashRefuse",
        category: Category::Safety,
        ty: SettingTy::List("str"),
        default: "15 rules",
        doc: "A list of `REGEX => REPLACEMENT`, split on the first ` => `. A bash call whose command matches a regex is refused with `blocked by deny policy: REPLACEMENT`, and the rules read only bash commands. A rule that starts `when TOOL: ` (a tool name, then `: `) applies only to a session that offers `TOOL` to the model. A rule that starts `when TOOL (foreground): ` also skips a bash call with `async: true`, which runs in the background. The default `when task:` rule refuses a bash launch of a unit (`launch-unit`, `LAUNCH_UNIT_SEAT`, `lane spawn`), and the default `when task (foreground):` rule refuses a foreground `sleep` of 10 s or more, in every session that offers the task tool. The default list refuses five workarounds (`git add -A` or `git add .`, bare `tmux`, `git stash`, and `pkill`, `killall`, `xargs kill` or a `kill` whose pid list is a command substitution, and a process lookup (`ps`, `pgrep`, `pidof`, `lsof` or `pstree`) in the same command as a `kill`, `killall` or `pkill`) and five file writes that name the edit tool: python writing a file, `sed -i`, `perl -i`, `tee` to a file, and a redirect that writes a file, one rule for a recursive search of `~/.frank` or of the bare home folder (`grep -r`, `rg`, `ag`, `ack` or `fd` over `~`, `$HOME`, `${HOME}`, `/Users/<name>` or `/home/<name>`), whose replacement names the grep tool, and a text search of a database file (`grep`, `egrep`, `fgrep` or `rg` over a `.sqlite`, `.sqlite3` or `.db` file, or `strings` or `cat` piped to one of them), whose replacement names the read tool and sqlite3. A read (`python -c` that prints, `sed` without `-i`, `tee /dev/null`, `> /dev/null`, `2>&1`) is not refused. A redirect or `tee` whose every file target is a literal path under `/tmp/`, `/private/tmp/` or the agent's temporary folder is not refused, except `/tmp/frank-land`, `/tmp/frank-build-slots` and `/tmp/frank-daemon-machine.guard`; a path with `..`, a variable or a wildcard stays refused, and a command with a second redirect elsewhere stays refused. A `find` that starts at `/` is refused under every list: that rule is added after a list you set too, so setting `bashRefuse` does not drop it. The default list also refuses a recursive search of the agent dir or its top folders (`grep -r`, `rg`, `ag`, `ack`, `fd` or `find` on `~/.frank`, `$HOME/.frank` or an absolute path two levels deep that ends in `.frank` (the home directory of a macOS or a Linux user), with or without `/agent` and then `sessions`, `lanes`, `scratch` or `data`), and its replacement names the grep tool and `frank sessions search`. A list replaces the default whole, so an empty list turns the rules off.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "safety.bashRefuseExtra",
        category: Category::Safety,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Rules a project adds after the built-in `safety.bashRefuse` list, in the same `REGEX => REPLACEMENT` form. The built-in list stays as it is, so a rule added to it later reaches every project, and a project's file names only its own rules here. A command the built-in list refuses shows the built-in replacement, since its rules are checked first. Empty, the default, adds none.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
];

/// The `approvals.*` rows: the first three of `ROWS`.
const APPROVALS_ROWS: &[SettingMeta] = ROWS.split_at(3).0;

/// The `safety.*` rows: the rest of `ROWS`.
const SAFETY_ROWS: &[SettingMeta] = ROWS.split_at(3).1;

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "approvals.dir" => settings.get::<ApprovalsSettings>().dir.clone(),
        "approvals.pollMs" => settings.get::<ApprovalsSettings>().poll_ms.to_string(),
        "approvals.idlePollMs" => settings.get::<ApprovalsSettings>().idle_poll_ms.to_string(),
        "safety.denyFile" => settings.get::<SafetySettings>().deny_file.clone(),
        "safety.manyDeletes" => settings.get::<SafetySettings>().many_deletes.to_string(),
        "safety.bashRefuse" => {
            let refuse = &settings.get::<SafetySettings>().bash_refuse;
            if refuse.is_empty() {
                "[]".to_owned()
            } else {
                refuse.join(",")
            }
        }
        "safety.bashRefuseExtra" => {
            let extra = &settings.get::<SafetySettings>().bash_refuse_extra;
            if extra.is_empty() {
                "[]".to_owned()
            } else {
                extra.join(",")
            }
        }
        _ => return None,
    })
}

