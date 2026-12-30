//! The lane seam. The lane tools read these from the run's services; the runtime implements the
//! trait on its services type.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use frank_session::session::store::SessionManager;
use frank_tools::bash::ShellPolicy;
use frank_tools::device::Devices;
use frank_tools::jobs::Jobs;

use crate::answers::AnswerInbox;
use crate::msg::Mount;
use crate::tools::ask::AskRequest;
use crate::tools::task::Subagents;
use crate::tools::yield_tool::{LastAssistantText, OutputSchema, ReportCheck, YieldLimits};

pub type AskSender = tokio::sync::mpsc::UnboundedSender<AskRequest>;

pub trait LaneHost {
    fn subagents(&self) -> Option<Rc<Subagents>>;
    fn msg(&self) -> Option<&Mount>;
    fn ask(&self) -> Option<&AskSender>;
    fn answers(&self) -> &Arc<AnswerInbox>;
    fn board(&self) -> Option<&frank_lanes::board::Mount>;
    fn session(&self) -> Option<&Rc<RefCell<SessionManager>>>;
    fn jobs(&self) -> &Arc<Jobs>;
    fn devices(&self) -> &Rc<Devices>;
    fn output(&self) -> Option<&OutputSchema>;
    fn last_assistant(&self) -> &LastAssistantText;
    fn yield_limits(&self) -> YieldLimits;
    fn report_check(&self) -> Option<ReportCheck>;
    fn result_openers(&self) -> &[String];
    /// The agent-directory env name removed from a shell the tool starts.
    fn agent_dir_env(&self) -> &str;
    /// The lane's shell policy: the env and names its shells run with, `None` outside a lane.
    fn shell(&self) -> Option<&Rc<ShellPolicy>>;
}
