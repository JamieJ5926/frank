use super::bash::BashSettings;
use super::*;

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "bash.defaultTimeoutSecs",
        category: Category::Tools,
        ty: SettingTy::Float,
        default: "300",
        doc: "Seconds a `bash` call may run when the call names no `timeout`, after which its process group is killed. A background job keeps this deadline too. A call's `timeout` overrides it, and `timeout: 0` in a call lifts the deadline for that call. `0` here means no default deadline. Must be at most `[bash] maxTimeoutSecs`.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.procHeadroom",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "0",
        doc: "Processes a `bash` shell leaves free below the hard RLIMIT_NPROC. A nonzero value sets the shell's soft limit to the hard limit minus this many, never above the soft limit already in force, so a runaway fork loop fails before the hard limit. The limit does not depend on how many processes run when the shell starts. The default `0` sets no cap, so the shell keeps the soft RLIMIT_NPROC the daemon raised at start. No cap is set when the value is not below the hard limit or the limit cannot be read.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let bash = settings.get::<BashSettings>();
    Some(match id {
        "bash.defaultTimeoutSecs" => bash.default_timeout_secs.to_string(),
        "bash.procHeadroom" => bash.proc_headroom.to_string(),
        _ => return None,
    })
}
