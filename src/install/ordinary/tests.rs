use super::*;
use crate::cargo_rollback::audit::{LockAgeAudit, LockAgeAuditor, RemainingAge};
use crate::cargo_rollback::scratch::CargoCommand;
use crate::domain::{Dependency, ManifestUpdateResult, UpdateResult, VersionSpec, VersionSpecKind};
use crate::manifest::{
    CargoTomlParser, ManifestParser, ManifestWriter, PackageJsonParser, get_parser,
};
use crate::node_lock::{NodeAgeViolation, NodeUnverifiedDependency};
use crate::test_support::fake_crates_io::FakeCratesIo;
use crate::test_support::local_registry::{LocalRegistry, TestProject};
use chrono::{DateTime, TimeZone, Utc};
use clap::Parser;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Duration;

mod excluded_git;
mod git_age;
mod timeout;

fn old() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
}

fn young() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 29, 0, 0, 0).unwrap()
}

fn cutoff() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 15, 0, 0, 0).unwrap()
}

/// 偽の crates.io と実物の Cargo で Cargo 監査を行う。Node の結果は指定したものを使う。
struct Fixed {
    dates: FakeCratesIo,
    cargo: CargoCommand,
    node_baseline: NodeBaseline,
    node_audit: Mutex<Option<NodeLockAuditResult>>,
    /// ほかのプロセスが書き換える状況として、監査の直後に Cargo.lock を編集する。
    edit_after_audit: bool,
    expire_rollback: bool,
    /// 監査に渡された実行ファイル (確認の名前と組で記録する)
    programs: Mutex<Vec<(&'static str, PathBuf)>>,
}

impl Fixed {
    fn node(baseline: NodeBaseline, audit: NodeLockAuditResult) -> Self {
        Self {
            dates: FakeCratesIo::new(),
            cargo: CargoCommand::new(),
            node_baseline: baseline,
            node_audit: Mutex::new(Some(audit)),
            edit_after_audit: false,
            expire_rollback: false,
            programs: Mutex::default(),
        }
    }

    fn record(&self, check: &'static str, program: &Path) {
        self.programs.lock().unwrap().push((check, program.into()));
    }
}

#[async_trait(?Send)]
impl Checks for Fixed {
    async fn rust_lock(
        &self,
        lock: &RustLockPlan,
        cargo: &CargoAnchor,
        _: Option<&ProgressBar>,
    ) -> (LockAgeAuditResult, Option<AuditReceipt>) {
        self.record("cargo", &cargo.program);
        let input = LockAgeAudit {
            project_dir: &cargo.cwd,
            cutoff: cutoff(),
            exemptions: &lock.policy.exemptions,
            baseline: &lock.baseline,
            preferred: &lock.preferred,
            adapter: &self.dates,
            cargo: &self.cargo,
            budget: Duration::from_secs(60),
        };
        let versions = crate::registry::versions::VersionFetcher::new(4, 1);
        let mut receipt = None;
        let mut auditor = LockAgeAuditor::new(&input, &versions, false);
        if self.expire_rollback {
            auditor = auditor.with_exhausted_budget();
        }
        let result = auditor.run_tracked(None, &mut receipt).await;
        if self.edit_after_audit {
            let path = lock.directory.join("Cargo.lock");
            let content = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, format!("{content}# edited after the audit\n")).unwrap();
        }
        (result, receipt)
    }
    async fn node_baseline(&self, _: &Path, _: &str, program: &Path) -> NodeBaseline {
        self.record("baseline", program);
        self.node_baseline.clone()
    }
    async fn node_lock(
        &self,
        _: &Path,
        _: &str,
        program: &Path,
        _: &AgePolicy,
        _: Option<&ProgressBar>,
    ) -> NodeLockAuditResult {
        self.record("audit", program);
        self.node_audit.lock().unwrap().take().unwrap_or_default()
    }
    async fn pnpm_targets(&self, _: &Path, program: &Path, _: &mut UpdateSummary) -> Vec<String> {
        self.record("targets", program);
        Vec::new()
    }
}

fn args(directory: &Path) -> CliArgs {
    let mut args = CliArgs::parse_from(["depup", "--install", "--no-osv", "--quiet"]);
    args.path = directory.into();
    args
}

struct WithOsv<'a> {
    fixed: &'a Fixed,
    checker: crate::osv::OsvChecker,
}

#[async_trait(?Send)]
impl Checks for WithOsv<'_> {
    fn osv_enabled(&self) -> bool {
        true
    }
    async fn osv_change(
        &self,
        language: Language,
        name: &str,
        before: &[String],
        after: &[String],
    ) -> Result<Option<crate::osv::RiskTradeoff>, String> {
        match self
            .checker
            .assess_lock_versions(language.osv_ecosystem().unwrap(), name, before, after, true)
            .await?
        {
            crate::osv::Assessment::Safe => Ok(None),
            crate::osv::Assessment::Tradeoff(report) => Ok(Some(report)),
            crate::osv::Assessment::Rejected { .. } => Err(format!("OSV rejected {name}")),
        }
    }
    async fn rust_lock(
        &self,
        lock: &RustLockPlan,
        cargo: &CargoAnchor,
        bar: Option<&ProgressBar>,
    ) -> (LockAgeAuditResult, Option<AuditReceipt>) {
        self.fixed.rust_lock(lock, cargo, bar).await
    }
    async fn node_baseline(&self, directory: &Path, manager: &str, program: &Path) -> NodeBaseline {
        self.fixed.node_baseline(directory, manager, program).await
    }
    async fn node_osv_snapshot(
        &self,
        directory: &Path,
        manager: &str,
        program: &Path,
        baseline: bool,
    ) -> NodeBaseline {
        if baseline {
            self.fixed.node_baseline(directory, manager, program).await
        } else {
            self.fixed.record("osv", program);
            match crate::node_lock::osv_lock_snapshot(directory, manager, false, program).await {
                Ok((_, packages)) => NodeBaseline::Known(packages),
                Err(error) => NodeBaseline::Unknown(error),
            }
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
        self.fixed
            .node_lock(directory, manager, program, policy, bar)
            .await
    }
    async fn pnpm_targets(
        &self,
        directory: &Path,
        program: &Path,
        summary: &mut UpdateSummary,
    ) -> Vec<String> {
        self.fixed.pnpm_targets(directory, program, summary).await
    }
}

#[tokio::test]
async fn final_cargo_osv_tradeoff_accepts_medium_and_restores_on_high() {
    use crate::osv::{Advisory, OsvChecker, Severity};
    for severity in [Severity::Medium, Severity::High] {
        let mut run = rust_run("^1.1", "1.0.0");
        let args = args(run.project.path());
        let orchestrator = Orchestrator::new(args.clone()).unwrap();
        let plan = InstallPlan::new(&orchestrator, &run.result, &None, run.project.path());
        let checker = OsvChecker::mock_advisories(&[
            (
                "1.0.0",
                Ok(vec![Advisory {
                    id: "RESOLVED".into(),
                    aliases: vec![],
                    severity: Severity::Medium,
                }]),
            ),
            (
                "1.1.0",
                Ok(vec![Advisory {
                    id: "INTRODUCED".into(),
                    aliases: vec![],
                    severity,
                }]),
            ),
        ]);
        let checks = WithOsv {
            fixed: &run.checks,
            checker,
        };
        let project = &run.project;
        let outcome = run_with(
            &args,
            &orchestrator,
            &plan,
            &mut run.result,
            &checks,
            |command| {
                project.cargo_ok(&["update"]);
                InstallResult::success(
                    command.language,
                    "cargo update".into(),
                    String::new(),
                    String::new(),
                )
            },
        )
        .await;
        assert!(!outcome.install_failed);
        if severity == Severity::High {
            assert!(outcome.audit_failed);
            assert_eq!(run.project.read("Cargo.toml"), run.manifest);
            assert_eq!(run.project.read("Cargo.lock"), run.lock);
        } else {
            assert!(!outcome.audit_failed);
            assert_eq!(run.project.locked_versions("leaf"), ["1.1.0"]);
            assert!(run.result.errors.iter().any(|error| matches!(error, crate::orchestrator::OrchestratorError::OsvTradeoff { report, .. } if !report.fixed.is_empty())));
        }
        run.project.cargo_ok(&["update", "--workspace", "--locked"]);
    }
}

/// `top` を `=1.0.0` から `=1.1.0` へ更新し、その後 `cargo update` が
/// `top 1.1.0` の要件に合わせて `leaf` を解決する。cutoff より新しいのは `leaf 1.2.0` だけ。
struct RustRun {
    _registry: LocalRegistry,
    project: TestProject,
    manifest: String,
    lock: String,
    result: OrchestratorResult,
    checks: Fixed,
}

fn rust_run(requirement: &str, locked_leaf: &str) -> RustRun {
    rust_run_with(requirement, locked_leaf, false)
}

/// `repointing` なら、監査が差し戻す `switcher` と、`shared` を系列をまたぐ範囲
/// (`>=0.1, <0.3`) で要求する `wide` を足す。`pinned-old` が `shared 0.1.0` を lock に残すので、
/// `switcher` を差し戻すと、Cargo は `switcher` の依存の `shared 0.2.0` を lock から外し、
/// `wide` の辺を lock に残る `shared 0.1.0` へ付け替える (`windows-sys >=0.52, <0.62` を
/// 要求する crate が、tokio の差し戻しで付け替えられたのと同じ形)。
fn rust_run_with(requirement: &str, locked_leaf: &str, repointing: bool) -> RustRun {
    let registry = LocalRegistry::new();
    for version in ["1.0.0", "1.1.0", "1.2.0"] {
        registry.publish("leaf", version, &[]);
    }
    registry
        .publish("top", "1.0.0", &[("leaf", "^1.0")])
        .publish("top", "1.1.0", &[("leaf", requirement)]);
    if repointing {
        registry
            .publish("shared", "0.1.0", &[])
            .publish("shared", "0.2.0", &[])
            .publish("switcher", "1.0.0", &[("shared", "^0.2")])
            .publish("switcher", "1.1.0", &[("shared", "^0.2")])
            .publish("wide", "1.0.0", &[("shared", ">=0.1, <0.3")])
            .publish("pinned-old", "1.0.0", &[("shared", "=0.1.0")]);
    }
    let manifest = format!(
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\ntop = '=1.0.0'\n{}",
        if repointing {
            "switcher = '1'\nwide = '1'\npinned-old = '1'\n"
        } else {
            ""
        }
    );
    let project = TestProject::new(&registry, &manifest);
    project.cargo_ok(&["generate-lockfile"]);
    project.cargo_ok(&["update", "-p", "leaf", "--precise", locked_leaf]);
    if repointing {
        project.cargo_ok(&["update", "-p", "switcher", "--precise", "1.0.0"]);
    }
    let lock = project.read("Cargo.lock");
    let top = CargoTomlParser
        .parse(&manifest)
        .unwrap()
        .into_iter()
        .find(|dependency| dependency.name == "top")
        .unwrap();
    let mut update = ManifestUpdateResult::new(project.path().join("Cargo.toml"), Language::Rust);
    update.add_result(UpdateResult::update(top, "1.1.0"));
    let write = ManifestWriter::new(false)
        .apply_updates(&update, &CargoTomlParser)
        .unwrap();
    assert!(project.read("Cargo.toml").contains("'=1.1.0'"));
    let mut summary = UpdateSummary::new(false);
    summary.add_manifest(update);
    let mut cargo = CargoCommand::new().program(TestProject::cargo_program());
    for (key, value) in project.cargo_envs() {
        cargo = cargo.env(key, value);
    }
    let dates = FakeCratesIo::new()
        .release("leaf", "1.0.0", old())
        .release("leaf", "1.1.0", old())
        .release("leaf", "1.2.0", young())
        .release("top", "1.0.0", old())
        .release("top", "1.1.0", old())
        .release("shared", "0.1.0", old())
        .release("shared", "0.2.0", old())
        .release("switcher", "1.0.0", old())
        .release("switcher", "1.1.0", young())
        .release("wide", "1.0.0", old())
        .release("pinned-old", "1.0.0", old());
    RustRun {
        _registry: registry,
        project,
        manifest,
        lock,
        result: OrchestratorResult {
            summary,
            write_results: vec![write],
            errors: vec![],
        },
        checks: Fixed {
            dates,
            cargo,
            node_baseline: NodeBaseline::Known(BTreeSet::new()),
            node_audit: Mutex::new(None),
            edit_after_audit: false,
            expire_rollback: false,
            programs: Mutex::default(),
        },
    }
}

impl RustRun {
    async fn install(&mut self) -> InstallOutcome {
        self.install_failing(None).await
    }

    /// `failing` の言語の install だけを失敗させる。
    async fn install_failing(&mut self, failing: Option<Language>) -> InstallOutcome {
        let args = args(self.project.path());
        let orchestrator = Orchestrator::new(args.clone()).unwrap();
        let plan = InstallPlan::new(&orchestrator, &self.result, &None, self.project.path());
        let project = &self.project;
        run_with(
            &args,
            &orchestrator,
            &plan,
            &mut self.result,
            &self.checks,
            |command| {
                if Some(command.language) == failing {
                    return failed_install(command);
                }
                if command.language == Language::Rust {
                    project.cargo_ok(&["update"]);
                }
                InstallResult::success(
                    command.language,
                    command.argv.join(" "),
                    String::new(),
                    String::new(),
                )
            },
        )
        .await
    }

    fn canceled(&self) -> bool {
        self.result.summary.manifests[0].results.iter().any(|item| {
            item.write_error()
                .is_some_and(|error| error.contains("lock verification failed; update canceled"))
        })
    }
}

/// Issue #54: 更新したマニフェストが要求するため、この実行で追加したcrateが --age を
/// 満たさずに残る。該当単位を、実行前のマニフェストと lockfile へ戻す。
#[tokio::test]
async fn an_added_version_that_cannot_pass_age_restores_the_unit() {
    let mut run = rust_run("^1.2", "1.0.0");
    let outcome = run.install().await;
    assert!(!outcome.install_failed && outcome.audit_failed);
    assert_eq!(run.project.read("Cargo.toml"), run.manifest);
    assert_eq!(run.project.read("Cargo.lock"), run.lock);
    assert!(run.canceled());
    run.project.cargo_ok(&["update", "--workspace", "--locked"]);
}

/// Issue #58: 監査の差し戻し (`switcher`) で Cargo が範囲外の依存元 (`wide`) の辺を別の
/// 系列の版へ付け替えても、それは監査自身の変更。外部変更とみなさず、マニフェストと
/// lockfile の両方を実行前へ戻す (以前は Cargo.toml だけが戻り、lockfile と食い違った)。
#[tokio::test]
async fn a_rollback_that_repoints_another_dependent_still_restores_the_lockfile() {
    let mut run = rust_run_with("^1.2", "1.0.0", true);
    let outcome = run.install().await;
    assert!(!outcome.install_failed && outcome.audit_failed);
    assert_eq!(run.project.read("Cargo.toml"), run.manifest);
    assert_eq!(run.project.read("Cargo.lock"), run.lock);
    assert!(run.canceled());
    run.project.cargo_ok(&["update", "--workspace", "--locked"]);
}

fn failed_install(command: &PreparedInstall) -> InstallResult {
    InstallResult::failure(
        command.language,
        command.argv.join(" "),
        String::new(),
        "simulated failure".into(),
    )
}

/// `directory` に、独立した install の単位になる Gemfile の更新を足す。
fn bundler_update(result: &mut OrchestratorResult, directory: &Path) -> PathBuf {
    let gemfile = directory.join("Gemfile");
    std::fs::write(
        &gemfile,
        "source \"https://rubygems.org\"\ngem \"example\", \"1.0.0\"\n",
    )
    .unwrap();
    let mut manifest = ManifestUpdateResult::new(&gemfile, Language::Ruby);
    manifest.add_result(UpdateResult::update(
        Dependency::new(
            "example",
            VersionSpec::new(VersionSpecKind::Exact, "1.0.0", "1.0.0"),
            false,
            Language::Ruby,
        ),
        "2.0.0",
    ));
    let write = ManifestWriter::new(false)
        .apply_updates(&manifest, get_parser(Language::Ruby).as_ref())
        .unwrap();
    result.write_results.push(write);
    result.summary.add_manifest(manifest);
    gemfile
}

/// 復元は Cargo.lock を保持する単位に従い、同じディレクトリの独立した
/// install の更新は保持する。
#[tokio::test]
async fn a_cargo_restore_keeps_an_independent_install_in_the_same_directory() {
    let mut run = rust_run("^1.2", "1.0.0");
    bundler_update(&mut run.result, run.project.path());
    let outcome = run.install().await;
    assert!(!outcome.install_failed && outcome.audit_failed);
    assert_eq!(run.project.read("Cargo.toml"), run.manifest);
    assert_eq!(run.project.read("Cargo.lock"), run.lock);
    assert!(run.project.read("Gemfile").contains("\"2.0.0\""));
}

/// Issue #89: 逆に、同じディレクトリの独立した install (Bundler) が失敗しても、成功した
/// Cargo の install の Cargo.lock は監査する。以前は失敗した単位とディレクトリが重なるだけで
/// 監査から外し、--age を満たさない版が警告なしに Cargo.lock に残っていた。
#[tokio::test]
async fn an_independent_install_failure_in_the_same_directory_still_audits_cargo_lock() {
    let mut run = rust_run("^1.2", "1.0.0");
    let gemfile = bundler_update(&mut run.result, run.project.path());
    let outcome = run.install_failing(Some(Language::Ruby)).await;
    assert!(outcome.install_failed && outcome.audit_failed);
    assert_eq!(run.project.read("Cargo.toml"), run.manifest);
    assert_eq!(run.project.read("Cargo.lock"), run.lock);
    assert!(run.canceled());
    assert!(
        std::fs::read_to_string(gemfile)
            .unwrap()
            .contains("\"1.0.0\"")
    );
}

#[tokio::test]
async fn a_lockfile_that_the_audit_brings_within_age_is_kept() {
    let mut run = rust_run("^1.1", "1.0.0");
    let outcome = run.install().await;
    assert!(!outcome.install_failed && !outcome.audit_failed);
    assert!(run.project.read("Cargo.toml").contains("'=1.1.0'"));
    assert_eq!(run.project.locked_versions("leaf"), ["1.1.0"]);
    assert!(!run.canceled());
    run.project.cargo_ok(&["update", "--workspace", "--locked"]);
}

#[tokio::test]
async fn a_young_version_locked_before_the_run_does_not_restore_the_unit() {
    let mut run = rust_run("^1.2", "1.2.0");
    let outcome = run.install().await;
    // 未解消のまま（exit 2）だが、この実行で追加した版ではない。
    assert!(!outcome.install_failed && outcome.audit_failed);
    assert!(run.project.read("Cargo.toml").contains("'=1.1.0'"));
    assert_eq!(run.project.locked_versions("leaf"), ["1.2.0"]);
    assert_eq!(run.project.locked_versions("top"), ["1.1.0"]);
    assert!(!run.canceled());
    let mut output = Vec::new();
    let formatter = crate::output::JsonFormatter::new(crate::output::Verbosity::Normal);
    crate::output::OutputFormatter::format(&formatter, &run.result, &mut output).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(json["summary"]["failed"], 0);
    assert_eq!(
        json["lock_age_failures"][0]["packages"],
        serde_json::json!([
            {"name": "leaf", "version": "1.2.0", "reason": "newer than --age"}
        ])
    );
}

/// 監査の外で変わった lockfile は採用せず、上書きもしない。マニフェストだけを戻すと
/// lockfile と食い違うので、単位のどのファイルも戻さずに手動復元用に残し、結果にも
/// その旨を示す (Issue #58)。
#[tokio::test]
async fn a_lockfile_changed_after_the_audit_keeps_the_whole_unit_for_manual_recovery() {
    let mut run = rust_run("^1.1", "1.0.0");
    run.checks.edit_after_audit = true;
    let outcome = run.install().await;
    assert!(!outcome.install_failed && outcome.audit_failed);
    assert!(run.project.read("Cargo.toml").contains("'=1.1.0'"));
    assert!(
        run.project
            .read("Cargo.lock")
            .ends_with("# edited after the audit\n")
    );
    assert!(run.result.summary.manifests[0].modified);
    assert!(run.result.summary.manifests[0].results.iter().any(|item| {
        item.write_error().is_some_and(|error| {
            error.contains("Cargo.lock changed outside the --age audit")
                && error.contains("recovery incomplete")
                && error.contains("no file of this install was restored")
        })
    }));
}

#[test]
fn rust_restore_reasons_come_from_the_final_lockfile() {
    let baseline: RegistryLockEntries = [("existing".into(), vec!["1.0.0".into()])].into();
    let audit = |remaining: &[(&str, &str, RemainingAge)], problems: &[&str]| LockAgeAuditResult {
        remaining: remaining
            .iter()
            .map(|(name, version, age)| ((name.to_string(), version.to_string()), *age))
            .collect(),
        problems: problems.iter().map(|problem| problem.to_string()).collect(),
        ..Default::default()
    };
    assert_eq!(rust_restore_reason(&audit(&[], &[]), &baseline), None);
    // 実行前から lock にあった版は報告するが、復元の理由にはしない。
    let existing = audit(&[("existing", "1.0.0", RemainingAge::TooNew)], &[]);
    assert_eq!(rust_restore_reason(&existing, &baseline), None);
    // 差し戻し先も含め、この実行で入れた版は現在 lock されている版として判定する。
    let added = audit(
        &[
            ("existing", "1.0.1", RemainingAge::Unverified),
            ("new", "2.0.0", RemainingAge::TooNew),
        ],
        &[],
    );
    let reason = rust_restore_reason(&added, &baseline).unwrap();
    assert!(
        reason.contains("existing 1.0.1 (release date not verified)"),
        "{reason}"
    );
    assert!(reason.contains("new 2.0.0 (newer than --age)"), "{reason}");
    let unfinished = audit(&[], &["Cargo.lock changed during final age verification"]);
    assert!(
        rust_restore_reason(&unfinished, &baseline)
            .unwrap()
            .contains("did not finish")
    );
}

#[test]
fn many_versions_are_summarized() {
    let items: Vec<String> = (0..7).map(|index| format!("crate-{index} 1.0.0")).collect();
    assert_eq!(
        named(&items),
        "crate-0 1.0.0, crate-1 1.0.0, crate-2 1.0.0, crate-3 1.0.0, crate-4 1.0.0, and 2 more"
    );
    assert_eq!(named(&items[..2]), "crate-0 1.0.0, crate-1 1.0.0");
}

fn violation(name: &str, version: &str) -> NodeAgeViolation {
    NodeAgeViolation {
        name: name.into(),
        version: version.into(),
        released_at: young(),
        cutoff: cutoff(),
    }
}

fn unverified(name: &str, version: &str, kind: UnverifiedKind) -> NodeUnverifiedDependency {
    NodeUnverifiedDependency {
        name: name.into(),
        version: version.into(),
        reason: "release date unavailable".into(),
        kind,
    }
}

#[test]
fn node_restore_reasons_separate_added_existing_and_out_of_scope_versions() {
    let baseline = NodeBaseline::Known([("existing".to_string(), "1.0.0".to_string())].into());
    let audit = |violations: Vec<NodeAgeViolation>, unverified: Vec<NodeUnverifiedDependency>| {
        NodeLockAuditResult {
            violations,
            unverified,
            ..Default::default()
        }
    };
    // 実行前から lock にあった版と、監査対象外の取得元は、報告するだけにする。
    assert_eq!(
        node_restore_reason(
            "pnpm",
            &audit(
                vec![violation("existing", "1.0.0")],
                vec![unverified("private", "1.0.0", UnverifiedKind::OutsideScope)]
            ),
            &baseline
        ),
        None
    );
    for added in [
        audit(vec![violation("existing", "1.0.1")], vec![]),
        audit(
            vec![],
            vec![unverified("new", "1.0.0", UnverifiedKind::Unconfirmed)],
        ),
    ] {
        let reason = node_restore_reason("npm", &added, &baseline).unwrap();
        assert!(reason.contains("versions this run added"), "{reason}");
    }
    // 実行前の lockfile がないと、以前からあった版を区別できない。
    let unknown = NodeBaseline::Unknown("pnpm list failed".into());
    let reason = node_restore_reason(
        "pnpm",
        &audit(vec![violation("existing", "1.0.0")], vec![]),
        &unknown,
    )
    .unwrap();
    assert!(reason.contains("cannot be told apart"), "{reason}");
    assert!(reason.contains("pnpm list failed"), "{reason}");
    // 対応済み形式の lockfile をまったく確認できなかった場合は、成功としない。
    let failed = NodeLockAuditResult {
        errors: vec!["could not read pnpm-lock.yaml for --age audit".into()],
        ..Default::default()
    };
    assert!(
        node_restore_reason("pnpm", &failed, &baseline)
            .unwrap()
            .contains("could not be checked")
    );
    // 未対応の形式（npm lockfileVersion 1）は、baseline がなくても報告だけにする。
    let unsupported = NodeLockAuditResult {
        unsupported: vec!["package-lock.json lockfileVersion 1 is not supported".into()],
        ..Default::default()
    };
    assert!(unsupported.has_failures());
    assert_eq!(
        node_restore_reason(
            "npm",
            &unsupported,
            &NodeBaseline::Unknown("lockfileVersion 1".into())
        ),
        None
    );
}

/// Node の読み取り専用監査。この実行で追加した版が --age を満たさなければ package.json と
/// lockfile を戻す。実行前からあった版の違反なら更新を残す（どちらも exit 2）。
#[tokio::test]
async fn node_units_are_restored_only_for_versions_the_run_added() {
    for (failing, restored) in [("2.0.0", true), ("1.0.0", false)] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("package.json");
        let manifest = "{\"dependencies\":{\"example\":\"1.0.0\"}}";
        std::fs::write(&path, manifest).unwrap();
        let lock = temp.path().join("pnpm-lock.yaml");
        std::fs::write(&lock, "lockfileVersion: '9.0'\n# before the run\n").unwrap();
        let example = PackageJsonParser.parse(manifest).unwrap().remove(0);
        let mut update = ManifestUpdateResult::new(&path, Language::Node);
        update.add_result(UpdateResult::update(example, "2.0.0"));
        let write = ManifestWriter::new(false)
            .apply_updates(&update, &PackageJsonParser)
            .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let mut summary = UpdateSummary::new(false);
        summary.add_manifest(update);
        let mut result = OrchestratorResult {
            summary,
            write_results: vec![write],
            errors: vec![],
        };
        let args = args(temp.path());
        let orchestrator = Orchestrator::new(args.clone()).unwrap();
        let plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
        let checks = Fixed::node(
            NodeBaseline::Known([("example".to_string(), "1.0.0".to_string())].into()),
            NodeLockAuditResult {
                checked: 1,
                violations: vec![violation("example", failing)],
                ..Default::default()
            },
        );
        let outcome = run_with(
            &args,
            &orchestrator,
            &plan,
            &mut result,
            &checks,
            |command| {
                std::fs::write(&lock, "lockfileVersion: '9.0'\n# installed\n").unwrap();
                InstallResult::success(
                    command.language,
                    "pnpm install".into(),
                    String::new(),
                    String::new(),
                )
            },
        )
        .await;
        assert!(!outcome.install_failed && outcome.audit_failed);
        let (package, locked) = (
            std::fs::read_to_string(&path).unwrap(),
            std::fs::read_to_string(&lock).unwrap(),
        );
        if restored {
            assert_eq!(package, manifest);
            assert_eq!(locked, "lockfileVersion: '9.0'\n# before the run\n");
        } else {
            assert_eq!(package, written);
            assert_eq!(locked, "lockfileVersion: '9.0'\n# installed\n");
        }
    }
}

/// Issue #89: 同じディレクトリの独立した install (Bundler) が失敗しても、Node の lock を監査し、
/// この実行で追加した版が --age を満たさなければ package.json と lockfile を戻す。
#[tokio::test]
async fn an_independent_install_failure_in_the_same_directory_still_audits_the_node_lock() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("package.json");
    let manifest = "{\"dependencies\":{\"example\":\"1.0.0\"}}";
    std::fs::write(&path, manifest).unwrap();
    let lock = temp.path().join("pnpm-lock.yaml");
    let before = "lockfileVersion: '9.0'\n# before the run\n";
    std::fs::write(&lock, before).unwrap();
    let example = PackageJsonParser.parse(manifest).unwrap().remove(0);
    let mut update = ManifestUpdateResult::new(&path, Language::Node);
    update.add_result(UpdateResult::update(example, "2.0.0"));
    let write = ManifestWriter::new(false)
        .apply_updates(&update, &PackageJsonParser)
        .unwrap();
    let mut summary = UpdateSummary::new(false);
    summary.add_manifest(update);
    let mut result = OrchestratorResult {
        summary,
        write_results: vec![write],
        errors: vec![],
    };
    let gemfile = bundler_update(&mut result, temp.path());
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
    let checks = Fixed::node(
        NodeBaseline::Known([("example".to_string(), "1.0.0".to_string())].into()),
        NodeLockAuditResult {
            checked: 1,
            violations: vec![violation("example", "2.0.0")],
            ..Default::default()
        },
    );
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &checks,
        |command| {
            if command.language == Language::Ruby {
                return failed_install(command);
            }
            std::fs::write(&lock, "lockfileVersion: '9.0'\n# installed\n").unwrap();
            InstallResult::success(
                command.language,
                command.argv.join(" "),
                String::new(),
                String::new(),
            )
        },
    )
    .await;
    assert!(outcome.install_failed && outcome.audit_failed);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), manifest);
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), before);
    assert!(
        std::fs::read_to_string(gemfile)
            .unwrap()
            .contains("\"1.0.0\"")
    );
}

/// 回帰テスト (#237): mise の宣言で pnpm を更新したら、install の前に読む lock の基準も、
/// install 後の監査と更新先の検証も、install と同じ mise が入れ直した pnpm で読む
#[tokio::test]
async fn node_checks_read_the_lock_with_the_pnpm_that_mise_reinstalled() {
    use crate::test_support::exec::{launchable, same_program};
    use crate::test_support::mise::answer_reresolution;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("package.json");
    let manifest = "{\"dependencies\":{\"example\":\"1.0.0\"}}";
    std::fs::write(&path, manifest).unwrap();
    let lock = temp.path().join("pnpm-lock.yaml");
    std::fs::write(&lock, "lockfileVersion: '9.0'\n# before the run\n").unwrap();
    let mise = temp.path().join("mise.toml");
    let mise_before = "[tools]\npnpm = '1.0.0'\n";
    std::fs::write(&mise, mise_before).unwrap();
    let mut summary = UpdateSummary::new(false);
    let mut write_results = vec![];
    for (file, language, content) in [
        (&path, Language::Node, manifest),
        (&mise, Language::Mise, mise_before),
    ] {
        let parser = get_parser(language);
        let mut update = ManifestUpdateResult::new(file, language);
        update.add_result(UpdateResult::update(
            parser.parse(content).unwrap().remove(0),
            "2.0.0",
        ));
        write_results.push(
            ManifestWriter::new(false)
                .apply_updates(&update, parser.as_ref())
                .unwrap(),
        );
        summary.add_manifest(update);
    }
    let mut result = OrchestratorResult {
        summary,
        write_results,
        errors: vec![],
    };
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
    let installs = tempfile::tempdir().unwrap();
    let bin = installs.path().join("pnpm/2.0.0");
    let pnpm = launchable(&bin, "pnpm");
    let checks = Fixed::node(
        NodeBaseline::Known([("example".to_string(), "1.0.0".to_string())].into()),
        NodeLockAuditResult {
            checked: 1,
            ..Default::default()
        },
    );
    let mut calls = vec![];
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &checks,
        |command| {
            calls.push(command.argv[..2].join(" "));
            if let Some(answer) =
                answer_reresolution(command, ("pnpm", "2.0.0"), &mise, &bin.join("pnpm"))
            {
                return answer;
            }
            if command.language == Language::Node {
                assert!(same_program(&command.program, &pnpm));
                std::fs::write(&lock, "lockfileVersion: '9.0'\n# installed\n").unwrap();
            }
            InstallResult::success(
                command.language,
                command.argv.join(" "),
                String::new(),
                String::new(),
            )
        },
    )
    .await;
    assert!(!outcome.install_failed && !outcome.audit_failed);
    assert_eq!(
        calls,
        ["mise install", "mise ls", "mise which", "pnpm install"]
    );
    let programs = checks.programs.lock().unwrap();
    assert_eq!(
        programs.iter().map(|(check, _)| *check).collect::<Vec<_>>(),
        ["baseline", "audit", "targets"]
    );
    assert!(
        programs
            .iter()
            .all(|(_, program)| same_program(program, &pnpm)),
        "{programs:?}"
    );
}

mod yanked;

#[tokio::test]
async fn node_osv_retained_vulnerability_keeps_manifest_and_lock_updates_with_exit_two() {
    use crate::osv::{Advisory, OsvChecker, Severity};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("package.json");
    let original = r#"{"dependencies":{"example":"1.0.0"}}"#;
    std::fs::write(&path, original).unwrap();
    let lock = temp.path().join("package-lock.json");
    std::fs::write(&lock, "before install").unwrap();
    let mut update = ManifestUpdateResult::new(&path, Language::Node);
    update.add_result(UpdateResult::update(
        PackageJsonParser.parse(original).unwrap().remove(0),
        "2.0.0",
    ));
    let write = ManifestWriter::new(false)
        .apply_updates(&update, &PackageJsonParser)
        .unwrap();
    let written = std::fs::read(&path).unwrap();
    let mut summary = UpdateSummary::new(false);
    summary.add_manifest(update);
    let mut result = OrchestratorResult {
        summary,
        write_results: vec![write],
        errors: vec![],
    };
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
    let fixed = Fixed::node(
        NodeBaseline::Known(BTreeSet::from([
            ("example".into(), "1.0.0".into()),
            ("source-map-js".into(), "1.2.1".into()),
        ])),
        NodeLockAuditResult::default(),
    );
    let checks = WithOsv {
        fixed: &fixed,
        checker: OsvChecker::mock_advisories(&[
            ("2.0.0", Ok(vec![])),
            (
                "1.2.1",
                Ok(vec![Advisory {
                    id: "EXISTING".into(),
                    aliases: vec![],
                    severity: Severity::High,
                }]),
            ),
            ("1.2.2", Ok(vec![])),
        ]),
    };
    let package = |name: &str, version: &str| {
        serde_json::json!({
            "version": version, "resolved": format!("https://registry.npmjs.org/{name}/-/{name}-{version}.tgz")
        })
    };
    let installed = serde_json::to_vec(&serde_json::json!({"lockfileVersion": 3, "packages": {
        "": {"dependencies": {"example": "2.0.0"}},
        "node_modules/example": package("example", "2.0.0"),
        "node_modules/source-map-js": package("source-map-js", "1.2.1"),
        "node_modules/example/node_modules/source-map-js": package("source-map-js", "1.2.2"),
    }}))
    .unwrap();
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &checks,
        |command| {
            std::fs::write(&lock, &installed).unwrap();
            InstallResult::success(
                command.language,
                "npm install".into(),
                String::new(),
                String::new(),
            )
        },
    )
    .await;
    assert!(!outcome.install_failed && outcome.audit_failed);
    assert_eq!(std::fs::read(path).unwrap(), written);
    assert_eq!(std::fs::read(lock).unwrap(), installed);
    assert_eq!(result.summary.total_updates(), 1);
    assert!(result.errors.iter().any(|error| matches!(error,
        crate::orchestrator::OrchestratorError::OsvTradeoff { report, .. }
        if report.retained_versions == ["1.2.1"])));
    let mut json = Vec::new();
    crate::output::create_formatter(crate::output::OutputConfig::from_cli(
        true, false, false, false, false,
    ))
    .format(&result, &mut json)
    .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
    assert!(
        json["errors"][0]
            .as_str()
            .unwrap()
            .contains("source-map-js@1.2.1")
    );
}
