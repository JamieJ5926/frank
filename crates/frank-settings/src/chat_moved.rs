use super::*;

pub(super) fn tui_mode_name(mode: TuiMode) -> &'static str {
    match mode {
        TuiMode::Fullscreen => "fullscreen",
        TuiMode::Regular => "regular",
    }
}

pub(super) fn segment_name(segment: FooterSegment) -> &'static str {
    match segment {
        FooterSegment::Spinner => "spinner",
        FooterSegment::Daemon => "daemon",
        FooterSegment::Elapsed => "elapsed",
        FooterSegment::Model => "model",
        FooterSegment::Profile => "profile",
        FooterSegment::Child => "child",
        FooterSegment::Vim => "vim",
        FooterSegment::Plan => "plan",
        FooterSegment::Loop => "loop",
        FooterSegment::Goal => "goal",
        FooterSegment::Activity => "activity",
        FooterSegment::Context => "context",
        FooterSegment::Cost => "cost",
        FooterSegment::Ttft => "ttft",
        FooterSegment::PrefillRate => "prefillRate",
        FooterSegment::DecodeRate => "decodeRate",
        FooterSegment::TotalRate => "totalRate",
        FooterSegment::Git => "git",
        FooterSegment::Session => "session",
        FooterSegment::Tokens => "tokens",
        FooterSegment::Usage => "usage",
        FooterSegment::Lanes => "lanes",
        FooterSegment::Landing => "landing",
        FooterSegment::Build => "build",
        FooterSegment::Clock => "clock",
        FooterSegment::Delegation => "delegation",
        FooterSegment::Orchestrate => "orchestrate",
        FooterSegment::Pool => "pool",
        FooterSegment::Tabs => "tabs",
    }
}
