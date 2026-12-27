//! 既定の `--install`。パッケージマネージャーは、`--age` 監査の完了まで開いたままの
//! 復元用トランザクション内で動く。この実行で追加した版が lockfile に残って
//! `--age` を満たさない場合、または lockfile を検証できなかった場合は、install 単位を
//! 実行前の状態へ戻す。実行前から lock にあった版の違反は報告するが、
//! 復元の理由にはしない。
use super::age::{
    age_problem, named, node_age_failure, print_rust_audit, rust_age_failure, rust_restore_reason,
};
use super::transaction::InstallTransactions;
use super::*;
use crate::cargo_rollback::audit::{AuditReceipt, LockAgeAuditResult};
use crate::cargo_rollback::report::lock_mismatch_lines;
use crate::cargo_scope::CargoAnchor;
use crate::cli::CliArgs;
use crate::domain::{LockAgeFailure, UpdateSummary};
use crate::node_lock::{NodeBaseline, NodeLockAuditResult, UnverifiedKind};
use crate::orchestrator::osv_report::RollbackOsvChecks;
use crate::package_manager::{InstallResult, PreparedInstall, SystemPackageManager};
use crate::progress::Progress;
use async_trait::async_trait;
use colored::Colorize;
use indicatif::ProgressBar;

mod security;
use security::audit_osv;

/// 既定の install の監査。テストではレジストリと Cargo へのアクセスを差し替える。
#[async_trait(?Send)]
pub(crate) trait Checks {
    fn osv_enabled(&self) -> bool {
        false
    }
    async fn osv_change(
        &self,
        _language: Language,
        _name: &str,
        _before: &[String],
        _after: &[String],
    ) -> Result<Option<crate::osv::RiskTradeoff>, String> {
        Ok(None)
    }
    async fn rust_lock(
        &self,
        lock: &RustLockPlan,
        cargo: &CargoAnchor,
        bar: Option<&ProgressBar>,
    ) -> (LockAgeAuditResult, Option<AuditReceipt>);
    /// `program` は pnpm の lock を読む実行ファイル。install と同じ実体を渡す (#237)。
    async fn node_baseline(&self, directory: &Path, manager: &str, program: &Path) -> NodeBaseline;
    async fn pnpm_baselines(
        &self,
        directory: &Path,
        program: &Path,
    ) -> (NodeBaseline, NodeBaseline) {
        (
            self.node_baseline(directory, "pnpm", program).await,
            self.node_osv_snapshot(directory, "pnpm", program, true)
                .await,
        )
    }
    async fn node_osv_snapshot(
        &self,
        directory: &Path,
        manager: &str,
        program: &Path,
        _baseline: bool,
    ) -> NodeBaseline {
        self.node_baseline(directory, manager, program).await
    }
    async fn node_lock(
        &self,
        directory: &Path,
        manager: &str,
        program: &Path,
        policy: &AgePolicy,
        bar: Option<&ProgressBar>,
    ) -> NodeLockAuditResult;
    async fn pnpm_targets(
        &self,
        directory: &Path,
        program: &Path,
        summary: &mut UpdateSummary,
    ) -> Vec<String>;
}

struct SystemChecks<'a>(&'a Orchestrator);

#[async_trait(?Send)]
impl Checks for SystemChecks<'_> {
    fn osv_enabled(&self) -> bool {
        self.0.osv_active()
    }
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
    async fn rust_lock(
        &self,
        lock: &RustLockPlan,
        cargo: &CargoAnchor,
        bar: Option<&ProgressBar>,
    ) -> (LockAgeAuditResult, Option<AuditReceipt>) {
        self.0
            .enforce_lock_age_rust_tracked(
                cargo,
                &lock.policy,
                &lock.baseline,
                &lock.git_baseline,
                &lock.preferred,
                bar,
            )
            .await
    }
    async fn node_baseline(&self, directory: &Path, manager: &str, program: &Path) -> NodeBaseline {
        crate::node_lock::read_baseline(directory, manager, program).await
    }
    async fn pnpm_baselines(
        &self,
        directory: &Path,
        program: &Path,
    ) -> (NodeBaseline, NodeBaseline) {
        crate::node_lock::pnpm_install_baselines(directory, program).await
    }
    async fn node_osv_snapshot(
        &self,
        directory: &Path,
        manager: &str,
        program: &Path,
        baseline: bool,
    ) -> NodeBaseline {
        if baseline
            && crate::node_lock::audited_lockfile(directory, manager)
                .is_some_and(|path| !path.exists())
        {
            return NodeBaseline::Known(BTreeSet::new());
        }
        match crate::node_lock::osv_lock_snapshot(directory, manager, baseline, program).await {
            Ok((_, packages)) => NodeBaseline::Known(packages),
            Err(error) => NodeBaseline::Unknown(error),
        }
    }
    async fn node_lock(
        &self,
        directory: &Path,
        manager: &str,
        program: &Path,
        policy: &AgePolicy,
        bar: Option<&ProgressBar>,
    ) -> NodeLockAuditResult {
        crate::node_lock::audit_node_lock_with_npm(
            directory,
            manager,
            program,
            policy,
            bar,
            Some(&self.0.npm),
        )
        .await
    }
    async fn pnpm_targets(
        &self,
        directory: &Path,
        program: &Path,
        summary: &mut UpdateSummary,
    ) -> Vec<String> {
        crate::node_lock::verify_pnpm_update_targets(directory, summary, program).await
    }
}

/// 予定した install を実行して lockfile を監査し、検証に失敗した単位を復元する。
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
        &SystemChecks(orchestrator),
        |command| pm.run_prepared_install(command),
    )
    .await
}

pub(crate) async fn run_with(
    args: &CliArgs,
    orchestrator: &Orchestrator,
    plan: &InstallPlan,
    result: &mut OrchestratorResult,
    checks: &impl Checks,
    mut runner: impl FnMut(&PreparedInstall) -> InstallResult,
) -> InstallOutcome {
    let mut tx =
        InstallTransactions::begin_for_run(plan, result, &orchestrator.rust_lock_boundary());
    note_node_package_managers(args, &tx);
    note_direct_only_age(args, plan, &tx);
    let mut progress = Progress::new(!args.quiet);
    let mut install = |command: &PreparedInstall| {
        progress.spinner(&format!(
            "Running {} install...",
            command.language.display_name()
        ));
        let outcome = runner(command);
        progress.finish_and_clear();
        if !outcome.success || args.verbose {
            eprintln!(
                "  {} install {}: {} ({})",
                outcome.language.display_name(),
                if outcome.success {
                    "completed"
                } else {
                    "failed"
                },
                outcome.command,
                crate::user_path::display(&command.directory)
            );
            if !outcome.success && !outcome.stderr.is_empty() {
                eprintln!("    {}", outcome.stderr);
            }
        }
        outcome
    };
    // mise が入れ直したパッケージマネージャーは、ここで実体を解決し直す (#237)。
    tx.execute_linked_mise(&mut install);
    // 新しいパッケージマネージャーで、lockfile を書き換える前の版を読む。
    let (baselines, osv_baselines) = node_baselines(plan, result, &mut tx, checks).await;
    tx.prepare_uv(orchestrator).await;
    if !baselines.is_empty() || !osv_baselines.is_empty() {
        tx.stage_npm();
    }
    tx.execute(&mut install);
    let mut audit_plan = plan.rust_audit_plan(orchestrator, result);
    // Cargo.lock を受け持つ単位がすでに失敗していれば、その lock は復元されるので監査しない。
    // 同じディレクトリの別の言語の単位 (Bundler・Go・uv など) の失敗では外さない (#89)。
    tx.pending_report().exclude_rust_audits(&mut audit_plan);
    let mut rollback_osv = RollbackOsvChecks::default();
    let canceled = audit_rust_locks(
        args,
        &mut audit_plan,
        &mut tx,
        checks,
        &mut rollback_osv,
        &mut result.summary,
        &mut install,
    )
    .await;
    let failures = &mut result.summary.lock_age_failures;
    audit_node_locks(args, plan, &baselines, &mut tx, checks, failures).await;
    let mut audit_failed = !failures.is_empty() || !canceled.is_empty();
    let security = audit_osv(args, plan, &audit_plan, &osv_baselines, &mut tx, checks).await;
    audit_failed |= security.failed;
    tx.materialize_npm(&mut install);
    let recovery = tx.rollback();
    let report_error = recovery.print(&mut std::io::stderr(), args.verbose).err();
    recovery.mark_result(result);
    // 再試行後に OSV などで単位全体を戻した場合は、その復元結果を優先する。
    for (index, item) in canceled {
        let manifest = &mut result.summary.manifests[index];
        let update = &mut manifest.results[item];
        if update.write_error().is_none() {
            update.record_cancellation(
                "lock verification failed; update canceled: Cargo age rollback timed out; retried independent updates".into(),
                crate::domain::UpdateCancellation { lock_verification: true, recovered: true },
            );
            manifest.modified = manifest.has_updates();
        }
    }
    for (path, bytes, notices) in security.notices {
        if std::fs::read(path).is_ok_and(|final_bytes| final_bytes == bytes) {
            audit_failed |=
                super::security::print_notices(notices, result, orchestrator.live_osv_details());
        }
    }
    rollback_osv.warn(orchestrator, result, args.quiet).await;
    // pnpm の更新先の不一致は調査用にファイルを残す（age 違反ではない）。
    let mut verification = Progress::new(!args.quiet);
    for job in plan.jobs.iter().filter(|job| {
        job.language == Language::Node && !recovery.holds(&job.directory.join("package.json"))
    }) {
        let manager = recovery.node_manager(&job.directory).or_else(|| {
            SystemPackageManager::new().resolve_package_manager(job.language, &job.directory)
        });
        if let Some((directory, "pnpm")) = manager {
            verification.spinner("Verifying pnpm update targets in the final lockfile");
            let program = recovery.pnpm_program(&directory);
            for message in checks
                .pnpm_targets(&directory, &program, &mut result.summary)
                .await
            {
                verification.suspend(|| {
                    eprintln!("  {} — {message}", crate::user_path::display(&directory))
                });
                result.errors.push(
                    crate::orchestrator::OrchestratorError::InstallResolutionError {
                        directory: directory.clone(),
                        message,
                    },
                );
                audit_failed = true;
            }
        }
    }
    verification.finish_and_clear();
    // 復元した単位の lockfile は、表示した更新内容を表さなくなる。
    recovery.exclude_rust_audits(&mut audit_plan);
    for (manifest, mismatches) in audit_plan.mismatch_reports() {
        for line in lock_mismatch_lines(&manifest, &mismatches) {
            eprintln!("{}", line.yellow());
        }
    }
    InstallOutcome {
        install_failed: recovery.has_install_failures(),
        audit_failed: audit_failed || recovery.has_failures(),
        report_error,
    }
}

fn note_direct_only_age(args: &CliArgs, plan: &InstallPlan, tx: &InstallTransactions) {
    if !args.verbose
        || !plan.jobs.iter().any(|job| {
            job.policy
                .as_ref()
                .is_ok_and(|policy| policy.min_age.is_some())
        })
    {
        return;
    }
    let mut unsupported: Vec<_> = tx
        .commands()
        .filter(|command| {
            command.language != Language::Node
                && !command
                    .language
                    .pm_has_native_transitive_age_support(command.package_manager)
        })
        .map(|command| command.package_manager)
        .collect();
    unsupported.sort();
    unsupported.dedup();
    if !unsupported.is_empty() {
        eprintln!(
            "  Note: --age applies to direct deps only for: {} (no native transitive-age support)",
            unsupported.join(", ")
        );
    }
}

/// lockfile を監査する Node install について、実行前から lock された公開 npm の版。
async fn node_baselines(
    plan: &InstallPlan,
    result: &OrchestratorResult,
    tx: &mut InstallTransactions,
    checks: &impl Checks,
) -> (
    BTreeMap<PathBuf, NodeBaseline>,
    BTreeMap<PathBuf, NodeBaseline>,
) {
    let pending = tx.pending_report();
    let pm = SystemPackageManager::new();
    let mut baselines = BTreeMap::new();
    let mut osv_baselines = BTreeMap::new();
    let osv = checks.osv_enabled();
    for job in &plan.node_audits {
        let installs = plan.jobs.iter().any(|install| {
            install.language == Language::Node && install.directory == job.directory
        });
        let age = job
            .policy
            .as_ref()
            .is_ok_and(|policy| policy.min_age.is_some());
        if !installs || pending.holds(&job.directory.join("package.json")) || !(age || osv) {
            continue;
        }
        let Some((directory, manager)) = pending
            .node_manager(&job.directory)
            .or_else(|| pm.resolve_package_manager(job.language, &job.directory))
        else {
            continue;
        };
        if !matches!(manager, "pnpm" | "npm") {
            continue;
        }
        let program = pending.pnpm_program(&directory);
        if let Some(pin) = result.pnpm_pin_baseline(&directory) {
            let checked = tx.checked_pin_baseline(pin);
            if let Err(reason) = &checked {
                tx.fail_holder(&directory.join("pnpm-lock.yaml"), reason.clone());
            }
            let baseline = |for_osv| match &checked {
                Ok(Some((_, snapshot))) if for_osv => crate::node_lock::osv_packages(snapshot)
                    .map_or_else(NodeBaseline::Unknown, NodeBaseline::Known),
                Ok(Some((_, snapshot))) => NodeBaseline::Known(snapshot.packages.clone()),
                Ok(None) => NodeBaseline::Known(BTreeSet::new()),
                Err(reason) => NodeBaseline::Unknown(reason.clone()),
            };
            if age {
                baselines.insert(job.directory.clone(), baseline(false));
            }
            if osv {
                osv_baselines.insert(job.directory.clone(), baseline(true));
            }
        } else if age && osv && manager == "pnpm" {
            let (before, verified) = checks.pnpm_baselines(&directory, &program).await;
            baselines.insert(job.directory.clone(), before);
            osv_baselines.insert(job.directory.clone(), verified);
        } else {
            if age {
                let before = checks.node_baseline(&directory, manager, &program).await;
                baselines.insert(job.directory.clone(), before);
            }
            if osv {
                let verified = checks
                    .node_osv_snapshot(&directory, manager, &program, true)
                    .await;
                osv_baselines.insert(job.directory.clone(), verified);
            }
        }
    }
    (baselines, osv_baselines)
}

/// 共有 Cargo.lock ごとに監査し、監査自身の差し戻しを採用して、復元する単位を失敗にする。
async fn audit_rust_locks(
    args: &CliArgs,
    plan: &mut RustAuditPlan,
    tx: &mut InstallTransactions,
    checks: &impl Checks,
    rollback_osv: &mut RollbackOsvChecks,
    summary: &mut UpdateSummary,
    runner: &mut impl FnMut(&PreparedInstall) -> InstallResult,
) -> Vec<(usize, usize)> {
    let mut canceled = Vec::new();
    for directory in &plan.missing_lock_dirs {
        eprintln!(
            "  {} — cannot audit --age: Cargo.lock not found",
            crate::user_path::display(directory)
        );
        summary.lock_age_failures.push(age_problem(
            directory,
            Language::Rust,
            "Cargo.lock not found".into(),
        ));
        // このマニフェストを install した単位を選び、同じディレクトリの別の単位は選ばない。
        tx.fail_holder(
            &directory.join("Cargo.toml"),
            "Cargo.lock was not found after the install, so --age could not be checked".into(),
        );
    }
    if plan.locks.is_empty() {
        return canceled;
    }
    if args.verbose {
        eprintln!();
        eprintln!("Enforcing --age on registry and Git dependencies in Cargo.lock...");
    }
    let mut progress = Progress::new(!args.quiet);
    progress.start(0, "Auditing Cargo.lock against --age");
    let bar = progress.bar();
    for lock in &mut plan.locks {
        if lock.policy.min_age.is_none() {
            continue;
        }
        if let Some(problem) = &lock.baseline_problem {
            progress.suspend(|| {
                eprintln!(
                    "  {} — cannot safely roll back --age violations: pre-install {problem}",
                    crate::user_path::display(&lock.directory)
                )
            });
            summary.lock_age_failures.push(age_problem(
                &lock.directory,
                Language::Rust,
                format!("pre-install {problem}"),
            ));
            tx.fail_holder(
                &lock.directory.join("Cargo.lock"),
                format!(
                    "the Cargo.lock before this run could not be read ({problem}), so the versions this run added could not be checked against --age"
                ),
            );
            continue;
        }
        let path = lock.directory.join("Cargo.lock");
        let cargo = tx.cargo_anchor(&lock.directory);
        let (mut audit, receipt) = checks.rust_lock(lock, &cargo, bar.as_ref()).await;
        let mut ownership_problem = accept_receipt(tx, &path, receipt.as_ref());
        if ownership_problem.is_none()
            && tx.manages(&path)
            && let Some(receipt) = receipt.filter(|receipt| receipt.rollback_timed_out)
            && let Some(excluded) = affected_updates(lock, &audit, &receipt)
        {
            match progress.suspend(|| tx.retry_cargo(lock, summary, &excluded, runner)) {
                Ok(true) => {
                    progress.suspend(|| {
                        eprintln!(
                            "  {} — Cargo age rollback timed out; retried without {}",
                            crate::user_path::display(&lock.directory),
                            named(&excluded.iter().cloned().collect::<Vec<_>>())
                        )
                    });
                    canceled.extend(exclude_updates(lock, &excluded, summary));
                    let (retry, receipt) = checks.rust_lock(lock, &cargo, bar.as_ref()).await;
                    audit = retry;
                    ownership_problem = accept_receipt(tx, &path, receipt.as_ref());
                    if receipt.is_none() {
                        ownership_problem = Some("could not verify the retried Cargo.lock".into());
                    }
                }
                Ok(false) => {}
                Err(error) => audit
                    .problems
                    .push(format!("cannot retry Cargo updates: {error}")),
            }
        }
        rollback_osv.record(&lock.directory, &audit);
        print_rust_audit(&lock.directory, &audit, args.verbose, &progress);
        let mut reason = rust_restore_reason(&audit, &lock.baseline);
        tx.record_exemptions(&path, audit.exemptions.clone());
        if let Some(problem) = &ownership_problem {
            reason.get_or_insert_with(|| problem.clone());
        }
        summary.lock_age_failures.extend(rust_age_failure(
            &lock.directory,
            &audit,
            ownership_problem,
        ));
        if let Some(reason) = reason {
            tx.fail_holder(&path, reason);
        }
    }
    progress.finish_and_clear();
    canceled
}

/// 再監査の優先版と lock の食い違いの表示から、取り消した更新を除く。
/// 出力用の取り消しは OSV と復元が終わってから記録するため、対象の位置を返す。
fn exclude_updates(
    lock: &mut RustLockPlan,
    excluded: &BTreeSet<String>,
    summary: &UpdateSummary,
) -> Vec<(usize, usize)> {
    let mut canceled = Vec::new();
    lock.preferred.retain(|name, _| !excluded.contains(name));
    for manifest in &mut lock.manifests {
        manifest
            .updates
            .retain(|item| !excluded.contains(&item.name));
        for (i, item) in summary.manifests[manifest.index].results.iter().enumerate() {
            if item.is_update()
                && item.write_error().is_none()
                && excluded.contains(item.package_name())
            {
                canceled.push((manifest.index, i));
            }
        }
    }
    canceled
}

fn accept_receipt(
    tx: &mut InstallTransactions,
    path: &Path,
    receipt: Option<&AuditReceipt>,
) -> Option<String> {
    receipt.filter(|_| tx.manages(path)).and_then(|receipt| {
        tx.accept_audit_lock(path, &receipt.before, &receipt.after)
            .err()
            .map(|error| format!("Cargo.lock changed outside the --age audit ({error})"))
    })
}

/// 今回入った未解消の版から依存元だけをたどる。同じ workspace の兄弟には広げない。
fn affected_updates(
    lock: &RustLockPlan,
    audit: &LockAgeAuditResult,
    receipt: &AuditReceipt,
) -> Option<BTreeSet<String>> {
    if lock.preferred.len() < 2 {
        return None;
    }
    let graph = crate::cargo_rollback::graph::LockGraph::from_lock_content(
        std::str::from_utf8(&receipt.after).ok()?,
    );
    let mut pending: Vec<_> = audit
        .remaining
        .keys()
        .filter(|(name, version)| {
            !lock
                .baseline
                .get(name)
                .is_some_and(|old| old.contains(version))
        })
        .cloned()
        .collect();
    let mut seen = BTreeSet::new();
    let mut excluded = BTreeSet::new();
    while let Some(key) = pending.pop() {
        if seen.insert(key.clone()) {
            pending.extend(graph.dependents(&key));
            if lock.preferred.contains_key(&key.0) {
                excluded.insert(key.0);
            }
        }
    }
    (!excluded.is_empty() && excluded.len() < lock.preferred.len()).then_some(excluded)
}

/// Node の lockfile を読み取り専用で監査し、復元する単位を失敗にする。
async fn audit_node_locks(
    args: &CliArgs,
    plan: &InstallPlan,
    baselines: &BTreeMap<PathBuf, NodeBaseline>,
    tx: &mut InstallTransactions,
    checks: &impl Checks,
    failures: &mut Vec<LockAgeFailure>,
) {
    let pm_runner = SystemPackageManager::new();
    let mut progress = Progress::new(!args.quiet);
    for job in &plan.node_audits {
        // install 自体や Tauri の Cargo.lock ですでに失敗した単位も、どのみち復元される。
        // 同じディレクトリの別の言語の単位 (Cargo・Bundler など) の失敗では飛ばさない (#89)。
        let pending = tx.pending_report();
        if pending.holds(&job.directory.join("package.json")) {
            continue;
        }
        let has_lock = [
            "pnpm-lock.yaml",
            "package-lock.json",
            "npm-shrinkwrap.json",
            "yarn.lock",
            "bun.lock",
            "bun.lockb",
        ]
        .iter()
        .any(|filename| job.directory.join(filename).exists());
        if !has_lock
            && !plan.jobs.iter().any(|install| {
                install.language == Language::Node && install.directory == job.directory
            })
        {
            continue;
        }
        let policy = match &job.policy {
            Ok(policy) if policy.min_age.is_some() => policy,
            Ok(_) => continue,
            Err(error) => {
                eprintln!(
                    "  {} — cannot audit --age: {error}",
                    crate::user_path::display(&job.directory)
                );
                failures.push(age_problem(&job.directory, Language::Node, error.clone()));
                continue;
            }
        };
        let Some((directory, manager)) = pending
            .node_manager(&job.directory)
            .or_else(|| pm_runner.resolve_package_manager(job.language, &job.directory))
        else {
            eprintln!(
                "  {} — cannot audit --age: Node package manager could not be determined",
                crate::user_path::display(&job.directory)
            );
            failures.push(age_problem(
                &job.directory,
                Language::Node,
                "Node package manager could not be determined".into(),
            ));
            continue;
        };
        // Bun は新たな解決時に --minimum-release-age を適用する。既存の lock は監査しない。
        if manager == "bun" {
            continue;
        }
        progress.start(0, "Auditing Node lockfile against --age");
        let bar = progress.bar();
        let program = pending.pnpm_program(&directory);
        let audit = checks
            .node_lock(&directory, manager, &program, policy, bar.as_ref())
            .await;
        if let Some(lock) = crate::node_lock::audited_lockfile(&directory, manager) {
            tx.record_exemptions(&lock, audit.exemptions.clone());
        }
        if audit.has_failures() {
            failures.push(node_age_failure(&directory, &audit));
        }
        progress.suspend(|| {
            for message in audit.failure_messages() {
                eprintln!(
                    "{}",
                    format!("  {} — {message}", crate::user_path::display(&directory)).yellow()
                );
            }
            if args.verbose && !audit.has_failures() {
                eprintln!(
                    "  {} — {} public npm package version(s) verified against --age",
                    crate::user_path::display(&directory),
                    audit.checked
                );
            }
        });
        progress.finish_and_clear();
        if let Some(baseline) = baselines.get(&job.directory)
            && let Some(reason) = node_restore_reason(manager, &audit, baseline)
            && let Some(lockfile) = crate::node_lock::audited_lockfile(&directory, manager)
        {
            tx.fail_holder(&lockfile, reason);
        }
    }
}

/// Node の単位を実行前へ戻す理由。公開 npm レジストリ以外の取得元は監査対象外であり、
/// 未対応のパッケージマネージャーには baseline がない。
fn node_restore_reason(
    manager: &str,
    audit: &NodeLockAuditResult,
    baseline: &NodeBaseline,
) -> Option<String> {
    if !audit.errors.is_empty() {
        return Some(format!(
            "the {manager} lockfile could not be checked against --age: {}",
            audit.errors.join("; ")
        ));
    }
    let added = |name: &str, version: &str| match baseline {
        NodeBaseline::Known(packages) => {
            !packages.contains(&(name.to_string(), version.to_string()))
        }
        NodeBaseline::Unknown(_) => true,
    };
    let failing: Vec<String> = audit
        .violations
        .iter()
        .filter(|violation| added(&violation.name, &violation.version))
        .map(|violation| {
            format!(
                "{} {} (newer than --age)",
                violation.name, violation.version
            )
        })
        .chain(
            audit
                .unverified
                .iter()
                .filter(|item| {
                    item.kind == UnverifiedKind::Unconfirmed && added(&item.name, &item.version)
                })
                .map(|item| format!("{} {} ({})", item.name, item.version, item.reason)),
        )
        .collect();
    if failing.is_empty() {
        return None;
    }
    Some(match baseline {
        NodeBaseline::Known(_) => format!(
            "the {manager} lockfile keeps versions this run added that do not pass --age: {}",
            named(&failing)
        ),
        NodeBaseline::Unknown(reason) => format!(
            "the {manager} lockfile has versions that do not pass --age, and the lockfile before this run could not be read ({reason}), so they cannot be told apart from existing ones: {}",
            named(&failing)
        ),
    })
}

#[cfg(test)]
mod tests;
