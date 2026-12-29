use super::super::{FetchedVersions, OrchestratorError, make_args_with_path};
use super::*;
use crate::osv::{OsvCheck, OsvChecker};
use crate::registry::{GoProxyAdapter, HttpClient};
use crate::update::UpdateFilter;
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::TempDir;

struct DatedMavenAdapter {
    calls: AtomicUsize,
    now: chrono::DateTime<chrono::Utc>,
}

#[async_trait]
impl RegistryAdapter for DatedMavenAdapter {
    fn language(&self) -> Language {
        Language::Java
    }

    fn registry_name(&self) -> &'static str {
        "Maven Central"
    }

    fn release_dates_deferred(&self) -> bool {
        true
    }

    async fn fetch_versions(
        &self,
        _package: &str,
    ) -> Result<Vec<VersionInfo>, crate::error::RegistryError> {
        Ok(Vec::new())
    }

    async fn fetch_release_date(
        &self,
        _package: &str,
        version: &str,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, crate::error::RegistryError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let days = if matches!(version, "3.0.0" | "4.0.0") {
            1
        } else {
            30
        };
        Ok(Some(self.now - chrono::Duration::days(days)))
    }
}

#[tokio::test]
async fn maven_dates_are_fetched_only_for_selected_candidates() {
    let dir = TempDir::new().unwrap();
    let orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &["--java"])).unwrap();
    let now = chrono::Utc::now();
    let adapter = DatedMavenAdapter {
        calls: AtomicUsize::new(0),
        now,
    };
    let judge = UpdateJudge::with_time(
        UpdateFilter::new()
            .with_include_pinned(true)
            .with_min_age(Duration::from_secs(14 * 86400)),
        now,
    );
    let dep = Dependency::new(
        "example:library",
        crate::domain::VersionSpec::new(crate::domain::VersionSpecKind::Exact, "1.0.0", "1.0.0"),
        false,
        Language::Java,
    );
    let versions = ["1.0.0", "2.0.0", "3.0.0"]
        .map(VersionInfo::undated)
        .to_vec();
    let resolved = orchestrator
        .resolve_java_release_dates(&dep, &adapter, &judge, versions.clone())
        .await
        .unwrap();
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        resolved[1].released_at,
        Some(now - chrono::Duration::days(30))
    );
    assert_eq!(
        resolved[2].released_at,
        Some(now - chrono::Duration::days(1))
    );
    assert!(matches!(
        judge.judge(&dep, &resolved),
        UpdateResult::Update { new_version, .. } if new_version == "2.0.0"
    ));
    orchestrator
        .resolve_java_release_dates(&dep, &adapter, &judge, versions)
        .await
        .unwrap();
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);

    let missing = vec![VersionInfo::undated("2.0.0")];
    assert!(
        orchestrator
            .resolve_java_release_dates(&dep, &adapter, &judge, missing)
            .await
            .unwrap_err()
            .contains("absent from Maven metadata")
    );
}

#[tokio::test]
async fn maven_resolves_the_next_date_only_after_osv_rejects_the_first_candidate() {
    let dir = TempDir::new().unwrap();
    let mut orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &["--java"])).unwrap();
    orchestrator.osv_checker = Some(OsvChecker::mock(&[
        (
            "2.0.0",
            Ok(OsvCheck::Vulnerable(vec!["TEST-ADVISORY".into()])),
        ),
        ("1.1.0", Ok(OsvCheck::Safe)),
    ]));
    let now = "2026-02-01T00:00:00Z".parse().unwrap();
    let adapter = DatedMavenAdapter {
        calls: AtomicUsize::new(0),
        now,
    };
    let judge = UpdateJudge::with_time(
        UpdateFilter::new()
            .with_include_pinned(true)
            .with_min_age(Duration::from_secs(7 * 86400)),
        now,
    );
    let dep = Dependency::production(
        "example:library",
        crate::domain::VersionSpec::new(crate::domain::VersionSpecKind::Exact, "1.0.0", "1.0.0"),
        Language::Java,
    );
    let versions = ["1.0.0", "1.1.0", "2.0.0", "3.0.0"]
        .map(VersionInfo::undated)
        .to_vec();
    let versions = orchestrator
        .resolve_java_release_dates(&dep, &adapter, &judge, versions)
        .await
        .unwrap();
    // 3.0.0 は公開直後。2.0.0 の判定が終わるまで 1.1.0 の公開日は不要。
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
    assert!(versions[1].released_at.is_none());
    let mut fetched = FetchedVersions {
        dep,
        versions,
        initial: None,
        requires_python: None,
    };
    orchestrator.prefetch_osv(&mut fetched, &judge, None);
    let result = orchestrator
        .judge_fetched(fetched, &adapter, &judge, None, None)
        .await;
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 3);
    assert!(matches!(
        result.outcome,
        UpdateResult::Update { new_version, released_at: Some(date), osv_checked: true, osv_skipped, .. }
            if new_version == "1.1.0" && date == now - chrono::Duration::days(30)
                && osv_skipped == ["2.0.0 (TEST-ADVISORY)"]
    ));
    assert!(matches!(
        &result.osv_warnings[..],
        [OrchestratorError::OsvCandidateExcluded { version, .. }] if version == "2.0.0"
    ));
}

async fn check_go_proxy(
    orchestrator: &Orchestrator,
    adapter: &GoProxyAdapter,
    age: bool,
) -> UpdateResult {
    let mut filter = UpdateFilter::new();
    if age {
        filter = filter.with_min_age(Duration::from_secs(7 * 86400));
    }
    let judge = UpdateJudge::with_time(filter, "2026-02-01T00:00:00Z".parse().unwrap());
    let dep = Dependency::production(
        "example.com/mod",
        crate::parser::get_parser(Language::Go)
            .parse("v1.0.0")
            .unwrap(),
        Language::Go,
    );
    orchestrator
        .process_one_dependency(
            dep,
            &orchestrator.args.path.join("go.mod"),
            adapter,
            &judge,
            None,
            None,
        )
        .await
        .outcome
}

#[tokio::test]
async fn go_proxy_separates_incompatible_candidates_by_current_requirement() {
    let base = crate::test_support::http::serve_routes(vec![
        (
            "/example.com/mod/@v/list",
            "200 OK\r\n",
            "v1.0.0\nv1.1.0\nv2.0.0+incompatible\nv2.1.0+incompatible\n",
        ),
        (
            "/example.com/mod/@v/v1.1.0.mod",
            "200 OK\r\n",
            "module example.com/mod\ngo 1.23\n",
        ),
        (
            "/example.com/mod/@v/v2.1.0+incompatible.mod",
            "200 OK\r\n",
            "module example.com/mod\n",
        ),
    ]);
    let dir = TempDir::new().unwrap();
    let orchestrator =
        Orchestrator::new(make_args_with_path(dir.path(), &["--go", "--no-osv"])).unwrap();
    let adapter = GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base);
    let judge = UpdateJudge::new(UpdateFilter::new());
    for (current, expected) in [
        ("v1.0.0", "v1.1.0"),
        ("v2.0.0+incompatible", "v2.1.0+incompatible"),
        ("v1.0.0", "v1.1.0"),
    ] {
        let dep = Dependency::production(
            "example.com/mod",
            crate::parser::get_parser(Language::Go)
                .parse(current)
                .unwrap(),
            Language::Go,
        );
        let result = orchestrator
            .process_one_dependency(
                dep,
                &dir.path().join("go.mod"),
                &adapter,
                &judge,
                None,
                None,
            )
            .await
            .outcome;
        assert!(
            matches!(&result, UpdateResult::Update { new_version, .. } if new_version == expected),
            "{current}: {result:?}"
        );
    }
}

/// 現在版しかなくても公開日を確かめ、最新と公開直後を区別する。
#[tokio::test]
async fn go_proxy_checks_current_tag_when_there_is_no_update() {
    for (status, expected_date, expected_reason) in [
        (
            "200 OK\r\nLast-Modified: Thu, 01 Jan 2026 00:00:00 GMT\r\n",
            "2026-01-01T00:00:00Z",
            SkipReason::AlreadyLatest,
        ),
        (
            "200 OK\r\nLast-Modified: Thu, 29 Jan 2026 00:00:00 GMT\r\n",
            "2026-01-29T00:00:00Z",
            SkipReason::CurrentVersionTooRecent,
        ),
    ] {
        let (base, requests) = crate::test_support::http::serve_responses(vec![
            ("GET /example.com/mod/@v/list ", "200 OK\r\n", "v1.0.0\n"),
            (
                "GET /example.com/mod/@v/v1.0.0.mod ",
                status,
                "module example.com/mod\n",
            ),
            (
                "GET /example.com/mod/@v/v1.0.0.info ",
                "200 OK\r\n",
                r#"{"Version":"v1.0.0","Time":"2025-12-01T00:00:00Z"}"#,
            ),
        ]);
        let dir = TempDir::new().unwrap();
        let orchestrator =
            Orchestrator::new(make_args_with_path(dir.path(), &["--go", "--no-osv"])).unwrap();
        let adapter = GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base);
        let result = check_go_proxy(&orchestrator, &adapter, false).await;
        assert!(matches!(
            result,
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                released_at: None,
                ..
            }
        ));
        let result = check_go_proxy(&orchestrator, &adapter, true).await;
        let UpdateResult::Skip {
            reason,
            released_at,
            ..
        } = result
        else {
            panic!("expected a skip, got {result:?}");
        };
        assert_eq!(reason, expected_reason);
        assert_eq!(released_at, Some(expected_date.parse().unwrap()));
        requests.join().unwrap();
    }
}

/// 新しいタグは proxy での公開が最近。その次は OSV で除外される。
/// 一覧取得時に読んだ .mod は再取得せず、更新候補に届いたらそこで止める。
#[tokio::test]
async fn go_proxy_resolves_candidate_dates_through_osv_fallback() {
    let old = "200 OK\r\nLast-Modified: Thu, 01 Jan 2026 00:00:00 GMT\r\n";
    let recent = "200 OK\r\nLast-Modified: Thu, 29 Jan 2026 00:00:00 GMT\r\n";
    let (base, requests) = crate::test_support::http::serve_responses(vec![
        (
            "GET /example.com/mod/@v/list ",
            "200 OK\r\n",
            "v1.0.0\nv1.1.0\nv1.2.0\nv1.3.0\nv1.4.0\nv1.5.0-rc.1\n",
        ),
        (
            "GET /example.com/mod/@v/v1.4.0.mod ",
            recent,
            "module example.com/mod\n",
        ),
        (
            "GET /example.com/mod/@v/v1.4.0.info ",
            "200 OK\r\n",
            r#"{"Version":"v1.4.0","Time":"2025-12-01T00:00:00Z"}"#,
        ),
        (
            "GET /example.com/mod/@v/v1.3.0.info ",
            "200 OK\r\n",
            r#"{"Version":"v1.3.0","Time":"2025-12-01T00:00:00Z"}"#,
        ),
        (
            "GET /example.com/mod/@v/v1.3.0.mod ",
            old,
            "module example.com/mod\n",
        ),
        (
            "GET /example.com/mod/@v/v1.2.0.info ",
            "200 OK\r\n",
            r#"{"Version":"v1.2.0","Time":"2025-12-01T00:00:00Z"}"#,
        ),
        (
            "GET /example.com/mod/@v/v1.2.0.mod ",
            old,
            "module example.com/mod\n",
        ),
    ]);
    let dir = TempDir::new().unwrap();
    let mut orchestrator =
        Orchestrator::new(make_args_with_path(dir.path(), &["--go", "--no-osv"])).unwrap();
    let adapter = GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base);

    // --no-age では版の一覧と撤回情報だけで決まる。
    let result = check_go_proxy(&orchestrator, &adapter, false).await;
    assert!(
        matches!(&result, UpdateResult::Update { new_version, released_at: None, .. } if new_version == "v1.4.0"),
        "{result:?}"
    );

    orchestrator.osv_checker = Some(OsvChecker::mock(&[
        (
            "v1.3.0",
            Ok(OsvCheck::Vulnerable(vec!["TEST-ADVISORY".into()])),
        ),
        ("v1.2.0", Ok(OsvCheck::Safe)),
    ]));
    // 同じ実行での再確認では版の一覧も公開日もキャッシュから得る。
    for _ in 0..2 {
        let result = check_go_proxy(&orchestrator, &adapter, true).await;
        let UpdateResult::Update {
            new_version,
            released_at,
            osv_skipped,
            osv_checked,
            ..
        } = result
        else {
            panic!("expected a safe Go update, got {result:?}");
        };
        assert_eq!(new_version, "v1.2.0");
        assert_eq!(
            released_at,
            Some(
                "2026-01-01T00:00:00Z"
                    .parse::<chrono::DateTime<chrono::Utc>>()
                    .unwrap()
            )
        );
        assert_eq!(osv_skipped, ["v1.3.0 (TEST-ADVISORY)"]);
        assert!(osv_checked);
    }
    requests.join().unwrap();
}

/// GitHub のレート制限向けの 5 回上限は Go に適用しない。
#[tokio::test]
async fn go_proxy_can_skip_five_undated_versions_and_use_the_sixth() {
    let base = crate::test_support::http::serve_routes(vec![
        (
            "/example.com/mod/@v/list",
            "200 OK\r\n",
            "v1.0.1\nv1.0.2\nv1.0.3\nv1.0.4\nv1.0.5\nv1.0.6\n",
        ),
        (
            "/example.com/mod/@v/v1.0.6.mod",
            "200 OK\r\n",
            "module example.com/mod\n",
        ),
        (
            "/example.com/mod/@v/v1.0.1.info",
            "200 OK\r\n",
            r#"{"Version":"v1.0.1","Time":"2025-12-01T00:00:00Z"}"#,
        ),
        (
            "/example.com/mod/@v/v1.0.1.mod",
            "200 OK\r\nLast-Modified: Thu, 01 Jan 2026 00:00:00 GMT\r\n",
            "module example.com/mod\n",
        ),
    ]);
    let dir = TempDir::new().unwrap();
    let orchestrator =
        Orchestrator::new(make_args_with_path(dir.path(), &["--go", "--no-osv"])).unwrap();
    let adapter = GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base);
    let result = check_go_proxy(&orchestrator, &adapter, true).await;
    assert!(
        matches!(&result, UpdateResult::Update { new_version, .. } if new_version == "v1.0.1"),
        "{result:?}"
    );
}

/// GitHub のタグの代わり。一覧には日付が無く、公開日は版ごとに返す
/// (`None` は Release の公開日が無い版)。問い合わせた版を記録する。
struct DatedTagsAdapter {
    dates: Vec<(&'static str, Option<i64>)>,
    now: chrono::DateTime<chrono::Utc>,
    lookups: std::sync::Mutex<Vec<String>>,
    fail: bool,
}

#[async_trait]
impl RegistryAdapter for DatedTagsAdapter {
    fn language(&self) -> Language {
        Language::Swift
    }

    fn registry_name(&self) -> &'static str {
        "GitHub Tags"
    }

    async fn fetch_versions(
        &self,
        _package: &str,
    ) -> Result<Vec<VersionInfo>, crate::error::RegistryError> {
        Ok(self
            .dates
            .iter()
            .map(|(version, _)| VersionInfo::undated(*version))
            .collect())
    }

    async fn fetch_release_date(
        &self,
        _package: &str,
        version: &str,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, crate::error::RegistryError> {
        self.lookups.lock().unwrap().push(version.to_string());
        if self.fail {
            return Err(crate::error::RegistryError::RateLimitExceeded {
                registry: "GitHub Tags".into(),
            });
        }
        Ok(self
            .dates
            .iter()
            .find(|(candidate, _)| *candidate == version)
            .and_then(|(_, days)| *days)
            .map(|days| self.now - chrono::Duration::days(days)))
    }
}

/// `from: "1.0.0"` で宣言した GitHub の Swift の依存
fn swift_dependency(name: &str) -> Dependency {
    Dependency::production(
        name,
        crate::domain::VersionSpec::new(crate::domain::VersionSpecKind::Caret, "1.0.0", "1.0.0"),
        Language::Swift,
    )
}

/// Swift の公開日の取得の 1 組
struct SwiftDateCase {
    /// 版と公開からの日数 (`None` は公開日の無い版)
    dates: Vec<(&'static str, Option<i64>)>,
    exempt: bool,
    age: bool,
    max_change: Option<crate::domain::ChangeLevel>,
    expected: &'static str,
    /// 問い合わせる版 (順)
    lookups: Vec<&'static str>,
}

impl SwiftDateCase {
    fn new(dates: &[(&'static str, Option<i64>)], expected: &'static str) -> Self {
        Self {
            dates: dates.to_vec(),
            exempt: false,
            age: true,
            max_change: None,
            expected,
            lookups: Vec::new(),
        }
    }

    fn lookups(mut self, lookups: &[&'static str]) -> Self {
        self.lookups = lookups.to_vec();
        self
    }
}

/// Issue #59: Swift の依存は、age が有効なら judge が選ぶ順に公開日を取得し、
/// 期間を満たす版に当たったら止める。公開日の無い版は候補にしない。
#[tokio::test]
async fn swift_release_dates_are_fetched_newest_first_until_one_passes_age() {
    let unknown: Vec<(&str, Option<i64>)> = ["1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0"]
        .into_iter()
        .map(|version| (version, None))
        .collect();
    let cases = vec![
        // 最新は 3 日前なので、期間を満たす次の版で止まる (それより古い版は問い合わせない)
        SwiftDateCase::new(
            &[("1.0.0", Some(90)), ("1.1.0", Some(30)), ("1.2.0", Some(3))],
            "update 1.1.0",
        )
        .lookups(&["1.2.0", "1.1.0"]),
        // 最新の公開日が分からなくても、期間を満たす次の版へ進む
        SwiftDateCase::new(
            &[("1.0.0", Some(90)), ("1.1.0", Some(30)), ("1.2.0", None)],
            "update 1.1.0",
        )
        .lookups(&["1.2.0", "1.1.0"]),
        // どれも公開日が分からない
        SwiftDateCase::new(
            &[("1.0.0", Some(90)), ("1.1.0", None), ("1.2.0", None)],
            "release date unavailable for 1.2.0",
        )
        .lookups(&["1.2.0", "1.1.0"]),
        // どれも期間内
        SwiftDateCase::new(
            &[("1.0.0", Some(90)), ("1.1.0", Some(2)), ("1.2.0", Some(1))],
            "no suitable version",
        )
        .lookups(&["1.2.0", "1.1.0"]),
        // 公開者の例外と age の無効では、公開日を取りに行かない
        SwiftDateCase {
            exempt: true,
            ..SwiftDateCase::new(&[("1.0.0", Some(90)), ("1.2.0", Some(1))], "update 1.2.0")
        },
        SwiftDateCase {
            age: false,
            ..SwiftDateCase::new(&[("1.0.0", Some(90)), ("1.2.0", Some(1))], "update 1.2.0")
        },
        // 上限の 5 回目で期間を満たす版に当たる
        SwiftDateCase::new(
            &[
                ("1.0.0", Some(90)),
                ("1.1.0", Some(30)),
                ("1.2.0", None),
                ("1.3.0", None),
                ("1.4.0", None),
                ("1.5.0", None),
            ],
            "update 1.1.0",
        )
        .lookups(&["1.5.0", "1.4.0", "1.3.0", "1.2.0", "1.1.0"]),
        // ちょうど 5 件の候補をすべて確かめ、どれも公開日が分からない
        SwiftDateCase::new(
            &[&[("1.0.0", Some(90))][..], &unknown].concat(),
            "release date unavailable for 1.5.0",
        )
        .lookups(&["1.5.0", "1.4.0", "1.3.0", "1.2.0", "1.1.0"]),
        // 取得の上限に達したら、確かめていない版を示して止める
        SwiftDateCase::new(
            &[
                ("1.0.0", Some(90)),
                ("1.1.0", Some(30)),
                ("1.2.0", None),
                ("1.3.0", None),
                ("1.4.0", None),
                ("1.5.0", None),
                ("1.6.0", None),
            ],
            "release date lookup limit reached; 1.1.0 and older not checked",
        )
        .lookups(&["1.6.0", "1.5.0", "1.4.0", "1.3.0", "1.2.0"]),
        // `--max-change` の内側が期間内なら、外側の版を現在版に近い順に確かめ、
        // 期間を満たす版があれば `--max-change` で止まったと報告する
        SwiftDateCase {
            max_change: Some(crate::domain::ChangeLevel::Patch),
            ..SwiftDateCase::new(
                &[
                    ("1.0.0", Some(90)),
                    ("1.0.1", Some(2)),
                    ("1.1.0", Some(30)),
                    ("2.0.0", Some(1)),
                ],
                "limited by --max-change=patch",
            )
            .lookups(&["1.0.1", "1.1.0"])
        },
        // 更新幅の外側で上限に達した場合は、範囲内の版を未確認扱いにしない。
        SwiftDateCase {
            max_change: Some(crate::domain::ChangeLevel::Patch),
            ..SwiftDateCase::new(
                &[
                    ("1.0.0", Some(90)),
                    ("1.0.1", Some(2)),
                    ("1.1.0", Some(2)),
                    ("1.2.0", Some(2)),
                    ("1.3.0", Some(2)),
                    ("1.4.0", Some(2)),
                    ("1.5.0", Some(30)),
                ],
                "no suitable version",
            )
            .lookups(&["1.0.1", "1.1.0", "1.2.0", "1.3.0", "1.4.0"])
        },
    ];
    let dir = TempDir::new().unwrap();
    let orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &["--swift"])).unwrap();
    let now = chrono::Utc::now();
    for (index, case) in cases.into_iter().enumerate() {
        let adapter = DatedTagsAdapter {
            dates: case.dates.clone(),
            now,
            lookups: std::sync::Mutex::new(Vec::new()),
            fail: false,
        };
        let mut filter = UpdateFilter::new();
        if case.age {
            filter = filter.with_min_age(Duration::from_secs(14 * 86400));
        }
        if case.exempt {
            filter.age_exempt.github = vec!["owner".into()];
        }
        if let Some(level) = case.max_change {
            filter = filter.with_max_change(level);
        }
        let judge = UpdateJudge::with_time(filter, now);
        // 版と公開日のキャッシュは実行全体で共有されるので、組ごとに名前を変える
        let dep = swift_dependency(&format!("owner/library{index}"));
        let result = orchestrator
            .process_one_dependency(
                dep,
                &dir.path().join("Package.swift"),
                &adapter,
                &judge,
                None,
                None,
            )
            .await
            .outcome;
        let outcome = match &result {
            UpdateResult::Update { new_version, .. } => format!("update {new_version}"),
            UpdateResult::Skip { reason, .. } => reason.to_string(),
        };
        assert_eq!(outcome, case.expected, "{:?}", case.dates);
        assert_eq!(
            *adapter.lookups.lock().unwrap(),
            case.lookups,
            "{:?} {}",
            case.dates,
            case.expected
        );
        // 選んだ版の公開日を表示に使う
        if let UpdateResult::Update {
            released_at,
            new_version,
            ..
        } = &result
            && case.age
            && !case.exempt
        {
            let days = case
                .dates
                .iter()
                .find(|(version, _)| version == new_version)
                .and_then(|(_, days)| *days)
                .unwrap();
            assert_eq!(*released_at, Some(now - chrono::Duration::days(days)));
        }
    }

    // この実行で既に分かった公開日は問い合わせの回数に数えない。上限より多くの版が
    // 解決済みでも、期間を満たす版まで進める
    let adapter = DatedTagsAdapter {
        dates: vec![
            ("1.0.0", Some(90)),
            ("1.1.0", Some(30)),
            ("1.2.0", None),
            ("1.3.0", None),
            ("1.4.0", None),
            ("1.5.0", None),
            ("1.6.0", None),
        ],
        now,
        lookups: std::sync::Mutex::new(Vec::new()),
        fail: false,
    };
    for version in ["1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0", "1.6.0"] {
        orchestrator
            .versions
            .release_date(&adapter, "owner/cached", version)
            .await
            .unwrap();
    }
    adapter.lookups.lock().unwrap().clear();
    let judge = UpdateJudge::with_time(
        UpdateFilter::new().with_min_age(Duration::from_secs(14 * 86400)),
        now,
    );
    let result = orchestrator
        .process_one_dependency(
            swift_dependency("owner/cached"),
            &dir.path().join("Package.swift"),
            &adapter,
            &judge,
            None,
            None,
        )
        .await;
    assert!(
        matches!(&result.outcome, UpdateResult::Update { new_version, .. } if new_version == "1.1.0"),
        "{:?}",
        result.outcome
    );
    assert!(adapter.lookups.lock().unwrap().is_empty());

    // 取得の失敗は公開日不明にせず、取得の失敗として報告する
    let adapter = DatedTagsAdapter {
        dates: vec![("1.0.0", Some(90)), ("1.1.0", Some(30))],
        now,
        lookups: std::sync::Mutex::new(Vec::new()),
        fail: true,
    };
    let judge = UpdateJudge::with_time(
        UpdateFilter::new().with_min_age(Duration::from_secs(14 * 86400)),
        now,
    );
    let result = orchestrator
        .process_one_dependency(
            swift_dependency("owner/failing"),
            &dir.path().join("Package.swift"),
            &adapter,
            &judge,
            None,
            None,
        )
        .await;
    assert!(result.fetch_error.is_some());
    assert!(matches!(
        result.outcome,
        UpdateResult::Skip {
            reason: SkipReason::FetchFailed(_),
            ..
        }
    ));
}

#[tokio::test]
async fn limited_maven_releases_need_no_date_when_the_reason_is_known() {
    let dir = TempDir::new().unwrap();
    let now = chrono::Utc::now();
    let dep = Dependency::production(
        "example:library",
        crate::domain::VersionSpec::new(VersionSpecKind::Exact, "1.0.0", "1.0.0"),
        Language::Java,
    );
    for age_enabled in [false, true] {
        let orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &["--java"])).unwrap();
        let adapter = DatedMavenAdapter {
            calls: AtomicUsize::new(0),
            now,
        };
        let mut filter = UpdateFilter::new()
            .with_include_pinned(true)
            .with_max_change(ChangeLevel::Minor);
        let mut versions = ["1.0.0", "2.0.0", "3.0.0"].map(VersionInfo::undated);
        if age_enabled {
            // 再判定時は、確認済みの 2.0.0 だけで更新幅による見送りが確定する。
            filter = filter.with_min_age(Duration::from_secs(7 * 86400));
            versions[1].released_at = Some(now - chrono::Duration::days(30));
        }
        let judge = UpdateJudge::with_time(filter, now);
        let resolved = orchestrator
            .resolve_java_release_dates(&dep, &adapter, &judge, versions.to_vec())
            .await
            .unwrap();
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
        assert!(matches!(
            judge.judge(&dep, &resolved),
            UpdateResult::Skip {
                reason: SkipReason::ChangeLevelLimited(ChangeLevel::Minor),
                ..
            }
        ));
    }
}

#[tokio::test]
async fn young_maven_major_does_not_trigger_max_change_warning() {
    let dir = TempDir::new().unwrap();
    let orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &["--java"])).unwrap();
    let now = chrono::Utc::now();
    let adapter = DatedMavenAdapter {
        calls: AtomicUsize::new(0),
        now,
    };
    let judge = UpdateJudge::with_time(
        UpdateFilter::new()
            .with_include_pinned(true)
            .with_min_age(Duration::from_secs(14 * 86400))
            .with_max_change(crate::domain::ChangeLevel::Minor),
        now,
    );
    let dep = Dependency::new(
        "example:library",
        crate::domain::VersionSpec::new(crate::domain::VersionSpecKind::Exact, "3.0.0", "3.0.0"),
        false,
        Language::Java,
    );
    let versions = ["3.0.0", "4.0.0"].map(VersionInfo::undated).to_vec();
    let resolved = orchestrator
        .resolve_java_release_dates(&dep, &adapter, &judge, versions)
        .await
        .unwrap();
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        judge.judge(&dep, &resolved),
        UpdateResult::Skip {
            reason: SkipReason::AlreadyLatest,
            ..
        }
    ));
}

#[tokio::test]
async fn current_maven_release_age_is_confirmed_only_in_verbose_output() {
    use crate::domain::{VersionSpec, VersionSpecKind};
    use chrono::TimeZone;
    let now = chrono::Utc.with_ymd_and_hms(2024, 6, 1, 12, 0, 0).unwrap();
    let dir = TempDir::new().unwrap();
    let dep = Dependency::new(
        "example:library",
        VersionSpec::new(VersionSpecKind::Exact, "3.0.0", "3.0.0"),
        false,
        Language::Java,
    );
    let judge = UpdateJudge::with_time(
        UpdateFilter::new()
            .with_include_pinned(true)
            .with_min_age(Duration::from_secs(7 * 86400)),
        now,
    );
    for verbose in [false, true] {
        let args = if verbose {
            vec!["--java", "--include-pinned", "--verbose"]
        } else {
            vec!["--java", "--include-pinned"]
        };
        let orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &args)).unwrap();
        let adapter = DatedMavenAdapter {
            calls: AtomicUsize::new(0),
            now,
        };
        let versions = vec![
            VersionInfo::new("1.0.0", now - chrono::Duration::days(30)),
            VersionInfo::undated("3.0.0"),
        ];
        let resolved = orchestrator
            .resolve_java_release_dates(&dep, &adapter, &judge, versions)
            .await
            .unwrap();
        assert_eq!(adapter.calls.load(Ordering::SeqCst), usize::from(verbose));
        let expected = if verbose {
            SkipReason::CurrentVersionTooRecent
        } else {
            SkipReason::AlreadyLatest
        };
        let result = judge.judge(&dep, &resolved);
        assert!(
            matches!(&result, UpdateResult::Skip { reason, released_at, .. } if *reason == expected && *released_at == verbose.then_some(now - chrono::Duration::days(1))),
            "verbose={verbose}: {result:?}"
        );
        // Gradle の順序では、単一のリリースと断定できない別表記が同値になる場合がある。
        let alias = Dependency::new(
            "example:library",
            VersionSpec::new(VersionSpecKind::Exact, "3-0-0", "3-0-0"),
            false,
            Language::Java,
        );
        let resolved = orchestrator
            .resolve_java_release_dates(
                &alias,
                &adapter,
                &judge,
                vec![
                    VersionInfo::new("1.0.0", now - chrono::Duration::days(30)),
                    VersionInfo::undated("3.0.0"),
                ],
            )
            .await
            .unwrap();
        assert_eq!(adapter.calls.load(Ordering::SeqCst), usize::from(verbose));
        assert!(matches!(
            judge.judge(&alias, &resolved),
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                released_at: None,
                ..
            }
        ));
    }
}

#[tokio::test]
async fn current_maven_release_date_prefers_exact_spelling_before_aliases() {
    use crate::domain::{VersionSpec, VersionSpecKind};
    use chrono::TimeZone;
    let now = chrono::Utc.with_ymd_and_hms(2024, 6, 1, 12, 0, 0).unwrap();
    let old_date = now - chrono::Duration::days(30);
    let current_date = now - chrono::Duration::days(1);
    let dir = TempDir::new().unwrap();
    let judge = UpdateJudge::with_time(
        UpdateFilter::new()
            .with_include_pinned(true)
            .with_min_age(Duration::from_secs(7 * 86400)),
        now,
    );
    let dep = Dependency::new(
        "example:library",
        VersionSpec::new(VersionSpecKind::Exact, "3.0.0", "3.0.0"),
        false,
        Language::Java,
    );
    for (spellings, known_exact_date) in [
        (vec!["3-0-0", "3.0.0"], None),
        (vec!["3.0.0", "3-0-0"], None),
        (vec!["3-0-0"], None),
        (vec!["3.0.0"], None),
        (vec!["3-0-0", "3.0.0"], Some(old_date)),
        (vec!["3-0-0", "3.0.0"], Some(current_date)),
    ] {
        for verbose in [false, true] {
            let args = if verbose {
                vec!["--java", "--include-pinned", "--verbose"]
            } else {
                vec!["--java", "--include-pinned"]
            };
            let orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &args)).unwrap();
            let adapter = DatedMavenAdapter {
                calls: AtomicUsize::new(0),
                now,
            };
            let mut versions = vec![VersionInfo::new("1.0.0", old_date)];
            versions.extend(spellings.iter().map(|spelling| {
                VersionInfo::with_released_at(
                    *spelling,
                    if *spelling == "3.0.0" {
                        known_exact_date
                    } else {
                        None
                    },
                )
            }));
            let resolved = orchestrator
                .resolve_java_release_dates(&dep, &adapter, &judge, versions)
                .await
                .unwrap();
            let expected_date = known_exact_date
                .or_else(|| (verbose && spellings.contains(&"3.0.0")).then_some(current_date));
            let expected_reason = if expected_date == Some(current_date) {
                SkipReason::CurrentVersionTooRecent
            } else {
                SkipReason::AlreadyLatest
            };
            let result = judge.judge(&dep, &resolved);
            assert!(
                matches!(&result, UpdateResult::Skip { reason, released_at, .. } if *reason == expected_reason && *released_at == expected_date),
                "verbose={verbose}, spellings={spellings:?}: {result:?}"
            );
            assert_eq!(
                adapter.calls.load(Ordering::SeqCst),
                usize::from(verbose && known_exact_date.is_none()),
                "verbose={verbose}, spellings={spellings:?}"
            );
            if spellings.contains(&"3.0.0") {
                assert!(
                    resolved
                        .iter()
                        .filter(|info| info.version == "3-0-0")
                        .all(|info| info.released_at.is_none())
                );
            }
        }
    }

    // exact 以外の指定では、verbose 表示だけを理由に現在版の公開日を取得しない。
    let orchestrator =
        Orchestrator::new(make_args_with_path(dir.path(), &["--java", "--verbose"])).unwrap();
    let adapter = DatedMavenAdapter {
        calls: AtomicUsize::new(0),
        now,
    };
    for (kind, raw) in [
        (VersionSpecKind::Caret, "^3.0.0"),
        (VersionSpecKind::Range, ">=3.0.0, <4.0.0"),
    ] {
        let dep = Dependency::new(
            "example:library",
            VersionSpec::new(kind, raw, "3.0.0"),
            false,
            Language::Java,
        );
        let resolved = orchestrator
            .resolve_java_release_dates(
                &dep,
                &adapter,
                &judge,
                vec![VersionInfo::undated("3-0-0"), VersionInfo::undated("3.0.0")],
            )
            .await
            .unwrap();
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
        assert!(matches!(
            judge.judge(&dep, &resolved),
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                released_at: None,
                ..
            }
        ));
    }
}

#[tokio::test]
async fn current_release_age_skip_returns_from_osv_without_a_query() {
    use crate::domain::{VersionSpec, VersionSpecKind};
    use chrono::TimeZone;
    let now = chrono::Utc.with_ymd_and_hms(2024, 6, 1, 12, 0, 0).unwrap();
    let dir = TempDir::new().unwrap();
    let mut orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &["--rust"])).unwrap();
    let dep = Dependency::new(
        "library",
        VersionSpec::new(VersionSpecKind::Caret, "^3.0.0", "3.0.0").with_prefix("^"),
        false,
        Language::Rust,
    );
    let judge = UpdateJudge::with_time(
        UpdateFilter::new().with_min_age(Duration::from_secs(7 * 86400)),
        now,
    );
    let current_date = now - chrono::Duration::days(2);
    let mut versions = vec![
        VersionInfo::new("2.0.0", now - chrono::Duration::days(30)),
        VersionInfo::new("3.0.0", current_date),
        VersionInfo::new("3.0.1", now - chrono::Duration::days(30)),
    ];
    assert!(
        matches!(judge.judge(&dep, &versions), UpdateResult::Update { new_version, .. } if new_version == "3.0.1")
    );
    // フォールバックのループでは、拒否した候補を外してから再判定する。
    versions.retain(|info| {
        compare_dependency_versions(&dep, &info.version, "3.0.1") != std::cmp::Ordering::Equal
    });
    assert!(matches!(
        judge.judge(&dep, &versions),
        UpdateResult::Skip {
            reason: SkipReason::CurrentVersionTooRecent,
            ..
        }
    ));
    let adapter = DatedMavenAdapter {
        calls: AtomicUsize::new(0),
        now,
    };
    orchestrator.osv_checker = Some(OsvChecker::mock(&[]));
    let fetched = FetchedVersions {
        dep,
        versions: Arc::new(versions),
        initial: None,
        requires_python: None,
    };
    let result = orchestrator
        .judge_fetched(fetched, &adapter, &judge, None, None)
        .await;
    assert!(matches!(result.outcome, UpdateResult::Skip {
        reason: SkipReason::CurrentVersionTooRecent,
        released_at: Some(date), ..
    } if date == current_date));
    assert!(result.fetch_error.is_none());
    assert!(result.osv_warnings.is_empty());
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
}
