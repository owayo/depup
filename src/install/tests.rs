use super::*;
use crate::cli::CliArgs;
use crate::domain::{
    Dependency, ManifestUpdateResult, UpdateSummary, VersionSpec, VersionSpecKind,
};
use clap::Parser;

#[test]
fn no_manifest_updates_still_plan_an_existing_rust_lock_audit() {
    let temp = tempfile::tempdir().unwrap();
    write_lock(temp.path(), "1.0.1");
    let mut args = CliArgs::parse_from(["depup", "--age", "2w"]);
    args.path = temp.path().to_path_buf();
    let orchestrator = Orchestrator::new(args).unwrap();
    let mut summary = UpdateSummary::new(false);
    summary.add_manifest(ManifestUpdateResult::new(
        temp.path().join("Cargo.toml"),
        Language::Rust,
    ));
    let result = OrchestratorResult {
        summary,
        write_results: Vec::new(),
        errors: Vec::new(),
    };
    let plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
    let audit = plan.rust_audit_plan(&orchestrator, &result);
    assert_eq!(audit.locks.len(), 1);
    assert_eq!(audit.locks[0].baseline["pkg"], vec!["1.0.1"]);
}

#[test]
fn invalid_baseline_is_not_treated_as_a_new_lock() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("Cargo.lock"), "broken {{").unwrap();
    let mut args = CliArgs::parse_from(["depup", "--age", "2w"]);
    args.path = temp.path().to_path_buf();
    let orchestrator = Orchestrator::new(args).unwrap();
    let result = result_with_update(temp.path().join("Cargo.toml"), Language::Rust);
    let plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
    write_lock(temp.path(), "1.0.1");
    let audit = plan.rust_audit_plan(&orchestrator, &result);
    assert!(audit.locks[0].baseline_problem.is_some());
}

#[test]
fn pnpm_jobs_reuse_groups_in_summary_order_and_recheck_after_a_lock_change() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let mut args = CliArgs::parse_from(["depup", "--no-age"]);
    args.path = root.clone();
    let orchestrator = Orchestrator::new(args).unwrap();
    std::fs::write(root.join("pnpm-workspace.yaml"), "packages: ['apps/*']\n").unwrap();
    let paths = ["b", "a"].map(|name| {
        let dir = root.join("apps").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("package.json");
        std::fs::write(&path, "{}").unwrap();
        path
    });
    let mut result = result_with_update(paths[0].clone(), Language::Node);
    result
        .summary
        .add_manifest(ManifestUpdateResult::new(&paths[1], Language::Node));
    crate::manifest::workspace_counts::take();
    let plan = InstallPlan::new(&orchestrator, &result, &None, &root);
    assert_eq!(crate::manifest::workspace_counts::take().expansions, 1);
    assert_eq!(plan.jobs.len(), 1);
    assert_eq!(plan.jobs[0].manifests, paths);
    assert_eq!(plan.node_audits[0].manifests, paths);

    std::fs::write(root.join("apps/a/package-lock.json"), "{}").unwrap();
    let plan = InstallPlan::new(&orchestrator, &result, &None, &root);
    assert_eq!(plan.node_audits.len(), 2);
    assert_eq!(plan.jobs[0].manifests, paths[..1]);
    assert_eq!(plan.node_audits[1].manifests, paths[1..]);
}

#[test]
fn unchanged_node_workspace_uses_all_members_strictest_age() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let member = root.join("apps/web");
    let other = root.join("apps/worker");
    for directory in [root, member.as_path(), other.as_path()] {
        std::fs::create_dir_all(directory).unwrap();
        std::fs::write(directory.join("package.json"), "{\"name\":\"example\"}").unwrap();
    }
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        "packages:\n  - 'apps/*'\n",
    )
    .unwrap();
    std::fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
    std::fs::write(other.join(".npmrc"), "minimum-release-age=30d\n").unwrap();
    let mut args = CliArgs::parse_from(["depup", "--no-age"]);
    args.path = member.clone();
    let orchestrator = Orchestrator::new(args).unwrap();
    let mut result = result_with_update(member.join("package.json"), Language::Node);
    let plan = InstallPlan::new(&orchestrator, &result, &None, &member);
    assert_eq!(plan.jobs.len(), 1);
    assert_eq!(plan.jobs[0].directory, std::fs::canonicalize(root).unwrap());
    assert_eq!(
        plan.jobs[0].policy.as_ref().unwrap().min_age,
        Some(std::time::Duration::from_secs(30 * 86400))
    );
    result.summary.manifests[0].results.clear();
    let plan = InstallPlan::new(&orchestrator, &result, &None, &member);
    assert!(plan.jobs.is_empty());
    assert_eq!(plan.node_audits.len(), 1);
    assert_eq!(
        plan.node_audits[0].policy.as_ref().unwrap().min_age,
        Some(std::time::Duration::from_secs(30 * 86400))
    );
}

#[test]
fn shared_install_includes_a_member_with_no_updates_and_does_not_mix_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workspace");
    let member = root.join("member");
    let sibling = temp.path().join("other");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(member.join(".npmrc"), "minimum-release-age=30d\n").unwrap();
    std::fs::write(sibling.join(".npmrc"), "minimum-release-age=90d\n").unwrap();
    let mut args = CliArgs::parse_from(["depup", "--no-age"]);
    args.path = temp.path().to_path_buf();
    let orchestrator = Orchestrator::new(args).unwrap();
    let mut result = result_with_update(root.join("package.json"), Language::Node);
    for dir in [&member, &sibling] {
        result.summary.add_manifest(ManifestUpdateResult::new(
            dir.join("package.json"),
            Language::Node,
        ));
    }
    let policy = install_age_policy(&orchestrator, &result, &root, Language::Node).unwrap();
    assert_eq!(
        policy.min_age,
        Some(std::time::Duration::from_secs(30 * 86400))
    );
    assert!(policy.exemptions.is_empty());
}

#[test]
fn a_missing_lock_is_an_unverified_age_audit() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("Cargo.toml"),
        "[package]\nname = 'example'\nversion = '0.1.0'\n[lib]\npath = 'lib.rs'\n",
    )
    .unwrap();
    std::fs::write(temp.path().join("lib.rs"), "").unwrap();
    let mut args = CliArgs::parse_from(["depup", "--age", "2w", "--quiet"]);
    args.path = temp.path().to_path_buf();
    let orchestrator = Orchestrator::new(args).unwrap();
    let result = result_with_update(temp.path().join("Cargo.toml"), Language::Rust);
    let plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
    assert_eq!(plan.jobs[0].scope, Ok(InstallScope::CargoWorkspace));
    let audit = plan.rust_audit_plan(&orchestrator, &result);
    assert!(audit.locks.is_empty());
    assert_eq!(audit.missing_lock_dirs, vec![temp.path().to_path_buf()]);
}

#[test]
fn lock_policy_includes_siblings_when_started_inside_a_member() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let member = root.join("member");
    let other = root.join("other");
    for dir in [&member, &other] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = 'example'\nversion = '1.0.0'\n",
        )
        .unwrap();
    }
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['member', 'other']\n",
    )
    .unwrap();
    std::fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
    std::fs::write(other.join(".npmrc"), "minimum-release-age=30d\n").unwrap();
    let mut args = CliArgs::parse_from(["depup", "--no-age"]);
    args.path = member.clone();
    let orchestrator = Orchestrator::new(args).unwrap();
    let result = result_with_update(member.join("Cargo.toml"), Language::Rust);
    let groups = RustLockGroups::collect(&orchestrator, &result);
    assert_eq!(groups.locks.len(), 1);
    let policy = &groups.locks.values().next().unwrap().policy;
    assert_eq!(
        policy.min_age,
        Some(std::time::Duration::from_secs(30 * 86400))
    );
    assert!(policy.exemptions.is_empty());
}

fn updated_manifest(path: PathBuf, language: Language) -> ManifestUpdateResult {
    let spec = VersionSpec::new(VersionSpecKind::Caret, "1.0.0", "1.0.0");
    let dep = Dependency::production("pkg", spec, language);
    let mut manifest = ManifestUpdateResult::new(path, language);
    manifest.add_result(UpdateResult::update(dep, "2.0.0"));
    manifest
}

fn result_with_update(path: PathBuf, language: Language) -> OrchestratorResult {
    result_with_manifests([updated_manifest(path, language)])
}

fn result_with_manifests(
    manifests: impl IntoIterator<Item = ManifestUpdateResult>,
) -> OrchestratorResult {
    let mut summary = UpdateSummary::new(false);
    summary.manifests.extend(manifests);
    OrchestratorResult {
        summary,
        write_results: Vec::new(),
        errors: Vec::new(),
    }
}

#[test]
fn test_nearest_monorepo_dir_uses_deepest_match() {
    let root = PathBuf::from("/repo");
    let app = PathBuf::from("/repo/apps/web");
    let manifest = app.join("package.json");
    let dirs = vec![root.clone(), app.clone()];

    assert_eq!(nearest_monorepo_dir(&manifest, &dirs, &root), app);
}

#[test]
fn test_build_install_map_uses_nested_monorepo_dir() {
    let root = PathBuf::from("/repo");
    let app = PathBuf::from("/repo/apps/web");
    let result = result_with_update(app.join("package.json"), Language::Node);
    let dirs = Some(vec![root.clone(), app.clone()]);

    let install_map = build_install_map(&result, &dirs, &root, &mut NodeWorkspaces::default());

    assert_eq!(install_map.len(), 1);
    assert_eq!(install_map[&app].len(), 1);
    assert_eq!(install_map[&app][0].language, Language::Node);
}

#[test]
fn independent_python_projects_resolve_each_install_directory_once() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::write(root.join(".depup"), "").unwrap();
    let mut args = CliArgs::parse_from(["depup", "--no-age"]);
    args.path = root.into();
    let orchestrator = Orchestrator::new(args).unwrap();
    let dirs: Vec<_> = (0..50)
        .map(|index| root.join(format!("project-{index:02}")))
        .collect();
    let mut result = result_with_manifests(dirs.iter().rev().map(|directory| {
        std::fs::create_dir(directory).unwrap();
        let path = directory.join("pyproject.toml");
        std::fs::write(&path, "[project]\ndependencies = ['pkg>=1.0.0']\n").unwrap();
        updated_manifest(path, Language::Python)
    }));
    // ジョブのない言語は所属を調べない。
    result.summary.add_manifest(ManifestUpdateResult::new(
        root.join("Gemfile"),
        Language::Ruby,
    ));

    INSTALL_DIRECTORY_CALLS.set(0);
    let plan = InstallPlan::new(&orchestrator, &result, &Some(dirs.clone()), root);
    assert_eq!(INSTALL_DIRECTORY_CALLS.get(), dirs.len());
    assert_eq!(plan.jobs.len(), dirs.len());
    for (job, directory) in plan.jobs.iter().zip(&dirs) {
        assert_eq!(&job.directory, directory);
        assert_eq!(job.language, Language::Python);
        assert_eq!(job.manifests, [directory.join("pyproject.toml")]);
    }
}

#[test]
fn uv_install_groups_keep_unchanged_members_in_summary_order_and_excludes_separate() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::write(root.join(".depup"), "").unwrap();
    std::fs::write(
        root.join("pyproject.toml"),
        "[tool.uv.workspace]\nmembers = ['packages/*']\nexclude = ['packages/excluded']\n",
    )
    .unwrap();
    let dirs = ["z", "excluded", "a", "b"].map(|name| root.join("packages").join(name));
    let [first, excluded, changed, last] = dirs.each_ref().map(|directory| {
        std::fs::create_dir_all(directory).unwrap();
        let path = directory.join("pyproject.toml");
        std::fs::write(&path, "[project]\n").unwrap();
        path
    });
    let result = result_with_manifests([
        ManifestUpdateResult::new(&first, Language::Python),
        updated_manifest(excluded.clone(), Language::Python),
        updated_manifest(root.join("go.mod"), Language::Go),
        updated_manifest(changed.clone(), Language::Python),
        ManifestUpdateResult::new(&last, Language::Python),
    ]);

    INSTALL_DIRECTORY_CALLS.set(0);
    let jobs = build_install_map(
        &result,
        &Some(dirs.to_vec()),
        root,
        &mut NodeWorkspaces::default(),
    );
    assert_eq!(
        INSTALL_DIRECTORY_CALLS.get(),
        result.summary.manifests.len()
    );
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[root].len(), 2);
    assert_eq!(jobs[root][0].language, Language::Go);
    assert_eq!(jobs[root][0].manifests, [root.join("go.mod")]);
    assert_eq!(jobs[root][1].language, Language::Python);
    assert_eq!(jobs[root][1].manifests, [first, changed, last]);
    assert_eq!(jobs[&dirs[1]].len(), 1);
    assert_eq!(jobs[&dirs[1]][0].manifests, [excluded]);
}

fn write_lock(directory: &Path, version: &str) {
    std::fs::write(directory.join("Cargo.lock"), format!(
        "version = 4\n[[package]]\nname = 'pkg'\nversion = '{version}'\nsource = 'registry+https://github.com/rust-lang/crates.io-index'\n"
    )).unwrap();
}

#[test]
fn audit_keeps_the_pre_install_baseline_and_displayed_target() {
    let temp = tempfile::tempdir().unwrap();
    let mut args = CliArgs::parse_from(["depup", "--age", "2w"]);
    args.path = temp.path().to_path_buf();
    let orchestrator = Orchestrator::new(args).unwrap();
    let result = result_with_update(temp.path().join("Cargo.toml"), Language::Rust);
    write_lock(temp.path(), "1.0.0");
    let plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
    write_lock(temp.path(), "2.0.1");
    let audit = plan.rust_audit_plan(&orchestrator, &result);
    assert_eq!(audit.locks.len(), 1);
    assert_eq!(audit.locks[0].baseline["pkg"], vec!["1.0.0"]);
    assert_eq!(audit.locks[0].preferred["pkg"], vec!["2.0.0"]);
    let reports = audit.mismatch_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].0, temp.path().join("Cargo.toml"));
    assert_eq!(reports[0].1[0].locked, "2.0.1");
}

/// `result_with_update` の更新を、マニフェストへ書き込めなかったことにした結果
fn result_with_failed_update(path: PathBuf, language: Language) -> OrchestratorResult {
    let mut result = result_with_update(path, language);
    result.summary.manifests[0].record_write_error(0, "Failed to update pkg");
    result
}

#[test]
fn build_install_map_skips_manifest_whose_updates_all_failed() {
    // 回帰 (#21): 書き込めなかった更新しかないマニフェストは何も書き換えていないので、
    // install の理由にしない (Rust の install は lock 全体を上げる `cargo update`)
    let root = PathBuf::from("/repo");
    let result = result_with_failed_update(root.join("Cargo.toml"), Language::Rust);

    assert!(build_install_map(&result, &None, &root, &mut NodeWorkspaces::default()).is_empty());
}

#[test]
fn audit_does_not_treat_an_unwritten_update_as_displayed() {
    // 書き込めなかった更新先は、差し戻し先の候補にも「表示した更新先と lock の食い違い」の
    // 注記にも使わない。lock の監査そのものは今までどおり計画する
    let temp = tempfile::tempdir().unwrap();
    let mut args = CliArgs::parse_from(["depup", "--age", "2w"]);
    args.path = temp.path().to_path_buf();
    let orchestrator = Orchestrator::new(args).unwrap();
    let result = result_with_failed_update(temp.path().join("Cargo.toml"), Language::Rust);
    write_lock(temp.path(), "1.0.0");
    let plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
    write_lock(temp.path(), "2.0.1");
    let audit = plan.rust_audit_plan(&orchestrator, &result);
    assert_eq!(audit.locks.len(), 1);
    assert_eq!(audit.locks[0].baseline["pkg"], vec!["1.0.0"]);
    assert!(!audit.locks[0].preferred.contains_key("pkg"));
    assert!(audit.mismatch_reports().is_empty());
}

#[test]
fn missing_locks_resolve_each_scoped_manifest_once_even_on_error() {
    let job = |directory: &str, language, scope| InstallJob {
        directory: directory.into(),
        language,
        scope,
        manifests: vec![],
        policy: Err("unused".into()),
    };
    let jobs = [
        job("a", Language::Rust, Ok(InstallScope::CargoFull)),
        job("b", Language::Rust, Ok(InstallScope::CargoWorkspace)),
        job("full", Language::Rust, Ok(InstallScope::Full)),
        job("node", Language::Node, Ok(InstallScope::Full)),
        job("blocked", Language::Rust, Err("stopped".into())),
    ];
    let dirs = ["b/member", "full/sub", "unknown", "node", "blocked"].map(PathBuf::from);
    let mut calls = Vec::new();
    let missing = missing_rust_locks(dirs.to_vec(), &jobs, |manifest| {
        let parent = manifest.parent().unwrap();
        calls.push(parent.to_owned());
        if parent == dirs[0] {
            Ok("b".into())
        } else if parent == dirs[2] {
            Err("unknown workspace".into())
        } else {
            Ok(parent.to_owned())
        }
    });
    assert_eq!(missing, dirs[..2]);
    assert_eq!(
        calls,
        [
            dirs[0].clone(),
            dirs[2].clone(),
            dirs[3].clone(),
            dirs[4].clone()
        ]
    );
}

#[test]
fn a_lock_created_by_install_has_an_empty_baseline() {
    let temp = tempfile::tempdir().unwrap();
    let mut args = CliArgs::parse_from(["depup", "--age", "2w"]);
    args.path = temp.path().to_path_buf();
    let orchestrator = Orchestrator::new(args).unwrap();
    let result = result_with_update(temp.path().join("Cargo.toml"), Language::Rust);
    let plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
    write_lock(temp.path(), "2.0.0");
    let audit = plan.rust_audit_plan(&orchestrator, &result);
    assert!(audit.missing_lock_dirs.is_empty());
    assert_eq!(audit.locks.len(), 1);
    assert!(audit.locks[0].baseline.is_empty());
}
