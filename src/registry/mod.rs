//! パッケージバージョン情報を取得するレジストリアダプタ
//!
//! このモジュールが提供するもの:
//! - リトライロジック付き HTTP クライアント共通基盤
//! - npm レジストリアダプタ
//! - PyPI JSON API アダプタ
//! - crates.io API アダプタ
//! - Go Module Proxy アダプタ
//! - Maven Central アダプタ

mod client;
mod crates_io;
pub(crate) mod docker_hub;
mod git_remote;
mod github_tags;
mod go_proxy;
mod gradle_versions;
mod maven_central;
mod mise_registry;
mod npm;
mod nuget;
pub use nuget::NuGetAdapter;
pub(crate) mod owners;
mod packagist;
mod pypi;
mod pypi_provenance;
#[cfg(test)]
pub(crate) use pypi_provenance::Release as PypiRelease;
pub(crate) use pypi_provenance::{PypiMetadata, PypiReleases};
mod rubygems;
pub(crate) mod versions;

pub use client::HttpClient;
#[cfg(test)]
pub(crate) use crates_io::index_releases;
pub use crates_io::{
    CratesIoAdapter, CratesIoRateLimit, IndexDependency, IndexDependencyKind, PublishedRelease,
};
pub(crate) use git_remote::{
    GitAge, GitRemoteSnapshot, batch_ssh_command, redact_url, valid_trusted_git_url,
};
pub use git_remote::{GitRemote, GitRemoteError, GitRemoteRefs, parse_ls_remote_output};
pub use github_tags::GitHubTagsAdapter;
pub use go_proxy::GoProxyAdapter;
pub use maven_central::MavenCentralAdapter;
pub use mise_registry::MiseAdapter;
pub(crate) use mise_registry::is_valid_tool_name;
pub use npm::NpmAdapter;
pub use packagist::PackagistAdapter;
pub use pypi::PyPIAdapter;
pub(crate) use pypi::is_valid_pypi_package_name;
pub use rubygems::RubyGemsAdapter;

use crate::domain::Language;
use crate::error::RegistryError;
use crate::update::VersionInfo;
use async_trait::async_trait;

/// レジストリアダプタのトレイト
#[async_trait]
pub trait RegistryAdapter: Send + Sync {
    /// このアダプタが扱う言語を取得
    fn language(&self) -> Language;

    /// レジストリ名を取得
    fn registry_name(&self) -> &'static str;

    /// 同じ座標でも別のリポジトリから解決するプロジェクトでは、版のキャッシュを分ける。
    fn cache_scope(&self) -> String {
        String::new()
    }

    /// パッケージの利用可能なバージョンを取得
    async fn fetch_versions(&self, package: &str) -> Result<Vec<VersionInfo>, RegistryError>;

    /// `required` の版を含む一覧を取得する。一覧の取得元が複数あり、速い取得元の反映が
    /// 遅れうるレジストリは、`required` が無ければ別の取得元を使う。既定は `fetch_versions`。
    async fn fetch_versions_including(
        &self,
        package: &str,
        _required: &[String],
    ) -> Result<Vec<VersionInfo>, RegistryError> {
        self.fetch_versions(package).await
    }

    /// レジストリで yank 済みと確認した版。通常候補とは分け、実行前の lock の復元だけに使う。
    async fn fetch_yanked_versions(
        &self,
        _package: &str,
    ) -> Result<Vec<VersionInfo>, RegistryError> {
        Ok(Vec::new())
    }

    /// `fetch_versions` が仮の日時を返し、更新を報告する前に
    /// 本当の日時を解決する必要があるかどうか。
    fn release_dates_deferred(&self) -> bool {
        false
    }

    /// 版を選ぶ前に確認する公開日。版の一覧と一緒に日時を返すレジストリでは、
    /// 既定の実装を使える。
    async fn fetch_release_date(
        &self,
        _package: &str,
        _version: &str,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, RegistryError> {
        Ok(None)
    }

    /// lock に存在する版の公開日。候補と違い、yank 済みの版も検証できる必要がある。
    /// publisher_cutoff より若い版だけ、レジストリが確認した公開者も取得する。
    async fn fetch_locked_versions(
        &self,
        package: &str,
        _locked: &[String],
        _publisher_cutoff: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Vec<VersionInfo>, RegistryError> {
        self.fetch_versions(package).await
    }
}

/// Maven 座標 (groupId / artifactId) と GitHub owner/repo セグメントの共通文字種検証。
///
/// 空でなく、ASCII 英数字と `.` `-` `_` のみで構成される場合に有効とする。
/// `?` / `#` / `/` / `..` 等の混入による URL クエリ汚染・パストラバーサルを防ぐ
/// (URL インジェクション防止)。
pub(crate) fn is_valid_registry_id_segment(s: &str) -> bool {
    !s.is_empty()
        // `.` / `..` は URL のパス正規化で経路を書き換えるため、`.` を許可文字に
        // 含めている以上ここで明示的に弾く必要がある
        // (例: `https://api.github.com/repos/../swift-nio/tags` → `/swift-nio/tags`)
        && s != "."
        && s != ".."
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_valid_registry_id_segment_valid() {
        // Maven 座標 / GitHub owner/repo で使われる文字種は許可する
        assert!(is_valid_registry_id_segment("org.apache.wicket"));
        assert!(is_valid_registry_id_segment("wicket-core"));
        assert!(is_valid_registry_id_segment("swift_nio2"));
        assert!(is_valid_registry_id_segment("apple"));
    }

    #[test]
    fn test_is_valid_registry_id_segment_invalid() {
        // 空セグメントは不可
        assert!(!is_valid_registry_id_segment(""));
        // URL インジェクションに使える文字は不可
        assert!(!is_valid_registry_id_segment("a?b"));
        assert!(!is_valid_registry_id_segment("a#b"));
        assert!(!is_valid_registry_id_segment("a/b"));
        assert!(!is_valid_registry_id_segment("a b"));
        assert!(!is_valid_registry_id_segment("a:b"));
        // 非 ASCII は不可
        assert!(!is_valid_registry_id_segment("café"));
    }

    /// 回帰テスト: `.` を許可文字に含めているため `..` 単体が素通りし、
    /// `https://api.github.com/repos/../swift-nio/tags` が URL 正規化で
    /// `/swift-nio/tags` へ化けていた (doc が謳うパストラバーサル防御が無効だった)。
    #[test]
    fn test_is_valid_registry_id_segment_rejects_dot_segments() {
        assert!(!is_valid_registry_id_segment("."));
        assert!(!is_valid_registry_id_segment(".."));
        // 通常のドット入り識別子は引き続き許可する
        assert!(is_valid_registry_id_segment("a..b"));
        assert!(is_valid_registry_id_segment("org.apache.wicket"));
    }
}
