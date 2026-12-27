//! RubyGems レジストリアダプタ
//!
//! RubyGems レジストリからパッケージバージョン情報を取得する。
//! API エンドポイント: https://rubygems.org/api/v1/versions/{gem}.json

use crate::domain::Language;
use crate::error::RegistryError;
use crate::registry::{HttpClient, RegistryAdapter, is_valid_registry_id_segment};
use crate::update::VersionInfo;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::collections::HashMap;

/// RubyGems レジストリのベース URL
const RUBYGEMS_API_URL: &str = "https://rubygems.org/api/v1/versions";

/// RubyGems レジストリアダプタ
pub struct RubyGemsAdapter {
    client: HttpClient,
}

/// RubyGems API レスポンスのバージョン情報
#[derive(Debug, Deserialize)]
struct RubyGemsVersionInfo {
    /// バージョン番号 (例: "7.1.0")
    number: String,
    /// 作成日時タイムスタンプ (欠損時は日時不明)
    #[serde(default)]
    created_at: Option<String>,
    /// プラットフォーム (通常 "ruby")
    platform: Option<String>,
    /// このバージョンが yank されているか
    #[serde(default)]
    yanked: bool,
}

impl RubyGemsVersionInfo {
    /// ruby プラットフォーム向けのエントリかどうかを判定する
    ///
    /// 更新候補には汎用の "ruby" 版が必要 (フィールド欠損は "ruby" 扱い)。
    fn is_ruby_platform(&self) -> bool {
        self.platform.as_deref().unwrap_or("ruby") == "ruby"
    }
}

impl RubyGemsAdapter {
    /// 新しい RubyGems アダプタを作成
    pub fn new(client: HttpClient) -> Self {
        Self { client }
    }

    /// gem 用の URL を構築
    fn build_url(&self, gem: &str) -> String {
        format!("{}/{}.json", RUBYGEMS_API_URL, gem)
    }

    /// gem 名が RubyGems の命名規則 ([A-Za-z0-9._-]) に沿うことを検証する
    ///
    /// gem 名は `build_url` で URL パスへ直接連結される。Gemfile 側の記述次第で
    /// `a/../rails` のようなドットセグメントや `?` / `#` が混ざると、URL の正規化で
    /// **別の gem** の版を取得して書き戻す (= 意図しない依存への差し替え) 恐れがある。
    /// Maven Central / GitHub Tags と共通の検証 (`is_valid_registry_id_segment`) を使う。
    fn validate_package_name(&self, package: &str) -> Result<(), RegistryError> {
        if !is_valid_registry_id_segment(package) {
            return Err(RegistryError::InvalidPackageName {
                name: package.to_string(),
                registry: self.registry_name().to_string(),
                reason: "gem names may contain only [A-Za-z0-9._-] characters".to_string(),
            });
        }
        Ok(())
    }

    /// `created_at` からリリース日時を解決する
    ///
    /// 欠損またはパース不能な場合は日時不明として保持する。
    fn resolve_released_at(created_at: Option<&str>) -> Option<DateTime<Utc>> {
        created_at.and_then(|t| t.parse::<DateTime<Utc>>().ok())
    }

    /// 版ごとに非 yank の gem をまとめ、後から追加された platform 版も age 判定に含める。
    fn collect_versions(entries: Vec<RubyGemsVersionInfo>) -> Vec<VersionInfo> {
        struct Release {
            has_ruby: bool,
            latest: Option<DateTime<Utc>>,
        }

        let mut releases = HashMap::new();
        for entry in entries.into_iter().filter(|e| !e.yanked) {
            let has_ruby = entry.is_ruby_platform();
            let latest = Self::resolve_released_at(entry.created_at.as_deref());
            releases
                .entry(entry.number)
                .and_modify(|release: &mut Release| {
                    release.has_ruby |= has_ruby;
                    // どれか一つでも日時不明なら、ほかの gem の日時で補わない。
                    release.latest = release.latest.zip(latest).map(|(a, b)| a.max(b));
                })
                .or_insert(Release { has_ruby, latest });
        }

        let mut versions: Vec<_> = releases
            .into_iter()
            .filter(|(_, release)| release.has_ruby)
            .map(|(number, release)| VersionInfo::with_released_at(number, release.latest))
            .collect();
        VersionInfo::sort_registry_versions(&mut versions);
        versions
    }
}

#[async_trait]
impl RegistryAdapter for RubyGemsAdapter {
    fn language(&self) -> Language {
        Language::Ruby
    }

    fn registry_name(&self) -> &'static str {
        "rubygems"
    }

    async fn fetch_versions(&self, package: &str) -> Result<Vec<VersionInfo>, RegistryError> {
        self.validate_package_name(package)?;

        let url = self.build_url(package);
        let response: Vec<RubyGemsVersionInfo> = self
            .client
            .get_json(&url, package, self.registry_name())
            .await?;

        Ok(Self::collect_versions(response))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rubygems_adapter_language() {
        let client = HttpClient::new().unwrap();
        let adapter = RubyGemsAdapter::new(client);
        assert_eq!(adapter.language(), Language::Ruby);
    }

    #[test]
    fn test_rubygems_adapter_registry_name() {
        let client = HttpClient::new().unwrap();
        let adapter = RubyGemsAdapter::new(client);
        assert_eq!(adapter.registry_name(), "rubygems");
    }

    #[test]
    fn test_build_url() {
        let client = HttpClient::new().unwrap();
        let adapter = RubyGemsAdapter::new(client);
        assert_eq!(
            adapter.build_url("rails"),
            "https://rubygems.org/api/v1/versions/rails.json"
        );
    }

    #[test]
    fn test_build_url_with_dashes() {
        let client = HttpClient::new().unwrap();
        let adapter = RubyGemsAdapter::new(client);
        assert_eq!(
            adapter.build_url("rspec-rails"),
            "https://rubygems.org/api/v1/versions/rspec-rails.json"
        );
    }

    #[test]
    fn test_deserialize_version_info() {
        let json = r#"{"number": "7.1.0", "created_at": "2023-10-05T12:00:00Z", "platform": "ruby", "yanked": false}"#;
        let info: RubyGemsVersionInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.number, "7.1.0");
        assert!(!info.yanked);
    }

    #[test]
    fn test_deserialize_version_info_yanked() {
        let json = r#"{"number": "7.0.0", "created_at": "2023-01-01T00:00:00Z", "yanked": true}"#;
        let info: RubyGemsVersionInfo = serde_json::from_str(json).unwrap();
        assert!(info.yanked);
    }

    #[test]
    fn test_deserialize_version_info_minimal() {
        let json = r#"{"number": "1.0.0", "created_at": "2023-01-01T00:00:00Z"}"#;
        let info: RubyGemsVersionInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.number, "1.0.0");
        assert!(!info.yanked); // デフォルトは false
    }

    /// バグ回帰テスト: platform != "ruby" のエントリ (java 等) は候補から除外する。
    /// 以前は platform を見ていなかったため、同一バージョン番号の platform 別
    /// エントリが重複したり、異 platform 専用バージョンが候補に混入していた。
    #[test]
    fn test_java_platform_entry_is_filtered() {
        let json =
            r#"{"number": "1.7.0", "created_at": "2023-01-01T00:00:00Z", "platform": "java"}"#;
        let info: RubyGemsVersionInfo = serde_json::from_str(json).unwrap();
        assert!(!info.is_ruby_platform());
    }

    #[test]
    fn test_ruby_platform_entry_is_kept() {
        let json =
            r#"{"number": "1.7.0", "created_at": "2023-01-01T00:00:00Z", "platform": "ruby"}"#;
        let info: RubyGemsVersionInfo = serde_json::from_str(json).unwrap();
        assert!(info.is_ruby_platform());
    }

    #[test]
    fn test_missing_platform_treated_as_ruby() {
        // platform フィールド欠損は "ruby" 扱い
        let json = r#"{"number": "1.7.0", "created_at": "2023-01-01T00:00:00Z"}"#;
        let info: RubyGemsVersionInfo = serde_json::from_str(json).unwrap();
        assert!(info.is_ruby_platform());
    }

    #[test]
    fn test_native_platform_entries_are_filtered() {
        for platform in ["x86_64-linux", "arm64-darwin", "x64-mingw32", "jruby"] {
            let json = format!(
                r#"{{"number": "1.7.0", "created_at": "2023-01-01T00:00:00Z", "platform": "{}"}}"#,
                platform
            );
            let info: RubyGemsVersionInfo = serde_json::from_str(&json).unwrap();
            assert!(
                !info.is_ruby_platform(),
                "platform {} should be filtered",
                platform
            );
        }
    }

    #[test]
    fn test_latest_non_yanked_platform_gem_sets_the_release_date() {
        let json = r#"[
            {"number": "2.16.0", "created_at": "2025-07-18T00:00:00Z", "platform": "aarch64-linux-gnu"},
            {"number": "2.15.0", "created_at": "2025-05-01T00:00:00Z"},
            {"number": "2.16.0", "created_at": "2025-06-27T00:00:00Z", "platform": "ruby"},
            {"number": "2.16.0", "created_at": "2025-08-01T00:00:00Z", "platform": "java", "yanked": true},
            {"number": "2.16.0", "platform": "x86_64-linux", "yanked": true},
            {"number": "2.17.0", "created_at": "2025-09-01T00:00:00Z", "platform": "java"},
            {"number": "2.17.0", "platform": "ruby", "yanked": true}
        ]"#;
        let versions = RubyGemsAdapter::collect_versions(serde_json::from_str(json).unwrap());
        // 汎用版のない 2.17.0 は候補に加えない。2.16.0 の公開日は後発の Linux 版に合わせる。
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].version, "2.15.0");
        assert_eq!(versions[1].version, "2.16.0");
        assert_eq!(
            versions[1].released_at,
            Some("2025-07-18T00:00:00Z".parse::<DateTime<Utc>>().unwrap())
        );
    }

    #[test]
    fn test_any_undated_platform_keeps_the_release_date_unknown() {
        let json = r#"[
            {"number": "1.0.0", "created_at": "2023-01-01T00:00:00Z", "platform": "ruby"},
            {"number": "1.0.0", "platform": "java"},
            {"number": "1.1.0", "created_at": "invalid", "platform": "x86_64-linux"},
            {"number": "1.1.0", "created_at": "2023-02-01T00:00:00Z", "platform": "ruby"}
        ]"#;
        let versions = RubyGemsAdapter::collect_versions(serde_json::from_str(json).unwrap());
        assert_eq!(versions.len(), 2);
        assert!(versions.iter().all(|v| v.released_at.is_none()));
    }

    /// 欠損・不正な公開日は日時不明として保持する。
    #[test]
    fn test_resolve_released_at_missing_is_unknown() {
        assert_eq!(RubyGemsAdapter::resolve_released_at(None), None);
        assert_eq!(
            RubyGemsAdapter::resolve_released_at(Some("not-a-date")),
            None
        );
        assert_eq!(RubyGemsAdapter::resolve_released_at(Some("")), None);
    }

    #[test]
    fn test_resolve_released_at_keeps_valid_timestamp() {
        // 正常なエントリの日付は従来どおり保持する
        let expected = "2023-10-05T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
        assert_eq!(
            RubyGemsAdapter::resolve_released_at(Some("2023-10-05T12:00:00Z")),
            Some(expected)
        );
    }

    #[test]
    fn test_deserialize_version_info_without_created_at() {
        // created_at が無いレスポンスでもデシリアライズは成功する
        let json = r#"{"number": "1.0.0"}"#;
        let info: RubyGemsVersionInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.number, "1.0.0");
        assert_eq!(
            RubyGemsAdapter::resolve_released_at(info.created_at.as_deref()),
            None
        );
    }

    /// バグ回帰テスト: gem 名を URL パスへ連結する前に文字種を検証する。
    /// `a/../rails` のようなドットセグメントは URL 正規化で別 gem を指してしまう。
    #[test]
    fn test_validate_package_name_rejects_url_injection() {
        let client = HttpClient::new().unwrap();
        let adapter = RubyGemsAdapter::new(client);
        for invalid in [
            "",
            "a/../rails",
            "a/b",
            "x?y=1",
            "x#frag",
            "..",
            ".",
            "with space",
            "rails\n",
            "レイルズ",
        ] {
            let err = adapter.validate_package_name(invalid).unwrap_err();
            assert!(
                matches!(err, RegistryError::InvalidPackageName { .. }),
                "expected InvalidPackageName for {:?}, got {:?}",
                invalid,
                err
            );
        }
    }

    #[test]
    fn test_validate_package_name_accepts_gem_names() {
        let client = HttpClient::new().unwrap();
        let adapter = RubyGemsAdapter::new(client);
        for valid in [
            "rails",
            "rspec-rails",
            "activerecord-import",
            "net-http",
            "concurrent-ruby",
            "ruby_parser",
            "rack.test",
            "i18n",
        ] {
            assert!(
                adapter.validate_package_name(valid).is_ok(),
                "expected {:?} to be accepted",
                valid
            );
        }
    }
}
