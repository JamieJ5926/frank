use anyhow::{Context, Result};

pub struct Tokens {
    pub app: String,
    pub bot: String,
}

/// Picks the app-level (`xapp-`) and bot (`xoxb-`) tokens from the credential argv's stdout.
pub fn pick(credential_stdout: &str) -> Result<Tokens> {
    let mut app = None;
    let mut bot = None;
    for line in credential_stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        if line.starts_with("xapp-") {
            app = Some(line.to_owned());
        } else if line.starts_with("xoxb-") {
            bot = Some(line.to_owned());
        }
    }
    Ok(Tokens {
        app: app.context("credential stdout has no xapp- app token line")?,
        bot: bot.context("credential stdout has no xoxb- bot token line")?,
    })
}
