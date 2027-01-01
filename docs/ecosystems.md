# Ecosystems and Monorepos

This page is a reference for two questions: which directories depup processes in a monorepo, and which declarations it reads and rewrites in each ecosystem.

## Monorepo Support

To process additional directories, list them in a [`.depup` file](configuration.md#depup-configuration-file). depup detects the following workspaces and project layouts on its own.

### pnpm Workspaces

depup detects `pnpm-workspace.yaml` and processes all workspace packages. Both block-style (`- 'packages/*'`) and flow-style (`packages: ['packages/*', 'apps/*']`) `packages` arrays are supported, including negation patterns (`!packages/legacy`).

Patterns follow pnpm's rules for the syntax depup understands: plain paths, `*` within a path segment, and `**` as a whole segment, so `!**/test/**` excludes every `test` package at any depth. As in pnpm, `*` and `**` do not match names starting with `.` (name such a directory explicitly to include it), and packages under `node_modules` or `bower_components` are never members. Include patterns are expanded only in the forms `dir`, `dir/*`, `dir/**` (first level only), and `dir/prefix*suffix`; other include patterns add nothing. An exclusion depup cannot interpret — one using `?`, character classes, braces, extglobs, or escapes — or a `packages` list it cannot read prints a warning, and none of the workspace packages are updated, so a package you excluded is never written. The root `package.json` is still processed.

For pnpm, depup leaves overrides unchanged and skips direct declarations controlled by an effective override, with a reason identifying the setting. Both fixed and ranged overrides are protected, even with `--include-pinned`. Version-qualified selectors are conservatively protected; a `parent>child` selector does not block an unrelated direct `child`. Scoped names and npm aliases are recognized. Effective settings are queried once per resolution scope with `pnpm config get overrides --json`, so pnpm must be available; an unsuccessful or invalid query stops that scope. On a successful query with no stderr, empty or whitespace-only output, JSON `null`, and bare `undefined` (as printed by pnpm 10.11.0) all mean that this setting is unset. Legacy `package.json` `pnpm.overrides` and the Yarn-compatible `resolutions` field (which pnpm merges into the overrides, with `pnpm.overrides` taking precedence) are considered only before pnpm 11, which stopped reading them; `pnpm config get overrides` reports neither.

Override queries disable automatic pnpm downloads and version switching. To decide whether legacy settings apply, depup uses the pnpm version pinned in `packageManager` and runs the local `pnpm --version` only if there is no pnpm pin.

After pnpm `--install`, including `--refresh-lock` and `--no-age`, depup checks each updated runtime, development, and optional dependency against its own workspace importer and declaration key in the final lock graph. The resolved version must equal or exceed the reported target. Missing, ambiguous, invalid, or unreadable resolutions are failures; a version from another alias, importer, or transitive dependency cannot satisfy the check. Peer-only requirements do not require a local installation. A failed check is shown in text, quiet, diff, and JSON output, is excluded from successful update counts, and returns exit code 2. Ordinary installs keep manifest and lockfile changes for inspection; refresh uses its existing recovery process. Package-manager execution failures still return exit code 1.

### Cargo Workspaces

depup expands `[workspace] members` (including glob patterns like `crates/*`) and leaves out entries listed in `[workspace] exclude`.

### Go Workspaces

depup expands the `use` directives in `go.work` (both the single-line and `use ( ... )` block forms) and processes each member module's `go.mod`. Without this, a repository whose root has no `go.mod` would report "no updates" even though every member has outdated dependencies.

### Gradle Multi-Project Builds

depup expands `include ':app', ':core'` from `settings.gradle` / `settings.gradle.kts` (both the Groovy and Kotlin DSL forms, with or without the leading `:` as in `include("app")`, the form `gradle init` writes) and processes each subproject's `build.gradle` / `build.gradle.kts`, plus `buildSrc/`. Most dependency declarations live in subprojects, so scanning only the root build file would miss them.

Paths expanded from `go.work` and `settings.gradle` are subject to the same containment checks as `.depup`: absolute paths, `..` traversal, and symlinks resolving outside the project are rejected.

### Tauri Projects

depup automatically detects `src-tauri/Cargo.toml` in Tauri projects. If that manifest defines a Cargo workspace, depup also expands its members (including glob patterns and exclusions), even when you run depup from the project root. A manifest found through both the root workspace and the Tauri workspace is processed once.

#### Tauri Version Synchronization

Tauri projects require the npm `@tauri-apps/api` package and the Rust `tauri` crate to have matching major/minor versions. depup automatically synchronizes these versions to prevent build errors.

```text
# Error example (version mismatch)
Found version mismatched Tauri packages:
  tauri (v2.10.1) : @tauri-apps/api (v2.9.1)

# depup automatically synchronizes versions
@tauri-apps/api: 2.9.1 → 2.10.0
tauri: 2.9.0 → 2.10.1
```

depup looks for a major.minor series available on both sides (for example, `2.10.x`). It checks each proposed replacement against the declaration's upper bound, `--max-change`, and the manifest's release age policy. When OSV is enabled, the replacement must also pass the OSV check. If OSV rejects a patch, depup can try an older patch in the same series.

If any dependency has a protected result, for example because depup skipped a pinned or explicitly excluded package, depup skips synchronization and keeps the individual results.

If synchronization finds no common series, a declaration cannot reach the selected series, or OSV cannot verify a replacement, depup holds the group's pending updates at their current versions and reports `held at <MAJOR.MINOR> for Tauri sync`. An additional npm package such as `@tauri-apps/cli` can keep a different patch in the same series. Synchronization never downgrades a package.

## GitHub Actions

depup shares tag lists and checks up to four repositories concurrently. A full version comment that disagrees with its SHA or a commit whose reachability cannot be verified triggers a warning on stderr. depup also inspects up to 32 pinned external action definitions, three levels deep and 256 KiB each, for unpinned external `uses` in composite actions. It leaves those files unchanged and skips `run` scripts, local references and the contents of reusable workflows.

Shorthand `services.<name>` images are included. If a flow mapping has more fields, depup replaces only the SHA. Anchored and aliased references are reported as skipped. Numbered notes such as `# 3 attempts` stay intact.

Run these commands from the repository root to preview and then pin external actions, reusable workflows and container images. Ordinary dependency updates leave these files untouched.

```bash
depup --github-actions --dry-run --diff
depup --github-actions
```

depup reads the following files under the given root.

| File | References to pin |
|---|---|
| `*.yml` and `*.yaml` directly in `.github/workflows/` | `jobs.<id>.uses`, `jobs.<id>.steps[].uses`, `uses` in nested `parallel` steps, and [job and service images](#job-and-service-images) |
| `action.yml` or `action.yaml` in the root | `runs.steps[].uses` of a composite action (`runs.using: composite`) |
| `action.yml` or `action.yaml` anywhere under `.github/actions/` | Same as above |

After listing all files, depup checks references in up to four files at a time. It runs up to four GitHub lookups and four Docker Hub lookups concurrently across those files. Repeated references share the same tag data. depup reports results in file and reference order and checks that each file is unchanged before writing it.

For example, if `v4.4.0` is the newest eligible release of `actions/checkout@v4`, depup writes the following step.

```yaml
- uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262 # v4.4.0
```

Run the same command again to refresh the SHA and comment. depup checks existing pins against numbered tags. If a tag has moved, the version comment can identify the series. It skips unknown pins without a version, conflicting majors, local actions, `uses: docker://...`, branches and expressions.

- The default stays within the current major. Use `depup --github-actions --max-change major` to allow a new major for this run. A global `max_change = "major"` alone does not enable it. Use `--max-change patch` to stay within the current minor.
- If tags from several minor series point to a pinned SHA, a matching full version comment such as `# v4.1.0` identifies the current series. With a patch limit, depup skips the pin if it cannot identify the minor series.
- With `--max-change patch` or a global `max_change = "patch"`, depup looks for a full version tag on the commit that a floating tag such as `v4` or `v4.3` points to. If that version is `v4.3.1`, depup considers only `v4.3.1` and later patches in `4.3`. If it cannot identify a single matching version, it skips the reference and reports why.
- Use `--only actions/checkout` or `--exclude actions/checkout` to select by repository, including actions in subdirectories.
- depup searches `.github/actions/` recursively. It does not enter `node_modules`, `vendor` or nested Git work trees such as submodules. Pass `--verbose` to list each file it checks as `Checking: <path>`.
- depup does not follow `uses: ./path`. GitHub resolves `./` against the working directory at run time, which may differ from the given root. To update an action definition elsewhere, pass its directory, as in `depup --github-actions tools/setup`. Settings such as the waiting period are then resolved from that directory. Pass `--age` to use the same period as the repository root.
- If a directory or action definition in these locations is a link, or one directory holds both `action.yml` and `action.yaml`, depup exits with code `2` before changing any file. A partial run would leave references unpinned without telling you.
- A definition that has `runs.steps` but whose `runs.using` is not `composite` stays unchanged and is reported as `skipped: runs.using is not composite`. JavaScript and Docker action definitions have no references to pin.
- The usual [age settings](configuration.md) apply. For example, `--age 2w` requires both the GitHub Release and the commit to be at least two weeks old. With age enabled, a tag without a Release publication date (`published_at`) needs an age exemption, even if it is annotated. If no eligible stable version is available, the reference stays unchanged.
- Set `GITHUB_TOKEN` or `GH_TOKEN` for authenticated GitHub API requests. This mode skips OSV checks and does not run package managers.

### Job and service images

For public Docker Hub images, depup reads `jobs.<id>.container`, `jobs.<id>.container.image` and `jobs.<id>.services.<name>.image`. Preview the changes with `depup --github-actions --dry-run --diff`. The digests below are abbreviated.

```diff
-container: node:22
+container: node:22@sha256:…
-image: postgres:16
+image: postgres:16@sha256:…
```

- depup keeps the tag and checks it again on each run. It writes the digest of the entire index for multi-platform images. If the digest matches, there is no change. An omitted tag becomes `:latest` on first pin. A digest without a tag stays as written.
- The cooldown starts at the tag's last push on Docker Hub. If the tag is too recent or its push time is unknown, depup skips both initial pins and refreshes while the cooldown applies. GitHub repository exemptions and `--max-change` do not affect images.
- Pass the image name as written, without the tag or digest, to `--only` or `--exclude` (for example, `--only node` or `--exclude docker.io/library/postgres`).
- depup queries the [Docker Hub tag API](https://docs.docker.com/reference/api/hub/latest/operations/GetRepositoryTag/) anonymously. Expressions, aliases and other registries are skipped with a reason. An API failure or invalid digest leaves the affected value unchanged and produces exit code `2`.

## Git Submodules

Use `--submodules` to update initialized submodules recorded in `.gitmodules`. Give depup the repository root or a directory that contains the submodules you want to update. Use repository-relative paths for `--only` and `--exclude`. For example, `third_party/example` and `.\third_party\example\` select the same submodule. If any path matches no submodule in the target directory, depup reports all unmatched values and exits with code 2 before changing any checkout.

```bash
depup --submodules --dry-run --diff third_party
depup --submodules --only third_party/example
```

depup closes standard input for submodule Git commands. For `git ls-remote` and `git fetch`, it honors `GIT_SSH`, `GIT_SSH_COMMAND`, and the effective `core.sshCommand` of each submodule. If none is set, depup uses `ssh -o ControlMaster=no -o BatchMode=yes` so SSH fails promptly when a passphrase or host key confirmation is required.

depup checks up to four submodules in parallel, including during a dry run. It reports results in path order. When applying updates, it runs fetch and checkout one submodule at a time and rechecks the path, gitlink, working tree and tracking remote before making changes.

depup uses the remote's `HEAD` by default and honors `submodule.<name>.branch` in `.gitmodules`, with the parent repository's local Git configuration taking precedence. A branch value of `.` follows the parent repository's current branch. See [Git's submodule documentation](https://git-scm.com/docs/git-submodule).

On a branch, depup uses the submodule's local `branch.<name>.remote` setting, defaulting to `origin`. To keep tracking the same remote after detaching `HEAD`, depup saves the new commit ID and remote name in the submodule's local Git setting `depup.submoduleRemote` after verifying the checkout. It skips this write during dry runs and when `origin` is the only remote and there is no previous record.

With a detached `HEAD`, depup reports an error if the saved commit differs from the parent's recorded commit, the record is invalid, or the remote is gone.

If `HEAD` is detached and there are multiple remotes but no saved record, depup needs an explicit `submodule.<name>.branch` with a matching `branch.<name>.remote` in the submodule. Otherwise it skips the submodule. Tag mode ignores branch settings, so it always skips in this ambiguous case. To choose a remote, check out a branch at the commit recorded by the parent and configure that branch's remote before retrying.

To follow numbered releases, add `--submodule-tags`. The first command shows the selected tag and both commit IDs. The second applies the update.

```bash
depup --submodules --submodule-tags --only third_party/example --dry-run --diff
depup --submodules --submodule-tags --only third_party/example
```

depup compares three dot-separated numbers, so `3.10.0` wins over `3.9.99`. An optional `v` or `V` prefix is allowed. Hyphenated dates such as `2018-02-26`, prereleases and other suffixes are excluded.

For each submodule, depup checks the numbered tags that start with a four-digit year after removing the optional prefix. If all of them are valid dates, depup ignores them. If any is not a date, depup treats the whole series as versions. For example, when both `2024.3.0` and `2024.3.12` exist, depup prefers `2024.3.12`.

Both lightweight and annotated tags resolve to the commit they point to. This mode ignores the branch setting and skips the submodule if no remote tag matches.

The waiting period applies to both modes, including dry runs. The default is one week. The global `age` setting, `--age`, `--no-age` and project minimum release age follow the same precedence as for dependencies. By default, depup checks the resolved remote URL and commit, and the tag in tag mode, using the same dates and [age exemptions as Cargo Git dependencies](configuration.md#cargo-git-dependencies). It skips the submodule if it cannot verify the age or if the branch tip is too recent. For tags, depup tries the next lower version when a tag is too recent and checks up to 20 candidates.

With [`submodule_tag_age_fallback = true`](configuration.md#submodule-tags-without-a-github-release), depup can also check tags without a GitHub Release.

- On GitHub, a published Release still counts toward the waiting period. Only a 404 from the tag’s Release lookup allows Git dates alone. API errors, drafts and missing or invalid dates in a returned Release cause depup to skip the submodule.
- On other Git hosts, depup fetches the candidate tag into a temporary repository and checks the tag and commit IDs against the remote listing.
- For an annotated tag, depup uses the later of the tagger and committer dates. A lightweight tag has no creation date, so depup uses the committer date. Neither date establishes when the tag was pushed.

With `--submodule-tags`, pass `--max-change patch` or `--max-change minor` to limit the search to newer versions in the same minor or major series. An explicit `--max-change` (including `major`) requires one unambiguous version among remote tags pointing to the parent’s recorded commit. Without that option, the search is unrestricted by version, even if the global configuration sets `max_change`. Branch mode warns if you pass `--max-change`. Both modes warn if you explicitly request OSV options or `--include-pinned`, which do not apply to submodules.

depup skips uninitialized or dirty submodules, staged or locally changed pointers, and updates it cannot verify as fast-forwards. Dry-run leaves the submodule’s object database unchanged. If the target commit is missing locally, depup checks ancestry when applying the update.

depup checks out the new commit with a detached `HEAD`. It verifies both the commit and the working tree. If files or nested submodules still differ, depup reports a failure even if Git returned success. Review `.gitmodules` before running `git submodule update --init --recursive` inside the affected submodule. depup leaves this step to you.

Review the unstaged pointer changes with `git diff --submodule=log`, then stage and commit the desired paths in the parent repository. To initialize a missing checkout, run `git submodule update --init -- <path>` in the parent repository first.

## Ecosystem Details

This chapter is a reference. Look up your ecosystem when you need to know exactly which declarations depup reads and how it rewrites them; the shared rules are in [Version Specifiers and Rewriting](usage.md#version-specifiers-and-rewriting).

For `package.json` (including Bun catalogs) and `composer.json`, JSON-escaped section and package names are recognized when updating. Only string values directly inside a dependency section are rewritten; nested objects and arrays are left untouched. The original key spelling, whitespace, and line endings are preserved.

### Node.js

depup reads each npm version's publication date from the registry's `time` field. If the timestamp is missing or invalid, the version remains eligible when the age filter is off. When the filter is on and the missing date prevents an update, depup reports `release date unavailable for <version>`.

When updating an npm [x-range](https://github.com/npm/node-semver#ranges), depup keeps the operator, spacing, leading `v`, and wildcard spelling. With `2.3.4` available, `>=  v1.2.X` becomes `>=  v2.3.X`. An upper bound can come first. For example, `<3 >=1.x` becomes `<3 >=2.x` even if `3.0.0` is available. depup recognizes standalone `>1.x`, `<2.x`, and `<=2.x` but leaves them unchanged because they have no inclusive lower bound.

Only a wildcard in the numeric part of a version counts. In `>=1.0.0-next.1 <1.0.0-rc.x`, both `next.1` and `rc.x` are prerelease labels. An `x` in build metadata such as `+build.x.1` also belongs to the label.

In `package.json`, depup updates `dependencies`, `devDependencies`, `peerDependencies`, and `optionalDependencies`; `overrides` and other sections are left untouched.

Dependencies that the project configures to come from a registry other than the public npm registry are not processed (`non-public source`). A scope registry (`@scope:registry` in `.npmrc` or `.yarnrc`, `npmScopes` in `.yarnrc.yml`, `install.scopes` in `bunfig.toml`, or `registries` in `pnpm-workspace.yaml`) skips the packages of that scope, and a default registry override (`registry`, `npmRegistryServer`, or `install.registry`) skips every package whose scope is not explicitly set to the public registry. depup only queries registry.npmjs.org, so updating them could write the version of a same-named public package (dependency confusion). A mirror cannot be told apart from a private registry, so it is skipped too. depup reads these files from the manifest's directory up to the repository root (the run root outside a repository), not from the home directory or environment variables. A setting it cannot read or interpret, such as a URL using an environment variable, skips the dependencies it may affect (`source could not be verified`). An npm alias is judged by the scope of the package it refers to.

Versions with a non-empty `deprecated` message in npm registry metadata are excluded from update candidates, including prereleases and versions referenced by `latest`. An empty message clears deprecation. For non-string values, the flag follows npm's JavaScript truthiness (`null`, `false`, and zero are not deprecated). If no eligible version remains, depup skips the dependency and leaves its current version unchanged. If registry filtering removes every version, the existing skip reason is `fetch failed: no versions available`; this skip does not change the exit code.

depup accepts the legacy tilde spelling `~>` on its own and in comparator sets. It keeps the number of written segments in `~>1.2 <3` and the wildcard in `~> 1.2.X <3`. In `>=1.2.0 ~> 1.2.x`, only the first lower bound moves, so the second comparator still limits updates to the 1.2 series.

For npm partial comparators, `=1.2` and `=1` follow node-semver's partial-version rules instead of being treated as pinned exact versions: in node-semver, `=1.2` means any 1.2.x (`>=1.2.0 <1.3.0`). depup keeps the `=` operator and updates only the visible segment shape (`=1.2` → `=2.3`, `=1` → `=2`).

For npm comparator sets, depup supports bare partial lower bounds such as the `1.2` in `1.2 <2.0.0` and preserves the partial shape when updating the lower side (`1.2 <2.0.0` → `1.9 <2.0.0`).

node-semver's `HYPHENRANGE` accepts `XRANGEPLAIN` on both sides, so x-range endpoints such as `1.x - 2.x` are valid and updatable. Endpoints that depup rejects elsewhere (a digit after a wildcard like `1.x.3`, or a fully floating `*`) stay rejected.

For npm semver tokens, depup validates prerelease and build metadata identifiers before parsing them as updatable constraints. Identifiers with underscores (`1.2.3-rc_1`), empty identifier segments (`1.2.3-alpha..1`), and numeric prerelease identifiers with leading zeroes (`1.2.3-01`) are not processed, rather than being normalized into malformed `package.json` constraints.

Build metadata is stripped before the leading-zero prerelease check. SemVer allows build identifiers to contain hyphens and leading zeroes, so versions such as `1.0.0+2024-01` and `1.2.3+00` remain valid and updatable — only the prerelease segment is validated.

For Bun workspaces, depup parses and updates root `package.json` catalog definitions in both top-level `catalog` / `catalogs` and `workspaces.catalog` / `workspaces.catalogs`. Workspace package references such as `"react": "catalog:"` and `"jest": "catalog:testing"` are kept as catalog references; depup updates the shared catalog entry instead. pnpm catalogs defined in `pnpm-workspace.yaml` are not yet parsed as manifests, so `package.json` `catalog:` references backed by pnpm catalogs are not processed.

### Python

For each PyPI release, depup uses the latest upload time among files that have not been yanked. A wheel added later extends the waiting period for the whole release. If any of these files lacks a valid timestamp, the release date is unknown.

To keep an older minimum for library users while updating development dependencies, select one group by its full path in `pyproject.toml`.

```toml
[project.optional-dependencies]
client = ["httpx>=0.27.0"]

[dependency-groups]
dev = ["httpx>=0.28.0"]
```

```bash
depup --python-group dependency-groups.dev --only httpx --max-change patch --dry-run
depup --python-group dependency-groups.dev --only httpx --max-change patch
```

Both commands consider only the `dev` requirement. If the latest eligible patch is `0.28.1`, the second command writes `httpx>=0.28.1` and leaves `client` at `httpx>=0.27.0`. To update the other declaration, select `project.optional-dependencies.client`.

`--python-group` implies `--python`. It accepts one of the following paths. Use the exact group name, including case and any dots, without TOML quotes. Each manifest contributes only direct declarations at that path. Missing groups and `include-group` references contribute none.

| Declaration | Path |
|---|---|
| Project dependencies and extras | `project.dependencies`, `project.optional-dependencies.<name>` |
| Dependency groups | `dependency-groups.<name>` |
| Poetry | `tool.poetry.dependencies`, `tool.poetry.dev-dependencies`, `tool.poetry.group.<name>.dependencies` |
| PDM, Rye and uv | `tool.pdm.dev-dependencies.<name>`, `tool.rye.dev-dependencies`, `tool.uv.dev-dependencies` |

By default, depup compares declarations across all groups. With `--python-group`, it compares only declarations in the selected group. Identical requirements count as one update and depup rewrites every matching copy in scope. Package names compare case-insensitively, treating each run of `-`, `_`, or `.` as one separator. Each declaration keeps its own spelling. Different requirement text, extras, environment markers, or Poetry options still make the update ambiguous. Source checks always cover the entire file. A Poetry `path`, `git`, or `url` source excludes that package from PyPI lookups across groups.

Beyond PEP 621, PEP 735, and Poetry, depup also reads uv's legacy `[tool.uv] dev-dependencies` and PDM's `[tool.pdm.dev-dependencies]`. Dependencies routed through `[tool.uv.sources]` to a non-PyPI source (`workspace = true`, `git`, `path`, `url`, or an `index` other than `pypi`) are not processed, so a workspace member or custom index is never overwritten with a same-named PyPI package. Poetry multiline dependency tables (`[tool.poetry.dependencies.<name>]`, `[tool.poetry.group.<g>.dependencies.<name>]`) and TOML quoted keys (`"zope.interface"`, `"ruamel.yaml"`) are parsed and updated too (names containing a dot must be quoted in TOML).

In `[project]`, `[tool.rye]`, and `[tool.uv]` sections, depup rewrites only the `dependencies` / `dev-dependencies` arrays; metadata strings such as `name`, `description`, and `keywords` are never modified even if they look like PEP 508 specifiers. Python PEP 508 version lists may include a trailing comma, such as `>=3.5,<4,`; depup parses and preserves that comma when updating the lower bound. A single constraint with a trailing comma, such as `requests>=2.28,`, is handled as the constraint without the comma (`==1.2.3,` stays a pinned version), and the comma is kept. Poetry dependencies with a non-`pypi` `source` are not processed, including PEP 621 dependencies enriched by `tool.poetry.dependencies`, because depup only queries PyPI. Poetry's multiple-constraints array form (`foo = [{version = "<=1.9", python = ">=3.6,<3.8"}, {version = "^2.0", python = ">=3.8"}]`) is not processed either, because depup cannot safely rewrite an individual array element without per-element `requires_python` resolution.

A `pyproject.toml` that configures a non-PyPI default index — a Poetry `priority = "primary"` / `"default"` source, a uv `[[tool.uv.index]] default = true` or `[tool.uv] index-url`, or a PDM source overriding `pypi` — none of its dependencies are processed, and depup prints a warning once. depup only queries PyPI, so updating those dependencies would replace private packages with same-named public ones.

Python compatible release clauses follow PEP 440: `~=1.2` (= `>=1.2,<2.0`) and `~=1.2.3` (= `>=1.2.3,<1.3.0`) are treated as ranges with an upper bound, so updates stay within the compatible range (`~=1.2.3` stays in the 1.2 series, `~=1.2` stays in the 1.x series) and preserve the original segment count (`~=1.2` → `~=1.9`; writing `~=1.9.0` would narrow the upper bound to `<1.10.0`). A pre-release or post-release lower bound such as `~=5.0rc1` (= `>=5.0rc1, ==5.*`) is rewritten with the same number of release segments (`~=5.2`). The invalid single-segment form `~=1` is not processed.

PEP 440 prefix matching is accepted only for release-segment `==` / `!=` specifiers such as `==1.2.*` and `!=1.2.*`. Invalid prefix forms such as `>=1.0.*`, `~=1.0.*`, `==1.0a1.*`, `==1.0.post1.*`, and `==1.0+local.*` are rejected at parse time and not processed. Arbitrary equality (`===1.0.*`) remains an exact pinned specifier, not prefix matching.

In Poetry's `[tool.poetry.dependencies]`, a bare version string without an operator (`requests = "2.28.0"`) is an exact pin — Poetry's official "Exact requirements", equivalent to `==2.28.0`. depup parses it as an exact/pinned dependency for both the simple form and inline tables (`{ version = "1.26.0", optional = true }`), so it is handled just like an explicit `==2.28.0` (skipped as `pinned`, updatable with `--include-pinned`) and is rewritten without adding an operator (`4.2.1` → `5.0.0`). This bare-exact interpretation applies only in the Poetry context; pip / PEP 508 requirements still require an operator, so a bare version there is not accepted.

PEP 440 local versions (the `+` label) are handled as Python-specific version semantics rather than semver build metadata. Exact and exclusion specifiers keep their local labels when parsed but are never rewritten (`torch==2.1.0+cu121`, `!=1.0+local1`); when a newer version exists, they are skipped with `parse error: constraint cannot be updated safely`. A local label names a separate build made from the same public version (`cu121` targets CUDA 12.1), so advancing only the public version would point at a build that does not exist. Python candidate ordering treats local versions as newer than the same public version (`1.0+local > 1.0`) and compares local segments per PEP 440 (`1.0+1 > 1.0+abc`, `1.0+abc.2 > 1.0+abc.1`). Ordered and compatible specifiers with local labels, which PEP 440 does not permit (`>=1.0+local`, `~=1.0+local`, `>=1.0+local,<2.0`), are not processed.

PEP 440 prerelease versions are detected and removed from the candidates by default even when written without a separator (e.g., `2.0.0rc1`, `1.0rc1`, `1.0.0a1`), so a stable dependency is never accidentally bumped to a release candidate. Post-releases (`1.0.post1`) compare as newer than the corresponding release, and epochs (`1!2.3`) take precedence in comparison. A post-release attached to a prerelease (`1.0a1.post1`) is also recognized as newer than the underlying prerelease (`1.0a1 < 1.0a1.post1 < 1.0`), so users tracking an alpha can still pick up its post-release fixes.

### Rust

In `Cargo.toml`, dependency updates are limited to dependency tables such as `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`, `[workspace.dependencies]`, and target-specific dependency tables; metadata tables are left untouched.

An inline table may span several lines, for example when its `features` array is split across lines or when it uses the newlines that TOML 1.1 allows inside inline tables. depup still rewrites its `version` and its git `tag`. A closing brace inside a comment or string does not end the table. If a dependency is named `version`, updating it leaves the `version` fields of other dependencies intact.

Cargo renamed dependencies such as `alias = { package = "actual-crate", version = "1" }` are fetched by the real package name and written back through the manifest key. `--only` and `--exclude` accept either name.

Operator wildcards allow spaces after the operator, such as `= 1.*`, `^  1.x`, and `~ 1.2.X`. Updates preserve those spaces, the operator, and the wildcard positions. Tabs and Unicode whitespace after the operator are not accepted for these Cargo wildcards.

A dependency is often declared in `[dependencies]` and again in `[dev-dependencies]` to add `features` for tests. When such declarations point to the same source — the same crates.io version requirement written the same way, or the same git URL and reference — depup treats them as one dependency: it looks the dependency up once, shows one update, and rewrites every declaration. The version requirement is compared as written, so `"1.0"` and `"^1.0"` count as different. Declarations that differ in version requirement, git URL or reference, the `version` written beside `git`, or the `package` they point to are not combined, and an update to them is refused as ambiguous.

Path dependencies (`{ path = "../common" }`) are not processed, even when they also declare a `version` for publishing, because they resolve to the local crate. Dependencies that point at a registry other than crates.io — a non-`crates-io` `registry = "..."` or any `registry-index = "..."` — are not processed either, because depup only queries crates.io.

Crate versions and publication dates come from the [official sparse index](https://doc.rust-lang.org/cargo/reference/registry-index.html), the same source Cargo uses. The sparse index can be fetched concurrently: depup fetches versions for up to 16 dependencies at a time, across manifests, and fetches up to eight crates from crates.io at once. When the index cannot be fetched, or its content cannot settle the version list (for example, a non-yanked version without a publication date), depup uses the crates.io API, limited to one request per second, retries included. When the global `[age_exempt]` setting lists publishers, depup fetches the list only from the API, which reports who published each version. Index publication dates have one-second precision. With `owners` in `[age_exempt.crates-io]`, depup checks ownership when the cutoff can affect a release, under the same API rate limit.

With `--age` enabled, depup resolves Cargo Git branches and tags with `git ls-remote` and checks dates through the GitHub API.

- A GitHub tag requires a GitHub Release with a `published_at` date. depup uses the latest of the publication date, the committer date and, for an annotated tag, the tagger date.
- For a branch, the default branch or a pinned revision, GitHub must report `commit.verification.verified = true` and a `verified_at` timestamp. depup uses the later of the signature verification time and the committer date. Verification time does not establish when a commit first appeared on a branch.
- Git timestamps alone can be backdated. depup treats dates on other hosts and missing GitHub evidence as unknown and skips the update. See [Cargo Git exemptions](configuration.md#cargo-git-dependencies) to allow exceptions.

| Reference | Behavior |
|-----------|----------|
| `tag` | Check up to 20 newer stable semver tags in descending order. Try the next tag if a release is too recent. Stop the update if its age is unknown. If the newest stable tag exceeds `--max-change`, skip the dependency with `max-change=<LEVEL>` before checking dates |
| `branch`, or none (default branch) | Reported as updated when the eligible remote head differs from the commit recorded in `Cargo.lock`, or when none is recorded. `Cargo.toml` stays as written; the new commit is picked up only when `--install` runs `cargo update`, and without `--install` nothing is written |
| `rev` | Keep the hash pinned even with `--include-pinned`. Report a recent commit or one whose age cannot be verified |

Tag updates are limited to the same dependency tables as version updates and to `[patch.<registry>]` / `[patch.<registry>.<package>]`, and they preserve single or double quotes in both inline and multiline tables. depup skips OSV checks for Git dependencies. A failed `git ls-remote` skips the dependency without changing the exit code. `git ls-remote` never asks for credentials or a host key confirmation on the terminal: unless `GIT_SSH`, `GIT_SSH_COMMAND`, or `core.sshCommand` sets how ssh runs, depup uses `ssh -o BatchMode=yes`, so a remote that needs such a prompt fails right away.

A Cargo `=` requirement with fewer than three numeric parts, such as `=1.2` or `=1`, is a partial comparator as in npm: the semver crate reads `=1.2` as any 1.2.x (`>=1.2.0, <1.3.0`). depup treats it as a range rather than a pinned exact version and keeps the visible segment shape when updating (`=1.2` → `=1.4`), also when it is the lower bound of a range such as `=1.2, <1.5`. `=1.2.3` stays pinned.

Cargo comparison ranges may contain more than two comma-separated requirements, for example `>=1.0, <2.0, >=1.0.100`. Mixed multi-requirement constraints that combine caret/tilde/wildcard with comparators, such as `^1.2.2, <1.5`, are validated with `semver::VersionReq` and detected as ranges. Mixed constraints without an upper bound, such as `>=1.2.3, ^1.3`, cannot be rewritten safely and are skipped.

#### Requirements Between Direct Dependencies

Cargo locks one version of a crate per semver-compatible series (`0.3.x`, `1.x`, and so on) in each workspace, so the direct dependencies of a workspace have to agree with each other. depup selects each update on its own, so before writing, it checks the selected updates of each Cargo workspace together, also with `--dry-run`. It checks two kinds of requirements:

- **Requirements of published releases.** A dependency pinned to one release with `=x.y.z` (updated only with `--include-pinned`) brings in exactly that release, so depup reads that release's dependencies from the crates.io sparse index. When the version check has already fetched the index entry for a pinned crate, depup reuses the dependency data from that response. For example, `gpui-base 0.10.0` requires `gpui-pre = "=0.3.12"`. Updating `gpui-base` from `=0.8.0` to `=0.10.0` and `gpui-pre` from `=0.3.9` to the newest `=0.3.13` would leave Cargo unable to resolve the workspace.
- **Other declarations of the same crate.** When a crate is declared in several places of the workspace and one of the requirements has an upper limit (`=`, `~`, `<`, `<=`, or a wildcard), the requirements must hold together. For example, updating `solo = "1.0"` in one member to `1.1` conflicts with `solo = "=1.0.0"` in another member, because both are in the 1.x series.

When the selected updates conflict, depup gives the newer release of the dependent (the crate whose release brings in the requirement) priority, and moves the other update to the newest version that satisfies every requirement and still passes the same filters (the age filter, the OSV check, `--max-change`, and the rest). In the example above, `gpui-base` goes to `=0.10.0` and `gpui-pre` to `=0.3.12`. If the dependent's newest release cannot be combined with the others, depup tries its older releases that the filters allow, newest first, up to 16 per declaration. A dependency for which no combination works stays at its current requirement.

The text output explains both cases even without `--verbose`. A lowered update is followed by a line such as:

```text
↳ Cargo requirements exclude 0.3.13 (gpui-base 0.10.0 requires gpui-pre =0.3.12)
```

A dependency that stays at its current version is reported after the manifest's updates. In this example, `gpui-base` was excluded with `--exclude`, so it stays at `=0.8.0`:

```text
gpui-pre remains at 0.3.9: Cargo requirements exclude 0.3.13 (gpui-base 0.8.0 requires gpui-pre =0.3.9)
```

With `--verbose`, such a dependency is also listed under `held by Cargo requirements`. The JSON output carries the same explanation in a `cargo_requirement` object (see [When a Dependency Is Not Updated](usage.md#when-a-dependency-is-not-updated)).

The check covers only what Cargo would certainly reject:

- Only a declaration pinned with `=x.y.z` brings in the requirements of a published release. With a range, depup cannot know which release Cargo will select.
- Of a release's dependencies, depup uses the normal and build dependencies, including target-specific ones. Development dependencies, optional dependencies (used only when a feature enables them), and dependencies from another registry are not used.
- Conflicts that the manifests already had before the run, and conflicts among transitive dependencies, are left to Cargo.
- Crates replaced with `[patch]` or `[replace]` are not checked, because their requirements come from the replacement rather than from crates.io.
- An entry of `[workspace.dependencies]` counts only when a member inherits it with `workspace = true`.
- A yanked version can satisfy a requirement only when it is already in `Cargo.lock`, as in Cargo.
- In a Tauri project, the `tauri` crate is neither lowered nor held outside the major.minor that [Tauri Version Synchronization](#tauri-version-synchronization) selected.

depup finds the manifests of each workspace with `cargo locate-project --workspace`, which only reads manifests, with network access turned off. It runs the command only when a requirement could affect a selected update.

### Go

`go.mod` has no range syntax such as `^` or `~` and only holds exact versions, so depup does not read an exact Go version as an intentional pin. Go dependencies without a `// pinned` comment are updated regardless of `--include-pinned`. To keep one, add `// pinned` to the end of its line; it is then skipped as `pinned` unless `--include-pinned` is given. The word is recognized anywhere in the comment, so `// indirect; pinned` works too.

Versions listed in Go `exclude` directives are removed from the candidates; the directives themselves are not rewritten. Versions retracted by the upstream module's latest `go.mod` are also removed, including closed retract ranges. For modules without tagged versions, depup falls back to the Go Proxy `@latest` endpoint.

When the age filter is active, depup checks release dates in candidate order. If it finds no update, it also checks the current version when needed to tell whether it is up to date or too recent. It uses the later of the commit time (`Time` in `.info`) and the Go proxy’s `Last-Modified` header for `.mod`. This keeps a new tag on an old commit from qualifying too early. If either date is missing or invalid, or the date lookup returns 404, depup skips that version. Other request failures stop the check for that dependency. With the age filter off, depup skips date lookups and still reads `go.mod` for retractions and `+incompatible` filtering.

If the current Go requirement ends in `+incompatible`, depup keeps newer `+incompatible` tags as candidates and still checks retractions. For other requirements, once a `+incompatible` version is reached in semver order, it and everything above it are removed from the candidates if the preceding compatible version has a real `go.mod` (not one synthesized by the Go proxy). Without this, a module like `github.com/libp2p/go-libp2p` would be "updated" from `v0.49.0` to a 2018-era `v6.0.23+incompatible`, and because that version still builds, the mistake would go unnoticed.

Modules replaced by a `replace` directive are not processed, because updating the `require` alone would stop the `replace` from matching and silently drop the local patch. A `replace` without a version covers every `require` of that module, and a versioned `replace` covers only the `require` with the same version.

For `go.mod`, depup treats block endings with trailing comments such as `) // direct deps` as normal block endings when parsing and updating `require`, `replace`, and `exclude` blocks.

Quoted `go.mod` module paths and versions, such as `require "golang.org/x/text" "v0.14.0"`, are parsed and updated while preserving the quotes.

`go.mod` updates preserve the original LF or CRLF line endings in both single-line and block `require` declarations.

### Ruby

A RubyGems version needs a non-yanked generic `ruby` gem to be a candidate. depup uses the latest upload across all non-yanked platforms for that version. A missing or invalid timestamp on any of them makes the release date unknown.

When a Gemfile pairs `~>` with an explicit upper bound, depup keeps the number of segments in the lower bound. For example, selecting `2.3.4` changes `gem 'example', '< 3', '~> 1.2'` to `gem 'example', '< 3', '~> 2.3'`.

Gemfile declarations can use either the common Ruby DSL form (`gem "rack", "~> 3.0"`) or parenthesized method-call form (`gem("rack", "~> 3.0")`). Both forms are parsed and updated while preserving the original call style. When the same gem is declared in multiple places (for example both at the top level and inside a `group :test` block), depup refuses the ambiguous write.

Gemfile compound constraints such as `gem "pg", ">= 0.18", "< 2.0"` are parsed and updated. depup advances only the inclusive lower bound and writes it back across the original arguments, preserving their count, order, quote style, spacing, parenthesized call form, and trailing conditional modifiers. The comparison baseline is the inclusive lower bound regardless of the order the constraints are written in, so `gem "pg", "< 2.0", ">= 0.18"` is compared against `0.18`. If the rewritten constraint cannot be split back into the original number of arguments (for example when one argument itself contains a comma), depup reports an error instead of applying an unsafe edit. Exclusion constraints such as `gem "rack", "!= 2.2.4"` are skipped, because replacing part of them can change their meaning.

The following Gemfile declarations are not processed:

- Gems whose version comes from a Ruby constant or expression, such as `gem "rake", Pins::RAKE` or `gem "rack", rack_version`.
- Gems that point to a non-registry source without a version (`git:`, `github:`, `bitbucket:`, `gist:`, `path:`, `source:`), because they are not RubyGems registry dependencies. The hash-rocket spelling (`:git => '...'`) is recognized as well.
- Gems declared inside `git ... do` / `github ... do` / `path ... do` / `source ... do` blocks, for the same reason.
- Declarations whose arguments continue on the next line (`gem "devise",`), because that line alone cannot determine the version.

If a gem with `git:` or a similar option explicitly includes a version, depup treats it as Bundler's gemspec constraint and parses and updates it while preserving the source option. Gems inside ordinary blocks such as `platforms` and `install_if` are processed like any other gem. Inline `group:` / `groups:` options are used to classify development dependencies.

Custom Bundler git source shorthands registered with `git_source(:name) { ... }` (for example `gem 'rails', stash: 'forks/rails'`) follow the same rules as the built-in `git:` / `github:` shorthands: a declaration without a version is a non-registry dependency and is not processed.

### PHP

In `composer.json`, depup updates `require` and `require-dev`; sections such as `replace`, `provide`, and `conflict` are left untouched. Composer accepts explicit equality (`=1.2.3`, `==1.2.3`), and depup preserves the operator when updating. Constraints using the `<>` exclusion spelling (`<>1.2.3`) are parsed but skipped rather than rewritten ([Constraints Left Unchanged](usage.md#constraints-left-unchanged)).

When checking package sources, depup ignores a leading UTF-8 BOM in the project’s `composer.json` and in each `path` repository’s `composer.json`.

For Composer dependencies, depup checks the minimum release age against Packagist’s `published-time`. A tag on an old commit can have a recent publication date. If `published-time` is missing or invalid, depup treats the date as unknown and excludes that version while the age filter is active. It never falls back to the commit timestamp (`time`).

Dependencies that a repository other than Packagist may supply are not processed (`non-public source`). When `repositories` disables Packagist (`"packagist.org": false`), every dependency is skipped; `package` and `path` repositories skip the packages they define (including `provide` and `replace`); other repositories (a private `composer` repository, `vcs`, `artifact`, and so on) skip the packages matching `only`, the packages not matching `exclude`, or every dependency when neither filter is set. depup only queries Packagist, so updating them could write the version of a same-named public package. `canonical: false` does not change this. A repository setting depup cannot interpret skips every dependency (`source could not be verified`). The global Composer configuration is not read.

Composer platform packages such as `php`, `hhvm`, `ext-*`, `lib-*`, and Composer API packages are not processed. Inline aliases such as `1.0.0 as 1.1.0` are not processed either, because overwriting them with the registry's latest version would break the alias declaration.

Composer/Packagist accepts 1-4 segment numeric versions per `composer/semver`'s `VersionParser`, so depup parses and updates four-segment versions like `1.2.3.4`, `^1.0.0.0`, `~3.4.5.6`, and `1.0.0.*`, while forms with five or more segments are invalid and not processed.

Composer modifiers may omit the separator or use `.` / `_` (`composer/semver` allows `[._-]?`), so depup treats `5.0.0alpha3`, `1.0.0.RC1`, and `1.0.0_beta1` as prereleases and `2.2.1p1` / `2.2.1pl1` / `2.2.1patch1` as patch aliases that sort above the base version. Both forms occur on Packagist today (`nikic/php-parser` publishes `5.0.0beta1`; `laminas/laminas-diactoros` ships security patches as `2.2.1p2`).

Composer rejects the `~>` operator (`Invalid operator "~>"`), so for PHP a `~>` constraint is not processed, rather than being rewritten into a constraint Composer cannot read. Node accepts `~>` because node-semver defines it as valid.

### Java (Gradle)

For Gradle dependencies, depup reads artifact-level `maven-metadata.xml` from Maven Central, Google Maven, or the Gradle Plugin Portal. Built-in repository declarations in the nearest `settings.gradle` or `settings.gradle.kts` determine the order: `dependencyResolutionManagement` for libraries and `pluginManagement` for plugins. Without settings, depup tries Maven Central, Google Maven, then the Plugin Portal. depup combines the version lists from all configured repositories and removes duplicate version strings. For each version, the first repository listing it supplies the POM `Last-Modified` header used by the age filter. A repository returning 404 is skipped; other HTTP failures, invalid XML, or mismatched coordinates fail the entire fetch rather than return a partial list. If an exact current version is absent from repository metadata, depup reports a fetch failure. A missing or invalid date fails the fetch when depup needs that date. For example, if the waiting period is disabled and `--max-change minor` rules out the only newer version, depup reports the change limit without fetching the POM for that version.

Built-in repository declarations accept both calls (`google()`) and configuration blocks (`google { content { ... } }`) for Google Maven, Maven Central, and the Plugin Portal. Repository order is preserved and duplicate declarations are queried once. The `content` filters are not evaluated by depup.

Gradle rich version declarations using `strictly`, `require`, `prefer`, and `reject` are parsed in dependency blocks such as `implementation("org.slf4j:slf4j-api") { version { ... } }`. String notation shorthand supports exact, dynamic-prefix, and range constraints, including `group:name:1.2.3!!`, `group:name:5.3.+!!`, `group:name:[1.7, 1.8[!!`, and a strict range with a preferred version such as `group:name:[1.7, 1.8[!!1.7.25`. When `strictly` or `require` declares a range and `prefer` declares the selected version, depup keeps the range as the upper-bound constraint and updates the `prefer` value. Versions listed with `reject` are removed from the candidates, including dynamic rejects such as `2.+` and ranges such as `[1.5,1.9)`.

Gradle declaration wrappers are supported: `platform(...)`, `enforcedPlatform(...)`, and `testFixtures(...)`. BOM declarations such as `implementation platform('com.google.cloud:libraries-bom:26.1.0')` and `testImplementation(platform("org.junit:junit-bom:5.10.0"))` are parsed and updated, and the surrounding configuration name is still used for the dev/production classification.

Gradle variables declared with `ext.<name> = '...'` / `project.ext.<name> = "..."` are resolved alongside `ext { ... }` blocks, and qualified references such as `${Versions.retrofit}` resolve by their final segment. A short name defined more than once with different values is not resolved, so dependencies that reference it are not processed; this avoids picking up the wrong object's value.

Gradle version catalogs under `gradle/*.versions.toml` are detected as Java manifests. depup parses `[libraries]` entries written as `alias = "group:name:version"`, `module = "group:name"`, `group` / `name` / `version`, and `version.ref`; referenced `[versions]` entries are updated in place. Rich version tables with `strictly`, `require`, `prefer`, `reject`, and `rejectAll` follow the same candidate rules as Gradle build files. In a `[versions.foo]` table, depup updates the selected key and leaves assignments in comments untouched. `[plugins]` entries resolve through their plugin marker artifacts (`<id>:<id>.gradle.plugin`) and preserve inline versions or `version.ref` when updated.

depup accepts whitespace inside TOML headers such as `[ libraries ]` and `[ libraries . junit ]`. Updates preserve the header and any trailing comment.

An alias can be a bare key (`junit`) or a quoted key (`'junit'` or `"junit"`). For example, in `'junit' = 'junit:junit:4.13.2'`, depup changes only the version and preserves the quotes around both the alias and the value.

Aliases with the same Maven coordinates and the same `version.ref` count as one dependency, even when a library and a plugin both declare the plugin marker. depup updates a shared `[versions]` entry once, and only if every dependency that uses it can update to the same version. If aliases for the same coordinates use different references, depup protects every referenced entry from updates by other aliases as well.

The `gradle/wrapper/gradle-wrapper.properties` distribution URL is updated from Gradle's official version list. As with other prereleases, release candidates and milestones are chosen only when the Wrapper already points to a prerelease, so a Wrapper on a release candidate moves to the final release once it is out. Snapshots, nightlies, and broken releases are never used. The `-bin` or `-all` URL shape and line endings are preserved. When `--install` updates the Wrapper, depup runs `./gradlew wrapper --gradle-version <version>` twice before the dependency task to refresh the scripts and JAR (`gradlew.bat` on Windows). For example, if `.depup` lists `android`, depup runs the local Wrapper inside `android`. depup skips custom distribution URLs. When a Wrapper with an official URL sets `distributionSha256Sum`, depup reports the checksum as the reason for skipping. This also applies with `--include-pinned` and leaves the exit code unaffected. Only `gradle/wrapper/gradle-wrapper.properties` is read as the Wrapper: a `distributionUrl` setting in a build script, such as in the `wrapper` task, is not treated as the Wrapper, and the script's dependencies are detected as usual. When updating Android Gradle Plugin, check the selected Gradle Wrapper against the [official compatibility table](https://developer.android.com/build/releases/about-agp).

In top-level `plugins { ... }` blocks in Gradle build scripts, depup updates literal declarations such as `id("com.android.application") version "9.1.1"` and Groovy `id 'org.springframework.boot' version '3.0.0'`. It looks up the plugin marker through the same repositories as catalog plugins. The version literal is updated in place, including when `apply false` is present.

For Gradle string notation, depup preserves classifier and extension suffixes such as `:resources@zip` or `@aar`, and ignores declarations that appear only in `//` line comments or `/* ... */` block comments. Gradle version catalog updates preserve the original TOML string or table shape where the version is declared.

Dependencies whose version is a `-SNAPSHOT` / `.SNAPSHOT` version (`1.2.3-SNAPSHOT`, `1.2.3-SNAPSHOT!!`, `[1.2.3-SNAPSHOT]`) are not processed. A snapshot is a moving reference that resolves to the newest timestamped build on every resolution, so rewriting it to a fixed release would silently change what the build uses. Stable qualifiers such as `.Final`, `.RELEASE`, `-jre`, and `-SP1` are still updated.

For Maven artifacts that ship multiple builds under the same coordinates, depup keeps the current build target, such as `-android`, `-jre`, `.jre8`, `-jdk5`, `-groovy-3.0`, or `-0.6.x-compat`. With an unqualified current version, depup prefers the unqualified build of each release when available. For example, it selects `0.9.1` over `0.9.1-0.6.x-compat`.

Gradle coordinates declared inside `resolutionStrategy { force ... }`, `constraints { }`, and `dependencySubstitution { }` are not processed. They restate a version that is declared elsewhere, and treating them as separate declarations would make the coordinate ambiguous and block the update.

JVM milestone releases are treated as prereleases and are removed from the candidates while the current version is stable: `4.0.0-M1`, the legacy Spring Boot dot form `2.0.0.M1`, and the spelled-out `-milestone1`. Without this, a project on `assertj-core 3.24.2` would be bumped to `4.0.0-M1`, `junit-bom 5.10.0` to `5.13.0-M3`, and `spring-core 5.3.23` to `7.0.0-M6`. Detection is limited to tokens where `m` is immediately followed by digits, so stable JVM qualifiers (`.Final`, `-jre`, `-android`, `.RELEASE`, `.GA`, `-SP1`) and identifiers like `-macos1` are never misclassified. As with other prereleases, a project already on a milestone keeps milestone candidates so it can advance to the next one.

### NuGet

`depup --nuget --dry-run --diff` checks the current directory and directories listed in `.depup`. It reads literal versions on `PackageReference` in `.csproj`, `.fsproj`, `.vbproj` and `.vcxproj`, and on `PackageVersion` in `Directory.Packages.props`. Both a `Version` attribute and a child element work.

```xml
<!-- Example in a project file -->
<PackageReference Include="Newtonsoft.Json" Version="13.0.3" />
<!-- With central management, put the version in Directory.Packages.props -->
<PackageVersion Include="Newtonsoft.Json" Version="13.0.3" />
```

For central management use an unversioned reference in the project. depup updates only the declaration that carries the version. Add nested project and central manifest directories separately to `.depup`. Bare MSBuild versions are minimum versions. Bracket pins such as `[1.2.3]` require `--include-pinned`. Use `nuget update` for legacy `packages.config` projects so the assembly references change too. Ranges, floating versions, properties, ambiguous or conditional declarations, and overrides are left alone. If `Version` or `VersionOverride` is ambiguous, depup skips the affected package and continues with the others. It also skips an ID used in both `Include` and `Update` in the same file, ignoring case. depup does not run MSBuild or restore NuGet lock files, even with `--install`.

depup checks listed versions on nuget.org. It excludes all deprecated versions, including those marked `CriticalBugs` or `Legacy`. If every version is deprecated, depup leaves the dependency unchanged.

depup inspects the project and ancestor `Directory.Build.props`, `Directory.Build.targets` and `Directory.Packages.props` up to the repository root. With `NuGet.Config`, only a `<clear />` followed by public nuget.org sources and no other feed mappings is accepted. Arbitrary imports and user settings are not evaluated.

For native distribution, an optional depup-specific `DepupSha256` child on a versioned item keeps a checksum list in sync. Each line contains 64 hexadecimal digits, whitespace and a case-sensitive path in the archive. Use `.` for the required archive checksum. On update, depup downloads the selected package, computes the checksums without extracting to disk, and changes them with the version. Both the download and the combined uncompressed files are limited to 64 MiB each. A missing file or a failed download prevents that update. Verify publisher identity separately before distributing binaries.

### Swift

Only dependencies on GitHub URLs with a version requirement are processed. Non-GitHub URLs and `branch:` / `revision:` requirements are not processed, and neither are Swift Package Registry `id:` dependencies (`.package(id: "scope.name", ...)`), because the registry API adapter is not implemented yet (support is planned).

- URLs: HTTPS, scp-style SSH (`git@github.com:owner/repo.git`), standard SSH (`ssh://git@github.com/owner/repo.git`), and GitHub's SSH over port 443 (`ssh://git@ssh.github.com:443/owner/repo.git`) are accepted.
- Tags: both `v1.2.3` and `V1.2.3` are recognized. `Package.swift` version requirement strings are validated as strict SemVer (`X.Y.Z`, no leading zeroes).
- depup ignores `.package(...)` examples in comments and Swift strings, including raw and multiline strings.
- depup reads up to 50 pages of 100 GitHub tags per Swift package. This lets it find releases even after thousands of snapshot tags. If GitHub still lists a next page, depup reports `GitHub tag list truncated` and leaves the dependency unchanged.
- The tag list has no dates, so the age filter looks up the `published_at` of the tag's GitHub Release. Without a published Release, even an annotated tag has an unknown date. When several tags name the same version (`1.2`, `v1.2.0`, `1.2.0`), depup uses the tag SwiftPM would pick. It prefers more dot-separated parts, then the tag without a `v` prefix. If two tags still rank equally (`1.2.0` and `V1.2.0`), the version has no date. See [Age Filter](usage.md#age-filter).
- Because SwiftPM follows Semantic Versioning 2.0.0, depup parses and updates versions with prerelease identifiers (`1.0.0-beta.1`), build metadata (`1.0.0+build.123`), or both (`1.0.0-rc.1+sha.abc`).
- `.package(...)` declarations with trailing arguments such as `traits: [...]` (SPM 6.1) or `moduleAliases: [...]` are parsed; only the version requirement is replaced, and the other arguments are preserved.
- Dependencies that appear inside `//` line comments or `/* ... */` block comments are ignored.

### mise

Tool versions declared in [mise](https://mise.jdx.dev) config files go through the same workflow as every other language (detect → parse → judge → write). Version lists come from `mise ls-remote <tool> --json`, so every backend mise supports (core / aqua / ubi / asdf / `npm:` / `cargo:` / `go:` / `pipx:` …) works out of the box. On Windows, version lookup also works with `.cmd` and `.bat` shims on `PATH`.

depup does not answer mise's confirmation prompts or set `MISE_YES`. If `mise ls-remote` reports an untrusted configuration, depup skips that manifest and prints one warning on stderr, even when several tools are affected. Review the configuration and run `mise trust` only if you trust it. Other failures, including prompts to install a plugin, are still reported per tool. These rules also apply to `--dry-run`.

#### Files

`mise.toml`, `.mise.toml`, `mise/config.toml`, `.mise/config.toml`, `.config/mise.toml`, `.config/mise/config.toml`, `.tool-versions`

`mise.local.toml` (personal local override, usually gitignored) and `mise.<env>.toml` (per-environment overlay) are not updated, so depup never rewrites a single environment behind your back. Explicit ages in local files and active `MISE_ENV` overlays are still read so their constraints are not weakened.

#### Version Specifiers

| Form | Example | Handling |
|------|---------|----------|
| Exact | `node = "26.7.0"` | Updated to the latest version |
| Prefix | `node = "26"` / `"26.7"` | Segment count preserved (`26` → `27`, `26.7` → `26.8`) |
| Explicit selector | `go = "prefix:1.19"` | `prefix:` preserved (`prefix:1.24`) |
| Vendored | `java = "temurin-21.0.5"` | Stays within the same vendor (`temurin-21.0.9`) |
| Tag with a `v` prefix | `shellcheck = "v0.10.0"` | Preserves the original spelling (`v0.11.0`) whether or not the backend includes `v` |
| OTP build | `elixir = "1.20.5-otp-28"` | Only considers builds for the same OTP release (`-otp-28`). A version without an OTP suffix stays unsuffixed |
| Inline table | `python = { version = "3.13", virtualenv = ".venv" }` | Only `version` is rewritten; other options are preserved. The table may span several lines |
| Table form | `[tools.terraform]` + `version = "1.15.0"` | Same as above |
| Floating | `latest` / `lts` / `system` | Not processed — there is no fixed version to update |
| Non-version | `ref:master` / `path:./shfmt` / `sub-2:lts` | Not processed |
| Multiple versions | `python = ["3.12", "3.13"]` | Not processed — there is no single version to rewrite |

Most of the 3000+ entries `mise ls-remote java` returns carry a vendor prefix (`temurin-`, `graalvm-community-`, `zulu-`, …). depup only considers candidates with the same prefix as the current value, so a project on `temurin-21` is never rewritten to `zulu-27`.

When the project's `pyproject.toml` declares `[project].requires-python`, depup checks mise's Python candidates against that PEP 440 constraint, including with `--mise` or `--install`. For example, `>=3.14,<3.15` allows an update from `3.14.10` to `3.14.11` and excludes `3.15.2`. If no newer compatible release is available, depup keeps the current setting. For a partial selector such as `3.14`, the latest release that selector would resolve to must also satisfy the constraint.

In a `.depup` monorepo, the selected Python release must satisfy `requires-python` in every listed subproject that inherits it. A Python declaration in the subproject or an intermediate mise configuration (including `.tool-versions`) gives that subtree its own interpreter.

Only the `[tools]` section is rewritten; identically named keys under `[settings]`, `[env]`, `[tasks]`, or `[alias]` are untouched. Quote style (`"` / `'`), trailing comments, CRLF line endings, and the column alignment of `.tool-versions` are all preserved. A tool version in a single-line inline table also keeps its triple quotes, as in `node = { version = """26.7.0""" }`.

Tool declarations inside multiline task strings are ignored. Triple-quote markers inside ordinary strings or comments do not hide subsequent `[tools]` declarations.

#### Node package manager versions

When depup updates an exact npm, pnpm, Yarn, or Bun version in a mise config, it also updates the matching top-level `packageManager` field in the project's `package.json`. Both `bun` and `core:bun` in mise match `bun@…`.

This also covers detected child projects, such as directories listed in `.depup`. Before writing, depup runs `mise ls --current --json` in each child with a potentially outdated pin. It updates the pin only if mise identifies the parent config as the source for that manager. A nearer config or an environment override takes precedence. If the command fails or returns invalid JSON, depup warns and leaves that child's pin alone.

Synchronization applies with `--mise` and appears in `--dry-run --diff` and in the JSON `package_manager_syncs` array. With `--install`, the mise change and all pins synchronized from it share one recovery unit.

When a pnpm pin changes, depup reads the original dependency graph before updating the pin. If the project already has a pnpm lockfile and its Node dependencies need no updates, depup runs `pnpm --version` to record the new package manager in the lockfile.

With `--install`, `mise install` runs before the Node install of each project under the updated config's directory that uses the updated package manager, even if its `package.json` has no `packageManager` field. depup then asks mise which version applies in the project directory (`mise ls --current --json`). When the updated declaration applies, depup uses the executable reported by `mise which` for the install and for the later lockfile reads, audits, and verification, and puts its directory first on `PATH` for the install commands. On Windows, it uses the launchable file with that name in the same directory, such as `npm.cmd`. A stale package manager left on depup's own `PATH`, as under `mise exec -- depup` or a `PATH`-based `mise activate`, therefore never handles the new pin. If mise has not installed the declared version or cannot report its executable, depup restores that unit without running the Node install. Projects where a nearer mise config or the environment selects another version keep the package manager found on `PATH`.

When the exact mise version is already up to date, depup still brings an older `packageManager` pin up to that version. For example, with `bun = "1.4.5"` and `"packageManager": "bun@1.4.3"`, only the latter changes to `bun@1.4.5`. JSON lists the change in `package_manager_syncs` separately from the dependency update count. `--install` still runs `mise install`.

depup keeps the field and warns if it has a checksum for the old version, the project has competing mise declarations, or the change would downgrade the pin or exceed `--max-change`. Tools filtered out by `--only` or `--exclude` and versions held back by the age policy do not trigger synchronization.

#### Lockfile Platforms

Platform entries for a tool declared in `[tasks.<name>.tools]` belong to that configuration file, just like entries for a tool in `[tools]`. Updating another tool preserves the task tool's locked platforms.

With `--install`, depup records the platform metadata in existing mise lockfiles before running `mise install`. If the install drops metadata, depup refreshes the affected tools with `mise lock <tool...> --platform <original-platforms>`, preserving each tool's platform set and the install's age cutoff. It does not request a format upgrade or re-resolve selectors with `--bump`.

After refreshing, depup checks that platform download metadata is present, the resolved versions have not changed during the refresh, and the existing `lockfile_version` is preserved. A failed refresh or incomplete result is an install failure: depup reports the reason and restores the affected manifests, lockfiles, and managed sidecars through [install recovery](usage.md#running-the-package-manager---install). An existing lockfile whose layout or target cannot be verified safely stops preparation. No refresh runs when the platform metadata is already complete or there was no existing lockfile to preserve.

#### mise and the Age Filter

When `[settings] minimum_release_age` is **explicitly set**, depup treats it as a [project policy](usage.md#resolution-priority), just like pnpm's and Bun's `minimumReleaseAge`, so it can extend the CLI `--age`. Only a value written in a config file counts; mise's built-in 24-hour default is ignored. The syntax is shown under [Supported `minimumReleaseAge` Sources](usage.md#supported-minimumreleaseage-sources).

> **Caution**: mise's `m` means **minutes** (humantime convention), unlike depup's `--age 1m`, which means one month. `minimum_release_age = "1m"` is read as one minute, and cannot shorten a longer user cooldown. Write `"1M"` or `"30d"` for one month.

depup runs `mise ls-remote` in each manifest's scope and passes the resolved cutoff with `--minimum-release-age <timestamp>`. It also reads explicit global, local, and per-tool ages and the environment, preserving constraints stricter than depup's own value. Per-tool values are combined into the strictest age for that scope. With `--no-age`, user/global ages and `MISE_MINIMUM_RELEASE_AGE` are ignored; explicit project, local, per-tool, custom-file, and environment overlay constraints are preserved. When age is disabled without project constraints, depup passes `0`. For a tool covered by [an owner or package rule](configuration.md#trust-owners-and-packages-by-source), depup also queries with `0` and adds only versions matching the rule. The regular cutoff still applies to `mise install`. Filtered candidates can differ by scope, so they use mise's own cache rather than depup's shared version cache. `minimum_release_age_excludes` is not applied by depup; if it is set, depup prints a warning.

Some mise backends omit `created_at` for particular versions. When another version of the same tool and vendor has a date, an undated version cannot pass an active age filter; depup skips it and reports that its release date is unavailable. If none of that tool's versions has a date, updates remain possible, but the output marks the date as unknown and age cannot be verified. A separate API is not queried for missing dates.

Release-date filtering for backends without timestamps is delegated to mise. However, mise itself includes versions with unknown timestamps and exempts exact pins and locked top-level versions from native filtering. Only the `npm:` and `pypi:` backends pass the cutoff to unpinned transitive dependencies ([mise's specification](https://mise.jdx.dev/configuration/settings.html#minimum_release_age)).
