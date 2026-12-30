//! Which repository paths are build inputs.

/// The directories the build reads: `crates/` (the sources, and the `include_str!` and `include_bytes!` files in them) and the
/// `assets/` trees the build embeds into the binary: `assets/ext/` and `assets/ext-ts/` through `crates/frank-extensions/build.rs`,
/// and the rest through `include_str!` (`assets/config/`, `assets/export-html/`, `assets/panel/`, `assets/prompts/`, `assets/text/`,
/// `assets/themes/`). `assets/roles/`, `assets/briefs/`, `assets/profiles/`, `assets/adapters/` and `assets/texts/` are read at run
/// time (crates/frank-loader/src/seed.rs) and the install copies `assets/` beside the binary, so they are not build inputs.
/// `docs/**/*.md`, `README.md` are not build inputs: the install copies them into `pages`
/// beside the installed binaries and crates/frank-docs/src/lib.rs `pages()` reads them from there, so a change to them reaches the
/// install with no build. The pages embedded at build time are only the fallback for a binary with no install beside it.
/// `notes/` and the rest of `tools/` (see `BUILD_INPUT_FILES`) are not build inputs either, so a change there lands with no build.
const BUILD_INPUT_DIRS: [&str; 9] = [
    "crates/",
    "assets/config/",
    "assets/export-html/",
    "assets/ext/",
    "assets/ext-ts/",
    "assets/panel/",
    "assets/prompts/",
    "assets/text/",
    "assets/themes/",
];
/// The file names that are build inputs at any depth: the manifests cargo resolves and locks, and the build script.
/// Any path under `.cargo/` or starting with `rust-toolchain` (the toolchain pin) is one too, as in tools/land-branch.sh.
const BUILD_INPUT_NAMES: [&str; 3] = ["Cargo.toml", "Cargo.lock", "build.rs"];
/// Files outside those directories that a crate compiles in with `include_str!`
/// (crates/frank-build/src/gate/generated.rs embeds the first, crates/frank-tools/src/jobs/class.rs the second); a new such
/// include needs a row here.
const BUILD_INPUT_FILES: [&str; 2] = ["tools/ledger-merge.py", "tools/job-classes.tsv"];

pub(crate) fn is_build_input(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    BUILD_INPUT_DIRS.iter().any(|dir| path.starts_with(dir))
        || BUILD_INPUT_NAMES.contains(&name)
        || BUILD_INPUT_FILES.contains(&path)
        || path.starts_with("rust-toolchain")
        || path.starts_with(".cargo/")
}
