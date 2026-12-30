//! `frank kb add`, `frank kb search` and `frank kb map`: the knowledge base entries under `kb.dir`, and
//! the research map at `kb.map`. The entry format, staleness and the index live in `frank_memory::kb`;
//! this loads the setup and prints.
//! Search reads the sessions archive (`session_archive::archive_path`), where the entries and `docs/` are indexed.
//! Map reads only the map file and builds no index.

use std::path::PathBuf;
use std::process::ExitCode;

use frank_archive::session_archive;
use frank_memory::kb::{self, AddInput, KbLocation};
use frank_runtime::runtime::setup::Setup;
use frank_settings::session_search::SessionSearchSettings;

use super::exit_code;
use crate::args::KbCmd;

pub(crate) fn run(cmd: &KbCmd, trust_override: Option<bool>) -> ExitCode {
    exit_code(match cmd {
        KbCmd::Add(args) => add(
            AddInput {
                topic: args.topic.clone().unwrap_or_default(),
                claim: args.claim.clone().unwrap_or_default(),
                sources: args.source.clone(),
                source_version: args.source_version.clone(),
                source_probe: args.source_probe.clone(),
                confidence: args.confidence.clone(),
                recheck_by: args.recheck_by.clone(),
                supersedes: args.supersedes.clone(),
                tags: args.tag.clone(),
                author: args.author.clone().unwrap_or_default(),
                evidence: args.evidence.clone().unwrap_or_default(),
            },
            trust_override,
        ),
        KbCmd::Search { words, limit } => search(&words.join(" "), *limit, trust_override),
        KbCmd::Map { words } => map(words, trust_override),
    })
}

fn add(input: AddInput, trust_override: Option<bool>) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let archive = archive_path(&setup)?;
    let entry = kb::add(input, &location(&setup)?, &archive, now_ms)?;
    println!("{}", entry.path.display());
    Ok(())
}

fn search(query: &str, limit: usize, trust_override: Option<bool>) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let archive = archive_path(&setup)?;
    let found = kb::search(query, limit, &location(&setup)?, &archive, now_ms)?;
    println!("{}", kb::render(&found));
    Ok(())
}

fn map(words: &[String], trust_override: Option<bool>) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    println!("{}", kb::map(words, &location(&setup)?)?);
    Ok(())
}

fn location(setup: &Setup) -> anyhow::Result<KbLocation> {
    KbLocation::from_settings(&setup.loaded.settings, &setup.cwd, &setup.agent_dir)
}

fn archive_path(setup: &Setup) -> anyhow::Result<PathBuf> {
    let settings = setup.loaded.settings.get::<SessionSearchSettings>();
    session_archive::archive_path(&setup.agent_dir, settings.archive_path.as_deref())
}
