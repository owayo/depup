//! モノレポおよび Tauri 対応のマニフェストファイル検出
//!
//! 機能:
//! - package.json, pyproject.toml, Cargo.toml, go.mod の検出
//! - pnpm-workspace.yaml によるモノレポ検出のサポート
//! - Tauri プロジェクト (src-tauri/Cargo.toml) のサポート

use super::pnpm_workspace::{self, WorkspaceGlob};
use crate::domain::Language;
use std::collections::HashSet;
use std::fmt;
use std::path::{Component, Path, PathBuf};

/// 検出されたマニフェストファイルの情報
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestInfo {
    /// マニフェストファイルのパス
    pub path: PathBuf,
    /// マニフェストの言語/エコシステム
    pub language: Language,
    /// ワークスペースルートのマニフェストかどうか
    pub is_workspace_root: bool,
    /// Tauri プロジェクトの src-tauri ディレクトリのマニフェストかどうか
    pub is_tauri_rust: bool,
    /// mise がこの設定を読み込むプロジェクト。設定ファイルの親と異なる場合がある。
    pub(crate) mise_project: Option<PathBuf>,
}

impl ManifestInfo {
    /// 新しい ManifestInfo を作成する
    pub fn new(path: impl Into<PathBuf>, language: Language) -> Self {
        Self {
            path: path.into(),
            language,
            is_workspace_root: false,
            is_tauri_rust: false,
            mise_project: None,
        }
    }

    /// ワークスペースルートとしてマークする
    pub fn with_workspace_root(mut self, is_root: bool) -> Self {
        self.is_workspace_root = is_root;
        self
    }

    /// Tauri Rust プロジェクトとしてマークする
    pub fn with_tauri_rust(mut self, is_tauri: bool) -> Self {
        self.is_tauri_rust = is_tauri;
        self
    }
}

/// 検出されたマニフェストファイルを表す構造体
#[derive(Debug, Clone)]
pub struct ManifestFile {
    /// マニフェストファイルのパス
    pub path: PathBuf,
    /// マニフェストファイルの内容
    pub content: String,
    /// マニフェストの情報
    pub info: ManifestInfo,
}

/// 既出でなければマニフェストを追加する。
///
/// マニフェストは複数の検出ソース (言語別の既定名 / Cargo workspace members /
/// pnpm workspace packages / go.work / settings.gradle / version catalog / mise)
/// から集まり、同じパスが別ソース経由で二重に入ると judge も書き込みも二重に走る。
/// 追加経路を増やすたびに重複排除を書き忘れないよう、1 箇所へ寄せる。
#[derive(Default)]
struct ManifestList {
    ordered: Vec<ManifestInfo>,
    seen: HashSet<PathBuf>,
}

impl ManifestList {
    fn push(&mut self, info: ManifestInfo) {
        #[cfg(test)]
        workspace_counts::record(|counts| counts.path_checks += 1);
        if self.seen.insert(info.path.clone()) {
            self.ordered.push(info);
        }
    }
}

fn push_unique_manifest(manifests: &mut ManifestList, path: PathBuf, language: Language) {
    manifests.push(ManifestInfo::new(path, language));
}

/// マニフェストの検出の結果と、検出の途中で見つけた設定の問題。
#[derive(Debug, Default)]
pub struct ManifestDetection {
    /// 検出したマニフェスト
    pub manifests: Vec<ManifestInfo>,
    /// 利用者に知らせる警告 (`Warning: ` を付けずに 1 行ずつ)
    pub warnings: Vec<String>,
}

/// 指定ディレクトリ内の全マニフェストファイルを検出する。警告は捨てる
/// (警告を出すのは、実行の始めに検出するオーケストレータだけ。
/// [`detect_manifests_with_warnings`] を使う)。
pub fn detect_manifests(dir: &Path) -> Vec<ManifestInfo> {
    detect_manifests_with_warnings(dir).manifests
}

/// 指定ディレクトリ内の全マニフェストファイルを検出し、設定の問題を警告として返す
///
/// この関数の処理:
/// 1. 標準的なマニフェストファイル (package.json, pyproject.toml, Cargo.toml, go.mod, build.gradle) を探す
/// 2. pnpm-workspace.yaml の存在をチェックしてモノレポを検出する
/// 3. src-tauri/Cargo.toml の存在をチェックして Tauri プロジェクトを検出する
/// 4. build.gradle.kts (Kotlin DSL) の存在をチェックして Gradle プロジェクトを検出する
/// 5. gradle/*.versions.toml の Gradle version catalog を検出する
pub fn detect_manifests_with_warnings(dir: &Path) -> ManifestDetection {
    let mut manifests = ManifestList::default();
    let mut warnings = Vec::new();

    // pnpm ワークスペースかどうかを確認する
    let is_pnpm_workspace = dir.join("pnpm-workspace.yaml").exists();

    // 各マニフェストタイプを検出する
    for language in Language::all() {
        if *language == Language::NuGet {
            for path in super::nuget::detect(dir, &mut warnings) {
                push_unique_manifest(&mut manifests, path, Language::NuGet);
            }
            continue;
        }
        let manifest_name = language.manifest_filename();
        let manifest_path = dir.join(manifest_name);

        if manifest_path.exists() {
            let mut info = ManifestInfo::new(&manifest_path, *language);

            // pnpm-workspace.yaml が存在し package.json であればワークスペースルートとしてマークする
            if *language == Language::Node && is_pnpm_workspace {
                info = info.with_workspace_root(true);
            }

            manifests.push(info);
        }

        // Java 向け Kotlin DSL バリアント (build.gradle.kts) を確認する
        if *language == Language::Java {
            let kts_path = dir.join("build.gradle.kts");
            if kts_path.exists() && !manifest_path.exists() {
                // build.gradle が存在しない場合のみ .kts を追加する (Groovy を Kotlin DSL より優先)
                manifests.push(ManifestInfo::new(&kts_path, Language::Java));
            }
        }
    }

    // Cargo ワークスペースメンバーを確認する
    add_cargo_workspace_manifests(&mut manifests, dir);

    // Tauri プロジェクト (src-tauri/Cargo.toml) を確認する
    let tauri_cargo_path = dir.join("src-tauri").join("Cargo.toml");
    if tauri_cargo_path.exists() {
        // ワークスペースメンバー検出で既に追加済みなら、Tauri フラグだけ設定する
        if let Some(existing) = manifests
            .ordered
            .iter_mut()
            .find(|m| m.language == Language::Rust && m.path == tauri_cargo_path)
        {
            existing.is_tauri_rust = true;
        } else {
            let tauri_info =
                ManifestInfo::new(&tauri_cargo_path, Language::Rust).with_tauri_rust(true);
            manifests.push(tauri_info);
        }
        add_cargo_workspace_manifests(&mut manifests, &dir.join("src-tauri"));
    }

    // pnpm-workspace.yaml が存在する場合、pnpm ワークスペースパッケージを確認する。
    // 解釈できない除外のパターンがあれば、外したパッケージを書き換えないよう、メンバーを
    // 1 件も足さずに警告する (ルートの package.json は上で足している、#163)
    if is_pnpm_workspace && let Err(error) = add_pnpm_workspace_manifests(&mut manifests, dir) {
        warnings.push(format!(
            "{}: {error}; the workspace packages are not updated",
            crate::user_path::display(&dir.join("pnpm-workspace.yaml"))
        ));
    }

    // Go workspace (go.work) のメンバーモジュールを確認する。
    // ルートに go.mod が無い構成では、展開しないと Go 依存が 1 件も更新されない。
    for module_manifest in detect_go_work_modules(dir) {
        push_unique_manifest(&mut manifests, module_manifest, Language::Go);
    }

    // Gradle マルチプロジェクト (settings.gradle の include) を確認する。
    // 依存宣言の大半はサブプロジェクト側の build.gradle にあるため、
    // ルートだけ見ていると「更新なし」と報告してしまう。
    for build_file in detect_gradle_subprojects(dir) {
        push_unique_manifest(&mut manifests, build_file, Language::Java);
    }

    // Gradle version catalog は Java/Gradle 依存の別マニフェストとして扱う。
    for catalog_path in detect_gradle_version_catalogs(dir) {
        push_unique_manifest(&mut manifests, catalog_path, Language::Java);
    }

    let wrapper_properties = dir.join(super::GRADLE_WRAPPER_PROPERTIES);
    if wrapper_properties.is_file() {
        push_unique_manifest(&mut manifests, wrapper_properties, Language::Java);
    }

    // mise の設定ファイルを検出する。`mise.toml` は Language::all() のループで
    // 拾えるが、mise は同じディレクトリの複数ファイルを読むので残りも足す。
    for mise_path in detect_mise_manifests(dir) {
        push_unique_manifest(&mut manifests, mise_path, Language::Mise);
    }
    for manifest in &mut manifests.ordered {
        if manifest.language == Language::Mise {
            manifest.mise_project = Some(dir.to_path_buf());
        }
    }

    ManifestDetection {
        manifests: manifests.ordered,
        warnings,
    }
}

/// Cargo workspace の起点を問わず、同じ規則でメンバーを追加する。
fn add_cargo_workspace_manifests(manifests: &mut ManifestList, dir: &Path) {
    let Ok(content) = std::fs::read_to_string(dir.join("Cargo.toml")) else {
        return;
    };
    for member_dir in detect_cargo_workspace_members(dir, &content) {
        let member_cargo = member_dir.join("Cargo.toml");
        if member_cargo.exists() {
            push_unique_manifest(manifests, member_cargo, Language::Rust);
        }
    }
}

/// ディレクトリ直下の mise 設定ファイルを検出する。
///
/// mise が読むファイルのうち、depup が更新対象にするのは次の 2 系統:
/// - TOML 形式 (`MISE_CONFIG_FILENAMES`)
/// - asdf 互換の `.tool-versions`
///
/// `mise.local.toml` / `.mise.local.toml` は個人のローカル上書き
/// (通常 gitignore 対象) なので更新しない。`mise.<env>.toml` も特定環境だけの
/// overlay なので、意図しない環境の書き換えを避けて対象外にする。
fn detect_mise_manifests(dir: &Path) -> Vec<PathBuf> {
    let mut paths = super::mise_settings::mise_config_paths(dir);
    let tool_versions = dir.join(super::tool_versions::TOOL_VERSIONS_FILENAME);
    if tool_versions.is_file() {
        paths.push(tool_versions);
    }
    paths
}

/// gradle ディレクトリ直下の version catalog を検出する
fn detect_gradle_version_catalogs(dir: &Path) -> Vec<PathBuf> {
    let gradle_dir = dir.join("gradle");
    let Ok(entries) = std::fs::read_dir(&gradle_dir) else {
        return Vec::new();
    };

    let mut catalogs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        // パーサの選択 (`GradleFile::of`) と同じ規則で判定する。
        if path.is_file() && super::GradleFile::of(&path) == super::GradleFile::VersionCatalog {
            catalogs.push(path);
        }
    }

    catalogs.sort();
    catalogs
}

/// pnpm-workspace.yaml のメンバーを集められない理由。
#[derive(Debug)]
enum PnpmWorkspaceError {
    /// ファイルを読めない
    Read(std::io::Error),
    /// `packages` の値を読めない (閉じていない引用符など)
    Malformed(String),
    /// 照合できない除外のパターン
    UnsupportedExclusion {
        pattern: String,
        reason: &'static str,
    },
}

impl fmt::Display for PnpmWorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(f, "cannot read the file ({error})"),
            Self::Malformed(message) => write!(f, "cannot read `packages` ({message})"),
            Self::UnsupportedExclusion { pattern, reason } => {
                write!(f, "cannot interpret the exclusion `{pattern}` ({reason})")
            }
        }
    }
}

/// pnpm のワークスペースの既定の除外 (`**/node_modules/**` と `**/bower_components/**`)
const PNPM_IGNORED_DIRECTORIES: [&str; 2] = ["node_modules", "bower_components"];

/// メンバーから起動したときも通常の検出と同じ範囲を使い、他言語は走査しない。
pub(crate) fn detect_node_manifests(dir: &Path) -> Vec<PathBuf> {
    let mut manifests = ManifestList::default();
    let root = dir.join("package.json");
    if root.exists() {
        push_unique_manifest(&mut manifests, root, Language::Node);
    }
    if dir.join("pnpm-workspace.yaml").exists() {
        // 警告を出すのは通常の検出時だけ。除外の解釈に失敗すればルートのみ。
        let _ = add_pnpm_workspace_manifests(&mut manifests, dir);
    }
    manifests
        .ordered
        .into_iter()
        .map(|info| info.path)
        .collect()
}

/// pnpm-workspace.yaml をパースしてメンバーの package.json を検出順に加える。
///
/// 含めるパターンは `expand_workspace_pattern` が展開できる形 (直接パス・末尾の `/*` など)
/// だけを展開し、見つけたディレクトリを pnpm と同じ規則で絞る: 含めるパターンに一致すること
/// (`*` と `**` は `.` で始まる名前に一致しない)、`node_modules` / `bower_components` の
/// 下でないこと、どの除外のパターンにも一致しないこと (#163)。除外は `.` で始まる名前にも
/// 一致させる (pnpm 9 の fast-glob と同じ。外すパッケージが pnpm より少なくならない)。
///
/// 除外のパターンを 1 つでも照合できなければ、途中まで集めたメンバーも返さない。
fn add_pnpm_workspace_manifests(
    manifests: &mut ManifestList,
    dir: &Path,
) -> Result<(), PnpmWorkspaceError> {
    #[cfg(test)]
    workspace_counts::record(|counts| counts.expansions += 1);
    let workspace_file = dir.join("pnpm-workspace.yaml");
    let content = std::fs::read_to_string(&workspace_file).map_err(PnpmWorkspaceError::Read)?;
    // 先頭の BOM を外さないと 1 行目の `packages:` を見落とし、メンバーを 1 件も見つけない (#159)
    let (_, content) = super::split_utf8_bom(&content);
    let patterns =
        pnpm_workspace::package_patterns(content).map_err(PnpmWorkspaceError::Malformed)?;

    let mut includes = Vec::new();
    let mut exclusions = Vec::new();
    for pattern in &patterns {
        // `!(...)` は除外ではなく extglob (pnpm が使う tinyglobby と同じ扱い)
        match pattern.strip_prefix('!') {
            Some(negated) if !negated.starts_with('(') => {
                let glob = WorkspaceGlob::parse(negated).map_err(|reason| {
                    PnpmWorkspaceError::UnsupportedExclusion {
                        pattern: pattern.clone(),
                        reason,
                    }
                })?;
                exclusions.push(glob);
            }
            _ => includes.push(pattern.as_str()),
        }
    }

    for pattern in includes {
        // 照合できない含めるパターンは、これまでどおり何も足さない (取りこぼすだけで安全側)
        let Ok(include) = WorkspaceGlob::parse(pattern) else {
            continue;
        };
        for path in expand_workspace_pattern(dir, pattern) {
            let Some(relative) = relative_segments(dir, &path) else {
                continue;
            };
            let selected = include.matches(&relative, false)
                && !relative
                    .iter()
                    .any(|segment| PNPM_IGNORED_DIRECTORIES.contains(segment))
                && !exclusions
                    .iter()
                    .any(|exclusion| exclusion.matches(&relative, true));
            if selected {
                let manifest = path.join("package.json");
                if manifest.exists() {
                    push_unique_manifest(manifests, manifest, Language::Node);
                }
            }
        }
    }

    Ok(())
}

/// `path` の `dir` からの相対パスを要素の並びで返す。`dir` の外や、UTF-8 でない名前なら `None`。
fn relative_segments<'a>(dir: &Path, path: &'a Path) -> Option<Vec<&'a str>> {
    path.strip_prefix(dir)
        .ok()?
        .components()
        .map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect()
}

/// ワークスペースの glob パターンをディレクトリ一覧へ展開する。
///
/// 対応形式: 直接パス / 末尾 `/*` / 末尾 `/**` (第 1 階層のみ) /
/// 末尾セグメントの単純ワイルドカード (`crates/util-*`)。
///
/// 展開結果はそのままマニフェストの書き換え対象になるため、`.depup` や
/// `go.work` / `settings.gradle` と同じくプロジェクト外へは出さない
/// (`is_within_project` で最終検査する)。
fn expand_workspace_pattern(dir: &Path, pattern: &str) -> Vec<PathBuf> {
    let expanded = if let Some(base) = pattern.strip_suffix("/*") {
        list_subdirectories(&dir.join(base))
    } else if let Some(base) = pattern.strip_suffix("/**") {
        // ** パターンは現時点では第 1 階層のみを対象にする
        list_subdirectories(&dir.join(base))
    } else if !pattern.contains('*') {
        // glob なしの直接パス
        let pkg_path = dir.join(pattern);
        if pkg_path.exists() {
            vec![pkg_path]
        } else {
            Vec::new()
        }
    } else {
        // 末尾セグメントの単純ワイルドカード (`crates/util-*`) を展開する
        let path = Path::new(pattern);
        if let (Some(parent), Some(file)) =
            (path.parent(), path.file_name().and_then(|f| f.to_str()))
            && !parent.to_string_lossy().contains('*')
            && let Some((prefix, suffix)) = file.split_once('*')
            && !suffix.contains('*')
        {
            list_subdirectories(&dir.join(parent))
                .into_iter()
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(prefix) && n.ends_with(suffix))
                })
                .collect()
        } else {
            Vec::new()
        }
    };

    expanded
        .into_iter()
        .filter(|path| is_within_project(dir, path))
        .collect()
}

/// `candidate` が `dir` 配下の実体を指しているかを symlink 解決後で判定する。
///
/// `Path::join` は引数が絶対パスなら base を捨てるため、`members = ["/tmp/evil"]`
/// はそのまま `/tmp/evil` に解決される。`..` も畳まれずに外へ出る。どちらも
/// glob 展開経路には `resolve_project_subdir` の相対パス制約が掛かっていないので、
/// 展開後の実体パスで防ぐ。
fn is_within_project(dir: &Path, candidate: &Path) -> bool {
    #[cfg(test)]
    workspace_counts::record(|counts| counts.canonicalize += 2);
    let (Ok(canonical_base), Ok(canonical_candidate)) =
        (dir.canonicalize(), candidate.canonicalize())
    else {
        return false;
    };
    canonical_candidate.starts_with(&canonical_base)
}

/// ベースディレクトリ直下のサブディレクトリを列挙する (順序は名前順で安定)
fn list_subdirectories(base: &Path) -> Vec<PathBuf> {
    #[cfg(test)]
    workspace_counts::record(|counts| counts.read_dir += 1);
    let Ok(entries) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// テスト対象のスレッドで、展開時と所属判定時の操作を数える。
#[cfg(test)]
pub(crate) mod workspace_counts {
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, Default)]
    pub(crate) struct Counts {
        pub expansions: usize,
        pub read_dir: usize,
        pub canonicalize: usize,
        /// 既出パスおよびメンバー集合への照合回数（ハッシュの衝突に左右されない）。
        pub path_checks: usize,
    }

    thread_local! { static COUNTS: Cell<Counts> = Cell::default(); }

    pub(crate) fn record(update: impl FnOnce(&mut Counts)) {
        let mut counts = COUNTS.get();
        update(&mut counts);
        COUNTS.set(counts);
    }

    pub(crate) fn take() -> Counts {
        COUNTS.take()
    }
}

/// Cargo.toml のワークスペースメンバーをパースしてディレクトリを返す。
///
/// Cargo 公式サポートの glob 形式メンバー (`members = ["crates/*"]`) を展開し、
/// `[workspace] exclude` に挙げられたパスを除外する。
fn detect_cargo_workspace_members(dir: &Path, content: &str) -> Vec<PathBuf> {
    let toml: toml::Value = match toml::from_str(content) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };

    let workspace = match toml.get("workspace") {
        Some(w) => w,
        None => return Vec::new(),
    };

    let members = match workspace.get("members").and_then(|m| m.as_array()) {
        Some(m) => m,
        None => return Vec::new(),
    };

    let excludes: Vec<PathBuf> = workspace
        .get("exclude")
        .and_then(|e| e.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(|p| dir.join(p))
                .collect()
        })
        .unwrap_or_default();

    let mut result = Vec::new();
    for member in members.iter().filter_map(|v| v.as_str()) {
        for path in expand_workspace_pattern(dir, member) {
            if !excludes.contains(&path) && !result.contains(&path) {
                result.push(path);
            }
        }
    }
    result
}

/// ワークスペース定義ファイルに書かれた相対パスを安全に解決する。
///
/// `.depup` の相対パス制約と同じ判定で、絶対パス・`..`・外部へ解決される symlink を
/// 拒否する。`go.work` / `settings.gradle` はリポジトリ内のファイルとはいえ、
/// 展開結果はそのままマニフェストの書き換え対象になるのでプロジェクト外へは出さない。
///
/// 返すのは `base` からの素直な join (`./` は畳む)。canonicalize した実体パスを
/// 返すと symlink 構造や表示パスが変わってしまうため、検証にだけ使う。
fn resolve_project_subdir(base: &Path, relative: &str) -> Option<PathBuf> {
    let relative = relative.trim();
    if relative.is_empty() {
        return None;
    }

    let candidate = Path::new(relative);
    if candidate.is_absolute() {
        return None;
    }

    let mut resolved = base.to_path_buf();
    for component in candidate.components() {
        match component {
            // `./a` の `.` は読み飛ばす (パスに残すと比較で食い違う)
            Component::CurDir => {}
            Component::Normal(part) => resolved.push(part),
            // `..` / ルート / Windows のプレフィックスは受け付けない
            _ => return None,
        }
    }

    if !resolved.is_dir() {
        return None;
    }

    // symlink がプロジェクト外を指していないか実体で確認する
    let canonical_base = base.canonicalize().ok()?;
    let canonical_dir = resolved.canonicalize().ok()?;
    canonical_dir
        .starts_with(&canonical_base)
        .then_some(resolved)
}

/// go.work の `use` を展開してメンバーモジュールの go.mod を返す。
fn detect_go_work_modules(dir: &Path) -> Vec<PathBuf> {
    let Ok(content) = std::fs::read_to_string(dir.join("go.work")) else {
        return Vec::new();
    };

    let mut modules = Vec::new();
    for module_path in parse_go_work_uses(&content) {
        let Some(module_dir) = resolve_project_subdir(dir, &module_path) else {
            continue;
        };
        let go_mod = module_dir.join("go.mod");
        if go_mod.is_file() && !modules.contains(&go_mod) {
            modules.push(go_mod);
        }
    }
    modules
}

/// go.work の `use` ディレクティブからモジュールディレクトリの相対パスを集める。
///
/// 単一行 (`use ./svc-a`) と括弧ブロック (`use ( ... )`) の両方に対応し、
/// go.mod / go.work 共通のクォート付き記法 (`use "./svc a"`) も解釈する。
fn parse_go_work_uses(content: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut in_block = false;

    for line in content.lines() {
        // go.work のコメントは `//` のみ (`#` はコメントではない)
        let line = match line.find("//") {
            Some(pos) => &line[..pos],
            None => line,
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        if in_block {
            if line.starts_with(')') {
                in_block = false;
                continue;
            }
            if let Some(path) = go_work_path_token(line) {
                paths.push(path);
            }
            continue;
        }

        let Some(rest) = line.strip_prefix("use") else {
            continue;
        };
        // `used` のような別トークンと区別する (`use(` / `use ...` のみ)
        if !rest.is_empty() && !rest.starts_with(|c: char| c.is_whitespace() || c == '(') {
            continue;
        }

        let rest = rest.trim_start();
        if let Some(after_paren) = rest.strip_prefix('(') {
            // ブロック形式。`use (` と同じ行に `)` があれば空ブロック
            in_block = !after_paren.trim_start().starts_with(')');
        } else if let Some(path) = go_work_path_token(rest) {
            paths.push(path);
        }
    }

    paths
}

/// go.work の 1 エントリからパストークンを取り出す (クォートと閉じ括弧を除く)
///
/// クォート付きは空白を含みうる (`use "./svc a"`) ため、先に空白で切ると
/// 途中で千切れて先頭のクォートが残り、パス解決に失敗して無言で取りこぼす。
/// クォートの有無で切り出し方を分ける。
fn go_work_path_token(text: &str) -> Option<String> {
    let text = text.trim_start();
    if let Some(rest) = text.strip_prefix('"') {
        let (quoted, _) = rest.split_once('"')?;
        return (!quoted.is_empty()).then(|| quoted.to_string());
    }
    let token = text.split_whitespace().next()?.trim_end_matches(')');
    (!token.is_empty()).then(|| token.to_string())
}

/// settings.gradle(.kts) の `include` を展開してサブプロジェクトのビルドファイルを返す。
fn detect_gradle_subprojects(dir: &Path) -> Vec<PathBuf> {
    let mut build_files = Vec::new();
    let mut has_settings = false;

    for settings_name in ["settings.gradle", "settings.gradle.kts"] {
        let Ok(content) = std::fs::read_to_string(dir.join(settings_name)) else {
            continue;
        };
        has_settings = true;

        for project_path in collect_gradle_includes(&content) {
            let Some(project_dir) = resolve_project_subdir(dir, &project_path) else {
                continue;
            };
            if let Some(build_file) = gradle_build_file(&project_dir)
                && !build_files.contains(&build_file)
            {
                build_files.push(build_file);
            }
        }
    }

    // buildSrc は settings.gradle に書かなくても Gradle が組み込む複合ビルドで、
    // プラグインの依存宣言を持つことが多い
    let has_root_build = gradle_build_file(dir).is_some();
    if (has_settings || has_root_build)
        && let Some(build_file) = gradle_build_file(&dir.join("buildSrc"))
        && !build_files.contains(&build_file)
    {
        build_files.push(build_file);
    }

    build_files
}

/// ディレクトリ直下のビルドファイルを返す (Groovy を Kotlin DSL より優先)
fn gradle_build_file(dir: &Path) -> Option<PathBuf> {
    ["build.gradle", "build.gradle.kts"]
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
}

/// settings.gradle の `include` 文からプロジェクトの相対ディレクトリを集める。
///
/// Groovy (`include ':app', ':core'`) と Kotlin DSL (`include(":app", ":core")`) の
/// どちらも同じ走査で扱う。Gradle のプロジェクトパス `:a:b` はディレクトリ `a/b`
/// に対応する。`includeBuild` / `includeFlat` は別セマンティクス (前者は複合ビルド、
/// 後者はルートの兄弟ディレクトリ) なので単語境界で除外する。
fn collect_gradle_includes(content: &str) -> Vec<String> {
    const INCLUDE: &str = "include";

    let stripped = strip_gradle_comments(content);
    let bytes = stripped.as_bytes();
    let mut paths = Vec::new();
    let mut cursor = 0;

    while cursor < bytes.len() {
        // 文字列リテラルの中の `include` は呼び出しではない。以前は文字列の中の語にも一致し、
        // その後の閉じ引用符を引数の始まりとして読み進めて、後ろの本物の include を飲み込んで
        // いた (`val note = "modules to include"` の後の `include(":app")` を取りこぼす、#173)
        if matches!(bytes[cursor], b'\'' | b'"') {
            cursor = gradle_string_end(bytes, cursor);
            continue;
        }
        if !bytes[cursor..].starts_with(INCLUDE.as_bytes()) {
            cursor += 1;
            continue;
        }
        let start = cursor;
        let end = start + INCLUDE.len();
        cursor = end;

        // `myInclude` のような別識別子の一部は対象外。`settings.include(...)` は
        // 有効な呼び出しなので `.` は境界として許す
        let preceded_by_word =
            start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let followed_by_word = bytes
            .get(end)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
        if preceded_by_word || followed_by_word {
            continue;
        }

        // 引数部の文字列リテラルを集める。`(` `,` 空白は引数の区切りとして読み飛ばし、
        // `)` か想定外の文字が来たら 1 つの include 文の終わりとみなす
        let mut pos = end;
        while pos < bytes.len() {
            match bytes[pos] {
                b'\'' | b'"' => {
                    let quote = bytes[pos] as char;
                    let literal_start = pos + 1;
                    let Some(literal_len) = stripped[literal_start..].find(quote) else {
                        pos = bytes.len();
                        break;
                    };
                    let literal = &stripped[literal_start..literal_start + literal_len];
                    if let Some(relative) = gradle_project_path_to_dir(literal) {
                        paths.push(relative);
                    }
                    pos = literal_start + literal_len + 1;
                }
                b'(' | b',' => pos += 1,
                b')' => {
                    pos += 1;
                    break;
                }
                b if b.is_ascii_whitespace() => pos += 1,
                _ => break,
            }
        }
        cursor = pos;
    }

    paths
}

/// `start` の引用符で始まる文字列リテラルの終わり (閉じ引用符の次) の位置。閉じていなければ
/// 末尾。`strip_gradle_comments` と同じく、バックスラッシュの次の文字は閉じ引用符にしない。
fn gradle_string_end(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut pos = start + 1;
    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' => pos += 2,
            byte if byte == quote => return pos + 1,
            _ => pos += 1,
        }
    }
    bytes.len()
}

/// Gradle のプロジェクトパス (`:app:core`) を相対ディレクトリ (`app/core`) へ変換する。
///
/// 先頭の `:` は省略できる (`include('app')` は `include(':app')` と同じ。`gradle init` も
/// 省略した形で書く)。以前は `:` を必須にしていて、省略したサブプロジェクトを検出しなかった
/// (#96)。`includeBuild` などとの区別は呼び出し側の語の境界の判定で済んでいる。Gradle の
/// プロジェクト名に使えない `/` `\` や、`.` / `..` の要素は受け付けない。
fn gradle_project_path_to_dir(project_path: &str) -> Option<String> {
    let trimmed = project_path.trim();
    let body = trimmed.strip_prefix(':').unwrap_or(trimmed);
    let segments: Vec<&str> = body.split(':').map(str::trim).collect();
    if segments.iter().any(|segment| {
        segment.is_empty() || matches!(*segment, "." | "..") || segment.contains(['/', '\\'])
    }) {
        return None;
    }
    Some(segments.join("/"))
}

/// Gradle スクリプトから `//` 行コメントと `/* ... */` ブロックコメントを取り除く。
///
/// 文字列リテラル内の `//` (`url 'https://...'`) はコメント扱いしない。
/// 行数がずれないよう、除いた部分の改行は残す。
pub(crate) fn strip_gradle_comments(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut chars = content.chars().peekable();
    let mut quote: Option<char> = None;
    let mut in_block_comment = false;

    while let Some(ch) = chars.next() {
        if in_block_comment {
            if ch == '*' && chars.peek() == Some(&'/') {
                chars.next();
                in_block_comment = false;
            } else if ch == '\n' {
                out.push('\n');
            }
            continue;
        }

        if let Some(open) = quote {
            out.push(ch);
            if ch == '\\' {
                // エスケープされた文字は閉じクォート判定に使わない
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                }
            } else if ch == open {
                quote = None;
            }
            continue;
        }

        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                out.push(ch);
            }
            '/' if chars.peek() == Some(&'/') => {
                // 行末まで飛ばす
                for skipped in chars.by_ref() {
                    if skipped == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                in_block_comment = true;
            }
            _ => out.push(ch),
        }
    }

    out
}

/// ディレクトリが Tauri プロジェクトかどうかを判定する
#[allow(dead_code)]
pub fn is_tauri_project(dir: &Path) -> bool {
    dir.join("src-tauri").exists() && dir.join("src-tauri").join("Cargo.toml").exists()
}

/// ディレクトリが pnpm ワークスペースかどうかを判定する
#[allow(dead_code)]
pub fn is_pnpm_workspace(dir: &Path) -> bool {
    dir.join("pnpm-workspace.yaml").exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn create_temp_dir() -> TempDir {
        TempDir::new().unwrap()
    }

    #[test]
    fn test_detect_package_json() {
        let dir = create_temp_dir();
        fs::write(dir.path().join("package.json"), "{}").unwrap();

        let manifests = detect_manifests(dir.path());
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].language, Language::Node);
        assert!(!manifests[0].is_workspace_root);
    }

    #[test]
    fn test_detect_multiple_manifests() {
        let dir = create_temp_dir();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        fs::write(dir.path().join("pyproject.toml"), "").unwrap();
        fs::write(dir.path().join("go.mod"), "").unwrap();

        let manifests = detect_manifests(dir.path());
        assert_eq!(manifests.len(), 4);

        let languages: Vec<_> = manifests.iter().map(|m| m.language).collect();
        assert!(languages.contains(&Language::Node));
        assert!(languages.contains(&Language::Rust));
        assert!(languages.contains(&Language::Python));
        assert!(languages.contains(&Language::Go));
    }

    #[test]
    fn test_detect_mise_toml() {
        let dir = create_temp_dir();
        fs::write(dir.path().join("mise.toml"), "[tools]\nnode = \"26.7.0\"\n").unwrap();

        let manifests = detect_manifests(dir.path());
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].language, Language::Mise);
        assert_eq!(manifests[0].path, dir.path().join("mise.toml"));
    }

    #[test]
    fn test_detect_mise_alternate_locations() {
        let dir = create_temp_dir();
        fs::create_dir_all(dir.path().join(".config/mise")).unwrap();
        fs::write(dir.path().join(".mise.toml"), "[tools]\n").unwrap();
        fs::write(dir.path().join(".config/mise/config.toml"), "[tools]\n").unwrap();
        fs::write(dir.path().join(".tool-versions"), "node 26.7.0\n").unwrap();

        let paths: Vec<_> = detect_manifests(dir.path())
            .into_iter()
            .filter(|m| m.language == Language::Mise)
            .map(|m| m.path)
            .collect();
        assert_eq!(paths.len(), 3);
        assert!(paths.contains(&dir.path().join(".mise.toml")));
        assert!(paths.contains(&dir.path().join(".config/mise/config.toml")));
        assert!(paths.contains(&dir.path().join(".tool-versions")));
    }

    /// `mise.local.toml` は個人のローカル上書き (通常 gitignore) なので更新しない。
    /// `mise.<env>.toml` も特定環境だけの overlay なので対象外。
    #[test]
    fn test_detect_mise_skips_local_and_env_overlays() {
        let dir = create_temp_dir();
        fs::write(dir.path().join("mise.local.toml"), "[tools]\n").unwrap();
        fs::write(dir.path().join(".mise.local.toml"), "[tools]\n").unwrap();
        fs::write(dir.path().join("mise.production.toml"), "[tools]\n").unwrap();

        let manifests = detect_manifests(dir.path());
        assert!(manifests.iter().all(|m| m.language != Language::Mise));
    }

    /// mise.toml は Language::all() のループと mise 専用検出の両方に該当するので、
    /// 二重に登録されていないこと
    #[test]
    fn test_detect_mise_toml_is_not_duplicated() {
        let dir = create_temp_dir();
        fs::write(dir.path().join("mise.toml"), "[tools]\n").unwrap();

        let mise_manifests: Vec<_> = detect_manifests(dir.path())
            .into_iter()
            .filter(|m| m.language == Language::Mise)
            .collect();
        assert_eq!(mise_manifests.len(), 1);
    }

    /// 回帰テスト (#173): 文字列リテラルの中の `include` は呼び出しとして読まず、後ろの
    /// include を取りこぼさない
    #[test]
    fn gradle_includes_inside_strings_do_not_hide_later_includes() {
        for (content, expected) in [
            (
                "val note = \"modules to include\"\ninclude(\":app\")\n",
                vec!["app"],
            ),
            (
                "rootProject.name = 'gradle-include'\ninclude 'app'\n",
                vec!["app"],
            ),
            (
                "println(\"include ':ghost'\")\ninclude ':lib'\n",
                vec!["lib"],
            ),
            (
                "val q = \"a \\\" include\"\ninclude(\":lib\")\n",
                vec!["lib"],
            ),
        ] {
            assert_eq!(collect_gradle_includes(content), expected, "{content:?}");
        }
    }

    #[test]
    fn test_detect_pnpm_workspace() {
        let dir = create_temp_dir();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n",
        )
        .unwrap();

        let manifests = detect_manifests(dir.path());
        let root = manifests
            .iter()
            .find(|m| m.path == dir.path().join("package.json"))
            .unwrap();
        assert!(root.is_workspace_root);
    }

    #[test]
    fn test_detect_pnpm_workspace_flow_style_packages() {
        // flow-style 配列 (`packages: ['packages/*', 'apps/*']`) でもメンバーを検出する
        let dir = create_temp_dir();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: ['packages/*', 'apps/*']\n",
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("packages/a")).unwrap();
        fs::write(dir.path().join("packages/a/package.json"), "{}").unwrap();
        fs::create_dir_all(dir.path().join("apps/web")).unwrap();
        fs::write(dir.path().join("apps/web/package.json"), "{}").unwrap();

        let manifests = detect_manifests(dir.path());
        assert!(
            manifests
                .iter()
                .any(|m| m.path.ends_with("packages/a/package.json")),
            "flow-style の packages/* メンバーが検出されるべき"
        );
        assert!(
            manifests
                .iter()
                .any(|m| m.path.ends_with("apps/web/package.json")),
            "flow-style の apps/* メンバーが検出されるべき"
        );
    }

    #[test]
    fn test_detect_pnpm_workspace_flow_style_multiline_with_exclude() {
        // 複数行 flow-style と否定パターン (`!`) の組み合わせ
        let dir = create_temp_dir();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: [\n  'packages/*',\n  '!packages/legacy',\n]\n",
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("packages/a")).unwrap();
        fs::write(dir.path().join("packages/a/package.json"), "{}").unwrap();
        fs::create_dir_all(dir.path().join("packages/legacy")).unwrap();
        fs::write(dir.path().join("packages/legacy/package.json"), "{}").unwrap();

        let manifests = detect_manifests(dir.path());
        assert!(
            manifests
                .iter()
                .any(|m| m.path.ends_with("packages/a/package.json"))
        );
        assert!(
            !manifests
                .iter()
                .any(|m| m.path.ends_with("packages/legacy/package.json")),
            "否定パターンで除外されたメンバーは検出されないべき"
        );
    }

    #[test]
    fn test_detect_tauri_project() {
        let dir = create_temp_dir();
        fs::create_dir(dir.path().join("src-tauri")).unwrap();
        fs::write(dir.path().join("src-tauri").join("Cargo.toml"), "").unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();

        let manifests = detect_manifests(dir.path());
        assert_eq!(manifests.len(), 2);

        let tauri_manifest = manifests.iter().find(|m| m.is_tauri_rust).unwrap();
        assert_eq!(tauri_manifest.language, Language::Rust);
        assert!(tauri_manifest.path.ends_with("src-tauri/Cargo.toml"));
    }

    #[test]
    fn test_detect_tauri_with_root_cargo() {
        let dir = create_temp_dir();
        fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        fs::create_dir(dir.path().join("src-tauri")).unwrap();
        fs::write(dir.path().join("src-tauri").join("Cargo.toml"), "").unwrap();

        let manifests = detect_manifests(dir.path());
        // ルート Cargo.toml と src-tauri/Cargo.toml の両方があるはず
        let rust_manifests: Vec<_> = manifests
            .iter()
            .filter(|m| m.language == Language::Rust)
            .collect();
        assert_eq!(rust_manifests.len(), 2);

        // 一方は Tauri、もう一方は非 Tauri であるべき
        assert!(rust_manifests.iter().any(|m| m.is_tauri_rust));
        assert!(rust_manifests.iter().any(|m| !m.is_tauri_rust));
    }

    #[test]
    fn test_detect_tauri_workspace_members_match_direct_detection() {
        for has_root_workspace in [false, true] {
            let dir = create_temp_dir();
            let tauri_dir = dir.path().join("src-tauri");
            for member in ["helper", "excluded", "no-manifest"] {
                fs::create_dir_all(tauri_dir.join("tools").join(member)).unwrap();
            }
            for member in ["helper", "excluded"] {
                fs::write(
                    tauri_dir.join("tools").join(member).join("Cargo.toml"),
                    "[dependencies]\nitoa = \"1.0\"\n",
                )
                .unwrap();
            }
            fs::write(
                tauri_dir.join("Cargo.toml"),
                "[workspace]\nmembers = [\"tools/*\", \"tools/helper\", \"missing\"]\nexclude = [\"tools/excluded\"]\n",
            )
            .unwrap();
            if has_root_workspace {
                fs::write(
                    dir.path().join("Cargo.toml"),
                    "[workspace]\nmembers = [\"src-tauri\", \"src-tauri/tools/helper\"]\n",
                )
                .unwrap();
            }

            let manifests = detect_manifests(dir.path());
            let rust_manifests: Vec<_> = manifests
                .iter()
                .filter(|m| m.language == Language::Rust)
                .collect();
            assert_eq!(rust_manifests.len(), if has_root_workspace { 3 } else { 2 });
            let mut nested_paths: Vec<_> = rust_manifests
                .iter()
                .filter(|m| m.path.starts_with(&tauri_dir))
                .map(|m| m.path.clone())
                .collect();
            let mut direct_paths: Vec<_> = detect_manifests(&tauri_dir)
                .into_iter()
                .map(|m| m.path)
                .collect();
            nested_paths.sort();
            direct_paths.sort();
            assert_eq!(nested_paths, direct_paths);
            for manifest in rust_manifests {
                assert_eq!(
                    manifest.is_tauri_rust,
                    manifest.path == tauri_dir.join("Cargo.toml")
                );
            }
        }
    }

    #[test]
    fn test_detect_tauri_invalid_workspace_keeps_manifest() {
        let dir = create_temp_dir();
        let tauri_dir = dir.path().join("src-tauri");
        fs::create_dir(&tauri_dir).unwrap();
        fs::write(tauri_dir.join("Cargo.toml"), "[workspace\n").unwrap();

        let manifests = detect_manifests(dir.path());
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].path, tauri_dir.join("Cargo.toml"));
        assert!(manifests[0].is_tauri_rust);
    }

    #[test]
    fn test_detect_empty_directory() {
        let dir = create_temp_dir();
        let manifests = detect_manifests(dir.path());
        assert!(manifests.is_empty());
    }

    #[test]
    fn test_is_tauri_project() {
        let dir = create_temp_dir();
        assert!(!is_tauri_project(dir.path()));

        fs::create_dir(dir.path().join("src-tauri")).unwrap();
        assert!(!is_tauri_project(dir.path()));

        fs::write(dir.path().join("src-tauri").join("Cargo.toml"), "").unwrap();
        assert!(is_tauri_project(dir.path()));
    }

    #[test]
    fn test_is_pnpm_workspace() {
        let dir = create_temp_dir();
        assert!(!is_pnpm_workspace(dir.path()));

        fs::write(dir.path().join("pnpm-workspace.yaml"), "").unwrap();
        assert!(is_pnpm_workspace(dir.path()));
    }

    #[test]
    fn test_manifest_info_builder() {
        let info = ManifestInfo::new("/test/package.json", Language::Node)
            .with_workspace_root(true)
            .with_tauri_rust(false);

        assert_eq!(info.path, PathBuf::from("/test/package.json"));
        assert_eq!(info.language, Language::Node);
        assert!(info.is_workspace_root);
        assert!(!info.is_tauri_rust);
    }

    #[test]
    fn test_pnpm_workspace_packages_detection() {
        let dir = create_temp_dir();

        // pnpm-workspace.yaml を作成する
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n  - 'apps/*'\n",
        )
        .unwrap();

        // ルート package.json を作成する
        fs::write(dir.path().join("package.json"), "{}").unwrap();

        // サブパッケージを含む packages ディレクトリを作成する
        fs::create_dir(dir.path().join("packages")).unwrap();
        fs::create_dir(dir.path().join("packages").join("pkg-a")).unwrap();
        fs::write(
            dir.path()
                .join("packages")
                .join("pkg-a")
                .join("package.json"),
            "{}",
        )
        .unwrap();
        fs::create_dir(dir.path().join("packages").join("pkg-b")).unwrap();
        fs::write(
            dir.path()
                .join("packages")
                .join("pkg-b")
                .join("package.json"),
            "{}",
        )
        .unwrap();

        // apps ディレクトリを作成する
        fs::create_dir(dir.path().join("apps")).unwrap();
        fs::create_dir(dir.path().join("apps").join("web")).unwrap();
        fs::write(
            dir.path().join("apps").join("web").join("package.json"),
            "{}",
        )
        .unwrap();

        let manifests = detect_manifests(dir.path());

        // ルート package.json + pkg-a + pkg-b + apps/web の 4 件が見つかるはず
        let node_manifests: Vec<_> = manifests
            .iter()
            .filter(|m| m.language == Language::Node)
            .collect();
        assert_eq!(node_manifests.len(), 4);

        // ルートがワークスペースルートとしてマークされているはず
        let root = node_manifests
            .iter()
            .find(|m| m.path == dir.path().join("package.json"))
            .unwrap();
        assert!(root.is_workspace_root);
    }

    #[test]
    fn test_pnpm_workspace_inline_comment_and_negation() {
        let dir = create_temp_dir();

        // インラインコメント付きパターンと否定パターンを含む pnpm-workspace.yaml
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*' # apps\n  - '!packages/legacy'\n",
        )
        .unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();

        for name in ["pkg-a", "legacy"] {
            let pkg_dir = dir.path().join("packages").join(name);
            fs::create_dir_all(&pkg_dir).unwrap();
            fs::write(pkg_dir.join("package.json"), "{}").unwrap();
        }

        let manifests = detect_manifests(dir.path());
        let node_paths: Vec<_> = manifests
            .iter()
            .filter(|m| m.language == Language::Node)
            .map(|m| m.path.clone())
            .collect();

        // インラインコメントがあっても 'packages/*' が展開される
        assert!(
            node_paths.contains(&dir.path().join("packages/pkg-a/package.json")),
            "コメント付きパターンが展開されるべき: {:?}",
            node_paths
        );
        // 否定パターンのパッケージは除外される
        assert!(
            !node_paths.contains(&dir.path().join("packages/legacy/package.json")),
            "否定パターンは除外されるべき: {:?}",
            node_paths
        );
    }

    /// Issue #159: BOM 付きの pnpm-workspace.yaml でも、1 行目の `packages:` を読んでメンバーを見つける
    #[test]
    fn test_pnpm_workspace_with_a_utf8_bom_still_lists_its_packages() {
        let dir = create_temp_dir();
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "\u{feff}packages:\n  - 'packages/*'\n",
        )
        .unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        let app = dir.path().join("packages/app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("package.json"), "{}").unwrap();

        let manifests = detect_manifests(dir.path());
        assert!(
            manifests
                .iter()
                .any(|manifest| manifest.path == app.join("package.json")),
            "{manifests:?}"
        );
    }

    #[test]
    fn test_pnpm_workspace_duplicate_patterns_not_duplicated() {
        let dir = create_temp_dir();

        // glob と直接パスが同じパッケージを指す場合に重複しない
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n  - 'packages/pkg-a'\n",
        )
        .unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();

        let pkg_dir = dir.path().join("packages").join("pkg-a");
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(pkg_dir.join("package.json"), "{}").unwrap();

        let manifests = detect_manifests(dir.path());
        let count = manifests
            .iter()
            .filter(|m| m.path == pkg_dir.join("package.json"))
            .count();
        assert_eq!(count, 1, "同一パッケージは1回だけ検出されるべき");
    }

    /// `dir` に、`members` の各ディレクトリの package.json を作る
    fn write_packages(dir: &Path, members: &[&str]) {
        for member in members {
            let member_dir = dir.join(member);
            fs::create_dir_all(&member_dir).unwrap();
            fs::write(member_dir.join("package.json"), "{}").unwrap();
        }
    }

    /// `dir` からの相対パス (`/` 区切り) で、検出した package.json のディレクトリを返す
    fn node_members(dir: &Path, manifests: &[ManifestInfo]) -> Vec<String> {
        let mut members: Vec<String> = manifests
            .iter()
            .filter(|manifest| manifest.language == Language::Node)
            .filter_map(|manifest| manifest.path.parent()?.strip_prefix(dir).ok())
            .map(|relative| {
                relative
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .collect();
        members.sort();
        members
    }

    /// 回帰テスト (#163): `**` を含む除外のパターン (pnpm の公式の例の `!**/test/**`) で、
    /// pnpm と同じパッケージを外す。名前の一部が一致するだけのパッケージは残す
    #[test]
    fn pnpm_exclusions_with_globstars_remove_the_packages_pnpm_removes() {
        let dir = create_temp_dir();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:
  - 'packages/*'
  - '!**/test/**'
",
        )
        .unwrap();
        write_packages(
            dir.path(),
            &[
                "packages/app",
                "packages/test",
                "packages/test-app",
                "packages/mytest",
            ],
        );

        let detection = detect_manifests_with_warnings(dir.path());
        assert!(detection.warnings.is_empty(), "{:?}", detection.warnings);
        assert_eq!(
            node_members(dir.path(), &detection.manifests),
            vec!["", "packages/app", "packages/mytest", "packages/test-app"]
        );
    }

    /// 回帰テスト (#163): 照合できない除外のパターンがあれば、メンバーを 1 件も足さずに
    /// 警告する (ルートの package.json は残す)。flow 形式の引用符の中の `,` で値が割れて
    /// 除外が黙って消えることもない
    #[test]
    fn unsupported_pnpm_exclusions_stop_the_member_expansion_with_a_warning() {
        for workspace in [
            "packages:
  - 'packages/*'
  - '!packages/{test,legacy}'
",
            "packages: ['packages/*', '!packages/{test,legacy}']
",
            "packages: ['packages/*', '!packages/[tl]*']
",
            "packages:
  - 'packages/*'
  - '!packages/test
",
        ] {
            let dir = create_temp_dir();
            fs::write(dir.path().join("package.json"), "{}").unwrap();
            fs::write(dir.path().join("pnpm-workspace.yaml"), workspace).unwrap();
            write_packages(dir.path(), &["packages/app", "packages/test"]);

            let detection = detect_manifests_with_warnings(dir.path());
            assert_eq!(
                node_members(dir.path(), &detection.manifests),
                vec![""],
                "{workspace:?}"
            );
            assert_eq!(detection.warnings.len(), 1, "{workspace:?}");
            assert!(
                detection.warnings[0].contains("pnpm-workspace.yaml")
                    && detection.warnings[0].contains("the workspace packages are not updated"),
                "{:?}",
                detection.warnings
            );
            // 警告を捨てる入口でも、外したかったパッケージは足さない
            assert_eq!(
                node_members(dir.path(), &detect_manifests(dir.path())),
                vec![""]
            );
        }
    }

    /// pnpm と同じく、`*` は `.` で始まるディレクトリに一致せず、`node_modules` と
    /// `bower_components` の下のパッケージはメンバーにしない。名前を明示すれば `.` で始まって
    /// いても含める
    #[test]
    fn pnpm_wildcards_skip_dot_directories_and_the_default_ignores() {
        let dir = create_temp_dir();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:
  - 'packages/*'
  - 'tools/.lint'
",
        )
        .unwrap();
        write_packages(
            dir.path(),
            &[
                "packages/app",
                "packages/.cache",
                "packages/node_modules",
                "packages/bower_components",
                "tools/.lint",
            ],
        );

        assert_eq!(
            node_members(dir.path(), &detect_manifests(dir.path())),
            vec!["", "packages/app", "tools/.lint"]
        );
    }

    #[test]
    fn test_detect_cargo_workspace_members_glob() {
        let dir = create_temp_dir();

        // glob 形式 members + exclude を持つワークスペース
        fs::write(
            dir.path().join("Cargo.toml"),
            r#"[workspace]
members = ["crates/*"]
exclude = ["crates/legacy"]
resolver = "2"
"#,
        )
        .unwrap();

        for name in ["core", "cli", "legacy"] {
            let member_dir = dir.path().join("crates").join(name);
            fs::create_dir_all(&member_dir).unwrap();
            fs::write(
                member_dir.join("Cargo.toml"),
                "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
        }

        let manifests = detect_manifests(dir.path());
        let rust_paths: Vec<_> = manifests
            .iter()
            .filter(|m| m.language == Language::Rust)
            .map(|m| m.path.clone())
            .collect();

        assert!(
            rust_paths.contains(&dir.path().join("crates/core/Cargo.toml")),
            "glob members が展開されるべき: {:?}",
            rust_paths
        );
        assert!(rust_paths.contains(&dir.path().join("crates/cli/Cargo.toml")));
        assert!(
            !rust_paths.contains(&dir.path().join("crates/legacy/Cargo.toml")),
            "exclude されたメンバーは検出されないべき"
        );
    }

    #[test]
    fn test_detect_cargo_workspace_members_segment_wildcard() {
        let dir = create_temp_dir();

        fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/util-*\"]\n",
        )
        .unwrap();

        for name in ["util-a", "other"] {
            let member_dir = dir.path().join("crates").join(name);
            fs::create_dir_all(&member_dir).unwrap();
            fs::write(
                member_dir.join("Cargo.toml"),
                "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
        }

        let members = detect_cargo_workspace_members(
            dir.path(),
            &fs::read_to_string(dir.path().join("Cargo.toml")).unwrap(),
        );
        assert_eq!(members, vec![dir.path().join("crates/util-a")]);
    }

    #[test]
    fn test_detect_cargo_workspace_members() {
        let dir = create_temp_dir();

        // ワークスペースルートの Cargo.toml を作成する
        fs::write(
            dir.path().join("Cargo.toml"),
            r#"[workspace]
members = ["crates/core", "crates/cli"]
resolver = "2"

[workspace.dependencies]
serde = "1"
"#,
        )
        .unwrap();

        // メンバークレートのディレクトリと Cargo.toml を作成する
        fs::create_dir_all(dir.path().join("crates").join("core")).unwrap();
        fs::write(
            dir.path().join("crates").join("core").join("Cargo.toml"),
            r#"[package]
name = "core"
version = "0.1.0"

[dependencies]
tokio = "1"
"#,
        )
        .unwrap();

        fs::create_dir_all(dir.path().join("crates").join("cli")).unwrap();
        fs::write(
            dir.path().join("crates").join("cli").join("Cargo.toml"),
            r#"[package]
name = "cli"
version = "0.1.0"

[dependencies]
clap = "4"
"#,
        )
        .unwrap();

        let manifests = detect_manifests(dir.path());
        let rust_manifests: Vec<_> = manifests
            .iter()
            .filter(|m| m.language == Language::Rust)
            .collect();

        // ルート Cargo.toml + crates/core + crates/cli の 3 件が見つかるはず
        assert_eq!(rust_manifests.len(), 3);
        assert!(
            rust_manifests
                .iter()
                .any(|m| m.path == dir.path().join("Cargo.toml"))
        );
        assert!(
            rust_manifests
                .iter()
                .any(|m| m.path.ends_with("crates/core/Cargo.toml"))
        );
        assert!(
            rust_manifests
                .iter()
                .any(|m| m.path.ends_with("crates/cli/Cargo.toml"))
        );
    }

    #[test]
    fn test_detect_cargo_workspace_no_duplicate_with_tauri() {
        let dir = create_temp_dir();

        // src-tauri をメンバーとするワークスペースルートを作成する
        fs::write(
            dir.path().join("Cargo.toml"),
            r#"[workspace]
members = ["src-tauri"]
"#,
        )
        .unwrap();

        fs::create_dir(dir.path().join("src-tauri")).unwrap();
        fs::write(
            dir.path().join("src-tauri").join("Cargo.toml"),
            r#"[package]
name = "app"
version = "0.1.0"
"#,
        )
        .unwrap();

        let manifests = detect_manifests(dir.path());
        let rust_manifests: Vec<_> = manifests
            .iter()
            .filter(|m| m.language == Language::Rust)
            .collect();

        // src-tauri は 1 回だけ出現するはず (Tauri として追加、ワークスペースメンバーとの重複なし)
        let tauri_paths: Vec<_> = rust_manifests
            .iter()
            .filter(|m| m.path.ends_with("src-tauri/Cargo.toml"))
            .collect();
        assert_eq!(tauri_paths.len(), 1);
        assert!(tauri_paths[0].is_tauri_rust);
    }

    #[test]
    fn test_detect_cargo_workspace_member_missing_dir() {
        let dir = create_temp_dir();

        // 存在しないメンバーを指定したワークスペースルートを作成する
        fs::write(
            dir.path().join("Cargo.toml"),
            r#"[workspace]
members = ["crates/nonexistent"]
"#,
        )
        .unwrap();

        let manifests = detect_manifests(dir.path());
        let rust_manifests: Vec<_> = manifests
            .iter()
            .filter(|m| m.language == Language::Rust)
            .collect();

        // ルート Cargo.toml のみ、存在しないメンバーは無視される
        assert_eq!(rust_manifests.len(), 1);
    }

    #[test]
    fn test_detect_build_gradle() {
        let dir = create_temp_dir();
        fs::write(dir.path().join("build.gradle"), "").unwrap();

        let manifests = detect_manifests(dir.path());
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].language, Language::Java);
        assert!(manifests[0].path.ends_with("build.gradle"));
    }

    #[test]
    fn test_detect_build_gradle_kts() {
        let dir = create_temp_dir();
        fs::write(dir.path().join("build.gradle.kts"), "").unwrap();

        let manifests = detect_manifests(dir.path());
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].language, Language::Java);
        assert!(manifests[0].path.ends_with("build.gradle.kts"));
    }

    #[test]
    fn test_detect_build_gradle_prefers_groovy_over_kts() {
        let dir = create_temp_dir();
        // Groovy と Kotlin DSL が両方存在する場合、Groovy を優先する
        fs::write(dir.path().join("build.gradle"), "").unwrap();
        fs::write(dir.path().join("build.gradle.kts"), "").unwrap();

        let manifests = detect_manifests(dir.path());
        let java_manifests: Vec<_> = manifests
            .iter()
            .filter(|m| m.language == Language::Java)
            .collect();
        // 1 件だけ検出されるはず (Groovy)
        assert_eq!(java_manifests.len(), 1);
        assert!(java_manifests[0].path.ends_with("build.gradle"));
    }

    #[test]
    fn test_detect_gradle_version_catalog() {
        let dir = create_temp_dir();
        fs::create_dir(dir.path().join("gradle")).unwrap();
        fs::write(
            dir.path().join("gradle").join("libs.versions.toml"),
            "[libraries]\njunit = \"junit:junit:4.13.2\"\n",
        )
        .unwrap();

        let manifests = detect_manifests(dir.path());
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].language, Language::Java);
        assert!(manifests[0].path.ends_with("gradle/libs.versions.toml"));
    }

    #[test]
    fn test_detect_gradle_wrapper_properties() {
        let dir = create_temp_dir();
        fs::create_dir_all(dir.path().join("gradle/wrapper")).unwrap();
        fs::write(
            dir.path().join("gradle/wrapper/gradle-wrapper.properties"),
            "distributionUrl=https\\://services.gradle.org/distributions/gradle-9.7-bin.zip\n",
        )
        .unwrap();
        let manifests = detect_manifests(dir.path());
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].language, Language::Java);
        assert!(manifests[0].path.ends_with("gradle-wrapper.properties"));
    }

    #[test]
    fn test_detect_multiple_gradle_version_catalogs() {
        let dir = create_temp_dir();
        fs::create_dir(dir.path().join("gradle")).unwrap();
        fs::write(dir.path().join("gradle").join("libs.versions.toml"), "").unwrap();
        fs::write(dir.path().join("gradle").join("tools.versions.toml"), "").unwrap();
        fs::write(dir.path().join("gradle").join("not-catalog.toml"), "").unwrap();

        let manifests = detect_manifests(dir.path());
        let java_manifests: Vec<_> = manifests
            .iter()
            .filter(|m| m.language == Language::Java)
            .collect();

        assert_eq!(java_manifests.len(), 2);
        assert!(
            java_manifests
                .iter()
                .any(|m| m.path.ends_with("gradle/libs.versions.toml"))
        );
        assert!(
            java_manifests
                .iter()
                .any(|m| m.path.ends_with("gradle/tools.versions.toml"))
        );
    }

    /// go.mod を持つモジュールディレクトリを作る
    fn create_go_module(base: &Path, name: &str) -> PathBuf {
        let dir = base.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("go.mod"), "module example.com/m\n\ngo 1.22\n").unwrap();
        dir.join("go.mod")
    }

    /// build.gradle を持つサブプロジェクトを作る
    fn create_gradle_project(base: &Path, name: &str, file_name: &str) -> PathBuf {
        let dir = base.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(file_name), "dependencies {}\n").unwrap();
        dir.join(file_name)
    }

    /// 回帰テスト: クォート付きパスに空白があっても取りこぼさない。
    ///
    /// 先に空白で切っていたときは `"./svc a"` が `"./svc` で千切れ、
    /// 先頭のクォートが残ったまま返るためパス解決に失敗していた。
    #[test]
    fn test_go_work_path_token_handles_quoted_paths() {
        assert_eq!(
            go_work_path_token(r#""./svc a""#).as_deref(),
            Some("./svc a")
        );
        assert_eq!(
            go_work_path_token(r#""./svc-a""#).as_deref(),
            Some("./svc-a")
        );
        assert_eq!(go_work_path_token("./svc-a").as_deref(), Some("./svc-a"));
        assert_eq!(go_work_path_token("./svc-a)").as_deref(), Some("./svc-a"));
        assert_eq!(
            go_work_path_token("  ./svc-a  ").as_deref(),
            Some("./svc-a")
        );
        // 閉じクォートが無い壊れた入力は取りこぼす (誤ったパスを作らない)
        assert_eq!(go_work_path_token(r#""./svc-a"#), None);
        assert_eq!(go_work_path_token("").as_deref(), None);
    }

    /// 回帰: ルートに go.mod が無い go.work 構成では、展開しないと Go 依存が
    /// 1 件も更新されない (無言の no-op)
    #[test]
    fn test_detect_go_work_modules() {
        let dir = create_temp_dir();
        let svc_a = create_go_module(dir.path(), "svc-a");
        let svc_b = create_go_module(dir.path(), "svc-b");
        let svc_c = create_go_module(dir.path(), "nested/svc-c");
        fs::write(
            dir.path().join("go.work"),
            concat!(
                "go 1.22\n",
                "\n",
                "use ./svc-a\n",
                "\n",
                "use (\n",
                "\t./svc-b\n",
                "\t\"./nested/svc-c\" // クォート付きも go.work の正しい記法\n",
                ")\n",
            ),
        )
        .unwrap();

        let paths: Vec<_> = detect_manifests(dir.path())
            .into_iter()
            .filter(|m| m.language == Language::Go)
            .map(|m| m.path)
            .collect();
        assert_eq!(paths.len(), 3);
        assert!(paths.contains(&svc_a));
        assert!(paths.contains(&svc_b));
        assert!(paths.contains(&svc_c));
    }

    /// `use .` とルートの go.mod は同じファイルなので重複させない
    #[test]
    fn test_detect_go_work_does_not_duplicate_root_module() {
        let dir = create_temp_dir();
        fs::write(dir.path().join("go.mod"), "module example.com/root\n").unwrap();
        create_go_module(dir.path(), "svc-a");
        fs::write(dir.path().join("go.work"), "use (\n\t.\n\t./svc-a\n)\n").unwrap();

        let paths: Vec<_> = detect_manifests(dir.path())
            .into_iter()
            .filter(|m| m.language == Language::Go)
            .map(|m| m.path)
            .collect();
        assert_eq!(paths.len(), 2);
        assert_eq!(
            paths
                .iter()
                .filter(|p| **p == dir.path().join("go.mod"))
                .count(),
            1
        );
    }

    /// プロジェクト外へ出る `use` は展開しない
    #[test]
    fn test_detect_go_work_rejects_paths_outside_project() {
        let root = create_temp_dir();
        let project = root.path().join("project");
        fs::create_dir(&project).unwrap();
        create_go_module(root.path(), "outside");
        fs::write(project.join("go.work"), "use ../outside\nuse /etc\n").unwrap();

        let manifests = detect_manifests(&project);
        assert!(manifests.iter().all(|m| m.language != Language::Go));
    }

    /// symlink 経由でプロジェクト外へ解決される `use` も拒否する
    #[cfg(unix)]
    #[test]
    fn test_detect_go_work_rejects_symlink_outside_project() {
        use std::os::unix::fs::symlink;

        let root = create_temp_dir();
        let project = root.path().join("project");
        fs::create_dir(&project).unwrap();
        let outside = root.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("go.mod"), "module example.com/outside\n").unwrap();
        symlink(&outside, project.join("linked")).unwrap();
        fs::write(project.join("go.work"), "use ./linked\n").unwrap();

        let manifests = detect_manifests(&project);
        assert!(manifests.iter().all(|m| m.language != Language::Go));
    }

    /// 回帰: 依存宣言の大半はサブプロジェクト側にあるため、settings.gradle の
    /// include を展開しないと「更新なし」と報告してしまう
    #[test]
    fn test_detect_gradle_subprojects_groovy() {
        let dir = create_temp_dir();
        let app = create_gradle_project(dir.path(), "app", "build.gradle");
        let api = create_gradle_project(dir.path(), "core/api", "build.gradle.kts");
        fs::write(
            dir.path().join("settings.gradle"),
            concat!(
                "rootProject.name = 'demo'\n",
                "include ':app', ':core:api'\n",
                "includeBuild '../other-build'\n",
            ),
        )
        .unwrap();

        let paths: Vec<_> = detect_manifests(dir.path())
            .into_iter()
            .filter(|m| m.language == Language::Java)
            .map(|m| m.path)
            .collect();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&app));
        assert!(paths.contains(&api));
    }

    /// Kotlin DSL の `include(":app", ":core")` と複数行の引数も同じ扱い
    #[test]
    fn test_detect_gradle_subprojects_kotlin_dsl() {
        let dir = create_temp_dir();
        let app = create_gradle_project(dir.path(), "app", "build.gradle.kts");
        let core = create_gradle_project(dir.path(), "core", "build.gradle.kts");
        fs::write(
            dir.path().join("settings.gradle.kts"),
            concat!(
                "rootProject.name = \"demo\"\n",
                "include(\n",
                "    \":app\",\n",
                "    \":core\",\n",
                ")\n",
            ),
        )
        .unwrap();

        let paths: Vec<_> = detect_manifests(dir.path())
            .into_iter()
            .filter(|m| m.language == Language::Java)
            .map(|m| m.path)
            .collect();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&app));
        assert!(paths.contains(&core));
    }

    /// Issue #96: プロジェクトパスの先頭の `:` は省略できる (`gradle init` が生成する形)。
    /// 以前は `:` を必須にしていて、`include('app')` のサブプロジェクトを検出しなかった。
    #[test]
    fn test_detect_gradle_subprojects_without_leading_colon() {
        let dir = create_temp_dir();
        let app = create_gradle_project(dir.path(), "app", "build.gradle");
        let api = create_gradle_project(dir.path(), "core/api", "build.gradle.kts");
        let lib = create_gradle_project(dir.path(), "lib", "build.gradle");
        create_gradle_project(dir.path(), "nested/dir", "build.gradle");
        fs::write(
            dir.path().join("settings.gradle"),
            concat!(
                "rootProject.name = 'demo'\n",
                "include('app')\n",
                "include \"core:api\", ':lib'\n",
                // Gradle のプロジェクト名に使えない `/` を含むパスと `..` は展開しない
                "include 'nested/dir', '..'\n",
            ),
        )
        .unwrap();

        let paths: Vec<_> = detect_manifests(dir.path())
            .into_iter()
            .filter(|m| m.language == Language::Java)
            .map(|m| m.path)
            .collect();
        assert_eq!(paths.len(), 3, "{paths:?}");
        assert!(paths.contains(&app));
        assert!(paths.contains(&api));
        assert!(paths.contains(&lib));
    }

    /// コメントアウトされた include と、プロジェクト外へ出るパスは展開しない
    #[test]
    fn test_detect_gradle_subprojects_ignores_comments_and_outside_paths() {
        let dir = create_temp_dir();
        create_gradle_project(dir.path(), "app", "build.gradle");
        create_gradle_project(dir.path(), "ghost", "build.gradle");
        fs::write(
            dir.path().join("settings.gradle"),
            concat!(
                "// include ':ghost'\n",
                "/*\n",
                "include ':ghost'\n",
                "*/\n",
                "include ':app'\n",
                "include ':..'\n",
                "myInclude ':ghost'\n",
            ),
        )
        .unwrap();

        let paths: Vec<_> = detect_manifests(dir.path())
            .into_iter()
            .filter(|m| m.language == Language::Java)
            .map(|m| m.path)
            .collect();
        assert_eq!(paths, vec![dir.path().join("app").join("build.gradle")]);
    }

    /// buildSrc は settings.gradle に書かなくても Gradle が組み込むビルド
    #[test]
    fn test_detect_gradle_buildsrc() {
        let dir = create_temp_dir();
        let build_src = create_gradle_project(dir.path(), "buildSrc", "build.gradle.kts");
        fs::write(
            dir.path().join("settings.gradle"),
            "rootProject.name = 'x'\n",
        )
        .unwrap();

        let paths: Vec<_> = detect_manifests(dir.path())
            .into_iter()
            .filter(|m| m.language == Language::Java)
            .map(|m| m.path)
            .collect();
        assert_eq!(paths, vec![build_src]);
    }

    /// 同じサブプロジェクトが複数回 include されても重複しない
    /// (settings.gradle と settings.gradle.kts が両方ある場合も同様)
    #[test]
    fn test_detect_gradle_subprojects_are_deduplicated() {
        let dir = create_temp_dir();
        let app = create_gradle_project(dir.path(), "app", "build.gradle");
        fs::write(
            dir.path().join("settings.gradle"),
            "include ':app'\ninclude ':app'\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("settings.gradle.kts"),
            "include(\":app\")\n",
        )
        .unwrap();

        let paths: Vec<_> = detect_manifests(dir.path())
            .into_iter()
            .filter(|m| m.language == Language::Java)
            .map(|m| m.path)
            .collect();
        assert_eq!(paths, vec![app]);
    }

    /// ルートの build.gradle は従来どおり 1 件だけ登録される
    /// (include されたサブプロジェクト検出と二重にならない)
    #[test]
    fn test_detect_gradle_root_build_file_is_not_duplicated() {
        let dir = create_temp_dir();
        fs::write(dir.path().join("build.gradle"), "dependencies {}\n").unwrap();
        create_gradle_project(dir.path(), "app", "build.gradle");
        fs::write(dir.path().join("settings.gradle"), "include ':app'\n").unwrap();

        let paths: Vec<_> = detect_manifests(dir.path())
            .into_iter()
            .filter(|m| m.language == Language::Java)
            .map(|m| m.path)
            .collect();
        assert_eq!(paths.len(), 2);
        assert_eq!(
            paths
                .iter()
                .filter(|p| **p == dir.path().join("build.gradle"))
                .count(),
            1
        );
    }

    /// 文字列リテラル内の `//` はコメントではない (URL を含む settings.gradle)
    #[test]
    fn test_strip_gradle_comments_keeps_string_literals() {
        let stripped =
            strip_gradle_comments("maven { url 'https://example.com/repo' } // 末尾コメント\n");
        assert!(stripped.contains("https://example.com/repo"));
        assert!(!stripped.contains("末尾コメント"));
    }
}
