use super::*;

/// The `[webfetch]` table of the settings layers: limits and the host policy for `webfetch`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebfetchSettings {
    /// Most bytes of raw response body one `webfetch` call reads before it stops.
    pub max_body_bytes: usize,
    /// Most bytes of converted page text one `webfetch` call returns.
    pub max_bytes: usize,
    /// Seconds one `webfetch` request may take, end to end.
    pub timeout_secs: u64,
    /// Most redirects one `webfetch` call follows.
    pub max_redirects: u32,
    /// Lets `webfetch` reach loopback, link-local, private and metadata addresses.
    pub allow_private_hosts: bool,
}

/// One `webSearch.model` value in settings.toml: a single row or an ordered fallback list.
#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

/// `webSearch.model` accepts a scalar string or an ordered array of strings. Scalar `""`
/// means no rows; an array keeps its order and drops only exactly empty strings.
fn models_of<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(model) => {
            if model.is_empty() {
                Vec::new()
            } else {
                vec![model]
            }
        }
        OneOrMany::Many(models) => models.into_iter().filter(|model| !model.is_empty()).collect(),
    })
}

/// The `[webSearch]` table: the catalog rows `web_search` asks in order, and its limits.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebSearchSettings {
    /// Catalog rows `web_search` sends its query to, in order, as `provider/id` or a bare id.
    /// Empty: the tool is not offered.
    #[serde(deserialize_with = "models_of")]
    pub model: Vec<String>,
    /// Seconds one `web_search` source may take, end to end.
    pub timeout_secs: u64,
    /// Most https citations one call returns.
    pub limit: u64,
}

impl WebSearchSettings {
    /// The only gate that offers `web_search`: an empty `model` leaves the tool out.
    pub fn offered(&self) -> bool {
        !self.model.is_empty()
    }

    /// The dispatch-time refusal for a spawn whose tools include `web_search` when the
    /// configured rows declare no `hostedTools`, mirroring `web_search`'s own guard verbatim.
    /// A single row keeps the exact unknown/off/no-hostedTools behavior and message. For a list,
    /// unknown and switched-off rows are skipped, any known enabled row with `hostedTools` lets
    /// the tool search, and otherwise the refusal names every known enabled row without them.
    /// `None` means no dispatch refusal. A scalar unknown row or switched-off provider stays
    /// unoffered; a list skips those rows and reports them if every source fails.
    pub fn refusal(
        &self,
        agent_dir: &std::path::Path,
        disabled_providers: &[String],
    ) -> Option<String> {
        if !self.offered() {
            return None;
        }
        let mut unsearchable = Vec::new();
        for id in &self.model {
            // An unknown row is not a dispatch refusal: lane build already reports that config
            // error with context, so turning it into this differently-shaped message would hide it.
            let Ok(row) = frank_ai::catalog::find(id, agent_dir) else {
                continue;
            };
            if disabled_providers.contains(&row.model.provider) {
                continue;
            }
            if !row.model.hosted_tools.is_empty() {
                return None;
            }
            unsearchable.push(row.model.key().to_string());
        }
        let Some(first) = unsearchable.first() else {
            return None;
        };
        let (rows, lack) = if unsearchable.len() == 1 {
            (first.clone(), "the row declares")
        } else {
            (unsearchable.join(", "), "the rows declare")
        };
        Some(format!(
            "web_search cannot search on {rows}: {lack} no hostedTools. Set webSearch.model to a row that declares hostedTools ({})",
            searchable_rows(agent_dir)
        ))
    }
}

/// The catalog rows that declare `hostedTools`, as `provider/id`, for the refusal line.
pub fn searchable_rows(agent_dir: &std::path::Path) -> String {
    let names = frank_ai::catalog::load_merged(agent_dir)
        .map(|rows| {
            rows.iter()
                .filter(|row| !row.model.hosted_tools.is_empty())
                .map(|row| row.model.key().to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if names.is_empty() {
        "none in the catalog".to_owned()
    } else {
        names.join(", ")
    }
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "webfetch.maxBodyBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "52428800",
        doc: "Most bytes of raw response body one `webfetch` call reads before it stops. A body longer than this is cut and the result says so.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "webfetch.maxBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "20000",
        doc: "Most bytes of converted page text one `webfetch` call returns. Longer output is cut and the result says so.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "webfetch.timeoutSecs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "15",
        doc: "Seconds one `webfetch` request may take, end to end.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "webfetch.maxRedirects",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "3",
        doc: "Most redirects one `webfetch` call follows. Each hop is checked the same way as the first.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "webfetch.allowPrivateHosts",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Lifts the refusal of loopback, link-local, private and cloud-metadata addresses for `webfetch`. Off by default.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "webSearch.model",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "",
        doc: "Catalog row or ordered fallback list `web_search` sends its query to, as `provider/id` or a bare id. In settings.toml this key takes one string or an ordered array of strings; empty strings in an array are ignored. Empty means `web_search` is not offered, even where `defaultTools` or a seat names it. The request declares no function tool. A row searches when its `hostedTools` names the provider's search tool, such as `web_search`. With a list, rows are tried in order and `web_search` continues to the next row on errors, rate limits or zero https citations, attributing the results and their sources to the row that answered. For a list, unknown rows and rows whose provider is switched off are skipped. A row whose `hostedTools` is empty fails that row before any request: `web_search` cannot search on it, and the error names the rows that declare `hostedTools`. An `anthropic-messages` hosted row whose reply carries no `web_sources` refuses that row: no search ran, so its URLs would be model recall. Other apis cannot report sources, so the hosted tool the request declares decides. The tool still keeps only the https URLs: the sources the search returned, then those the reply writes. A row that draws its key from accounts is used the same way as any other row. A spawn whose tools include `web_search` is refused at dispatch when a single row declares no `hostedTools`, or for a list when every known enabled row does, naming all of them. With one string, an empty model, unknown row or switched-off provider leaves the tool unoffered; a list skips unknown and switched-off rows and names them in the tool's error when every source fails.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "webSearch.timeoutSecs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "45",
        doc: "Seconds one `web_search` source may take, end to end: with an ordered `webSearch.model` fallback list each row gets this timeout, while a non-zero `loop.toolTimeoutSecs` remains the outer policy for the whole call. Outside a list, a non-zero `loop.toolTimeoutSecs` replaces it. A value of 0 counts as 1.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "webSearch.limit",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "5",
        doc: "Most https citations one `web_search` call returns, and the count a call that names no `limit` gets. A value of 0 counts as 1.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let webfetch = settings.get::<WebfetchSettings>();
    let web_search = settings.get::<WebSearchSettings>();
    Some(match id {
        "webfetch.maxBodyBytes" => webfetch.max_body_bytes.to_string(),
        "webfetch.maxBytes" => webfetch.max_bytes.to_string(),
        "webfetch.timeoutSecs" => webfetch.timeout_secs.to_string(),
        "webfetch.maxRedirects" => webfetch.max_redirects.to_string(),
        "webfetch.allowPrivateHosts" => webfetch.allow_private_hosts.to_string(),
        "webSearch.model" => match web_search.model.len() {
            0 => String::new(),
            1 => web_search.model[0].clone(),
            // TOML array text, not Rust debug formatting, so a settings reader can parse it back.
            _ => toml::Value::Array(
                web_search.model.iter().cloned().map(toml::Value::String).collect(),
            )
            .to_string(),
        },
        "webSearch.timeoutSecs" => web_search.timeout_secs.to_string(),
        "webSearch.limit" => web_search.limit.to_string(),
        _ => return None,
    })
}

/// The `[webfetch]` keys, in registry order.
pub const WEBFETCH_ROWS: &[SettingMeta] = ROWS.split_at(5).0;

/// The `[webSearch]` keys, in registry order.
pub const WEB_SEARCH_ROWS: &[SettingMeta] = ROWS.split_at(5).1;

impl Group for WebfetchSettings {
    type Doc = Settings;
    const KEY: &'static str = "webfetch";
    const ROWS: &'static [SettingMeta] = WEBFETCH_ROWS;
    const DEFAULTS: &'static str = r#"maxBodyBytes = 52428800
maxBytes = 20000
timeoutSecs = 15
maxRedirects = 3
allowPrivateHosts = false
"#;
}

impl Group for WebSearchSettings {
    type Doc = Settings;
    const KEY: &'static str = "webSearch";
    const ROWS: &'static [SettingMeta] = WEB_SEARCH_ROWS;
    const DEFAULTS: &'static str = r#"model = ""
timeoutSecs = 45
limit = 5
"#;
}
