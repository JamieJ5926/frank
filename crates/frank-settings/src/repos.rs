//! `[repos]`: the checkouts this machine holds, by repository identity. A lane spawned from another
//! machine names a repository, never a path, and the daemon that receives it looks the identity up
//! here.

use super::*;

/// Repository identity to the absolute path of this machine's checkout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct ReposSettings(BTreeMap<String, String>);

pub const ROWS: &[SettingMeta] = &[SettingMeta {
    id: "repos",
    category: Category::Build,
    ty: SettingTy::Table("str"),
    default: "{}",
    doc: "Repository to the absolute path of this machine's checkout of it. Each key is a remote URL, and the https, ssh and scp forms of one repository match each other, so `https://github.com/o/r.git` and `git@github.com:o/r` are the same entry, and two keys that name one repository are refused. A lane another machine spawns names its repository and a commit, and this machine runs it in a worktree of the checkout named here, fetching the commit from `origin` first when the checkout lacks it. A repository with no entry is refused with `repo_unmapped`. Global layer only. An edit to `[repos]` takes effect on the next admission, with no restart.",
    project_settable: false,
    apply: Apply::Live,
    scope: Scope::Machine,
}];

impl Group for ReposSettings {
    type Doc = Settings;
    const KEY: &'static str = "repos";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = "";
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    if id != "repos" {
        return None;
    }
    let pairs: Vec<String> = settings
        .get::<ReposSettings>()
        .0
        .iter()
        .map(|(key, path)| format!("{key}={path}"))
        .collect();
    Some(if pairs.is_empty() {
        "{}".to_owned()
    } else {
        pairs.join(", ")
    })
}

pub fn check(settings: &Settings) -> Result<()> {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for (key, path) in &settings.get::<ReposSettings>().0 {
        let Some(id) = identity(key) else {
            bail!("repos has the key {key:?}, which is not a remote URL");
        };
        ensure!(
            Path::new(path).is_absolute(),
            "repos.{key} must be an absolute path, got {path:?}"
        );
        if let Some(other) = seen.insert(id.clone(), key) {
            bail!("repos.{key} and repos.{other} are the same repository, {id}");
        }
    }
    Ok(())
}

impl ReposSettings {
    /// The checkout path of every `[repos]` entry, in key order, whatever URL each key names.
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.0.values().map(|path| Path::new(path.as_str()))
    }

    /// This machine's checkout of the repository `remote` names, when `[repos]` maps it.
    pub fn checkout(&self, remote: &str) -> Option<&Path> {
        let wanted = identity(remote)?;
        self.0
            .iter()
            .find(|(key, _)| identity(key).as_deref() == Some(wanted.as_str()))
            .map(|(_, path)| Path::new(path.as_str()))
    }
}

/// The identity of the repository a remote URL names: `host/path`, with the scheme, the user, the
/// port, a trailing slash and a trailing `.git` dropped and the host lowercased. The https, ssh and
/// scp forms of one repository give one identity, and an identity gives itself. `None` for text
/// that names no host and path, such as a local path.
pub fn identity(remote: &str) -> Option<String> {
    let text = remote.trim();
    if text.is_empty() || text.chars().any(char::is_whitespace) {
        return None;
    }
    let (authority, path, has_scheme) = match text.split_once("://") {
        Some((_, rest)) => {
            let (authority, path) = rest.split_once('/')?;
            (authority, path, true)
        }
        None => {
            let (authority, path) = text.split_once(['/', ':'])?;
            (authority, path, false)
        }
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if has_scheme {
        host.rsplit_once(':').map_or(host, |(host, _)| host)
    } else {
        host
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).trim_matches('/');
    if host.is_empty() || path.is_empty() || host.contains('/') {
        return None;
    }
    Some(format!("{}/{path}", host.to_ascii_lowercase()))
}
