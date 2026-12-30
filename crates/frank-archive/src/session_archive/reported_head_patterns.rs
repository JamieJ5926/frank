pub(super) static REPORTED_FULL_HEAD_LINE: std::sync::LazyLock<Result<regex::Regex, regex::Error>> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(?m)^\s*Reviewed head:\s*([0-9a-fA-F]{40})\s*$"));
pub(super) static REPORTED_HEAD_LINE: std::sync::LazyLock<Result<regex::Regex, regex::Error>> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?m)^\s*Reviewed(?: head)?:?\s*([0-9a-fA-F]{7,40})\b(?:[^.]|$)")
    });
pub(super) static REPORTED_CLAIM_LINE: std::sync::LazyLock<Result<regex::Regex, regex::Error>> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?m)^\s*claim\s+([0-9a-fA-F]{7,40})\s+in build\b")
    });
pub(super) static REPORTED_DIFF_LINE: std::sync::LazyLock<Result<regex::Regex, regex::Error>> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)reviewed\b[^0-9a-f\n]{0,25}git diff\s+(?:[0-9a-f]{7,40}\s+|[0-9a-f]{7,40}\.\.)([0-9a-f]{7,40})",
        )
    });
