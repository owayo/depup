//! Packagist レジストリアダプタ
//!
//! Packagist レジストリからパッケージバージョン情報を取得する。
//! API エンドポイント: https://repo.packagist.org/p2/{vendor}/{package}.json

use crate::domain::Language;
use crate::error::RegistryError;
use crate::registry::{HttpClient, RegistryAdapter};
use crate::update::VersionInfo;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::collections::HashMap;

/// Packagist レジストリのベース URL
const PACKAGIST_API_URL: &str = "https://repo.packagist.org/p2";

/// p2 の応答の `minified` が示す圧縮形式 (Composer の `MetadataMinifier`)
const MINIFIED_COMPOSER_2: &str = "composer/2.0";

/// Packagist レジストリアダプタ
pub struct PackagistAdapter {
    client: HttpClient,
}

/// Packagist API レスポンス形式 (p2 メタデータ API)
#[derive(Debug, Deserialize)]
struct PackagistResponse {
    /// パッケージ名からバージョンリストへのマップ
    packages: HashMap<String, Vec<PackagistVersionInfo>>,
    /// 版の一覧の圧縮形式 (`composer/2.0`)。無ければ各要素が完全な情報を持つ
    #[serde(default)]
    minified: Option<String>,
}

/// Packagist API レスポンスのバージョン情報
///
/// serde はデフォルトで未知の JSON フィールド (`version_normalized` 等) を無視するため、
/// 利用するフィールドだけを宣言する。
#[derive(Debug, Deserialize)]
struct PackagistVersionInfo {
    /// バージョン文字列 (例: "v1.0.0" または "1.0.0")。版ごとに必ず違うので、
    /// 圧縮形式でもどの要素にもある
    version: String,
    /// `time` は作者の指定やコミット日時になり得る。Packagist が記録した公開日時だけを使う。
    #[serde(rename = "published-time", default)]
    published_time: PublishedTime,
}

/// p2 の圧縮形式では、省略されたキーだけが直前の値を引き継ぐ。
#[derive(Debug, Default, Deserialize)]
#[serde(untagged)]
enum PublishedTime {
    #[default]
    #[serde(skip)]
    Omitted,
    Known(DateTime<Utc>),
    /// `"__unset"`、null、不正な値はいずれも引き継ぎを止める。
    Unknown(serde::de::IgnoredAny),
}

impl PackagistAdapter {
    /// 新しい Packagist アダプタを作成
    pub fn new(client: HttpClient) -> Self {
        Self { client }
    }

    /// パッケージ用の URL を構築
    /// パッケージ名は vendor/package 形式
    fn build_url(&self, package: &str) -> String {
        format!("{}/{}.json", PACKAGIST_API_URL, package)
    }

    /// パッケージ名が Composer の命名規則 (`vendor/package`) に収まっていることを検証する。
    ///
    /// 名前は `build_url` で URL パスへ直接埋め込まれる。`url` crate は WHATWG URL
    /// 仕様どおりドットセグメントを正規化するため、`a/../monolog/monolog` のような
    /// キーがあると別パッケージの版を取得して元のキーへ書き戻してしまう。
    /// `?` / `#` はクエリ・フラグメントとして解釈される。
    fn validate_package_name(&self, package: &str) -> Result<(), RegistryError> {
        let is_valid_segment = |segment: &str| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        };

        let valid = package
            .split_once('/')
            .is_some_and(|(vendor, name)| is_valid_segment(vendor) && is_valid_segment(name));
        if valid {
            Ok(())
        } else {
            Err(RegistryError::InvalidPackageName {
                name: package.to_string(),
                registry: self.registry_name().to_string(),
                reason: "expected vendor/package with [A-Za-z0-9._-] characters".to_string(),
            })
        }
    }

    /// 'v' プレフィックスがあれば除去してバージョン文字列を正規化
    fn normalize_version(version: &str) -> String {
        version.strip_prefix('v').unwrap_or(version).to_string()
    }

    /// dev または不安定バージョンかどうかを判定
    fn is_dev_version(version: &str) -> bool {
        let lower = version.to_lowercase();
        lower.contains("dev") || lower.contains("-dev")
    }

    /// p2 の圧縮形式では、dev 版を除く前に日時を展開する。先に除くと、
    /// その次の版が引き継ぐ値がずれる (#164)。
    fn versions_from_list(list: &[PackagistVersionInfo], minified: bool) -> Vec<VersionInfo> {
        let mut versions = Vec::with_capacity(list.len());
        let mut released_at = None;
        for info in list {
            released_at = match info.published_time {
                PublishedTime::Known(date) => Some(date),
                PublishedTime::Omitted if minified => released_at,
                PublishedTime::Omitted | PublishedTime::Unknown(_) => None,
            };
            if !Self::is_dev_version(&info.version) {
                versions.push(VersionInfo::with_released_at(
                    Self::normalize_version(&info.version),
                    released_at,
                ));
            }
        }
        VersionInfo::sort_registry_versions(&mut versions);
        versions
    }
}

#[async_trait]
impl RegistryAdapter for PackagistAdapter {
    fn language(&self) -> Language {
        Language::Php
    }

    fn registry_name(&self) -> &'static str {
        "packagist"
    }

    async fn fetch_versions(&self, package: &str) -> Result<Vec<VersionInfo>, RegistryError> {
        self.validate_package_name(package)?;

        let url = self.build_url(package);
        let response: PackagistResponse = self
            .client
            .get_json(&url, package, self.registry_name())
            .await?;

        // レスポンス内からパッケージを検索
        // キーは完全なパッケージ名 (vendor/package)。
        // Packagist はリクエスト URL の綴りに関わらず小文字へ正規化したキーで返すため、
        // composer.json 側が大文字混じり (`Laravel/Framework`) の場合に完全一致では
        // 引けない。大小無視のフォールバックを入れて「取得成功なのに候補 0 件 =
        // FetchFailed」と誤報告するのを防ぐ。
        let version_list = response.packages.get(package).or_else(|| {
            response
                .packages
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(package))
                .map(|(_, list)| list)
        });

        let minified = response.minified.as_deref() == Some(MINIFIED_COMPOSER_2);
        Ok(version_list
            .map(|list| Self::versions_from_list(list, minified))
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Dependency, SkipReason, UpdateResult, VersionSpec, VersionSpecKind};
    use crate::update::{UpdateFilter, UpdateJudge};

    #[test]
    fn recent_publication_does_not_admit_tags_on_old_commits() {
        let list: Vec<PackagistVersionInfo> = serde_json::from_str(r#"[
            {"version":"v3.12.0","time":"2026-12-14T13:57:15Z","published-time":"2026-12-25T03:53:41Z"},
            {"version":"v3.11.0","time":"2026-12-01T12:00:00Z","published-time":"2026-12-02T12:00:00Z"}
        ]"#).unwrap();
        let versions = PackagistAdapter::versions_from_list(&list, true);
        let dep = Dependency::production(
            "vendor/pkg",
            VersionSpec::new(VersionSpecKind::Caret, "^3.11.0", "3.11.0"),
            Language::Php,
        );
        let filter = UpdateFilter::new().with_min_age(std::time::Duration::from_secs(7 * 86400));
        let judge = UpdateJudge::with_time(filter.clone(), "2026-12-26T03:02:00Z".parse().unwrap());
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                ..
            }
        ));
        let later = UpdateJudge::with_time(filter, "2027-01-01T03:53:41Z".parse().unwrap());
        assert!(
            matches!(later.judge(&dep, &versions), UpdateResult::Update { new_version, released_at, .. } if new_version == "3.12.0" && released_at == Some("2026-12-25T03:53:41Z".parse().unwrap()))
        );
    }

    #[test]
    fn unverified_publication_never_falls_back_to_commit_time() {
        let list: Vec<PackagistVersionInfo> = serde_json::from_str(
            r#"[
            {"version":"3.0.0","time":"2024-01-01T00:00:00Z"},
            {"version":"2.0.0","time":"2024-01-01T00:00:00Z","published-time":"invalid"},
            {"version":"1.0.0","time":"2024-01-01T00:00:00Z","published-time":"__unset"}
        ]"#,
        )
        .unwrap();
        let versions = PackagistAdapter::versions_from_list(&list, true);
        assert_eq!(versions.len(), 3);
        assert!(versions.iter().all(|v| v.released_at.is_none()));
        let dep = Dependency::production(
            "vendor/pkg",
            VersionSpec::new(VersionSpecKind::Caret, "^1.0.0", "1.0.0"),
            Language::Php,
        );
        let age = UpdateFilter::new().with_min_age(std::time::Duration::from_secs(86400));
        assert!(matches!(
            UpdateJudge::new(age).judge(&dep, &versions),
            UpdateResult::Skip { reason: SkipReason::ReleaseDateUnknown(version), .. }
                if version == "3.0.0"
        ));
        assert!(
            UpdateJudge::new(UpdateFilter::new())
                .judge(&dep, &versions)
                .is_update()
        );
    }

    #[test]
    fn test_packagist_adapter_language() {
        let client = HttpClient::new().unwrap();
        let adapter = PackagistAdapter::new(client);
        assert_eq!(adapter.language(), Language::Php);
    }

    #[test]
    fn test_packagist_adapter_registry_name() {
        let client = HttpClient::new().unwrap();
        let adapter = PackagistAdapter::new(client);
        assert_eq!(adapter.registry_name(), "packagist");
    }

    /// 回帰テスト: パッケージ名の URL インジェクションを弾く。
    ///
    /// `a/../monolog/monolog` は `url` crate のドットセグメント正規化で
    /// 別パッケージへ解決され、無関係な版を元のキーへ書き戻してしまう。
    #[test]
    fn test_validate_package_name_rejects_url_injection() {
        let adapter = PackagistAdapter::new(HttpClient::new().unwrap());
        for name in [
            "a/../monolog/monolog",
            "monolog",
            "monolog/monolog/extra",
            "../monolog",
            "vendor/..",
            "vendor/.",
            "vendor/pkg?x=1",
            "vendor/pkg#frag",
            "/pkg",
            "vendor/",
            "",
        ] {
            assert!(
                adapter.validate_package_name(name).is_err(),
                "不正なパッケージ名を受理してはならない: {name:?}"
            );
        }
    }

    #[test]
    fn test_validate_package_name_accepts_composer_names() {
        let adapter = PackagistAdapter::new(HttpClient::new().unwrap());
        for name in [
            "monolog/monolog",
            "symfony/http-foundation",
            "php-amqplib/php-amqplib",
            "laminas/laminas-diactoros",
            "phpunit/php-code-coverage",
        ] {
            assert!(
                adapter.validate_package_name(name).is_ok(),
                "正当なパッケージ名を弾いてはならない: {name:?}"
            );
        }
    }

    #[test]
    fn test_build_url() {
        let client = HttpClient::new().unwrap();
        let adapter = PackagistAdapter::new(client);
        assert_eq!(
            adapter.build_url("laravel/framework"),
            "https://repo.packagist.org/p2/laravel/framework.json"
        );
    }

    #[test]
    fn test_build_url_with_nested_vendor() {
        let client = HttpClient::new().unwrap();
        let adapter = PackagistAdapter::new(client);
        assert_eq!(
            adapter.build_url("symfony/console"),
            "https://repo.packagist.org/p2/symfony/console.json"
        );
    }

    #[test]
    fn test_normalize_version_with_v_prefix() {
        assert_eq!(PackagistAdapter::normalize_version("v1.0.0"), "1.0.0");
    }

    #[test]
    fn test_normalize_version_without_prefix() {
        assert_eq!(PackagistAdapter::normalize_version("1.0.0"), "1.0.0");
    }

    #[test]
    fn test_is_dev_version() {
        assert!(PackagistAdapter::is_dev_version("dev-master"));
        assert!(PackagistAdapter::is_dev_version("dev-main"));
        assert!(PackagistAdapter::is_dev_version("1.0.x-dev"));
        assert!(!PackagistAdapter::is_dev_version("1.0.0"));
        assert!(!PackagistAdapter::is_dev_version("v2.0.0"));
    }

    #[test]
    fn test_deserialize_packagist_response() {
        let json = r#"{
            "packages": {
                "laravel/framework": [
                    {
                        "version": "v10.0.0",
                        "version_normalized": "10.0.0.0",
                        "published-time": "2023-02-14T15:00:00+00:00"
                    },
                    {
                        "version": "v9.0.0",
                        "version_normalized": "9.0.0.0",
                        "published-time": "2022-02-08T15:00:00+00:00"
                    }
                ]
            }
        }"#;
        let response: PackagistResponse = serde_json::from_str(json).unwrap();
        assert!(response.packages.contains_key("laravel/framework"));
        let versions = response.packages.get("laravel/framework").unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].version, "v10.0.0");
    }

    #[test]
    fn explicit_invalid_values_stop_inheritance() {
        let list: Vec<PackagistVersionInfo> = serde_json::from_str(
            r#"[
            {"version":"5.0.0","published-time":"2025-03-02T00:00:00Z"},
            {"version":"4.0.0","published-time":null},
            {"version":"3.0.0"},
            {"version":"2.0.0","published-time":"2025-02-01T00:00:00Z"},
            {"version":"1.0.0","published-time":42}
        ]"#,
        )
        .unwrap();
        let versions = PackagistAdapter::versions_from_list(&list, true);
        assert_eq!(
            versions
                .iter()
                .map(|v| v.released_at.is_some())
                .collect::<Vec<_>>(),
            [false, true, false, false, true]
        );
    }

    /// 回帰テスト (#164): p2 の圧縮形式では、`published-time` を省いた版は直前の版の公開日時を
    /// 引き継ぎ、`"__unset"` の版は公開日時が無い。dev 版を除いても引き継ぎはずれない。
    #[test]
    fn minified_versions_inherit_the_release_time_of_the_previous_entry() {
        let json = r#"{
            "minified": "composer/2.0",
            "packages": {
                "symfony/deprecation-contracts": [
                    {"version": "v3.8.0", "version_normalized": "3.8.0.0", "published-time": "2026-06-05T06:23:12+00:00"},
                    {"version": "v3.7.1", "version_normalized": "3.7.1.0"},
                    {"version": "3.7.x-dev", "version_normalized": "3.7.9999999.9999999-dev", "published-time": "2026-04-13T15:52:40+00:00"},
                    {"version": "v3.7.0", "version_normalized": "3.7.0.0"},
                    {"version": "v3.6.0", "version_normalized": "3.6.0.0", "published-time": "__unset"},
                    {"version": "v3.5.0", "version_normalized": "3.5.0.0"}
                ]
            }
        }"#;
        let response: PackagistResponse = serde_json::from_str(json).unwrap();
        let minified = response.minified.as_deref() == Some(MINIFIED_COMPOSER_2);
        assert!(minified);
        let versions = PackagistAdapter::versions_from_list(
            &response.packages["symfony/deprecation-contracts"],
            minified,
        );

        let at = |time: &str| Some(time.parse::<DateTime<Utc>>().unwrap());
        let released: Vec<(String, Option<DateTime<Utc>>)> = versions
            .iter()
            .map(|v| (v.version.clone(), v.released_at))
            .collect();
        assert_eq!(
            released,
            vec![
                ("3.5.0".to_string(), None),
                ("3.6.0".to_string(), None),
                ("3.7.0".to_string(), at("2026-04-13T15:52:40+00:00")),
                ("3.7.1".to_string(), at("2026-06-05T06:23:12+00:00")),
                ("3.8.0".to_string(), at("2026-06-05T06:23:12+00:00")),
            ]
        );
    }

    /// 圧縮形式でない応答では、各要素をそのまま読む (`published-time` の無い版は日時不明)。
    #[test]
    fn unminified_versions_do_not_inherit_release_times() {
        let json = r#"{
            "packages": {
                "vendor/pkg": [
                    {"version": "2.0.0", "published-time": "2024-01-01T00:00:00+00:00"},
                    {"version": "1.0.0"}
                ]
            }
        }"#;
        let response: PackagistResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.minified, None);
        let versions =
            PackagistAdapter::versions_from_list(&response.packages["vendor/pkg"], false);
        assert_eq!(versions[0].version, "1.0.0");
        assert_eq!(versions[0].released_at, None);
        assert!(versions[1].released_at.is_some());
    }
}
