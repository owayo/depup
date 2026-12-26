//! 管理するファイルを共有するジョブの単位で、install の失敗から復元する。
use super::{InstallJob, InstallPlan, RustAuditPlan};
use crate::domain::{Language, UpdateSummary};
use crate::file_snapshot::{
    FileGuard, FileState, resolved_path, save_recovery_copy as backup, write_checked,
};
use crate::manifest::{GRADLE_WRAPPER_FILES, GRADLE_WRAPPER_PROPERTIES, detect_manifests};
use crate::node_scope::node_resolution_directory;
use crate::orchestrator::OrchestratorResult;
use crate::package_manager::{InstallResult, InstallScope, PreparedInstall, SystemPackageManager};
use managers::ResolvedManagers;
// 報告に出すパスは Windows の `\\?\` を外して見せる (#126)
use crate::user_path::for_display;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

struct FileRecord {
    guards: Vec<FileGuard>,
    before: FileState,
    expected: FileState,
    conflict: Option<String>,
    parent_permissions: Vec<(PathBuf, fs::Permissions)>,
}
struct Task {
    command: Result<Option<PreparedInstall>, String>,
    label: PathBuf,
    files: BTreeSet<PathBuf>,
    /// 保存できたかにかかわらず、このタスクが受け持つファイル (指定されたパスの絶対パス)
    claimed: BTreeSet<PathBuf>,
    scope_paths: BTreeSet<PathBuf>,
    managed: BTreeSet<PathBuf>,
    summaries: BTreeSet<usize>,
    rust_root: Option<PathBuf>,
    node_root: Option<PathBuf>,
    trees: Vec<FileGuard>,
    tree_links: BTreeMap<PathBuf, FileGuard>,
    package_manager_pins: Vec<PackageManagerPin>,
    /// この Node のタスクのパッケージマネージャーについて、この実行で更新した mise の宣言を
    /// 書いた設定 (解決済みのパス)。mise の実行後に実体を解決し直す (#237)
    manager_configs: BTreeSet<PathBuf>,
    /// Node のタスクが使うパッケージマネージャーを入れ直す mise のタスク。Node より先に実行する
    installs_manager: bool,
    mise_locks: Option<mise_lock::Preservation>,
    uv_lock: Option<uv_lock::Normalization>,
}
struct PackageManagerPin {
    alias: PathBuf,
    target: PathBuf,
    expected: String,
}
struct Unit {
    files: BTreeSet<PathBuf>,
    claimed: BTreeSet<PathBuf>,
    summaries: BTreeSet<usize>,
    directories: BTreeSet<PathBuf>,
    failure: Option<String>,
    policy_failure: bool,
}

/// ジョブの間で使い回す、lock を共有する範囲の探索結果。
#[derive(Default)]
struct ResolutionRoots {
    /// Cargo.toml ごとの、共有の Cargo.lock を解決するディレクトリ
    cargo: BTreeMap<PathBuf, Result<PathBuf, String>>,
    /// ディレクトリごとの uv workspace
    uv: BTreeMap<PathBuf, Result<scope::UvScope, String>>,
}

impl ResolutionRoots {
    fn cargo(&mut self, manifest: &Path, boundary: &Path) -> &Result<PathBuf, String> {
        self.cargo
            .entry(identity(manifest))
            .or_insert_with(|| crate::cargo_scope::rust_resolution_directory(manifest, boundary))
    }

    fn uv(&mut self, directory: &Path, boundary: &Path) -> &Result<scope::UvScope, String> {
        self.uv
            .entry(identity(directory))
            .or_insert_with(|| scope::uv_root(directory, boundary))
    }
}

/// コマンドの準備とスナップショットの作成は、PM の実行前に一度だけ行う。
pub struct InstallTransactions {
    tasks: Vec<Task>,
    units: Vec<Unit>,
    task_units: Vec<usize>,
    files: BTreeMap<PathBuf, FileRecord>,
    lock_exemptions: BTreeMap<PathBuf, Vec<crate::domain::LockAgeExemption>>,
    node_managers: BTreeMap<PathBuf, (PathBuf, &'static str)>,
    /// mise が入れ直したパッケージマネージャーの実体。監査と最終検証も同じ実体で読む
    resolved_managers: ResolvedManagers,
    mise_recovery_boundary: PathBuf,
    linked_mise_started: bool,
}

#[derive(Debug)]
pub enum FileOutcome {
    Unchanged,
    Restored,
    Removed,
    Conflict {
        reason: String,
        backup: Result<PathBuf, String>,
    },
    Failed {
        reason: String,
        backup: Result<PathBuf, String>,
    },
    /// 同じ単位のほかのファイルを戻せないため、この実行の変更を残したファイル。
    Kept {
        backup: Result<PathBuf, String>,
    },
}
impl FileOutcome {
    fn restored(&self) -> bool {
        matches!(self, Self::Unchanged | Self::Restored | Self::Removed)
    }
}
struct FailedUnit {
    directories: BTreeSet<PathBuf>,
    summaries: BTreeSet<usize>,
    reason: String,
    files: BTreeMap<PathBuf, FileOutcome>,
    /// 単位が受け持つファイル。保存した実体と、保存できなかったものも含めて指定されたパス、
    /// そのパスの報告の時点の解決先を持つ ([`RollbackReport::holds`])
    held: BTreeSet<PathBuf>,
    policy_failure: bool,
    /// 外部の変更を検出したため、どのファイルも戻さなかった。
    skipped: bool,
}
impl FailedUnit {
    /// 管理するファイルがすべて実行前の状態へ戻ったかを表す。
    fn recovered(&self) -> bool {
        self.files.values().all(FileOutcome::restored)
    }
}

#[derive(Default)]
pub struct RollbackReport {
    units: Vec<FailedUnit>,
    lock_exemptions: BTreeMap<PathBuf, Vec<crate::domain::LockAgeExemption>>,
    node_managers: BTreeMap<PathBuf, (PathBuf, &'static str)>,
    resolved_managers: ResolvedManagers,
}

impl InstallTransactions {
    pub fn begin(plan: &InstallPlan, result: &OrchestratorResult, boundary: &Path) -> Self {
        Self::begin_in(plan, result, boundary, None)
    }

    pub(crate) fn begin_for_run(
        plan: &InstallPlan,
        result: &OrchestratorResult,
        boundary: &Path,
    ) -> Self {
        Self::begin_in(
            plan,
            result,
            boundary,
            std::env::current_dir().ok().as_deref(),
        )
    }

    fn begin_in(
        plan: &InstallPlan,
        result: &OrchestratorResult,
        boundary: &Path,
        invocation: Option<&Path>,
    ) -> Self {
        let pm = SystemPackageManager::new();
        let mise_recovery_boundary = mise::invocation_boundary(identity(boundary), invocation);
        let mut tx = Self {
            tasks: vec![],
            units: vec![],
            task_units: vec![],
            files: BTreeMap::new(),
            node_managers: BTreeMap::new(),
            lock_exemptions: Default::default(),
            resolved_managers: ResolvedManagers::default(),
            mise_recovery_boundary,
            linked_mise_started: false,
        };
        for job in &plan.node_audits {
            if let Some(manager) = pm.resolve_package_manager(job.language, &job.directory) {
                tx.node_managers.insert(identity(&job.directory), manager);
            }
        }
        tx.record_manifest_writes(result);
        for (directory, version) in &plan.wrapper_updates {
            tx.add_wrapper_tasks(&pm, directory, version, result);
        }
        let mut roots = ResolutionRoots::default();
        for job in &plan.jobs {
            let task = tx.job_task(&pm, job, result, boundary, &mut roots);
            tx.tasks.push(task);
        }
        tx.link_manager_declarations(result);
        tx.group(result);
        tx
    }

    /// mise の宣言を更新したパッケージマネージャーを使う Node のタスクに、その設定を記録する。
    /// 設定を入れ直す mise のタスクは Node より先に実行し、同じ単位で復元する (#237)。
    ///
    /// `packageManager` の固定版を同期したかどうかにかかわらず結ぶ。固定版のない
    /// プロジェクトでも、起動時の PATH の古い版で install すれば宣言と違う版で lock を書く。
    fn link_manager_declarations(&mut self, result: &OrchestratorResult) {
        let declarations = managers::updated_declarations(result);
        if declarations.is_empty() {
            return;
        }
        for task in &mut self.tasks {
            let Some(command) = task.command.as_ref().ok().and_then(Option::as_ref) else {
                continue;
            };
            if command.language != Language::Node {
                continue;
            }
            let directory = identity(&command.directory);
            task.manager_configs = declarations
                .iter()
                .filter(|declaration| {
                    declaration.manager == command.package_manager
                        && directory.starts_with(&declaration.project)
                })
                .map(|declaration| declaration.config.clone())
                .collect();
        }
        let configs: BTreeSet<PathBuf> = self
            .tasks
            .iter()
            .flat_map(|task| task.manager_configs.iter().cloned())
            .collect();
        for task in &mut self.tasks {
            task.installs_manager = !task.files.is_disjoint(&configs);
        }
    }

    /// 後で保存する更新済みのマニフェストの状態を、書き込み記録で上書きする。
    fn record_manifest_writes(&mut self, result: &OrchestratorResult) {
        let journals = result.write_results.iter().flat_map(|write| {
            write.journal.iter().chain(
                write
                    .package_manager_syncs
                    .iter()
                    .filter_map(|sync| sync.journal.as_ref()),
            )
        });
        for journal in journals {
            let before = FileState {
                bytes: Some(journal.before.clone()),
                permissions: Some(journal.permissions.clone()),
            };
            let expected = FileState {
                bytes: Some(journal.written.clone()),
                permissions: Some(journal.permissions.clone()),
            };
            self.files
                .entry(journal.target.clone())
                .and_modify(|record| {
                    if !record.expected.matches(&before) {
                        record.conflict = Some("Manifest changed between writes".into());
                    }
                    record.expected = expected.clone();
                    record.guards.push(journal.guard.clone());
                })
                .or_insert(FileRecord {
                    parent_permissions: parent_permissions(&journal.target),
                    guards: vec![journal.guard.clone()],
                    before,
                    expected,
                    conflict: None,
                });
        }
    }

    /// Wrapper の配布物を書き換えるタスクを 2 つ加える。
    /// 単位は共有しつつ、各回で個別に観測の境界を置く。
    fn add_wrapper_tasks(
        &mut self,
        pm: &SystemPackageManager,
        directory: &Path,
        version: &str,
        result: &OrchestratorResult,
    ) {
        let properties = directory.join(GRADLE_WRAPPER_PROPERTIES);
        for _ in 0..2 {
            let command = pm.prepare_gradle_wrapper(directory, version).map(Some);
            let mut task = Task::new(directory, command);
            for name in GRADLE_WRAPPER_FILES {
                self.add_path(&mut task, &directory.join(name), true);
            }
            task.summaries.extend(
                result
                    .summary
                    .manifests
                    .iter()
                    .enumerate()
                    .filter(|(_, manifest)| manifest.path == properties)
                    .map(|(index, _)| index),
            );
            self.tasks.push(task);
        }
    }

    /// install ジョブ 1 件の実行コマンドと、復元のために保存するファイルを決める。
    fn job_task(
        &mut self,
        pm: &SystemPackageManager,
        job: &InstallJob,
        result: &OrchestratorResult,
        boundary: &Path,
        roots: &mut ResolutionRoots,
    ) -> Task {
        // 選択結果と確定したファイルの関係は、ポリシーや引数の妥当性に依存しない。
        let selection = match &job.scope {
            Ok(scope) => pm.resolve_scoped_package_manager(job.language, &job.directory, scope),
            Err(_) if job.language != Language::Rust => {
                pm.resolve_package_manager(job.language, &job.directory)
            }
            Err(_) => None,
        };
        let command = job
            .policy
            .as_ref()
            .and_then(|policy| job.scope.as_ref().map(|scope| (policy, scope)))
            .map_err(Clone::clone)
            .and_then(|(policy, scope)| match &selection {
                Some((directory, manager)) => {
                    if *manager=="npm"
                        && pm.detect_node_pm_with_source(directory)==Some(("npm","package.json"))
                        && job.manifests.iter().any(|path|path.parent().is_some_and(|parent|
                            identity(parent)!=identity(directory))) {
                        return Err("Cannot determine the workspace package manager. Declare packageManager or provide a lockfile before installing.".into());
                    }
                    pm.prepare_resolved_install(job.language, directory, manager, policy, scope)
                }
                None => Ok(None),
            });
        let mut task = Task::new(&job.directory, command);
        let directory = selection
            .as_ref()
            .map_or(&job.directory, |(directory, _)| directory)
            .clone();
        let full_scope = matches!(job.scope, Ok(InstallScope::Full));
        if job.language == Language::Rust {
            let root = if full_scope && selection.is_some() {
                roots.cargo(&directory.join("Cargo.toml"), boundary).clone()
            } else {
                Ok(directory.clone())
            };
            match root {
                Ok(root) => {
                    task.rust_root = Some(root.clone());
                    self.add_path(&mut task, &root.join("Cargo.lock"), true);
                }
                Err(error) => task.command = Err(error),
            }
        }
        if job.language == Language::Node {
            task.node_root = Some(directory.clone());
            if matches!(job.scope, Ok(InstallScope::Refresh)) {
                self.add_path(&mut task, &directory.join("pnpm-workspace.yaml"), true);
            }
        }
        // 全体を解決する Cargo のジョブは、同じ Cargo.lock を使うマニフェストをすべて受け持つ。
        let shares_cargo_lock =
            job.language == Language::Rust && task.rust_root.is_some() && full_scope;
        for (index, manifest) in result.summary.manifests.iter().enumerate() {
            let applies = if shares_cargo_lock {
                manifest.language == Language::Rust
                    && roots
                        .cargo(&manifest.path, boundary)
                        .as_ref()
                        .is_ok_and(|root| Some(root) == task.rust_root.as_ref())
            } else {
                job.manifests.contains(&manifest.path)
            };
            if applies {
                task.summaries.insert(index);
                self.add_path(&mut task, &manifest.path, false);
                if manifest.language == Language::Mise
                    && let Some(write) = result
                        .write_results
                        .iter()
                        .find(|write| write.path == manifest.path)
                {
                    for sync in &write.package_manager_syncs {
                        let Some(journal) = &sync.journal else {
                            continue;
                        };
                        // 別名のリンクが差し替わっても復元対象を見失わないよう、元のファイルの識別情報を使う。
                        task.claimed.insert(journal.guard.alias.clone());
                        task.files.insert(journal.target.clone());
                        task.package_manager_pins.push(PackageManagerPin {
                            alias: journal.guard.alias.clone(),
                            target: journal.target.clone(),
                            expected: sync.to.clone(),
                        });
                    }
                }
            }
        }
        let Some((effective_dir, manager)) = selection else {
            return task;
        };
        if job.language == Language::Node {
            self.node_managers
                .insert(identity(&job.directory), (effective_dir.clone(), manager));
        }
        if manager == "uv" {
            self.attach_uv_scope(&mut task, &effective_dir, result, boundary, roots);
            if let Some(lock) = &mut task.uv_lock {
                lock.policy = job.policy.clone().ok();
            }
        }
        if manager == "mise" {
            self.attach_mise_scope(&mut task, &effective_dir, &job.manifests, result);
        }
        if job.language == Language::Java {
            let root = gradle_root(&effective_dir, boundary);
            for name in GRADLE_WRAPPER_FILES {
                self.add_path(&mut task, &root.join(name), true);
            }
        }
        for path in managed_files(manager, &effective_dir) {
            self.add_path(&mut task, &path, true);
        }
        if job.language == Language::Node {
            // 変更のないマニフェストも含め、実際の pnpm メンバーを対象にする。
            for manifest in detect_manifests(&directory).into_iter().filter(|manifest| {
                manifest.language == Language::Node
                    && node_resolution_directory(&manifest.path) == directory
            }) {
                self.add_path(&mut task, &manifest.path, true);
            }
        }
        task
    }

    /// uv の workspace のルートの設定と lock、同じ lock を使うメンバーのマニフェストを保存する。
    fn attach_uv_scope(
        &mut self,
        task: &mut Task,
        effective_dir: &Path,
        result: &OrchestratorResult,
        boundary: &Path,
        roots: &mut ResolutionRoots,
    ) {
        let scope = match roots.uv(effective_dir, boundary).clone() {
            Ok(scope) => scope,
            Err(error) => {
                task.command = Err(error);
                return;
            }
        };
        if let Ok(Some(command)) = &mut task.command {
            task.uv_lock = uv_lock::Normalization::prepare(
                scope.root.join("uv.lock"),
                command,
                scope.members.clone(),
            );
        }
        let recovery_boundary = identity(boundary);
        for name in ["pyproject.toml", "uv.lock"] {
            self.add_scoped_path(task, &scope.root.join(name), &recovery_boundary);
        }
        // uv は、各メンバーで選ばれたコマンドが pip である場合や準備に失敗した場合も含め、
        // 確定したすべてのメンバーの要件を解決する。
        for (index, manifest) in result
            .summary
            .manifests
            .iter()
            .enumerate()
            .filter(|(_, manifest)| manifest.language == Language::Python)
        {
            let Some(parent) = manifest.path.parent() else {
                continue;
            };
            // 除外や非メンバーと確定した場合、子の設定を解析する必要はない。
            if !scope.members.contains(&identity(parent)) {
                continue;
            }
            match roots.uv(parent, boundary) {
                Ok(member_scope) if member_scope.root == scope.root => {
                    task.summaries.insert(index);
                    self.add_path(task, &manifest.path, false);
                }
                Err(error) => {
                    task.command = Err(error.clone());
                    task.summaries.insert(index);
                    self.add_path(task, &manifest.path, false);
                }
                _ => {}
            }
        }
    }

    /// mise の install が読む設定と lock、ツールのメタデータを保存する。
    fn attach_mise_scope(
        &mut self,
        task: &mut Task,
        effective_dir: &Path,
        manifests: &[PathBuf],
        result: &OrchestratorResult,
    ) {
        let boundary = self.mise_recovery_boundary.clone();
        let scope = match mise::managed_paths(effective_dir, manifests, &boundary) {
            Ok(scope) => scope,
            Err(error) => {
                task.command = Err(error);
                return;
            }
        };
        for config in &scope.configs {
            self.add_guarded_path(task, config, false, Some(&boundary));
        }
        // このマニフェスト自身のジョブの準備に失敗しても、別のジョブによって、
        // 共有コマンドが読む設定を確定できる場合がある。
        for (index, manifest) in result.summary.manifests.iter().enumerate() {
            if manifest.language == Language::Mise
                && scope.configs.contains(&identity(&manifest.path))
            {
                task.summaries.insert(index);
                self.add_guarded_path(task, &manifest.path, false, Some(&boundary));
            }
        }
        for path in scope.paths {
            if !self.add_scoped_path(task, &path, &boundary) {
                continue;
            }
            let tree = mise::sidecar(&path);
            match FileGuard::capture(&tree).and_then(|guard| {
                let paths = mise::tree_files(&guard, &boundary, None)?;
                Ok((guard, paths))
            }) {
                Ok((guard, paths)) => {
                    if !paths.errors.is_empty() {
                        task.command = Err(format!(
                            "Cannot snapshot mise metadata: {}",
                            paths.errors.join("; ")
                        ));
                    }
                    for path in paths.paths {
                        self.add_scoped_path(task, &path, &boundary);
                    }
                    task.tree_links.extend(paths.links);
                    task.trees.push(guard);
                }
                Err(error) => task.command = Err(format!("Cannot snapshot mise metadata: {error}")),
            }
        }
        match mise_lock::Preservation::capture(scope.locks, &self.files) {
            Ok(preservation) => task.mise_locks = Some(preservation),
            Err(error) => task.command = Err(error),
        }
    }

    fn add_path(&mut self, task: &mut Task, path: &Path, managed: bool) {
        self.add_guarded_path(task, path, managed, None);
    }

    fn add_guarded_path(
        &mut self,
        task: &mut Task,
        path: &Path,
        managed: bool,
        boundary: Option<&Path>,
    ) -> bool {
        // 保存に失敗しても、このファイルを受け持つ単位は変わらない (監査の除外に使う)。
        task.claimed
            .insert(std::path::absolute(path).unwrap_or_else(|_| path.into()));
        match FileGuard::capture(path).and_then(|guard| {
            if let Some(boundary) = boundary {
                if !guard.target.starts_with(boundary) {
                    return Err(io::Error::other(
                        "Managed file resolves outside the permitted recovery boundary",
                    ));
                }
                task.scope_paths.insert(guard.target.clone());
            }
            let state = guard.read()?;
            Ok((guard, state))
        }) {
            Ok((guard, state)) => {
                let key = guard.target.clone();
                task.files.insert(key.clone());
                if managed {
                    task.managed.insert(key.clone());
                }
                self.files
                    .entry(key)
                    .and_modify(|record| {
                        if !record.guards.iter().any(|known| known.alias == guard.alias) {
                            record.guards.push(guard.clone());
                        }
                        if !record.expected.matches(&state) {
                            record.conflict = Some("File changed after the manifest write".into());
                        }
                    })
                    .or_insert(FileRecord {
                        parent_permissions: parent_permissions(&guard.target),
                        guards: vec![guard],
                        before: state.clone(),
                        expected: state,
                        conflict: None,
                    });
                true
            }
            Err(error) => {
                task.command = Err(format!(
                    "Cannot snapshot {}: {error}",
                    for_display(path).display()
                ));
                // ほかの管理対象の保存が失敗しても、書き込み記録から復元できる場合がある。
                if let Ok(key) = resolved_path(path)
                    && self.files.contains_key(&key)
                {
                    task.files.insert(key);
                }
                false
            }
        }
    }

    fn add_scoped_path(&mut self, task: &mut Task, path: &Path, boundary: &Path) -> bool {
        task.claimed
            .insert(std::path::absolute(path).unwrap_or_else(|_| path.into()));
        let logical = path
            .parent()
            .zip(path.file_name())
            .ok_or_else(|| io::Error::other("Managed file has no parent or filename"))
            .and_then(|(parent, name)| resolved_path(parent).map(|parent| parent.join(name)));
        let logical = match logical {
            Ok(logical) => logical,
            Err(error) => {
                task.command = Err(format!("Cannot locate managed scope: {error}"));
                return false;
            }
        };
        if !logical.starts_with(boundary) {
            task.command = Err("Managed scope is outside the permitted recovery boundary".into());
            return false;
        }
        // lock の場所の特定や保存に失敗しても、確定した関係は保持する。
        task.scope_paths.insert(logical);
        self.add_guarded_path(task, path, true, Some(boundary))
    }

    fn group(&mut self, result: &OrchestratorResult) {
        let mut parent: Vec<usize> = (0..self.tasks.len()).collect();
        for left in 0..self.tasks.len() {
            for right in left + 1..self.tasks.len() {
                let a = &self.tasks[left];
                let b = &self.tasks[right];
                let shared = !a.files.is_disjoint(&b.files)
                    || !a.scope_paths.is_disjoint(&b.scope_paths)
                    || !a.summaries.is_disjoint(&b.summaries)
                    || a.package_manager_pins
                        .iter()
                        .any(|pin| b.claimed.contains(&pin.alias))
                    || b.package_manager_pins
                        .iter()
                        .any(|pin| a.claimed.contains(&pin.alias))
                    || a.manager_configs
                        .iter()
                        .any(|config| b.files.contains(config))
                    || b.manager_configs
                        .iter()
                        .any(|config| a.files.contains(config))
                    || a.rust_root
                        .as_ref()
                        .is_some_and(|root| b.rust_root.as_ref() == Some(root))
                    || a.node_root
                        .as_ref()
                        .is_some_and(|root| b.node_root.as_ref() == Some(root))
                    || a.trees
                        .iter()
                        .any(|tree| b.trees.iter().any(|other| tree.target == other.target));
                let tauri = a.summaries.iter().any(|&a_index| {
                    b.summaries.iter().any(|&b_index| {
                        let a = &result.summary.manifests[a_index];
                        let b = &result.summary.manifests[b_index];
                        tauri_pair(&a.path, a.language, &b.path, b.language)
                    })
                });
                if shared || tauri {
                    let a = root(&parent, left);
                    let b = root(&parent, right);
                    parent[b] = a;
                }
            }
        }
        let mut indices = BTreeMap::new();
        for index in 0..self.tasks.len() {
            let representative = root(&parent, index);
            let unit = *indices.entry(representative).or_insert_with(|| {
                self.units.push(Unit {
                    files: BTreeSet::new(),
                    claimed: BTreeSet::new(),
                    summaries: BTreeSet::new(),
                    directories: BTreeSet::new(),
                    failure: None,
                    policy_failure: false,
                });
                self.units.len() - 1
            });
            self.task_units.push(unit);
            let task = &self.tasks[index];
            let unit = &mut self.units[unit];
            unit.files.extend(task.files.iter().cloned());
            unit.claimed.extend(task.claimed.iter().cloned());
            unit.summaries.extend(&task.summaries);
            unit.directories.insert(identity(&task.label));
            unit.directories
                .insert(std::path::absolute(&task.label).unwrap_or_else(|_| task.label.clone()));
            for &summary in &task.summaries {
                if let Some(parent) = result.summary.manifests[summary].path.parent() {
                    unit.directories.insert(identity(parent));
                    unit.directories
                        .insert(std::path::absolute(parent).unwrap_or_else(|_| parent.into()));
                }
            }
            if let Some(root) = &task.rust_root {
                unit.directories.insert(identity(root));
            }
            if let Some(root) = &task.node_root {
                unit.directories.insert(identity(root));
            }
            if let Err(error) = &task.command {
                unit.failure.get_or_insert(error.clone());
            }
        }
    }

    /// 失敗した単位のコマンドは飛ばし、独立した単位の処理は続ける。
    pub fn commands(&self) -> impl Iterator<Item = &PreparedInstall> {
        self.tasks
            .iter()
            .filter_map(|task| task.command.as_ref().ok().and_then(Option::as_ref))
    }

    pub(super) async fn prepare_uv(&mut self, orchestrator: &crate::orchestrator::Orchestrator) {
        for (index, task) in self.tasks.iter_mut().enumerate() {
            let unit = &mut self.units[self.task_units[index]];
            if unit.failure.is_none()
                && let Some(lock) = &mut task.uv_lock
                && let Err(error) = lock.configure(orchestrator).await
            {
                unit.failure = Some(error);
            }
        }
    }

    pub fn execute(&mut self, mut runner: impl FnMut(&PreparedInstall) -> InstallResult) {
        self.execute_linked_mise(&mut runner);
        for index in 0..self.tasks.len() {
            if !self.tasks[index].runs_first() {
                self.execute_task(index, None, &mut runner);
            }
        }
        self.verify_package_manager_pins();
    }

    /// Node の処理が lockfile を読み書きする前に、選択したパッケージマネージャーをインストールする。
    ///
    /// 入れ直した後、そのマネージャーを使う Node のタスクの実行ファイルを mise に解決し直させる。
    /// depup の起動時の PATH には更新前の版が残っていることがある (#237)。
    pub(super) fn execute_linked_mise(
        &mut self,
        runner: &mut impl FnMut(&PreparedInstall) -> InstallResult,
    ) {
        if std::mem::replace(&mut self.linked_mise_started, true) {
            return;
        }
        for index in 0..self.tasks.len() {
            if self.tasks[index].runs_first() {
                self.execute_task(index, None, runner);
            }
        }
        for index in 0..self.tasks.len() {
            if !self.tasks[index].manager_configs.is_empty() {
                self.resolve_manager(index, runner);
            }
        }
    }

    /// 更新した mise の宣言がこのタスクのディレクトリでマネージャーを決めていれば、
    /// mise が解決する実体へ切り替える。子の設定が上書きしているなど、宣言が効いていない
    /// ディレクトリでは起動時の PATH のまま使う。mise が解決できなければ、更新前の版で
    /// 続けずに単位ごと失敗にする。
    fn resolve_manager(
        &mut self,
        index: usize,
        runner: &mut impl FnMut(&PreparedInstall) -> InstallResult,
    ) {
        let unit = self.task_units[index];
        let Some((directory, manager)) = self.tasks[index]
            .command
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map(|command| (command.directory.clone(), command.package_manager))
        else {
            return;
        };
        let listing = managers::probe(&directory, &["ls", "--current", "--json"]);
        let Some(listed) = self.run_probe(unit, &listing, runner) else {
            return;
        };
        match managers::governs(&listed.stdout, manager, &self.tasks[index].manager_configs) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                self.units[unit].failure = Some(format!(
                    "Cannot run the {manager} that mise installed: {error}"
                ));
                return;
            }
        }
        let which = managers::probe(&directory, &["which", "--", manager]);
        let Some(found) = self.run_probe(unit, &which, runner) else {
            return;
        };
        match managers::executable(&found.stdout, manager, &directory) {
            Ok(resolved) => {
                if let Ok(Some(command)) = &mut self.tasks[index].command {
                    command.program = resolved.program.clone();
                    command.path_prefix = Some(resolved.bin_dir.clone());
                }
                self.resolved_managers.insert(&directory, resolved);
            }
            Err(error) => {
                self.units[unit].failure = Some(format!(
                    "Cannot run the {manager} that mise installed: {error}"
                ));
            }
        }
    }

    /// ファイルを書き換えない確認のコマンドを実行する。前後で単位のファイルに変化があれば失敗にする。
    fn run_probe(
        &mut self,
        unit: usize,
        command: &PreparedInstall,
        runner: &mut impl FnMut(&PreparedInstall) -> InstallResult,
    ) -> Option<InstallResult> {
        self.observe(unit, &BTreeSet::new());
        if self.units[unit].failure.is_some() {
            return None;
        }
        let result = runner(command);
        self.observe(unit, &BTreeSet::new());
        if !result.success {
            self.units[unit].failure.get_or_insert_with(|| {
                format!("{} failed: {}", result.command, result.stderr.trim())
            });
        }
        self.units[unit].failure.is_none().then_some(result)
    }

    /// pnpm の lock を読む実行ファイル。install と同じ実体を使う。
    pub(super) fn pnpm_program(&self, directory: &Path) -> PathBuf {
        self.resolved_managers.pnpm(directory)
    }

    fn verify_package_manager_pins(&mut self) {
        for (index, task) in self.tasks.iter().enumerate() {
            let unit = &mut self.units[self.task_units[index]];
            if unit.failure.is_some() {
                continue;
            }
            for pin in &task.package_manager_pins {
                if !read_record(&self.files[&pin.target])
                    .is_ok_and(|state| package_manager_matches(&state, &pin.expected))
                {
                    unit.failure = Some(format!(
                        "Expected packageManager {} in {} after install",
                        pin.expected,
                        for_display(&pin.alias).display(),
                    ));
                    break;
                }
            }
        }
    }

    fn execute_task(
        &mut self,
        index: usize,
        replacement: Option<PreparedInstall>,
        runner: &mut impl FnMut(&PreparedInstall) -> InstallResult,
    ) {
        let unit = self.task_units[index];
        if self.units[unit].failure.is_some() {
            return;
        }
        // パッケージマネージャーの実行が不要でも、変更の所有関係は確認する必要がある。
        self.observe_trees(index, false);
        self.observe(unit, &BTreeSet::new());
        if self.units[unit].failure.is_some() {
            return;
        }
        let Some(command) = self.tasks[index]
            .command
            .as_ref()
            .ok()
            .and_then(|command| command.clone())
            .map(|command| replacement.unwrap_or(command))
        else {
            return;
        };
        if let Some(normalization) = self.tasks[index].uv_lock.clone() {
            if !self.run_step(index, &normalization.resolve, runner) {
                return;
            }
            let mut resolved = match normalization.snapshot(&self.files) {
                Ok(resolved) => resolved,
                Err(error) => {
                    self.units[unit].failure = Some(error);
                    return;
                }
            };
            match normalization.verify(&mut resolved) {
                Ok(entries) => self.record_exemptions(&normalization.lock, entries),
                Err(error) => {
                    self.units[unit].failure = Some(error);
                    return;
                }
            }
            if !self.run_step(index, &normalization.normalize, runner) {
                return;
            }
            match normalization.snapshot(&self.files) {
                Ok(normalized) if normalized == resolved => {}
                Ok(normalized) => {
                    let changed = uv_lock::describe_change(&resolved, &normalized);
                    self.units[unit].failure = Some(format!(
                        "uv lock normalization changed the age-filtered lock ({changed}); \
                         files may have been uploaded after the cutoff for an existing version; \
                         install canceled. Retry after the files satisfy --age, or review the project age policy."
                    ));
                    return;
                }
                Err(error) => {
                    self.units[unit].failure = Some(error);
                    return;
                }
            }
        }
        if command.package_manager == "poetry" && !self.lock_poetry(index, &command, runner) {
            return;
        }
        if self.run_step(index, &command, runner) {
            self.repair_mise_locks(index, &command, runner);
        }
    }

    /// Poetry 1.8 以降の `poetry install` は、pyproject.toml の依存と poetry.lock の
    /// content-hash が合わないと失敗する (#87)。install の前に、同じ実行ファイル・作業
    /// ディレクトリ・環境で版を確かめ、lock 済みの版を保ったまま lock を更新する。
    /// 版の確認と lock の更新も install と同じ単位で実行するので、失敗すれば install を
    /// 実行せずに単位ごと元のファイルへ戻す。
    fn lock_poetry(
        &mut self,
        index: usize,
        install: &PreparedInstall,
        runner: &mut impl FnMut(&PreparedInstall) -> InstallResult,
    ) -> bool {
        let unit = self.task_units[index];
        let mut probe = install.clone();
        probe.argv = vec![install.argv[0].clone(), "--version".into()];
        let Some(version) = self.run_step_output(index, &probe, runner) else {
            return false;
        };
        let arguments = match crate::package_manager::poetry_lock_args(&version.stdout) {
            Ok(arguments) => arguments,
            Err(error) => {
                self.units[unit].failure = Some(error);
                return false;
            }
        };
        let mut lock = install.clone();
        lock.argv = std::iter::once(install.argv[0].clone())
            .chain(arguments)
            .collect();
        self.run_step(index, &lock, runner)
    }

    fn run_step(
        &mut self,
        index: usize,
        command: &PreparedInstall,
        runner: &mut impl FnMut(&PreparedInstall) -> InstallResult,
    ) -> bool {
        self.run_step_output(index, command, runner).is_some()
    }

    /// 管理するファイルの変化を前後で確かめながらコマンドを実行し、成功したときは結果を返す。
    fn run_step_output(
        &mut self,
        index: usize,
        command: &PreparedInstall,
        runner: &mut impl FnMut(&PreparedInstall) -> InstallResult,
    ) -> Option<InstallResult> {
        let unit = self.task_units[index];
        self.observe_trees(index, false);
        self.observe(unit, &BTreeSet::new());
        if self.units[unit].failure.is_some() {
            return None;
        }
        let result = runner(command);
        self.observe_trees(index, true);
        let managed = self.tasks[index].managed.clone();
        self.observe(unit, &managed);
        if !result.success {
            self.units[unit].failure.get_or_insert_with(|| {
                format!("{} failed: {}", result.command, result.stderr.trim())
            });
        }
        self.units[unit].failure.is_none().then_some(result)
    }

    /// 監査対象の npm は、スクリプトを実行せず解決結果だけを先に作る。
    pub(super) fn stage_npm(&mut self) {
        for task in &mut self.tasks {
            if let Ok(Some(command)) = &mut task.command
                && command.package_manager == "npm"
                && command.argv.get(1).is_some_and(|arg| arg == "install")
            {
                command.argv.extend([
                    "--package-lock-only".into(),
                    "--ignore-scripts".into(),
                    "--package-lock=true".into(),
                ]);
            }
        }
    }

    pub(super) fn materialize_npm(
        &mut self,
        runner: &mut impl FnMut(&PreparedInstall) -> InstallResult,
    ) {
        for index in 0..self.tasks.len() {
            let Ok(Some(command)) = &self.tasks[index].command else {
                continue;
            };
            if command.package_manager != "npm"
                || !command.argv.iter().any(|arg| arg == "--package-lock-only")
            {
                continue;
            }
            // execute_task は監査で失敗した単位を飛ばし、監査中に lock が変わっていないことも確かめる。
            let mut install = command.clone();
            install.argv = vec!["npm".into(), "ci".into()];
            self.execute_task(index, Some(install), runner);
        }
    }

    pub(super) fn materialize_nodes(
        &mut self,
        mut runner: impl FnMut(&PreparedInstall) -> InstallResult,
    ) {
        for index in 0..self.tasks.len() {
            let Some(command) = self.tasks[index]
                .command
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
            else {
                continue;
            };
            if command.package_manager != "pnpm"
                || command.argv.get(1).map(String::as_str) != Some("update")
            {
                continue;
            }
            let mut command = command.clone();
            command.argv = vec!["pnpm".into(), "install".into(), "--frozen-lockfile".into()];
            self.execute_task(index, Some(command), &mut runner);
        }
    }

    pub(super) fn record_exemptions(
        &mut self,
        path: &Path,
        entries: Vec<crate::domain::LockAgeExemption>,
    ) {
        if !entries.is_empty() {
            self.lock_exemptions.insert(identity(path), entries);
        }
    }

    pub(super) fn pending_report(&self) -> RollbackReport {
        RollbackReport {
            units: self
                .units
                .iter()
                .filter_map(|unit| {
                    unit.failure.as_ref().map(|reason| FailedUnit {
                        directories: unit.directories.clone(),
                        summaries: unit.summaries.clone(),
                        reason: reason.clone(),
                        files: BTreeMap::new(),
                        held: Self::held_paths(unit),
                        policy_failure: unit.policy_failure,
                        skipped: false,
                    })
                })
                .collect(),
            lock_exemptions: Default::default(),
            node_managers: self.node_managers.clone(),
            resolved_managers: self.resolved_managers.clone(),
        }
    }

    pub(super) fn declaration_snapshots(&self) -> Vec<(PathBuf, (FileGuard, FileState))> {
        let mut out = Vec::new();
        for unit in &self.units {
            let Some(directory) = unit.directories.first() else {
                continue;
            };
            for key in &unit.files {
                if !key.file_name().is_some_and(|name| {
                    name == "Cargo.toml" || name == "package.json" || name == "pnpm-workspace.yaml"
                }) {
                    continue;
                }
                let record = &self.files[key];
                if let Some(guard) = record.guards.first() {
                    out.push((directory.clone(), (guard.clone(), record.expected.clone())));
                }
            }
        }
        out
    }

    /// 単位が受け持つファイルを、保存した実体・指定されたパス・そのパスのいまの解決先で表す。
    /// 解決し直すのは、install の間にディレクトリが差し替わっても同じファイルと分かるようにするため
    fn held_paths(unit: &Unit) -> BTreeSet<PathBuf> {
        let mut held = unit.files.clone();
        for path in &unit.claimed {
            held.insert(path.clone());
            held.insert(identity(path));
        }
        held
    }

    /// ファイルが準備済みの install 単位に含まれるか。監査だけの lock は含まれない。
    pub(super) fn manages(&self, path: &Path) -> bool {
        resolved_path(path).is_ok_and(|key| self.files.contains_key(&key))
    }

    /// この lockfile またはマニフェストを保持する単位を失敗にする。[`Self::fail_verification`] と違い、
    /// 同じディレクトリの独立した install（Cargo の隣の uv や Go）には影響しない。
    pub(super) fn fail_holder(&mut self, path: &Path, reason: String) -> bool {
        let key = identity(path);
        let mut recorded = false;
        for unit in &mut self.units {
            if unit.files.contains(&key) && unit.failure.is_none() {
                unit.failure = Some(reason.clone());
                unit.policy_failure = true;
                recorded = true;
            }
        }
        recorded
    }

    pub(super) fn fail_verification(&mut self, directory: &Path, reason: String) {
        let directory = identity(directory);
        for unit in &mut self.units {
            if unit.directories.contains(&directory) && unit.failure.is_none() {
                unit.failure = Some(reason.clone());
                unit.policy_failure = true;
            }
        }
    }

    /// 監査が保証したバイト列だけを採用する。後からディスクを読んだ内容は所有関係の証拠にならない。
    pub(super) fn accept_audit_lock(
        &mut self,
        path: &Path,
        before: &[u8],
        after: &[u8],
    ) -> Result<(), String> {
        let key = resolved_path(path).map_err(|error| error.to_string())?;
        let record = self
            .files
            .get_mut(&key)
            .ok_or("lockfile is outside the prepared transaction")?;
        if record.conflict.is_some() || record.expected.bytes.as_deref() != Some(before) {
            return Err("lockfile changed before the tracked audit".into());
        }
        let expected = FileState {
            bytes: Some(after.to_vec()),
            permissions: record.expected.permissions.clone(),
        };
        let current = read_record(record).map_err(|error| error.to_string())?;
        if !expected.matches(&current) {
            record.conflict = Some("lockfile changed after the tracked audit".into());
            return Err("lockfile changed after the tracked audit".into());
        }
        record.expected = expected;
        line_endings::preserve(record)
            .map_err(|error| format!("Cannot preserve lockfile line endings: {error}"))?;
        Ok(())
    }

    pub(super) fn checked_pin_baseline<'a>(
        &self,
        baseline: &'a crate::node_lock::PinBaseline,
    ) -> Result<Option<&'a (Vec<u8>, crate::node_lock::LockSnapshot)>, String> {
        let snapshot = baseline.snapshot.as_ref().map_err(Clone::clone)?.as_ref();
        self.check_lock(
            &baseline.directory.join("pnpm-lock.yaml"),
            snapshot.map(|(bytes, _)| bytes.as_slice()),
        )?;
        Ok(snapshot)
    }

    pub(super) fn check_lock(&self, path: &Path, bytes: Option<&[u8]>) -> Result<(), String> {
        let key = resolved_path(path).map_err(|error| error.to_string())?;
        let record = self
            .files
            .get(&key)
            .ok_or("lockfile is outside the prepared transaction")?;
        if record.conflict.is_some() || record.expected.bytes.as_deref() != bytes {
            return Err("lockfile differs from the tracked resolution".into());
        }
        let current = read_record(record).map_err(|error| error.to_string())?;
        if !record.expected.matches(&current) {
            return Err("lockfile changed outside a tracked operation".into());
        }
        Ok(())
    }

    fn repair_mise_locks(
        &mut self,
        index: usize,
        command: &PreparedInstall,
        runner: &mut impl FnMut(&PreparedInstall) -> InstallResult,
    ) {
        let Some(preservation) = self.tasks[index].mise_locks.as_ref() else {
            return;
        };
        let unit = self.task_units[index];
        let mut repair = match preservation.prepare(&self.files, command) {
            Ok(repair) => repair,
            Err(error) => {
                self.units[unit].failure = Some(error);
                return;
            }
        };
        for command in repair.commands.clone() {
            self.observe_trees(index, false);
            self.observe(unit, &BTreeSet::new());
            if self.units[unit].failure.is_some() {
                return;
            }
            let result = runner(&command);
            self.observe_trees(index, true);
            let managed = self.tasks[index].managed.clone();
            self.observe(unit, &managed);
            if !result.success {
                self.units[unit].failure.get_or_insert_with(|| {
                    format!(
                        "Mise platform lock regeneration failed: {}",
                        result.stderr.trim()
                    )
                });
            }
            if self.units[unit].failure.is_some() {
                return;
            }
            if let Err(error) = repair.checkpoint(&self.files) {
                self.units[unit].failure = Some(error);
                return;
            }
        }
        if let Err(error) = repair.validate(&self.files) {
            self.units[unit].failure = Some(error);
        }
    }

    fn observe_trees(&mut self, task: usize, owned: bool) {
        let unit = self.task_units[task];
        for tree in self.tasks[task].trees.clone() {
            let paths = match mise::tree_files(
                &tree,
                &self.mise_recovery_boundary,
                Some(&self.tasks[task].tree_links),
            ) {
                Ok(paths) => paths,
                Err(error) => {
                    self.units[unit].failure.get_or_insert(format!(
                        "Mise metadata changed or became unreadable: {error}"
                    ));
                    continue;
                }
            };
            if !paths.errors.is_empty() {
                self.units[unit].failure.get_or_insert_with(|| {
                    format!(
                        "Mise metadata changed or became unreadable: {}",
                        paths.errors.join("; ")
                    )
                });
            }
            for path in paths.paths {
                let key = identity(&path);
                if self.files.contains_key(&key) {
                    continue;
                }
                match FileGuard::capture(&path).and_then(|guard| {
                    if !guard.target.starts_with(&self.mise_recovery_boundary) {
                        return Err(io::Error::other(
                            "Mise metadata resolves outside the permitted recovery boundary",
                        ));
                    }
                    let state = guard.read()?;
                    Ok((guard, state))
                }) {
                    Ok((guard, state)) => {
                        if state.bytes.is_none() {
                            continue;
                        }
                        let conflict = if !owned {
                            Some("Mise metadata was created outside an install command".into())
                        } else if fs::symlink_metadata(&path)
                            .is_ok_and(|metadata| metadata.file_type().is_symlink())
                        {
                            Some("New mise metadata is a symlink; kept for manual recovery".into())
                        } else {
                            None
                        };
                        if conflict.is_some() {
                            self.units[unit]
                                .failure
                                .get_or_insert("External mise metadata change detected".into());
                        }
                        self.files.insert(
                            key.clone(),
                            FileRecord {
                                parent_permissions: vec![],
                                guards: vec![guard],
                                before: FileState {
                                    bytes: None,
                                    permissions: None,
                                },
                                expected: state,
                                conflict,
                            },
                        );
                        self.units[unit].files.insert(key.clone());
                        self.tasks[task].managed.insert(key.clone());
                        self.tasks[task].files.insert(key);
                    }
                    Err(error) => {
                        self.units[unit]
                            .failure
                            .get_or_insert(format!("Cannot observe mise metadata: {error}"));
                    }
                }
            }
        }
    }

    fn observe(&mut self, unit: usize, owned: &BTreeSet<PathBuf>) {
        for key in &self.units[unit].files.clone() {
            let record = self.files.get_mut(key).unwrap();
            if record.conflict.is_some() {
                self.units[unit]
                    .failure
                    .get_or_insert("External file change detected".into());
                continue;
            }
            match read_record(record) {
                Ok(state) if owned.contains(key) => {
                    record.expected = state;
                    if let Err(error) = line_endings::preserve(record) {
                        self.units[unit].failure.get_or_insert_with(|| {
                            format!(
                                "Cannot preserve line endings in {}: {error}",
                                for_display(key).display()
                            )
                        });
                    }
                }
                Ok(state) if record.expected.matches(&state) => {}
                Ok(_) => {
                    record.conflict = Some("File changed outside a package-manager command".into());
                }
                Err(error) => {
                    record.conflict = Some(error.to_string());
                }
            }
            if record.conflict.is_some() {
                self.units[unit]
                    .failure
                    .get_or_insert("External file change detected".into());
            }
        }
    }

    pub fn rollback(self) -> RollbackReport {
        self.rollback_with(|_, record| restore_record(record))
    }

    fn rollback_with(
        mut self,
        mut restore: impl FnMut(&Path, &FileRecord) -> FileOutcome,
    ) -> RollbackReport {
        let mut report = RollbackReport::default();
        for index in 0..self.units.len() {
            let Some(reason) = self.units[index].failure.clone() else {
                continue;
            };
            for task in 0..self.tasks.len() {
                if self.task_units[task] == index {
                    self.observe_trees(task, false);
                }
            }
            self.observe(index, &BTreeSet::new());
            let unit = &self.units[index];
            // 外部の変更を上書きしないため、そのファイルは戻せない。lock の検証の失敗では
            // パッケージマネージャーが成功しており、残ったファイルは互いに合っている。一部だけ
            // 戻すと、戻したマニフェストと残した lockfile が食い違うので、どのファイルも戻さない。
            // install の失敗では実行前の組が合っているので、戻せるファイルは戻す。
            let skipped = unit.policy_failure
                && unit
                    .files
                    .iter()
                    .any(|key| self.files[key].conflict.is_some());
            let files = unit
                .files
                .iter()
                .map(|key| {
                    let record = &self.files[key];
                    let outcome = match &record.conflict {
                        _ if !skipped => restore(key, record),
                        Some(reason) => FileOutcome::Conflict {
                            reason: reason.clone(),
                            backup: recovery_copy(record),
                        },
                        None if record.expected.matches(&record.before) => FileOutcome::Unchanged,
                        None => FileOutcome::Kept {
                            backup: recovery_copy(record),
                        },
                    };
                    (key.clone(), outcome)
                })
                .collect();
            report.units.push(FailedUnit {
                reason,
                directories: unit.directories.clone(),
                summaries: unit.summaries.clone(),
                files,
                held: Self::held_paths(unit),
                policy_failure: unit.policy_failure,
                skipped,
            });
        }
        report.lock_exemptions = self.lock_exemptions;
        report.node_managers = self.node_managers;
        report.resolved_managers = self.resolved_managers;
        report
    }
}

impl Task {
    fn new(label: &Path, command: Result<Option<PreparedInstall>, String>) -> Self {
        Self {
            label: label.into(),
            command,
            files: BTreeSet::new(),
            claimed: BTreeSet::new(),
            scope_paths: BTreeSet::new(),
            managed: BTreeSet::new(),
            summaries: BTreeSet::new(),
            rust_root: None,
            node_root: None,
            trees: vec![],
            tree_links: BTreeMap::new(),
            package_manager_pins: vec![],
            manager_configs: BTreeSet::new(),
            installs_manager: false,
            mise_locks: None,
            uv_lock: None,
        }
    }

    /// Node が lock を読み書きする前に実行する mise のタスク。
    fn runs_first(&self) -> bool {
        !self.package_manager_pins.is_empty() || self.installs_manager
    }
}
fn root(parent: &[usize], mut index: usize) -> usize {
    while parent[index] != index {
        index = parent[index];
    }
    index
}
fn identity(path: &Path) -> PathBuf {
    resolved_path(path).unwrap_or_else(|_| path.into())
}
fn tauri_pair(a: &Path, a_language: Language, b: &Path, b_language: Language) -> bool {
    let (node, rust) = match (a_language, b_language) {
        (Language::Node, Language::Rust) => (a, b),
        (Language::Rust, Language::Node) => (b, a),
        _ => return false,
    };
    node.file_name().is_some_and(|name| name == "package.json")
        && node.parent().is_some_and(|directory| {
            identity(&directory.join("src-tauri/Cargo.toml")) == identity(rust)
        })
}

fn gradle_root(directory: &Path, boundary: &Path) -> PathBuf {
    let directory = identity(directory);
    let boundary = identity(boundary);
    for candidate in directory
        .ancestors()
        .take_while(|candidate| candidate.starts_with(&boundary))
    {
        if ["settings.gradle", "settings.gradle.kts"]
            .iter()
            .any(|name| candidate.join(name).is_file())
        {
            if candidate == directory
                || detect_manifests(candidate).iter().any(|manifest| {
                    manifest.language == Language::Java
                        && manifest
                            .path
                            .parent()
                            .is_some_and(|parent| identity(parent) == directory)
                })
            {
                return candidate.into();
            }
            break;
        }
    }
    directory
}

fn managed_files(manager: &str, directory: &Path) -> Vec<PathBuf> {
    let names: &[&str] = match manager {
        "npm" | "pnpm" | "yarn" | "bun" => &[
            "package.json",
            "pnpm-lock.yaml",
            "package-lock.json",
            "npm-shrinkwrap.json",
            "yarn.lock",
            "bun.lock",
            "bun.lockb",
        ],
        "uv" => &["pyproject.toml", "uv.lock"],
        "poetry" => &["pyproject.toml", "poetry.lock"],
        "rye" => &[
            "pyproject.toml",
            "requirements.lock",
            "requirements-dev.lock",
        ],
        "pipenv" => &["Pipfile", "Pipfile.lock"],
        "go" => &["go.mod", "go.sum"],
        "bundle" => &["Gemfile", "Gemfile.lock"],
        "composer" => &["composer.json", "composer.lock"],
        "swift" => &["Package.swift", "Package.resolved"],
        "./gradlew" | "./gradlew.bat" => &GRADLE_WRAPPER_FILES,
        _ => &[],
    };
    let mut files: Vec<_> = names.iter().map(|name| directory.join(name)).collect();
    if manager == "go"
        && let Some(root) = directory.ancestors().find(|d| d.join("go.work").is_file())
    {
        files.push(root.join("go.work.sum"));
    }
    files
}

fn parent_permissions(target: &Path) -> Vec<(PathBuf, fs::Permissions)> {
    target
        .parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .filter_map(|path| {
            fs::metadata(path)
                .ok()
                .filter(|metadata| metadata.is_dir())
                .map(|metadata| (path.into(), metadata.permissions()))
        })
        .collect()
}
fn read_record(record: &FileRecord) -> io::Result<FileState> {
    for guard in &record.guards {
        guard.check()?;
    }
    FileState::read(&record.guards[0].target)
}

fn package_manager_matches(state: &FileState, expected: &str) -> bool {
    let Some(content) = state
        .bytes
        .as_deref()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
    else {
        return false;
    };
    let (_, body) = crate::manifest::split_utf8_bom(content);
    serde_json::from_str::<serde_json::Value>(body).is_ok()
        && crate::manifest::unique_top_level_string_property(body, "packageManager")
            .is_ok_and(|field| field.is_some_and(|(_, value)| value == expected))
}
fn restore_record(record: &FileRecord) -> FileOutcome {
    if let Some(reason) = &record.conflict {
        return FileOutcome::Conflict {
            reason: reason.clone(),
            backup: recovery_copy(record),
        };
    }
    let result = (|| -> io::Result<FileOutcome> {
        let current = read_record(record)?;
        if !record.expected.matches(&current) {
            return Err(io::Error::other("File changed before recovery"));
        }
        if record.before.matches(&current) {
            return Ok(FileOutcome::Unchanged);
        }
        let guard = &record.guards[0];
        match &record.before.bytes {
            Some(bytes) => {
                for (path, permissions) in record.parent_permissions.iter().rev() {
                    match fs::symlink_metadata(path) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            guard.check()?;
                            fs::create_dir(path)?;
                            fs::set_permissions(path, permissions.clone())?;
                        }
                        Err(error) => return Err(error),
                        Ok(_) => {}
                    }
                }
                write_checked(guard, &current, bytes, record.before.permissions.as_ref())?;
                if !record.before.matches(&read_record(record)?) {
                    return Err(io::Error::other("File changed after recovery"));
                }
                Ok(FileOutcome::Restored)
            }
            None => {
                guard.check()?;
                if !current.matches(&FileState::read(&guard.target)?) {
                    return Err(io::Error::other("File changed before removal"));
                }
                fs::remove_file(&guard.target)?;
                if !record.before.matches(&read_record(record)?) {
                    return Err(io::Error::other("File changed after removal"));
                }
                Ok(FileOutcome::Removed)
            }
        }
    })();
    match result {
        Ok(outcome) => outcome,
        Err(error) => FileOutcome::Failed {
            reason: error.to_string(),
            backup: recovery_copy(record),
        },
    }
}
fn recovery_copy(record: &FileRecord) -> Result<PathBuf, String> {
    if record.before.bytes.is_none()
        && record.guards.iter().any(
            |guard| match (guard.alias.parent(), guard.target.parent()) {
                (Some(alias), Some(original)) => {
                    resolved_path(alias).map_or(true, |current| current != original)
                }
                _ => true,
            },
        )
    {
        return Err(
            "Current parent has an unobserved target; kept without an absence receipt".into(),
        );
    }
    backup(&record.before)
}

impl RollbackReport {
    pub fn has_install_failures(&self) -> bool {
        self.units.iter().any(|unit| !unit.policy_failure)
    }
    pub fn node_manager(&self, directory: &Path) -> Option<(PathBuf, &'static str)> {
        self.node_managers.get(&identity(directory)).cloned()
    }
    /// pnpm の lock を読む実行ファイル。install と同じ実体を使う (#237)。
    pub fn pnpm_program(&self, directory: &Path) -> PathBuf {
        self.resolved_managers.pnpm(directory)
    }
    pub fn has_failures(&self) -> bool {
        !self.units.is_empty()
    }
    /// `path` (lockfile やマニフェスト) を受け持つ単位が失敗したか (#89)。
    ///
    /// 失敗した単位は受け持つファイルを元に戻すので、その lock は監査も照合もしない。
    /// 同じディレクトリにある独立した install (Cargo の隣の Bundler・Go・uv など) の失敗では
    /// 真にならず、install 後のまま残る別の単位の lock は通常どおり監査する。
    /// `InstallTransactions::fail_holder` と同じく、ディレクトリではなくファイルで判定する。
    pub fn holds(&self, path: &Path) -> bool {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.into());
        let key = identity(path);
        self.units.iter().any(|unit| {
            unit.held.contains(path) || unit.held.contains(&absolute) || unit.held.contains(&key)
        })
    }
    pub fn exclude_rust_audits(&self, plan: &mut RustAuditPlan) {
        plan.locks
            .retain(|lock| !self.holds(&lock.directory.join("Cargo.lock")));
        // lock の無いディレクトリとして記録されるのはマニフェストの親 (workspace の member の
        // ディレクトリ) で、単位が受け持つのは root の Cargo.lock なので、そのディレクトリの
        // Cargo.toml を受け持つ単位でも判定する。以前は lock だけで判定し、install に失敗した
        // member に `cannot audit --age: Cargo.lock not found` を余計に出していた (#178)
        plan.missing_lock_dirs.retain(|directory| {
            !self.holds(&directory.join("Cargo.lock")) && !self.holds(&directory.join("Cargo.toml"))
        });
    }
    pub(super) fn mark_result(&self, result: &mut OrchestratorResult) {
        self.mark_summary(&mut result.summary);
        // 固定版だけを同期した場合、mise 側は Skip のため取り消しを記録する Update がない。
        for write in &mut result.write_results {
            write
                .package_manager_syncs
                .retain(|sync| !self.holds(&sync.path));
        }
    }

    pub fn mark_summary(&self, summary: &mut UpdateSummary) {
        for (lock, entries) in &self.lock_exemptions {
            if !self.holds(lock) {
                summary.lock_age_exemptions.extend_from_slice(entries);
            }
        }
        for unit in &self.units {
            let incomplete = if unit.recovered() {
                ""
            } else if unit.skipped {
                "; recovery incomplete: a file changed outside depup, so no file of this install was restored and all were kept for manual recovery"
            } else {
                "; recovery incomplete: some files were kept for manual recovery"
            };
            for &index in &unit.summaries {
                let manifest = &mut summary.manifests[index];
                let key = identity(&manifest.path);
                if unit.files.get(&key).is_some_and(FileOutcome::restored) {
                    manifest.modified = false;
                }
                for result in &mut manifest.results {
                    if result.is_update() && result.write_error().is_none() {
                        result.record_cancellation(
                            format!(
                                "{} failed; update canceled: {}{incomplete}",
                                if unit.policy_failure {
                                    "lock verification"
                                } else {
                                    "install"
                                },
                                unit.reason
                            ),
                            crate::domain::UpdateCancellation {
                                lock_verification: unit.policy_failure,
                                recovered: unit.recovered(),
                            },
                        );
                    }
                }
            }
        }
    }
    pub fn print(&self, out: &mut impl Write, verbose: bool) -> io::Result<()> {
        for unit in &self.units {
            if !verbose {
                writeln!(
                    out,
                    "Updates canceled — {}",
                    if !unit.recovered() {
                        "recovery incomplete"
                    } else if unit.policy_failure {
                        "final lock verification failed"
                    } else {
                        "package manager install failed"
                    }
                )?;
                crate::output::write_wrapped(out, "  Cause: ", &unit.reason)?;
                // 単位のディレクトリは、照合のために正規化した形 (Windows の `\\?\` 付き) と
                // 絶対パスの形の両方を持つ。表示の形にそろえてから重複を除く (#177)
                let mut scope: Vec<String> = Vec::new();
                for directory in &unit.directories {
                    let shown = for_display(directory).display().to_string();
                    if !scope.contains(&shown) {
                        scope.push(shown);
                    }
                }
                crate::output::write_wrapped(out, "  Scope: ", &scope.join(", "))?;
            } else {
                writeln!(
                    out,
                    "{} failed; recovering project changes ({})",
                    if unit.policy_failure {
                        "Lock verification"
                    } else {
                        "Install"
                    },
                    unit.reason
                )?;
            }
            for (path, outcome) in &unit.files {
                // 単位の最も浅いディレクトリからの相対パスで出す。最も深いディレクトリからに
                // すると、root と member の両方を持つ単位で、どちらの Cargo.toml も
                // `Cargo.toml` になって区別できない (#177)
                let display_path = if verbose {
                    path.as_path()
                } else {
                    unit.directories
                        .iter()
                        .filter_map(|directory| path.strip_prefix(directory).ok())
                        .max_by_key(|path| path.components().count())
                        .unwrap_or(path)
                };
                match outcome {
                    FileOutcome::Unchanged => {}
                    FileOutcome::Restored => {
                        writeln!(out, "  restored {}", for_display(display_path).display())?
                    }
                    FileOutcome::Removed => writeln!(
                        out,
                        "  removed {} (created during install)",
                        for_display(display_path).display()
                    )?,
                    FileOutcome::Conflict { reason, backup }
                    | FileOutcome::Failed { reason, backup } => {
                        writeln!(
                            out,
                            "  recovery failed for {}: {reason}; current file kept",
                            for_display(path).display()
                        )?;
                        print_backup(out, path, backup)?;
                    }
                    FileOutcome::Kept { backup } => {
                        writeln!(
                            out,
                            "  kept {} unrestored: another file of this install could not be restored",
                            for_display(path).display()
                        )?;
                        print_backup(out, path, backup)?;
                    }
                }
            }
            if unit.recovered() {
                writeln!(
                    out,
                    "{}",
                    if verbose {
                        "  The project files are back to their state before this run."
                    } else {
                        "  Recovery: project files restored to their state before this run."
                    }
                )?;
            } else if unit.skipped {
                writeln!(
                    out,
                    "{}",
                    if verbose {
                        "  Recovery was skipped: a file of this install changed outside depup, so none of its files were restored. The files listed above keep this run's changes, and whether they still match each other was not checked. Review the external change and the recovery information above before restoring them."
                    } else {
                        "  Recovery: skipped because a file changed outside depup; no files restored. The files kept above were not checked for consistency."
                    }
                )?;
            } else {
                writeln!(
                    out,
                    "{}",
                    if verbose {
                        "  Recovery is incomplete: the files kept above need manual recovery. Until then, they may not match the restored files."
                    } else {
                        "  Recovery: incomplete; files kept above need manual recovery and may not match restored files."
                    }
                )?;
            }
            if !verbose {
                if unit.recovered() {
                    let node_managers: BTreeSet<_> = self
                        .node_managers
                        .values()
                        .filter(|(directory, _)| unit.directories.contains(&identity(directory)))
                        .map(|(_, manager)| *manager)
                        .collect();
                    if node_managers.len() == 1
                        && !unit.files.keys().any(|path| path.ends_with("Cargo.toml"))
                    {
                        writeln!(
                            out,
                            "  Next: run {} install in the scope above to align node_modules with the restored lockfile.",
                            node_managers.first().unwrap()
                        )?;
                    } else {
                        writeln!(
                            out,
                            "  Next: re-run the package manager to align installed artifacts with the restored lockfile."
                        )?;
                    }
                } else {
                    writeln!(
                        out,
                        "  Next: review the kept files and recovery copies above before running the package manager."
                    )?;
                }
                writeln!(
                    out,
                    "  Installed artifacts (such as node_modules or target) were retained."
                )?;
                writeln!(out)?;
            } else {
                writeln!(
                    out,
                    "  Install artifacts are retained. Re-run the package manager after recovery{}",
                    if unit.policy_failure {
                        "."
                    } else {
                        "; age audits for this project were skipped."
                    }
                )?;
            }
        }
        Ok(())
    }
}

fn print_backup(
    out: &mut impl Write,
    path: &Path,
    backup: &Result<PathBuf, String>,
) -> io::Result<()> {
    match backup {
        Ok(backup)
            if backup
                .file_name()
                .is_some_and(|name| name == "originally-absent") =>
        {
            writeln!(
                out,
                "    Original file was absent (receipt: {}). Review and remove {} after resolving the conflict.",
                for_display(backup).display(),
                for_display(path).display()
            )
        }
        Ok(backup) => writeln!(
            out,
            "    Pre-write copy: {}. Restore it to {} after resolving the conflict.",
            for_display(backup).display(),
            for_display(path).display()
        ),
        Err(error) => writeln!(out, "    Recovery copy failed: {error}"),
    }
}

mod cargo;
mod line_endings;
mod managers;
pub(crate) use managers::inherited_config;
mod mise;
mod mise_lock;
mod scope;
mod uv_lock;

#[cfg(test)]
mod tests;
