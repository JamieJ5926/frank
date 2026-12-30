//! Token counts as the upstream TypeScript `formatTokens` writes them. The caller passes the thresholds and suffixes,
//! so the theme owns the words and the bands.

/// The bands of a count and how each prints. A threshold of `u64::MAX` is never reached below it.
#[derive(Clone, Copy)]
pub struct TokenFormat<'a> {
    pub plain_below: u64,
    pub kilo_decimal_below: u64,
    pub kilo_whole_below: u64,
    pub mega_decimal_below: u64,
    /// The gigas band: from this count up the count prints with `decimal_places` places of gigas and
    /// this suffix, instead of whole millions. `None` leaves whole millions as the last band.
    pub giga: Option<(u64, &'a str)>,
    pub decimal_places: usize,
    pub kilo_suffix: &'a str,
    pub mega_suffix: &'a str,
}

pub fn format_tokens(n: u64, format: &TokenFormat<'_>) -> String {
    let places = format.decimal_places;
    if n < format.plain_below {
        n.to_string()
    } else if n < format.kilo_decimal_below {
        format!("{:.*}{}", places, n as f64 / 1e3, format.kilo_suffix)
    } else if n < format.kilo_whole_below {
        format!("{}{}", (n as f64 / 1e3).round() as u64, format.kilo_suffix)
    } else if n < format.mega_decimal_below {
        format!("{:.*}{}", places, n as f64 / 1e6, format.mega_suffix)
    } else if let Some((_, suffix)) = format.giga.filter(|(below, _)| n >= *below) {
        format!("{:.*}{}", places, n as f64 / 1e9, suffix)
    } else {
        format!("{}{}", (n as f64 / 1e6).round() as u64, format.mega_suffix)
    }
}
