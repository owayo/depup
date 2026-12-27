use super::*;
use serde_json::json;
use std::sync::Mutex;

#[derive(Default)]
struct FakeDates {
    dates: HashMap<String, PublicationDates>,
    requests: Mutex<Vec<String>>,
}

#[async_trait]
impl PublicationProvider for FakeDates {
    async fn fetch_dates(&self, package: &str, _: &[String]) -> Result<PublicationDates, String> {
        self.requests.lock().unwrap().push(package.into());
        self.dates
            .get(package)
            .cloned()
            .ok_or_else(|| "registry unavailable".into())
    }
}

fn policy() -> AgePolicy {
    AgePolicy {
        min_age: Some(Duration::from_secs(14 * 86400)),
        evaluated_at: "2026-10-05T00:00:00Z".parse().unwrap(),
        exemptions: Default::default(),
    }
}

fn dates(entries: &[(&str, &str)]) -> PublicationDates {
    entries
        .iter()
        .map(|(version, date)| (version.to_string(), date.parse().unwrap()))
        .collect()
}

fn package(name: &str, version: &str) -> Value {
    let basename = name.rsplit('/').next().unwrap();
    json!({
        "from": name,
        "version": version,
        "resolved": format!("https://registry.npmjs.org/{name}/-/{basename}-{version}.tgz")
    })
}

async fn check(snapshot: LockSnapshot, provider: &impl PublicationProvider) -> NodeLockAuditResult {
    audit_snapshot(
        &Default::default(),
        snapshot,
        policy().cutoff().unwrap(),
        provider,
        Instant::now() + Duration::from_secs(1),
        None,
    )
    .await
}

/// #385: 実際の候補取得 → pnpm の既存 lock → 最終 lock と同じ順に照合する。
/// 応答を使い切るとサーバーが終了するので、余分な GET もテストを失敗させる。
#[tokio::test]
async fn npm_lock_publication_requests() {
    use crate::registry::RegistryAdapter;
    use crate::test_support::http::serve_responses;

    const OLD: &str = r#"{"name":"pkg","dist-tags":{"latest":"1.0.0"},"versions":{"1.0.0":{}},"time":{"1.0.0":"2026-09-01T00:00:00Z"}}"#;
    const HISTORY: &str = r#"{"name":"pkg","dist-tags":{},"versions":{"1.0.0":{}},"time":{"1.0.0":"2026-09-01T00:00:00Z","1.1.0":"2026-09-02T00:00:00Z"}}"#;
    const BOTH: &str = r#"{"name":"pkg","dist-tags":{"latest":"1.0.0"},"versions":{"1.0.0":{},"1.1.0":{"deprecated":"old"}},"time":{"1.0.0":"2026-09-01T00:00:00Z","1.1.0":"2026-10-01T00:00:00Z"}}"#;
    const UNDATED: &str = r#"{"name":"pkg","dist-tags":{},"versions":{"1.0.0":{},"1.1.0":{}},"time":{"1.0.0":"2026-09-01T00:00:00Z","1.1.0":"invalid"}}"#;
    let snapshot = |version| {
        parse_pnpm_snapshot(&json!([{"dependencies": {"pkg": package("pkg", version)}}])).unwrap()
    };
    for (case, direct, after, bodies) in [
        ("unchanged", true, "1.0.0", vec![BOTH]),
        ("changed", true, "1.1.0", vec![BOTH]),
        ("transitive", false, "1.1.0", vec![BOTH]),
        ("missing-version", true, "1.1.0", vec![OLD, BOTH]),
        ("time-only", true, "1.1.0", vec![HISTORY, BOTH]),
        ("missing-date", true, "1.1.0", vec![UNDATED, BOTH]),
        ("still-undated", true, "1.1.0", vec![UNDATED, UNDATED]),
    ] {
        let (url, server) = serve_responses(
            bodies
                .iter()
                .map(|&body| ("GET /pkg ", "200 OK\r\n", body))
                .collect(),
        );
        let adapter = NpmAdapter::for_test_registry(url);
        let started = std::time::Instant::now();
        if direct {
            let versions = adapter.clone().fetch_versions("pkg").await.unwrap();
            if bodies[0] == UNDATED {
                assert_eq!(versions.len(), 2);
                assert_eq!(versions[1].released_at, None);
            } else {
                assert_eq!(versions.len(), 1);
            }
        }
        let before = check(snapshot("1.0.0"), &adapter.clone()).await;
        assert!(!before.has_failures(), "{case}: {before:?}");
        let result = check(snapshot(after), &adapter).await;
        let elapsed = started.elapsed();
        if case == "still-undated" {
            assert_eq!(result.checked, 0);
            assert_eq!(result.unverified[0].reason, "release date unavailable");
        } else {
            assert_eq!(result.checked, 1, "{case}: {result:?}");
            assert_eq!(result.violations.len(), usize::from(after == "1.1.0"));
        }
        server.join().unwrap();
        let bytes = bodies.iter().map(|body| body.len()).sum::<usize>();
        eprintln!(
            "{case}: {} GET, {bytes} body bytes, {elapsed:?}",
            bodies.len()
        );
    }
}

#[tokio::test]
async fn npm_lock_publication_owners_are_checked_for_each_audit() {
    use crate::registry::RegistryAdapter;
    use crate::test_support::http::serve_responses;

    const FIRST: &str = r#"{"name":"pkg","maintainers":[{"name":"alice"}],"dist-tags":{},"versions":{"1.0.0":{}},"time":{"1.0.0":"2026-10-01T00:00:00Z"}}"#;
    const REDIRECTED: &str = r#"{"name":"pkg","maintainers":[{"name":"alice"}],"versions":{"1.1.0":{}},"time":{"1.1.0":"2026-10-01T00:00:00Z"}}"#;
    const SECOND: &str = r#"{"name":"pkg","maintainers":[{"name":"bob"}],"versions":{"1.1.0":{}},"time":{"1.1.0":"2026-10-01T00:00:00Z"}}"#;
    let (url, server) = serve_responses(vec![
        ("GET /pkg ", "200 OK\r\n", FIRST),
        ("GET /pkg ", "302 Found\r\nLocation: /other\r\n", ""),
        ("GET /other ", "200 OK\r\n", REDIRECTED),
        ("GET /pkg ", "200 OK\r\n", SECOND),
    ]);
    let adapter = NpmAdapter::for_test_registry(url);
    let config: crate::global_config::GlobalConfig =
        toml::from_str("[age_exempt.npm]\nowners=['alice']").unwrap();
    adapter
        .clone()
        .with_owners(&config.age_exempt)
        .fetch_versions("pkg")
        .await
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("package.json"), "{}").unwrap();
    for (version, allowed, exempt) in [
        ("1.0.0", "alice", true),
        ("1.0.0", "bob", false),
        // 新しい版を取得し直す。リダイレクト先の alice を信用・保存しない。
        ("1.1.0", "alice", false),
        ("1.1.0", "alice", false),
        ("1.1.0", "bob", true),
    ] {
        let mut policy = policy();
        policy.exemptions = config.age_exempt.clone();
        policy.exemptions.owners.insert(
            crate::update::Source::Npm,
            BTreeSet::from([allowed.to_owned()]),
        );
        let lock = json!({"lockfileVersion": 3, "packages": {
            "": {}, "node_modules/pkg": package("pkg", version)
        }});
        std::fs::write(root.join("package-lock.json"), lock.to_string()).unwrap();
        let result = audit_node_lock_with_npm(
            root,
            "npm",
            Path::new("pnpm"),
            &policy,
            None,
            Some(&adapter),
        )
        .await;
        assert_eq!(result.checked, 1, "{result:?}");
        assert_eq!(result.exemptions.len(), usize::from(exempt), "{result:?}");
        assert_eq!(result.violations.len(), usize::from(!exempt), "{result:?}");
    }
    server.join().unwrap();
}

#[tokio::test]
async fn npm_lock_publication_refresh_rechecks_lock_bytes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("package.json"), "{}").unwrap();
    let lock = root.join("package-lock.json");
    let contents = json!({"lockfileVersion": 3, "packages": {
        "": {}, "node_modules/pkg": package("pkg", "1.0.0")
    }});
    std::fs::write(&lock, contents.to_string()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let adapter =
        NpmAdapter::for_test_registry(format!("http://{}", listener.local_addr().unwrap()));
    let policy = policy();
    let audit = audit_node_lock_with_npm(
        root,
        "npm",
        Path::new("pnpm"),
        &policy,
        None,
        Some(&adapter),
    );
    // 要求の到着を待ってから lock を変更し、応答待ちの間に起きた変更を再現する。
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let size = stream.read(&mut request).await.unwrap();
        assert!(request[..size].starts_with(b"GET /pkg "));
        std::fs::write(&lock, "{}").unwrap();
        let body =
            r#"{"name":"pkg","versions":{"1.0.0":{}},"time":{"1.0.0":"2026-09-01T00:00:00Z"}}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    };
    let (result, ()) = tokio::join!(audit, async {
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap();
    });
    assert_eq!(result.checked, 1, "{result:?}");
    assert!(result.errors[0].contains("changed while --age was being checked"));
}

#[test]
fn refresh_snapshot_preserves_external_sources_without_treating_local_links_as_registry_packages() {
    let graph = json!([{"dependencies": {
        "public":package("public","1.0.0"),
        "private":{"version":"1.0.0","resolved":"https://registry.example.com/private/-/private-1.0.0.tgz"},
        "git":{"version":"github:example/project#1234567","resolved":"git+https://github.com/example/project#1234567"},
        "tarball":{"version":"1.0.0","resolved":"https://downloads.example.com/pkg.tgz"},
        "member":{"version":"link:../member"},
        "local":{"version":"file:../local"}
    }}]);
    let snapshot = parse_pnpm_snapshot(&graph).unwrap();
    assert_eq!(
        snapshot.packages,
        BTreeSet::from([("public".into(), "1.0.0".into())])
    );
    assert_eq!(snapshot.protected.len(), 3);
    assert!(
        snapshot
            .protected
            .iter()
            .all(|identity| !identity.contains("link:") && !identity.contains("file:"))
    );
}

const GITHUB_ARCHIVE: &str = "https://codeload.github.com/jonschlinkert/is-number/tar.gz/0123456789abcdef0123456789abcdef01234567";

#[tokio::test]
async fn pnpm_github_archive_is_protected_while_public_releases_are_checked() {
    let mut graph = json!([{"dependencies": {
        "ms": package("ms", "2.1.3"),
        "is-number": {
            "version": "7.0.0", "resolved": GITHUB_ARCHIVE,
            "dependencies": {"child": package("child", "1.0.0")}
        }
    }}]);
    let snapshot = parse_pnpm_snapshot(&graph).unwrap();
    assert_eq!(snapshot.protected.len(), 1);
    graph[0]["dependencies"]["is-number"]["resolved"] =
        json!(GITHUB_ARCHIVE.replace("01234567", "89abcdef"));
    assert_ne!(
        snapshot.protected,
        parse_pnpm_snapshot(&graph).unwrap().protected
    );

    let provider = FakeDates {
        dates: HashMap::from([
            ("ms".into(), dates(&[("2.1.3", "2026-09-01T00:00:00Z")])),
            ("child".into(), dates(&[("1.0.0", "2026-09-01T00:00:00Z")])),
        ]),
        ..Default::default()
    };
    let result = check(snapshot, &provider).await;
    assert_eq!(result.checked, 2);
    assert!(!result.has_failures(), "{result:?}");
}

#[test]
fn pnpm_github_archive_requires_the_exact_source_and_full_commit() {
    for resolved in [
        GITHUB_ARCHIVE.replace("https:", "http:"),
        GITHUB_ARCHIVE.replace(".com/", ".com.example/"),
        GITHUB_ARCHIVE.replace(".com/", ".com@registry.example/"),
        GITHUB_ARCHIVE.replace(".com/", ".com:8080/"),
        GITHUB_ARCHIVE.replace("jonschlinkert", ""),
        GITHUB_ARCHIVE.replace("jonschlinkert", "-invalid"),
        GITHUB_ARCHIVE.replace("is-number", ".."),
        GITHUB_ARCHIVE.replace("is-number", "a/b"),
        GITHUB_ARCHIVE.replace("is-number", "a%2fb"),
        GITHUB_ARCHIVE.replace("tar.gz", "zip"),
        GITHUB_ARCHIVE.replace("01234567", "0123456z"),
        GITHUB_ARCHIVE.replace("01234567", ""),
        GITHUB_ARCHIVE.replace("0123456789abcdef0123456789abcdef01234567", "main"),
        format!("{GITHUB_ARCHIVE}?ref=main"),
        format!("{GITHUB_ARCHIVE}#main"),
    ] {
        let snapshot = parse_pnpm_snapshot(&json!([{"dependencies": {
            "is-number": {"version": "7.0.0", "resolved": resolved}
        }}]))
        .unwrap();
        assert_eq!(snapshot.unverified.len(), 1, "{resolved}");
        assert_eq!(snapshot.protected.len(), 1, "{resolved}");
        assert!(snapshot.packages.is_empty(), "{resolved}");
    }
}

#[tokio::test]
async fn pnpm_snapshot_checks_direct_and_transitive_releases() {
    let mut direct = package("example-parent", "1.0.0");
    direct["dependencies"] = json!({"example-child": package("example-child", "1.0.1")});
    let snapshot = parse_pnpm_snapshot(&json!([{
        "name": "example-app", "dependencies": {"example-parent": direct}
    }]))
    .unwrap();
    let provider = FakeDates {
        dates: HashMap::from([
            (
                "example-parent".into(),
                dates(&[("1.0.0", "2026-09-01T00:00:00Z")]),
            ),
            (
                "example-child".into(),
                dates(&[("1.0.1", "2026-09-30T00:00:00Z")]),
            ),
        ]),
        ..Default::default()
    };
    let result = check(snapshot, &provider).await;
    assert_eq!(result.checked, 2);
    assert!(result.has_failures());
    assert_eq!(result.violations.len(), 1);
    assert_eq!(result.violations[0].name, "example-child");
    assert_eq!(result.violations[0].version, "1.0.1");
    assert!(result.failure_messages()[0].contains("2026-09-30"));
}

#[tokio::test]
async fn pnpm_deep_graph_preserves_alias_and_optional_releases() {
    let mut chain = package("chain-15", "1.0.0");
    chain["optionalDependencies"] = json!({"optional-deep": package("optional-deep", "1.0.0")});
    for index in (1..15).rev() {
        let mut parent = package(&format!("chain-{index}"), "1.0.0");
        parent["dependencies"] = json!({format!("chain-{}", index + 1): chain});
        chain = parent;
    }
    let graph = json!([{
        "dependencies": {"chain-1": chain, "alias": package("@example/real", "1.0.0")},
        "optionalDependencies": {"optional-root": package("optional-root", "1.0.0")}
    }]);
    let snapshot = parse_pnpm_snapshot(&graph).unwrap();
    assert_eq!(snapshot.packages.len(), 18);
    assert!(snapshot.unverified.is_empty());
    let mut provider = FakeDates::default();
    for (name, version) in &snapshot.packages {
        provider
            .dates
            .insert(name.clone(), dates(&[(version, "2026-09-01T00:00:00Z")]));
    }
    for name in ["optional-deep", "optional-root", "@example/real"] {
        provider
            .dates
            .insert(name.into(), dates(&[("1.0.0", "2026-09-30T00:00:00Z")]));
    }
    let result = check(snapshot, &provider).await;
    assert_eq!(result.checked, 18);
    assert_eq!(result.violations.len(), 3);
    assert_eq!(
        result
            .violations
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        ["@example/real", "optional-deep", "optional-root"]
    );
    assert!(
        !provider
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|name| name == "alias")
    );
}

#[tokio::test]
async fn npm_aliases_use_tarball_identity_and_deduplicate_fetches() {
    let snapshot = parse_npm_snapshot(&json!({
        "lockfileVersion": 3,
        "packages": {
            "": {"name": "example-app", "version": "1.0.0"},
            "node_modules/alias": package("@example/actual", "1.0.0"),
            "node_modules/parent/node_modules/alias": package("@example/actual", "1.0.0"),
            "node_modules/another": package("@example/actual", "1.1.0")
        }
    }))
    .unwrap();
    let provider = FakeDates {
        dates: HashMap::from([(
            "@example/actual".into(),
            dates(&[
                ("1.0.0", "2026-09-01T00:00:00Z"),
                ("1.1.0", "2026-09-22T00:00:00Z"),
            ]),
        )]),
        ..Default::default()
    };
    let result = check(snapshot, &provider).await;
    assert_eq!(*provider.requests.lock().unwrap(), ["@example/actual"]);
    assert_eq!(result.checked, 2);
    assert_eq!(result.violations[0].version, "1.1.0");
}

#[tokio::test]
async fn private_and_unknown_sources_are_never_queried_on_public_npm() {
    let snapshot = parse_pnpm_snapshot(&json!([{
        "dependencies": {
            "example-private": {"from": "example-private", "version": "1.0.0",
                "resolved": "https://registry.example.com/example-private/-/example-private-1.0.0.tgz"},
            "unknown": {"version": "1.0.0"},
            "local": {"version": "link:../local", "resolved": "link:../local"},
            "git": {"version": "git+https://example.com/library.git#abc",
                "resolved": "git+https://example.com/library.git#abc"}
        }
    }]))
    .unwrap();
    let provider = FakeDates::default();
    let result = check(snapshot, &provider).await;
    assert!(provider.requests.lock().unwrap().is_empty());
    assert_eq!(result.unverified.len(), 2);
    assert!(result.has_failures());
}

#[tokio::test]
async fn missing_dates_and_fetch_errors_are_failures() {
    let snapshot = parse_pnpm_snapshot(&json!([{"dependencies": {
        "no-date": package("no-date", "1.0.0"),
        "unavailable": package("unavailable", "1.0.0")
    }}]))
    .unwrap();
    let provider = FakeDates {
        dates: HashMap::from([("no-date".into(), PublicationDates::new())]),
        ..Default::default()
    };
    let result = check(snapshot, &provider).await;
    assert!(result.has_failures());
    assert_eq!(result.checked, 0);
    assert_eq!(result.unverified.len(), 2);
    assert!(
        result
            .failure_messages()
            .iter()
            .any(|line| line.contains("registry unavailable"))
    );
}

#[tokio::test]
async fn unchanged_old_versions_and_cutoff_boundary_are_safe() {
    let snapshot = parse_pnpm_snapshot(&json!([{"dependencies": {
        "boundary": package("boundary", "1.0.0")
    }}]))
    .unwrap();
    let provider = FakeDates {
        dates: HashMap::from([(
            "boundary".into(),
            dates(&[("1.0.0", "2026-09-21T00:00:00Z")]),
        )]),
        ..Default::default()
    };
    let result = check(snapshot, &provider).await;
    assert_eq!(result.checked, 1);
    assert!(!result.has_failures());
}

#[tokio::test]
async fn node_age_disabled_never_reads_a_lock() {
    let policy = AgePolicy {
        min_age: None,
        ..policy()
    };
    let result = audit_node_lock(
        Path::new("missing-project"),
        "pnpm",
        Path::new("pnpm"),
        &policy,
        None,
    )
    .await;
    assert_eq!(result.checked, 0);
    assert!(!result.has_failures());
}

#[tokio::test]
async fn absent_invalid_and_unsupported_locks_report_failure_without_fetching() {
    let directory = tempfile::tempdir().unwrap();
    let absent = audit_node_lock(directory.path(), "npm", Path::new("pnpm"), &policy(), None).await;
    assert!(absent.has_failures());
    assert_eq!(absent.checked, 0);
    std::fs::write(directory.path().join("package-lock.json"), "invalid JSON").unwrap();
    let invalid =
        audit_node_lock(directory.path(), "npm", Path::new("pnpm"), &policy(), None).await;
    assert!(invalid.has_failures());
    assert!(invalid.errors[0].contains("invalid package-lock.json"));
    for manager in ["yarn", "bun"] {
        let result = audit_node_lock(
            directory.path(),
            manager,
            Path::new("pnpm"),
            &policy(),
            None,
        )
        .await;
        assert!(result.has_failures());
        assert!(result.errors.is_empty());
        assert!(result.unsupported[0].contains("not supported"));
    }
    // npm の形式1も未対応であり、検証に失敗した lockfile とは区別する。
    std::fs::write(
        directory.path().join("package-lock.json"),
        r#"{"lockfileVersion":1,"dependencies":{}}"#,
    )
    .unwrap();
    let old = audit_node_lock(directory.path(), "npm", Path::new("pnpm"), &policy(), None).await;
    assert!(old.has_failures() && old.errors.is_empty());
    assert!(old.unsupported[0].contains("lockfileVersion 1"), "{old:?}");
}

#[test]
fn npm_v2_links_are_skipped_but_registry_packages_remain_auditable() {
    let snapshot = parse_npm_snapshot(&json!({
        "lockfileVersion": 2,
        "packages": {
            "": {"name": "example-app"},
            "packages/local": {"name": "local", "version": "1.0.0"},
            "node_modules/local": {"link": true, "resolved": "packages/local"},
            "node_modules/public": package("public", "1.0.0")
        }
    }))
    .unwrap();
    assert_eq!(snapshot.packages.len(), 1);
    assert!(snapshot.unverified.is_empty());
}

#[tokio::test]
async fn npm_bundled_dependencies_are_audited_with_their_parent_tarball() {
    for (format, published, violations) in [
        (2, "2026-09-01T00:00:00Z", 0),
        (3, "2026-09-30T00:00:00Z", 1),
    ] {
        let snapshot = parse_npm_snapshot(&json!({
            "lockfileVersion": format,
            "packages": {
                "": {},
                "node_modules/@scope/parent": package("@scope/parent", "1.0.0"),
                "node_modules/@scope/parent/node_modules/@scope/child": {
                    "version": "2.0.0", "inBundle": true
                },
                "node_modules/@scope/parent/node_modules/@scope/child/node_modules/leaf": {
                    "version": "3.0.0", "inBundle": true
                }
            }
        }))
        .unwrap();
        let provider = FakeDates {
            dates: HashMap::from([("@scope/parent".into(), dates(&[("1.0.0", published)]))]),
            ..Default::default()
        };
        let result = check(snapshot, &provider).await;
        assert_eq!(*provider.requests.lock().unwrap(), ["@scope/parent"]);
        assert_eq!(result.checked, 1);
        assert!(result.unverified.is_empty(), "{result:?}");
        assert_eq!(result.violations.len(), violations);
        assert_eq!(result.has_failures(), violations != 0);
    }
}

#[test]
fn npm_bundle_flag_cannot_hide_unverified_sources() {
    let bundled = json!({"version":"1.0.0","inBundle":true});
    let snapshot = parse_npm_snapshot(&json!({
        "lockfileVersion": 3,
        "packages": {
            "": {},
            "node_modules/top": bundled,
            "packages/local": package("local", "1.0.0"),
            "packages/local/node_modules/member": bundled,
            "node_modules/link": {"link":true,"resolved":"packages/local"},
            "node_modules/link/node_modules/linked": bundled,
            "node_modules/missing/node_modules/orphan": bundled,
            "node_modules/parent": package("parent", "1.0.0"),
            "node_modules/parent/node_modules/ordinary": {"version":"1.0.0"},
            "node_modules/parent/node_modules/string": {"version":"1.0.0","inBundle":"true"},
            "node_modules/parent/node_modules/private": {
                "version":"1.0.0","inBundle":true,"resolved":"https://registry.example.org/private.tgz"
            },
            "node_modules/unverified": {"version":"1.0.0"},
            "node_modules/unverified/node_modules/child": bundled
        }
    }))
    .unwrap();
    assert_eq!(
        snapshot
            .unverified
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        [
            "child",
            "linked",
            "member",
            "ordinary",
            "orphan",
            "private",
            "string",
            "top",
            "unverified"
        ]
    );
}

#[tokio::test]
async fn npm_empty_stale_lock_is_unverified_without_network_requests() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("package.json"),
        r#"{"dependencies":{"required":"1.0.0"}}"#,
    )
    .unwrap();
    std::fs::write(
        directory.path().join("package-lock.json"),
        r#"{"lockfileVersion":3,"packages":{"":{}}}"#,
    )
    .unwrap();
    let result = audit_node_lock(directory.path(), "npm", Path::new("pnpm"), &policy(), None).await;
    assert!(result.has_failures());
    assert!(result.errors[0].contains("required"));
    assert_eq!(result.checked, 0);
}

#[tokio::test]
async fn npm_shrinkwrap_takes_priority_over_package_lock() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("package.json"), "{}").unwrap();
    std::fs::write(
        directory.path().join("package-lock.json"),
        r#"{"lockfileVersion":3,"packages":{"":{}}}"#,
    )
    .unwrap();
    std::fs::write(directory.path().join("npm-shrinkwrap.json"), "invalid JSON").unwrap();
    let result = audit_node_lock(directory.path(), "npm", Path::new("pnpm"), &policy(), None).await;
    assert!(result.has_failures());
    assert!(result.errors[0].contains("invalid npm-shrinkwrap.json"));
    assert_eq!(result.checked, 0);
    let shrinkwrap = json!({"lockfileVersion":2,"packages":{"":{},"node_modules/young":package("young","1.0.0")}});
    std::fs::write(
        directory.path().join("npm-shrinkwrap.json"),
        shrinkwrap.to_string(),
    )
    .unwrap();
    assert_eq!(npm_lock_name(directory.path()), "npm-shrinkwrap.json");
    let snapshot = parse_npm_snapshot(&shrinkwrap).unwrap();
    let provider = FakeDates {
        dates: HashMap::from([("young".into(), dates(&[("1.0.0", "2026-09-30T00:00:00Z")]))]),
        ..Default::default()
    };
    let result = check(snapshot, &provider).await;
    assert_eq!(result.violations.len(), 1);
}

#[tokio::test]
async fn npm_missing_transitive_dependency_is_not_a_success() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("package.json"),
        r#"{"dependencies":{"parent":"1.0.0"}}"#,
    )
    .unwrap();
    let mut parent = package("parent", "1.0.0");
    parent["dependencies"] = json!({"missing-child":"^1.0.0"});
    let lock = json!({"lockfileVersion":3,"packages":{"":{},"node_modules/parent":parent}});
    std::fs::write(directory.path().join("package-lock.json"), lock.to_string()).unwrap();
    let result = audit_node_lock(directory.path(), "npm", Path::new("pnpm"), &policy(), None).await;
    assert!(result.has_failures());
    assert_eq!(result.checked, 0);
    assert!(result.errors[0].contains("missing-child"));
}

#[test]
fn npm_required_dependencies_resolve_hoisting_workspaces_and_aliases() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("package.json"),
        r#"{"dependencies":{"parent":"^1.0.0","member":"file:packages/member"}}"#,
    )
    .unwrap();
    let mut parent = package("parent", "1.2.0");
    parent["dependencies"] = json!({"child":"~1.2.0","alias":"npm:@example/actual@^1.0.0","alias-latest":"npm:@example/actual","optional":"1.0.0"});
    parent["optionalDependencies"] = json!({"optional":"1.0.0"});
    parent["devDependencies"] = json!({"not-installed":"1.0.0"});
    let lock = json!({"packages":{
        "":{}, "node_modules/parent":parent,
        "node_modules/child":package("child","1.2.3"),
        "node_modules/alias":package("@example/actual","1.1.0"),
        "node_modules/alias-latest":package("@example/actual","1.1.0"),
        "node_modules/member":{"link":true,"resolved":"packages/member"},
        "packages/member":{"name":"member","version":"1.0.0","devDependencies":{"dev":"1.0.0"}},
        "node_modules/dev":package("dev","1.0.0")
    }});
    verify_npm_manifest_dependencies(directory.path(), &lock).unwrap();
    let mut missing_dev = lock.clone();
    missing_dev["packages"]
        .as_object_mut()
        .unwrap()
        .remove("node_modules/dev");
    assert!(
        verify_npm_manifest_dependencies(directory.path(), &missing_dev)
            .unwrap_err()
            .contains("dev")
    );
}

#[tokio::test]
async fn npm_overrides_alias_replacements_and_empty_or_audit_actual_lock_versions() {
    let directory = tempfile::tempdir().unwrap();
    let manifest = json!({
        "dependencies":{"parent":"1.0.0","empty-or":"1.0.0 ||"},
        "overrides":{"child":"2.0.0","original":"npm:replacement@2.0.0"}
    });
    std::fs::write(directory.path().join("package.json"), manifest.to_string()).unwrap();
    let mut parent = package("parent", "1.0.0");
    parent["dependencies"] = json!({"child":"^1.0.0","original":"^1.0.0"});
    let lock = json!({"lockfileVersion":3,"packages":{
        "":manifest,
        "node_modules/parent":parent,
        "node_modules/child":package("child","2.0.0"),
        "node_modules/original":package("replacement","2.0.0"),
        "node_modules/empty-or":package("empty-or","2.0.0")
    }});
    verify_npm_manifest_dependencies(directory.path(), &lock).unwrap();
    let snapshot = parse_npm_snapshot(&lock).unwrap();
    let provider = FakeDates {
        dates: HashMap::from([
            ("parent".into(), dates(&[("1.0.0", "2026-09-01T00:00:00Z")])),
            ("child".into(), dates(&[("2.0.0", "2026-09-30T00:00:00Z")])),
            (
                "replacement".into(),
                dates(&[("2.0.0", "2026-09-30T00:00:00Z")]),
            ),
            (
                "empty-or".into(),
                dates(&[("2.0.0", "2026-09-30T00:00:00Z")]),
            ),
        ]),
        ..Default::default()
    };
    let result = check(snapshot, &provider).await;
    assert_eq!(result.checked, 4);
    assert_eq!(result.violations.len(), 3);
    assert!(result.unverified.is_empty());
    assert_eq!(
        result
            .violations
            .iter()
            .map(|item| (item.name.as_str(), item.version.as_str()))
            .collect::<Vec<_>>(),
        [
            ("child", "2.0.0"),
            ("empty-or", "2.0.0"),
            ("replacement", "2.0.0")
        ]
    );
    let mut requests = provider.requests.lock().unwrap().clone();
    requests.sort();
    assert_eq!(requests, ["child", "empty-or", "parent", "replacement"]);
}

#[test]
fn malformed_and_unsupported_lockfiles_are_not_empty_successes() {
    assert!(parse_npm_snapshot(&json!({"lockfileVersion": 1, "dependencies": {}})).is_err());
    assert!(parse_npm_snapshot(&json!({"lockfileVersion": 3})).is_err());
    assert!(parse_npm_snapshot(&json!({"lockfileVersion": 3,"packages":{}})).is_err());
    assert!(parse_pnpm_snapshot(&json!({})).is_err());
    assert!(parse_pnpm_snapshot(&json!([])).is_err());
    assert!(parse_pnpm_snapshot(&json!([{"dependencies": "not-an-object"}])).is_err());
}

#[test]
fn pnpm_workspace_graphs_cover_root_members_and_all_dependency_sections() {
    let snapshot = parse_pnpm_snapshot(&json!([
        {"dependencies": {"root": package("root", "1.0.0")}},
        {"devDependencies": {"dev": package("dev", "1.0.0")},
         "optionalDependencies": {"optional": package("optional", "1.0.0")}}
    ]))
    .unwrap();
    assert_eq!(snapshot.packages.len(), 3);
}

#[test]
fn public_registry_source_requires_an_exact_host_and_package_tarball() {
    assert_eq!(
        public_tarball_package(
            "https://registry.npmjs.org/@example/pkg/-/pkg-1.0.0.tgz",
            "1.0.0"
        ),
        Some("@example/pkg".into())
    );
    for source in [
        "https://registry.npmjs.org.example.com/pkg/-/pkg-1.0.0.tgz",
        "https://registry.npmjs.org:8443/pkg/-/pkg-1.0.0.tgz",
        "https://registry.npmjs.org/pkg/-/other-1.0.0.tgz",
        "https://registry.npmjs.org/pkg/-/pkg-2.0.0.tgz",
    ] {
        assert!(
            public_tarball_package(source, "1.0.0").is_none(),
            "{source}"
        );
    }
    let mut source = reqwest::Url::parse("https://registry.npmjs.org/pkg/-/pkg-1.0.0.tgz").unwrap();
    source.set_username("example").unwrap();
    source.set_password(Some("placeholder")).unwrap();
    assert!(public_tarball_package(source.as_str(), "1.0.0").is_none());
}

#[test]
fn pnpm_errors_redact_credentials_in_registry_urls() {
    let mut source = reqwest::Url::parse("https://registry.example.com/pkg").unwrap();
    source.set_username("example").unwrap();
    source.set_password(Some("placeholder")).unwrap();
    let error = redact_command_output(&format!("unable to read {source}"));
    assert!(error.contains("https://***@registry.example.com/pkg"));
    assert!(!error.contains("placeholder"));
}

#[tokio::test]
async fn audit_deadline_keeps_unchecked_versions_as_failures() {
    let snapshot =
        parse_pnpm_snapshot(&json!([{"dependencies": {"pkg": package("pkg", "1.0.0")}}])).unwrap();
    let provider = FakeDates::default();
    let result = audit_snapshot(
        &Default::default(),
        snapshot,
        policy().cutoff().unwrap(),
        &provider,
        Instant::now(),
        None,
    )
    .await;
    assert!(result.has_failures());
    assert_eq!(result.unverified.len(), 1);
    assert!(provider.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn metadata_wait_is_bounded_by_the_remaining_audit_budget() {
    struct SlowDates;
    #[async_trait]
    impl PublicationProvider for SlowDates {
        async fn fetch_dates(&self, _: &str, _: &[String]) -> Result<PublicationDates, String> {
            tokio::time::sleep(Duration::from_secs(1)).await;
            unreachable!("the audit budget must cancel this request");
        }
    }
    let snapshot = parse_pnpm_snapshot(&json!([{"dependencies": {
        "pkg": package("pkg", "1.0.0")
    }}]))
    .unwrap();
    let result = audit_snapshot(
        &Default::default(),
        snapshot,
        policy().cutoff().unwrap(),
        &SlowDates,
        Instant::now() + Duration::from_millis(20),
        None,
    )
    .await;
    assert_eq!(result.checked, 0);
    assert_eq!(result.unverified.len(), 1);
    assert!(result.unverified[0].reason.contains("timed out"));
}

#[test]
fn pnpm_registry_output_accepts_plain_absolute_urls() {
    for registry in [
        "https://registry.npmjs.org/",
        "https://registry.example.com/npm/",
        "http://localhost:4873/",
    ] {
        for output in [registry.to_string(), format!(" \t{registry}\r\n")] {
            assert_eq!(
                parse_pnpm_registry_output(output.as_bytes()),
                Ok(Some(registry.to_string())),
                "{output:?}"
            );
        }
    }
}

#[test]
fn pnpm_registry_output_preserves_json_and_unset_values() {
    assert_eq!(
        parse_pnpm_registry_output(b"\"https://registry.npmjs.org/\"\r\n"),
        Ok(Some("https://registry.npmjs.org/".into()))
    );
    assert_eq!(
        parse_pnpm_registry_output(b"\"undefined\""),
        Ok(Some("undefined".into()))
    );
    for output in ["", " \t\r\n", "null", " null\r\n", " \tundefined\r\n"] {
        assert_eq!(parse_pnpm_registry_output(output.as_bytes()), Ok(None));
    }
}

#[test]
fn pnpm_registry_output_rejects_unverified_values() {
    for output in [
        &b"not JSON"[..],
        b"undefined\nwarning",
        b"registry.npmjs.org/",
        b"//registry.npmjs.org/",
        b"/registry.npmjs.org/",
        b"https://registry.npmjs.org/\nwarning",
        b"https://registry.npmjs.org/\rhttps://registry.example.com/",
        b"https://registry.\tnpmjs.org/",
        b"https://registry.npmjs.org/\0",
        b"https://registry.npmjs.org/\xff",
        b"\"https://registry.npmjs.org/",
        b"{}",
        b"[]",
        b"true",
        b"42",
    ] {
        assert!(parse_pnpm_registry_output(output).is_err(), "{output:?}");
    }
}

#[cfg(unix)]
fn fake_pnpm(directory: &Path, script: &str) -> std::path::PathBuf {
    let program = directory.join("fake-pnpm");
    crate::test_support::exec::write_script(&program, &format!("#!/bin/sh\n{script}\n"), 0o755);
    program
}

#[cfg(unix)]
#[tokio::test]
async fn config_list_checks_scopes_once_even_with_project_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let program = fake_pnpm(
        dir.path(),
        r#"
        echo "$2" >> calls
        echo 'npm warn Unknown project config "auto-install-peers".' >&2
        echo '{"registry":"https://registry.npmjs.org/","@example:registry":"https://registry.example.com/"}'
    "#,
    );
    let mut snapshot = parse_pnpm_snapshot(&json!([{"dependencies":{
        "@example/one":package("@example/one","1.0.0"),"@other/two":package("@other/two","1.0.0")
    }}]))
    .unwrap();
    verify_pnpm_registry_sources(
        dir.path(),
        &program,
        &mut snapshot,
        Instant::now() + Duration::from_secs(4),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("calls")).unwrap(),
        "list\n"
    );
    assert_eq!(snapshot.packages.len(), 1);
    assert!(
        snapshot
            .packages
            .contains(&("@other/two".into(), "1.0.0".into()))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn pnpm_plain_registry_output_checks_unscoped_and_scoped_packages() {
    let directory = tempfile::tempdir().unwrap();
    let program = fake_pnpm(
        directory.path(),
        "case \"$3\" in registry) printf '  https://registry.npmjs.org/\\r\\n';; *) exit 0;; esac",
    );
    let mut snapshot = parse_pnpm_snapshot(&json!([{"dependencies":{
        "public":package("public","1.0.0"),
        "@example/public":package("@example/public","1.0.0")
    }}]))
    .unwrap();
    verify_pnpm_registry_sources(
        directory.path(),
        &program,
        &mut snapshot,
        Instant::now() + Duration::from_secs(2),
    )
    .await
    .unwrap();
    let provider = FakeDates {
        dates: ["public", "@example/public"]
            .into_iter()
            .map(|name| (name.into(), dates(&[("1.0.0", "2026-09-01T00:00:00Z")])))
            .collect(),
        ..Default::default()
    };
    let result = check(snapshot, &provider).await;
    assert!(!result.has_failures(), "{result:?}");
    assert_eq!(result.checked, 2);
    let mut requests = provider.requests.lock().unwrap().clone();
    requests.sort();
    assert_eq!(requests, ["@example/public", "public"]);
}

#[cfg(unix)]
#[tokio::test]
async fn pnpm_synthesized_public_urls_require_effective_public_registry() {
    let directory = tempfile::tempdir().unwrap();
    let program = fake_pnpm(
        directory.path(),
        "printf '\"https://registry.example.com/\"'",
    );
    let mut snapshot = parse_pnpm_snapshot(
        &json!([{"dependencies":{"private-name":package("private-name","1.0.0")}}]),
    )
    .unwrap();
    verify_pnpm_registry_sources(
        directory.path(),
        &program,
        &mut snapshot,
        Instant::now() + Duration::from_secs(2),
    )
    .await
    .unwrap();
    let provider = FakeDates::default();
    let result = check(snapshot, &provider).await;
    assert!(provider.requests.lock().unwrap().is_empty());
    assert_eq!(result.unverified.len(), 1);
    assert!(result.unverified[0].reason.contains("effective registry"));
}

#[cfg(unix)]
#[tokio::test]
async fn pnpm_scoped_registry_overrides_default_and_private_tarballs_remain_unverified() {
    let directory = tempfile::tempdir().unwrap();
    let program = fake_pnpm(
        directory.path(),
        "case \"$3\" in registry) printf '\"https://registry.npmjs.org/\"';; '@private:registry') printf '\"https://registry.example.com/\"';; *) printf null;; esac",
    );
    let mut private = package("explicit-private", "1.0.0");
    private["resolved"] =
        json!("https://registry.example.com/explicit-private/-/explicit-private-1.0.0.tgz");
    let mut snapshot = parse_pnpm_snapshot(&json!([{"dependencies":{
        "@private/name":package("@private/name","1.0.0"),
        "@example/public":package("@example/public","1.0.0"),
        "explicit-public":package("explicit-public","1.0.0"),
        "explicit-private":private
    }}]))
    .unwrap();
    verify_pnpm_registry_sources(
        directory.path(),
        &program,
        &mut snapshot,
        Instant::now() + Duration::from_secs(2),
    )
    .await
    .unwrap();
    let provider = FakeDates {
        dates: HashMap::from([
            (
                "@example/public".into(),
                dates(&[("1.0.0", "2026-09-01T00:00:00Z")]),
            ),
            (
                "explicit-public".into(),
                dates(&[("1.0.0", "2026-09-01T00:00:00Z")]),
            ),
        ]),
        ..Default::default()
    };
    let result = check(snapshot, &provider).await;
    assert_eq!(result.checked, 2);
    assert_eq!(result.unverified.len(), 2);
    let requests = provider.requests.lock().unwrap();
    assert!(!requests.iter().any(|name| name.contains("private")));
}

#[cfg(unix)]
#[tokio::test]
async fn pnpm_unset_scoped_registry_falls_back_to_verified_default() {
    let directory = tempfile::tempdir().unwrap();
    for unset in ["", " \t\r\n", "null", " \tundefined\r\n"] {
        let program = fake_pnpm(
            directory.path(),
            &format!(
                "case \"$3\" in registry) printf '\"https://registry.npmjs.org/\"';; *) printf '%s' '{unset}';; esac"
            ),
        );
        let mut snapshot = parse_pnpm_snapshot(&json!([{"dependencies":{
            "@example/public":package("@example/public","1.0.0")
        }}]))
        .unwrap();
        verify_pnpm_registry_sources(
            directory.path(),
            &program,
            &mut snapshot,
            Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap();
        let provider = FakeDates {
            dates: HashMap::from([(
                "@example/public".into(),
                dates(&[("1.0.0", "2026-09-01T00:00:00Z")]),
            )]),
            ..Default::default()
        };
        let result = check(snapshot, &provider).await;
        assert!(!result.has_failures(), "{unset:?}: {result:?}");
        assert_eq!(result.checked, 1);
        assert_eq!(*provider.requests.lock().unwrap(), vec!["@example/public"]);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn pnpm_unreadable_registry_config_never_sends_names_to_public_npm() {
    let directory = tempfile::tempdir().unwrap();
    for script in [
        "exit 7",
        "exit 0",
        "printf ' \t\r\n'",
        "printf warning >&2",
        "printf 'not JSON'",
        "printf 'registry.npmjs.org/'",
        "printf '//registry.npmjs.org/'",
        "printf 'https://registry.npmjs.org/\\nwarning'",
        "printf 'https://registry.\\tnpmjs.org/'",
        "printf null",
        "printf undefined",
        "printf '\"https://registry.npmjs.org/\"'; printf warning >&2",
        "printf 'https://registry.npmjs.org/'; printf warning >&2",
        "printf 'https://registry.npmjs.org/'; exit 7",
    ] {
        let program = fake_pnpm(directory.path(), script);
        let mut snapshot =
            parse_pnpm_snapshot(&json!([{"dependencies":{"unknown":package("unknown","1.0.0")}}]))
                .unwrap();
        verify_pnpm_registry_sources(
            directory.path(),
            &program,
            &mut snapshot,
            Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap();
        let provider = FakeDates::default();
        let result = check(snapshot, &provider).await;
        assert!(provider.requests.lock().unwrap().is_empty());
        assert_eq!(result.unverified.len(), 1);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn pnpm_list_reads_every_workspace_from_the_lock() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("package.json"), "{}").unwrap();
    std::fs::write(
        directory.path().join("pnpm-workspace.yaml"),
        "packages: []\n",
    )
    .unwrap();
    let program = fake_pnpm(
        directory.path(),
        "printf '%s\\n' \"$@\" > arguments.txt\nprintf '[{\"dependencies\":{}}]'",
    );
    let snapshot = read_pnpm_graph(
        directory.path(),
        &program,
        Instant::now() + Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert!(snapshot.packages.is_empty());
    let arguments = std::fs::read_to_string(directory.path().join("arguments.txt")).unwrap();
    assert_eq!(
        arguments.lines().collect::<Vec<_>>(),
        [
            "list",
            "--depth",
            "Infinity",
            "--lockfile-only",
            "--json",
            "--recursive",
            "--include-workspace-root"
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn pnpm_direct_edges_keep_aliases_separate_and_reject_conflicting_records() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"dependencies":{"first":"npm:actual@^1","second":"npm:actual@^2"}}"#,
    )
    .unwrap();
    let graph = json!([{"dependencies":{"first":package("actual", "1.0.0"), "second":package("actual", "2.0.0")}}]);
    let program = fake_pnpm(&root, &format!("printf '%s' '{}'", graph));
    let snapshot = read_pnpm_graph(&root, &program, Instant::now() + Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(
        snapshot.direct_edges[&root]["first"],
        ("actual".into(), "1.0.0".into())
    );
    assert_eq!(
        snapshot.direct_edges[&root]["second"],
        ("actual".into(), "2.0.0".into())
    );
    let graph = json!([{"dependencies":{"first":package("actual", "1.0.0"), "second":package("actual", "2.0.0")}, "devDependencies":{"first":package("actual", "3.0.0")}}]);
    let program = fake_pnpm(&root, &format!("printf '%s' '{}'", graph));
    let snapshot = read_pnpm_graph(&root, &program, Instant::now() + Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(snapshot.direct_edges[&root]["first"].1, "<ambiguous>");
}

#[test]
fn pnpm_empty_stale_importer_is_unverified_even_when_list_exits_successfully() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("package.json"),
        r#"{"dependencies":{"required":"^1.0.0"},"optionalDependencies":{"optional":"1.0.0"}}"#,
    )
    .unwrap();
    let stale = json!([{"path": directory.path(), "dependencies": {}}]);
    assert!(
        verify_pnpm_manifest_dependencies(directory.path(), &stale)
            .unwrap_err()
            .contains("required")
    );
    let complete = json!([{"path": directory.path(), "dependencies": {"required": package("required", "1.0.0")}}]);
    assert!(verify_pnpm_manifest_dependencies(directory.path(), &complete).is_ok());
}

#[test]
fn pnpm_rootless_workspace_graph_validates_its_member_manifests() {
    let directory = tempfile::tempdir().unwrap();
    let member = directory.path().join("member");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(
        member.join("package.json"),
        r#"{"dependencies":{"example":"^1.0.0"}}"#,
    )
    .unwrap();
    let graph = json!([{"path":member,"dependencies":{"example":package("example", "1.0.0")}}]);
    assert!(verify_pnpm_manifest_dependencies(directory.path(), &graph).is_ok());
    let stale = json!([{"path":member,"dependencies":{}}]);
    assert!(verify_pnpm_manifest_dependencies(directory.path(), &stale).is_err());
}

#[test]
fn pnpm_workspace_importer_validation_includes_member_dev_dependencies_and_root() {
    let directory = tempfile::tempdir().unwrap();
    let member = directory.path().join("packages/member");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(directory.path().join("package.json"), "{}").unwrap();
    std::fs::write(
        member.join("package.json"),
        r#"{"devDependencies":{"dev-required":"1.0.0"}}"#,
    )
    .unwrap();
    let stale = json!([{"path": directory.path()}, {"path": member}]);
    assert!(
        verify_pnpm_manifest_dependencies(directory.path(), &stale)
            .unwrap_err()
            .contains("dev-required")
    );
    let complete_member = json!({"path": member, "devDependencies": {"dev-required": package("dev-required", "1.0.0")}});
    let missing_root = json!([complete_member]);
    assert!(
        verify_pnpm_manifest_dependencies(directory.path(), &missing_root)
            .unwrap_err()
            .contains("root")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn pnpm_successful_list_with_lock_warnings_is_unverified() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("package.json"), "{}").unwrap();
    let program = fake_pnpm(
        directory.path(),
        "printf 'Ignoring unsupported lockfile' >&2\nprintf '[{\"dependencies\":{}}]'",
    );
    let error = read_pnpm_graph(
        directory.path(),
        &program,
        Instant::now() + Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    assert!(error.contains("Ignoring unsupported lockfile"));
    assert!(error.contains("unverified"));
}

#[cfg(unix)]
#[tokio::test]
async fn pnpm_list_command_failures_and_timeouts_are_not_successes() {
    let directory = tempfile::tempdir().unwrap();
    let program = fake_pnpm(directory.path(), "printf 'lock parse failed' >&2\nexit 7");
    let error = read_pnpm_graph(
        directory.path(),
        &program,
        Instant::now() + Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    assert!(error.contains("lock parse failed"));
    assert!(error.contains('7'));

    let program = fake_pnpm(directory.path(), "exec sleep 2");
    let error = read_pnpm_graph(
        directory.path(),
        &program,
        Instant::now() + Duration::from_millis(20),
    )
    .await
    .unwrap_err();
    assert!(error.contains("timed out"));
}

#[tokio::test]
async fn npm_baseline_reads_the_same_lockfile_as_the_audit() {
    let directory = tempfile::tempdir().unwrap();
    // 実行前に lockfile がない場合、すべての版がこの実行で追加されたものになる。
    assert_eq!(
        read_baseline(directory.path(), "npm", Path::new("pnpm")).await,
        NodeBaseline::Known(BTreeSet::new())
    );
    let lock = json!({"lockfileVersion":3,"packages":{
        "":{},
        "node_modules/young":package("young","1.0.0"),
        "node_modules/private":{"version":"2.0.0","resolved":"https://registry.example.com/private-2.0.0.tgz"}
    }});
    std::fs::write(directory.path().join("package-lock.json"), lock.to_string()).unwrap();
    assert_eq!(
        read_baseline(directory.path(), "npm", Path::new("pnpm")).await,
        NodeBaseline::Known([("young".to_string(), "1.0.0".to_string())].into())
    );
    // 監査と同じく shrinkwrap を優先する。読めない場合は空とみなさない。
    std::fs::write(directory.path().join("npm-shrinkwrap.json"), "invalid JSON").unwrap();
    assert!(matches!(
        read_baseline(directory.path(), "npm", Path::new("pnpm")).await,
        NodeBaseline::Unknown(reason) if reason.contains("npm-shrinkwrap.json")
    ));
    assert!(matches!(
        read_baseline(directory.path(), "yarn", Path::new("pnpm")).await,
        NodeBaseline::Unknown(_)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn pnpm_baseline_keeps_the_lockfile_graph_despite_warnings_and_stale_manifests() {
    let directory = tempfile::tempdir().unwrap();
    // depup はマニフェストを書き換えたが、lockfile には古い版が残っている。
    std::fs::write(
        directory.path().join("package.json"),
        r#"{"dependencies":{"young":"2.0.0"}}"#,
    )
    .unwrap();
    std::fs::write(
        directory.path().join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\n",
    )
    .unwrap();
    let graph = json!([{"dependencies":{"young":package("young","1.0.0")}}]);
    let program = fake_pnpm(
        directory.path(),
        &format!(
            "printf 'WARN lockfile is outdated' >&2\nprintf '%s' '{}'",
            graph
        ),
    );
    assert_eq!(
        read_baseline(directory.path(), "pnpm", &program).await,
        NodeBaseline::Known([("young".to_string(), "1.0.0".to_string())].into())
    );
    let program = fake_pnpm(directory.path(), "printf 'lock parse failed' >&2\nexit 7");
    assert!(matches!(
        read_baseline(directory.path(), "pnpm", &program).await,
        NodeBaseline::Unknown(reason) if reason.contains("lock parse failed")
    ));
    // グラフは、読み取ったバイト列を表していなければならない。
    let program = fake_pnpm(
        directory.path(),
        &format!(
            "printf 'changed' >> pnpm-lock.yaml\nprintf '%s' '{}'",
            graph
        ),
    );
    assert!(matches!(
        read_baseline(directory.path(), "pnpm", &program).await,
        NodeBaseline::Unknown(reason) if reason.contains("changed while it was read")
    ));
}

#[tokio::test]
async fn lock_exempts_only_the_selected_public_version() {
    let config: crate::global_config::GlobalConfig =
        toml::from_str("[age_exempt.npm]\npackages=[{name='tool',version='1.0.1'}]").unwrap();
    let mut provider = FakeDates::default();
    provider.dates.insert(
        "tool".into(),
        dates(&[
            ("1.0.1", "2026-10-02T00:00:00Z"),
            ("1.0.2", "2026-10-02T00:00:00Z"),
        ]),
    );
    let mut snapshot = LockSnapshot::default();
    snapshot
        .packages
        .extend(["1.0.1", "1.0.2", "1.0.3"].map(|v| ("tool".into(), v.into())));
    let result = audit_snapshot(
        &config.age_exempt,
        snapshot,
        policy().cutoff().unwrap(),
        &provider,
        Instant::now() + Duration::from_secs(1),
        None,
    )
    .await;
    assert_eq!(result.exemptions.len(), 1);
    assert_eq!(result.exemptions[0].version, "1.0.1");
    assert_eq!(result.violations[0].version, "1.0.2");
    assert_eq!(result.unverified[0].version, "1.0.3");
}
