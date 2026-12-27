mod concurrency;

use super::sites::{Kind, NOT_COMPOSITE};
use super::*;
use crate::orchestrator::Orchestrator;
use crate::output::{OutputConfig, create_formatter};
use crate::test_support::http::{serve_responses, serve_routes};
use clap::Parser;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const JSON: &str = "200 OK\r\nContent-Type: application/json\r\n";
const AT_LIMIT: &str =
    r#"{"draft":false,"prerelease":false,"published_at":"2026-01-01T00:00:00Z"}"#;
const TOO_NEW: &str = r#"{"draft":false,"prerelease":false,"published_at":"2026-01-01T00:00:01Z"}"#;
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const COMMIT: &str = r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","committer":{"date":"2026-01-01T00:00:00Z"}}"#;
const COMMIT_PATH: &str = "/repos/o/r/git/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TAGS: &str = r#"[
    {"name":"v4.9.0","commit":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},
    {"name":"v4.10.0","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}},
    {"name":"v4","commit":{"sha":"cccccccccccccccccccccccccccccccccccccccc"}},
    {"name":"v4.11.0-rc.1","commit":{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}},
    {"name":"v4.11.0","commit":{"sha":"cccccccccccccccccccccccccccccccccccccccc"}},
    {"name":"v5.1.0","commit":{"sha":"dddddddddddddddddddddddddddddddddddddddd"}},
    {"name":"v6.0.0","commit":{"sha":"ffffffffffffffffffffffffffffffffffffffff"}}
]"#;

fn project(source: &str) -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = write(&dir, ".github/workflows/test.yml", source);
    (dir, path)
}

fn write(dir: &TempDir, relative: &str, source: &str) -> PathBuf {
    let path = dir.path().join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, source).unwrap();
    path
}

/// ルートからの相対パスを、区切りを `/` にそろえて返す。
fn relative(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap();
    relative.to_string_lossy().replace('\\', "/")
}

/// 列挙された対象を「種類 相対パス」の形で返す。
fn found(root: &Path) -> Vec<String> {
    targets::targets(root, Limits::DEFAULT)
        .unwrap()
        .into_iter()
        .map(|target| format!("{:?} {}", target.kind, relative(root, &target.path)))
        .collect()
}

/// ディレクトリへのリンクを作る。Windows はジャンクションを使う (シンボリックリンクと違い、権限が要らない)。
fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        // cmd は `/` をオプションの始まりと読むので、区切りを `\` にそろえて渡す
        let native = |path: &Path| path.components().collect::<PathBuf>();
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(native(link))
            .arg(native(target))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

async fn execute(dir: &TempDir, api: &str, options: &[&str]) -> OrchestratorResult {
    execute_at(dir.path(), api, options).await
}

async fn execute_at(root: &Path, api: &str, options: &[&str]) -> OrchestratorResult {
    let mut args = CliArgs::parse_from(
        ["depup", "--github-actions"]
            .into_iter()
            .chain(options.iter().copied()),
    );
    args.path = root.to_owned();
    let runner = Orchestrator::new(args.clone()).unwrap();
    let (filter, _) = runner.build_filter_for(&args.path);
    run(
        &args,
        &filter,
        "2026-01-08T00:00:00Z".parse().unwrap(),
        &GitHubTagsAdapter::for_test(api.to_owned()),
        DockerHub::for_test(&runner.client, api),
    )
    .await
}

#[tokio::test]
async fn selects_a_mature_tag_once_for_both_workflows_and_reports_the_diff() {
    let (dir, path) = project("jobs:\n  build:\n    steps:\n      - uses: o/r@v4\n");
    let second = path.with_file_name("call.yaml");
    fs::write(
        &second,
        "jobs:\n  call:\n    uses: o/r/.github/workflows/test.yml@4",
    )
    .unwrap();
    let (api, server) = serve_responses(vec![
        ("GET /repos/o/r/tags?per_page=100 ", JSON, TAGS),
        ("GET /repos/o/r/releases/tags/v4.11.0 ", JSON, TOO_NEW),
        ("GET /repos/o/r/releases/tags/v4.10.0 ", JSON, AT_LIMIT),
        (
            "GET /repos/o/r/git/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa ",
            JSON,
            COMMIT,
        ),
    ]);
    let result = execute(&dir, &api, &[]).await;
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.summary.total_updates(), 2);
    assert_eq!(result.summary.files_modified(), 2);
    server.join().unwrap();
    assert!(
        fs::read_to_string(path)
            .unwrap()
            .ends_with(&format!("o/r@{SHA} # v4.10.0\n"))
    );
    assert!(
        fs::read_to_string(second)
            .unwrap()
            .ends_with(&format!("test.yml@{SHA} # v4.10.0"))
    );
    for (json, diff) in [(false, false), (true, false), (false, true)] {
        let mut bytes = Vec::new();
        create_formatter(OutputConfig::from_cli(json, diff, false, false, false))
            .format(&result, &mut bytes)
            .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains(SHA) && text.contains("v4.10.0"), "{text}");
        if json {
            let output: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(output["summary"]["updates"], 2);
            assert_eq!(output["github_actions"][0]["actions"][0]["line"], 3);
        }
    }
}

#[tokio::test]
async fn refreshes_pins_without_reformatting_or_touching_script_text() {
    let source = format!(
        "\u{feff}name: 日本語\r\njobs:\r\n  test:\r\n    steps:\r\n      - uses: 'o/r/path@{OLD}'  # v4.9.0  # note\r\n        with:\r\n          uses: o/r@v4\r\n      - run: |\r\n          uses: o/r@v4\r\n      - uses: \"o/r@{OLD}\" # 維持"
    );
    let (dir, path) = project(&source);
    let api = serve_routes(vec![
        ("/repos/o/r/tags?per_page=100", JSON, TAGS),
        ("/repos/o/r/releases/tags/v4.11.0", JSON, TOO_NEW),
        ("/repos/o/r/releases/tags/v4.10.0", JSON, AT_LIMIT),
        (COMMIT_PATH, JSON, COMMIT),
    ]);
    let preview = execute(&dir, &api, &["--dry-run"]).await;
    assert_eq!(preview.summary.total_updates(), 2);
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    let result = execute(&dir, &api, &[]).await;
    assert_eq!(result.summary.total_updates(), 2);
    let expected = source
        .replace(OLD, SHA)
        .replace("v4.9.0", "v4.10.0")
        .replace("# 維持", "# v4.10.0 # 維持");
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    let again = execute(&dir, &api, &[]).await;
    assert_eq!(again.summary.total_skips(), 2);
    assert!(!again.summary.has_changes());
    assert_eq!(fs::read_to_string(path).unwrap(), expected);
}

const NODE_TAG: &str = "/v2/namespaces/library/repositories/node/tags/22";
const INDEX: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NODE: &str = r#"{
    "name":"22", "tag_last_pushed":"2026-01-01T00:00:00Z",
    "digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "images":[{"digest":"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}]
}"#;

#[tokio::test]
async fn pins_workflow_images_and_actions_without_changing_yaml_layout() {
    let source = "\u{feff}jobs:\r\n  test:\r\n    container: 'node:22'  # 維持\r\n    steps:\r\n      - uses: o/r@v4\r\n    services:\r\n      db: {image: \"node:22\", env: {image: other}}\r\n  build:\r\n    container:\r\n      image: node:22";
    let (dir, path) = project(source);
    let api = serve_routes(vec![
        (NODE_TAG, JSON, NODE),
        ("/repos/o/r/tags?per_page=100", JSON, TAGS),
        ("/repos/o/r/releases/tags/v4.11.0", JSON, TOO_NEW),
        ("/repos/o/r/releases/tags/v4.10.0", JSON, AT_LIMIT),
        (COMMIT_PATH, JSON, COMMIT),
    ]);
    let preview = execute(&dir, &api, &["--dry-run"]).await;
    assert_eq!(preview.summary.total_updates(), 4);
    assert_eq!(preview.summary.files_modified(), 1);
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    let pin = format!("node:22@{INDEX}");
    for (json, diff) in [(false, false), (true, false), (false, true)] {
        let mut bytes = Vec::new();
        create_formatter(OutputConfig::from_cli(json, diff, false, false, true))
            .format(&preview, &mut bytes)
            .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains(&pin) && text.contains(SHA), "{text}");
        if diff {
            assert!(text.contains(&format!("-container: node:22\n+container: {pin}")));
            assert!(text.contains(&format!("+image: {pin}")));
            assert!(text.contains(&format!("+uses: o/r@{SHA} # v4.10.0")));
        }
        if json {
            let output: serde_json::Value = serde_json::from_str(&text).unwrap();
            let actions = &output["github_actions"][0]["actions"];
            assert_eq!(actions[0]["line"], 3);
            assert_eq!(actions[0]["image_field"], "container");
            assert_eq!(actions[0]["from"], "node:22");
            assert_eq!(actions[0]["to"], pin);
            assert_eq!(actions[0]["reference"], "22");
            assert!(actions[1].get("image_field").is_none());
            assert_eq!(actions[2]["image_field"], "image");
        }
    }
    let result = execute(&dir, &api, &[]).await;
    assert_eq!(result.summary.total_updates(), 4);
    let expected = source
        .replace("node:22", &pin)
        .replace("o/r@v4", &format!("o/r@{SHA} # v4.10.0"));
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    let again = execute(&dir, &api, &[]).await;
    assert_eq!(again.summary.total_skips(), 4);
    assert!(!again.summary.has_changes());
    assert_eq!(fs::read_to_string(path).unwrap(), expected);
}

#[tokio::test]
async fn refreshes_only_the_digest_and_shares_tag_lookups_across_workflows() {
    let old = format!("sha256:{}", "b".repeat(64));
    let source =
        format!("jobs:\n  build:\n    container: docker.io/library/node:22@{old} # keep\n");
    let (dir, path) = project(&source);
    let other = write(
        &dir,
        ".github/workflows/x.yml",
        "jobs: {x: {container: node:22}}",
    );
    let (api, server) = serve_responses(vec![(
        "GET /v2/namespaces/library/repositories/node/tags/22 ",
        JSON,
        NODE,
    )]);
    let result = execute(&dir, &api, &["--max-change", "major"]).await;
    assert_eq!(result.summary.total_updates(), 2);
    assert_eq!(result.summary.files_modified(), 2);
    server.join().unwrap();
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        source.replace(&old, INDEX)
    );
    assert_eq!(
        fs::read_to_string(other).unwrap(),
        format!("jobs: {{x: {{container: node:22@{INDEX}}}}}")
    );
}

#[tokio::test]
async fn respects_image_push_time_on_both_initial_pin_and_refresh() {
    let old = format!("sha256:{}", "b".repeat(64));
    let source = format!(
        "jobs:\n  x:\n    container: node:22\n    services:\n      db:\n        image: node:22@{old}\n"
    );
    let (dir, path) = project(&source);
    let api = serve_routes(vec![(NODE_TAG, JSON, NODE)]);
    fs::write(dir.path().join(".npmrc"), "minimum-release-age=14d\n").unwrap();
    let strict = execute(&dir, &api, &["--no-age"]).await;
    assert_eq!(strict.summary.total_skips(), 2);
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    fs::remove_file(dir.path().join(".npmrc")).unwrap();
    let undated = serve_routes(vec![(
        NODE_TAG,
        JSON,
        r#"{"name":"22","digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
    )]);
    let result = execute(&dir, &undated, &[]).await;
    assert_eq!(result.summary.total_skips(), 2);
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    assert_eq!(
        execute(&dir, &undated, &["--no-age"])
            .await
            .summary
            .total_updates(),
        2
    );
}

#[tokio::test]
async fn skips_dynamic_and_unsupported_images_and_ignores_unrelated_keys() {
    let source = r#"env:
  image: node:22
jobs:
  build:
    container: node:${{ matrix.version }}
    services:
      db:
        image: ghcr.io/example/db:16
      other:
        image: localhost:5000/test:next
      invalid:
        image: node:22@sha256:bad
      anchored:
        image: &base node:22
      alias:
        image: *base
    steps:
      - uses: docker://node:22
        with:
          image: node:22
      - run: |
          container: node:22
"#;
    let (dir, path) = project(source);
    write(
        &dir,
        "action.yml",
        "runs:\n  using: docker\n  image: node:22\n",
    );
    let api = serve_routes(vec![(NODE_TAG, JSON, NODE)]);
    let result = execute(&dir, &api, &[]).await;
    assert_eq!(result.summary.total_skips(), 6);
    assert_eq!(result.summary.total_dependencies(), 6);
    let mut bytes = Vec::new();
    create_formatter(OutputConfig::from_cli(false, true, false, false, false))
        .format(&result, &mut bytes)
        .unwrap();
    let diff = String::from_utf8(bytes).unwrap();
    assert!(
        diff.contains("expression") && diff.contains("unsupported registry"),
        "{diff}"
    );
    assert!(!diff.contains("matrix.version"));
    assert_eq!(fs::read_to_string(path).unwrap(), source);
}

#[tokio::test]
async fn never_pins_invalid_or_missing_tags_and_filters_before_lookup() {
    let source = "jobs:\n  x:\n    container: missing:1\n    services:\n      a: {image: node:22}\n      b: {image: team/db:16}\n      c: {image: redis}\n";
    let (dir, path) = project(source);
    let api = serve_routes(vec![
        (NODE_TAG, JSON, r#"{"name":"22","digest":"sha256:bad"}"#),
        ("/v2/namespaces/team/repositories/db/tags/16", JSON, NODE),
        (
            "/v2/namespaces/library/repositories/redis/tags/latest",
            JSON,
            r#"{"name":"latest","digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
        ),
    ]);
    let failed = execute(&dir, &api, &["--no-age", "--exclude", "redis"]).await;
    assert_eq!(failed.summary.total_failed(), 3);
    assert_eq!(failed.summary.total_dependencies(), 3);
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    let only = execute(&dir, &api, &["--no-age", "--only", "redis"]).await;
    assert_eq!(only.summary.total_updates(), 1);
    assert_eq!(only.summary.total_dependencies(), 1);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        source.replace("redis", &format!("redis:latest@{INDEX}"))
    );
}

#[tokio::test]
async fn explicit_major_still_checks_age_and_project_settings() {
    let source = format!(
        "jobs:\n  test:\n    steps:\n      - uses: o/r@v4\n      - uses: o/r@{OLD} # v4.9.0\n"
    );
    let (dir, path) = project(&source);
    let api = serve_routes(vec![
        ("/repos/o/r/tags?per_page=100", JSON, TAGS),
        ("/repos/o/r/releases/tags/v6.0.0", JSON, TOO_NEW),
        ("/repos/o/r/releases/tags/v5.1.0", JSON, AT_LIMIT),
        (
            "/repos/o/r/git/commits/dddddddddddddddddddddddddddddddddddddddd",
            JSON,
            r#"{"sha":"dddddddddddddddddddddddddddddddddddddddd","committer":{"date":"2025-12-30T00:00:00Z"}}"#,
        ),
    ]);
    fs::write(dir.path().join(".npmrc"), "minimum-release-age=14d\n").unwrap();
    let strict = execute(&dir, &api, &["--max-change", "major", "--no-age"]).await;
    assert_eq!(strict.summary.total_skips(), 2);
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    fs::remove_file(dir.path().join(".npmrc")).unwrap();
    let major = execute(&dir, &api, &["--max-change", "major", "--age", "1w"]).await;
    assert_eq!(major.summary.total_updates(), 2);
    assert_eq!(
        fs::read_to_string(path)
            .unwrap()
            .matches("# v5.1.0")
            .count(),
        2
    );
}

#[tokio::test]
async fn rejects_recent_commits_prereleases_unknown_dates_and_downgrades() {
    let source = "jobs:\n  test:\n    steps:\n      - uses: o/r@v4\n      - uses: o/r@v4.12.0\n";
    let (dir, path) = project(source);
    let api = serve_routes(vec![
        ("/repos/o/r/tags?per_page=100", JSON, TAGS),
        (
            "/repos/o/r/releases/tags/v4.11.0",
            JSON,
            r#"{"draft":false,"prerelease":true,"published_at":"2025-01-01T00:00:00Z"}"#,
        ),
        ("/repos/o/r/releases/tags/v4.10.0", JSON, AT_LIMIT),
        (
            COMMIT_PATH,
            JSON,
            r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","committer":{"date":"2026-01-01T00:00:01Z"}}"#,
        ),
        (
            "/repos/o/r/git/ref/tags/v4.9.0",
            JSON,
            r#"{"object":{"type":"commit","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#,
        ),
    ]);
    let result = execute(&dir, &api, &[]).await;
    assert_eq!(result.summary.total_skips(), 2);
    assert_eq!(fs::read_to_string(path).unwrap(), source);
}

#[tokio::test]
async fn annotated_action_without_release_requires_disabled_age() {
    let source = "jobs:\n  test:\n    steps:\n      - uses: o/r@v2\n";
    let (dir, path) = project(source);
    let api = serve_routes(vec![
        (
            "/repos/o/r/tags?per_page=100",
            JSON,
            r#"[{"name":"v2","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}]"#,
        ),
        (
            "/repos/o/r/git/ref/tags/v2",
            JSON,
            r#"{"object":{"type":"tag","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#,
        ),
        (
            "/repos/o/r/git/tags/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            JSON,
            r#"{"tagger":{"date":"2025-01-01T00:00:00Z"},"object":{"type":"commit","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#,
        ),
        (COMMIT_PATH, JSON, COMMIT),
    ]);
    let result = execute(&dir, &api, &[]).await;
    assert_eq!(result.summary.total_skips(), 1);
    assert_eq!(fs::read_to_string(&path).unwrap(), source);

    let result = execute(&dir, &api, &["--no-age"]).await;
    assert_eq!(result.summary.total_updates(), 1);
    assert!(
        fs::read_to_string(path)
            .unwrap()
            .contains(&format!("@{SHA} # v2"))
    );
}

#[tokio::test]
async fn unknown_or_conflicting_sha_and_failed_requests_leave_references_intact() {
    let source = format!(
        "jobs:\n  test:\n    steps:\n      - uses: o/r@{OLD} # v5.1.0\n      - uses: o/r@1111111111111111111111111111111111111111\n      - uses: x/bad@v4\n      - uses: x/missing@v1\n      - uses: x/ignore@v1\n"
    );
    let (dir, path) = project(&source);
    let api = serve_routes(vec![
        ("/repos/o/r/tags?per_page=100", JSON, TAGS),
        (
            "/repos/x/bad/tags?per_page=100",
            JSON,
            r#"[{"name":"v4","commit":{"sha":"abc"}}]"#,
        ),
    ]);
    let result = execute(&dir, &api, &["--exclude", "x/ignore"]).await;
    assert_eq!(result.summary.total_skips(), 2);
    assert_eq!(result.summary.total_failed(), 2);
    assert_eq!(fs::read_to_string(path).unwrap(), source);
}

#[test]
fn moving_aliases_do_not_bypass_the_specific_release_date() {
    let tags = ActionTags::new(
        ["v4", "v4.3", "v4.3.1", "v4.4", "v5", "v4.5.0-rc.1"]
            .into_iter()
            .map(|tag| (tag.to_string(), SHA.to_string()))
            .collect(),
    );
    assert_eq!(
        tags.candidates
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        ["v5", "v4.4", "v4.3.1"]
    );
}

fn shared_sha_api() -> String {
    serve_routes(vec![(
        "/repos/o/r/tags?per_page=100",
        JSON,
        r#"[
            {"name":"v4.1.0","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}},
            {"name":"v4.1.1","commit":{"sha":"cccccccccccccccccccccccccccccccccccccccc"}},
            {"name":"v4.2.0","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}},
            {"name":"v4.2.1","commit":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},
            {"name":"v5.0.0","commit":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}
        ]"#,
    )])
}

#[tokio::test]
async fn patch_uses_the_matching_version_comment_for_a_sha_with_multiple_minors() {
    let source = format!(
        "jobs:\n  test:\n    steps:\n      - uses: o/r@{SHA} # v4.1.0\n      - uses: o/r@{SHA} # v4.2.0\n"
    );
    let (dir, path) = project(&source);
    let api = shared_sha_api();
    let result = execute(&dir, &api, &["--max-change", "patch", "--no-age"]).await;
    assert_eq!(result.summary.total_updates(), 2);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        format!(
            "jobs:\n  test:\n    steps:\n      - uses: o/r@cccccccccccccccccccccccccccccccccccccccc # v4.1.1\n      - uses: o/r@{OLD} # v4.2.1\n"
        )
    );
}

#[tokio::test]
async fn patch_skips_ambiguous_minors_and_still_rejects_conflicting_majors() {
    let source = format!(
        "jobs:\n  test:\n    steps:\n      - uses: o/r@{SHA}\n      - uses: o/r@{SHA} # v4.1\n      - uses: o/r@{SHA} # v4.1.1\n      - uses: o/r@{OLD} # v5.0.0\n"
    );
    let (dir, path) = project(&source);
    let api = shared_sha_api();
    let result = execute(&dir, &api, &["--max-change", "patch", "--no-age"]).await;
    assert_eq!(result.summary.total_skips(), 4);
    let actions = &result.summary.github_actions.unwrap()[0].actions;
    for action in &actions[..3] {
        assert!(
            matches!(&action.outcome, ReferenceOutcome::Skipped { reason } if reason.contains("ambiguous minor"))
        );
    }
    assert!(
        matches!(&actions[3].outcome, ReferenceOutcome::Skipped { reason } if reason.contains("ambiguous major"))
    );
    assert_eq!(fs::read_to_string(path).unwrap(), source);
}

#[tokio::test]
async fn patch_uses_the_full_tag_at_the_floating_refs_commit() {
    let source = "jobs:\n  test:\n    steps:\n      - uses: o/r@v4\n      - uses: o/r@4.3\n";
    let (dir, path) = project(source);
    let api = serve_routes(vec![(
        "/repos/o/r/tags?per_page=100",
        JSON,
        r#"[
            {"name":"v4","commit":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},
            {"name":"4.3","commit":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},
            {"name":"v4.0.0","commit":{"sha":"cccccccccccccccccccccccccccccccccccccccc"}},
            {"name":"v4.3.1","commit":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},
            {"name":"v4.3.2","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}},
            {"name":"v4.4.0","commit":{"sha":"dddddddddddddddddddddddddddddddddddddddd"}}
        ]"#,
    )]);
    let result = execute(&dir, &api, &["--max-change", "patch", "--no-age"]).await;
    assert_eq!(result.summary.total_updates(), 2);
    let expected = format!("o/r@{SHA} # v4.3.2");
    assert_eq!(
        fs::read_to_string(path).unwrap().matches(&expected).count(),
        2
    );
}

#[tokio::test]
async fn patch_pins_each_floating_tag_to_its_commit_when_full_tags_disagree() {
    let source = "jobs:\n  test:\n    steps:\n      - uses: o/r@v4\n      - uses: o/r@v4.3\n";
    let (dir, path) = project(source);
    let api = serve_routes(vec![(
        "/repos/o/r/tags?per_page=100",
        JSON,
        r#"[
            {"name":"v4","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}},
            {"name":"v4.3","commit":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},
            {"name":"v4.3.1","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}},
            {"name":"4.3.1","commit":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}
        ]"#,
    )]);
    let result = execute(&dir, &api, &["--max-change", "patch", "--no-age"]).await;
    assert_eq!(result.summary.total_updates(), 2);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        format!(
            "jobs:\n  test:\n    steps:\n      - uses: o/r@{SHA} # v4.3.1\n      - uses: o/r@{OLD} # 4.3.1\n"
        )
    );
}

#[tokio::test]
async fn global_patch_skips_floating_refs_without_a_unique_matching_version() {
    let source = "jobs:\n  test:\n    steps:\n      - uses: o/r@v4\n      - uses: o/r@4\n      - uses: o/r@v4.0\n      - uses: o/r@v5\n";
    let (dir, path) = project(source);
    // v4 は同じコミットに 2 版、4 はタグなし、v4.0 は別のマイナー、v5 は短いタグだけ。
    let api = serve_routes(vec![(
        "/repos/o/r/tags?per_page=100",
        JSON,
        r#"[
            {"name":"v4","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}},
            {"name":"v4.0","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}},
            {"name":"v4.0.0","commit":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},
            {"name":"v4.3.1","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}},
            {"name":"v4.4.0","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}},
            {"name":"v5","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}
        ]"#,
    )]);
    let mut args = CliArgs::parse_from(["depup", "--github-actions", "--no-age"]);
    args.path = dir.path().to_owned();
    let result = run(
        &args,
        &UpdateFilter::new().with_max_change(ChangeLevel::Patch),
        Utc::now(),
        &GitHubTagsAdapter::for_test(api.clone()),
        DockerHub::for_test(&crate::registry::HttpClient::default(), &api),
    )
    .await;
    assert_eq!(result.summary.total_skips(), 4);
    for action in &result.summary.github_actions.unwrap()[0].actions {
        assert!(
            matches!(&action.outcome, ReferenceOutcome::Skipped { reason } if reason.contains("floating tag"))
        );
    }
    assert_eq!(fs::read_to_string(path).unwrap(), source);
}

#[tokio::test]
async fn patch_does_not_downgrade_a_floating_ref_when_its_release_is_too_recent() {
    let source = "jobs:\n  test:\n    steps:\n      - uses: o/r@v4\n";
    let (dir, path) = project(source);
    let api = serve_routes(vec![
        (
            "/repos/o/r/tags?per_page=100",
            JSON,
            r#"[
                {"name":"v4","commit":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},
                {"name":"v4.0.1","commit":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},
                {"name":"v4.0.0","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}
            ]"#,
        ),
        ("/repos/o/r/releases/tags/v4.0.1", JSON, TOO_NEW),
        ("/repos/o/r/releases/tags/v4.0.0", JSON, AT_LIMIT),
        (COMMIT_PATH, JSON, COMMIT),
    ]);
    let result = execute(&dir, &api, &["--max-change", "patch", "--age", "1w"]).await;
    assert_eq!(result.summary.total_skips(), 1);
    assert_eq!(fs::read_to_string(path).unwrap(), source);
}

#[tokio::test]
async fn global_major_does_not_opt_in_and_patch_limits_minor_updates() {
    let source = "jobs:\n  test:\n    steps:\n      - uses: o/r@v4.9.0\n";
    let (dir, path) = project(source);
    let api = serve_routes(vec![("/repos/o/r/tags?per_page=100", JSON, TAGS)]);
    let github = GitHubTagsAdapter::for_test(api.clone());
    let mut args = CliArgs::parse_from(["depup", "--github-actions", "--no-age"]);
    args.path = dir.path().to_owned();
    let filter = UpdateFilter::new().with_max_change(ChangeLevel::Major);
    let client = crate::registry::HttpClient::default();
    let result = run(
        &args,
        &filter,
        Utc::now(),
        &github,
        DockerHub::for_test(&client, &api),
    )
    .await;
    assert_eq!(result.summary.total_updates(), 1);
    assert!(fs::read_to_string(&path).unwrap().contains("# v4.11.0"));
    fs::write(&path, source).unwrap();
    let patch = execute(&dir, &api, &["--max-change", "patch", "--no-age"]).await;
    assert_eq!(patch.summary.total_updates(), 1);
    assert!(fs::read_to_string(path).unwrap().contains("# v4.9.0"));
}

#[cfg(unix)]
#[test]
fn refuses_workflows_and_action_definitions_that_are_links() {
    let (dir, path) = project("jobs: {}\n");
    std::os::unix::fs::symlink(&path, path.with_file_name("link.yml")).unwrap();
    assert!(targets::targets(dir.path(), Limits::DEFAULT).is_err());

    for definition in ["action.yaml", ".github/actions/setup/action.yml"] {
        let dir = tempfile::tempdir().unwrap();
        let real = write(&dir, "real.yml", "runs: {}\n");
        let link = dir.path().join(definition);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        // 定義の名前でないリンクは対象外なので、列挙を止めない
        std::os::unix::fs::symlink(&real, link.with_file_name("notes.yml")).unwrap();
        assert!(found(dir.path()).is_empty());
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let error = targets::targets(dir.path(), Limits::DEFAULT).unwrap_err();
        assert!(error.to_string().contains("regular file"), "{error:#}");
    }
}

#[test]
fn parallel_steps_are_scanned_only_in_workflows() {
    let source = r#"jobs:
  build:
    steps:
      - uses: o/r@v1
      - parallel:
          - uses: o/r@v2
          - parallel:
              - name: setup
                uses: o/r@v3
                with:
                  uses: o/r@v4
      - uses: o/r@v5
        with:
          parallel:
            - uses: o/r@v6
runs:
  using: composite
  steps:
    - parallel:
        - uses: o/r@v7
"#;
    let scan = sites::scan(source, Kind::Workflow).unwrap();
    let references: Vec<_> = scan
        .sites
        .iter()
        .map(|item| match item {
            Reference::Uses(site) => (site.line, site.reference),
            Reference::Image(_) | Reference::UnsupportedUses(_) => panic!("unexpected reference"),
        })
        .collect();
    assert_eq!(references, [(4, "v1"), (6, "v2"), (9, "v3"), (12, "v5")]);
    assert!(sites::scan(source, Kind::Action).unwrap().sites.is_empty());
}

#[test]
fn finds_action_definitions_in_the_fixed_locations_only() {
    let dir = tempfile::tempdir().unwrap();
    // .github が無くても、ルートの定義は対象になる
    write(&dir, "action.yaml", "");
    assert_eq!(found(dir.path()), ["Action action.yaml"]);

    write(&dir, ".github/actions/a/action.yml", "");
    write(&dir, ".github/actions/b/c/action.yaml", "");
    write(&dir, ".github/actions/b/c/notes.yml", "");
    write(&dir, ".github/actions/b/setup.yml", "");
    write(&dir, ".github/workflows/ci.yaml", "");
    // ワークフローは直下だけ。決まった場所の外にある定義は、参照されていても対象にしない
    write(&dir, ".github/workflows/nested/deep.yml", "");
    write(&dir, "tools/setup/action.yml", "");
    assert_eq!(
        found(dir.path()),
        [
            "Action .github/actions/a/action.yml",
            "Action .github/actions/b/c/action.yaml",
            "Workflow .github/workflows/ci.yaml",
            "Action action.yaml",
        ]
    );
}

#[test]
fn skips_dependency_trees_and_nested_git_work_trees() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir, ".github/actions/js/action.yml", "");
    write(&dir, ".github/actions/js/node_modules/pkg/action.yml", "");
    write(&dir, ".github/actions/php/vendor/pkg/action.yml", "");
    // サブモジュール (.git がファイル) と別の clone (.git がディレクトリ) は、定義ごと外す
    write(&dir, ".github/actions/module/.git", "gitdir: ../x\n");
    write(&dir, ".github/actions/module/action.yml", "");
    write(&dir, ".github/actions/module/inner/action.yml", "");
    write(
        &dir,
        ".github/actions/clone/.git/HEAD",
        "ref: refs/heads/main\n",
    );
    write(&dir, ".github/actions/clone/action.yaml", "");
    assert_eq!(found(dir.path()), ["Action .github/actions/js/action.yml"]);
}

#[test]
fn refuses_linked_action_directories_but_not_linked_dependency_trees() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir, "shared/tool/action.yml", "");
    write(&dir, ".github/actions/local/action.yml", "");
    let shared = dir.path().join("shared");
    let actions = dir.path().join(".github/actions");
    // 依存の置き場は、リンクでも名前で外す
    link_dir(&shared, &actions.join("local/node_modules"));
    assert_eq!(
        found(dir.path()),
        ["Action .github/actions/local/action.yml"]
    );
    // リンクの先の定義を見落としたまま成功にしない
    link_dir(&shared, &actions.join("shared"));
    let error = targets::targets(dir.path(), Limits::DEFAULT).unwrap_err();
    assert!(error.to_string().contains("not a link"), "{error:#}");

    let dir = tempfile::tempdir().unwrap();
    write(&dir, "shared/tool/action.yml", "");
    fs::create_dir_all(dir.path().join(".github")).unwrap();
    link_dir(
        &dir.path().join("shared"),
        &dir.path().join(".github/actions"),
    );
    let error = targets::targets(dir.path(), Limits::DEFAULT).unwrap_err();
    assert!(error.to_string().contains("not a link"), "{error:#}");
}

#[test]
fn stops_at_the_depth_and_entry_limits() {
    let dir = tempfile::tempdir().unwrap();
    // .github/actions が深さ 0。走査する項目は a・b・action.yml の 3 つ
    write(&dir, ".github/actions/a/b/action.yml", "");
    let within = |depth, entries| targets::targets(dir.path(), Limits { depth, entries });
    assert_eq!(within(2, 3).unwrap().len(), 1);
    let error = within(1, 3).unwrap_err();
    assert!(error.to_string().contains("deep"), "{error:#}");
    let error = within(2, 2).unwrap_err();
    assert!(error.to_string().contains("entries"), "{error:#}");
}

#[test]
fn job_and_service_ids_can_share_names_with_workflow_keys() {
    let source = r#"jobs:
  uses:
    uses: o/r/.github/workflows/build.yml@v1
  steps:
    services:
      image:
        image: postgres:16
        env:
          image: ignored:1
    steps:
      - uses: o/r@v2
        with:
          uses: o/r@v3
"#;
    let scan = sites::scan(source, Kind::Workflow).unwrap();
    let [
        Reference::Uses(job),
        Reference::Image(service),
        Reference::Uses(step),
    ] = scan.sites.as_slice()
    else {
        panic!("想定外の参照: {:?}", scan.sites);
    };
    assert_eq!(job.reference, "v1");
    assert_eq!(service.scalar.unwrap().0, "postgres:16");
    assert_eq!(step.reference, "v2");
}

#[test]
fn flow_anchors_and_service_shorthand() {
    let source = "jobs:\n  a:\n    services:\n      redis: redis:7\n    steps:\n      - {uses: 'o/r@v4', with: {a: 1}}\n      - uses: &ref o/r@v4\n      - uses: *ref\n";
    let scan = sites::scan(source, Kind::Workflow).unwrap();
    let [
        Reference::Image(image),
        Reference::Uses(site),
        Reference::UnsupportedUses(_),
        Reference::UnsupportedUses(_),
    ] = scan.sites.as_slice()
    else {
        panic!("{scan:?}")
    };
    assert_eq!(image.scalar.unwrap().0, "redis:7");
    let (range, edit) = site.edit(SHA, "v4.11.0");
    let mut written = source.to_owned();
    written.replace_range(range, &edit);
    assert!(written.contains(&format!("'o/r@{SHA}', with: {{a: 1}}")));
    sites::scan(&written, Kind::Workflow).unwrap();
}

#[test]
fn numbered_notes_do_not_supply_a_version_or_lose_their_first_word() {
    let source = format!("jobs:\n  a:\n    steps:\n      - uses: o/r@{OLD} # 3 attempts\n");
    let scan = sites::scan(&source, Kind::Workflow).unwrap();
    let Reference::Uses(site) = &scan.sites[0] else {
        panic!()
    };
    assert!(site.annotation.is_none());
    let (range, edit) = site.edit(SHA, "v4.11.0");
    let mut written = source.clone();
    written.replace_range(range, &edit);
    assert!(written.ends_with("# v4.11.0 # 3 attempts\n"));
}

#[test]
fn action_definitions_yield_only_composite_steps() {
    let source = r#"name: x
inputs:
  uses:
    default: o/r@v1
jobs:
  test:
    steps:
      - uses: o/r@v2
runs:
  steps:
    - uses: o/r@v3
      with:
        uses: o/r@v4
    - run: |
        uses: o/r@v5
    - uses: ./local
    - uses: docker://image@v6
  using: 'COMPOSITE'
"#;
    let references = |kind| -> Vec<&str> {
        let scan = sites::scan(source, kind).unwrap();
        assert!(scan.skip.is_none());
        scan.sites
            .into_iter()
            .map(|item| {
                let Reference::Uses(site) = item else {
                    panic!("unexpected image")
                };
                site.reference
            })
            .collect()
    };
    // using は steps の後ろでも、引用符と大文字を含んでもよい
    assert_eq!(references(Kind::Action), ["v3"]);
    // ワークフローとして読むと jobs だけを見る (種類ごとに文法を分ける)
    assert_eq!(references(Kind::Workflow), ["v2"]);

    for runs in [
        "using: node20\n  steps:",
        "using: docker\n  steps:",
        "steps:",
    ] {
        let source = format!("runs:\n  {runs}\n    - uses: o/r@v4\n");
        let scan = sites::scan(&source, Kind::Action).unwrap();
        assert_eq!(scan.sites.len(), 1, "{source}");
        assert_eq!(scan.skip, Some(NOT_COMPOSITE), "{source}");
    }
    // steps を持たない JavaScript・Docker のアクションは、報告する参照が無い
    let scan = sites::scan("runs:\n  using: node20\n  main: index.js\n", Kind::Action).unwrap();
    assert!(scan.sites.is_empty() && scan.skip.is_none());
}

#[tokio::test]
async fn pins_action_definitions_with_the_tags_fetched_for_workflows() {
    let (dir, workflow) = project(
        "jobs:\n  build:\n    steps:\n      - uses: o/r@v4\n      - uses: ./.github/actions/setup\n",
    );
    let root = write(
        &dir,
        "action.yml",
        "name: root\nruns:\n  using: composite\n  steps:\n    - uses: o/r@v4\n",
    );
    // BOM・CRLF・既存のコメント・with の値・スクリプトの文字列は保つ
    let setup_source = "\u{feff}name: 準備\r\nruns:\r\n  steps:\r\n    - uses: 'o/r/sub@v4'  # 維持\r\n      with:\r\n        uses: o/r@v4\r\n    - shell: bash\r\n      run: |\r\n        uses: o/r@v4\r\n  using: \"Composite\"\r\n";
    let setup = write(&dir, ".github/actions/setup/action.yml", setup_source);
    let nested = write(
        &dir,
        ".github/actions/group/tool/action.yaml",
        "runs:\n  using: composite\n  steps:\n    - uses: o/r@v4\n",
    );
    // 応答は 1 回ずつしか返さない。タグの一覧と age の確認を 4 つのファイルで共有する
    let (api, server) = serve_responses(vec![
        ("GET /repos/o/r/tags?per_page=100 ", JSON, TAGS),
        ("GET /repos/o/r/releases/tags/v4.11.0 ", JSON, TOO_NEW),
        ("GET /repos/o/r/releases/tags/v4.10.0 ", JSON, AT_LIMIT),
        (
            "GET /repos/o/r/git/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa ",
            JSON,
            COMMIT,
        ),
    ]);
    let result = execute(&dir, &api, &[]).await;
    server.join().unwrap();
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.summary.total_updates(), 4);
    assert_eq!(result.summary.files_modified(), 4);
    let pinned = format!("o/r@{SHA} # v4.10.0\n");
    assert_eq!(
        fs::read_to_string(&workflow).unwrap(),
        format!(
            "jobs:\n  build:\n    steps:\n      - uses: {pinned}      - uses: ./.github/actions/setup\n"
        )
    );
    assert!(fs::read_to_string(&root).unwrap().ends_with(&pinned));
    assert!(fs::read_to_string(&nested).unwrap().ends_with(&pinned));
    let expected = setup_source.replace("'o/r/sub@v4'", &format!("'o/r/sub@{SHA}' # v4.10.0"));
    assert_eq!(fs::read_to_string(&setup).unwrap(), expected);
    // 結果はパスの順に並び、アクション定義もワークフローと同じ形で行番号を持つ
    let listed: Vec<_> = result
        .summary
        .github_actions
        .iter()
        .flatten()
        .map(|file| (relative(dir.path(), &file.path), file.actions[0].line))
        .collect();
    assert_eq!(
        listed,
        [
            (".github/actions/group/tool/action.yaml".to_string(), 4),
            (".github/actions/setup/action.yml".to_string(), 4),
            (".github/workflows/test.yml".to_string(), 4),
            ("action.yml".to_string(), 5),
        ]
    );

    let api = serve_routes(vec![
        ("/repos/o/r/tags?per_page=100", JSON, TAGS),
        ("/repos/o/r/releases/tags/v4.11.0", JSON, TOO_NEW),
    ]);
    let again = execute(&dir, &api, &[]).await;
    assert_eq!(again.summary.total_skips(), 4);
    assert!(!again.summary.has_changes());
    assert_eq!(fs::read_to_string(&setup).unwrap(), expected);
}

#[tokio::test]
async fn reports_steps_of_non_composite_definitions_without_resolving_them() {
    let dir = tempfile::tempdir().unwrap();
    let source = "runs:\n  using: node20\n  steps:\n    - uses: o/r@v4\n";
    let path = write(&dir, ".github/actions/broken/action.yml", source);
    // 応答を 1 つも用意しない。版を調べに行くと failed になる
    let api = serve_routes(vec![]);
    let result = execute(&dir, &api, &[]).await;
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let action = &result.summary.github_actions.as_ref().unwrap()[0].actions[0];
    assert_eq!(
        action.outcome,
        ReferenceOutcome::Skipped {
            reason: NOT_COMPOSITE.into()
        }
    );
    assert_eq!(fs::read_to_string(path).unwrap(), source);
}

#[tokio::test]
async fn ambiguous_definitions_stop_the_run_before_any_write() {
    let source = "jobs:\n  build:\n    steps:\n      - uses: o/r@v4\n";
    for directory in ["", ".github/actions/setup/"] {
        let (dir, workflow) = project(source);
        write(&dir, &format!("{directory}action.yml"), "runs: {}\n");
        write(&dir, &format!("{directory}action.yaml"), "runs: {}\n");
        let api = serve_routes(vec![]);
        let result = execute(&dir, &api, &[]).await;
        let error = result.errors[0].to_string();
        assert!(error.contains("define the same action"), "{error}");
        // 列挙に失敗したら、正常なワークフローにも触れない
        assert!(result.summary.github_actions.unwrap().is_empty());
        assert_eq!(fs::read_to_string(&workflow).unwrap(), source);
    }
}

#[tokio::test]
async fn local_references_are_not_followed_but_their_directory_can_be_named() {
    let (dir, _) = project("jobs:\n  build:\n    steps:\n      - uses: ./tools/setup\n");
    let source = "runs:\n  using: composite\n  steps:\n    - uses: o/r@v4\n";
    let action = write(&dir, "tools/setup/action.yml", source);
    let api = serve_routes(vec![
        ("/repos/o/r/tags?per_page=100", JSON, TAGS),
        ("/repos/o/r/releases/tags/v4.11.0", JSON, TOO_NEW),
        ("/repos/o/r/releases/tags/v4.10.0", JSON, AT_LIMIT),
        (COMMIT_PATH, JSON, COMMIT),
    ]);
    let root = execute(&dir, &api, &[]).await;
    assert!(root.errors.is_empty(), "{:?}", root.errors);
    assert_eq!(root.summary.total_dependencies(), 0);
    assert_eq!(fs::read_to_string(&action).unwrap(), source);

    // 定義のあるディレクトリを対象に指定すれば、ルート直下の定義として処理する。絞り込みも同じように効く
    let directory = action.parent().unwrap();
    let excluded = execute_at(directory, &api, &["--exclude", "o/r"]).await;
    assert_eq!(excluded.summary.total_dependencies(), 0);
    assert_eq!(fs::read_to_string(&action).unwrap(), source);
    let named = execute_at(directory, &api, &["--only", "o/r"]).await;
    assert_eq!(named.summary.total_updates(), 1);
    assert!(
        fs::read_to_string(&action)
            .unwrap()
            .ends_with(&format!("o/r@{SHA} # v4.10.0\n"))
    );
}

#[test]
fn skips_local_docker_dynamic_and_non_workflow_values() {
    let source = r#"env:
  uses: o/r@v1
jobs:
  test:
    steps:
      - uses: ./some/action@v4
      - uses: docker://some/image@v1
      - uses: o/r@main
      - uses: o/r@v1.0.0-beta
      - uses: o/r@${{ matrix.ref }}
      - uses: ../r@v4
      - uses: o/r?foo@v4
      # - uses: o/r@v4
      - run: |
          - uses: o/r@v4
      - { uses: "o/r@v4" }
"#;
    let sites = sites::scan(source, Kind::Workflow).unwrap().sites;
    assert_eq!(sites.len(), 1);
    let Reference::Uses(site) = &sites[0] else {
        panic!("unexpected image")
    };
    let (range, edit) = site.edit(SHA, "v4.2.2");
    let mut output = source.to_owned();
    output.replace_range(range, &edit);
    assert!(output.ends_with(&format!("\"o/r@{SHA}\" }} # v4.2.2\n")));
    assert!(sites::scan("jobs: [", Kind::Workflow).is_err());
}

#[tokio::test]
async fn only_the_configured_full_tag_bypasses_age_and_reports_why() {
    let (dir, path) = project("jobs:\n  build:\n    steps:\n      - uses: o/r@v4\n");
    let (api, server) = serve_responses(vec![
        ("GET /repos/o/r/tags?per_page=100 ", JSON, TAGS),
        ("GET /repos/o/r/releases/tags/v4.11.0 ", JSON, TOO_NEW),
        ("GET /repos/o/r/releases/tags/v4.10.0 ", JSON, TOO_NEW),
    ]);
    let mut args = CliArgs::parse_from(["depup", "--github-actions"]);
    args.path = dir.path().into();
    let config =
        toml::from_str("[age_exempt.github-actions]\npackages=[{name='O/R',version='v4.10.0'}]")
            .unwrap();
    let runner = Orchestrator::new(args.clone())
        .unwrap()
        .with_global_config(Some(config));
    let (filter, _) = runner.build_filter_for(&args.path);
    let result = run(
        &args,
        &filter,
        "2026-01-08T00:00:00Z".parse().unwrap(),
        &GitHubTagsAdapter::for_test(api.clone()),
        DockerHub::for_test(&runner.client, &api),
    )
    .await;
    server.join().unwrap();
    assert!(
        fs::read_to_string(path)
            .unwrap()
            .contains(&format!("o/r@{SHA} # v4.10.0"))
    );
    let action = &result.summary.github_actions.as_ref().unwrap()[0].actions[0];
    assert_eq!(
        action.age_exemption.as_ref().unwrap().identity,
        "github-actions:o/r"
    );
}

#[tokio::test]
async fn verified_owner_applies_to_all_actions_in_that_repository() {
    let (dir, _) = project("jobs:\n  build:\n    steps:\n      - uses: o/r@v4\n");
    let (api, server) = serve_responses(vec![
        (
            "GET /repos/o/r ",
            JSON,
            r#"{"full_name":"o/r","owner":{"login":"O"}}"#,
        ),
        ("GET /repos/o/r/tags?per_page=100 ", JSON, TAGS),
        ("GET /repos/o/r/releases/tags/v4.11.0 ", JSON, TOO_NEW),
    ]);
    let mut args = CliArgs::parse_from(["depup", "--github-actions"]);
    args.path = dir.path().into();
    let config = toml::from_str("[age_exempt.github-actions]\nowners=['o']").unwrap();
    let runner = Orchestrator::new(args.clone())
        .unwrap()
        .with_global_config(Some(config));
    let (filter, _) = runner.build_filter_for(&args.path);
    let result = run(
        &args,
        &filter,
        "2026-01-08T00:00:00Z".parse().unwrap(),
        &GitHubTagsAdapter::for_test(api.clone()),
        DockerHub::for_test(&runner.client, &api),
    )
    .await;
    server.join().unwrap();
    let action = &result.summary.github_actions.as_ref().unwrap()[0].actions[0];
    assert_eq!(
        action.age_exemption.as_ref().unwrap().identity,
        "github-actions:o"
    );
}
