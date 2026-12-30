//! `frank mcp login <name>`: the OAuth sign-in of one `url` MCP server, stored under
//! `<agent_dir>/oauth`, and `frank mcp logout <name>`, which removes it.

use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow};
use frank_config::app::McpConfig;
use frank_mcp::mcp::config::{self, PluginMcp};
use frank_mcp::mcp::oauth;

pub struct LoginSetup<'a> {
    pub agent_dir: &'a Path,
    pub project_config: Option<&'a Path>,
    pub mcp: &'a McpConfig,
    pub callback_connection: Duration,
    pub plugins: &'a [PluginMcp],
}

pub trait SignInPage: Sync {
    fn url_notice(&self, url: &str) -> String;
    fn open_in_browser(&self, url: &str) -> Option<String>;
}

/// Runs one login for `server`: prints the authorize URL, opens the browser unless the caller
/// asked for the URL alone, and stores the grant the callback brings back.
pub async fn run(
    server: &str,
    open_browser: bool,
    setup: &LoginSetup<'_>,
    page: &dyn SignInPage,
) -> Result<()> {
    let (warnings, text) = text(server, open_browser, setup, page, &mut |url: &str| {
        println!("{}", page.url_notice(url));
    })
    .await;
    for warning in &warnings {
        eprintln!("{warning}");
    }
    print!("{}", text?);
    Ok(())
}

/// The `frank mcp login` result line, and the warnings written to stderr before it. `on_url`
/// receives the authorize URL while the flow waits for the browser.
pub async fn text(
    server: &str,
    open_browser: bool,
    setup: &LoginSetup<'_>,
    page: &dyn SignInPage,
    on_url: &mut (dyn FnMut(&str) + Send),
) -> (Vec<String>, Result<String>) {
    let loaded = config::load(setup.agent_dir, setup.project_config, setup.plugins, setup.mcp);
    let Some(entry) = loaded.servers.iter().find(|entry| entry.name == server) else {
        return (
            Vec::new(),
            Err(anyhow!(
                "no MCP server named {server:?} in {}",
                setup.agent_dir.join(&setup.mcp.config_file).display()
            )),
        );
    };
    let mut warnings = Vec::new();
    let outcome = oauth::login(
        setup.agent_dir,
        server,
        &entry.config,
        setup.mcp,
        setup.callback_connection,
        &mut |url: &str| {
            on_url(url);
            if open_browser {
                warnings.extend(page.open_in_browser(url));
            }
        },
    )
    .await;
    let login = match outcome {
        Ok(login) => login,
        Err(error) => return (warnings, Err(anyhow!("{error}"))),
    };
    let report = format!(
        "frank: logged in MCP server {server}; store {} (mode 0600)\n",
        login.store_path.display()
    );
    (warnings, Ok(report))
}

/// Removes `server`'s stored grant. A server with no grant is an error naming the path, so a
/// mistyped name does not look like a sign-out.
pub fn logout(server: &str, agent_dir: &Path) -> Result<()> {
    let path = oauth::token_path(agent_dir, server);
    fs::remove_file(&path).map_err(|error| {
        anyhow!(
            "no stored MCP grant for {server:?} at {}: {error}",
            path.display()
        )
    })?;
    println!("frank: signed out MCP server {server}");
    Ok(())
}
