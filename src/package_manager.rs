//! 更新後の依存関係インストールのためのパッケージマネージャ連携
//!
//! このモジュールが提供する機能:
//! - インストール済みパッケージマネージャの検出
//! - 各言語のインストールコマンドの実行
//! - `--age` 指定時の transitive 依存 age 制約注入 (対応 PM のみ)

use crate::domain::Language;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

/// パッケージマネージャーの更新は、全体を解き直す場合と適用した依存だけを更新する場合がある。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallScope {
    Full,
    /// pnpm 本体だけを同期するときは、プロジェクトの依存を再解決せず boot の固定版を反映する。
    PnpmVersion,
    /// 明示的な lock の再解決。pnpm と Cargo だけが対応する。
    Refresh,
    /// 計画側がすでに確定したルートで、Cargo の全体更新を行う。
    CargoFull,
    Packages(Vec<String>),
    /// 無関係な Cargo パッケージの固定を外さず、変更した要件を整合させる。
    CargoWorkspace,
}

/// 保存の準備と実行で、解決済みの同じコマンドを共有する。
#[derive(Debug, Clone)]
pub struct PreparedInstall {
    pub language: Language,
    pub directory: PathBuf,
    pub package_manager: &'static str,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub program: PathBuf,
    /// 子プロセスの PATH の先頭に置くディレクトリ。mise が入れ直したパッケージマネージャーを
    /// 起動するときに、lifecycle script が名前で呼んでも同じ版に届くようにする (#237)
    pub path_prefix: Option<PathBuf>,
    /// 相対時間しか渡せない場合も、子プロセスを起動する時点で境界を計算する。
    pub resolution_cutoff: Option<chrono::DateTime<chrono::Utc>>,
}

fn resolution_age(pm: &str, version: &str, age: Duration) -> Option<(&'static str, String)> {
    let version = version
        .split_whitespace()
        .find_map(|s| semver::Version::parse(s).ok())?;
    let seconds = age
        .as_secs()
        .saturating_add(u64::from(age.subsec_nanos() > 0));
    match pm {
        "cargo" if version >= semver::Version::new(1, 100, 0) => Some((
            "CARGO_REGISTRY_GLOBAL_MIN_PUBLISH_AGE",
            format!("{seconds} seconds"),
        )),
        "yarn" if version >= semver::Version::new(4, 10, 0) => Some((
            "YARN_NPM_MINIMAL_AGE_GATE",
            seconds.div_ceil(60).to_string(),
        )),
        _ => None,
    }
}

impl PreparedInstall {
    fn apply_cutoff(&self, command: &mut Command) {
        let Some(cutoff) = self.resolution_cutoff else {
            return;
        };
        match self.package_manager {
            "npm" | "pip" => {
                let name = if self.package_manager == "npm" {
                    "npm_config_before"
                } else {
                    "PIP_UPLOADED_PRIOR_TO"
                };
                command.env(
                    name,
                    cutoff.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                );
            }
            "cargo" | "yarn" => {
                // 未対応の版に未知の設定を渡さない。版が分からない場合も既存の監査は行う。
                let mut probe = Command::new(&self.program);
                if let Some(path) = self.path_prefix.as_deref().and_then(prepend_path) {
                    probe.env("PATH", path);
                }
                if let Ok(output) = probe.current_dir(&self.directory).arg("--version").output()
                    && output.status.success()
                    && let Some((name, value)) = resolution_age(
                        self.package_manager,
                        &String::from_utf8_lossy(&output.stdout),
                        (chrono::Utc::now() - cutoff).to_std().unwrap_or_default(),
                    )
                {
                    command.env(name, value);
                }
            }
            _ => {}
        }
    }
}

/// mise が入れ直した Node のパッケージマネージャーの実体 (#237)。
///
/// `mise exec -- depup` や PATH 方式の `mise activate` では、depup の起動時の PATH に
/// 更新前の版のディレクトリが残る。この実行で mise の宣言を更新したマネージャーは、
/// `mise install` の後に mise に解決し直させた実体を、install から最終検証まで共有する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedManager {
    pub manager: &'static str,
    /// 起動する実行ファイル
    pub program: PathBuf,
    /// 実行ファイルのあるディレクトリ ([`PreparedInstall::path_prefix`] に使う)
    pub bin_dir: PathBuf,
}

/// `directory` を先頭に置いた子プロセス用の PATH。区切り文字を含むなどで組み立てられなければ `None`。
pub(crate) fn prepend_path(directory: &Path) -> Option<std::ffi::OsString> {
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(
        std::iter::once(directory.to_path_buf()).chain(std::env::split_paths(&inherited)),
    )
    .ok()
}

/// パッケージマネージャの実行ファイルを PATH から解決する。
///
/// Windows では `npm` / `pnpm` / `yarn` / `bun` / `composer` / `gradle` などが
/// `.cmd` / `.bat` シムとして配布される。`Command::new("pnpm")` は内部の
/// `CreateProcessW` 呼び出しで拡張子無しを `.exe` として解決しようとするため、
/// シムしか無い環境では `program not found` で失敗する (Issue #1)。
///
/// `which` クレートは PATHEXT を考慮して実体パス (例: `C:\...\pnpm.cmd`) を
/// 返すため、それを直接 `Command::new` に渡すことで `.cmd` / `.bat` シムを
/// 起動できる。フルパスの `.cmd` / `.bat` を `Command::new` に渡した場合は
/// Rust 標準ライブラリ (1.77+) の引数自動エスケープが効くため、
/// CVE-2024-24576 (BatBadBut) の影響も緩和される。
///
/// 解決に失敗した場合は元のプログラム名をそのまま返し、呼び出し側で
/// 従来どおりの `program not found` エラーを返せるようにする。
///
/// `./gradlew` のようにセパレータを含む名前は `working_dir` 基準で解決する。
/// `which::which` はプロセスの CWD 基準で絶対化するため、モノレポで
/// `depup --install` をルートから実行するとサブプロジェクトの wrapper ではなく
/// ルートの `gradlew` (別の Gradle ディストリビューション) を起動していた。
pub(crate) fn resolve_program(program: &str, working_dir: &Path) -> PathBuf {
    // 相対ディレクトリをそのまま渡すと、返された ./android/gradlew を
    // 子プロセスが ./android からもう一度たどる。リンクは解決せず絶対化する。
    let Ok(base) = std::path::absolute(working_dir) else {
        return PathBuf::from(program);
    };
    which::which_in(program, std::env::var_os("PATH"), base)
        .unwrap_or_else(|_| PathBuf::from(program))
}

/// `poetry --version` の出力から、lock 済みの版を保ったまま lock を更新する引数を決める (#87)。
///
/// Poetry 1.8 以降の `poetry install` は、pyproject.toml の依存と poetry.lock の content-hash が
/// 合わないと失敗する。depup は直前に pyproject.toml を書き換えるので、install の前に lock を
/// 更新する。Poetry 2 以降の `poetry lock` は既定で lock 済みの版を保ち、`--no-update` を持たない。
/// 1.x の `poetry lock` は既定ですべてを更新するので、保つには `--no-update` が要る。
/// 版を読めなければ、推測した引数で lock を書き換えずに失敗させる。
pub(crate) fn poetry_lock_args(version_output: &str) -> Result<Vec<String>, String> {
    let major = version_output
        .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')'))
        .find_map(|token| {
            let (major, rest) = token.split_once('.')?;
            (!major.is_empty()
                && major.bytes().all(|byte| byte.is_ascii_digit())
                && rest.starts_with(|c: char| c.is_ascii_digit()))
            .then_some(major)
        })
        .and_then(|major| major.parse::<u64>().ok());
    match major {
        Some(major) if major >= 2 => Ok(vec!["lock".into()]),
        Some(1) => Ok(vec!["lock".into(), "--no-update".into()]),
        _ => Err(format!(
            "Cannot determine the Poetry version to update poetry.lock (poetry --version printed {:?})",
            version_output.trim()
        )),
    }
}

/// パッケージマネージャのインストール結果
#[derive(Debug, Clone)]
pub struct InstallResult {
    /// 使用された言語/パッケージマネージャ
    pub language: Language,
    /// 実行されたコマンド
    pub command: String,
    /// コマンドが成功したかどうか
    pub success: bool,
    /// コマンドの標準出力
    pub stdout: String,
    /// コマンドの標準エラー出力
    pub stderr: String,
}

impl InstallResult {
    /// 成功したインストール結果を作成する
    pub fn success(language: Language, command: String, stdout: String, stderr: String) -> Self {
        Self {
            language,
            command,
            success: true,
            stdout,
            stderr,
        }
    }

    /// 失敗したインストール結果を作成する
    pub fn failure(language: Language, command: String, stdout: String, stderr: String) -> Self {
        Self {
            language,
            command,
            success: false,
            stdout,
            stderr,
        }
    }

    /// スキップされた結果を作成する (パッケージマネージャが見つからない場合)
    pub fn skipped(language: Language) -> Self {
        Self {
            language,
            command: String::new(),
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}

/// パッケージマネージャのインストールコマンドを実行するトレイト
pub trait PackageManagerRunner {
    /// 指定されたディレクトリで言語のインストールコマンドを実行する。
    ///
    /// `min_age` が `Some` の場合、対応する PM には transitive 依存にも age 制約が
    /// 効くようなオプションを注入する (例: pnpm の `--config.minimumReleaseAge`)。
    /// 非対応 PM では無視される。
    fn run_install(
        &self,
        language: Language,
        working_dir: &Path,
        min_age: Option<Duration>,
    ) -> InstallResult;
}

/// 実際のコマンドを実行するデフォルトのパッケージマネージャランナー
#[derive(Debug, Default)]
pub struct SystemPackageManager;

impl SystemPackageManager {
    /// 新しいシステムパッケージマネージャを作成する
    pub fn new() -> Self {
        Self
    }

    /// 使用する Node.js パッケージマネージャを検出する
    fn detect_node_pm(&self, working_dir: &Path) -> Option<&'static str> {
        self.detect_node_pm_with_source(working_dir)
            .map(|(pm, _)| pm)
    }

    /// 選択結果と根拠を同じ判定から返す。lockfile があれば従来の優先順位を保つ。
    pub(crate) fn detect_node_pm_with_source(
        &self,
        working_dir: &Path,
    ) -> Option<(&'static str, &'static str)> {
        for (file, pm) in [
            ("pnpm-lock.yaml", "pnpm"),
            ("yarn.lock", "yarn"),
            ("bun.lock", "bun"),
            ("bun.lockb", "bun"),
            ("npm-shrinkwrap.json", "npm"),
            ("package-lock.json", "npm"),
        ] {
            if working_dir.join(file).exists() {
                return Some((pm, file));
            }
        }
        let manifest = working_dir.join("package.json");
        let has_manifest = manifest.is_file();
        let declared = std::fs::read_to_string(manifest)
            .ok()
            .and_then(|content| {
                serde_json::from_str::<serde_json::Value>(
                    crate::manifest::split_utf8_bom(&content).1,
                )
                .ok()
            })
            .and_then(|value| {
                let (name, version) = value.get("packageManager")?.as_str()?.split_once('@')?;
                if version.is_empty() {
                    return None;
                }
                match name {
                    "npm" => Some("npm"),
                    "pnpm" => Some("pnpm"),
                    "yarn" => Some("yarn"),
                    "bun" => Some("bun"),
                    _ => None,
                }
            });
        if let Some(pm) = declared {
            return Some((pm, "package.json#packageManager"));
        }
        for (file, pm) in [
            ("pnpm-workspace.yaml", "pnpm"),
            (".yarnrc.yml", "yarn"),
            ("bunfig.toml", "bun"),
        ] {
            // pnpm workspace のルートは、メンバーの package.json だけでも install できる。
            if (has_manifest || pm == "pnpm") && working_dir.join(file).is_file() {
                return Some((pm, file));
            }
        }
        has_manifest.then_some(("npm", "package.json"))
    }

    /// 使用する Python パッケージマネージャを検出する
    fn detect_python_pm(&self, working_dir: &Path) -> Option<&'static str> {
        // ロックファイル/設定を優先順位に従ってチェック
        if working_dir.join("uv.lock").exists() {
            return Some("uv");
        }
        if working_dir.join("poetry.lock").exists() {
            return Some("poetry");
        }
        // Rye が生成するロックファイルは requirements.lock / requirements-dev.lock
        // ("rye.lock" というファイルは存在しない)
        if working_dir.join("requirements.lock").exists()
            || working_dir.join("requirements-dev.lock").exists()
        {
            return Some("rye");
        }
        if working_dir.join("Pipfile.lock").exists() {
            return Some("pipenv");
        }
        // 特定のツール設定を持つ pyproject.toml をチェック
        if working_dir.join("pyproject.toml").exists() {
            if std::fs::read_to_string(working_dir.join("pyproject.toml"))
                .ok()
                .and_then(|text| {
                    toml::from_str::<toml::Value>(crate::manifest::split_utf8_bom(&text).1).ok()
                })
                .is_some_and(|data| {
                    data.get("tool")
                        .and_then(|v| v.get("uv"))
                        .and_then(|v| v.get("workspace"))
                        .is_some()
                })
            {
                return Some("uv");
            }
            // 専用の指定がない単独のプロジェクトは pip を使う。
            return Some("pip");
        }
        if working_dir.join("requirements.txt").exists() {
            return Some("pip");
        }
        None
    }

    /// Tauri プロジェクトかどうかを検出する (src-tauri/Cargo.toml が存在するか)
    fn detect_tauri_project(&self, working_dir: &Path) -> bool {
        working_dir.join("src-tauri/Cargo.toml").exists()
    }

    /// パッケージマネージャのインストールコマンドの引数を決定する。
    ///
    /// `min_age` が指定されていれば CLI フラグでネイティブに受ける PM のみここで追加する:
    /// - uv: `--exclude-newer <RFC3339 datetime>` (公式 CLI フラグ)
    /// - Bun: `--minimum-release-age=<秒>`
    /// - mise: `--minimum-release-age <期間>` (ツール単位の設定も上書きする)
    ///
    /// pnpm は `minimumReleaseAge` 用の公式 CLI フラグが無い (pnpm v10.33 時点で
    /// 未実装: https://github.com/pnpm/pnpm/issues/11224) ため、引数ではなく
    /// 環境変数経由で指定する。`get_install_env` を参照。
    #[cfg(test)]
    fn get_install_command_args(&self, pm: &str, min_age: Option<Duration>) -> Vec<String> {
        self.get_install_command_args_for_policy(
            pm,
            &crate::update::AgePolicy {
                min_age,
                evaluated_at: chrono::Utc::now(),
                exemptions: Default::default(),
            },
        )
    }

    fn get_install_command_args_for_policy(
        &self,
        pm: &str,
        policy: &crate::update::AgePolicy,
    ) -> Vec<String> {
        let mut out: Vec<String> = self
            .get_install_command(pm)
            .into_iter()
            .map(String::from)
            .collect();
        if pm == "bun" {
            out.extend(policy.install_min_age().map(bun_age_arg));
        } else if let Some(cutoff) = policy.cutoff() {
            match pm {
                "uv" => out.push("--exclude-newer".into()),
                "mise" => out.push("--minimum-release-age".into()),
                _ => return out,
            }
            // 絶対日時を渡して、子プロセス開始までの待ち時間で境界を動かさない。
            out.push(cutoff.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        } else if pm == "mise" {
            // 解決済みの無効化を、mise のグローバル設定や既定値で復活させない。
            out.extend(["--minimum-release-age".into(), "0".into()]);
        }
        out
    }

    pub(crate) fn scoped_install_args(
        &self,
        pm: &str,
        policy: &crate::update::AgePolicy,
        scope: &InstallScope,
    ) -> Result<Vec<String>, String> {
        let mut args = self.get_install_command_args_for_policy(pm, policy);
        match (pm, scope) {
            ("pnpm", InstallScope::PnpmVersion) => {
                return Ok(vec!["pnpm".into(), "--version".into()]);
            }
            ("cargo", InstallScope::Refresh) => {}
            ("pnpm", InstallScope::Refresh) => {
                args = vec![
                    "pnpm".into(),
                    "update".into(),
                    "--no-save".into(),
                    "--lockfile-only".into(),
                    "--ignore-scripts".into(),
                ];
            }
            (_, InstallScope::Refresh) => {
                return Err(format!(
                    "--refresh-lock is supported only by pnpm and Cargo; selected package manager: {pm}"
                ));
            }
            ("cargo", InstallScope::CargoFull) => {}
            ("cargo", InstallScope::CargoWorkspace) => args.push("--workspace".into()),
            ("cargo", InstallScope::Packages(packages)) if !packages.is_empty() => {
                for package in packages {
                    if !valid_cargo_selector(package) {
                        return Err("Invalid package ID for scoped Cargo update".into());
                    }
                    args.extend(["--package".into(), package.clone()]);
                }
            }
            ("composer", InstallScope::Packages(packages)) if !packages.is_empty() => {
                if packages.iter().any(|package| !valid_composer_name(package)) {
                    return Err("Invalid package name for scoped Composer update".into());
                }
                args.extend([
                    "--with-all-dependencies".into(),
                    "--minimal-changes".into(),
                    "--".into(),
                ]);
                args.extend(packages.iter().cloned());
            }
            (_, InstallScope::Full) => {}
            _ => return Err("Invalid or empty package-manager update scope".into()),
        }
        if policy.cutoff().is_some() && matches!(pm, "pnpm" | "bun") {
            let start = args.len();
            for rule in policy.exemptions.npm_packages() {
                let selector = match &rule.version {
                    Some(version) => format!("{}@{version}", rule.package),
                    None => rule.package.clone(),
                };
                if pm == "pnpm" {
                    args.push(format!("--config.minimumReleaseAgeExclude={selector}"));
                } else {
                    args.extend(["--minimum-release-age-excludes".into(), selector]);
                }
            }
            // pnpm 10 は 1 回だと配列として解釈しない。同じ値を繰り返せば対象を増やさず配列になる。
            if pm == "pnpm" && args.len() == start + 1 {
                args.push(args[start].clone());
            }
        }
        Ok(args)
    }

    /// パッケージマネージャ実行時に追加する環境変数を決定する。
    ///
    /// - **pnpm**: `npm_config_minimum_release_age=<分>` と
    ///   `pnpm_config_minimum_release_age=<分>` の両方で設定を注入する。
    ///   npm 互換の設定を読む版と pnpm 独自の設定を読む版の両方へ同じ値を渡す。
    ///   未対応の版や既存 lock にも備え、install 後に実際の版を監査する。
    /// - **uv (preview)**: `UV_MALWARE_CHECK=1` を常に注入し、`uv sync`
    ///   実行時に OSV の MAL advisories と locked resolution を照合する
    ///   ライトウェイトなマルウェアチェックを有効化する (Astral の preview
    ///   機能。`uv audit` 機能の一部)。未対応の uv バージョンではこの
    ///   env var は未知の設定として無視される (graceful no-op)。
    /// - **mise**: `MISE_MINIMUM_RELEASE_AGE=<期間>` で、`mise install` が
    ///   前方一致指定 (`node = "26"`) を解決するときにも age 制約を効かせる。
    ///   depup が完全版へ書き換えた依存には影響しないが、部分指定のまま残る
    ///   ツールでは mise 側の解決に効く。
    /// - **yarn**: `YARN_ENABLE_IMMUTABLE_INSTALLS=false`。Yarn 2 以降は CI で
    ///   immutable install が既定になり、depup が書き換えた package.json に合わせて
    ///   lock を更新できず失敗する。Yarn 1 はこの設定を読まない。
    /// - 他 PM: 現状追加なし。
    fn get_install_env(&self, pm: &str, min_age: Option<Duration>) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = Vec::new();
        if let Some(age) = min_age
            && pm == "pnpm"
        {
            // 分への切り捨てでプロジェクトの秒単位の制約を弱めない。
            let minutes = pnpm_age_minutes(age);
            env.push((
                "npm_config_minimum_release_age".to_string(),
                minutes.to_string(),
            ));
            env.push((
                "pnpm_config_minimum_release_age".to_string(),
                minutes.to_string(),
            ));
        }
        if pm == "mise" {
            // mise は humantime 表記を受け付ける (`604800s` のような秒指定も可)
            env.push((
                "MISE_MINIMUM_RELEASE_AGE".to_string(),
                min_age.map_or_else(
                    || "0".into(),
                    |age| format!("{}s", age.as_secs() + u64::from(age.subsec_nanos() != 0)),
                ),
            ));
        }
        if pm == "uv" {
            env.push(("UV_MALWARE_CHECK".to_string(), "1".to_string()));
        }
        if pm == "yarn" {
            env.push((
                "YARN_ENABLE_IMMUTABLE_INSTALLS".to_string(),
                "false".to_string(),
            ));
        }
        env
    }

    /// パッケージマネージャのインストールコマンドを取得する
    fn get_install_command(&self, pm: &str) -> Vec<&'static str> {
        match pm {
            // Node.js パッケージマネージャ
            "npm" => vec!["npm", "install"],
            "yarn" => vec!["yarn", "install"],
            // pnpm は CI (`CI=true`) では既定で `--frozen-lockfile` になる。depup は直前に
            // package.json を書き換えているので、lock を更新できない install は必ず失敗する。
            // `composer update` / `cargo update` と同じく、lock の更新を前提に明示する
            "pnpm" => vec!["pnpm", "install", "--no-frozen-lockfile"],
            "bun" => vec!["bun", "install"],
            // Python パッケージマネージャ
            "pip" => vec!["pip", "install", "-e", "."],
            "uv" => vec!["uv", "sync"],
            "poetry" => vec!["poetry", "install"],
            "rye" => vec!["rye", "sync"],
            "pipenv" => vec!["pipenv", "install"],
            // Rust の処理
            "cargo" => vec!["cargo", "update"],
            // Go 1.17 以降の引数なし download は本体のハッシュを go.sum に保存しない。
            // tidy でハッシュと、新版が必要とする間接依存の require を揃える。
            "go" => vec!["go", "mod", "tidy"],
            // Ruby の処理
            "bundle" => vec!["bundle", "install"],
            // PHP の処理。
            // `composer install` は composer.lock があるとそこに書かれた版をそのまま入れる
            // ため、depup が composer.json へ書いた新しい制約が反映されない
            // (「lock ファイルが composer.json と一致しない」警告を出して旧版を入れるか、
            // lock が root 要件を満たせない場合はエラーで失敗する)。制約変更を lock へ
            // 反映できるのは `composer update` だけなので、Rust の `cargo update` と同じ方針にする。
            "composer" => vec!["composer", "update"],
            // Java/Gradle の処理
            "gradle" => vec!["gradle", "dependencies"],
            "./gradlew" => vec!["./gradlew", "dependencies"],
            "./gradlew.bat" => vec!["./gradlew.bat", "dependencies"],
            // Swift の処理
            "swift" => vec!["swift", "package", "resolve"],
            // mise の処理。`mise install` は設定ファイルに書かれたバージョンを
            // そのまま入れる (`mise upgrade` と違い、depup が書いた版を尊重する)。
            // lockfile 設定が有効なら mise.lock もここで更新される。
            "mise" => vec!["mise", "install"],
            _ => vec![],
        }
    }

    /// コマンドを実行して出力をキャプチャする。
    ///
    /// プログラム名 (`command[0]`) は `resolve_program` で PATH 解決してから
    /// `Command::new` に渡す。Windows で `.cmd` / `.bat` シムしか無い PM
    /// (`pnpm`, `composer.bat`, `gradle.bat` 等) を起動するための対応 (Issue #1)。
    fn run_command(
        &self,
        command: &[&str],
        working_dir: &Path,
        env: &[(String, String)],
    ) -> std::io::Result<Output> {
        if command.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Empty command",
            ));
        }

        let program = resolve_program(command[0], working_dir);
        let mut cmd = Command::new(&program);
        cmd.args(&command[1..]).current_dir(working_dir);
        for (key, value) in env {
            cmd.env(key, value);
        }
        cmd.output()
    }
}

/// Bun は相対秒数を取るので、候補選択時の境界を緩めないよう端数を切り上げる。
pub(crate) fn bun_age_arg(age: Duration) -> String {
    let seconds = age
        .as_secs()
        .saturating_add(u64::from(age.subsec_nanos() != 0));
    format!("--minimum-release-age={seconds}")
}

/// pnpm の分単位設定へ変換し、端数秒・ナノ秒も切り上げる。
pub(crate) fn pnpm_age_minutes(age: Duration) -> u64 {
    age.as_secs().div_ceil(60)
        + u64::from(age.subsec_nanos() != 0 && age.as_secs().is_multiple_of(60))
}

impl SystemPackageManager {
    /// 配布物・スクリプト・JAR を揃えるため、Wrapper タスクを2回実行する。
    pub fn update_gradle_wrapper(&self, project_dir: &Path, version: &str) -> Result<(), String> {
        if version.is_empty()
            || !version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        {
            return Err("invalid Gradle Wrapper version".to_string());
        }
        let script = if cfg!(windows) {
            "./gradlew.bat"
        } else {
            "./gradlew"
        };
        if !project_dir.join(script).is_file() {
            return Err(format!("Gradle Wrapper script is missing: {script}"));
        }
        for pass in 1..=2 {
            let output = self
                .run_command(
                    &[script, "wrapper", "--gradle-version", version],
                    project_dir,
                    &[],
                )
                .map_err(|error| format!("Gradle Wrapper pass {pass} failed: {error}"))?;
            if !output.status.success() {
                return Err(format!(
                    "Gradle Wrapper pass {pass} failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
        }
        Ok(())
    }

    /// 言語に対応するパッケージマネージャと、その実行ディレクトリを決める。
    ///
    /// 実行ディレクトリは通常 `working_dir` と同じだが、Tauri プロジェクトの Rust だけは
    /// `src-tauri` を使う。対応するマニフェストが無ければ `None` (= スキップ)。
    ///
    /// install 実行前に「どの PM が選ばれるか」を知る必要がある呼び出し側
    /// (`--age` の transitive 対応可否の通知) からも使うため公開している。
    pub fn resolve_package_manager(
        &self,
        language: Language,
        working_dir: &Path,
    ) -> Option<(PathBuf, &'static str)> {
        /// マニフェストのいずれかが存在すれば指定の PM を選ぶ
        fn pm_if_any_exists(
            working_dir: &Path,
            manifests: &[&str],
            pm: &'static str,
        ) -> Option<&'static str> {
            manifests
                .iter()
                .any(|manifest| working_dir.join(manifest).exists())
                .then_some(pm)
        }

        let pm = match language {
            Language::Node => self.detect_node_pm(working_dir),
            Language::Python => self.detect_python_pm(working_dir),
            Language::Rust => {
                // Tauri プロジェクトでは src-tauri 側の Cargo.toml を対象にする
                if self.detect_tauri_project(working_dir) {
                    return Some((working_dir.join("src-tauri"), "cargo"));
                }
                pm_if_any_exists(working_dir, &["Cargo.toml"], "cargo")
            }
            Language::Go => pm_if_any_exists(working_dir, &["go.mod"], "go"),
            // NuGet では MSBuild を起動せず、マニフェストだけを書き換える。
            Language::NuGet => None,
            Language::Ruby => pm_if_any_exists(working_dir, &["Gemfile"], "bundle"),
            Language::Php => pm_if_any_exists(working_dir, &["composer.json"], "composer"),
            // gradlew が利用可能ならそちらを優先し、なければ gradle にフォールバック
            Language::Java => {
                let (script, command) = if cfg!(windows) {
                    ("gradlew.bat", "./gradlew.bat")
                } else {
                    ("gradlew", "./gradlew")
                };
                pm_if_any_exists(working_dir, &[script], command).or_else(|| {
                    pm_if_any_exists(working_dir, &["build.gradle", "build.gradle.kts"], "gradle")
                })
            }
            Language::Swift => pm_if_any_exists(working_dir, &["Package.swift"], "swift"),
            // mise 設定ファイル (TOML 形式 / .tool-versions) のいずれかがあれば
            // `mise install` でツールを入れ直す
            Language::Mise => {
                let mut candidates: Vec<&str> = crate::manifest::MISE_CONFIG_FILENAMES.to_vec();
                candidates.push(crate::manifest::TOOL_VERSIONS_FILENAME);
                pm_if_any_exists(working_dir, &candidates, "mise")
            }
        }?;

        Some((working_dir.to_path_buf(), pm))
    }
}

impl SystemPackageManager {
    /// 候補選択時の cutoff を保持したまま install を実行する。
    pub fn run_install_with_age_policy(
        &self,
        language: Language,
        working_dir: &Path,
        policy: &crate::update::AgePolicy,
    ) -> InstallResult {
        self.run_install_scoped(language, working_dir, policy, &InstallScope::Full)
    }

    /// 適用に成功した更新から計画した選択引数を使い、install を実行する。
    pub fn run_install_scoped(
        &self,
        language: Language,
        working_dir: &Path,
        policy: &crate::update::AgePolicy,
        scope: &InstallScope,
    ) -> InstallResult {
        match self.prepare_install(language, working_dir, policy, scope) {
            Ok(Some(prepared)) => self.run_prepared_install(&prepared),
            Ok(None) => InstallResult::skipped(language),
            Err(error) => {
                InstallResult::failure(language, "install preparation".into(), String::new(), error)
            }
        }
    }

    pub fn prepare_install(
        &self,
        language: Language,
        working_dir: &Path,
        policy: &crate::update::AgePolicy,
        scope: &InstallScope,
    ) -> Result<Option<PreparedInstall>, String> {
        let Some((effective_dir, pm)) =
            self.resolve_scoped_package_manager(language, working_dir, scope)
        else {
            return Ok(None);
        };
        self.prepare_resolved_install(language, &effective_dir, pm, policy, scope)
    }

    /// ファイルの所有関係を決めたときと同じマネージャーの選択結果から、引数を組み立てる。
    pub(crate) fn prepare_resolved_install(
        &self,
        language: Language,
        effective_dir: &Path,
        pm: &'static str,
        policy: &crate::update::AgePolicy,
        scope: &InstallScope,
    ) -> Result<Option<PreparedInstall>, String> {
        if language == Language::Rust
            && *scope != InstallScope::Full
            && !effective_dir.join("Cargo.toml").is_file()
        {
            return Err("The planned Cargo manifest is no longer available".into());
        }
        let command_parts = self.scoped_install_args(pm, policy, scope)?;
        let mut command_parts = command_parts;
        if pm == "pnpm"
            && *scope == InstallScope::Refresh
            && effective_dir.join("pnpm-workspace.yaml").is_file()
        {
            command_parts.extend(["--recursive".into(), "--include-workspace-root".into()]);
        }
        if command_parts.is_empty() {
            return Ok(None);
        }
        Ok(Some(PreparedInstall {
            language,
            program: resolve_program(&command_parts[0], effective_dir),
            directory: effective_dir.into(),
            package_manager: pm,
            argv: command_parts,
            env: self.get_install_env(pm, policy.install_min_age()),
            // 全体を解き直す Cargo では、既に固定した若い版まで下がる。個別の例外を
            // 表せない場合も、従来どおり解決後の監査で判定する。
            resolution_cutoff: match pm {
                "cargo"
                    if matches!(
                        scope,
                        InstallScope::CargoWorkspace | InstallScope::Packages(_)
                    ) && policy.exemptions.is_empty() =>
                {
                    policy.cutoff()
                }
                "npm" | "yarn" if policy.exemptions.npm_packages().is_empty() => policy.cutoff(),
                "pip" if policy.exemptions.is_empty() => policy.cutoff(),
                _ => None,
            },
            path_prefix: None,
        }))
    }

    pub fn prepare_gradle_wrapper(
        &self,
        directory: &Path,
        version: &str,
    ) -> Result<PreparedInstall, String> {
        if version.is_empty()
            || !version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        {
            return Err("invalid Gradle Wrapper version".into());
        }
        let script = if cfg!(windows) {
            "./gradlew.bat"
        } else {
            "./gradlew"
        };
        if !directory.join(script).is_file() {
            return Err(format!("Gradle Wrapper script is missing: {script}"));
        }
        Ok(PreparedInstall {
            language: Language::Java,
            directory: directory.into(),
            package_manager: script,
            argv: vec![
                script.into(),
                "wrapper".into(),
                "--gradle-version".into(),
                version.into(),
            ],
            env: vec![],
            resolution_cutoff: None,
            program: resolve_program(script, directory),
            path_prefix: None,
        })
    }

    pub fn run_prepared_install(&self, prepared: &PreparedInstall) -> InstallResult {
        let language = prepared.language;
        let command_parts = &prepared.argv;
        let env = &prepared.env;
        if command_parts.is_empty() {
            return InstallResult::failure(
                language,
                "install preparation".into(),
                String::new(),
                "Empty prepared command".into(),
            );
        }

        // 表示用コマンド文字列: env var 付与時は `KEY=VALUE cmd args...` で表現
        let command_str = if env.is_empty() {
            command_parts.join(" ")
        } else {
            let env_str: Vec<String> = env.iter().map(|(k, v)| format!("{}={}", k, v)).collect();
            format!("{} {}", env_str.join(" "), command_parts.join(" "))
        };
        let command_str = redact_install_output(&command_str, command_parts);

        let mut command = Command::new(&prepared.program);
        command
            .args(&prepared.argv[1..])
            .current_dir(&prepared.directory)
            .envs(prepared.env.iter().cloned());
        // 表示用の文字列には含めない (継承した PATH 全体を出すことになる)
        if let Some(path) = prepared.path_prefix.as_deref().and_then(prepend_path) {
            command.env("PATH", path);
        }
        prepared.apply_cutoff(&mut command);
        let output = command.output();
        match output {
            Ok(output) => {
                let stdout =
                    redact_install_output(&String::from_utf8_lossy(&output.stdout), command_parts);
                let stderr =
                    redact_install_output(&String::from_utf8_lossy(&output.stderr), command_parts);

                if output.status.success() {
                    InstallResult::success(language, command_str, stdout, stderr)
                } else {
                    InstallResult::failure(language, command_str, stdout, stderr)
                }
            }
            Err(e) => InstallResult::failure(
                language,
                command_str,
                String::new(),
                format!("Failed to execute command: {}", e),
            ),
        }
    }

    pub(crate) fn resolve_scoped_package_manager(
        &self,
        language: Language,
        working_dir: &Path,
        scope: &InstallScope,
    ) -> Option<(PathBuf, &'static str)> {
        if language == Language::Rust && *scope != InstallScope::Full {
            // 計画側がすでに Cargo 自身からこのルートを取得している。
            // Tauri のサブディレクトリを再検出すると、別の workspace を選ぶ場合がある。
            Some((working_dir.to_path_buf(), "cargo"))
        } else {
            self.resolve_package_manager(language, working_dir)
        }
    }
}

fn valid_cargo_selector(selector: &str) -> bool {
    let Some((source, package)) = selector.rsplit_once('#') else {
        return false;
    };
    let Some((name, version)) = package.rsplit_once('@') else {
        return false;
    };
    let url = source
        .strip_prefix("registry+")
        .or_else(|| source.strip_prefix("sparse+"))
        .or_else(|| source.strip_prefix("git+"));
    url.is_some_and(|url| reqwest::Url::parse(url).is_ok())
        && !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        && semver::Version::parse(version).is_ok()
}

fn valid_composer_name(package: &str) -> bool {
    package.split_once('/').is_some_and(|(vendor, name)| {
        [vendor, name].into_iter().all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric())
                && segment
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
        })
    })
}

pub(crate) fn redact_install_output(text: &str, args: &[String]) -> String {
    static URLS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)\b(?:https?|ssh|git)://[^\s<>"'`]+"#).unwrap()
    });
    // タグ更新と全体更新の引数には取得元の指定がない。それでも Cargo が認証情報付きの
    // マニフェストURLを出力する場合があるため、すべてのURLを検査する。
    let mut text = URLS
        .replace_all(text, |captures: &regex::Captures<'_>| {
            let url = &captures[0];
            let authority_start = url.find("://").unwrap() + 3;
            let authority_end = url[authority_start..]
                .find(['/', '?', '#'])
                .map_or(url.len(), |offset| authority_start + offset);
            format!(
                "{}{}",
                crate::registry::redact_url(&url[..authority_end]),
                &url[authority_end..]
            )
        })
        .into_owned();
    for argument in args {
        if let Some(source) = argument.strip_prefix("git+") {
            let url = source.split('#').next().unwrap_or(source);
            text = text.replace(url, &crate::registry::redact_url(url));
            if let Ok(parsed) = reqwest::Url::parse(url)
                && let Some(password) = parsed.password().filter(|password| !password.is_empty())
            {
                text = text.replace(password, "***");
            }
        }
    }
    text
}

impl PackageManagerRunner for SystemPackageManager {
    fn run_install(
        &self,
        language: Language,
        working_dir: &Path,
        min_age: Option<Duration>,
    ) -> InstallResult {
        self.run_install_with_age_policy(
            language,
            working_dir,
            &crate::update::AgePolicy {
                min_age,
                evaluated_at: chrono::Utc::now(),
                exemptions: Default::default(),
            },
        )
    }
}

/// 指定された全言語のインストールコマンドを実行する
pub fn run_installs<R: PackageManagerRunner>(
    runner: &R,
    languages: &[Language],
    working_dir: &Path,
    min_age: Option<Duration>,
) -> Vec<InstallResult> {
    languages
        .iter()
        .map(|lang| runner.run_install(*lang, working_dir, min_age))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_install_preserves_unselected_locked_dependencies() {
        use crate::test_support::local_registry::{LocalRegistry, TestProject};
        let registry = LocalRegistry::new();
        registry.publish("selected", "1.0.0", &[]);
        registry.publish("untouched", "1.0.0", &[]);
        let manifest = |version: &str| {
            format!(
                "[package]\nname = 'example'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nselected = '{version}'\nuntouched = '1.0.0'\n"
            )
        };
        let project = TestProject::new(&registry, &manifest("1.0.0"));
        project.cargo_ok(&["generate-lockfile"]);
        registry.publish("selected", "2.0.0", &[("required", "1.1.0")]);
        registry.publish("required", "1.1.0", &[]);
        registry.publish("untouched", "1.0.1", &[]);
        project.write("Cargo.toml", &manifest("2.0.0"));
        let command = planned_cargo_args(&project, "selected", "1.0.0", true);
        let command_refs: Vec<_> = command[1..].iter().map(String::as_str).collect();
        project.cargo_ok(&command_refs);
        assert_eq!(project.locked_versions("selected"), ["2.0.0"]);
        assert_eq!(project.locked_versions("required"), ["1.1.0"]);
        assert_eq!(project.locked_versions("untouched"), ["1.0.0"]);
    }

    fn planned_cargo_args(
        project: &crate::test_support::local_registry::TestProject,
        name: &str,
        old_requirement: &str,
        only: bool,
    ) -> Vec<String> {
        use crate::domain::{Dependency, VersionSpec, VersionSpecKind};
        planned_cargo_dependency_args(
            project,
            Dependency::production(
                name,
                VersionSpec::new(VersionSpecKind::Caret, old_requirement, old_requirement),
                Language::Rust,
            ),
            only,
        )
    }

    fn planned_cargo_dependency_args(
        project: &crate::test_support::local_registry::TestProject,
        dependency: crate::domain::Dependency,
        only: bool,
    ) -> Vec<String> {
        use crate::domain::{ManifestUpdateResult, UpdateResult, UpdateSummary};
        use clap::Parser;
        let mut args = crate::cli::CliArgs::parse_from(["depup", "--install", "--age", "2w"]);
        args.path = project.path().to_path_buf();
        if only {
            args.only = vec![dependency.manifest_name().into()];
        }
        let orchestrator = crate::orchestrator::Orchestrator::new(args).unwrap();
        let mut manifest =
            ManifestUpdateResult::new(project.path().join("Cargo.toml"), Language::Rust);
        manifest.add_result(UpdateResult::update(dependency, "2.0.0"));
        let mut summary = UpdateSummary::new(false);
        summary.add_manifest(manifest);
        let result = crate::orchestrator::OrchestratorResult {
            summary,
            write_results: vec![],
            errors: vec![],
        };
        let plan = crate::install::InstallPlan::new_scoped(
            &orchestrator,
            &result,
            &None,
            project.path(),
            only,
        );
        let job = &plan.jobs[0];
        SystemPackageManager::new()
            .scoped_install_args(
                "cargo",
                job.policy.as_ref().unwrap(),
                job.scope.as_ref().unwrap(),
            )
            .unwrap()
    }

    #[test]
    fn scoped_install_arguments_reject_patterns_and_keep_full_updates() {
        let pm = SystemPackageManager::new();
        let policy = crate::update::AgePolicy {
            min_age: None,
            evaluated_at: chrono::Utc::now(),
            exemptions: Default::default(),
        };
        for manager in ["cargo", "composer"] {
            assert_eq!(
                pm.scoped_install_args(manager, &policy, &InstallScope::Full)
                    .unwrap(),
                [manager, "update"]
            );
            assert!(
                pm.scoped_install_args(manager, &policy, &InstallScope::Packages(vec![]))
                    .is_err()
            );
        }
        assert_eq!(
            pm.scoped_install_args("cargo", &policy, &InstallScope::CargoWorkspace)
                .unwrap(),
            ["cargo", "update", "--workspace"]
        );
        assert_eq!(
            pm.scoped_install_args(
                "composer",
                &policy,
                &InstallScope::Packages(vec!["vendor/selected".into()])
            )
            .unwrap(),
            [
                "composer",
                "update",
                "--with-all-dependencies",
                "--minimal-changes",
                "--",
                "vendor/selected"
            ]
        );
        for name in ["-x", "vendor/*", "vendor/name:1.0", "vendor/../name"] {
            assert!(
                pm.scoped_install_args(
                    "composer",
                    &policy,
                    &InstallScope::Packages(vec![name.into()])
                )
                .is_err()
            );
        }
        assert!(
            pm.scoped_install_args(
                "cargo",
                &policy,
                &InstallScope::Packages(vec!["--workspace".into()])
            )
            .is_err()
        );
    }

    #[test]
    fn only_install_handles_renamed_multiple_series_and_no_lock() {
        use crate::test_support::local_registry::{LocalRegistry, TestProject};
        let registry = LocalRegistry::new();
        registry.publish("selected", "1.0.0", &[]);
        registry.publish("selected", "2.0.0", &[]);
        registry.publish("untouched", "1.0.0", &[]);
        let manifest = |version: &str| {
            format!(
                "[package]\nname = 'example'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nalias = {{package = 'selected', version = '{version}'}}\nold = {{package = 'selected', version = '1.0.0'}}\nuntouched = '1.0.0'\n"
            )
        };
        let project = TestProject::new(&registry, &manifest("2.0.0"));
        project.cargo_ok(&["generate-lockfile"]);
        registry.publish("selected", "1.0.1", &[]);
        registry.publish("selected", "3.0.0", &[]);
        registry.publish("untouched", "1.0.1", &[]);
        project.write("Cargo.toml", &manifest("3.0.0"));
        let args = planned_cargo_args(&project, "selected", "2.0.0", true);
        let refs: Vec<_> = args[1..].iter().map(String::as_str).collect();
        project.cargo_ok(&refs);
        assert_eq!(project.locked_versions("selected"), ["1.0.0", "3.0.0"]);
        assert_eq!(project.locked_versions("untouched"), ["1.0.0"]);
        let fresh = TestProject::new(&registry, &manifest("3.0.0"));
        let args = planned_cargo_args(&fresh, "selected", "2.0.0", true);
        assert_eq!(args, ["cargo", "update", "--workspace"]);
        fresh.cargo_ok(&args[1..].iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(fresh.locked_versions("selected"), ["1.0.1", "3.0.0"]);
    }

    #[test]
    fn ordinary_cargo_install_keeps_unrelated_workspace_dependencies_locked() {
        use crate::test_support::local_registry::{LocalRegistry, TestProject};
        let registry = LocalRegistry::new();
        registry.publish("selected", "1.0.0", &[]);
        registry.publish("untouched", "1.0.0", &[("unrelated", "1.0.0")]);
        registry.publish("unrelated", "1.0.0", &[]);
        let manifest = |version: &str| {
            format!(
                "[package]\nname = 'example'\nversion = '0.1.0'\nedition = '2024'\n[workspace]\nmembers = ['other']\n[dependencies]\nselected = '{version}'\n"
            )
        };
        let project = TestProject::new(&registry, &manifest("1.0.0"));
        project.write(
            "other/Cargo.toml",
            "[package]\nname = 'other'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nuntouched = '1.0.0'\n",
        );
        project.write("other/src/lib.rs", "");
        project.cargo_ok(&["generate-lockfile"]);
        registry.publish("selected", "2.0.0", &[("required", "1.1.0")]);
        registry.publish("required", "1.1.0", &[]);
        registry.publish("unrelated", "1.0.1", &[]);
        project.write("Cargo.toml", &manifest("2.0.0"));
        let args = planned_cargo_args(&project, "selected", "1.0.0", false);
        project.cargo_ok(&args[1..].iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(project.locked_versions("selected"), ["2.0.0"]);
        assert_eq!(project.locked_versions("required"), ["1.1.0"]);
        assert_eq!(project.locked_versions("unrelated"), ["1.0.0"]);
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[test]
    fn scoped_git_branch_and_tag_updates_preserve_unrelated_registry_versions() {
        use crate::domain::{Dependency, GitReference, GitSource, VersionSpec, VersionSpecKind};
        use crate::test_support::local_registry::{LocalRegistry, TestProject};
        let repository = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(repository.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--initial-branch=main"]);
        let write_revision = |version: &str| {
            std::fs::create_dir_all(repository.path().join("src")).unwrap();
            std::fs::write(
                repository.path().join("Cargo.toml"),
                format!("[package]\nname = 'selected'\nversion = '{version}'\nedition = '2024'\n"),
            )
            .unwrap();
            std::fs::write(repository.path().join("src/lib.rs"), "").unwrap();
            git(&["add", "Cargo.toml", "src/lib.rs"]);
            git(&[
                "-c",
                "user.name=Example",
                "-c",
                "user.email=you@example.com",
                "commit",
                "-m",
                "test revision",
            ]);
        };
        write_revision("1.0.0");
        git(&["tag", "v1.0.0"]);
        let url = reqwest::Url::from_directory_path(repository.path())
            .unwrap()
            .to_string();
        let registry = LocalRegistry::new();
        registry.publish("untouched", "1.0.0", &[]);
        let manifest = |reference: &str| {
            format!(
                "[package]\nname = 'example'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nalias = {{package = 'selected', git = '{url}', {reference}}}\nuntouched = '1.0.0'\n"
            )
        };
        let branch = TestProject::new(&registry, &manifest("branch = 'main'"));
        let tag = TestProject::new(&registry, &manifest("tag = 'v1.0.0'"));
        let local_cargo = |project: &TestProject, args: &[String]| {
            // 取得元はすべてローカルで、file:// の git と偽のローカルレジストリを使う。
            let output = Command::new(TestProject::cargo_program())
                .args(args)
                .current_dir(project.path())
                .envs(project.cargo_envs())
                .env("CARGO_NET_OFFLINE", "false")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        local_cargo(&branch, &["generate-lockfile".into()]);
        local_cargo(&tag, &["generate-lockfile".into()]);
        write_revision("2.0.0");
        git(&["tag", "v2.0.0"]);
        registry.publish("untouched", "1.0.1", &[]);
        tag.write("Cargo.toml", &manifest("tag = 'v2.0.0'"));
        for (project, reference) in [
            (&branch, GitReference::Branch("main".into())),
            (&tag, GitReference::Tag("v1.0.0".into())),
        ] {
            let dependency = Dependency::production(
                "selected",
                VersionSpec::new(VersionSpecKind::Exact, "old", "old"),
                Language::Rust,
            )
            .with_manifest_name("alias")
            .with_git_source(GitSource::new(&url, reference));
            let args = planned_cargo_dependency_args(project, dependency, true);
            local_cargo(project, &args[1..]);
            let packages = crate::manifest::parse_lock_packages(&project.read("Cargo.lock"));
            assert_eq!(
                packages
                    .iter()
                    .find(|package| package.name == "selected")
                    .unwrap()
                    .version,
                "2.0.0"
            );
            assert_eq!(project.locked_versions("untouched"), ["1.0.0"]);
        }
    }

    #[test]
    fn scoped_git_command_output_redacts_embedded_credentials() {
        let url = format!("https://{}:{}@example.com", "user", "example-password");
        let argument = format!("git+{url}/repository?branch=main#selected@1.0.0");
        let text = redact_install_output(
            &format!("cargo update --package {argument}; password example-password"),
            &[argument],
        );
        assert!(!text.contains("example-password"));
        assert!(!text.contains("user:"));
        assert!(text.contains("https://***@example.com"));
    }

    #[test]
    fn tag_and_full_install_outputs_redact_url_credentials_without_selectors() {
        let url = format!(
            "https://{}:{}@example.com/repository.git?tag=v2",
            "user", "encoded%40password"
        );
        let message = format!("failed to fetch `{url}`; retain unrelated encoded%40password text");
        for args in [
            vec!["cargo".into(), "update".into(), "--workspace".into()],
            vec!["cargo".into(), "update".into()],
        ] {
            let redacted = redact_install_output(&message, &args);
            assert_eq!(
                redacted,
                "failed to fetch `https://***@example.com/repository.git?tag=v2`; retain unrelated encoded%40password text"
            );
        }
    }

    #[test]
    fn install_output_redaction_preserves_url_queries_and_nonsecret_text() {
        let https = format!(
            "https://{}:{}@example.com?tag=v2&note=value@other",
            "user", "encoded%40password"
        );
        let ssh = format!(
            "ssh://{}:{}@example.com/repository",
            "git", "example-password"
        );
        let message = format!(
            "fetch '{https}' and `{ssh}`; https://example.com?note=value@other; encoded%40password"
        );
        assert_eq!(
            redact_install_output(&message, &[]),
            "fetch 'https://***@example.com?tag=v2&note=value@other' and `ssh://***@example.com/repository`; https://example.com?note=value@other; encoded%40password"
        );
    }

    #[test]
    fn scoped_rust_install_keeps_the_cargo_resolution_root_in_a_tauri_directory() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[workspace]\nexclude = ['src-tauri']\n",
        )
        .unwrap();
        std::fs::create_dir_all(temp.path().join("src-tauri")).unwrap();
        std::fs::write(temp.path().join("src-tauri/Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(
            temp.path().join("package.json"),
            "{\"dependencies\":{\"@tauri-apps/api\":\"^2.0.0\"}}",
        )
        .unwrap();
        let pm = SystemPackageManager::new();
        let (directory, command) = pm
            .resolve_scoped_package_manager(
                Language::Rust,
                temp.path(),
                &InstallScope::CargoWorkspace,
            )
            .unwrap();
        assert_eq!(directory, temp.path());
        assert_eq!(command, "cargo");
        assert_eq!(
            pm.resolve_scoped_package_manager(Language::Rust, temp.path(), &InstallScope::Full)
                .unwrap()
                .0,
            temp.path().join("src-tauri")
        );
    }

    #[test]
    fn cargo_full_scope_uses_no_selectors_and_rejects_missing_manifest() {
        let pm = SystemPackageManager::new();
        let policy = crate::update::AgePolicy {
            min_age: None,
            evaluated_at: chrono::Utc::now(),
            exemptions: Default::default(),
        };
        assert_eq!(
            pm.scoped_install_args("cargo", &policy, &InstallScope::CargoFull)
                .unwrap(),
            ["cargo", "update"]
        );
        assert!(
            pm.scoped_install_args("composer", &policy, &InstallScope::CargoFull)
                .is_err()
        );
        let temp = tempfile::tempdir().unwrap();
        let result = pm.run_install_scoped(
            Language::Rust,
            temp.path(),
            &policy,
            &InstallScope::CargoFull,
        );
        assert!(!result.success);
        assert!(
            result
                .stderr
                .contains("planned Cargo manifest is no longer available")
        );
    }

    #[cfg(unix)]
    #[test]
    fn gradle_wrapper_update_runs_both_passes_in_project() {
        let project = tempfile::TempDir::new().unwrap();
        let script = project.path().join("gradlew");
        crate::test_support::exec::write_script(
            &script,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> wrapper-invocations\n",
            0o755,
        );

        SystemPackageManager::new()
            .update_gradle_wrapper(project.path(), "9.8.0")
            .unwrap();
        let calls = std::fs::read_to_string(project.path().join("wrapper-invocations")).unwrap();
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            [
                "wrapper --gradle-version 9.8.0",
                "wrapper --gradle-version 9.8.0"
            ]
        );
    }

    #[test]
    fn resolver_cutoffs_round_up_and_require_supported_tools() {
        let age = Duration::new(60, 1);
        assert_eq!(
            resolution_age("cargo", "cargo 1.100.0 (abc)", age)
                .unwrap()
                .1,
            "61 seconds"
        );
        assert!(resolution_age("cargo", "cargo 1.99.0", age).is_none());
        assert_eq!(resolution_age("yarn", "4.10.0", age).unwrap().1, "2");
        assert!(resolution_age("yarn", "4.9.9", age).is_none());
        assert!(resolution_age("cargo", "unknown", age).is_none());
    }

    #[test]
    fn scoped_registry_exemptions_reach_pnpm_install_refresh_and_bun() {
        let config:crate::global_config::GlobalConfig=toml::from_str("[age_exempt.npm]\npackages=[{name='@team/abc',version='1.0.1'}]\n[age_exempt.mise]\npackages=['pnpm']").unwrap();
        let mut policy = crate::update::AgePolicy {
            min_age: Some(std::time::Duration::from_secs(604800)),
            evaluated_at: chrono::Utc::now(),
            exemptions: config.age_exempt,
        };
        let pm = SystemPackageManager::new();
        for scope in [InstallScope::Full, InstallScope::Refresh] {
            let args = pm.scoped_install_args("pnpm", &policy, &scope).unwrap();
            assert_eq!(
                args.iter()
                    .filter(|s| s.starts_with("--config."))
                    .collect::<Vec<_>>(),
                vec!["--config.minimumReleaseAgeExclude=@team/abc@1.0.1"; 2]
            );
        }
        let args = pm
            .scoped_install_args("bun", &policy, &InstallScope::Full)
            .unwrap();
        assert!(args.ends_with(&[
            "--minimum-release-age-excludes".into(),
            "@team/abc@1.0.1".into()
        ]));
        policy.min_age = None;
        assert!(
            !pm.scoped_install_args("pnpm", &policy, &InstallScope::Full)
                .unwrap()
                .iter()
                .any(|s| s.starts_with("--config."))
        );
    }

    #[test]
    fn bun_install_uses_seconds_from_the_fixed_cutoff_only_with_age() {
        let pm = SystemPackageManager::new();
        assert_eq!(pm.get_install_command_args("bun", None), ["bun", "install"]);
        let policy = crate::update::AgePolicy {
            min_age: Some(Duration::from_secs(1209600)),
            evaluated_at: chrono::Utc::now() - chrono::Duration::milliseconds(2200),
            exemptions: Default::default(),
        };
        let command = pm.get_install_command_args_for_policy("bun", &policy);
        assert_eq!(&command[..2], ["bun", "install"]);
        let seconds: u64 = command[2]
            .strip_prefix("--minimum-release-age=")
            .unwrap()
            .parse()
            .unwrap();
        assert!(seconds >= 1209603);
        assert!(seconds <= policy.install_min_age().unwrap().as_secs() + 1);
    }

    #[test]
    fn uv_and_mise_receive_the_original_absolute_cutoff() {
        let pm = SystemPackageManager::new();
        let policy = crate::update::AgePolicy {
            min_age: Some(Duration::from_secs(14 * 86400)),
            evaluated_at: "2026-10-01T00:00:00Z".parse().unwrap(),
            exemptions: Default::default(),
        };
        for (manager, flag) in [("uv", "--exclude-newer"), ("mise", "--minimum-release-age")] {
            let command = pm.get_install_command_args_for_policy(manager, &policy);
            assert_eq!(&command[2..], [flag, "2026-09-17T00:00:00Z"]);
        }
    }

    /// テスト用のモックパッケージマネージャランナー
    struct MockPackageManager {
        should_succeed: bool,
    }

    impl MockPackageManager {
        fn new(should_succeed: bool) -> Self {
            Self { should_succeed }
        }
    }

    impl PackageManagerRunner for MockPackageManager {
        fn run_install(
            &self,
            language: Language,
            _working_dir: &Path,
            _min_age: Option<Duration>,
        ) -> InstallResult {
            if self.should_succeed {
                InstallResult::success(
                    language,
                    "mock install".to_string(),
                    "Install successful".to_string(),
                    String::new(),
                )
            } else {
                InstallResult::failure(
                    language,
                    "mock install".to_string(),
                    String::new(),
                    "Install failed".to_string(),
                )
            }
        }
    }

    #[test]
    fn test_install_result_success() {
        let result = InstallResult::success(
            Language::Node,
            "npm install".to_string(),
            "done".to_string(),
            String::new(),
        );
        assert!(result.success);
        assert_eq!(result.language, Language::Node);
        assert_eq!(result.command, "npm install");
    }

    #[test]
    fn test_install_result_failure() {
        let result = InstallResult::failure(
            Language::Python,
            "pip install".to_string(),
            String::new(),
            "error".to_string(),
        );
        assert!(!result.success);
        assert_eq!(result.language, Language::Python);
    }

    #[test]
    fn test_install_result_skipped() {
        let result = InstallResult::skipped(Language::Rust);
        assert!(result.success);
        assert!(result.command.is_empty());
    }

    #[test]
    fn test_mock_package_manager_success() {
        let runner = MockPackageManager::new(true);
        let result = runner.run_install(Language::Node, Path::new("."), None);
        assert!(result.success);
    }

    #[test]
    fn test_mock_package_manager_failure() {
        let runner = MockPackageManager::new(false);
        let result = runner.run_install(Language::Node, Path::new("."), None);
        assert!(!result.success);
    }

    #[test]
    fn test_run_installs() {
        let runner = MockPackageManager::new(true);
        let languages = vec![Language::Node, Language::Python];
        let results = run_installs(&runner, &languages, Path::new("."), None);

        assert_eq!(results.len(), 2);
        assert!(results[0].success);
        assert!(results[1].success);
    }

    #[test]
    fn test_system_package_manager_new() {
        let _pm = SystemPackageManager::new();
        // パニックせずに作成できることを確認
    }

    #[test]
    fn test_get_install_command_npm() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("npm");
        assert_eq!(cmd, vec!["npm", "install"]);
    }

    /// Poetry 2 は lock 済みの版を既定で保ち、1.x は `--no-update` が要る (#87)
    #[test]
    fn poetry_lock_args_keep_locked_versions_for_each_major_version() {
        for (output, expected) in [
            ("Poetry (version 2.1.3)\n", vec!["lock"]),
            ("Poetry (version 3.0.0)", vec!["lock"]),
            ("Poetry (version 1.8.5)\n", vec!["lock", "--no-update"]),
            ("Poetry version 1.1.15", vec!["lock", "--no-update"]),
        ] {
            assert_eq!(poetry_lock_args(output).unwrap(), expected, "{output:?}");
        }
        for output in [
            "",
            "Poetry",
            "Poetry (version unknown)",
            "Poetry (version 0.12.17)",
        ] {
            let error = poetry_lock_args(output).unwrap_err();
            assert!(
                error.contains("Cannot determine the Poetry version"),
                "{error}"
            );
        }
    }

    #[test]
    fn test_get_install_command_yarn() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("yarn");
        assert_eq!(cmd, vec!["yarn", "install"]);
    }

    /// pnpm は CI (`CI=true`) では既定で frozen lockfile になり、depup が書き換えた
    /// package.json に lock を合わせられず必ず失敗する (#88)。lock の更新を明示する
    #[test]
    fn test_get_install_command_pnpm() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("pnpm");
        assert_eq!(cmd, vec!["pnpm", "install", "--no-frozen-lockfile"]);
    }

    /// Yarn 2 以降の CI の immutable install を、Yarn 1 にも無害な設定で外す (#88)
    #[test]
    fn yarn_install_disables_immutable_installs() {
        let pm = SystemPackageManager::new();
        let env = pm.get_install_env("yarn", None);
        assert_eq!(
            env,
            vec![(
                "YARN_ENABLE_IMMUTABLE_INSTALLS".to_string(),
                "false".to_string()
            )]
        );
        assert!(
            !pm.get_install_env("pnpm", None)
                .iter()
                .any(|(key, _)| key.starts_with("YARN_"))
        );
    }

    #[test]
    fn test_get_install_command_cargo() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("cargo");
        assert_eq!(cmd, vec!["cargo", "update"]);
    }

    #[test]
    fn test_get_install_command_go() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("go");
        assert_eq!(cmd, vec!["go", "mod", "tidy"]);
    }

    #[test]
    fn go_install_completes_checksums_and_indirect_requirements() {
        use std::fs;

        if which::which("go").is_err() {
            eprintln!("Skipping Go install regression: go is not installed");
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let proxy = temp.path().join("proxy");
        fs::create_dir_all(&project).unwrap();
        for (name, version, archive, manifest) in [
            (
                "direct",
                "v1.0.0",
                include_bytes!("../tests/fixtures/go-install/direct-v1.0.0.zip").as_slice(),
                "module example.com/direct\n\ngo 1.17\n",
            ),
            (
                "direct",
                "v1.1.0",
                include_bytes!("../tests/fixtures/go-install/direct-v1.1.0.zip").as_slice(),
                "module example.com/direct\n\ngo 1.17\n\nrequire example.com/indirect v1.0.0\n",
            ),
            (
                "indirect",
                "v1.0.0",
                include_bytes!("../tests/fixtures/go-install/indirect-v1.0.0.zip").as_slice(),
                "module example.com/indirect\n\ngo 1.17\n",
            ),
        ] {
            let versions = proxy.join(format!("example.com/{name}/@v"));
            fs::create_dir_all(&versions).unwrap();
            fs::write(versions.join(format!("{version}.zip")), archive).unwrap();
            fs::write(versions.join(format!("{version}.mod")), manifest).unwrap();
            fs::write(
                versions.join(format!("{version}.info")),
                format!(r#"{{"Version":"{version}","Time":"2020-01-01T00:00:00Z"}}"#),
            )
            .unwrap();
        }

        let env = vec![
            (
                "GOPROXY".into(),
                reqwest::Url::from_directory_path(&proxy)
                    .unwrap()
                    .to_string(),
            ),
            ("GOSUMDB".into(), "off".into()),
            ("GOPRIVATE".into(), String::new()),
            ("GONOPROXY".into(), "none".into()),
            ("GOENV".into(), "off".into()),
            ("GOFLAGS".into(), String::new()),
            ("GO111MODULE".into(), "on".into()),
            ("GOWORK".into(), "off".into()),
            ("GOTOOLCHAIN".into(), "local".into()),
            (
                "GOMODCACHE".into(),
                temp.path().join("modcache").to_str().unwrap().into(),
            ),
            (
                "GOCACHE".into(),
                temp.path().join("buildcache").to_str().unwrap().into(),
            ),
        ];
        let pm = SystemPackageManager::new();
        let run = |args: &[&str]| pm.run_command(args, &project, &env).unwrap();
        let assert_success = |output: Output| {
            assert!(
                output.status.success(),
                "Go command failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        fs::write(
            project.join("go.mod"),
            "module example.com/app\n\ngo 1.17\n\nrequire example.com/direct v1.0.0\n",
        )
        .unwrap();
        fs::write(
            project.join("main.go"),
            "package main\nimport \"example.com/direct\"\nfunc main() { println(direct.Message()) }\n",
        )
        .unwrap();
        assert_success(run(&["go", "mod", "tidy"]));
        let manifest_path = project.join("go.mod");
        let manifest = fs::read_to_string(&manifest_path).unwrap();
        fs::write(&manifest_path, manifest.replace("v1.0.0", "v1.1.0")).unwrap();

        // 旧コマンドは成功しても本体のハッシュを保存せず、readonly build は失敗する。
        assert_success(run(&["go", "mod", "download"]));
        let sums = fs::read_to_string(project.join("go.sum")).unwrap();
        assert!(sums.contains("example.com/direct v1.1.0/go.mod h1:"));
        assert!(!sums.contains("example.com/direct v1.1.0 h1:"));
        assert!(
            !run(&["go", "build", "-mod=readonly", "./..."])
                .status
                .success()
        );

        assert_success(run(&pm.get_install_command("go")));
        let sums = fs::read_to_string(project.join("go.sum")).unwrap();
        assert!(sums.contains("example.com/direct v1.1.0 h1:"));
        assert!(sums.contains("example.com/indirect v1.0.0 h1:"));
        assert!(
            fs::read_to_string(&manifest_path)
                .unwrap()
                .contains("example.com/indirect v1.0.0 // indirect")
        );
        assert_success(run(&["go", "build", "-mod=readonly", "./..."]));
        assert_success(run(&["go", "test", "-mod=readonly", "./..."]));
    }

    #[test]
    fn test_get_install_command_uv() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("uv");
        assert_eq!(cmd, vec!["uv", "sync"]);
    }

    #[test]
    fn test_get_install_command_poetry() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("poetry");
        assert_eq!(cmd, vec!["poetry", "install"]);
    }

    #[test]
    fn test_get_install_command_gradle() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("gradle");
        assert_eq!(cmd, vec!["gradle", "dependencies"]);
    }

    #[test]
    fn test_get_install_command_gradlew() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("./gradlew");
        assert_eq!(cmd, vec!["./gradlew", "dependencies"]);
        assert_eq!(
            pm.get_install_command("./gradlew.bat"),
            vec!["./gradlew.bat", "dependencies"]
        );
    }

    #[test]
    fn test_get_install_command_unknown() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("unknown");
        assert!(cmd.is_empty());
    }

    #[test]
    fn test_get_install_command_args_pnpm_without_age() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command_args("pnpm", None);
        assert_eq!(cmd, ["pnpm", "install", "--no-frozen-lockfile"]);
    }

    #[test]
    fn test_get_install_command_args_pnpm_age_does_not_inject_cli_flag() {
        // pnpm は CLI フラグでの minimumReleaseAge をサポートしないため、
        // age 指定時でも CLI 引数は変化しない (env 変数経由で渡す)。
        let pm = SystemPackageManager::new();
        let age = Duration::from_secs(14 * 24 * 60 * 60);
        let cmd = pm.get_install_command_args("pnpm", Some(age));
        assert_eq!(cmd, ["pnpm", "install", "--no-frozen-lockfile"]);
    }

    #[test]
    fn test_get_install_env_pnpm_with_age() {
        // pnpm への age 指定は npm_config_minimum_release_age env 変数で渡す。
        // 2 週間 = 20160 分。
        let pm = SystemPackageManager::new();
        let age = Duration::from_secs(14 * 24 * 60 * 60);
        let env = pm.get_install_env("pnpm", Some(age));
        assert_eq!(
            env,
            vec![
                (
                    "npm_config_minimum_release_age".to_string(),
                    "20160".to_string()
                ),
                (
                    "pnpm_config_minimum_release_age".to_string(),
                    "20160".to_string()
                ),
            ]
        );
    }

    #[test]
    fn test_get_install_env_pnpm_without_age() {
        let pm = SystemPackageManager::new();
        let env = pm.get_install_env("pnpm", None);
        assert!(env.is_empty());
    }

    #[test]
    fn pnpm_age_supports_both_config_environments() {
        let env = SystemPackageManager::new()
            .get_install_env("pnpm", Some(Duration::from_secs(14 * 86400)));
        for prefix in ["npm_config", "pnpm_config"] {
            assert!(env.contains(&(format!("{prefix}_minimum_release_age"), "20160".into())));
        }
    }

    #[test]
    fn pnpm_age_rounds_up_without_weakening_seconds() {
        let pm = SystemPackageManager::new();
        for (age, minutes) in [
            (Duration::from_secs(0), "0"),
            (Duration::from_secs(1), "1"),
            (Duration::from_secs(60), "1"),
            (Duration::from_secs(61), "2"),
            (Duration::from_millis(60_001), "2"),
        ] {
            assert_eq!(
                pm.get_install_env("pnpm", Some(age)),
                vec![
                    ("npm_config_minimum_release_age".into(), minutes.into()),
                    ("pnpm_config_minimum_release_age".into(), minutes.into()),
                ]
            );
        }
    }

    #[test]
    fn test_get_install_command_mise() {
        // `mise upgrade` ではなく `mise install` を使う。depup がマニフェストへ
        // 書いた版をそのまま入れる (upgrade は mise 自身が版を選び直してしまう)。
        let pm = SystemPackageManager::new();
        assert_eq!(pm.get_install_command("mise"), vec!["mise", "install"]);
    }

    #[test]
    fn test_get_install_env_mise_with_age() {
        let pm = SystemPackageManager::new();
        let age = Duration::from_secs(7 * 24 * 60 * 60);
        let env = pm.get_install_env("mise", Some(age));
        assert_eq!(
            env,
            vec![(
                "MISE_MINIMUM_RELEASE_AGE".to_string(),
                "604800s".to_string()
            )]
        );
    }

    #[test]
    fn test_get_install_env_mise_without_age() {
        let pm = SystemPackageManager::new();
        assert_eq!(
            pm.get_install_env("mise", None),
            vec![("MISE_MINIMUM_RELEASE_AGE".into(), "0".into())]
        );
        assert_eq!(
            pm.get_install_command_args("mise", None),
            ["mise", "install", "--minimum-release-age", "0"]
        );
    }

    #[test]
    fn test_resolve_package_manager_mise() {
        use tempfile::TempDir;

        let pm = SystemPackageManager::new();
        let dir = TempDir::new().unwrap();
        assert!(
            pm.resolve_package_manager(Language::Mise, dir.path())
                .is_none()
        );

        std::fs::write(dir.path().join("mise.toml"), "[tools]\nnode = \"26.7.0\"\n").unwrap();
        let (working_dir, command) = pm
            .resolve_package_manager(Language::Mise, dir.path())
            .unwrap();
        assert_eq!(working_dir, dir.path());
        assert_eq!(command, "mise");
    }

    /// `.tool-versions` しか無いディレクトリでも mise install を選ぶ
    #[test]
    fn test_resolve_package_manager_mise_tool_versions() {
        use tempfile::TempDir;

        let pm = SystemPackageManager::new();
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(".tool-versions"), "node 26.7.0\n").unwrap();
        let (_, command) = pm
            .resolve_package_manager(Language::Mise, dir.path())
            .unwrap();
        assert_eq!(command, "mise");
    }

    #[test]
    fn test_get_install_env_npm_does_not_set_age() {
        // npm 本体は別の age 機能 (`--min-release-age`) を使うため、ここでは設定しない。
        let pm = SystemPackageManager::new();
        let age = Duration::from_secs(14 * 24 * 60 * 60);
        let env = pm.get_install_env("npm", Some(age));
        assert!(env.is_empty());
    }

    #[test]
    fn test_get_install_env_uv_does_not_set_age_via_env() {
        // uv は CLI フラグで age を受けるため age 関連の env 変数は設定しない。
        // ただし `UV_MALWARE_CHECK=1` は age とは独立に常時付与されるため、
        // env 全体が空にはならない。age 関連 env のみが含まれないことを確認する。
        let pm = SystemPackageManager::new();
        let age = Duration::from_secs(14 * 24 * 60 * 60);
        let env = pm.get_install_env("uv", Some(age));
        assert!(
            env.iter()
                .all(|(k, _)| k != "npm_config_minimum_release_age"),
            "uv に age を渡しても pnpm 用の env が混入してはならない: {:?}",
            env
        );
    }

    #[test]
    fn test_get_install_env_uv_sets_malware_check_without_age() {
        // age 未指定でも `uv sync` 実行時の OSV マルウェアチェックを常時有効化する。
        let pm = SystemPackageManager::new();
        let env = pm.get_install_env("uv", None);
        assert!(
            env.contains(&("UV_MALWARE_CHECK".to_string(), "1".to_string())),
            "uv では UV_MALWARE_CHECK=1 が常時付与されるべき: {:?}",
            env
        );
    }

    #[test]
    fn test_get_install_env_uv_sets_malware_check_with_age() {
        // age 指定時でも UV_MALWARE_CHECK=1 は付与される。
        let pm = SystemPackageManager::new();
        let age = Duration::from_secs(14 * 24 * 60 * 60);
        let env = pm.get_install_env("uv", Some(age));
        assert!(
            env.contains(&("UV_MALWARE_CHECK".to_string(), "1".to_string())),
            "uv では age 指定の有無に関わらず UV_MALWARE_CHECK=1 が付与されるべき: {:?}",
            env
        );
    }

    #[test]
    fn test_get_install_env_non_uv_does_not_set_malware_check() {
        // uv 以外の PM には UV_MALWARE_CHECK を漏らさない。
        let pm = SystemPackageManager::new();
        for other in &["pip", "poetry", "rye", "pipenv", "npm", "pnpm", "cargo"] {
            let env = pm.get_install_env(other, None);
            assert!(
                env.iter().all(|(k, _)| k != "UV_MALWARE_CHECK"),
                "{} に UV_MALWARE_CHECK は付与してはならない: {:?}",
                other,
                env
            );
        }
    }

    #[test]
    fn test_get_install_command_args_uv_with_age_has_exclude_newer() {
        let pm = SystemPackageManager::new();
        let age = Duration::from_secs(14 * 24 * 60 * 60);
        let cmd = pm.get_install_command_args("uv", Some(age));
        assert!(cmd.contains(&"--exclude-newer".to_string()));
        // RFC3339 形式: 末尾に `Z` が付く
        assert!(cmd.last().unwrap().ends_with('Z'));
    }

    #[test]
    fn test_get_install_command_args_npm_ignores_age() {
        // npm はネイティブ age サポートがないため CLI 引数は変化しない
        let pm = SystemPackageManager::new();
        let age = Duration::from_secs(14 * 24 * 60 * 60);
        let cmd = pm.get_install_command_args("npm", Some(age));
        assert_eq!(cmd, vec!["npm".to_string(), "install".to_string()]);
    }

    #[test]
    fn test_get_install_command_args_cargo_ignores_age() {
        // cargo はネイティブ age サポートがない (post-install audit で対応)
        let pm = SystemPackageManager::new();
        let age = Duration::from_secs(14 * 24 * 60 * 60);
        let cmd = pm.get_install_command_args("cargo", Some(age));
        assert_eq!(cmd, vec!["cargo".to_string(), "update".to_string()]);
    }

    #[test]
    fn test_detect_node_pm_npm() {
        // package-lock.json がある一時ディレクトリを作成
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("package-lock.json"), "{}").unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_node_pm(temp_dir.path()), Some("npm"));
    }

    #[test]
    fn test_detect_node_pm_npm_shrinkwrap() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("npm-shrinkwrap.json"), "{}").unwrap();
        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_node_pm(temp_dir.path()), Some("npm"));
    }

    #[test]
    fn test_detect_node_pm_yarn() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("yarn.lock"), "").unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_node_pm(temp_dir.path()), Some("yarn"));
    }

    #[test]
    fn test_detect_node_pm_pnpm() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("pnpm-lock.yaml"), "").unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_node_pm(temp_dir.path()), Some("pnpm"));
    }

    #[test]
    fn test_detect_node_pm_default() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("package.json"), "{}").unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_node_pm(temp_dir.path()), Some("npm"));
    }

    #[test]
    fn node_pm_uses_package_manager_before_config_files_without_a_lock() {
        let dir = tempfile::tempdir().unwrap();
        let pm = SystemPackageManager::new();
        for file in ["pnpm-workspace.yaml", ".yarnrc.yml", "bunfig.toml"] {
            std::fs::write(dir.path().join(file), "").unwrap();
        }
        for manager in ["pnpm", "yarn", "bun", "npm"] {
            std::fs::write(
                dir.path().join("package.json"),
                format!(r#"{{"packageManager":"{manager}@1.2.3+sha224.example"}}"#),
            )
            .unwrap();
            assert_eq!(pm.detect_node_pm(dir.path()), Some(manager));
        }
    }

    #[test]
    fn node_pm_uses_config_files_in_order_without_a_lock() {
        let dir = tempfile::tempdir().unwrap();
        let pm = SystemPackageManager::new();
        std::fs::write(dir.path().join("package.json"), "{}").unwrap();
        std::fs::write(dir.path().join("mise.toml"), "[tools]\npnpm='1.2.3'\n").unwrap();
        assert_eq!(pm.detect_node_pm(dir.path()), Some("npm"));
        for (file, manager) in [
            ("bunfig.toml", "bun"),
            (".yarnrc.yml", "yarn"),
            ("pnpm-workspace.yaml", "pnpm"),
        ] {
            std::fs::write(dir.path().join(file), "").unwrap();
            assert_eq!(pm.detect_node_pm(dir.path()), Some(manager));
        }
        std::fs::remove_file(dir.path().join("package.json")).unwrap();
        assert_eq!(pm.detect_node_pm(dir.path()), Some("pnpm"));
        std::fs::remove_file(dir.path().join("pnpm-workspace.yaml")).unwrap();
        assert_eq!(pm.detect_node_pm(dir.path()), None);
    }

    #[test]
    fn node_pm_keeps_lockfile_priority_over_conflicting_hints() {
        let dir = tempfile::tempdir().unwrap();
        let pm = SystemPackageManager::new();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"packageManager":"pnpm@1.2.3"}"#,
        )
        .unwrap();
        for file in ["pnpm-workspace.yaml", ".yarnrc.yml", "bunfig.toml"] {
            std::fs::write(dir.path().join(file), "").unwrap();
        }
        for (file, manager) in [
            ("package-lock.json", "npm"),
            ("npm-shrinkwrap.json", "npm"),
            ("bun.lockb", "bun"),
            ("bun.lock", "bun"),
            ("yarn.lock", "yarn"),
            ("pnpm-lock.yaml", "pnpm"),
        ] {
            std::fs::write(dir.path().join(file), "").unwrap();
            assert_eq!(pm.detect_node_pm(dir.path()), Some(manager));
        }
    }

    #[test]
    fn node_pm_ignores_unknown_or_invalid_package_manager_fields() {
        let dir = tempfile::tempdir().unwrap();
        let pm = SystemPackageManager::new();
        std::fs::write(dir.path().join(".yarnrc.yml"), "").unwrap();
        for content in [
            "not json",
            r#"{"packageManager":42}"#,
            r#"{"packageManager":"other@1.2.3"}"#,
            r#"{"packageManager":"pnpm"}"#,
            r#"{"packageManager":"pnpm@"}"#,
            r#"{"devEngines":{"packageManager":{"name":"pnpm"}}}"#,
        ] {
            std::fs::write(dir.path().join("package.json"), content).unwrap();
            assert_eq!(pm.detect_node_pm(dir.path()), Some("yarn"), "{content}");
        }
    }

    #[test]
    fn node_pm_hints_apply_to_ordinary_and_refresh_installs() {
        let dir = tempfile::tempdir().unwrap();
        let pm = SystemPackageManager::new();
        std::fs::write(
            dir.path().join("package.json"),
            "\u{feff}{\"packageManager\":\"pnpm@1.2.3\"}",
        )
        .unwrap();
        let policy = crate::update::AgePolicy {
            min_age: Some(Duration::from_secs(86400)),
            evaluated_at: chrono::Utc::now(),
            exemptions: Default::default(),
        };
        for scope in [InstallScope::Full, InstallScope::Refresh] {
            let prepared = pm
                .prepare_install(Language::Node, dir.path(), &policy, &scope)
                .unwrap()
                .unwrap();
            assert_eq!(prepared.package_manager, "pnpm", "{scope:?}");
            assert!(
                prepared
                    .env
                    .iter()
                    .any(|(key, _)| key == "pnpm_config_minimum_release_age")
            );
        }
    }

    #[test]
    fn test_detect_node_pm_bun() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("bun.lockb"), "").unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_node_pm(temp_dir.path()), Some("bun"));
    }

    #[test]
    fn test_detect_node_pm_bun_text_lockfile() {
        // Bun 1.2+ のデフォルトであるテキスト形式 bun.lock を検出する
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("package.json"), "{}").unwrap();
        std::fs::write(temp_dir.path().join("bun.lock"), "{}").unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_node_pm(temp_dir.path()), Some("bun"));
    }

    #[test]
    fn test_detect_python_pm_rye_requirements_lock() {
        // Rye は rye.lock ではなく requirements.lock を生成する
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("pyproject.toml"), "").unwrap();
        std::fs::write(temp_dir.path().join("requirements.lock"), "").unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_python_pm(temp_dir.path()), Some("rye"));
    }

    #[test]
    fn test_detect_node_pm_none() {
        let temp_dir = tempfile::tempdir().unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_node_pm(temp_dir.path()), None);
    }

    #[test]
    fn test_detect_python_pm_uv() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("uv.lock"), "").unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_python_pm(temp_dir.path()), Some("uv"));
    }

    #[test]
    fn test_detect_python_pm_poetry() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("poetry.lock"), "").unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_python_pm(temp_dir.path()), Some("poetry"));
    }

    #[test]
    fn test_detect_python_pm_default() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("pyproject.toml"), "").unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_python_pm(temp_dir.path()), Some("pip"));
    }

    #[test]
    fn test_detect_python_pm_none() {
        let temp_dir = tempfile::tempdir().unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_python_pm(temp_dir.path()), None);
    }

    #[test]
    fn test_resolve_program_existing_command_returns_absolute_path() {
        // `cargo` は cargo test を実行している時点で PATH 上に存在する前提。
        // which 経由で絶対パスに解決され、`Command::new(full_path)` で起動できる。
        // Windows ではこれが `.cmd`/`.bat` シムのフルパス、Unix では実体 (`.../cargo`)。
        let resolved = resolve_program("cargo", Path::new("."));
        assert!(
            resolved.is_absolute(),
            "PATH 上に存在する cargo は which で絶対パスに解決されるべき: {:?}",
            resolved
        );
    }

    #[test]
    fn test_resolve_program_nonexistent_command_falls_back_to_name() {
        // 存在しないコマンドは which が失敗するため、元の program 名を
        // そのまま PathBuf として返し、後段の Command::new で従来通り
        // `program not found` 系の `io::ErrorKind::NotFound` が返るようにする。
        let bogus = "__depup_definitely_nonexistent_command_xyz__";
        let resolved = resolve_program(bogus, Path::new("."));
        assert_eq!(
            resolved,
            PathBuf::from(bogus),
            "解決失敗時は元の program 名をそのまま返してフォールバックさせるべき"
        );
    }

    /// `resolve_package_manager` は言語ごとのマニフェスト検出と実行ディレクトリ決定を
    /// 単独で検証できる (以前は `run_install` に埋め込まれていた)。
    #[test]
    fn test_resolve_package_manager_detects_per_language() {
        let pm = SystemPackageManager::new();
        let (wrapper_manifest, wrapper_command) = if cfg!(windows) {
            ("gradlew.bat", "./gradlew.bat")
        } else {
            ("gradlew", "./gradlew")
        };

        for (manifest, language, expected) in [
            ("Cargo.toml", Language::Rust, "cargo"),
            ("go.mod", Language::Go, "go"),
            ("Gemfile", Language::Ruby, "bundle"),
            ("composer.json", Language::Php, "composer"),
            ("Package.swift", Language::Swift, "swift"),
            ("build.gradle", Language::Java, "gradle"),
            ("build.gradle.kts", Language::Java, "gradle"),
            (wrapper_manifest, Language::Java, wrapper_command),
        ] {
            let temp_dir = tempfile::tempdir().unwrap();
            std::fs::write(temp_dir.path().join(manifest), "").unwrap();
            let resolved = pm.resolve_package_manager(language, temp_dir.path());
            assert_eq!(
                resolved.as_ref().map(|(dir, pm)| (dir.as_path(), *pm)),
                Some((temp_dir.path(), expected)),
                "manifest={} language={:?}",
                manifest,
                language
            );
        }
    }

    /// マニフェストが無ければ None (= スキップ) を返す。
    #[test]
    fn test_resolve_package_manager_returns_none_without_manifest() {
        let pm = SystemPackageManager::new();
        let temp_dir = tempfile::tempdir().unwrap();
        for language in [
            Language::Rust,
            Language::Go,
            Language::Ruby,
            Language::Php,
            Language::Java,
            Language::Swift,
        ] {
            assert!(
                pm.resolve_package_manager(language, temp_dir.path())
                    .is_none(),
                "{:?}",
                language
            );
        }
    }

    /// gradlew があれば gradle より優先する。
    #[test]
    fn test_resolve_package_manager_prefers_gradle_wrapper() {
        let pm = SystemPackageManager::new();
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("build.gradle"), "").unwrap();
        std::fs::write(temp_dir.path().join("gradlew"), "").unwrap();
        std::fs::write(temp_dir.path().join("gradlew.bat"), "").unwrap();
        let (_, resolved) = pm
            .resolve_package_manager(Language::Java, temp_dir.path())
            .unwrap();
        assert_eq!(
            resolved,
            if cfg!(windows) {
                "./gradlew.bat"
            } else {
                "./gradlew"
            }
        );
    }

    /// Tauri プロジェクトの Rust は src-tauri を実行ディレクトリにする。
    #[test]
    fn test_resolve_package_manager_uses_src_tauri_for_tauri_project() {
        let pm = SystemPackageManager::new();
        let temp_dir = tempfile::tempdir().unwrap();
        let src_tauri = temp_dir.path().join("src-tauri");
        std::fs::create_dir_all(&src_tauri).unwrap();
        std::fs::write(src_tauri.join("Cargo.toml"), "").unwrap();
        std::fs::write(src_tauri.join("tauri.conf.json"), "{}").unwrap();

        let (dir, resolved) = pm
            .resolve_package_manager(Language::Rust, temp_dir.path())
            .unwrap();
        assert_eq!(resolved, "cargo");
        assert_eq!(dir, src_tauri);
    }

    /// 回帰テスト: `./gradlew` のようにセパレータを含む名前は working_dir 基準で
    /// 解決する。プロセスの CWD 基準だと、モノレポでルートから `--install` したとき
    /// サブプロジェクトではなくルートの wrapper を起動していた。
    #[cfg(unix)]
    #[test]
    fn test_resolve_program_relative_path_uses_working_dir() {
        let temp_dir = tempfile::tempdir().unwrap();
        let wrapper = temp_dir.path().join("gradlew");
        crate::test_support::exec::write_script(&wrapper, "#!/bin/sh\nexit 0\n", 0o755);

        let resolved = resolve_program("./gradlew", temp_dir.path());
        assert_eq!(
            resolved.canonicalize().unwrap(),
            wrapper.canonicalize().unwrap(),
            "相対 program は working_dir 基準で解決されるべき: {:?}",
            resolved
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepared_wrapper_runs_in_a_relative_subproject() {
        // 作業ディレクトリを変えず、ルートから .depup の相対パスを渡す状況を作る。
        let root = tempfile::tempdir_in(".").unwrap();
        let project = Path::new(".")
            .join(root.path().file_name().unwrap())
            .join("android app");
        std::fs::create_dir(&project).unwrap();
        crate::test_support::exec::write_script(
            &project.join("gradlew"),
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > invoked\n",
            0o755,
        );

        let manager = SystemPackageManager::new();
        let prepared = manager.prepare_gradle_wrapper(&project, "9.9.4").unwrap();
        assert!(prepared.program.is_absolute());
        let result = manager.run_prepared_install(&prepared);
        assert!(result.success, "{}", result.stderr);
        assert_eq!(
            std::fs::read_to_string(project.join("invoked")).unwrap(),
            "wrapper --gradle-version 9.9.4\n"
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_resolve_program_finds_cmd_shim_on_windows() {
        // Windows で `.cmd` シムのみ存在するパッケージマネージャ (pnpm.cmd 等)
        // を which が PATHEXT 経由で解決できることを確認する。
        // tempdir に `pnpm_test_shim.cmd` を置き、PATH の先頭にそのディレクトリを
        // 追加した状態で which を呼ぶ。
        let temp_dir = tempfile::tempdir().unwrap();
        let shim_path = temp_dir.path().join("pnpm_test_shim.cmd");
        std::fs::write(&shim_path, "@echo off\r\necho ok\r\n").unwrap();

        let original_path = std::env::var_os("PATH").unwrap_or_default();
        let mut new_paths = vec![temp_dir.path().to_path_buf()];
        new_paths.extend(std::env::split_paths(&original_path));
        let joined = std::env::join_paths(new_paths).unwrap();

        // SAFETY: テストはシングルスレッドで PATH を一時的に書き換える。
        // テスト終了前に元に戻す。
        unsafe { std::env::set_var("PATH", &joined) };
        // セパレータを含まない名前なので working_dir は PATH 探索に影響しない
        let resolved = resolve_program("pnpm_test_shim", Path::new("."));
        unsafe { std::env::set_var("PATH", &original_path) };

        assert!(
            resolved.is_absolute(),
            "Windows では .cmd シムが which で絶対パスに解決されるべき: {:?}",
            resolved
        );
        assert_eq!(
            resolved.extension().and_then(|s| s.to_str()),
            Some("cmd"),
            "解決結果は .cmd 拡張子を持つはず: {:?}",
            resolved
        );
    }

    #[test]
    fn test_run_install_skipped_no_manifest() {
        let temp_dir = tempfile::tempdir().unwrap();
        let pm = SystemPackageManager::new();

        let result = pm.run_install(Language::Node, temp_dir.path(), None);
        assert!(result.success);
        assert!(result.command.is_empty());
    }

    #[test]
    fn test_detect_tauri_project_true() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp_dir.path().join("src-tauri")).unwrap();
        std::fs::write(temp_dir.path().join("src-tauri/Cargo.toml"), "[package]").unwrap();

        let pm = SystemPackageManager::new();
        assert!(pm.detect_tauri_project(temp_dir.path()));
    }

    #[test]
    fn test_detect_tauri_project_false() {
        let temp_dir = tempfile::tempdir().unwrap();

        let pm = SystemPackageManager::new();
        assert!(!pm.detect_tauri_project(temp_dir.path()));
    }

    #[test]
    fn test_detect_tauri_project_no_cargo_toml() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp_dir.path().join("src-tauri")).unwrap();

        let pm = SystemPackageManager::new();
        assert!(!pm.detect_tauri_project(temp_dir.path()));
    }

    #[test]
    fn test_get_install_command_bun() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("bun");
        assert_eq!(cmd, vec!["bun", "install"]);
    }

    #[test]
    fn test_get_install_command_bundle() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("bundle");
        assert_eq!(cmd, vec!["bundle", "install"]);
    }

    #[test]
    fn test_get_install_command_composer() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("composer");
        assert_eq!(cmd, vec!["composer", "update"]);
    }

    #[test]
    fn test_get_install_command_rye() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("rye");
        assert_eq!(cmd, vec!["rye", "sync"]);
    }

    #[test]
    fn test_get_install_command_pipenv() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("pipenv");
        assert_eq!(cmd, vec!["pipenv", "install"]);
    }

    #[test]
    fn test_get_install_command_pip() {
        let pm = SystemPackageManager::new();
        let cmd = pm.get_install_command("pip");
        assert_eq!(cmd, vec!["pip", "install", "-e", "."]);
    }

    #[test]
    fn test_detect_python_pm_rye() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("requirements-dev.lock"), "").unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_python_pm(temp_dir.path()), Some("rye"));
    }

    #[test]
    fn test_detect_python_pm_pipenv() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("Pipfile.lock"), "{}").unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_python_pm(temp_dir.path()), Some("pipenv"));
    }

    #[test]
    fn test_detect_python_pm_requirements_txt() {
        let temp_dir = tempfile::tempdir().unwrap();
        std::fs::write(temp_dir.path().join("requirements.txt"), "requests>=2.0").unwrap();

        let pm = SystemPackageManager::new();
        assert_eq!(pm.detect_python_pm(temp_dir.path()), Some("pip"));
    }

    #[test]
    fn test_run_install_ruby_skipped_no_gemfile() {
        let temp_dir = tempfile::tempdir().unwrap();
        let pm = SystemPackageManager::new();

        let result = pm.run_install(Language::Ruby, temp_dir.path(), None);
        assert!(result.success);
        assert!(result.command.is_empty()); // スキップ
    }

    #[test]
    fn test_run_install_php_skipped_no_composer() {
        let temp_dir = tempfile::tempdir().unwrap();
        let pm = SystemPackageManager::new();

        let result = pm.run_install(Language::Php, temp_dir.path(), None);
        assert!(result.success);
        assert!(result.command.is_empty()); // スキップ
    }

    #[test]
    fn test_run_install_java_skipped_no_gradle() {
        let temp_dir = tempfile::tempdir().unwrap();
        let pm = SystemPackageManager::new();

        let result = pm.run_install(Language::Java, temp_dir.path(), None);
        assert!(result.success);
        assert!(result.command.is_empty()); // スキップ
    }

    #[test]
    fn test_run_install_go_skipped_no_gomod() {
        let temp_dir = tempfile::tempdir().unwrap();
        let pm = SystemPackageManager::new();

        let result = pm.run_install(Language::Go, temp_dir.path(), None);
        assert!(result.success);
        assert!(result.command.is_empty()); // スキップ
    }
}
