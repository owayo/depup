//! OSV.dev API による脆弱性チェック
//!
//! 候補バージョンを <https://api.osv.dev/v1/query> に問い合わせ、
//! 既知の脆弱性が報告されていないか判定する。
//!
//! API はパブリックで、認証トークンは不要。

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;

mod policy;
pub(crate) use policy::Assessment;
pub use policy::{Advisory, AdvisoryGroup, RiskTradeoff, Severity};

/// 照会の結果を (エコシステム, 名前, 版) ごとに持つ。同じ版を同時に問い合わせたときは
/// 先の照会を待ち、POST を 1 回にまとめる。成功した結果 (脆弱性なしの空も) だけを覚え、
/// 失敗は覚えないので、次の呼び出しが問い合わせ直す。
type AdvisoryCache =
    std::collections::HashMap<(String, String, String), Arc<tokio::sync::OnceCell<Vec<Advisory>>>>;
#[cfg(test)]
type MockAdvisories = std::collections::HashMap<String, Result<Vec<Advisory>, String>>;

/// OSV.dev API のエンドポイント
const OSV_QUERY_URL: &str = "https://api.osv.dev/v1/query";

/// API 呼び出しのタイムアウト
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// TCP 接続確立のタイムアウト
///
/// 全体タイムアウトとは別に接続確立だけを短く切り、経路が塞がれている環境で
/// 依存 1 件ごとに `REQUEST_TIMEOUT` いっぱい待たされるのを防ぐ。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// 単一バージョンの脆弱性チェッカ。
///
/// `reqwest::Client` を共有して keep-alive を効かせる。
#[derive(Debug, Clone)]
pub struct OsvChecker {
    client: Arc<Client>,
    /// 照会の宛先 (テストでは手元のサーバへ向ける)
    query_url: Arc<str>,
    cache: Arc<tokio::sync::Mutex<AdvisoryCache>>,
    #[cfg(test)]
    mock_versions: Option<Arc<MockAdvisories>>,
}

#[derive(Debug, Serialize)]
struct OsvPackageRef<'a> {
    name: &'a str,
    ecosystem: &'a str,
}

#[derive(Debug, Serialize)]
struct OsvQuery<'a> {
    package: OsvPackageRef<'a>,
    version: &'a str,
}

#[derive(Debug, Deserialize)]
struct OsvVuln {
    #[serde(default)]
    id: String,
    #[serde(default)]
    aliases: serde_json::Value,
    #[serde(default)]
    severity: serde_json::Value,
    #[serde(default)]
    affected: serde_json::Value,
    #[serde(default)]
    database_specific: serde_json::Value,
    #[serde(default)]
    withdrawn: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct OsvResponse {
    #[serde(default)]
    vulns: Vec<OsvVuln>,
}

impl OsvResponse {
    /// 判定に使う脆弱性の一覧にする。取り下げた記録と、RustSec の informational な記録は数えない。
    fn into_advisories(self, ecosystem: &str, name: &str) -> Vec<Advisory> {
        self.vulns
            .into_iter()
            .filter(|record| record.withdrawn.is_none() && !record.informational(ecosystem, name))
            .map(|record| record.into_advisory(ecosystem, name))
            .collect()
    }
}

impl OsvVuln {
    /// RustSec の informational な勧告 (`unmaintained`・`unsound`・`notice` など) か。
    ///
    /// RustSec は、保守の終了・健全性の問題・告知を脆弱性と分けて informational とし、
    /// OSV では affected の `database_specific.informational` に種類を入れる。修正版の無い
    /// 告知は全版に付くので、脆弱性として数えると、どの版へも更新できないうえに、候補を
    /// 1 版ずつ問い合わせることになる (#240)。同じ問題を脆弱性として登録した別の
    /// データベース (GHSA など) の記録は、別の要素として返るので、そちらで判定する。
    /// 問い合わせたパッケージの affected で判定し、一致するものが無ければ全体で判定する。
    fn informational(&self, ecosystem: &str, name: &str) -> bool {
        let entries: Vec<_> = self.affected.as_array().into_iter().flatten().collect();
        let matching: Vec<_> = entries
            .iter()
            .copied()
            .filter(|affected| Self::is_package(affected, ecosystem, name))
            .collect();
        let considered = if matching.is_empty() {
            entries
        } else {
            matching
        };
        considered.iter().any(|affected| {
            affected
                .pointer("/database_specific/informational")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|kind| !kind.trim().is_empty())
        })
    }

    fn is_package(affected: &serde_json::Value, ecosystem: &str, name: &str) -> bool {
        affected
            .pointer("/package/ecosystem")
            .and_then(serde_json::Value::as_str)
            == Some(ecosystem)
            && affected
                .pointer("/package/name")
                .and_then(serde_json::Value::as_str)
                == Some(name)
    }

    fn into_advisory(self, ecosystem: &str, name: &str) -> Advisory {
        let ratings = |value: &serde_json::Value| -> Vec<policy::RawSeverity> {
            value
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| {
                    Some(policy::RawSeverity {
                        kind: value.get("type")?.as_str()?.into(),
                        score: value.get("score")?.as_str()?.into(),
                    })
                })
                .collect()
        };
        let package_ratings: Vec<_> = self
            .affected
            .as_array()
            .into_iter()
            .flatten()
            .filter(|affected| Self::is_package(affected, ecosystem, name))
            .flat_map(|affected| ratings(&affected["severity"]))
            .collect();
        let severity = if package_ratings.is_empty() {
            policy::severity(
                self.database_specific
                    .get("severity")
                    .and_then(serde_json::Value::as_str),
                &ratings(&self.severity),
            )
        } else {
            policy::severity(None, &package_ratings)
        };
        Advisory {
            id: self.id,
            aliases: self
                .aliases
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect(),
            severity,
        }
    }
}

/// 単一の脆弱性チェック結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OsvCheck {
    /// 既知の脆弱性なし
    Safe,
    /// 既知の脆弱性あり (1 件以上の ID を保持)
    Vulnerable(Vec<String>),
}

enum AssessmentPolicy {
    Candidate { allow_tradeoff: bool },
    FinalLock { allow_tradeoff: bool },
}

impl OsvChecker {
    /// 新しいチェッカを構築する。
    ///
    /// 失敗時はクライアントが組み立てられなかったエラーを返す。
    pub fn new() -> Result<Self, String> {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(concat!("depup/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("failed to build OSV HTTP client: {}", e))?;
        Ok(Self {
            client: Arc::new(client),
            query_url: OSV_QUERY_URL.into(),
            cache: Arc::new(tokio::sync::Mutex::new(AdvisoryCache::new())),
            #[cfg(test)]
            mock_versions: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn mock(versions: &[(&str, Result<OsvCheck, String>)]) -> Self {
        Self::mock_advisories(
            &versions
                .iter()
                .map(|(version, answer)| {
                    (
                        *version,
                        answer.clone().map(|check| match check {
                            OsvCheck::Safe => Vec::new(),
                            OsvCheck::Vulnerable(ids) => {
                                if ids.is_empty() {
                                    vec![Advisory {
                                        id: String::new(),
                                        aliases: Vec::new(),
                                        severity: Severity::Unknown,
                                    }]
                                } else {
                                    ids.into_iter()
                                        .map(|id| Advisory {
                                            id,
                                            aliases: Vec::new(),
                                            severity: Severity::Unknown,
                                        })
                                        .collect()
                                }
                            }
                        }),
                    )
                })
                .collect::<Vec<_>>(),
        )
    }

    #[cfg(test)]
    pub(crate) fn mock_advisories(versions: &[(&str, Result<Vec<Advisory>, String>)]) -> Self {
        let mut checker = Self::new().unwrap();
        checker.mock_versions = Some(Arc::new(
            versions
                .iter()
                .map(|(v, answer)| (v.to_string(), answer.clone()))
                .collect(),
        ));
        checker
    }

    /// 照会の宛先を手元のサーバへ向けたチェッカ。
    #[cfg(test)]
    fn with_query_url(url: &str) -> Self {
        let mut checker = Self::new().unwrap();
        checker.query_url = url.into();
        checker
    }

    /// `name @ version` が `ecosystem` 上で脆弱と判定されるかを返す。
    ///
    /// API 呼び出しに失敗した場合はエラーメッセージを返す
    /// (呼び出し側で「チェックスキップ」とするかは判断)。
    pub async fn check(
        &self,
        ecosystem: &str,
        name: &str,
        version: &str,
    ) -> Result<OsvCheck, String> {
        let records = self.advisories(ecosystem, name, version).await?;
        Ok(if records.is_empty() {
            OsvCheck::Safe
        } else {
            OsvCheck::Vulnerable(
                records
                    .into_iter()
                    .map(|record| record.id)
                    .filter(|id| !id.is_empty())
                    .collect(),
            )
        })
    }

    pub(crate) async fn advisories(
        &self,
        ecosystem: &str,
        name: &str,
        version: &str,
    ) -> Result<Vec<Advisory>, String> {
        #[cfg(test)]
        if let Some(versions) = &self.mock_versions {
            return versions.get(version).cloned().unwrap_or_else(|| {
                Err(format!(
                    "unexpected OSV query: {ecosystem}/{name}@{version}"
                ))
            });
        }
        let key = (ecosystem.to_owned(), name.to_owned(), version.to_owned());
        let entry = Arc::clone(self.cache.lock().await.entry(key).or_default());
        entry
            .get_or_try_init(|| self.query(ecosystem, name, version))
            .await
            .cloned()
    }

    /// OSV.dev に `name @ version` を問い合わせ、判定に使う脆弱性の一覧を返す。
    async fn query(
        &self,
        ecosystem: &str,
        name: &str,
        version: &str,
    ) -> Result<Vec<Advisory>, String> {
        let query = OsvQuery {
            package: OsvPackageRef { name, ecosystem },
            version,
        };

        let response = self
            .client
            .post(&*self.query_url)
            .json(&query)
            .send()
            .await
            .map_err(|e| format!("OSV request failed: {}", e))?;

        if !response.status().is_success() {
            return Err(format!("OSV returned status {}", response.status()));
        }

        let parsed: OsvResponse = response
            .json()
            .await
            .map_err(|e| format!("OSV response parse error: {}", e))?;

        Ok(parsed.into_advisories(ecosystem, name))
    }

    /// 複数版が共存する lock では、パッケージ全体の前後の集合を比べる。
    /// 古い版に問題が残っていれば、別の版を追加しただけで「解消」と数えない。
    pub(crate) async fn assess_versions(
        &self,
        ecosystem: &str,
        name: &str,
        before: &[String],
        after: &[String],
        allow_tradeoff: bool,
    ) -> Result<Assessment, String> {
        self.assess_version_sets(
            ecosystem,
            name,
            before,
            after,
            AssessmentPolicy::Candidate { allow_tradeoff },
        )
        .await
    }

    /// 最終 lock では、実行前の版だけに問題が残る場合は更新を保持して報告する。
    pub(crate) async fn assess_lock_versions(
        &self,
        ecosystem: &str,
        name: &str,
        before: &[String],
        after: &[String],
        allow_tradeoff: bool,
    ) -> Result<Assessment, String> {
        self.assess_version_sets(
            ecosystem,
            name,
            before,
            after,
            AssessmentPolicy::FinalLock { allow_tradeoff },
        )
        .await
    }

    async fn assess_version_sets(
        &self,
        ecosystem: &str,
        name: &str,
        before: &[String],
        after: &[String],
        policy: AssessmentPolicy,
    ) -> Result<Assessment, String> {
        let (allow_tradeoff, final_lock) = match policy {
            AssessmentPolicy::Candidate { allow_tradeoff } => (allow_tradeoff, false),
            AssessmentPolicy::FinalLock { allow_tradeoff } => (allow_tradeoff, true),
        };
        let mut candidate = Vec::new();
        let mut affected_versions = Vec::new();
        for version in after {
            let records = self.advisories(ecosystem, name, version).await?;
            if !records.is_empty() {
                affected_versions.push(version.clone());
            }
            candidate.extend(records);
        }
        if candidate.is_empty() {
            return Ok(Assessment::Safe);
        }
        let mut baseline = Vec::new();
        if (allow_tradeoff || final_lock) && !before.is_empty() {
            for version in before {
                match self.advisories(ecosystem, name, version).await {
                    Ok(records) => baseline.extend(records),
                    Err(error) => {
                        return Ok(Assessment::Rejected {
                            advisories: candidate,
                            affected_versions,
                            baseline_error: Some(error),
                        });
                    }
                }
            }
            // 同じ advisory が既存版にあっても、新しく入った脆弱版にはこの例外を使わない。
            let retained = (final_lock
                && affected_versions
                    .iter()
                    .all(|version| before.contains(version)))
            .then(|| policy::retained(&baseline, &candidate))
            .flatten();
            if let Some(mut report) = retained {
                report.baseline_versions = before.to_vec();
                report.candidate_versions = after.to_vec();
                report.retained_versions = affected_versions;
                return Ok(Assessment::Tradeoff(report));
            }
            if allow_tradeoff && let Some(mut report) = policy::tradeoff(&baseline, &candidate) {
                report.baseline_versions = before.to_vec();
                report.candidate_versions = after.to_vec();
                return Ok(Assessment::Tradeoff(report));
            }
        }
        Ok(Assessment::Rejected {
            advisories: candidate,
            affected_versions,
            baseline_error: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn retained_lock_exception_requires_known_unchanged_affected_versions() {
        let advisory = Advisory {
            id: "EXISTING".into(),
            aliases: vec![],
            severity: Severity::High,
        };
        let checker = OsvChecker::mock_advisories(&[
            ("1.0.0", Ok(vec![advisory.clone()])),
            ("1.1.0", Ok(vec![])),
            ("1.2.0", Ok(vec![advisory])),
            ("0.9.0", Err("baseline unavailable".into())),
            ("1.3.0", Err("candidate unavailable".into())),
        ]);
        for before in [vec![], vec!["0.9.0".into()], vec!["1.1.0".into()]] {
            assert!(matches!(
                checker
                    .assess_lock_versions(
                        "npm",
                        "example",
                        &before,
                        &["1.0.0".into(), "1.1.0".into()],
                        true
                    )
                    .await
                    .unwrap(),
                Assessment::Rejected { .. }
            ));
        }
        assert!(matches!(
            checker
                .assess_lock_versions(
                    "npm",
                    "example",
                    &["1.0.0".into()],
                    &["1.0.0".into(), "1.2.0".into()],
                    true
                )
                .await
                .unwrap(),
            Assessment::Rejected { .. }
        ));
        assert!(
            checker
                .assess_lock_versions(
                    "npm",
                    "example",
                    &["1.0.0".into()],
                    &["1.0.0".into(), "1.3.0".into()],
                    true
                )
                .await
                .is_err()
        );
        // 候補の選択では、同じ脆弱性が残るだけの更新を引き続き拒否する。
        assert!(matches!(
            checker
                .assess_versions("npm", "example", &["1.0.0".into()], &["1.2.0".into()], true)
                .await
                .unwrap(),
            Assessment::Rejected { .. }
        ));
    }

    #[test]
    fn package_severity_overrides_top_level_and_malformed_metadata_stays_unknown() {
        let parsed: OsvVuln = serde_json::from_value(serde_json::json!({
            "id": "EXAMPLE", "database_specific": {"severity": "CRITICAL"},
            "affected": [{"package": {"ecosystem": "npm", "name": "example"},
                "severity": [{"type": "CVSS_V3", "score": "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:L/I:N/A:N"}]}]
        })).unwrap();
        assert_eq!(
            parsed.into_advisory("npm", "example").severity,
            Severity::Medium
        );
        let parsed: OsvVuln = serde_json::from_value(serde_json::json!({
            "id": "EXAMPLE", "aliases": {}, "severity": [{"type": 7, "score": null}],
            "database_specific": {"severity": []}
        }))
        .unwrap();
        assert_eq!(
            parsed.into_advisory("npm", "example").severity,
            Severity::Unknown
        );
    }

    #[tokio::test]
    async fn baseline_lookup_failure_never_grants_a_tradeoff() {
        let checker = OsvChecker::mock_advisories(&[
            ("1.0.0", Err("baseline unavailable".into())),
            (
                "1.1.0",
                Ok(vec![Advisory {
                    id: "NEW".into(),
                    aliases: vec![],
                    severity: Severity::Low,
                }]),
            ),
        ]);
        assert!(matches!(
            checker
                .assess_versions("npm", "example", &["1.0.0".into()], &["1.1.0".into()], true)
                .await
                .unwrap(),
            Assessment::Rejected {
                baseline_error: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn test_new_checker_succeeds() {
        let _ = OsvChecker::new().expect("HTTP client should build");
    }

    #[test]
    fn test_response_parse_empty_object() {
        // {} は脆弱性なしとして扱う
        let parsed: OsvResponse = serde_json::from_str("{}").unwrap();
        assert!(parsed.vulns.is_empty());
    }

    #[test]
    fn test_response_parse_empty_vulns_array() {
        let parsed: OsvResponse = serde_json::from_str(r#"{"vulns":[]}"#).unwrap();
        assert!(parsed.vulns.is_empty());
    }

    #[test]
    fn test_response_parse_with_vulns() {
        let json = r#"{"vulns":[{"id":"GHSA-xxxx-yyyy-zzzz"},{"id":"CVE-2024-12345"}]}"#;
        let parsed: OsvResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.vulns.len(), 2);
        assert_eq!(parsed.vulns[0].id, "GHSA-xxxx-yyyy-zzzz");
        assert_eq!(parsed.vulns[1].id, "CVE-2024-12345");
    }

    /// OSV.dev が chrono 0.4.0 に返す形 (#240): 実際の脆弱性 1 件と、全版に付く
    /// informational な勧告 1 件。取り下げた記録も混ぜる。
    const CHRONO_RESPONSE: &str = r#"{"vulns":[
        {"id":"RUSTSEC-2020-0159",
         "affected":[{"package":{"name":"chrono","ecosystem":"crates.io"},
                      "ranges":[{"type":"SEMVER","events":[{"introduced":"0.0.0-0"},{"fixed":"0.4.20"}]}],
                      "database_specific":{"categories":["memory-corruption"],"cvss":null,"informational":null}}]},
        {"id":"RUSTSEC-2026-0543",
         "database_specific":{"license":"CC0-1.0"},
         "affected":[{"package":{"name":"chrono","ecosystem":"crates.io"},
                      "ranges":[{"type":"SEMVER","events":[{"introduced":"0.0.0-0"}]}],
                      "database_specific":{"categories":[],"cvss":null,"informational":"unmaintained"}}]},
        {"id":"GHSA-withdrawn","withdrawn":"2026-01-01T00:00:00Z",
         "affected":[{"package":{"name":"chrono","ecosystem":"crates.io"}}]}
    ]}"#;

    fn advisory_ids(json: &str, ecosystem: &str, name: &str) -> Vec<String> {
        serde_json::from_str::<OsvResponse>(json)
            .unwrap()
            .into_advisories(ecosystem, name)
            .into_iter()
            .map(|advisory| advisory.id)
            .collect()
    }

    #[test]
    fn informational_and_withdrawn_records_are_not_vulnerabilities() {
        assert_eq!(
            advisory_ids(CHRONO_RESPONSE, "crates.io", "chrono"),
            ["RUSTSEC-2020-0159"]
        );
    }

    #[test]
    fn every_informational_kind_is_excluded_but_an_empty_kind_is_not() {
        for (kind, counted) in [
            ("\"unsound\"", false),
            ("\"notice\"", false),
            ("\"other-kind\"", false),
            ("\"\"", true),
            ("null", true),
        ] {
            let json = format!(
                r#"{{"vulns":[{{"id":"RUSTSEC-0000-0001","affected":[{{
                    "package":{{"name":"demo","ecosystem":"crates.io"}},
                    "database_specific":{{"informational":{kind}}}}}]}}]}}"#
            );
            assert_eq!(
                !advisory_ids(&json, "crates.io", "demo").is_empty(),
                counted,
                "informational = {kind}"
            );
        }
    }

    #[test]
    fn informational_is_judged_on_the_queried_package_entry() {
        // 別のパッケージの affected にだけ informational がある記録は、問い合わせた
        // パッケージにとっては脆弱性のまま
        let json = r#"{"vulns":[{"id":"RUSTSEC-0000-0002","affected":[
            {"package":{"name":"other","ecosystem":"crates.io"},
             "database_specific":{"informational":"unmaintained"}},
            {"package":{"name":"demo","ecosystem":"crates.io"},
             "database_specific":{"informational":null}}]}]}"#;
        assert_eq!(
            advisory_ids(json, "crates.io", "demo"),
            ["RUSTSEC-0000-0002"]
        );
        // 問い合わせたパッケージの affected が無ければ、記録全体で判定する
        assert!(advisory_ids(json, "crates.io", "absent").is_empty());
    }

    #[test]
    fn test_query_serialization_shape() {
        let query = OsvQuery {
            package: OsvPackageRef {
                name: "lodash",
                ecosystem: "npm",
            },
            version: "4.17.20",
        };
        let body = serde_json::to_string(&query).unwrap();
        assert!(body.contains("\"name\":\"lodash\""));
        assert!(body.contains("\"ecosystem\":\"npm\""));
        assert!(body.contains("\"version\":\"4.17.20\""));
    }

    /// 受けた要求に、少し遅らせて `body` を返すサーバを立てる。宛先の URL と、受けた接続の数を返す。
    fn serve_slowly(body: &'static str) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request);
                // 応答を遅らせ、同じ版の照会が重なるようにする
                std::thread::sleep(Duration::from_millis(200));
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{address}/v1/query"), accepted)
    }

    /// 同じ版を同時に問い合わせても POST は 1 回にまとめ、結果を分け合う。
    /// マニフェストをまたいで依存を並列に確かめると、同じ crate の同じ版を同時に問い合わせる。
    #[tokio::test]
    async fn concurrent_lookups_of_the_same_version_share_one_request() {
        let (url, accepted) = serve_slowly(r#"{"vulns":[{"id":"TEST-1"}]}"#);
        let checker = OsvChecker::with_query_url(&url);
        let (first, second) = tokio::join!(
            checker.advisories("crates.io", "library", "1.0.0"),
            checker.advisories("crates.io", "library", "1.0.0"),
        );
        let first = first.unwrap();
        assert_eq!(
            first
                .iter()
                .map(|advisory| advisory.id.as_str())
                .collect::<Vec<_>>(),
            ["TEST-1"]
        );
        assert_eq!(second.unwrap(), first);
        // 覚えた結果を使い、問い合わせ直さない
        checker
            .advisories("crates.io", "library", "1.0.0")
            .await
            .unwrap();
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// 失敗した照会は覚えず、次の呼び出しが問い合わせ直す。
    #[tokio::test]
    async fn a_failed_lookup_is_retried_by_the_next_call() {
        let (base, handle) = crate::test_support::http::serve_responses(vec![
            ("POST /v1/query ", "503 Service Unavailable\r\n", ""),
            ("POST /v1/query ", "200 OK\r\n", r#"{"vulns":[]}"#),
        ]);
        let checker = OsvChecker::with_query_url(&format!("{base}/v1/query"));
        let error = checker
            .advisories("crates.io", "library", "1.0.0")
            .await
            .unwrap_err();
        assert!(error.contains("503"), "{error}");
        assert!(
            checker
                .advisories("crates.io", "library", "1.0.0")
                .await
                .unwrap()
                .is_empty()
        );
        handle.join().unwrap();
    }
}
