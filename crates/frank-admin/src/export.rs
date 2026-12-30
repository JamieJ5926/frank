//! `frank --export`: writes a session file as pi's standalone HTML viewer. No agent starts and no
//! model row is read.

use std::path::Path;

use frank_config::app as config;
use frank_session::export_html;

/// Writes `input` to `output` (or the `exportHtmlName` default in the working directory) and prints
/// `Exported to: <path>`. Returns the process exit code.
pub fn run(input: &Path, output: Option<&Path>) -> i32 {
    let result = config::load(frank_theme::chat_theme::reject_moved_keys)
        .and_then(|app| export_html::export_from_file(input, output, &app.export_html_name));
    match result {
        Ok(path) => {
            println!("Exported to: {}", path.display());
            0
        }
        Err(error) => {
            eprintln!("frank: {error:#}");
            1
        }
    }
}
