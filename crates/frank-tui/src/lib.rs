//! L4 terminal UI: rendering and keys only; data arrives as UI events, commands go out.

// The tsp_chat example's JSON; the unit-test target links the dev-dependency but does not use it.

pub mod autocomplete;
pub mod charts;
pub mod color;
pub mod fuzzy;
pub mod fx;
pub mod image_cap;
pub mod keybindings;
pub mod keys;
pub mod kill_ring;
pub mod kitty_image;
pub mod markdown;
#[allow(clippy::all)]
pub mod mermaid;
pub mod osc;
pub mod paste;
pub mod scroll;
pub mod sink;
pub mod stream_buffer;
pub mod table;
pub mod terminal;
pub mod tree_list;
pub mod tsp;
pub mod tsp_flow;
pub mod undo_stack;
pub mod utils;
pub mod word_navigation;
pub mod wordmark;

pub use autocomplete::{
    ArgumentCompletions, AutocompleteItem, AutocompleteProvider, AutocompleteSuggestions,
    CombinedAutocompleteProvider, CommandSpec, CompletionResult, SlashCommand, SuggestionOptions,
    is_autocomplete_separator,
};
pub use fuzzy::{FuzzyMatch, fuzzy_filter, fuzzy_match};
pub use keybindings::{
    KeybindingDefinition, KeybindingsConfig, KeybindingsManager, get_keybindings, key_text,
    set_keybindings, tui_keybindings,
};
pub use keys::{
    KeyEventType, KeyId, ParsedKittySequence, ParsedModifyOtherKeysSequence,
    decode_kitty_printable, decode_printable_key, is_key_release, is_key_repeat,
    is_kitty_protocol_active, matches_key, parse_key, set_kitty_protocol_active,
};
pub use kill_ring::{KillPush, KillRing};
pub use paste::{Pastes, clean, clean_line};
pub use tree_list::{
    FilterMode, Rgb, ToolCall, TreeAction, TreeColours, TreeEntry, TreeEntryKind, TreeList,
    TreeStyle,
};
pub use undo_stack::UndoStack;
pub use utils::{
    PUNCTUATION_CHARS, TAB_WIDTH, extract_ansi_code, is_cjk_break_char, is_whitespace_char,
    normalize_terminal_output, strip_terminal_sequences, truncate_plain, truncate_to_width,
    visible_width, wrap_text_with_ansi,
};
pub use word_navigation::{
    AtomicSegmentFn, WordNavigation, WordSegment, WordSegmenterFn, find_word_backward,
    find_word_forward, word_segments,
};
