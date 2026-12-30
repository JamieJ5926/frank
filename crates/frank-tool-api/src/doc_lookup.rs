//! The docs seam `docs://<path>` reads through. Frank's own docs pages are embedded in the binary and
//! installed as the prompt's doc source, so the page a read returns and the paths an error lists both
//! come from that table. `frank-runtime` implements this trait over that table (unit 9.14); the tools
//! crate reads a page through the trait and never names the prompt.

pub trait DocLookup {
    /// The text of the page `path` names, or `None` when no page has that path.
    fn page(&self, path: &str) -> Option<&str>;

    /// Every page path, for the error that names them when a read misses.
    fn paths(&self) -> Vec<&str>;
}
