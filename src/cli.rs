//! depup の CLI 引数解析モジュール

use crate::domain::ChangeLevel;
use clap::{ArgAction, Parser};
use std::path::PathBuf;
use std::time::Duration;

/// `--max-change` 用に `ChangeLevel` をパースする
pub fn parse_change_level(s: &str) -> Result<ChangeLevel, String> {
    ChangeLevel::parse(s)
}

/// 期間文字列をパースする (形式: Nd (日), Nw (週), Nm (月))
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty duration string".to_string());
    }

    let (num_str, unit) = if let Some(n) = s.strip_suffix('d') {
        (n, 'd')
    } else if let Some(n) = s.strip_suffix('w') {
        (n, 'w')
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 'm')
    } else {
        return Err(format!("invalid duration format: {}", s));
    };

    let num: u64 = num_str
        .parse()
        .map_err(|_| format!("invalid number in duration: {}", num_str))?;

    // 単位ごとの秒数 (checked_mul でオーバーフローを防止)
    let unit_secs: u64 = match unit {
        'd' => 24 * 60 * 60,      // 日
        'w' => 7 * 24 * 60 * 60,  // 週
        'm' => 30 * 24 * 60 * 60, // 月 (30日)
        _ => unreachable!(),
    };
    let seconds = num
        .checked_mul(unit_secs)
        .ok_or_else(|| format!("duration is too large: {}", s))?;

    // chrono の DateTime が表現できる年範囲 (±262143 年) を超える age は、
    // `Utc::now() - Duration` が内部で panic するため受け付けない。
    // u64 の乗算オーバーフローだけでは 26 万年〜2.9 億年の帯域が素通りしていた。
    // 上限は domain::age に集約し、プロジェクト設定 (minimumReleaseAge) 経路と
    // 同じ値で検証する。
    crate::domain::checked_age(seconds).ok_or_else(|| format!("duration is too large: {}", s))
}

/// 多言語対応の依存関係アップデーター
#[derive(Parser, Debug, Clone)]
#[command(
    name = "depup",
    about = "Multi-language dependency updater",
    disable_version_flag = true
)]
pub struct CliArgs {
    /// バージョンを表示する
    #[arg(short = 'V', long = "version")]
    pub print_version: bool,

    /// 対象ディレクトリ（既定値: 現在のディレクトリ）
    #[arg(default_value = ".")]
    pub path: PathBuf,

    /// 実行前に対象ディレクトリへ移動する
    #[arg(short = 'C', long = "cd", value_name = "DIR")]
    pub directory: Option<PathBuf>,

    // 一般オプション
    /// 更新せずに Cargo と npm・pnpm の解決済みの版を OSV で監査する
    #[arg(long, conflicts_with_all=["install","github_actions","submodules","no_osv","diff","only","exclude","python","go","php","ruby","mise","java","swift","nuget"])]
    pub audit_lock: bool,

    /// ドライランモード（変更せずに更新予定を表示する）
    #[arg(short = 'n', long)]
    pub dry_run: bool,

    /// 詳細な出力を有効にする
    #[arg(long)]
    pub verbose: bool,

    /// 最小限の出力にする
    #[arg(short, long)]
    pub quiet: bool,

    // 言語フィルタ
    /// Node.js（package.json）の依存関係だけを更新する
    #[arg(long)]
    pub node: bool,

    /// Python（pyproject.toml）の依存関係だけを更新する
    #[arg(long)]
    pub python: bool,

    /// Python の依存を指定したグループだけに絞る（例: dependency-groups.dev、--python を兼ねる）
    #[arg(long, value_name = "PATH", conflicts_with_all = ["github_actions", "submodules", "audit_lock"])]
    pub python_group: Option<crate::manifest::PythonGroup>,

    /// Rust（Cargo.toml）の依存関係だけを更新する
    #[arg(long = "rust")]
    pub rust_lang: bool,

    /// Go（go.mod）の依存関係だけを更新する
    #[arg(long)]
    pub go: bool,

    /// Ruby（Gemfile）の依存関係だけを更新する
    #[arg(long)]
    pub ruby: bool,

    /// PHP（composer.json）の依存関係だけを更新する
    #[arg(long)]
    pub php: bool,

    /// Java（build.gradle）の依存関係だけを更新する
    #[arg(long)]
    pub java: bool,

    /// Swift（Package.swift）の依存関係だけを更新する
    #[arg(long)]
    pub swift: bool,

    /// NuGet の依存関係だけを更新する
    #[arg(long)]
    pub nuget: bool,

    /// mise（mise.toml / .tool-versions）のツールバージョンだけを更新する
    #[arg(long)]
    pub mise: bool,

    /// GitHub Actions の uses と Docker Hub の公開イメージを age に従って固定・更新する（uses のメジャー更新には --max-change major を指定）
    #[arg(long, conflicts_with_all = ["node", "python", "rust_lang", "go", "ruby", "php", "java", "swift", "nuget", "mise", "install", "submodules"])]
    pub github_actions: bool,

    /// Git サブモジュールだけを age に従って更新する（既定は追跡ブランチの先端。OSV は対象外）
    #[arg(long, conflicts_with_all = ["node", "python", "rust_lang", "go", "ruby", "php", "java", "swift", "nuget", "mise", "install"])]
    pub submodules: bool,

    /// --submodules の更新先に age と明示した --max-change を満たす最新の番号付きタグを使う
    #[arg(long, requires = "submodules")]
    pub submodule_tags: bool,

    // パッケージフィルタ
    /// 指定したパッケージを更新対象から除外する（複数回指定可）
    #[arg(long, action = ArgAction::Append)]
    pub exclude: Vec<String>,

    /// 指定したパッケージだけを更新する（複数回指定可）
    #[arg(long, action = ArgAction::Append)]
    pub only: Vec<String>,

    /// 固定バージョンも更新対象に含める
    #[arg(long)]
    pub include_pinned: bool,

    // 経過時間フィルタ
    /// 指定期間以上前にリリースされたバージョンだけへ更新する（例: 2w、10d、1m）
    #[arg(long, value_parser = parse_duration, conflicts_with = "no_age")]
    pub age: Option<Duration>,

    /// 今回の実行ではリリース経過期間フィルタを無効にする（グローバル設定と既定値より優先）
    #[arg(long = "no-age")]
    pub no_age: bool,

    // 脆弱性チェック (OSV.dev)
    /// 更新候補を OSV.dev の脆弱性データベースで確認し、
    /// 重要度と解消件数に基づいて更新を判定する（既定で有効。ネットワーク接続が必要）
    #[arg(long, conflicts_with = "no_osv")]
    pub osv: bool,

    /// 今回の実行では OSV 脆弱性チェックを無効にする（グローバル設定と既定値より優先）
    #[arg(long = "no-osv")]
    pub no_osv: bool,

    /// 既存の脆弱性を修正できる場合でも、既知の脆弱性が残る更新候補をすべて除外する
    #[arg(long = "no-osv-risk-tradeoff")]
    pub no_osv_risk_tradeoff: bool,

    // 変更レベル上限
    /// 許可する最大のバージョン変更レベルを制限する（patch / minor / major）
    /// 既定値は制限なし（メジャー更新を許可）
    #[arg(long, value_parser = parse_change_level)]
    pub max_change: Option<ChangeLevel>,

    // 出力オプション
    /// 結果を JSON 形式で出力する
    #[arg(long)]
    pub json: bool,

    /// 変更を diff 形式で表示する
    #[arg(long)]
    pub diff: bool,

    // インストールオプション
    /// 更新後にパッケージマネージャのインストール処理を実行する
    #[arg(long)]
    pub install: bool,

    /// 推移依存も含めて、pnpm・Cargo の lockfile を解き直す。
    #[arg(long, requires = "install", conflicts_with_all = ["only", "exclude", "max_change"])]
    pub refresh_lock: bool,
}

impl CliArgs {
    /// 書き込む前に、グローバル設定から解決した既定値も検証する。
    pub fn validate_refresh_lock(&self) -> Result<(), String> {
        if self.refresh_lock
            && (!self.install
                || !self.only.is_empty()
                || !self.exclude.is_empty()
                || self.max_change.is_some())
        {
            return Err("--refresh-lock requires --install and cannot be combined with --only, --exclude, or --max-change (including global configuration)".into());
        }
        Ok(())
    }
    /// 言語フィルタが指定されているかを確認する
    pub fn has_language_filter(&self) -> bool {
        !self.selected_languages().is_empty()
    }

    /// CLI フラグで選択された言語の一覧を返す
    /// (順序: Node, Python, Rust, Go, Ruby, PHP, Java, Swift, NuGet, mise)
    pub fn selected_languages(&self) -> Vec<crate::domain::Language> {
        use crate::domain::Language;
        let flags: [(bool, Language); 10] = [
            (self.node, Language::Node),
            (self.python || self.python_group.is_some(), Language::Python),
            (self.rust_lang, Language::Rust),
            (self.go, Language::Go),
            (self.ruby, Language::Ruby),
            (self.php, Language::Php),
            (self.java, Language::Java),
            (self.swift, Language::Swift),
            (self.nuget, Language::NuGet),
            (self.mise, Language::Mise),
        ];
        flags
            .into_iter()
            .filter_map(|(on, lang)| on.then_some(lang))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn submodule_tags_require_explicit_submodule_mode() {
        assert!(CliArgs::try_parse_from(["depup", "--submodule-tags"]).is_err());
        assert!(!CliArgs::parse_from(["depup", "--submodules"]).submodule_tags);
        assert!(CliArgs::parse_from(["depup", "--submodules", "--submodule-tags"]).submodule_tags);
    }

    #[test]
    fn github_actions_is_an_explicit_standalone_mode() {
        assert!(!CliArgs::parse_from(["depup"]).github_actions);
        assert!(CliArgs::parse_from(["depup", "--github-actions", "--age", "2w"]).github_actions);
        for incompatible in ["--install", "--rust", "--mise", "--submodules"] {
            assert!(CliArgs::try_parse_from(["depup", "--github-actions", incompatible]).is_err());
        }
    }

    #[test]
    fn refresh_lock_requires_install_and_rejects_selection_filters() {
        use super::CliArgs;
        use clap::Parser;
        assert!(CliArgs::try_parse_from(["depup", "--install", "--refresh-lock"]).is_ok());
        assert!(CliArgs::try_parse_from(["depup", "--refresh-lock"]).is_err());
        for option in ["--only", "--exclude", "--max-change"] {
            assert!(
                CliArgs::try_parse_from(["depup", "--install", "--refresh-lock", option, "patch"])
                    .is_err()
            );
        }
    }
    use super::*;
    use clap::Parser;

    #[test]
    fn test_default_args() {
        let args = CliArgs::parse_from(["depup"]);
        assert_eq!(args.path, PathBuf::from("."));
        assert!(args.directory.is_none());
        assert!(!args.dry_run);
        assert!(!args.verbose);
        assert!(!args.quiet);
        assert!(!args.node);
        assert!(!args.python);
        assert!(!args.rust_lang);
        assert!(!args.go);
        assert!(args.exclude.is_empty());
        assert!(args.only.is_empty());
        assert!(!args.include_pinned);
        assert!(args.age.is_none());
        assert!(!args.no_age);
        assert!(!args.osv);
        assert!(!args.no_osv);
        assert!(args.max_change.is_none());
        assert!(!args.json);
        assert!(!args.diff);
        assert!(!args.install);
    }

    #[test]
    fn test_cd_short_flag() {
        let args = CliArgs::parse_from(["depup", "-C", "/some/path"]);
        assert_eq!(args.directory, Some(PathBuf::from("/some/path")));
        assert_eq!(args.path, PathBuf::from("."));
    }

    #[test]
    fn test_cd_long_flag() {
        let args = CliArgs::parse_from(["depup", "--cd", "./hoge/fuga"]);
        assert_eq!(args.directory, Some(PathBuf::from("./hoge/fuga")));
        assert_eq!(args.path, PathBuf::from("."));
    }

    #[test]
    fn test_cd_with_path() {
        let args = CliArgs::parse_from(["depup", "--cd", "/work", "./subdir"]);
        assert_eq!(args.directory, Some(PathBuf::from("/work")));
        assert_eq!(args.path, PathBuf::from("./subdir"));
    }

    #[test]
    fn test_path_argument() {
        let args = CliArgs::parse_from(["depup", "/some/path"]);
        assert_eq!(args.path, PathBuf::from("/some/path"));
    }

    #[test]
    fn test_dry_run_short_flag() {
        let args = CliArgs::parse_from(["depup", "-n"]);
        assert!(args.dry_run);
    }

    #[test]
    fn test_dry_run_long_flag() {
        let args = CliArgs::parse_from(["depup", "--dry-run"]);
        assert!(args.dry_run);
    }

    #[test]
    fn test_verbose_flags() {
        let args = CliArgs::parse_from(["depup", "--verbose"]);
        assert!(args.verbose);
    }

    #[test]
    fn test_quiet_flags() {
        let args = CliArgs::parse_from(["depup", "-q"]);
        assert!(args.quiet);

        let args = CliArgs::parse_from(["depup", "--quiet"]);
        assert!(args.quiet);
    }

    #[test]
    fn test_language_filters() {
        let args = CliArgs::parse_from(["depup", "--node"]);
        assert!(args.node);
        assert!(!args.python);

        let args = CliArgs::parse_from(["depup", "--python"]);
        assert!(args.python);

        let args = CliArgs::parse_from(["depup", "--rust"]);
        assert!(args.rust_lang);

        let args = CliArgs::parse_from(["depup", "--go"]);
        assert!(args.go);

        let args = CliArgs::parse_from(["depup", "--java"]);
        assert!(args.java);
        assert!(!args.node);

        let args = CliArgs::parse_from(["depup", "--mise"]);
        assert!(args.mise);
        assert!(!args.node);
        assert_eq!(
            args.selected_languages(),
            vec![crate::domain::Language::Mise]
        );
    }

    #[test]
    fn python_group_selects_python_and_requires_one_qualified_path() {
        use crate::domain::Language;
        let command = ["depup", "--python-group", "dependency-groups.dev"];
        let args = CliArgs::parse_from(command);
        assert_eq!(args.selected_languages(), [Language::Python]);
        let args = CliArgs::parse_from(command.into_iter().chain(["--python", "--node"]));
        assert_eq!(
            args.selected_languages(),
            [Language::Node, Language::Python]
        );
        for invalid in [
            "dev",
            "dependency-groups.",
            "project.name",
            "tool.poetry.group.dev",
        ] {
            assert!(CliArgs::try_parse_from(["depup", "--python-group", invalid]).is_err());
        }
        for incompatible in [
            "--submodules",
            "--github-actions",
            "--python-group=dependency-groups.test",
        ] {
            assert!(CliArgs::try_parse_from(command.into_iter().chain([incompatible])).is_err());
        }
    }

    #[test]
    fn audit_lock_rejects_python_group_even_with_supported_languages() {
        for languages in [vec![], vec!["--node"], vec!["--rust"]] {
            let args = ["depup", "--audit-lock"].into_iter().chain(languages);
            assert!(CliArgs::try_parse_from(args.clone()).is_ok());
            let error =
                CliArgs::try_parse_from(args.chain(["--python-group", "dependency-groups.dev"]))
                    .unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn test_multiple_language_filters() {
        let args = CliArgs::parse_from(["depup", "--node", "--python"]);
        assert!(args.node);
        assert!(args.python);
        assert!(!args.rust_lang);
        assert!(!args.go);
        assert!(!args.java);

        // Java と他の言語の組み合わせテスト
        let args = CliArgs::parse_from(["depup", "--java", "--node"]);
        assert!(args.java);
        assert!(args.node);
        assert!(!args.python);
        assert!(!args.rust_lang);
    }

    #[test]
    fn test_exclude_multiple() {
        let args = CliArgs::parse_from(["depup", "--exclude", "foo", "--exclude", "bar"]);
        assert_eq!(args.exclude, vec!["foo", "bar"]);
    }

    #[test]
    fn test_only_multiple() {
        let args = CliArgs::parse_from(["depup", "--only", "foo", "--only", "bar"]);
        assert_eq!(args.only, vec!["foo", "bar"]);
    }

    #[test]
    fn test_include_pinned() {
        let args = CliArgs::parse_from(["depup", "--include-pinned"]);
        assert!(args.include_pinned);
    }

    #[test]
    fn test_age_days() {
        let args = CliArgs::parse_from(["depup", "--age", "10d"]);
        assert_eq!(args.age, Some(Duration::from_secs(10 * 24 * 60 * 60)));
    }

    #[test]
    fn test_age_weeks() {
        let args = CliArgs::parse_from(["depup", "--age", "2w"]);
        assert_eq!(args.age, Some(Duration::from_secs(2 * 7 * 24 * 60 * 60)));
    }

    #[test]
    fn test_age_months() {
        let args = CliArgs::parse_from(["depup", "--age", "1m"]);
        assert_eq!(args.age, Some(Duration::from_secs(30 * 24 * 60 * 60)));
    }

    #[test]
    fn test_no_age_flag() {
        let args = CliArgs::parse_from(["depup", "--no-age"]);
        assert!(args.no_age);
        assert!(args.age.is_none());
    }

    #[test]
    fn test_age_and_no_age_conflict() {
        // --age と --no-age は同時指定できない
        let result = CliArgs::try_parse_from(["depup", "--age", "1w", "--no-age"]);
        assert!(result.is_err());
    }

    #[test]
    fn test_osv_flag() {
        let args = CliArgs::parse_from(["depup", "--osv"]);
        assert!(args.osv);
        assert!(!args.no_osv);
    }

    #[test]
    fn test_no_osv_flag() {
        let args = CliArgs::parse_from(["depup", "--no-osv"]);
        assert!(args.no_osv);
        assert!(!args.osv);
    }

    #[test]
    fn test_osv_and_no_osv_conflict() {
        // --osv と --no-osv は同時指定できない
        let result = CliArgs::try_parse_from(["depup", "--osv", "--no-osv"]);
        assert!(result.is_err());
    }

    #[test]
    fn test_max_change_values() {
        let args = CliArgs::parse_from(["depup", "--max-change", "patch"]);
        assert_eq!(args.max_change, Some(ChangeLevel::Patch));

        let args = CliArgs::parse_from(["depup", "--max-change", "minor"]);
        assert_eq!(args.max_change, Some(ChangeLevel::Minor));

        let args = CliArgs::parse_from(["depup", "--max-change", "major"]);
        assert_eq!(args.max_change, Some(ChangeLevel::Major));
    }

    #[test]
    fn test_max_change_invalid_rejected() {
        let result = CliArgs::try_parse_from(["depup", "--max-change", "foo"]);
        assert!(result.is_err());
    }

    #[test]
    fn test_json_output() {
        let args = CliArgs::parse_from(["depup", "--json"]);
        assert!(args.json);
    }

    #[test]
    fn test_diff_output() {
        let args = CliArgs::parse_from(["depup", "--diff"]);
        assert!(args.diff);
    }

    #[test]
    fn test_install_flag() {
        let args = CliArgs::parse_from(["depup", "--install"]);
        assert!(args.install);
    }

    #[test]
    fn test_has_language_filter() {
        let args = CliArgs::parse_from(["depup"]);
        assert!(!args.has_language_filter());

        let args = CliArgs::parse_from(["depup", "--node"]);
        assert!(args.has_language_filter());

        let args = CliArgs::parse_from(["depup", "--java"]);
        assert!(args.has_language_filter());
    }

    #[test]
    fn test_parse_duration() {
        assert_eq!(parse_duration("1d").unwrap(), Duration::from_secs(86400));
        assert_eq!(
            parse_duration("7d").unwrap(),
            Duration::from_secs(7 * 86400)
        );
        assert_eq!(
            parse_duration("1w").unwrap(),
            Duration::from_secs(7 * 86400)
        );
        assert_eq!(
            parse_duration("2w").unwrap(),
            Duration::from_secs(14 * 86400)
        );
        assert_eq!(
            parse_duration("1m").unwrap(),
            Duration::from_secs(30 * 86400)
        );
    }

    #[test]
    fn test_parse_duration_invalid() {
        assert!(parse_duration("").is_err());
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("10").is_err());
        assert!(parse_duration("10x").is_err());
    }

    #[test]
    fn test_parse_duration_overflow() {
        // 乗算オーバーフローは panic せずエラーになる
        assert!(parse_duration("213503982334602d").is_err());
        assert!(parse_duration(&format!("{}w", u64::MAX)).is_err());
    }

    /// 回帰テスト: u64 の乗算はオーバーフローしないが chrono の DateTime 範囲
    /// (±262143 年) を超える値は、`Utc::now() - Duration` が内部で panic していた。
    /// 26 万年〜2.9 億年の帯域を parse 時点で弾く。
    #[test]
    fn test_parse_duration_rejects_values_outside_chrono_range() {
        // 1e8 日 ≒ 273,785 年 (u64 乗算は成功するが chrono の範囲外)
        assert!(parse_duration("100000000d").is_err());
        assert!(parse_duration("100000000w").is_err());

        // 減算しても panic しないことを実際に確認する
        for input in ["1w", "52w", "3650d", "1200m"] {
            let duration = parse_duration(input).unwrap();
            let chrono_duration = chrono::Duration::from_std(duration).unwrap();
            let _ = chrono::Utc::now() - chrono_duration;
        }
    }

    #[test]
    fn test_combined_flags() {
        let args = CliArgs::parse_from([
            "depup",
            "/path/to/project",
            "-n",
            "--verbose",
            "--node",
            "--python",
            "--exclude",
            "lodash",
            "--age",
            "2w",
            "--json",
        ]);
        assert_eq!(args.path, PathBuf::from("/path/to/project"));
        assert!(args.dry_run);
        assert!(args.verbose);
        assert!(args.node);
        assert!(args.python);
        assert!(!args.rust_lang);
        assert!(!args.go);
        assert_eq!(args.exclude, vec!["lodash"]);
        assert_eq!(args.age, Some(Duration::from_secs(14 * 86400)));
        assert!(args.json);
    }
}
