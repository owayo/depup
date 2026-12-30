# Development

[README](../README.md) · [Design decisions (in Japanese)](adr/README.md) · [Report a vulnerability](../SECURITY.md)

## Setup and checks

<!-- standard:dev:start -->
Requires [mise](https://mise.jdx.dev/). Tool versions are pinned in `mise.toml`.

```bash
make setup   # Install the toolchain (mise) and dependencies
make ci      # Run the same checks as CI (no changes)
```

| Command | Description |
|---|---|
| `make setup` | Install the toolchain (mise) and dependencies |
| `make build` | Build a debug binary |
| `make release` | Build a release binary |
| `make run` | Run the debug binary (arguments via ARGS="...") |
| `make test` | Run the tests |
| `make lint` | Run clippy with warnings as errors |
| `make fmt` | Format the code (rewrites files) |
| `make fmt-check` | Check the formatting (no changes) |
| `make check` | Run fmt-check and lint (no changes) |
| `make ci` | Run the same checks as CI (no changes) |
| `make install` | Install the release binary to INSTALL_PATH (default /usr/local/bin) |
| `make uninstall` | Remove the binary from INSTALL_PATH |
| `make clean` | Remove build artifacts |

Run `make` to list every target. Releases are published from GitHub Actions (**Actions → Release → Run workflow**).
<!-- standard:dev:end -->

The [JSON](../benchmarks/json-manifest/README.md) and [Cargo](../benchmarks/cargo-manifest/README.md) benchmark reports include timings, allocation counts, and raw samples for in-memory manifest updates.

## Checks and CI

CI runs on pushes to `main` and pull requests targeting `main`. It skips changes confined to `docs/**`, `README.md`, and `README.*.md`. To run the checks on any branch, open **Actions → CI → Run workflow**.

The Ubuntu `quality` job runs `make setup` and `make ci`. Running `make ci` locally checks formatting, runs Clippy, and runs the full test suite, just as it does on Ubuntu.

Once the checks pass, the `build` job builds all six release targets. The macOS runner [runs the same checks and builds the Apple Silicon binary in a single job](adr/0002-macos-ci.md). The Windows runner runs `cargo test --locked --no-fail-fast` before building. A release dry run skips these builds.

Both CI jobs cache Cargo dependencies and build artifacts with `cache-bin: false`. Restoring `~/.cargo/bin` can overwrite the rustup executable used by mise and cause macOS to terminate it with SIGKILL.

To use the tools on your `PATH` instead of mise, pass `SYSTEM_TOOLS=1`; their versions may then differ from CI.

On Windows, run the `make` targets in Git Bash, since their recipes use a POSIX shell. From PowerShell, the equivalent checks with the pinned toolchain are:

```powershell
mise install
mise exec -- cargo fetch --locked
mise exec -- cargo fmt --all -- --check
mise exec -- cargo clippy --locked --all-targets -- -D warnings
mise exec -- cargo test --locked
```

## Test Targets

Besides `make test`, two targets run a single test suite:

| Command | Description |
|---|---|
| `make test-e2e` | Run E2E tests only |
| `make test-integration` | Run integration tests only |

## JSON Manifest Benchmark

Run the in-memory update benchmark with the pinned toolchain:

```bash
mise exec -- cargo run --release --locked --example manifest_update_bench -- 1000 7
```

The arguments are updates per sample and sample count. Each case warms up with 100 updates, then prints CSV with nanoseconds per update and allocation requests for one warmed update. Timing runs with allocation counting disabled; allocation bytes include reallocation requests and are not peak memory usage.

Cases cover 1, 100, and 1,000 Node dependencies, escaped keys with CRLF, nested Bun catalogs, and 1,000 Composer dependencies. Each update targets the last dependency. The benchmark checks the resulting JSON and preserves a same-named entry outside the dependency sections. It excludes network requests and disk writes, so its results measure manifest rewriting, rather than total CLI duration. Compare the same inputs, dependencies, toolchain, and release profile, without concurrent builds or tests. The [benchmark record](../benchmarks/json-manifest/README.md) includes timings and allocation counts for the shared JSON walker and the Node and Bun section lookup.

## Cargo Manifest Benchmark

Select the Cargo cases with the third argument:

```bash
mise exec -- cargo run --release --locked --example manifest_update_bench -- 1000 7 cargo
```

This uses the same warmup, timing, and allocation counters as the JSON cases. It covers simple versions with 1, 100, and 1,000 dependencies, and inline tables, dotted keys, and multiline tables with 100 dependencies. The three table forms also have git tag cases. Inputs use single quotes, CRLF, and a final line without a newline; each case checks the complete output and validates the TOML. Recorded measurements and scope limits are in [benchmarks/cargo-manifest](../benchmarks/cargo-manifest/README.md).

## Batch Manifest Updates

```bash
mise exec -- cargo run --release --locked --example manifest_update_bench -- 1000 3 writer
```

In `writer` mode, the first argument sets the number of dependencies per file and the second sets the sample count. This command compares updates to 1, 100, and 1,000 entries in `package.json`, `composer.json`, and `pyproject.toml`. Each sample runs both modes in the same build, reversing their order on alternate samples. A single update takes the same path in both modes.

The benchmark times `apply_updates` from reading a temporary file through saving it, counts allocations and requested bytes during that call, and checks the entire output. The CSV column `scans` counts the initial dependency parse and each document scan used to locate edits.

## Local benchmarks for parsing, updates, version selection, and install planning

```bash
mise exec -- cargo run --locked --release --example phase_bench
```

The example checks each result before timing it. It parses a mise tool list, updates the last Gradle dependency, selects a Node version under three change limits, and builds an install plan for independent Python projects. Only the Python case reads project files during timing. Run the two builds in alternating order with no concurrent builds or tests. See the [measurements and raw samples](../benchmarks/phase-costs/README.md).

## crates.io Fetch Benchmark

This measures the whole CLI run, including fetching version lists from crates.io. Results depend on the network and the registry, so build release binaries before and after a change and run them alternately.

```bash
bash benchmarks/crates-io-fetch/measure.sh before ./depup-before 3 > before-a.csv
bash benchmarks/crates-io-fetch/measure.sh after ./depup-after 3 > after-a.csv
bash benchmarks/crates-io-fetch/measure.sh after ./depup-after 3 > after-b.csv
bash benchmarks/crates-io-fetch/measure.sh before ./depup-before 3 > before-b.csv
```

The arguments are an implementation label, the depup executable, and the number of runs per input. The inputs are depup's own `Cargo.toml` (22 direct dependencies, default settings) and a synthetic manifest with 60 dependencies (`--no-osv`); both run with `--dry-run`. On Unix, the script points `HOME` to a temporary directory so the user's global configuration is not read. Recorded measurements are in [benchmarks/crates-io-fetch](../benchmarks/crates-io-fetch/README.md).

npm and PyPI fetches are measured the same way with `benchmarks/http-compression/measure.sh`, using the same arguments and run order. Its inputs are synthetic manifests with 30 widely used npm and PyPI packages each, run with `--dry-run --no-osv`. The measurements taken when HTTP compression (gzip) was enabled are in [benchmarks/http-compression](../benchmarks/http-compression/README.md).

Checking dependencies with the default age and the OSV check is measured with `benchmarks/version-check-concurrency/measure.sh` and `benchmarks/manifest-concurrency/measure.sh`, again with the same arguments and run order, both with `--dry-run`. The first covers the check concurrency (60 crates.io dependencies, a Cargo workspace of 4 members, and 30 npm packages); the second covers the number of manifests (the same 60 crates.io dependencies in one manifest and in Cargo workspaces of 4 and 12 members). The recorded measurements are in [benchmarks/version-check-concurrency](../benchmarks/version-check-concurrency/README.md), [benchmarks/manifest-concurrency](../benchmarks/manifest-concurrency/README.md), and [benchmarks/osv-querybatch](../benchmarks/osv-querybatch/README.md). The last one also has `probe.py`, which times `/v1/query` and `/v1/querybatch` requests to the OSV API directly.

## Release

Releases are published from GitHub Actions: open **Actions > Release > Run workflow**.

Try it with **dry_run** checked first. The workflow computes the next version, checks for an existing tag, and shows the proposed changes to `Cargo.toml` and `Cargo.lock`. It skips the commit, tag, build, publication, and distribution steps.

Versions use the `yy.m.counter` format (for example `26.9.100`). The counter starts at 100 each month and goes up by one with each release in that month. The month is taken in Japan Standard Time.

A run without dry_run:

1. Bumps the version in `Cargo.toml` and syncs only depup's own entry in `Cargo.lock` (`cargo update --workspace`; dependencies are not re-resolved), then commits the change, tags it `v<version>`, and pushes both. If the tag already exists, the run stops here
2. Builds the six targets (Linux x86_64 and ARM64 with both GNU and musl, macOS Apple Silicon, Windows x86_64) and creates the GitHub Release with the archives and `SHA256SUMS-<version>.txt`
3. Updates the Homebrew tap ([owayo/homebrew-depup](https://github.com/owayo/homebrew-depup)) when the GitHub App for the tap is configured
4. Submits the new version to winget-pkgs when a winget token is configured and `owayo.depup` is already registered there; otherwise this step is skipped
5. Writes the result of each job to the summary of the run

[Deployments](https://github.com/owayo/depup/deployments) records the **Homebrew** and **WinGet** jobs. Check the run summary for skipped steps and the [WinGet manifests](https://github.com/microsoft/winget-pkgs/tree/master/manifests/o/owayo/depup) to see which submissions have merged.

If a job after the version bump fails, use **Re-run failed jobs** on the same run. **Re-run all jobs** starts again from the version bump and stops because the tag already exists.
