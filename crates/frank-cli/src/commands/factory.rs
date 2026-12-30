//! `frank factory on|off|status`: the switch for many agents and landing into a project, and the
//! answers `on` settles for a git project: the check command and where finished work goes.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Result, bail};
use frank_fs::path_utils::resolve_to_cwd;
use frank_runtime::runtime::setup::Setup;
use frank_runtime::trust::{self, ProjectTrust};
use frank_settings::eval::ExtensionsSettings;
use frank_settings::factory::FactorySettings;
use frank_settings::{DefaultProjectTrust, Loaded};

use super::lane_guarded;
use crate::exit::exit_code;
use crate::factory_args::{Finish, FactoryCmd};

/// The branch finished work is merged into when the person names none.
const FINISHED_BRANCH: &str = "frank/finished";

/// The check command and the finish answers `on` writes to a git project's settings file.
struct Answers {
    check: String,
    finish: Finish,
    branch: String,
}

pub(crate) fn run(cmd: &FactoryCmd, setup: &Setup, trust_override: Option<bool>) -> ExitCode {
    if matches!(cmd, FactoryCmd::On { .. })
        && let Some(linked) = frank_fs::git_worktree::linked_worktree(&setup.cwd)
    {
        return lane_guarded(&setup.app, || exit_code(on_linked(setup, &linked.main)));
    }
    let root = project_root(&setup.cwd);
    let rooted;
    let setup = if root == setup.cwd {
        setup
    } else {
        match Setup::read_in(root, trust_override) {
            Ok(loaded) => {
                rooted = loaded;
                &rooted
            }
            Err(error) => return exit_code(Err::<(), _>(error)),
        }
    };
    match cmd {
        FactoryCmd::On { .. } => lane_guarded(&setup.app, || on(setup, trust_override, cmd)),
        FactoryCmd::Off => lane_guarded(&setup.app, || exit_code(off(setup, trust_override))),
        FactoryCmd::Status { json } => exit_code(status(setup, *json)),
    }
}

/// A linked checkout can turn on the agent's switch, not set the main checkout's answers.
fn on_linked(setup: &Setup, main: &Path) -> Result<()> {
    let switch_file = enable(setup)?;
    println!("factory on: enabled = true in {}", switch_file.display());
    println!(
        "Project answers unchanged. For project setup and options (--check, --finish, --branch), run `frank factory on` in the main checkout: {}",
        main.display()
    );
    Ok(())
}

/// `frank factory on`. Settles the answers first, so a refused run writes nothing.
fn on(setup: &Setup, trust_override: Option<bool>, cmd: &FactoryCmd) -> ExitCode {
    let FactoryCmd::On {
        check,
        finish,
        branch,
        yes,
    } = cmd
    else {
        unreachable!("on is called for the On variant only")
    };
    if !inside_git(&setup.cwd) {
        eprintln!("factory on needs a git project: run `frank factory on` inside one. Nothing changed.");
        return ExitCode::from(2);
    }
    let answers = match settle(setup, check.as_deref(), *finish, branch.as_deref(), *yes) {
        Ok(Some(answers)) => answers,
        Ok(None) => {
            eprintln!("No check command found. Run: frank factory on --check \"<command>\"");
            return ExitCode::from(2);
        }
        Err(error) => return exit_code(Err::<(), _>(error)),
    };
    exit_code(write_on(setup, trust_override, &answers))
}

/// The writes of `on`, after the answers are settled.
fn write_on(setup: &Setup, trust_override: Option<bool>, answers: &Answers) -> Result<()> {
    let project_file = project_file(setup)?;
    // Decided before anything is written, so the project's files as they were decide it.
    let record_trust = may_record_trust(setup, trust_override)?;
    let switch_file = enable(setup)?;
    frank_settings::write_value(&project_file, "factory.checkCommand", &answers.check)?;
    frank_settings::write_value(&project_file, "factory.finish", answers.finish.wire())?;
    frank_settings::write_value(&project_file, "factory.branch", &answers.branch)?;
    if record_trust {
        trust::write_decision(&setup.agent_dir, &setup.cwd, true)?;
    }
    println!("factory on: enabled = true in {}", switch_file.display());
    println!("check command: {} (in {})", answers.check, project_file.display());
    let target = match answers.finish {
        Finish::Branch => format!("branch {}", answers.branch),
        Finish::PullRequest if answers.branch.is_empty() => {
            "a pull request into the remote's default branch".to_owned()
        }
        Finish::PullRequest => format!("a pull request into {}", answers.branch),
    };
    println!("finished work goes to: {target} (in {})", project_file.display());
    let after = Setup::read_in(setup.cwd.clone(), trust_override)?;
    if !after.trusted {
        println!(
            "This project is not trusted yet, so its settings file is ignored. Trust it with --approve for one run, or /trust yes in frank chat to save the decision."
        );
    }
    println!("Start work with: frank lane spawn --write --task \"...\"");
    Ok(())
}

/// Turns on the agent's switch and returns the settings file written.
fn enable(setup: &Setup) -> Result<PathBuf> {
    let switch_file = frank_settings::try_resolved_layer_path(&setup.global_file)?;
    frank_settings::write_value(&switch_file, "factory.enabled", "true")?;
    Ok(switch_file)
}

/// Whether `on` may record that this project is trusted. Not with `--no-approve`, not over a saved decision for the project,
/// and only when the project holds nothing that needs trust. `trust::resolve` with no saved decision and a default that
/// refuses answers `true` only for a project with nothing that needs trust, so that is the check. Its inputs are the ones
/// `Setup::read_in` gives it.
fn may_record_trust(setup: &Setup, trust_override: Option<bool>) -> Result<bool> {
    if trust_override == Some(false) || trust::stored_decision(&setup.agent_dir, &setup.cwd)?.is_some() {
        return Ok(false);
    }
    let global_only = &setup.global_only.settings;
    let relative_ts_roots: Vec<String> = global_only
        .get::<ExtensionsSettings>()
        .ts_roots
        .iter()
        .filter(|entry| !Path::new(entry).is_absolute())
        .cloned()
        .collect();
    let project_hook_roots: Vec<String> = global_only
        .get::<ExtensionsSettings>()
        .hook_roots
        .iter()
        .filter(|entry| {
            resolve_to_cwd(entry, &setup.cwd)
                .map(|resolved| resolved.starts_with(&setup.cwd))
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    trust::resolve(&ProjectTrust {
        cwd: &setup.cwd,
        agent_dir: &setup.agent_dir,
        config_dir_name: &setup.app.project_config_dir,
        mcp_file: &setup.app.mcp.config_file,
        resource_dirs: &[
            &setup.app.skills.dir_name,
            &setup.app.prompt_templates.dir_name,
            &setup.app.agents_dir_name,
            &setup.app.playbooks_dir_name,
            &global_only.roles_dir,
        ],
        extension_roots: &relative_ts_roots,
        hook_roots: &project_hook_roots,
        trust_override: None,
        default: DefaultProjectTrust::Never,
    })
}

/// The answers for a git project, each taken from the first source that holds one: a flag, what the
/// project's settings already hold, the person's typed answer, then the guess. `None` when no check
/// can be guessed, none is given and no terminal can ask.
fn settle(
    setup: &Setup,
    check: Option<&str>,
    finish: Option<Finish>,
    branch: Option<&str>,
    yes: bool,
) -> Result<Option<Answers>> {
    let interactive = !yes && std::io::stdin().is_terminal();
    let held = project_file_settings(setup)?;
    let held_check = held_text(setup, &held, "factory.checkCommand")?;
    let check = match check.map(str::to_owned).or(held_check) {
        Some(check) => check,
        None => {
            let guess = guess_check(&setup.cwd);
            match (interactive, guess) {
                (true, guess) => ask_check(guess)?,
                (false, Some(guess)) => guess,
                (false, None) => return Ok(None),
            }
        }
    };
    let mut finish = finish.or(held_finish(setup, &held)?);
    let mut branch = branch.map(str::to_owned).or(held_text(setup, &held, "factory.branch")?);
    if finish.is_none() && branch.is_none() && interactive {
        let (chosen, typed_branch) = ask_finish(guess_finish(&setup.cwd))?;
        finish = Some(chosen);
        branch = typed_branch.or(branch);
    }
    let finish = finish.unwrap_or_else(|| guess_finish(&setup.cwd));
    let branch = branch.unwrap_or_else(|| match finish {
        Finish::Branch => FINISHED_BRANCH.to_owned(),
        Finish::PullRequest => String::new(),
    });
    Ok(Some(Answers { check, finish, branch }))
}

/// `frank factory off`: writes the switch off and keeps the project's answers.
fn off(setup: &Setup, trust_override: Option<bool>) -> Result<()> {
    let switch_file = frank_settings::try_resolved_layer_path(&setup.global_file)?;
    frank_settings::write_value(&switch_file, "factory.enabled", "false")?;
    let after = Setup::read_in(setup.cwd.clone(), trust_override)?;
    if after.loaded.settings.get::<FactorySettings>().enabled {
        let keeper = match after.loaded.source("factory.enabled") {
            Some(file) => file.display().to_string(),
            None => "a profile or --config".to_owned(),
        };
        println!("factory off: enabled = false in {}", switch_file.display());
        println!("factory stays on: {keeper} sets factory.enabled = true");
    } else {
        println!("factory off: enabled = false in {}", switch_file.display());
    }
    Ok(())
}

/// `frank factory status`: whether the factory is on, which file decides, and the answers.
fn status(setup: &Setup, json: bool) -> Result<()> {
    let enabled = setup.loaded.settings.get::<FactorySettings>().enabled;
    let source = setup
        .loaded
        .source("factory.enabled")
        .map(|file| file.display().to_string());
    let check = frank_settings::value_of(&setup.loaded.settings, &setup.app, "factory.checkCommand")?;
    let finish = frank_settings::value_of(&setup.loaded.settings, &setup.app, "factory.finish")?;
    let branch = frank_settings::value_of(&setup.loaded.settings, &setup.app, "factory.branch")?;
    if json {
        let document = serde_json::json!({
            "enabled": enabled,
            "source": source,
            "checkCommand": check,
            "finish": finish,
            "branch": branch,
        });
        println!("{}", serde_json::to_string_pretty(&document)?);
        return Ok(());
    }
    println!("factory is {}", if enabled { "on" } else { "off" });
    println!(
        "set in: {}",
        source.as_deref().unwrap_or("the built-in default")
    );
    println!("check command: {}", or_none(&check));
    println!("finish: {finish}");
    println!("branch: {}", or_none(&branch));
    Ok(())
}

fn or_none(text: &str) -> &str {
    if text.is_empty() { "none set" } else { text }
}

/// The project's settings file: `.frank/settings.toml` under the working directory, as `role set` builds it.
fn project_file(setup: &Setup) -> Result<PathBuf> {
    let file = setup
        .cwd
        .join(&setup.app.project_config_dir)
        .join(frank_settings::FILE);
    Ok(frank_settings::try_resolved_layer_path(&file)?)
}

/// The project's settings as its own file holds them, read as if the project were trusted. An untrusted project's answers
/// then count the same as a trusted one's, so `on` never replaces an answer the file holds.
fn project_file_settings(setup: &Setup) -> Result<Loaded> {
    frank_settings::load(&setup.global_file, &project_file(setup)?, true)
}

/// The text of `key` when the project's settings file sets it and it is not empty.
fn held_text(setup: &Setup, held: &Loaded, key: &str) -> Result<Option<String>> {
    if !project_holds(setup, held, key)? {
        return Ok(None);
    }
    let text = frank_settings::value_of(&held.settings, &setup.app, key)?;
    Ok(Some(text).filter(|text| !text.is_empty()))
}

/// Where finished work goes, when the project's settings file sets it.
fn held_finish(setup: &Setup, held: &Loaded) -> Result<Option<Finish>> {
    if !project_holds(setup, held, "factory.finish")? {
        return Ok(None);
    }
    let text = frank_settings::value_of(&held.settings, &setup.app, "factory.finish")?;
    Ok(Finish::from_wire(&text))
}

/// Whether the project's settings file, and not another layer, sets `key`.
fn project_holds(setup: &Setup, held: &Loaded, key: &str) -> Result<bool> {
    let project_file = project_file(setup)?;
    Ok(held
        .source(key)
        .is_some_and(|file| frank_settings::is_layer_of(file, &project_file)))
}

/// The project's root: the main checkout of the git project `cwd` is in, or `cwd` itself outside git. A subfolder and a
/// lane's worktree both resolve to the checkout that `frank land` reads.
fn project_root(cwd: &Path) -> PathBuf {
    let Some(top) = git_toplevel(cwd) else {
        return cwd.to_path_buf();
    };
    frank_fs::git_worktree::linked_worktree(&top).map_or_else(|| top.clone(), |linked| linked.main)
}

/// The top of the git work tree `cwd` is in, by git's own answer. `None` outside git.
fn git_toplevel(cwd: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

/// Whether the cwd is inside a git work tree, by git's own answer.
fn inside_git(cwd: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .is_ok_and(|out| out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true")
}

/// The check command guessed from the files at the project root, in this order:
///
/// | file present | command |
/// |---|---|
/// | `Cargo.toml` | `cargo test` |
/// | `package.json` whose `scripts` hold `test`, with `pnpm-lock.yaml` | `pnpm install --frozen-lockfile && pnpm test` |
/// | the same, with `yarn.lock` | `yarn install --immutable && yarn test` |
/// | the same, with `package-lock.json` | `npm ci && npm test` |
/// | the same, with no lock file | `npm install && npm test` |
/// | `go.mod` | `go test ./...` |
/// | `pyproject.toml`, `pytest.ini`, or a `tests` folder holding `.py` files | `python3 -m pytest` |
/// | `justfile` with a `test` recipe | `just test` |
/// | `Makefile` with a line starting `test:` | `make test` |
///
/// The check runs in a fresh copy of the project, which has no installed packages, so the node
/// rows install first.
fn guess_check(root: &Path) -> Option<String> {
    if root.join("Cargo.toml").is_file() {
        return Some("cargo test".to_owned());
    }
    if package_has_test(root) {
        let install = if root.join("pnpm-lock.yaml").is_file() {
            "pnpm install --frozen-lockfile && pnpm test"
        } else if root.join("yarn.lock").is_file() {
            "yarn install --immutable && yarn test"
        } else if root.join("package-lock.json").is_file() {
            "npm ci && npm test"
        } else {
            "npm install && npm test"
        };
        return Some(install.to_owned());
    }
    if root.join("go.mod").is_file() {
        return Some("go test ./...".to_owned());
    }
    if root.join("pyproject.toml").is_file()
        || root.join("pytest.ini").is_file()
        || has_python_tests(root)
    {
        return Some("python3 -m pytest".to_owned());
    }
    if read_text(root, "justfile").is_some_and(|text| text.lines().any(just_test_recipe)) {
        return Some("just test".to_owned());
    }
    if read_text(root, "Makefile").is_some_and(|text| text.lines().any(|line| line.starts_with("test:"))) {
        return Some("make test".to_owned());
    }
    None
}

/// Whether `package.json` at `root` parses and its `scripts` table holds `test`.
fn package_has_test(root: &Path) -> bool {
    read_text(root, "package.json")
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|package| package.get("scripts").and_then(|scripts| scripts.get("test")).is_some())
}

/// Whether a `tests` folder at `root` directly holds a `.py` file.
fn has_python_tests(root: &Path) -> bool {
    std::fs::read_dir(root.join("tests")).is_ok_and(|entries| {
        entries.flatten().any(|entry| entry.path().extension().is_some_and(|ext| ext == "py"))
    })
}

/// Whether a justfile line is the header of a recipe named `test`: a line that does not start
/// with a space, a tab or `#`, whose text before the colon is `test` or `test <args>`.
fn just_test_recipe(line: &str) -> bool {
    if line.starts_with([' ', '\t', '#']) {
        return false;
    }
    let Some((head, _)) = line.split_once(':') else {
        return false;
    };
    head.split_whitespace().next() == Some("test")
}

fn read_text(root: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(root.join(name)).ok()
}

/// The finish guess: a pull request when `gh repo view` sees the project, else a branch.
fn guess_finish(cwd: &Path) -> Finish {
    if gh_sees_project(cwd) {
        Finish::PullRequest
    } else {
        Finish::Branch
    }
}

/// Whether `gh repo view` succeeds in `cwd`. No `gh`, no remote and no sign-in all read as no. Stdin is closed, so `gh`
/// never waits for an answer.
fn gh_sees_project(cwd: &Path) -> bool {
    Command::new("gh")
        .args(["repo", "view", "--json", "name"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Asks which command checks the project. The guess shows in brackets, and Enter takes it. With no
/// guess it asks until there is an answer.
fn ask_check(guess: Option<String>) -> Result<String> {
    loop {
        let question = match &guess {
            Some(guess) => format!("Which command checks this project? [{guess}]"),
            None => "Which command checks this project?".to_owned(),
        };
        let answer = ask(&question)?;
        if answer.is_empty() {
            if let Some(guess) = &guess {
                return Ok(guess.clone());
            }
        } else {
            return Ok(answer);
        }
    }
}

/// Asks where finished work goes. Returns the choice and the branch it names, if it typed one.
fn ask_finish(guess: Finish) -> Result<(Finish, Option<String>)> {
    let guess_number = match guess {
        Finish::Branch => "1",
        Finish::PullRequest => "2",
    };
    let question = format!(
        "Where should finished work go? 1) the branch {FINISHED_BRANCH}  2) a pull request  or type a branch name [{guess_number}]"
    );
    let answer = ask(&question)?;
    Ok(match answer.as_str() {
        "" => (guess, None),
        "1" => (Finish::Branch, None),
        "2" => (Finish::PullRequest, None),
        name => (Finish::Branch, Some(name.to_owned())),
    })
}

/// Prints `question`, then reads one line from stdin, trimmed.
fn ask(question: &str) -> Result<String> {
    print!("{question} ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line)? == 0 {
        bail!("no answer: stdin closed");
    }
    Ok(line.trim().to_owned())
}
