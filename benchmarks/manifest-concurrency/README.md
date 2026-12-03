# Measurement: checking dependencies across manifests

[日本語](README.ja.md)

Measured on 2026-12-03. The check phase used to check dependencies one manifest at a time. It now checks up to 16 dependencies at once across manifests (Swift manifests are still checked one at a time). When several manifests ask OSV about the same version of the same package at the same time, depup sends one POST.

## Background

With the same total number of dependencies, more manifests meant a slower run. With the previous binary, `sixty` (60 crates.io dependencies in one manifest) and `workspace12` (the same 60 split into 12 members of 5) were measured 5 times each, alternating, with and without the OSV check ([osv-split.csv](osv-split.csv)).

| Scenario | With OSV | Without OSV (`--no-osv`) |
|---|---:|---:|
| sixty | 2.551 (2.294–6.591) | 0.584 (0.529–0.837) |
| workspace12 | 6.093 (5.030–8.228) | 0.806 (0.749–1.267) |

Times are the median of 5 runs (min–max) in seconds. Without OSV there was almost no difference: the gap was time spent waiting for OSV round trips. depup processed one manifest at a time and checked only that manifest's dependencies in parallel, so a member with 5 dependencies overlapped only 5 checks, and the run waited for OSV once per manifest.

[#240](https://github.com/owayo/depup/issues/240) was fixed before this measurement. RustSec informational advisories (chrono is unmaintained) were counted as vulnerabilities, so `sixty` queried OSV for chrono's candidates one version at a time and took about 17–22 seconds. "Before" below is the state after that fix.

## Conditions

- Windows x86_64, AMD Ryzen 7 5700X, 8 cores / 16 logical processors. rustc 1.100.0 (`0ef1bc386`), MSVC target, `cargo build --release --locked` (LTO, codegen-units=1, strip).
- Before is `fb3efe2`; after is that commit plus this change. SHA-256 of the binaries: before `49dd08d4216221453066b14bddd86a0fadf7f0a833d09b62c597fbe4a4f45729`, after `54ea70fff28136c59b43d976d1a515acc334f1f11e32b66775b17671b155c57b`.
- `bash benchmarks/manifest-concurrency/measure.sh <name> <depup> 5` ran in the order before-a, after-a, after-b, before-b (10 runs per implementation and scenario). `--dry-run` with the default age (1 week) and the OSV check enabled.
- Scenarios: `sixty` puts 60 crates.io dependencies in one manifest (OSV is queried for each update candidate), `workspace4` splits the same 60 into a Cargo workspace of 4 members with 15 each, `workspace12` into 12 members with 5 each, and `depup-own` is depup's own Cargo.toml (everything is current and OSV is not queried; the control).
- Results depend on the network and on the state of the registries and OSV. Nothing else (builds, tests) ran during the measurement. On Windows, depup reads the global configuration from the user profile rather than `HOME`, so both binaries ran with the same user configuration.

## Results

Times are the median of 10 runs (min–max) in seconds. Raw data: [before-a](before-a.csv), [after-a](after-a.csv), [after-b](after-b.csv), [before-b](before-b.csv); summary: [comparison.csv](comparison.csv).

| Scenario | Before | After | Reduction |
|---|---:|---:|---:|
| sixty | 2.562 (1.973–6.882) | 2.510 (2.256–11.913) | 2.01% |
| workspace4 | 3.335 (2.310–7.636) | 2.269 (2.082–3.001) | 31.95% |
| workspace12 | 6.083 (5.495–11.872) | 2.357 (2.194–6.384) | 61.25% |
| depup-own | 0.410 (0.371–0.695) | 0.430 (0.392–0.945) | -4.88% |

The median of the `depup-own` control looked slower, so the same binaries were measured again in the order before, after, after, before, 10 runs each, 20 runs per implementation ([control.csv](control.csv)). The median went from 0.399 s (0.370–0.686) to 0.403 s (0.377–0.447) with overlapping ranges, so there is no regression. The -4.88% above (about 20 ms) is variation from the small number of runs. The extra preparation and collection steps for a single manifest are negligible next to the network waits.

`workspace12` now takes about as long as `sixty`. `sixty` has a single manifest, so its work is unchanged and the difference is within the variation of the measurement. Every implementation has runs of 6–12 seconds when an OSV response is slow.

## Assessment

- The JSON output of `sixty`, `workspace4`, and `workspace12` was the same as before (compared by running both binaries back to back). Results and errors are collected in manifest order and dependency order, so the text, diff, and JSON output and the exit code do not change. An error for a manifest stopped during preparation is reported at that manifest's position.
- What changes is the order of messages. Notices about settings such as the age are printed while all manifests are prepared. Progress and live OSV diagnostics from different manifests interleave.
- Concurrent OSV (api.osv.dev) queries were at most 16 per manifest, one manifest at a time; they are now at most 16 for the whole run. Fetching version lists still goes through the per-registry semaphores (8 for crates.io, 10 for the others).
- Swift manifests are checked one at a time. The limit on GitHub tag release-date lookups does not count dates already resolved in this run, so checking manifests that refer to the same repository at the same time would keep a later manifest from using what an earlier one cached.
- The total CLI time varies a lot with the number of dependencies, the number of update candidates, and the network. A run with one manifest, or manifests with no update candidates, sees no difference.
