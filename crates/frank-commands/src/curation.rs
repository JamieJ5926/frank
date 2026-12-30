//! `frank curation` and `frank curation find`: the curated environment for one source tree, and
//! the search-before-build verdict for one artifact. Lifted from
//! `crates/frank_curation/src/lib.rs` and `crates/frank_find_not_invent/src/lib.rs` in
//! earlier Frank (b134a9536); neither donor shipped a tree printer, so `tree` and `Refusal::message`
//! are fresh, and the donor's JSON-printing binary becomes the `find` report. Every input the donors
//! fixed as a constant arrives from settings here, and the workspace names come from `app.toml`.

use frank_settings::curation::CurationSettings;
use frank_settings::update::UpdateSettings;
use std::path::PathBuf;

use anyhow::{Result, bail};

use frank_memory::curation::find::ArtifactClass;
use frank_memory::curation::registry::Layout;
use frank_memory::curation::{self, CurationOptions, CurationRequest};
use frank_runtime::runtime::setup::Setup;

/// Flags of `frank curation`.
pub struct PlanArgs {
    pub path: PathBuf,
    pub system: Option<String>,
    pub role: Option<String>,
    pub subrole: Option<String>,
    pub shared: Vec<String>,
}

/// Flags of `frank curation find`.
pub struct FindArgs {
    pub path: PathBuf,
    pub name: String,
    pub intent: String,
    pub class: String,
    pub reinvent: bool,
    pub json: bool,
}

/// Prints the curated tree for `args.path`, then fails when the plan recorded a refusal, so the
/// command exits 1 with the reasons on stderr.
pub fn plan(args: &PlanArgs, trust_override: Option<bool>) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let settings = &setup.loaded.settings;
    let layout = Layout {
        profiles_dir: settings.get::<CurationSettings>().profiles_dir.clone(),
        skills_dir: setup.app.skills.dir_name.clone(),
        mcp_file: setup.app.mcp.config_file.clone(),
    };
    let (system_shared, role_shared, subrole_shared) = shared_for(args);
    let request = CurationRequest {
        system: args.system.clone(),
        role: args.role.clone(),
        subrole: args.subrole.clone(),
        system_shared,
        role_shared,
        subrole_shared,
    };
    let plan = curation::curate(
        &args.path,
        &CurationOptions {
            layout: &layout,
            toolchain_order: &settings.get::<CurationSettings>().toolchain_order,
        },
        &request,
    );
    print!("{}", curation::tree(&plan));
    if plan.is_verified() {
        return Ok(());
    }
    let messages = plan
        .refusals
        .iter()
        .map(curation::Refusal::message)
        .collect::<Vec<_>>();
    bail!("{}", messages.join("; "))
}

/// One `--shared` list lands on whichever layer the caller named most specifically. `tree` prints
/// every layer's entries on one `shared:` line, so the placement changes no output.
fn shared_for(args: &PlanArgs) -> (Vec<String>, Vec<String>, Vec<String>) {
    if args.subrole.is_some() {
        (Vec::new(), Vec::new(), args.shared.clone())
    } else if args.role.is_some() {
        (Vec::new(), args.shared.clone(), Vec::new())
    } else {
        (args.shared.clone(), Vec::new(), Vec::new())
    }
}

/// Prints the verdict and the citations of one search.
pub fn find(args: &FindArgs, trust_override: Option<bool>) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let settings = &setup.loaded.settings;
    let accepted = [
        ArtifactClass::CodeReuse,
        ArtifactClass::Pattern,
        ArtifactClass::Data,
        ArtifactClass::Instruction,
        ArtifactClass::Research,
        ArtifactClass::Harness,
    ]
    .map(ArtifactClass::as_str)
    .join(", ");
    let Some(class) = ArtifactClass::from_name(&args.class) else {
        bail!(
            "unknown artifact class '{}'; expected one of {accepted}",
            args.class
        );
    };
    let request = curation::find::SearchRequest {
        class,
        name: &args.name,
        intent: &args.intent,
        cap: settings.get::<CurationSettings>().find_cap,
        skip_dirs: &settings.get::<CurationSettings>().skip_dirs,
        reinvent: args.reinvent,
    };
    let update = settings.get::<UpdateSettings>();
    let report = curation::find::search(
        &args.path,
        format!("{}/{}", update.remote, update.branch),
        &setup.agent_dir,
        settings.get::<CurationSettings>(),
        &request,
    )?;
    if args.json {
        println!("{}", curation::report::render_json(&report)?);
    } else {
        print!("{}", curation::report::render_human(&report));
    }
    Ok(())
}
