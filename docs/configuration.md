# Configuration

Set your defaults in `~/.config/depup/config.toml`, narrow exceptions and set mise update limits in `.depup.toml`, and list monorepo directories in `.depup`. See [Resolution Priority](usage.md#resolution-priority) for how project settings interact with `--age`.

## Global Configuration File

With `--dry-run` or `--audit-lock`, depup reads an existing configuration file and uses the built-in defaults if the file is missing. The first run without either flag creates `~/.config/depup/config.toml` with documented defaults if the file does not exist. Edit it to change the defaults for every project. A command-line flag still wins for a single run (see the priority lists in [Filtering Candidates](usage.md#filtering-candidates)).

The path is the same on every OS: `.config/depup/config.toml` under your home directory (on Windows, `%USERPROFILE%\.config\depup\config.toml`).

The generated file looks like this:

```toml
# depup global configuration
# https://github.com/owayo/depup
#
# depup creates this file on the first run without --dry-run or --audit-lock.
# Edit values below to override depup's built-in defaults.

# Default age filter applied to every depup run.
# Accepts the same format as --age: Nd (days), Nw (weeks), Nm (months).
# Override per-run with --age <DURATION> or disable with --no-age.
age = "1w"

# For --submodule-tags only, trust Git dates when there is no GitHub Release.
# Git dates can be backdated and may predate the push. Disabled by default.
# submodule_tag_age_fallback = true

# Check candidate versions against the OSV.dev vulnerability database
# and prefer versions without known vulnerabilities (enabled by default).
# Requires network access; on API errors depup keeps the original candidate.
# Override per-run with --osv / --no-osv.
osv = true

# Updates that fix existing vulnerabilities may introduce new Medium/Low issues
# under the following limits.
# New Medium issues cannot outnumber fixes of Medium-or-higher issues.
# New Medium + Low issues cannot outnumber all known-severity fixes.
# New High, Critical, Unknown, and malware are never allowed by this policy.
# Set false (or pass --no-osv-risk-tradeoff) to require zero advisories.
osv_risk_tradeoff = true

# Limit the maximum allowed version change.
# Accepts: "patch" (allow only patch bumps), "minor" (allow patch + minor),
# or "major" (default — all bumps allowed).
# Override per-run with --max-change <LEVEL>.
# max_change = "minor"

# Optional age exceptions by registry. Either rule can be used on its own.
# All current owners must be listed. See docs/configuration.md.
# [age_exempt.pypi]
# owners = ["example-dev"]
# packages = ["example-package", { name = "another", version = "1.2.3" }]
#
# [age_exempt.mise]
# packages = ["pnpm"]
```

A key that is missing from the file falls back to the built-in default (`age = "1w"`, `osv = true`, `osv_risk_tradeoff = true`, no `max_change` limit). If the file cannot be created, read, or parsed, depup prints a warning and uses the built-in defaults. Write the file as UTF-8 text; a file that is not UTF-8 (such as the UTF-16 that `>` writes in Windows PowerShell 5.1) is reported the same way. If a single value is invalid (such as `age = "abc"`), depup prints a warning and uses the built-in default for that setting only.

Updates that fix existing vulnerabilities may still be allowed under severity and count limits, even when an existing configuration file has no `osv_risk_tradeoff` key. See [Vulnerability Check](usage.md#vulnerability-check-osvdev) for the counting rules and baseline requirements.

[GitHub Actions](ecosystems.md#github-actions) honors a global `patch` limit. To allow a new major, pass `--max-change major` on the command line. Publisher exemptions do not apply to workflow references.

### Submodule tags without a GitHub Release

To use Git dates for [submodule tags](ecosystems.md#git-submodules) without a GitHub Release, add this line **before the first table** in `~/.config/depup/config.toml`.

```toml
submodule_tag_age_fallback = true
```

The default is `false`. This setting applies to `--submodules --submodule-tags` across all projects. It keeps the configured waiting period and leaves branch tracking, Cargo Git dependencies, Swift and GitHub Actions unchanged.

Git dates can be backdated. A lightweight tag created today on an old commit may qualify immediately. Enable this option only if you trust those dates.

If the value has the wrong type, such as the string `"true"`, depup warns and disables only this option. In Rust, pass the result of `GlobalConfigFile::load()` to `Orchestrator::with_config_file` to apply the option. The existing `GlobalConfig` type handles shared settings only.

## Age Exemptions by Verified Publisher

Keep the normal waiting period and exempt selected GitHub identities in your global configuration:

```toml
age = "2w"

[age_exempt]
github = ["example-dev", "example-org"]
```

The list is empty by default. Logins are matched as complete names, without case sensitivity. Invalid names are ignored with a warning; an invalid `age_exempt` table disables only the exemptions and preserves your other settings.

Supported evidence is version-specific crates.io publisher information (`published_by` with a confirmed GitHub login, or GitHub Trusted Publishing), and GitHub source paths for Go and Swift. A package name, a registry account with the same name, a current list of crate owners, or a self-declared repository URL does not establish a GitHub identity. PyPI also supports verified publishers for packages named by the project, as described below.

For an exempted Swift owner, depup does not look up tag release dates at all.

Exemptions affect only release age. Pinned dependencies, version ranges, prerelease rules, `--max-change`, and OSV checks still apply. An explicit project `minimumReleaseAge` takes precedence and disables global exemptions.

The same policy applies to candidate selection, Tauri synchronization, and the Rust lockfile audit after `--install`, including transitive crates. Text output identifies an exempt update; JSON adds an `age_exemption` object with `identity` and `evidence` only when an update uses the exemption.

## Trust owners and packages by source

In `~/.config/depup/config.toml`, add a table for each source you trust. This example exempts packages solely owned by `owayo` on PyPI and crates.io from the waiting period. New packages qualify automatically.

```toml
[age_exempt.pypi]
owners = ["owayo"]

[age_exempt.crates-io]
owners = ["owayo"]
```

For individual packages, use `packages` alone. To use both rules on one source, put them in the same table.

```toml
[age_exempt.pypi]
owners = ["owayo"]
packages = ["foo", { name = "bar", version = "1.2.3" }]

[age_exempt.mise]
packages = ["pnpm"]

[age_exempt.npm]
packages = ["@team/widget"]
```

- `owners` requires a nonempty list of current owners. **Every owner** must be trusted on that source. For PyPI and RubyGems, the list must also include every current maintainer because maintainers can publish releases. depup checks again on the next run. An unknown, empty or incomplete response leaves the normal waiting period in place.
- `packages` grants an independent exception. The example permits all versions of `foo` and version `1.2.3` of `bar` regardless of who owns them, including future owners. Use the project settings below to limit an owner grant to particular versions.
- Current owners can differ from the publisher of a release. To require publisher verification, use only the [publisher rule](#age-exemptions-by-verified-publisher) for that package. Exemptions affect age alone. OSV, pins, version constraints and explicit project cooldowns still apply.

### Cargo Git dependencies

This example trusts repositories currently owned by `owayo` on GitHub and one other repository, `rust-lang/cargo`. Use `git` for repositories on other hosts.

```toml
[age_exempt.github]
owners = ["owayo"]
packages = ["rust-lang/cargo"]

[age_exempt.git]
packages = ["https://git.example.org/team/lib.git"]
```

For `owners`, depup verifies the current owner and repository name through the GitHub API. A `packages` entry covers all crates in that repository. To allow a single tag, write `packages = [{ name = "rust-lang/cargo", version = "v1.2.3" }]`. For a revision or branch, use the full resolved commit SHA as `version`.

An existing `github = ["example-dev"]` under `[age_exempt]` keeps its original publisher and source rules. To combine those rules with the table above, remove the array and add `publishers = ["example-dev"]` under `[age_exempt.github]`. Publisher rules alone grant no exceptions for Cargo Git dependencies.

### How depup checks ownership

| Source | Names to list in `owners` |
|---|---|
| `pypi` | [PyPI](https://docs.pypi.org/api/json/#ownership) usernames of all `Owner` and `Maintainer` accounts. Include an owning organization separately as `org:pypa`. |
| `crates-io` | Logins from the [owners list](https://doc.rust-lang.org/cargo/reference/registry-web-api.html#owners-list). Use the full `github:org:team` name for teams. |
| `npm` | [npm owner](https://docs.npmjs.com/cli/commands/npm-owner/) accounts from the registry's top-level `maintainers` list. |
| `rubygems` | [RubyGems](https://guides.rubygems.org/rubygems-org-api/) handles of all `owner` and `maintainer` accounts. |
| `packagist` | All package `maintainers` reported by [Packagist](https://packagist.org/apidoc). |
| `go`, `swift`, `github-actions`, `github` | Current owner of the matching repository from the [GitHub API](https://docs.github.com/en/rest/repos/repos#get-a-repository). Go covers modules under `github.com/owner/repo`. |
| `mise` | GitHub owners for `github:owner/repo` and `ubi:owner/repo`. Explicit `npm:`, `cargo:`, `pipx:`, `gem:` and `go:` keys use `owners` from the corresponding source. |

Names are case-sensitive for npm, RubyGems and Packagist and case-insensitive elsewhere. depup ignores author fields, self-reported repository links and scope names as proof of ownership. Use `packages` for Maven, Gradle, Go outside GitHub, mise shorthand and tools with ambiguous source options.

### Package identifiers

| Source | Package identifier |
|---|---|
| `npm` | Public npm name, including the scope. Covers packages installed with pnpm and Bun. |
| `pypi` | Distribution name without extras. `A_B`, `a.b` and `a-b` match the same name. |
| `crates-io` | Published crate name, including for renamed dependencies |
| `go` | Full module path, including any `/v2` suffix. Keep `v` in the version. |
| `rubygems` | Gem name |
| `packagist` | `vendor/package`, version without the leading `v` |
| `maven-central`, `google-maven`, `gradle-plugins` | `group:artifact` on the first configured repository listing that version |
| `gradle` | `gradle:wrapper` |
| `swift` | GitHub `owner/repo` and the normalized version, e.g. `1.2.0` |
| `mise` | Exact tool key including any backend and options. `pnpm` and `npm:pnpm` are separate. |
| `github` | Case-insensitive `owner/repo` for Cargo Git dependencies |
| `git` | Exact repository URL on another host, without credentials or a query string |
| `github-actions` | GitHub `owner/repo` for actions and reusable workflows. Use the actual tag including `v` when present. |

### Narrow the scope in a project

Use the same tables with only `packages` in `.depup.toml`. Once present, this list restricts every global grant to the specified sources, names and versions. Parent and child lists must both allow a release. An empty `[age_exempt]` disables all exceptions. A checkout cannot add trusted accounts or packages. Names and versions are exact, with no globs or ranges.

### Require a verified PyPI publisher

For publisher verification, list a GitHub owner globally and the distribution in the project. Ensure that no global `packages` or `owners` rule grants an independent exception for that package.

```toml
# ~/.config/depup/config.toml
[age_exempt]
github = ["pypa"]
```

```toml
# .depup.toml
[age_exempt.pypi]
packages = [{ name = "sampleproject", version = "4.0.0" }]
```

depup relies on [PyPI's Integrity API](https://docs.pypi.org/api/integrity/) for verified attestations. It checks the publishing repository, filename and SHA-256 in each publication statement. All non-yanked files must agree on one repository. Missing or inconsistent evidence keeps the normal cutoff. depup relies on PyPI for signature verification. For uv, the last file upload determines the temporary deadline, so a later Windows wheel can be included. The locked URLs and hashes are checked before sync.

The text report names the rule. JSON includes `age_exemption` on updates and workflow references, and `lock_age_exemptions` for exempt packages in audited locks. See [transitive dependencies](usage.md#transitive-dependencies-and-the-age-filter) for package manager coverage.

## Per-tool mise update limits

Create `.depup.toml` in the project directory that owns the mise declaration. For example, put this file beside `mise.toml` or `.tool-versions` (at the project root for `.config/mise/config.toml`).

```toml
[mise.max_change]
python = "patch"
```

With Python at `3.14.10`, depup can select a newer `3.14.x` release. Other mise tools and Python packages keep their own update policy. Use the exact tool key from the mise declaration, quoting keys such as `"core:python"`. Values are `patch`, `minor`, or `major`. In a monorepo, each mise project reads its own `.depup.toml`.

The setting applies to normal runs, `--dry-run` and `--install`. To try the next Python minor explicitly, run `depup --mise --only python --max-change minor --dry-run` and remove `--dry-run` to apply. An explicit CLI level overrides the project setting. A tool without a project setting uses the global level, if configured.

## `.depup` Configuration File

For monorepo projects with multiple subdirectories, create a `.depup` file at the project root to list additional directories to process:

```text
# .depup
gui       # Frontend app
api       # Backend API
shared    # Shared libraries
```

Run `depup` from the root directory to update dependencies across all listed directories at once. The root directory itself is always scanned in addition to the listed directories. Version lookups are cached, so shared packages are only fetched once. mise candidates are scoped to their directory and age policy and use mise's own cache.

When `--install` is used, depup runs each package manager in the deepest listed directory that contains the updated manifest, so nested apps install in their own directories instead of the repository root ([Running the Package Manager](usage.md#running-the-package-manager---install)).

Each listed directory inherits explicit age settings from its ancestors up to the run root. Sibling policies remain separate for candidate selection; a shared install or Cargo workspace lock uses the strictest member policy. See [Resolution Priority](usage.md#resolution-priority).

The `.depup` format:

- `#` starts a comment (line or inline)
- Empty lines are ignored
- Paths are relative to the `.depup` file location
- If any entry is an absolute path, contains `..`, or is a symlink that resolves outside the directory containing `.depup`, depup prints a warning and ignores the whole `.depup` file. The run then behaves as if there were no `.depup`: the root and its automatically detected workspaces are still processed
- Non-existent directories are ignored with a warning
- Write the file as UTF-8 text. A UTF-8 byte order mark at the start is skipped. A file that cannot be read, or cannot be read as UTF-8 (such as the UTF-16 that `>` writes in Windows PowerShell 5.1), is ignored as a whole with a warning, as with an invalid entry
