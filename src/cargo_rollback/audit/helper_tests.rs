use super::*;

#[test]
fn slow_updates_extend_only_the_bounded_rollback_window() {
    let mut state = AuditState::new(LOCK_AGE_AUDIT_BUDGET);
    state.frozen_clock = true;
    for _ in 0..18 {
        state.credit_update_time(Duration::from_secs(19));
    }
    assert_eq!(state.remaining(), Duration::from_secs(180 + 18 * 19));
    state.credit_update_time(Duration::from_secs(119));
    assert_eq!(state.remaining(), Duration::from_secs(180 + 18 * 19 + 30));
    for _ in 0..50 {
        state.credit_update_time(Duration::from_secs(20));
    }
    assert_eq!(state.remaining(), MAX_ROLLBACK_BUDGET);
    assert_eq!(state.deadline, state.started + MAX_ROLLBACK_BUDGET);
}

/// 仮想時計は実時間を数えず、オフセットだけを経過時間にする。短い予算のテストは
/// これを使い、cargo の起動が遅い (負荷の高い) 環境でも同じ分岐を通る (#86)
#[test]
fn frozen_clock_counts_only_the_offset() {
    let mut state = AuditState::new(Duration::from_secs(19));
    state.frozen_clock = true;
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(state.elapsed(), Duration::ZERO);
    let offset = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1_500));
    state.elapsed_offset = Some(offset.clone());
    assert_eq!(state.elapsed(), Duration::from_millis(1_500));
    offset.store(20_000, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(state.elapsed(), Duration::from_secs(20));
    // 実時計の監査は、従来どおり実時間にオフセットを足す
    state.frozen_clock = false;
    assert!(state.elapsed() >= Duration::from_millis(20_030));
}

mod retry_regressions {
    use super::*;
    use crate::test_support::fake_crates_io::FakeCratesIo;
    use crate::test_support::local_registry::{LocalRegistry, TestProject};
    use chrono::TimeZone;

    fn fixture(
        pin: bool,
    ) -> (
        LocalRegistry,
        TestProject,
        RegistryLockEntries,
        FakeCratesIo,
        CargoCommand,
    ) {
        fixture_with_middle(pin, false)
    }

    fn fixture_with_middle(
        pin: bool,
        middle: bool,
    ) -> (
        LocalRegistry,
        TestProject,
        RegistryLockEntries,
        FakeCratesIo,
        CargoCommand,
    ) {
        let registry = LocalRegistry::new();
        registry
            .publish("a-dep", "1.1.0", &[])
            .publish("a-dep", "1.2.0", &[]);
        registry
            .publish("middle", "1.1.0", &[("a-dep", "^1.1"), ("old-only", "1")])
            .publish("middle", "1.2.0", &[("a-dep", "^1.2"), ("new-only", "1")])
            .publish("old-only", "1.0.0", &[])
            .publish("new-only", "1.0.0", &[]);
        registry
            .publish(
                "z-top",
                "1.1.0",
                if middle {
                    &[("middle", "=1.1.0")]
                } else {
                    &[("a-dep", "^1.1")]
                },
            )
            .publish(
                "z-top",
                "1.2.0",
                if middle {
                    &[("middle", "=1.2.0")]
                } else {
                    &[("a-dep", "^1.2")]
                },
            );
        registry
            .publish("s-solo", "1.0.0", &[])
            .publish("s-solo", "1.1.0", &[]);
        registry.publish("y-pin", "1.0.0", &[("a-dep", "^1.2")]);
        let manifest = |old: bool| {
            format!(
                "[package]\nname = 'example'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nz-top = '{}'\ns-solo = '{}'\n{}",
                if old { "=1.1.0" } else { "1" },
                if old { "=1.0.0" } else { "1" },
                if !old && pin { "y-pin = '1'\n" } else { "" }
            )
        };
        let project = TestProject::new(&registry, &manifest(true));
        project.cargo_ok(&["generate-lockfile"]);
        project.cargo_ok(&["update", "-p", "a-dep", "--precise", "1.1.0"]);
        let baseline = parse_registry_entries(&project.read("Cargo.lock"));
        project.write("Cargo.toml", &manifest(false));
        project.cargo_ok(&["update"]);
        let old = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let young = chrono::Utc.with_ymd_and_hms(2026, 1, 29, 0, 0, 0).unwrap();
        let dates = FakeCratesIo::new()
            .release("a-dep", "1.1.0", old)
            .release("a-dep", "1.2.0", young)
            .release("z-top", "1.1.0", old)
            .release("z-top", "1.2.0", young)
            .release("s-solo", "1.0.0", old)
            .release("s-solo", "1.1.0", young)
            .release("y-pin", "1.0.0", old)
            .release("middle", "1.1.0", old)
            .release("middle", "1.2.0", old)
            .release("old-only", "1.0.0", old)
            .release("new-only", "1.0.0", old);
        let mut cargo = CargoCommand::new().program(TestProject::cargo_program());
        for (key, value) in project.cargo_envs() {
            cargo = cargo.env(key, value);
        }
        (registry, project, baseline, dates, cargo)
    }

    fn cutoff() -> chrono::DateTime<chrono::Utc> {
        chrono::Utc.with_ymd_and_hms(2026, 1, 15, 0, 0, 0).unwrap()
    }

    struct AdvancingAgeBudget {
        inner: FakeCratesIo,
        epoch: Instant,
        offset: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    #[async_trait::async_trait]
    impl RegistryAdapter for AdvancingAgeBudget {
        fn language(&self) -> Language {
            Language::Rust
        }
        fn registry_name(&self) -> &'static str {
            "fake-crates-io"
        }
        async fn fetch_versions(
            &self,
            package: &str,
        ) -> Result<Vec<VersionInfo>, crate::error::RegistryError> {
            if package == "c-next" {
                let shift = Duration::from_secs(41).saturating_sub(self.epoch.elapsed());
                self.offset.store(
                    u64::try_from(shift.as_millis()).unwrap(),
                    std::sync::atomic::Ordering::SeqCst,
                );
            }
            self.inner.fetch_versions(package).await
        }
    }

    #[tokio::test]
    async fn review_normal_pass_hands_reserved_candidates_to_single_retries() {
        let registry = LocalRegistry::new();
        registry
            .publish("a-middle", "1.1.0", &[])
            .publish("a-middle", "1.2.0", &[("support", "=1.1.0")])
            .publish("a-middle", "1.3.0", &[]);
        registry
            .publish("b-top", "1.1.0", &[])
            .publish("b-top", "1.2.0", &[("support", "=1.2.0")]);
        registry
            .publish("support", "1.1.0", &[])
            .publish("support", "1.2.0", &[]);
        registry
            .publish("c-next", "1.0.0", &[])
            .publish("c-next", "1.1.0", &[]);
        let project = TestProject::new(
            &registry,
            "[package]\nname='example'\nversion='0.1.0'\nedition='2024'\n[dependencies]\na-middle='=1.1.0'\nb-top='=1.1.0'\nc-next='=1.0.0'\n",
        );
        project.cargo_ok(&["generate-lockfile"]);
        let baseline = parse_registry_entries(&project.read("Cargo.lock"));
        project.write("Cargo.toml", "[package]\nname='example'\nversion='0.1.0'\nedition='2024'\n[dependencies]\na-middle='1'\nb-top='1'\nc-next='1'\n");
        project.cargo_ok(&["update"]);
        let old = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let young = chrono::Utc.with_ymd_and_hms(2026, 1, 29, 0, 0, 0).unwrap();
        let dates = FakeCratesIo::new()
            .release("a-middle", "1.1.0", old)
            .release("a-middle", "1.2.0", old)
            .release("a-middle", "1.3.0", young)
            .release("b-top", "1.1.0", old)
            .release("b-top", "1.2.0", young)
            .release("support", "1.1.0", old)
            .release("support", "1.2.0", old)
            .release("c-next", "1.0.0", old)
            .release("c-next", "1.1.0", young);
        let mut cargo = CargoCommand::new().program(TestProject::cargo_program());
        for (key, value) in project.cargo_envs() {
            cargo = cargo.env(key, value);
        }
        let offset = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let dates = AdvancingAgeBudget {
            inner: dates,
            epoch: Instant::now(),
            offset: offset.clone(),
        };
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(60),
        };
        let versions = VersionFetcher::new(4, 1);
        let mut auditor = LockAgeAuditor::new(&input, &versions, false);
        auditor.elapsed_offset = Some(offset);
        let result = auditor.run(None).await;
        assert_eq!(project.locked_versions("a-middle"), ["1.2.0"], "{result:?}");
        assert_eq!(project.locked_versions("b-top"), ["1.1.0"]);
        assert_eq!(project.locked_versions("c-next"), ["1.0.0"]);
        assert!(!result.has_unresolved(), "{result:?}");
        assert!(result.problems.is_empty(), "{result:?}");
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn review_new_dependency_edges_allow_restoring_automatic_moves() {
        new_edge_case(false).await;
    }

    #[tokio::test]
    async fn review_new_edge_source_dependency_closures_are_restored() {
        new_edge_case(true).await;
    }

    #[tokio::test]
    async fn review_same_version_feature_changes_return_to_install_time_dependencies() {
        use crate::test_support::local_registry::IndexDep;
        let registry = LocalRegistry::new();
        registry
            .publish("old-only", "1.0.0", &[])
            .publish("new-only", "1.0.0", &[])
            .publish("unresolved", "1.0.0", &[]);
        let mut old_dep = IndexDep::normal("old-only", "1");
        old_dep.optional = true;
        let mut new_dep = IndexDep::normal("new-only", "1");
        new_dep.optional = true;
        registry.publish_with("middle", "1.0.0", &[old_dep, new_dep]);
        // 共有のレジストリ構築器を変えず、ダウンロード可能なcrate本体も要求せずに、
        // このfixtureのインデックスへ feature の定義を追加する。
        let index_path = registry.path().join("index/mi/dd/middle");
        let mut entry: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&index_path).unwrap()).unwrap();
        entry["features"] = serde_json::json!({"old": ["old-only"], "new": ["new-only"]});
        std::fs::write(index_path, format!("{entry}\n")).unwrap();
        let mut old_middle = IndexDep::normal("middle", "=1.0.0");
        old_middle.features = vec!["old".into()];
        let mut new_middle = IndexDep::normal("middle", "=1.0.0");
        new_middle.features = vec!["new".into()];
        registry
            .publish("b-top", "1.0.0", &[])
            .publish_with(
                "b-top",
                "1.1.0",
                &[old_middle, IndexDep::normal("unresolved", "1")],
            )
            .publish_with("b-top", "1.2.0", &[new_middle]);
        let project = TestProject::new(
            &registry,
            "[package]\nname='example'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nb-top='=1.0.0'\n",
        );
        project.cargo_ok(&["generate-lockfile"]);
        let baseline = parse_registry_entries(&project.read("Cargo.lock"));
        project.write("Cargo.toml", "[package]\nname='example'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nb-top='1'\nunresolved='1'\n");
        project.cargo_ok(&["update"]);
        assert_eq!(project.locked_versions("middle"), ["1.0.0"]);
        assert_eq!(project.locked_versions("new-only"), ["1.0.0"]);
        assert!(project.locked_versions("old-only").is_empty());
        let old = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let young = chrono::Utc.with_ymd_and_hms(2026, 1, 29, 0, 0, 0).unwrap();
        let dates = FakeCratesIo::new()
            .release("b-top", "1.0.0", old)
            .release("b-top", "1.1.0", old)
            .release("b-top", "1.2.0", young)
            .release("middle", "1.0.0", old)
            .release("old-only", "1.0.0", old)
            .release("new-only", "1.0.0", old)
            .release("unresolved", "1.0.0", young);
        let mut cargo = CargoCommand::new().program(TestProject::cargo_program());
        for (key, value) in project.cargo_envs() {
            cargo = cargo.env(key, value);
        }
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: LOCK_AGE_AUDIT_BUDGET,
        };
        let versions = VersionFetcher::new(4, 1);
        let result = LockAgeAuditor::new(&input, &versions, false)
            .run(None)
            .await;
        assert!(result.problems.is_empty(), "{result:?}");
        assert_eq!(project.locked_versions("b-top"), ["1.2.0"], "{result:?}");
        assert_eq!(project.locked_versions("middle"), ["1.0.0"]);
        assert_eq!(project.locked_versions("new-only"), ["1.0.0"]);
        assert!(project.locked_versions("old-only").is_empty());
        assert!(result.has_unresolved());
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn exhausted_singles_resolve_the_whole_age_combination_and_keep_the_direct_update() {
        let registry = LocalRegistry::new();
        registry
            .publish("shared", "1.0.0", &[])
            .publish("b-head", "1.0.0", &[("shared", "=1.0.0")])
            .publish("c-head", "1.0.0", &[("shared", "=1.0.0")])
            .publish("a-solo", "1.0.0", &[])
            .publish("safe-direct", "1.0.0", &[("b-head", "1"), ("c-head", "1")]);
        let manifest = |version: &str| {
            format!(
                "[package]\nname='example'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nsafe-direct='={version}'\na-solo='1'\n"
            )
        };
        let project = TestProject::new(&registry, &manifest("1.0.0"));
        project.cargo_ok(&["generate-lockfile"]);
        let baseline = parse_registry_entries(&project.read("Cargo.lock"));
        registry
            .publish("shared", "1.1.0", &[])
            .publish("b-head", "1.1.0", &[("shared", "=1.1.0")])
            .publish("c-head", "1.1.0", &[("shared", "=1.1.0")])
            .publish("a-solo", "1.1.0", &[])
            .publish("safe-direct", "1.1.0", &[("b-head", "1"), ("c-head", "1")]);
        project.write("Cargo.toml", &manifest("1.1.0"));
        project.cargo_ok(&["update"]);
        let old = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let young = chrono::Utc.with_ymd_and_hms(2026, 1, 29, 0, 0, 0).unwrap();
        let mut dates = FakeCratesIo::new();
        for name in ["shared", "b-head", "c-head", "a-solo", "safe-direct"] {
            dates = dates.release(name, "1.0.0", old).release(
                name,
                "1.1.0",
                if name == "safe-direct" { old } else { young },
            );
        }
        let cargo = project.cargo_envs().into_iter().fold(
            CargoCommand::new().program(TestProject::cargo_program()),
            |cargo, (key, value)| cargo.env(key, value),
        );
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(19),
        };
        let versions = VersionFetcher::new(4, 1);
        let mut receipt = None;
        let result = LockAgeAuditor::new(&input, &versions, false)
            .with_frozen_clock()
            .run_tracked(None, &mut receipt)
            .await;
        assert!(!result.has_unresolved(), "{result:?}");
        assert!(result.problems.is_empty(), "{result:?}");
        assert!(receipt.is_some(), "{result:?}");
        assert_eq!(project.locked_versions("safe-direct"), ["1.1.0"]);
        for name in ["shared", "b-head", "c-head", "a-solo"] {
            assert_eq!(
                project.locked_versions(name),
                ["1.0.0"],
                "{name}: {result:?}"
            );
        }
        assert_eq!(project.read("Cargo.toml"), manifest("1.1.0"));
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }
    #[tokio::test]
    async fn the_last_combination_does_not_overwrite_prior_external_changes() {
        let (_registry, project, baseline, dates, cargo) = fixture(false);
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(19),
        };
        let versions = VersionFetcher::new(4, 1);
        let auditor = LockAgeAuditor::new(&input, &versions, false);
        let mut state = AuditState::new(input.budget);
        state.installed_lock = project.read("Cargo.lock");
        state.changes.observe(&state.installed_lock);
        // 監査コマンドの間に、利用者が独立したパッケージを変更した。
        project.cargo_ok(&["update", "-p", "s-solo", "--precise", "1.0.0"]);
        let external = project.read("Cargo.lock");
        auditor.recover_partial(&mut state, None).await;
        assert_eq!(project.read("Cargo.lock"), external);
        assert_eq!(project.locked_versions("z-top"), ["1.2.0"]);
        assert!(
            !state
                .changes
                .allows_snapshot_restore(Some(external.as_bytes()))
        );
        assert!(state.problems.is_empty(), "{:?}", state.problems);
    }

    async fn new_edge_case(with_support: bool) {
        let registry = LocalRegistry::new();
        registry
            .publish("a-middle", "1.1.0", &[])
            .publish(
                "a-middle",
                "1.2.0",
                if with_support {
                    &[("support", "=1.1.0")]
                } else {
                    &[]
                },
            )
            .publish(
                "a-middle",
                "1.3.0",
                if with_support {
                    &[("support", "=1.2.0")]
                } else {
                    &[]
                },
            );
        registry
            .publish("support", "1.1.0", &[])
            .publish("support", "1.2.0", &[]);
        registry
            .publish("b-top", "1.0.0", &[])
            .publish(
                "b-top",
                "1.1.0",
                &[("a-middle", "=1.1.0"), ("unresolved", "1")],
            )
            .publish("b-top", "1.2.0", &[]);
        registry.publish("unresolved", "1.0.0", &[]);
        let project = TestProject::new(
            &registry,
            "[package]\nname='example'\nversion='0.1.0'\nedition='2024'\n[dependencies]\na-middle='=1.1.0'\nb-top='=1.0.0'\n",
        );
        project.cargo_ok(&["generate-lockfile"]);
        let baseline = parse_registry_entries(&project.read("Cargo.lock"));
        project.write("Cargo.toml", "[package]\nname='example'\nversion='0.1.0'\nedition='2024'\n[dependencies]\na-middle='1'\nb-top='1'\nunresolved='1'\n");
        project.cargo_ok(&["update"]);
        let old = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let young = chrono::Utc.with_ymd_and_hms(2026, 1, 29, 0, 0, 0).unwrap();
        let dates = FakeCratesIo::new()
            .release("a-middle", "1.1.0", old)
            .release("a-middle", "1.2.0", old)
            .release("a-middle", "1.3.0", young)
            .release("b-top", "1.0.0", old)
            .release("b-top", "1.1.0", old)
            .release("b-top", "1.2.0", young)
            .release("support", "1.1.0", old)
            .release("support", "1.2.0", old)
            .release("unresolved", "1.0.0", young);
        let mut cargo = CargoCommand::new().program(TestProject::cargo_program());
        for (key, value) in project.cargo_envs() {
            cargo = cargo.env(key, value);
        }
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: LOCK_AGE_AUDIT_BUDGET,
        };
        let versions = VersionFetcher::new(4, 1);
        let result = LockAgeAuditor::new(&input, &versions, false)
            .run(None)
            .await;
        assert!(result.problems.is_empty(), "{result:?}");
        assert_eq!(project.locked_versions("a-middle"), ["1.3.0"], "{result:?}");
        assert_eq!(project.locked_versions("b-top"), ["1.2.0"]);
        if with_support {
            assert_eq!(project.locked_versions("support"), ["1.2.0"]);
        }
        assert!(result.has_unresolved());
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn review_automatic_dependency_changes_return_to_the_install_time_combination() {
        let (_registry, project, baseline, dates, cargo) = fixture_with_middle(true, true);
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(19),
        };
        let versions = VersionFetcher::new(4, 1);
        let result = LockAgeAuditor::new(&input, &versions, false)
            .with_frozen_clock()
            .run(None)
            .await;
        assert_eq!(project.locked_versions("z-top"), ["1.2.0"], "{result:?}");
        assert_eq!(project.locked_versions("middle"), ["1.2.0"]);
        assert_eq!(project.locked_versions("new-only"), ["1.0.0"]);
        assert!(project.locked_versions("old-only").is_empty());
        assert_eq!(project.locked_versions("s-solo"), ["1.0.0"]);
        assert!(result.has_unresolved());
        assert!(result.problems.is_empty(), "{result:?}");
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn review_external_changes_to_automatic_dependencies_are_preserved() {
        let (registry, project, baseline, dates, cargo) = fixture_with_middle(true, true);
        registry.publish("old-only", "1.1.0", &[]);
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(19),
        };
        let versions = VersionFetcher::new(4, 1);
        let auditor = LockAgeAuditor::new(&input, &versions, false);
        let mut state = AuditState::new(input.budget);
        state.frozen_clock = true;
        state.installed_lock = project.read("Cargo.lock");
        auditor.run_pass(&mut state, 0, false, None).await.unwrap();
        assert_eq!(project.locked_versions("middle"), ["1.1.0"]);
        project.cargo_ok(&["update", "-p", "old-only@1.1.0", "--precise", "1.0.0"]);
        auditor.restore_mixed(&mut state).await;
        assert_eq!(project.locked_versions("old-only"), ["1.0.0"]);
        assert_eq!(project.locked_versions("z-top"), ["1.1.0"]);
        assert_eq!(project.locked_versions("s-solo"), ["1.0.0"]);
        // 監査したコマンド間に更新された middle の辺も外部変更であり、
        // middle は最初に到達する必須の依存先になる。
        assert!(
            state
                .problems
                .iter()
                .any(|problem| problem.contains("external change") && problem.contains("middle")),
            "{:?}",
            state.problems
        );
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn review_joint_resolution_receipts_track_automatic_additions_and_removals() {
        let (_registry, project, baseline, dates, cargo) = fixture_with_middle(true, true);
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: LOCK_AGE_AUDIT_BUDGET,
        };
        let versions = VersionFetcher::new(4, 1);
        let auditor = LockAgeAuditor::new(&input, &versions, false);
        let mut state = AuditState::new(input.budget);
        state.installed_lock = project.read("Cargo.lock");
        state.changes.observe(&state.installed_lock);
        auditor
            .rollback_one(
                RollbackCandidate {
                    name: "s-solo".into(),
                    current: "1.1.0".into(),
                    target: "1.0.0".into(),
                    minimum: None,
                },
                &mut state,
                &mut AuditPass::default(),
                None,
            )
            .await
            .unwrap();
        let mut pass = AuditPass {
            together: ["z-top", "middle"]
                .into_iter()
                .map(|name| RollbackCandidate {
                    name: name.into(),
                    current: "1.2.0".into(),
                    target: "1.1.0".into(),
                    minimum: None,
                })
                .collect(),
            ..Default::default()
        };
        auditor
            .resolve_conflicts(&mut state, &mut pass, None)
            .await
            .unwrap();
        assert_eq!(project.locked_versions("middle"), ["1.1.0"]);
        assert_eq!(project.locked_versions("old-only"), ["1.0.0"]);
        assert!(project.locked_versions("new-only").is_empty());
        auditor.restore_mixed(&mut state).await;
        assert!(state.problems.is_empty(), "{:?}", state.problems);
        assert_eq!(project.locked_versions("z-top"), ["1.2.0"]);
        assert_eq!(project.locked_versions("middle"), ["1.2.0"]);
        assert!(project.locked_versions("old-only").is_empty());
        assert_eq!(project.locked_versions("new-only"), ["1.0.0"]);
        assert_eq!(project.locked_versions("s-solo"), ["1.0.0"]);
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn review_pending_retries_prioritize_every_candidate_over_the_together_reserve() {
        let (registry, project, baseline, dates, cargo) = fixture(false);
        registry
            .publish("a-block", "1.1.0", &[])
            .publish("a-block", "1.2.0", &[]);
        let manifest = format!("{}a-block = '=1.2.0'\n", project.read("Cargo.toml"));
        project.write("Cargo.toml", &manifest);
        project.cargo_ok(&["update", "--workspace"]);
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(19),
        };
        let versions = VersionFetcher::new(4, 1);
        let auditor = LockAgeAuditor::new(&input, &versions, false);
        let mut state = AuditState::new(input.budget);
        state.frozen_clock = true;
        let blocked = RollbackCandidate {
            name: "a-block".into(),
            current: "1.2.0".into(),
            target: "1.1.0".into(),
            minimum: None,
        };
        let child = RollbackCandidate {
            name: "a-dep".into(),
            current: "1.2.0".into(),
            target: "1.1.0".into(),
            minimum: None,
        };
        for candidate in [&blocked, &child] {
            auditor
                .rollback_one(
                    candidate.clone(),
                    &mut state,
                    &mut AuditPass::default(),
                    None,
                )
                .await
                .unwrap();
        }
        assert_eq!(state.alone_failures.len(), 2);
        project.cargo_ok(&["update", "-p", "z-top@1.2.0", "--precise", "1.1.0"]);
        state.started = Instant::now();
        state.deadline = state.started + input.budget;
        let mut pass = AuditPass {
            together: vec![blocked, child],
            ..Default::default()
        };
        auditor
            .retry_pending(&mut state, &mut pass, None)
            .await
            .unwrap();
        assert_eq!(project.locked_versions("a-dep"), ["1.1.0"]);
        assert_eq!(project.locked_versions("a-block"), ["1.2.0"]);
        assert!(!pass.budget_exhausted);
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn review_lock_changes_after_planning_abort_restoration_without_writing() {
        use crate::cargo_rollback::batch::{RestorationScope, RestoreCandidate, restore_installed};
        let (_registry, project, _baseline, _dates, cargo) = fixture_with_middle(true, true);
        let expected = project.read("Cargo.lock");
        project.cargo_ok(&["update", "-p", "s-solo@1.1.0", "--precise", "1.0.0"]);
        let external = project.read("Cargo.lock");
        let members = [RestoreCandidate {
            name: "z-top".into(),
            current: Some("1.2.0".into()),
            installed: "1.2.0".into(),
            required: true,
        }];
        let scope = RestorationScope {
            members: &members,
            discarded: &[],
            installed: &expected,
            expected_lock: &expected,
        };
        let error = restore_installed(
            project.path(),
            scope,
            &cargo,
            Instant::now() + Duration::from_secs(60),
            CARGO_UPDATE_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(error.contains("changed after planning"), "{error}");
        assert_eq!(project.read("Cargo.lock"), external);
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn review_successful_joint_receipts_match_the_committed_lock() {
        let (_registry, project, _baseline, _dates, cargo) = fixture_with_middle(true, true);
        let before = project.read("Cargo.lock");
        let candidates: Vec<_> = ["z-top", "middle"]
            .into_iter()
            .map(|name| RollbackCandidate {
                name: name.into(),
                current: "1.2.0".into(),
                target: "1.1.0".into(),
                minimum: None,
            })
            .collect();
        let (report, changes) = resolve_together_tracked(
            project.path(),
            &candidates,
            &cargo,
            Instant::now() + Duration::from_secs(60),
            CARGO_UPDATE_TIMEOUT,
        )
        .await;
        assert!(report.problems.is_empty(), "{report:?}");
        assert!(
            report
                .outcomes
                .iter()
                .all(|(_, outcome)| matches!(outcome, TogetherOutcome::Resolved(_))),
            "{report:?}"
        );
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].before, before);
        assert_eq!(changes[0].after, project.read("Cargo.lock"));
        assert_ne!(changes[0].before, changes[0].after);
        assert_eq!(
            changes[0].selected,
            candidates
                .iter()
                .map(|candidate| (candidate.name.clone(), candidate.current.clone()))
                .collect::<Vec<_>>()
        );
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn dependency_order_works_without_a_together_budget() {
        let (_registry, project, baseline, dates, cargo) = fixture(false);
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(19),
        };
        let versions = VersionFetcher::new(4, 1);
        let result = LockAgeAuditor::new(&input, &versions, false)
            .with_frozen_clock()
            .run(None)
            .await;
        assert_eq!(project.locked_versions("a-dep"), ["1.1.0"], "{result:?}");
        assert_eq!(project.locked_versions("z-top"), ["1.1.0"], "{result:?}");
        assert!(!result.has_unresolved(), "{result:?}");
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn independent_series_roll_back_through_an_unselected_intermediate() {
        let registry = LocalRegistry::new();
        for version in ["1.1.0", "1.2.0", "2.1.0", "2.2.0"] {
            registry.publish("a-dep", version, &[]);
        }
        registry
            .publish("middle", "1.1.0", &[("a-dep", "^1.1")])
            .publish("middle", "1.2.0", &[("a-dep", "^1.2")]);
        registry
            .publish("z-top", "1.1.0", &[("middle", "=1.1.0")])
            .publish("z-top", "1.2.0", &[("middle", "=1.2.0")])
            .publish("z-top", "2.1.0", &[("a-dep", "^2.1")])
            .publish("z-top", "2.2.0", &[("a-dep", "^2.2")]);
        let manifest = |old: bool| {
            format!(
                "[package]\nname = 'example'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nfirst = {{ package = 'z-top', version = '{}' }}\nsecond = {{ package = 'z-top', version = '{}' }}\n",
                if old { "=1.1.0" } else { "1" },
                if old { "=2.1.0" } else { "2" }
            )
        };
        let project = TestProject::new(&registry, &manifest(true));
        project.cargo_ok(&["generate-lockfile"]);
        project.cargo_ok(&["update", "-p", "a-dep@1.2.0", "--precise", "1.1.0"]);
        project.cargo_ok(&["update", "-p", "a-dep@2.2.0", "--precise", "2.1.0"]);
        let baseline = parse_registry_entries(&project.read("Cargo.lock"));
        project.write("Cargo.toml", &manifest(false));
        project.cargo_ok(&["update"]);
        let old = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let young = chrono::Utc.with_ymd_and_hms(2026, 1, 29, 0, 0, 0).unwrap();
        let mut dates = FakeCratesIo::new();
        for name in ["a-dep", "z-top"] {
            for version in ["1.1.0", "2.1.0"] {
                dates = dates.release(name, version, old);
            }
            for version in ["1.2.0", "2.2.0"] {
                dates = dates.release(name, version, young);
            }
        }
        dates = dates
            .release("middle", "1.1.0", old)
            .release("middle", "1.2.0", old);
        let mut cargo = CargoCommand::new().program(TestProject::cargo_program());
        for (key, value) in project.cargo_envs() {
            cargo = cargo.env(key, value);
        }
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(19),
        };
        let versions = VersionFetcher::new(4, 1);
        let result = LockAgeAuditor::new(&input, &versions, false)
            .with_frozen_clock()
            .run(None)
            .await;
        assert_eq!(
            project.locked_versions("a-dep"),
            ["1.1.0", "2.1.0"],
            "{result:?}"
        );
        assert_eq!(
            project.locked_versions("z-top"),
            ["1.1.0", "2.1.0"],
            "{result:?}"
        );
        assert!(!result.has_unresolved(), "{result:?}");
        // 同名の複数の lock 版は、メタデータ取得を1回にまとめる。
        assert_eq!(dates.fetch_count(), 3);
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn unresolved_related_rollbacks_return_to_installed_versions() {
        for budget in [Duration::from_secs(19), LOCK_AGE_AUDIT_BUDGET] {
            let (_registry, project, baseline, dates, cargo) = fixture(true);
            let input = LockAgeAudit {
                project_dir: project.path(),
                cutoff: cutoff(),
                exemptions: &Default::default(),
                baseline: &baseline,
                preferred: &PreferredVersions::new(),
                adapter: &dates,
                cargo: &cargo,
                budget,
            };
            let versions = VersionFetcher::new(4, 1);
            let result = LockAgeAuditor::new(&input, &versions, false)
                .with_frozen_clock()
                .run(None)
                .await;
            assert_eq!(project.locked_versions("z-top"), ["1.2.0"], "{result:?}");
            assert_eq!(project.locked_versions("a-dep"), ["1.2.0"]);
            assert_eq!(project.locked_versions("s-solo"), ["1.0.0"]);
            assert!(result.has_unresolved());
            assert!(result.problems.is_empty(), "{result:?}");
            assert!(
                result
                    .adjustments
                    .iter()
                    .any(|adjustment| adjustment.name == "z-top"
                        && matches!(adjustment.status, LockAgeStatus::Reverted(_)))
            );
            project.cargo_ok(&["update", "--workspace", "--locked"]);
        }
    }

    /// Issue #54: lock にcrateの2系列（Tauri アプリの `toml`）があると、片方の
    /// 差し戻しに伴って依存元（`cargo_toml`）の版付き参照が書き換わる。
    /// この依存元を外部変更として記録したため、選択的復元が止まり、
    /// 独立した差し戻しを含め lock 全体が、
    /// install 時点のスナップショットへ戻っていた。
    #[tokio::test]
    async fn rewritten_references_of_dependents_do_not_stop_selective_restoration() {
        let registry = LocalRegistry::new();
        for version in ["0.8.0", "0.9.0", "0.9.1"] {
            registry.publish("d-dup", version, &[]);
        }
        registry
            .publish("legacy", "1.0.0", &[("d-dup", "^0.8")])
            .publish("reader", "1.0.0", &[("d-dup", "^0.9")]);
        registry
            .publish("a-dep", "1.1.0", &[])
            .publish("a-dep", "1.2.0", &[]);
        registry
            .publish("z-top", "1.1.0", &[("reader", "^1"), ("a-dep", "^1.1")])
            .publish("z-top", "1.2.0", &[("reader", "^1"), ("a-dep", "^1.2")]);
        registry.publish("y-pin", "1.0.0", &[("a-dep", "^1.2")]);
        registry
            .publish("s-solo", "1.0.0", &[])
            .publish("s-solo", "1.1.0", &[]);
        let manifest = |old: bool| {
            format!(
                "[package]\nname = 'example'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nlegacy = '1'\nz-top = '{}'\ns-solo = '{}'\n{}",
                if old { "=1.1.0" } else { "1" },
                if old { "=1.0.0" } else { "1" },
                if old { "" } else { "y-pin = '1'\n" }
            )
        };
        let project = TestProject::new(&registry, &manifest(true));
        project.cargo_ok(&["generate-lockfile"]);
        project.cargo_ok(&["update", "-p", "a-dep", "--precise", "1.1.0"]);
        project.cargo_ok(&["update", "-p", "d-dup@0.9.1", "--precise", "0.9.0"]);
        let baseline = parse_registry_entries(&project.read("Cargo.lock"));
        project.write("Cargo.toml", &manifest(false));
        project.cargo_ok(&["update"]);
        assert_eq!(project.locked_versions("d-dup"), ["0.8.0", "0.9.1"]);
        assert!(project.read("Cargo.lock").contains("\"d-dup 0.9.1\""));
        let old = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let young = chrono::Utc.with_ymd_and_hms(2026, 1, 29, 0, 0, 0).unwrap();
        let mut dates = FakeCratesIo::new();
        for (name, version) in [
            ("d-dup", "0.8.0"),
            ("d-dup", "0.9.0"),
            ("legacy", "1.0.0"),
            ("reader", "1.0.0"),
            ("a-dep", "1.1.0"),
            ("z-top", "1.1.0"),
            ("y-pin", "1.0.0"),
            ("s-solo", "1.0.0"),
        ] {
            dates = dates.release(name, version, old);
        }
        for (name, version) in [
            ("d-dup", "0.9.1"),
            ("a-dep", "1.2.0"),
            ("z-top", "1.2.0"),
            ("s-solo", "1.1.0"),
        ] {
            dates = dates.release(name, version, young);
        }
        let mut cargo = CargoCommand::new().program(TestProject::cargo_program());
        for (key, value) in project.cargo_envs() {
            cargo = cargo.env(key, value);
        }
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: LOCK_AGE_AUDIT_BUDGET,
        };
        let versions = VersionFetcher::new(4, 1);
        let result = LockAgeAuditor::new(&input, &versions, false)
            .run(None)
            .await;
        assert!(result.problems.is_empty(), "{result:?}");
        // 未解消の a-dep と独立した差し戻しは保持する。
        assert_eq!(project.locked_versions("s-solo"), ["1.0.0"], "{result:?}");
        // a-dep と関係する差し戻しだけ、install 時点の組み合わせへ戻す。
        assert_eq!(project.locked_versions("z-top"), ["1.2.0"]);
        assert_eq!(project.locked_versions("d-dup"), ["0.8.0", "0.9.1"]);
        assert_eq!(project.locked_versions("a-dep"), ["1.2.0"]);
        assert!(result.has_unresolved());
        for name in ["z-top", "d-dup"] {
            assert!(
                result
                    .adjustments
                    .iter()
                    .any(|adjustment| adjustment.name == name
                        && matches!(adjustment.status, LockAgeStatus::Reverted(_))),
                "{name}: {result:?}"
            );
        }
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    /// 対象の版を動かさずに成功終了したコマンドも lock を書いているため、
    /// その変更をコマンド間の編集として数えてはならない。
    #[cfg(unix)]
    #[tokio::test]
    async fn successful_commands_that_leave_the_target_record_their_changes() {
        let (_registry, project, baseline, dates, _cargo) = fixture(false);
        // z-top はそのままで依存先を動かし、ファイルを書き換える。
        let script = project.path().join("rewrite-lock");
        crate::test_support::exec::write_script(
            &script,
            "#!/bin/sh\nperl -0pi -e 's/name = \"a-dep\"\\nversion = \"1.2.0\"/name = \"a-dep\"\\nversion = \"1.1.0\"/' Cargo.lock\nprintf '\\n# rewritten\\n' >> Cargo.lock\n",
            0o755,
        );
        let cargo = CargoCommand::new().program(&script);
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(60),
        };
        let versions = VersionFetcher::new(4, 1);
        let auditor = LockAgeAuditor::new(&input, &versions, false);
        let candidate = RollbackCandidate {
            name: "z-top".into(),
            current: "1.2.0".into(),
            target: "1.1.0".into(),
            minimum: None,
        };
        let key = (candidate.name.clone(), candidate.current.clone());
        let mut state = AuditState::new(input.budget);
        state.changes.observe(&project.read("Cargo.lock"));
        let mut pass = AuditPass::default();
        auditor
            .rollback_one(candidate, &mut state, &mut pass, None)
            .await
            .unwrap();
        let after = project.read("Cargo.lock");
        assert!(after.ends_with("# rewritten\n"));
        assert_eq!(project.locked_versions("z-top"), ["1.2.0"]);
        assert_eq!(project.locked_versions("a-dep"), ["1.1.0"]);
        assert!(matches!(
            state.log.entries[&key].status,
            LockAgeStatus::UpdateCommandFailed(_)
        ));
        // 動いた依存先は、外部編集ではなくそのコマンドの変更とする。
        assert!(state.changes.owns("a-dep", "1.1.0"));
        assert!(
            !state
                .changes
                .externally_changed(&("a-dep".into(), "1.1.0".into()))
        );
        assert!(
            state
                .changes
                .allows_snapshot_restore(Some(after.as_bytes()))
        );
        // そのコマンド自身の書き込みだけでは、同じ lock と対象を再試行しない。
        assert_eq!(
            state.alone_failures[&key].lock,
            together_fingerprint(&after, &[])
        );
    }

    /// 最終の証拠には差し戻す前の版ではなく、差し戻した後で lock に残った版を記録し、
    /// 公開日不明の移動先を元の版と取り違えないようにする。
    #[tokio::test]
    async fn remaining_judges_the_version_a_rollback_left_in_the_lock() {
        let (_registry, project, baseline, _dates, cargo) = fixture(false);
        let installed = project.read("Cargo.lock");
        project.cargo_ok(&["update", "-p", "s-solo@1.1.0", "--precise", "1.0.0"]);
        let old = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let young = chrono::Utc.with_ymd_and_hms(2026, 1, 29, 0, 0, 0).unwrap();
        // 移動先である s-solo 1.0.0 の公開日は不明。
        let dates = FakeCratesIo::new()
            .release("s-solo", "1.1.0", young)
            .release("z-top", "1.2.0", old)
            .release("a-dep", "1.2.0", old);
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(60),
        };
        let versions = VersionFetcher::new(4, 1);
        let auditor = LockAgeAuditor::new(&input, &versions, false);
        let mut state = AuditState::new(input.budget);
        state.installed_lock = installed;
        state.log.record(
            "s-solo",
            "1.1.0",
            Some("1.0.0".into()),
            LockAgeStatus::Downgraded,
        );
        let result = auditor.finalize(state, None, &mut None).await;
        assert_eq!(
            result.remaining.get(&("s-solo".into(), "1.0.0".into())),
            Some(&RemainingAge::Unverified),
            "{result:?}"
        );
        assert!(
            !result
                .remaining
                .contains_key(&("s-solo".into(), "1.1.0".into()))
        );
        assert!(
            !result
                .remaining
                .contains_key(&("z-top".into(), "1.2.0".into()))
        );
        assert!(
            result
                .adjustments
                .iter()
                .any(|adjustment| adjustment.name == "s-solo"
                    && adjustment.status == LockAgeStatus::ReleaseDateUnavailable)
        );
    }

    /// Cargo の実行中に編集された状況として、1パッケージのチェックサムを置換する。
    fn edit_checksum(lock: &str, name: &str) -> String {
        let mut in_package = false;
        let mut edited: Vec<String> = Vec::new();
        for line in lock.lines() {
            if line.starts_with("name = ") {
                in_package = line == format!("name = \"{name}\"");
            }
            edited.push(if in_package && line.starts_with("checksum = ") {
                "checksum = \"edited\"".into()
            } else {
                line.into()
            });
        }
        assert!(edited.iter().any(|line| line == "checksum = \"edited\""));
        edited.join("\n") + "\n"
    }

    #[tokio::test]
    async fn external_registry_changes_withhold_the_audit_receipt() {
        for external in [false, true] {
            let (_registry, project, baseline, dates, cargo) = fixture(false);
            let input = LockAgeAudit {
                project_dir: project.path(),
                cutoff: cutoff(),
                exemptions: &Default::default(),
                baseline: &baseline,
                preferred: &PreferredVersions::new(),
                adapter: &dates,
                cargo: &cargo,
                budget: Duration::from_secs(60),
            };
            let versions = VersionFetcher::new(4, 1);
            let auditor = LockAgeAuditor::new(&input, &versions, false);
            let installed = project.read("Cargo.lock");
            let mut state = AuditState::new(input.budget);
            state.installed_lock = installed.clone();
            state.changes.observe(&installed);
            project.cargo_ok(&["update", "-p", "s-solo@1.1.0", "--precise", "1.0.0"]);
            let mut after = project.read("Cargo.lock");
            if external {
                // a-dep は s-solo コマンドの範囲外にある。
                after = edit_checksum(&after, "a-dep");
                project.write("Cargo.lock", &after);
            }
            state
                .changes
                .applied(&installed, &after, &[("s-solo".into(), "1.1.0".into())]);
            let mut receipt = None;
            auditor.finalize(state, None, &mut receipt).await;
            assert_eq!(receipt.is_some(), !external);
        }
    }

    /// `wide` は `shared` を系列をまたぐ範囲 (`>=0.1, <0.3`) で要求し、`pinned-old` が
    /// `shared 0.1.0` を、`switcher` が `shared 0.2.0` を lock に残す。Cargo が lock から外した
    /// `shared` の版への辺は、版要求の許す別の版へ付け替わる (Windows 向けの依存で
    /// `windows-sys >=0.52, <0.62` を要求する crate と同じ形)。
    fn repointing_project() -> (LocalRegistry, TestProject, CargoCommand) {
        let registry = LocalRegistry::new();
        registry
            .publish("shared", "0.1.0", &[])
            .publish("shared", "0.2.0", &[])
            .publish("switcher", "1.0.0", &[("shared", "^0.2")])
            .publish("switcher", "1.1.0", &[("shared", "^0.2")])
            .publish("wide", "1.0.0", &[("shared", ">=0.1, <0.3")])
            .publish("pinned-old", "1.0.0", &[("shared", "=0.1.0")])
            .publish("s-solo", "1.0.0", &[])
            .publish("s-solo", "1.1.0", &[]);
        let project = TestProject::new(
            &registry,
            "[package]\nname = 'example'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nswitcher = '1'\nwide = '1'\npinned-old = '1'\ns-solo = '1'\n",
        );
        project.cargo_ok(&["generate-lockfile"]);
        let mut cargo = CargoCommand::new().program(TestProject::cargo_program());
        for (key, value) in project.cargo_envs() {
            cargo = cargo.env(key, value);
        }
        (registry, project, cargo)
    }

    /// lock の `wide` の依存参照
    fn wide_dependencies(content: &str) -> toml::Value {
        let lock: toml::Value = toml::from_str(content).unwrap();
        lock["package"]
            .as_array()
            .unwrap()
            .iter()
            .find(|package| package["name"].as_str() == Some("wide"))
            .unwrap()["dependencies"]
            .clone()
    }

    /// Issue #58: まとめ解きの固定用の依存は lock に無い版を指すので、Cargo は crates.io の
    /// パッケージをすべて lock から外して解き直し、選んだ crate と無関係な `wide` の辺も
    /// 付け替える。一時 workspace からの反映は元の lock を確かめてから書くので、
    /// 外部変更とせず、受領書を出せる。
    #[tokio::test]
    async fn joint_resolutions_that_repoint_unrelated_dependents_record_no_external_change() {
        let (_registry, project, cargo) = repointing_project();
        project.cargo_ok(&["update", "-p", "switcher@1.1.0", "--precise", "1.0.0"]);
        let before = project.read("Cargo.lock");
        assert_eq!(
            wide_dependencies(&before),
            toml::Value::from(vec!["shared 0.1.0"])
        );
        let (report, changes) = resolve_together_tracked(
            project.path(),
            &[RollbackCandidate {
                name: "s-solo".into(),
                current: "1.1.0".into(),
                target: "1.0.0".into(),
                minimum: None,
            }],
            &cargo,
            Instant::now() + Duration::from_secs(60),
            CARGO_UPDATE_TIMEOUT,
        )
        .await;
        assert!(report.problems.is_empty(), "{report:?}");
        assert_eq!(
            report.outcomes[0].1,
            TogetherOutcome::Resolved("1.0.0".into()),
            "{report:?}"
        );
        let after = project.read("Cargo.lock");
        // Cargo 自身が付け替えたことを先に確かめる (付け替えが起きないなら、この検査は無意味)
        assert_eq!(
            wide_dependencies(&after),
            toml::Value::from(vec!["shared 0.2.0"])
        );
        let mut tracked = restore::AuditChanges::default();
        tracked.observe(&before);
        for change in changes {
            tracked.committed(&change.before, &change.after, &change.selected);
        }
        assert!(
            tracked.external_packages().is_empty(),
            "{:?}",
            tracked.external_packages()
        );
        assert!(tracked.allows_snapshot_restore(Some(after.as_bytes())));
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    /// Issue #58: `cargo update -p switcher@1.1.0 --precise 1.0.0` は `switcher` と、その依存の
    /// `shared 0.2.0` を lock から外すので、範囲外の `wide` の辺を lock に残る `shared 0.1.0` へ
    /// 付け替える。監査自身の変更なので受領書を出す。
    #[tokio::test]
    async fn a_dependent_repointed_across_series_by_a_rollback_keeps_the_receipt() {
        let (_registry, project, cargo) = repointing_project();
        project.cargo_ok(&["update", "-p", "switcher", "--precise", "1.0.0"]);
        let baseline = parse_registry_entries(&project.read("Cargo.lock"));
        project.cargo_ok(&["update"]);
        assert_eq!(
            wide_dependencies(&project.read("Cargo.lock")),
            toml::Value::from(vec!["shared 0.2.0"])
        );
        let old = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let young = chrono::Utc.with_ymd_and_hms(2026, 1, 29, 0, 0, 0).unwrap();
        let dates = FakeCratesIo::new()
            .release("shared", "0.1.0", old)
            .release("shared", "0.2.0", old)
            .release("switcher", "1.0.0", old)
            .release("switcher", "1.1.0", young)
            .release("wide", "1.0.0", old)
            .release("pinned-old", "1.0.0", old)
            .release("s-solo", "1.0.0", old)
            .release("s-solo", "1.1.0", old);
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(60),
        };
        let versions = VersionFetcher::new(4, 1);
        let mut receipt = None;
        let result = LockAgeAuditor::new(&input, &versions, false)
            .run_tracked(None, &mut receipt)
            .await;
        assert!(!result.has_unresolved(), "{result:?}");
        assert_eq!(project.locked_versions("switcher"), ["1.0.0"]);
        // Cargo 自身が付け替えたことを先に確かめる (付け替えが起きないなら、この検査は無意味)
        assert_eq!(
            wide_dependencies(&project.read("Cargo.lock")),
            toml::Value::from(vec!["shared 0.1.0"])
        );
        let receipt = receipt.expect("the audit's own repointing must not withhold the receipt");
        assert_eq!(receipt.after, project.read("Cargo.lock").into_bytes());
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn singles_retry_only_after_the_lock_changes() {
        let (_registry, project, baseline, dates, cargo) = fixture(false);
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(60),
        };
        let versions = VersionFetcher::new(4, 1);
        let auditor = LockAgeAuditor::new(&input, &versions, false);
        let candidate = RollbackCandidate {
            name: "a-dep".into(),
            current: "1.2.0".into(),
            target: "1.1.0".into(),
            minimum: Some("1.1.0".into()),
        };
        let key = (candidate.name.clone(), candidate.current.clone());
        let mut state = AuditState::new(input.budget);
        let mut pass = AuditPass::default();
        auditor
            .rollback_one(candidate.clone(), &mut state, &mut pass, None)
            .await
            .unwrap();
        assert!(state.alone_failures.contains_key(&key));
        state.alone_failures.get_mut(&key).unwrap().message = "same-lock sentinel".into();
        auditor
            .rollback_one(candidate.clone(), &mut state, &mut pass, None)
            .await
            .unwrap();
        assert_eq!(state.alone_failures[&key].message, "same-lock sentinel");
        state.alone_failures.get_mut(&key).unwrap().target = "1.0.0".into();
        auditor
            .rollback_one(candidate, &mut state, &mut pass, None)
            .await
            .unwrap();
        assert_eq!(state.alone_failures[&key].target, "1.1.0");
        assert_ne!(state.alone_failures[&key].message, "same-lock sentinel");
        project.cargo_ok(&["update", "-p", "z-top@1.2.0", "--precise", "1.1.0"]);
        auditor
            .retry_pending(&mut state, &mut pass, None)
            .await
            .unwrap();
        assert_eq!(project.locked_versions("a-dep"), ["1.1.0"]);
        assert!(!state.alone_failures.contains_key(&key));
        assert!(pass.together.is_empty());
        assert_eq!(pass.alone_successes, 1);
    }

    #[tokio::test]
    async fn stale_current_is_recorded_without_starting_cargo() {
        let (_registry, project, baseline, dates, _cargo) = fixture(false);
        project.cargo_ok(&["update", "-p", "z-top@1.2.0", "--precise", "1.1.0"]);
        let unavailable = CargoCommand::new().program("depup-no-such-test-cargo");
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &unavailable,
            budget: Duration::ZERO,
        };
        let versions = VersionFetcher::new(4, 1);
        let auditor = LockAgeAuditor::new(&input, &versions, false);
        let mut state = AuditState::new(input.budget);
        let mut pass = AuditPass::default();
        auditor
            .rollback_one(
                RollbackCandidate {
                    name: "z-top".into(),
                    current: "1.2.0".into(),
                    target: "1.1.0".into(),
                    minimum: None,
                },
                &mut state,
                &mut pass,
                None,
            )
            .await
            .unwrap();
        assert!(pass.any_downgraded);
        assert_eq!(
            state.log.entries[&("z-top".into(), "1.2.0".into())].status,
            LockAgeStatus::Downgraded
        );
    }

    #[tokio::test]
    async fn unchanged_timed_out_attempt_is_not_restarted_or_sent_to_together() {
        let (_registry, project, baseline, dates, _cargo) = fixture(false);
        let unavailable = CargoCommand::new().program("depup-no-such-test-cargo");
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &unavailable,
            budget: Duration::from_secs(60),
        };
        let versions = VersionFetcher::new(4, 1);
        let auditor = LockAgeAuditor::new(&input, &versions, false);
        let candidate = RollbackCandidate {
            name: "a-dep".into(),
            current: "1.2.0".into(),
            target: "1.1.0".into(),
            minimum: None,
        };
        let key = (candidate.name.clone(), candidate.current.clone());
        let mut state = AuditState::new(input.budget);
        let message = "cargo update timed out".to_string();
        state.log.record(
            &candidate.name,
            &candidate.current,
            Some(candidate.target.clone()),
            LockAgeStatus::NotAttempted(message.clone()),
        );
        state.alone_failures.insert(
            key.clone(),
            AloneFailure {
                target: candidate.target.clone(),
                lock: together_fingerprint(&project.read("Cargo.lock"), &[]),
                message: message.clone(),
                conflict: false,
            },
        );
        let mut pass = AuditPass::default();
        auditor
            .rollback_one(candidate, &mut state, &mut pass, None)
            .await
            .unwrap();
        assert_eq!(
            state.log.entries[&key].status,
            LockAgeStatus::NotAttempted(message)
        );
        assert!(pass.together.is_empty());
    }

    #[tokio::test]
    async fn restoration_has_its_own_budget_and_preserves_external_edits() {
        let (_registry, project, baseline, dates, cargo) = fixture(true);
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(19),
        };
        let versions = VersionFetcher::new(4, 1);
        let auditor = LockAgeAuditor::new(&input, &versions, false);
        let mut state = AuditState::new(input.budget);
        state.frozen_clock = true;
        let offset = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        state.elapsed_offset = Some(offset.clone());
        state.installed_lock = project.read("Cargo.lock");
        auditor.run_pass(&mut state, 0, false, None).await.unwrap();
        assert_eq!(project.locked_versions("z-top"), ["1.1.0"]);
        assert_eq!(project.locked_versions("s-solo"), ["1.0.0"]);
        project.cargo_ok(&["update", "-p", "s-solo@1.0.0", "--precise", "1.1.0"]);
        state.started = Instant::now() - Duration::from_secs(20);
        // 仮想時計では、監査の予算 (19 秒) を使い切った状態を経過時間のオフセットで作る
        offset.store(20_000, std::sync::atomic::Ordering::SeqCst);
        state.deadline = Instant::now();
        auditor.restore_mixed(&mut state).await;
        assert!(state.problems.is_empty(), "{:?}", state.problems);
        assert_eq!(project.locked_versions("z-top"), ["1.2.0"]);
        assert_eq!(project.locked_versions("s-solo"), ["1.1.0"]);
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn failed_partial_restoration_returns_the_install_time_lock() {
        check_failed_audit_recovery(RecoveryEdit::None).await;
    }

    #[tokio::test]
    async fn missing_manifest_snapshot_prevents_live_age_rollbacks() {
        let (_registry, project, baseline, dates, cargo) = fixture(false);
        let installed = project.read("Cargo.lock");
        let mut table: toml::Value = toml::from_str(&project.read("Cargo.toml")).unwrap();
        table["package"]["version"] = "invalid-version".into();
        project.write("Cargo.toml", &toml::to_string(&table).unwrap());
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(19),
        };
        let versions = VersionFetcher::new(4, 1);
        let result = LockAgeAuditor::new(&input, &versions, false)
            .with_frozen_clock()
            .run(None)
            .await;
        assert!(result.has_unresolved(), "{result:?}");
        assert!(
            result
                .problems
                .iter()
                .any(|problem| problem.contains("invalid-version")),
            "{result:?}"
        );
        assert_eq!(project.read("Cargo.lock"), installed);
        assert!(
            result
                .adjustments
                .iter()
                .all(|entry| !entry.status.is_resolved())
        );
    }

    #[tokio::test]
    async fn aborted_age_audit_returns_the_install_time_lock() {
        check_failed_audit_recovery(RecoveryEdit::Aborted).await;
    }

    #[tokio::test]
    async fn snapshot_recovery_accepts_a_successful_selective_restoration_checkpoint() {
        check_failed_audit_recovery(RecoveryEdit::AfterSelective).await;
    }

    #[tokio::test]
    async fn failed_audit_preserves_external_edits_and_saves_the_snapshot() {
        for edit in [
            RecoveryEdit::Comment,
            RecoveryEdit::ObservedComment,
            RecoveryEdit::DuringCommand,
            RecoveryEdit::Manifest,
            RecoveryEdit::Member,
            RecoveryEdit::NewMember,
            RecoveryEdit::NewNestedMember,
            RecoveryEdit::NewRecursiveMember,
        ] {
            check_failed_audit_recovery(edit).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_audit_preserves_links_permissions_and_unwritable_locks() {
        for edit in [
            RecoveryEdit::Symlink,
            RecoveryEdit::Permissions,
            RecoveryEdit::Unwritable,
        ] {
            check_failed_audit_recovery(edit).await;
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum RecoveryEdit {
        None,
        Aborted,
        AfterSelective,
        Comment,
        ObservedComment,
        DuringCommand,
        Manifest,
        Member,
        NewMember,
        NewNestedMember,
        NewRecursiveMember,
        #[cfg(unix)]
        Symlink,
        #[cfg(unix)]
        Permissions,
        #[cfg(unix)]
        Unwritable,
    }

    async fn check_failed_audit_recovery(edit: RecoveryEdit) {
        use crate::file_snapshot::FileState;
        let (_registry, project, baseline, dates, cargo) = fixture(true);
        if edit == RecoveryEdit::Member {
            project.write(
                "Cargo.toml",
                &format!(
                    "{}\n[workspace]\nmembers=['member']\n",
                    project.read("Cargo.toml")
                ),
            );
            project.write(
                "member/Cargo.toml",
                "[package]\nname='member'\nversion='0.1.0'\nedition='2024'\n",
            );
            project.write("member/src/lib.rs", "");
            project.cargo_ok(&["update", "--workspace"]);
        }
        let member_layout = match edit {
            RecoveryEdit::NewMember => Some(("member/*", "member/existing", "member/new")),
            RecoveryEdit::NewNestedMember => {
                Some(("member/*/lib", "member/existing/lib", "member/new/lib"))
            }
            RecoveryEdit::NewRecursiveMember => Some((
                "member/**/lib",
                "member/old/deep/lib",
                "member/new/even/deeper/lib",
            )),
            _ => None,
        };
        if let Some((pattern, existing, _)) = member_layout {
            project.write(
                "Cargo.toml",
                &format!(
                    "{}\n[workspace]\nmembers=['{pattern}']\n",
                    project.read("Cargo.toml")
                ),
            );
            project.write(
                &format!("{existing}/Cargo.toml"),
                "[package]\nname='existing'\nversion='0.1.0'\nedition='2024'\n",
            );
            project.write(&format!("{existing}/src/lib.rs"), "");
            project.cargo_ok(&["update", "--workspace"]);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                project.path().join("Cargo.lock"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        let installed = project.read("Cargo.lock");
        let installed_state = FileState::read(&project.path().join("Cargo.lock")).unwrap();
        let manifest = project.read("Cargo.toml");
        let input = LockAgeAudit {
            project_dir: project.path(),
            cutoff: cutoff(),
            exemptions: &Default::default(),
            baseline: &baseline,
            preferred: &PreferredVersions::new(),
            adapter: &dates,
            cargo: &cargo,
            budget: Duration::from_secs(19),
        };
        let versions = VersionFetcher::new(4, 1);
        let auditor = LockAgeAuditor::new(&input, &versions, false);
        let snapshot = snapshot::AuditSnapshot::capture(&input, &installed)
            .await
            .unwrap();
        let mut state = AuditState::new(input.budget);
        state.frozen_clock = true;
        state.installed_lock = installed.clone();
        state.changes.observe(&installed);
        auditor.run_pass(&mut state, 0, false, None).await.unwrap();
        assert_eq!(project.locked_versions("z-top"), ["1.1.0"]);
        assert_eq!(project.locked_versions("s-solo"), ["1.0.0"]);

        let partial = project.read("Cargo.lock");
        match edit {
            RecoveryEdit::None => {}
            RecoveryEdit::Aborted => state
                .problems
                .push("age audit interrupted after a partial rollback".into()),
            RecoveryEdit::AfterSelective => {
                auditor.restore_mixed(&mut state).await;
                assert!(state.problems.is_empty(), "{:?}", state.problems);
                assert_eq!(project.locked_versions("z-top"), ["1.2.0"]);
                assert_eq!(project.locked_versions("s-solo"), ["1.0.0"]);
                state
                    .problems
                    .push("a subsequent restoration component failed".into());
            }
            RecoveryEdit::Comment => {
                project.write("Cargo.lock", &format!("{partial}\n# external edit\n"))
            }
            RecoveryEdit::ObservedComment => {
                state
                    .changes
                    .observe(&format!("{partial}\n# external edit\n"));
                state.changes.observe(&partial);
            }
            RecoveryEdit::DuringCommand => {
                // y-pin は監査した s-solo コマンドの範囲外で変わった。
                let edited = edit_checksum(&partial, "y-pin");
                project.write("Cargo.lock", &edited);
                state
                    .changes
                    .applied(&partial, &edited, &[("s-solo".into(), "1.0.0".into())]);
            }
            RecoveryEdit::Manifest => {
                project.write("Cargo.toml", &format!("{manifest}\n# external edit\n"))
            }
            RecoveryEdit::Member => project.write(
                "member/Cargo.toml",
                &format!("{}\n# external edit\n", project.read("member/Cargo.toml")),
            ),
            RecoveryEdit::NewMember
            | RecoveryEdit::NewNestedMember
            | RecoveryEdit::NewRecursiveMember => {
                let (_, _, new_member) = member_layout.unwrap();
                project.write(
                    &format!("{new_member}/Cargo.toml"),
                    "[package]\nname='new-member'\nversion='0.1.0'\nedition='2024'\n",
                );
                project.write(&format!("{new_member}/src/lib.rs"), "");
                project.cargo_ok(&["update", "--workspace"]);
                let after = project.read("Cargo.lock");
                // 監査した Cargo コマンドが新しい glob メンバーを検出する状況を再現する。
                state.changes.applied(&partial, &after, &[]);
                assert!(
                    state
                        .changes
                        .allows_snapshot_restore(Some(after.as_bytes()))
                );
            }
            #[cfg(unix)]
            RecoveryEdit::Symlink => {
                project.write("external.lock", &partial);
                std::fs::remove_file(project.path().join("Cargo.lock")).unwrap();
                std::os::unix::fs::symlink("external.lock", project.path().join("Cargo.lock"))
                    .unwrap();
            }
            #[cfg(unix)]
            RecoveryEdit::Permissions | RecoveryEdit::Unwritable => {
                use std::os::unix::fs::PermissionsExt;
                let (path, mode) = if edit == RecoveryEdit::Permissions {
                    (project.path().join("Cargo.lock"), 0o644)
                } else {
                    (project.path().to_path_buf(), 0o555)
                };
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        }
        let expected_lock = FileState::read(&project.path().join("Cargo.lock")).unwrap();
        let expected_manifest = project.read("Cargo.toml");

        // 実際の差し戻しには Cargo を使い、その後の復元だけを失敗させる。
        let unavailable = CargoCommand::new().program(project.path().join("missing-cargo"));
        let input = LockAgeAudit {
            cargo: &unavailable,
            ..input
        };
        let auditor = LockAgeAuditor::new(&input, &versions, false);
        let result = auditor.complete(state, &snapshot, None, &mut None).await;
        #[cfg(unix)]
        if edit == RecoveryEdit::Unwritable {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(project.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        assert!(result.has_unresolved(), "{edit:?}: {result:?}");
        assert_eq!(project.read("Cargo.toml"), expected_manifest);
        if !matches!(
            edit,
            RecoveryEdit::None | RecoveryEdit::Aborted | RecoveryEdit::AfterSelective
        ) {
            if edit == RecoveryEdit::DuringCommand {
                assert!(
                    result.problems.iter().any(|problem| problem.contains(
                        "Cargo.lock changed outside an audited Cargo operation: y-pin 1.0.0"
                    )),
                    "{result:?}"
                );
            }
            if matches!(
                edit,
                RecoveryEdit::NewMember
                    | RecoveryEdit::NewNestedMember
                    | RecoveryEdit::NewRecursiveMember
            ) {
                assert!(
                    result
                        .problems
                        .iter()
                        .any(|problem| problem.contains("workspace manifest inventory changed")),
                    "{result:?}"
                );
            }
            assert!(
                expected_lock
                    .matches(&FileState::read(&project.path().join("Cargo.lock")).unwrap()),
                "{edit:?}: {result:?}"
            );
            let backup = result
                .problems
                .iter()
                .find_map(|problem| {
                    problem
                        .split_once("the install-time Cargo.lock was saved to ")
                        .and_then(|(_, rest)| rest.split_once(" — copy it back to restore"))
                        .map(|(path, _)| std::path::PathBuf::from(path))
                })
                .unwrap_or_else(|| panic!("{edit:?}: {result:?}"));
            assert!(installed_state.matches(&FileState::read(&backup).unwrap()));
            std::fs::remove_dir_all(backup.parent().unwrap()).unwrap();
            #[cfg(unix)]
            if edit == RecoveryEdit::Symlink {
                assert_eq!(
                    std::fs::read_link(project.path().join("Cargo.lock")).unwrap(),
                    Path::new("external.lock")
                );
                assert_eq!(project.read("external.lock"), partial);
            }
            return;
        }
        assert!(
            result
                .problems
                .iter()
                .any(|problem| problem.contains("restored the install-time Cargo.lock snapshot")),
            "{result:?}"
        );
        assert_eq!(project.read("Cargo.lock"), installed, "{result:?}");
        assert!(
            installed_state.matches(&FileState::read(&project.path().join("Cargo.lock")).unwrap())
        );
        assert_eq!(project.read("Cargo.toml"), manifest);
        assert!(result.has_unresolved());
        assert!(
            result
                .adjustments
                .iter()
                .all(|entry| !entry.status.is_resolved())
        );
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }
}

#[test]
fn unreadable_or_invalid_lock_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Cargo.lock");
    assert!(read_audit_lock(&path).is_err());
    for content in [
        "",
        "broken {{{",
        "package = 1",
        "[[package]]\nname = 'library'\n",
    ] {
        std::fs::write(&path, content).unwrap();
        assert!(read_audit_lock(&path).is_err(), "{content}");
    }
    std::fs::write(&path, "version = 4\n").unwrap();
    assert!(read_audit_lock(&path).unwrap().1.is_empty());
}

fn version_at(version: &str, days_ago: i64) -> VersionInfo {
    VersionInfo::new(
        version,
        chrono::Utc::now() - chrono::Duration::days(days_ago),
    )
}

fn lock_entries(entries: &[(&str, &[&str])]) -> RegistryLockEntries {
    entries
        .iter()
        .map(|(name, versions)| {
            (
                (*name).to_string(),
                versions.iter().map(|v| (*v).to_string()).collect(),
            )
        })
        .collect()
}

/// install 前と同じバージョンで lock されている依存は監査対象に含めない。
/// crates.io は 1 リクエスト/秒 なので、lock 全体を舐めると数百件 = 数分かかる。
#[test]
fn test_changed_entries_excludes_unchanged() {
    let baseline = lock_entries(&[("serde", &["1.0.200"]), ("tokio", &["1.40.0"])]);
    let current = lock_entries(&[("serde", &["1.0.200"]), ("tokio", &["1.41.0"])]);

    let targets = changed_entries(&current, &baseline);

    assert_eq!(
        targets,
        vec![("tokio".to_string(), vec!["1.41.0".to_string()])]
    );
}

/// install で新しく lock に入った依存は監査対象になる
#[test]
fn test_changed_entries_includes_newly_added() {
    let baseline = lock_entries(&[("serde", &["1.0.200"])]);
    let current = lock_entries(&[("serde", &["1.0.200"]), ("anyhow", &["1.0.90"])]);

    let targets = changed_entries(&current, &baseline);

    assert_eq!(
        targets,
        vec![("anyhow".to_string(), vec!["1.0.90".to_string()])]
    );
}

/// 同名クレートが複数バージョン lock されている場合、新しく増えた版だけを対象にする
#[test]
fn test_changed_entries_picks_only_new_versions_of_same_crate() {
    let baseline = lock_entries(&[("syn", &["1.0.109"])]);
    let current = lock_entries(&[("syn", &["1.0.109", "2.0.90"])]);

    let targets = changed_entries(&current, &baseline);

    assert_eq!(
        targets,
        vec![("syn".to_string(), vec!["2.0.90".to_string()])]
    );
}

/// install 前に Cargo.lock が無かった場合 (baseline が空) は全件が対象
#[test]
fn test_changed_entries_empty_baseline_audits_everything() {
    let baseline = RegistryLockEntries::new();
    let current = lock_entries(&[("serde", &["1.0.200"]), ("tokio", &["1.41.0"])]);

    let targets = changed_entries(&current, &baseline);

    assert_eq!(targets.len(), 2);
}

/// 進捗表示と報告順を安定させるため、対象は名前順で返る
/// (`HashMap` の反復順は非決定的)
#[test]
fn test_changed_entries_is_sorted_by_name() {
    let baseline = RegistryLockEntries::new();
    let current = lock_entries(&[("zerocopy", &["0.7.0"]), ("anyhow", &["1.0.90"])]);

    let targets = changed_entries(&current, &baseline);

    let names: Vec<&str> = targets.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, vec!["anyhow", "zerocopy"]);
}

/// lock が install 前後で変わっていなければ監査対象は空 (レジストリ照会ゼロ)
#[test]
fn test_changed_entries_no_changes_is_empty() {
    let baseline = lock_entries(&[("serde", &["1.0.200"])]);
    let current = lock_entries(&[("serde", &["1.0.200"])]);

    assert!(changed_entries(&current, &baseline).is_empty());
}

#[test]
fn full_audit_includes_unchanged_versions_after_changed_crates() {
    let baseline = lock_entries(&[("alpha", &["1.0.0"]), ("zeta", &["1.0.0"])]);
    let current = lock_entries(&[("alpha", &["1.0.0"]), ("zeta", &["1.0.0", "1.0.1"])]);
    assert_eq!(
        audit_entries(&current, &baseline),
        vec![
            ("zeta".into(), vec!["1.0.0".into(), "1.0.1".into()]),
            ("alpha".into(), vec!["1.0.0".into()]),
        ]
    );
}

#[test]
fn test_pick_older_within_age_basic() {
    // age cutoff = 14 日前。現在 lock = 1.5.0 (3 日前) は age 違反。
    // 1.4.9 (30 日前) が最新の「古くて age 内」候補。
    let versions = vec![
        version_at("1.4.0", 100),
        version_at("1.4.5", 60),
        version_at("1.4.9", 30),
        version_at("1.5.0", 3), // age 違反の現在 lock
        version_at("1.6.0", 1), // 新しすぎる
    ];
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    assert_eq!(
        pick_older_within_age("sample", &versions, "1.5.0", cutoff, &Default::default()).as_deref(),
        Some("1.4.9"),
    );
}

#[test]
fn test_pick_older_within_age_returns_none_when_all_newer() {
    // 全候補が age 違反または現バージョン以上
    let versions = vec![version_at("1.5.0", 3), version_at("1.6.0", 1)];
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    assert!(
        pick_older_within_age("sample", &versions, "1.5.0", cutoff, &Default::default()).is_none()
    );
}

#[test]
fn test_pick_older_within_age_skips_prereleases() {
    // プレリリースは候補から除外
    let versions = vec![
        version_at("1.4.9", 30),
        version_at("1.5.0-beta.1", 60), // プレリリースなので除外
        version_at("1.5.0", 3),
    ];
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    assert_eq!(
        pick_older_within_age("sample", &versions, "1.5.0", cutoff, &Default::default()).as_deref(),
        Some("1.4.9"),
    );
}

#[test]
fn test_pick_older_within_age_picks_latest_eligible() {
    // 複数の age 内候補があれば semver 最大を選ぶ
    let versions = vec![
        version_at("1.3.0", 200),
        version_at("1.4.0", 100),
        version_at("1.4.9", 30),
        version_at("2.0.0", 5), // 新しすぎる
    ];
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    assert_eq!(
        pick_older_within_age("sample", &versions, "2.0.0", cutoff, &Default::default()).as_deref(),
        Some("1.4.9"),
    );
}

#[test]
fn test_pick_older_within_age_ignores_same_version() {
    // current と同じバージョンは候補外 (downgrade できない)
    let versions = vec![version_at("1.4.0", 30), version_at("1.5.0", 3)];
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    assert_eq!(
        pick_older_within_age("sample", &versions, "1.5.0", cutoff, &Default::default()).as_deref(),
        Some("1.4.0"),
    );
}

/// judge がこの実行で選んだ版 (画面に出した更新先) を差し戻し先の第一候補にする。
/// judge が OSV で 1.4.9 を退けて 1.4.5 を選んでいれば、差し戻しでも 1.4.9 を選び直さない
#[test]
fn test_rollback_target_prefers_judge_choice() {
    let versions = vec![
        version_at("1.4.5", 60),
        version_at("1.4.9", 30),
        version_at("1.5.0", 3),
    ];
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    let preferred = vec!["1.4.5".to_string()];
    assert_eq!(
        rollback_target(
            "sample",
            &versions,
            "1.5.0",
            cutoff,
            Some(&preferred),
            None,
            &Default::default()
        )
        .as_deref(),
        Some("1.4.5"),
    );
}

/// judge の版が使えない (期間内・今の版以上・別系列) ときは期間を満たす最新の古い版
#[test]
fn test_rollback_target_falls_back_when_judge_choice_is_unusable() {
    let versions = vec![
        version_at("0.9.0", 200),
        version_at("1.4.9", 30),
        version_at("1.5.0", 3),
        version_at("1.5.1", 1),
    ];
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    for preferred in [
        // 期間内 (新しすぎる)
        vec!["1.5.1".to_string()],
        // 今の版と同じ
        vec!["1.5.0".to_string()],
        // 別の semver 系列
        vec!["0.9.0".to_string()],
    ] {
        assert_eq!(
            rollback_target(
                "sample",
                &versions,
                "1.5.0",
                cutoff,
                Some(&preferred),
                None,
                &Default::default()
            )
            .as_deref(),
            Some("1.4.9"),
            "preferred = {preferred:?}",
        );
    }
    assert_eq!(
        rollback_target(
            "sample",
            &versions,
            "1.5.0",
            cutoff,
            None,
            None,
            &Default::default()
        )
        .as_deref(),
        Some("1.4.9"),
    );
}

/// 同じ crate を member ごとに別の版へ更新した場合は、使えるもののうち最大を採る
#[test]
fn test_rollback_target_picks_highest_usable_judge_choice() {
    let versions = vec![
        version_at("1.4.0", 90),
        version_at("1.4.5", 60),
        version_at("1.5.0", 3),
    ];
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    let preferred = vec!["1.4.0".to_string(), "1.4.5".to_string()];
    assert_eq!(
        rollback_target(
            "sample",
            &versions,
            "1.5.0",
            cutoff,
            Some(&preferred),
            None,
            &Default::default()
        )
        .as_deref(),
        Some("1.4.5"),
    );
}

/// install 前の lock にもっと新しい版があったなら、judge の版 (manifest の古い要求から
/// `--max-change` で選んだ版など) まで下げない。下げると install 前に使えていた API が消える
#[test]
fn test_rollback_target_does_not_go_below_version_locked_before_install() {
    let versions = vec![
        version_at("1.40.5", 300),
        version_at("1.50.0", 90),
        version_at("1.52.0", 30),
        version_at("1.53.1", 3),
    ];
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    let preferred = vec!["1.40.5".to_string()];
    let before = vec!["1.50.0".to_string()];
    assert_eq!(
        rollback_target(
            "sample",
            &versions,
            "1.53.1",
            cutoff,
            Some(&preferred),
            Some(&before),
            &Default::default()
        )
        .as_deref(),
        Some("1.52.0"),
    );
    // 別系列の install 前の版は下限にしない
    let before = vec!["0.9.0".to_string()];
    assert_eq!(
        rollback_target(
            "sample",
            &versions,
            "1.53.1",
            cutoff,
            Some(&preferred),
            Some(&before),
            &Default::default()
        )
        .as_deref(),
        Some("1.40.5"),
    );
}

fn entries_of(pairs: &[(&str, &[&str])]) -> RegistryLockEntries {
    lock_entries(pairs)
}

/// 「差し戻した」と記録した組を最終の lock と突き合わせ、実態に合わせて直す
#[test]
fn test_adjustment_log_reconciles_with_final_lock() {
    let mut log = AdjustmentLog::default();
    // cargo は成功を返したが lock は変わっていない
    log.record(
        "still",
        "1.0.2",
        Some("1.0.1".into()),
        LockAgeStatus::Downgraded,
    );
    // 後の差し戻しでさらに古い版へ動いた
    log.record(
        "moved",
        "1.0.2",
        Some("1.0.1".into()),
        LockAgeStatus::Downgraded,
    );
    // lock から外れた
    log.record("gone", "1.0.2", None, LockAgeStatus::Removed);
    // 今の版より新しい版に動いている
    log.record(
        "newer",
        "1.0.2",
        Some("1.0.1".into()),
        LockAgeStatus::Downgraded,
    );
    // 差し戻していない記録は触らない
    log.record("young", "0.1.0", None, LockAgeStatus::NoOlderCandidate);

    log.reconcile_with_lock(&entries_of(&[
        ("still", &["1.0.2"]),
        ("moved", &["1.0.0"]),
        ("gone", &["0.9.0"]),
        ("newer", &["1.0.3"]),
        ("young", &["0.1.0"]),
    ]));
    let adjustments = log.into_adjustments();
    let by_name = |name: &str| adjustments.iter().find(|a| a.name == name).unwrap();

    assert!(matches!(
        by_name("still").status,
        LockAgeStatus::UpdateCommandFailed(ref m) if m.contains("still has still 1.0.2")
    ));
    assert_eq!(by_name("still").to, None);
    assert_eq!(by_name("still").target.as_deref(), Some("1.0.1"));
    assert_eq!(by_name("moved").status, LockAgeStatus::Downgraded);
    assert_eq!(by_name("moved").to.as_deref(), Some("1.0.0"));
    assert_eq!(by_name("gone").status, LockAgeStatus::Removed);
    assert!(matches!(
        by_name("newer").status,
        LockAgeStatus::UpdateCommandFailed(ref m) if m.contains("not older than 1.0.2")
    ));
    assert_eq!(by_name("young").status, LockAgeStatus::NoOlderCandidate);
}

/// まとめ解きの指紋は lock の内容と候補の集合の両方で変わり、並び順には左右されない
#[test]
fn test_together_fingerprint_depends_on_lock_and_candidates() {
    let candidate = |name: &str| RollbackCandidate {
        name: name.to_string(),
        current: "1.0.2".to_string(),
        target: "1.0.1".to_string(),
        minimum: None,
    };
    let a_b = [candidate("a"), candidate("b")];
    let b_a = [candidate("b"), candidate("a")];
    let a = [candidate("a")];
    assert_eq!(
        together_fingerprint("lock", &a_b),
        together_fingerprint("lock", &b_a)
    );
    assert_ne!(
        together_fingerprint("lock", &a_b),
        together_fingerprint("lock", &a)
    );
    assert_ne!(
        together_fingerprint("lock", &a_b),
        together_fingerprint("other", &a_b)
    );
}

/// 差し戻しの後の lock で、今の版が外れたかと行き先を調べる
#[test]
fn test_locked_after_rollback() {
    let entries = entries_of(&[("syn", &["1.0.109", "2.0.80"])]);
    assert_eq!(
        locked_after_rollback(&entries, "syn", "2.0.90"),
        Some(Some("2.0.80".to_string()))
    );
    assert_eq!(locked_after_rollback(&entries, "syn", "2.0.80"), None);
    assert_eq!(locked_after_rollback(&entries, "syn", "3.0.1"), Some(None));
    assert_eq!(
        locked_after_rollback(&entries, "tokio", "1.0.0"),
        Some(None)
    );
}

/// 期間を満たす古い版が install 前の版より古い (または無い) なら、install 前の版へ戻す。
/// install 前から期間内の版が入っていた場合でも、depup が入れた変更だけを取り消す
#[test]
fn test_rollback_target_returns_to_version_locked_before_install() {
    let versions = vec![
        version_at("1.49.0", 90),
        version_at("1.50.0", 5),
        version_at("1.50.1", 2),
    ];
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    let before = vec!["1.50.0".to_string()];
    assert_eq!(
        rollback_target(
            "sample",
            &versions,
            "1.50.1",
            cutoff,
            None,
            Some(&before),
            &Default::default()
        )
        .as_deref(),
        Some("1.50.0"),
    );

    let only_young = vec![version_at("1.50.0", 5), version_at("1.50.1", 2)];
    assert_eq!(
        rollback_target(
            "sample",
            &only_young,
            "1.50.1",
            cutoff,
            None,
            Some(&before),
            &Default::default()
        )
        .as_deref(),
        Some("1.50.0"),
    );
}

#[test]
fn an_unavailable_baseline_does_not_allow_another_semver_series() {
    let versions = vec![version_at("0.7.9", 90), version_at("0.8.4", 2)];
    let before = vec!["0.8.3".to_string()];
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    assert!(
        rollback_target(
            "sample",
            &versions,
            "0.8.4",
            cutoff,
            None,
            Some(&before),
            &Default::default()
        )
        .is_none()
    );
}

#[test]
fn a_new_crate_is_not_rolled_back_across_semver_series() {
    let versions = vec![version_at("0.7.9", 90), version_at("0.8.4", 2)];
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    assert!(
        rollback_target(
            "sample",
            &versions,
            "0.8.4",
            cutoff,
            None,
            None,
            &Default::default()
        )
        .is_none()
    );
}

#[test]
fn an_available_baseline_still_prevents_going_below_the_preinstall_version() {
    let versions = vec![
        version_at("0.8.1", 90),
        version_at("0.8.2", 5),
        version_at("0.8.4", 2),
    ];
    let before = vec!["0.8.2".to_string(), "0.8.3".to_string()];
    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
    assert_eq!(
        rollback_target(
            "sample",
            &versions,
            "0.8.4",
            cutoff,
            None,
            Some(&before),
            &Default::default()
        )
        .as_deref(),
        Some("0.8.2")
    );
}
