//! mise の age 設定と公開日不明の候補を、ネットワークなしで CLI 全体から検証する。
#![cfg(unix)]

mod support;

use std::fs;
use std::path::PathBuf;
use std::process::Command;

struct MiseProject {
    _root: tempfile::TempDir,
    project: PathBuf,
    bin: PathBuf,
    config: PathBuf,
}

impl MiseProject {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let bin = root.path().join("bin");
        let config = root.path().join(".config");
        for dir in [&project, &bin, &config] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(project.join("mise.toml"), "[tools]\npython = '3.14.7'\n").unwrap();
        fs::create_dir_all(config.join("mise")).unwrap();
        fs::write(config.join("mise/config.toml"), "").unwrap();
        fs::write(config.join("custom.toml"), "").unwrap();
        let script = bin.join("mise");
        support::write_script(
            &script,
            r#"#!/bin/sh
case "$1" in
    ls-remote)
        printf '%s\n' "$@" "$MISE_MINIMUM_RELEASE_AGE" > invocation
        printf '%s\n' '[{"version":"3.14.7","created_at":"2020-01-01T00:00:00Z"},{"version":"3.15.0"}]'
        ;;
    install) printf '%s\n' "$@" "$MISE_MINIMUM_RELEASE_AGE" > installed-age ;;
    *) exit 1 ;;
esac
"#,
            0o700,
        );
        Self {
            _root: root,
            project,
            bin,
            config,
        }
    }

    fn command(&self) -> Command {
        let mut command = self.command_for("python");
        command.args(["--max-change", "major", "--json"]);
        command
    }

    fn command_for(&self, tool: &str) -> Command {
        let mut command = self.mise_command();
        command.args(["--only", tool]);
        command
    }

    fn mise_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_depup"));
        command
            .env_clear()
            .env(
                "PATH",
                std::env::join_paths([
                    self.bin.as_path(),
                    std::path::Path::new("/usr/bin"),
                    std::path::Path::new("/bin"),
                ])
                .unwrap(),
            )
            .env("XDG_CONFIG_HOME", &self.config)
            .env(
                "MISE_GLOBAL_CONFIG_FILE",
                self.config.join("mise/config.toml"),
            )
            .current_dir(&self.project)
            .args(["--mise", "--no-osv", "--verbose"]);
        command
    }

    fn stub_package_manager_versions(&self) {
        support::write_script(
            &self.bin.join("mise"),
            r#"#!/bin/sh
case "$1" in
    ls-remote)
        if [ -n "${EDIT_PACKAGE_MANAGER:-}" ]; then
            printf '%s' "$EDIT_PACKAGE_MANAGER" > package.json
        fi
        printf '%s\n' '[{"version":"12.15.0"},{"version":"12.18.0"}]'
        ;;
    install)
        if [ -f package.json ]; then cp package.json during-install.json || exit 1; fi
        [ "${FAIL_INSTALL:-}" != 1 ]
        ;;
    ls)
        printf '{"pnpm":[{"version":"12.18.0","source":{"type":"mise.toml","path":"%s/mise.toml"},"installed":true}]}\n' "${MISE_STUB_PROJECT:-$PWD}"
        ;;
    which)
        if [ -n "${MISE_STUB_PNPM:-}" ]; then
            printf '%s\n' "$MISE_STUB_PNPM"
        else
            command -v "$3"
        fi
        ;;
    *) exit 1 ;;
esac
"#,
            0o700,
        );
    }

    fn run(&self, command: &mut Command) -> serde_json::Value {
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("invalid JSON: {error}: {output:?}"))
    }
}

#[test]
fn untrusted_mise_warns_once_per_manifest() {
    let project = MiseProject::new();
    let manifest = project.project.join("mise.toml");
    let original = "[tools]\nnode = '22.1.0'\npython = '3.14.7'\ngo = '1.22.0'\n";
    fs::write(&manifest, original).unwrap();
    support::write_script(
        &project.bin.join("mise"),
        r#"#!/bin/sh
[ "$1" = "ls-remote" ] && [ -z "$MISE_YES" ] || { touch unexpected; exit 1; }
echo "mise ERROR error parsing config file: $PWD/mise.toml" >&2
echo "mise ERROR Config files in $PWD are not trusted. Trust them with mise trust" >&2
exit 1
"#,
        0o700,
    );
    let output = project
        .mise_command()
        .args(["--no-age", "--include-pinned", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.matches("mise trust").count(), 1, "{stderr}");
    assert!(
        stderr.contains("not trusted") && stderr.contains("mise.toml"),
        "{stderr}"
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["manifests"].as_array().unwrap().is_empty(),
        "{report}"
    );
    assert!(report.get("errors").is_none(), "{report}");
    assert_eq!(fs::read_to_string(manifest).unwrap(), original);
    assert!(!project.project.join("unexpected").exists());
}

#[test]
fn other_mise_failures_remain_errors() {
    let project = MiseProject::new();
    support::write_script(
        &project.bin.join("mise"),
        r#"#!/bin/sh
echo "mise ERROR error parsing config file: $PWD/mise.toml" >&2
echo "mise ERROR invalid directive" >&2
exit 1
"#,
        0o700,
    );
    let output = project
        .command()
        .args(["--no-age", "--include-pinned"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let error = report["errors"][0].as_str().unwrap();
    assert!(error.contains("error parsing config file"), "{report}");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("mise trust"));
}

#[test]
fn mise_install_targets_a_member_from_the_parent_project() {
    let project = MiseProject::new();
    let member = project.project.join("sub");
    fs::create_dir(&member).unwrap();
    let original = "[tools]\npython = '3.14.7'\n";
    fs::write(member.join("mise.toml"), original).unwrap();

    let report =
        project.run(
            project
                .command()
                .args(["--no-age", "--include-pinned", "--install", "sub"]),
        );
    assert_eq!(report["summary"]["updates"], 1);
    assert!(member.join("installed-age").is_file());
    assert!(!project.project.join("installed-age").exists());
    assert_eq!(
        fs::read_to_string(member.join("mise.toml")).unwrap(),
        original.replace("3.14.7", "3.15.0")
    );
    assert_eq!(
        fs::read_to_string(project.project.join("mise.toml")).unwrap(),
        original
    );
}

#[test]
fn mise_python_install_respects_the_project_requirement() {
    let project = MiseProject::new();
    let manifest = project.project.join("mise.toml");
    let pyproject = project.project.join("pyproject.toml");
    let requirement = "[project]\nrequires-python = '>=3.14,<3.15'\n";
    fs::write(&pyproject, requirement).unwrap();
    fs::write(&manifest, "[tools]\npython = '3.14.6'\n").unwrap();

    let report = project.run(project.command().args(["--no-age", "--install"]));
    assert_eq!(report["manifests"][0]["updates"][0]["to"], "3.14.7");
    assert!(project.project.join("installed-age").is_file());
    let expected = "[tools]\npython = '3.14.7'\n";
    assert_eq!(fs::read_to_string(&manifest).unwrap(), expected);
    assert_eq!(fs::read_to_string(&pyproject).unwrap(), requirement);

    let report = project.run(project.command().args(["--no-age", "--install"]));
    assert_eq!(report["summary"]["updates"], 0);
    assert_eq!(fs::read_to_string(&manifest).unwrap(), expected);
}

#[test]
fn mise_python_respects_inheriting_depup_members() {
    let project = MiseProject::new();
    let member = project.project.join("converter");
    fs::create_dir(&member).unwrap();
    fs::write(project.project.join(".depup"), "converter\n").unwrap();
    fs::write(
        member.join("pyproject.toml"),
        "project.requires-python = '==3.14.*'",
    )
    .unwrap();
    let manifest = project.project.join("mise.toml");
    let original = "[tools]\npython = '3.14.6'\n";
    fs::write(&manifest, original).unwrap();

    let report = project.run(project.command().args(["--no-age", "--dry-run"]));
    assert_eq!(report["manifests"][0]["updates"][0]["to"], "3.14.7");
    assert_eq!(fs::read_to_string(&manifest).unwrap(), original);
    project.run(project.command().args(["--no-age", "--install"]));
    assert_eq!(
        fs::read_to_string(&manifest).unwrap(),
        original.replace("3.14.6", "3.14.7")
    );

    fs::write(member.join(".tool-versions"), "python system\n").unwrap();
    project.run(project.command().arg("--no-age"));
    assert_eq!(
        fs::read_to_string(&manifest).unwrap(),
        original.replace("3.14.6", "3.15.0")
    );
}

#[test]
fn project_tool_change_limit_applies_to_preview_write_and_install() {
    let project = MiseProject::new();
    let manifest = project.project.join("mise.toml");
    let original = "[tools]\npython = '3.14.6'\nuv = '3.14.6'\n";
    fs::write(
        project.project.join(".depup.toml"),
        "[mise.max_change]\npython = 'patch'",
    )
    .unwrap();

    for mode in [Some("--dry-run"), None, Some("--install")] {
        fs::write(&manifest, original).unwrap();
        let report = project.run(
            project
                .mise_command()
                .args(["--json", "--no-age"])
                .args(mode),
        );
        let updates = report["manifests"][0]["updates"].as_array().unwrap();
        for (name, expected) in [("python", "3.14.7"), ("uv", "3.15.0")] {
            assert!(
                updates
                    .iter()
                    .any(|u| u["name"] == name && u["to"] == expected),
                "{report}"
            );
        }
        let expected = if mode == Some("--dry-run") {
            original
        } else {
            "[tools]\npython = '3.14.7'\nuv = '3.15.0'\n"
        };
        assert_eq!(fs::read_to_string(&manifest).unwrap(), expected);
    }
    assert!(project.project.join("installed-age").is_file());

    // CLI で上限を指定すれば、この実行で次の Python マイナー版を選べる。
    let report = project.run(project.command_for("python").args([
        "--json",
        "--no-age",
        "--max-change",
        "minor",
    ]));
    assert_eq!(report["manifests"][0]["updates"][0]["to"], "3.15.0");
}

#[test]
fn mise_package_manager_is_synchronized_before_install() {
    for manager in ["pnpm", "npm", "yarn", "bun"] {
        assert_package_manager_sync(manager);
    }
}

fn assert_package_manager_sync(manager: &str) {
    let project = MiseProject::new();
    let manifest = project.project.join("mise.toml");
    let package = project.project.join("package.json");
    let config = format!("[tools]\n{manager} = '12.15.0'\n");
    let from = format!("{manager}@12.15.0");
    let to = format!("{manager}@12.18.0");
    let original = format!(
        "\u{feff}{{\r\n\t\"packageManager\": \"{from}\",\r\n\t\"nested\": {{\"packageManager\": \"{from}\"}}\r\n}}"
    );
    let expected = original.replacen(&from, &to, 1);
    fs::write(&manifest, &config).unwrap();
    fs::write(&package, &original).unwrap();
    project.stub_package_manager_versions();

    let preview = project
        .command_for(manager)
        .args(["--no-age", "--dry-run", "--diff"])
        .output()
        .unwrap();
    assert!(preview.status.success(), "{preview:?}");
    let diff = String::from_utf8(preview.stdout).unwrap();
    assert!(
        diff.contains(&format!("+  \"{manager}\": \"12.18.0\"")),
        "{diff}"
    );
    assert!(
        diff.contains(&format!("+  \"packageManager\": \"{to}\"")),
        "{diff}"
    );
    assert_eq!(fs::read_to_string(&manifest).unwrap(), config);
    assert_eq!(fs::read_to_string(&package).unwrap(), original);

    let failed = project
        .command_for(manager)
        .args(["--no-age", "--install", "--json"])
        .env("FAIL_INSTALL", "1")
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    let report: serde_json::Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert!(report.get("package_manager_syncs").is_none(), "{report}");
    assert_eq!(
        fs::read_to_string(project.project.join("during-install.json")).unwrap(),
        expected
    );
    assert_eq!(fs::read_to_string(&package).unwrap(), original);
    assert_eq!(fs::read_to_string(&manifest).unwrap(), config);

    let report =
        project.run(
            project
                .command_for(manager)
                .args(["--no-age", "--install", "--json"]),
        );
    assert_eq!(report["summary"]["updates"], 1);
    assert_eq!(report["package_manager_syncs"][0]["from"], from);
    assert_eq!(report["package_manager_syncs"][0]["to"], to);
    assert_eq!(
        fs::read_to_string(&manifest).unwrap(),
        config.replace("12.15.0", "12.18.0")
    );
    assert_eq!(fs::read_to_string(&package).unwrap(), expected);
    assert_eq!(
        fs::read_to_string(project.project.join("during-install.json")).unwrap(),
        expected
    );
}

#[test]
fn inherited_package_manager_follows_the_config_reported_in_each_child() {
    let project = MiseProject::new();
    let root = &project.project;
    let config = "[tools]\nbun = '12.15.0'\n";
    let package = r#"{"packageManager":"bun@12.15.0"}"#;
    let children = ["app", "web", "local", "env", "broken", "checksum"];
    fs::write(root.join("mise.toml"), config).unwrap();
    fs::write(root.join(".depup"), children.join("\n")).unwrap();
    for child in children.into_iter().chain(["unlisted"]) {
        fs::create_dir(root.join(child)).unwrap();
        fs::write(root.join(child).join("package.json"), package).unwrap();
    }
    let checksum = package.replace("12.15.0", "12.15.0+sha512.abc");
    fs::write(root.join("checksum/package.json"), &checksum).unwrap();
    support::write_script(
        &project.bin.join("mise"),
        r#"#!/bin/sh
case "$1" in
    ls-remote) printf '%s\n' '[{"version":"12.15.0"},{"version":"12.18.0"}]' ;;
    ls)
        [ "$2 $3" = "--current --json" ] || exit 1
        case "$PWD" in
            */local) source="$PWD/mise.local.toml" ;;
            */env) printf '%s\n' '{"bun":[{"source":{"type":"env"}}]}'; exit 0 ;;
            */broken) printf 'invalid'; exit 0 ;;
            *) source="$(cd .. && pwd -P)/mise.toml" ;;
        esac
        printf '{"core:bun":[{"installed":false,"source":{"path":"%s"}}]}\n' "$source"
        ;;
    install) cp app/package.json during-install.json; exit 1 ;;
    *) exit 1 ;;
esac
"#,
        0o700,
    );
    let current = package.replace("12.15.0", "12.18.0");
    let run = || {
        let mut command = project.command_for("bun");
        command.args(["--no-age", "--json"]);
        command
    };
    let preview = project.run(run().arg("--dry-run"));
    assert_eq!(
        preview["package_manager_syncs"].as_array().unwrap().len(),
        2,
        "{preview}"
    );
    assert!(
        preview["errors"].to_string().contains("checksum"),
        "{preview}"
    );
    assert!(
        preview["errors"].to_string().contains("invalid JSON"),
        "{preview}"
    );
    for child in ["app", "web"] {
        assert_eq!(
            fs::read_to_string(root.join(child).join("package.json")).unwrap(),
            package
        );
    }
    let failed = run().arg("--install").output().unwrap();
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    let report: serde_json::Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert!(report.get("package_manager_syncs").is_none(), "{report}");
    assert_eq!(
        fs::read_to_string(root.join("during-install.json")).unwrap(),
        current
    );
    assert_eq!(fs::read_to_string(root.join("mise.toml")).unwrap(), config);
    for child in ["app", "web"] {
        assert_eq!(
            fs::read_to_string(root.join(child).join("package.json")).unwrap(),
            package
        );
    }
    let applied = project.run(&mut run());
    assert_eq!(
        applied["package_manager_syncs"],
        preview["package_manager_syncs"]
    );
    for child in ["app", "web"] {
        assert_eq!(
            fs::read_to_string(root.join(child).join("package.json")).unwrap(),
            current
        );
    }
    for child in ["local", "env", "broken", "unlisted"] {
        assert_eq!(
            fs::read_to_string(root.join(child).join("package.json")).unwrap(),
            package
        );
    }
    assert_eq!(
        fs::read_to_string(root.join("checksum/package.json")).unwrap(),
        checksum
    );
    // 親が最新になった後に追加した古い固定版もそろう。
    fs::write(root.join("app/package.json"), package).unwrap();
    let repair = project.run(&mut run());
    assert_eq!(repair["summary"]["updates"], 0);
    assert_eq!(repair["package_manager_syncs"].as_array().unwrap().len(), 1);
    assert_eq!(
        fs::read_to_string(root.join("app/package.json")).unwrap(),
        current
    );
}

#[test]
fn pnpm_boot_lock_updates_inside_the_install_transaction() {
    for (refresh, inherited) in [(false, false), (true, false), (false, true), (true, true)] {
        let project = MiseProject::new();
        project.stub_package_manager_versions();
        let directory = if inherited {
            fs::write(project.project.join(".depup"), "app\n").unwrap();
            let child = project.project.join("app");
            fs::create_dir(&child).unwrap();
            child
        } else {
            project.project.clone()
        };
        fs::write(
            project.project.join("mise.toml"),
            "[tools]\npnpm = '12.15.0'\n",
        )
        .unwrap();
        fs::write(
            directory.join("package.json"),
            r#"{"name":"demo","packageManager":"pnpm@12.15.0","dependencies":{}}"#,
        )
        .unwrap();
        let lock = directory.join("pnpm-lock.yaml");
        fs::write(&lock, "old pin").unwrap();
        support::write_script(
            &project.bin.join("pnpm"),
            r#"#!/bin/sh
if grep -q 'pnpm@12.18.0' package.json && [ "$(cat pnpm-lock.yaml)" = 'old pin' ]; then
    printf '%s' "$1" > first-command
    printf 'new pin' > pnpm-lock.yaml
fi
case "$1" in
    config) printf null ;;
    list) printf '[{"path":"%s","name":"demo"}]' "$PWD" ;;
    --version) printf '12.18.0' ;;
    update|install) exit 0 ;;
    *) exit 1 ;;
esac
"#,
            0o700,
        );
        let mut command = project.mise_command();
        command.env("MISE_STUB_PROJECT", &project.project);
        command.args([
            "--node",
            "--install",
            "--include-pinned",
            "--no-age",
            "--json",
        ]);
        if refresh {
            command.arg("--refresh-lock");
        }
        project.run(&mut command);
        assert_eq!(fs::read_to_string(&lock).unwrap(), "new pin");
        let first = fs::read_to_string(directory.join("first-command")).unwrap();
        assert_eq!(first, if refresh { "update" } else { "--version" });
    }
}

/// 回帰テスト (#237): `mise exec -- depup` のように起動時の PATH に更新前の pnpm が残っていても、
/// mise の宣言で更新した pnpm は mise が入れ直した実体で install し、lock も読む。
/// 更新前の pnpm は `packageManager` の新しい固定版へ切り替えられずに失敗する
#[test]
fn mise_reinstalled_pnpm_runs_instead_of_the_startup_pnpm() {
    for refresh in [false, true] {
        let project = MiseProject::new();
        project.stub_package_manager_versions();
        fs::write(
            project.project.join("mise.toml"),
            "[tools]\npnpm = '12.15.0'\n",
        )
        .unwrap();
        let package = project.project.join("package.json");
        fs::write(
            &package,
            r#"{"name":"demo","packageManager":"pnpm@12.15.0","dependencies":{}}"#,
        )
        .unwrap();
        fs::write(
            project.project.join("pnpm-lock.yaml"),
            "lockfileVersion: '9.0'\n",
        )
        .unwrap();
        support::write_script(
            &project.bin.join("pnpm"),
            r#"#!/bin/sh
if grep -q 'pnpm@12.18.0' package.json; then
    printf '%s\n' "$1" >> old-pnpm-after-sync
    echo 'pnpm 12.15.0 cannot switch to pnpm@12.18.0' >&2
    exit 1
fi
case "$1" in
    config) printf null ;;
    list) printf '[{"path":"%s","name":"demo"}]' "$PWD" ;;
    --version) printf '12.15.0' ;;
    *) exit 1 ;;
esac
"#,
            0o700,
        );
        let installed = project.bin.parent().unwrap().join("installs/pnpm/12.18.0");
        fs::create_dir_all(&installed).unwrap();
        let pnpm = installed.join("pnpm");
        support::write_script(
            &pnpm,
            r#"#!/bin/sh
printf '%s %s\n' "$1" "$(command -v pnpm)" >> new-pnpm-calls
case "$1" in
    config) printf null ;;
    list) printf '[{"path":"%s","name":"demo"}]' "$PWD" ;;
    --version) printf '12.18.0' ;;
    update|install) exit 0 ;;
    *) exit 1 ;;
esac
"#,
            0o700,
        );
        let mut command = project.mise_command();
        command.env("MISE_STUB_PNPM", &pnpm).args([
            "--node",
            "--install",
            "--include-pinned",
            "--no-age",
            "--json",
        ]);
        if refresh {
            command.arg("--refresh-lock");
        }
        project.run(&mut command);
        assert!(
            !project.project.join("old-pnpm-after-sync").exists(),
            "the startup pnpm ran after the pin moved (refresh: {refresh})"
        );
        assert!(
            fs::read_to_string(&package)
                .unwrap()
                .contains("pnpm@12.18.0")
        );
        let calls = fs::read_to_string(project.project.join("new-pnpm-calls")).unwrap();
        // install の系統のコマンドは、子プロセスの PATH でも同じ pnpm を先に見つける
        let installs: Vec<(&str, &str)> = calls
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(subcommand, _)| matches!(*subcommand, "--version" | "update" | "install"))
            .collect();
        assert_eq!(
            installs.first().map(|(subcommand, _)| *subcommand),
            Some(if refresh { "update" } else { "--version" }),
            "{calls}"
        );
        assert!(
            installs
                .iter()
                .all(|(_, found)| *found == pnpm.to_str().unwrap()),
            "{calls}"
        );
    }
}

#[test]
fn latest_mise_pin_repairs_only_an_eligible_package_manager() {
    let project = MiseProject::new();
    project.stub_package_manager_versions();
    let config = "[tools]\nbun = '12.18.0'\n";
    let manifest = project.project.join("mise.toml");
    let package = project.project.join("package.json");
    fs::write(&manifest, config).unwrap();
    for (pin, flags, warning) in [
        ("bun@12.15.0", vec!["--max-change", "patch"], "--max-change"),
        ("bun@12.15.0+sha512.abc", vec![], "checksum"),
        ("bun@12.19.0", vec![], "newer"),
        ("bun@12.15.0", vec!["--exclude", "bun"], ""),
        ("pnpm@12.15.0", vec![], ""),
    ] {
        let before = format!(r#"{{"packageManager":"{pin}"}}"#);
        fs::write(&package, &before).unwrap();
        let report = project.run(
            project
                .mise_command()
                .args(["--no-age", "--json"])
                .args(flags),
        );
        assert!(report.get("package_manager_syncs").is_none(), "{report}");
        assert!(report["errors"].to_string().contains(warning), "{report}");
        assert_eq!(fs::read_to_string(&package).unwrap(), before);
    }
    let before = r#"{"packageManager":"bun@12.15.0"}"#;
    fs::write(&package, before).unwrap();
    for flags in [vec!["--dry-run"], vec!["--install"]] {
        let report = project.run(
            project
                .command_for("bun")
                .args(["--no-age", "--json"])
                .args(&flags),
        );
        assert_eq!(report["package_manager_syncs"][0]["to"], "bun@12.18.0");
        assert_eq!(report["summary"]["updates"], 0);
        assert_eq!(fs::read_to_string(&manifest).unwrap(), config);
        let expected = if flags.contains(&"--dry-run") {
            before.to_string()
        } else {
            before.replace("12.15.0", "12.18.0")
        };
        assert_eq!(fs::read_to_string(&package).unwrap(), expected);
    }
    let report = project.run(project.command_for("bun").args(["--no-age", "--json"]));
    assert!(report.get("package_manager_syncs").is_none());
}

#[test]
fn mise_package_manager_keeps_checksummed_and_unrelated_fields() {
    let project = MiseProject::new();
    project.stub_package_manager_versions();
    let manifest = project.project.join("mise.toml");
    let package = project.project.join("package.json");
    for (manager, pin, warning) in [
        ("pnpm", "pnpm@12.15.0+sha512.abcdef", true),
        ("pnpm", "yarn@4.5.0", false),
        ("bun", "bun@12.15.0+sha512.abcdef", true),
        ("bun", "pnpm@12.15.0", false),
    ] {
        let original = format!("{{\"packageManager\":\"{pin}\"}}");
        fs::write(&manifest, format!("[tools]\n{manager} = '12.15.0'\n")).unwrap();
        fs::write(&package, &original).unwrap();
        let report = project.run(project.command_for(manager).args(["--no-age", "--json"]));
        assert_eq!(report["summary"]["updates"], 1);
        assert!(report.get("package_manager_syncs").is_none(), "{report}");
        assert_eq!(
            report["errors"].to_string().contains("checksum"),
            warning,
            "{report}"
        );
        assert_eq!(fs::read_to_string(&package).unwrap(), original);
    }
}

#[test]
fn mise_package_manager_uses_the_project_where_the_config_was_detected() {
    let project = MiseProject::new();
    project.stub_package_manager_versions();
    let member = project.project.join(".config");
    fs::create_dir(&member).unwrap();
    let config = member.join("mise.toml");
    let config_before = "[tools]\npnpm = '12.15.0'\n";
    let package_before = r#"{"packageManager":"pnpm@12.15.0"}"#;
    fs::write(&config, config_before).unwrap();
    fs::write(member.join("package.json"), package_before).unwrap();
    fs::write(project.project.join("package.json"), package_before).unwrap();

    project.run(
        project
            .command_for("pnpm")
            .args(["--no-age", "--json", ".config"]),
    );
    assert_eq!(
        fs::read_to_string(member.join("package.json")).unwrap(),
        package_before.replace("12.15.0", "12.18.0")
    );
    assert_eq!(
        fs::read_to_string(project.project.join("package.json")).unwrap(),
        package_before
    );

    fs::write(&config, config_before).unwrap();
    project.run(project.command_for("pnpm").args(["--no-age", "--json"]));
    assert_eq!(
        fs::read_to_string(project.project.join("package.json")).unwrap(),
        package_before.replace("12.15.0", "12.18.0")
    );
}

#[test]
fn mise_package_manager_respects_an_overlay_and_edits_during_version_lookup() {
    let project = MiseProject::new();
    project.stub_package_manager_versions();
    let manifest = project.project.join("mise.toml");
    let package = project.project.join("package.json");
    let overlay = project.project.join("mise.local.toml");
    let config = "[tools]\npnpm = '12.15.0'\n";
    let original = r#"{"packageManager":"pnpm@12.15.0"}"#;
    fs::write(&manifest, config).unwrap();
    fs::write(&package, original).unwrap();
    fs::write(&overlay, "[tools]\npnpm = 'latest'\n").unwrap();
    let report = project.run(project.command_for("pnpm").args(["--no-age", "--json"]));
    assert!(
        report["errors"]
            .to_string()
            .contains("multiple mise declarations"),
        "{report}"
    );
    assert_eq!(fs::read_to_string(&package).unwrap(), original);

    fs::remove_file(&overlay).unwrap();
    fs::write(&manifest, config).unwrap();
    let edited = "{\"packageManager\":\"pnpm@12.16.0\"}\n";
    let report = project.run(
        project
            .command_for("pnpm")
            .args(["--no-age", "--json"])
            .env("EDIT_PACKAGE_MANAGER", edited),
    );
    assert!(
        report["errors"]
            .to_string()
            .contains("packageManager changed"),
        "{report}"
    );
    assert_eq!(fs::read_to_string(&package).unwrap(), edited);

    fs::write(&manifest, config).unwrap();
    let older = r#"{"packageManager":"pnpm@11.0.0"}"#;
    fs::write(&package, older).unwrap();
    let report = project.run(project.command_for("pnpm").args([
        "--no-age",
        "--json",
        "--max-change",
        "minor",
    ]));
    assert!(
        report["errors"]
            .to_string()
            .contains("would exceed --max-change=minor"),
        "{report}"
    );
    assert_eq!(fs::read_to_string(&package).unwrap(), older);
}

#[test]
fn mise_no_age_accepts_unknown_dates_without_native_constraints() {
    let project = MiseProject::new();
    let report = project.run(project.command().args(["--no-age", "--dry-run"]));
    assert_eq!(report["summary"]["updates"], 1);
    assert_eq!(report["manifests"][0]["updates"][0]["to"], "3.15.0");
    assert!(
        report["manifests"][0]["updates"][0]
            .get("released_at")
            .is_none()
    );
    let invocation = fs::read_to_string(project.project.join("invocation")).unwrap();
    assert_eq!(
        invocation,
        "ls-remote\n--json\n--minimum-release-age\n0\n--\npython\n0\n"
    );
    assert_eq!(
        fs::read_to_string(project.project.join("mise.toml")).unwrap(),
        "[tools]\npython = '3.14.7'\n"
    );
}

#[test]
fn mise_no_age_overrides_user_age_for_unknown_dates() {
    for source in ["environment", "global"] {
        for install in [false, true] {
            let project = MiseProject::new();
            let mut command = project.command();
            match source {
                "environment" => {
                    command.env("MISE_MINIMUM_RELEASE_AGE", "14d");
                }
                "global" => fs::write(
                    project.config.join("mise/config.toml"),
                    "[settings]\nminimum_release_age = '14d'\n",
                )
                .unwrap(),
                _ => unreachable!(),
            }
            command.arg("--no-age");
            if install {
                command.args(["--install", "--include-pinned"]);
            } else {
                command.arg("--dry-run");
            }
            let report = project.run(&mut command);
            assert_eq!(
                report["summary"]["updates"], 1,
                "{source}, install={install}: {report}"
            );
            assert_eq!(report["manifests"][0]["updates"][0]["to"], "3.15.0");
            let invocation = fs::read_to_string(project.project.join("invocation")).unwrap();
            assert_eq!(
                invocation, "ls-remote\n--json\n--minimum-release-age\n0\n--\npython\n0\n",
                "{source}"
            );
            if install {
                assert_eq!(
                    fs::read_to_string(project.project.join("installed-age")).unwrap(),
                    "install\n--minimum-release-age\n0\n0\n",
                    "{source}"
                );
                assert!(
                    fs::read_to_string(project.project.join("mise.toml"))
                        .unwrap()
                        .contains("3.15.0")
                );
            }
        }
    }
}

#[test]
fn mise_explicit_project_age_and_normal_runs_still_reject_unknown_dates() {
    for source in [
        "cli",
        "environment",
        "global",
        "global-tool",
        "project",
        "local",
        "tool",
        "custom",
        "overlay",
    ] {
        let project = MiseProject::new();
        let mut command = project.command();
        command.arg("--dry-run");
        if source == "cli" {
            command.args(["--age", "14d"]);
        } else {
            if matches!(source, "environment" | "global") {
                command.args(["--age", "1d"]);
            } else {
                command.arg("--no-age");
            }
            match source {
                "global-tool" => fs::write(
                    project.config.join("mise/config.toml"),
                    "[settings]\nminimum_release_age = '14d'\n[tools]\npython = { version = '3.14.7', minimum_release_age = '30d' }\n",
                ).unwrap(),
                "project" => fs::write(
                    project.project.join("mise.toml"),
                    "[tools]\npython = '3.14.7'\n[settings]\nminimum_release_age = '14d'\n",
                )
                .unwrap(),
                "environment" => {
                    command.env("MISE_MINIMUM_RELEASE_AGE", "14d");
                }
                "global" => fs::write(
                    project.config.join("mise/config.toml"),
                    "[settings]\nminimum_release_age = '14d'\n",
                )
                .unwrap(),
                "local" => fs::write(
                    project.project.join("mise.local.toml"),
                    "[settings]\nminimum_release_age = '14d'\n",
                )
                .unwrap(),
                "tool" => fs::write(
                    project.project.join("mise.toml"),
                    "[tools]\npython = { version = '3.14.7', minimum_release_age = '14d' }\n",
                )
                .unwrap(),
                "custom" => {
                    command.env("MISE_CONFIG_FILE", project.config.join("custom.toml"));
                    fs::write(
                        project.config.join("custom.toml"),
                        "[settings]\nminimum_release_age = '14d'\n",
                    )
                    .unwrap();
                }
                "overlay" => {
                    command.env("MISE_ENV", "test");
                    fs::write(
                        project.project.join("mise.test.toml"),
                        "[settings]\nminimum_release_age = '14d'\n",
                    )
                    .unwrap();
                }
                _ => unreachable!(),
            }
        }
        let report = project.run(&mut command);
        assert_eq!(report["summary"]["updates"], 0, "{source}: {report}");
        assert_eq!(
            report["manifests"][0]["skips"][0]["reason"], "release_date_unknown: 3.15.0",
            "{source}"
        );
        let invocation = fs::read_to_string(project.project.join("invocation")).unwrap();
        assert!(
            !invocation.lines().any(|line| line == "0"),
            "{source}: {invocation}"
        );
    }
}

#[test]
fn mise_no_age_does_not_reclassify_global_settings_under_the_run_root() {
    let project = MiseProject::new();
    fs::write(project._root.path().join(".depup"), "project\n").unwrap();
    fs::write(
        project.config.join("mise/config.toml"),
        "[settings]\nminimum_release_age = '14d'\n",
    )
    .unwrap();
    let report = project.run(
        project
            .command()
            .arg(project._root.path())
            .args(["--no-age", "--dry-run"]),
    );
    assert_eq!(report["summary"]["updates"], 1, "{report}");
}
