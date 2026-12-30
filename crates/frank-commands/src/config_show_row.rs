//! `ShowRow`, the `frank config show --json` row and its registry fill, moved from `config_show.rs`.

use frank_settings as settings;

/// One row of the `frank config show --json` envelope: the plain line's id, value and source,
/// with the registry's `project_settable` for a registry row. A synthetic row (model, catalog
/// gateways, `provider.<id>.enabled`, `account.<label>`, `roots`) sets it false. `kind` is
/// `setting` for a registry row and names the synthetic's origin otherwise: `model` for rows
/// from the default model row, `catalog` for `gateways`, `provider` for `provider.<id>.enabled`,
/// `account` for `account.<label>` and `roots` for the `roots` row.
#[derive(serde::Serialize)]
pub(crate) struct ShowRow {
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) value: String,
    pub(crate) source: String,
    pub(crate) project_settable: bool,
    /// The type name (`integer`, `bool`, …): the registry type for a setting row, the computed
    /// value's type for a synthetic row.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) r#type: String,
    /// What the key is: the registry doc text for a setting row, a description of the computed
    /// value for a synthetic row.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) doc: String,
    /// The registry default, rendered; empty for a synthetic row.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) default: String,
    /// `agent` or `machine`: whether `frank host update` sends the key. Filled from the registry; empty for a
    /// synthetic row, which is not a settings key.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) scope: String,
}

impl ShowRow {
    /// The row with its registry type, doc and default filled in, when `id` is a registry key;
    /// a synthetic row gets the type of the value it carries and a doc naming it computed.
    pub(crate) fn with_registry(mut self) -> Self {
        if let Some(meta) = settings::lookup(&self.id) {
            self.r#type = meta.ty.name().to_owned();
            self.doc = meta.doc.to_owned();
            self.default = meta.default.to_owned();
            self.scope = meta.scope.name().to_owned();
            return self;
        }
        let (ty, doc) = match self.kind.as_str() {
            "model" => ("integer", "Computed from the default model row; not a settings key."),
            "catalog" => ("table", "Model gateways from the catalog; not a settings key."),
            "provider" => ("bool", "Whether the provider is enabled; not a settings key."),
            "account" => ("string", "An account row; not a settings key."),
            "roots" => ("string", "The roots registry; not a settings key."),
            _ => ("string", "Computed; not a settings key."),
        };
        self.r#type = ty.to_owned();
        self.doc = doc.to_owned();
        self
    }
}
