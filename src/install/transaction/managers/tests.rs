use super::*;
use crate::domain::{
    Dependency, ManifestUpdateResult, SkipReason, UpdateResult, VersionSpec, VersionSpecKind,
};
use crate::orchestrator::OrchestratorResult;
use crate::test_support::exec::{launchable, same_program};
use crate::test_support::mise::current_tools;
use std::fs;

fn dependency(name: &str, language: Language) -> Dependency {
    Dependency::new(
        name,
        VersionSpec::new(VersionSpecKind::Exact, "1.0.0", "1.0.0"),
        false,
        language,
    )
}

fn result(manifests: Vec<ManifestUpdateResult>) -> OrchestratorResult {
    let mut summary = crate::domain::UpdateSummary::new(false);
    for manifest in manifests {
        summary.add_manifest(manifest);
    }
    OrchestratorResult {
        summary,
        write_results: vec![],
        errors: vec![],
    }
}

#[test]
fn updated_declarations_lists_written_package_manager_updates_of_mise_configs() {
    let temp = tempfile::tempdir().unwrap();
    let root = identity(temp.path());
    let config = root.join("mise.toml");
    let nested = root.join("app/.config/mise.toml");
    for path in [&config, &nested] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "[tools]\n").unwrap();
    }
    let mut written = ManifestUpdateResult::new(&config, Language::Mise);
    written.add_result(UpdateResult::update(
        dependency("aqua:pnpm/pnpm", Language::Mise),
        "2.0.0",
    ));
    written.add_result(UpdateResult::update(
        dependency("core:bun", Language::Mise),
        "1.4.5",
    ));
    // Node のパッケージマネージャーではないツールと、更新しなかった宣言は数えない
    written.add_result(UpdateResult::update(
        dependency("node", Language::Mise),
        "2.0.0",
    ));
    written.add_result(UpdateResult::skip(
        dependency("yarn", Language::Mise),
        SkipReason::AlreadyLatest,
    ));
    let mut nested_result = ManifestUpdateResult::new(&nested, Language::Mise);
    nested_result.add_result(UpdateResult::update(
        dependency("npm", Language::Mise),
        "2.0.0",
    ));
    // 書き込めなかった宣言は mise が入れていないので、解決し直さない
    nested_result.add_result(UpdateResult::update(
        dependency("pnpm", Language::Mise),
        "2.0.0",
    ));
    nested_result.record_write_error(1, "simulated write failure");
    // mise 以外のマニフェストの同名の依存は宣言ではない
    let mut node = ManifestUpdateResult::new(root.join("package.json"), Language::Node);
    node.add_result(UpdateResult::update(
        dependency("pnpm", Language::Node),
        "2.0.0",
    ));

    let declarations = updated_declarations(&result(vec![written, nested_result, node]));
    let found: Vec<_> = declarations
        .iter()
        .map(|declaration| {
            (
                declaration.config.clone(),
                declaration.project.clone(),
                declaration.manager,
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            (identity(&config), root.clone(), "pnpm"),
            (identity(&config), root.clone(), "bun"),
            (identity(&nested), root.join("app"), "npm"),
        ]
    );
}

#[test]
fn updated_declarations_ignores_unmodified_mise_configs() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("mise.toml");
    let mut skipped = ManifestUpdateResult::new(&config, Language::Mise);
    skipped.add_result(UpdateResult::skip(
        dependency("pnpm", Language::Mise),
        SkipReason::AlreadyLatest,
    ));
    assert!(updated_declarations(&result(vec![skipped])).is_empty());
}

#[test]
fn probe_runs_mise_in_the_job_directory_without_trusting_configs() {
    let temp = tempfile::tempdir().unwrap();
    let command = probe(temp.path(), &["which", "--", "pnpm"]);
    assert_eq!(command.language, Language::Mise);
    assert_eq!(command.directory, temp.path());
    assert_eq!(command.argv, ["mise", "which", "--", "pnpm"]);
    assert!(command.env.iter().all(|(name, _)| name != "MISE_YES"));
    assert_eq!(command.path_prefix, None);
}

#[test]
fn governs_only_when_an_updated_config_declares_the_manager_for_the_directory() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("mise.toml");
    let child = temp.path().join("app/mise.toml");
    for path in [&config, &child] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "[tools]\n").unwrap();
    }
    let configs = BTreeSet::from([identity(&config)]);

    assert_eq!(
        governs(
            &current_tools("pnpm", "2.0.0", &config, true),
            "pnpm",
            &configs
        ),
        Ok(true)
    );
    // バックエンドを書いた宣言も同じマネージャー
    assert_eq!(
        governs(
            &current_tools("aqua:pnpm/pnpm", "2.0.0", &config, true),
            "pnpm",
            &configs
        ),
        Ok(true)
    );
    // 子の設定が上書きしているディレクトリでは、更新した宣言は使われない
    assert_eq!(
        governs(
            &current_tools("pnpm", "1.0.0", &child, true),
            "pnpm",
            &configs
        ),
        Ok(false)
    );
    // 別のマネージャーの宣言は関係しない
    assert_eq!(
        governs(
            &current_tools("yarn", "2.0.0", &config, true),
            "pnpm",
            &configs
        ),
        Ok(false)
    );
    assert_eq!(governs("{}\n", "pnpm", &configs), Ok(false));
    // 環境変数などファイルでない出どころと、相対パスは宣言と比べられない
    let relative = serde_json::json!({
        "pnpm": [
            { "version": "2.0.0", "installed": true, "source": { "type": "env" } },
            { "version": "2.0.0", "installed": true, "source": { "path": "mise.toml" } },
            { "version": "2.0.0", "installed": true },
        ]
    })
    .to_string();
    assert_eq!(governs(&relative, "pnpm", &configs), Ok(false));
}

#[test]
fn governs_rejects_an_updated_declaration_that_mise_has_not_installed() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("mise.toml");
    fs::write(&config, "[tools]\n").unwrap();
    let configs = BTreeSet::from([identity(&config)]);
    assert_eq!(
        governs(
            &current_tools("pnpm", "2.0.0", &config, false),
            "pnpm",
            &configs
        ),
        Err("mise has not installed pnpm 2.0.0".into())
    );
    let error = governs("mise: command not found", "pnpm", &configs).unwrap_err();
    assert!(
        error.starts_with("mise ls --current --json printed invalid JSON"),
        "{error}"
    );
}

#[test]
fn executable_uses_the_program_mise_resolved_and_its_directory() {
    let temp = tempfile::tempdir().unwrap();
    let bin = temp.path().join("installs/pnpm/2.0.0");
    let program = launchable(&bin, "pnpm");
    let resolved = executable(&format!("\n{}\n", program.display()), "pnpm", temp.path()).unwrap();
    assert_eq!(resolved.manager, "pnpm");
    assert!(same_program(&resolved.program, &program), "{resolved:?}");
    assert_eq!(resolved.bin_dir, bin);
}

/// 回帰テスト (#237): Windows の `mise which npm` は拡張子のない名前を返す。
/// 同じディレクトリの起動できるシム (`npm.cmd`) を選び直す
#[test]
fn executable_reselects_a_launchable_file_from_the_resolved_directory() {
    let temp = tempfile::tempdir().unwrap();
    let bin = temp.path().join("installs/node/2.0.0");
    let shim = launchable(&bin, "npm");
    let printed = bin.join("npm");
    if cfg!(windows) {
        // 起動できない拡張子なしのスクリプト
        fs::write(&printed, "#!/bin/sh\n").unwrap();
    }
    let resolved = executable(&printed.display().to_string(), "npm", temp.path()).unwrap();
    assert!(same_program(&resolved.program, &shim), "{resolved:?}");
    assert_eq!(resolved.bin_dir, bin);
}

#[test]
fn executable_rejects_output_that_does_not_name_an_executable() {
    let temp = tempfile::tempdir().unwrap();
    assert_eq!(
        executable(" \n", "pnpm", temp.path()).unwrap_err(),
        "mise which pnpm printed no path"
    );
    assert_eq!(
        executable("bin/pnpm\n", "pnpm", temp.path()).unwrap_err(),
        "mise which pnpm printed a relative path: bin/pnpm"
    );
    let missing = temp.path().join("installs/pnpm/2.0.0/pnpm");
    assert_eq!(
        executable(&missing.display().to_string(), "pnpm", temp.path()).unwrap_err(),
        format!(
            "mise resolved pnpm to {}, which is not an executable",
            missing.display()
        )
    );
}

#[test]
fn resolved_pnpm_is_used_only_for_the_directory_it_was_resolved_for() {
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("app");
    let other = temp.path().join("other");
    let npm_project = temp.path().join("npm-project");
    for directory in [&app, &other, &npm_project] {
        fs::create_dir_all(directory).unwrap();
    }
    let pnpm = launchable(&temp.path().join("installs/pnpm/2.0.0"), "pnpm");
    let npm = launchable(&temp.path().join("installs/node/2.0.0"), "npm");
    let mut resolved = ResolvedManagers::default();
    resolved.insert(
        &app,
        ResolvedManager {
            manager: "pnpm",
            program: pnpm.clone(),
            bin_dir: pnpm.parent().unwrap().into(),
        },
    );
    resolved.insert(
        &npm_project,
        ResolvedManager {
            manager: "npm",
            program: npm.clone(),
            bin_dir: npm.parent().unwrap().into(),
        },
    );
    // 同じディレクトリを別の書き方で引いても、解決し直した pnpm を返す
    assert_eq!(resolved.pnpm(&app.join(".")), pnpm);
    assert_eq!(resolved.pnpm(&other), resolve_program("pnpm", &other));
    // npm を解決し直したディレクトリの pnpm は、起動時の PATH から探す
    assert_eq!(
        resolved.pnpm(&npm_project),
        resolve_program("pnpm", &npm_project)
    );
}
