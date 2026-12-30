//! The integration hosts: the host table `hosts.toml` under the seed's `adapters/` folder, and the
//! placement of each named skill folder into a host's skills folder, file by file.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::profile::{BASE_DIR, PROFILES_DIR, SKILLS_DIR};
use crate::seed::{ADAPTERS_DIR, named, shipped_files, write_file};

/// The host table's file name under the seed's [`ADAPTERS_DIR`].
pub const HOSTS_FILE: &str = "hosts.toml";

/// The host table `assets/adapters/hosts.toml`: the skill folders every host gets, the rule for the
/// config directory, and one row per host. Unknown keys in the file are ignored.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostTable {
    pub install: Vec<String>,
    pub config_env: String,
    pub config_default: String,
    pub hosts: BTreeMap<String, Host>,
}

/// One host's row under `[hosts.<name>]`. `skills` is the user-level folder, `project` the folder
/// relative to the project root, and `unverified` marks a `skills` path not read from the host's own
/// documentation.
#[derive(Deserialize)]
pub struct Host {
    pub skills: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub unverified: bool,
}

/// Reads the host table at `<seed>/adapters/hosts.toml`. A read or parse failure names that path.
pub fn host_table(seed: &Path) -> io::Result<HostTable> {
    let path = seed.join(ADAPTERS_DIR).join(HOSTS_FILE);
    let text = fs::read_to_string(&path).map_err(|error| named(&path, error))?;
    toml::from_str(&text).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {error}", path.display()),
        )
    })
}

/// What [`install_skills`] did with one file: wrote it, found the same bytes already there, or left
/// a file that differs, or a path that is not a plain file, untouched.
pub enum Placed {
    Wrote(PathBuf),
    Same(PathBuf),
    Left(PathBuf),
}

/// Places each named shipped skill folder, `profiles/base/skills/<name>/`, under `dest/<name>/`, file
/// by file. A file with no entry at its destination is written, unless `dry_run`, and reported
/// `Wrote`. A file already there with the same bytes is `Same`. Anything else, including a symbolic
/// link, is `Left` and not touched. A name the seed does not ship is an error.
pub fn install_skills(
    seed: &Path,
    names: &[String],
    dest: &Path,
    dry_run: bool,
) -> io::Result<Vec<Placed>> {
    let mut placed = Vec::new();
    for name in names {
        let src_root = seed
            .join(PROFILES_DIR)
            .join(BASE_DIR)
            .join(SKILLS_DIR)
            .join(name);
        if !src_root.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} is not a shipped skill folder", src_root.display()),
            ));
        }
        let mut rels = Vec::new();
        shipped_files(&src_root, Path::new(""), &mut rels)?;
        for rel in rels {
            placed.push(place_one(
                &src_root.join(&rel),
                &dest.join(name).join(&rel),
                dry_run,
            )?);
        }
    }
    Ok(placed)
}

/// Applies the [`install_skills`] rule to one shipped file and its destination.
fn place_one(src: &Path, dst: &Path, dry_run: bool) -> io::Result<Placed> {
    let meta = match fs::symlink_metadata(dst) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !dry_run {
                let mode = fs::metadata(src)
                    .map_err(|error| named(src, error))?
                    .permissions();
                let bytes = fs::read(src).map_err(|error| named(src, error))?;
                write_file(dst, &bytes, &mode)?;
            }
            return Ok(Placed::Wrote(dst.to_path_buf()));
        }
        Err(error) => return Err(named(dst, error)),
    };
    if !meta.is_file() {
        return Ok(Placed::Left(dst.to_path_buf()));
    }
    let seed_bytes = fs::read(src).map_err(|error| named(src, error))?;
    let dst_bytes = fs::read(dst).map_err(|error| named(dst, error))?;
    if dst_bytes == seed_bytes {
        Ok(Placed::Same(dst.to_path_buf()))
    } else {
        Ok(Placed::Left(dst.to_path_buf()))
    }
}
