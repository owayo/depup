use super::*;

// #279。top の新しい版だけが若い leaf を要求する。もう一方の別名と引用符、CRLF、コメントも確認する。
fn fixture() -> RustRun {
    let registry = LocalRegistry::new();
    registry
        .publish("top", "0.1.0", &[])
        .publish("independent", "0.1.0", &[]);
    let manifest = "[package]\r\nname = 'app'\r\nversion = '0.1.0'\r\nedition = '2024'\r\n[dependencies]\r\ntop = '0.1.0' # keep\r\nother = { package = 'independent', version = '0.1.0' }\r\n";
    let project = TestProject::new(&registry, manifest);
    project.cargo_ok(&["generate-lockfile"]);
    let lock = project.read("Cargo.lock");
    registry
        .publish("leaf", "1.0.0", &[])
        .publish("top", "1.0.0", &[("leaf", "1")])
        .publish("independent", "1.0.0", &[]);
    let mut update = ManifestUpdateResult::new(project.path().join("Cargo.toml"), Language::Rust);
    for dep in CargoTomlParser.parse(manifest).unwrap() {
        update.add_result(UpdateResult::update(dep, "1.0.0"));
    }
    let write = ManifestWriter::new(false)
        .apply_updates(&update, &CargoTomlParser)
        .unwrap();
    assert_eq!(write.updates_applied, 2);
    let mut summary = UpdateSummary::new(false);
    summary.add_manifest(update);
    let mut checks = Fixed::node(NodeBaseline::Known(BTreeSet::new()), Default::default());
    checks.expire_rollback = true;
    checks.cargo = CargoCommand::new().program(TestProject::cargo_program());
    for (key, value) in project.cargo_envs() {
        checks.cargo = checks.cargo.env(key, value);
    }
    checks.dates = FakeCratesIo::new()
        .release("top", "0.1.0", old())
        .release("top", "1.0.0", old())
        .release("top", "1.1.0", young())
        .release("leaf", "1.0.0", young())
        .release("independent", "0.1.0", old())
        .release("independent", "1.0.0", old())
        .release("independent", "1.1.0", old());
    RustRun {
        _registry: registry,
        project,
        manifest: manifest.into(),
        lock,
        result: OrchestratorResult {
            summary,
            write_results: vec![write],
            errors: vec![],
        },
        checks,
    }
}

enum Retry {
    Normal,
    OsvFailure,
    NewLeaf,
}

async fn install(run: &mut RustRun, retry: Retry) -> usize {
    let project = &run.project;
    let args = args(project.path());
    let orchestrator = Orchestrator::new(args.clone()).unwrap();
    let plan = InstallPlan::new(&orchestrator, &run.result, &None, project.path());
    let advisories = if matches!(retry, Retry::OsvFailure) {
        vec![crate::osv::Advisory {
            id: "INTRODUCED".into(),
            aliases: vec![],
            severity: crate::osv::Severity::High,
        }]
    } else {
        vec![]
    };
    let checks = WithOsv {
        fixed: &run.checks,
        checker: crate::osv::OsvChecker::mock_advisories(&[
            ("0.1.0", Ok(vec![])),
            ("1.0.0", Ok(advisories)),
            ("1.1.0", Ok(vec![])),
        ]),
    };
    let mut programs = Vec::new();
    let outcome = run_with(
        &args,
        &orchestrator,
        &plan,
        &mut run.result,
        &checks,
        |command| {
            programs.push(("cargo", command.program.clone()));
            if programs.len() == 2 {
                if matches!(retry, Retry::NewLeaf) {
                    run._registry
                        .publish("independent", "1.1.0", &[("leaf", "1")]);
                }
                assert_eq!(project.read("Cargo.lock"), run.lock);
                assert!(
                    command
                        .argv
                        .iter()
                        .any(|arg| arg.ends_with("#independent@0.1.0"))
                );
                assert!(!command.argv.iter().any(|arg| arg.contains("#top@")));
            }
            project.cargo_ok(
                &command.argv[1..]
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            );
            InstallResult::success(
                Language::Rust,
                command.argv.join(" "),
                String::new(),
                String::new(),
            )
        },
    )
    .await;
    assert!(!outcome.install_failed && outcome.audit_failed);
    // 初回と再試行のどちらも install と同じ cargo で監査する (#330)。
    assert_eq!(*run.checks.programs.lock().unwrap(), programs);
    programs.len()
}

#[tokio::test]
async fn timeout_keeps_the_independent_update_after_verification() {
    let mut run = fixture();
    // 更新先は 1.0.0 でも Cargo は同じ系列の若い 1.1.0 を選ぶ。他のテストは leaf だけが若い。
    run._registry.publish("top", "1.1.0", &[("leaf", "1")]);
    assert_eq!(install(&mut run, Retry::Normal).await, 2);
    assert_eq!(
        run.project.read("Cargo.toml"),
        run.manifest
            .replace("version = '0.1.0' }", "version = '1.0.0' }")
    );
    assert_eq!(run.project.locked_versions("top"), ["0.1.0"]);
    assert!(run.project.locked_versions("leaf").is_empty());
    assert_eq!(run.project.locked_versions("independent"), ["1.0.0"]);
    let manifest = &run.result.summary.manifests[0];
    assert_eq!(manifest.update_count(), 1);
    assert_eq!(
        manifest.updates().next().unwrap().package_name(),
        "independent"
    );
    let canceled = manifest.failed_updates().next().unwrap();
    assert_eq!(canceled.package_name(), "top");
    assert!(canceled.cancellation().unwrap().recovered);
    assert!(run.result.summary.lock_age_failures.is_empty());
    run.project.cargo_ok(&["update", "--workspace", "--locked"]);
}

#[tokio::test]
async fn retry_is_still_subject_to_osv_and_restores_both_files_on_failure() {
    let mut run = fixture();
    assert_eq!(install(&mut run, Retry::OsvFailure).await, 2);
    assert_eq!(run.project.read("Cargo.toml"), run.manifest);
    assert_eq!(run.project.read("Cargo.lock"), run.lock);
    assert_eq!(run.result.summary.total_failed(), 2);
    for item in run.result.summary.manifests[0].failed_updates() {
        assert!(
            item.write_error()
                .unwrap()
                .contains("OSV rejected independent")
        );
    }
}

#[tokio::test]
async fn no_retry_after_external_lock_edit() {
    let mut run = fixture();
    let written = run.project.read("Cargo.toml");
    run.checks.edit_after_audit = true;
    assert_eq!(install(&mut run, Retry::Normal).await, 1);
    assert_eq!(run.project.read("Cargo.toml"), written);
    assert!(
        run.project
            .read("Cargo.lock")
            .ends_with("# edited after the audit\n")
    );
    assert_eq!(run.result.summary.total_failed(), 2);
    for item in run.result.summary.manifests[0].failed_updates() {
        assert!(!item.cancellation().unwrap().recovered);
    }
}

#[tokio::test]
async fn unsatisfiable_requirement_without_timeout_keeps_atomic_recovery() {
    let mut run = fixture();
    run.checks.expire_rollback = false;
    assert_eq!(install(&mut run, Retry::Normal).await, 1);
    assert_eq!(run.project.read("Cargo.toml"), run.manifest);
    assert_eq!(run.project.read("Cargo.lock"), run.lock);
    assert_eq!(run.result.summary.total_failed(), 2);
}

#[tokio::test]
async fn retry_that_introduces_another_young_crate_restores_the_original_unit() {
    let mut run = fixture();
    assert_eq!(install(&mut run, Retry::NewLeaf).await, 2);
    assert_eq!(run.project.read("Cargo.toml"), run.manifest);
    assert_eq!(run.project.read("Cargo.lock"), run.lock);
    assert_eq!(run.result.summary.total_failed(), 2);
    assert_eq!(
        run.result.summary.lock_age_failures[0].packages[0].name,
        "leaf"
    );
}
