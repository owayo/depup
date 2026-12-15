use super::*;
use crate::orchestrator::Orchestrator;
use crate::output::{OutputConfig, create_formatter};
use crate::test_support::http::{serve_responses, serve_routes};
use clap::Parser;
use std::fs;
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
    let workflows = dir.path().join(".github/workflows");
    fs::create_dir_all(&workflows).unwrap();
    let path = workflows.join("test.yml");
    fs::write(&path, source).unwrap();
    (dir, path)
}

async fn execute(dir: &TempDir, api: &str, options: &[&str]) -> OrchestratorResult {
    let mut args = CliArgs::parse_from(
        ["depup", "--github-actions"]
            .into_iter()
            .chain(options.iter().copied()),
    );
    args.path = dir.path().to_owned();
    let runner = Orchestrator::new(args.clone()).unwrap();
    let (filter, _) = runner.build_filter_for(&args.path);
    run(
        &args,
        &filter,
        "2026-01-08T00:00:00Z".parse().unwrap(),
        &GitHubTagsAdapter::for_test(api.to_owned()),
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
async fn resolves_an_annotated_major_only_tag_to_its_commit() {
    let (dir, path) = project("jobs:\n  test:\n    steps:\n      - uses: o/r@v2\n");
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
    let tags = Tag::candidates(
        ["v4", "v4.3", "v4.3.1", "v4.4", "v5", "v4.5.0-rc.1"]
            .into_iter()
            .map(|tag| (tag.to_string(), SHA.to_string()))
            .collect(),
    );
    assert_eq!(
        tags.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["v5", "v4.4", "v4.3.1"]
    );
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
    let result = run(&args, &filter, Utc::now(), &github).await;
    assert_eq!(result.summary.total_updates(), 1);
    assert!(fs::read_to_string(&path).unwrap().contains("# v4.11.0"));
    fs::write(&path, source).unwrap();
    let patch = execute(&dir, &api, &["--max-change", "patch", "--no-age"]).await;
    assert_eq!(patch.summary.total_updates(), 1);
    assert!(fs::read_to_string(path).unwrap().contains("# v4.9.0"));
}

#[cfg(unix)]
#[test]
fn refuses_workflows_that_are_links() {
    let (dir, path) = project("jobs: {}\n");
    std::os::unix::fs::symlink(&path, path.with_file_name("link.yml")).unwrap();
    assert!(workflows(dir.path()).is_err());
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
    let sites = workflow::sites(source).unwrap();
    assert_eq!(sites.len(), 1);
    let (range, edit) = sites[0].edit(SHA, "v4.2.2");
    let mut output = source.to_owned();
    output.replace_range(range, &edit);
    assert!(output.ends_with(&format!("\"o/r@{SHA}\" }} # v4.2.2\n")));
    assert!(workflow::sites("jobs: [").is_err());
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
        &GitHubTagsAdapter::for_test(api),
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
        &GitHubTagsAdapter::for_test(api),
    )
    .await;
    server.join().unwrap();
    let action = &result.summary.github_actions.as_ref().unwrap()[0].actions[0];
    assert_eq!(
        action.age_exemption.as_ref().unwrap().identity,
        "github-actions:o"
    );
}
