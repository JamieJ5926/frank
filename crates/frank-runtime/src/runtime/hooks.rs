use frank_settings::decision::DecisionSettings;
use frank_settings::judge::JudgeSettings;
use frank_settings::safety::{ApprovalsSettings, SafetySettings};
use frank_settings::secrets::SecretsSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::tools::ToolsSettings;
use super::*;

use frank_agent::hooks::{SessionHooks, StopHooks, StopVerdict, StopView};
use frank_decision::tasks::{classify, typed_text};
use frank_types::{StopReason, UserMessageContent};
use tokio_util::sync::CancellationToken;
use super::decision_backend::open_backend;
use frank_loader::plugins::PluginHook;
use frank_types::hook::{PromptSource, SessionEndInput};
use regex::Regex;
use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};

/// What the prompt hooks did to one prompt: the text a `Transform` replaced it with (the first one
/// in hook order wins), and the trusted context the `Context` answers prepend.
pub(super) struct PromptHookOutcome {
    pub text: Option<String>,
    pub context: String,
}

impl Chat {
    /// Fires SessionStart with `reason` on the file hooks, then the root's session hooks, and waits
    /// for them while serving the extensions. The build calls it once, so the first turn runs after it.
    pub async fn session_start(&self, reason: SessionStartReason) {
        let hooks = self.registry.hooks(&self.root);
        self.while_serving(async {
            fire_session_start(&self.callers.files(), reason).await;
            fire_session_start(&hooks.session, reason).await;
        })
        .await;
    }

    /// Fires SessionEnd on the file and role session hooks, then the root's session hooks, in order,
    /// and waits for them while serving the extensions. The chat calls it before any child stops, so a flush finishes first.
    pub async fn session_end(&self) {
        let hooks = self.registry.hooks(&self.root);
        self.while_serving(async {
            for hook in self.callers.files().iter().chain(hooks.session.iter()) {
                hook.session_end(&SessionEndInput {}).await;
            }
        })
        .await;
    }

    /// Asks every root session hook whether `prompt` may run, the file hooks first. A `Transform`
    /// replaces the prompt text, the first one in order winning; `Context` is kept for the prepend.
    /// The first block ends the call with its reason.
    pub(super) async fn prompt_submit(
        &self,
        prompt: &str,
        source: PromptSource,
    ) -> Result<PromptHookOutcome> {
        let files = self.callers.files();
        let hooks = self.registry.hooks(&self.root);
        let input = UserPromptSubmitInput {
            prompt: prompt.to_owned(),
            source,
        };
        let mut text = None;
        let mut contexts = Vec::new();
        for hook in files.iter().chain(hooks.session.iter()) {
            match hook.prompt_submit(&input).await {
                PromptVerdict::Block(reason) => bail!("Prompt blocked: {reason}"),
                PromptVerdict::Transform(transformed) => {
                    if text.is_none() {
                        text = Some(transformed);
                    }
                }
                PromptVerdict::Context(context) if !context.trim().is_empty() => {
                    contexts.push(context.to_string())
                }
                _ => {}
            }
        }
        Ok(PromptHookOutcome {
            text,
            context: contexts.join("\n"),
        })
    }

    /// Fires SessionStart `restart` on the hooks of the extension that restarted.
    pub(super) async fn restart_session(&self, ext: &str) {
        if let Some(hooks) = self.registry.hooks_for(&self.root, ext) {
            fire_session_start(&hooks.session, SessionStartReason::Restart).await;
        }
    }
}

/// What a lane's seat says about extensions, kept on the chat so a rebuild reads it again. The
/// main agent has none and follows the `default*` settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SeatExtensions {
    pub hooks: bool,
    pub host_tools: bool,
}

impl SeatExtensions {
    pub fn of(seat: &frank_loader::Seat) -> Self {
        Self {
            hooks: seat.extension_hooks,
            host_tools: seat.extension_host_tools,
        }
    }
}

/// Whether the agent's tool calls raise `PreToolUse`, `PostToolUse` and `Stop` at extensions: the
/// lane's seat says, else `defaultExtensionHooks`.
pub(super) fn extension_hooks_on(
    seat: Option<SeatExtensions>,
    settings: &frank_settings::Settings,
) -> bool {
    seat.map_or(settings.default_extension_hooks, |seat| seat.hooks)
}

/// The agent table record of this chat's own agent. A lane's `extensionHostTools` decides whether
/// the extensions serving it may send `frank/tools/call`; the main agent follows
/// `defaultExtensionHostTools`.
pub(super) fn own_caller(
    seat: Option<SeatExtensions>,
    settings: &frank_settings::Settings,
    offered: HashSet<String>,
) -> Caller {
    Caller {
        offered,
        host_tools: seat.map_or(settings.default_extension_host_tools, |seat| seat.host_tools),
    }
}

/// The main agent's hooks: the compiled file and plugin ones and the registry's, under the safety
/// gate, so a held call is judged before it runs. Every hook runs scoped to the main agent, so a
/// request with no parent is attributed to it. When `enabled` is off (`defaultExtensionHooks`, or
/// the seat's `extensionHooks`), no hook mounts: no file hook is discovered and no command spawns.
/// The safety gate stays, so deny and approvals still judge every call. The build logs the flag
/// once at info through its warnings. The tool-use interrupt answers first and the todo reminder stays last.
#[allow(clippy::too_many_arguments)]
pub(super) fn main_agent_hooks(
    registry: &Registry,
    root: &str,
    project_dir: &Path,
    agent_dir: &Path,
    trusted: bool,
    project_config_dir: &str,
    enabled: bool,
    plugins: &[PluginHook],
    hook_roots: &[String],
    callers: &Callers,
    warnings: &mut Vec<String>,
    reminder: Hooks,
    finish: Hooks,
    tool_use: Hooks,
    texts: &crate::prompt::PromptTexts,
    generation: &crate::generation::Generation,
) -> Hooks {
    if !enabled {
        warnings.push("frank: info: extension hooks are off for this agent".to_owned());
    }
    let compiled = if enabled {
        hooks::compiled(
            registry,
            agent_dir,
            root,
            project_dir,
            trusted,
            project_config_dir,
            plugins,
            hook_roots,
        )
    } else {
        Hooks::default()
    };
    callers.set_files(Arc::clone(&compiled.session));
    hooks::merge(
        hooks::merge(
            hooks::merge(
                hooks::merge(
                    hooks::merge(
                        hooks::scoped(
                            hooks::with_gate(
                                hooks::merge(
                                    compiled,
                                    if enabled { registry.hooks(root) } else { Hooks::default() },
                                ),
                                callers.gate(),
                            ),
                            hooks::ROOT,
                            &callers.scopes(),
                        ),
                        callers.role(),
                    ),
                    off_for_print_prompt(tool_use),
                ),
                crate::playbook_reminder::hooks(
                    texts,
                    project_dir,
                    &generation.skills,
                    generation
                        .settings()
                        .get::<frank_settings::factory::FactorySettings>()
                        .enabled,
                    generation
                        .settings()
                        .get::<frank_settings::research::ResearchSettings>()
                        .online,
                    {
                        // `read` takes its list from the setup, not from the generation.
                        let setup = Arc::clone(&generation.setup);
                        move || {
                            setup
                                .playbooks_collecting(&mut Vec::new())
                                .unwrap_or_default()
                                .into()
                        }
                    },
                ),
            ),
            finish,
        ),
        off_for_print_prompt(reminder),
    )
}

/// The deny policy of a generation's cwd, kept until its deny file's stamp moves. A running chat keeps
/// its generation across an edit to the deny file, so the memo keys on the file itself, as the gate
/// reads it on every call in `master`. The settings are loader inputs and build a new generation.
pub(super) fn memo_deny_policy(
    generation: &crate::generation::Generation,
    settings: &frank_settings::Settings,
    cwd: &Path,
    agent_dir: &Path,
) -> Result<DenyPolicy> {
    let stamp = deny_stamps(settings, cwd);
    let mut memo = generation
        .memo
        .deny
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let held = match memo.take() {
        Some(held) if held.stamp == stamp => held,
        _ => crate::generation::DenyMemo {
            stamp,
            read: deny_policy(settings, cwd, agent_dir).map_err(|error| format!("{error:#}")),
        },
    };
    let policy = held.read.clone().map_err(|error| anyhow!(error));
    *memo = Some(held);
    policy
}

/// The deny policy of one session, read from `safety.denyFile` against `cwd`. A session in a linked
/// worktree also takes the `protectedPaths` of its main checkout's deny file, so a helper cannot touch a
/// folder the user protected in the chat's project. `agent_dir` is the process agent directory of the
/// caller's Setup, which `config::process_agent_dir` gave it. A file that is present and does not parse
/// fails the build.
pub(super) fn deny_policy(
    settings: &frank_settings::Settings,
    cwd: &Path,
    agent_dir: &Path,
) -> Result<DenyPolicy> {
    let safety = settings.get::<SafetySettings>();
    let policy = DenyPolicy::load(
        Some(&cwd.join(&safety.deny_file)),
        &refuse_rules(safety),
        frank_settings::safety::is_shipped_bash_refuse,
    )
    .map_err(|error| anyhow!("the safety gate did not open: {error}"))?;
    let policy = match frank_sandbox::linked_worktree_roots(cwd) {
        Some((_, main_root)) => policy
            .with_protected_from(&main_root.join(&safety.deny_file))
            .map_err(|error| anyhow!("the safety gate did not open: {error}"))?,
        None => policy,
    };
    Ok(policy
        .with_agent_dir(agent_dir)
        .with_lanes_dir(&crate::write_scope::lanes_dir(settings, agent_dir)))
}

/// Adds the lane's own folder to the session policy, not the shared memo.
pub(super) fn with_lane_root(policy: DenyPolicy, lane_folder: Option<&Path>) -> DenyPolicy {
    match lane_folder {
        Some(folder) => policy.with_lane_folder(folder),
        None => policy,
    }
}

/// The stamps of the deny files [`deny_policy`] reads for `cwd`: its own, and its main checkout's when it
/// is a linked worktree. A memo of the policy keys on both.
fn deny_stamps(
    settings: &frank_settings::Settings,
    cwd: &Path,
) -> (Option<crate::generation::FileStamp>, Option<crate::generation::FileStamp>) {
    let deny_file = &settings.get::<SafetySettings>().deny_file;
    let main = frank_sandbox::linked_worktree_roots(cwd)
        .and_then(|(_, main_root)| crate::generation::file_stamp(&main_root.join(deny_file)));
    (crate::generation::file_stamp(&cwd.join(deny_file)), main)
}

/// The `bashRefuse` rules a session runs under: the built-in list, then the project's `bashRefuseExtra`.
fn refuse_rules(safety: &SafetySettings) -> Vec<String> {
    safety
        .bash_refuse
        .iter()
        .chain(&safety.bash_refuse_extra)
        .cloned()
        .collect()
}

/// The browser host of the chat's current surface, shared by every gate the chat installs. The gate reads the
/// live page URL of a browser action through it, so a rebuild that replaces the host replaces the cell's host.
/// `None` while the browser is off for the session (`sessionEnabled`), and a browser action then asks.
#[derive(Clone, Default)]
pub(super) struct BrowserPage(Arc<std::sync::Mutex<Option<Arc<frank_browser::BrowserHost>>>>);

impl BrowserPage {
    pub(super) fn set(&self, host: Option<Arc<frank_browser::BrowserHost>>) {
        *self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = host;
    }

    pub(super) fn url(&self, args: &serde_json::Value) -> Option<String> {
        let host = self.0.lock().ok()?.clone()?;
        host.page_url_blocking(
            args.get("name").and_then(serde_json::Value::as_str),
            args.get("id").and_then(serde_json::Value::as_str),
        )
    }
}

/// The project rules of one session: the directories its bash sandbox grants, the folders a scoped seat's
/// `write(glob)` allows, whether its bash and eval run in the box, the `manyDeletes` count, the release that lets
/// an approved call leave the box, the commands a `bash` yes covers for the rest of the chat (`grants`, held in
/// memory, never persisted), and the live page URL a browser action is judged on (`browser`). The roots and the box
/// come from `bash_sandbox`, built the way the session's bash sandbox is, so the gate and the box read the same
/// grants. `in_lane` and `seat` are the inputs of that sandbox.
pub(super) fn project_rules(
    settings: &frank_settings::Settings,
    global_settings: &frank_settings::Settings,
    cwd: &Path,
    seat: Option<&frank_loader::Seat>,
    in_lane: bool,
    result_check: bool,
    released: &frank_sandbox::Released,
    grants: &frank_agent::safety_gate::Grants,
    browser: &BrowserPage,
    python_tools: std::collections::BTreeSet<String>,
    lane_folder: Option<&Path>,
) -> Result<frank_agent::safety_gate::ProjectRules> {
    let scratch_root = crate::write_scope::scratch_write_root(settings, global_settings, seat.map(|seat| seat.name.as_str()), lane_folder);
    let sandbox = crate::write_scope::bash_sandbox(
        scratch_root.as_deref(),
        None,
        in_lane,
        false,
        result_check,
        settings,
        cwd,
        lane_folder,
    )?;
    let seat_roots = crate::write_scope::seat_write_scope(settings, seat, lane_folder)?.unwrap_or_default();
    let released = released.clone();
    let granted_grants = grants.clone();
    let recorded_grants = grants.clone();
    let browser = browser.clone();
    let boxed = sandbox.mode() != frank_sandbox::SandboxMode::Off;
    // A helper works under these same rules; `task` is judged by its items in `project.rs` (`task_held`).
    let free_tools = if boxed { python_tools } else { std::collections::BTreeSet::new() };
    Ok(frank_agent::safety_gate::ProjectRules {
        roots: sandbox.granted_roots(),
        seat_roots,
        task: frank_tool_api::names::TASK.as_str(),
        same_repository: frank_sandbox::same_git_repository,
        boxed,
        result_check,
        free_tools,
        many_deletes: settings.get::<SafetySettings>().many_deletes,
        release: Arc::new(move |call_id: &str| released.add(call_id)),
        granted: Arc::new(move |key: &frank_agent::safety_gate::GrantKey| granted_grants.contains(key)),
        remember_grant: Arc::new(move |key: frank_agent::safety_gate::GrantKey| {
            recorded_grants.insert(key);
        }),
        page_url: Arc::new(move |args: &serde_json::Value| browser.url(args)),
    })
}

/// The journal and the helper's name a helper lane's gate writes its held calls under. `None` for a
/// chat that is not a helper, whose gate keeps its own journal.
pub(super) fn shared_approvals(
    target: Option<&frank_lanes::children::ApprovalTarget>,
    requester: &str,
) -> Option<frank_agent::safety_gate::SharedApprovals> {
    let target = target?;
    Some(frank_agent::safety_gate::SharedApprovals {
        dir: target.dir.clone(),
        session: target.session.clone(),
        requester: requester.to_owned(),
    })
}

/// The safety gate of one session: the deny policy read from `safety.denyFile` and the ticket
/// journal under `approvals.dir`, both against the working directory, plus the chat's approval
/// channel and the extensions that answer a `PermissionRequest`. A deny file that is present and
/// does not parse fails the build, so the run never goes on with patterns the operator did not set.
/// `read_only` is true for a lane with no `edit` and no `write` tool: the gate then refuses every
/// write, unless `seat` is a scratch-write seat ([`crate::write_scope::scratch_write_root`]). A
/// scratch-write seat's scratch-write allowance is the lane's own scratch folder `<lane folder>/tmp`
/// when the run has a `lane_folder`, else the global `gate.scratchRoot` (an empty or relative root
/// gives `None`). A scratch-write seat's bash writes are confined by the OS sandbox to that root
/// instead, so the gate adds no text-level refusal for it. The arguments are the separate inputs of
/// one session's gate, so a struct for them would only move the list.
#[allow(clippy::too_many_arguments)]
pub(super) fn safety_gate(
    settings: &frank_settings::Settings,
    global_settings: &frank_settings::Settings,
    policy: DenyPolicy,
    cwd: &Path,
    session_id: &str,
    approval_mode: frank_types::ApprovalMode,
    approval: BTreeMap<String, frank_types::ApprovalPolicy>,
    asker: Option<ApprovalSender>,
    shared: Option<frank_agent::safety_gate::SharedApprovals>,
    permission: Option<Arc<dyn PermissionRequestHook>>,
    read_only: bool,
    seat: Option<&str>,
    lane_folder: Option<&Path>,
    secrets: Option<frank_agent::secrets::Secrets>,
    project: frank_agent::safety_gate::ProjectRules,
) -> Result<Arc<dyn CallHooks>> {
    let policy = if read_only
        && crate::write_scope::scratch_write_root(settings, global_settings, seat, lane_folder).is_none()
    {
        policy.read_only_seat()
    } else {
        policy
    };
    let gate = SafetyGate::new(GateConfig {
        policy,
        approval_mode,
        approval,
        store_dir: PathBuf::from(&settings.get::<ApprovalsSettings>().dir),
        cwd: cwd.to_path_buf(),
        session_id: session_id.to_owned(),
        asker,
        shared,
        permission,
        secrets: secrets.map(Arc::new),
        project,
        journal_poll: Duration::from_millis(settings.get::<ApprovalsSettings>().poll_ms.max(1)),
    })
    .map_err(|error| anyhow!("the safety gate did not open: {error}"))?;
    Ok(Arc::new(gate))
}

/// Fires SessionStart with `reason` on each session hook in order.
async fn fire_session_start(hooks: &[Arc<dyn SessionHooks>], reason: SessionStartReason) {
    let input = SessionStartInput { reason };
    for hook in hooks.iter() {
        hook.session_start(&input).await;
    }
}

const TOOL_USE_TEMPLATE: &str = include_str!("../../assets/prompts/tool_use_interrupt.md");

/// The words a prompt made only of acknowledgements uses. A prompt whose every word is here asks for no work.
const ACKS: &[&str] = &[
    "ok", "okay", "k", "thanks", "thank", "you", "thx", "ty", "cheers", "got", "it", "cool",
    "nice", "great", "perfect", "sounds", "good", "lgtm", "yes", "yep", "yeah", "no", "nope",
    "sure", "fine", "done", "right", "correct", "agreed", "please", "appreciated",
];

/// The leading words of a prompt that asks for information, not work: the `question` label of `[decision].classifyInstructions`.
const QUESTIONS: &[&str] = &[
    "what", "why", "how", "when", "where", "who", "whom", "whose", "which", "do", "does", "did",
    "is", "are", "was", "were", "can", "could", "would", "will", "should", "may", "might",
    "shall", "has", "have", "had",
];

/// The verbs a prompt that asks for work uses: the `ask` label of `[decision].classifyInstructions`.
const WORK_VERBS: &[&str] = &[
    "check", "fix", "run", "read", "find", "add", "write", "make", "build", "look",
    "investigate", "debug", "show", "list", "grep", "open", "update", "change", "remove",
    "delete", "rename", "move", "refactor", "test", "verify", "land", "commit", "push",
    "review", "diagnose", "restart", "start", "install", "clean", "search", "inspect",
    "trace", "profile", "measure", "draft", "apply", "revert", "merge", "squash", "tidy",
    "rewrite", "implement", "patch", "create", "edit", "generate", "configure", "continue",
    "go", "figure", "take", "launch", "stop", "deploy", "kill", "bench", "rerun",
];

/// The routes from a request's words to the tool that does the job, in order: the first row whose word
/// appears in the ask and whose tool this chat offers names the interrupt's tool.
const ROUTES: &[(&[&str], &str)] = &[
    (&["grep", "search", "where", "ripgrep"], "grep"),
    (
        &[
            "fix", "change", "edit", "rename", "update", "refactor", "delete", "remove", "add",
            "write", "implement", "patch",
        ],
        "edit",
    ),
    (
        &[
            "run", "build", "test", "install", "start", "restart", "kill", "deploy", "commit",
            "push", "bench", "launch",
        ],
        "bash",
    ),
    (
        &[
            "read", "check", "look", "inspect", "open", "why", "file", "show", "list", "trace",
        ],
        "read",
    ),
    (
        &[
            "daemon", "stalled", "stuck", "log", "process", "slow", "leak", "memory", "disk",
            "port", "cpu",
        ],
        "bash",
    ),
];

/// The tools named when no route row matches, in order.
const PLAIN_TOOLS: &[&str] = &["read", "bash", "grep", "find", "edit", "write"];

/// Every prompt a reviewer has named across the panel rounds, with whether the tool-use check must
/// interrupt it. This is the eval set: `frank decide tool-use --table` reads it, and so does
/// `tools/tool-use-replay.py`. A new miss is one row here. `true` rows ask for work; `false` rows report,
/// answer, acknowledge or negate. The rows are the expected labels of `[decision].classifyInstructions`
/// (`ask` is `true`); the word list `work_asked` is the fallback when no backend answers.
pub const TOOL_USE_ASK_TABLE: &[(&str, bool)] = &[
    // Asks: a verb, a frame, or a request in a later clause, line or sentence.
    ("check why the daemon stalled", true),
    ("Can you fix the failing test?", true),
    ("please fix the parser", true),
    ("i need you to fix the parser", true),
    ("we need to fix the parser", true),
    ("would you restart the daemon", true),
    ("will you run the tests", true),
    ("go ahead", true),
    ("continue", true),
    ("Create a new config module", true),
    ("no, run the tests instead", true),
    ("not yet, fix the test", true),
    ("okay can you launch the daemon", true),
    ("can you take a look at the failing test", true),
    ("run the tests", true),
    ("grep the logs for panic", true),
    ("fix build.rs", true),
    ("check the build", true),
    ("fix: the parser", true),
    ("check: the build is green", false),
    ("fix this: the build fails on my machine", true),
    ("fix what is broken", true),
    ("check what has changed in hooks.rs", true),
    ("list what has changed since the last build", true),
    ("show what has changed on master", true),
    ("stop the daemon, it is spinning", true),
    ("the build fails on my machine, please fix it", true),
    ("build is broken on master, fix it", true),
    ("the test suite is red. fix it", true),
    ("the daemon is stuck, restart it", true),
    ("hooks.rs has a typo, fix it", true),
    ("Cargo.toml needs the new crate, add it", true),
    ("test result: FAILED. 0 passed, fix the failing case", true),
    ("error: cannot find crate. please fix", true),
    ("build is broken and fix it", true),
    ("Explain how the build works, then run the tests", true),
    ("Did it pass? fix it", true),
    ("Don't delete anything. Please fix the parser", true),
    ("fix the parser and run the tests", true),
    ("hooks.rs has a typo\nfix it", true),
    ("the test suite is red\nfix it", true),
    ("the daemon is stuck\nrestart it", true),
    ("the build fails on my machine\nplease fix it", true),
    ("running 3 tests\ntest foo ... FAILED\n\nfix it", true),
    ("test result: FAILED. 0 passed\n\nfix it", true),
    ("here is the log\nrun the tests", true),
    // Must not ask: a path stem, a label, a statement, a report line, a fence, a question.
    ("build.rs is out of date with the layer table", false),
    ("run.sh fails on my machine", false),
    ("./run.sh is missing", false),
    ("test result: FAILED. 0 passed", false),
    ("error: cannot find crate", false),
    ("grep output is empty on the new build", false),
    ("build is broken", false),
    ("test foo ... FAILED", false),
    ("test foo failed on the new build", false),
    ("running 3 tests\ntest foo ... FAILED", false),
    ("hooks.rs: the stop flag is wrong", false),
    ("```bash\ncargo test -p frank-cli\n```", false),
    ("```\nrun the build and fix the tests\n```", false),
    ("thanks", false),
    ("thanks, the build works now", false),
    ("ok thanks that is what I wanted", false),
    ("Explain how the build works", false),
    ("Can you explain how the build works?", false),
    ("i need to understand how the update flow works", false),
    ("why did the daemon stall?", false),
    ("why is the build broken and what does the gate do?", false),
    ("what does the gate do?", false),
    ("not yet", false),
    // Negations: a prohibition takes its clause and the clauses after it.
    ("Don't delete anything, just list what you'd remove", false),
    ("Please don't ever delete the logs", false),
    ("Don't delete anything. Please don't ever delete the logs", false),
    ("do not stop the daemon", false),
    ("don't stop the daemon", false),
    ("don't run the tests", false),
    // Round 6-7 (a pasted block, a label's own clause, a state one-liner, the new verbs).
    ("hooks.rs: fix the stop flag", true),
    ("error: cannot find crate -- fix the import", true),
    ("here is what I need: fix the parser", true),
    ("the plan is: run the tests", true),
    ("deploy the new build", true),
    ("kill the daemon", true),
    ("bench the parser", true),
    ("rerun the tests", true),
    ("make the build green", true),
    ("running 2 tests\ntest a ... ok\ntest b ... ok", false),
    ("test passed", false),
    ("build passed", false),
    ("build succeeded", false),
    ("run completed without errors", false),
    ("check completed", false),
    ("build works", false),
    ("build green", false),
    ("build passed, ship it", false),
    ("test results look good", false),
    ("commit 3a29bc8df6\nAuthor: A User <user@example.com>", false),
    ("make: Entering directory /tmp/x\nmake: Nothing to be done for all.", false),
    ("build: cargo build\ntest: cargo test", false),
    ("build: cargo build\ntest: cargo test\n\nwhy is this slow?", false),
    ("grep: no matches found", false),
    ("make: *** No rule to make target install. Stop.", false),
    ("build: up to date", false),
    // Round 8 (an earlier issue): the word list gets these wrong
    ("grep found nothing", false),
    ("build finished", false),
    ("build done", false),
    ("run printed nothing", false),
    ("test: ok", false),
    ("build: ok", false),
    ("build: done", false),
    ("Update: I am away until Monday", false),
    ("git push the branch", true),
    ("cargo test", true),
    ("cargo build --release", true),
    ("ls -la src", true),
    ("npm run build", true),
    ("rm -rf target", true),
    ("check it works", true),
    ("check it is fixed on master", true),
    ("Dont push to master, just fix it here", true),
    ("reload the daemon", true),
    ("rebase the branch on master", true),
    ("I have been staring at this for hours\nthe parser rejects empty input\nplease fix the parser\nthanks a lot", true),
];

tokio::task_local! {
    /// True while the running turn answers a print client's prompt.
    pub static PRINT_PROMPT: bool;
}

/// A stop hook that lets a print client's prompt stop: the chat was already loaded, so its hooks were
/// built for another run.
struct OffForPrintPrompt(Arc<dyn StopHooks>);

impl StopHooks for OffForPrintPrompt {
    fn turn_stopping<'a>(
        &'a self,
        end: &'a StopView<'a>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, StopVerdict> {
        if PRINT_PROMPT.try_with(|print| *print).unwrap_or(false) {
            Box::pin(async { StopVerdict::Stop })
        } else {
            self.0.turn_stopping(end, cancel)
        }
    }
}

/// `hooks` with each stop hook off for a print client's prompt.
fn off_for_print_prompt(hooks: Hooks) -> Hooks {
    Hooks {
        stop: hooks
            .stop
            .iter()
            .map(|hook| Arc::new(OffForPrintPrompt(Arc::clone(hook))) as Arc<dyn StopHooks>)
            .collect(),
        ..hooks
    }
}

/// The plan-mode switch and the tool names the chat currently offers, shared between a chat and the
/// tool-use interrupt mounted on its agent. The hook reads it when a turn stops, so `/plan` and a
/// rebuilt tool surface reach the already-mounted hook.
#[derive(Clone)]
pub(super) struct ToolUseState(Arc<ToolUseStateInner>);

struct ToolUseStateInner {
    plan: AtomicBool,
    offered: Mutex<Vec<String>>,
}

impl ToolUseState {
    pub(super) fn new(plan: bool) -> Self {
        Self(Arc::new(ToolUseStateInner {
            plan: AtomicBool::new(plan),
            offered: Mutex::new(Vec::new()),
        }))
    }

    /// Whether plan mode is on.
    pub(super) fn get(&self) -> bool {
        self.0.plan.load(Ordering::Relaxed)
    }

    /// Turns plan mode on or off for every reader of this state.
    pub(super) fn set(&self, on: bool) {
        self.0.plan.store(on, Ordering::Relaxed);
    }

    /// Replaces the offered tool names the interrupt routes a prompt to.
    pub(super) fn set_offered(&self, offered: impl IntoIterator<Item = String>) {
        *self.0.offered.lock().unwrap_or_else(|error| error.into_inner()) = offered.into_iter().collect();
    }

    /// The offered tool names, in the order the chat offers them.
    fn offered(&self) -> Vec<String> {
        self.0.offered.lock().unwrap_or_else(|error| error.into_inner()).clone()
    }
}

/// The tool-use interrupt: a root turn whose prompt asked for work and whose reply called no tool gets
/// one `<system-interrupt>` naming the tool the request routes to, and the run goes on.
///
/// Source: packages/coding-agent/src/prompts/system/gemini-tool-call-reminder.md and
/// packages/coding-agent/src/session/stream-guards.ts:223-269 at the reference repository. The interrupt text and its
/// one-attempt cap are lifted; the reference watches the stream and this reads the turn that ended.
struct ToolUseInterrupt {
    /// The plan switch and offered tool names, read at each stop so a toggle reaches this hook.
    state: ToolUseState,
    /// The longest prompt, in lines, that is read as typed (`tools.redirectMaxLines`).
    max_lines: usize,
    /// The most words a prompt read as typed may have (`tools.redirectMaxWords`).
    max_words: usize,
    /// The `[decision]` table: the backend whose `ask` label decides the check.
    decision: DecisionSettings,
    /// The `[secrets]` table the decision backend masks judge input with.
    secrets: SecretsSettings,
    /// The `[sessionSearch]` table: the session archive each decision call's row goes to.
    search: SessionSearchSettings,
    /// The `[judge]` table the decision backend is opened from.
    judge: JudgeSettings,
    /// The agent directory the `decision.model` catalog row is read from.
    agent_dir: PathBuf,
    /// The session's working directory, whose env files the decision call masks.
    cwd: PathBuf,
    /// The `httpStreamEventMaxBytes` the decision model's response events are capped at.
    stream_event_max_bytes: usize,
}

/// The tool-use interrupt for one turn's stop: on when `tools.redirectWithoutTool` is set, the chat
/// offers at least one tool and the run saves a session. `offered` is the tool names the request lists.
/// `print` is an in-process print run, which never gets it. `state` carries the live plan switch and
/// offered tool names, read when the hook runs: plan mode's text-only plan is the reply it is meant
/// to give, so it gets no interrupt.
pub(super) fn tool_use_hooks<'a>(
    settings: &frank_settings::Settings,
    agent_dir: &Path,
    cwd: &Path,
    offered: impl IntoIterator<Item = &'a str>,
    no_session: bool,
    print: bool,
    state: ToolUseState,
) -> Hooks {
    let tools = settings.get::<ToolsSettings>();
    if !tools.redirect_without_tool || no_session || print {
        return Hooks::default();
    }
    let offered: Vec<String> = offered.into_iter().map(str::to_owned).collect();
    if offered.is_empty() {
        return Hooks::default();
    }
    state.set_offered(offered);
    Hooks {
        stop: Arc::from([Arc::new(ToolUseInterrupt {
            state,
            max_lines: tools.redirect_max_lines,
            max_words: tools.redirect_max_words,
            decision: settings.get::<DecisionSettings>().clone(),
            secrets: settings.get::<SecretsSettings>().clone(),
            search: settings.get::<SessionSearchSettings>().clone(),
            judge: settings.get::<JudgeSettings>().clone(),
            agent_dir: agent_dir.to_owned(),
            cwd: cwd.to_owned(),
            stream_event_max_bytes: settings.http_stream_event_max_bytes,
        }) as Arc<dyn StopHooks>]),
        ..Hooks::default()
    }
}

impl ToolUseInterrupt {
    /// The tool the ask routes to: the first route row whose word is in the ask and whose tool is
    /// held by the run (a deferred tool answers a direct call), else the first `PLAIN_TOOLS` it holds.
    fn tool_for(&self, ask: &str) -> Option<&str> {
        let words = request_words(ask);
        // The row of the earliest work word wins, so "just list what you'd remove, and don't delete
        // anything" routes to `read`, the tool the request names first, not to a table row's order.
        let offered = self.state.offered();
        ROUTES
            .iter()
            .filter(|(_, tool)| offered.iter().any(|offered| offered == tool))
            .filter_map(|(keys, tool)| first_key(&words, keys).map(|at| (at, *tool)))
            .min_by_key(|(at, _)| *at)
            .map(|(_, tool)| tool)
            .or_else(|| {
                PLAIN_TOOLS
                    .iter()
                    .find(|tool| offered.iter().any(|offered| offered == *tool))
                    .copied()
            })
    }

    async fn verdict(&self, end: &StopView<'_>) -> StopVerdict {
        // G0: plan mode's text-only plan is the reply it is meant to give, read live so a `/plan`
        // toggle reaches the hook mounted at agent build.
        if self.state.get() {
            return StopVerdict::Stop;
        }
        // G1: only a normal stop. A yield, an error, an abort or a refusal is not a turn that forgot a tool.
        if end.reason != StopReason::Stop {
            return StopVerdict::Stop;
        }
        // G2: this prompt's cycle starts at the run's prompt. The loop adds its own user messages
        // inside a prompt (the repeat-call reminder, a stop hook's block), so the last user message
        // is not where the cycle starts.
        let cycle_start = end.prompt_start;
        let Some(prompt) = end.messages.get(cycle_start).filter(|message| message.is_prompt()) else {
            return StopVerdict::Stop;
        };
        let stored = match prompt {
            Message::User(user) => text_of(&user.content),
            Message::Custom(note) => text_of(&note.content),
            _ => return StopVerdict::Stop,
        };
        let ask = typed_text(&stored);
        let cycle = &end.messages[cycle_start..];
        // G3: one interrupt per prompt. A stream rule's cut has the same custom type, so this hook's
        // own interrupt is the one that names its rule.
        if cycle.iter().any(|message| {
            matches!(message, Message::Custom(custom)
                if custom.custom_type == frank_types::RULE_INTERRUPT_TYPE
                    && text_of(&custom.content).contains(TOOL_USE_RULE))
        }) {
            return StopVerdict::Stop;
        }
        // G4: a turn that called a tool is not one that forgot to.
        let called = cycle.iter().any(|message| match message {
            Message::Assistant(reply) => reply
                .content
                .iter()
                .any(|block| matches!(block, frank_types::AssistantContent::ToolCall(_))),
            _ => false,
        });
        if called {
            return StopVerdict::Stop;
        }
        // G6: a reply that hands the turn back with a question needs no tool.
        let last_reply = end.messages.iter().rev().find_map(|message| match message {
            Message::Assistant(reply) => Some(reply),
            _ => None,
        });
        if last_reply.is_some_and(|reply| {
            crate::todo_reminder::awaiting::closing_question(
                &crate::todo_reminder::awaiting::assistant_text(reply),
            )
        }) {
            return StopVerdict::Stop;
        }
        // G7: name the tool, when the chat offers one.
        let Some(tool) = self.tool_for(ask) else {
            return StopVerdict::Stop;
        };
        // G5: the prompt asked for work, not a question or an acknowledgement. The decision backend's
        // `ask` label decides it, so the backend is asked only for a turn the interrupt would name. It
        // blocks, so it runs on a blocking thread; a join failure falls back to the word list.
        let prompt = stored.clone();
        let (decision, secrets, search, judge, agent_dir, cwd, stream_event_max_bytes) = (
            self.decision.clone(),
            self.secrets.clone(),
            self.search.clone(),
            self.judge.clone(),
            self.agent_dir.clone(),
            self.cwd.clone(),
            self.stream_event_max_bytes,
        );
        let (max_lines, max_words) = (self.max_lines, self.max_words);
        let asks = match tokio::task::spawn_blocking(move || {
            work_ask(&decision, &secrets, &search, &judge, &agent_dir, &cwd, stream_event_max_bytes, &prompt, max_lines, max_words, false)
        })
        .await
        {
            Ok(answer) => {
                if let Some(error) = &answer.backend_error {
                    eprintln!("frank: warning: the tool-use check fell back to the word list: {error}");
                }
                answer.asks
            }
            Err(error) => {
                eprintln!("frank: warning: the tool-use check could not run the decision backend: {error}");
                work_asked(ask, max_lines, max_words)
            }
        };
        if !asks {
            return StopVerdict::Stop;
        }
        let text = frank_config::text::fill(TOOL_USE_TEMPLATE.trim_end(), &[("tool", tool)]);
        StopVerdict::Continue(vec![Message::Custom(frank_types::CustomMessage {
            custom_type: frank_types::RULE_INTERRUPT_TYPE.to_owned(),
            content: UserMessageContent::Text(text),
            display: true,
            details: Some(serde_json::json!({"origin": "frank-harness", "customType": frank_types::RULE_INTERRUPT_TYPE, "reason": "work_without_tool_calls"})),
            timestamp: frank_types::now_ms(),
        })])
    }
}

impl StopHooks for ToolUseInterrupt {
    fn turn_stopping<'a>(
        &'a self,
        end: &'a StopView<'a>,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, StopVerdict> {
        Box::pin(async move { self.verdict(end).await })
    }
}

/// The lowercase words of `text`, split on anything that is not alphanumeric.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(|word| word.to_lowercase())
        .collect()
}

/// Words a request frame may put between itself and the verb: "can you please just fix".
const FILLERS: &[&str] = &["please", "just", "kindly", "then", "also", "now", "quickly", "to"];

/// Words that make the work verb after them a prohibition or a hypothetical, not a request: `words`
/// splits `don't` into `don` and `t`, so a negation is read two words back as well.
const NEGATIONS: &[&str] = &[
    "don", "dont", "doesn", "didn", "isn", "won", "not", "never", "without", "no",
];

/// The first index of one of `keys` in `list` that a negation does not take back.
fn first_key(list: &[String], keys: &[&str]) -> Option<usize> {
    list.iter()
        .enumerate()
        .find(|(index, word)| keys.contains(&word.as_str()) && !negated(list, *index))
        .map(|(index, _)| index)
}

/// Whether a negation in the two words before `index` takes that word back: `words` splits `don't`
/// into `don` and `t`, so "don't delete" reads as `don`, `t`, `delete`.
fn negated(list: &[String], index: usize) -> bool {
    list[..index]
        .iter()
        .rev()
        .take(2)
        .any(|before| NEGATIONS.contains(&before.as_str()))
}

/// Words a prompt may open with before its request: a negation or a discourse word takes no verb,
/// so "no, run the tests instead" and "not yet, fix the test" ask. `request_words` drops them.
const DISCOURSE: &[&str] = &[
    "no", "not", "yet", "okay", "ok", "so", "well", "and", "but", "if", "rather", "instead",
    "actually", "hey", "hi",
];

/// Words that make a clause a statement about state when one sits in its first three words: "grep
/// output is empty on the new build" reports, it does not ask.
const STATEMENT: &[&str] = &[
    "is", "are", "was", "were", "be", "been", "being", "has", "have", "had", "seems", "looks",
    "fails", "failed", "returned", "returns", "says", "shows", "prints", "empty", "passed",
    "succeeded", "completed", "works", "green",
];

/// The marker of this hook's own interrupt text (`assets/prompts/tool_use_interrupt.md`). A stream
/// rule's cut has the same custom type, so G3 counts only a message that carries this.
const TOOL_USE_RULE: &str = r#"rule="tool-use""#;

/// The words of a prompt after its leading discourse words. Routing and the verb check both read these.
fn request_words(prompt: &str) -> Vec<String> {
    let list = words(prompt);
    let lead = list
        .iter()
        .position(|word| !DISCOURSE.contains(&word.as_str()))
        .unwrap_or(list.len());
    list[lead..].to_vec()
}

/// Whether the clause's first raw token is a path stem (`build.rs`, `./run`, `src/main`). `words`
/// splits a stem into plain words, so the stem would read as a verb.
fn opens_with_non_word(clause: &str) -> bool {
    let trimmed = clause.trim_start();
    let token: Vec<char> = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .chars()
        .collect();
    token
        .windows(2)
        .any(|pair| (pair[0] == '.' || pair[0] == '/') && pair[1].is_alphanumeric())
}

/// The nouns a report label ends with: `test result: FAILED`, `error: cannot find crate`.
const LABEL_NOUNS: &[&str] = &[
    "result", "results", "output", "error", "errors", "warning", "warnings", "status", "summary",
    "log", "logs", "failure", "failures",
];

/// The words a wh-complement opens with: "check what has changed" asks, whatever the verb.
const WH: &[&str] = &["what", "whatever", "how", "why", "which", "where", "when", "whether", "who"];

/// The phrases a tool prints as its state: `make: up to date`, `grep: no matches found`.
const OUTPUT_PHRASES: &[&str] = &["up to date", "no matches", "nothing to be done", "no rule", "not found"];

/// The verbs that say how a thing looks. After a work verb they make the clause a report
/// (`test results look good`).
const EVALUATION: &[&str] = &["look", "looks", "seems", "seem"];

/// Whether a clause reads as output a tool printed rather than a request: it opens with a digit or a mark a
/// tool prints (`*** No rule`, `0 passed`), it has a state word in its first three words (`FAILED`, `is
/// empty`), or it has a state phrase (`up to date`).
fn output_shaped(clause: &str) -> bool {
    let opens_as_output = clause
        .trim_start()
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || "*-$>[".contains(c));
    let lower = clause.to_lowercase();
    opens_as_output
        || OUTPUT_PHRASES.iter().any(|phrase| lower.contains(phrase))
        || words(clause).iter().take(3).any(|word| STATEMENT.contains(&word.as_str()))
}

/// Whether the head of a colon is a report label: one or two words, which end in a label noun when they
/// open with a work verb (`test result:`), and which do not open with a work verb otherwise (`hooks.rs:`,
/// `error:`). `fix this:` and `fix: the parser` are requests.
fn label_head(head: &str) -> bool {
    let head = words(head);
    if !(1..=2).contains(&head.len()) {
        return false;
    }
    let last = head.last().map_or("", String::as_str);
    match head.first() {
        Some(first) if WORK_VERBS.contains(&first.as_str()) => LABEL_NOUNS.contains(&last),
        _ => !WORK_VERBS.contains(&last),
    }
}

/// Whether the clause's first raw token is a work verb (`fix`, `fix:`, `Create`), not a path stem.
fn opens_with_work_verb(clause: &str) -> bool {
    let raw = clause.split_whitespace().next().unwrap_or("");
    let word = raw.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
    WORK_VERBS.contains(&word.as_str())
}

/// Whether a clause that opens with a work verb asks. A wh-complement (`fix what is broken`) asks, and
/// so does a verb with nothing after it. A statement word right after the verb (`build is broken`) or
/// within its first three words (`grep output is empty`) makes the clause a report.
fn verb_first_asks(list: &[String]) -> bool {
    let second = list.get(1).map_or("", String::as_str);
    if WH.contains(&second) {
        return true;
    }
    if STATEMENT.contains(&second) || list.iter().skip(1).any(|word| EVALUATION.contains(&word.as_str())) {
        return false;
    }
    !list.iter().take(3).any(|word| STATEMENT.contains(&word.as_str()))
}

/// The prompt without its fenced code. A line that opens with ``` or ~~~ starts a block that runs to
/// the next line opening the same way (or to the end). A fence's words are never the ask.
fn strip_fences(prompt: &str) -> String {
    let mut kept = String::new();
    let mut fence: Option<&str> = None;
    for line in prompt.lines() {
        let trimmed = line.trim_start();
        let marker: Option<&str> = if trimmed.starts_with("```") {
            Some("```")
        } else if trimmed.starts_with("~~~") {
            Some("~~~")
        } else {
            None
        };
        match (fence, marker) {
            (None, Some(marker)) => fence = Some(marker),
            (Some(open), Some(marker)) if open == marker => fence = None,
            (None, None) => {
                kept.push_str(line);
                kept.push('\n');
            }
            _ => {}
        }
    }
    kept
}

/// One clause of a prompt: its words, whether a `?` ended it, and whether it is a label's head. A label
/// asks nothing; the text after its colon is read on its own (`clauses`).
struct Clause {
    text: String,
    question: bool,
    labelled: bool,
}

/// The text before the first colon that a space or the end follows (`test result: FAILED`), and the text
/// after it. A colon inside a token (`src/main.rs:12`, `10:30`, `https://`) splits nothing.
fn colon_split(line: &str) -> Option<(&str, &str)> {
    line.char_indices()
        .find(|&(index, c)| {
            c == ':' && line[index + 1..].chars().next().is_none_or(|next| next.is_whitespace())
        })
        .map(|(index, _)| (&line[..index], &line[index + 1..]))
}

/// The clauses of one line without its colons: a `,` or `;`, a `.`, `!` or `?` followed by a space or the
/// end (a run of dots does not end one, and a path stem keeps its period), and the words `and`, `then`,
/// `but` and `--`. Every clause of the line carries `labelled`.
fn plain_clauses(line: &str, labelled: bool) -> Vec<Clause> {
    let mut ended = Vec::new();
    let mut text = String::new();
    let mut chars = line.chars().peekable();
    let mut prev = '\0';
    while let Some(c) = chars.next() {
        let question = match c {
            ',' | ';' => Some(false),
            // A run of dots (`...`) is not a sentence end, so only the first dot of a run can end one.
            '.' | '!' | '?' if prev != '.' && chars.peek().is_none_or(|next| next.is_whitespace()) => {
                Some(c == '?')
            }
            _ => None,
        };
        prev = c;
        match question {
            Some(question) => ended.push((std::mem::take(&mut text), question)),
            None => text.push(c),
        }
    }
    ended.push((text, false));
    let mut out = Vec::new();
    for (text, question) in ended {
        let mut group: Vec<&str> = Vec::new();
        for token in text.split_whitespace() {
            if matches!(token.to_lowercase().as_str(), "and" | "then" | "but" | "--") {
                out.push(Clause { text: group.join(" "), question: false, labelled });
                group.clear();
            } else {
                group.push(token);
            }
        }
        out.push(Clause { text: group.join(" "), question, labelled });
    }
    out
}

/// The clauses of one line. A colon splits it. A label head (`test result:`) is a report, and the text
/// after its colon is read the same way, except that its output clauses are dropped: `test result: FAILED.
/// 0 passed, fix the failing case` asks for the fix. A bare work verb head (`grep:`, `make:`) followed by
/// output is a report, so the whole line asks nothing; `fix: the parser` is a request.
fn clauses(line: &str) -> Vec<Clause> {
    let Some((head, rest)) = colon_split(line) else {
        return plain_clauses(line, false);
    };
    let rest_clauses = clauses(rest);
    let head_words = words(head);
    if head_words.len() == 1 && WORK_VERBS.contains(&head_words[0].as_str()) {
        if rest_clauses.first().is_some_and(|clause| output_shaped(&clause.text)) {
            return Vec::new();
        }
        let mut out = plain_clauses(head, false);
        out.extend(rest_clauses);
        return out;
    }
    let labelled = label_head(head);
    let mut out = plain_clauses(head, labelled);
    out.extend(rest_clauses.into_iter().filter(|clause| !(labelled && output_shaped(&clause.text))));
    out
}

/// Whether a line of a multi-line prompt reads as pasted output rather than typed words: mostly
/// punctuation, a timestamp, an ellipsis run, a `key: value` pair, or a commit hash.
fn pasted_line(line: &str) -> bool {
    let visible: Vec<char> = line.chars().filter(|c| !c.is_whitespace()).collect();
    let punctuation = visible.iter().filter(|c| !c.is_alphanumeric()).count();
    (!visible.is_empty() && punctuation * 2 > visible.len())
        || TIMESTAMP.is_match(line)
        || line.contains("...")
        || line.contains('\u{2026}')
        || KEY_VALUE.is_match(line)
        || line.split_whitespace().any(is_commit_hash)
}

/// A token that is a commit hash: seven or more hex digits with a digit and a letter (`3a29bc8df6`).
fn is_commit_hash(token: &str) -> bool {
    token.len() >= 7
        && token.chars().all(|c| c.is_ascii_hexdigit())
        && token.chars().any(|c| c.is_ascii_digit())
        && token.chars().any(|c| c.is_ascii_alphabetic())
}

/// A clock time or a date (`10:30`, `03:10:43`, `2026-11-23`).
static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\d{1,2}:\d{2}(:\d{2})?|\d{4}-\d{2}-\d{2}").expect("static pattern is valid")
});

/// A line that opens as `key: value` (`Author: Jo`, `make: Entering directory`).
static KEY_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z][\w .-]{0,30}: \S").expect("static pattern is valid")
});

/// The clauses the check reads from a prompt. A prompt is typed when it has at most `max_lines` lines and
/// at most `max_words` words and no line of it reads as pasted output: every clause of a typed prompt is
/// read. Otherwise only the first and the last clause of the lines that do not read as pasted output are
/// read, so a pasted log asks only where its own request sits. A single line is always typed.
fn read_clauses(prompt: &str, max_lines: usize, max_words: usize) -> Vec<Clause> {
    let kept = strip_fences(prompt);
    let lines: Vec<&str> = kept.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let multi = lines.len() > 1;
    let pasted = |line: &str| multi && pasted_line(line);
    let typed = lines.len() <= max_lines
        && words(&kept).len() <= max_words
        && !lines.iter().any(|&line| pasted(line));
    let mut read: Vec<Clause> = lines
        .iter()
        .copied()
        .filter(|&line| !pasted(line))
        .flat_map(clauses)
        .filter(|clause| !clause.text.trim().is_empty())
        .collect();
    if !typed && read.len() > 2 {
        let last = read.pop();
        read.truncate(1);
        read.extend(last);
    }
    read
}

/// The words a prohibition opens with. A clause that starts with one takes no verb, and so does every
/// clause after it, unless a request frame opens that clause.
const PROHIBITION: &[&str] = &["don", "dont", "doesn", "didn", "isn", "won", "never", "without"];

/// How many words a request frame takes before its clause's verb: "can you", "could you", "would
/// you", "will you", "please", and "i" or "we" with "need" or "want" up to and including the `to` or
/// `you` after them. Zero when the clause opens with no frame.
fn framed_start(list: &[String]) -> usize {
    match (list.first().map(String::as_str), list.get(1).map(String::as_str)) {
        (Some("can" | "could" | "would" | "will"), Some("you")) => 2,
        (Some("please"), _) => 1,
        (Some("i" | "we"), Some("need" | "want")) => list
            .iter()
            .position(|word| word == "to" || word == "you")
            .map_or(0, |at| at + 1),
        _ => 0,
    }
}

/// Whether one clause asks for work. A clause that opens with a work verb is read by `verb_first_asks`,
/// so the report guards below do not cancel it. Otherwise, unframed, a clause that a `?` ends or a
/// question word opens is a question, and one that opens with a path stem or a statement about state is a
/// report: each asks for none. The verb is the first word after the frame and its fillers; it must be a
/// work verb that no negation takes back.
fn clause_asks(text: &str, question: bool, list: &[String]) -> bool {
    let after = framed_start(list);
    if after == 0 && opens_with_work_verb(text) {
        return verb_first_asks(list);
    }
    if after == 0 {
        let first = list.first().map_or("", String::as_str);
        if question || QUESTIONS.contains(&first) {
            return false;
        }
        if opens_with_non_word(text) {
            return false;
        }
        if list.iter().take(3).any(|word| STATEMENT.contains(&word.as_str())) {
            return false;
        }
    }
    let start = after.min(list.len());
    let Some(skip) = list[start..]
        .iter()
        .position(|word| !FILLERS.contains(&word.as_str()))
    else {
        return false;
    };
    let at = start + skip;
    WORK_VERBS.contains(&list[at].as_str()) && !negated(list, at)
}

/// Whether `prompt` asks for work: some clause of it asks (`read_clauses`). A clause that is only an
/// acknowledgement is no ask, and neither is a label's head. A clause that opens with a prohibition takes
/// no verb, and neither do the clauses after it unless a request frame opens them ("Don't delete anything,
/// just list what you'd remove" asks for nothing; "the build fails, please fix it" asks in its second
/// clause). `[decision].classifyInstructions` gives the three labels this reads.
fn work_asked(prompt: &str, max_lines: usize, max_words: usize) -> bool {
    let mut prohibited = false;
    for clause in read_clauses(prompt, max_lines, max_words) {
        let all = words(&clause.text);
        if clause.labelled || all.iter().all(|word| ACKS.contains(&word.as_str())) {
            continue;
        }
        let list = request_words(&clause.text);
        let opens_prohibited = all
            .first()
            .is_some_and(|word| PROHIBITION.contains(&word.as_str()));
        if prohibited && framed_start(&list) == 0 {
            continue;
        }
        if opens_prohibited {
            prohibited = true;
            continue;
        }
        if clause_asks(&clause.text, clause.question, &list) {
            return true;
        }
    }
    false
}

/// The tool-use check's answer for one prompt. `asks` is the decision; `backend_error` is set when the
/// decision backend did not answer and the word list decided instead.
pub struct WorkAsk {
    pub asks: bool,
    pub backend_error: Option<String>,
}

/// What a caller does with the label: it labels a message, which the tool-use check reads as the
/// turn's ask and `frank decide classify` prints.
const ASK_EFFECT: &str = "labelled the message";

/// The label the tool-use check reads for one message.
pub fn classify_label(
    decision: &DecisionSettings,
    secrets: &SecretsSettings,
    search: &SessionSearchSettings,
    judge: &JudgeSettings,
    agent_dir: &Path,
    cwd: &Path,
    stream_event_max_bytes: usize,
    message: &str,
) -> anyhow::Result<&'static str> {
    let backend = open_backend(
        decision,
        secrets,
        search,
        agent_dir,
        cwd,
        stream_event_max_bytes,
        Duration::from_secs(judge.timeout_secs),
    )?;
    let label = classify(&backend, &decision.classify_instructions, message)?.label();
    // What the caller does with the label, on the row: the rule names it when it interrupts.
    if let Err(error) = backend.record_effect(ASK_EFFECT) {
        eprintln!("frank: warning: the decision call's effect was not recorded: {error:#}");
    }
    Ok(label)
}

/// Whether `prompt` asks for work, the tool-use check's decision. The decision backend's `ask` label of
/// `[decision].classifyInstructions` decides, on the typed prompt without its fenced code. The word list (`work_asked`,
/// bounded by `max_lines` and `max_words`) decides when `keyword_only` is set, when `decision.enabled` is off (quietly:
/// an off feature is not an error), or when no backend answers.
/// The backend call blocks: run it off the async runtime.
pub fn work_ask(
    decision: &DecisionSettings,
    secrets: &SecretsSettings,
    search: &SessionSearchSettings,
    judge: &JudgeSettings,
    agent_dir: &Path,
    cwd: &Path,
    stream_event_max_bytes: usize,
    prompt: &str,
    max_lines: usize,
    max_words: usize,
    keyword_only: bool,
) -> WorkAsk {
    let typed = typed_text(prompt);
    if keyword_only || !decision.enabled {
        return WorkAsk {
            asks: work_asked(typed, max_lines, max_words),
            backend_error: None,
        };
    }
    let unfenced = strip_fences(typed);
    if unfenced.trim().is_empty() {
        return WorkAsk {
            asks: false,
            backend_error: None,
        };
    }
    match classify_label(decision, secrets, search, judge, agent_dir, cwd, stream_event_max_bytes, &unfenced) {
        Ok(label) => WorkAsk {
            asks: label == "ask",
            backend_error: None,
        },
        Err(error) => WorkAsk {
            asks: work_asked(typed, max_lines, max_words),
            backend_error: Some(format!("{error:#}")),
        },
    }
}

/// The text of a user message's content: its text, or its text parts joined in order.
fn text_of(content: &UserMessageContent) -> String {
    match content {
        UserMessageContent::Text(text) => text.clone(),
        UserMessageContent::Blocks(parts) => parts
            .iter()
            .filter_map(|part| match part {
                frank_types::UserContent::Text(text) => Some(text.text.as_str()),
                frank_types::UserContent::Image(_) => None,
            })
            .collect(),
    }
}

