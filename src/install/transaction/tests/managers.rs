//! mise の宣言で更新した Node のパッケージマネージャーを、install の前に解決し直す (#237)
use super::*;
use crate::package_manager::resolve_program;
use crate::test_support::exec::{launchable, same_program};
use crate::test_support::mise::{current_tools, succeeded as answer};

const MISE_BEFORE: &str = "[tools]\npnpm = '1.0.0'\n";

/// `root/mise.toml` で pnpm を 1.0.0 から 2.0.0 へ更新し、`app` の Node の依存も更新した結果
fn pnpm_project(root: &Path, app: &Path) -> (OrchestratorResult, InstallPlan) {
    let mut result = result();
    let mise = root.join("mise.toml");
    update(&mut result, &mise, Language::Mise, MISE_BEFORE, "pnpm");
    node(&mut result, app);
    fs::write(app.join("pnpm-lock.yaml"), "old lock").unwrap();
    let plan = plan(vec![
        job(app, Language::Node, &[app.join("package.json")]),
        job(root, Language::Mise, &[mise]),
    ]);
    (result, plan)
}

/// `mise ls --current --json` の、`source` の設定から pnpm を使う出力
fn listing(source: &Path, version: &str) -> String {
    current_tools("pnpm", version, source, true)
}

/// 回帰テスト (#237): `mise exec -- depup` のように起動時の PATH に古い pnpm が残っていても、
/// mise の宣言で更新した pnpm は `mise install` の後で mise に解決し直させ、その実体で install する。
/// `packageManager` の固定版がないプロジェクトでも、mise を先に入れ直す
#[test]
fn node_install_runs_the_package_manager_that_mise_reinstalled() {
    let temp = tempfile::tempdir().unwrap();
    let root = identity(temp.path()).join("project");
    let app = root.join("app");
    let (mut result, plan) = pnpm_project(&root, &app);
    let bin = identity(temp.path()).join("installs/pnpm/2.0.0");
    let pnpm = launchable(&bin, "pnpm");
    let mut tx = InstallTransactions::begin(&plan, &result, &root);
    assert_eq!(tx.units.len(), 1);
    let mut calls = vec![];
    tx.execute(|command| {
        calls.push(command.argv[..2].join(" "));
        match (command.argv[0].as_str(), command.argv[1].as_str()) {
            ("mise", "ls") => {
                assert_eq!(command.argv, ["mise", "ls", "--current", "--json"]);
                assert_eq!(command.directory, app);
                answer(command, listing(&root.join("mise.toml"), "2.0.0"))
            }
            ("mise", "which") => {
                assert_eq!(command.argv, ["mise", "which", "--", "pnpm"]);
                assert_eq!(command.directory, app);
                answer(command, format!("{}\n", bin.join("pnpm").display()))
            }
            _ if command.language == Language::Node => {
                assert!(
                    same_program(&command.program, &pnpm),
                    "{}",
                    command.program.display()
                );
                assert_eq!(command.path_prefix.as_deref(), Some(bin.as_path()));
                success(command)
            }
            _ => {
                assert_eq!(command.path_prefix, None);
                success(command)
            }
        }
    });
    assert_eq!(
        calls,
        ["mise install", "mise ls", "mise which", "pnpm install"]
    );
    // install の後の lock の読み取り・監査・最終検証も、install と同じ pnpm を使う
    assert!(same_program(&tx.pnpm_program(&app), &pnpm));
    assert_eq!(tx.pnpm_program(&root), resolve_program("pnpm", &root));
    let report = tx.rollback();
    assert!(!report.has_install_failures());
    assert!(same_program(&report.pnpm_program(&app), &pnpm));
    report.mark_summary(&mut result.summary);
    assert_eq!(result.summary.total_updates(), 2);
}

/// 子の設定が pnpm を宣言し直しているディレクトリでは、更新した宣言は使われない。
/// mise に実体を尋ねず、起動時の PATH の pnpm で動かす
#[test]
fn package_manager_overridden_by_a_child_config_keeps_the_startup_program() {
    let temp = tempfile::tempdir().unwrap();
    let root = identity(temp.path());
    let app = root.join("app");
    let (mut result, plan) = pnpm_project(&root, &app);
    fs::write(app.join("mise.toml"), MISE_BEFORE).unwrap();
    let startup = resolve_program("pnpm", &app);
    let mut tx = InstallTransactions::begin(&plan, &result, &root);
    let mut calls = vec![];
    tx.execute(|command| {
        calls.push(command.argv[..2].join(" "));
        if command.argv[1] == "ls" {
            return answer(command, listing(&app.join("mise.toml"), "1.0.0"));
        }
        if command.language == Language::Node {
            assert_eq!(command.program, startup);
            assert_eq!(command.path_prefix, None);
        }
        success(command)
    });
    assert_eq!(calls, ["mise install", "mise ls", "pnpm install"]);
    let report = tx.rollback();
    assert!(!report.has_install_failures());
    assert_eq!(report.pnpm_program(&app), startup);
    report.mark_summary(&mut result.summary);
    assert_eq!(result.summary.total_updates(), 2);
}

/// 更新した宣言の下にない Node のプロジェクトは、mise に尋ねず別の単位で動かす
#[test]
fn node_project_outside_the_updated_mise_project_is_not_linked() {
    let temp = tempfile::tempdir().unwrap();
    let root = identity(temp.path());
    let tools = root.join("tools");
    let web = root.join("web");
    let mut result = result();
    update(
        &mut result,
        &tools.join("mise.toml"),
        Language::Mise,
        MISE_BEFORE,
        "pnpm",
    );
    node(&mut result, &web);
    fs::write(web.join("pnpm-lock.yaml"), "old lock").unwrap();
    let plan = plan(vec![
        job(&web, Language::Node, &[web.join("package.json")]),
        job(&tools, Language::Mise, &[tools.join("mise.toml")]),
    ]);
    let mut tx = InstallTransactions::begin(&plan, &result, &root);
    assert_eq!(tx.units.len(), 2);
    let mut calls = vec![];
    tx.execute(|command| {
        calls.push(command.argv[..2].join(" "));
        success(command)
    });
    calls.sort();
    assert_eq!(calls, ["mise install", "pnpm install"]);
    assert!(!tx.rollback().has_install_failures());
}

/// mise が更新した pnpm を解決できなければ、更新前の版で install を続けずに単位ごと戻す
#[test]
fn unresolvable_reinstalled_package_manager_restores_the_unit_without_installing() {
    let temp = tempfile::tempdir().unwrap();
    let base = identity(temp.path());
    let missing = base.join("installs/pnpm/2.0.0/pnpm");
    for (case, expected) in [
        (
            "which fails",
            "mise which -- pnpm failed: simulated failure".to_owned(),
        ),
        (
            "not installed",
            "Cannot run the pnpm that mise installed: mise has not installed pnpm 2.0.0".into(),
        ),
        (
            "missing program",
            format!(
                "Cannot run the pnpm that mise installed: mise resolved pnpm to {}, which is not an executable",
                missing.display()
            ),
        ),
    ] {
        let root = base.join(case.replace(' ', "-"));
        let app = root.join("app");
        let (mut result, plan) = pnpm_project(&root, &app);
        let mut tx = InstallTransactions::begin(&plan, &result, &root);
        let mut calls = vec![];
        tx.execute(|command| {
            calls.push(command.argv[..2].join(" "));
            match (case, command.argv[1].as_str()) {
                ("not installed", "ls") => answer(
                    command,
                    current_tools("pnpm", "2.0.0", &root.join("mise.toml"), false),
                ),
                (_, "ls") => answer(command, listing(&root.join("mise.toml"), "2.0.0")),
                ("which fails", "which") => failure(command),
                (_, "which") => answer(command, missing.display().to_string()),
                _ => success(command),
            }
        });
        let probes: &[&str] = if case == "not installed" {
            &["mise install", "mise ls"]
        } else {
            &["mise install", "mise ls", "mise which"]
        };
        assert_eq!(calls, probes, "{case}");
        let report = tx.rollback();
        assert!(report.has_install_failures(), "{case}");
        assert_eq!(report.units[0].reason, expected, "{case}");
        report.mark_summary(&mut result.summary);
        assert_eq!(result.summary.total_updates(), 0, "{case}");
        assert_eq!(
            fs::read_to_string(root.join("mise.toml")).unwrap(),
            MISE_BEFORE,
            "{case}"
        );
        assert_eq!(
            fs::read_to_string(app.join("package.json")).unwrap(),
            "{\"dependencies\":{\"example\":\"1.0.0\"}}\n",
            "{case}"
        );
    }
}
