# Command-Line Reference

The syntax, every option, more examples, and the output formats and exit codes of depup. How depup chooses versions is explained in the [Usage Guide](usage.md).

## Basic Syntax

```bash
depup [OPTIONS] [PATH]
```

`PATH` is the directory to process (defaults to the current directory). With `--cd`, depup changes to that directory first and resolves `PATH` from there. If the path is missing or points to a file, depup writes a diagnostic to stderr and exits with code 1 before producing any output on stdout. To update workflows with `--github-actions`, pass the project root that contains `.github`.

## Options

| Option | Short | Description |
|--------|-------|-------------|
| `--cd <DIR>` | `-C` | Change to directory before running |
| `--dry-run` | `-n` | Show what would be updated without making changes |
| `--verbose` | | Enable verbose output |
| `--quiet` | `-q` | Minimal output |
| `--audit-lock` | | Check installed versions in Cargo, npm and pnpm lockfiles against OSV without updating files. Cannot be combined with `--python-group`. |
| `--node` | | Update only Node.js dependencies |
| `--python` | | Update only Python dependencies |
| `--python-group <PATH>` | | Select Python and limit its updates to [one dependency group or section](ecosystems.md#python), e.g. `dependency-groups.dev`. |
| `--rust` | | Update only Rust dependencies |
| `--go` | | Update only Go dependencies |
| `--ruby` | | Update only Ruby dependencies |
| `--php` | | Update only PHP dependencies |
| `--java` | | Update only Java dependencies |
| `--nuget` | | Update only [NuGet dependencies](ecosystems.md#nuget) |
| `--swift` | | Update only Swift dependencies |
| `--mise` | | Update only mise tool versions (mise.toml / .tool-versions) |
| `--github-actions` | | Pin or update [GitHub Actions](ecosystems.md#github-actions) `uses` references and public Docker Hub job and service images. Pass `owner/repo` or the image name without tag or digest to `--only` and `--exclude`. Incompatible with language flags, `--submodules` and `--install`. |
| `--submodules` | | Update only [Git submodules](ecosystems.md#git-submodules), subject to the age filter. OSV is unavailable. Use repository-relative paths with `--only` and `--exclude`. Incompatible with language flags and `--install`. |
| `--submodule-tags` | | With `--submodules`, select the highest numbered remote tag allowed by age and any explicit `--max-change`. Skip submodules with no matching tag. |
| `--exclude <PKG>` | | Exclude specific packages (repeatable) |
| `--only <PKG>` | | Update only specific packages (repeatable) |
| `--include-pinned` | | Include pinned versions in update |
| `--age <DURATION>` | | Minimum release age (e.g., 2w, 10d, 1m). Overrides global config |
| `--no-age` | | Disable depup's default and global cooldown for this run. [Project policies and applicable uv and mise constraints](usage.md#age-filter) still apply. |
| `--osv` | | Check OSV.dev and prefer versions without known vulnerabilities; allow updates that fix existing vulnerabilities under severity and count limits by default |
| `--no-osv` | | Disable OSV vulnerability check for this run (overrides global config and default) |
| `--no-osv-risk-tradeoff` | | Reject every candidate with known vulnerabilities for this run, even if it fixes existing vulnerabilities |
| `--max-change <LEVEL>` | | Limit updates to `patch`, `minor` or `major`. The default allows major updates except in `--github-actions` mode, where they require an explicit `--max-change major`. |
| `--json` | | Output results in JSON format |
| `--diff` | | Show changes in diff format |
| `--install` | | Run package manager install after update |
| `--refresh-lock` | | Re-resolve pnpm/Cargo lockfiles, including transitive dependencies; requires `--install`; incompatible with `--only`, `--exclude`, and `--max-change` (including global defaults) |
| `--version` | `-V` | Show version |
| `--help` | `-h` | Show help |

When `--only` is present, it takes precedence over `--exclude`. This lets an explicit allow-list entry remain updatable even if the same package also appears in a broader exclude list.

With `--github-actions --json`, `github_actions` lists the `path` and `actions` of each workflow and action definition, sorted by path. Each entry includes `line`, `action` and `status`. Updates to `uses` include the previous ref (`from`), full commit SHA (`to`) and tag (`reference`). Image entries include `image_field` (`container` or `image`). When an image changes, `from` and `to` contain the full image references and `reference` holds the tag. Skips include `reason` and failures include `error`. File and API errors produce exit code `2`.

In submodule mode, `--json` reports results in `submodules`. Each entry has a `path` and a `status`. Updates include full `from` and `to` commit IDs and the Git `reference`. Skips include a `reason`, and failures include an `error` and produce exit code `2`. The `dry_run` field indicates whether reported updates were previews.

## Examples

```bash
# Preview all updates
depup -n

# Update only lodash and typescript
depup --only lodash --only typescript

# Exclude react from updates
depup --exclude react

# --only takes precedence if the same package is also excluded
depup --only lodash --exclude lodash

# Request a two-week cooldown (a longer project cooldown still applies)
depup --age 2w

# Update Node.js dependencies only
depup --node

# Update Python and Rust only
depup --python --rust

# Update httpx only in the Python dev group
depup --python-group dependency-groups.dev --only httpx

# Preview patch updates for httpx in the client extra
depup --python-group project.optional-dependencies.client --only httpx --max-change patch -n

# Update Java (Gradle) dependencies
depup --java

# Update Swift (Package.swift) dependencies
depup --swift

# Update mise tool versions (mise.toml / .tool-versions)
depup --mise

# Allow GitHub Actions major updates that meet the cooldown
depup --github-actions --max-change major

# JSON output for CI/CD
depup --json

# Update, then run the package manager install (npm install, etc.)
depup --node --install

# Run in a different directory
depup --cd ./projects/myapp -n
```

## Output and Exit Codes

### Progress Display

<p align="center">
  <img src="images/scanning.png" alt="depup scanning">
</p>

### Text Output (Default)

| Display | Meaning |
|---|---|
| `🔧` | Development dependency (such as devDependencies) |
| `(yyyy/mm/dd HH:MM)` or `(release date unknown)` | Release date and time, or an indication that the date is unavailable |
| `[major]` / `[minor]` / `[patch]` | Type of version change |

- `✓ OSV` marks versions with no known OSV advisories. Updates allowed with remaining vulnerabilities carry no such mark. Normal text shows the fixed, introduced, and retained issue counts and warns that known vulnerabilities remain; `--verbose` adds all advisory IDs and severities. Canceled candidates say `candidate not applied` only when recovery completed; otherwise their installed state is reported as unverified. JSON retains the full `osv_risk_tradeoff` object with `baseline_versions`, `candidate_versions`, `fixed`, `introduced`, and `retained` arrays, each issue group having deduplicated `ids` and a normalized `severity`. The short `↳ OSV:` line counts excluded candidates; `--verbose` shows their versions and advisory IDs under `↳ OSV skipped:`.
- When OSV excludes every eligible update, the reason is `no eligible update without known vulnerabilities`. Normal output includes the manifest baseline's vulnerability status and, when confirmed, a safe newer version with its age eligibility time. JSON includes this skip with reason `known_vulnerabilities` and structured `osv` details even without `--verbose`. Cargo age rollback notices also flag vulnerable destinations remaining in the final lockfile; these notices do not change the exit code
- When the requirements of a Cargo workspace exclude the version depup selected first, the update row is followed by `↳ Cargo requirements exclude <VERSION> (<REQUIREMENTS>)`, where `<REQUIREMENTS>` lists the conflicting requirements separated by `;`. A dependency held at its current version for this reason is reported as `<NAME> remains at <VERSION>: Cargo requirements exclude ...` even without `--verbose`. JSON adds a `cargo_requirement` object with `candidate` and `requirements` to such an update, and lists the held dependency in `skips` with reason `cargo_requirement` even without `--verbose`. See [Requirements Between Direct Dependencies](ecosystems.md#requirements-between-direct-dependencies)
- Skipped dependencies are counted in each manifest heading (`— N updates, M skips`) and in the summary; a manifest with no updates also shows the count per reason
- Failed updates are not counted as updates: the heading becomes `— N updates, K failed, M skips`, and the summary adds `K package(s) failed to update`. In normal text output, updates in the same manifest with identical failure reasons share a numbered `Failure #N (K packages)` explanation above the update rows. The full reason, including advisory IDs, wraps at whitespace to fit 100 characters where possible. Each affected row refers to that explanation with `✗ failed: #N` (`[failed: #N]` without color). Only the first three rows per reason are shown, followed by the omitted count and a `--verbose` hint; rows with individual OSV or age-exemption diagnostics remain visible. Single failures keep their reason inline, with multiline whitespace collapsed.
- `--verbose` lists every failed update with its full reason inline. JSON always retains every failed update and its original reason, regardless of text grouping.
- Updates canceled together after an install or lock verification failure are counted as `canceled` in text, separately from individual write failures. The recovery report on stderr shows the cause, scope, restored or kept files, recovery outcome, and next action. Normal output refers to that report instead of repeating the cause and every canceled package; `--verbose` lists every canceled update and its full reason. Installed artifacts are retained, and incomplete recovery requires manual review before running the package manager. For compatibility, JSON and diff output continue to include cancellations in `failed`; exit codes are unchanged.
- With `--verbose`, every skipped dependency is listed under its reason, and the summary is broken down by reason and language
- The `latest` and `newer than --age` skip groups show the current version's own publication date when confirmed. Unknown dates and floating wildcard/prefix specifications have no date. `newer than --age` means the current release is too young for the effective age policy and is not publisher-exempt; it does not downgrade the dependency
- `Errors:` lists errors that affect the exit code. OSV lookup failures and final-lock trade-offs appear under `Warnings:`; rejected vulnerable candidates appear under `Notices:`. Normal output summarizes candidate rejections, while `--verbose` includes every version and advisory ID. Progress-time OSV details are deferred to the final report in normal text mode; quiet, diff, JSON, and verbose modes retain stderr diagnostics. JSON keeps all OSV diagnostics in its existing `errors` array.

### JSON Output

Updates and GitHub Actions references that use a waiting-period exemption include `age_exemption` with `identity` and `evidence`. The top-level `lock_age_exemptions` array records each exempt lock entry with `name`, `version` and `age_exemption`. Empty fields are omitted. Owner grants use `registry_owners` as `evidence` and an `identity` such as `pypi:owayo`. See [trusted owners and packages](configuration.md#trust-owners-and-packages-by-source).

With `--refresh-lock`, `lock_refreshes` reports each lock scope's `directory`, `language`, `status` (`completed`, `failed`, or `unsupported`), `changed`, and `error`. `changed` means an accepted refresh changed the lock; a failed refresh has `changed: false`, including when an external edit prevents recovery. If no eligible scope exists, `language` is `null`. A pnpm scope stopped by the preflight (for example, an existing lockfile that violates the age policy) is not refreshed; it is reported as `failed` with the preflight reason in `error`. Direct dependency counts retain their existing meaning. A Cargo refresh can be `completed` while the command exits with code 2 when only pre-run versions remain outside the age policy. See [Refreshing Lockfiles](usage.md#refreshing-lockfiles---install---refresh-lock) for verification and recovery.

With `--json --install`, output is deferred until install recovery and age audits finish, then one JSON value is flushed even if install fails. Updates canceled by a failed project, including recovery conflicts and lock-only Git updates, move from `updates` to `failed` with a reason. Successful independent projects remain in `updates`. Recovery details and copy locations go to stderr.

Failed post-install age audits appear in `lock_age_failures`, including failures involving only versions locked before the run. Each entry has a `directory`, a `language` (`rust` or `node`), affected `packages` with `name`, `version` and `reason`, lock-level `problems`, and an `unchecked` count for packages the Cargo audit ran out of time to check. The field is omitted when there are no failed audits. `summary.failed` continues to count failed direct updates. Text output shows `Lock age audit failed` for each affected scope, including in quiet mode.

```bash
depup --json
```

```json
{
  "dry_run": false,
  "summary": {
    "updates": 1,
    "failed": 1,
    "skips": 1
  },
  "manifests": [
    {
      "path": "./package.json",
      "language": "Node.js",
      "updates": [
        {
          "name": "lodash",
          "kind": "registry",
          "from": "4.17.20",
          "to": "4.17.21",
          "dev": false
        }
      ],
      "failed": [
        {
          "name": "react",
          "kind": "registry",
          "from": "18.0.0",
          "to": "19.2.0",
          "dev": false,
          "error": "Refusing to update ambiguous dependency 'react' because it has multiple declarations or a shared version target"
        }
      ]
    }
  ],
  "errors": [
    "Failed to write ./package.json: Refusing to update ambiguous dependency 'react' because it has multiple declarations or a shared version target"
  ]
}
```

`summary.updates` and each manifest's `updates` cover only the updates that were written (with `--dry-run`, the updates that would be written). Updates that could not be written are counted in `summary.failed` and listed in the manifest's `failed` array, with the reason in `error`. Git dependencies use `"kind": "git"` and add `source` (the repository URL with any credentials masked) and `reference`. With `--verbose`, each manifest also lists its `skips`, and the summary adds `by_language`.

For Cargo Git dependencies, `skips` includes recent pinned hashes, unverifiable dates and exempted references even without `--verbose`. Exemptions include `age_exemption`. Lock audits identify the commit as `git#<SHA>` in `version`.

Verbose skip entries use `reason: "current_version_too_recent"` when the confirmed current release is younger than the effective age policy and no update is selected. Other filters and errors keep their own reasons. This replaces `already_latest` for those age cases and also applies to the default and configured age values. Skip `released_at` belongs to the current release, rather than the latest eligible candidate; it is omitted when unknown or when the specification does not identify one release. For example:

```json
{
  "name": "library",
  "version": "2.0.0",
  "reason": "current_version_too_recent",
  "released_at": "2024-05-30T12:00:00+00:00"
}
```

The reporting rules and other skip reasons are described in [When a Dependency Is Not Updated](usage.md#when-a-dependency-is-not-updated).

### Diff Output

```bash
depup --diff
```

```diff
--- a/./package.json
+++ b/./package.json
@@ lodash @@
-  "lodash": "^4.17.20"
+  "lodash": "^4.17.21"

# 1 package(s) would be updated, 1 failed
```

Updates that could not be written get no hunk. The last line counts updates the same way as the text and JSON output, and adds `, K failed` only when some updates could not be written.

### Exit Codes

| Code | Meaning |
|------|---------|
| `0` | No failures. This includes runs with no updates, dry runs, and runs whose only diagnostics are candidate OSV notices or warnings (fallbacks, permitted trade-offs, or failed lookups). Final lock verification of retained vulnerabilities is an exception described below. |
| `1` | A package manager install failed or could not be prepared (whether or not its recovery completed), `--cd` could not change the directory, `PATH` was missing or was not a directory, or depup itself could not continue (for example, the HTTP client failed to initialize, or the results or the recovery report could not be written). |
| `2` | Part of the run failed: a manifest could not be read, parsed, or written (including a refused ambiguous write), a registry lookup failed, or a Rust or Node lockfile age audit left violations or unverified entries (including an unreadable lock or an exhausted time budget). This includes `--install` runs that restored a unit because a version they added failed the audit, even when some files were kept for manual recovery. Invalid command-line arguments also exit with `2`. |

A code-2 failure does not stop the run. A failed lookup skips that dependency, and a manifest that cannot be read or parsed is left out; everything else is still written and installed. If a file cannot be saved, it keeps its original content. If only some updates in a manifest cannot be written (for example, one refused as ambiguous), the rest are still saved. Either way, the updates that could not be written are reported as failed instead of updated, and they do not make `--install` run. With `--install`, when a version this run added to a lockfile fails the age audit, the manifests and lockfiles of that install unit are restored to their state before the run and its updates are reported as failed (see [When the Final Lockfile Fails the Age Audit](usage.md#when-the-final-lockfile-fails-the-age-audit)). When both `1` and `2` apply, `1` wins.

Final OSV lock verification exits with code 2 when a changed package retains vulnerable pre-run versions alongside new advisory-free versions. Updates remain applied; the warning identifies only the affected pre-run versions and suggests `--install --refresh-lock` for pnpm/Cargo. This differs from permitted severity trade-offs and candidate lookup warnings, which do not change the exit code. The JSON `errors` array retains the warning text.

| Condition that leaves the exit code unchanged | What depup does |
|---|---|
| `git ls-remote` fails for a Cargo git dependency | Skips that dependency |
| The registry returns no usable versions | Reports `fetch failed: no versions available` |
| The `mise` command is missing | Warns and skips mise config files |

There is no dedicated code for "updates available"; use `--json` to inspect the result in CI.

When depup exits with a nonzero code, it reports the reason on stderr in every output mode, including `--quiet`, `--diff`, and `--json`. On stdout, the standard text report lists processing errors under `Errors:` and the JSON report includes them in the `errors` array. Quiet text and diff output omit that list.

## Lockfile audit

`depup --audit-lock [PATH] --json` checks each distinct public package and version in Cargo.lock (crates.io), npm lock formats 2 and 3, and pnpm locks (public npm). Without a supported lock it checks the declared baseline of each direct dependency with a complete SemVer version. A range baseline may differ from the installed version.

The JSON report gives the number of successful queries in `checked`, advisories in `findings`, and incomplete checks in `errors`. An advisory ID or alias starting with `MAL-` sets `malware: true`. Malware or an audit error results in exit code 2. Both text and JSON modes report audit errors and packages flagged as malware on stderr. Other findings return 0. Run the audit separately from updates and `--install`.

Regular update JSON also reports the declaration name in `manifest_name`, release date in `released_at`, OSV verification in `osv_checked`, and excluded versions in `osv_skipped`. The `diagnostics` array distinguishes warnings from errors.

For Cargo findings, `via` lists direct dependencies identified in the lock graph. The `reported_fixes` field lists newer fixed versions recorded in each advisory. Check compatibility with your constraints before upgrading.
