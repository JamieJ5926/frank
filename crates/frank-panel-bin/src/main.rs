//! The `frank-panel` binary: prints its build identity, or serves the side panel from the daemon
//! feed. Its build identity is frank-build-stamp's, the one `frank` and `frank-daemon` print.

use std::process::ExitCode;

use frank_build_stamp::BUILD_ID;

const USAGE: &str = "usage: frank-panel [--version | sign-in]";

/// Makes a one-time sign-in code for a phone and prints it with how long it works and the page's
/// address on this Mac.
fn sign_in() -> ExitCode {
    let code = match frank_panel::portal::sign_in::new_code() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("frank-panel: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let (minutes, listen) = match frank_panel::settings::agent_dir()
        .and_then(|dir| frank_panel::settings::load(&dir))
    {
        Ok(settings) => (settings.panel.sign_in_minutes, settings.panel.listen),
        Err(error) => {
            eprintln!("frank-panel: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    println!("Sign-in code: {code}");
    println!("Type it on your phone within {minutes} minutes.");
    println!("The page is at http://{listen}/");
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--version") if args.next().is_none() => {
            println!("frank-panel {} ({})", BUILD_ID.version, BUILD_ID.sha);
            ExitCode::SUCCESS
        }
        Some("sign-in") if args.next().is_none() => sign_in(),
        Some("--help" | "-h") if args.next().is_none() => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        None => {
            frank_rpc::daemon::install_build_id(BUILD_ID);
            match frank_panel::run() {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("frank-panel: {error:#}");
                    ExitCode::FAILURE
                }
            }
        }
        Some(_) => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
