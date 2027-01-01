# Performance checks

`scripts/perf.sh` times a small set of commands for two builds of `spectra`, and
[perf-report](https://github.com/tinkworks/perf-report) says which differences are real.

| Metric | Command |
| --- | --- |
| `load, daemon` | `spectra load`, answered by the daemon |
| `load, no daemon, -sample 0` | `spectra load --no-daemon -sample 0` |
| `snapshot` | `spectra snapshot` |
| `process` | `spectra process`, the process table |

It takes 12 rounds. In each, `hyperfine -N` runs the set once for each build, and chance decides
which build goes first. Each build has its own daemon and home folder, so yours is neither asked nor
changed. The script fails when:

- a metric is SLOWER and by more than its limit in `scripts/perf-limits.json`, 25% for all four. A
  smaller real slowdown is printed and passes;
- `spectra load` through the change's daemon takes over 100 ms (median), whatever main takes
  ([#1363](https://github.com/tinkworks/spectra/issues/1363));
- a daemon stopped during the runs: `spectra load` would then measure by itself and not say so.

## In CI

- **`perf`** (Linux, `ci.yml`): on a pull request that changes what the binary is built from, it
  builds main and the change on one runner and compares them. The report is in the job's summary and
  hyperfine's files are in the `perf` artifact. It is not a required check: when a slowdown is the
  price of a fix, say so in the pull request.
- **A step of `test`** (macOS): `scripts/perf.sh --ceiling target/ci/spectra` checks only the 100 ms.
  The slowdown of #1363 was in macOS code, so `perf` could not have seen it. Comparing two release
  builds there would take too much of the one macOS job.

A new command goes in `scripts/perf.sh` and gets a limit. Main's binary runs it too, so it must already
work there. `scripts/test-perf.sh` tests the script with fake tools.

## Run it

```bash
cargo install --locked hyperfine
cargo +1.100.1 install --locked --git https://github.com/tinkworks/perf-report
scripts/perf.sh ../main/target/release/spectra target/release/spectra
```

Build both with `cargo build --release --bin spectra` first, and nothing else meanwhile.

## First numbers

Measured on 2026-12-26 at 13:27 UTC on a cloud VM (4 cores of an Intel Xeon at 2.10 GHz, 15 GB, Ubuntu
24.04), load average about 2, with hyperfine 2.0.0 and perf-report `e89a1f53`. Both sides are the same
release build of `f9da7d8a`, so every difference is noise. Medians of 12 runs, from the second of two runs
of `scripts/perf.sh spectra spectra`:

| Metric | Main | "Change" | Difference, 95% interval |
| --- | --: | --: | --- |
| `load, daemon` | 9.2 ms | 9.5 ms | +1.7% (-9.2% to +9.1%) |
| `load, no daemon, -sample 0` | 7.8 ms | 6.8 ms | -11.0% (-18.9% to -0.03%) |
| `snapshot` | 917 ms | 923 ms | +0.6% (-2.8% to +6.4%) |
| `process` | 6.2 ms | 6.1 ms | -4.1% (-10.7% to +3.1%) |

perf-report called all four NO REAL DIFFERENCE in both runs. The largest difference it printed for
equal builds was 11%, which is why the limits are 25% and not 10%.
