use super::*;
use crate::lanes::LanesSettings;

/// Lane display and mail rows, kept out of `lanes.rs` so that file stays under its size budget.
pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "lanes.shortMailBytes",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "300",
        doc: "A lane report shorter than this many bytes is coalesced with the other short reports that settle in the same second: they go to the owner as one mail listing each lane id and first line. A report of at least this many bytes goes whole, in its own mail.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.listPageSize",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "25",
        doc: "Default number of rows the `frank lane list` table prints per page when `--limit` is not given. 0 prints every row. `--json` is never paged by it.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.reportPageBytes",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "8192",
        doc: "Default byte cap for `frank lane show LANE --report` when `--limit` is not given. 0 prints the whole report. The same cap bounds the copy the session archive stores in `lane_runs.report`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.reportDir",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "The folder each settled lane's report is saved under, as `<dir>/<date>-<label or lane id>/report.md` with a front matter block naming the lane, seat, model and kind. Empty saves no report file. A report that is blank is not saved. Read at each settle. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.reportTemplates",
        category: Category::Lanes,
        ty: SettingTy::Table("str"),
        default: "{}",
        doc: "Template file per deliverable kind (`code`, `research`, `plan`, `review`, ...), keyed by kind. A lane whose brief names a `deliverable:` uses that kind, else its playbook's file stem. The file's `##` headings are appended under the brief's `# Report` section, so the lane fills them in its yield. A relative path is read under the agent directory, then the seed. Empty adds no template. Read at each spawn and settle. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let lanes = settings.get::<LanesSettings>();
    match id {
        "lanes.shortMailBytes" => Some(lanes.short_mail_bytes.to_string()),
        "lanes.listPageSize" => Some(lanes.list_page_size.to_string()),
        "lanes.reportPageBytes" => Some(lanes.report_page_bytes.to_string()),
        "lanes.reportDir" => Some(lanes.report_dir.clone()),
        "lanes.reportTemplates" => Some(if lanes.report_templates.is_empty() {
            "{}".to_owned()
        } else {
            lanes
                .report_templates
                .iter()
                .map(|(kind, path)| format!("{kind}={path}"))
                .collect::<Vec<_>>()
                .join(", ")
        }),
        _ => None,
    }
}
