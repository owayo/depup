//! 書き込み前に Bun の age オプションの有無と、既存 pnpm lock の公開日を確認する。

use super::{OrchestratorError, tauri_project_directory};
use crate::cargo_scope::{CargoMembership, CargoRoot};
use crate::domain::{Language, ManifestUpdateResult, UpdateSummary};
use crate::file_snapshot::resolved_path;
use crate::manifest::{ManifestInfo, PackageManagerPins, mise_pin_target, mise_project_directory};
use crate::node_lock::NodeLockAuditResult;
#[cfg(test)]
use crate::node_scope::node_resolution_directory;
use crate::node_scope::{NodeWorkspaces, node_scopes};
use crate::package_manager::{
    SystemPackageManager, bun_age_arg, pnpm_age_minutes, resolve_program,
};
use crate::update::AgePolicy;
use async_trait::async_trait;
use indicatif::ProgressBar;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 更新前の設定で、どの宣言が子の packageManager に対応するかを一度だけ確かめる。
/// 探す範囲は今回検出したプロジェクトに限り、子を再帰的には探索しない。
pub(super) async fn resolve_inherited_pins(
    summary: &UpdateSummary,
    pins: &mut PackageManagerPins,
    skip: &BTreeSet<PathBuf>,
    errors: &mut Vec<OrchestratorError>,
) {
    struct Candidate<'a> {
        project: PathBuf,
        config: PathBuf,
        path: &'a Path,
        target: &'a str,
    }
    if pins.initial.is_empty() {
        return;
    }
    let mut sources = BTreeMap::new();
    for manifest in summary.by_language(Language::Mise) {
        if skip.contains(&manifest.path) {
            continue;
        }
        let Ok(project) = resolved_path(mise_project_directory(&manifest.path)) else {
            continue;
        };
        let Ok(config) = resolved_path(&manifest.path) else {
            continue;
        };
        for (manager, target) in manifest.results.iter().filter_map(mise_pin_target) {
            sources
                .entry(manager)
                .or_insert_with(Vec::new)
                .push(Candidate {
                    project: project.clone(),
                    config: config.clone(),
                    path: &manifest.path,
                    target,
                });
        }
    }
    for (child, pin) in &pins.initial {
        let Some((manager, version)) = pin.split_once('@') else {
            continue;
        };
        let Some(candidates) = sources.get(manager) else {
            continue;
        };
        let Ok(directory) = resolved_path(child) else {
            continue;
        };
        if candidates
            .iter()
            .any(|candidate| directory == candidate.project)
            || !candidates.iter().any(|candidate| {
                directory.starts_with(&candidate.project) && candidate.target != version
            })
        {
            continue;
        }
        match crate::install::transaction::inherited_config(child, manager).await {
            Ok(Some(source)) => {
                if let Some(candidate) = candidates.iter().find(|candidate| {
                    directory.starts_with(&candidate.project) && candidate.config == source
                }) {
                    pins.inherited
                        .entry(candidate.path.to_owned())
                        .or_default()
                        .push(child.clone());
                }
            }
            Ok(None) => {}
            Err(reason) => errors.push(OrchestratorError::PackageManagerSyncWarning {
                path: child.join("package.json"),
                reason,
            }),
        }
    }
}

/// pnpm 12 は固定版を変えた直後の list でも lock を書き換える。
/// 同じ lock を使う Node の監査対象がある場合に、固定版を書き換える前のグラフを取っておく。
pub(super) async fn pin_baselines(
    summary: &UpdateSummary,
    manifests: &[ManifestInfo],
    pins: &PackageManagerPins,
    skip: &BTreeSet<PathBuf>,
) -> BTreeMap<PathBuf, crate::node_lock::PinBaseline> {
    let mut baselines = BTreeMap::new();
    let mut workspaces = NodeWorkspaces::default();
    for manifest in summary.by_language(Language::Mise) {
        if skip.contains(&manifest.path) {
            continue;
        }
        let Some(project) = manifests
            .iter()
            .find(|info| info.path == manifest.path)
            .and_then(|info| info.mise_project.as_ref())
        else {
            continue;
        };
        for project in pins.projects_for(&manifest.path, project) {
            let Some(current) = pins
                .initial
                .get(project)
                .and_then(|pin| pin.strip_prefix("pnpm@"))
            else {
                continue;
            };
            if !manifest
                .results
                .iter()
                .filter_map(mise_pin_target)
                .any(|(name, target)| name == "pnpm" && target != current)
            {
                continue;
            }
            let directory = workspaces.directory(&project.join("package.json"));
            if !baselines.contains_key(&directory)
                && summary
                    .by_language(Language::Node)
                    .any(|node| workspaces.directory(&node.path) == directory)
            {
                let baseline = crate::node_lock::PinBaseline::read(directory.clone()).await;
                baselines.insert(directory, baseline);
            }
        }
    }
    baselines
}

pub(super) struct ScopeContext<'a> {
    pub node: NodeWorkspaces,
    pub manifests: &'a [ManifestInfo],
    pub cargo: &'a CargoMembership<'a>,
}

#[async_trait]
pub(super) trait ExistingLockAuditor: Sync {
    async fn supports_bun_age(&self, directory: &Path) -> bool;
    async fn overrides(
        &self,
        directory: &Path,
    ) -> Result<crate::pnpm_overrides::PnpmOverrides, String>;
    async fn audit(
        &self,
        directory: &Path,
        policy: &AgePolicy,
        bar: Option<&ProgressBar>,
    ) -> NodeLockAuditResult;
}

pub(super) struct PnpmLockAuditor<'a>(pub(super) &'a crate::registry::NpmAdapter);

#[async_trait]
impl ExistingLockAuditor for PnpmLockAuditor<'_> {
    async fn supports_bun_age(&self, directory: &Path) -> bool {
        // プロジェクトが宣言する版と PATH にある版は異なり得る。実際の CLI を確かめる。
        let mut command = std::process::Command::new(resolve_program("bun", directory));
        command.current_dir(directory).args(["install", "--help"]);
        let Ok(Ok(output)) = tokio::time::timeout(
            Duration::from_secs(10),
            crate::process_probe::output(command),
        )
        .await
        else {
            return false;
        };
        output.status.success()
            && [&output.stdout, &output.stderr]
                .iter()
                .any(|bytes| bun_age_in_help(&String::from_utf8_lossy(bytes)))
    }

    async fn overrides(
        &self,
        directory: &Path,
    ) -> Result<crate::pnpm_overrides::PnpmOverrides, String> {
        crate::pnpm_overrides::PnpmOverrides::read(directory).await
    }

    async fn audit(
        &self,
        directory: &Path,
        policy: &AgePolicy,
        bar: Option<&ProgressBar>,
    ) -> NodeLockAuditResult {
        crate::node_lock::audit_node_lock_with_npm(
            directory,
            "pnpm",
            &resolve_program("pnpm", directory),
            policy,
            bar,
            Some(self.0),
        )
        .await
    }
}

fn bun_age_in_help(help: &str) -> bool {
    // --minimum-release-age-excludes や説明文中の参照だけでは対応とみなさない。
    help.lines().any(|line| {
        line.trim_start().split(['=', ' ', '\t']).next() == Some("--minimum-release-age")
    })
}

pub(super) struct BlockedScope {
    directory: PathBuf,
    manifests: Vec<PathBuf>,
    policy: Option<AgePolicy>,
    failure: Failure,
}

enum Failure {
    UnsupportedBunAge,
    BunPolicy(String),
    Audit(NodeLockAuditResult),
    Policy(String),
    Lock(String),
}

impl Failure {
    fn reason(&self) -> &'static str {
        match self {
            Self::UnsupportedBunAge => {
                "could not confirm Bun supports --minimum-release-age for --age"
            }
            Self::BunPolicy(_) => "the Bun age policy could not be read or interpreted",
            Self::Audit(audit) if !audit.violations.is_empty() => {
                "the existing pnpm-lock.yaml violates --age"
            }
            Self::Audit(_) => "the existing pnpm-lock.yaml could not be verified against --age",
            Self::Policy(_) => "the shared pnpm age policy could not be read or interpreted",
            Self::Lock(_) => "the existing pnpm-lock.yaml could not be read or inspected",
        }
    }
}

/// Lock の判定失敗を「lock なし」や npm へのフォールバックへ落とさない。
fn existing_pnpm_lock(directory: &Path) -> Result<bool, String> {
    let path = directory.join("pnpm-lock.yaml");
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("could not inspect pnpm-lock.yaml: {error}")),
        Ok(_) => {}
    }
    let metadata = std::fs::metadata(&path)
        .map_err(|error| format!("could not read pnpm-lock.yaml metadata: {error}"))?;
    if !metadata.is_file() {
        return Err("pnpm-lock.yaml is not a regular file".into());
    }
    match SystemPackageManager::new().resolve_package_manager(Language::Node, directory) {
        Some((_, "pnpm")) => Ok(true),
        _ => Err("could not confirm the package manager for the existing pnpm-lock.yaml".into()),
    }
}

pub(super) async fn preflight(
    summary: &UpdateSummary,
    scopes: &mut ScopeContext<'_>,
    errors: &[OrchestratorError],
    refresh_lock: bool,
    policy_for: impl Fn(&Path) -> Result<AgePolicy, String>,
    auditor: &impl ExistingLockAuditor,
    bar: Option<&ProgressBar>,
) -> Vec<BlockedScope> {
    let mut inventory = summary.manifests.clone();
    let mut seen: std::collections::HashSet<_> = summary
        .manifests
        .iter()
        .map(|result| &result.path)
        .collect();
    for manifest in scopes
        .manifests
        .iter()
        .filter(|manifest| manifest.language == Language::Node)
    {
        // parse・check の失敗は結果に載らない。選択対象の Node プロジェクトが失敗しても範囲に残し、
        // CLI のフラグで除外した言語は再導入しない。
        if seen.insert(&manifest.path)
            && errors.iter().any(|error| {
                matches!(error,
                OrchestratorError::ManifestParseError { path, .. }
                if path == &manifest.path.display().to_string())
            })
        {
            inventory.push(ManifestUpdateResult::new(&manifest.path, Language::Node));
        }
    }
    let mut blocked = Vec::new();
    for scope in node_scopes(&mut scopes.node, &inventory, policy_for) {
        if matches!(&scope.policy, Ok(policy) if policy.min_age.is_none())
            || (!refresh_lock
                && scope.updated.is_empty()
                && !has_related_updates(summary, scopes, &scope.directory))
        {
            continue;
        }
        let failure = match existing_pnpm_lock(&scope.directory) {
            Ok(false)
                if !refresh_lock
                    && matches!(
                        SystemPackageManager::new().detect_node_pm_with_source(&scope.directory),
                        Some(("bun", _))
                    ) =>
            {
                match &scope.policy {
                    Err(error) => Failure::BunPolicy(error.clone()),
                    Ok(_) if auditor.supports_bun_age(&scope.directory).await => continue,
                    Ok(_) => Failure::UnsupportedBunAge,
                }
            }
            Ok(false) => continue,
            Err(error) => Failure::Lock(error),
            Ok(true) => match &scope.policy {
                Err(error) => Failure::Policy(error.clone()),
                Ok(policy) => {
                    let audit = auditor.audit(&scope.directory, policy, bar).await;
                    if !audit.has_failures() {
                        continue;
                    }
                    Failure::Audit(audit)
                }
            },
        };
        blocked.push(BlockedScope {
            directory: scope.directory,
            manifests: scope.updated,
            policy: scope.policy.ok(),
            failure,
        });
    }
    blocked
}

/// 判定失敗や更新なしの Node も、到達できる install に実更新があれば確認する。
fn has_related_updates(
    summary: &UpdateSummary,
    scopes: &mut ScopeContext<'_>,
    node_directory: &Path,
) -> bool {
    if !summary
        .manifests
        .iter()
        .any(|manifest| manifest.has_updates())
    {
        return false;
    }
    let linked = linked_scopes(summary, scopes, node_directory);
    summary
        .manifests
        .iter()
        .any(|manifest| manifest.has_updates() && linked.paths.contains(&manifest.path))
}

/// writer は judged_updates を使うため、失敗記録と明示除外の両方が必要。
pub(super) fn block(
    summary: &mut UpdateSummary,
    errors: &mut Vec<OrchestratorError>,
    scopes: &mut ScopeContext<'_>,
    blocked: &[BlockedScope],
) -> BTreeSet<PathBuf> {
    use colored::Colorize as _;
    let mut skip = BTreeSet::new();
    for scope in blocked {
        for line in report_lines(scope) {
            eprintln!("{}", line.yellow());
        }
        let mut linked = linked_scopes(summary, scopes, &scope.directory);
        linked.paths.extend(scope.manifests.iter().cloned());
        for (directory, unverified) in &linked.node_directories {
            if errors.iter().any(|error| matches!(error,
                OrchestratorError::NodePreflightError { directory: stopped, .. } if stopped == directory)) {
                continue;
            }
            let message = if directory == &scope.directory {
                scope.failure.reason().to_string()
            } else if let Some(reason) = unverified {
                reason.clone()
            } else {
                format!(
                    "shares a synchronized Tauri install with the stopped Node project in {}",
                    crate::user_path::display(&scope.directory)
                )
            };
            errors.push(OrchestratorError::NodePreflightError {
                directory: directory.clone(),
                message,
            });
        }
        if scopes.manifests.iter().any(|manifest| {
            manifest.language == Language::Rust
                && linked.paths.contains(scopes.cargo.identity(&manifest.path))
        }) {
            for (manifest, root) in scopes.cargo.roots() {
                if !linked.paths.contains(manifest) || errors.iter().any(|error| matches!(error,
                    OrchestratorError::CargoPreflightError { manifest: stopped, .. } if stopped == manifest)) {
                    continue;
                }
                let root = match root {
                    CargoRoot::Known(root) => Some(root.clone()),
                    CargoRoot::Unknown(_) => None,
                };
                let message = linked
                    .unverified
                    .get(manifest)
                    .cloned()
                    .unwrap_or_else(|| scope.failure.reason().into());
                errors.push(OrchestratorError::CargoPreflightError {
                    manifest: manifest.clone(),
                    root,
                    message,
                });
            }
        }
        for manifest in &mut summary.manifests {
            if !linked.paths.contains(&manifest.path) || skip.contains(&manifest.path) {
                continue;
            }
            let indices: Vec<_> = manifest
                .results
                .iter()
                .enumerate()
                .filter(|(_, result)| result.is_update())
                .map(|(index, _)| index)
                .collect();
            let reason = linked
                .unverified
                .get(&manifest.path)
                .map(String::as_str)
                .unwrap_or_else(|| scope.failure.reason());
            for index in indices {
                manifest.record_write_error(index, format!("not written: {reason}"));
            }
            if manifest.has_judged_updates() {
                errors.push(OrchestratorError::WriteError {
                    path: manifest.path.display().to_string(),
                    message: format!(
                        "{} in {}; the manifest was not changed and its install was skipped",
                        reason,
                        crate::user_path::display(&scope.directory)
                    ),
                });
            }
        }
        skip.extend(linked.paths);
    }
    skip
}

struct LinkedScopes {
    paths: BTreeSet<PathBuf>,
    /// None は確認済みの接続。Some は独立と確認できなかった原因。
    node_directories: BTreeMap<PathBuf, Option<String>>,
    unverified: BTreeMap<PathBuf, String>,
}

fn unverified_cargo_reason(error: &str) -> String {
    format!(
        "Cargo install scope could not be confirmed as independent from the stopped Tauri install: {error}"
    )
}

/// 共有を確認できた経路が後から見つかれば、不明経路より優先する。
fn insert_link<K: Ord>(
    links: &mut BTreeMap<K, Option<String>>,
    directory: K,
    reason: Option<String>,
) -> bool {
    match links.entry(directory) {
        std::collections::btree_map::Entry::Vacant(entry) => {
            entry.insert(reason);
            true
        }
        std::collections::btree_map::Entry::Occupied(mut entry)
            if entry.get().is_some() && reason.is_none() =>
        {
            entry.insert(None);
            true
        }
        _ => false,
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ScopeVertex {
    Node(PathBuf),
    Root(PathBuf),
    UnconfirmedRoot,
}

#[derive(Default)]
struct ScopeGraph {
    edges: BTreeMap<ScopeVertex, BTreeMap<ScopeVertex, Option<String>>>,
    unknown: Vec<(PathBuf, PathBuf, String)>,
    roots: BTreeSet<ScopeVertex>,
}

#[derive(Clone, PartialEq, Eq)]
struct ReachPath {
    used: BTreeSet<PathBuf>,
    reason: Option<String>,
}

impl ScopeGraph {
    fn connect(&mut self, a: ScopeVertex, b: ScopeVertex, reason: Option<String>) {
        insert_link(
            self.edges.entry(a.clone()).or_default(),
            b.clone(),
            reason.clone(),
        );
        insert_link(self.edges.entry(b).or_default(), a, reason);
    }

    fn build(tauri: &[(PathBuf, PathBuf)], roots: &BTreeMap<PathBuf, CargoRoot>) -> Self {
        let mut graph = Self {
            roots: roots
                .values()
                .filter_map(|root| match root {
                    CargoRoot::Known(path) => Some(ScopeVertex::Root(path.clone())),
                    CargoRoot::Unknown(_) => None,
                })
                .collect(),
            ..Default::default()
        };
        for (path, node) in tauri {
            match &roots[path] {
                CargoRoot::Known(root) => graph.connect(
                    ScopeVertex::Node(node.clone()),
                    ScopeVertex::Root(root.clone()),
                    None,
                ),
                CargoRoot::Unknown(error) => {
                    graph.unknown.push((
                        path.clone(),
                        node.clone(),
                        unverified_cargo_reason(error),
                    ));
                    graph.roots.insert(ScopeVertex::UnconfirmedRoot);
                }
            }
        }
        graph
    }

    fn reach(&self, directory: &Path) -> BTreeMap<ScopeVertex, Option<String>> {
        let start = ScopeVertex::Node(directory.to_path_buf());
        let mut reached = BTreeMap::from([(start.clone(), None)]);
        let first = ReachPath {
            used: BTreeSet::new(),
            reason: None,
        };
        let mut paths = BTreeMap::from([(start.clone(), vec![first.clone()])]);
        let mut queue = VecDeque::from([(start, first)]);
        while let Some((vertex, path)) = queue.pop_front() {
            if !paths[&vertex].contains(&path) {
                continue;
            }
            if let Some(edges) = self.edges.get(&vertex) {
                for (next, reason) in edges {
                    let next_path = ReachPath {
                        used: path.used.clone(),
                        reason: path.reason.clone().or_else(|| reason.clone()),
                    };
                    Self::visit(
                        &mut paths,
                        &mut reached,
                        &mut queue,
                        next.clone(),
                        next_path,
                    );
                }
            }
            for (manifest, node, reason) in &self.unknown {
                let from_node =
                    matches!(&vertex, ScopeVertex::Node(directory) if directory == node);
                let from_root =
                    matches!(&vertex, ScopeVertex::Root(_) | ScopeVertex::UnconfirmedRoot);
                if path.used.contains(manifest) || (!from_node && !from_root) {
                    continue;
                }
                let mut next_path = path.clone();
                next_path.used.insert(manifest.clone());
                next_path.reason = next_path.reason.or_else(|| Some(reason.clone()));
                // 別名はこの1つの不明な所属を共有する。それらすべての
                // Node の install をまとめて辿り、別のルートを割り当てない。
                for (_, alias_node, _) in self
                    .unknown
                    .iter()
                    .filter(|(target, _, _)| target == manifest)
                {
                    Self::visit(
                        &mut paths,
                        &mut reached,
                        &mut queue,
                        ScopeVertex::Node(alias_node.clone()),
                        next_path.clone(),
                    );
                }
                if from_node {
                    for root in &self.roots {
                        Self::visit(
                            &mut paths,
                            &mut reached,
                            &mut queue,
                            root.clone(),
                            next_path.clone(),
                        );
                    }
                }
            }
        }
        reached
    }

    fn visit(
        paths: &mut BTreeMap<ScopeVertex, Vec<ReachPath>>,
        reached: &mut BTreeMap<ScopeVertex, Option<String>>,
        queue: &mut VecDeque<(ScopeVertex, ReachPath)>,
        vertex: ScopeVertex,
        path: ReachPath,
    ) {
        let alternatives = paths.entry(vertex.clone()).or_default();
        // 消費済みの集合が小さい状態なら、大きい状態で可能な後続処理をすべて辿れる。
        // 不確かなパスより確定済みのパスを優先する。これで循環も打ち切れる。
        let dominates = |a: &ReachPath, b: &ReachPath| {
            a.used.is_subset(&b.used) && (a.reason.is_none() || b.reason.is_some())
        };
        if alternatives.iter().any(|old| dominates(old, &path)) {
            return;
        }
        alternatives.retain(|old| !dominates(&path, old));
        alternatives.push(path.clone());
        insert_link(reached, vertex.clone(), path.reason.clone());
        queue.push_back((vertex, path));
    }
}

/// Gate と停止が同じ所属 snapshot と同じ到達規則を見る。
fn linked_scopes(
    summary: &UpdateSummary,
    scopes: &mut ScopeContext<'_>,
    directory: &Path,
) -> LinkedScopes {
    let mut linked = LinkedScopes {
        paths: BTreeSet::new(),
        node_directories: BTreeMap::from([(directory.to_path_buf(), None)]),
        unverified: BTreeMap::new(),
    };
    let tauri: Vec<_> = scopes
        .manifests
        .iter()
        .filter_map(|manifest| {
            let project = tauri_project_directory(manifest, scopes.manifests)?;
            Some((
                scopes.cargo.identity(&manifest.path).to_path_buf(),
                scopes.node.directory(&project.join("package.json")),
            ))
        })
        .collect();
    if tauri.is_empty() {
        linked.paths.extend(
            summary
                .manifests
                .iter()
                .filter(|manifest| {
                    manifest.language == Language::Node
                        && scopes.node.directory(&manifest.path) == directory
                })
                .map(|manifest| manifest.path.clone()),
        );
        return linked;
    }
    let roots = scopes.cargo.roots();
    let reached = ScopeGraph::build(&tauri, roots).reach(directory);
    for (vertex, reason) in &reached {
        if let ScopeVertex::Node(directory) = vertex {
            linked
                .node_directories
                .insert(directory.clone(), reason.clone());
        }
    }
    let reached_cargo = reached
        .keys()
        .any(|vertex| !matches!(vertex, ScopeVertex::Node(_)));
    if reached_cargo {
        // parse・check で結果から抜けた元の Rust マニフェストや別名についても、
        // 失敗として記録できる実際の更新がない場合を含め、停止状態を維持する。
        for (manifest, root) in roots {
            let cause = match root {
                CargoRoot::Known(root) => reached.get(&ScopeVertex::Root(root.clone())).cloned(),
                CargoRoot::Unknown(error) => Some(Some(unverified_cargo_reason(error))),
            };
            if let Some(cause) = cause {
                linked.paths.insert(manifest.clone());
                if let Some(reason) = cause {
                    linked.unverified.insert(manifest.clone(), reason);
                }
            }
        }
    }
    for manifest in &summary.manifests {
        match manifest.language {
            Language::Node => {
                let directory = scopes.node.directory(&manifest.path);
                if let Some(cause) = linked.node_directories.get(&directory) {
                    linked.paths.insert(manifest.path.clone());
                    if let Some(reason) = cause {
                        linked
                            .unverified
                            .insert(manifest.path.clone(), reason.clone());
                    }
                }
            }
            Language::Rust if reached_cargo => {
                let cause = match &roots[scopes.cargo.identity(&manifest.path)] {
                    CargoRoot::Known(root) => {
                        reached.get(&ScopeVertex::Root(root.clone())).cloned()
                    }
                    CargoRoot::Unknown(error) => Some(Some(unverified_cargo_reason(error))),
                };
                if let Some(cause) = cause {
                    linked.paths.insert(manifest.path.clone());
                    if let Some(reason) = cause {
                        linked.unverified.insert(manifest.path.clone(), reason);
                    }
                }
            }
            _ => {}
        }
    }
    linked
}

fn repair_install_command(age: Duration) -> String {
    let minutes = pnpm_age_minutes(age);
    format!(
        "npm_config_minimum_release_age={minutes} pnpm_config_minimum_release_age={minutes} pnpm install"
    )
}

fn report_lines(scope: &BlockedScope) -> Vec<String> {
    let directory = crate::user_path::display(&scope.directory);
    let mut lines = vec![format!(
        "  {directory} — {}; manifests were not changed and the install was skipped",
        scope.failure.reason()
    )];
    match &scope.failure {
        Failure::UnsupportedBunAge => {
            let flag = bun_age_arg(scope.policy.as_ref().unwrap().install_min_age().unwrap());
            lines.push(format!(
                "  {directory} — use a Bun version that supports --minimum-release-age and retry, or omit --install and then run `bun install {flag}` with a supported Bun to update the lockfile"
            ));
        }
        Failure::Audit(audit) => {
            lines.extend(
                audit
                    .failure_messages()
                    .into_iter()
                    .map(|message| format!("  {directory} — {message}")),
            );
            if !audit.violations.is_empty() {
                let command = repair_install_command(
                    scope.policy.as_ref().unwrap().install_min_age().unwrap(),
                );
                lines.push(format!("  {directory} — to rebuild under the age policy, run `pnpm clean --lockfile`, then `{command}` in this directory. Age minutes are calculated from the fixed cutoff when this command is printed. If running it later, rerun depup to regenerate the instructions. pnpm 11 or later is required for clean --lockfile, which deletes node_modules and the lockfile. This re-resolves the whole lockfile, so unrelated dependency versions can change"));
            }
        }
        Failure::BunPolicy(error) | Failure::Policy(error) | Failure::Lock(error) => {
            lines.push(format!("  {directory} — {error}"))
        }
    }
    lines
}

#[cfg(test)]
mod tests;
