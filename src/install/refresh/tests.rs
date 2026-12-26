use super::*;
use crate::domain::{ManifestUpdateResult, UpdateSummary};
use clap::Parser;
use std::sync::Mutex;
use std::time::Duration;

const SOURCE: &str = "registry+https://github.com/rust-lang/crates.io-index";

#[tokio::test]
async fn refresh_osv_retains_only_preexisting_vulnerabilities_without_reverting_safe_versions() {
    use crate::osv::{Advisory, OsvChecker, Severity};
    let temp = tempfile::tempdir().unwrap();
    let (mut result, plan) = fixture(temp.path(), &[(temp.path().into(), Language::Rust)]);
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let verifier = FakeVerification {
        checker: Some(OsvChecker::mock_advisories(&[
            (
                "1.0.0",
                Ok(vec![Advisory {
                    id: "EXISTING".into(),
                    aliases: vec![],
                    severity: Severity::High,
                }]),
            ),
            ("1.1.0", Ok(vec![])),
        ])),
        ..Default::default()
    };
    let installed = format!(
        "{}{}",
        lock("1.0.0"),
        lock("1.1.0").strip_prefix("version = 4\n").unwrap()
    );
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &verifier,
        |command| {
            std::fs::write(command.directory.join("Cargo.lock"), &installed).unwrap();
            InstallResult::success(
                command.language,
                "cargo update".into(),
                String::new(),
                String::new(),
            )
        },
    )
    .await;
    assert!(!outcome.install_failed && outcome.audit_failed);
    assert_eq!(
        std::fs::read_to_string(temp.path().join("Cargo.lock")).unwrap(),
        installed
    );
    assert_eq!(result.summary.lock_refreshes[0].status, "completed");
    assert!(result.summary.lock_refreshes[0].changed);
    assert!(result.errors.iter().any(|error| matches!(error,
        crate::orchestrator::OrchestratorError::OsvTradeoff { report, .. }
        if report.retained_versions == ["1.0.0"])));
}

#[tokio::test]
async fn refresh_osv_tradeoff_accepts_medium_and_restores_on_high() {
    use crate::osv::{Advisory, OsvChecker, Severity};
    for severity in [Severity::Medium, Severity::High] {
        let temp = tempfile::tempdir().unwrap();
        let (mut result, plan) =
            fixture(temp.path(), &[(temp.path().to_path_buf(), Language::Rust)]);
        let before = std::fs::read(temp.path().join("Cargo.lock")).unwrap();
        let args = args(temp.path());
        let orchestrator = Orchestrator::new(args.clone()).unwrap();
        let verifier = FakeVerification {
            checker: Some(OsvChecker::mock_advisories(&[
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
            ])),
            ..Default::default()
        };
        let outcome = run_with(
            &args,
            &orchestrator,
            &plan,
            &mut result,
            &verifier,
            |command| {
                std::fs::write(command.directory.join("Cargo.lock"), lock("1.1.0")).unwrap();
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
            assert_eq!(
                std::fs::read(temp.path().join("Cargo.lock")).unwrap(),
                before
            );
            assert_eq!(result.summary.lock_refreshes[0].status, "failed");
        } else {
            assert!(!outcome.audit_failed);
            assert_eq!(result.summary.lock_refreshes[0].status, "completed");
            assert!(result.errors.iter().any(|error| matches!(error, crate::orchestrator::OrchestratorError::OsvTradeoff { report, .. } if !report.fixed.is_empty())));
        }
    }
}

fn lock(version: &str) -> String {
    format!(
        "version = 4\n[[package]]\nname = 'example'\nversion = '{version}'\nsource = '{SOURCE}'\n"
    )
}

fn args(directory: &Path) -> CliArgs {
    let mut args = CliArgs::parse_from([
        "depup",
        "--install",
        "--refresh-lock",
        "--no-age",
        "--no-osv",
        "--quiet",
    ]);
    args.path = directory.into();
    args
}

fn fixture(root: &Path, languages: &[(PathBuf, Language)]) -> (OrchestratorResult, InstallPlan) {
    let mut result = OrchestratorResult {
        summary: UpdateSummary::new(false),
        write_results: Vec::new(),
        errors: Vec::new(),
    };
    let jobs = languages
        .iter()
        .map(|(directory, language)| {
            std::fs::create_dir_all(directory).unwrap();
            let manifest = directory.join(if *language == Language::Rust {
                "Cargo.toml"
            } else {
                "package.json"
            });
            std::fs::write(
                &manifest,
                if *language == Language::Rust {
                    "[package]\nname='app'\nversion='0.1.0'\n"
                } else {
                    "{}"
                },
            )
            .unwrap();
            std::fs::write(
                directory.join(if *language == Language::Rust {
                    "Cargo.lock"
                } else {
                    "pnpm-lock.yaml"
                }),
                lock("1.0.0"),
            )
            .unwrap();
            result
                .summary
                .add_manifest(ManifestUpdateResult::new(&manifest, *language));
            InstallJob {
                directory: directory.clone(),
                language: *language,
                manifests: vec![manifest],
                scope: Ok(InstallScope::Refresh),
                policy: Ok(AgePolicy {
                    min_age: None,
                    evaluated_at: chrono::Utc::now(),
                    exemptions: Default::default(),
                }),
            }
        })
        .collect();
    let _ = root;
    (
        result,
        InstallPlan {
            jobs,
            wrapper_updates: Vec::new(),
            node_audits: Vec::new(),
            baselines: BTreeMap::new(),
        },
    )
}

#[derive(Default)]
struct FakeVerification {
    checker: Option<crate::osv::OsvChecker>,
    node_version: Option<String>,
    seen: Mutex<Vec<String>>,
    osv_error: Option<String>,
    age_error: bool,
    rollback: Option<String>,
    cargo_audit: Option<LockAgeAuditResult>,
    external: Option<PathBuf>,
    /// 監査に渡された実行ファイル (確認の名前と組で記録する)
    programs: Mutex<Vec<(&'static str, PathBuf)>>,
}

#[async_trait(?Send)]
impl Verification for FakeVerification {
    async fn osv_change(
        &self,
        language: Language,
        name: &str,
        before: &[String],
        after: &[String],
    ) -> Result<Option<crate::osv::RiskTradeoff>, String> {
        if let Some(checker) = &self.checker {
            return match checker
                .assess_lock_versions(language.osv_ecosystem().unwrap(), name, before, after, true)
                .await?
            {
                crate::osv::Assessment::Safe => Ok(None),
                crate::osv::Assessment::Tradeoff(report) => Ok(Some(report)),
                crate::osv::Assessment::Rejected { .. } => Err(format!("OSV rejected {name}")),
            };
        }
        for version in after.iter().filter(|version| !before.contains(version)) {
            self.osv(language, name, version).await?;
        }
        Ok(None)
    }
    async fn snapshot(&self, job: &InstallJob, pnpm: &Path) -> Result<Snapshot, String> {
        if job.language == Language::Rust {
            return cargo_snapshot(&lock_path(job));
        }
        self.programs
            .lock()
            .unwrap()
            .push(("snapshot", pnpm.into()));
        let content = std::fs::read_to_string(lock_path(job)).map_err(|error| error.to_string())?;
        let packages = crate::manifest::parse_registry_entries(&content)
            .into_iter()
            .flat_map(|(name, versions)| {
                versions
                    .into_iter()
                    .map(move |version| (name.clone(), version))
            })
            .collect();
        let protected = parse_lock_packages(&content)
            .into_iter()
            .filter(|package| {
                package
                    .source
                    .as_deref()
                    .is_some_and(|source| !is_crates_io_source(source))
            })
            .map(|package| {
                serde_json::json!([package.name, package.version, package.source]).to_string()
            })
            .collect();
        Ok(Snapshot {
            bytes: Some(content.into_bytes()),
            packages,
            protected,
            node_direct_edges: self
                .node_version
                .as_ref()
                .map_or_else(BTreeMap::new, |version| {
                    BTreeMap::from([(
                        job.directory.canonicalize().unwrap(),
                        BTreeMap::from([("example".into(), ("example".into(), version.clone()))]),
                    )])
                }),
            ..Default::default()
        })
    }
    async fn cargo_age(
        &self,
        job: &InstallJob,
        cargo: &CargoAnchor,
        _: &RegistryLockEntries,
        _: &GitBaseline,
        _: &PreferredVersions,
        _: &Progress,
    ) -> (LockAgeAuditResult, Option<AuditReceipt>) {
        self.programs
            .lock()
            .unwrap()
            .push(("cargo", cargo.program.clone()));
        if let Some(version) = &self.rollback {
            let path = lock_path(job);
            let before = std::fs::read(&path).unwrap();
            let after = lock(version).into_bytes();
            std::fs::write(&path, &after).unwrap();
            return (
                LockAgeAuditResult::default(),
                Some(AuditReceipt {
                    before,
                    after,
                    rollback_timed_out: false,
                }),
            );
        }
        (
            self.cargo_audit
                .clone()
                .unwrap_or_else(|| LockAgeAuditResult {
                    problems: if self.age_error {
                        vec!["release date unavailable".into()]
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                }),
            None,
        )
    }
    async fn node_age(&self, _: &InstallJob, pnpm: &Path, _: &Progress) -> NodeLockAuditResult {
        self.programs.lock().unwrap().push(("age", pnpm.into()));
        NodeLockAuditResult {
            errors: self
                .age_error
                .then(|| "young lock version".into())
                .into_iter()
                .collect(),
            ..Default::default()
        }
    }
    async fn osv(&self, _: Language, name: &str, version: &str) -> Result<(), String> {
        self.seen.lock().unwrap().push(format!("{name}@{version}"));
        if let Some(path) = &self.external {
            std::fs::write(path, "external edit").unwrap();
        }
        self.osv_error.clone().map_or(Ok(()), Err)
    }
}

#[tokio::test]
async fn pnpm_refresh_rolls_back_failed_direct_targets_and_accepts_newer_resolution() {
    use crate::domain::{Dependency, VersionSpec, VersionSpecKind};
    use crate::manifest::{ManifestWriter, PackageJsonParser};
    for version in [None, Some("1.1.0"), Some("1.3.0")] {
        let temp = tempfile::tempdir().unwrap();
        let (mut result, plan) = fixture(temp.path(), &[(temp.path().into(), Language::Node)]);
        let path = temp.path().join("package.json");
        let original = r#"{"dependencies":{"example":"^1.0.0"}}"#;
        std::fs::write(&path, original).unwrap();
        result.summary.manifests[0].add_result(UpdateResult::update(
            Dependency::new(
                "example",
                VersionSpec::new(VersionSpecKind::Caret, "^1.0.0", "1.0.0"),
                false,
                Language::Node,
            ),
            "1.2.0",
        ));
        result.write_results.push(
            ManifestWriter::new(false)
                .apply_updates(&result.summary.manifests[0], &PackageJsonParser)
                .unwrap(),
        );
        let args = args(temp.path());
        let orchestrator = Orchestrator::new(args.clone()).unwrap();
        let verifier = FakeVerification {
            node_version: version.map(str::to_string),
            ..Default::default()
        };
        let mut calls = 0;
        let outcome = run_with(
            &args,
            &orchestrator,
            &plan,
            &mut result,
            &verifier,
            |command| {
                calls += 1;
                resolved(command)
            },
        )
        .await;
        assert!(!outcome.install_failed);
        if version == Some("1.3.0") {
            assert!(!outcome.audit_failed);
            assert_eq!(calls, 2);
            assert_eq!(result.summary.total_updates(), 1);
        } else {
            assert!(outcome.audit_failed);
            assert_eq!(calls, 1);
            assert_eq!(result.summary.total_updates(), 0);
            assert_eq!(result.summary.total_failed(), 1);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            assert_eq!(
                std::fs::read_to_string(temp.path().join("pnpm-lock.yaml")).unwrap(),
                lock("1.0.0")
            );
            assert!(
                result.summary.lock_refreshes[0]
                    .error
                    .as_ref()
                    .unwrap()
                    .contains("target 1.2.0")
            );
        }
    }
}

fn resolved(command: &PreparedInstall) -> InstallResult {
    if command.argv[1] == "update" {
        std::fs::write(
            command
                .directory
                .join(if command.language == Language::Rust {
                    "Cargo.lock"
                } else {
                    "pnpm-lock.yaml"
                }),
            lock("1.2.0"),
        )
        .unwrap();
    }
    InstallResult::success(
        command.language,
        command.argv.join(" "),
        String::new(),
        String::new(),
    )
}

#[tokio::test]
async fn direct_zero_refresh_runs_once_and_materializes_only_verified_pnpm() {
    let temp = tempfile::tempdir().unwrap();
    let (mut result, plan) = fixture(temp.path(), &[(temp.path().into(), Language::Node)]);
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let mut commands = Vec::new();
    let verifier = FakeVerification::default();
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &verifier,
        |command| {
            commands.push(command.argv.clone());
            resolved(command)
        },
    )
    .await;
    assert!(!outcome.install_failed && !outcome.audit_failed);
    assert_eq!(commands.len(), 2);
    assert_eq!(
        commands[0],
        [
            "pnpm",
            "update",
            "--no-save",
            "--lockfile-only",
            "--ignore-scripts",
        ]
    );
    assert!(commands[1].contains(&"--frozen-lockfile".into()));
    assert!(!commands[1].contains(&"--ignore-scripts".into()));
    assert_eq!(verifier.seen.lock().unwrap().as_slice(), ["example@1.2.0"]);
    assert_eq!(result.summary.total_updates(), 0);
    assert_eq!(result.summary.lock_refreshes[0].status, "completed");
    assert!(result.summary.lock_refreshes[0].changed);
    let mut json = Vec::new();
    crate::output::create_formatter(crate::output::OutputConfig::from_cli(
        true, false, false, false, false,
    ))
    .format(&result, &mut json)
    .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
    assert_eq!(json["summary"]["updates"], 0);
    assert_eq!(json["lock_refreshes"][0]["status"], "completed");
}

/// 回帰テスト (#237): mise の宣言で pnpm を更新したら、lock の再解決と最後の install も、
/// その前後の lock の読み取りも、mise が入れ直した pnpm で行う
#[tokio::test]
async fn pnpm_refresh_runs_and_reads_with_the_pnpm_that_mise_reinstalled() {
    use crate::manifest::{ManifestWriter, get_parser};
    use crate::test_support::exec::{launchable, same_program};
    use crate::test_support::mise::answer_reresolution;
    let temp = tempfile::tempdir().unwrap();
    let (mut result, mut plan) = fixture(temp.path(), &[(temp.path().into(), Language::Node)]);
    let mise = temp.path().join("mise.toml");
    let before = "[tools]\npnpm = '1.0.0'\n";
    std::fs::write(&mise, before).unwrap();
    let parser = get_parser(Language::Mise);
    let mut update = ManifestUpdateResult::new(&mise, Language::Mise);
    update.add_result(UpdateResult::update(
        parser.parse(before).unwrap().remove(0),
        "2.0.0",
    ));
    result.write_results.push(
        ManifestWriter::new(false)
            .apply_updates(&update, parser.as_ref())
            .unwrap(),
    );
    result.summary.add_manifest(update);
    plan.jobs.push(InstallJob {
        directory: temp.path().into(),
        language: Language::Mise,
        manifests: vec![mise.clone()],
        scope: Ok(InstallScope::Full),
        policy: Ok(AgePolicy {
            min_age: None,
            evaluated_at: chrono::Utc::now(),
            exemptions: Default::default(),
        }),
    });
    let installs = tempfile::tempdir().unwrap();
    let bin = installs.path().join("pnpm/2.0.0");
    let pnpm = launchable(&bin, "pnpm");
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let verifier = FakeVerification::default();
    let mut commands = Vec::new();
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &verifier,
        |command| {
            commands.push(command.argv[..2].join(" "));
            if let Some(answer) =
                answer_reresolution(command, ("pnpm", "2.0.0"), &mise, &bin.join("pnpm"))
            {
                return answer;
            }
            if command.language == Language::Node {
                assert!(same_program(&command.program, &pnpm));
                assert_eq!(command.path_prefix.as_deref(), Some(bin.as_path()));
            }
            resolved(command)
        },
    )
    .await;
    assert!(!outcome.install_failed && !outcome.audit_failed);
    assert_eq!(
        commands,
        [
            "mise install",
            "mise ls",
            "mise which",
            "pnpm update",
            "pnpm install"
        ]
    );
    let programs = verifier.programs.lock().unwrap();
    assert_eq!(
        programs.iter().map(|(check, _)| *check).collect::<Vec<_>>(),
        ["snapshot", "age", "snapshot"]
    );
    assert!(
        programs
            .iter()
            .all(|(_, program)| same_program(program, &pnpm)),
        "{programs:?}"
    );
}

#[tokio::test]
async fn young_vulnerable_and_unverified_versions_restore_without_installing() {
    for (young, error) in [
        (true, None),
        (false, Some("known vulnerability")),
        (false, Some("OSV request failed")),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let (mut result, plan) = fixture(temp.path(), &[(temp.path().into(), Language::Node)]);
        let args = args(temp.path());
        let orchestrator = Orchestrator::new(args.clone()).unwrap();
        let verifier = FakeVerification {
            age_error: young,
            osv_error: error.map(str::to_owned),
            ..Default::default()
        };
        let mut calls = 0;
        let outcome = run_with(
            &args,
            &orchestrator,
            &plan,
            &mut result,
            &verifier,
            |command| {
                calls += 1;
                resolved(command)
            },
        )
        .await;
        assert!(outcome.audit_failed && !outcome.install_failed);
        assert_eq!(calls, 1);
        assert_eq!(
            std::fs::read_to_string(temp.path().join("pnpm-lock.yaml")).unwrap(),
            lock("1.0.0")
        );
    }
}

#[tokio::test]
async fn cargo_refresh_rejects_added_age_failures_and_unfinished_audits() {
    use crate::cargo_rollback::audit::{LockAgeAdjustment, LockAgeStatus, RemainingAge};
    for (case, remaining, problems) in [
        ("added young version", Some(RemainingAge::TooNew), vec![]),
        (
            "added unverified version",
            Some(RemainingAge::Unverified),
            vec![],
        ),
        (
            "unfinished audit",
            None,
            vec!["audit interrupted".to_string()],
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let (mut result, plan) = fixture(temp.path(), &[(temp.path().into(), Language::Rust)]);
        let args = args(temp.path());
        let orchestrator = Orchestrator::new(args.clone()).unwrap();
        let verifier = FakeVerification {
            cargo_audit: Some(LockAgeAuditResult {
                adjustments: remaining
                    .into_iter()
                    .map(|age| LockAgeAdjustment {
                        name: "example".into(),
                        from: "1.2.0".into(),
                        to: None,
                        target: None,
                        status: match age {
                            RemainingAge::TooNew => LockAgeStatus::NoOlderCandidate,
                            RemainingAge::Unverified => LockAgeStatus::ReleaseDateUnavailable,
                        },
                    })
                    .collect(),
                remaining: remaining
                    .into_iter()
                    .map(|age| (("example".into(), "1.2.0".into()), age))
                    .collect(),
                problems,
                ..Default::default()
            }),
            ..Default::default()
        };
        let outcome = run_with(
            &args,
            &orchestrator,
            &plan,
            &mut result,
            &verifier,
            resolved,
        )
        .await;
        assert!(outcome.audit_failed && !outcome.install_failed, "{case}");
        let refresh = &result.summary.lock_refreshes[0];
        assert_eq!(refresh.status, "failed", "{case}");
        assert!(!refresh.changed, "{case}");
        assert_eq!(
            std::fs::read_to_string(temp.path().join("Cargo.lock")).unwrap(),
            lock("1.0.0"),
            "{case}"
        );
        assert!(verifier.seen.lock().unwrap().is_empty(), "{case}");
    }
}

#[tokio::test]
async fn refresh_audits_with_the_cargo_used_to_update_the_lock() {
    let temp = tempfile::tempdir().unwrap();
    let (mut result, plan) = fixture(temp.path(), &[(temp.path().into(), Language::Rust)]);
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let verifier = FakeVerification::default();
    let mut programs = Vec::new();
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &verifier,
        |command| {
            programs.push(("cargo", command.program.clone()));
            resolved(command)
        },
    )
    .await;
    assert!(!outcome.install_failed && !outcome.audit_failed);
    assert_eq!(programs.len(), 1);
    assert_eq!(*verifier.programs.lock().unwrap(), programs);
}

#[tokio::test]
async fn osv_uses_final_cargo_age_rollback_version_and_restores_on_failure() {
    let temp = tempfile::tempdir().unwrap();
    let (mut result, plan) = fixture(temp.path(), &[(temp.path().into(), Language::Rust)]);
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let verifier = FakeVerification {
        rollback: Some("1.1.0".into()),
        osv_error: Some("known vulnerability".into()),
        ..Default::default()
    };
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &verifier,
        resolved,
    )
    .await;
    assert!(outcome.audit_failed && !outcome.install_failed);
    assert_eq!(verifier.seen.lock().unwrap().as_slice(), ["example@1.1.0"]);
    assert_eq!(
        std::fs::read_to_string(temp.path().join("Cargo.lock")).unwrap(),
        lock("1.0.0")
    );
}

#[tokio::test]
async fn tauri_linked_units_restore_together_and_an_independent_unit_completes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("app");
    let rust = root.join("src-tauri");
    let other = temp.path().join("other");
    let (mut result, plan) = fixture(
        temp.path(),
        &[
            (root.clone(), Language::Node),
            (rust.clone(), Language::Rust),
            (other.clone(), Language::Node),
        ],
    );
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &FakeVerification::default(),
        |command| {
            if command.directory == rust {
                InstallResult::failure(
                    command.language,
                    "cargo update".into(),
                    String::new(),
                    "resolver failed".into(),
                )
            } else {
                resolved(command)
            }
        },
    )
    .await;
    assert!(outcome.install_failed);
    assert_eq!(
        std::fs::read_to_string(root.join("pnpm-lock.yaml")).unwrap(),
        lock("1.0.0")
    );
    assert_eq!(
        std::fs::read_to_string(other.join("pnpm-lock.yaml")).unwrap(),
        lock("1.2.0")
    );
}

/// Issue #89: 同じディレクトリの Cargo の再解決が失敗しても、pnpm の再解決はその lock を
/// 受け持つ単位で判断し、検証してから入れる。以前はディレクトリが重なるだけで検証を飛ばし、
/// 検証していない lock を入れたうえで失敗と報告していた。
#[tokio::test]
async fn a_cargo_failure_in_the_same_directory_still_verifies_the_pnpm_refresh() {
    let temp = tempfile::tempdir().unwrap();
    let (mut result, plan) = fixture(
        temp.path(),
        &[
            (temp.path().into(), Language::Node),
            (temp.path().into(), Language::Rust),
        ],
    );
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let verifier = FakeVerification::default();
    let mut commands = Vec::new();
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &verifier,
        |command| {
            commands.push(command.argv.clone());
            if command.language == Language::Rust {
                InstallResult::failure(
                    command.language,
                    "cargo update".into(),
                    String::new(),
                    "resolver failed".into(),
                )
            } else {
                resolved(command)
            }
        },
    )
    .await;
    assert!(outcome.install_failed);
    assert_eq!(
        std::fs::read_to_string(temp.path().join("Cargo.lock")).unwrap(),
        lock("1.0.0")
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("pnpm-lock.yaml")).unwrap(),
        lock("1.2.0")
    );
    assert_eq!(verifier.seen.lock().unwrap().as_slice(), ["example@1.2.0"]);
    assert!(
        commands
            .iter()
            .any(|argv| argv.contains(&"--frozen-lockfile".into()))
    );
    let status = |language| {
        result
            .summary
            .lock_refreshes
            .iter()
            .find(|refresh| refresh.language == Some(language))
            .map(|refresh| refresh.status.clone())
    };
    assert_eq!(status(Language::Node).as_deref(), Some("completed"));
    assert_eq!(status(Language::Rust).as_deref(), Some("failed"));
}

#[tokio::test]
async fn external_lock_change_during_osv_is_kept_and_reported() {
    let temp = tempfile::tempdir().unwrap();
    let (mut result, plan) = fixture(temp.path(), &[(temp.path().into(), Language::Rust)]);
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let path = temp.path().join("Cargo.lock");
    let verifier = FakeVerification {
        external: Some(path.clone()),
        ..Default::default()
    };
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &verifier,
        resolved,
    )
    .await;
    assert!(outcome.audit_failed);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "external edit");
}

#[test]
fn global_max_change_is_rejected_before_any_work() {
    let mut args = args(Path::new("."));
    args.max_change = Some(crate::domain::ChangeLevel::Patch);
    assert!(args.validate_refresh_lock().is_err());
}

#[tokio::test]
async fn dry_run_never_executes_a_package_manager() {
    let temp = tempfile::tempdir().unwrap();
    let (mut result, plan) = fixture(temp.path(), &[(temp.path().into(), Language::Node)]);
    let mut args = args(temp.path());
    args.dry_run = true;
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &FakeVerification::default(),
        |_| panic!("dry-run must not execute"),
    )
    .await;
    assert!(!outcome.install_failed && !outcome.audit_failed);
}

#[test]
fn tauri_workspace_inheritance_uses_only_the_apps_root_edge() {
    let temp = tempfile::tempdir().unwrap();
    let manifest = temp.path().join("Cargo.toml");
    std::fs::write(&manifest,"[package]\nname='app'\nversion='0.1.0'\n[dependencies]\nui={workspace=true}\n[workspace.dependencies]\nui={package='tauri',version='2'}\n").unwrap();
    let content = format!(
        "version=4\n[[package]]\nname='app'\nversion='0.1.0'\ndependencies=['tauri 2.10.0']\n[[package]]\nname='other'\nversion='0.1.0'\ndependencies=['tauri 1.5.0']\n[[package]]\nname='tauri'\nversion='2.10.0'\nsource='{SOURCE}'\n[[package]]\nname='tauri'\nversion='1.5.0'\nsource='{SOURCE}'\n[[package]]\nname='tauri-build'\nversion='9.0.0'\nsource='{SOURCE}'\n"
    );
    assert_eq!(locked_tauri_version(&manifest, &content).unwrap(), "2.10.0");
    assert!(
        locked_tauri_version(&manifest, &content.replace("name='app'", "name='missing'")).is_err()
    );
}

#[test]
fn git_source_pin_requires_the_declared_revision_to_match_the_locked_commit() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let other = "fedcba9876543210fedcba9876543210fedcba98";
    let url = "git+https://example.com/repo";
    assert!(is_commit_pinned_git_source(&format!(
        "{url}?rev={commit}#{commit}"
    )));
    for unpinned in [
        format!("{url}?rev={commit}#{other}"),
        format!("{url}?rev={commit}"),
        format!("{url}?rev={commit}&branch=main#{commit}"),
        format!("{url}?rev=refs/heads/main#{commit}"),
        format!("{url}?tag=v1#{commit}"),
        format!("{url}#{commit}"),
        format!("registry+https://example.com/index?rev={commit}#{commit}"),
    ] {
        assert!(!is_commit_pinned_git_source(&unpinned), "{unpinned}");
    }
}

#[tokio::test]
async fn only_an_initial_lock_can_add_a_git_dependency_at_its_full_revision() {
    use crate::test_support::local_registry::{LocalRegistry, TestProject};
    use std::process::Command;

    let repository = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(repository.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "--initial-branch=main"]);
    std::fs::write(
        repository.path().join("Cargo.toml"),
        "[package]\nname='git-dep'\nversion='0.1.0'\n[lib]\npath='lib.rs'\n",
    )
    .unwrap();
    std::fs::write(repository.path().join("lib.rs"), "").unwrap();
    git(&["add", "Cargo.toml", "lib.rs"]);
    git(&[
        "-c",
        "user.name=Example",
        "-c",
        "user.email=you@example.com",
        "commit",
        "-m",
        "test dependency",
    ]);
    let revision = git(&["rev-parse", "HEAD"]);
    let url = reqwest::Url::from_directory_path(repository.path()).unwrap();
    let registry = LocalRegistry::new();
    let original_lock = "version = 4\n";
    for (key, value, existing, age, accepted) in [
        ("rev", revision.as_str(), false, false, true),
        ("rev", revision.as_str(), false, true, false),
        ("branch", "main", false, false, false),
        ("rev", &revision[..7], false, false, false),
        ("rev", revision.as_str(), true, false, false),
    ] {
        let manifest = format!(
            "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n[dependencies]\ngit-dep = {{ git = '{url}', {key} = '{value}' }}\n"
        );
        let project = TestProject::new(&registry, &manifest);
        let path = project.path().join("Cargo.lock");
        if existing {
            std::fs::write(&path, original_lock).unwrap();
        }
        let mut args = args(project.path());
        if age {
            args.no_age = false;
            args.age = Some(std::time::Duration::from_secs(86400));
        }
        let orchestrator = Orchestrator::new(args.clone()).unwrap();
        let mut result = OrchestratorResult {
            summary: UpdateSummary::new(false),
            write_results: Vec::new(),
            errors: Vec::new(),
        };
        result.summary.add_manifest(ManifestUpdateResult::new(
            project.path().join("Cargo.toml"),
            Language::Rust,
        ));
        let plan = InstallPlan::new(&orchestrator, &result, &None, project.path());
        let outcome = run_with(
            &args,
            &orchestrator,
            &plan,
            &mut result,
            &SystemVerification(&orchestrator),
            |command| {
                let output = Command::new(TestProject::cargo_program())
                    .arg("update")
                    .current_dir(&command.directory)
                    .envs(project.cargo_envs())
                    // レジストリと Git リポジトリはどちらもローカルに置く。
                    // 未取得の file:// の Git ソースを読むために Cargo のオンラインモードを使う。
                    .env("CARGO_NET_OFFLINE", "false")
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{key}={value}: {output:?}");
                InstallResult::success(
                    Language::Rust,
                    "cargo update".into(),
                    String::new(),
                    String::new(),
                )
            },
        )
        .await;
        let refresh = &result.summary.lock_refreshes[0];
        assert!(!outcome.install_failed, "{refresh:?}");
        assert_eq!(
            outcome.audit_failed, !accepted,
            "{key}={value}, {existing}: {refresh:?}"
        );
        assert_eq!(refresh.changed, accepted, "{refresh:?}");
        assert_eq!(project.read("Cargo.toml"), manifest);
        if accepted {
            let locked = crate::manifest::read_git_entries(&path);
            assert_eq!(locked["git-dep"][0].commit, revision);
        } else {
            assert!(refresh.error.as_ref().unwrap().contains(if age {
                "--age"
            } else {
                "changed an external dependency"
            }));
            if existing {
                assert_eq!(project.read("Cargo.lock"), original_lock);
            } else {
                assert!(!path.exists());
            }
        }
    }
}

#[tokio::test]
async fn real_cargo_refresh_keeps_mature_transitives_after_young_versions_are_rolled_back() {
    real_cargo_refresh("all mature after rollback", false, false).await;
}

#[tokio::test]
async fn real_cargo_refresh_keeps_mature_updates_with_preexisting_young_versions() {
    real_cargo_refresh("existing young version keeps mature updates", true, false).await;
}

#[tokio::test]
async fn real_cargo_refresh_to_young_baseline_completes_with_unchanged_lock() {
    real_cargo_refresh("restored young baseline completes unchanged", false, true).await;
}

async fn real_cargo_refresh(case: &str, existing_young: bool, restored_young: bool) {
    use crate::cargo_rollback::audit::{LockAgeAudit, LockAgeAuditor};
    use crate::cargo_rollback::scratch::CargoCommand;
    use crate::test_support::{
        fake_crates_io::FakeCratesIo,
        local_registry::{LocalRegistry, TestProject},
    };
    use chrono::TimeZone;
    let registry = LocalRegistry::new();
    registry
        .publish("leaf", "1.0.0", &[])
        .publish("leaf", "1.1.0", &[])
        .publish("leaf", "1.2.0", &[])
        .publish("top", "1.0.0", &[("leaf", "1")]);
    let project = TestProject::new(
        &registry,
        "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n[dependencies]\ntop='=1.0.0'\n",
    );
    project.cargo_ok(&["generate-lockfile"]);
    let initial = if restored_young { "1.1.0" } else { "1.0.0" };
    project.cargo_ok(&["update", "-p", "leaf", "--precise", initial]);
    let before = std::fs::read(project.path().join("Cargo.lock")).unwrap();
    let old = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let young = chrono::Utc.with_ymd_and_hms(2026, 1, 28, 0, 0, 0).unwrap();
    let dates = FakeCratesIo::new()
        .release("top", "1.0.0", if existing_young { young } else { old })
        .release("leaf", "1.0.0", old)
        .release("leaf", "1.1.0", if restored_young { young } else { old })
        .release("leaf", "1.2.0", young);
    let mut cargo = CargoCommand::new().program(TestProject::cargo_program());
    for (key, value) in project.cargo_envs() {
        cargo = cargo.env(key, value);
    }
    struct Local<'a> {
        system: SystemVerification<'a>,
        dates: FakeCratesIo,
        cargo: CargoCommand,
        seen: Mutex<Vec<String>>,
        audits: Mutex<Vec<LockAgeAuditResult>>,
    }
    #[async_trait(?Send)]
    impl Verification for Local<'_> {
        async fn snapshot(&self, job: &InstallJob, pnpm: &Path) -> Result<Snapshot, String> {
            self.system.snapshot(job, pnpm).await
        }
        async fn cargo_age(
            &self,
            job: &InstallJob,
            cargo: &CargoAnchor,
            baseline: &RegistryLockEntries,
            _: &GitBaseline,
            preferred: &PreferredVersions,
            _: &Progress,
        ) -> (LockAgeAuditResult, Option<AuditReceipt>) {
            let policy = job.policy.as_ref().unwrap();
            let input = LockAgeAudit {
                project_dir: &cargo.cwd,
                cutoff: policy.cutoff().unwrap(),
                exemptions: &policy.exemptions,
                baseline,
                preferred,
                adapter: &self.dates,
                cargo: &self.cargo,
                budget: Duration::from_secs(30),
            };
            let versions = crate::registry::versions::VersionFetcher::new(4, 1);
            let mut receipt = None;
            let result = LockAgeAuditor::new(&input, &versions, false)
                .run_tracked(None, &mut receipt)
                .await;
            assert!(
                receipt.is_some(),
                "the real audit must attest its final bytes"
            );
            self.audits.lock().unwrap().push(result.clone());
            (result, receipt)
        }
        async fn node_age(&self, _: &InstallJob, _: &Path, _: &Progress) -> NodeLockAuditResult {
            panic!("Cargo-only fixture")
        }
        async fn osv(&self, _: Language, name: &str, version: &str) -> Result<(), String> {
            self.seen.lock().unwrap().push(format!("{name}@{version}"));
            Ok(())
        }
    }
    let args = args(project.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let mut result = OrchestratorResult {
        summary: UpdateSummary::new(false),
        write_results: vec![],
        errors: vec![],
    };
    result.summary.add_manifest(ManifestUpdateResult::new(
        project.path().join("Cargo.toml"),
        Language::Rust,
    ));
    let mut plan = InstallPlan::new(&orchestrator, &result, &None, project.path());
    assert_eq!(plan.jobs.len(), 1);
    plan.jobs[0].policy.as_mut().unwrap().min_age = Some(Duration::from_secs(14 * 86400));
    plan.jobs[0].policy.as_mut().unwrap().evaluated_at =
        chrono::Utc.with_ymd_and_hms(2026, 1, 29, 0, 0, 0).unwrap();
    let verifier = Local {
        system: SystemVerification(&orchestrator),
        dates,
        cargo,
        seen: Mutex::new(Vec::new()),
        audits: Mutex::new(Vec::new()),
    };
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &verifier,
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
    assert!(!outcome.install_failed, "{case}");
    assert_eq!(
        outcome.audit_failed,
        existing_young || restored_young,
        "{case}"
    );
    let refresh = &result.summary.lock_refreshes[0];
    assert_eq!(refresh.status, "completed", "{case}: {refresh:?}");
    assert_eq!(refresh.changed, !restored_young, "{case}");
    assert!(refresh.error.is_none(), "{case}");
    assert_eq!(
        result.summary.lock_age_failures.len(),
        usize::from(outcome.audit_failed)
    );
    let audit = verifier.audits.lock().unwrap();
    let lines =
        crate::cargo_rollback::report::lock_age_report_lines(project.path(), &audit[0], false);
    if existing_young {
        assert!(
            lines
                .iter()
                .any(|line| line.warning
                    && line.text.contains("already locked before the install")),
            "{lines:?}"
        );
    }
    if restored_young {
        assert!(
            lines.iter().any(|line| line.warning
                && line
                    .text
                    .contains("returned to the version locked before the install")),
            "{lines:?}"
        );
        assert_eq!(
            std::fs::read(project.path().join("Cargo.lock")).unwrap(),
            before
        );
    }
    assert_eq!(
        read_audit_lock(&project.path().join("Cargo.lock"))
            .unwrap()
            .1["leaf"],
        ["1.1.0"]
    );
    let expected_osv: &[&str] = if restored_young { &[] } else { &["leaf@1.1.0"] };
    assert_eq!(
        verifier.seen.lock().unwrap().as_slice(),
        expected_osv,
        "{case}"
    );
    let mut json = Vec::new();
    crate::output::create_formatter(crate::output::OutputConfig::from_cli(
        true, false, false, false, false,
    ))
    .format(&result, &mut json)
    .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
    assert_eq!(json["lock_refreshes"][0]["status"], "completed", "{case}");
    assert_eq!(
        json["lock_refreshes"][0]["changed"], !restored_young,
        "{case}"
    );
    assert_eq!(result.summary.total_updates(), 0);
}

#[tokio::test]
async fn relative_failed_updates_and_parse_errors_never_run_refresh() {
    for parse_error in [false, true] {
        let temp = tempfile::tempdir_in(".").unwrap();
        let path = temp.path().join("Cargo.toml");
        let (mut result, mut plan) = fixture(temp.path(), &[(temp.path().into(), Language::Rust)]);
        if parse_error {
            result
                .errors
                .push(crate::orchestrator::OrchestratorError::ManifestParseError {
                    path: path.display().to_string(),
                    message: "invalid declaration".into(),
                });
        } else {
            let dependency = crate::domain::Dependency::new(
                "example",
                crate::domain::VersionSpec::new(
                    crate::domain::VersionSpecKind::Caret,
                    "^1.0.0",
                    "1.0.0",
                ),
                false,
                Language::Rust,
            );
            let mut update = UpdateResult::update(dependency, "1.2.0");
            update.record_write_error("write failed");
            result.summary.manifests[0].results.push(update);
        }
        let directory = temp.path().canonicalize().unwrap();
        let reason = blocked_reason(&result, &directory, Language::Rust)
            .expect("relative failure must block canonical root");
        plan.jobs[0].scope = Err(reason);
        plan.jobs[0].directory = directory;
        let args = args(temp.path());
        let orchestrator = Orchestrator::new(args.clone()).unwrap();
        let outcome = run_with(
            &args,
            &orchestrator,
            &plan,
            &mut result,
            &FakeVerification::default(),
            |_| panic!("a failed declaration must not be refreshed"),
        )
        .await;
        assert!(outcome.install_failed);
    }
}

#[test]
fn workspace_refresh_plans_one_job_per_lock_and_preserves_stricter_unchanged_members() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['a','b']\nresolver='3'\n",
    )
    .unwrap();
    std::fs::write(root.join("Cargo.lock"), "version=4\n").unwrap();
    std::fs::write(root.join("package.json"), "{}").unwrap();
    std::fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        "packages: ['a','b']\nminimumReleaseAge: 1440\n",
    )
    .unwrap();
    let mut result = OrchestratorResult {
        summary: UpdateSummary::new(false),
        write_results: vec![],
        errors: vec![],
    };
    for member in ["a", "b"] {
        let directory = root.join(member);
        std::fs::create_dir_all(directory.join("src")).unwrap();
        std::fs::write(directory.join("src/lib.rs"), "").unwrap();
        std::fs::write(
            directory.join("Cargo.toml"),
            format!("[package]\nname='{member}'\nversion='0.1.0'\n"),
        )
        .unwrap();
        std::fs::write(directory.join("package.json"), "{}").unwrap();
    }
    std::fs::write(root.join("b/.npmrc"), "minimum-release-age=4320\n").unwrap();
    // あるメンバー内で起動し、兄弟のメンバー自体は更新対象にしない。
    for (path, language) in [
        (root.join("a/Cargo.toml"), Language::Rust),
        (root.join("a/package.json"), Language::Node),
    ] {
        result
            .summary
            .add_manifest(ManifestUpdateResult::new(path, language));
    }
    let args = args(root);
    let orchestrator = Orchestrator::new(args).unwrap();
    let plan = InstallPlan::new(&orchestrator, &result, &None, root);
    assert_eq!(plan.jobs.len(), 2);
    assert!(
        plan.jobs
            .iter()
            .all(|job| job.directory == root.canonicalize().unwrap())
    );
    let node = plan
        .jobs
        .iter()
        .find(|job| job.language == Language::Node)
        .unwrap();
    assert_eq!(
        node.policy.as_ref().unwrap().min_age,
        Some(Duration::from_secs(4320 * 60))
    );
    let runner = SystemPackageManager::new();
    let command = runner
        .prepare_install(
            Language::Node,
            &node.directory,
            node.policy.as_ref().unwrap(),
            &InstallScope::Refresh,
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        command.argv,
        [
            "pnpm",
            "update",
            "--no-save",
            "--lockfile-only",
            "--ignore-scripts",
            "--recursive",
            "--include-workspace-root",
        ]
    );
    assert_eq!(command.env.len(), 2);
    assert_eq!(command.env[0].1, command.env[1].1);
    assert!(command.env[0].1.parse::<u64>().unwrap() >= 4320);
}

#[tokio::test]
async fn failed_frozen_install_restores_the_provisional_resolution() {
    let temp = tempfile::tempdir().unwrap();
    let (mut result, plan) = fixture(temp.path(), &[(temp.path().into(), Language::Node)]);
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &FakeVerification::default(),
        |command| {
            if command.argv[1] == "install" {
                InstallResult::failure(
                    command.language,
                    "pnpm install".into(),
                    String::new(),
                    "script failed".into(),
                )
            } else {
                resolved(command)
            }
        },
    )
    .await;
    assert!(outcome.install_failed);
    assert_eq!(
        std::fs::read_to_string(temp.path().join("pnpm-lock.yaml")).unwrap(),
        lock("1.0.0")
    );
}

#[test]
fn an_audit_receipt_does_not_adopt_an_edit_after_the_auditors_final_read() {
    let temp = tempfile::tempdir().unwrap();
    let (result, plan) = fixture(temp.path(), &[(temp.path().into(), Language::Rust)]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    tx.execute(resolved);
    let path = temp.path().join("Cargo.lock");
    let before = std::fs::read(&path).unwrap();
    let after = lock("1.1.0").into_bytes();
    std::fs::write(&path, "external edit").unwrap();
    assert!(tx.accept_audit_lock(&path, &before, &after).is_err());
    tx.fail_verification(temp.path(), "unverified lock".into());
    let _ = tx.rollback();
    assert_eq!(std::fs::read_to_string(path).unwrap(), "external edit");
}

#[tokio::test]
async fn a_changed_private_package_is_rejected_without_a_public_osv_lookup() {
    let temp = tempfile::tempdir().unwrap();
    let (mut result, plan) = fixture(temp.path(), &[(temp.path().into(), Language::Rust)]);
    let private = |version: &str| {
        format!(
            "{}\n[[package]]\nname='example'\nversion='{version}'\nsource='registry+https://registry.example.com/index'\n",
            lock("1.0.0")
        )
    };
    let path = temp.path().join("Cargo.lock");
    std::fs::write(&path, private("1.0.0")).unwrap();
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let verifier = FakeVerification::default();
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &verifier,
        |command| {
            std::fs::write(&path, private("1.1.0")).unwrap();
            InstallResult::success(
                command.language,
                "cargo update".into(),
                String::new(),
                String::new(),
            )
        },
    )
    .await;
    assert!(outcome.audit_failed && !outcome.install_failed);
    assert!(verifier.seen.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(path).unwrap(), private("1.0.0"));
}

/// 事前検査で止めた pnpm の範囲 (lockfile の age 違反など) は再解決しないが、結果からは
/// 抜け落ちず、止めた理由つきの失敗として報告する (owayo/depup#83)。
#[tokio::test]
async fn a_preflight_stopped_pnpm_scope_is_reported_as_a_failed_refresh_with_its_reason() {
    let temp = tempfile::tempdir_in(".").unwrap();
    let manifest = temp.path().join("package.json");
    std::fs::write(&manifest, "{}").unwrap();
    std::fs::write(
        temp.path().join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\n",
    )
    .unwrap();
    let directory = crate::node_scope::node_resolution_directory(&manifest);
    let mut result = OrchestratorResult {
        summary: UpdateSummary::new(false),
        write_results: Vec::new(),
        errors: vec![crate::orchestrator::OrchestratorError::NodePreflightError {
            directory: directory.clone(),
            message: "the existing pnpm-lock.yaml violates --age".into(),
        }],
    };
    result
        .summary
        .add_manifest(ManifestUpdateResult::new(&manifest, Language::Node));
    let args = args(temp.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
    let node = plan
        .jobs
        .iter()
        .find(|job| job.language == Language::Node && job.directory == directory)
        .expect("the stopped pnpm scope must stay in the refresh plan");
    assert!(
        node.scope
            .as_ref()
            .is_err_and(|reason| reason.contains("violates --age")),
        "{:?}",
        node.scope
    );

    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut result,
        &FakeVerification::default(),
        |_| panic!("a scope stopped by the preflight must not be refreshed"),
    )
    .await;
    assert!(outcome.install_failed || outcome.audit_failed);
    assert_eq!(result.summary.lock_refreshes.len(), 1);
    let refresh = &result.summary.lock_refreshes[0];
    assert_eq!(refresh.directory, directory);
    assert_eq!(refresh.language, Some(Language::Node));
    assert_eq!(refresh.status, "failed");
    assert!(!refresh.changed);
    let error = refresh.error.as_deref().unwrap();
    assert!(
        error.contains("preflight") && error.contains("violates --age"),
        "{error}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("pnpm-lock.yaml")).unwrap(),
        "lockfileVersion: '9.0'\n"
    );
}

/// 監査した lock を引き受けられないときも、違反として記録してから lock を戻す理由を返す。
/// 引き受けの失敗で先に戻ると、終了コードに反映する違反の記録が抜ける。
#[tokio::test]
async fn a_rejected_audit_receipt_is_recorded_before_the_lock_is_restored() {
    let temp = tempfile::tempdir().unwrap();
    let (result, plan) = fixture(temp.path(), &[(temp.path().into(), Language::Rust)]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    tx.execute(resolved);
    // 監査より前に lock が書き換えられた
    std::fs::write(temp.path().join("Cargo.lock"), "external edit").unwrap();
    let verifier = FakeVerification {
        rollback: Some("1.1.0".into()),
        ..Default::default()
    };
    let rust_plan = RustAuditPlan {
        locks: Vec::new(),
        missing_lock_dirs: Vec::new(),
    };
    let check = RefreshAgeCheck {
        verifier: &verifier,
        rust_plan: &rust_plan,
        verbose: false,
    };
    let mut failures = Vec::new();
    let error = check
        .verify(
            &plan.jobs[0],
            &Snapshot::default(),
            &mut tx,
            &mut failures,
            &mut RollbackOsvChecks::default(),
            &Progress::new(false),
        )
        .await
        .unwrap_err();
    assert_eq!(error, "lockfile changed before the tracked audit");
    assert!(
        matches!(
            &failures[..],
            [failure] if failure.language == Language::Rust
                && failure.problems == ["lockfile changed before the tracked audit"]
        ),
        "{failures:?}"
    );
}
