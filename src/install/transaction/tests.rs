use super::*;
use crate::domain::{
    Dependency, GitSource, ManifestUpdateResult, UpdateResult, VersionSpec, VersionSpecKind,
};
use crate::manifest::{ManifestWriter, parser_for};
use crate::update::AgePolicy;
use clap::Parser;

fn result() -> OrchestratorResult {
    OrchestratorResult {
        summary: UpdateSummary::new(false),
        write_results: vec![],
        errors: vec![],
    }
}

/// 回帰テスト (#177): root と member の両方を持つ単位の復元の報告で、ファイルを単位の中で
/// 区別できる表記 (最も浅いディレクトリからの相対パス) で出し、Scope の同じディレクトリを
/// 1 回だけ出す
#[test]
fn recovery_report_distinguishes_member_files_and_lists_each_scope_once() {
    let temp = tempfile::tempdir().unwrap();
    let root = identity(temp.path());
    let member = root.join("a");
    let shown_root = for_display(&root).into_owned();
    let shown_member = shown_root.join("a");
    let report = RollbackReport {
        lock_exemptions: Default::default(),
        units: vec![FailedUnit {
            directories: BTreeSet::from([
                root.clone(),
                shown_root.clone(),
                member.clone(),
                shown_member.clone(),
            ]),
            summaries: BTreeSet::from([0]),
            reason: "cargo update failed".into(),
            files: BTreeMap::from([
                (root.join("Cargo.toml"), FileOutcome::Restored),
                (member.join("Cargo.toml"), FileOutcome::Restored),
            ]),
            held: BTreeSet::from([root.join("Cargo.toml"), member.join("Cargo.toml")]),
            policy_failure: false,
            skipped: false,
        }],
        node_managers: BTreeMap::new(),
        resolved_managers: ResolvedManagers::default(),
    };
    let mut output = vec![];
    report.print(&mut output, false).unwrap();
    let output = String::from_utf8(output).unwrap();
    assert_eq!(output.matches("restored Cargo.toml").count(), 1, "{output}");
    assert!(
        output.contains(&format!(
            "restored {}",
            Path::new("a").join("Cargo.toml").display()
        )),
        "{output}"
    );
    // Scope は折り返して出すので、続く行を 1 つにまとめてから区切る
    let scope_start = output.find("  Scope: ").unwrap() + "  Scope: ".len();
    let scope_end = output[scope_start..].find("\n  restored").unwrap() + scope_start;
    let scope: Vec<&str> = output[scope_start..scope_end]
        .split(',')
        .map(str::trim)
        .collect();
    assert_eq!(
        scope,
        vec![
            shown_root.display().to_string(),
            shown_member.display().to_string()
        ],
        "{output}"
    );
}

#[test]
fn normal_recovery_report_keeps_the_cause_once_and_does_not_claim_unrestored_files_are_restored() {
    use crate::output::{OutputFormatter, TextFormatter, Verbosity};
    let temp = tempfile::tempdir().unwrap();
    let directory = identity(temp.path());
    let path = directory.join("package.json");
    let lock = directory.join("pnpm-lock.yaml");
    let cause = "final lock OSV verification failed: sanitizer@1.1.0 is vulnerable (TEST-ADVISORY)";
    for recovered in [true, false] {
        let report = RollbackReport {
            lock_exemptions: Default::default(),
            units: vec![FailedUnit {
                directories: BTreeSet::from([directory.clone()]),
                summaries: BTreeSet::from([0]),
                reason: cause.into(),
                files: BTreeMap::from([
                    (
                        path.clone(),
                        if recovered {
                            FileOutcome::Restored
                        } else {
                            FileOutcome::Kept {
                                backup: Ok(PathBuf::from("/recovery/package.json")),
                            }
                        },
                    ),
                    (
                        lock.clone(),
                        if recovered {
                            FileOutcome::Restored
                        } else {
                            FileOutcome::Conflict {
                                reason: "external edit".into(),
                                backup: Ok(PathBuf::from("/recovery/pnpm-lock.yaml")),
                            }
                        },
                    ),
                ]),
                held: BTreeSet::from([path.clone(), lock.clone()]),
                policy_failure: true,
                skipped: !recovered,
            }],
            node_managers: BTreeMap::from([(directory.clone(), (directory.clone(), "pnpm"))]),
            resolved_managers: ResolvedManagers::default(),
        };
        let mut result = result();
        let mut manifest = ManifestUpdateResult::new(&path, Language::Node);
        for index in 0..30 {
            manifest.add_result(UpdateResult::update(
                Dependency::new(
                    format!("package-{index}"),
                    VersionSpec::new(VersionSpecKind::Exact, "1.0.0", "1.0.0"),
                    false,
                    Language::Node,
                ),
                "1.1.0",
            ));
        }
        result.summary.add_manifest(manifest);
        report.mark_summary(&mut result.summary);
        let mut output = vec![];
        report.print(&mut output, false).unwrap();
        TextFormatter::with_color(Verbosity::Normal, false, false)
            .format(&result, &mut output)
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.starts_with("Updates canceled —"), "{output}");
        assert_eq!(output.matches("TEST-ADVISORY").count(), 1, "{output}");
        assert!(output.contains("30 canceled"), "{output}");
        assert!(!output.contains("30 failed"), "{output}");
        if recovered {
            assert!(
                output.contains("Recovery: project files restored"),
                "{output}"
            );
            assert!(output.contains("restored package.json"), "{output}");
            assert!(output.contains("restored pnpm-lock.yaml"), "{output}");
            assert!(output.contains("Next: run pnpm install"), "{output}");
        } else {
            assert!(output.contains("Recovery: skipped"), "{output}");
            assert!(output.contains("no files restored"), "{output}");
            assert!(
                !output.contains("Recovery: project files restored"),
                "{output}"
            );
            assert!(
                output.contains("review the kept files and recovery copies"),
                "{output}"
            );
            assert!(output.contains("Pre-write copy: /recovery/"), "{output}");
        }
        assert_eq!(result.summary.total_failed(), 30);
        assert_eq!(result.summary.total_updates(), 0);
        assert!(
            result.summary.manifests[0]
                .results
                .iter()
                .all(|update| update.cancellation().unwrap().recovered == recovered)
        );
    }
}
fn update(
    result: &mut OrchestratorResult,
    path: &Path,
    language: Language,
    before: &str,
    package: &str,
) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, before).unwrap();
    let mut manifest = ManifestUpdateResult::new(path, language);
    manifest.add_result(UpdateResult::update(
        Dependency::new(
            package,
            VersionSpec::new(VersionSpecKind::Exact, "1.0.0", "1.0.0"),
            false,
            language,
        ),
        "2.0.0",
    ));
    let write = ManifestWriter::new(false)
        .apply_updates(&manifest, parser_for(path, language).as_ref())
        .unwrap();
    assert!(write.file_modified, "{:?}", write.errors);
    result.write_results.push(write);
    result.summary.add_manifest(manifest);
}
fn node(result: &mut OrchestratorResult, directory: &Path) {
    update(
        result,
        &directory.join("package.json"),
        Language::Node,
        "{\"dependencies\":{\"example\":\"1.0.0\"}}\n",
        "example",
    );
}
fn job(directory: &Path, language: Language, manifests: &[PathBuf]) -> super::super::InstallJob {
    super::super::InstallJob {
        directory: identity(directory),
        language,
        manifests: manifests.into(),
        scope: Ok(InstallScope::Full),
        policy: Ok(AgePolicy {
            min_age: None,
            evaluated_at: chrono::Utc::now(),
            exemptions: Default::default(),
        }),
    }
}
fn plan(jobs: Vec<super::super::InstallJob>) -> InstallPlan {
    InstallPlan {
        jobs,
        wrapper_updates: vec![],
        node_audits: vec![],
        baselines: BTreeMap::new(),
    }
}
fn failure(command: &PreparedInstall) -> InstallResult {
    InstallResult::failure(
        command.language,
        command.argv.join(" "),
        String::new(),
        "simulated failure".into(),
    )
}
fn success(command: &PreparedInstall) -> InstallResult {
    InstallResult::success(
        command.language,
        command.argv.join(" "),
        String::new(),
        String::new(),
    )
}

#[test]
fn pnpm_pin_baseline_rejects_lock_changes_before_and_after_preparing_the_install() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let lock = directory.join("pnpm-lock.yaml");
    let mut result = result();
    node(&mut result, directory);
    fs::write(&lock, "initial lock").unwrap();
    let plan = plan(vec![job(
        directory,
        Language::Node,
        &[directory.join("package.json")],
    )]);
    let baseline = crate::node_lock::PinBaseline {
        directory: directory.into(),
        snapshot: Ok(Some((b"initial lock".to_vec(), Default::default()))),
    };
    let tx = InstallTransactions::begin(&plan, &result, directory);
    assert!(tx.checked_pin_baseline(&baseline).unwrap().is_some());
    fs::write(&lock, "edited lock").unwrap();
    assert!(tx.checked_pin_baseline(&baseline).is_err());
    let tx = InstallTransactions::begin(&plan, &result, directory);
    assert!(tx.checked_pin_baseline(&baseline).is_err());
    assert_eq!(fs::read_to_string(lock).unwrap(), "edited lock");
}

#[test]
fn unchanged_mise_pin_syncs_package_manager_and_recovers_on_install_failure() {
    for manager in ["npm", "pnpm", "yarn", "bun"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mise = root.join("mise.toml");
        let package = root.join("package.json");
        let config = format!("[tools]\n{manager} = '1.4.5'\n");
        let original = format!(r#"{{"packageManager":"{manager}@1.4.3"}}"#);
        fs::write(&mise, &config).unwrap();
        fs::write(&package, &original).unwrap();
        let child = root.join("app");
        fs::create_dir(&child).unwrap();
        let child_package = child.join("package.json");
        fs::write(&child_package, &original).unwrap();
        let mut pins = crate::manifest::capture_package_manager_pins([root, &child].into_iter());
        pins.inherited.insert(mise.clone(), vec![child]);
        let mut result = result();
        let mut manifest = ManifestUpdateResult::new(&mise, Language::Mise);
        let dep = parser_for(&mise, Language::Mise)
            .parse(&config)
            .unwrap()
            .remove(0);
        manifest.add_result(UpdateResult::skip_already_latest(dep));
        result.summary.add_manifest(manifest);
        for dry_run in [true, false] {
            result.write_results = ManifestWriter::new(dry_run).apply_scoped_updates(
                &result.summary.manifests,
                parser_for,
                &BTreeSet::new(),
                &detect_manifests(root),
                &pins,
                None,
            );
            assert_eq!(result.package_manager_syncs().count(), 2);
            for sync in result.package_manager_syncs() {
                assert_eq!(sync.to, format!("{manager}@1.4.5"));
            }
            assert_eq!(fs::read_to_string(&mise).unwrap(), config);
            assert!(!result.write_results[0].file_modified);
            if dry_run {
                assert_eq!(fs::read_to_string(&package).unwrap(), original);
                assert_eq!(fs::read_to_string(&child_package).unwrap(), original);
            }
        }
        assert_eq!(
            fs::read_to_string(&child_package).unwrap(),
            original.replace("1.4.3", "1.4.5")
        );
        assert_eq!(
            fs::read_to_string(&package).unwrap(),
            original.replace("1.4.3", "1.4.5")
        );
        let mut args =
            crate::cli::CliArgs::parse_from(["depup", "--install", "--mise", "--no-age"]);
        args.path = root.into();
        let orchestrator = crate::orchestrator::Orchestrator::new(args).unwrap();
        let plan = InstallPlan::new(&orchestrator, &result, &None, root);
        assert_eq!(plan.jobs.len(), 1);
        assert_eq!(
            super::managers::updated_declarations(&result)[0].manager,
            manager
        );
        let mut tx = InstallTransactions::begin(&plan, &result, root);
        tx.execute(|command| {
            InstallResult::failure(
                command.language,
                "mise install".into(),
                String::new(),
                "failed".into(),
            )
        });
        let report = tx.rollback();
        assert!(report.has_install_failures());
        report.mark_result(&mut result);
        assert_eq!(result.package_manager_syncs().count(), 0);
        assert_eq!(fs::read_to_string(&package).unwrap(), original);
        assert_eq!(fs::read_to_string(&child_package).unwrap(), original);
    }
}

#[test]
fn mise_package_manager_and_node_dependency_writes_share_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let mise = directory.join("mise.toml");
    let package = directory.join("package.json");
    let lock = directory.join("package-lock.json");
    let mise_before = "[tools]\nnpm = '1.0.0'\n";
    let package_before = r#"{"packageManager":"npm@1.0.0","dependencies":{"example":"1.0.0"}}"#;
    let mut result = result();

    for (path, language, content) in [
        (&package, Language::Node, package_before),
        (&mise, Language::Mise, mise_before),
    ] {
        fs::write(path, content).unwrap();
        let mut manifest = ManifestUpdateResult::new(path, language);
        let dependency = parser_for(path, language).parse(content).unwrap().remove(0);
        manifest.add_result(UpdateResult::update(dependency, "2.0.0"));
        result.summary.add_manifest(manifest);
    }
    fs::write(&lock, "{}").unwrap();
    result.write_results = ManifestWriter::new(false).apply_scoped_updates(
        &result.summary.manifests,
        parser_for,
        &BTreeSet::new(),
        &detect_manifests(directory),
        &crate::manifest::capture_package_manager_pins(std::iter::once(directory)),
        None,
    );
    assert_eq!(
        fs::read_to_string(&package).unwrap(),
        package_before.replace("1.0.0", "2.0.0")
    );

    let plan = plan(vec![
        job(directory, Language::Node, std::slice::from_ref(&package)),
        job(directory, Language::Mise, std::slice::from_ref(&mise)),
    ]);
    let mut tx = InstallTransactions::begin(&plan, &result, directory);
    assert_eq!(tx.units.len(), 1);
    let mut calls = Vec::new();
    let mut runner = |command: &PreparedInstall| {
        calls.push(command.argv[..2].join(" "));
        if command.argv[..2] == ["mise", "ls"] {
            // 更新した npm の宣言がこのディレクトリで使われないときは、起動時の npm のまま動かす
            return InstallResult::success(
                command.language,
                command.argv.join(" "),
                "{}".into(),
                String::new(),
            );
        }
        if command.language == Language::Node {
            // Node のコマンドが成功しても packageManager の固定版が書き換わることがある。
            let contents = fs::read_to_string(&package).unwrap();
            fs::write(&package, contents.replace("npm@2.0.0", "npm@1.0.0")).unwrap();
        }
        success(command)
    };
    tx.execute_linked_mise(&mut runner);
    tx.execute(runner);
    assert_eq!(calls, ["mise install", "mise ls", "npm install"]);
    let report = tx.rollback();
    assert!(report.has_install_failures());
    report.mark_summary(&mut result.summary);
    assert_eq!(result.summary.total_updates(), 0);
    assert_eq!(result.package_manager_syncs().count(), 0);
    assert_eq!(fs::read_to_string(&package).unwrap(), package_before);
    assert_eq!(fs::read_to_string(&mise).unwrap(), mise_before);
}

#[test]
fn uv_install_normalizes_transient_cutoff_without_changing_the_resolution() {
    for workspace in [false, true] {
        for native in [
            "",
            "exclude-newer = '2026-09-01T00:00:00Z'\n",
            "exclude-newer = '0001-01-01T00:00:00Z'\nexclude-newer-span = 'P30D'\n",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let directory = temp.path();
            let member = directory.join("packages/member");
            let selected = if workspace {
                member.as_path()
            } else {
                directory
            };
            let mut result = result();
            let manifest = selected.join("pyproject.toml");
            update(
                &mut result,
                &manifest,
                Language::Python,
                "[project]\nname = 'example'\nversion = '0.1.0'\ndependencies = ['example==1.0.0']\n",
                "example",
            );
            if workspace {
                fs::write(
                    directory.join("pyproject.toml"),
                    "[tool.uv.workspace]\nmembers = ['packages/*']\n",
                )
                .unwrap();
            }
            let lock = directory.join("uv.lock");
            fs::write(&lock, "# old lock\n").unwrap();
            // メンバー内の lock で uv を選ぶが、実際の lock はワークスペースが持つ。
            if workspace {
                fs::write(selected.join("uv.lock"), "# unrelated member lock\n").unwrap();
            }
            let mut install = job(selected, Language::Python, std::slice::from_ref(&manifest));
            install.policy.as_mut().unwrap().min_age =
                Some(std::time::Duration::from_secs(604_800));
            let plan = plan(vec![install]);
            let mut tx = InstallTransactions::begin(&plan, &result, directory);
            let packages = "[[package]]\nname = 'example'\nversion = '2.0.0'\nsource = { registry = 'https://pypi.org/simple' }\n";
            let normalized =
                format!("version = 1\n[options]\n{native}resolution-mode = 'highest'\n{packages}");
            let mut calls = Vec::new();
            tx.execute(|command| {
                calls.push(command.argv.clone());
                if calls.len() == 1 {
                    assert_eq!(command.argv[1], "lock");
                    assert!(command.argv.iter().any(|arg| arg == "--exclude-newer"));
                    fs::write(&lock, format!("version = 1\n[options]\nexclude-newer = '2026-10-01T00:00:00Z'\nresolution-mode = 'highest'\n{packages}")).unwrap();
                } else if calls.len() == 2 {
                    assert_eq!(command.argv, ["uv", "lock"]);
                    fs::write(&lock, &normalized).unwrap();
                } else {
                    assert_eq!(command.argv, ["uv", "sync", "--locked"]);
                    assert_eq!(fs::read_to_string(&lock).unwrap(), normalized);
                }
                success(command)
            });
            let report = tx.rollback();
            assert!(!report.has_failures());
            assert_eq!(calls.len(), 3);
            assert_eq!(fs::read_to_string(&lock).unwrap(), normalized);
            assert!(fs::read_to_string(manifest).unwrap().contains("2.0.0"));
            if workspace {
                assert_eq!(
                    fs::read_to_string(selected.join("uv.lock")).unwrap(),
                    "# unrelated member lock\n"
                );
            }
        }
    }
}

#[test]
fn uv_normalization_failure_restores_files_before_syncing() {
    for failure_kind in [
        "command",
        "version",
        "source",
        "metadata",
        "package-policy",
        "artifact",
        "invalid",
        "missing",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let mut result = result();
        let manifest = directory.join("pyproject.toml");
        let original =
            "[project]\nname = 'example'\nversion = '0.1.0'\ndependencies = ['example==1.0.0']\n";
        update(
            &mut result,
            &manifest,
            Language::Python,
            original,
            "example",
        );
        let lock = directory.join("uv.lock");
        fs::write(&lock, "# original lock\n").unwrap();
        let mut install = job(directory, Language::Python, std::slice::from_ref(&manifest));
        install.policy.as_mut().unwrap().min_age = Some(std::time::Duration::from_secs(604_800));
        let plan = plan(vec![install]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let filtered = "version = 1\n[options]\nexclude-newer = '2026-10-01T00:00:00Z'\nexclude-newer-package = { other = false }\n[[package]]\nname = 'example'\nversion = '2.0.0'\nsource = { registry = 'https://pypi.org/simple' }\n";
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            assert_eq!(
                command.argv[1], "lock",
                "sync must not run after {failure_kind}"
            );
            if calls == 1 {
                fs::write(&lock, filtered).unwrap();
            } else {
                match failure_kind {
                    "command" => return failure(command),
                    "version" => fs::write(&lock, filtered.replace("2.0.0", "3.0.0")).unwrap(),
                    "source" => {
                        fs::write(&lock, filtered.replace("pypi.org", "packages.example.com"))
                            .unwrap()
                    }
                    "metadata" => {
                        fs::write(&lock, filtered.replace("version = 1", "version = 2")).unwrap()
                    }
                    "artifact" => fs::write(&lock, format!("{filtered}wheels = [{{ url = 'https://files.example.com/new.whl', upload-time = '2026-10-20T00:00:00Z' }}]\n")).unwrap(),
                    "package-policy" => fs::write(
                        &lock,
                        filtered.replace("other = false", "other = '2026-09-01'"),
                    )
                    .unwrap(),
                    "invalid" => fs::write(&lock, "not valid TOML").unwrap(),
                    "missing" => fs::remove_file(&lock).unwrap(),
                    _ => unreachable!(),
                }
            }
            success(command)
        });
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        assert!(report.has_install_failures(), "{failure_kind}");
        assert_eq!(calls, 2);
        assert_eq!(fs::read_to_string(&lock).unwrap(), "# original lock\n");
        assert_eq!(fs::read_to_string(&manifest).unwrap(), original);
        assert_eq!(result.summary.total_failed(), 1);
        if failure_kind == "artifact" {
            let reason = result.summary.manifests[0].results[0]
                .write_error()
                .unwrap();
            assert!(reason.contains("example 2.0.0"), "{reason}");
            assert!(
                reason.contains("files may have been uploaded after the cutoff"),
                "{reason}"
            );
        }
    }
}

/// Poetry 1.8 以降は lock の不一致で `poetry install` が失敗するので、install の前に版を
/// 確かめ、lock 済みの版を保つ引数で lock を更新する (#87)
#[test]
fn poetry_install_refreshes_the_lock_for_the_detected_version_first() {
    for (version, lock_args) in [
        ("Poetry (version 2.1.3)\n", vec!["poetry", "lock"]),
        (
            "Poetry (version 1.8.5)\n",
            vec!["poetry", "lock", "--no-update"],
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let mut result = result();
        let manifest = directory.join("pyproject.toml");
        update(
            &mut result,
            &manifest,
            Language::Python,
            "[project]\nname = 'example'\nversion = '0.1.0'\ndependencies = ['example==1.0.0']\n",
            "example",
        );
        let lock = directory.join("poetry.lock");
        fs::write(&lock, "# original lock\n").unwrap();
        let plan = plan(vec![job(
            directory,
            Language::Python,
            std::slice::from_ref(&manifest),
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let mut calls = Vec::new();
        tx.execute(|command| {
            calls.push(command.argv.clone());
            match command.argv[1].as_str() {
                "--version" => InstallResult::success(
                    command.language,
                    command.argv.join(" "),
                    version.into(),
                    String::new(),
                ),
                "lock" => {
                    fs::write(&lock, "# refreshed lock\n").unwrap();
                    success(command)
                }
                _ => success(command),
            }
        });
        let report = tx.rollback();
        assert!(!report.has_failures(), "{version}");
        assert_eq!(
            calls,
            [
                vec!["poetry", "--version"],
                lock_args,
                vec!["poetry", "install"]
            ],
            "{version}"
        );
        assert_eq!(fs::read_to_string(&lock).unwrap(), "# refreshed lock\n");
    }
}

/// 版を確かめられない、または lock の更新に失敗したら、install を実行せずに戻す (#87)
#[test]
fn poetry_version_or_lock_failure_restores_files_without_installing() {
    for failure_kind in ["version-command", "version-output", "lock"] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let mut result = result();
        let manifest = directory.join("pyproject.toml");
        let original =
            "[project]\nname = 'example'\nversion = '0.1.0'\ndependencies = ['example==1.0.0']\n";
        update(
            &mut result,
            &manifest,
            Language::Python,
            original,
            "example",
        );
        let lock = directory.join("poetry.lock");
        fs::write(&lock, "# original lock\n").unwrap();
        let plan = plan(vec![job(
            directory,
            Language::Python,
            std::slice::from_ref(&manifest),
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let mut calls = Vec::new();
        tx.execute(|command| {
            calls.push(command.argv[1].clone());
            let output = |stdout: &str| {
                InstallResult::success(
                    command.language,
                    command.argv.join(" "),
                    stdout.into(),
                    String::new(),
                )
            };
            match (failure_kind, command.argv[1].as_str()) {
                ("version-command", "--version") => failure(command),
                ("version-output", "--version") => output("Poetry (version unknown)"),
                (_, "--version") => output("Poetry (version 2.1.3)"),
                ("lock", "lock") => {
                    fs::write(&lock, "# partially written lock\n").unwrap();
                    failure(command)
                }
                _ => success(command),
            }
        });
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        assert!(report.has_install_failures(), "{failure_kind}");
        assert!(
            !calls.iter().any(|call| call == "install"),
            "{failure_kind}: {calls:?}"
        );
        assert_eq!(fs::read_to_string(&lock).unwrap(), "# original lock\n");
        assert_eq!(fs::read_to_string(&manifest).unwrap(), original);
        assert_eq!(result.summary.total_failed(), 1);
        if failure_kind == "version-output" {
            let reason = result.summary.manifests[0].results[0]
                .write_error()
                .unwrap();
            assert!(
                reason.contains("Cannot determine the Poetry version"),
                "{reason}"
            );
        }
    }
}

#[test]
#[ignore = "requires uv and a local Python interpreter; runs offline"]
fn uv_real_install_leaves_a_lock_usable_with_native_settings() {
    use std::process::Command;
    for native in [
        "",
        "exclude-newer = '2026-08-01T00:00:00Z'\n",
        "exclude-newer = '30 days'\n",
        "exclude-newer = false\n",
        "exclude-newer-package = { unused = false }\n",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("project");
        let home = temp.path().join("home");
        fs::create_dir_all(&directory).unwrap();
        fs::create_dir_all(&home).unwrap();
        let manifest = directory.join("pyproject.toml");
        fs::write(&manifest, "[project]\nname = 'example'\nversion = '1.0.0'\nrequires-python = '>=3.11'\ndependencies = []\n").unwrap();
        fs::write(directory.join("uv.toml"), native).unwrap();
        let invoke = |args: &[String]| {
            Command::new("uv")
                .args(args)
                .current_dir(&directory)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", &home)
                .env("APPDATA", &home)
                .env("UV_CACHE_DIR", temp.path().join("cache"))
                .env("UV_OFFLINE", "1")
                .env("UV_PYTHON_DOWNLOADS", "never")
                .output()
                .unwrap()
        };
        let baseline = invoke(&["lock".into()]);
        assert!(baseline.status.success(), "{baseline:?}");
        let original_lock = fs::read_to_string(directory.join("uv.lock")).unwrap();
        let mut install = job(&directory, Language::Python, &[manifest]);
        install.policy.as_mut().unwrap().min_age = Some(std::time::Duration::from_secs(60 * 86400));
        let plan = plan(vec![install]);
        let mut tx = InstallTransactions::begin(&plan, &result(), &directory);
        tx.execute(|command| {
            let output = invoke(&command.argv[1..]);
            InstallResult {
                language: command.language,
                command: command.argv.join(" "),
                success: output.status.success(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            }
        });
        let report = tx.rollback();
        let mut diagnostic = vec![];
        report.print(&mut diagnostic, false).unwrap();
        assert!(
            !report.has_failures(),
            "{}",
            String::from_utf8_lossy(&diagnostic)
        );
        assert_eq!(
            fs::read_to_string(directory.join("uv.lock")).unwrap(),
            original_lock
        );
        let checked = invoke(&["lock".into(), "--check".into()]);
        assert!(checked.status.success(), "{native}: {checked:?}");
        let synced = invoke(&["sync".into(), "--locked".into()]);
        assert!(synced.status.success(), "{native}: {synced:?}");
    }
}

#[test]
fn line_ending_write_failure_is_reported_and_keeps_the_adopted_bytes() {
    for audit in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let mut result = result();
        node(&mut result, directory);
        let manifest = directory.join("package.json");
        let lock = directory.join("package-lock.json");
        fs::write(&lock, "old lock\n").unwrap();
        let writable = fs::metadata(&lock).unwrap().permissions();
        let mut readonly = writable.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&lock, readonly.clone()).unwrap();
        // 特権で動く Unix プロセスは読み取り専用のファイルにも書き込める。
        let protected = fs::OpenOptions::new().write(true).open(&lock).is_err();
        if !audit {
            fs::set_permissions(&lock, writable.clone()).unwrap();
        }
        if !protected {
            fs::set_permissions(&lock, writable).unwrap();
            continue;
        }
        let plan = plan(vec![job(
            directory,
            Language::Node,
            std::slice::from_ref(&manifest),
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let after = b"new lock\r\n";
        if audit {
            tx.execute(success);
            fs::set_permissions(&lock, writable.clone()).unwrap();
            fs::write(&lock, after).unwrap();
            fs::set_permissions(&lock, readonly).unwrap();
            let error = tx
                .accept_audit_lock(&lock, b"old lock\n", after)
                .unwrap_err();
            assert!(
                error.contains("Cannot preserve lockfile line endings"),
                "{error}"
            );
        } else {
            tx.execute(|command| {
                fs::write(&lock, after).unwrap();
                fs::set_permissions(&lock, readonly.clone()).unwrap();
                success(command)
            });
            assert!(tx.pending_report().has_install_failures());
        }
        assert_eq!(fs::read(&lock).unwrap(), after);
        assert_eq!(
            tx.files[&identity(&lock)].expected.bytes.as_deref(),
            Some(after.as_slice())
        );
        // Windows でも一時ディレクトリを削除できるよう権限を戻す。
        fs::set_permissions(&lock, writable).unwrap();
    }
}

#[test]
fn failed_install_restores_original_bytes_after_newline_preservation() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let mut result = result();
    node(&mut result, directory);
    let manifest = directory.join("package.json");
    let lock = directory.join("package-lock.json");
    fs::write(&lock, "old lock\n").unwrap();
    let original = result.write_results[0]
        .journal
        .as_ref()
        .unwrap()
        .before
        .clone();
    let plan = plan(vec![job(
        directory,
        Language::Node,
        std::slice::from_ref(&manifest),
    )]);
    let mut tx = InstallTransactions::begin(&plan, &result, directory);
    tx.execute(|command| {
        fs::write(
            &manifest,
            "{\r\n  \"dependencies\": {\"example\":\"2.0.0\"}\r\n}\r\n",
        )
        .unwrap();
        fs::write(&lock, "new lock\r\n").unwrap();
        failure(command)
    });
    assert_eq!(fs::read(&lock).unwrap(), b"new lock\n");
    let report = tx.rollback();
    assert!(report.has_install_failures());
    assert_eq!(fs::read(&lock).unwrap(), b"old lock\n");
    assert_eq!(fs::read(&manifest).unwrap(), original);
}

#[test]
fn cargo_install_and_age_audit_preserve_each_files_line_endings() {
    for newline in ["\n", "\r\n"] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let manifest = directory.join("Cargo.toml");
        let lock = directory.join("Cargo.lock");
        let mut result = result();
        let original = "[package]\nname = \"example\"\nversion = \"0.1.0\"\n[dependencies]\nexample = \"=1.0.0\"\n".replace('\n', newline);
        update(&mut result, &manifest, Language::Rust, &original, "example");
        let written = original.replace("=1.0.0", "=2.0.0");
        assert_eq!(fs::read(&manifest).unwrap(), written.as_bytes());
        fs::create_dir(directory.join("src")).unwrap();
        fs::write(directory.join("src/lib.rs"), "").unwrap();
        fs::write(&lock, "version = 4\n".replace('\n', newline)).unwrap();
        let plan = plan(vec![job(
            directory,
            Language::Rust,
            std::slice::from_ref(&manifest),
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let other = if newline == "\n" { "\r\n" } else { "\n" };
        let installed = format!("# installed{other}version = 4{other}");
        assert_eq!(tx.commands().count(), 1);
        tx.execute(|command| {
            fs::write(&lock, &installed).unwrap();
            success(command)
        });
        let expected = format!("# installed{newline}version = 4{newline}");
        assert_eq!(fs::read(&lock).unwrap(), expected.as_bytes());
        tx.check_lock(&lock, Some(expected.as_bytes())).unwrap();
        // 監査対象の Cargo コマンドが lock をもう一度書き換える場合がある。
        let audited = format!("# audited{other}version = 4{other}");
        fs::write(&lock, &audited).unwrap();
        tx.accept_audit_lock(&lock, expected.as_bytes(), audited.as_bytes())
            .unwrap();
        let expected = format!("# audited{newline}version = 4{newline}");
        assert_eq!(fs::read(&lock).unwrap(), expected.as_bytes());
        tx.check_lock(&lock, Some(expected.as_bytes())).unwrap();
        assert!(!tx.rollback().has_failures());
        assert_eq!(fs::read(&manifest).unwrap(), written.as_bytes());
    }
}

#[test]
fn mise_platform_repair_preserves_manifest_and_lock_line_endings_independently() {
    for (manifest_newline, lock_newline) in [("\n", "\r\n"), ("\r\n", "\n")] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let manifest = directory.join("mise.toml");
        let lock = directory.join("mise.lock");
        let mut result = result();
        let original = "[tools]\nnode = \"1.0.0\"\n".replace('\n', manifest_newline);
        update(&mut result, &manifest, Language::Mise, &original, "node");
        let platforms = ["linux-x64", "windows-x64"];
        fs::write(
            &lock,
            platform_lock("1.0.0", &platforms).replace('\n', lock_newline),
        )
        .unwrap();
        let plan = plan(vec![job(
            directory,
            Language::Mise,
            std::slice::from_ref(&manifest),
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let other = if lock_newline == "\n" { "\r\n" } else { "\n" };
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            let targets = if calls == 1 { &[][..] } else { &platforms[..] };
            fs::write(&lock, platform_lock("2.0.0", targets).replace('\n', other)).unwrap();
            success(command)
        });
        assert_eq!(calls, 2);
        assert!(!tx.rollback().has_failures());
        assert_eq!(
            fs::read(&manifest).unwrap(),
            original.replace("1.0.0", "2.0.0").as_bytes()
        );
        assert_eq!(
            fs::read(&lock).unwrap(),
            platform_lock("2.0.0", &platforms)
                .replace('\n', lock_newline)
                .as_bytes()
        );
    }
}

fn platform_lock(version: &str, platforms: &[&str]) -> String {
    let mut lock = format!(
        "lockfile_version = 2\n[[tools.node]]\nversion = \"{version}\"\nbackend = \"core:node\"\nspecifiers = [\"{version}\"]\n"
    );
    for platform in platforms {
        lock.push_str(&format!(
            "[tools.node.\"platforms.{platform}\"]\nurl = \"https://example.com/node-{version}-{platform}\"\nchecksum = \"sha256:example\"\n"
        ));
    }
    lock
}

#[test]
fn mise_install_repairs_lost_platforms_with_the_prepared_environment() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let manifest = directory.join("mise.toml");
    let lock = directory.join("mise.lock");
    let mut result = result();
    update(
        &mut result,
        &manifest,
        Language::Mise,
        "[tools]\nnode = \"1.0.0\"\n",
        "node",
    );
    let platforms = ["linux-x64", "macos-arm64", "windows-x64"];
    fs::write(&lock, platform_lock("1.0.0", &platforms)).unwrap();
    let mut job = job(directory, Language::Mise, &[manifest]);
    job.policy.as_mut().unwrap().min_age = Some(std::time::Duration::from_secs(14 * 86400));
    let plan = plan(vec![job]);
    let mut tx = InstallTransactions::begin(&plan, &result, directory);
    let prepared = tx.commands().next().unwrap().clone();
    let mut calls = 0;
    tx.execute(|command| {
        calls += 1;
        if calls == 1 {
            fs::write(&lock, platform_lock("2.0.0", &[])).unwrap();
        } else {
            assert_eq!(
                command.argv,
                [
                    "mise",
                    "lock",
                    "--platform",
                    "linux-x64,macos-arm64,windows-x64",
                    "--",
                    "node"
                ]
            );
            assert_eq!(command.program, prepared.program);
            assert_eq!(command.env, prepared.env);
            fs::write(&lock, platform_lock("2.0.0", &platforms)).unwrap();
        }
        success(command)
    });
    assert_eq!(calls, 2);
    assert!(!tx.rollback().has_failures());
    assert_eq!(
        fs::read_to_string(lock).unwrap(),
        platform_lock("2.0.0", &platforms)
    );
}

#[test]
fn mise_platform_repair_failures_restore_manifests_locks_and_new_sidecars() {
    for outcome in [
        "nonzero",
        "missing",
        "empty",
        "format",
        "version",
        "other-tool",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let manifest = directory.join("mise.toml");
        let lock = directory.join("mise.lock");
        let original_manifest = "[tools]\nnode = \"1.0.0\"\n";
        let original_lock = platform_lock("1.0.0", &["linux-x64"]);
        let mut result = result();
        update(
            &mut result,
            &manifest,
            Language::Mise,
            original_manifest,
            "node",
        );
        fs::write(&lock, &original_lock).unwrap();
        let plan = plan(vec![job(
            directory,
            Language::Mise,
            std::slice::from_ref(&manifest),
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let sidecar = directory.join(".mise/locks/example/2.0.0/package.json");
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            if calls == 1 {
                fs::write(&lock, platform_lock("2.0.0", &[])).unwrap();
                return success(command);
            }
            fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
            fs::write(&sidecar, "{}").unwrap();
            let repaired = match outcome {
                "missing" => platform_lock("2.0.0", &[]),
                "empty" => platform_lock("2.0.0", &["linux-x64"])
                    .replace(
                        "url = \"https://example.com/node-2.0.0-linux-x64\"",
                        "url = \"\"",
                    )
                    .replace("checksum = \"sha256:example\"", "checksum = \"\""),
                "format" => platform_lock("2.0.0", &["linux-x64"])
                    .replace("lockfile_version = 2", "lockfile_version = 3"),
                "version" => platform_lock("3.0.0", &["linux-x64"]),
                "other-tool" => format!(
                    "{}\n[[tools.python]]\nversion = \"3.0.0\"\n",
                    platform_lock("2.0.0", &["linux-x64"])
                ),
                _ => platform_lock("2.0.0", &["linux-x64"]),
            };
            fs::write(&lock, repaired).unwrap();
            if outcome == "nonzero" {
                failure(command)
            } else {
                success(command)
            }
        });
        assert_eq!(calls, 2, "{outcome}");
        let report = tx.rollback();
        assert!(report.has_failures(), "{outcome}");
        assert_eq!(
            fs::read_to_string(&manifest).unwrap(),
            original_manifest,
            "{outcome}"
        );
        assert_eq!(
            fs::read_to_string(&lock).unwrap(),
            original_lock,
            "{outcome}"
        );
        assert!(!sidecar.exists(), "{outcome}");
    }
}

#[test]
fn mise_platform_preservation_skips_complete_new_and_empty_locks() {
    for initial in [
        None,
        Some(String::new()),
        Some(platform_lock("1.0.0", &["linux-x64"])),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let manifest = directory.join("mise.toml");
        let lock = directory.join("mise.lock");
        let mut result = result();
        update(
            &mut result,
            &manifest,
            Language::Mise,
            "[tools]\nnode = \"1.0.0\"\n",
            "node",
        );
        if let Some(initial) = &initial {
            fs::write(&lock, initial).unwrap();
        }
        let plan = plan(vec![job(directory, Language::Mise, &[manifest])]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            fs::write(&lock, platform_lock("2.0.0", &["linux-x64"])).unwrap();
            success(command)
        });
        assert_eq!(calls, 1);
        assert!(!tx.rollback().has_failures());
    }
}

#[test]
fn mise_install_preserves_tools_declared_only_by_a_task() {
    for (task, declared) in [
        ("tools.node = \"1.0.0\"", true),
        ("description = \"node\"", false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let manifest = directory.join("mise.toml");
        let lock = directory.join("mise.lock");
        let before = format!(
            "[tools]\npython = \"1.0.0\"\n[tasks.build]\n{task}\nrun = \"node --version\"\n"
        );
        let mut result = result();
        update(&mut result, &manifest, Language::Mise, &before, "python");
        let locked = platform_lock("1.0.0", &["linux-x64", "windows-x64"]);
        fs::write(&lock, &locked).unwrap();
        let plan = plan(vec![job(
            directory,
            Language::Mise,
            std::slice::from_ref(&manifest),
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            success(command)
        });
        assert_eq!(calls, usize::from(declared));
        assert_eq!(tx.rollback().has_failures(), !declared);
        assert_eq!(fs::read_to_string(&lock).unwrap(), locked);
        let version = if declared { "2.0.0" } else { "1.0.0" };
        assert!(
            fs::read_to_string(&manifest)
                .unwrap()
                .contains(&format!("python = \"{version}\""))
        );
    }
}

#[test]
fn mise_install_rejects_lock_format_changes_before_platform_repair() {
    for old_format in [Some(2), None] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let manifest = directory.join("mise.toml");
        let lock = directory.join("mise.lock");
        let mut result = result();
        update(
            &mut result,
            &manifest,
            Language::Mise,
            "[tools]\nnode = \"1.0.0\"\n",
            "node",
        );
        let initial = if old_format.is_some() {
            platform_lock("1.0.0", &["linux-x64"])
        } else {
            platform_lock("1.0.0", &["linux-x64"]).replace("lockfile_version = 2\n", "")
        };
        fs::write(&lock, &initial).unwrap();
        let plan = plan(vec![job(directory, Language::Mise, &[manifest])]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            fs::write(
                &lock,
                platform_lock("2.0.0", &[]).replace("lockfile_version = 2", "lockfile_version = 3"),
            )
            .unwrap();
            success(command)
        });
        assert_eq!(calls, 1);
        assert!(tx.rollback().has_failures());
        assert_eq!(fs::read_to_string(lock).unwrap(), initial);
    }
}

#[test]
fn mise_repairs_each_tools_own_platform_set() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let manifest = directory.join("mise.toml");
    let lock = directory.join("mise.lock");
    let mut result = result();
    update(
        &mut result,
        &manifest,
        Language::Mise,
        "[tools]\nnode = \"1.0.0\"\npython = \"1.0.0\"\n",
        "node",
    );
    let combined = |version: &str, node: &[&str], python: &[&str]| {
        format!(
            "{}{}",
            platform_lock(version, node),
            platform_lock(version, python)
                .replace("lockfile_version = 2\n", "")
                .replace("tools.node", "tools.python")
                .replace("core:node", "core:python")
        )
    };
    fs::write(&lock, combined("1.0.0", &["windows-x64"], &["linux-x64"])).unwrap();
    let plan = plan(vec![job(directory, Language::Mise, &[manifest])]);
    let mut tx = InstallTransactions::begin(&plan, &result, directory);
    let mut calls = 0;
    let mut node_platforms = Vec::new();
    let mut python_platforms = Vec::new();
    tx.execute(|command| {
        calls += 1;
        if calls > 1 {
            match command.argv.last().unwrap().as_str() {
                "node" => {
                    assert_eq!(command.argv[3], "windows-x64");
                    node_platforms.push("windows-x64");
                }
                "python" => {
                    assert_eq!(command.argv[3], "linux-x64");
                    python_platforms.push("linux-x64");
                }
                _ => panic!("unexpected tool"),
            }
        }
        fs::write(&lock, combined("2.0.0", &node_platforms, &python_platforms)).unwrap();
        success(command)
    });
    assert_eq!(calls, 3);
    assert!(!tx.rollback().has_failures());
}

#[test]
fn mise_platform_repair_uses_local_environment_and_alternate_contexts() {
    for (config_name, lock_name, expected_flags) in [
        ("mise.local.toml", "mise.local.lock", vec!["--local"]),
        (
            "mise.production.toml",
            "mise.production.lock",
            vec!["--env", "production"],
        ),
        (
            "mise.production.local.toml",
            "mise.production.local.lock",
            vec!["--env", "production", "--local"],
        ),
        (".config/mise/config.toml", ".config/mise/mise.lock", vec![]),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        fs::write(directory.join("mise.toml"), "[tools]\n").unwrap();
        let manifest = directory.join(config_name);
        let lock = directory.join(lock_name);
        let mut result = result();
        update(
            &mut result,
            &manifest,
            Language::Mise,
            "[tools]\nnode = \"1.0.0\"\n",
            "node",
        );
        fs::write(&lock, platform_lock("1.0.0", &["linux-x64"])).unwrap();
        let plan = plan(vec![job(directory, Language::Mise, &[manifest])]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            let platforms = if calls == 1 {
                vec![]
            } else {
                assert_eq!(command.directory, identity(directory), "{config_name}");
                assert_eq!(
                    &command.argv[2..2 + expected_flags.len()],
                    expected_flags,
                    "{config_name}"
                );
                vec!["linux-x64"]
            };
            fs::write(&lock, platform_lock("2.0.0", &platforms)).unwrap();
            success(command)
        });
        assert_eq!(calls, 2, "{config_name}");
        assert!(!tx.rollback().has_failures(), "{config_name}");
    }
}

#[test]
fn mise_platform_repair_follows_monorepo_lock_migration() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let app = directory.join("packages/app");
    fs::write(
        directory.join("mise.toml"),
        "monorepo_root = true\n[monorepo]\nlockfile = true\nconfig_roots = [\"packages/*\"]\n",
    )
    .unwrap();
    let manifest = app.join("mise.toml");
    let old_lock = app.join("mise.lock");
    let shared_lock = directory.join("mise.lock");
    let mut result = result();
    update(
        &mut result,
        &manifest,
        Language::Mise,
        "[tools]\nnode = \"1.0.0\"\n",
        "node",
    );
    fs::write(&old_lock, platform_lock("1.0.0", &["linux-x64"])).unwrap();
    let plan = plan(vec![job(&app, Language::Mise, &[manifest])]);
    let mut tx = InstallTransactions::begin(&plan, &result, directory);
    let mut calls = 0;
    tx.execute(|command| {
        calls += 1;
        let platforms = if calls == 1 {
            fs::remove_file(&old_lock).unwrap();
            vec![]
        } else {
            assert_eq!(command.directory, identity(directory));
            vec!["linux-x64"]
        };
        fs::write(&shared_lock, platform_lock("2.0.0", &platforms)).unwrap();
        success(command)
    });
    assert_eq!(calls, 2);
    assert!(!tx.rollback().has_failures());
    assert!(!old_lock.exists());
    assert_eq!(
        fs::read_to_string(shared_lock).unwrap(),
        platform_lock("2.0.0", &["linux-x64"])
    );
}

#[test]
fn mise_shared_lock_with_root_and_member_tools_uses_root_context() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let app = directory.join("packages/app");
    let manifest = app.join("mise.toml");
    let lock = directory.join("mise.lock");
    fs::write(directory.join("mise.toml"), "monorepo_root = true\n[monorepo]\nlockfile = true\nconfig_roots = [\"packages/*\"]\n[tools]\nnode = \"1.0.0\"\n").unwrap();
    let mut result = result();
    update(
        &mut result,
        &manifest,
        Language::Mise,
        "[tools]\nnode = \"1.0.0\"\n",
        "node",
    );
    fs::write(&lock, platform_lock("1.0.0", &["linux-x64"])).unwrap();
    let plan = plan(vec![job(&app, Language::Mise, &[manifest])]);
    let mut tx = InstallTransactions::begin(&plan, &result, directory);
    let mut calls = 0;
    tx.execute(|command| {
        calls += 1;
        let platforms = if calls == 1 {
            vec![]
        } else {
            assert_eq!(command.directory, identity(directory));
            vec!["linux-x64"]
        };
        fs::write(&lock, platform_lock("2.0.0", &platforms)).unwrap();
        success(command)
    });
    assert_eq!(calls, 2);
    assert!(!tx.rollback().has_failures());
}

#[test]
fn mise_platform_repair_preserves_existing_metadata_and_install_added_platforms() {
    for corruption in ["other-url", "other-platform", "target-url"] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let manifest = directory.join("mise.toml");
        let lock = directory.join("mise.lock");
        let mut result = result();
        let original_manifest = "[tools]\nnode = \"1.0.0\"\npython = \"1.0.0\"\n";
        update(
            &mut result,
            &manifest,
            Language::Mise,
            original_manifest,
            "node",
        );
        let combined = |node: &[&str], python: &[&str], node_version: &str| {
            format!(
                "{}{}",
                platform_lock(node_version, node),
                platform_lock("1.0.0", python)
                    .replace("lockfile_version = 2\n", "")
                    .replace("tools.node", "tools.python")
                    .replace("core:node", "core:python")
            )
        };
        let original_lock = combined(&["linux-x64", "macos-arm64"], &["linux-x64"], "1.0.0");
        fs::write(&lock, &original_lock).unwrap();
        let plan = plan(vec![job(
            directory,
            Language::Mise,
            std::slice::from_ref(&manifest),
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            let content = if calls == 1 {
                combined(&["macos-arm64"], &["linux-x64", "windows-x64"], "2.0.0")
            } else {
                let content = combined(
                    &["linux-x64", "macos-arm64"],
                    if corruption == "other-platform" {
                        &["linux-x64"]
                    } else {
                        &["linux-x64", "windows-x64"]
                    },
                    "2.0.0",
                );
                if corruption == "other-url" {
                    content.replace(
                        "https://example.com/node-1.0.0-linux-x64",
                        "https://example.com/wrong-artifact",
                    )
                } else if corruption == "target-url" {
                    content.replace(
                        "https://example.com/node-2.0.0-macos-arm64",
                        "https://example.com/wrong-artifact",
                    )
                } else {
                    content
                }
            };
            fs::write(&lock, content).unwrap();
            success(command)
        });
        assert_eq!(calls, 2, "{corruption}");
        assert!(tx.rollback().has_failures(), "{corruption}");
        assert_eq!(
            fs::read_to_string(lock).unwrap(),
            original_lock,
            "{corruption}"
        );
        assert_eq!(
            fs::read_to_string(manifest).unwrap(),
            original_manifest,
            "{corruption}"
        );
    }
}

#[test]
fn mise_multiple_versions_can_merge_into_one_resolution_with_combined_platforms() {
    for already_complete in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let manifest = directory.join("mise.toml");
        let lock = directory.join("mise.lock");
        fs::write(&manifest, "[tools]\nnode = [\"2.0.0\", \"2.0.0\"]\n").unwrap();
        fs::write(
            &lock,
            format!(
                "{}{}",
                platform_lock("1.0.0", &["linux-x64"]),
                platform_lock("2.0.0", &["windows-x64"]).replace("lockfile_version = 2\n", "")
            ),
        )
        .unwrap();
        let plan = plan(vec![job(directory, Language::Mise, &[manifest])]);
        let mut tx = InstallTransactions::begin(&plan, &result(), directory);
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            let platforms = if calls == 1 && !already_complete {
                vec![]
            } else {
                vec!["linux-x64", "windows-x64"]
            };
            if calls == 2 {
                assert_eq!(
                    command.argv,
                    [
                        "mise",
                        "lock",
                        "--platform",
                        "linux-x64,windows-x64",
                        "--",
                        "node"
                    ]
                );
            }
            fs::write(&lock, platform_lock("2.0.0", &platforms)).unwrap();
            success(command)
        });
        assert_eq!(calls, if already_complete { 1 } else { 2 });
        assert!(!tx.rollback().has_failures());
    }
}

#[test]
fn mise_later_platform_repair_cannot_change_metadata_restored_by_an_earlier_repair() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let manifest = directory.join("mise.toml");
    let lock = directory.join("mise.lock");
    let original_manifest = "[tools]\nnode = \"1.0.0\"\npython = \"1.0.0\"\n";
    let combined = |version: &str, node: &[&str], python: &[&str]| {
        format!(
            "{}{}",
            platform_lock(version, node),
            platform_lock(version, python)
                .replace("lockfile_version = 2\n", "")
                .replace("tools.node", "tools.python")
                .replace("core:node", "core:python")
        )
    };
    let original_lock = combined("1.0.0", &["linux-x64"], &["windows-x64"]);
    let mut result = result();
    update(
        &mut result,
        &manifest,
        Language::Mise,
        original_manifest,
        "node",
    );
    fs::write(&lock, &original_lock).unwrap();
    let plan = plan(vec![job(
        directory,
        Language::Mise,
        std::slice::from_ref(&manifest),
    )]);
    let mut tx = InstallTransactions::begin(&plan, &result, directory);
    let sidecar = directory.join(".mise/locks/example/2.0.0/package.json");
    let mut calls = 0;
    tx.execute(|command| {
        calls += 1;
        let content = match calls {
            1 => combined("2.0.0", &[], &[]),
            2 => {
                assert_eq!(command.argv.last().unwrap(), "node");
                combined("2.0.0", &["linux-x64"], &[])
            }
            3 => {
                assert_eq!(command.argv.last().unwrap(), "python");
                fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
                fs::write(&sidecar, "{}").unwrap();
                combined("2.0.0", &["linux-x64"], &["windows-x64"]).replace(
                    "https://example.com/node-2.0.0-linux-x64",
                    "https://example.com/wrong-artifact",
                )
            }
            _ => panic!("unexpected repair"),
        };
        fs::write(&lock, content).unwrap();
        success(command)
    });
    assert_eq!(calls, 3);
    assert!(tx.rollback().has_failures());
    assert_eq!(fs::read_to_string(manifest).unwrap(), original_manifest);
    assert_eq!(fs::read_to_string(lock).unwrap(), original_lock);
    assert!(!sidecar.exists());
}

#[test]
fn mise_multiple_versions_keep_their_backend_options_and_platform_requirements() {
    for ambiguous in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let manifest = directory.join("mise.toml");
        let lock = directory.join("mise.lock");
        fs::write(&manifest, "[tools]\nnode = [\"2.0.0\", \"4.0.0\"]\n").unwrap();
        let locks = |first: &str, second: &str, platforms: &[&str]| {
            let first = platform_lock(first, platforms).replace(
                "backend = \"core:node\"",
                "backend = \"core:node\"\noptions = { flavor = \"first\" }",
            );
            let second = platform_lock(second, platforms)
                .replace("lockfile_version = 2\n", "")
                .replace(
                    "backend = \"core:node\"",
                    if ambiguous {
                        "backend = \"core:node\"\noptions = { flavor = \"first\" }"
                    } else {
                        "backend = \"core:node\"\noptions = { flavor = \"second\" }"
                    },
                );
            format!("{first}{second}")
        };
        let initial = locks("1.0.0", "3.0.0", &["linux-x64"]);
        fs::write(&lock, &initial).unwrap();
        let plan = plan(vec![job(directory, Language::Mise, &[manifest])]);
        let mut tx = InstallTransactions::begin(&plan, &result(), directory);
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            fs::write(
                &lock,
                locks(
                    "2.0.0",
                    "4.0.0",
                    if calls == 1 { &[] } else { &["linux-x64"] },
                ),
            )
            .unwrap();
            success(command)
        });
        assert_eq!(calls, if ambiguous { 1 } else { 2 });
        assert_eq!(tx.rollback().has_failures(), ambiguous);
        if ambiguous {
            assert_eq!(fs::read_to_string(lock).unwrap(), initial);
        }
    }
}

#[test]
fn npm_scripts_wait_for_the_audited_resolution() {
    for reject in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let mut result = result();
        node(&mut result, directory);
        let lock = directory.join("package-lock.json");
        fs::write(&lock, "original").unwrap();
        let plan = plan(vec![job(
            directory,
            Language::Node,
            &[directory.join("package.json")],
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        tx.stage_npm();
        tx.execute(|command| {
            assert!(command.argv.iter().any(|arg| arg == "--package-lock-only"));
            assert!(command.argv.iter().any(|arg| arg == "--ignore-scripts"));
            fs::write(&lock, "resolved").unwrap();
            success(command)
        });
        if reject {
            tx.fail_holder(&lock, "audit rejected".into());
        }
        let mut installed = false;
        tx.materialize_npm(&mut |command| {
            assert_eq!(command.argv, ["npm", "ci"]);
            installed = true;
            success(command)
        });
        tx.rollback();
        assert_eq!(installed, !reject);
        assert_eq!(
            fs::read_to_string(lock).unwrap(),
            if reject { "original" } else { "resolved" }
        );
    }
}

#[test]
fn failed_node_install_restores_unchanged_partial_deleted_and_new_locks() {
    for change in ["unchanged", "partial", "deleted", "new"] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let mut result = result();
        node(&mut result, directory);
        let lock = directory.join("package-lock.json");
        if change != "new" {
            fs::write(&lock, "original lock\n").unwrap();
        }
        let before = result.write_results[0]
            .journal
            .as_ref()
            .unwrap()
            .before
            .clone();
        let plan = plan(vec![job(
            directory,
            Language::Node,
            &[directory.join("package.json")],
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        tx.execute(|command| {
            match change {
                "partial" | "new" => fs::write(&lock, "partial").unwrap(),
                "deleted" => fs::remove_file(&lock).unwrap(),
                _ => {}
            };
            failure(command)
        });
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        assert_eq!(
            fs::read(directory.join("package.json")).unwrap(),
            before,
            "{change}"
        );
        if change == "new" {
            assert!(!lock.exists());
        } else {
            assert_eq!(fs::read_to_string(lock).unwrap(), "original lock\n");
        }
        assert_eq!(result.summary.total_updates(), 0);
        assert_eq!(result.summary.total_failed(), 1);
        assert!(!result.summary.manifests[0].modified);
        assert!(report.holds(&directory.join("package.json")));
        assert!(report.holds(&directory.join("package-lock.json")));
    }
}

#[test]
fn independent_success_survives_shared_failure_and_remaining_jobs_are_skipped() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("a");
    let b = temp.path().join("b");
    let mut result = result();
    node(&mut result, &a);
    node(&mut result, &b);
    let plan = plan(vec![
        job(&a, Language::Node, &[a.join("package.json")]),
        job(&a, Language::Node, &[a.join("package.json")]),
        job(&b, Language::Node, &[b.join("package.json")]),
    ]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    let mut calls = vec![];
    tx.execute(|command| {
        calls.push(command.directory.clone());
        fs::write(command.directory.join("package-lock.json"), "new lock").unwrap();
        if command.directory == identity(&a) {
            failure(command)
        } else {
            success(command)
        }
    });
    let report = tx.rollback();
    report.mark_summary(&mut result.summary);
    assert_eq!(calls, vec![identity(&a), identity(&b)]);
    assert!(!a.join("package-lock.json").exists());
    assert_eq!(
        fs::read_to_string(b.join("package-lock.json")).unwrap(),
        "new lock"
    );
    assert!(
        fs::read_to_string(b.join("package.json"))
            .unwrap()
            .contains("2.0.0")
    );
    assert_eq!(result.summary.total_updates(), 1);
    assert_eq!(result.summary.total_failed(), 1);
}

#[test]
fn policy_scope_and_snapshot_errors_restore_journals_without_running_that_unit() {
    for error in ["policy", "scope", "snapshot"] {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        let mut result = result();
        node(&mut result, &a);
        node(&mut result, &b);
        let mut broken = job(&a, Language::Node, &[a.join("package.json")]);
        match error {
            "policy" => broken.policy = Err("bad policy".into()),
            "scope" => broken.scope = Err("bad scope".into()),
            _ => fs::create_dir(a.join("package-lock.json")).unwrap(),
        }
        let plan = plan(vec![
            broken,
            job(&b, Language::Node, &[b.join("package.json")]),
        ]);
        let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
        let mut calls = vec![];
        tx.execute(|command| {
            calls.push(command.directory.clone());
            success(command)
        });
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        assert_eq!(calls, vec![identity(&b)], "{error}");
        assert_eq!(result.summary.total_failed(), 1);
        assert!(
            fs::read_to_string(a.join("package.json"))
                .unwrap()
                .contains("1.0.0")
        );
    }
}

#[test]
fn go_pm_rewrite_returns_to_writer_before_and_removes_created_sum() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("go.mod");
    let mut result = result();
    let before = "module example.com/app\n\ngo 1.20\n\nrequire example.com/library v1.0.0\n";
    update(
        &mut result,
        &path,
        Language::Go,
        before,
        "example.com/library",
    );
    let plan = plan(vec![job(
        temp.path(),
        Language::Go,
        std::slice::from_ref(&path),
    )]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    tx.execute(|command| {
        fs::write(&path, "PM rewritten module\n").unwrap();
        fs::write(temp.path().join("go.sum"), "checksum").unwrap();
        failure(command)
    });
    let report = tx.rollback();
    assert!(report.has_failures());
    assert_eq!(fs::read_to_string(path).unwrap(), before);
    assert!(!temp.path().join("go.sum").exists());
}

#[test]
fn external_pm_output_edit_is_preserved_and_backup_contains_writer_before() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("a");
    let b = temp.path().join("b");
    let mut result = result();
    node(&mut result, &a);
    node(&mut result, &b);
    let before = result.write_results[0]
        .journal
        .as_ref()
        .unwrap()
        .before
        .clone();
    fs::write(a.join("package-lock.json"), "old lock").unwrap();
    let plan = plan(vec![
        job(&a, Language::Node, &[a.join("package.json")]),
        job(&b, Language::Node, &[b.join("package.json")]),
    ]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    tx.execute(|command| {
        if command.directory == identity(&a) {
            fs::write(a.join("package.json"), "owned PM rewrite").unwrap();
            fs::write(a.join("package-lock.json"), "owned lock").unwrap();
            failure(command)
        } else {
            fs::write(a.join("package.json"), "external edit").unwrap();
            fs::write(a.join("package-lock.json"), "external lock").unwrap();
            success(command)
        }
    });
    let report = tx.rollback();
    report.mark_summary(&mut result.summary);
    assert_eq!(
        fs::read_to_string(a.join("package.json")).unwrap(),
        "external edit"
    );
    assert_eq!(
        fs::read_to_string(a.join("package-lock.json")).unwrap(),
        "external lock"
    );
    assert!(result.summary.manifests[0].modified);
    assert_eq!(result.summary.total_failed(), 1);
    let FileOutcome::Conflict {
        backup: Ok(backup), ..
    } = &report.units[0].files[&identity(&a.join("package.json"))]
    else {
        panic!("missing conflict")
    };
    assert_eq!(fs::read(backup).unwrap(), before);
    fs::remove_dir_all(backup.parent().unwrap()).unwrap();
    for outcome in report.units[0].files.values() {
        if let FileOutcome::Conflict {
            backup: Ok(path), ..
        } = outcome
        {
            let _ = fs::remove_dir_all(path.parent().unwrap());
        }
    }
}

fn cargo(result: &mut OrchestratorResult, path: &Path, name: &str) {
    fs::create_dir_all(path.parent().unwrap().join("src")).unwrap();
    fs::write(path.parent().unwrap().join("src/lib.rs"), "").unwrap();
    update(
        result,
        path,
        Language::Rust,
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n[dependencies]\nexample = \"1.0.0\"\n"
        ),
        "example",
    );
}

// #330。PATH の再検索では得られない別々の実行ファイルを、準備済みのジョブに持たせる。
#[test]
fn cargo_audit_reuses_the_program_of_the_job_that_owns_the_lock() {
    let temp = tempfile::tempdir().unwrap();
    let mut result = result();
    let mut jobs = Vec::new();
    for name in ["a", "b"] {
        let directory = temp.path().join(name);
        let manifest = directory.join("Cargo.toml");
        cargo(&mut result, &manifest, name);
        let mut install = job(&directory, Language::Rust, &[manifest]);
        install.scope = Ok(InstallScope::CargoFull);
        jobs.push(install);
    }
    let mut tx = InstallTransactions::begin(&plan(jobs), &result, temp.path());
    for task in &mut tx.tasks {
        let command = task.command.as_mut().unwrap().as_mut().unwrap();
        command.program =
            crate::test_support::exec::launchable(&command.directory.join("bin"), "cargo");
    }
    let mut installed = BTreeMap::new();
    tx.execute(|command| {
        installed.insert(command.directory.clone(), command.program.clone());
        success(command)
    });
    assert_eq!(installed.len(), 2);
    for (directory, program) in installed {
        let anchor = tx.cargo_anchor(&directory);
        assert_eq!(anchor.cwd, directory);
        assert_eq!(anchor.program, program);
    }
    // 変更がなく install しなかった lock も、名前だけで起動せず PATH から解決する。
    assert_eq!(
        tx.cargo_anchor(temp.path()).program,
        which::which("cargo").unwrap()
    );
}

#[test]
fn shared_cargo_members_without_a_lock_form_one_failed_unit() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("a");
    let b = temp.path().join("b");
    fs::write(
        temp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    let mut result = result();
    cargo(&mut result, &a.join("Cargo.toml"), "a");
    cargo(&mut result, &b.join("Cargo.toml"), "b");
    let plan = plan(vec![
        job(&a, Language::Rust, &[a.join("Cargo.toml")]),
        job(&b, Language::Rust, &[b.join("Cargo.toml")]),
    ]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    let mut calls = 0;
    tx.execute(|command| {
        calls += 1;
        fs::write(temp.path().join("Cargo.lock"), "partial lock").unwrap();
        failure(command)
    });
    let report = tx.rollback();
    report.mark_summary(&mut result.summary);
    assert_eq!(
        calls,
        1,
        "{:?}",
        report
            .units
            .iter()
            .map(|unit| &unit.reason)
            .collect::<Vec<_>>()
    );
    assert!(!temp.path().join("Cargo.lock").exists());
    assert_eq!(result.summary.total_failed(), 2);
    for path in [a.join("Cargo.toml"), b.join("Cargo.toml")] {
        assert!(fs::read_to_string(path).unwrap().contains("1.0.0"));
    }
}

#[test]
fn tauri_node_and_lock_only_rust_updates_fail_together_in_either_direction() {
    for rust_fails in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let mut result = result();
        node(&mut result, temp.path());
        let rust = temp.path().join("src-tauri");
        fs::create_dir(&rust).unwrap();
        fs::write(
            rust.join("Cargo.toml"),
            "[package]\nname = \"desktop\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::create_dir(rust.join("src")).unwrap();
        fs::write(rust.join("src/lib.rs"), "").unwrap();
        fs::write(rust.join("Cargo.lock"), "original lock").unwrap();
        let mut manifest = ManifestUpdateResult::new(rust.join("Cargo.toml"), Language::Rust);
        let dependency = Dependency::new(
            "example",
            VersionSpec::new(VersionSpecKind::Any, "*", ""),
            false,
            Language::Rust,
        )
        .with_git_source(GitSource::new(
            "https://example.com/library.git",
            crate::domain::GitReference::Branch("main".into()),
        ));
        manifest.add_result(UpdateResult::update(dependency, "newcommit"));
        result.summary.add_manifest(manifest);
        let plan = plan(vec![
            job(
                temp.path(),
                Language::Node,
                &[temp.path().join("package.json")],
            ),
            job(temp.path(), Language::Rust, &[rust.join("Cargo.toml")]),
        ]);
        let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            if command.language == Language::Rust {
                fs::write(rust.join("Cargo.lock"), "new commit").unwrap();
            }
            if (command.language == Language::Rust) == rust_fails {
                failure(command)
            } else {
                success(command)
            }
        });
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        assert_eq!(
            calls,
            if rust_fails { 2 } else { 1 },
            "{:?}",
            report
                .units
                .iter()
                .map(|unit| &unit.reason)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            fs::read_to_string(rust.join("Cargo.lock")).unwrap(),
            "original lock"
        );
        assert_eq!(result.summary.total_failed(), 2);
    }
}

/// lock 検証の失敗は、その lockfile を保持する単位に従う。Tauri の組は一緒に戻し、
/// 同じディレクトリの独立した install の更新は保持する。
#[test]
fn lock_verification_failures_follow_the_lockfile_holder() {
    let temp = tempfile::tempdir().unwrap();
    let mut result = result();
    node(&mut result, temp.path());
    let rust = temp.path().join("src-tauri");
    update(
        &mut result,
        &rust.join("Cargo.toml"),
        Language::Rust,
        "[package]\nname = \"desktop\"\nversion = \"0.1.0\"\n[dependencies]\nexample = \"1.0.0\"\n",
        "example",
    );
    fs::create_dir_all(rust.join("src")).unwrap();
    fs::write(rust.join("src/lib.rs"), "").unwrap();
    fs::write(rust.join("Cargo.lock"), "original lock").unwrap();
    let gemfile = temp.path().join("Gemfile");
    update(
        &mut result,
        &gemfile,
        Language::Ruby,
        "source \"https://rubygems.org\"\ngem \"example\", \"1.0.0\"\n",
        "example",
    );
    let plan = plan(vec![
        job(
            temp.path(),
            Language::Node,
            &[temp.path().join("package.json")],
        ),
        job(temp.path(), Language::Rust, &[rust.join("Cargo.toml")]),
        job(temp.path(), Language::Ruby, std::slice::from_ref(&gemfile)),
    ]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    tx.execute(|command| {
        if command.language == Language::Rust {
            fs::write(rust.join("Cargo.lock"), "installed lock").unwrap();
        }
        success(command)
    });
    tx.fail_holder(&rust.join("Cargo.lock"), "simulated age failure".into());
    let report = tx.rollback();
    report.mark_summary(&mut result.summary);
    assert!(!report.has_install_failures());
    assert_eq!(
        fs::read_to_string(rust.join("Cargo.lock")).unwrap(),
        "original lock"
    );
    assert!(
        fs::read_to_string(temp.path().join("package.json"))
            .unwrap()
            .contains("\"1.0.0\"")
    );
    assert!(fs::read_to_string(&gemfile).unwrap().contains("\"2.0.0\""));
    assert_eq!(result.summary.total_failed(), 2);
}

/// Issue #58: lock 検証の失敗で、外部の変更のため lockfile を戻せないなら、マニフェストも
/// 戻さない (パッケージマネージャーが成功して書いた組を崩さず、どちらも写しを残す)。
/// install の失敗では実行前の組が合っているので、戻せるファイルは戻し、残したファイルが
/// 合わない可能性を示す。
#[test]
fn a_kept_lockfile_keeps_its_manifest_only_after_a_lock_verification_failure() {
    for policy_failure in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let mut result = result();
        let manifest = temp.path().join("Cargo.toml");
        cargo(&mut result, &manifest, "app");
        let lock = temp.path().join("Cargo.lock");
        fs::write(&lock, "original lock").unwrap();
        let written = fs::read_to_string(&manifest).unwrap();
        let before = result.write_results[0]
            .journal
            .as_ref()
            .unwrap()
            .before
            .clone();
        let plan = plan(vec![job(
            temp.path(),
            Language::Rust,
            std::slice::from_ref(&manifest),
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
        tx.execute(|command| {
            fs::write(&lock, "installed lock").unwrap();
            if policy_failure {
                success(command)
            } else {
                failure(command)
            }
        });
        // install の後に、depup の操作の外で lockfile が書き換わる
        fs::write(&lock, "external edit").unwrap();
        if policy_failure {
            tx.fail_holder(&lock, "simulated age failure".into());
        }
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        let mut output = vec![];
        report.print(&mut output, true).unwrap();
        let output = String::from_utf8(output).unwrap();
        let error = result.summary.manifests[0].results[0]
            .write_error()
            .unwrap()
            .to_string();
        let unit = &report.units[0];
        assert_eq!(fs::read_to_string(&lock).unwrap(), "external edit");
        assert!(matches!(
            unit.files[&identity(&lock)],
            FileOutcome::Conflict { .. }
        ));
        if policy_failure {
            assert_eq!(fs::read_to_string(&manifest).unwrap(), written);
            let FileOutcome::Kept { backup: Ok(backup) } = &unit.files[&identity(&manifest)] else {
                panic!("{:?}", unit.files)
            };
            assert_eq!(fs::read(backup).unwrap(), before);
            assert!(result.summary.manifests[0].modified);
            assert!(output.contains("Recovery was skipped"), "{output}");
            assert!(
                error.contains("no file of this install was restored"),
                "{error}"
            );
        } else {
            assert_eq!(fs::read(&manifest).unwrap(), before);
            assert!(!result.summary.manifests[0].modified);
            assert!(
                output.contains("they may not match the restored files"),
                "{output}"
            );
            assert!(
                error.contains("some files were kept for manual recovery"),
                "{error}"
            );
        }
        for outcome in unit.files.values() {
            if let FileOutcome::Conflict {
                backup: Ok(path), ..
            }
            | FileOutcome::Kept { backup: Ok(path) } = outcome
            {
                let _ = fs::remove_dir_all(path.parent().unwrap());
            }
        }
    }
}

/// 外部の変更を受けたのがマニフェストでも、lock 検証の失敗では lockfile を戻さない。
#[test]
fn an_edited_manifest_keeps_its_lockfile_after_a_lock_verification_failure() {
    let temp = tempfile::tempdir().unwrap();
    let mut result = result();
    let manifest = temp.path().join("Cargo.toml");
    cargo(&mut result, &manifest, "app");
    let lock = temp.path().join("Cargo.lock");
    fs::write(&lock, "original lock").unwrap();
    let before = result.write_results[0]
        .journal
        .as_ref()
        .unwrap()
        .before
        .clone();
    let plan = plan(vec![job(
        temp.path(),
        Language::Rust,
        std::slice::from_ref(&manifest),
    )]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    tx.execute(|command| {
        fs::write(&lock, "installed lock").unwrap();
        success(command)
    });
    fs::write(&manifest, "external manifest edit").unwrap();
    tx.fail_holder(&lock, "simulated age failure".into());
    let report = tx.rollback();
    let unit = &report.units[0];
    assert_eq!(
        fs::read_to_string(&manifest).unwrap(),
        "external manifest edit"
    );
    assert_eq!(fs::read_to_string(&lock).unwrap(), "installed lock");
    let FileOutcome::Conflict {
        backup: Ok(manifest_copy),
        ..
    } = &unit.files[&identity(&manifest)]
    else {
        panic!("{:?}", unit.files)
    };
    assert_eq!(fs::read(manifest_copy).unwrap(), before);
    let FileOutcome::Kept {
        backup: Ok(lock_copy),
    } = &unit.files[&identity(&lock)]
    else {
        panic!("{:?}", unit.files)
    };
    assert_eq!(fs::read_to_string(lock_copy).unwrap(), "original lock");
    for copy in [manifest_copy, lock_copy] {
        let _ = fs::remove_dir_all(copy.parent().unwrap());
    }
}

#[cfg(unix)]
#[test]
fn symlink_and_permissions_survive_recovery_and_replaced_links_are_kept() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    for replacement in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real.json");
        let link = temp.path().join("package.json");
        fs::write(&real, "{\"dependencies\":{\"example\":\"1.0.0\"}}").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        symlink(&real, &link).unwrap();
        let mut result = result();
        let mut manifest = ManifestUpdateResult::new(&link, Language::Node);
        manifest.add_result(UpdateResult::update(
            Dependency::new(
                "example",
                VersionSpec::new(VersionSpecKind::Exact, "1.0.0", "1.0.0"),
                false,
                Language::Node,
            ),
            "2.0.0",
        ));
        result.write_results.push(
            ManifestWriter::new(false)
                .apply_updates(&manifest, parser_for(&link, Language::Node).as_ref())
                .unwrap(),
        );
        result.summary.add_manifest(manifest);
        let plan = plan(vec![job(
            temp.path(),
            Language::Node,
            std::slice::from_ref(&link),
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
        tx.execute(failure);
        let other = temp.path().join("other.json");
        if replacement {
            fs::write(&other, "external").unwrap();
            fs::remove_file(&link).unwrap();
            symlink(&other, &link).unwrap();
        }
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o640
        );
        if replacement {
            assert_eq!(fs::read_to_string(&link).unwrap(), "external");
            assert!(result.summary.manifests[0].modified);
        } else {
            assert!(fs::read_to_string(&link).unwrap().contains("1.0.0"));
        }
        for outcome in report.units[0].files.values() {
            if let FileOutcome::Conflict {
                backup: Ok(path), ..
            } = outcome
            {
                fs::remove_dir_all(path.parent().unwrap()).unwrap();
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn wrapper_second_pass_failure_restores_binary_scripts_properties_and_skips_java() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let mut result = result();
    update(
        &mut result,
        &directory.join("gradle/wrapper/gradle-wrapper.properties"),
        Language::Java,
        "distributionUrl=https\\://services.gradle.org/distributions/gradle-1.0.0-bin.zip\n",
        crate::manifest::GRADLE_WRAPPER_PACKAGE,
    );
    update(
        &mut result,
        &directory.join("build.gradle"),
        Language::Java,
        "dependencies {\n    implementation 'org.example:library:1.0.0'\n}\n",
        "org.example:library",
    );
    fs::write(
        directory.join("gradle/wrapper/gradle-wrapper.jar"),
        [0, 255, 1, 128],
    )
    .unwrap();
    fs::write(directory.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(directory.join("gradlew"), fs::Permissions::from_mode(0o751)).unwrap();
    fs::write(directory.join("gradlew.bat"), "old batch script\r\n").unwrap();
    let mut plan = plan(vec![job(
        directory,
        Language::Java,
        &[directory.join("build.gradle")],
    )]);
    plan.wrapper_updates
        .push((directory.into(), "2.0.0".into()));
    let mut tx = InstallTransactions::begin(&plan, &result, directory);
    let mut calls = 0;
    tx.execute(|command| {
        calls += 1;
        assert_eq!(command.argv[1], "wrapper");
        fs::write(
            directory.join("gradle/wrapper/gradle-wrapper.properties"),
            "PM rewritten properties",
        )
        .unwrap();
        fs::write(
            directory.join("gradle/wrapper/gradle-wrapper.jar"),
            [9, 8, 7],
        )
        .unwrap();
        fs::write(directory.join("gradlew"), "new script").unwrap();
        fs::set_permissions(directory.join("gradlew"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(directory.join("gradlew.bat"), "new batch script").unwrap();
        if calls == 1 {
            success(command)
        } else {
            failure(command)
        }
    });
    let report = tx.rollback();
    report.mark_summary(&mut result.summary);
    assert_eq!(calls, 2);
    assert_eq!(
        fs::read(directory.join("gradle/wrapper/gradle-wrapper.jar")).unwrap(),
        [0, 255, 1, 128]
    );
    assert_eq!(
        fs::read_to_string(directory.join("gradlew")).unwrap(),
        "#!/bin/sh\nexit 0\n"
    );
    assert_eq!(
        fs::metadata(directory.join("gradlew"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o751
    );
    assert_eq!(
        fs::read_to_string(directory.join("gradlew.bat")).unwrap(),
        "old batch script\r\n"
    );
    assert!(
        fs::read_to_string(directory.join("gradle/wrapper/gradle-wrapper.properties"))
            .unwrap()
            .contains("1.0.0")
    );
    assert_eq!(result.summary.total_failed(), 2);
}

#[test]
fn lockless_pnpm_install_tracks_and_recovers_the_created_pnpm_lock() {
    for succeeds in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let directory = identity(temp.path());
        let mut result = result();
        node(&mut result, &directory);
        fs::write(directory.join("pnpm-workspace.yaml"), "allowBuilds: {}\n").unwrap();
        let plan = plan(vec![job(
            &directory,
            Language::Node,
            &[directory.join("package.json")],
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            assert_eq!(command.package_manager, "pnpm");
            assert!(command.argv.contains(&"--no-frozen-lockfile".into()));
            fs::write(directory.join("pnpm-lock.yaml"), "generated lock").unwrap();
            if succeeds {
                success(command)
            } else {
                failure(command)
            }
        });
        assert_eq!(calls, 1);
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        assert_eq!(directory.join("pnpm-lock.yaml").exists(), succeeds);
        assert!(!directory.join("package-lock.json").exists());
        assert_eq!(result.summary.total_updates(), usize::from(succeeds));
        assert_eq!(
            fs::read_to_string(directory.join("package.json")).unwrap(),
            if succeeds {
                "{\"dependencies\":{\"example\":\"2.0.0\"}}\n"
            } else {
                "{\"dependencies\":{\"example\":\"1.0.0\"}}\n"
            }
        );
    }
}

#[test]
fn pnpm_workspace_restores_all_members_and_keeps_an_unrelated_project() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("workspace");
    let member = directory.join("apps/web");
    let other = temp.path().join("other");
    let mut result = result();
    node(&mut result, &directory);
    node(&mut result, &member);
    node(&mut result, &other);
    fs::write(
        directory.join("pnpm-workspace.yaml"),
        "packages:\n  - apps/*\n",
    )
    .unwrap();
    fs::write(directory.join("pnpm-lock.yaml"), "old lock").unwrap();
    let plan = plan(vec![
        job(
            &directory,
            Language::Node,
            &[directory.join("package.json"), member.join("package.json")],
        ),
        job(&other, Language::Node, &[other.join("package.json")]),
    ]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    tx.execute(|command| {
        if command.directory == identity(&directory) {
            fs::write(directory.join("pnpm-lock.yaml"), "new lock").unwrap();
            failure(command)
        } else {
            success(command)
        }
    });
    let report = tx.rollback();
    report.mark_summary(&mut result.summary);
    for path in [directory.join("package.json"), member.join("package.json")] {
        assert!(fs::read_to_string(path).unwrap().contains("1.0.0"));
    }
    assert_eq!(
        fs::read_to_string(directory.join("pnpm-lock.yaml")).unwrap(),
        "old lock"
    );
    assert_eq!(result.summary.total_failed(), 2);
    assert_eq!(result.summary.total_updates(), 1);
}

#[cfg(unix)]
#[test]
fn new_lock_replaced_with_a_symlink_after_pm_is_never_deleted() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let mut result = result();
    node(&mut result, temp.path());
    let plan = plan(vec![job(
        temp.path(),
        Language::Node,
        &[temp.path().join("package.json")],
    )]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    let lock = temp.path().join("package-lock.json");
    tx.execute(|command| {
        fs::write(&lock, "owned generated lock").unwrap();
        failure(command)
    });
    let target = temp.path().join("external");
    fs::write(&target, "user data").unwrap();
    fs::remove_file(&lock).unwrap();
    symlink(&target, &lock).unwrap();
    let report = tx.rollback();
    assert!(
        fs::symlink_metadata(&lock)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "user data");
    assert!(
        report.units[0]
            .files
            .values()
            .any(|outcome| matches!(outcome, FileOutcome::Conflict { .. }))
    );
    for outcome in report.units[0].files.values() {
        if let FileOutcome::Conflict {
            backup: Ok(path), ..
        } = outcome
        {
            fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }
}

#[test]
fn a_real_spawn_failure_rolls_back_and_uses_the_prepared_manager_after_new_locks() {
    let temp = tempfile::tempdir().unwrap();
    let mut result = result();
    node(&mut result, temp.path());
    let plan = plan(vec![job(
        temp.path(),
        Language::Node,
        &[temp.path().join("package.json")],
    )]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    fs::write(temp.path().join("pnpm-lock.yaml"), "external new lock").unwrap();
    let prepared = tx.tasks[0].command.as_mut().unwrap().as_mut().unwrap();
    assert_eq!(prepared.package_manager, "npm");
    prepared.program = temp.path().join("missing-program");
    // 新しい lock は外部変更なので、pnpm を再検出せず実行を止める。
    let mut calls = 0;
    tx.execute(|command| {
        calls += 1;
        SystemPackageManager::new().run_prepared_install(command)
    });
    let report = tx.rollback();
    assert_eq!(calls, 0);
    assert!(report.has_failures());
    assert_eq!(
        fs::read_to_string(temp.path().join("pnpm-lock.yaml")).unwrap(),
        "external new lock"
    );
    for outcome in report.units[0].files.values() {
        if let FileOutcome::Conflict {
            backup: Ok(path), ..
        } = outcome
        {
            fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }

    let mut fresh = self::result();
    node(&mut fresh, temp.path());
    let mut tx = InstallTransactions::begin(&plan, &fresh, temp.path());
    tx.tasks[0]
        .command
        .as_mut()
        .unwrap()
        .as_mut()
        .unwrap()
        .program = temp.path().join("missing-program");
    let mut calls = 0;
    tx.execute(|command| {
        calls += 1;
        SystemPackageManager::new().run_prepared_install(command)
    });
    let report = tx.rollback();
    assert_eq!(calls, 1);
    assert!(report.has_failures());
}

#[test]
fn mise_dot_config_lock_and_deleted_dependency_metadata_are_recovered() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let mut result = result();
    update(
        &mut result,
        &directory.join(".mise.toml"),
        Language::Mise,
        "[tools]\nnode = \"1.0.0\"\n",
        "node",
    );
    fs::write(directory.join("mise.lock"), "# old mise lock").unwrap();
    let receipt = directory.join(".mise/locks/pipx-tool/1.0.0");
    fs::create_dir_all(&receipt).unwrap();
    fs::write(receipt.join("uv.lock"), "old dependency lock").unwrap();
    fs::write(receipt.join("pyproject.toml"), "old dependency manifest").unwrap();
    let unrelated = directory.join(".mise/locks/unrelated");
    fs::write(&unrelated, "unowned file").unwrap();
    let plan = plan(vec![job(
        directory,
        Language::Mise,
        &[directory.join(".mise.toml")],
    )]);
    let mut tx = InstallTransactions::begin(&plan, &result, directory);
    let new_receipt = directory.join(".mise/locks/npm-tool/2.0.0~abcd1234");
    tx.execute(|command| {
        fs::write(directory.join("mise.lock"), "partial mise lock").unwrap();
        fs::remove_dir_all(&receipt).unwrap();
        fs::create_dir_all(&new_receipt).unwrap();
        fs::write(new_receipt.join("aube-lock.yaml"), "new dependency lock").unwrap();
        fs::write(new_receipt.join("package.json"), "new dependency manifest").unwrap();
        fs::write(&unrelated, "unowned PM output").unwrap();
        failure(command)
    });
    let report = tx.rollback();
    report.mark_summary(&mut result.summary);
    assert_eq!(
        fs::read_to_string(directory.join("mise.lock")).unwrap(),
        "# old mise lock"
    );
    assert!(!directory.join(".mise.lock").exists());
    assert_eq!(
        fs::read_to_string(receipt.join("uv.lock")).unwrap(),
        "old dependency lock"
    );
    assert_eq!(
        fs::read_to_string(receipt.join("pyproject.toml")).unwrap(),
        "old dependency manifest"
    );
    assert!(!new_receipt.join("aube-lock.yaml").exists());
    assert!(!new_receipt.join("package.json").exists());
    assert_eq!(fs::read_to_string(unrelated).unwrap(), "unowned PM output");
    assert_eq!(result.summary.total_failed(), 1);
}

#[test]
fn scoped_cargo_in_tauri_root_uses_authoritative_root_and_preserves_excluded_package() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let rust = directory.join("src-tauri");
    let mut result = result();
    cargo(&mut result, &directory.join("Cargo.toml"), "root");
    cargo(&mut result, &rust.join("Cargo.toml"), "desktop");
    fs::write(directory.join("Cargo.lock"), "root lock").unwrap();
    fs::write(rust.join("Cargo.lock"), "desktop lock").unwrap();
    let mut scoped = job(directory, Language::Rust, &[directory.join("Cargo.toml")]);
    scoped.scope = Ok(InstallScope::CargoFull);
    let plan = plan(vec![scoped]);
    let mut tx = InstallTransactions::begin(&plan, &result, directory);
    tx.execute(|command| {
        assert_eq!(command.directory, identity(directory));
        assert_eq!(command.argv, ["cargo", "update"]);
        fs::write(directory.join("Cargo.lock"), "partial root lock").unwrap();
        failure(command)
    });
    let report = tx.rollback();
    report.mark_summary(&mut result.summary);
    assert_eq!(
        fs::read_to_string(directory.join("Cargo.lock")).unwrap(),
        "root lock"
    );
    assert_eq!(
        fs::read_to_string(rust.join("Cargo.lock")).unwrap(),
        "desktop lock"
    );
    assert!(
        fs::read_to_string(directory.join("Cargo.toml"))
            .unwrap()
            .contains("1.0.0")
    );
    assert!(
        fs::read_to_string(rust.join("Cargo.toml"))
            .unwrap()
            .contains("2.0.0")
    );
    assert_eq!(result.summary.total_failed(), 1);
    assert_eq!(result.summary.total_updates(), 1);
}

#[test]
fn failed_cargo_unit_is_excluded_from_existing_and_missing_lock_audits() {
    let temp = tempfile::tempdir().unwrap();
    let mut result = result();
    cargo(&mut result, &temp.path().join("Cargo.toml"), "app");
    let mut job = job(
        temp.path(),
        Language::Rust,
        &[temp.path().join("Cargo.toml")],
    );
    job.scope = Err("scoped preparation failed".into());
    let plan = plan(vec![job]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    tx.execute(|_| panic!("failed scope ran"));
    let report = tx.rollback();
    let args = crate::cli::CliArgs::parse_from(["depup", "--age", "2w"]);
    let mut args = args;
    args.path = temp.path().into();
    let orchestrator = crate::orchestrator::Orchestrator::new(args).unwrap();
    let mut audit = plan.rust_audit_plan(&orchestrator, &result);
    report.exclude_rust_audits(&mut audit);
    assert!(audit.locks.is_empty());
    assert!(audit.missing_lock_dirs.is_empty());
    fs::write(
        temp.path().join("Cargo.lock"),
        "version = 4\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let mut audit = plan.rust_audit_plan(&orchestrator, &result);
    report.exclude_rust_audits(&mut audit);
    assert!(audit.locks.is_empty());
    assert!(audit.missing_lock_dirs.is_empty());
}

/// 回帰テスト (#178): Cargo.lock の無い workspace の install が失敗したとき、root だけでなく
/// member のディレクトリも、lock の無いディレクトリの監査から外す
#[test]
fn failed_workspace_members_without_a_lock_are_excluded_from_missing_lock_audits() {
    let temp = tempfile::tempdir().unwrap();
    // install の単位のディレクトリと同じ形 (正規化したパス) でマニフェストを置く
    let root = identity(temp.path());
    let member = root.join("a");
    let mut result = result();
    update(
        &mut result,
        &root.join("Cargo.toml"),
        Language::Rust,
        "[workspace]\nmembers = [\"a\"]\n[package]\nname = \"root\"\nversion = \"0.1.0\"\n[dependencies]\nexample = \"1.0.0\"\n",
        "example",
    );
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "").unwrap();
    cargo(&mut result, &member.join("Cargo.toml"), "a");
    let plan = plan(vec![job(
        &root,
        Language::Rust,
        &[root.join("Cargo.toml"), member.join("Cargo.toml")],
    )]);
    let mut tx = InstallTransactions::begin(&plan, &result, &root);
    tx.execute(failure);
    let report = tx.rollback();
    let mut args = crate::cli::CliArgs::parse_from(["depup", "--age", "2w"]);
    args.path = root.clone();
    let orchestrator = crate::orchestrator::Orchestrator::new(args).unwrap();
    let mut audit = plan.rust_audit_plan(&orchestrator, &result);
    assert_eq!(
        audit.missing_lock_dirs,
        vec![root.clone(), member.clone()],
        "lock の無いディレクトリとして root と member の両方を記録する"
    );
    report.exclude_rust_audits(&mut audit);
    assert!(audit.locks.is_empty());
    assert!(
        audit.missing_lock_dirs.is_empty(),
        "{:?}",
        audit.missing_lock_dirs
    );
}

/// Issue #89: 監査から外すのは、その lock を受け持つ単位が失敗したときだけ。同じディレクトリの
/// 独立した install (Bundler) が失敗しても、Cargo と Node の lock は監査の対象に残す。
#[test]
fn an_independent_failure_in_the_same_directory_keeps_other_locks_audited() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let mut result = result();
    cargo(&mut result, &directory.join("Cargo.toml"), "app");
    fs::write(
        directory.join("Cargo.lock"),
        "version = 4\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    node(&mut result, directory);
    let gemfile = directory.join("Gemfile");
    update(
        &mut result,
        &gemfile,
        Language::Ruby,
        "source \"https://rubygems.org\"\ngem \"example\", \"1.0.0\"\n",
        "example",
    );
    let plan = plan(vec![
        job(directory, Language::Rust, &[directory.join("Cargo.toml")]),
        job(directory, Language::Node, &[directory.join("package.json")]),
        job(directory, Language::Ruby, std::slice::from_ref(&gemfile)),
    ]);
    let mut tx = InstallTransactions::begin(&plan, &result, directory);
    tx.execute(|command| {
        if command.language == Language::Ruby {
            failure(command)
        } else {
            success(command)
        }
    });
    let mut args = crate::cli::CliArgs::parse_from(["depup", "--age", "2w"]);
    args.path = directory.into();
    let orchestrator = crate::orchestrator::Orchestrator::new(args).unwrap();
    // install の直後の判定 (監査の前) と、復元の後の判定の両方で同じ結論になる。
    for report in [tx.pending_report(), tx.rollback()] {
        assert!(report.holds(&gemfile));
        assert!(report.holds(&directory.join("Gemfile.lock")));
        for independent in [
            "Cargo.lock",
            "Cargo.toml",
            "package.json",
            "package-lock.json",
        ] {
            assert!(!report.holds(&directory.join(independent)), "{independent}");
        }
        let mut audit = plan.rust_audit_plan(&orchestrator, &result);
        assert_eq!(audit.locks.len(), 1);
        report.exclude_rust_audits(&mut audit);
        assert_eq!(audit.locks.len(), 1);
        assert!(audit.missing_lock_dirs.is_empty());
    }
    assert!(fs::read_to_string(&gemfile).unwrap().contains("\"1.0.0\""));
    assert!(
        fs::read_to_string(directory.join("Cargo.toml"))
            .unwrap()
            .contains("2.0.0")
    );
}

/// 保存できなかったファイルも、受け持つ単位が失敗すれば、その単位のものとして監査から外す。
#[test]
fn a_lock_that_could_not_be_saved_still_belongs_to_its_failed_unit() {
    let temp = tempfile::tempdir().unwrap();
    let mut result = result();
    cargo(&mut result, &temp.path().join("Cargo.toml"), "app");
    // ディレクトリはファイルとして読めないので、Cargo.lock の保存に失敗する。
    fs::create_dir(temp.path().join("Cargo.lock")).unwrap();
    let plan = plan(vec![job(
        temp.path(),
        Language::Rust,
        &[temp.path().join("Cargo.toml")],
    )]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    tx.execute(|_| panic!("a unit that could not save its files ran"));
    let report = tx.rollback();
    assert!(report.holds(&temp.path().join("Cargo.lock")));
    assert!(report.holds(&temp.path().join("Cargo.toml")));
    let mut args = crate::cli::CliArgs::parse_from(["depup", "--age", "2w"]);
    args.path = temp.path().into();
    let orchestrator = crate::orchestrator::Orchestrator::new(args).unwrap();
    let mut audit = plan.rust_audit_plan(&orchestrator, &result);
    report.exclude_rust_audits(&mut audit);
    assert!(audit.locks.is_empty());
    assert!(audit.missing_lock_dirs.is_empty());
}

#[test]
fn mise_monorepo_migration_restores_child_locks_and_shared_destination() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let app = directory.join("packages/app");
    let worker = directory.join("packages/worker");
    let mut result = result();
    fs::write(
        directory.join("mise.toml"),
        "monorepo_root = true\n[monorepo]\nlockfile = true\nconfig_roots = [\"packages/*\"]\n",
    )
    .unwrap();
    update(
        &mut result,
        &app.join("mise.toml"),
        Language::Mise,
        "[tools]\nnode = \"1.0.0\"\n",
        "node",
    );
    fs::create_dir_all(&worker).unwrap();
    fs::write(worker.join("mise.toml"), "[tools]\nnode = \"1.0.0\"\n").unwrap();
    for root in [directory, app.as_path(), worker.as_path()] {
        fs::write(
            root.join("mise.lock"),
            format!("# old {} lock", root.file_name().unwrap().to_string_lossy()),
        )
        .unwrap();
    }
    let before: Vec<_> = [directory, app.as_path(), worker.as_path()]
        .iter()
        .map(|root| fs::read(root.join("mise.lock")).unwrap())
        .collect();
    let plan = plan(vec![job(&app, Language::Mise, &[app.join("mise.toml")])]);
    let mut tx = InstallTransactions::begin(&plan, &result, directory);
    tx.execute(|command| {
        fs::write(directory.join("mise.lock"), "partially merged").unwrap();
        fs::remove_file(app.join("mise.lock")).unwrap();
        fs::remove_file(worker.join("mise.lock")).unwrap();
        failure(command)
    });
    let report = tx.rollback();
    assert!(report.has_failures());
    for (root, before) in [directory, app.as_path(), worker.as_path()]
        .iter()
        .zip(before)
    {
        assert_eq!(fs::read(root.join("mise.lock")).unwrap(), before);
    }
}

#[test]
fn selected_uv_member_uses_its_confirmed_workspace_lock_and_keeps_an_excluded_project() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let member = directory.join("packages/member");
    let excluded = directory.join("packages/excluded");
    let mut result = result();
    fs::write(
        directory.join("pyproject.toml"),
        "[tool.uv.workspace]\nmembers = [\"packages/*\"]\nexclude = [\"packages/excluded\"]\n",
    )
    .unwrap();
    fs::write(directory.join("uv.lock"), "shared old lock").unwrap();
    for root in [&member, &excluded] {
        update(
            &mut result,
            &root.join("pyproject.toml"),
            Language::Python,
            "[project]\nname = \"example\"\nversion = \"0.1.0\"\ndependencies = [\"example==1.0.0\"]\n",
            "example",
        );
        fs::write(root.join("uv.lock"), "local old lock").unwrap();
    }
    let plan = plan(vec![
        job(&member, Language::Python, &[member.join("pyproject.toml")]),
        job(
            &excluded,
            Language::Python,
            &[excluded.join("pyproject.toml")],
        ),
    ]);
    let mut tx = InstallTransactions::begin(&plan, &result, directory);
    tx.execute(|command| {
        assert_eq!(command.package_manager, "uv");
        if command.directory == identity(&member) {
            fs::write(directory.join("uv.lock"), "partial shared lock").unwrap();
            failure(command)
        } else {
            fs::write(excluded.join("uv.lock"), "successful local lock").unwrap();
            success(command)
        }
    });
    let report = tx.rollback();
    report.mark_summary(&mut result.summary);
    assert_eq!(
        fs::read_to_string(directory.join("uv.lock")).unwrap(),
        "shared old lock"
    );
    assert_eq!(
        fs::read_to_string(excluded.join("uv.lock")).unwrap(),
        "successful local lock"
    );
    assert_eq!(result.summary.total_failed(), 1);
    assert_eq!(result.summary.total_updates(), 1);
}

#[cfg(unix)]
#[test]
fn parent_symlink_replacement_after_pm_preserves_both_locations() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let original = temp.path().join("original");
    let foreign = temp.path().join("foreign");
    let alias = temp.path().join("alias");
    let mut result = result();
    node(&mut result, &original);
    fs::create_dir(&foreign).unwrap();
    fs::write(foreign.join("package.json"), "external data").unwrap();
    symlink(&original, &alias).unwrap();
    // プロジェクトの正規化済みパスだけでなく、writer が使った論理的な別名も保持する。
    let mut aliased = self::result();
    update(
        &mut aliased,
        &alias.join("package.json"),
        Language::Node,
        "{\"dependencies\":{\"example\":\"1.0.0\"}}",
        "example",
    );
    let plan = plan(vec![job(
        &alias,
        Language::Node,
        &[alias.join("package.json")],
    )]);
    let mut tx = InstallTransactions::begin(&plan, &aliased, temp.path());
    tx.execute(failure);
    fs::remove_file(&alias).unwrap();
    symlink(&foreign, &alias).unwrap();
    let report = tx.rollback();
    report.mark_summary(&mut aliased.summary);
    assert_eq!(
        fs::read_to_string(alias.join("package.json")).unwrap(),
        "external data"
    );
    assert!(
        fs::read_to_string(original.join("package.json"))
            .unwrap()
            .contains("2.0.0")
    );
    assert_eq!(aliased.summary.total_failed(), 1);
    // 別名が差し替わった後も、別名から辿れるファイルは失敗した単位のものとして扱う。
    assert!(report.holds(&alias.join("package.json")));
    assert!(report.holds(&foreign.join("package.json")));
    assert!(report.holds(&original.join("package.json")));
    for outcome in report.units[0].files.values() {
        if let FileOutcome::Conflict {
            backup: Ok(path), ..
        } = outcome
        {
            fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }
}

#[test]
fn external_change_invalidates_ownership_permanently_even_if_bytes_return() {
    let temp = tempfile::tempdir().unwrap();
    let mut result = result();
    node(&mut result, temp.path());
    let written = fs::read(temp.path().join("package.json")).unwrap();
    let plan = plan(vec![job(
        temp.path(),
        Language::Node,
        &[temp.path().join("package.json")],
    )]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    fs::write(temp.path().join("package.json"), "external edit").unwrap();
    tx.execute(|_| panic!("ownership invalidated before PM"));
    fs::write(temp.path().join("package.json"), &written).unwrap();
    let report = tx.rollback();
    report.mark_summary(&mut result.summary);
    assert_eq!(fs::read(temp.path().join("package.json")).unwrap(), written);
    assert_eq!(result.summary.total_failed(), 1);
    assert!(result.summary.manifests[0].modified);
    for outcome in report.units[0].files.values() {
        if let FileOutcome::Conflict {
            backup: Ok(path), ..
        } = outcome
        {
            fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }
}

#[test]
fn restore_io_failure_keeps_that_manifest_failed_backs_it_up_and_continues_other_files() {
    use crate::output::OutputFormatter;
    let temp = tempfile::tempdir().unwrap();
    let mut result = result();
    node(&mut result, temp.path());
    let manifest = identity(&temp.path().join("package.json"));
    let before = result.write_results[0]
        .journal
        .as_ref()
        .unwrap()
        .before
        .clone();
    fs::write(temp.path().join("package-lock.json"), "old lock").unwrap();
    let plan = plan(vec![job(
        temp.path(),
        Language::Node,
        &[temp.path().join("package.json")],
    )]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    tx.execute(|command| {
        fs::write(temp.path().join("package-lock.json"), "partial lock").unwrap();
        failure(command)
    });
    let report = tx.rollback_with(|path, record| {
        if path == manifest {
            FileOutcome::Failed {
                reason: "simulated recovery I/O failure".into(),
                backup: backup(&record.before),
            }
        } else {
            restore_record(record)
        }
    });
    report.mark_summary(&mut result.summary);
    assert_eq!(
        fs::read_to_string(temp.path().join("package-lock.json")).unwrap(),
        "old lock"
    );
    assert!(fs::read_to_string(&manifest).unwrap().contains("2.0.0"));
    assert_eq!(result.summary.total_failed(), 1);
    assert!(result.summary.manifests[0].modified);
    let FileOutcome::Failed {
        backup: Ok(copy), ..
    } = &report.units[0].files[&manifest]
    else {
        panic!("missing recovery failure")
    };
    assert_eq!(fs::read(copy).unwrap(), before);
    let mut output = vec![];
    crate::output::JsonFormatter::new(crate::output::Verbosity::Normal)
        .format(&result, &mut output)
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["summary"]["updates"], 0);
    assert_eq!(value["summary"]["failed"], 1);
    let mut report_text = vec![];
    report.print(&mut report_text, true).unwrap();
    let report_text = String::from_utf8(report_text).unwrap();
    assert!(report_text.contains("simulated recovery I/O failure"));
    assert!(report_text.contains("Pre-write copy"));
    fs::remove_dir_all(copy.parent().unwrap()).unwrap();
}

#[test]
fn nested_mise_monorepo_scope_fails_before_running_and_recovers_the_journal() {
    let temp = tempfile::tempdir().unwrap();
    let child = temp.path().join("child");
    let mut result = result();
    fs::write(
        temp.path().join("mise.toml"),
        "monorepo_root = true\n[monorepo]\nlockfile = true\n",
    )
    .unwrap();
    update(
        &mut result,
        &child.join("mise.toml"),
        Language::Mise,
        "monorepo_root = true\n[monorepo]\nlockfile = true\n[tools]\nnode = \"1.0.0\"\n",
        "node",
    );
    let plan = plan(vec![job(
        &child,
        Language::Mise,
        &[child.join("mise.toml")],
    )]);
    let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
    tx.execute(|_| panic!("unverified nested mise scope executed"));
    let report = tx.rollback();
    report.mark_summary(&mut result.summary);
    assert_eq!(result.summary.total_failed(), 1);
    assert!(
        fs::read_to_string(child.join("mise.toml"))
            .unwrap()
            .contains("1.0.0")
    );
}

fn shared_non_cargo_project(
    result: &mut OrchestratorResult,
    directory: &Path,
    member: &Path,
    language: Language,
) -> (PathBuf, PathBuf) {
    fs::create_dir_all(directory).unwrap();
    match language {
        Language::Python => {
            fs::write(
                directory.join("pyproject.toml"),
                "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
            )
            .unwrap();
            let manifest = member.join("pyproject.toml");
            update(
                result,
                &manifest,
                language,
                "[project]\nname = \"example\"\nversion = \"0.1.0\"\ndependencies = [\"example==1.0.0\"]\n",
                "example",
            );
            fs::write(member.join("uv.lock"), "old member lock").unwrap();
            let lock = directory.join("uv.lock");
            fs::write(&lock, "# original shared lock").unwrap();
            (manifest, lock)
        }
        Language::Mise => {
            fs::write(directory.join("mise.toml"), "monorepo_root = true\n[monorepo]\nlockfile = true\nconfig_roots = [\"packages/*\"]\n").unwrap();
            let manifest = member.join("mise.toml");
            update(
                result,
                &manifest,
                language,
                "[tools]\nnode = \"1.0.0\"\n",
                "node",
            );
            let lock = directory.join("mise.lock");
            fs::write(&lock, "# original shared lock").unwrap();
            (manifest, lock)
        }
        _ => unreachable!(),
    }
}

#[test]
fn member_execution_boundary_does_not_prove_uv_or_mise_recovery_is_local() {
    for language in [Language::Python, Language::Mise] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let member = directory.join("packages/member");
        let mut result = result();
        let (manifest, lock) = shared_non_cargo_project(&mut result, directory, &member, language);
        let before = result.write_results[0]
            .journal
            .as_ref()
            .unwrap()
            .before
            .clone();
        let plan = plan(vec![job(
            &member,
            language,
            std::slice::from_ref(&manifest),
        )]);
        // メンバー内で起動した main が取得する Cargo の境界を使う。
        let mut tx = InstallTransactions::begin_in(&plan, &result, &member, Some(&member));
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            fs::write(&lock, "partially rewritten shared lock").unwrap();
            failure(command)
        });
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        assert_eq!(
            fs::read_to_string(&lock).unwrap(),
            "# original shared lock",
            "{language}"
        );
        assert_eq!(
            calls, 0,
            "shared root outside recovery permission must stop before PM: {language}"
        );
        assert_eq!(fs::read(&manifest).unwrap(), before);
        assert_eq!(result.summary.total_failed(), 1);
    }
}

#[test]
fn nested_mise_install_from_parent_recovers_parent_and_member_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let member = root.join("sub");
    fs::create_dir(&member).unwrap();
    let manifest = member.join("mise.toml");
    let original = "[tools]\nnode = \"1.0.0\"\n";
    fs::write(root.join("mise.toml"), original).unwrap();
    let lock = root.join("mise.lock");
    fs::write(&lock, "# original parent lock\n").unwrap();

    let mut result = result();
    update(&mut result, &manifest, Language::Mise, original, "node");
    let plan = plan(vec![job(
        &member,
        Language::Mise,
        std::slice::from_ref(&manifest),
    )]);
    let mut tx = InstallTransactions::begin_in(&plan, &result, &member, Some(root));

    let member_lock = member.join("mise.lock");
    let sidecar = root.join(".mise/locks/npm-tool/2.0.0/package.json");
    let mut calls = 0;
    tx.execute(|command| {
        calls += 1;
        assert_eq!(identity(&command.directory), identity(&member));
        fs::write(&lock, "# changed parent lock\n").unwrap();
        fs::write(&member_lock, "# new member lock\n").unwrap();
        fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        fs::write(&sidecar, "{}").unwrap();
        failure(command)
    });

    assert_eq!(calls, 1);
    assert!(tx.rollback().has_failures());
    assert_eq!(
        fs::read_to_string(root.join("mise.toml")).unwrap(),
        original
    );
    assert_eq!(fs::read_to_string(&manifest).unwrap(), original);
    assert_eq!(
        fs::read_to_string(&lock).unwrap(),
        "# original parent lock\n"
    );
    assert!(!member_lock.exists());
    assert!(!sidecar.exists());
}

#[test]
fn uv_and_mise_policy_or_scope_error_poison_the_confirmed_shared_unit() {
    for language in [Language::Python, Language::Mise] {
        for error in ["policy", "scope", "policy-without-member-lock"] {
            let temp = tempfile::tempdir().unwrap();
            let directory = temp.path();
            let a = directory.join("packages/a");
            let b = directory.join("packages/b");
            let mut result = result();
            let (manifest_a, lock) = shared_non_cargo_project(&mut result, directory, &a, language);
            let (manifest_b, _) = shared_non_cargo_project(&mut result, directory, &b, language);
            let mut broken = job(&a, language, std::slice::from_ref(&manifest_a));
            if error == "policy-without-member-lock" && language == Language::Python {
                fs::remove_file(a.join("uv.lock")).unwrap();
            }
            if error != "scope" {
                broken.policy = Err("simulated invalid policy".into());
            } else {
                broken.scope = Err("simulated invalid scope".into());
            }
            let plan = plan(vec![
                broken,
                job(&b, language, std::slice::from_ref(&manifest_b)),
            ]);
            let mut tx = InstallTransactions::begin(&plan, &result, directory);
            let mut calls = 0;
            tx.execute(|command| {
                calls += 1;
                fs::write(&lock, "new shared lock").unwrap();
                success(command)
            });
            let report = tx.rollback();
            report.mark_summary(&mut result.summary);
            assert_eq!(calls, 0, "{language} {error}");
            assert_eq!(fs::read_to_string(&lock).unwrap(), "# original shared lock");
            assert_eq!(result.summary.total_failed(), 2);
            assert_eq!(result.summary.total_updates(), 0);
            for write in &result.write_results {
                assert_eq!(
                    fs::read(&write.path).unwrap(),
                    write.journal.as_ref().unwrap().before
                );
            }
        }
    }
}

#[test]
fn unverified_uv_root_scope_stops_before_running_and_recovers_all_writes() {
    for workspace in [
        "members = [\"packages/**\"]",
        "members = [\"packages/*\"]\nexclude = [\"packages/**\"]",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let member = directory.join("packages/a");
        let mut result = result();
        let (manifest, lock) =
            shared_non_cargo_project(&mut result, directory, &member, Language::Python);
        let root_manifest = directory.join("pyproject.toml");
        update(
            &mut result,
            &root_manifest,
            Language::Python,
            &format!(
                "[project]\nname = \"root\"\nversion = \"0.1.0\"\ndependencies = [\"example==1.0.0\"]\n[tool.uv.workspace]\n{workspace}\n"
            ),
            "example",
        );
        let mut broken = job(&member, Language::Python, std::slice::from_ref(&manifest));
        broken.policy = Err("simulated invalid policy".into());
        let plan = plan(vec![
            job(
                directory,
                Language::Python,
                std::slice::from_ref(&root_manifest),
            ),
            broken,
        ]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let mut calls = 0;
        tx.execute(|command| {
            calls += 1;
            fs::write(&lock, "new shared lock including the member requirements").unwrap();
            success(command)
        });
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        assert_eq!(calls, 0, "{workspace}");
        assert_eq!(fs::read_to_string(&lock).unwrap(), "# original shared lock");
        assert_eq!(result.summary.total_failed(), 2);
        for write in &result.write_results {
            assert_eq!(
                fs::read(&write.path).unwrap(),
                write.journal.as_ref().unwrap().before
            );
        }
    }
}

#[test]
fn uv_member_scope_errors_block_only_the_confirmed_workspace() {
    for relation in ["member", "excluded", "nonmember"] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let child = directory.join(if relation == "nonmember" {
            "other/a"
        } else {
            "packages/a"
        });
        let mut result = result();
        let root_manifest = directory.join("pyproject.toml");
        let exclude = if relation == "excluded" {
            "exclude = [\"packages/a\"]\n"
        } else {
            ""
        };
        update(
            &mut result,
            &root_manifest,
            Language::Python,
            &format!(
                "[project]\nname = \"root\"\nversion = \"0.1.0\"\ndependencies = [\"example==1.0.0\"]\n[tool.uv.workspace]\nmembers = [\"packages/*\"]\n{exclude}"
            ),
            "example",
        );
        let child_manifest = child.join("pyproject.toml");
        update(
            &mut result,
            &child_manifest,
            Language::Python,
            "[project]\nname = \"child\"\nversion = \"0.1.0\"\ndependencies = [\"example==1.0.0\"]\n[tool.uv.workspace]\nmembers = [\"nested/**\"]\n",
            "example",
        );
        let lock = directory.join("uv.lock");
        fs::write(&lock, "# original shared lock").unwrap();
        fs::write(child.join("uv.lock"), "original child lock").unwrap();
        let plan = plan(vec![
            job(directory, Language::Python, &[root_manifest]),
            job(&child, Language::Python, &[child_manifest]),
        ]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let mut calls = vec![];
        tx.execute(|command| {
            calls.push(command.directory.clone());
            fs::write(&lock, "successful root lock").unwrap();
            success(command)
        });
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        let related = relation == "member";
        assert_eq!(
            calls,
            if related {
                vec![]
            } else {
                vec![identity(directory)]
            },
            "{relation}"
        );
        assert_eq!(result.summary.total_failed(), if related { 2 } else { 1 });
        assert_eq!(result.summary.total_updates(), usize::from(!related));
        assert_eq!(
            fs::read_to_string(&lock).unwrap(),
            if related {
                "# original shared lock"
            } else {
                "successful root lock"
            }
        );
        for write in &result.write_results {
            if related || write.path.starts_with(&child) {
                assert_eq!(
                    fs::read(&write.path).unwrap(),
                    write.journal.as_ref().unwrap().before
                );
            }
        }
    }
}

#[test]
#[cfg(unix)]
fn mise_preparation_failure_preserves_the_confirmed_shared_unit() {
    for (independent, failure_kind) in [
        (false, "lock"),
        (true, "lock"),
        (false, "config"),
        (true, "config"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("workspace");
        let a = directory.join("packages/a");
        let b = directory.join("packages/b");
        let mut result = result();
        let (manifest_a, lock) =
            shared_non_cargo_project(&mut result, &directory, &a, Language::Mise);
        let (manifest_b, _) = shared_non_cargo_project(&mut result, &directory, &b, Language::Mise);
        if failure_kind == "lock" {
            fs::write(a.join("mise.local.toml"), "[tools]\npython = \"3.0.0\"\n").unwrap();
            std::os::unix::fs::symlink("missing.lock", a.join("mise.local.lock")).unwrap();
        } else {
            fs::write(a.join("mise.local.toml"), "[tools").unwrap();
        }
        let mut jobs = vec![
            job(&a, Language::Mise, std::slice::from_ref(&manifest_a)),
            job(&b, Language::Mise, std::slice::from_ref(&manifest_b)),
        ];
        let standalone = temp.path().join("standalone");
        if independent {
            let manifest = standalone.join("mise.toml");
            update(
                &mut result,
                &manifest,
                Language::Mise,
                "[tools]\nnode = \"1.0.0\"\n",
                "node",
            );
            jobs.push(job(&standalone, Language::Mise, &[manifest]));
        }
        let plan = plan(jobs);
        let mut tx = InstallTransactions::begin(&plan, &result, temp.path());
        let mut calls = vec![];
        tx.execute(|command| {
            calls.push(command.directory.clone());
            if command.directory == identity(&b) {
                fs::write(&lock, "new shared lock").unwrap();
            }
            success(command)
        });
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        assert_eq!(
            calls,
            if independent {
                vec![identity(&standalone)]
            } else {
                vec![]
            }
        );
        assert_eq!(fs::read_to_string(&lock).unwrap(), "# original shared lock");
        assert_eq!(result.summary.total_failed(), 2);
        assert_eq!(result.summary.total_updates(), usize::from(independent));
        for write in result.write_results.iter().take(2) {
            assert_eq!(
                fs::read(&write.path).unwrap(),
                write.journal.as_ref().unwrap().before
            );
        }
        if failure_kind == "lock" {
            assert!(a.join("mise.local.lock").is_symlink());
        } else {
            assert_eq!(
                fs::read_to_string(a.join("mise.local.toml")).unwrap(),
                "[tools"
            );
        }
    }
}

#[test]
#[cfg(unix)]
fn mise_sidecar_directory_links_respect_recovery_boundary() {
    use std::os::unix::fs::PermissionsExt;
    for level in ["root", "tool", "version"] {
        for destination in ["outside", "inside", "dangling"] {
            let temp = tempfile::tempdir().unwrap();
            let directory = temp.path().join("project");
            let target = if destination == "outside" {
                temp.path().join("outside")
            } else {
                directory.join("metadata-target")
            };
            let relative = match level {
                "root" => "python/3.0.0",
                "tool" => "3.0.0",
                _ => "",
            };
            let receipt = target.join(relative);
            let metadata_lock = receipt.join("uv.lock");
            let metadata_manifest = receipt.join("pyproject.toml");
            if destination != "dangling" {
                fs::create_dir_all(&receipt).unwrap();
                fs::write(&metadata_lock, "original metadata lock").unwrap();
                fs::write(&metadata_manifest, "original metadata manifest").unwrap();
                fs::set_permissions(&metadata_lock, fs::Permissions::from_mode(0o600)).unwrap();
                fs::set_permissions(&metadata_manifest, fs::Permissions::from_mode(0o640)).unwrap();
            }
            let mut result = result();
            let manifest = directory.join("mise.toml");
            update(
                &mut result,
                &manifest,
                Language::Mise,
                "[tools]\npython = \"1.0.0\"\n",
                "python",
            );
            let lock = directory.join("mise.lock");
            fs::write(&lock, "# original project lock").unwrap();
            let tree = directory.join(".mise/locks");
            let link = match level {
                "root" => tree.clone(),
                "tool" => tree.join("python"),
                _ => tree.join("python/3.0.0"),
            };
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let plan = plan(vec![job(
                &directory,
                Language::Mise,
                std::slice::from_ref(&manifest),
            )]);
            let mut tx = InstallTransactions::begin(&plan, &result, &directory);
            let mut calls = 0;
            tx.execute(|command| {
                calls += 1;
                if destination != "dangling" {
                    let logical = tree.join("python/3.0.0");
                    fs::write(logical.join("uv.lock"), "partially rewritten metadata lock")
                        .unwrap();
                    fs::write(
                        logical.join("pyproject.toml"),
                        "partially rewritten metadata manifest",
                    )
                    .unwrap();
                    fs::set_permissions(logical.join("uv.lock"), fs::Permissions::from_mode(0o644))
                        .unwrap();
                    fs::set_permissions(
                        logical.join("pyproject.toml"),
                        fs::Permissions::from_mode(0o600),
                    )
                    .unwrap();
                }
                failure(command)
            });
            let report = tx.rollback();
            report.mark_summary(&mut result.summary);
            assert_eq!(
                calls,
                usize::from(destination == "inside"),
                "{level} {destination}"
            );
            if destination == "dangling" {
                assert!(!target.exists());
            } else {
                assert_eq!(
                    fs::read_to_string(&metadata_lock).unwrap(),
                    "original metadata lock"
                );
                assert_eq!(
                    fs::read_to_string(&metadata_manifest).unwrap(),
                    "original metadata manifest"
                );
                assert_eq!(
                    fs::metadata(&metadata_lock).unwrap().permissions().mode() & 0o777,
                    0o600
                );
                assert_eq!(
                    fs::metadata(&metadata_manifest)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o640
                );
            }
            assert_eq!(
                fs::read_to_string(&lock).unwrap(),
                "# original project lock"
            );
            assert_eq!(
                fs::read(&manifest).unwrap(),
                result.write_results[0].journal.as_ref().unwrap().before
            );
            assert_eq!(result.summary.total_failed(), 1);
            assert_eq!(fs::read_link(&link).unwrap(), target);
        }
    }
}

#[test]
#[cfg(unix)]
fn new_or_replaced_mise_directory_links_keep_existing_target_metadata() {
    for level in ["root", "tool", "version"] {
        for (replace, was_link) in [(false, false), (true, false), (true, true)] {
            let temp = tempfile::tempdir().unwrap();
            let directory = temp.path().join("project");
            let target = directory.join("metadata-target");
            let receipt = target.join(match level {
                "root" => "python/3.0.0",
                "tool" => "3.0.0",
                _ => "",
            });
            fs::create_dir_all(&receipt).unwrap();
            let metadata_lock = receipt.join("uv.lock");
            let metadata_manifest = receipt.join("pyproject.toml");
            fs::write(&metadata_lock, "existing target lock").unwrap();
            fs::write(&metadata_manifest, "existing target manifest").unwrap();
            let mut result = result();
            let manifest = directory.join("mise.toml");
            update(
                &mut result,
                &manifest,
                Language::Mise,
                "[tools]\npython = \"1.0.0\"\n",
                "python",
            );
            let lock = directory.join("mise.lock");
            fs::write(&lock, "# original project lock").unwrap();
            let tree = directory.join(".mise/locks");
            let link = match level {
                "root" => tree.clone(),
                "tool" => tree.join("python"),
                _ => tree.join("python/3.0.0"),
            };
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            if was_link {
                let original = directory.join("original-target");
                fs::create_dir_all(&original).unwrap();
                std::os::unix::fs::symlink(&original, &link).unwrap();
            } else if replace {
                fs::create_dir(&link).unwrap();
            }
            let plan = plan(vec![job(
                &directory,
                Language::Mise,
                std::slice::from_ref(&manifest),
            )]);
            let mut tx = InstallTransactions::begin(&plan, &result, &directory);
            let mut calls = 0;
            tx.execute(|command| {
                calls += 1;
                if was_link {
                    fs::remove_file(&link).unwrap();
                } else if replace {
                    fs::remove_dir(&link).unwrap();
                }
                std::os::unix::fs::symlink(&target, &link).unwrap();
                failure(command)
            });
            let report = tx.rollback();
            report.mark_summary(&mut result.summary);
            assert_eq!(calls, 1);
            assert_eq!(
                fs::read_to_string(&metadata_lock).unwrap(),
                "existing target lock",
                "{level} replace={replace}"
            );
            assert_eq!(
                fs::read_to_string(&metadata_manifest).unwrap(),
                "existing target manifest"
            );
            assert_eq!(
                fs::read_to_string(&lock).unwrap(),
                "# original project lock"
            );
            assert_eq!(
                fs::read(&manifest).unwrap(),
                result.write_results[0].journal.as_ref().unwrap().before
            );
            assert_eq!(fs::read_link(&link).unwrap(), target);
            assert_eq!(result.summary.total_failed(), 1);
            for unit in &report.units {
                assert!(!unit.files.contains_key(&identity(&metadata_lock)));
                assert!(!unit.files.contains_key(&identity(&metadata_manifest)));
                for outcome in unit.files.values() {
                    if let FileOutcome::Conflict {
                        backup: Ok(path), ..
                    }
                    | FileOutcome::Failed {
                        backup: Ok(path), ..
                    } = outcome
                    {
                        assert_ne!(path.file_name().unwrap(), "originally-absent");
                        fs::remove_dir_all(path.parent().unwrap()).unwrap();
                    }
                }
            }
            let mut output = vec![];
            report.print(&mut output, true).unwrap();
            assert!(
                !String::from_utf8(output)
                    .unwrap()
                    .to_ascii_lowercase()
                    .contains("originally absent")
            );
        }
    }
}

#[test]
fn partial_mise_metadata_is_saved_before_a_new_receipt_marker() {
    for (marker, existing) in [
        ("uv.lock", "pyproject.toml"),
        ("aube-lock.yaml", "package.json"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let receipt = directory.join(".mise/locks/example/3.0.0");
        fs::create_dir_all(&receipt).unwrap();
        let metadata = receipt.join(existing);
        fs::write(&metadata, "existing partial metadata").unwrap();
        let mut result = result();
        let manifest = directory.join("mise.toml");
        update(
            &mut result,
            &manifest,
            Language::Mise,
            "[tools]\npython = \"1.0.0\"\n",
            "python",
        );
        let plan = plan(vec![job(
            directory,
            Language::Mise,
            std::slice::from_ref(&manifest),
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        tx.execute(|command| {
            fs::write(receipt.join(marker), "new receipt marker").unwrap();
            fs::write(&metadata, "changed partial metadata").unwrap();
            failure(command)
        });
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        assert_eq!(
            fs::read_to_string(&metadata).unwrap(),
            "existing partial metadata"
        );
        assert!(!receipt.join(marker).exists());
        assert_eq!(
            fs::read(&manifest).unwrap(),
            result.write_results[0].journal.as_ref().unwrap().before
        );
        assert_eq!(result.summary.total_failed(), 1);
    }
}

#[test]
fn no_manager_still_reports_observed_manifest_conflicts() {
    use crate::output::OutputFormatter;
    for deleted in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let (manifest, language, content, package) = if deleted {
            (
                directory.join("Gemfile"),
                Language::Ruby,
                "gem 'example', '1.0.0'\n",
                "example",
            )
        } else {
            (
                directory.join("gradle/libs.versions.toml"),
                Language::Java,
                "[libraries]\nexample = 'org.example:library:1.0.0'\n",
                "org.example:library",
            )
        };
        let mut result = result();
        update(&mut result, &manifest, language, content, package);
        let before = result.write_results[0]
            .journal
            .as_ref()
            .unwrap()
            .before
            .clone();
        if deleted {
            fs::remove_file(&manifest).unwrap();
        }
        let plan = plan(vec![job(
            directory,
            language,
            std::slice::from_ref(&manifest),
        )]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        assert_eq!(tx.commands().count(), 0);
        tx.execute(|_| panic!("manager should not be selected"));
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        assert_eq!(report.has_failures(), deleted);
        if deleted {
            assert!(!manifest.exists());
            let FileOutcome::Conflict {
                backup: Ok(copy), ..
            } = &report.units[0].files[&identity(&manifest)]
            else {
                panic!("external deletion needs a pre-write copy");
            };
            assert_eq!(fs::read(copy).unwrap(), before);
            let mut output = vec![];
            report.print(&mut output, true).unwrap();
            assert!(
                String::from_utf8(output)
                    .unwrap()
                    .contains("Pre-write copy")
            );
            fs::remove_dir_all(copy.parent().unwrap()).unwrap();
        } else {
            assert!(fs::read_to_string(&manifest).unwrap().contains("2.0.0"));
        }
        let mut output = vec![];
        crate::output::JsonFormatter::new(crate::output::Verbosity::Normal)
            .format(&result, &mut output)
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(value["summary"]["failed"], usize::from(deleted));
        assert_eq!(value["summary"]["updates"], usize::from(!deleted));
    }
}

#[test]
#[cfg(unix)]
fn unknown_mise_link_does_not_discard_owned_sibling_metadata() {
    for level in ["tool", "version"] {
        for unknown_first in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let directory = temp.path();
            let tree = directory.join(".mise/locks");
            let stable = tree.join("stable-tool/1.0.0");
            fs::create_dir_all(&stable).unwrap();
            fs::write(stable.join("uv.lock"), "original stable lock").unwrap();
            fs::write(stable.join("pyproject.toml"), "original stable manifest").unwrap();
            let target = directory.join("metadata-target");
            let receipt = target.join(if level == "tool" { "3.0.0" } else { "" });
            fs::create_dir_all(&receipt).unwrap();
            fs::write(receipt.join("uv.lock"), "existing unknown-target lock").unwrap();
            fs::write(
                receipt.join("pyproject.toml"),
                "existing unknown-target manifest",
            )
            .unwrap();
            let unknown_name = if unknown_first {
                "a-unknown"
            } else {
                "z-unknown"
            };
            let owned_name = if unknown_first { "z-owned" } else { "a-owned" };
            let unknown = tree.join(unknown_name);
            let link = if level == "tool" {
                unknown
            } else {
                unknown.join("3.0.0")
            };
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            let owned = tree.join(owned_name).join("2.0.0");
            let mut result = result();
            let manifest = directory.join("mise.toml");
            update(
                &mut result,
                &manifest,
                Language::Mise,
                "[tools]\nnode = \"1.0.0\"\n",
                "node",
            );
            let plan = plan(vec![job(
                directory,
                Language::Mise,
                std::slice::from_ref(&manifest),
            )]);
            let mut tx = InstallTransactions::begin(&plan, &result, directory);
            tx.execute(|command| {
                if unknown_first {
                    std::os::unix::fs::symlink(&target, &link).unwrap();
                }
                fs::create_dir_all(&owned).unwrap();
                fs::write(owned.join("aube-lock.yaml"), "new owned lock").unwrap();
                fs::write(owned.join("package.json"), "new owned manifest").unwrap();
                fs::write(stable.join("uv.lock"), "changed stable lock").unwrap();
                fs::write(stable.join("pyproject.toml"), "changed stable manifest").unwrap();
                if !unknown_first {
                    std::os::unix::fs::symlink(&target, &link).unwrap();
                }
                failure(command)
            });
            let report = tx.rollback();
            report.mark_summary(&mut result.summary);
            assert!(
                !owned.join("aube-lock.yaml").exists(),
                "{level} unknown_first={unknown_first}"
            );
            assert!(!owned.join("package.json").exists());
            assert_eq!(
                fs::read_to_string(stable.join("uv.lock")).unwrap(),
                "original stable lock"
            );
            assert_eq!(
                fs::read_to_string(stable.join("pyproject.toml")).unwrap(),
                "original stable manifest"
            );
            assert_eq!(
                fs::read_to_string(receipt.join("uv.lock")).unwrap(),
                "existing unknown-target lock"
            );
            assert_eq!(
                fs::read_to_string(receipt.join("pyproject.toml")).unwrap(),
                "existing unknown-target manifest"
            );
            assert_eq!(fs::read_link(&link).unwrap(), target);
            assert_eq!(
                fs::read(&manifest).unwrap(),
                result.write_results[0].journal.as_ref().unwrap().before
            );
            assert_eq!(result.summary.total_failed(), 1);
        }
    }
}

#[test]
fn uv_policy_error_keeps_excluded_and_nested_projects_independent() {
    for nested in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let a = directory.join("packages/a");
        let b = directory.join("packages/b");
        let mut result = result();
        let (manifest_a, lock) =
            shared_non_cargo_project(&mut result, directory, &a, Language::Python);
        let (manifest_b, _) =
            shared_non_cargo_project(&mut result, directory, &b, Language::Python);
        if nested {
            result.summary.manifests.pop();
            result.write_results.pop();
            update(
                &mut result,
                &manifest_b,
                Language::Python,
                "[project]\nname = \"example\"\nversion = \"0.1.0\"\ndependencies = [\"example==1.0.0\"]\n[tool.uv.workspace]\nmembers = []\n",
                "example",
            );
        } else {
            fs::write(
                directory.join("pyproject.toml"),
                "[tool.uv.workspace]\nmembers = [\"packages/*\"]\nexclude = [\"packages/b\"]\n",
            )
            .unwrap();
        }
        let mut broken = job(&a, Language::Python, std::slice::from_ref(&manifest_a));
        broken.policy = Err("simulated policy failure".into());
        let plan = plan(vec![
            broken,
            job(&b, Language::Python, std::slice::from_ref(&manifest_b)),
        ]);
        let mut tx = InstallTransactions::begin(&plan, &result, directory);
        let mut calls = vec![];
        tx.execute(|command| {
            calls.push(command.directory.clone());
            fs::write(b.join("uv.lock"), "successful independent lock").unwrap();
            success(command)
        });
        let report = tx.rollback();
        report.mark_summary(&mut result.summary);
        assert_eq!(calls, vec![identity(&b)]);
        assert_eq!(fs::read_to_string(&lock).unwrap(), "# original shared lock");
        assert_eq!(
            fs::read_to_string(b.join("uv.lock")).unwrap(),
            "successful independent lock"
        );
        assert_eq!(result.summary.total_failed(), 1);
        assert_eq!(result.summary.total_updates(), 1);
    }
}

mod managers;
