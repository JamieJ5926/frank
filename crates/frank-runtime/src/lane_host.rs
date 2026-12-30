//! The services a run hands its lane tools: the `LaneHost` seam, answered from stored fields.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use frank_loader::playbook::PlaybookFile;
use frank_loader::rules::RuleFile;
use frank_loader::skills::Skill;
use frank_session::session::store::SessionManager;
use frank_session::session::todo::TodoList;
use frank_tools::bash::ShellPolicy;
use frank_tools::conflict::Conflicts;
use frank_tools::device::Devices;
use frank_tools::jobs::Jobs;
use frank_tools_lanes::answers::AnswerInbox;
use frank_tools_lanes::host::{AskSender, LaneHost};
use frank_tools_lanes::msg;
use frank_tools_lanes::tools::task::Subagents;
use frank_tools_lanes::tools::yield_tool::{LastAssistantText, OutputSchema, ReportCheck, YieldLimits};

/// The services a tool host carries before a run's definitions are built: the old flat host's
/// fields. `Setup::definitions` adds the per-run values and builds `RunServices` from both.
#[derive(Default)]
pub struct SessionServices {
    pub(crate) msg: Option<msg::Mount>,
    pub(crate) ask: Option<AskSender>,
    pub(crate) answers: Arc<AnswerInbox>,
    pub(crate) board: Option<frank_lanes::board::Mount>,
    pub(crate) session: Option<Rc<RefCell<SessionManager>>>,
    pub(crate) devices: Rc<Devices>,
    pub(crate) todo: TodoList,
    pub(crate) conflicts: Arc<Conflicts>,
    pub(crate) shell: Option<Rc<ShellPolicy>>,
    pub(crate) write_limit: frank_sandbox::WriteLimit,
    pub(crate) released: frank_sandbox::Released,
}

pub struct RunServices {
    pub(crate) subagents: Option<Rc<Subagents>>,
    pub(crate) skills: Arc<[Skill]>,
    pub(crate) playbooks: Arc<[PlaybookFile]>,
    pub(crate) rules: Arc<[RuleFile]>,
    pub(crate) agent_dir_env: String,
    pub(crate) msg: Option<msg::Mount>,
    pub(crate) ask: Option<AskSender>,
    pub(crate) answers: Arc<AnswerInbox>,
    pub(crate) board: Option<frank_lanes::board::Mount>,
    pub(crate) session: Option<Rc<RefCell<SessionManager>>>,
    pub(crate) jobs: Arc<Jobs>,
    pub(crate) devices: Rc<Devices>,
    pub(crate) output: Option<OutputSchema>,
    pub(crate) last_assistant: LastAssistantText,
    pub(crate) yield_limits: YieldLimits,
    pub(crate) report_check: Option<ReportCheck>,
    pub(crate) result_openers: Vec<String>,
    pub(crate) todo: TodoList,
    pub(crate) conflicts: Arc<Conflicts>,
    pub(crate) shell: Option<Rc<ShellPolicy>>,
}

impl LaneHost for RunServices {
    fn subagents(&self) -> Option<Rc<Subagents>> {
        self.subagents.clone()
    }

    fn msg(&self) -> Option<&msg::Mount> {
        self.msg.as_ref()
    }

    fn ask(&self) -> Option<&AskSender> {
        self.ask.as_ref()
    }

    fn answers(&self) -> &Arc<AnswerInbox> {
        &self.answers
    }

    fn board(&self) -> Option<&frank_lanes::board::Mount> {
        self.board.as_ref()
    }

    fn session(&self) -> Option<&Rc<RefCell<SessionManager>>> {
        self.session.as_ref()
    }

    fn jobs(&self) -> &Arc<Jobs> {
        &self.jobs
    }

    fn devices(&self) -> &Rc<Devices> {
        &self.devices
    }

    fn output(&self) -> Option<&OutputSchema> {
        self.output.as_ref()
    }

    fn last_assistant(&self) -> &LastAssistantText {
        &self.last_assistant
    }

    fn yield_limits(&self) -> YieldLimits {
        self.yield_limits
    }

    fn report_check(&self) -> Option<ReportCheck> {
        self.report_check.clone()
    }

    fn result_openers(&self) -> &[String] {
        &self.result_openers
    }

    fn agent_dir_env(&self) -> &str {
        &self.agent_dir_env
    }

    fn shell(&self) -> Option<&Rc<ShellPolicy>> {
        self.shell.as_ref()
    }
}
