//! Autocomplete demo: suggestions plus the applied line.
//!
//! Run from a fixture directory. Each argv entry is one probe: the demo
//! prints the suggestion prefix, every item, then the line `apply_completion`
//! produces for the first item of each kind (slash, file, quoted).
//!
//! ```sh
//! autocomplete_demo /he /model\ g @REA "./do" ~/
//! ```

#![allow(unused_crate_dependencies)]

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use frank_tui::{
    AutocompleteItem, AutocompleteProvider, CombinedAutocompleteProvider, CommandSpec,
    SlashCommand, SuggestionOptions, is_autocomplete_separator,
};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};
fn provider(fd_path: Option<String>) -> CombinedAutocompleteProvider {
    let commands = vec![
        CommandSpec::Command(SlashCommand {
            name: "help".to_string(),
            description: Some("Show help".to_string()),
            argument_hint: None,
            get_argument_completions: None,
        }),
        CommandSpec::Command(SlashCommand {
            name: "model".to_string(),
            description: Some("Select the active model".to_string()),
            argument_hint: Some("name".to_string()),
            get_argument_completions: Some(Arc::new(|prefix: &str| {
                ["sonnet", "opus", "gpt"]
                    .into_iter()
                    .filter(|name| name.starts_with(prefix))
                    .map(|name| AutocompleteItem {
                        value: name.to_string(),
                        label: name.to_string(),
                        description: None,
                        hint: None,
                        directory: false,
                    })
                    .collect::<Vec<_>>()
                    .into()
            })),
        }),
        CommandSpec::Item(AutocompleteItem {
            value: "review".to_string(),
            label: "review".to_string(),
            description: Some("Legacy command item".to_string()),
            hint: None,
            directory: false,
        }),
    ];
    CombinedAutocompleteProvider::new(
        commands,
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .to_string_lossy()
            .into_owned(),
        fd_path,
    )
}

fn main() {
    let _punct = '，'.general_category() == GeneralCategory::OtherPunctuation;
    let fd_path = std::env::var("FD_PATH")
        .ok()
        .filter(|path| !path.is_empty());
    let provider = provider(fd_path);
    println!(
        "separator check: space={} CJK={}",
        is_autocomplete_separator(' '),
        is_autocomplete_separator('，')
    );
    let mut probes: Vec<String> = std::env::args().skip(1).collect();
    if probes.is_empty() {
        probes = vec!["/he".to_string()];
    }
    for probe in probes {
        // Natural keystroke semantics: Tab (force) only for paths. Slash
        // commands and `@` triggers use force=false, as pi's editor does.
        let force = !probe.starts_with('/') && !probe.contains('@');
        let options = SuggestionOptions {
            cancel: Arc::new(AtomicBool::new(false)),
            force,
        };
        println!("probe: {probe}");
        let Some(suggestions) =
            provider.get_suggestions(std::slice::from_ref(&probe), 0, probe.len(), &options)
        else {
            println!("  no suggestions");
            continue;
        };
        println!("  prefix: {}", suggestions.prefix);
        for item in &suggestions.items {
            let description = item.description.as_deref().unwrap_or("-");
            println!("  - {} | {} | {description}", item.value, item.label);
        }
        if let Some(first) = suggestions.items.first() {
            let applied = provider.apply_completion(
                std::slice::from_ref(&probe),
                0,
                probe.len(),
                first,
                &suggestions.prefix,
            );
            println!("  applied: {}", applied.lines[0]);
        }
    }
}
