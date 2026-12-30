//! The `frank host update` remote commands: the scripts `update_machine` runs on a peer, and the
//! `--dry-run` printer that shows the same text. Both build their commands here, so they cannot drift.

use super::*;
use frank_update::update::{BINARIES, BUILD_PACKAGES};

/// The directories build-slot keeps on the peer after a successful `update` claim.
pub(super) fn source_dir(plan: &UpdatePlan<'_>) -> String {
    remote_path(&plan.work_dir, "wt/update")
}

pub(super) fn dist_dir(plan: &UpdatePlan<'_>) -> String {
    remote_path(&plan.work_dir, ".cargo-target-frank/update/dist")
}

pub(super) fn build_args(plan: &UpdatePlan<'_>) -> Vec<String> {
    let mut args = Vec::from(["update", "cargo", "build", "--profile", "dist", "--locked"].map(str::to_owned));
    for package in BUILD_PACKAGES {
        args.extend(["-p".to_owned(), package.to_owned()]);
    }
    if plan.jobs != 0 {
        args.extend(["--jobs".to_owned(), plan.jobs.to_string()]);
    }
    args
}

/// The script that installs the built binaries and scripts under the row's bin dir on the peer, as a new generation
/// under `.frank-install/generations/<id>`. The live generation is `.frank-install/current`. On a generation-layout
/// peer (`current` exists, each public name a launcher through it) the stage carries the live generation's `pages` and
/// `tools`. On a flat peer (no `current`: the programs and the `assets`, `pages` and `tools` folders are real in the bin
/// dir) the flat programs and real folders are first copied to `builds/<version>-<sha>/` in the bin dir with the time in
/// `replaced-at`, the kept build `frank update --rollback` lists, and the stage carries the flat `pages` and `tools`
/// instead. The kept build is named by the flat `frank --version`; when that fails the script warns and keeps nothing, and a bin dir
/// with no `frank` keeps nothing. Either way the stage gets the binaries, the `update.installedScripts` files over its
/// `tools`, and the worktree's `assets/` copied from `$SRC` (never from the live tree), with the panel's `old-frank` tree
/// from its `crates/frank-sidebar/assets` beside them, because the next step runs the new `frank`, which reads
/// `assets/text` of its own build. Then `current` is flipped to the stage by one rename and each public name is
/// repointed through `current`: the publication `tools/install.sh` performs, in shell, because this script runs on the
/// peer and `frank-update`'s generation helpers run only on a local filesystem. A real `assets`, `pages` or `tools`
/// folder in the bin dir stays in place, because a daemon still running from the flat bin dir reads it, and only a
/// missing one becomes a link. It is no longer updated, except that the `old-frank` subtree of a kept real `assets`
/// folder is refreshed from `$SRC` on every update, for the new `frank-panel`, and a kept real `tools` folder gets each
/// configured `update.installedScripts` file copied over from `$SRC` after the publish, because launchd reads that path.
/// A failed step before the publish changes no public name, and the flat folders keep their contents apart from those
/// refreshes; such a failure otherwise leaves only the stage under `.frank-install/` and the kept build, whole or as its
/// unfinished `.<version>-<sha>.new` folder, under `builds/`.
pub(super) fn install_script(row: &Machine, plan: &UpdatePlan<'_>) -> String {
    let src = source_dir(plan);
    let dist = dist_dir(plan);
    let bin = remote_dir(remote_bin_dir(row, plan));
    let stage_scripts: String = plan
        .installed_scripts
        .iter()
        .map(|rel| {
            let file = rel.rsplit('/').next().unwrap_or(rel);
            format!(
                "install -m 755 \"$SRC/\"{rel} \"$stage/tools/\"{file} || exit 1\n",
                rel = shell_quote(rel),
                file = shell_quote(file),
            )
        })
        .collect();
    let stage_installs: String = BINARIES
        .iter()
        .map(|name| {
            format!(
                "install -m 755 \"$DIST/{name}\" \"$stage/{name}\" || exit 1\n"
            )
        })
        .collect();
    // A flat peer's programs and folders, copied into the staged kept build `$keep`. A program that is not a regular file
    // is skipped, and so is a folder that is a link.
    let kept_programs: String = BINARIES
        .iter()
        .map(|name| {
            format!(
                "if [ -f \"$BIN/{name}\" ]; then cp -p \"$BIN/{name}\" \"$keep/{name}\" || exit 1; fi\n"
            )
        })
        .collect();
    let kept_trees: String = ["assets", "pages", "tools"]
        .iter()
        .map(|tree| {
            format!(
                "if [ -d \"$BIN/{tree}\" ] && [ ! -L \"$BIN/{tree}\" ]; then cp -R \"$BIN/{tree}\" \"$keep/{tree}\" || exit 1; fi\n"
            )
        })
        .collect();
    // Runs on every update, after the flat-peer branch: a kept real assets folder gets its `old-frank` refreshed each
    // time, and a link (a generation peer's `assets`) is skipped. Only `old-frank` is touched: on macOS the new panel,
    // started through the `$BIN/frank-panel` link, reads it there, while the old daemon still needs the rest
    // (`assets/text`) as it is.
    let panel_assets_refresh = "if [ -d \"$BIN/assets\" ] && [ ! -L \"$BIN/assets\" ]; then\n\
         rm -rf \"$BIN/assets/old-frank.new\" || exit 1\n\
         cp -R \"$SRC/crates/frank-sidebar/assets\" \"$BIN/assets/old-frank.new\" || exit 1\n\
         rm -rf \"$BIN/assets/old-frank\" || exit 1\n\
         mv \"$BIN/assets/old-frank.new\" \"$BIN/assets/old-frank\" || exit 1\n\
         fi\n";
    let tree_copies: String = ["pages", "tools"]
        .iter()
        .map(|tree| {
            format!(
                "if [ -d \"$tree_src/{tree}\" ]; then mkdir \"$stage/{tree}\" && cp -R \"$tree_src/{tree}/.\" \"$stage/{tree}/\" || exit 1; fi\n"
            )
        })
        .collect();
    // `target` must not exist yet: `cp -R` into an existing directory would nest the tree under it.
    let copy_assets = |target: &str| {
        format!(
            "cp -R \"$SRC/assets\" \"{target}\" || exit 1\n\
             rm -rf \"{target}/old-frank\" || exit 1\n\
             cp -R \"$SRC/crates/frank-sidebar/assets\" \"{target}/old-frank\" || exit 1\n"
        )
    };
    let links: String = BINARIES
        .iter()
        .map(|name| {
            format!(
                "ln -s \".frank-install/current/{name}\" \"$BIN/.{name}.link.$$\" && mv -f \"$BIN/.{name}.link.$$\" \"$BIN/{name}\" || exit 1\n"
            )
        })
        .collect();
    let tree_links: String = ["assets", "pages", "tools"]
        .iter()
        .map(|tree| {
            format!(
                "if [ -d \"$stage/{tree}\" ]; then [ -e \"$BIN/{tree}\" ] || [ -L \"$BIN/{tree}\" ] || ln -s \".frank-install/current/{tree}\" \"$BIN/{tree}\" || exit 1; fi\n"
            )
        })
        .collect();
    // Keeps the public copy of the configured scripts current in a kept flat `tools` folder, as the flat install did
    // before generations: launchd reads that path (`tools/install.sh` points its job at `$prefix/tools/...`).
    let tools_refresh: String = plan
        .installed_scripts
        .iter()
        .map(|rel| {
            let file = rel.rsplit('/').next().unwrap_or(rel);
            format!(
                "if [ -d \"$BIN/tools\" ] && [ ! -L \"$BIN/tools\" ]; then install -m 755 \"$SRC/\"{rel} \"$BIN/tools/\"{file} || exit 1; fi\n",
                rel = shell_quote(rel),
                file = shell_quote(file),
            )
        })
        .collect();
    let script = format!(
        "set -e\n\
         SRC={src}\n\
         DIST={dist}\n\
         BIN={bin}\n\
         mkdir -p \"$BIN\"\n\
         fi_dir=\"$BIN/.frank-install\"\n\
         gens=\"$fi_dir/generations\"\n\
         mkdir -p \"$gens\"\n\
         gen_id=$(date +%Y%m%d%H%M%S)-$$\n\
         tree_src=\"$fi_dir/current\"\n\
         if [ ! -e \"$tree_src\" ] && [ ! -L \"$tree_src\" ]; then\n\
         tree_src=\"$BIN\"\n\
         if [ -f \"$BIN/frank\" ]; then\n\
         if old=$(\"$BIN/frank\" --version); then\n\
         old=${{old#* }}\n\
         old_sha=${{old##*\\(}}\n\
         kept=${{old%% *}}-${{old_sha%\\)}}\n\
         keep=\"$BIN/builds/.$kept.new\"\n\
         rm -rf \"$keep\" || exit 1\n\
         mkdir -p \"$keep\" || exit 1\n\
         {kept_programs}\
         {kept_trees}\
         date -u +%Y-%m-%dT%H:%M:%SZ > \"$keep/replaced-at\" || exit 1\n\
         rm -rf \"$BIN/builds/$kept\" || exit 1\n\
         mv \"$keep\" \"$BIN/builds/$kept\" || exit 1\n\
         else\n\
         echo \"frank: warning: the flat frank does not print its version, so the old build is not kept\" >&2\n\
         fi\n\
         fi\n\
         fi\n\
         {panel_assets_refresh}\
         stage=\"$gens/$gen_id\"\n\
         mkdir \"$stage\"\n\
         {stage_installs}\
         {tree_copies}\
         {stage_assets}\
         mkdir -p \"$stage/tools\"\n\
         {stage_scripts}\
         if [ \"$(uname -s)\" = Darwin ]; then mv_flat=-h; else mv_flat=-T; fi\n\
         ln -s \"generations/$gen_id\" \"$fi_dir/.current.$$\" || exit 1\n\
         mv -f \"$mv_flat\" \"$fi_dir/.current.$$\" \"$fi_dir/current\" || exit 1\n\
         {links}\
         {tree_links}\
         {tools_refresh}\
         {env}\"$BIN/frank\" --version",
        stage_assets = copy_assets("$stage/assets"),
        env = agent_env(row),
    );
    script
}

/// The `FRANK_CODING_AGENT_DIR` assignment a command runs under when the row names its agent dir, else
/// empty. It makes the peer's frank reach the daemon in that dir, and so its socket.
fn agent_env(row: &Machine) -> String {
    row.agent_dir
        .as_deref()
        .map(|dir| format!("FRANK_CODING_AGENT_DIR={} ", remote_dir(dir)))
        .unwrap_or_default()
}

/// The peer's `frank` run with `args`, under `agent_env`.
pub(super) fn frank_command(row: &Machine, plan: &UpdatePlan<'_>, args: &str) -> String {
    format!(
        "{}{} {args}",
        agent_env(row),
        remote_path(remote_bin_dir(row, plan), "frank")
    )
}

/// The script that seeds the peer's bin dir from the peer worktree, as `install.sh --seed-only`. It
/// runs under `agent_env`, since `install.sh` reads the agent dir's settings.
pub(super) fn seed_script(row: &Machine, plan: &UpdatePlan<'_>) -> String {
    format!(
        "SRC={src}\nBIN={bin}\n{env}bash \"$SRC\"/{script} --seed-only --prefix \"$BIN\"",
        src = source_dir(plan),
        bin = remote_dir(remote_bin_dir(row, plan)),
        env = agent_env(row),
        script = shell_quote(&plan.install_script),
    )
}

/// The seed step when the peer already runs this build and the build that would refresh `<workDir>/wt/update` was
/// skipped: the installed generation (or flat bin dir) carries this build's assets, so `frank init --seed-from` reads
/// them there, not from the shared holder worktree `<workDir>/wt/update`, which another build may have reset or the
/// disk pass removed. The call is the one `install.sh --seed-only` ends with.
pub(super) fn seed_installed_script(row: &Machine, plan: &UpdatePlan<'_>) -> String {
    format!(
        "BIN={bin}\nASSETS=\"$BIN/assets\"\n[ ! -e \"$BIN/.frank-install/current\" ] || ASSETS=\"$BIN/.frank-install/current/assets\"\n{init}",
        bin = remote_dir(remote_bin_dir(row, plan)),
        init = frank_command(row, plan, "init --seed-from \"$ASSETS\" --installed-seed"),
    )
}

/// The `frank host backup` command the sender runs on the peer before the seed. It prints the folder it made.
pub(super) fn backup_script(row: &Machine, plan: &UpdatePlan<'_>) -> String {
    frank_command(row, plan, "host backup")
}

/// The peer's bare repository the build commit is pushed to, `<workDir>/host-src.git`, as the peer's shell reads it.
pub(super) fn build_source_path(plan: &UpdatePlan<'_>) -> String {
    remote_path(&plan.work_dir, "host-src.git")
}

/// The peer's build mirror, `<workDir>/mirror.git`: the bare repository the build runner adds its `wt/<holder>` worktree
/// to, and the one the send adds `wt/update` to.
pub(super) fn mirror_path(plan: &UpdatePlan<'_>) -> String {
    remote_path(&plan.work_dir, "mirror.git")
}

/// The script that creates the peer's bare repository for the build commit and prints its absolute path. The path
/// is resolved on the peer, in the same shell that creates it (`cd`, then `pwd -P`), because `build.remote.workDir`
/// may be relative to the peer's login directory. `git init --bare` on an existing one changes nothing.
pub(super) fn init_source_script(plan: &UpdatePlan<'_>) -> String {
    let dir = build_source_path(plan);
    format!("mkdir -p {dir} && git init -q --bare {dir} && cd {dir} && pwd -P")
}

/// The ssh command git runs for the push: the options `tools/build-slot.sh` gives its snapshot push (`git_ssh`), so
/// no prompt, no shared control connection and the connect timeout.
pub(super) fn push_ssh_command(plan: &UpdatePlan<'_>) -> String {
    format!(
        "ssh -o BatchMode=yes -o ControlMaster=no -o ControlPath=none -o ConnectTimeout={}",
        plan.connect_timeout_secs
    )
}

/// The probe `send_programs` compares between this Mac and the peer: the system and the chip, one per line.
pub(super) fn probe_script() -> &'static str {
    "uname -s && uname -m"
}

/// The `frank host receive` command the sender runs on the peer, with the backup folder the backup step printed,
/// the repository's origin when it has one, the absolute path of the bare repository the build commit was pushed to
/// and the full id the commit's ref is named by. It takes the agent folder the sender's `tar` writes to its stdin.
pub(super) fn receive_script(
    row: &Machine,
    plan: &UpdatePlan<'_>,
    repo_url: Option<&str>,
    backup: &str,
    source: &str,
    commit: &str,
) -> String {
    let flag = repo_url
        .map(|url| format!(" --repo-url {}", shell_quote(url)))
        .unwrap_or_default();
    frank_command(
        row,
        plan,
        &format!(
            "host receive --backup {}{flag} --update-source {} --update-sha {}",
            shell_quote(backup),
            shell_quote(source),
            shell_quote(commit)
        ),
    )
}

/// The script that starts the peer's daemon when none answers, logging to `update/start.log`. The log sits
/// outside the runner's kept worktree (`wt/update`), where an untracked file would make the next run drop it.
pub(super) fn start_script(row: &Machine, plan: &UpdatePlan<'_>) -> String {
    let dir = remote_path(&plan.work_dir, "update");
    let log = remote_path(&plan.work_dir, "update/start.log");
    let start = frank_command(row, plan, "daemon start");
    format!("mkdir -p {dir}\n{start} </dev/null >{log} 2>&1; status=$?; cat {log}; exit $status")
}

/// The bin dir the row names, else `update.binDir`.
fn remote_bin_dir<'a>(row: &'a Machine, plan: &'a UpdatePlan<'_>) -> &'a str {
    row.bin_dir.as_deref().unwrap_or(&plan.bin_dir)
}

/// `frank host update --dry-run`: print the paths and the remote commands `update_machine` would run
/// on the row's machine. Nothing is run here: no ssh, no worktree creation, no build.
pub(super) fn print_dry_run(row: &Machine, plan: &UpdatePlan<'_>, outgoing: &Outgoing) {
    let agent_dir = row.agent_dir.as_deref().unwrap_or("unset");
    println!("{}", row.name);
    println!("  ssh: {}", row.ssh);
    println!("  remote bin dir: {}", remote_bin_dir(row, plan));
    println!("  remote agent dir: {agent_dir}");
    println!("  socket: {}", row.socket.display());
    println!(
        "  ship and build (skipped when the installed programs are sent, see docs/update.md): git worktree add --detach <worktree> {}",
        plan.sha
    );
    println!(
        "    BUILD_REMOTE_PIN={} <worktree>/{} {} (claim on {}, holder update)",
        shell_quote(&row.name),
        shell_quote(plan.build_script),
        build_args(plan).join(" "),
        row.ssh
    );
    println!(
        "  build commit: {}",
        ssh_line(row, plan, &init_source_script(plan))
    );
    println!(
        "    git -c core.sshCommand={} push {}:<source> +<full-sha>:refs/frank/host-update/<full-sha>",
        shell_quote(&push_ssh_command(plan)),
        row.ssh,
    );
    println!(
        "  install: {}",
        ssh_line(row, plan, &install_script(row, plan))
    );
    println!(
        "  backup: {}",
        ssh_line(row, plan, &backup_script(row, plan))
    );
    println!(
        "  seed: {}",
        ssh_line(row, plan, &seed_script(row, plan))
    );
    let tar = outgoing
        .tar_args(Path::new("<stage>"))
        .iter()
        .map(|word| shell_quote(word))
        .collect::<Vec<_>>()
        .join(" ");
    println!(
        "  agent folder: COPYFILE_DISABLE=1 tar {tar} | {}",
        ssh_line(
            row,
            plan,
            &receive_script(
                row,
                plan,
                outgoing.repo_url.as_deref(),
                "<backup>",
                "<source>",
                "<full-sha>",
            )
        )
    );
    println!(
        "  reload (when another build answers): {}",
        ssh_line(row, plan, &frank_command(row, plan, "daemon reload"))
    );
    println!(
        "  start (when none answers): {}",
        ssh_line(row, plan, &start_script(row, plan))
    );
}

/// The ssh command line `remote_command` runs for `script`, as text.
fn ssh_line(row: &Machine, plan: &UpdatePlan<'_>, script: &str) -> String {
    format!(
        "ssh {} bash -lc {}",
        remote::ssh_args(&row.ssh, plan.connect_timeout_secs).join(" "),
        shell_quote(script)
    )
}

