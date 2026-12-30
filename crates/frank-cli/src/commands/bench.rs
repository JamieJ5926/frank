use std::process::ExitCode;

use super::exit_code;
use crate::bench_args::BenchArgs;

pub(crate) fn run(bench: &BenchArgs, trust_override: Option<bool>) -> ExitCode {
    exit_code(crate::bench::run(&bench.request(), trust_override))
}
