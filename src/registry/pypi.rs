//! PyPI JSON API アダプタ
//!
//! PyPI からパッケージバージョン情報を取得する。
//! API エンドポイント: https://pypi.org/pypi/{package}/json

use crate::domain::Language;
use crate::error::RegistryError;
use crate::registry::{HttpClient, RegistryAdapter};
use crate::update::VersionInfo;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::collections::HashMap;

/// PyPI API のベース URL
const PYPI_API_URL: &str = "https://pypi.org/pypi";

/// パッケージ名が PEP 503 の名前規則に沿うことを判定する
///
/// PEP 503 の正規表現 `^[A-Za-z0-9]([A-Za-z0-9._-]*[A-Za-z0-9])?$` と同義
/// (先頭・末尾は英数字、内部にのみ `.` `-` `_` を許す)。
///
/// パッケージ名は `build_url` で URL パスへ直接連結される。Poetry のテーブルキーは
/// TOML 上任意の文字列を書けるため、`"a/../lodash" = "^1.0"` のようなキーがあると
/// URL のドットセグメント正規化によって **別パッケージ** の版を取得して書き戻して
/// しまう。`?` / `#` を含む名前はクエリ・フラグメントとして解釈される。
/// Maven Central / GitHub Tags と同様に文字種で弾く (URL インジェクション防止)。
pub(crate) fn is_valid_pypi_package_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let (Some(first), Some(last)) = (bytes.first(), bytes.last()) else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && last.is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// PyPI アダプタ
pub struct PyPIAdapter {
    client: HttpClient,
}

/// PyPI パッケージメタデータレスポンス
#[derive(Debug, Deserialize)]
struct PyPIResponse {
    /// バージョンごとのリリース情報
    releases: HashMap<String, Vec<ReleaseInfo>>,
}

/// リリースファイル情報
#[derive(Debug, Deserialize)]
struct ReleaseInfo {
    /// リリースファイルのアップロード時刻
    #[serde(default, deserialize_with = "deserialize_upload_time")]
    upload_time_iso_8601: Option<DateTime<Utc>>,
    /// PEP 592: このファイルが yank されているか (欠損時は false)
    #[serde(default)]
    yanked: bool,
}

/// 1 件の不正な日付でパッケージ全体の読み取りに失敗しないようにする。
pub(super) fn deserialize_upload_time<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<DateTime<Utc>>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.and_then(|date| date.parse().ok()))
}

/// 後から追加された wheel も age を満たすよう、非 yank ファイルの最新日時を使う。
/// 1 件でも日時を確認できなければ、その版の公開日は不明とする。
pub(super) fn latest_known_upload(
    uploads: impl Iterator<Item = Option<DateTime<Utc>>>,
) -> Option<DateTime<Utc>> {
    let mut latest = None;
    for upload in uploads {
        latest = latest.max(Some(upload?));
    }
    latest
}

impl PyPIAdapter {
    /// 新しい PyPI アダプタを作成
    pub fn new(client: HttpClient) -> Self {
        Self { client }
    }

    /// パッケージ用の URL を構築
    fn build_url(&self, package: &str) -> String {
        format!("{}/{}/json", PYPI_API_URL, package)
    }

    /// リリースがインストール候補になりうるか判定する (PEP 592)
    ///
    /// pip の解決挙動に合わせ、「ファイルが 0 件」または「全ファイルが yanked == true」の
    /// リリースは候補に含めない (完全に yank されたリリースは exact pin 以外で選ばれない)。
    /// 一部のファイルのみ yank された混在リリースはインストール可能なため候補に残す。
    /// crates.io / RubyGems アダプタの yanked 除外とも一貫する。
    fn is_release_installable(files: &[ReleaseInfo]) -> bool {
        !files.is_empty() && files.iter().any(|f| !f.yanked)
    }

    /// パッケージ名が PEP 503 準拠であることを検証する (URL インジェクション防止)
    fn validate_package_name(&self, package: &str) -> Result<(), RegistryError> {
        if !is_valid_pypi_package_name(package) {
            return Err(RegistryError::InvalidPackageName {
                name: package.to_string(),
                registry: self.registry_name().to_string(),
                reason: "expected a PEP 503 name: [A-Za-z0-9] with inner [._-] only".to_string(),
            });
        }
        Ok(())
    }

    fn latest_upload_time(files: &[ReleaseInfo]) -> Option<DateTime<Utc>> {
        latest_known_upload(
            files
                .iter()
                .filter(|file| !file.yanked)
                .map(|file| file.upload_time_iso_8601),
        )
    }
}

#[async_trait]
impl RegistryAdapter for PyPIAdapter {
    fn language(&self) -> Language {
        Language::Python
    }

    fn registry_name(&self) -> &'static str {
        "PyPI"
    }

    async fn fetch_versions(&self, package: &str) -> Result<Vec<VersionInfo>, RegistryError> {
        self.validate_package_name(package)?;

        let url = self.build_url(package);
        let response: PyPIResponse = self
            .client
            .get_json(&url, package, self.registry_name())
            .await?;

        let mut versions = Vec::new();

        for (version, release_files) in response.releases {
            // yank されたリリース (全ファイルが yanked / ファイル 0 件) をスキップ (PEP 592)
            if !Self::is_release_installable(&release_files) {
                continue;
            }

            let released_at = Self::latest_upload_time(&release_files);
            versions.push(VersionInfo::with_released_at(&version, released_at));
        }

        // バージョンでソート
        VersionInfo::sort_registry_versions(&mut versions);

        Ok(versions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pypi_adapter_language() {
        let client = HttpClient::new().unwrap();
        let adapter = PyPIAdapter::new(client);
        assert_eq!(adapter.language(), Language::Python);
    }

    #[test]
    fn test_pypi_adapter_registry_name() {
        let client = HttpClient::new().unwrap();
        let adapter = PyPIAdapter::new(client);
        assert_eq!(adapter.registry_name(), "PyPI");
    }

    #[test]
    fn test_build_url() {
        let client = HttpClient::new().unwrap();
        let adapter = PyPIAdapter::new(client);
        assert_eq!(
            adapter.build_url("requests"),
            "https://pypi.org/pypi/requests/json"
        );
    }

    #[test]
    fn test_build_url_with_dashes() {
        let client = HttpClient::new().unwrap();
        let adapter = PyPIAdapter::new(client);
        assert_eq!(
            adapter.build_url("flask-restful"),
            "https://pypi.org/pypi/flask-restful/json"
        );
    }

    #[test]
    fn test_deserialize_release_info_with_yanked() {
        let json = r#"{"upload_time_iso_8601": "2023-01-01T00:00:00Z", "yanked": true}"#;
        let info: ReleaseInfo = serde_json::from_str(json).unwrap();
        assert!(info.yanked);
    }

    #[test]
    fn test_deserialize_release_info_yanked_defaults_to_false() {
        // yanked フィールドが欠損している古い形式のレスポンスでも false 扱い
        let json = r#"{"upload_time_iso_8601": "2023-01-01T00:00:00Z"}"#;
        let info: ReleaseInfo = serde_json::from_str(json).unwrap();
        assert!(!info.yanked);
    }

    /// バグ回帰テスト (PEP 592): 全ファイルが yanked のリリースは候補から除外する。
    /// pip は完全に yank されたリリースを (exact pin 以外で) 選ばないため、
    /// depup が yank 済みバージョンへ更新提案しないようにする。
    #[test]
    fn test_fully_yanked_release_is_not_installable() {
        let json = r#"[
            {"upload_time_iso_8601": "2023-01-01T00:00:00Z", "yanked": true},
            {"upload_time_iso_8601": "2023-01-01T01:00:00Z", "yanked": true}
        ]"#;
        let files: Vec<ReleaseInfo> = serde_json::from_str(json).unwrap();
        assert!(!PyPIAdapter::is_release_installable(&files));
    }

    /// 混在リリース (一部のみ yanked) はインストール可能なため候補に残す
    #[test]
    fn test_partially_yanked_release_is_installable() {
        let json = r#"[
            {"upload_time_iso_8601": "2023-01-01T00:00:00Z", "yanked": true},
            {"upload_time_iso_8601": "2023-01-01T01:00:00Z", "yanked": false}
        ]"#;
        let files: Vec<ReleaseInfo> = serde_json::from_str(json).unwrap();
        assert!(PyPIAdapter::is_release_installable(&files));
    }

    #[test]
    fn test_release_without_files_is_not_installable() {
        // ファイルが 0 件のリリースはインストールできないため候補に含めない
        assert!(!PyPIAdapter::is_release_installable(&[]));
    }

    #[test]
    fn test_release_with_no_yanked_files_is_installable() {
        let json = r#"[{"upload_time_iso_8601": "2023-01-01T00:00:00Z", "yanked": false}]"#;
        let files: Vec<ReleaseInfo> = serde_json::from_str(json).unwrap();
        assert!(PyPIAdapter::is_release_installable(&files));
    }

    /// PyPI レスポンス全体のデシリアライズでも yanked フィールドが読まれることを確認
    #[test]
    fn test_deserialize_pypi_response_with_yanked_releases() {
        let json = r#"{
            "releases": {
                "1.0.0": [{"upload_time_iso_8601": "2023-01-01T00:00:00Z", "yanked": false}],
                "1.0.1": [{"upload_time_iso_8601": "2023-02-01T00:00:00Z", "yanked": true}]
            }
        }"#;
        let response: PyPIResponse = serde_json::from_str(json).unwrap();
        let ok_release = response.releases.get("1.0.0").unwrap();
        let yanked_release = response.releases.get("1.0.1").unwrap();
        assert!(PyPIAdapter::is_release_installable(ok_release));
        assert!(!PyPIAdapter::is_release_installable(yanked_release));
    }

    /// 公開日を読めないリリースは日時不明として保持し、候補からは捨てない。
    #[test]
    fn test_latest_upload_time_missing_is_unknown() {
        // upload_time_iso_8601 が欠損
        let json = r#"[{"yanked": false}]"#;
        let files: Vec<ReleaseInfo> = serde_json::from_str(json).unwrap();
        assert_eq!(PyPIAdapter::latest_upload_time(&files), None);

        // 日付として解釈できない値
        let json = r#"[{"upload_time_iso_8601": "not-a-date", "yanked": false}]"#;
        let files: Vec<ReleaseInfo> = serde_json::from_str(json).unwrap();
        assert_eq!(PyPIAdapter::latest_upload_time(&files), None);
    }

    #[test]
    fn test_latest_upload_time_includes_added_wheels_but_ignores_yanked_files() {
        let json = r#"[
            {"upload_time_iso_8601": "2024-10-16T00:00:00Z"},
            {"upload_time_iso_8601": "2025-01-04T00:00:00Z"},
            {"upload_time_iso_8601": "2024-10-17T00:00:00Z"},
            {"upload_time_iso_8601": "2025-02-01T00:00:00Z", "yanked": true},
            {"yanked": true}
        ]"#;
        let files: Vec<ReleaseInfo> = serde_json::from_str(json).unwrap();
        assert_eq!(
            PyPIAdapter::latest_upload_time(&files),
            Some("2025-01-04T00:00:00Z".parse::<DateTime<Utc>>().unwrap())
        );
    }

    #[test]
    fn test_latest_upload_time_is_unknown_if_any_file_is_undated() {
        for json in [
            r#"[{"upload_time_iso_8601": "2023-05-01T00:00:00Z"}, {}]"#,
            r#"[{"upload_time_iso_8601": "garbage"}, {"upload_time_iso_8601": "2023-05-01T00:00:00Z"}]"#,
        ] {
            let files: Vec<ReleaseInfo> = serde_json::from_str(json).unwrap();
            assert!(PyPIAdapter::is_release_installable(&files));
            assert_eq!(PyPIAdapter::latest_upload_time(&files), None);
        }
    }

    /// バグ回帰テスト: パッケージ名を URL パスへ連結する前に PEP 503 の名前規則で検証する。
    /// Poetry のテーブルキーは TOML 上任意の文字列を書けるため、`a/../lodash` のような
    /// キーがあると URL のドットセグメント正規化で別パッケージの版を取得してしまう。
    #[test]
    fn test_validate_package_name_rejects_url_injection() {
        let client = HttpClient::new().unwrap();
        let adapter = PyPIAdapter::new(client);
        for invalid in [
            "",
            "a/../lodash",
            "a/b",
            "x?y=1",
            "x#frag",
            "..",
            ".",
            ".hidden",
            "trailing-",
            "with space",
            "requests\n",
            "パッケージ",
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
    fn test_validate_package_name_accepts_pep503_names() {
        let client = HttpClient::new().unwrap();
        let adapter = PyPIAdapter::new(client);
        for valid in [
            "requests",
            "Django",
            "zope.interface",
            "ruamel.yaml",
            "flask-restful",
            "typing_extensions",
            "backports.zoneinfo",
            "a",
            "2to3",
        ] {
            assert!(
                adapter.validate_package_name(valid).is_ok(),
                "expected {:?} to be accepted",
                valid
            );
        }
    }
}
