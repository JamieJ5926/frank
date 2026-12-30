use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_TRACKED_FILES: usize = 5000;
/// The landing count the public cut writes into its neutral-defaults commit, for a tree whose `land/*` tags it dropped.
const LANDINGS_FILE: &str = "crates/frank-cli/landings.txt";

fn main() {
    println!("cargo:rerun-if-env-changed=FRANK_BUILD_SHA");
    println!("cargo:rerun-if-env-changed=FRANK_VERSION");

    let overrides = (
        env_override("FRANK_BUILD_SHA"),
        env_override("FRANK_VERSION"),
    );
    let root = repo_root();
    if overrides.0.is_none() || overrides.1.is_none() {
        emit_git_reruns(&root);
    }
    let value = overrides.0.unwrap_or_else(|| git_build_value(&root));
    println!("cargo:rustc-env=FRANK_BUILD_SHA={value}");
    let version = overrides.1.unwrap_or_else(|| landing_version(&root));
    println!("cargo:rustc-env=FRANK_VERSION={version}");
}

fn env_override(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// `{major}.{minor}.{landings}`. Major and minor come from `[workspace.package] version` in the root
/// `Cargo.toml`. A missing version fails the build, with no fallback. The
/// patch comes from the public cut's recorded count or the `land/*` tags reachable from HEAD.
fn landing_version(root: &Path) -> String {
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    let workspace = manifest
        .split("[workspace.package]")
        .nth(1)
        .and_then(|section| section.split("\n[").next())
        .unwrap_or_default();
    let base = workspace
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == "version").then(|| value.trim().trim_matches('"').to_string())
        })
        .unwrap_or_else(|| {
            panic!(
                "frank-build-stamp build.rs: no `version` under [workspace.package] in {}",
                root.join("Cargo.toml").display()
            )
        });
    let (major_minor, _) = base.rsplit_once('.').unwrap_or((base.as_str(), "0"));
    let landings = landings_file(root).unwrap_or_else(|| landing_count(root));
    format!("{major_minor}.{landings}")
}

fn landings_file(root: &Path) -> Option<usize> {
    let path = root.join(LANDINGS_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            println!("cargo:rerun-if-changed={}", path.display());
            Some(text.trim().parse().unwrap_or_else(|_| {
                panic!(
                    "frank-build-stamp build.rs: {} is not a landing count",
                    path.display()
                )
            }))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => panic!("frank-build-stamp build.rs: cannot read {}: {err}", path.display()),
    }
}

fn landing_count(root: &Path) -> usize {
    let config = git_path(root, "config");
    if config.exists() {
        println!("cargo:rerun-if-changed={}", config.display());
    }
    let Some(head) = git(root, &["rev-parse", "--verify", "HEAD^{commit}"]) else {
        return 0;
    };
    let head = head.trim();
    // Source fixtures without origin need only Git; public cuts use the file above and omit the slot script.
    if git(root, &["remote", "get-url", "origin"]).is_none() {
        return git(root, &["tag", "-l", "land/*", "--merged", head])
            .map_or(0, |tags| tags.lines().filter(|tag| tag.starts_with("land/")).count());
    }
    let slot = root.join("tools/build-slot.sh");
    if slot.exists() {
        println!("cargo:rerun-if-changed={}", slot.display());
    }
    if let Ok(output) = Command::new("bash")
        .arg(slot)
        .arg("--landing-count")
        .arg(root)
        .arg(head)
        .output()
    {
        for warning in String::from_utf8_lossy(&output.stderr).lines() {
            println!("cargo:warning={warning}");
        }
        if output.status.success()
            && let Ok(count) = String::from_utf8_lossy(&output.stdout).trim().parse()
        {
            return count;
        }
    }
    println!("cargo:warning=cannot count land tags at {head}; using zero");
    0
}

fn git_build_value(root: &Path) -> String {
    let sha = git(root, &["rev-parse", "--short", "HEAD"])
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let dirty = git(root, &["status", "--porcelain"]).is_some_and(|out| !out.trim().is_empty());
    if dirty { format!("{sha}-dirty") } else { sha }
}

fn emit_git_reruns(root: &Path) {
    println!(
        "cargo:rerun-if-changed={}",
        git_path(root, "HEAD").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        git_path(root, "index").display()
    );
    // A landing adds a land tag without a new commit in the build tree, so the tags reshape the version.
    for tags in [git_path(root, "packed-refs"), git_path(root, "refs/tags")] {
        if tags.exists() {
            println!("cargo:rerun-if-changed={}", tags.display());
        }
    }
    if let Some(reference) = git(root, &["rev-parse", "--symbolic-full-name", "HEAD"])
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty() && value.as_str() != "HEAD")
    {
        // A branch that was packed has no loose ref file. Cargo reruns the script on every build while a
        // tracked path is missing, so the packed-refs file stands in for it.
        let loose = git_path(root, &reference);
        let tracked = if loose.exists() {
            loose
        } else {
            git_path(root, "packed-refs")
        };
        if tracked.exists() {
            println!("cargo:rerun-if-changed={}", tracked.display());
        }
    }
    // Tracked files are listed so an unstaged edit refreshes the dirty suffix; HEAD and index alone miss it.
    if let Some(listing) = git(root, &["ls-files", "-z", "--full-name"]) {
        for file in listing
            .split('\0')
            .filter(|file| !file.is_empty())
            .take(MAX_TRACKED_FILES)
        {
            println!("cargo:rerun-if-changed={}", root.join(file).display());
        }
    }
}

fn git_path(root: &Path, name: &str) -> PathBuf {
    git(root, &["rev-parse", "--git-path", name])
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(|value| root.join(value))
        .unwrap_or_else(|| root.join(".git").join(name))
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn repo_root() -> PathBuf {
    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string()));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest_dir)
}
