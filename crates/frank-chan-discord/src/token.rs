//! The bot token, read from the account's credential argv on each call. Never stored or printed.

use anyhow::{Context, Result, bail};

/// Runs the credential argv (first word the program, the rest its arguments, no shell). It must
/// exit 0; its trimmed stdout is the token. The token is never in an error message.
pub(crate) async fn read(argv: &[String]) -> Result<String> {
    let Some((program, args)) = argv.split_first() else {
        bail!("discord credential command is empty");
    };
    let output = tokio::process::Command::new(program)
        .args(args)
        .output()
        .await
        .context("running the discord credential command")?;
    if !output.status.success() {
        bail!("discord credential command failed: {}", output.status);
    }
    let token = String::from_utf8(output.stdout)
        .context("discord credential command printed non-UTF-8 output")?;
    let token = token.trim();
    if token.is_empty() {
        bail!("discord credential command printed no token");
    }
    Ok(token.to_owned())
}

pub(crate) fn redact(text: &str, token: &str) -> String {
    text.replace(token, "[redacted]")
}
