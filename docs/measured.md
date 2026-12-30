# Measured numbers

Each row was measured on one Mac and names the version it was measured on. Rows marked 0.1.245 (`38ffdf77`) were measured on a copy of the scripted pair of that version, built by `tools/probe/scripted_pair.sh` (`--profile dist --features frank-cli/scripted`), with its `frank-print` beside `frank`: a print run without that sibling reads about 45 MiB instead of 36 MiB. Those rows come from the second of two same-day sessions that measured both versions; the timing, lane and daemon readings of those sessions are not used, because the laptop was busy. Rows marked 0.1.228 (`e31a4be1`) keep their earlier readings. These are not claims about other machines or other loads.

## Measured on 0.1.245 (`38ffdf77`)

| Measure | Result | Command | Date |
|---|---|---|---|
| One scripted `frank -p` turn, peak resident memory | 36.4 MiB, `print_peak_rss_mib`, the median of 15 invocation estimates, covering 75 runs | `bash tests/bench/measure.sh <pair>/frank --runs 5`, 15 times, with `<pair>` the scripted pair folder `$LAND_STATE/scripted/<sha>` (default `/tmp/frank-land/scripted/<sha>`), `frank-print` beside it | 2026-12-30 |
| Test build size, the scripted pair (dist profile) | 114.7 MB, `binary_size_mb` | `bash tests/bench/run.sh t0 --binary <pair>/frank --compare --profile dist-scripted` | 2026-12-30 |
| Installed program size, the binary an install gives you | 114.7 MB, 114691136 bytes | `wc -c < "$(command -v frank)"`, divided by 1000000 | 2026-12-30 |

## Measured on 0.1.228 (`e31a4be1`)

| Measure | Result | Command | Date |
|---|---|---|---|
| `frank --version` wall time | 0.0064 s, `version_wall_s`, the fastest of 50 runs (median 0.0073 s) | `FRANK_BENCH_CMD=--version bash tests/bench/measure.sh ./target/release/frank --runs 5`, 10 times | 2026-12-30 |
| One scripted `frank -p` turn, wall time | 0.145 s (median 0.151 s, fastest of 75 runs) | `bash tests/bench/measure.sh ./target/release/frank --runs 5`, 15 times | 2026-12-30 |
| One scripted `frank -p` turn, CPU time | 0.14 s (median 0.14 s, fastest of 75 runs) | same as above | 2026-12-30 |
| Resident memory per running idle lane | 0.76 MiB, 3 runs | `python3 tests/bench/lane-rss.py --bin-dir head:./target/release --daemon-cwd "$PWD" --lanes 1,10,50 --runs 3 --summary` (binaries built with `--features frank-cli/scripted`) | 2026-12-30 |
| Daemon CPU with 50 running idle lanes | 0.40 percent of one core, in total | same as above | 2026-12-30 |

The laptop was 22 to 100 percent busy during the runs, measuring included. Wall and CPU times are the fastest run and peak memory is the median, as `tests/bench/run.sh` reports them.

The bench scripts the commands name are in `tests/bench/` in this repository: `run.sh`, `measure.sh`, `prompt-tokens.py`, `baseline.tsv` and `lane-rss.py`. Each figure is a single-machine measurement.

Terminal-Bench scores and cost per solved task are not measured yet.
