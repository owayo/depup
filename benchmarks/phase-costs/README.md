# Local parsing, update, selection, and install plan benchmarks

[日本語](README.ja.md) · [Before](before.csv) · [After](after.csv) · [Allocation samples](allocations.csv)

## Method

On 2026-12-30 we built the original sources at `05c2d98` and the updated sources with `src` tree ID `22dcf68299c92139bcd5fd7d655038127927f4a3` (`git rev-parse HEAD:src`) on Windows x86_64 with Rust 1.100.1. Both builds used the same [phase_bench.rs](../../examples/phase_bench.rs), Cargo.lock, and release profile with LTO and one codegen unit.

```sh
mise exec -- cargo build --locked --release --example phase_bench
```

Save the two executables separately. We ran the original (A) and updated (B) binaries in the order A → B → B → A, then B → A → A → B. Each case checks its output, warms up twice, and records five samples per run. In the CSV files, `pass` numbers the runs of each binary and `ns_per_operation` divides elapsed time by the iterations in a sample. The table gives the median of 20 samples per binary in milliseconds. Ratios use the unrounded medians.

| Case | Count | Iterations | Before (ms) | After (ms) | Before ÷ after |
|---|---:|---:|---:|---:|---:|
| `mise-parse` | 10 | 10 | 0.05791 | 0.02090 | 2.77× |
| `mise-parse` | 100 | 10 | 4.36423 | 0.23948 | 18.22× |
| `mise-parse` | 500 | 1 | 97.47335 | 1.20605 | 80.82× |
| `gradle-update` | 1 | 10 | 2.79202 | 0.01012 | 275.89× |
| `gradle-update` | 100 | 10 | 2.96212 | 0.54795 | 5.41× |
| `judge-none` | 100 | 20 | 0.01210 | 0.01067 | 1.13× |
| `judge-major` | 100 | 20 | 0.27747 | 0.01056 | 26.29× |
| `judge-patch` | 100 | 20 | 0.27169 | 0.05782 | 4.70× |
| `judge-none` | 1000 | 20 | 0.11908 | 0.09567 | 1.24× |
| `judge-major` | 1000 | 20 | 2.92656 | 0.09280 | 31.54× |
| `judge-patch` | 1000 | 20 | 2.84134 | 0.56875 | 5.00× |
| `python-plan` | 5 | 1 | 49.63340 | 40.60245 | 1.22× |
| `python-plan` | 20 | 1 | 318.18975 | 163.76575 | 1.94× |
| `python-plan` | 50 | 1 | 1421.17440 | 416.70830 | 3.41× |

- `mise-parse` parses string entries in `[tools]` and checks names, order, and versions. The new location pass visits each line once.
- `gradle-update` updates the last direct dependency in string notation and checks the entire output. Warmup initializes the shared regular expressions, so timings exclude the initial compilation cost.
- `judge-*` selects the newest patch for Node `^1.0.0` from consecutive versions starting at `1.0.0`, all released 14 days ago. The waiting period is seven days. We tested no change limit, major, and patch.
- `python-plan` calls `InstallPlan::new` with updates to all independent projects listed in `.depup` and checks job counts and recovery paths. Timings include file reads during planning. Fixture creation is outside the timed section, and the benchmark never invokes a package manager.

The timed operations used no network and ran without concurrent depup builds or tests. Background load and filesystem caches varied. An intermediate build was slightly slower without a change limit. We moved the current version's prerelease check outside the comparator and repeated every case. For 1,000 candidates without a limit, the first ten samples gave medians of 0.113 → 0.105 ms and the last ten gave 0.126 → 0.093 ms. Small differences are sensitive to system load. These ratios describe individual operations and cannot predict end-to-end CLI speedups.

## Allocations

We measured allocations separately using the `CountingAllocator` in [manifest_update_bench.rs](../../examples/manifest_update_bench.rs). We temporarily replaced the timing loop in `phase_bench.rs` in both checkouts. We used the development profile with `CARGO_PROFILE_DEV_DEBUG=0`, warmed up twice, then reset both counters before each operation and enabled counting only around `black_box(run())`. The table shows medians of three operations. Reallocations count the full new size. These totals exclude any measurement of peak memory or operating system usage.

| Case | Count | Allocations before | Allocations after | Bytes before | Bytes after |
|---|---:|---:|---:|---:|---:|
| `mise-parse` | 500 | 881,429 | 4,690 | 9,725,461 | 1,059,862 |
| `gradle-update` | 100 | 12,590 | 2,139 | 3,676,771 | 119,833 |
| `judge-none` | 1000 | 19 | 17 | 32,574 | 16,574 |
| `judge-major` | 1000 | 36,035 | 17 | 724,838 | 16,574 |
| `judge-patch` | 1000 | 36,035 | 6,023 | 724,838 | 182,628 |
| `python-plan` | 50 | 147,386 | 57,444 | 25,601,156 | 7,325,068 |

With 1,000 candidates and no change limit, the old selection path copied the array of references twice. At eight bytes per reference, removing the two copies accounts for the 16,000-byte reduction.
