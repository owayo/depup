use super::*;
use crate::domain::{ChangeLevel, OsvBlocked, VersionSpec, VersionSpecKind};
use crate::output::{JsonFormatter, OutputFormatter, TextFormatter, Verbosity};
use chrono::TimeZone;
use clap::Parser;

struct OfflineRegistry;

#[async_trait::async_trait]
impl RegistryAdapter for OfflineRegistry {
    fn language(&self) -> Language {
        Language::Rust
    }
    fn registry_name(&self) -> &'static str {
        "offline"
    }
    async fn fetch_versions(
        &self,
        _: &str,
    ) -> Result<Vec<VersionInfo>, crate::error::RegistryError> {
        panic!("OSV diagnostics must use versions already fetched")
    }
}

fn now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc.with_ymd_and_hms(2024, 6, 1, 12, 0, 0).unwrap()
}

fn dependency() -> Dependency {
    Dependency::new(
        "library",
        VersionSpec::new(VersionSpecKind::Caret, "^1.0.0", "1.0.0").with_prefix("^"),
        false,
        Language::Rust,
    )
}

fn version(value: &str, days: i64) -> VersionInfo {
    VersionInfo::new(value, now() - chrono::Duration::days(days))
}

fn vulnerable() -> Result<OsvCheck, String> {
    Ok(OsvCheck::Vulnerable(vec!["TEST-ADVISORY".into()]))
}

async fn run(
    dep: &Dependency,
    filter: UpdateFilter,
    versions: Vec<VersionInfo>,
    responses: &[(&str, Result<OsvCheck, String>)],
) -> UpdateResult {
    let dir = tempfile::TempDir::new().unwrap();
    let args = CliArgs::parse_from([
        "depup",
        "--no-osv",
        "--no-age",
        dir.path().to_str().unwrap(),
    ]);
    let orchestrator = Orchestrator::new(args).unwrap();
    let checker = OsvChecker::mock(responses);
    let mut warnings = Vec::new();
    let mut context = OsvJudgeContext {
        checker: &checker,
        baseline: None,
        ecosystem: "crates.io",
        bar: None,
        warnings: &mut warnings,
    };
    judge_with_osv(
        &orchestrator,
        &OfflineRegistry,
        &UpdateJudge::with_time(filter, now()),
        dep,
        versions,
        None,
        &mut context,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn prefetch_keeps_the_candidate_separate_from_the_lock_and_rejudges_after_exclusion() {
    let mut orchestrator = Orchestrator::new(CliArgs::parse_from(["depup", "--osv"])).unwrap();
    orchestrator.osv_checker = Some(OsvChecker::mock(&[
        ("1.0.3", Ok(OsvCheck::Safe)),
        ("1.0.2", vulnerable()),
        ("1.0.1", Ok(OsvCheck::Safe)),
    ]));
    let judge = UpdateJudge::with_time(UpdateFilter::new(), now());
    let mut fetched = FetchedVersions {
        dep: dependency(),
        versions: Arc::new(vec![
            version("1.0.0", 30),
            version("1.0.1", 20),
            version("1.0.2", 10),
        ]),
        initial: None,
        requires_python: None,
    };
    orchestrator.prefetch_osv(&mut fetched, &judge, Some("1.0.3"));
    assert!(
        matches!(&fetched.initial, Some(UpdateResult::Update { new_version, .. }) if new_version == "1.0.2")
    );
    let result = orchestrator
        .judge_fetched(
            fetched,
            &OfflineRegistry,
            &judge,
            None,
            Some("1.0.3".into()),
        )
        .await;
    assert!(
        matches!(result.outcome, UpdateResult::Update { new_version, osv_checked: true, .. } if new_version == "1.0.1")
    );
}

#[tokio::test]
async fn gradle_plugin_markers_do_not_get_an_osv_check_mark() {
    let mut orchestrator = Orchestrator::new(CliArgs::parse_from(["depup", "--osv"])).unwrap();
    orchestrator.osv_checker = Some(OsvChecker::mock(&[("1.0.1", Ok(OsvCheck::Safe))]));
    let judge = UpdateJudge::with_time(UpdateFilter::new().with_include_pinned(true), now());
    for (name, checked) in [
        ("org.example:org.example.gradle.plugin", false),
        ("org.example:other.gradle.plugin", true),
        ("gradle:wrapper", true),
    ] {
        let fetched = FetchedVersions {
            dep: Dependency::production(
                name,
                VersionSpec::new(VersionSpecKind::Exact, "1.0.0", "1.0.0"),
                Language::Java,
            ),
            versions: Arc::new(vec![version("1.0.0", 30), version("1.0.1", 20)]),
            initial: None,
            requires_python: None,
        };
        let result = orchestrator
            .judge_fetched(fetched, &OfflineRegistry, &judge, None, None)
            .await;
        assert!(result.osv_warnings.is_empty());
        assert_eq!(result.name, name);
        assert!(
            matches!(result.outcome, UpdateResult::Update { osv_checked, .. } if osv_checked == checked),
            "{name}"
        );
    }
}

fn blocked(result: &UpdateResult) -> &OsvBlocked {
    let UpdateResult::Skip {
        reason: SkipReason::KnownVulnerabilities(diagnostic),
        ..
    } = result
    else {
        panic!("expected OSV-blocked result, got {result:?}");
    };
    diagnostic
}

#[tokio::test]
async fn exhausted_osv_candidates_report_current_advisories_and_age_waiting_safe_version() {
    let result = run(
        &dependency(),
        UpdateFilter::new().with_min_age(Duration::from_secs(7 * 86400)),
        vec![
            version("1.0.0", 40),
            version("1.0.1", 20),
            version("1.0.2", 15),
            version("1.0.3", 2),
        ],
        &[
            ("1.0.0", vulnerable()),
            ("1.0.1", vulnerable()),
            ("1.0.2", vulnerable()),
            ("1.0.3", Ok(OsvCheck::Safe)),
        ],
    )
    .await;
    let diagnostics = blocked(&result);
    assert_eq!(
        diagnostics.skipped_versions,
        ["1.0.2 (TEST-ADVISORY)", "1.0.1 (TEST-ADVISORY)"]
    );
    assert!(diagnostics.current_vulnerable);
    assert_eq!(diagnostics.current_advisories, ["TEST-ADVISORY"]);
    let waiting = diagnostics.safe_after_age.as_ref().unwrap();
    assert_eq!(waiting.version, "1.0.3");
    assert_eq!(waiting.eligible_at, now() + chrono::Duration::days(5));
    assert!(diagnostics.current_check_error.is_none());
    assert!(diagnostics.waiting_check_error.is_none());

    let mut manifest = crate::domain::ManifestUpdateResult::new("Cargo.toml", Language::Rust);
    manifest.add_result(result);
    for verbosity in [Verbosity::Normal, Verbosity::Verbose] {
        let mut output = Vec::new();
        TextFormatter::with_color(verbosity, true, false)
            .format_manifest(&manifest, &mut output)
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("no eligible update without known vulnerabilities"));
        assert!(output.contains("library manifest baseline remains at 1.0.0"));
        if verbosity == Verbosity::Verbose {
            assert!(output.contains("current version has known vulnerabilities (TEST-ADVISORY)"));
        } else {
            assert!(output.contains("OSV excluded 2 candidate versions, newest 1.0.2"));
            assert!(!output.contains("TEST-ADVISORY"));
        }
        assert!(output.contains(
            "1.0.3 has no known vulnerabilities; satisfies --age at 2024-06-06T12:00:00+00:00"
        ));
        assert!(!output.contains("1 latest"));
        let mut summary = crate::domain::UpdateSummary::new(true);
        summary.manifests.push(manifest.clone());
        let report = OrchestratorResult {
            summary,
            errors: Vec::new(),
            write_results: Vec::new(),
        };
        let mut json = Vec::new();
        JsonFormatter::new(verbosity)
            .format(&report, &mut json)
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        let skip = &json["manifests"][0]["skips"][0];
        assert_eq!(skip["reason"], "known_vulnerabilities");
        assert_eq!(skip["osv"]["current_advisories"][0], "TEST-ADVISORY");
        assert_eq!(skip["osv"]["safe_after_age"]["version"], "1.0.3");
        assert_eq!(json["summary"]["updates"], 0);
        assert_eq!(json["summary"]["skips"], 1);
    }
}

#[tokio::test]
async fn exhausted_osv_without_age_and_unknown_current_are_explicit() {
    let result = run(
        &dependency(),
        UpdateFilter::new(),
        vec![version("1.0.1", 20)],
        &[("1.0.1", vulnerable()), ("1.0.0", Err("offline".into()))],
    )
    .await;
    let diagnostic = blocked(&result);
    assert!(!diagnostic.current_vulnerable);
    assert!(diagnostic.current_version.is_none());
    assert!(
        diagnostic
            .current_check_error
            .as_deref()
            .unwrap()
            .contains("not queried")
    );
    assert!(diagnostic.safe_after_age.is_none());
}

#[tokio::test]
async fn age_waiting_osv_failure_does_not_claim_a_safe_release() {
    let result = run(
        &dependency(),
        UpdateFilter::new().with_min_age(Duration::from_secs(7 * 86400)),
        vec![
            version("1.0.0", 40),
            version("1.0.1", 20),
            version("1.0.2", 1),
        ],
        &[
            ("1.0.1", vulnerable()),
            ("1.0.0", Ok(OsvCheck::Safe)),
            ("1.0.2", Err("offline".into())),
        ],
    )
    .await;
    let diagnostic = blocked(&result);
    assert!(!diagnostic.current_vulnerable);
    assert!(diagnostic.current_advisories.is_empty());
    assert!(diagnostic.safe_after_age.is_none());
    assert_eq!(diagnostic.waiting_check_error.as_deref(), Some("offline"));
}

#[tokio::test]
async fn age_waiting_versions_keep_range_reject_prerelease_and_max_change_filters() {
    let mut dep = dependency();
    dep.version_spec = VersionSpec::new(VersionSpecKind::Range, ">=1.0.0, <1.1.0", "1.0.0");
    dep.version_spec.rejected_versions.push("1.0.3".into());
    let result = run(
        &dep,
        UpdateFilter::new()
            .with_min_age(Duration::from_secs(7 * 86400))
            .with_max_change(ChangeLevel::Patch),
        vec![
            version("1.0.0", 40),
            version("1.0.1", 20),
            version("1.0.2", 2),
            version("1.0.3", 1),
            version("1.0.4-rc.1", 1),
            version("1.1.0", 1),
        ],
        &[
            ("1.0.1", vulnerable()),
            ("1.0.0", Ok(OsvCheck::Safe)),
            ("1.0.2", Ok(OsvCheck::Safe)),
        ],
    )
    .await;
    let diagnostic = blocked(&result);
    assert_eq!(diagnostic.safe_after_age.as_ref().unwrap().version, "1.0.2");
    assert!(diagnostic.waiting_check_error.is_none());
}

#[tokio::test]
async fn current_baseline_lookup_failure_is_not_a_safe_verdict() {
    let result = run(
        &dependency(),
        UpdateFilter::new(),
        vec![version("1.0.0", 40), version("1.0.1", 20)],
        &[("1.0.0", Err("offline".into())), ("1.0.1", vulnerable())],
    )
    .await;
    let diagnostic = blocked(&result);
    assert_eq!(diagnostic.current_version.as_deref(), Some("1.0.0"));
    assert_eq!(diagnostic.current_check_error.as_deref(), Some("offline"));
    assert!(!diagnostic.current_vulnerable);
}

#[tokio::test]
async fn exhausted_candidates_keep_diagnostics_when_judge_would_return_another_skip_reason() {
    for max_change in [None, Some(ChangeLevel::Patch)] {
        let mut filter = UpdateFilter::new().with_min_age(Duration::from_secs(7 * 86400));
        filter.max_change = max_change;
        let mut versions = vec![
            version("1.0.0", 2),
            version("1.0.1", 20),
            version("1.0.2", 1),
        ];
        if max_change.is_some() {
            versions.push(version("2.0.0", 20));
        }
        let result = run(
            &dependency(),
            filter,
            versions,
            &[
                ("1.0.0", vulnerable()),
                ("1.0.1", vulnerable()),
                ("1.0.2", Ok(OsvCheck::Safe)),
            ],
        )
        .await;
        let diagnostic = blocked(&result);
        assert!(diagnostic.current_vulnerable);
        assert_eq!(diagnostic.safe_after_age.as_ref().unwrap().version, "1.0.2");
        assert!(
            super::tauri_sync_protected(&result),
            "Tauri synchronization must not reintroduce an OSV-rejected version"
        );
    }
}

#[tokio::test]
async fn current_baseline_uses_the_matching_published_spelling() {
    let mut dep = dependency();
    dep.language = Language::Go;
    dep.version_spec = VersionSpec::new(VersionSpecKind::Exact, "v1.0.0", "1.0.0");
    let result = run(
        &dep,
        UpdateFilter::new(),
        vec![version("v1.0.0", 40), version("v1.0.1", 20)],
        &[("v1.0.0", vulnerable()), ("v1.0.1", vulnerable())],
    )
    .await;
    let diagnostic = blocked(&result);
    assert_eq!(diagnostic.current_version.as_deref(), Some("v1.0.0"));
    assert!(diagnostic.current_vulnerable);
}

#[tokio::test]
async fn safe_fallback_and_ordinary_latest_keep_existing_results() {
    let result = run(
        &dependency(),
        UpdateFilter::new(),
        vec![version("1.0.1", 20), version("1.0.2", 10)],
        &[("1.0.2", vulnerable()), ("1.0.1", Ok(OsvCheck::Safe))],
    )
    .await;
    assert!(
        matches!(result, UpdateResult::Update { new_version, osv_checked: true, osv_skipped, .. } if new_version == "1.0.1" && osv_skipped.len() == 1)
    );
    let result = run(
        &dependency(),
        UpdateFilter::new(),
        vec![version("1.0.0", 40)],
        &[],
    )
    .await;
    assert!(matches!(
        result,
        UpdateResult::Skip {
            reason: SkipReason::AlreadyLatest,
            ..
        }
    ));
}

#[tokio::test]
async fn osv_tradeoff_default_flags_candidate_priority_and_output() {
    use crate::osv::{Advisory, Severity};
    let medium = || Advisory {
        id: "FIXED-MEDIUM".into(),
        aliases: vec!["FIXED-ALIAS".into()],
        severity: Severity::Medium,
    };
    let low = || Advisory {
        id: "NEW-LOW".into(),
        aliases: Vec::new(),
        severity: Severity::Low,
    };
    let retained = || Advisory {
        id: "RETAINED".into(),
        aliases: Vec::new(),
        severity: Severity::Low,
    };
    for (disable, baseline, clean, pure, expected) in [
        (false, Some("1.0.0"), false, false, Some("1.0.2")),
        (true, Some("1.0.0"), false, false, None),
        (false, None, false, false, None),
        (false, Some("1.0.0"), true, false, Some("1.0.1")),
        (false, Some("1.0.0"), false, true, Some("1.0.1")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut args = CliArgs::parse_from(["depup", "--no-osv", dir.path().to_str().unwrap()]);
        args.no_osv_risk_tradeoff = disable;
        let orchestrator = Orchestrator::new(args).unwrap();
        let checker = OsvChecker::mock_advisories(&[
            ("1.0.0", Ok(vec![medium(), retained()])),
            (
                "1.0.1",
                Ok(if clean {
                    vec![]
                } else if pure {
                    vec![retained()]
                } else {
                    vec![medium(), retained()]
                }),
            ),
            ("1.0.2", Ok(vec![low(), retained()])),
            ("1.0.3", Ok(vec![])),
        ]);
        let mut warnings = Vec::new();
        let mut context = OsvJudgeContext {
            checker: &checker,
            ecosystem: "crates.io",
            bar: None,
            warnings: &mut warnings,
            baseline,
        };
        let result = judge_with_osv(
            &orchestrator,
            &OfflineRegistry,
            &UpdateJudge::with_time(
                UpdateFilter::new().with_min_age(Duration::from_secs(7 * 86400)),
                now(),
            ),
            &dependency(),
            vec![
                version("1.0.0", 40),
                version("1.0.1", 20),
                version("1.0.2", 15),
                version("1.0.3", 1),
            ],
            None,
            &mut context,
        )
        .await
        .unwrap();
        match expected {
            None => assert!(result.is_skip()),
            Some(expected) => {
                let UpdateResult::Update {
                    ref new_version,
                    ref osv_risk_tradeoff,
                    osv_checked,
                    ..
                } = result
                else {
                    panic!("{result:?}");
                };
                assert_eq!(new_version, expected);
                if clean {
                    assert!(osv_checked);
                    assert!(osv_risk_tradeoff.is_none());
                } else {
                    let report = osv_risk_tradeoff.as_ref().unwrap();
                    assert!(!osv_checked);
                    assert_eq!(report.fixed.len(), 1);
                    assert_eq!(report.introduced.len(), usize::from(!pure));
                    assert!(tauri_sync_protected(&result));
                    let mut manifest = ManifestUpdateResult::new("Cargo.toml", Language::Rust);
                    manifest.add_result(result);
                    let mut text = Vec::new();
                    TextFormatter::with_color(Verbosity::Normal, false, false)
                        .format_manifest(&manifest, &mut text)
                        .unwrap();
                    let text = String::from_utf8(text).unwrap();
                    assert!(text.contains("OSV severity trade-off accepted"));
                    assert!(!text.contains("✓ OSV"));
                    let mut summary = UpdateSummary::new(false);
                    summary.add_manifest(manifest);
                    let mut json = Vec::new();
                    JsonFormatter::new(Verbosity::Normal)
                        .format(
                            &OrchestratorResult {
                                summary,
                                write_results: vec![],
                                errors: vec![],
                            },
                            &mut json,
                        )
                        .unwrap();
                    let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
                    assert_eq!(
                        json["manifests"][0]["updates"][0]["osv_risk_tradeoff"]["fixed"][0]["severity"],
                        "medium"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn an_advisory_free_version_below_the_actual_lock_does_not_displace_a_fix() {
    use crate::osv::{Advisory, Severity};
    let dir = tempfile::tempdir().unwrap();
    let orchestrator = Orchestrator::new(CliArgs::parse_from([
        "depup",
        "--no-osv",
        dir.path().to_str().unwrap(),
    ]))
    .unwrap();
    let checker = OsvChecker::mock_advisories(&[
        ("1.0.1", Ok(vec![])),
        (
            "1.0.2",
            Ok(vec![Advisory {
                id: "OLD".into(),
                aliases: vec![],
                severity: Severity::Critical,
            }]),
        ),
        (
            "1.0.3",
            Ok(vec![Advisory {
                id: "NEW".into(),
                aliases: vec![],
                severity: Severity::Medium,
            }]),
        ),
    ]);
    let mut warnings = Vec::new();
    let mut context = OsvJudgeContext {
        checker: &checker,
        baseline: Some("1.0.2"),
        ecosystem: "crates.io",
        bar: None,
        warnings: &mut warnings,
    };
    let result = judge_with_osv(
        &orchestrator,
        &OfflineRegistry,
        &UpdateJudge::with_time(UpdateFilter::new(), now()),
        &dependency(),
        vec![
            version("1.0.0", 40),
            version("1.0.1", 30),
            version("1.0.2", 20),
            version("1.0.3", 10),
        ],
        None,
        &mut context,
    )
    .await
    .unwrap();
    assert!(
        matches!(result, UpdateResult::Update { new_version, osv_risk_tradeoff: Some(_), osv_checked: false, .. } if new_version == "1.0.3")
    );
}

#[tokio::test]
async fn a_safe_locked_version_still_allows_manifest_lower_bound_updates() {
    let dir = tempfile::tempdir().unwrap();
    let orchestrator = Orchestrator::new(CliArgs::parse_from([
        "depup",
        "--no-osv",
        dir.path().to_str().unwrap(),
    ]))
    .unwrap();
    for (candidate, responses) in [
        ("1.0.2", vec![("1.0.2", Ok(OsvCheck::Safe))]),
        (
            "1.0.1",
            vec![("1.0.2", Ok(OsvCheck::Safe)), ("1.0.1", Ok(OsvCheck::Safe))],
        ),
    ] {
        let checker = OsvChecker::mock(&responses);
        let mut warnings = Vec::new();
        let mut context = OsvJudgeContext {
            checker: &checker,
            baseline: Some("1.0.2"),
            ecosystem: "crates.io",
            bar: None,
            warnings: &mut warnings,
        };
        let result = judge_with_osv(
            &orchestrator,
            &OfflineRegistry,
            &UpdateJudge::with_time(UpdateFilter::new(), now()),
            &dependency(),
            vec![version("1.0.0", 40), version(candidate, 20)],
            None,
            &mut context,
        )
        .await
        .unwrap();
        assert!(
            matches!(result, UpdateResult::Update { new_version, osv_checked: true, osv_risk_tradeoff: None, .. } if new_version == candidate)
        );
    }
}

/// 判定の結果と、判定中に積んだ警告を返す。
async fn run_with_warnings(
    checker: &OsvChecker,
    baseline: Option<&str>,
    versions: Vec<VersionInfo>,
) -> (UpdateResult, Vec<OrchestratorError>) {
    let dir = tempfile::tempdir().unwrap();
    let orchestrator = Orchestrator::new(CliArgs::parse_from([
        "depup",
        "--no-osv",
        dir.path().to_str().unwrap(),
    ]))
    .unwrap();
    let mut warnings = Vec::new();
    let mut context = OsvJudgeContext {
        checker,
        baseline,
        ecosystem: "crates.io",
        bar: None,
        warnings: &mut warnings,
    };
    let result = judge_with_osv(
        &orchestrator,
        &OfflineRegistry,
        &UpdateJudge::with_time(UpdateFilter::new(), now()),
        &dependency(),
        versions,
        None,
        &mut context,
    )
    .await
    .unwrap();
    (result, warnings)
}

#[tokio::test]
async fn candidate_lookup_failure_after_a_fallback_stops_the_update() {
    let checker = OsvChecker::mock(&[
        ("1.0.2", vulnerable()),
        ("1.0.1", Err("OSV request failed: timed out".into())),
    ]);
    let (result, warnings) = run_with_warnings(
        &checker,
        None,
        vec![
            version("1.0.0", 40),
            version("1.0.1", 20),
            version("1.0.2", 10),
        ],
    )
    .await;
    assert_eq!(blocked(&result).skipped_versions, ["1.0.2 (TEST-ADVISORY)"]);
    assert!(
        matches!(
            &warnings[..],
            [
                OrchestratorError::OsvCandidateExcluded { version, advisories, .. },
                OrchestratorError::OsvWarning { message, .. },
            ] if version == "1.0.2"
                && advisories == &["TEST-ADVISORY"]
                && message == "OSV check failed for 1.0.1: OSV request failed: timed out"
        ),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn lookup_failure_on_the_first_candidate_keeps_it_unchecked() {
    let checker = OsvChecker::mock(&[("1.0.1", Err("timed out".into()))]);
    let (result, warnings) = run_with_warnings(
        &checker,
        None,
        vec![version("1.0.0", 40), version("1.0.1", 20)],
    )
    .await;
    assert!(
        matches!(result, UpdateResult::Update { new_version, osv_checked: false, .. } if new_version == "1.0.1")
    );
    assert!(matches!(
        &warnings[..],
        [OrchestratorError::OsvWarning { .. }]
    ));
}

#[tokio::test]
async fn candidate_lookup_failure_falls_back_to_the_held_trade_off() {
    use crate::osv::{Advisory, Severity};
    let advisory = |id: &str, severity| Advisory {
        id: id.into(),
        aliases: Vec::new(),
        severity,
    };
    let checker = OsvChecker::mock_advisories(&[
        ("1.0.0", Ok(vec![advisory("FIXED", Severity::Medium)])),
        ("1.0.2", Ok(vec![advisory("INTRODUCED", Severity::Low)])),
        (
            "1.0.1",
            Err("OSV returned status 503 Service Unavailable".into()),
        ),
    ]);
    let (result, warnings) = run_with_warnings(
        &checker,
        Some("1.0.0"),
        vec![
            version("1.0.0", 40),
            version("1.0.1", 20),
            version("1.0.2", 10),
        ],
    )
    .await;
    let UpdateResult::Update {
        new_version,
        osv_checked,
        osv_skipped,
        osv_risk_tradeoff,
        ..
    } = &result
    else {
        panic!("expected an update, got {result:?}");
    };
    // 照会に失敗した版より、照会できた交換の候補を優先する。
    assert_eq!(new_version, "1.0.2");
    assert!(!osv_checked);
    assert!(osv_skipped.is_empty());
    let report = osv_risk_tradeoff.as_ref().expect("trade-off report");
    assert_eq!(report.fixed.len(), 1);
    assert_eq!(report.introduced.len(), 1);
    assert!(
        matches!(
            &warnings[..],
            [OrchestratorError::OsvWarning { message, .. }]
                if message == "OSV check failed for 1.0.1: OSV returned status 503 Service Unavailable"
        ),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn locked_baseline_lookup_failure_warns_once_and_keeps_every_lower_candidate_out() {
    // lock の基準版を照会できなければ、それより古い候補はどれも安全と確かめられない。
    // 照会の失敗は 1 回の判定で 1 回だけ警告する。
    let checker = OsvChecker::mock(&[
        ("1.0.3", Err("OSV request failed: timed out".into())),
        ("1.0.0", Ok(OsvCheck::Safe)),
    ]);
    let (result, warnings) = run_with_warnings(
        &checker,
        Some("1.0.3"),
        vec![
            version("1.0.0", 40),
            version("1.0.1", 20),
            version("1.0.2", 10),
        ],
    )
    .await;
    assert_eq!(
        blocked(&result).skipped_versions,
        [
            "1.0.2 (below vulnerable or unconfirmed locked baseline 1.0.3)",
            "1.0.1 (below vulnerable or unconfirmed locked baseline 1.0.3)",
        ]
    );
    assert!(
        matches!(
            &warnings[..],
            [OrchestratorError::OsvWarning { message, .. }]
                if message == "locked baseline OSV check failed: OSV request failed: timed out"
        ),
        "{warnings:?}"
    );
}

/// `exclude_or_finish` を 1 回呼び、その結果と、残った候補・積んだ警告を返す。
fn exclude_or_finish_once(
    cause: OsvExclusion,
    target: &str,
    fallbacks: &mut OsvFallbacks,
) -> (
    ControlFlow<Result<UpdateResult, String>>,
    Vec<String>,
    Vec<OrchestratorError>,
) {
    let checker = OsvChecker::mock(&[]);
    let mut warnings = Vec::new();
    let mut allowed = vec![version("1.0.0", 40), version("1.0.1", 20)];
    let mut context = OsvJudgeContext {
        checker: &checker,
        baseline: None,
        ecosystem: "crates.io",
        bar: None,
        warnings: &mut warnings,
    };
    let flow =
        context.exclude_or_finish(&dependency(), &mut allowed, target, cause, fallbacks, false);
    let left = allowed.into_iter().map(|info| info.version).collect();
    (flow, left, warnings)
}

const EXCLUSION_CAUSES: [OsvExclusion; 3] = [
    OsvExclusion::BelowLockedBaseline,
    OsvExclusion::Tradeoff,
    OsvExclusion::Rejected,
];

#[test]
fn excluding_a_listed_candidate_moves_on_to_the_next_one() {
    for cause in EXCLUSION_CAUSES {
        let (flow, left, warnings) =
            exclude_or_finish_once(cause, "1.0.1", &mut OsvFallbacks::default());
        assert!(matches!(flow, ControlFlow::Continue(())), "{cause:?}");
        assert_eq!(left, ["1.0.0"], "{cause:?}");
        assert!(warnings.is_empty(), "{cause:?}: {warnings:?}");
    }
}

#[test]
fn a_candidate_that_cannot_be_excluded_stops_with_the_cause_specific_error() {
    // 比較の都合で候補を外せないと、同じ候補を選び続けてしまう。理由ごとの文言で判定を終える。
    for (cause, error, extra_warnings) in [
        (
            OsvExclusion::BelowLockedBaseline,
            "could not exclude candidate 9.9.9 below locked baseline",
            &[][..],
        ),
        (
            OsvExclusion::Tradeoff,
            "could not exclude 9.9.9 while looking for an advisory-free candidate",
            &[][..],
        ),
        (
            OsvExclusion::Rejected,
            "could not exclude OSV-rejected candidate 9.9.9",
            &["could not exclude 9.9.9 from candidates, stopping OSV check"][..],
        ),
    ] {
        let (flow, left, warnings) =
            exclude_or_finish_once(cause, "9.9.9", &mut OsvFallbacks::default());
        assert!(
            matches!(&flow, ControlFlow::Break(Err(message)) if message == error),
            "{cause:?}: {flow:?}"
        );
        assert_eq!(left, ["1.0.0", "1.0.1"], "{cause:?}");
        let messages: Vec<_> = warnings
            .iter()
            .map(|warning| match warning {
                OrchestratorError::OsvWarning { message, .. } => message.as_str(),
                other => panic!("unexpected warning {other:?}"),
            })
            .collect();
        assert_eq!(messages, extra_warnings, "{cause:?}");
    }
}

#[test]
fn a_candidate_that_cannot_be_excluded_falls_back_to_the_held_candidate() {
    let mut fallbacks = OsvFallbacks::default();
    fallbacks.chain.push("1.0.2 (TEST-ADVISORY)".into());
    fallbacks.hold(
        UpdateJudge::with_time(UpdateFilter::new(), now())
            .judge(&dependency(), &[version("1.0.0", 40), version("1.0.1", 20)]),
        crate::osv::RiskTradeoff {
            baseline_versions: vec!["1.0.0".into()],
            candidate_versions: vec!["1.0.1".into()],
            fixed: Vec::new(),
            introduced: Vec::new(),
            retained: Vec::new(),
            retained_versions: Vec::new(),
        },
    );
    let (flow, _, warnings) =
        exclude_or_finish_once(OsvExclusion::Rejected, "9.9.9", &mut fallbacks);
    let ControlFlow::Break(Ok(UpdateResult::Update {
        new_version,
        osv_skipped,
        osv_risk_tradeoff,
        ..
    })) = &flow
    else {
        panic!("expected the held update, got {flow:?}");
    };
    assert_eq!(new_version, "1.0.1");
    assert_eq!(osv_skipped, &["1.0.2 (TEST-ADVISORY)"]);
    assert!(osv_risk_tradeoff.is_some());
    // 保留した候補を採用しても、候補を外せなかったことの警告は残す。
    assert!(
        matches!(
            &warnings[..],
            [OrchestratorError::OsvWarning { message, .. }]
                if message == "could not exclude 9.9.9 from candidates, stopping OSV check"
        ),
        "{warnings:?}"
    );
}
