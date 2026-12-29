//! 明示指定による lock の再解決。最終 lock のすべての検証が通るまで、解決結果は仮のものとする。
use super::age::{node_age_failure, print_rust_audit, rust_age_failure, rust_restore_reason};
use super::transaction::InstallTransactions;
use super::*;
use crate::cargo_rollback::audit::{AuditReceipt, LockAgeAuditResult};
use crate::cargo_scope::CargoAnchor;
use crate::cli::CliArgs;
use crate::domain::{LockAgeFailure, LockRefreshResult};
use crate::file_snapshot::{FileGuard, FileState};
use crate::manifest::{is_crates_io_source, parse_lock_packages};
use crate::node_lock::NodeLockAuditResult;
use crate::orchestrator::osv_report::RollbackOsvChecks;
use crate::package_manager::{InstallResult, PreparedInstall, SystemPackageManager};
use crate::progress::Progress;
use async_trait::async_trait;

pub(super) fn plan_jobs(
    jobs: &mut Vec<InstallJob>,
    orchestrator: &Orchestrator,
    result: &OrchestratorResult,
    node: &[InstallJob],
    stopped_node_jobs: Vec<InstallJob>,
) {
    jobs.retain(|job| !matches!(job.language, Language::Node | Language::Rust));
    jobs.extend(node.iter().map(|job| {
        InstallJob {
            directory: job.directory.clone(),
            language: Language::Node,
            policy: job.policy.clone(),
            manifests: job.manifests.clone(),
            scope: blocked_reason(result, &job.directory, Language::Node)
                .map_or(Ok(InstallScope::Refresh), Err),
        }
    }));
    // 事前検査で止めた範囲は `node` に入っていない。再解決はしないが、結果から抜け落ちて
    // 「再解決できる範囲がない」と報告しないよう、止めた理由つきの失敗として残す。
    jobs.extend(stopped_node_jobs);
    let mut roots: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    let boundary = orchestrator.rust_lock_boundary();
    let stopped = stopped_cargo_roots(result);
    let stopped_paths = stopped_cargo_paths(result);
    for manifest in result.summary.by_language(Language::Rust) {
        if stopped_paths.contains(
            &crate::file_snapshot::resolved_path(&manifest.path)
                .unwrap_or_else(|_| manifest.path.clone()),
        ) {
            continue;
        }
        match crate::cargo_scope::rust_resolution_directory(&manifest.path, &boundary) {
            Ok(root) if !stopped.contains(&root) => {
                roots.entry(root).or_default().push(manifest.path.clone())
            }
            Ok(_) => {}
            Err(error) => jobs.push(InstallJob {
                directory: manifest.path.parent().unwrap_or(Path::new(".")).into(),
                language: Language::Rust,
                policy: Ok(orchestrator.resolved_age_policy_for(&boundary)),
                manifests: vec![manifest.path.clone()],
                scope: Err(error),
            }),
        }
    }
    let shared = RustLockGroups::collect(orchestrator, result).locks;
    for (directory, manifests) in roots {
        jobs.push(InstallJob {
            policy: shared
                .iter()
                .find(|(root, _)| {
                    crate::file_snapshot::resolved_path(root).is_ok_and(|root| root == directory)
                })
                .map_or_else(
                    || install_age_policy(orchestrator, result, &directory, Language::Rust),
                    |(_, group)| Ok(group.policy.clone()),
                ),
            scope: blocked_reason(result, &directory, Language::Rust)
                .map_or(Ok(InstallScope::Refresh), Err),
            directory,
            language: Language::Rust,
            manifests,
        });
    }
    jobs.sort_by(|a, b| {
        a.directory
            .cmp(&b.directory)
            .then_with(|| a.language.to_string().cmp(&b.language.to_string()))
    });
}

fn blocked_reason(
    result: &OrchestratorResult,
    directory: &Path,
    language: Language,
) -> Option<String> {
    if result
        .summary
        .by_language(language)
        .any(|manifest| in_scope(&manifest.path, directory) && manifest.failed_count() > 0)
    {
        return Some("lock refresh was stopped because a manifest update failed".into());
    }
    result.errors.iter().find_map(|error| match error {
        crate::orchestrator::OrchestratorError::ManifestParseError { path, .. }
        | crate::orchestrator::OrchestratorError::WriteError { path, .. }
            if in_scope(Path::new(path), directory) =>
        {
            Some(
                "lock refresh was stopped because a manifest could not be parsed or written".into(),
            )
        }
        _ => None,
    })
}

fn in_scope(path: &Path, directory: &Path) -> bool {
    // 識別情報を読めないと、失敗した宣言が独立しているとは断定できない。
    crate::file_snapshot::resolved_path(path)
        .and_then(|path| {
            crate::file_snapshot::resolved_path(directory)
                .map(|directory| path.starts_with(directory))
        })
        .unwrap_or(true)
}

#[derive(Default)]
struct Snapshot {
    bytes: Option<Vec<u8>>,
    packages: BTreeSet<(String, String)>,
    protected: BTreeSet<String>,
    cargo_external: BTreeSet<(String, String, String)>,
    node_direct: BTreeMap<PathBuf, BTreeMap<String, String>>,
    node_direct_edges: crate::node_lock::DirectEdges,
}

fn lock_path(job: &InstallJob) -> PathBuf {
    job.directory.join(if job.language == Language::Rust {
        "Cargo.lock"
    } else {
        "pnpm-lock.yaml"
    })
}

#[async_trait(?Send)]
trait Verification: Sync {
    async fn osv_change(
        &self,
        language: Language,
        name: &str,
        before: &[String],
        after: &[String],
    ) -> Result<Option<crate::osv::RiskTradeoff>, String> {
        for version in after.iter().filter(|version| !before.contains(version)) {
            self.osv(language, name, version).await?;
        }
        Ok(None)
    }
    /// `pnpm` は Node の lock を読む実行ファイル。install と同じ実体を渡す (#237)。
    async fn snapshot(&self, job: &InstallJob, pnpm: &Path) -> Result<Snapshot, String>;
    async fn cargo_age(
        &self,
        job: &InstallJob,
        cargo: &CargoAnchor,
        baseline: &RegistryLockEntries,
        git_baseline: &GitBaseline,
        preferred: &PreferredVersions,
        progress: &Progress,
    ) -> (LockAgeAuditResult, Option<AuditReceipt>);
    async fn node_age(
        &self,
        job: &InstallJob,
        pnpm: &Path,
        progress: &Progress,
    ) -> NodeLockAuditResult;
    async fn osv(&self, language: Language, name: &str, version: &str) -> Result<(), String>;
}

struct SystemVerification<'a>(&'a Orchestrator);

#[async_trait(?Send)]
impl Verification for SystemVerification<'_> {
    async fn osv_change(
        &self,
        language: Language,
        name: &str,
        before: &[String],
        after: &[String],
    ) -> Result<Option<crate::osv::RiskTradeoff>, String> {
        self.0
            .assess_osv_change(language, name, before, after)
            .await
    }
    async fn snapshot(&self, job: &InstallJob, pnpm: &Path) -> Result<Snapshot, String> {
        match std::fs::symlink_metadata(lock_path(job)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Snapshot::default());
            }
            Err(error) => return Err(error.to_string()),
            Ok(_) => {}
        }
        if job.language == Language::Node {
            let (bytes, node) = crate::node_lock::refresh_snapshot(&job.directory, pnpm).await?;
            let packages = crate::node_lock::osv_packages(&node)?;
            return Ok(Snapshot {
                bytes: Some(bytes),
                packages,
                protected: node.protected,
                node_direct: node.direct,
                node_direct_edges: node.direct_edges,
                ..Default::default()
            });
        }
        cargo_snapshot(&lock_path(job))
    }
    async fn cargo_age(
        &self,
        job: &InstallJob,
        cargo: &CargoAnchor,
        baseline: &RegistryLockEntries,
        git_baseline: &GitBaseline,
        preferred: &PreferredVersions,
        progress: &Progress,
    ) -> (LockAgeAuditResult, Option<AuditReceipt>) {
        self.0
            .enforce_lock_age_rust_tracked(
                cargo,
                job.policy.as_ref().expect("prepared policy"),
                baseline,
                git_baseline,
                preferred,
                progress.bar().as_ref(),
            )
            .await
    }
    async fn node_age(
        &self,
        job: &InstallJob,
        pnpm: &Path,
        progress: &Progress,
    ) -> NodeLockAuditResult {
        crate::node_lock::audit_node_lock_with_npm(
            &job.directory,
            "pnpm",
            pnpm,
            job.policy.as_ref().expect("prepared policy"),
            progress.bar().as_ref(),
            Some(&self.0.npm),
        )
        .await
    }
    async fn osv(&self, language: Language, name: &str, version: &str) -> Result<(), String> {
        self.0
            .check_locked_version(
                if language == Language::Rust {
                    "crates.io"
                } else {
                    "npm"
                },
                name,
                version,
            )
            .await
    }
}

fn cargo_snapshot(path: &Path) -> Result<Snapshot, String> {
    let (content, entries) = read_audit_lock(path)?;
    let cargo_external = parse_lock_packages(&content)
        .into_iter()
        .filter_map(|package| {
            let source = package
                .source
                .filter(|source| !is_crates_io_source(source))?;
            Some((package.name, package.version, source))
        })
        .collect();
    Ok(Snapshot {
        bytes: Some(content.into_bytes()),
        packages: entries
            .into_iter()
            .flat_map(|(name, versions)| {
                versions
                    .into_iter()
                    .map(move |version| (name.clone(), version))
            })
            .collect(),
        cargo_external,
        ..Default::default()
    })
}

/// Cargo はクエリに要求された Git 参照を、フラグメントに解決後のコミットを記録する。
fn is_commit_pinned_git_source(source: &str) -> bool {
    let Some(url) = source
        .strip_prefix("git+")
        .and_then(|source| reqwest::Url::parse(source).ok())
    else {
        return false;
    };
    let mut query = url.query_pairs();
    let Some((key, rev)) = query.next() else {
        return false;
    };
    key == "rev"
        && query.next().is_none()
        && rev.len() == 40
        && rev.bytes().all(|byte| byte.is_ascii_hexdigit())
        && url
            .fragment()
            .is_some_and(|commit| commit.eq_ignore_ascii_case(&rev))
}

/// 復元用スナップショットを検証完了まで保持したまま、明示指定の処理を実行する。
pub async fn run(
    args: &CliArgs,
    orchestrator: &Orchestrator,
    plan: &InstallPlan,
    result: &mut OrchestratorResult,
) -> InstallOutcome {
    let pm = SystemPackageManager::new();
    run_with(
        args,
        orchestrator,
        plan,
        result,
        &SystemVerification(orchestrator),
        |command| pm.run_prepared_install(command),
    )
    .await
}

async fn run_with(
    args: &CliArgs,
    orchestrator: &Orchestrator,
    plan: &InstallPlan,
    result: &mut OrchestratorResult,
    verifier: &impl Verification,
    mut runner: impl FnMut(&PreparedInstall) -> InstallResult,
) -> InstallOutcome {
    if args.dry_run {
        return InstallOutcome {
            install_failed: false,
            audit_failed: false,
            report_error: None,
        };
    }
    let jobs: Vec<_> = plan
        .jobs
        .iter()
        .filter(|job| matches!(job.language, Language::Node | Language::Rust))
        .collect();
    let mut tx =
        InstallTransactions::begin_for_run(plan, result, &orchestrator.rust_lock_boundary());
    note_node_package_managers(args, &tx);
    let mut progress = Progress::new(!args.quiet);
    let mut baselines = BTreeMap::new();
    let mut admitted = BTreeMap::new();
    let mut osv_notices = BTreeMap::new();
    let mut errors = BTreeMap::new();
    // 計画の段階で止めた範囲 (宣言の更新の失敗や事前検査) は再解決しないので、その理由を
    // 結果のエラーに残す。残さないと、共有の install 単位の失敗という一般的な文になる。
    for job in &jobs {
        if let Err(reason) = &job.scope {
            errors
                .entry(job.directory.clone())
                .or_insert_with(|| reason.clone());
        }
    }
    let mut audit_failed = false;
    let mut rollback_osv = RollbackOsvChecks::default();
    // mise が入れ直したパッケージマネージャーは、ここで実体を解決し直す (#237)。
    tx.execute_linked_mise(&mut |command| {
        progress.spinner("Installing the selected Node package manager");
        runner(command)
    });
    let manifests = tx.declaration_snapshots();
    for job in &jobs {
        if tx.pending_report().holds(&lock_path(job)) {
            continue;
        }
        progress.spinner(&format!("Reading {} lock refresh baseline", job.language));
        match read_refresh_baseline(job, result, &tx, verifier).await {
            Ok(snapshot) => {
                baselines.insert((job.directory.clone(), job.language.to_string()), snapshot);
            }
            Err(error) => reject(&mut tx, &mut errors, job, error),
        }
    }
    tx.execute(|command| {
        progress.spinner(&format!("Resolving {} lock refresh", command.language));
        runner(command)
    });
    // 再解決はジョブごとに lock を検証する。通常 install 用の欠落判定や基準版の複製は不要。
    let rust_locks = RustLockGroups::collect(orchestrator, result).locks;
    let age_check = RefreshAgeCheck {
        verifier,
        rust_locks: &rust_locks,
        verbose: args.verbose,
    };
    for job in &jobs {
        if tx.pending_report().holds(&lock_path(job)) {
            continue;
        }
        let key = (job.directory.clone(), job.language.to_string());
        let Some(before) = baselines.get(&key) else {
            continue;
        };
        progress.spinner(&format!("Verifying {} lock refresh", job.language));
        let age = age_check
            .verify(
                job,
                before,
                &mut tx,
                &mut result.summary.lock_age_failures,
                &mut rollback_osv,
                &progress,
            )
            .await;
        if let Err(error) = age {
            reject(&mut tx, &mut errors, job, error);
            continue;
        }
        let checked =
            check_refreshed_lock(job, before, &result.summary, &tx, verifier, &progress).await;
        match checked {
            Ok((snapshot, notices)) => {
                osv_notices.insert(key.clone(), notices);
                admitted.insert(key, snapshot);
            }
            Err(error) => reject(&mut tx, &mut errors, job, error),
        }
    }
    // 共有 lock の全コピーではなく、アプリの直接の importer と Cargo root の辺を照合する。
    for job in &jobs {
        if tx.pending_report().holds(&lock_path(job)) {
            continue;
        }
        if let Err(error) = check_tauri(
            job,
            &admitted,
            &tx,
            verifier,
            &orchestrator.rust_lock_boundary(),
        )
        .await
        {
            reject(&mut tx, &mut errors, job, error);
        }
    }
    verify_manifests(&manifests, &mut tx, &mut errors);
    tx.materialize_nodes(|command| {
        progress.spinner("Installing verified pnpm lockfile");
        runner(command)
    });
    // lifecycle script が検証後に別の解決結果へ差し替えることを許さない。
    for job in &jobs {
        if tx.pending_report().holds(&lock_path(job)) {
            continue;
        }
        if let Some(snapshot) = admitted.get(&(job.directory.clone(), job.language.to_string()))
            && let Err(error) = tx.check_lock(&lock_path(job), snapshot.bytes.as_deref())
        {
            reject(&mut tx, &mut errors, job, error);
        }
    }
    verify_manifests(&manifests, &mut tx, &mut errors);
    progress.finish_and_clear();
    let report = tx.rollback();
    let report_error = report.print(&mut std::io::stderr(), args.verbose).err();
    report.mark_result(result);
    rollback_osv.warn(orchestrator, result, args.quiet).await;
    if jobs.is_empty() {
        let reason = "no eligible pnpm or Cargo lock refresh scope was found";
        eprintln!("Error: {reason}");
        result.summary.lock_refreshes.push(LockRefreshResult {
            directory: args.path.clone(),
            language: None,
            status: "unsupported".into(),
            changed: false,
            error: Some(reason.into()),
        });
    }
    for job in jobs {
        let key = (job.directory.clone(), job.language.to_string());
        let failed = report.holds(&lock_path(job));
        if !failed && let Some(notices) = osv_notices.remove(&key) {
            audit_failed |=
                super::security::print_notices(notices, result, orchestrator.live_osv_details());
        }
        result.summary.lock_refreshes.push(LockRefreshResult {
            directory: job.directory.clone(),
            language: Some(job.language),
            status: if failed { "failed" } else { "completed" }.into(),
            changed: !failed
                && baselines
                    .get(&key)
                    .zip(admitted.get(&key))
                    .is_some_and(|(before, after)| before.bytes != after.bytes),
            error: failed.then(|| {
                errors.get(&job.directory).cloned().unwrap_or_else(|| {
                    "this shared install unit failed; see recovery report".into()
                })
            }),
        });
    }
    InstallOutcome {
        install_failed: report.has_install_failures(),
        audit_failed: audit_failed
            || !result.summary.lock_age_failures.is_empty()
            || !errors.is_empty()
            || result
                .summary
                .lock_refreshes
                .iter()
                .any(|item| item.status != "completed"),
        report_error,
    }
}

fn reject(
    tx: &mut InstallTransactions,
    errors: &mut BTreeMap<PathBuf, String>,
    job: &InstallJob,
    error: String,
) {
    tx.fail_verification(&job.directory, error.clone());
    errors.insert(job.directory.clone(), error);
}

/// 再解決の前の lock を、結果と比べる基準として読む。
///
/// pnpm の版を固定した実行では、固定の前に確かめた lock を基準にする。読んだ内容が
/// 準備のときの lock と違えば (途中で書き換えられた)、基準にせずにエラーを返す。
async fn read_refresh_baseline(
    job: &InstallJob,
    result: &OrchestratorResult,
    tx: &InstallTransactions,
    verifier: &impl Verification,
) -> Result<Snapshot, String> {
    let snapshot = if job.language == Language::Node
        && let Some(pin) = result.pnpm_pin_baseline(&job.directory)
    {
        match tx.checked_pin_baseline(pin)? {
            Some((bytes, node)) => Snapshot {
                bytes: Some(bytes.clone()),
                packages: crate::node_lock::osv_packages(node)?,
                protected: node.protected.clone(),
                node_direct: node.direct.clone(),
                node_direct_edges: node.direct_edges.clone(),
                ..Default::default()
            },
            None => Snapshot::default(),
        }
    } else {
        verifier
            .snapshot(job, &tx.pnpm_program(&job.directory))
            .await?
    };
    tx.check_lock(&lock_path(job), snapshot.bytes.as_deref())?;
    Ok(snapshot)
}

/// 再解決した lock の版が age を満たすかを、ジョブごとに確かめる。
struct RefreshAgeCheck<'a, V> {
    verifier: &'a V,
    rust_locks: &'a BTreeMap<PathBuf, RustLockGroup>,
    verbose: bool,
}

impl<V: Verification> RefreshAgeCheck<'_, V> {
    /// 違反を `failures` に積んで終了コードに反映し、lock を戻す理由があれば `Err` で返す。
    ///
    /// Rust では、実行前からあった版の違反も報告するが、戻すかどうかは今回入った版で決める。
    /// 監査した lock の引き受けに失敗しても、違反の記録と表示を済ませてから `Err` を返す。
    async fn verify(
        &self,
        job: &InstallJob,
        before: &Snapshot,
        tx: &mut InstallTransactions,
        failures: &mut Vec<LockAgeFailure>,
        rollback_osv: &mut RollbackOsvChecks,
        progress: &Progress,
    ) -> Result<(), String> {
        if job.language != Language::Rust {
            let audit = self
                .verifier
                .node_age(job, &tx.pnpm_program(&job.directory), progress)
                .await;
            if !audit.has_failures() {
                tx.record_exemptions(&lock_path(job), audit.exemptions);
                return Ok(());
            }
            failures.push(node_age_failure(&job.directory, &audit));
            return Err(audit.failure_messages().join("; "));
        }
        let baseline =
            before
                .packages
                .iter()
                .fold(RegistryLockEntries::new(), |mut out, (name, version)| {
                    out.entry(name.clone()).or_default().push(version.clone());
                    out
                });
        let empty = PreferredVersions::new();
        let preferred = self
            .rust_locks
            .get(&job.directory)
            .map_or(&empty, |lock| &lock.preferred);
        let git_baseline = before
            .cargo_external
            .iter()
            .filter(|(_, _, source)| source.starts_with("git+"))
            .cloned()
            .collect();
        let cargo = tx.cargo_anchor(&job.directory);
        let (audit, receipt) = self
            .verifier
            .cargo_age(job, &cargo, &baseline, &git_baseline, preferred, progress)
            .await;
        tx.record_exemptions(&lock_path(job), audit.exemptions.clone());
        rollback_osv.record(&job.directory, &audit);
        let ownership = receipt.map_or(Ok(()), |receipt| {
            tx.accept_audit_lock(&lock_path(job), &receipt.before, &receipt.after)
        });
        failures.extend(rust_age_failure(
            &job.directory,
            &audit,
            ownership.as_ref().err().cloned(),
        ));
        if job
            .policy
            .as_ref()
            .expect("prepared policy")
            .min_age
            .is_some()
        {
            print_rust_audit(&job.directory, &audit, self.verbose, progress);
        }
        ownership.and_then(|_| rust_restore_reason(&audit, &baseline).map_or(Ok(()), Err))
    }
}

fn verify_manifests(
    manifests: &[(PathBuf, (FileGuard, FileState))],
    tx: &mut InstallTransactions,
    errors: &mut BTreeMap<PathBuf, String>,
) {
    for (directory, (guard, before)) in manifests {
        if guard
            .read()
            .map_or(true, |current| !before.matches(&current))
        {
            let error =
                "a manifest changed during lock refresh; declarations must remain unchanged"
                    .to_string();
            tx.fail_verification(directory, error.clone());
            errors.insert(directory.clone(), error);
        }
    }
}

/// 再解決した lock を検証し、採用できればそのスナップショットと OSV の通知を返す。
///
/// 失敗したときの理由はこの順に決まる: lock の読み取り → 実行で書いた lock との照合 →
/// pnpm の更新先への到達 → 方針を確かめられない外部の依存の変化 → OSV →
/// ネットワーク処理の後の lock の再照合 (OSV が失敗したら再照合しない)。
async fn check_refreshed_lock(
    job: &InstallJob,
    before: &Snapshot,
    summary: &crate::domain::UpdateSummary,
    tx: &InstallTransactions,
    verifier: &impl Verification,
    progress: &Progress,
) -> Result<(Snapshot, super::security::Notices), String> {
    let snapshot = verifier
        .snapshot(job, &tx.pnpm_program(&job.directory))
        .await?;
    tx.check_lock(&lock_path(job), snapshot.bytes.as_deref())?;
    if job.language == Language::Node {
        let failures =
            crate::node_lock::target_failures(summary, &job.directory, &snapshot.node_direct_edges);
        if !failures.is_empty() {
            return Err(failures
                .into_iter()
                .map(|failure| failure.message)
                .collect::<Vec<_>>()
                .join("; "));
        }
    }
    let is_pinned_initial_cargo_lock = job.language == Language::Rust
        && before.bytes.is_none()
        && snapshot
            .cargo_external
            .iter()
            .all(|(_, _, source)| is_commit_pinned_git_source(source));
    if snapshot.protected != before.protected
        || (snapshot.cargo_external != before.cargo_external && !is_pinned_initial_cargo_lock)
    {
        return Err(
            "lock refresh changed an external dependency whose registry policy cannot be verified"
                .into(),
        );
    }
    let notices = check_osv(
        verifier,
        job.language,
        &before.packages,
        &snapshot.packages,
        progress,
    )
    .await?;
    // ネットワーク処理の後、採用したバイト列を再確認する。
    tx.check_lock(&lock_path(job), snapshot.bytes.as_deref())?;
    Ok((snapshot, notices))
}

async fn check_osv(
    verifier: &impl Verification,
    language: Language,
    before: &BTreeSet<(String, String)>,
    after: &BTreeSet<(String, String)>,
    progress: &Progress,
) -> Result<super::security::Notices, String> {
    super::security::check_changes(before, after, progress, |name, before, after| async move {
        verifier.osv_change(language, &name, &before, &after).await
    })
    .await
}

async fn check_tauri(
    job: &InstallJob,
    snapshots: &BTreeMap<(PathBuf, String), Snapshot>,
    tx: &InstallTransactions,
    verifier: &impl Verification,
    boundary: &Path,
) -> Result<(), String> {
    let mut apps = BTreeSet::new();
    for path in &job.manifests {
        if path.ends_with("src-tauri/Cargo.toml")
            && let Some(app) = path.parent().and_then(Path::parent)
        {
            apps.insert(app.to_path_buf());
        }
        if path.file_name().is_some_and(|name| name == "package.json")
            && path
                .parent()
                .is_some_and(|root| root.join("src-tauri/Cargo.toml").is_file())
        {
            apps.insert(path.parent().unwrap().to_path_buf());
        }
    }
    let mut workspaces = NodeWorkspaces::default();
    for app in apps {
        let manifest = app.join("src-tauri/Cargo.toml");
        let node_dir = workspaces.directory(&app.join("package.json"));
        let owned;
        let node = if let Some(snapshot) =
            snapshots.get(&(node_dir.clone(), Language::Node.to_string()))
        {
            snapshot
        } else {
            let peer = InstallJob {
                directory: node_dir,
                language: Language::Node,
                policy: job.policy.clone(),
                scope: Ok(InstallScope::Refresh),
                manifests: vec![app.join("package.json")],
            };
            owned = verifier
                .snapshot(&peer, &tx.pnpm_program(&peer.directory))
                .await?;
            &owned
        };
        let app_identity = app.canonicalize().map_err(|error| error.to_string())?;
        let Some(direct) = node.node_direct.get(&app_identity) else {
            return Err("cannot verify the Tauri app's direct pnpm importer".into());
        };
        let npm: Vec<_> = crate::tauri_sync::TAURI_NPM_PACKAGES
            .iter()
            .filter_map(|name| direct.get(*name))
            .collect();
        if npm.is_empty() {
            continue;
        }
        let root = crate::cargo_scope::rust_resolution_directory(&manifest, boundary)
            .map_err(|error| error.to_string())?;
        let (lock, _) = read_audit_lock(&root.join("Cargo.lock"))?;
        let rust = locked_tauri_version(&manifest, &lock)?;
        if npm
            .iter()
            .any(|version| !crate::tauri_sync::versions_match(version, &rust))
        {
            return Err(
                "the final Tauri npm/Cargo lock versions have different major.minor series".into(),
            );
        }
    }
    Ok(())
}

fn locked_tauri_version(manifest: &Path, lock: &str) -> Result<String, String> {
    let manifest: toml::Value =
        toml::from_str(&std::fs::read_to_string(manifest).map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())?;
    let name = manifest
        .get("package")
        .and_then(|package| package.get("name"))
        .and_then(toml::Value::as_str)
        .ok_or("cannot identify the Tauri app's Cargo package name")?;
    let packages = parse_lock_packages(lock);
    let roots: Vec<_> = packages
        .iter()
        .filter(|package| package.source.is_none() && package.name == name)
        .collect();
    let [root] = roots.as_slice() else {
        return Err(
            "cannot uniquely identify the Tauri app's Cargo root package in the lock".into(),
        );
    };
    let candidates: Vec<_> = packages
        .iter()
        .filter(|package| {
            package.name == crate::tauri_sync::TAURI_CRATE
                && root.dependencies.iter().any(|edge| {
                    edge.name == package.name
                        && edge
                            .version
                            .as_ref()
                            .is_none_or(|version| version == &package.version)
                        && edge.source.as_ref().is_none_or(|source| {
                            package.source.as_ref().is_some_and(|candidate| {
                                candidate.split('#').next() == Some(source.as_str())
                            })
                        })
                })
        })
        .collect();
    let [tauri] = candidates.as_slice() else {
        return Err("cannot uniquely identify the Tauri app's direct Cargo lock version".into());
    };
    Ok(tauri.version.clone())
}

#[cfg(test)]
mod tests;
