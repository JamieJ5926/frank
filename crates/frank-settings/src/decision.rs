use super::*;

/// The `[decision]` table: which decision backend answers the closed-set tasks (`frank decide`)
/// and the instructions each task puts to it. The backend's endpoint and key live in `[judge]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecisionSettings {
    /// False turns every paid decision call off: the automatic tool-use check falls back to its word list and a model-dependent `frank decide` verb reports the model disabled.
    #[serde(default = "decision_off")]
    pub enabled: bool,
    pub backend: String,
    pub model: String,
    pub thinking: String,
    pub classify_instructions: String,
    pub rate_instructions: String,
    pub principles_instructions: String,
    pub ask_since: String,
    pub ask_per_pass: u64,
    pub ask_utc_offset_hours: i64,
    pub ask_text_chars: usize,
    pub repeat_instructions: String,
    pub repeat_raise_at: f32,
    pub ask_outcome_instructions: String,
    pub ask_reason_instructions: String,
    pub ask_fragments: usize,
    pub ask_reason_options: usize,
    pub pre_reply: bool,
    pub pre_reply_timeout_secs: u64,
    pub principles_backend: String,
    pub principles_model: String,
}

fn decision_off() -> bool {
    false
}

impl Group for DecisionSettings {
    type Doc = Settings;
    const KEY: &'static str = "decision";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Whether the decision backend may be called at all. False turns off every paid decision call.
enabled = false
# The decision backend the closed-set tasks run on. `model` streams each task to the catalog row `model` names.
backend = "model"
# The catalog row the `model` backend calls, as `provider/id` or a bare id.
model = "vercel/meta/muse-ember-1.1"
# The reasoning level of that call: off, minimal or low.
thinking = "off"
# The question a message from the user is classified by. The backend chooses one label: ask, acknowledgement, question, complaint, decision or other.
classifyInstructions = "Classify the user's message. Ask: the user asks for work to be done or a change to be made, or gives a command to run, such as 'cargo test' or 'rm -rf target'. A statement that something should or needs to be done is an ask too, however it is typed, such as 'should be probing often for top cpu consumers'. A question such as 'should we restart it?' is not an ask. A request not to do something, such as 'do not stop the daemon' or 'we should not stop the daemon', is not an ask. Acknowledgement: the user only acknowledges, agrees or thanks, such as 'ok'. Question: the user asks for information or an explanation. Complaint: the user reports a problem or is unhappy. Decision: the user settles an open choice. Other: none of these, such as a report of a result, like 'build finished'."
# The question a reply is rated by. The backend chooses one label: answers, ignores or partial.
rateInstructions = "The message is from the user and the reply is the assistant's answer to it. Answers: the reply addresses what the message asks. Ignores: the reply does not address the message. Partial: the reply addresses part of the message."
# The question each principle is asked against a message by. The backend answers yes or no per principle.
principlesInstructions = "Does this message need this principle loaded before the reply is written? Yes when the principle's description applies to what the message asks."
# The first minute of the user's typed messages the ask record classifies, as a local NZ date and time.
askSince = "2026-11-09 21:55"
# How many messages one archive pass classifies. `0` turns the ask record off.
askPerPass = 50
# The offset from UTC of the NZ times the ask record stores.
askUtcOffsetHours = 13
# How many characters of a message the ask record keeps as its text.
askTextChars = 300
# The question the repeat check asks: which open ask of the same kind a message repeats.
repeatInstructions = "Here is one message from the user and a numbered list of the user's open asks of the same kind. Answer the number of the ask that this message repeats: it asks for the same thing again, in other words. Answer none when the message asks for something that is not on the list."
# The probability the decision model must give its pick before a reworded repeat raises a live request in the chat's list. The labelling of asks does not read it.
repeatRaiseAt = 0.9
# The question an ask of an answered message is evaluated by. The backend chooses one label: addressed, addressed-or-parked, parked or missed.
askOutcomeInstructions = "The ask is one thing the user's message asks for. Read it with the reply that answered the message and with the tool calls the turn made. addressed: the reply or a tool call does what the ask asks. addressed-or-parked: the reply mentions the ask but neither does it nor states a reason it is not done now. parked: the reply states a reason the ask is not done now. missed: neither the reply nor a tool call mentions the ask."
# Which sentence of the reply states the reason the ask is not done now.
askReasonInstructions = "Which sentence of the reply states the reason the ask is not done now? Answer the number of that sentence, or none."
# How many asks the reply-outcome step records from one answered message.
askFragments = 8
# How many sentences of a reply are offered as the reason a parked ask is not done.
askReasonOptions = 20
# Whether the root chat runs the principles task over every rule, skill, docs and playbook leaf before it answers, and prepends one `Read before replying:` line with the leaves it says yes to.
preReply = false
# The seconds the pre-reply step may take. A timeout or a backend error prepends nothing and records the failure.
preReplyTimeoutSecs = 20
# The decision backend the principles task runs on, whatever `backend` says. `model` streams it to the catalog row `principlesModel` names; `decisions` answers choice tasks only, so the principles task cannot run on it.
principlesBackend = "model"
# The catalog row the principles task calls, as `provider/id` or a bare id.
principlesModel = "vercel/meta/muse-ember-1.1"
"#;
}

const DEFAULT_DECISION_MODEL: &str = "vercel/meta/muse-ember-1.1";

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "decision.enabled",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Whether the decision backend may be called at all. False turns off every paid decision call: the automatic tool-use check decides from its word list, and a model-dependent `frank decide` verb reports the model disabled and makes no call. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.backend",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "model",
        doc: "Decision backend the `frank decide` tasks run on. `model` streams each task to the catalog row `decision.model` names. `decisions` sends each choice task to the gateway's `/decisions` endpoint for the model id `decision.model` names, such as `liquid/d1.3-ultra`; it answers choice tasks only, so `frank decide principles` fails under it. An unknown name is an error.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.model",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: DEFAULT_DECISION_MODEL,
        doc: "Model the decision backend calls. With `model`, the catalog row, as `provider/id` or a bare id. A row that names `accounts` takes its key from the first of those labels, as an unpinned chat route does; a row with no `accounts` takes it from its own `credentialCommand`. `[judge]` is not read. With `decisions`, the gateway model id, such as `liquid/d1.3-ultra`; the key is the `vercel-ai-gateway` account's.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.thinking",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "off",
        doc: "Reasoning level of the `model` decision backend's call: `off`, `minimal` or `low`. The `decisions` backend ignores it. An unknown level is an error.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.classifyInstructions",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "Classify the user's message. Ask: the user asks for work to be done or a change to be made, or gives a command to run, such as 'cargo test' or 'rm -rf target'. A statement that something should or needs to be done is an ask too, however it is typed, such as 'should be probing often for top cpu consumers'. A question such as 'should we restart it?' is not an ask. A request not to do something, such as 'do not stop the daemon' or 'we should not stop the daemon', is not an ask. Acknowledgement: the user only acknowledges, agrees or thanks, such as 'ok'. Question: the user asks for information or an explanation. Complaint: the user reports a problem or is unhappy. Decision: the user settles an open choice. Other: none of these, such as a report of a result, like 'build finished'.",
        doc: "The question a message is classified by: the backend chooses one label, ask, acknowledgement, question, complaint, decision or other.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.rateInstructions",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "The message is from the user and the reply is the assistant's answer to it. Answers: the reply addresses what the message asks. Ignores: the reply does not address the message. Partial: the reply addresses part of the message.",
        doc: "The question a reply is rated by: the backend chooses one label, answers, ignores or partial.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.principlesInstructions",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "Does this message need this principle loaded before the reply is written? Yes when the principle's description applies to what the message asks.",
        doc: "The question each principle is asked against a message by: the backend answers yes or no per principle, and `frank decide principles` prints the principles it says yes to.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.askSince",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "2026-11-09 21:55",
        doc: "The first minute of the user's typed messages the ask record classifies, as a local NZ date and time (`YYYY-MM-DD HH:MM`). Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.askPerPass",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "50",
        doc: "How many messages one archive pass classifies. `0` turns the ask record off. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.askUtcOffsetHours",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "13",
        doc: "The offset from UTC of the NZ times the ask record stores. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.askTextChars",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "300",
        doc: "How many characters of a message the ask record keeps as its text. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.repeatInstructions",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "Here is one message from the user and a numbered list of the user's open asks of the same kind. Answer the number of the ask that this message repeats: it asks for the same thing again, in other words. Answer none when the message asks for something that is not on the list.",
        doc: "The question the repeat check asks: the backend chooses the open ask of the same kind that a message repeats, by number, or none.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.repeatRaiseAt",
        category: Category::Tools,
        ty: SettingTy::Float,
        default: "0.9",
        doc: "The probability the decision model must give its pick before a reworded repeat raises a live request in the chat's list. The labelling of asks does not read it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.askOutcomeInstructions",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "The ask is one thing the user's message asks for. Read it with the reply that answered the message and with the tool calls the turn made. addressed: the reply or a tool call does what the ask asks. addressed-or-parked: the reply mentions the ask but neither does it nor states a reason it is not done now. parked: the reply states a reason the ask is not done now. missed: neither the reply nor a tool call mentions the ask.",
        doc: "The question an ask of an answered message is evaluated by: the backend chooses one label, addressed, addressed-or-parked, parked or missed.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.askReasonInstructions",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "Which sentence of the reply states the reason the ask is not done now? Answer the number of that sentence, or none.",
        doc: "The question which sentence of the reply states the reason a parked ask is not done now: the backend chooses one sentence number, or none.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.askFragments",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "8",
        doc: "How many asks the reply-outcome step records from one answered message, in asks (default 8).",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.askReasonOptions",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "20",
        doc: "How many sentences of a reply are offered as the reason a parked ask is not done, in sentences (default 20).",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.preReply",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Whether the root chat runs the principles task over every rule, skill, docs and playbook leaf before it answers. The leaves it says yes to prepend one `Read before replying:` line to the message. Offering the 27 shipped playbooks adds an estimated 2,550 input tokens and 2 s to the call, so it can run past `decision.preReplyTimeoutSecs`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.preReplyTimeoutSecs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "20",
        doc: "The seconds the pre-reply step may take. A timeout or a backend error prepends nothing, records the failure, and the turn still answers.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.principlesBackend",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "model",
        doc: "Decision backend the principles task runs on, whatever `decision.backend` says: `frank decide principles` and the pre-reply picker. `model` streams it to the catalog row `decision.principlesModel` names. `decisions` answers choice tasks only, so the principles task cannot run on it. An unknown name is an error.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "decision.principlesModel",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: DEFAULT_DECISION_MODEL,
        doc: "Model the principles task calls, as the catalog row `provider/id` or a bare id. It is read only when `decision.principlesBackend` is `model`, and `decision.backend` and `decision.model` are not read for the principles task.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let decision = settings.get::<DecisionSettings>();
    Some(match id {
        "decision.enabled" => decision.enabled.to_string(),
        "decision.backend" => decision.backend.clone(),
        "decision.model" => decision.model.clone(),
        "decision.thinking" => decision.thinking.clone(),
        "decision.classifyInstructions" => decision.classify_instructions.clone(),
        "decision.rateInstructions" => decision.rate_instructions.clone(),
        "decision.principlesInstructions" => decision.principles_instructions.clone(),
        "decision.askSince" => decision.ask_since.clone(),
        "decision.askPerPass" => decision.ask_per_pass.to_string(),
        "decision.askUtcOffsetHours" => decision.ask_utc_offset_hours.to_string(),
        "decision.askTextChars" => decision.ask_text_chars.to_string(),
        "decision.repeatInstructions" => decision.repeat_instructions.clone(),
        "decision.repeatRaiseAt" => decision.repeat_raise_at.to_string(),
        "decision.askOutcomeInstructions" => decision.ask_outcome_instructions.clone(),
        "decision.askReasonInstructions" => decision.ask_reason_instructions.clone(),
        "decision.askFragments" => decision.ask_fragments.to_string(),
        "decision.askReasonOptions" => decision.ask_reason_options.to_string(),
        "decision.preReply" => decision.pre_reply.to_string(),
        "decision.preReplyTimeoutSecs" => decision.pre_reply_timeout_secs.to_string(),
        "decision.principlesBackend" => decision.principles_backend.clone(),
        "decision.principlesModel" => decision.principles_model.clone(),
        _ => return None,
    })
}
