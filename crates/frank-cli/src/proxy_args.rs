// Source: cd5a1377ec8:crates/frank-cli/src/proxy_args.rs
/// `frank proxy`. Address, upstream, advertised models, and the in-flight cap come from settings.
/// A flag for any of those would be a second way to set the same key.
#[derive(Debug, clap::Args)]
pub struct ProxyArgs {
    /// Print the running proxy's recent calls as a table and exit. Starts no proxy.
    #[arg(long)]
    pub rows: bool,
}
