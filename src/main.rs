//! depup - 多言語対応の依存関係アップデーター CLI ツール
//!
//! 複数のプログラミング言語の依存関係を更新するツール:
//! - Node.js（package.json）対応
//! - Python（pyproject.toml）対応
//! - Rust（Cargo.toml）対応
//! - Go（go.mod）対応
//! - Ruby（Gemfile）対応
//! - PHP（composer.json）対応
//! - Java（build.gradle / build.gradle.kts）対応

use clap::Parser;
use depup::cli::CliArgs;
use depup::config::DepupConfig;
use depup::domain::ReferenceOutcome;
use depup::global_config::{GlobalConfigFile, resolve_max_change, resolve_osv};
use depup::install::InstallPlan;
use depup::orchestrator::Orchestrator;
use depup::output::{OutputConfig, create_formatter};
use std::io::{self, Write};
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let args = CliArgs::parse();

    // バージョンフラグの処理
    if args.print_version {
        println!("depup {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    // --cd が指定されている場合はディレクトリを変更
    if let Some(ref dir) = args.directory
        && let Err(e) = std::env::set_current_dir(dir)
    {
        eprintln!(
            "Error: cannot change to directory '{}': {}",
            dir.display(),
            e
        );
        return ExitCode::FAILURE;
    }

    // メインロジックを実行してエラーを処理
    match run(args).await {
        Ok(exit_code) => exit_code,
        Err(e) => {
            eprintln!("Error: {}", e);
            ExitCode::FAILURE
        }
    }
}

/// アプリケーションのメインロジック
async fn run(args: CliArgs) -> anyhow::Result<ExitCode> {
    let mut args = args;

    // --cd 適用後の PATH を全モードで検査し、空のディレクトリと区別する。
    let path = &args.path;
    let metadata = path.metadata().map_err(|error| {
        anyhow::anyhow!(
            "cannot access target directory '{}': {error}",
            path.display()
        )
    })?;
    anyhow::ensure!(
        metadata.is_dir(),
        "target path '{}' is not a directory",
        path.display()
    );

    // グローバル設定 (~/.config/depup/config.toml) を読み込み、
    // CLI > config > 組み込みデフォルトの優先順位で age / osv を確定する。
    let config_file = if args.dry_run || args.audit_lock {
        GlobalConfigFile::load_existing()
    } else {
        GlobalConfigFile::load()
    };
    let global_config = config_file.as_ref().map(|config| &config.common);
    // age はプロジェクト設定 (pnpm/bun の minimumReleaseAge) と統合判定するため
    // orchestrator 側の build_filter で最終解決する。main では生の CLI 値を保持。
    if args.submodules {
        for (requested, option) in [
            (args.osv, "--osv"),
            (args.no_osv, "--no-osv"),
            (args.no_osv_risk_tradeoff, "--no-osv-risk-tradeoff"),
            (args.include_pinned, "--include-pinned"),
        ] {
            if requested {
                eprintln!("Warning: {option} has no effect with --submodules");
            }
        }
        if !args.submodule_tags && args.max_change.is_some() {
            eprintln!(
                "Warning: --max-change has no effect on submodule branches. Use --submodule-tags to compare versions."
            );
        }
    }
    args.osv = !args.submodules
        && !args.github_actions
        && resolve_osv(args.osv, args.no_osv, global_config);
    // プロジェクトごとの mise の更新幅に適用するため、CLI の明示指定を保持する。
    let orchestrator_args = args.clone();
    args.max_change = resolve_max_change(args.max_change, global_config);
    args.validate_refresh_lock().map_err(anyhow::Error::msg)?;

    // verbose モードではバージョン情報を表示
    if args.verbose {
        eprintln!("depup v{}", env!("CARGO_PKG_VERSION"));
        eprintln!("Target: {}", args.path.display());
        if args.dry_run {
            eprintln!("Mode: dry-run");
        }
        match args.age {
            Some(age) => eprintln!("Age filter (CLI): {}s", age.as_secs()),
            None if args.no_age => eprintln!(
                "Age filter: --no-age (still overridden by project minimumReleaseAge if present)"
            ),
            None => {
                eprintln!("Age filter: (resolved by orchestrator from project / config / default)")
            }
        }
        if !args.submodules {
            eprintln!(
                "OSV vulnerability check: {}",
                if args.osv { "enabled" } else { "disabled" }
            );
        }
    }

    // .depup モノレポ設定を確認
    let monorepo_config = if args.submodules || args.github_actions {
        None
    } else {
        DepupConfig::from_dir(&args.path)
    };

    // オーケストレーターを作成 (global_config を渡して age 解決に利用)
    let orchestrator = Orchestrator::new(orchestrator_args)?.with_config_file(config_file);

    if args.audit_lock {
        let dirs = monorepo_config.map_or_else(
            || vec![args.path.clone()],
            |config| config.directories_with_root(&args.path),
        );
        let report = orchestrator.audit_locks(&dirs).await;
        if args.json {
            serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
            println!();
        } else {
            for finding in &report.findings {
                let kind = if finding.malware {
                    "MALWARE"
                } else {
                    "ADVISORY"
                };
                let ids = finding
                    .advisories
                    .iter()
                    .flat_map(|a| std::iter::once(&a.id).chain(&a.aliases))
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                println!(
                    "{kind} {} {}@{} ({ids})",
                    finding.ecosystem, finding.package, finding.version
                );
                for parent in &finding.via {
                    println!("  via {parent}");
                }
                for (id, versions) in &finding.reported_fixes {
                    println!("  {id} fixed versions: {}", versions.join(", "));
                }
                if finding.ecosystem == "crates.io" {
                    println!(
                        "  Review cargo update -p {}@{} or depup --install --refresh-lock --rust",
                        finding.package, finding.version
                    );
                }
            }
            println!(
                "OSV: {} versions checked, {} affected",
                report.checked,
                report.findings.len()
            );
        }
        report_audit_failures(&report, &mut io::stderr().lock())?;
        return Ok(if report.failed() {
            ExitCode::from(2)
        } else {
            ExitCode::SUCCESS
        });
    }

    let (mut result, monorepo_dirs) = if let Some(config) = monorepo_config {
        let dirs = config.directories_with_root(&args.path);
        if args.verbose {
            eprintln!("Monorepo mode: {} directories", dirs.len());
            for dir in &dirs {
                eprintln!("  - {}", dir.display());
            }
        }
        let r = orchestrator.run_directories(&dirs).await;
        (r, Some(dirs))
    } else {
        let r = orchestrator.run().await;
        (r, None)
    };

    // CLI オプションに基づいて出力フォーマッターを作成
    let output_config =
        OutputConfig::from_cli(args.json, args.diff, args.verbose, args.quiet, args.dry_run);
    let formatter = create_formatter(output_config);

    // 結果を出力
    let mut stdout = io::stdout().lock();
    let defer_output = args.install && !args.dry_run;
    if !defer_output {
        formatter.format(&result, &mut stdout)?;
        stdout.flush()?;
    }

    report_diagnostics(&result, args.verbose);

    let mut age_audit_failed = false;
    // dry-run でない場合、要求があればパッケージマネージャの install を実行
    if args.install && !args.dry_run {
        let plan = InstallPlan::new_scoped(
            &orchestrator,
            &result,
            &monorepo_dirs,
            &args.path,
            !args.only.is_empty(),
        );
        // 他の言語の install が失敗しても、Rust / Node lock の監査は行う。
        age_audit_failed = finish_install(
            &args,
            &orchestrator,
            &plan,
            &mut result,
            formatter.as_ref(),
            &mut stdout,
            defer_output,
        )
        .await?;
    }

    // 適切な終了コードを返す。
    // OSV 警告は「脆弱な候補を検出して安全な版へフォールバックした」という
    // 設計どおりの正常動作の通知なので、エラー扱い (exit code 2) にしない。
    let has_errors = result.errors.iter().any(|e| !e.is_warning());

    if has_errors
        || age_audit_failed
        || ((args.submodules || args.github_actions) && result.summary.total_failed() > 0)
    {
        // 部分的な成功 - 一部エラーが発生
        Ok(ExitCode::from(2))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

/// --audit-lock は通常の更新結果を経由しない。終了コードに影響する検出だけを通知する。
fn report_audit_failures(
    report: &depup::orchestrator::lock_audit::Report,
    stderr: &mut impl Write,
) -> io::Result<()> {
    for error in &report.errors {
        writeln!(stderr, "OSV: {error}")?;
    }
    for finding in report.findings.iter().filter(|finding| finding.malware) {
        writeln!(
            stderr,
            "OSV: MALWARE {} {}@{}",
            finding.ecosystem, finding.package, finding.version
        )?;
    }
    Ok(())
}

/// stdout の形式によらず失敗理由を通知する。install 中の失敗は install 側が報告する。
fn report_diagnostics(result: &depup::orchestrator::OrchestratorResult, verbose: bool) {
    if verbose && !result.errors.is_empty() {
        eprintln!();
        eprintln!("Errors encountered:");
        for error in &result.errors {
            eprintln!("  - {error}");
        }
    } else {
        for error in result.errors.iter().filter(|e| !e.is_warning()) {
            eprintln!("Error: {error}");
        }
    }

    // 参照ごとの失敗は errors とは別に記録される。
    for module in result.summary.submodules.iter().flatten() {
        if let ReferenceOutcome::Failed { error } = &module.outcome {
            eprintln!("Error: submodule {} failed: {error}", module.path);
        }
    }
    for workflow in result.summary.github_actions.iter().flatten() {
        for action in &workflow.actions {
            if let ReferenceOutcome::Failed { error } = &action.outcome {
                eprintln!(
                    "Error: {}:{} {} failed: {error}",
                    workflow.path.display(),
                    action.line,
                    action.action
                );
            }
        }
    }
}

/// 復元と検証を終えてから、最終出力を flush する。
async fn finish_install(
    args: &CliArgs,
    orchestrator: &Orchestrator,
    plan: &InstallPlan,
    result: &mut depup::orchestrator::OrchestratorResult,
    formatter: &dyn depup::output::OutputFormatter,
    stdout: &mut impl Write,
    defer_output: bool,
) -> anyhow::Result<bool> {
    let outcome = if args.refresh_lock {
        depup::install::refresh::run(args, orchestrator, plan, result).await
    } else {
        depup::install::ordinary::run(args, orchestrator, plan, result).await
    };
    if defer_output {
        formatter.format(result, stdout)?;
        stdout.flush()?;
    }
    if outcome.install_failed {
        anyhow::bail!("Some package manager installs failed");
    }
    // 復元と最終出力は完了しているが、復元の報告に失敗した場合は実行を失敗にする。
    if let Some(error) = outcome.report_error {
        return Err(error.into());
    }
    Ok(outcome.audit_failed)
}

#[cfg(all(test, unix))]
mod install_tests {
    use super::*;
    use depup::domain::{
        Dependency, Language, ManifestUpdateResult, UpdateResult, UpdateSummary, VersionSpec,
        VersionSpecKind,
    };
    use depup::manifest::{GradleParser, ManifestWriter};
    use depup::orchestrator::OrchestratorResult;

    /// 実行権限 `mode` を付けて `content` を書く。書いた直後のファイルを exec すると、並列に走る
    /// ほかのテストの fork が書き込み用の fd の写しを持っていることがあり、Linux は `ETXTBSY`
    /// で拒否する。子プロセスに書かせる (ライブラリの `test_support::exec` はバイナリのテストから
    /// 使えないので写す)。
    fn write_script(path: &std::path::Path, content: &str, mode: u32) {
        use std::io::Write;
        let mut writer = std::process::Command::new("sh")
            .args(["-c", "cat > \"$1\" && chmod \"$2\" \"$1\"", "sh"])
            .arg(path)
            .arg(format!("{mode:o}"))
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // 標準入力は書き終えたら閉じる (閉じないと cat が終わらない)。書き込みに失敗しても、子を待ってから報告する
        let sent = {
            let mut stdin = writer.stdin.take().unwrap();
            stdin.write_all(content.as_bytes())
        };
        let status = writer.wait().unwrap();
        assert!(status.success(), "cannot write {}", path.display());
        sent.unwrap();
    }

    #[tokio::test]
    async fn failed_install_restores_the_written_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("build.gradle");
        let before = "dependencies {\n    implementation 'org.example:library:1.0.0'\n}\n";
        std::fs::write(&path, before).unwrap();
        let script = temp.path().join("gradlew");
        write_script(&script, "#!/bin/sh\nexit 1\n", 0o755);
        let mut manifest = ManifestUpdateResult::new(&path, Language::Java);
        manifest.add_result(UpdateResult::update(
            Dependency::new(
                "org.example:library",
                VersionSpec::new(VersionSpecKind::Exact, "1.0.0", "1.0.0"),
                false,
                Language::Java,
            ),
            "2.0.0",
        ));
        let write = ManifestWriter::new(false)
            .apply_updates(&manifest, &GradleParser)
            .unwrap();
        assert!(write.file_modified);
        let mut summary = UpdateSummary::new(false);
        summary.add_manifest(manifest);
        let mut result = OrchestratorResult {
            summary,
            write_results: vec![write],
            errors: vec![],
        };
        let mut args = CliArgs::parse_from(["depup", "--install", "--no-age", "--quiet"]);
        args.path = temp.path().into();
        let orchestrator = Orchestrator::new(args.clone()).unwrap();
        let plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
        let outcome = depup::install::ordinary::run(&args, &orchestrator, &plan, &mut result).await;
        assert!(outcome.install_failed);
        assert_eq!(std::fs::read_to_string(path).unwrap(), before);
    }
}

#[cfg(test)]
mod final_output_tests {
    use super::*;
    use depup::domain::{
        Dependency, Language, ManifestUpdateResult, UpdateResult, UpdateSummary, VersionSpec,
        VersionSpecKind,
    };
    use depup::manifest::{ManifestWriter, PackageJsonParser};
    use depup::orchestrator::OrchestratorResult;

    #[test]
    fn audit_stderr_identifies_malware_and_omits_advisory_only_findings() {
        use depup::orchestrator::lock_audit::{Finding, Report};

        let finding = |package: &str, malware| Finding {
            ecosystem: "npm".into(),
            package: package.into(),
            version: "1.2.3".into(),
            advisories: Vec::new(),
            malware,
            reported_fixes: Default::default(),
            via: Default::default(),
        };
        let report = Report {
            findings: vec![finding("advisory-only", false), finding("affected", true)],
            ..Default::default()
        };
        let mut stderr = Vec::new();
        report_audit_failures(&report, &mut stderr).unwrap();
        assert!(report.failed());
        assert_eq!(stderr, b"OSV: MALWARE npm affected@1.2.3\n");
    }

    #[derive(Default)]
    struct Output {
        bytes: Vec<u8>,
        flushes: usize,
    }
    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }
    #[tokio::test]
    async fn failed_scope_recovers_excludes_missing_lock_audit_and_flushes_one_final_json() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("package.json");
        let before = "{\"dependencies\":{\"example\":\"1.0.0\"}}";
        std::fs::write(&path, before).unwrap();
        let mut manifest = ManifestUpdateResult::new(&path, Language::Node);
        manifest.add_result(UpdateResult::update(
            Dependency::new(
                "example",
                VersionSpec::new(VersionSpecKind::Exact, "1.0.0", "1.0.0"),
                false,
                Language::Node,
            ),
            "2.0.0",
        ));
        let write = ManifestWriter::new(false)
            .apply_updates(&manifest, &PackageJsonParser)
            .unwrap();
        let mut summary = UpdateSummary::new(false);
        summary.add_manifest(manifest);
        let mut result = OrchestratorResult {
            summary,
            write_results: vec![write],
            errors: vec![],
        };
        let mut args =
            CliArgs::parse_from(["depup", "--install", "--json", "--age", "2w", "--quiet"]);
        args.path = temp.path().into();
        let orchestrator = Orchestrator::new(args.clone()).unwrap();
        let mut plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
        plan.jobs[0].scope = Err("simulated scope preparation failure".into());
        let formatter = create_formatter(OutputConfig::from_cli(true, false, false, true, false));
        let mut output = Output::default();
        let error = finish_install(
            &args,
            &orchestrator,
            &plan,
            &mut result,
            formatter.as_ref(),
            &mut output,
            true,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("installs failed"));
        assert_eq!(output.flushes, 1);
        let values = serde_json::Deserializer::from_slice(&output.bytes)
            .into_iter::<serde_json::Value>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(values.len(), 1);
        assert_eq!(values[0]["summary"]["updates"], 0);
        assert_eq!(values[0]["summary"]["failed"], 1);
        assert!(
            values[0]["manifests"][0]["failed"][0]["error"]
                .as_str()
                .unwrap()
                .contains("canceled")
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), before);
    }
    #[tokio::test]
    async fn age_only_failure_keeps_the_resolved_files_and_does_not_become_install_failure() {
        assert!(audit_unchanged_node_lock("yarn.lock").await);
    }

    #[tokio::test]
    async fn bun_does_not_require_a_second_age_check_on_an_unchanged_lock() {
        assert!(!audit_unchanged_node_lock("bun.lock").await);
    }

    async fn audit_unchanged_node_lock(name: &str) -> bool {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("package.json");
        std::fs::write(&path, "{}").unwrap();
        let lock = temp.path().join(name);
        std::fs::write(&lock, "existing unsupported lock").unwrap();
        let mut summary = UpdateSummary::new(false);
        summary.add_manifest(ManifestUpdateResult::new(path, Language::Node));
        let mut result = OrchestratorResult {
            summary,
            write_results: vec![],
            errors: vec![],
        };
        let mut args =
            CliArgs::parse_from(["depup", "--install", "--json", "--age", "2w", "--quiet"]);
        args.path = temp.path().into();
        let orchestrator = Orchestrator::new(args.clone()).unwrap();
        let plan = InstallPlan::new(&orchestrator, &result, &None, temp.path());
        assert!(plan.jobs.is_empty());
        let formatter = create_formatter(OutputConfig::from_cli(true, false, false, true, false));
        let mut output = Output::default();
        let failed = finish_install(
            &args,
            &orchestrator,
            &plan,
            &mut result,
            formatter.as_ref(),
            &mut output,
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(lock).unwrap(),
            "existing unsupported lock"
        );
        assert_eq!(output.flushes, 1);
        failed
    }
}
