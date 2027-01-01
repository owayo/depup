//! 実際の Git を使い、ローカルの取得元だけでサブモジュールの更新を検証する。

mod support;

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

const SUBMODULE: &str = "third_party/test module";
const OTHER: &str = "vendor/other";

fn git(dir: &Path, args: &[&str]) -> String {
    git_at(dir, args, None)
}

fn git_at(dir: &Path, args: &[&str], date: Option<&str>) -> String {
    let mut command = Command::new("git");
    if let Some(date) = date {
        command.env("GIT_COMMITTER_DATE", date);
    }
    let output = command
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Depup Test",
            "-c",
            "user.email=depup@example.com",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "tag.gpgSign=false",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

struct Fixture {
    _temp: TempDir,
    upstream: PathBuf,
    parent: PathBuf,
    old: String,
    new: String,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let upstream = temp.path().join("upstream");
        let parent = temp.path().join("parent");
        for dir in [&upstream, &parent] {
            fs::create_dir(dir).unwrap();
            git(dir, &["init", "--initial-branch=main"]);
        }
        fs::write(upstream.join("data.txt"), "old\n").unwrap();
        git(&upstream, &["add", "data.txt"]);
        git(&upstream, &["commit", "-m", "Initial upstream"]);
        let old = git(&upstream, &["rev-parse", "HEAD"]);
        for (name, path) in [("source-alias", SUBMODULE), ("other", OTHER)] {
            git(
                &parent,
                &["submodule", "add", "--name", name, "../upstream", path],
            );
        }
        git(&parent, &["commit", "-m", "Record submodules"]);
        git(&parent, &["submodule", "update"]);
        fs::write(upstream.join("data.txt"), "new\n").unwrap();
        git(&upstream, &["commit", "-am", "Advance upstream"]);
        let new = git(&upstream, &["rev-parse", "HEAD"]);
        Self {
            _temp: temp,
            upstream,
            parent,
            old,
            new,
        }
    }

    fn depup(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_depup"))
            .current_dir(&self.parent)
            .arg("--submodules")
            .args(args)
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str], exit_code: i32) -> Value {
        let mut flags = vec!["--json"];
        flags.extend_from_slice(args);
        let output = self.depup(&flags);
        assert_eq!(output.status.code(), Some(exit_code), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn head(&self, path: &str) -> String {
        git(&self.parent.join(path), &["rev-parse", "HEAD"])
    }
}

/// Git はローカルの取得元だけを使い、起動時の SSH 設定と標準入力を記録する。
#[cfg(unix)]
#[test]
fn remote_commands_respect_each_submodules_ssh_config_and_close_stdin() {
    let fixture = Fixture::new();
    git(
        &fixture.parent,
        &["config", "core.sshCommand", "parent-ssh"],
    );
    git(
        &fixture.parent.join(OTHER),
        &["config", "core.sshCommand", "custom-ssh"],
    );
    let bin = tempfile::tempdir().unwrap();
    let log = bin.path().join("commands");
    support::write_script(
        &bin.path().join("git"),
        r#"#!/bin/sh
for arg do
    case "$arg" in
        ls-remote|fetch)
            if read -r line; then exit 99; fi
            echo "$arg $GIT_TERMINAL_PROMPT ${GIT_SSH_COMMAND-unset}" >> "$COMMAND_LOG"
            break
            ;;
    esac
done
PATH="$ORIGINAL_PATH" exec git "$@"
"#,
        0o755,
    );
    let path = std::env::var_os("PATH").unwrap();
    let paths = std::iter::once(bin.path().to_path_buf()).chain(std::env::split_paths(&path));
    let output = Command::new(env!("CARGO_BIN_EXE_depup"))
        .current_dir(&fixture.parent)
        .arg("--submodules")
        .arg("--no-age")
        .env("COMMAND_LOG", &log)
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("ORIGINAL_PATH", path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("GIT_SSH")
        .env_remove("GIT_SSH_COMMAND")
        .stdin(fs::File::open(fixture.parent.join(".gitmodules")).unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let log = fs::read_to_string(log).unwrap();
    let (mut reads, writes): (Vec<_>, Vec<_>) =
        log.lines().partition(|line| line.starts_with("ls-remote "));
    reads.sort_unstable();
    assert_eq!(
        reads,
        [
            "ls-remote 0 ssh -o ControlMaster=no -o BatchMode=yes",
            "ls-remote 0 unset",
        ]
    );
    assert_eq!(
        writes,
        [
            "fetch 0 ssh -o ControlMaster=no -o BatchMode=yes",
            "fetch 0 unset"
        ]
    );
}

/// 先頭の ls-remote は後続の照会が始まるまで返らない。速度で同時実行を判定しない。
#[cfg(unix)]
#[test]
fn parallel_probes_keep_order_and_recheck_the_remote_before_writing() {
    let fixture = Fixture::new();
    git(&fixture.upstream, &["tag", "v1.2.3"]);
    let bin = tempfile::tempdir().unwrap();
    support::write_script(
        &bin.path().join("git"),
        r#"#!/bin/sh
PATH="$ORIGINAL_PATH"
for arg do
    case "$arg" in
        ls-remote)
            if [ "$PWD" = "$SECOND" ]; then
                touch "$LOG/started"
            else
                n=0
                until [ -f "$LOG/started" ]; do
                    n=$((n + 1))
                    [ "$n" -lt 200 ] || exit 99
                    sleep 0.05
                done
            fi
            break
            ;;
        fetch|checkout)
            echo "$arg $PWD" >> "$LOG/writes"
            if [ "$arg" = checkout ]; then
                # 先の更新中に別のサブモジュールのリモートが変更された。
                git -C "$SECOND" remote set-url origin . || exit 98
            fi
            break
            ;;
    esac
done
exec git "$@"
"#,
        0o755,
    );
    let path = std::env::var_os("PATH").unwrap();
    let paths = std::iter::once(bin.path().to_path_buf()).chain(std::env::split_paths(&path));
    let wrapped = std::env::join_paths(paths).unwrap();
    let parent = fixture.parent.canonicalize().unwrap();
    for preview in [true, false] {
        let log = tempfile::tempdir().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_depup"));
        if preview {
            command.args(["--dry-run", "--submodule-tags"]);
        }
        let output = command
            .current_dir(&parent)
            .args(["--submodules", "--no-age", "--json"])
            .env("LOG", log.path())
            .env("SECOND", parent.join(OTHER))
            .env("PATH", &wrapped)
            .env("ORIGINAL_PATH", &path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        let modules = &result["submodules"];
        assert_eq!(modules[0]["path"], SUBMODULE);
        assert_eq!(modules[1]["path"], OTHER);
        assert_eq!(modules[0]["to"], fixture.new);
        let writes = log.path().join("writes");
        if preview {
            assert_eq!(modules[1]["to"], fixture.new);
            assert_eq!(fixture.head(SUBMODULE), fixture.old);
            assert!(!writes.exists());
        } else {
            assert_eq!(modules[1]["status"], "skipped");
            assert!(modules[1]["reason"].as_str().unwrap().contains("remote"));
            assert_eq!(fixture.head(SUBMODULE), fixture.new);
            let first = parent.join(SUBMODULE);
            let first = first.display();
            assert_eq!(
                fs::read_to_string(writes).unwrap(),
                format!("fetch {first}\ncheckout {first}\n")
            );
        }
        assert_eq!(fixture.head(OTHER), fixture.old);
    }
}

#[test]
fn a_stale_tracking_remote_does_not_block_a_later_update() {
    let fixture = Fixture::new();
    let module = fixture.parent.join(SUBMODULE);
    let held = fixture.parent.join(OTHER);
    git(&module, &["remote", "add", "other", held.to_str().unwrap()]);
    git(&module, &["checkout", "--detach"]);
    let stale = format!("{} other", fixture.new);
    git(&module, &["config", "depup.submoduleRemote", &stale]);
    let before = git(&module, &["config", "--local", "--list"]);
    for args in [&["--no-age", "--dry-run"][..], &["--no-age"][..]] {
        let result = fixture.json(args, 2);
        assert_eq!(result["submodules"][0]["status"], "failed");
        assert!(
            result["submodules"][0]["error"]
                .as_str()
                .unwrap()
                .contains("stale")
        );
        assert_eq!(result["submodules"][1]["to"], fixture.new);
        assert_eq!(git(&module, &["config", "--local", "--list"]), before);
        assert_eq!(fixture.head(SUBMODULE), fixture.old);
        let expected = if args.contains(&"--dry-run") {
            &fixture.old
        } else {
            &fixture.new
        };
        assert_eq!(&fixture.head(OTHER), expected);
    }
}

#[test]
fn submodule_filters_accept_shell_path_spellings() {
    let fixture = Fixture::new();
    for (flag, value, expected) in [
        ("--only", r".\third_party\test module\", SUBMODULE),
        ("--exclude", "./third_party/test module/", OTHER),
        ("--exclude", r"vendor\other", SUBMODULE),
    ] {
        let preview = fixture.json(&["--no-age", "--dry-run", flag, value], 0);
        assert_eq!(preview["summary"]["updates"], 1);
        assert_eq!(preview["submodules"][0]["path"], expected);
    }

    let held = fixture.json(
        &[
            "--dry-run",
            "--age",
            "1w",
            "--only",
            "./third_party/test module/",
        ],
        0,
    );
    assert_eq!(held["summary"]["skips"], 1);
    assert_eq!(held["submodules"][0]["path"], SUBMODULE);
    assert!(
        held["submodules"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("age")
    );
}

#[test]
fn unmatched_filters_abort_before_any_submodule_is_updated() {
    let fixture = Fixture::new();
    let invalid = fixture.json(
        &[
            "--no-age",
            "--only",
            SUBMODULE,
            "--only",
            "missing/path",
            "--exclude",
            "vendor/typo",
        ],
        2,
    );
    let error = invalid["errors"][0].as_str().unwrap();
    assert!(error.contains("no matching submodule"), "{error}");
    assert!(error.contains("--only \"missing/path\""), "{error}");
    assert!(error.contains("--exclude \"vendor/typo\""), "{error}");
    assert_eq!(invalid["summary"]["updates"], 0);

    fixture.json(&["--no-age", "--exclude", "vendor/typo"], 2);
    assert_eq!(fixture.head(SUBMODULE), fixture.old);
    assert_eq!(fixture.head(OTHER), fixture.old);

    // 対象ディレクトリの外や .gitmodules のないリポジトリでも、未一致を見逃さない。
    fixture.json(
        &["--no-age", "--dry-run", "third_party", "--only", OTHER],
        2,
    );
    let empty = fixture.upstream.to_str().unwrap();
    fixture.json(&["--no-age", "--dry-run", empty, "--only", SUBMODULE], 2);
    fixture.json(&["--no-age", "--dry-run", empty], 0);
}

#[test]
fn preview_and_update_gitlinks_in_a_subdirectory_without_staging() {
    let fixture = Fixture::new();
    let modules = fs::read(fixture.parent.join(".gitmodules")).unwrap();
    let module = fixture.parent.join(SUBMODULE);
    let config = git(&module, &["config", "--local", "--list"]);
    let preview = fixture.json(&["--no-age", "--dry-run", "third_party"], 0);
    assert_eq!(preview["summary"]["updates"], 1);
    assert_eq!(preview["submodules"][0]["path"], SUBMODULE);
    assert_eq!(preview["submodules"][0]["from"], fixture.old);
    assert_eq!(preview["submodules"][0]["to"], fixture.new);
    assert_eq!(preview["submodules"][0]["reference"], "HEAD");
    assert_eq!(fixture.head(SUBMODULE), fixture.old);
    assert_eq!(git(&fixture.parent, &["status", "--porcelain"]), "");

    let diff = fixture.depup(&["--no-age", "--dry-run", "--diff", "--only", SUBMODULE]);
    assert!(diff.status.success(), "{diff:?}");
    let diff = String::from_utf8(diff.stdout).unwrap();
    assert!(diff.contains(&format!("-Subproject commit {}", fixture.old)));
    assert!(diff.contains(&format!("+Subproject commit {}", fixture.new)));

    let updated = fixture.json(
        &["--no-age", "--only", SUBMODULE, "--exclude", SUBMODULE],
        0,
    );
    assert_eq!(updated["summary"]["updates"], 1);
    assert_eq!(updated["submodules"][0]["status"], "updated");
    // origin だけなら追跡先の記録は不要。
    assert_eq!(git(&module, &["config", "--local", "--list"]), config);
    assert_eq!(fixture.head(SUBMODULE), fixture.new);
    assert_eq!(fixture.head(OTHER), fixture.old);
    assert_eq!(
        git(&fixture.parent, &["diff", "--cached", "--name-only"]),
        ""
    );
    assert_eq!(
        fs::read(fixture.parent.join(".gitmodules")).unwrap(),
        modules
    );
    assert_eq!(
        fs::read_to_string(fixture.parent.join(SUBMODULE).join("data.txt"))
            .unwrap()
            .trim(),
        "new"
    );

    let repeated = fixture.json(&["--no-age", "--only", SUBMODULE], 0);
    assert_eq!(repeated["summary"]["updates"], 0);
    assert_eq!(
        repeated["submodules"][0]["reason"],
        "checked-out commit differs from the recorded pointer"
    );
}

#[test]
fn version_tags_preview_and_checkout_the_peeled_commit_before_unreleased_changes() {
    let fixture = Fixture::new();
    let upstream = &fixture.upstream;
    git(upstream, &["tag", "3.9.99", &fixture.old]);
    git(upstream, &["tag", "-a", "3.10.0", "-m", "Release"]);
    git(upstream, &["commit", "--allow-empty", "-m", "Unreleased"]);
    let tip = git(upstream, &["rev-parse", "HEAD"]);
    for tag in [
        "2018-02-26",
        "2026.12.12",
        "3.11.0-rc.1",
        "4.0.0beta1",
        "5.0",
        "6.0.0.1",
        "7.0.0+build",
        "V3.10.0",
    ] {
        git(upstream, &["tag", tag]);
    }

    let default = fixture.json(&["--no-age", "--dry-run", "--only", SUBMODULE], 0);
    assert_eq!(default["submodules"][0]["to"], tip);
    git(
        &fixture.parent,
        &["config", "submodule.source-alias.branch", "missing-branch"],
    );
    let diff = fixture.depup(&[
        "--no-age",
        "--submodule-tags",
        "--only",
        SUBMODULE,
        "--dry-run",
        "--diff",
    ]);
    assert!(diff.status.success(), "{diff:?}");
    let diff = String::from_utf8(diff.stdout).unwrap();
    assert!(diff.contains("refs/tags/3.10.0"));
    assert!(diff.contains(&format!("-Subproject commit {}", fixture.old)));
    assert!(diff.contains(&format!("+Subproject commit {}", fixture.new)));
    assert!(!diff.contains(OTHER));
    assert_eq!(fixture.head(SUBMODULE), fixture.old);
    assert_eq!(git(&fixture.parent, &["status", "--porcelain"]), "");
    assert!(
        !Command::new("git")
            .current_dir(fixture.parent.join(SUBMODULE))
            .args(["cat-file", "-e", &fixture.new])
            .output()
            .unwrap()
            .status
            .success()
    );

    let result = fixture.json(&["--no-age", "--submodule-tags", "--only", SUBMODULE], 0);
    assert_eq!(result["summary"]["updates"], 1);
    assert_eq!(result["submodules"][0]["reference"], "refs/tags/3.10.0");
    assert_eq!(result["submodules"][0]["to"], fixture.new);
    assert_eq!(fixture.head(SUBMODULE), fixture.new);
    assert_eq!(fixture.head(OTHER), fixture.old);
    assert_eq!(git(&fixture.parent.join(SUBMODULE), &["tag"]), "");
    assert_eq!(
        git(&fixture.parent, &["diff", "--cached", "--name-only"]),
        ""
    );
}

#[test]
fn year_numbered_tags_are_versions_only_when_the_series_contains_a_non_date() {
    let fixture = Fixture::new();
    let upstream = &fixture.upstream;
    let mut args = vec![
        "--no-age",
        "--submodule-tags",
        "--dry-run",
        "--only",
        SUBMODULE,
    ];
    for tag in ["v2024.3.2", "v2024.3.12", "v2024.3.0-rc.1"] {
        git(upstream, &["tag", tag]);
    }
    let skipped = fixture.json(&args, 0);
    assert_eq!(
        skipped["submodules"][0]["reason"],
        "no matching version tag on remote"
    );

    git(upstream, &["tag", "v2024.3.0", &fixture.old]);
    let preview = fixture.json(&args, 0);
    assert_eq!(
        preview["submodules"][0]["reference"],
        "refs/tags/v2024.3.12"
    );
    assert_eq!(preview["submodules"][0]["to"], fixture.new);

    git(upstream, &["tag", "v2024.4.1"]);
    args.extend(["--max-change", "patch"]);
    let patch = fixture.json(&args, 0);
    assert_eq!(patch["submodules"][0]["reference"], "refs/tags/v2024.3.12");
}

#[test]
fn version_tags_require_a_remote_release_and_preserve_local_changes_and_history() {
    let fixture = Fixture::new();
    let module = fixture.parent.join(SUBMODULE);
    let args = ["--no-age", "--submodule-tags", "--only", SUBMODULE];
    git(&module, &["tag", "99.0.0"]);
    git(&fixture.upstream, &["tag", "2.0.0-beta.1"]);
    let skipped = fixture.json(&args, 0);
    assert_eq!(
        skipped["submodules"][0]["reason"],
        "no matching version tag on remote"
    );
    assert_eq!(fixture.head(SUBMODULE), fixture.old);

    git(&fixture.upstream, &["tag", "v1.0.0"]);
    fs::write(module.join("local.txt"), "local work").unwrap();
    let dirty = fixture.json(&args, 0);
    assert_eq!(
        dirty["submodules"][0]["reason"],
        "working tree has local changes"
    );
    assert_eq!(fixture.head(SUBMODULE), fixture.old);
    fs::remove_file(module.join("local.txt")).unwrap();

    let updated = fixture.json(&args, 0);
    assert_eq!(updated["submodules"][0]["reference"], "refs/tags/v1.0.0");
    assert_eq!(fixture.head(SUBMODULE), fixture.new);
    git(&fixture.parent, &["add", "--", SUBMODULE]);
    git(&fixture.parent, &["commit", "-m", "Record release"]);
    git(&fixture.upstream, &["tag", "2.0.0", &fixture.old]);
    let rewind = fixture.json(&args, 0);
    assert_eq!(
        rewind["submodules"][0]["reason"],
        "remote commit is not a verified fast-forward"
    );
    assert_eq!(fixture.head(SUBMODULE), fixture.new);
}

#[test]
fn updates_keep_the_tracking_remote_after_detaching_head() {
    let fixture = Fixture::new();
    let parent = &fixture.parent;
    let module = parent.join(SUBMODULE);
    // origin は最初のコミットに留め、custom だけが先に進む。
    let held = parent.join(OTHER);
    git(&module, &["remote", "rename", "origin", "custom"]);
    git(
        &module,
        &["remote", "add", "origin", held.to_str().unwrap()],
    );
    git(&module, &["checkout", "main"]);
    git(&module, &["config", "branch.main.remote", "custom"]);

    let args = ["--no-age", "--only", SUBMODULE];
    let before = git(&module, &["config", "--local", "--list"]);
    let preview = fixture.json(&["--no-age", "--dry-run", "--only", SUBMODULE], 0);
    assert_eq!(preview["submodules"][0]["to"], fixture.new);
    assert_eq!(git(&module, &["config", "--local", "--list"]), before);

    let first = fixture.json(&args, 0);
    assert_eq!(first["submodules"][0]["to"], fixture.new);
    assert_eq!(fixture.head(SUBMODULE), fixture.new);
    assert_eq!(git(&module, &["branch", "--show-current"]), "");
    git(parent, &["add", "--", SUBMODULE]);
    git(parent, &["commit", "-m", "Record first update"]);

    git(
        &fixture.upstream,
        &["commit", "--allow-empty", "-m", "Advance custom"],
    );
    let tip = git(&fixture.upstream, &["rev-parse", "HEAD"]);
    let second = fixture.json(&args, 0);
    assert_eq!(second["submodules"][0]["to"], tip, "{second}");
    assert_eq!(fixture.head(SUBMODULE), tip);
    assert_eq!(git(&module, &["branch", "--show-current"]), "");
    assert_eq!(git(&module, &["rev-parse", "main"]), fixture.old);

    // 2 回目の記録を使って、タグモードでも custom を参照する。
    git(parent, &["add", "--", SUBMODULE]);
    git(parent, &["commit", "-m", "Record second update"]);
    git(&fixture.upstream, &["tag", "v1.0.0"]);
    let third = fixture.json(
        &[
            "--no-age",
            "--submodule-tags",
            "--dry-run",
            "--only",
            SUBMODULE,
        ],
        0,
    );
    assert_eq!(third["submodules"][0]["reason"], "already at latest commit");
}

#[test]
fn detached_head_needs_a_clear_choice_between_remotes() {
    let fixture = Fixture::new();
    let module = fixture.parent.join(SUBMODULE);
    let held = fixture.parent.join(OTHER);
    git(&module, &["remote", "add", "other", held.to_str().unwrap()]);
    git(&module, &["checkout", "--detach"]);
    let args = ["--no-age", "--only", SUBMODULE];
    let result = fixture.json(&args, 0);
    let reason = result["submodules"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("multiple remotes"), "{reason}");
    assert_eq!(fixture.head(SUBMODULE), fixture.old);

    // 親と同じ main ブランチの設定から追跡先を特定できる。
    git(
        &fixture.parent,
        &["config", "submodule.source-alias.branch", "."],
    );
    git(&module, &["config", "branch.main.remote", "other"]);
    let held = fixture.json(&args, 0);
    assert_eq!(held["submodules"][0]["reason"], "already at latest commit");
    git(&module, &["config", "branch.main.remote", "origin"]);
    let update = fixture.json(&args, 0);
    assert_eq!(update["submodules"][0]["to"], fixture.new);
    assert_eq!(fixture.head(SUBMODULE), fixture.new);
}

#[test]
fn detached_head_never_falls_back_to_origin_for_an_unusable_record() {
    let fixture = Fixture::new();
    let module = fixture.parent.join(SUBMODULE);
    git(&module, &["checkout", "--detach"]);
    for record in [
        "invalid".to_owned(),
        format!("{} origin", fixture.new),
        format!("{} removed", fixture.old),
    ] {
        git(&module, &["config", "depup.submoduleRemote", &record]);
        let result = fixture.json(&["--no-age", "--only", SUBMODULE], 2);
        let error = result["submodules"][0]["error"].as_str().unwrap();
        assert!(error.contains("remote"), "{error}");
        assert_eq!(fixture.head(SUBMODULE), fixture.old);
    }
}

#[test]
fn honors_parent_branch_configuration_and_preserves_local_state() {
    let fixture = Fixture::new();
    let parent = &fixture.parent;
    let module = parent.join(SUBMODULE);
    git(&fixture.upstream, &["branch", "held", &fixture.old]);
    git(
        parent,
        &[
            "config",
            "--file",
            ".gitmodules",
            "submodule.source-alias.branch",
            "held",
        ],
    );
    git(parent, &["add", ".gitmodules"]);
    git(
        parent,
        &["commit", "-m", "Track held branch in .gitmodules"],
    );
    assert_eq!(
        fixture.json(&["--no-age", "--dry-run", "--only", SUBMODULE], 0)["summary"]["skips"],
        1
    );
    git(parent, &["config", "submodule.source-alias.branch", "."]);
    let preview = fixture.json(&["--no-age", "--dry-run", "--only", SUBMODULE], 0);
    assert_eq!(preview["submodules"][0]["reference"], "refs/heads/main");
    assert_eq!(preview["submodules"][0]["to"], fixture.new);

    fs::write(module.join("local.txt"), "local work").unwrap();
    git(parent, &["submodule", "deinit", "--", OTHER]);
    let skipped = fixture.json(&["--no-age"], 0);
    assert_eq!(skipped["summary"]["skips"], 2);
    assert_eq!(
        skipped["submodules"][0]["reason"],
        "working tree has local changes"
    );
    assert!(
        skipped["submodules"][1]["reason"]
            .as_str()
            .unwrap()
            .contains("uninitialized")
    );
    assert_eq!(fixture.head(SUBMODULE), fixture.old);
    assert_eq!(
        fs::read_to_string(module.join("local.txt")).unwrap(),
        "local work"
    );
    fs::remove_file(module.join("local.txt")).unwrap();

    git(
        parent,
        &["config", "submodule.source-alias.branch", "missing-branch"],
    );
    let failed = fixture.json(&["--no-age", "--only", SUBMODULE], 2);
    assert_eq!(failed["summary"]["failed"], 1);
    assert_eq!(failed["submodules"][0]["status"], "failed");
    assert_eq!(fixture.head(SUBMODULE), fixture.old);

    git(parent, &["config", "submodule.source-alias.branch", "main"]);
    assert_eq!(
        fixture.json(&["--no-age", "--only", SUBMODULE], 0)["summary"]["updates"],
        1
    );
    git(parent, &["add", "--", SUBMODULE]);
    let staged = fixture.json(&["--no-age", "--only", SUBMODULE], 0);
    assert_eq!(
        staged["submodules"][0]["reason"],
        "submodule pointer has staged changes"
    );
    git(parent, &["commit", "-m", "Record new submodule pointer"]);
    git(parent, &["config", "submodule.source-alias.branch", "held"]);
    let rewind = fixture.json(&["--no-age", "--only", SUBMODULE], 0);
    assert_eq!(
        rewind["submodules"][0]["reason"],
        "remote commit is not a verified fast-forward"
    );
    assert_eq!(fixture.head(SUBMODULE), fixture.new);
}

#[test]
fn branch_age_blocks_checkout_and_unused_options_are_reported() {
    let fixture = Fixture::new();
    let result = fixture.json(&["--only", SUBMODULE, "--age", "1w"], 0);
    assert_eq!(result["submodules"][0]["status"], "skipped");
    assert!(
        result["submodules"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("age")
    );
    assert_eq!(fixture.head(SUBMODULE), fixture.old);

    let output = fixture.depup(&[
        "--dry-run",
        "--only",
        SUBMODULE,
        "--verbose",
        "--osv",
        "--max-change",
        "patch",
        "--include-pinned",
        "--no-osv-risk-tradeoff",
    ]);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    for flag in [
        "--max-change",
        "--osv",
        "--include-pinned",
        "--no-osv-risk-tradeoff",
    ] {
        assert!(stderr.contains(&format!("Warning: {flag} ")), "{stderr}");
    }
    assert!(!stderr.contains("OSV vulnerability check:"), "{stderr}");
}

#[tokio::test]
async fn branch_uses_default_global_and_exempt_age_policies() {
    use clap::Parser;
    use depup::cli::CliArgs;
    use depup::domain::SubmoduleOutcome;
    use depup::orchestrator::Orchestrator;

    let fixture = Fixture::new();
    let url = reqwest::Url::from_file_path(&fixture.upstream).unwrap();
    // macOS の /var と /private/var のような一時ディレクトリの別名で照合が変わらないようにする。
    git(
        &fixture.parent.join(SUBMODULE),
        &["remote", "set-url", "origin", url.as_str()],
    );
    let exempt = format!(
        "[age_exempt.git]\npackages = [{{ name = '{url}', version = '{}' }}]",
        fixture.new
    );
    for (config, update) in [("", false), ("age = '2w'", false), (&exempt, true)] {
        let mut args =
            CliArgs::parse_from(["depup", "--submodules", "--only", SUBMODULE, "--dry-run"]);
        args.path = fixture.parent.clone();
        let result = Orchestrator::new(args)
            .unwrap()
            .with_global_config(Some(toml::from_str(config).unwrap()))
            .run()
            .await;
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let modules = result.summary.submodules.unwrap();
        match &modules[0].outcome {
            SubmoduleOutcome::Updated { to, .. } if update => assert_eq!(to, &fixture.new),
            SubmoduleOutcome::Skipped { reason } if !update => {
                assert!(reason.contains("age"), "{reason}")
            }
            outcome => panic!("{config}: {outcome:?}"),
        }
    }
}

#[tokio::test]
async fn tag_age_fallback_respects_git_dates_and_keeps_dry_run_read_only() {
    use clap::Parser;
    use depup::cli::CliArgs;
    use depup::domain::SubmoduleOutcome;
    use depup::orchestrator::Orchestrator;

    let fixture = Fixture::new();
    let upstream = &fixture.upstream;
    let dir = fixture.parent.join(SUBMODULE);
    let old = Some("2020-01-01T00:00:00Z");
    let future = Some("2099-01-01T00:00:00Z");
    git_at(upstream, &["commit", "--amend", "--no-edit"], old);
    let eligible = git(upstream, &["rev-parse", "HEAD"]);
    git(upstream, &["tag", "v1.0.0"]);
    git_at(
        upstream,
        &["tag", "-a", "v1.1.0", "-m", "Recent tag"],
        future,
    );

    let run = async |config: &str, tags: bool, preview: bool| {
        let mut args = CliArgs::parse_from(["depup", "--submodules", "--only", SUBMODULE]);
        args.submodule_tags = tags;
        args.dry_run = preview;
        args.path = fixture.parent.clone();
        let result = Orchestrator::new(args)
            .unwrap()
            .with_config_file(Some(toml::from_str(config).unwrap()))
            .run()
            .await;
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        result.summary.submodules.unwrap().remove(0).outcome
    };
    let enabled = "submodule_tag_age_fallback = true";
    for (config, tags) in [
        ("", true),
        ("submodule_tag_age_fallback = false", true),
        (enabled, false),
    ] {
        let outcome = run(config, tags, true).await;
        assert!(
            matches!(outcome, SubmoduleOutcome::Skipped { ref reason } if reason.contains("age")),
            "{outcome:?}"
        );
    }
    // 新しい注釈の付いたタグを飛ばし、軽量タグではコミット日時を使う。
    let preview = run(enabled, true, true).await;
    assert!(
        matches!(&preview, SubmoduleOutcome::Updated { reference, to, .. }
            if reference == "refs/tags/v1.0.0" && *to == eligible),
        "{preview:?}"
    );
    assert_eq!(fixture.head(SUBMODULE), fixture.old);
    assert_eq!(git(&dir, &["tag"]), "");
    assert!(
        !Command::new("git")
            .current_dir(&dir)
            .args(["cat-file", "-e", &eligible])
            .output()
            .unwrap()
            .status
            .success()
    );

    // 古い注釈でもコミットが新しければ不可。両方が古いタグだけを採用する。
    git_at(upstream, &["tag", "-a", "v1.2.0", "-m", "Old tag"], old);
    git_at(
        upstream,
        &["commit", "--allow-empty", "-m", "Future commit"],
        future,
    );
    git_at(
        upstream,
        &["tag", "-a", "v1.3.0", "-m", "Old annotation"],
        old,
    );
    git(upstream, &["tag", "v1.4.0"]);
    let applied = run(enabled, true, false).await;
    assert!(
        matches!(&applied, SubmoduleOutcome::Updated { reference, to, .. }
            if reference == "refs/tags/v1.2.0" && *to == eligible),
        "{applied:?}"
    );
    assert_eq!(fixture.head(SUBMODULE), eligible);
    assert_eq!(git(&dir, &["tag"]), "");
}

#[test]
fn tags_require_a_clear_baseline_and_apply_change_and_age_limits() {
    let fixture = Fixture::new();
    let upstream = &fixture.upstream;
    let preview = |limit| {
        fixture.json(
            &[
                "--submodule-tags",
                "--only",
                SUBMODULE,
                "--dry-run",
                "--no-age",
                "--max-change",
                limit,
            ],
            0,
        )
    };
    git(&fixture.parent.join(SUBMODULE), &["tag", "v1.0.0"]);
    git(upstream, &["tag", "V1.0.1"]);
    git(upstream, &["tag", "-a", "1.0.2", "-m", "New annotation"]);
    git(upstream, &["tag", "1.1.0"]);
    git(upstream, &["tag", "v2.0.0"]);
    assert_eq!(preview("patch")["summary"]["skips"], 1);

    git(
        upstream,
        &["tag", "-a", "v1.0.0", "-m", "Baseline", &fixture.old],
    );
    for (limit, expected) in [("patch", "1.0.2"), ("minor", "1.1.0"), ("major", "v2.0.0")] {
        assert_eq!(
            preview(limit)["submodules"][0]["reference"],
            format!("refs/tags/{expected}")
        );
    }
    let update = fixture.json(
        &[
            "--submodule-tags",
            "--only",
            SUBMODULE,
            "--age",
            "1w",
            "--max-change",
            "patch",
        ],
        0,
    );
    assert_eq!(update["submodules"][0]["status"], "skipped", "{update}");
    assert_eq!(fixture.head(SUBMODULE), fixture.old);
    git(upstream, &["tag", "1.2.0", &fixture.old]);
    assert_eq!(preview("patch")["summary"]["skips"], 1);
}

#[test]
fn checkout_must_leave_a_clean_worktree_and_report_its_diagnostics() {
    let fixture = Fixture::new();
    let hooks = fixture.parent.join("hooks");
    fs::create_dir(&hooks).unwrap();
    // Git が成功を返しても置き換わらなかったファイルがある状態を再現する。
    support::write_script(
        &hooks.join("post-checkout"),
        "#!/bin/sh\necho 'checkout diagnostic' >&2\necho changed > data.txt\n",
        0o755,
    );
    let module = fixture.parent.join(SUBMODULE);
    git(&module, &["config", "core.hooksPath", "../../hooks"]);
    let original = format!("{} origin", fixture.old);
    git(&module, &["config", "depup.submoduleRemote", &original]);

    let result = fixture.json(&["--no-age", "--only", SUBMODULE], 2);
    assert_eq!(fixture.head(SUBMODULE), fixture.new);
    assert_eq!(result["summary"]["updates"], 0);
    assert_eq!(result["summary"]["failed"], 1);
    let error = result["submodules"][0]["error"].as_str().unwrap();
    assert!(error.contains("working tree has local changes"), "{error}");
    assert!(error.contains("checkout diagnostic"), "{error}");
    // 作業ツリーの照合に失敗したため、以前の記録を上書きしない。
    assert_eq!(
        git(&module, &["config", "--get", "depup.submoduleRemote"]),
        original
    );
}

#[test]
fn stale_nested_checkout_fails_without_recursing_or_staging() {
    // 既存の親リポジトリを更に別の親のサブモジュールにする。
    let fixture = Fixture::new();
    let parent = fixture._temp.path().join("outer");
    fs::create_dir(&parent).unwrap();
    git(&parent, &["init", "--initial-branch=main"]);
    git(&parent, &["submodule", "add", "../parent", "mid"]);
    git(&parent, &["commit", "-m", "Record middle repository"]);
    let mid = parent.join("mid");
    git(&mid, &["submodule", "update", "--init", "--", SUBMODULE]);

    git(
        &fixture.parent,
        &["submodule", "update", "--remote", "--", SUBMODULE],
    );
    git(
        &fixture.parent,
        &["commit", "-am", "Advance nested pointer"],
    );
    let target = git(&fixture.parent, &["rev-parse", "HEAD"]);
    let outer = Fixture { parent, ..fixture };
    let result = outer.json(&["--no-age"], 2);
    assert_eq!(result["summary"]["updates"], 0);
    assert_eq!(result["submodules"][0]["status"], "failed");
    let error = result["submodules"][0]["error"].as_str().unwrap();
    assert!(
        error.contains("git submodule update --init --recursive"),
        "{error}"
    );
    assert_eq!(outer.head("mid"), target);
    assert_eq!(git(&mid.join(SUBMODULE), &["rev-parse", "HEAD"]), outer.old);
    assert_eq!(git(&outer.parent, &["diff", "--cached", "--name-only"]), "");
}
