//! マニフェストファイルの書き戻し処理。
//!
//! 提供内容:
//! - マニフェストへバージョン更新を適用する `ManifestWriter`
//! - ファイルを書き換えない dry-run モード
//! - 更新時の書式保持
//! - 失敗時も継続できるエラーハンドリング

use crate::domain::{
    ChangeLevel, Dependency, GitReference, Language, ManifestUpdateResult, UpdateResult,
};
use crate::error::ManifestError;
use crate::file_snapshot::{FileGuard, FileState, save_recovery_copy, write_checked};
use crate::manifest::{ManifestInfo, ManifestParser};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

mod package_manager;
use package_manager::SyncContext;
pub(crate) use package_manager::{
    PackageManagerPins, PackageManagerSync, capture_package_manager_pins, mise_package_manager,
    mise_pin_target,
};

/// マニフェストの書き込み成功時、install 開始前の正確なファイル状態。
#[derive(Debug, Clone)]
pub struct ManifestJournal {
    pub target: std::path::PathBuf,
    pub before: Vec<u8>,
    pub written: Vec<u8>,
    pub permissions: fs::Permissions,
    pub(crate) guard: FileGuard,
}

impl ManifestJournal {
    fn restore(self) -> Result<(), String> {
        let expected = FileState {
            bytes: Some(self.written),
            permissions: Some(self.permissions.clone()),
        };
        if let Err(error) = write_checked(
            &self.guard,
            &expected,
            &self.before,
            Some(&self.permissions),
        ) {
            let before = FileState {
                bytes: Some(self.before),
                permissions: Some(self.permissions),
            };
            let recovery = match save_recovery_copy(&before) {
                Ok(copy) => format!("original saved to {}", crate::user_path::display(&copy)),
                Err(error) => error,
            };
            let path = crate::user_path::display(&self.guard.alias);
            return Err(format!("Could not restore {path}: {error} ({recovery})"));
        }
        Ok(())
    }
}

/// マニフェストへの更新を書き戻すライター
pub struct ManifestWriter {
    /// dry-run モードで動作するかどうか
    dry_run: bool,
}

/// マニフェスト 1 件への適用結果
#[derive(Debug)]
pub struct WriteResult {
    /// 対象マニフェストのパス
    pub path: std::path::PathBuf,
    /// 実際に反映された更新数 (書き換えても内容が同じだった更新と、
    /// マニフェストを書き換えない git の更新は数えない)
    pub updates_applied: usize,
    /// 書き込めなかった更新 (`ManifestUpdateResult::results` 上の位置の順)
    pub failed_updates: Vec<WriteFailure>,
    /// 実ファイルが変更されたかどうか
    pub file_modified: bool,
    /// 更新中に発生したエラー
    pub errors: Vec<String>,
    pub journal: Option<ManifestJournal>,
    pub(crate) package_manager_syncs: Vec<PackageManagerSync>,
    pub(crate) package_manager_warnings: Vec<(std::path::PathBuf, String)>,
}

/// 書き込めなかった更新 1 件
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteFailure {
    /// `ManifestUpdateResult::results` 上の位置
    pub index: usize,
    /// 書き込めなかった理由
    pub reason: String,
}

impl WriteResult {
    /// 新しい `WriteResult` を作る
    fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            path: path.into(),
            updates_applied: 0,
            failed_updates: Vec::new(),
            file_modified: false,
            errors: Vec::new(),
            journal: None,
            package_manager_syncs: Vec::new(),
            package_manager_warnings: Vec::new(),
        }
    }

    /// 実際に反映された更新があるかどうか
    pub fn has_updates(&self) -> bool {
        self.updates_applied > 0
    }

    /// 書き込めなかった更新の数
    pub fn updates_failed(&self) -> usize {
        self.failed_updates.len()
    }

    /// エラーがあるかどうか
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    /// `index` の更新を書き込めなかったものとして記録する
    fn record_failure(&mut self, index: usize, reason: impl Into<String>) {
        self.failed_updates.push(WriteFailure {
            index,
            reason: reason.into(),
        });
    }

    /// マニフェスト全体の失敗 (読み込み・解析・保存の失敗) を記録する。
    ///
    /// マニフェストを書き換える更新はどれも反映されていないので、まだ個別の理由が
    /// 記録されていない更新を `reason` で書き込めなかったものにする。個別の理由
    /// (曖昧として拒否した、など) がある更新は、その理由を残す
    fn record_manifest_failure(&mut self, manifest_result: &ManifestUpdateResult, reason: String) {
        for (index, update) in manifest_result.results.iter().enumerate() {
            if let UpdateResult::Update { dependency, .. } = update
                && rewrites_manifest(dependency)
                && !self
                    .failed_updates
                    .iter()
                    .any(|failure| failure.index == index)
            {
                self.record_failure(index, reason.clone());
            }
        }
        self.failed_updates.sort_by_key(|failure| failure.index);
        self.updates_applied = 0;
        self.file_modified = false;
        self.errors.push(reason);
    }
}

/// 更新がマニフェストを書き換えるかどうかを返す。
///
/// git 依存の branch / rev / 既定ブランチはマニフェストを書き換えない
/// (Cargo.lock 側で commit hash が更新されるのを待つ)
fn rewrites_manifest(dependency: &Dependency) -> bool {
    match &dependency.git_source {
        Some(git) => matches!(git.reference, GitReference::Tag(_)),
        None => true,
    }
}

/// パーサが書き換え先を区別できない依存名を集める。同名の別宣言が
/// 更新対象外でも、名前だけで書き戻すと一緒に変更してしまう。
fn duplicate_names(dependencies: &[Dependency]) -> HashSet<&str> {
    let mut seen = HashSet::new();
    dependencies
        .iter()
        .map(Dependency::manifest_name)
        .filter(|name| !seen.insert(*name))
        .collect()
}

/// 共有変数は原則として更新しない。Gradle の version catalog では、
/// 参照するすべての alias が同じ更新先を選んだときだけ許可する。
fn ambiguous_variables<'a>(
    dependencies: &'a [Dependency],
    manifest: &ManifestUpdateResult,
    ambiguous_declarations: &HashSet<&str>,
) -> HashSet<&'a str> {
    let mut counts = HashMap::new();
    for variable in dependencies
        .iter()
        .filter_map(|dep| dep.variable_name.as_deref())
    {
        *counts.entry(variable).or_insert(0usize) += 1;
    }
    counts.retain(|_, count| *count > 1);
    if counts.is_empty()
        || !manifest
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".versions.toml"))
    {
        return counts.into_keys().collect();
    }

    // 変数ごとに全更新を探し直さず、共有する変数の更新先だけを一度に集める。
    let mut targets = HashMap::<&str, Vec<&str>>::new();
    for result in &manifest.results {
        if let UpdateResult::Update {
            dependency,
            new_version,
            ..
        } = result
            && let Some(variable) = dependency.variable_name.as_deref()
            && counts.contains_key(variable)
            // 重複で拒否する依存は参照数に残し、更新先への同意には数えない。
            && !ambiguous_declarations.contains(dependency.manifest_name())
        {
            targets.entry(variable).or_default().push(new_version);
        }
    }

    counts
        .into_iter()
        .filter_map(|(name, count)| {
            let agreed = targets.get(name).is_some_and(|versions| {
                versions.len() == count && versions.windows(2).all(|pair| pair[0] == pair[1])
            });
            (!agreed).then_some(name)
        })
        .collect()
}

/// 依存ごとの結果は入力順に残し、本文は原文での出現順に一度だけ組み立てる。
struct Batch {
    content: String,
    results: std::vec::IntoIter<Result<bool, ManifestError>>,
}

fn plan_batch(
    parser: &dyn ManifestParser,
    body: &str,
    manifest: &ManifestUpdateResult,
    ambiguous: impl Fn(&Dependency) -> bool,
) -> Option<Batch> {
    if manifest.results.len() < 2
        || !matches!(
            manifest.language,
            Language::Node | Language::Php | Language::Python
        )
    {
        return None;
    }
    let mut updates = Vec::new();
    for item in &manifest.results {
        if let UpdateResult::Update {
            dependency,
            new_version,
            ..
        } = item
        {
            if dependency.git_source.is_some() || dependency.variable_name.is_some() {
                return None;
            }
            if !ambiguous(dependency) {
                updates.push((dependency.manifest_name(), new_version.as_str()));
            }
        }
    }
    if updates.len() < 2 {
        return None;
    }
    let plans = parser.version_edits(body, &updates)?;
    if plans.len() != updates.len() {
        return None;
    }
    let mut results = Vec::with_capacity(plans.len());
    let mut edits = Vec::new();
    for plan in plans {
        results.push(plan.map(|changes| {
            let changed = changes
                .iter()
                .any(|(span, value)| body.get(span.clone()) != Some(value.as_str()));
            edits.extend(changes);
            changed
        }));
    }
    edits.sort_unstable_by_key(|(span, _)| span.start);
    let mut content = String::with_capacity(body.len());
    let mut cursor = 0;
    for (span, replacement) in edits {
        // 同じ箇所を何度も更新する場合も、従来どおり直前の結果を次の入力にする。
        content.push_str(body.get(cursor..span.start)?);
        content.push_str(&replacement);
        cursor = span.end;
    }
    content.push_str(body.get(cursor..)?);
    Some(Batch {
        content,
        results: results.into_iter(),
    })
}

impl ManifestWriter {
    /// 新しい `ManifestWriter` を作る
    pub fn new(dry_run: bool) -> Self {
        Self { dry_run }
    }

    /// dry-run 用の `ManifestWriter` を作る
    pub fn dry_run() -> Self {
        Self { dry_run: true }
    }

    /// dry-run モードかどうか
    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    /// `ManifestUpdateResult` の更新をファイルへ適用する。
    ///
    /// 書き込めなかった更新は `WriteResult::failed_updates` に記録する。保存 (I/O) に失敗した
    /// ときも `Ok` を返し、書き換えた更新をすべて書き込めなかったものとして記録する。
    /// `Err` を返すのは、マニフェストを読み込めず、どの更新も試せなかったときだけ
    pub fn apply_updates(
        &self,
        manifest_result: &ManifestUpdateResult,
        parser: &dyn ManifestParser,
    ) -> Result<WriteResult, ManifestError> {
        self.apply_updates_inner(manifest_result, parser, None)
    }

    fn apply_updates_inner(
        &self,
        manifest_result: &ManifestUpdateResult,
        parser: &dyn ManifestParser,
        sync: Option<&SyncContext<'_>>,
    ) -> Result<WriteResult, ManifestError> {
        let path = &manifest_result.path;
        let mut result = WriteResult::new(path);

        // 現在のファイル内容を読む
        let guard = FileGuard::capture(path).map_err(|e| ManifestError::ReadError {
            path: path.clone(),
            source: e,
        })?;
        let before = guard.read().map_err(|e| ManifestError::ReadError {
            path: path.clone(),
            source: e,
        })?;
        let content =
            String::from_utf8(
                before
                    .bytes
                    .clone()
                    .ok_or_else(|| ManifestError::ReadError {
                        path: path.clone(),
                        source: std::io::Error::from(std::io::ErrorKind::NotFound),
                    })?,
            )
            .map_err(|error| ManifestError::ReadError {
                path: path.clone(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidData, error),
            })?;

        // BOM は構文ではないので、BOM を除いた本文を parse して書き換え、書き戻すときに
        // 付け直す (#103)
        let (bom, body) = super::split_utf8_bom(&content);

        let parsed_dependencies = parser.parse(body)?;
        let ambiguous_declarations = duplicate_names(&parsed_dependencies);
        let ambiguous_variables = ambiguous_variables(
            &parsed_dependencies,
            manifest_result,
            &ambiguous_declarations,
        );

        let ambiguous = |dependency: &Dependency| {
            ambiguous_declarations.contains(dependency.manifest_name())
                || dependency
                    .variable_name
                    .as_deref()
                    .is_some_and(|name| ambiguous_variables.contains(name))
        };
        let (mut current_content, mut batch) =
            match plan_batch(parser, body, manifest_result, ambiguous) {
                Some(batch) => (batch.content, Some(batch.results)),
                None => (body.to_string(), None),
            };
        // 曖昧として拒否した依存キー。版や取得元の食い違う宣言が別々の更新になっても、
        // 同じ依存のエラーは 1 行だけ出す
        let mut refused_ambiguous: HashSet<&str> = HashSet::new();
        let mut applied = Vec::new();

        for (index, update) in manifest_result.results.iter().enumerate() {
            if let UpdateResult::Update {
                dependency,
                new_version,
                ..
            } = update
            {
                // マニフェストを書き換えない更新 (git 依存の branch/default/rev) は、
                // 同名の宣言が他にあっても巻き添えは起きないので、曖昧判定を当てない
                if !rewrites_manifest(dependency) {
                    continue;
                }

                if ambiguous(dependency) {
                    let reason = format!(
                        "Refusing to update ambiguous dependency '{}' because it has multiple declarations or a shared version target",
                        dependency.manifest_name()
                    );
                    if refused_ambiguous.insert(dependency.manifest_name()) {
                        result.errors.push(reason.clone());
                    }
                    result.record_failure(index, reason);
                    continue;
                }

                // git 依存の tag はマニフェストの tag 文字列を書き換える
                if dependency.git_source.is_some() {
                    match parser.update_git_tag(
                        &current_content,
                        dependency.manifest_name(),
                        new_version,
                    ) {
                        Ok(updated_content) => {
                            if updated_content != current_content {
                                current_content = updated_content;
                                result.updates_applied += 1;
                            }
                        }
                        Err(e) => {
                            let reason =
                                format!("Failed to update git tag for {}: {}", dependency.name, e);
                            result.errors.push(reason.clone());
                            result.record_failure(index, reason);
                        }
                    }
                    continue;
                }

                let outcome = match &mut batch {
                    Some(results) => results.next().expect("一括編集の結果は更新ごとに 1 件"),
                    None => parser
                        .update_version(&current_content, dependency.manifest_name(), new_version)
                        .map(|updated| {
                            let changed = updated != current_content;
                            current_content = updated;
                            changed
                        }),
                };
                match outcome {
                    Ok(true) => {
                        result.updates_applied += 1;
                        if sync.is_some() {
                            applied.push(index);
                        }
                    }
                    Ok(false) => {}
                    Err(e) => {
                        let reason = format!("Failed to update {}: {}", dependency.name, e);
                        result.errors.push(reason.clone());
                        result.record_failure(index, reason);
                    }
                }
            }
        }

        let mut companions = Vec::new();
        if let Some(sync) = sync
            && let Some(source) = sync.project_for(path)
        {
            for project in sync.pins.projects_for(path, source) {
                match sync.prepare(
                    source,
                    project,
                    manifest_result,
                    &applied,
                    &parsed_dependencies,
                ) {
                    Ok(Some(companion)) => {
                        if sync.blocked.contains(&companion.report.path) {
                            result.record_manifest_failure(
                                manifest_result,
                                "The synchronized Node scope did not pass preflight".into(),
                            );
                            return Ok(result);
                        }
                        companions.push(companion);
                    }
                    Ok(None) => {}
                    Err(reason) => result
                        .package_manager_warnings
                        .push((project.join("package.json"), reason)),
                }
            }
        }
        // 同期だけなら mise 設定を上書きせず、読み取った固定版が今も有効か確認する。
        if result.updates_applied == 0
            && !self.dry_run
            && !companions.is_empty()
            && !guard.read().is_ok_and(|current| current.matches(&before))
        {
            result
                .errors
                .push("mise config changed before synchronizing packageManager".into());
            return Ok(result);
        }
        // dry-run でなく、実際に変更がある場合のみ書き戻す
        if result.updates_applied > 0 && !self.dry_run {
            let written = if bom.is_empty() {
                current_content
            } else {
                format!("{bom}{current_content}")
            };
            if let Err(source) = write_checked(
                &guard,
                &before,
                written.as_bytes(),
                before.permissions.as_ref(),
            ) {
                let error = ManifestError::WriteError {
                    path: path.clone(),
                    source,
                };
                result.record_manifest_failure(
                    manifest_result,
                    format!("Failed to process manifest: {}", error),
                );
                return Ok(result);
            }
            result.file_modified = true;
            result.journal = Some(ManifestJournal {
                target: guard.target.clone(),
                before: content.into_bytes(),
                written: written.into_bytes(),
                permissions: before.permissions.unwrap(),
                guard,
            });
        }
        // mise を先に書き、競合したら子には触れない。途中で失敗したら書いた順の逆に戻す。
        for mut companion in companions {
            if !self.dry_run
                && let Err(error) = companion.commit()
            {
                let package = crate::user_path::display(&companion.report.path);
                result.record_manifest_failure(
                    manifest_result,
                    format!("Cannot write {package}: {error}"),
                );
                let journals = result
                    .package_manager_syncs
                    .drain(..)
                    .rev()
                    .filter_map(|sync| sync.journal)
                    .chain(result.journal.take());
                for journal in journals {
                    if let Err(reason) = journal.restore() {
                        result.errors.push(reason);
                    }
                }
                return Ok(result);
            }
            result.package_manager_syncs.push(companion.report);
        }

        Ok(result)
    }

    /// 複数のマニフェストへ更新を適用する
    pub fn apply_all_updates(
        &self,
        manifests: &[ManifestUpdateResult],
        get_parser: impl Fn(&Path, Language) -> Box<dyn ManifestParser>,
    ) -> Vec<WriteResult> {
        self.apply_scoped_updates(
            manifests,
            get_parser,
            &BTreeSet::new(),
            &[],
            &PackageManagerPins::default(),
            None,
        )
    }

    pub(crate) fn apply_scoped_updates(
        &self,
        manifests: &[ManifestUpdateResult],
        get_parser: impl Fn(&Path, Language) -> Box<dyn ManifestParser>,
        blocked: &BTreeSet<std::path::PathBuf>,
        detected: &[ManifestInfo],
        pins: &PackageManagerPins,
        max_change: Option<ChangeLevel>,
    ) -> Vec<WriteResult> {
        let sync = SyncContext {
            blocked,
            detected,
            pins,
            max_change,
        };
        manifests
            .iter()
            .filter(|manifest| {
                !blocked.contains(&manifest.path)
                    && (manifest.has_judged_updates()
                        || (manifest.language == Language::Mise
                            && sync.project_for(&manifest.path).is_some_and(|project| {
                                pins.projects_for(&manifest.path, project)
                                    .any(|dir| pins.initial.contains_key(dir))
                            })
                            && manifest
                                .results
                                .iter()
                                .any(|item| mise_pin_target(item).is_some())))
            })
            .map(|manifest| {
                let parser = get_parser(&manifest.path, manifest.language);
                let sync = (manifest.language == Language::Mise).then_some(&sync);
                self.apply_updates_inner(manifest, parser.as_ref(), sync)
                    .unwrap_or_else(|e| {
                        // 読み込み・解析に失敗したので、どの更新も試せていない
                        let mut result = WriteResult::new(&manifest.path);
                        result.record_manifest_failure(
                            manifest,
                            format!("Failed to process manifest: {}", e),
                        );
                        result
                    })
            })
            .collect()
    }
}

/// マニフェストの内容を安全に読み込む
pub fn read_manifest(path: &Path) -> Result<String, ManifestError> {
    fs::read_to_string(path).map_err(|e| ManifestError::ReadError {
        path: path.to_path_buf(),
        source: e,
    })
}

/// マニフェストへ内容を書き込む
pub fn write_manifest(path: &Path, content: &str) -> Result<(), ManifestError> {
    write_atomically(path, content).map_err(|e| ManifestError::WriteError {
        path: path.to_path_buf(),
        source: e,
    })
}

/// 一時ファイル + rename によるアトミック書き込み。
///
/// `fs::write` の truncate→write は途中失敗 (ディスクフル・電源断など) で
/// マニフェストを部分内容のまま破壊しうるため、同一ディレクトリの一時ファイルへ
/// 書き切ってから rename で置き換える。既存ファイルのパーミッションは引き継ぐ。
fn write_atomically(path: &Path, content: &str) -> std::io::Result<()> {
    let guard = FileGuard::capture(path)?;
    let before = guard.read()?;
    write_checked(
        &guard,
        &before,
        content.as_bytes(),
        before.permissions.as_ref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Dependency, GitSource, VersionSpec, VersionSpecKind};
    use crate::manifest::ManifestParser;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn child_write_conflict_restores_prior_pins_and_mise() {
        use crate::manifest::{detect_manifests, parser_for};
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let child = root.join("app");
        fs::create_dir(&child).unwrap();
        let path = root.join("mise.toml");
        let config = "[tools]\nbun = '1.4.3'\n";
        let package = r#"{"packageManager":"bun@1.4.3"}"#;
        fs::write(&path, config).unwrap();
        for project in [root, &child] {
            fs::write(project.join("package.json"), package).unwrap();
        }
        let mut pins = capture_package_manager_pins([root, &child].into_iter());
        // 同じ子を二度準備し、二度目には準備時の内容と異なる競合を再現する。
        pins.inherited
            .insert(path.clone(), vec![child.clone(), child.clone()]);
        let dep = parser_for(&path, Language::Mise)
            .parse(config)
            .unwrap()
            .remove(0);
        let mut manifest = ManifestUpdateResult::new(&path, Language::Mise);
        manifest.add_result(UpdateResult::update(dep, "1.4.5"));
        let writes = ManifestWriter::new(false).apply_scoped_updates(
            &[manifest],
            parser_for,
            &BTreeSet::new(),
            &detect_manifests(root),
            &pins,
            None,
        );
        assert_eq!(writes[0].updates_failed(), 1);
        assert!(writes[0].errors[0].contains("Cannot write"));
        assert!(writes[0].journal.is_none());
        assert!(writes[0].package_manager_syncs.is_empty());
        assert_eq!(fs::read_to_string(path).unwrap(), config);
        for project in [root, &child] {
            assert_eq!(
                fs::read_to_string(project.join("package.json")).unwrap(),
                package
            );
        }
    }

    #[test]
    fn test_write_manifest_is_atomic_and_cleans_tmp() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("package.json");
        fs::write(&path, "old").unwrap();

        write_manifest(&path, "new content").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new content");

        // 一時ファイルが残っていないこと
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("depup-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "一時ファイルが残留: {:?}", leftovers);
    }

    #[cfg(unix)]
    #[test]
    fn test_write_manifest_preserves_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("Cargo.toml");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        write_manifest(&path, "new").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "既存ファイルのパーミッションを引き継ぐべき");
    }

    #[cfg(unix)]
    #[test]
    fn test_write_manifest_through_symlink_updates_target() {
        // マニフェストが symlink の場合、rename でリンクを通常ファイルに化けさせず、
        // リンク先の実体を更新して symlink 構造を維持すること (アトミック化前の
        // `fs::write` 挙動との互換)。モノレポで共有マニフェストを symlink 参照する構成を想定。
        let dir = TempDir::new().unwrap();
        let real_dir = dir.path().join("shared");
        fs::create_dir(&real_dir).unwrap();
        let target = real_dir.join("package.json");
        fs::write(&target, "old").unwrap();

        let link = dir.path().join("package.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        write_manifest(&link, "new content").unwrap();

        // symlink はそのまま symlink として残る
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlink が通常ファイルに置き換わってはならない"
        );
        // リンク先の実体が更新されている
        assert_eq!(fs::read_to_string(&target).unwrap(), "new content");
        // symlink 経由でも新内容が読める
        assert_eq!(fs::read_to_string(&link).unwrap(), "new content");

        // 一時ファイルが実体側ディレクトリに残っていないこと
        let leftovers: Vec<_> = fs::read_dir(&real_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("depup-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "一時ファイルが残留: {:?}", leftovers);
    }

    struct NoOpParser;

    impl ManifestParser for NoOpParser {
        fn parse(&self, _content: &str) -> Result<Vec<Dependency>, ManifestError> {
            Ok(Vec::new())
        }

        fn language(&self) -> Language {
            Language::Node
        }

        fn update_version(
            &self,
            content: &str,
            _package: &str,
            _new_version: &str,
        ) -> Result<String, ManifestError> {
            Ok(content.to_string())
        }
    }

    fn sample_dependency(name: &str, version: &str, language: Language) -> Dependency {
        let spec = VersionSpec::new(VersionSpecKind::Caret, format!("^{}", version), version)
            .with_prefix("^");
        Dependency::new(name, spec, false, language)
    }

    fn create_temp_package_json(dir: &TempDir, content: &str) -> std::path::PathBuf {
        let path = dir.path().join("package.json");
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
        path
    }

    fn create_temp_cargo_toml(dir: &TempDir, content: &str) -> std::path::PathBuf {
        let path = dir.path().join("Cargo.toml");
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
        path
    }

    /// 一括対応パーサの単件書き換えだけを使い、従来どおり順に反映する。
    struct Sequential<'a>(&'a dyn ManifestParser);

    impl ManifestParser for Sequential<'_> {
        fn parse(&self, content: &str) -> Result<Vec<Dependency>, ManifestError> {
            self.0.parse(content)
        }

        fn language(&self) -> Language {
            self.0.language()
        }

        fn update_version(
            &self,
            content: &str,
            package: &str,
            new: &str,
        ) -> Result<String, ManifestError> {
            self.0.update_version(content, package, new)
        }
    }

    #[test]
    fn batch_matches_sequential_bytes_and_partial_failures() {
        use crate::manifest::{ComposerJsonParser, PackageJsonParser, PyprojectTomlParser};
        let cases: &[(&dyn ManifestParser, &str, &str, [&str; 5])] = &[
            (
                &PackageJsonParser,
                "package.json",
                r#"{
  "dependencies": {"first":"^1.0.0","dup":"^1.0.0","same":"^2.0.0"},
  "devDependencies": {"dup":"^1.1.0"},
  "workspaces":{"catalogs":{"web":{"la\u0073t":"npm:@scope/real@~1.0.0"}}},
  "overrides":{"first":"^0.1.0"}
}"#,
                ["last", "absent", "dup", "same", "first"],
            ),
            (
                &ComposerJsonParser,
                "composer.json",
                r#"{
  "require":{"v/first":"^1.0.0@dev","v/dup":"^1.0.0","v/same":"^2.0.0"},
  "require-dev":{"v/dup":"~1.0.0","v\u002flast":"~1.0.0"},
  "extra":{"v/first":"^0.1.0"}
}"#,
                ["v/last", "v/absent", "v/dup", "v/same", "v/first"],
            ),
            (
                &PyprojectTomlParser,
                "pyproject.toml",
                r#"[project]
dependencies = [
 "First_Pkg[extra]>=1.0.0; python_version >= '3.10'", # 保つ
 'dup>=1.0.0', 'same>=2.0.0',
]
[dependency-groups]
dev = ["first.pkg[extra]>=1.0.0; python_version >= '3.10'", 'dup>=1.1.0']
[tool.poetry.dependencies]
last = {version = "^1.0.0", optional = true} # コメント
"#,
                ["last", "absent", "dup", "same", "First_Pkg"],
            ),
        ];
        let dir = TempDir::new().unwrap();
        for &(parser, file, body, names) in cases {
            let path = dir.path().join(file);
            let original = format!("\u{feff}{}", body.replace('\n', "\r\n"));
            let mut manifest = ManifestUpdateResult::new(&path, parser.language());
            for name in names {
                manifest.add_result(UpdateResult::update(
                    sample_dependency(name, "1.0.0", parser.language()),
                    "2.0.0",
                ));
            }
            assert!(
                parser
                    .version_edits(body, &[(names[0], "2.0.0"), (names[4], "2.0.0")])
                    .is_some()
            );
            for dry_run in [true, false] {
                let run = |parser: &dyn ManifestParser| {
                    fs::write(&path, &original).unwrap();
                    let result = ManifestWriter::new(dry_run)
                        .apply_updates(&manifest, parser)
                        .unwrap();
                    (result, fs::read_to_string(&path).unwrap())
                };
                let (reference, expected) = run(&Sequential(parser));
                let (result, actual) = run(parser);
                assert_eq!(actual, expected, "{file}");
                assert_eq!(result.failed_updates, reference.failed_updates, "{file}");
                assert_eq!(result.errors, reference.errors, "{file}");
                assert_eq!(result.updates_applied, 2, "{file}");
                assert_eq!(result.updates_applied, reference.updates_applied);
                assert_eq!(
                    result
                        .failed_updates
                        .iter()
                        .map(|f| f.index)
                        .collect::<Vec<_>>(),
                    [1, 2]
                );
                assert_eq!(result.file_modified, !dry_run);
                if dry_run {
                    assert_eq!(actual, original);
                } else {
                    assert_eq!(result.journal.unwrap().written, actual.as_bytes());
                    assert!(actual.starts_with('\u{feff}'));
                    assert!(actual.contains("\r\n"));
                }
            }
        }
    }

    #[test]
    fn python_batch_respects_scope_and_falls_back_for_repeated_names() {
        use crate::manifest::PyprojectTomlParser;
        let parser = PyprojectTomlParser::for_group("dependency-groups.dev".parse().unwrap());
        let body = "[project]\ndependencies=['one>=1','two>=1']\n[dependency-groups]\ndev=['one>=1','two>=1']\n";
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("pyproject.toml");
        fs::write(&path, body).unwrap();
        let mut manifest = ManifestUpdateResult::new(&path, Language::Python);
        for name in ["one", "two"] {
            manifest.add_result(UpdateResult::update(
                sample_dependency(name, "1", Language::Python),
                "2.0.0",
            ));
        }
        let result = ManifestWriter::new(false)
            .apply_updates(&manifest, &parser)
            .unwrap();
        assert_eq!(result.updates_applied, 2);
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            body.replace("dev=['one>=1','two>=1']", "dev=['one>=2.0.0','two>=2.0.0']")
        );
        assert!(
            parser
                .version_edits(body, &[("one", "2"), ("ONE", "3")])
                .is_none()
        );
    }

    #[test]
    fn test_manifest_writer_new() {
        let writer = ManifestWriter::new(false);
        assert!(!writer.is_dry_run());

        let writer = ManifestWriter::new(true);
        assert!(writer.is_dry_run());
    }

    #[test]
    fn test_manifest_writer_dry_run_constructor() {
        let writer = ManifestWriter::dry_run();
        assert!(writer.is_dry_run());
    }

    #[test]
    fn test_write_result_new() {
        let result = WriteResult::new("/path/to/file");
        assert_eq!(result.path, std::path::PathBuf::from("/path/to/file"));
        assert_eq!(result.updates_applied, 0);
        assert_eq!(result.updates_failed(), 0);
        assert!(!result.file_modified);
        assert!(result.errors.is_empty());
    }

    #[test]
    fn test_write_result_has_updates() {
        let mut result = WriteResult::new("/path/to/file");
        assert!(!result.has_updates());

        result.updates_applied = 1;
        assert!(result.has_updates());
    }

    #[test]
    fn test_write_result_has_errors() {
        let mut result = WriteResult::new("/path/to/file");
        assert!(!result.has_errors());

        result.errors.push("error".to_string());
        assert!(result.has_errors());
    }

    #[test]
    fn test_apply_updates_dry_run() {
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"{
  "dependencies": {
    "lodash": "^4.17.21"
  }
}"#;
        let path = create_temp_package_json(&temp_dir, original_content);

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Node);
        let dep = sample_dependency("lodash", "4.17.21", Language::Node);
        manifest_result.add_result(UpdateResult::update(dep, "4.18.0"));

        let writer = ManifestWriter::dry_run();
        let parser = crate::manifest::PackageJsonParser;
        let result = writer.apply_updates(&manifest_result, &parser).unwrap();

        assert_eq!(result.updates_applied, 1);
        assert!(!result.file_modified); // dry-run では書き換えない
        assert!(result.journal.is_none());

        // ファイル内容は変わらない
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("4.17.21"));
        assert!(!content.contains("4.18.0"));
    }

    #[test]
    fn test_apply_updates_actual_write() {
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"{
  "dependencies": {
    "lodash": "^4.17.21"
  }
}"#;
        let path = create_temp_package_json(&temp_dir, original_content);

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Node);
        let dep = sample_dependency("lodash", "4.17.21", Language::Node);
        manifest_result.add_result(UpdateResult::update(dep, "4.18.0"));

        let writer = ManifestWriter::new(false);
        let parser = crate::manifest::PackageJsonParser;
        let result = writer.apply_updates(&manifest_result, &parser).unwrap();

        assert_eq!(result.updates_applied, 1);
        assert!(result.file_modified);

        // ファイル内容が更新されることを確認する
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("^4.18.0"));
        assert!(!content.contains("4.17.21"));
    }

    #[test]
    fn test_apply_updates_uses_manifest_name() {
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"[dependencies]
tokio_v1 = { package = "tokio", version = "1.0", features = ["rt"] }
"#;
        let path = create_temp_cargo_toml(&temp_dir, original_content);

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Rust);
        let dep = sample_dependency("tokio", "1.0", Language::Rust).with_manifest_name("tokio_v1");
        manifest_result.add_result(UpdateResult::update(dep, "1.45.0"));

        let writer = ManifestWriter::new(false);
        let parser = crate::manifest::CargoTomlParser;
        let result = writer.apply_updates(&manifest_result, &parser).unwrap();

        assert_eq!(result.updates_applied, 1);
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains(r#"tokio_v1 = { package = "tokio", version = "1.45.0""#));
    }

    /// Issue #103: UTF-8 の BOM で始まるマニフェストも、BOM を除いた本文を書き換え、書き戻す
    /// ときに BOM を保つ。以前は行ごとに読む Cargo.toml の書き換えが 1 行目の
    /// `\u{feff}[dependencies]` をセクションと見ず、更新を報告した後に書き込みに失敗していた。
    #[test]
    fn manifests_starting_with_a_utf8_bom_keep_it_when_updated() {
        let temp_dir = TempDir::new().unwrap();
        for (content, language, parser, name) in [
            (
                "\u{feff}[dependencies]\nserde = \"1.0.0\"\n",
                Language::Rust,
                &crate::manifest::CargoTomlParser as &dyn ManifestParser,
                "Cargo.toml",
            ),
            (
                "\u{feff}[tools]\nshellcheck = \"1.0.0\"\n",
                Language::Mise,
                &crate::manifest::MiseParser,
                "mise.toml",
            ),
            (
                "\u{feff}{\n  \"dependencies\": {\n    \"serde\": \"1.0.0\"\n  }\n}\n",
                Language::Node,
                &crate::manifest::PackageJsonParser,
                "package.json",
            ),
        ] {
            let path = temp_dir.path().join(name);
            fs::write(&path, content).unwrap();
            let mut manifest_result = ManifestUpdateResult::new(&path, language);
            manifest_result.add_result(UpdateResult::update(
                sample_dependency("serde", "1.0.0", language).with_manifest_name(
                    if language == Language::Mise {
                        "shellcheck"
                    } else {
                        "serde"
                    },
                ),
                "1.2.0",
            ));
            let result = ManifestWriter::new(false)
                .apply_updates(&manifest_result, parser)
                .unwrap();
            assert_eq!(result.updates_applied, 1, "{name}: {:?}", result.errors);
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                content.replace("1.0.0", "1.2.0"),
                "{name}"
            );
        }
    }

    #[test]
    fn test_apply_updates_multiple_packages() {
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"{
  "dependencies": {
    "lodash": "^4.17.21",
    "express": "^4.18.0"
  }
}"#;
        let path = create_temp_package_json(&temp_dir, original_content);

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Node);

        let dep1 = sample_dependency("lodash", "4.17.21", Language::Node);
        manifest_result.add_result(UpdateResult::update(dep1, "4.18.0"));

        let dep2 = sample_dependency("express", "4.18.0", Language::Node);
        manifest_result.add_result(UpdateResult::update(dep2, "4.19.0"));

        let writer = ManifestWriter::new(false);
        let parser = crate::manifest::PackageJsonParser;
        let result = writer.apply_updates(&manifest_result, &parser).unwrap();

        assert_eq!(result.updates_applied, 2);
        assert!(result.file_modified);

        // 両方の依存が更新されることを確認する
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("^4.18.0")); // lodash が更新される
        assert!(content.contains("^4.19.0")); // express が更新される
    }

    #[test]
    fn test_apply_updates_refuses_ambiguous_duplicate_dependency() {
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"{
  "dependencies": {
    "shared": "^1.0.0"
  },
  "devDependencies": {
    "shared": "2.0.0"
  }
}"#;
        let path = create_temp_package_json(&temp_dir, original_content);
        let parser = crate::manifest::PackageJsonParser;
        let dependencies = parser.parse(original_content).unwrap();
        let production = dependencies
            .iter()
            .find(|dependency| !dependency.is_dev)
            .unwrap()
            .clone();
        let development = dependencies
            .iter()
            .find(|dependency| dependency.is_dev)
            .unwrap()
            .clone();

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Node);
        manifest_result.add_result(UpdateResult::update(production, "3.0.0"));
        manifest_result.add_result(UpdateResult::skip_pinned(development));

        let result = ManifestWriter::new(false)
            .apply_updates(&manifest_result, &parser)
            .unwrap();

        assert_eq!(result.updates_applied, 0);
        assert_eq!(result.updates_failed(), 1);
        assert!(!result.file_modified);
        assert!(result.errors[0].contains("ambiguous dependency"));
        assert_eq!(fs::read_to_string(path).unwrap(), original_content);
    }

    #[test]
    fn python_group_updates_count_packages_and_preserve_every_declaration() {
        let cases = [
            (
                "[dependency-groups]\ndata = ['httpx>=0.27']\nsynth = ['httpx>=0.27']\n",
                true,
            ),
            (
                "[dependency-groups]\ndev = ['Demo__pkg[ssl]>=0.27; os_name == \"nt\"']\nprod = ['demo.pkg[ssl]>=0.27; os_name == \"nt\"']\n",
                true,
            ),
            (
                "[tool.poetry.dependencies]\nDemo = '>=0.27'\n[tool.poetry.group.dev.dependencies]\ndemo = { version = '>=0.27' }\n",
                true,
            ),
            (
                "[project]\ndependencies = ['demo>=0.27']\n[tool.poetry.dependencies]\nDemo = '>=0.27'\n",
                true,
            ),
            (
                "[dependency-groups]\na = ['demo>=0.27']\nb = ['Demo>=0.28']\n",
                false,
            ),
            (
                "[dependency-groups]\na = ['demo>=0.27']\nb = ['demo[ssl]>=0.27']\n",
                false,
            ),
            (
                "[dependency-groups]\na = ['demo>=0.27']\nb = ['demo>=0.27; os_name == \"nt\"']\n",
                false,
            ),
            (
                "[tool.poetry.dependencies]\ndemo = '>=0.27'\n[tool.poetry.group.dev.dependencies]\ndemo = { version = '>=0.27', optional = true }\n",
                false,
            ),
        ];
        let parser = crate::manifest::PyprojectTomlParser;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("pyproject.toml");
        for (content, compatible) in cases {
            let deps = parser.parse(content).unwrap();
            assert_eq!(deps.len(), if compatible { 1 } else { 2 }, "{content}");
            let mut plan = ManifestUpdateResult::new(&path, Language::Python);
            for dep in deps {
                if compatible {
                    assert!(!dep.is_dev);
                }
                plan.add_result(UpdateResult::update(dep, "0.29"));
            }
            fs::write(&path, content).unwrap();
            for dry_run in [true, false] {
                let report = ManifestWriter::new(dry_run)
                    .apply_updates(&plan, &parser)
                    .unwrap();
                assert_eq!(report.updates_applied, usize::from(compatible), "{content}");
                assert_eq!(report.errors.len(), usize::from(!compatible), "{content}");
                if !compatible {
                    assert!(report.errors[0].contains("ambiguous"));
                }
                let expected = if compatible && !dry_run {
                    content.replace("0.27", "0.29")
                } else {
                    content.to_string()
                };
                assert_eq!(fs::read_to_string(&path).unwrap(), expected);
            }
        }
    }

    #[test]
    fn test_apply_updates_refuses_shared_version_catalog_reference() {
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"[versions]
shared = "1.0.0"

[libraries]
alpha = { module = "com.example:alpha", version.ref = "shared" }
beta = { module = "com.example:beta", version.ref = "shared" }
"#;
        let path = temp_dir.path().join("libs.versions.toml");
        fs::write(&path, original_content).unwrap();

        let parser = crate::manifest::GradleVersionCatalogParser;
        let dependency = parser
            .parse(original_content)
            .unwrap()
            .into_iter()
            .find(|dependency| dependency.name == "com.example:alpha")
            .unwrap();
        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Java);
        manifest_result.add_result(UpdateResult::update(dependency, "2.0.0"));

        let result = ManifestWriter::new(false)
            .apply_updates(&manifest_result, &parser)
            .unwrap();

        assert_eq!(result.updates_applied, 0);
        assert_eq!(result.updates_failed(), 1);
        assert!(!result.file_modified);
        assert_eq!(fs::read_to_string(&path).unwrap(), original_content);
    }

    #[test]
    fn test_apply_updates_shared_plugin_reference_when_all_targets_agree() {
        let temp_dir = TempDir::new().unwrap();
        let content = r#"[versions]
agp = "9.3.1"

[plugins]
android-application = { id = "com.android.application", version.ref = "agp" }
android-library = { id = "com.android.library", version.ref = "agp" }
"#;
        let path = temp_dir.path().join("libs.versions.toml");
        fs::write(&path, content).unwrap();

        let parser = crate::manifest::GradleVersionCatalogParser;
        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Java);
        for dependency in parser.parse(content).unwrap() {
            manifest_result.add_result(UpdateResult::update(dependency, "9.4.1"));
        }
        let result = ManifestWriter::new(false)
            .apply_updates(&manifest_result, &parser)
            .unwrap();
        assert_eq!(result.updates_applied, 1);
        assert_eq!(result.updates_failed(), 0);
        assert!(result.file_modified);
        let updated = fs::read_to_string(path).unwrap();
        assert!(updated.contains("agp = \"9.4.1\""));
        assert!(updated.contains("version.ref = \"agp\""));
    }

    #[test]
    fn catalog_updates_a_plugin_and_its_marker_with_the_same_ref_once() {
        let temp_dir = TempDir::new().unwrap();
        let content = r#"[versions]
ksp = "2.3.4"

[libraries]
marker = { group = "com.example.ksp", name = "com.example.ksp.gradle.plugin", version.ref = "ksp" }

[plugins]
ksp = { id = "com.example.ksp", version.ref = "ksp" }
"#;
        let path = temp_dir.path().join("libs.versions.toml");
        fs::write(&path, content).unwrap();
        let parser = crate::manifest::GradleVersionCatalogParser;
        let mut manifest = ManifestUpdateResult::new(&path, Language::Java);
        let dependencies = parser.parse(content).unwrap();
        assert_eq!(dependencies.len(), 1);
        assert_eq!(dependencies[0].variable_name.as_deref(), Some("ksp"));
        manifest.add_result(UpdateResult::update(dependencies[0].clone(), "2.3.16"));

        let result = ManifestWriter::new(false)
            .apply_updates(&manifest, &parser)
            .unwrap();
        assert_eq!(result.updates_applied, 1);
        assert!(result.failed_updates.is_empty());
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            content.replace("2.3.4", "2.3.16")
        );
    }

    #[test]
    fn catalog_protects_every_ref_of_an_ambiguous_coordinate() {
        let temp_dir = TempDir::new().unwrap();
        let content = r#"[versions]
old = "1.0.0"
new = "1.0.0"
independent = "1.1.0"

[libraries]
api = { module = "com.example:api", version.ref = "old" }
api-new = { module = "com.example:api", version.ref = "new" }
first = { module = "com.example:first", version.ref = "old" }
second = { module = "com.example:second", version.ref = "new" }
other = { module = "com.example:other", version.ref = "independent" }
"#;
        let path = temp_dir.path().join("libs.versions.toml");
        fs::write(&path, content).unwrap();
        let parser = crate::manifest::GradleVersionCatalogParser;
        let mut manifest = ManifestUpdateResult::new(&path, Language::Java);
        let mut dependencies = parser.parse(content).unwrap();
        dependencies.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(dependencies.len(), 5);
        for dependency in dependencies {
            manifest.add_result(UpdateResult::update(dependency, "2.0.0"));
        }

        for dry_run in [true, false] {
            let result = ManifestWriter::new(dry_run)
                .apply_updates(&manifest, &parser)
                .unwrap();
            assert_eq!(result.updates_applied, 1);
            assert_eq!(result.errors.len(), 3);
            assert_eq!(
                result
                    .failed_updates
                    .iter()
                    .map(|failure| failure.index)
                    .collect::<Vec<_>>(),
                [0, 1, 2, 4]
            );
            let expected = if dry_run {
                content.to_string()
            } else {
                content.replace("1.1.0", "2.0.0")
            };
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        }
    }

    #[test]
    fn catalog_rejects_conflicting_targets_without_blocking_another_shared_version() {
        let temp_dir = TempDir::new().unwrap();
        let content = r#"[versions]
conflict = "1.0.0"
agreed = "1.1.0"

[libraries]
alpha = { module = "com.example:alpha", version.ref = "conflict" }
beta = { module = "com.example:beta", version.ref = "agreed" }
gamma = { module = "com.example:gamma", version.ref = "conflict" }
delta = { module = "com.example:delta", version.ref = "agreed" }
"#;
        let path = temp_dir.path().join("libs.versions.toml");
        fs::write(&path, content).unwrap();
        let parser = crate::manifest::GradleVersionCatalogParser;
        let mut manifest = ManifestUpdateResult::new(&path, Language::Java);
        let mut dependencies = parser.parse(content).unwrap();
        dependencies.sort_by(|a, b| a.name.cmp(&b.name));
        for dependency in dependencies {
            let version = if dependency.name == "com.example:gamma" {
                "3.0.0"
            } else {
                "2.0.0"
            };
            manifest.add_result(UpdateResult::update(dependency, version));
        }

        let result = ManifestWriter::new(false)
            .apply_updates(&manifest, &parser)
            .unwrap();
        assert_eq!(result.updates_applied, 1);
        assert_eq!(
            result
                .failed_updates
                .iter()
                .map(|failure| failure.index)
                .collect::<Vec<_>>(),
            [0, 3]
        );
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            content.replace("1.1.0", "2.0.0")
        );
    }

    #[test]
    fn test_apply_updates_gradle_same_coordinate_in_multiple_configurations() {
        // Lombok 公式セットアップ (同一座標を 4 つの configuration へ宣言する正式な手順) は
        // 曖昧扱いで拒否せず、全宣言を更新すること。
        // GradleParser の update_version は文字列記法の全出現を書き換えるため、
        // parse が 1 依存へ畳んだ上で 1 回適用すれば 4 行すべてが更新される。
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"dependencies {
    compileOnly 'org.projectlombok:lombok:1.18.30'
    annotationProcessor 'org.projectlombok:lombok:1.18.30'
    testCompileOnly 'org.projectlombok:lombok:1.18.30'
    testAnnotationProcessor 'org.projectlombok:lombok:1.18.30'
}
"#;
        let path = temp_dir.path().join("build.gradle");
        fs::write(&path, original_content).unwrap();

        let parser = crate::manifest::GradleParser;
        let dependencies = parser.parse(original_content).unwrap();
        assert_eq!(
            dependencies.len(),
            1,
            "同一座標の 4 宣言は 1 依存として扱う"
        );

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Java);
        manifest_result.add_result(UpdateResult::update(dependencies[0].clone(), "1.18.42"));

        let result = ManifestWriter::new(false)
            .apply_updates(&manifest_result, &parser)
            .unwrap();

        assert_eq!(result.updates_applied, 1);
        assert_eq!(result.updates_failed(), 0);
        assert!(!result.has_errors(), "errors: {:?}", result.errors);
        assert!(result.file_modified);

        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(
            content
                .matches("'org.projectlombok:lombok:1.18.42'")
                .count(),
            4,
            "4 宣言すべてが更新されるべき: {content}"
        );
        assert!(!content.contains("1.18.30"));
    }

    #[test]
    fn test_apply_updates_refuses_shared_gradle_version_variable() {
        // 別々の依存が同じバージョン変数を共有する場合は従来どおり拒否する
        // (変数定義を書き換えると、更新対象でない依存の版まで動いてしまう)
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"def sharedVersion = '31.0'

dependencies {
    implementation "com.google.guava:guava:$sharedVersion"
    implementation "com.example:other-lib:$sharedVersion"
}
"#;
        let path = temp_dir.path().join("build.gradle");
        fs::write(&path, original_content).unwrap();

        let parser = crate::manifest::GradleParser;
        let dependency = parser
            .parse(original_content)
            .unwrap()
            .into_iter()
            .find(|dependency| dependency.name == "com.google.guava:guava")
            .unwrap();

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Java);
        manifest_result.add_result(UpdateResult::update(dependency, "33.0.0-jre"));

        let result = ManifestWriter::new(false)
            .apply_updates(&manifest_result, &parser)
            .unwrap();

        assert_eq!(result.updates_applied, 0);
        assert_eq!(result.updates_failed(), 1);
        assert!(!result.file_modified);
        assert!(result.errors[0].contains("ambiguous dependency"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original_content);
    }

    #[test]
    fn test_apply_updates_refuses_gradle_declarations_with_mismatched_versions() {
        // 同名でもバージョン生表記が食い違う宣言は 1 依存へ畳めないため、
        // 従来どおり曖昧として拒否する
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"dependencies {
    compileOnly 'org.projectlombok:lombok:1.18.28'
    annotationProcessor "org.projectlombok:lombok:1.18.30!!"
}
"#;
        let path = temp_dir.path().join("build.gradle");
        fs::write(&path, original_content).unwrap();

        let parser = crate::manifest::GradleParser;
        let dependencies = parser.parse(original_content).unwrap();
        assert_eq!(dependencies.len(), 2, "生表記が違う宣言は畳まない");

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Java);
        manifest_result.add_result(UpdateResult::update(dependencies[0].clone(), "1.18.42"));

        let result = ManifestWriter::new(false)
            .apply_updates(&manifest_result, &parser)
            .unwrap();

        assert_eq!(result.updates_applied, 0);
        assert_eq!(result.updates_failed(), 1);
        assert!(!result.file_modified);
        assert!(result.errors[0].contains("ambiguous dependency"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original_content);
    }

    #[test]
    fn test_apply_updates_handles_failed_update() {
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"{
  "dependencies": {
    "lodash": "^4.17.21"
  }
}"#;
        let path = create_temp_package_json(&temp_dir, original_content);

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Node);

        // 正常な更新
        let dep1 = sample_dependency("lodash", "4.17.21", Language::Node);
        manifest_result.add_result(UpdateResult::update(dep1, "4.18.0"));

        // 失敗する更新（対象パッケージが存在しない）
        let dep2 = sample_dependency("nonexistent", "1.0.0", Language::Node);
        manifest_result.add_result(UpdateResult::update(dep2, "2.0.0"));

        let writer = ManifestWriter::new(false);
        let parser = crate::manifest::PackageJsonParser;
        let result = writer.apply_updates(&manifest_result, &parser).unwrap();

        assert_eq!(result.updates_applied, 1);
        assert_eq!(result.updates_failed(), 1);
        assert!(result.has_errors());
        assert!(result.file_modified); // 成功分は書き戻される
    }

    #[test]
    fn test_apply_updates_no_updates() {
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"{
  "dependencies": {
    "lodash": "^4.17.21"
  }
}"#;
        let path = create_temp_package_json(&temp_dir, original_content);

        // 更新対象がないケース
        let manifest_result = ManifestUpdateResult::new(&path, Language::Node);

        let writer = ManifestWriter::new(false);
        let parser = crate::manifest::PackageJsonParser;
        let result = writer.apply_updates(&manifest_result, &parser).unwrap();

        assert_eq!(result.updates_applied, 0);
        assert!(!result.file_modified);
    }

    #[test]
    fn test_apply_updates_file_not_found() {
        let manifest_result =
            ManifestUpdateResult::new("/nonexistent/path/package.json", Language::Node);
        let dep = sample_dependency("lodash", "4.17.21", Language::Node);
        let mut manifest_result = manifest_result;
        manifest_result.add_result(UpdateResult::update(dep, "4.18.0"));

        let writer = ManifestWriter::new(false);
        let parser = crate::manifest::PackageJsonParser;
        let result = writer.apply_updates(&manifest_result, &parser);

        assert!(result.is_err());
    }

    #[test]
    fn test_apply_updates_no_op_is_not_counted() {
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"{
  "dependencies": {
    "lodash": "^4.17.21"
  }
}"#;
        let path = create_temp_package_json(&temp_dir, original_content);

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Node);
        let dep = sample_dependency("lodash", "4.17.21", Language::Node);
        manifest_result.add_result(UpdateResult::update(dep, "4.18.0"));

        let writer = ManifestWriter::new(false);
        let result = writer.apply_updates(&manifest_result, &NoOpParser).unwrap();

        assert_eq!(result.updates_applied, 0);
        assert_eq!(result.updates_failed(), 0);
        assert!(!result.file_modified);
        assert!(!result.has_errors());

        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(content, original_content);
    }

    #[test]
    fn test_read_manifest() {
        let temp_dir = TempDir::new().unwrap();
        let content = r#"{"name": "test"}"#;
        let path = create_temp_package_json(&temp_dir, content);

        let result = read_manifest(&path).unwrap();
        assert_eq!(result, content);
    }

    #[test]
    fn test_read_manifest_not_found() {
        let result = read_manifest(Path::new("/nonexistent/path/file.json"));
        assert!(result.is_err());
    }

    #[test]
    fn test_write_manifest() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("test.json");
        let content = r#"{"name": "test"}"#;

        write_manifest(&path, content).unwrap();

        let result = fs::read_to_string(&path).unwrap();
        assert_eq!(result, content);
    }

    #[cfg(unix)]
    #[test]
    fn test_apply_updates_write_permission_denied() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"{
  "dependencies": {
    "lodash": "^4.17.21"
  }
}"#;
        let path = create_temp_package_json(&temp_dir, original_content);

        // 読み取り専用にする
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o444);
        fs::set_permissions(&path, perms).unwrap();

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Node);
        let dep = sample_dependency("lodash", "4.17.21", Language::Node);
        manifest_result.add_result(UpdateResult::update(dep, "4.18.0"));
        // 保存の前に個別の理由で失敗する更新
        let missing = sample_dependency("nonexistent", "1.0.0", Language::Node);
        manifest_result.add_result(UpdateResult::update(missing, "2.0.0"));

        let writer = ManifestWriter::new(false);
        let parser = crate::manifest::PackageJsonParser;
        let result = writer.apply_updates(&manifest_result, &parser);

        // 後始末のため権限を戻す
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&path, perms).unwrap();

        // 保存に失敗しても Err にせず、書き換えた更新を書き込めなかったものとして記録する。
        // 保存の前に個別の理由で失敗した更新は、その理由を残す
        let result = result.unwrap();
        assert_eq!(result.updates_applied, 0);
        assert!(!result.file_modified);
        assert_eq!(result.updates_failed(), 2);
        assert_eq!(result.failed_updates[0].index, 0);
        assert!(
            result.failed_updates[0]
                .reason
                .contains("failed to write manifest file"),
            "{:?}",
            result.failed_updates
        );
        assert_eq!(result.failed_updates[1].index, 1);
        assert!(
            result.failed_updates[1]
                .reason
                .starts_with("Failed to update nonexistent"),
            "{:?}",
            result.failed_updates
        );
        assert_eq!(result.errors.len(), 2, "{:?}", result.errors);
        assert!(
            result
                .errors
                .iter()
                .any(|error| error.starts_with("Failed to process manifest"))
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original_content);
    }

    #[test]
    fn test_apply_updates_git_tag_updates_file() {
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"[dependencies]
my-crate = { git = "https://github.com/example/my-crate.git", tag = "v1.2.3" }
"#;
        let path = temp_dir.path().join("Cargo.toml");
        fs::write(&path, original_content).unwrap();

        // tag 指定の git 依存
        let spec = VersionSpec::new(VersionSpecKind::Exact, "v1.2.3", "v1.2.3");
        let dep = Dependency::new("my-crate", spec, false, Language::Rust).with_git_source(
            GitSource::new(
                "https://github.com/example/my-crate.git",
                GitReference::Tag("v1.2.3".to_string()),
            ),
        );

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Rust);
        manifest_result.add_result(UpdateResult::update(dep, "v1.3.0"));

        let writer = ManifestWriter::new(false);
        let parser = crate::manifest::CargoTomlParser;
        let result = writer.apply_updates(&manifest_result, &parser).unwrap();

        assert_eq!(result.updates_applied, 1);
        assert!(result.file_modified);

        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains(r#"tag = "v1.3.0""#));
        assert!(!content.contains(r#"tag = "v1.2.3""#));
    }

    #[test]
    fn test_apply_updates_git_branch_does_not_modify_file() {
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"[dependencies]
my-crate = { git = "https://github.com/example/my-crate.git", branch = "main" }
"#;
        let path = temp_dir.path().join("Cargo.toml");
        fs::write(&path, original_content).unwrap();

        // branch 指定の git 依存
        let spec = VersionSpec::new(VersionSpecKind::Exact, "main", "main");
        let dep = Dependency::new("my-crate", spec, false, Language::Rust).with_git_source(
            GitSource::new(
                "https://github.com/example/my-crate.git",
                GitReference::Branch("main".to_string()),
            )
            .with_current_commit("abc1234"),
        );

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Rust);
        manifest_result.add_result(UpdateResult::update(dep, "def5678"));

        let writer = ManifestWriter::new(false);
        let parser = crate::manifest::CargoTomlParser;
        let result = writer.apply_updates(&manifest_result, &parser).unwrap();

        // branch 更新は Cargo.toml を書き換えない (Cargo.lock で反映される)
        assert_eq!(result.updates_applied, 0);
        assert!(!result.file_modified);
        assert!(!result.has_errors());

        // ファイル内容が元のままであることを確認
        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(content, original_content);
    }

    /// Cargo.toml を parse し、`(依存名, git 依存か, 更新先)` ごとに該当する依存を
    /// 更新として書き込む。parse から書き込みまでを通すための補助で、
    /// 書き込みの結果と書き込み後のファイル内容を返す
    fn apply_cargo_updates(content: &str, updates: &[(&str, bool, &str)]) -> (WriteResult, String) {
        let temp_dir = TempDir::new().unwrap();
        let path = create_temp_cargo_toml(&temp_dir, content);
        let parser = crate::manifest::CargoTomlParser;
        let dependencies = parser.parse(content).unwrap();

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Rust);
        for (name, is_git, new_version) in updates {
            let dependency = dependencies
                .iter()
                .find(|dependency| dependency.name == *name && dependency.is_git() == *is_git)
                .unwrap_or_else(|| panic!("{name} が parse されない: {dependencies:?}"))
                .clone();
            manifest_result.add_result(UpdateResult::update(dependency, *new_version));
        }

        let result = ManifestWriter::new(false)
            .apply_updates(&manifest_result, &parser)
            .unwrap();
        let written = fs::read_to_string(&path).unwrap();
        (result, written)
    }

    #[test]
    fn test_apply_updates_rust_same_git_tag_in_dependencies_and_dev_dependencies() {
        // 回帰 (#20): 同じ git の tag 依存を [dependencies] と [dev-dependencies] に書いた
        // 構成は曖昧として拒否せず、1 回の更新で両方の tag を書き換える
        let content = r#"[dependencies]
serde_json = { git = "https://github.com/example/json", tag = "v1.0.100" }

[dev-dependencies]
serde_json = { git = "https://github.com/example/json", tag = "v1.0.100", features = ["preserve_order"] }
"#;
        let (result, written) = apply_cargo_updates(content, &[("serde_json", true, "v1.0.151")]);

        assert_eq!(result.updates_applied, 1);
        assert_eq!(result.updates_failed(), 0);
        assert!(!result.has_errors(), "errors: {:?}", result.errors);
        assert!(result.file_modified);
        assert_eq!(
            written.matches(r#"tag = "v1.0.151""#).count(),
            2,
            "{written}"
        );
        assert!(written.contains(r#"features = ["preserve_order"]"#));
    }

    #[test]
    fn test_apply_updates_rust_same_registry_version_in_dependencies_and_dev_dependencies() {
        // 回帰 (#20): crates.io の依存でも、同じ版の指定の宣言は 1 回の更新で全部書き換える
        let content = r#"[dependencies]
anyhow = "1.0.0"

[dev-dependencies]
anyhow = { version = "1.0.0", features = ["backtrace"] }
"#;
        let (result, written) = apply_cargo_updates(content, &[("anyhow", false, "1.0.100")]);

        assert_eq!(result.updates_applied, 1);
        assert_eq!(result.updates_failed(), 0);
        assert!(!result.has_errors(), "errors: {:?}", result.errors);
        assert!(written.contains(r#"anyhow = "1.0.100""#), "{written}");
        assert!(
            written.contains(r#"anyhow = { version = "1.0.100", features = ["backtrace"] }"#),
            "{written}"
        );
    }

    #[test]
    fn test_apply_updates_rust_same_git_branch_in_dependencies_and_dev_dependencies() {
        // 回帰 (#20): branch の git 依存は Cargo.toml を書き換えない更新なので、
        // 宣言が複数あってもエラーにしない
        let content = r#"[dependencies]
serde_json = { git = "https://github.com/example/json", branch = "master" }

[dev-dependencies]
serde_json = { git = "https://github.com/example/json", branch = "master", features = ["preserve_order"] }
"#;
        let (result, written) = apply_cargo_updates(content, &[("serde_json", true, "def5678")]);

        assert_eq!(result.updates_applied, 0);
        assert_eq!(result.updates_failed(), 0);
        assert!(!result.has_errors(), "errors: {:?}", result.errors);
        assert!(!result.file_modified);
        assert_eq!(written, content);
    }

    #[test]
    fn test_apply_updates_rust_unwritten_git_update_is_not_refused_beside_registry_declaration() {
        // branch / rev / 既定ブランチの git 依存と同名の crates.io の宣言が並ぶとき、
        // Cargo.toml を書き換えない git の更新は通し、書き換える crates.io の更新だけを
        // 曖昧として拒否する
        for git_reference in [r#", branch = "main""#, r#", rev = "abc1234""#, ""] {
            let content = format!(
                r#"[dependencies]
tracked = {{ git = "https://github.com/example/tracked"{git_reference} }}

[dev-dependencies]
tracked = "1.0.0"
"#
            );

            let (result, written) = apply_cargo_updates(&content, &[("tracked", true, "def5678")]);
            assert_eq!(result.updates_failed(), 0, "{git_reference}");
            assert!(!result.has_errors(), "{git_reference}: {:?}", result.errors);
            assert_eq!(written, content);

            let (result, written) = apply_cargo_updates(
                &content,
                &[("tracked", true, "def5678"), ("tracked", false, "1.1.0")],
            );
            assert_eq!(result.updates_applied, 0, "{git_reference}");
            assert_eq!(result.updates_failed(), 1, "{git_reference}");
            assert_eq!(
                result.errors.len(),
                1,
                "{git_reference}: {:?}",
                result.errors
            );
            assert!(result.errors[0].contains("ambiguous dependency 'tracked'"));
            assert_eq!(written, content);
        }
    }

    #[test]
    fn test_apply_updates_rust_mismatched_declarations_report_one_error() {
        // 版の指定が食い違う宣言は今のとおり拒否する。どちらの宣言も更新になっても、
        // 同じ依存のエラーは 1 行にまとめる
        let content = r#"[dependencies]
shared = "^1.0.0"

[dev-dependencies]
shared = "=2.0.0"
"#;
        let temp_dir = TempDir::new().unwrap();
        let path = create_temp_cargo_toml(&temp_dir, content);
        let parser = crate::manifest::CargoTomlParser;
        let dependencies = parser.parse(content).unwrap();
        assert_eq!(dependencies.len(), 2, "{dependencies:?}");

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Rust);
        for dependency in dependencies {
            manifest_result.add_result(UpdateResult::update(dependency, "3.0.0"));
        }
        let result = ManifestWriter::new(false)
            .apply_updates(&manifest_result, &parser)
            .unwrap();

        assert_eq!(result.updates_applied, 0);
        assert_eq!(result.updates_failed(), 2);
        assert_eq!(result.errors.len(), 1, "errors: {:?}", result.errors);
        assert!(result.errors[0].contains("ambiguous dependency 'shared'"));
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
    }

    #[test]
    fn test_apply_all_updates_empty() {
        let writer = ManifestWriter::new(false);
        let results =
            writer.apply_all_updates(&[], |_, _| Box::new(crate::manifest::PackageJsonParser));
        assert!(results.is_empty());
    }

    #[test]
    fn test_apply_all_updates_skips_no_updates() {
        let temp_dir = TempDir::new().unwrap();
        let path = create_temp_package_json(&temp_dir, r#"{"dependencies": {}}"#);

        // 更新がない `ManifestUpdateResult`
        let manifest_result = ManifestUpdateResult::new(&path, Language::Node);

        let writer = ManifestWriter::new(false);
        let results = writer.apply_all_updates(&[manifest_result], |_, _| {
            Box::new(crate::manifest::PackageJsonParser)
        });

        // 更新がないマニフェストは返さない
        assert!(results.is_empty());
    }

    #[test]
    fn test_apply_all_updates_handles_missing_file() {
        let mut manifest_result =
            ManifestUpdateResult::new("/nonexistent/path/package.json", Language::Node);
        let dep = sample_dependency("lodash", "4.17.21", Language::Node);
        manifest_result.add_result(UpdateResult::update(dep, "4.18.0"));

        let writer = ManifestWriter::new(false);
        let results = writer.apply_all_updates(&[manifest_result], |_, _| {
            Box::new(crate::manifest::PackageJsonParser)
        });

        assert_eq!(results.len(), 1);
        assert!(results[0].has_errors());
        // 読み込めないマニフェストの更新は、どれも書き込めなかったものとして記録する
        assert_eq!(results[0].updates_failed(), 1);
        assert_eq!(results[0].failed_updates[0].index, 0);
        assert!(
            results[0].failed_updates[0]
                .reason
                .starts_with("Failed to process manifest")
        );
    }

    #[test]
    fn test_apply_updates_records_failed_update_positions() {
        // 回帰 (#21): 書き込めなかった更新は、`results` 上の位置と理由で記録する。
        // 出力はこれを使って、書き込めた更新と書き込めなかった更新を分けて数える
        let temp_dir = TempDir::new().unwrap();
        let path = create_temp_package_json(
            &temp_dir,
            r#"{
  "dependencies": {
    "lodash": "^4.17.21"
  }
}"#,
        );

        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Node);
        let express = sample_dependency("express", "4.18.0", Language::Node);
        manifest_result.add_result(UpdateResult::skip_already_latest(express));
        let lodash = sample_dependency("lodash", "4.17.21", Language::Node);
        manifest_result.add_result(UpdateResult::update(lodash, "4.18.0"));
        let missing = sample_dependency("nonexistent", "1.0.0", Language::Node);
        manifest_result.add_result(UpdateResult::update(missing, "2.0.0"));

        let result = ManifestWriter::new(false)
            .apply_updates(&manifest_result, &crate::manifest::PackageJsonParser)
            .unwrap();

        assert_eq!(result.updates_applied, 1);
        assert_eq!(result.updates_failed(), 1);
        assert_eq!(result.failed_updates[0].index, 2);
        assert!(
            result.failed_updates[0]
                .reason
                .starts_with("Failed to update nonexistent"),
            "{:?}",
            result.failed_updates
        );
        assert_eq!(result.errors, vec![result.failed_updates[0].reason.clone()]);
    }

    #[test]
    fn test_apply_updates_dry_run_records_refused_updates() {
        // dry-run でも、書き込めない見込みの更新を記録する (ファイルは変えない)
        let temp_dir = TempDir::new().unwrap();
        let original_content = r#"{
  "dependencies": {
    "shared": "^1.0.0"
  },
  "devDependencies": {
    "shared": "~1.0.0"
  }
}"#;
        let path = create_temp_package_json(&temp_dir, original_content);
        let parser = crate::manifest::PackageJsonParser;
        let mut manifest_result = ManifestUpdateResult::new(&path, Language::Node);
        for dependency in parser.parse(original_content).unwrap() {
            manifest_result.add_result(UpdateResult::update(dependency, "1.5.0"));
        }

        let result = ManifestWriter::dry_run()
            .apply_updates(&manifest_result, &parser)
            .unwrap();

        assert_eq!(result.updates_failed(), 2);
        assert_eq!(
            result
                .failed_updates
                .iter()
                .map(|failure| failure.index)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        assert_eq!(fs::read_to_string(&path).unwrap(), original_content);
    }

    #[test]
    fn test_apply_all_updates_unreadable_manifest_keeps_unwritten_git_updates() {
        // マニフェストを読み込めなくても、マニフェストを書き換えない git の更新
        // (Cargo.lock 側で上がる branch の依存) は書き込めなかったものにしない
        let mut manifest_result =
            ManifestUpdateResult::new("/nonexistent/path/Cargo.toml", Language::Rust);
        let branch = Dependency::new(
            "tracked",
            VersionSpec::new(VersionSpecKind::Exact, "main", "main"),
            false,
            Language::Rust,
        )
        .with_git_source(GitSource::new(
            "https://github.com/example/tracked",
            GitReference::Branch("main".to_string()),
        ));
        manifest_result.add_result(UpdateResult::update(branch, "def5678"));
        let tagged = Dependency::new(
            "tagged",
            VersionSpec::new(VersionSpecKind::Exact, "v1.0.0", "v1.0.0"),
            false,
            Language::Rust,
        )
        .with_git_source(GitSource::new(
            "https://github.com/example/tagged",
            GitReference::Tag("v1.0.0".to_string()),
        ));
        manifest_result.add_result(UpdateResult::update(tagged, "v1.1.0"));

        let results = ManifestWriter::new(false).apply_all_updates(&[manifest_result], |_, _| {
            Box::new(crate::manifest::CargoTomlParser)
        });

        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0]
                .failed_updates
                .iter()
                .map(|failure| failure.index)
                .collect::<Vec<_>>(),
            vec![1]
        );
    }
}
