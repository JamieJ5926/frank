//! Reads the look's task keys into the token format the task card draws with.

use frank_fmt::token_format::TokenFormat;

use super::Look;

/// The task card's token format. The task card has no whole-million step, so its decimal band runs
/// to `u64::MAX`.
pub fn task_token_format(look: &Look) -> TokenFormat<'_> {
    TokenFormat {
        plain_below: look.task_tokens_plain_below,
        kilo_decimal_below: look.task_tokens_decimal_below,
        kilo_whole_below: look.task_tokens_whole_below,
        mega_decimal_below: u64::MAX,
        giga: None,
        decimal_places: 1,
        kilo_suffix: &look.task_kilo_suffix,
        mega_suffix: &look.task_mega_suffix,
    }
}
