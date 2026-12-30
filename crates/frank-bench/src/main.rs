#![allow(unused_crate_dependencies)]

use anyhow::Result;
use clap::Parser;
use frank_bench::config::Options;
use frank_bench::run;

fn main() -> Result<()> {
    let opts = Options::parse();
    let rows = run::run(&opts)?;
    if opts.probe {
        return Ok(());
    }
    print!("{}", run::render(&rows));
    let failed = run::failures(&rows);
    anyhow::ensure!(failed == 0, "{failed} agent turns failed");
    Ok(())
}
