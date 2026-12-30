use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDescriptor {
    pub name: String,
    pub endpoint: String,
    pub key_env: String,
    pub models: Vec<String>,
}

#[derive(Debug, Default)]
pub struct DescriptorLoad {
    pub descriptors: Vec<ProviderDescriptor>,
    pub errors: Vec<(PathBuf, String)>,
}

#[derive(Deserialize)]
struct RawDescriptor {
    name: String,
    endpoint: String,
    key_env: String,
    models: Vec<String>,
    #[serde(flatten)]
    extra: std::collections::HashMap<String, toml::Value>,
}

pub fn providers_dir(home: &Path) -> PathBuf {
    home.join(".frank").join("providers.d")
}

pub fn load_dir(dir: &Path) -> DescriptorLoad {
    let mut loaded = DescriptorLoad::default();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return loaded,
        Err(error) => {
            loaded.errors.push((dir.to_path_buf(), error.to_string()));
            return loaded;
        }
    };
    let mut files: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    let mut model_ids = std::collections::HashMap::<String, String>::new();
    for path in files {
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") || !path.is_file() {
            continue;
        }
        let result = fs::metadata(&path)
            .map_err(|error| error.to_string())
            .and_then(|metadata| {
                if metadata.len() > 64 * 1024 {
                    Err("descriptor exceeds 64 KiB".to_owned())
                } else {
                    fs::read_to_string(&path).map_err(|error| error.to_string())
                }
            })
            .and_then(|text| {
                toml::from_str::<RawDescriptor>(&text).map_err(|error| error.to_string())
            })
            .and_then(|raw| {
                if raw.models.len() > 1024 {
                    return Err("descriptor has more than 1024 models".to_owned());
                }
                if let Some(field) = raw.extra.keys().find(|key| {
                    matches!(
                        key.as_str(),
                        "key" | "api_key" | "token" | "secret" | "password"
                    )
                }) {
                    return Err(format!("secret value field {field:?} is forbidden"));
                }
                if !valid_env_name(&raw.key_env) {
                    return Err(format!("invalid key_env name {:?}", raw.key_env));
                }
                if !valid_endpoint(&raw.endpoint) {
                    return Err("endpoint must be http(s) without credentials".to_owned());
                }
                Ok(ProviderDescriptor {
                    name: raw.name,
                    endpoint: raw.endpoint,
                    key_env: raw.key_env,
                    models: raw.models,
                })
            });
        match result {
            Ok(descriptor) => {
                let file_name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default();
                for model in &descriptor.models {
                    if let Some(other) = model_ids.get(model) {
                        loaded.errors.push((
                            path.clone(),
                            format!("model id {model} already provided by {other}"),
                        ));
                    } else {
                        model_ids.insert(model.clone(), file_name.to_owned());
                    }
                }
                loaded.descriptors.push(descriptor);
            }
            Err(error) => loaded.errors.push((path, error)),
        }
    }
    loaded
}
pub fn write_descriptor(dir: &Path, descriptor: &ProviderDescriptor) -> Result<PathBuf, String> {
    if descriptor.name.is_empty()
        || !descriptor
            .name
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
    {
        return Err(format!("invalid provider name {:?}", descriptor.name));
    }
    if !valid_endpoint(&descriptor.endpoint) {
        return Err("endpoint must be http(s) without credentials".to_owned());
    }
    if !valid_env_name(&descriptor.key_env) {
        return Err(format!("invalid key_env name {:?}", descriptor.key_env));
    }
    if descriptor
        .models
        .iter()
        .any(|model| model.trim().is_empty())
    {
        return Err("models must contain non-empty model ids".to_owned());
    }
    fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|error| error.to_string())?;
    let path = dir.join(format!("{}.toml", descriptor.name));
    let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = dir.join(format!(
        ".{}.{}.{sequence}.tmp",
        descriptor.name,
        std::process::id()
    ));
    let encoded = format!(
        "name = {}\nendpoint = {}\nkey_env = {}\nmodels = [{}]\n",
        toml_basic_string(&descriptor.name),
        toml_basic_string(&descriptor.endpoint),
        toml_basic_string(&descriptor.key_env),
        descriptor
            .models
            .iter()
            .map(|model| toml_basic_string(model))
            .collect::<Vec<_>>()
            .join(", "),
    );
    #[cfg(unix)]
    let options = {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        options
    };
    #[cfg(not(unix))]
    let options = {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        options
    };
    if let Err(error) = options.open(&temp_path).and_then(|mut file| {
        use std::io::Write;
        file.write_all(encoded.as_bytes())?;
        file.sync_all()
    }) {
        let _ = fs::remove_file(&temp_path);
        return Err(error.to_string());
    }
    if let Err(error) = fs::rename(&temp_path, &path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error.to_string());
    }
    fs::File::open(dir)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| error.to_string())?;
    Ok(path)
}
fn toml_basic_string(s: &str) -> String {
    let mut encoded = String::with_capacity(s.len() + 2);
    encoded.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => encoded.push_str("\\\\"),
            '"' => encoded.push_str("\\\""),
            '\n' => encoded.push_str("\\n"),
            '\r' => encoded.push_str("\\r"),
            '\t' => encoded.push_str("\\t"),
            '\u{8}' => encoded.push_str("\\b"),
            '\u{c}' => encoded.push_str("\\f"),
            ch if ch < '\u{20}' || ch == '\u{7f}' => {
                encoded.push_str(&format!("\\u{:04X}", ch as u32));
            }
            ch => encoded.push(ch),
        }
    }
    encoded.push('"');
    encoded
}

fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
        && bytes.all(|byte| matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_'))
}
fn valid_endpoint(endpoint: &str) -> bool {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return false;
    };
    if scheme != "http" && scheme != "https" {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or_default();
    !authority.is_empty() && !authority.contains('@')
}

