//! グローバル設定ファイル (`~/.config/depup/config.toml`) のローダ
//!
//! ユーザー単位の age・公開者の例外・OSV・変更レベルのデフォルトを定義する。
//! 通常実行時に設定が無ければコメント付きの雛形を自動生成する。dry-run とロック監査は読み取りだけを行う
//! (生成に失敗してもツールの動作は続行され、組み込みデフォルトが使われる)。

use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cli::parse_duration;
use crate::domain::ChangeLevel;

/// 組み込みデフォルトの age (1週間)。
///
/// グローバル設定ファイルが存在しないとき、または存在しても `age` が
/// 未指定のときに使用される。
pub const DEFAULT_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// 組み込みデフォルトの OSV 脆弱性チェック (有効)。
///
/// グローバル設定ファイルが存在しないとき、または存在しても `osv` が
/// 未指定のときに使用される。`--no-osv` またはグローバル設定の
/// `osv = false` で無効化できる。
pub const DEFAULT_OSV: bool = true;

/// 初回起動時に書き出されるデフォルト設定の TOML 内容。
///
/// 組み込みデフォルト (age=1w, osv=true) と一致するキーを生成する。
/// オプトアウト項目 (max_change) はコメントアウトしておき、ユーザーが
/// 必要時にアンコメントできるようにする。
pub const DEFAULT_CONFIG_CONTENT: &str = r#"# depup global configuration
# https://github.com/owayo/depup
#
# depup creates this file on the first run without --dry-run or --audit-lock.
# Edit values below to override depup's built-in defaults.

# Default age filter applied to every depup run.
# Accepts the same format as --age: Nd (days), Nw (weeks), Nm (months).
# Override per-run with --age <DURATION> or disable with --no-age.
age = "1w"

# For --submodule-tags only, trust Git dates when there is no GitHub Release.
# Git dates can be backdated and may predate the push. Disabled by default.
# submodule_tag_age_fallback = true

# Check candidate versions against the OSV.dev vulnerability database
# and prefer versions without known vulnerabilities (enabled by default).
# Requires network access; on API errors depup keeps the original candidate.
# Override per-run with --osv / --no-osv.
osv = true

# Updates that fix existing vulnerabilities may introduce new Medium/Low issues
# under the following limits.
# New Medium issues cannot outnumber fixes of Medium-or-higher issues.
# New Medium + Low issues cannot outnumber all known-severity fixes.
# New High, Critical, Unknown, and malware are never allowed by this policy.
# Set false (or pass --no-osv-risk-tradeoff) to require zero advisories.
osv_risk_tradeoff = true

# Limit the maximum allowed version change.
# Accepts: "patch" (allow only patch bumps), "minor" (allow patch + minor),
# or "major" (default — all bumps allowed).
# Override per-run with --max-change <LEVEL>.
# max_change = "minor"

# Optional age exceptions by registry. Either rule can be used on its own.
# All current owners must be listed. See docs/configuration.md.
# [age_exempt.pypi]
# owners = ["example-dev"]
# packages = ["example-package", { name = "another", version = "1.2.3" }]
#
# [age_exempt.mise]
# packages = ["pnpm"]
#
# Cargo Git dependencies on GitHub
# [age_exempt.github]
# owners = ["example-dev"]
# packages = ["example-org/lib"]
"#;

/// 共通設定と実行モード固有の設定を同じ TOML から一度に読み込む。
/// 共通設定だけを構造体リテラルで作る既存の利用者は [`GlobalConfig`] を引き続き使える。
#[derive(Debug, Clone, Default, Deserialize)]
#[non_exhaustive]
pub struct GlobalConfigFile {
    #[serde(flatten)]
    pub common: GlobalConfig,
    /// サブモジュールのタグに GitHub Release がない場合、Git の日時を使う。
    #[serde(default, deserialize_with = "deserialize_tag_age_fallback")]
    pub submodule_tag_age_fallback: bool,
}

// 型の誤りで共通の age まで既定値に戻さない。
fn deserialize_tag_age_fallback<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<bool, D::Error> {
    match toml::Value::deserialize(deserializer)? {
        toml::Value::Boolean(enabled) => Ok(enabled),
        _ => {
            eprintln!(
                "Warning: submodule_tag_age_fallback must be a boolean. Git date fallback disabled."
            );
            Ok(false)
        }
    }
}

/// `~/.config/depup/config.toml` の共通設定。
///
/// 全フィールドはオプショナル。未指定時は組み込みデフォルトが使われる。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GlobalConfig {
    /// 経過時間フィルタのデフォルト (例: `"1w"`, `"10d"`, `"2m"`)。
    /// 未指定の場合は組み込みデフォルト [`DEFAULT_AGE`] が使われる。
    #[serde(default)]
    pub age: Option<String>,

    /// OSV.dev による脆弱性チェックをデフォルトで有効にするか。
    /// 未指定の場合は組み込みデフォルト (`true` = OSV チェック有効) が使われる。
    /// 明示的に `false` を書けば無効化できる。
    #[serde(default)]
    pub osv: Option<bool>,

    /// 解消した問題の重大度・件数の範囲で、新規 Medium / Low を許容する。未指定時も有効。
    #[serde(default)]
    pub osv_risk_tradeoff: Option<bool>,

    /// 許容する変更レベルの上限 (`"patch"` / `"minor"` / `"major"`)。
    /// 未指定の場合は制限なし (= major bumps も許可)。
    #[serde(default)]
    pub max_change: Option<String>,

    /// age だけを免除する確認済みの公開者。
    #[serde(default, deserialize_with = "deserialize_age_exempt")]
    pub age_exempt: crate::update::AgeExemptions,
}

fn deserialize_age_exempt<'de, D>(deserializer: D) -> Result<crate::update::AgeExemptions, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = toml::Value::deserialize(deserializer)?;
    match value.try_into::<crate::update::AgeExemptions>() {
        Ok(mut exemptions) => {
            exemptions.validate();
            Ok(exemptions)
        }
        Err(error) => {
            // 例外の typo で age=2w 等の他の設定まで失われないようにする。
            eprintln!("Warning: invalid age_exempt configuration; exemptions disabled: {error}");
            Ok(crate::update::AgeExemptions::default())
        }
    }
}

impl GlobalConfig {
    /// 既定の設定ファイルパス: `~/.config/depup/config.toml`。
    ///
    /// クロスプラットフォームでの一貫性のため、macOS でも `~/.config/...` を
    /// 使用する (`dirs::config_dir()` ではない)。
    pub fn default_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".config")
            .join("depup")
            .join("config.toml")
    }

    /// 既定パスの共通設定を読み込む。ファイルがなければ雛形を生成する。
    pub fn load() -> Option<Self> {
        GlobalConfigFile::load().map(|config| config.common)
    }

    /// ファイルを作らず、既定パスの共通設定を読み込む。
    pub fn load_existing() -> Option<Self> {
        GlobalConfigFile::load_existing().map(|config| config.common)
    }

    /// 指定パスの共通設定を読み込む。ファイルがなければ雛形を生成する。
    pub fn load_from(path: &Path) -> Option<Self> {
        GlobalConfigFile::load_from(path).map(|config| config.common)
    }

    /// 解釈できない値 (`age` / `max_change`) の警告。設定は実行の始めに 1 回だけ読むので、
    /// 警告も読み込みのとき (進捗の表示の前) に 1 回だけ出す。以前は `age_duration` が
    /// 呼ばれるたびに警告し、マニフェストの数だけ同じ警告を、進捗バーと混ぜて出していた (#176)
    fn value_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some(raw) = self.age.as_deref()
            && let Err(error) = parse_duration(raw)
        {
            warnings.push(format!(
                "invalid 'age' value in global config: {raw} ({error})"
            ));
        }
        if let Some(raw) = self.max_change.as_deref()
            && let Err(error) = ChangeLevel::parse(raw)
        {
            warnings.push(format!(
                "invalid 'max_change' value in global config: {raw} ({error})"
            ));
        }
        warnings
    }

    /// 設定の `age` を [`Duration`] に変換する。
    ///
    /// 未指定 or パース失敗の場合は `None`。警告は読み込みのとき (`load_from`) に 1 回だけ出す。
    pub fn age_duration(&self) -> Option<Duration> {
        parse_duration(self.age.as_deref()?).ok()
    }

    /// 設定の `max_change` を [`ChangeLevel`] に変換する。
    ///
    /// 未指定 or パース失敗の場合は `None`。警告は読み込みのとき (`load_from`) に 1 回だけ出す。
    pub fn max_change_level(&self) -> Option<ChangeLevel> {
        ChangeLevel::parse(self.max_change.as_deref()?).ok()
    }
}

impl GlobalConfigFile {
    /// 既定パスから設定を読み込む。
    ///
    /// ファイルが存在しなければコメント付きの雛形を自動生成してから読み込む
    /// (生成に失敗した場合は警告を出して `None`)。
    /// パース失敗時も警告を出して `None` を返す。
    pub fn load() -> Option<Self> {
        Self::load_from(&GlobalConfig::default_path())
    }

    /// dry-run とロック監査用。既定の設定がなければディレクトリもファイルも作らない。
    pub fn load_existing() -> Option<Self> {
        let path = GlobalConfig::default_path();
        if matches!(path.try_exists(), Ok(false)) {
            return None;
        }
        Self::read_with_warnings(&path)
    }

    /// 指定パスから設定を読み込む。存在しなければ自動生成する。
    pub fn load_from(path: &Path) -> Option<Self> {
        if !path.exists()
            && let Err(e) = generate_default_at(path)
        {
            eprintln!(
                "Warning: failed to create default global config at '{}': {}",
                path.display(),
                e
            );
            return None;
        }

        Self::read_with_warnings(path)
    }

    fn read_with_warnings(path: &Path) -> Option<Self> {
        match Self::read_from(path) {
            Ok(config) => {
                for warning in config.common.value_warnings() {
                    eprintln!("Warning: {warning}");
                }
                Some(config)
            }
            Err(message) => {
                eprintln!("Warning: {message}");
                None
            }
        }
    }

    /// 設定ファイルを読んで解釈する。読めない・UTF-8 でない・TOML として解釈できないときは、
    /// 警告の文言を返す (呼び出し側が警告して組み込みの既定値を使う)。以前は
    /// `read_to_string(...).ok()?` で読み、読み込みに失敗したファイルや、Windows PowerShell 5.1 の
    /// `>` が書く UTF-16 を、警告なしに「設定がない」と同じに扱っていた。`age` を既定より長く
    /// していても、黙って既定の age で更新先を選んでいた (#123)。
    fn read_from(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|error| {
            format!("failed to read global config '{}': {error}", path.display())
        })?;
        let content = String::from_utf8(bytes).map_err(|_| {
            format!(
                "failed to read global config '{}': the file is not UTF-8 text; save it as UTF-8",
                path.display()
            )
        })?;
        toml::from_str::<Self>(&content).map_err(|error| {
            format!(
                "failed to parse global config '{}': {error}",
                path.display()
            )
        })
    }
}

/// 指定パスにデフォルト設定の雛形を書き出す。
///
/// 親ディレクトリが無ければ作成する。既に同名ファイルが存在する場合は
/// 上書きしない (呼び出し側で `path.exists()` を確認すること)。
pub fn generate_default_at(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, DEFAULT_CONFIG_CONTENT)
}

/// グローバル設定と CLI フラグから、許容する変更レベルの上限を決定する。
///
/// 優先順位 (高い順):
/// 1. `--max-change <LEVEL>` が指定されていればその値
/// 2. グローバル設定の `max_change` がパースできればその値
/// 3. それ以外は `None` (= 制限なし、major bumps も許可)
pub fn resolve_max_change(
    cli: Option<ChangeLevel>,
    config: Option<&GlobalConfig>,
) -> Option<ChangeLevel> {
    if let Some(level) = cli {
        return Some(level);
    }
    config.and_then(|cfg| cfg.max_change_level())
}

/// グローバル設定と CLI フラグから、OSV チェックを有効にするか決定する。
///
/// 優先順位 (高い順):
/// 1. `--no-osv` が指定されていれば `false`
/// 2. `--osv` が指定されていれば `true`
/// 3. グローバル設定の `osv` が指定されていればその値
/// 4. それ以外は `true` (組み込みデフォルト = OSV チェック有効)
pub fn resolve_osv(cli_osv: bool, no_osv: bool, config: Option<&GlobalConfig>) -> bool {
    if no_osv {
        return false;
    }
    if cli_osv {
        return true;
    }
    if let Some(cfg) = config
        && let Some(v) = cfg.osv
    {
        return v;
    }
    DEFAULT_OSV
}

#[cfg(test)]
mod tests {
    /// Issue #123: 読めない・UTF-8 でないグローバル設定も、解釈できない設定と同じく警告の
    /// 文言を返す (読めた内容は、BOM 付きの UTF-8 でも読める)。
    #[test]
    fn unreadable_or_non_utf8_global_config_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let utf16: Vec<u8> = [0xFEFF_u16]
            .into_iter()
            .chain("age = \"2w\"\r\n".encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        std::fs::write(&path, utf16).unwrap();
        let error = super::GlobalConfigFile::read_from(&path).err().unwrap();
        assert!(error.contains("not UTF-8"), "{error}");
        // 読み込みに失敗したとき (ディレクトリを指すなど)
        let error = super::GlobalConfigFile::read_from(dir.path())
            .err()
            .unwrap();
        assert!(error.starts_with("failed to read global config"), "{error}");
        // 同じ内容の UTF-8 (BOM 付き) は読める
        std::fs::write(&path, "\u{feff}age = \"2w\"\r\n").unwrap();
        let config = super::GlobalConfigFile::read_from(&path).unwrap();
        assert_eq!(config.common.age.as_deref(), Some("2w"));
    }

    #[test]
    fn age_exempt_normalizes_logins_and_preserves_other_settings_on_errors() {
        let config: super::GlobalConfig = toml::from_str("age = '2w'\nosv = true\n[age_exempt]\ngithub = ['EXAMPLE-dev', 'example-dev', 'bad/name']").unwrap();
        assert_eq!(config.age.as_deref(), Some("2w"));
        assert_eq!(config.age_exempt.github, ["example-dev"]);
        for nested in [
            "github = 42",
            "githb = ['example-dev']",
            "github = ['example-dev', 42]",
        ] {
            let config: super::GlobalConfig =
                toml::from_str(&format!("age = '2w'\nosv = true\n[age_exempt]\n{nested}")).unwrap();
            assert_eq!(
                config.age_duration(),
                Some(std::time::Duration::from_secs(14 * 86400))
            );
            assert_eq!(config.osv, Some(true));
            assert!(config.age_exempt.is_empty());
        }
    }

    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_default_path_under_home_dot_config() {
        let path = GlobalConfig::default_path();
        // 文字列ではなくパスの構成要素で比べる。Windows では区切りが `\` になり、
        // 文字列の `ends_with("depup/config.toml")` は必ず偽になるため
        assert!(
            path.ends_with(".config/depup/config.toml"),
            "unexpected path: {}",
            path.display()
        );
    }

    #[test]
    fn test_load_from_missing_file_auto_generates() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nope.toml");
        assert!(!path.exists());

        let cfg = GlobalConfig::load_from(&path).expect("missing file should be auto-created");
        // 雛形のデフォルトでは age=1w / osv=true が書かれる
        assert_eq!(cfg.age.as_deref(), Some("1w"));
        assert_eq!(cfg.osv, Some(true));
        assert!(path.exists(), "file should be created");
    }

    #[test]
    fn test_load_from_creates_parent_dirs() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested").join("dir").join("config.toml");
        assert!(!path.parent().unwrap().exists());

        let _ = GlobalConfig::load_from(&path).expect("nested path should be created");
        assert!(path.exists());
    }

    #[test]
    fn test_load_from_does_not_overwrite_existing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "age = \"3w\"\n").unwrap();

        let cfg = GlobalConfig::load_from(&path).unwrap();
        assert_eq!(cfg.age.as_deref(), Some("3w"));

        // 中身が上書きされていないことを確認
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, "age = \"3w\"\n");
    }

    #[test]
    fn test_generate_default_at_writes_template() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        generate_default_at(&path).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("depup global configuration"));
        assert!(content.contains("age = \"1w\""));
        assert!(content.contains("\nosv = true"));
    }

    #[test]
    fn submodule_tag_age_preserves_common_settings() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        for (raw, enabled) in [("true", true), ("false", false), ("'true'", false)] {
            std::fs::write(&path, format!(
                "age = '3w'\nosv = false\nsubmodule_tag_age_fallback = {raw}\n[age_exempt]\ngithub = ['Example-dev']\n"
            )).unwrap();
            let file = GlobalConfigFile::load_from(&path).unwrap();
            assert_eq!(file.submodule_tag_age_fallback, enabled);
            assert_eq!(file.common.age.as_deref(), Some("3w"));
            assert_eq!(file.common.osv, Some(false));
            assert_eq!(file.common.age_exempt.github, ["example-dev"]);
            let legacy = GlobalConfig::load_from(&path).unwrap();
            assert_eq!(legacy.age_duration(), file.common.age_duration());
        }
    }

    #[test]
    fn test_default_template_parses_cleanly() {
        // 自動生成テンプレートが GlobalConfigFile としてパース可能であることを保証
        let file: GlobalConfigFile = toml::from_str(DEFAULT_CONFIG_CONTENT).unwrap();
        assert!(!file.submodule_tag_age_fallback);
        let cfg = file.common;
        assert_eq!(cfg.age.as_deref(), Some("1w"));
        assert_eq!(
            cfg.osv,
            Some(DEFAULT_OSV),
            "雛形の osv は組み込みデフォルトと一致する"
        );
    }

    #[test]
    fn test_load_from_empty_file_returns_default() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let cfg = GlobalConfig::load_from(&path).expect("empty file should parse as default");
        assert!(cfg.age.is_none());
    }

    #[test]
    fn test_load_from_valid_age() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "age = \"2w\"\n").unwrap();
        let cfg = GlobalConfig::load_from(&path).unwrap();
        assert_eq!(cfg.age.as_deref(), Some("2w"));
        assert_eq!(
            cfg.age_duration(),
            Some(Duration::from_secs(14 * 24 * 60 * 60))
        );
    }

    #[test]
    fn test_load_from_invalid_toml_returns_none() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "age = =[[[invalid").unwrap();
        assert!(GlobalConfig::load_from(&path).is_none());
    }

    #[test]
    fn test_age_duration_invalid_value_returns_none() {
        let cfg = GlobalConfig {
            age: Some("nonsense".to_string()),
            ..Default::default()
        };
        assert!(cfg.age_duration().is_none());
    }

    /// 回帰テスト (#176): 解釈できない `age` / `max_change` は、読み込みのときの警告に 1 件ずつ
    /// 出し、値は無いものとして扱う
    #[test]
    fn invalid_values_are_reported_as_load_warnings() {
        let config = GlobalConfig {
            age: Some("2weeks".to_string()),
            max_change: Some("huge".to_string()),
            ..Default::default()
        };
        let warnings = config.value_warnings();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].starts_with("invalid 'age' value in global config: 2weeks"));
        assert!(warnings[1].starts_with("invalid 'max_change' value in global config: huge"));
        assert_eq!(config.age_duration(), None);
        assert_eq!(config.max_change_level(), None);

        let valid = GlobalConfig {
            age: Some("2w".to_string()),
            max_change: Some("minor".to_string()),
            ..Default::default()
        };
        assert!(valid.value_warnings().is_empty());
    }

    #[test]
    fn test_age_duration_none_when_unset() {
        let cfg = GlobalConfig::default();
        assert!(cfg.age_duration().is_none());
    }

    #[test]
    fn test_default_age_is_one_week() {
        assert_eq!(DEFAULT_AGE, Duration::from_secs(7 * 24 * 60 * 60));
    }

    #[test]
    fn test_resolve_osv_no_osv_wins() {
        let cfg = GlobalConfig {
            osv: Some(true),
            ..Default::default()
        };
        assert!(!resolve_osv(true, true, Some(&cfg)));
    }

    #[test]
    fn test_resolve_osv_cli_wins_over_config() {
        let cfg = GlobalConfig {
            osv: Some(false),
            ..Default::default()
        };
        assert!(resolve_osv(true, false, Some(&cfg)));
    }

    #[test]
    fn test_resolve_osv_config_when_cli_absent() {
        let cfg = GlobalConfig {
            osv: Some(true),
            ..Default::default()
        };
        assert!(resolve_osv(false, false, Some(&cfg)));
    }

    #[test]
    fn test_resolve_osv_config_false_disables_default() {
        // 組み込みデフォルトが true でも、設定の明示的な false は尊重される
        let cfg = GlobalConfig {
            osv: Some(false),
            ..Default::default()
        };
        assert!(!resolve_osv(false, false, Some(&cfg)));
    }

    #[test]
    fn test_resolve_osv_no_osv_wins_over_default() {
        // 設定なし (= 組み込みデフォルト true) でも --no-osv で無効化できる
        assert!(!resolve_osv(false, true, None));
    }

    #[test]
    fn test_resolve_osv_default_true() {
        assert!(resolve_osv(false, false, None));
        let cfg = GlobalConfig::default();
        assert!(resolve_osv(false, false, Some(&cfg)));
    }

    #[test]
    fn test_load_from_with_both_age_and_osv() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "age = \"2w\"\nosv = true\n").unwrap();
        let cfg = GlobalConfig::load_from(&path).unwrap();
        assert_eq!(cfg.age.as_deref(), Some("2w"));
        assert_eq!(cfg.osv, Some(true));
    }
}
