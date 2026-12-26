//! `mise ls-remote` を実行してツールの利用可能バージョンを取得する
//!
//! mise は core / aqua / ubi / asdf / npm / cargo / go / gem / pipx など多数の
//! バックエンドを束ねており、それぞれ配布元も API も違う。depup が各バックエンドの
//! レジストリを直接叩くのは非現実的なので、mise 自身に問い合わせる。
//!
//! ```text
//! $ mise ls-remote node --json --minimum-release-age 0
//! [{"version":"26.8.1","created_at":"2026-08-26T13:05:28.0Z"}, ...]
//! ```
//!
//! マニフェストのディレクトリで、解決済みの age を CLI フラグとして渡す。
//! native 設定を弱めず、公開日を返さないバックエンドの処理も mise に委譲する。
//! age が無効な場合と、利用者が例外にしたツールの追加候補だけに `0` を渡す。

use super::RegistryAdapter;
use crate::domain::Language;
use crate::error::RegistryError;
use crate::update::VersionInfo;
use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use serde::Deserialize;
use std::time::Duration;
use tokio::process::Command;

/// レジストリ表示名
const REGISTRY_NAME: &str = "mise";

/// `mise ls-remote` 実行全体のタイムアウト。
///
/// `mise ls-remote java` は 3000 件超を返し、初回はバックエンドへの
/// ネットワークアクセスを伴う。mise 自身が結果をキャッシュする
/// (`fetch_remote_versions_cache`、既定 1h) ため 2 回目以降は即座に返る。
const LS_REMOTE_TIMEOUT: Duration = Duration::from_secs(60);

/// `mise ls-remote --json` の 1 要素。
///
/// `created_at` / `prerelease` / `release_url` はバックエンド依存で欠落しうるため
/// すべて optional として読む。
#[derive(Debug, Deserialize)]
struct MiseRemoteVersion {
    version: String,
    #[serde(default)]
    created_at: Option<String>,
}

/// mise ツールのバージョン取得アダプタ
pub struct MiseAdapter {
    /// 実行する mise のプログラム名 (テストでは差し替える)
    program: String,
    directory: Option<std::path::PathBuf>,
    cutoff: Option<DateTime<Utc>>,
    exemptions: crate::update::AgeExemptions,
}

impl Default for MiseAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl MiseAdapter {
    /// 新しい `MiseAdapter` を作る
    pub fn new() -> Self {
        Self {
            program: "mise".to_string(),
            directory: None,
            cutoff: None,
            exemptions: Default::default(),
        }
    }

    /// マニフェストのスコープで native age を適用する。公開日を返さない backend にも委譲する。
    pub fn for_project(dir: &std::path::Path, cutoff: Option<DateTime<Utc>>) -> Self {
        Self {
            directory: Some(dir.to_path_buf()),
            cutoff,
            ..Self::new()
        }
    }

    pub(crate) fn with_exemptions(mut self, exemptions: crate::update::AgeExemptions) -> Self {
        self.exemptions = exemptions;
        self
    }

    /// 実行するプログラムを差し替える (テスト用)
    #[cfg(test)]
    fn with_program(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            directory: None,
            cutoff: None,
            exemptions: Default::default(),
        }
    }

    /// `mise` コマンドが PATH 上にあるかを返す。
    ///
    /// mise のバージョン解決は `mise ls-remote` に完全に依存するため、
    /// 未インストールの環境では依存ごとに同じ fetch エラーが並ぶ。
    /// 呼び出し側はこの判定でマニフェストごとスキップし、警告を 1 回に留める。
    pub fn is_available() -> bool {
        which::which("mise").is_ok()
    }
}

/// ツール名をバックエンドオプション (`[exe=rg]`) の手前で分割する。
///
/// mise の ubi / aqua 等のバックエンドは、ツール名の末尾へブラケット記法で
/// オプションを付けられる (公式ドキュメント `dev-tools/backends/ubi.md`):
///
/// ```text
/// ubi:BurntSushi/ripgrep[exe=rg]
/// ubi:cli/cli[exe=gh][provider=github]
/// ubi:cargo-bins/cargo-binstall[tag_regex=^\d+\.]
/// ```
///
/// 戻り値は `(基底名, オプション部)`。オプション部は最初の `[` を含まない残り全体で、
/// ブラケットが無ければ `None`。
fn split_backend_options(name: &str) -> (&str, Option<&str>) {
    match name.split_once('[') {
        Some((base, options)) => (base, Some(options)),
        None => (name, None),
    }
}

/// ツール名として `mise ls-remote` に渡してよい文字列かを検証する。
///
/// 引数は配列で渡す (シェルを経由しない) 上に `--` でオプションを終端しているため、
/// 混入しても任意コマンド実行にはならない。それでも `-` 始まりの名前はオプションと
/// 解釈されうるので弾き、制御文字 (改行 / NUL 等) はエラー表示や引数の受け渡しを
/// 壊すので拒否する。
///
/// 検証は **基底名** (バックエンドオプションを除いた部分) に対して行い、
/// バックエンド接頭辞付きの名前 (`npm:@scope/pkg` / `ubi:owner/repo` /
/// `go:github.com/x/y` / `cargo:ripgrep`) を通すため記号は控えめに許可する。
/// オプション部 (`[exe=rg]` / `[tag_regex=^\d+\.]`) には `=` / `^` / `\` /
/// バックエンド固有の任意文字が入るため文字種は絞らず、閉じブラケットで終わることと
/// 制御文字を含まないことだけを確認する。以前は文字種ホワイトリストが `[` `]` `=` を
/// 許しておらず、ブラケット記法のツールが `mise ls-remote` を起動する前に
/// `InvalidPackageName` で落ち、恒久的に更新不能だった。
pub(crate) fn is_valid_tool_name(name: &str) -> bool {
    let (base, options) = split_backend_options(name);

    let base_is_valid = !base.is_empty()
        && !base.starts_with('-')
        // `@` はバージョン指定の区切り (`node@20`) なので、ツール名側には
        // scope 付き npm パッケージ (`npm:@scope/pkg`) の先頭にしか現れない
        && base.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '/' | ':' | '@' | '+')
        });

    let options_are_valid = match options {
        // `[` があるなら `]` で閉じていること (壊れた記法をそのまま mise へ渡さない)。
        // `is_control` は改行・NUL を含む制御文字全般を弾く
        Some(options) => options.ends_with(']') && !options.chars().any(char::is_control),
        None => true,
    };

    base_is_valid && options_are_valid
}

/// mise が返す `created_at` を `DateTime<Utc>` に変換する。
///
/// バックエンドによって表記が揺れる:
/// - `2026-08-26T13:05:28.0Z` (RFC 3339)
/// - `2025-03-28T22:04:28.484345` (タイムゾーンなし。UTC とみなす)
///
/// 欠落・不正な日付は実在する日時に置き換えず、公開日不明として返す。
fn parse_created_at(raw: Option<&str>) -> Option<DateTime<Utc>> {
    let text = raw.map(str::trim).filter(|s| !s.is_empty())?;

    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Some(parsed.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return Some(Utc.from_utc_datetime(&naive));
        }
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Some(Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0)?));
    }
    None
}

/// `mise ls-remote --json` の出力を `VersionInfo` に変換する
fn parse_ls_remote_json(package: &str, stdout: &str) -> Result<Vec<VersionInfo>, RegistryError> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let entries: Vec<MiseRemoteVersion> =
        serde_json::from_str(trimmed).map_err(|e| RegistryError::InvalidResponse {
            package: package.to_string(),
            registry: REGISTRY_NAME.to_string(),
            message: e.to_string(),
        })?;

    Ok(entries
        .into_iter()
        .filter(|entry| !entry.version.trim().is_empty())
        .map(|entry| {
            VersionInfo::with_released_at(
                entry.version.trim().to_string(),
                parse_created_at(entry.created_at.as_deref()),
            )
        })
        .collect())
}

#[async_trait]
impl RegistryAdapter for MiseAdapter {
    fn language(&self) -> Language {
        Language::Mise
    }

    fn registry_name(&self) -> &'static str {
        REGISTRY_NAME
    }

    async fn fetch_versions(&self, package: &str) -> Result<Vec<VersionInfo>, RegistryError> {
        let mut versions = self.list(package, self.cutoff).await?;
        // 既定の結果を残し、明示的に許可した版だけを追加する。日付のない backend も対象。
        if self.cutoff.is_some()
            && (self
                .exemptions
                .owner_evidence(crate::update::Source::Mise, package)
                .is_some()
                || self
                    .exemptions
                    .packages
                    .iter()
                    .any(|p| p.source == crate::update::Source::Mise && p.package == package))
        {
            for version in self.list(package, None).await? {
                if self
                    .exemptions
                    .exemption(Language::Mise, package, &version)
                    .is_some()
                    && !versions.contains(&version)
                {
                    versions.push(version);
                }
            }
        }
        Ok(versions)
    }
}

impl MiseAdapter {
    async fn list(
        &self,
        package: &str,
        cutoff: Option<DateTime<Utc>>,
    ) -> Result<Vec<VersionInfo>, RegistryError> {
        if !is_valid_tool_name(package) {
            return Err(RegistryError::InvalidPackageName {
                name: package.to_string(),
                registry: REGISTRY_NAME.to_string(),
                reason: "tool name contains characters that are not allowed".to_string(),
            });
        }

        let age = cutoff
            .map(|cutoff| cutoff.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .unwrap_or_else(|| "0".into());
        // Windows では存在確認と install と同様に、PATH 上の .cmd / .bat を実体パスで渡す。
        #[cfg(windows)]
        let program = crate::package_manager::resolve_program(
            &self.program,
            self.directory
                .as_deref()
                .unwrap_or(std::path::Path::new(".")),
        );
        #[cfg(not(windows))]
        let program = &self.program;
        let mut command = Command::new(program);
        if let Some(dir) = &self.directory {
            command.current_dir(dir);
        }
        let output_future = command
            .arg("ls-remote")
            .arg("--json")
            .arg("--minimum-release-age")
            .arg(&age)
            // 以降を位置引数として扱わせ、`-` 始まりのツール名がオプションに
            // 化けるのを防ぐ
            .arg("--")
            .arg(package)
            .env("MISE_MINIMUM_RELEASE_AGE", &age)
            // `MISE_YES` は渡さない。mise の yes はすべての確認に答え、未信頼の config の
            // 信頼を記録し、コミュニティのプラグインの導入の確認も省く。版の一覧を取るだけの
            // 実行 (dry-run を含む) で利用者の mise の状態を変えず、第三者のコードも動かさない。
            // 子プロセスの stdin は開かないので、確認が要る場合も止まらずに失敗として返る
            .env("MISE_QUIET", "1")
            .kill_on_drop(true)
            .output();

        let output = match tokio::time::timeout(LS_REMOTE_TIMEOUT, output_future).await {
            Ok(result) => result.map_err(|e| RegistryError::NetworkError {
                package: package.to_string(),
                registry: REGISTRY_NAME.to_string(),
                message: format!("failed to run `{} ls-remote`: {}", self.program, e),
            })?,
            Err(_) => {
                return Err(RegistryError::Timeout {
                    package: package.to_string(),
                    registry: REGISTRY_NAME.to_string(),
                });
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = stderr.trim();
            if is_untrusted_config(message) {
                return Err(RegistryError::MiseConfigUntrusted);
            }
            // mise のレジストリに無いツールは "not found in mise tool registry"
            if message.contains("not found in mise tool registry") {
                return Err(RegistryError::PackageNotFound {
                    package: package.to_string(),
                    registry: REGISTRY_NAME.to_string(),
                });
            }
            return Err(RegistryError::NetworkError {
                package: package.to_string(),
                registry: REGISTRY_NAME.to_string(),
                message: format!(
                    "`{} ls-remote {}` exited with {}: {}",
                    self.program,
                    package,
                    output.status,
                    first_line(message)
                ),
            });
        }

        parse_ls_remote_json(package, &String::from_utf8_lossy(&output.stdout))
    }
}

fn is_untrusted_config(message: &str) -> bool {
    message.contains("not trusted") && message.contains("mise trust")
}

#[cfg(test)]
#[test]
fn trust_diagnostic_can_be_on_the_second_line() {
    assert!(is_untrusted_config(
        "parse error\nConfig files are not trusted. Trust them with mise trust"
    ));
    assert!(!is_untrusted_config("parse error"));
}

/// 複数行のエラー出力から先頭行だけを取り出す (メッセージが長くなりすぎるのを防ぐ)
fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("(no output)")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_valid_tool_name() {
        assert!(is_valid_tool_name("node"));
        assert!(is_valid_tool_name("python"));
        assert!(is_valid_tool_name("npm:prettier"));
        assert!(is_valid_tool_name("npm:@biomejs/biome"));
        assert!(is_valid_tool_name("ubi:jdx/usage"));
        assert!(is_valid_tool_name("go:github.com/x/y"));
        assert!(is_valid_tool_name("cargo:ripgrep"));
        assert!(is_valid_tool_name("rust-analyzer"));
    }

    #[test]
    fn test_is_valid_tool_name_rejects_option_like_and_shell_chars() {
        assert!(!is_valid_tool_name(""));
        assert!(!is_valid_tool_name("--json"));
        assert!(!is_valid_tool_name("-x"));
        assert!(!is_valid_tool_name("node; rm -rf /"));
        assert!(!is_valid_tool_name("node`whoami`"));
        assert!(!is_valid_tool_name("node $(id)"));
        assert!(!is_valid_tool_name("node\nls"));
    }

    /// バグ回帰テスト: バックエンドオプション付きのツール名を受理する。
    ///
    /// 以前は文字種ホワイトリストに `[` `]` `=` が無く、`mise ls-remote` を起動する前に
    /// `InvalidPackageName` で落ちていた。parse はこのキーを依存として surface するため、
    /// 毎回 `FetchFailed` でスキップされ **恒久的に更新不能**だった。
    #[test]
    fn test_is_valid_tool_name_accepts_backend_options() {
        assert!(is_valid_tool_name("ubi:BurntSushi/ripgrep[exe=rg]"));
        assert!(is_valid_tool_name("ubi:cli/cli[exe=gh][provider=github]"));
        assert!(is_valid_tool_name(
            r"ubi:cargo-bins/cargo-binstall[tag_regex=^\d+\.]"
        ));
        assert!(is_valid_tool_name(
            "ubi:owner/repo[matching_regex=linux.*musl]"
        ));
        assert!(is_valid_tool_name("aqua:owner/repo[extract_all=true]"));
        assert!(is_valid_tool_name(
            "ubi:owner/repo[api_url=https://example.com/api]"
        ));
    }

    /// オプション部を許しても、基底名の検証と `-` 始まりの拒否は緩めない
    #[test]
    fn test_is_valid_tool_name_still_validates_base_name() {
        assert!(!is_valid_tool_name("-x[exe=rg]"));
        assert!(!is_valid_tool_name("--json[exe=rg]"));
        assert!(!is_valid_tool_name("[exe=rg]"));
        assert!(!is_valid_tool_name("node; rm -rf /[exe=rg]"));
        assert!(!is_valid_tool_name("node`whoami`[exe=rg]"));
        // 閉じていないブラケットは壊れた記法なので渡さない
        assert!(!is_valid_tool_name("ubi:owner/repo[exe=rg"));
        // オプション部に制御文字 (改行 / NUL) は許さない
        assert!(!is_valid_tool_name("ubi:owner/repo[exe=r\ng]"));
        assert!(!is_valid_tool_name("ubi:owner/repo[exe=r\u{0}g]"));
    }

    #[test]
    fn test_split_backend_options() {
        assert_eq!(split_backend_options("node"), ("node", None));
        assert_eq!(
            split_backend_options("ubi:BurntSushi/ripgrep[exe=rg]"),
            ("ubi:BurntSushi/ripgrep", Some("exe=rg]"))
        );
        assert_eq!(
            split_backend_options("ubi:cli/cli[exe=gh][provider=github]"),
            ("ubi:cli/cli", Some("exe=gh][provider=github]"))
        );
    }

    /// バックエンドオプション付きの名前が `fetch_versions` の検証を通り、
    /// 実際に `mise ls-remote` の起動まで進むこと (バイナリが無いので NetworkError)
    #[tokio::test]
    async fn test_fetch_versions_accepts_backend_options() {
        let adapter = MiseAdapter::with_program("depup-nonexistent-mise-binary");
        let err = adapter
            .fetch_versions("ubi:BurntSushi/ripgrep[exe=rg]")
            .await
            .unwrap_err();
        assert!(
            matches!(err, RegistryError::NetworkError { .. }),
            "expected the tool name to pass validation, got: {err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exempt_mise_listing_adds_only_the_selected_version_even_without_dates() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("mise-test");
        crate::test_support::exec::write_script(
            &script,
            r#"#!/bin/sh
if [ "$MISE_MINIMUM_RELEASE_AGE" = 0 ]; then
    printf '[{"version":"1.0.1"},{"version":"1.0.2"}]'
else
    printf '[{"version":"1.0.0"}]'
fi
"#,
            0o700,
        );
        let config: crate::global_config::GlobalConfig =
            toml::from_str("[age_exempt.mise]\npackages=[{name='npm:tool',version='1.0.1'}]")
                .unwrap();
        let adapter = MiseAdapter {
            program: script.to_string_lossy().into(),
            ..MiseAdapter::for_project(dir.path(), Some(Utc::now()))
        }
        .with_exemptions(config.age_exempt);
        let versions = adapter.fetch_versions("npm:tool").await.unwrap();
        assert_eq!(
            versions
                .iter()
                .map(|v| v.version.as_str())
                .collect::<Vec<_>>(),
            ["1.0.0", "1.0.1"]
        );
        assert_eq!(adapter.fetch_versions("tool").await.unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn project_scope_and_cutoff_reach_the_mise_subprocess() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("mise-test");
        crate::test_support::exec::write_script(
            &script,
            "#!/bin/sh\nprintf '%s\\n' \"${MISE_YES-unset}\" \"$PWD\" \"$@\" > invocation\nprintf '[]'\n",
            0o700,
        );
        let cutoff = "2026-09-17T00:00:00Z".parse().unwrap();
        let adapter = MiseAdapter {
            program: script.to_string_lossy().into(),
            ..MiseAdapter::for_project(dir.path(), Some(cutoff))
        };
        adapter.fetch_versions("node").await.unwrap();
        let invocation = std::fs::read_to_string(dir.path().join("invocation")).unwrap();
        let lines: Vec<_> = invocation.lines().collect();
        // depup は mise の確認を自動で承認しない (利用者が自分で設定した値だけが届く)
        assert_eq!(
            lines[0],
            std::env::var("MISE_YES").unwrap_or_else(|_| "unset".into())
        );
        assert_eq!(
            std::fs::canonicalize(lines[1]).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
        assert_eq!(
            &lines[2..],
            [
                "ls-remote",
                "--json",
                "--minimum-release-age",
                "2026-09-17T00:00:00Z",
                "--",
                "node"
            ]
        );
    }

    #[test]
    fn test_parse_created_at_rfc3339() {
        let parsed = parse_created_at(Some("2026-08-26T13:05:28.0Z"));
        assert_eq!(parsed.unwrap().to_rfc3339(), "2026-08-26T13:05:28+00:00");
    }

    /// タイムゾーンなしの表記 (asdf 系プラグインが返す) も UTC として読む
    #[test]
    fn test_parse_created_at_naive() {
        let parsed = parse_created_at(Some("2025-03-28T22:04:28.484345"));
        assert_eq!(
            parsed.unwrap().format("%Y-%m-%d %H:%M:%S").to_string(),
            "2025-03-28 22:04:28"
        );
    }

    #[test]
    fn test_parse_created_at_missing_is_unknown() {
        assert_eq!(parse_created_at(None), None);
        assert_eq!(parse_created_at(Some("")), None);
        assert_eq!(parse_created_at(Some("not a date")), None);
    }

    #[test]
    fn test_parse_ls_remote_json() {
        let json = r#"[
            {"version":"26.7.0","created_at":"2026-08-01T00:00:00.0Z"},
            {"version":"26.8.1","created_at":"2026-08-26T13:05:28.0Z"}
        ]"#;
        let versions = parse_ls_remote_json("node", json).unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].version, "26.7.0");
        assert_eq!(versions[1].version, "26.8.1");
    }

    /// created_at を持たないバックエンド (GitHub tag ベース等) でも取りこぼさない
    #[test]
    fn test_parse_ls_remote_json_without_created_at() {
        let json = r#"[{"version":"1.2.3"},{"version":"1.2.4","prerelease":false}]"#;
        let versions = parse_ls_remote_json("ubi:owner/repo", json).unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].released_at, None);
    }

    #[test]
    fn test_parse_ls_remote_json_empty() {
        assert!(parse_ls_remote_json("node", "").unwrap().is_empty());
        assert!(parse_ls_remote_json("node", "[]").unwrap().is_empty());
    }

    #[test]
    fn test_parse_ls_remote_json_invalid() {
        let err = parse_ls_remote_json("node", "not json").unwrap_err();
        assert!(matches!(err, RegistryError::InvalidResponse { .. }));
    }

    #[tokio::test]
    async fn test_fetch_versions_rejects_invalid_tool_name() {
        let adapter = MiseAdapter::new();
        let err = adapter.fetch_versions("--json").await.unwrap_err();
        assert!(matches!(err, RegistryError::InvalidPackageName { .. }));
    }

    /// mise が見つからない環境でも panic せずエラーとして返す
    #[tokio::test]
    async fn test_fetch_versions_missing_binary_is_error() {
        let adapter = MiseAdapter::with_program("depup-nonexistent-mise-binary");
        let err = adapter.fetch_versions("node").await.unwrap_err();
        assert!(matches!(err, RegistryError::NetworkError { .. }));
    }

    #[test]
    fn test_registry_metadata() {
        let adapter = MiseAdapter::new();
        assert_eq!(adapter.language(), Language::Mise);
        assert_eq!(adapter.registry_name(), "mise");
    }
}
