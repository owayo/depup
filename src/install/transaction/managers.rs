//! mise が入れ直した Node のパッケージマネージャーを解決し直す (#237)。
//!
//! `mise exec -- depup` や PATH 方式の `mise activate` では、depup の起動時の PATH に
//! 更新前の版のディレクトリが残る。そのまま起動すると、pnpm は `packageManager` の新しい
//! 固定版へ自動で切り替えようとして失敗する。この実行で mise の宣言を更新したマネージャーは、
//! `mise install` の後に Node のジョブのディレクトリで mise に解決し直させ、その実体を
//! install から最終検証まで使う。
use super::identity;
use crate::domain::Language;
use crate::manifest::{mise_package_manager, mise_project_directory};
use crate::orchestrator::OrchestratorResult;
use crate::package_manager::{PreparedInstall, ResolvedManager, resolve_program};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// この実行で更新した、Node のパッケージマネージャーの mise の宣言。
pub(super) struct Declaration {
    /// 宣言を書いた設定ファイル (解決済みのパス)
    pub config: PathBuf,
    /// 設定ファイルが属するプロジェクト (解決済みのパス)。この下のジョブが宣言を継承し得る
    pub project: PathBuf,
    pub manager: &'static str,
}

/// mise の版を更新した宣言と、既存の固定版に packageManager をそろえた宣言。
pub(super) fn updated_declarations(result: &OrchestratorResult) -> Vec<Declaration> {
    result
        .summary
        .manifests
        .iter()
        .filter(|manifest| manifest.language == Language::Mise)
        .flat_map(|manifest| {
            let synced = result
                .write_results
                .iter()
                .find(|write| write.path == manifest.path);
            manifest
                .results
                .iter()
                .enumerate()
                .filter_map(move |(index, item)| {
                    let updated =
                        manifest.modified && item.is_update() && item.write_error().is_none();
                    let synchronized = synced.is_some_and(|write| {
                        write
                            .package_manager_syncs
                            .iter()
                            .any(|sync| sync.source_index == index)
                    });
                    if !updated && !synchronized {
                        return None;
                    }
                    Some(Declaration {
                        config: identity(&manifest.path),
                        project: identity(mise_project_directory(&manifest.path)),
                        manager: mise_package_manager(&item.dependency().name)?,
                    })
                })
        })
        .collect()
}

/// `directory` で mise を動かす、読み取りだけのコマンド。
pub(super) fn probe(directory: &Path, arguments: &[&str]) -> PreparedInstall {
    PreparedInstall {
        language: Language::Mise,
        directory: directory.into(),
        package_manager: "mise",
        argv: std::iter::once("mise")
            .chain(arguments.iter().copied())
            .map(Into::into)
            .collect(),
        // `MISE_YES` は渡さない。未信頼の設定を信頼したことにしない。
        env: vec![("MISE_QUIET".into(), "1".into())],
        program: resolve_program("mise", directory),
        path_prefix: None,
        resolution_cutoff: None,
    }
}

#[derive(Deserialize)]
struct Listed {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    installed: Option<bool>,
    #[serde(default)]
    source: Option<Source>,
}

#[derive(Deserialize)]
struct Source {
    #[serde(default)]
    path: Option<PathBuf>,
}

impl Listed {
    fn config(&self) -> Option<PathBuf> {
        self.source
            .as_ref()?
            .path
            .as_deref()
            .filter(|path| path.is_absolute())
            .map(identity)
    }
}

fn listed_managers(output: &str, manager: &str) -> Result<BTreeMap<String, Vec<Listed>>, String> {
    let mut tools: BTreeMap<String, Vec<Listed>> = serde_json::from_str(output.trim())
        .map_err(|error| format!("mise ls --current --json printed invalid JSON: {error}"))?;
    tools.retain(|tool, _| mise_package_manager(tool) == Some(manager));
    Ok(tools)
}

/// 書き込み前はインストール済みでなくてもよい。環境変数や複数の設定が
/// 混ざって 1 つの設定ファイルに絞れないときは、親の指定を使わない。
pub(crate) async fn inherited_config(
    directory: &Path,
    manager: &str,
) -> Result<Option<PathBuf>, String> {
    let command = probe(directory, &["ls", "--current", "--json"]);
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::process::Command::new(command.program)
            .current_dir(directory)
            .args(&command.argv[1..])
            .envs(command.env)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "mise ls --current --json timed out")?
    .map_err(|error| format!("cannot run mise ls --current --json: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "mise ls --current --json failed ({})",
            output.status
        ));
    }
    let tools = listed_managers(&String::from_utf8_lossy(&output.stdout), manager)?;
    let mut configs = tools.values().flatten().map(Listed::config);
    let first = configs.next().flatten();
    Ok(first.filter(|path| configs.all(|other| other.as_ref() == Some(path))))
}

/// `mise ls --current --json` の出力から、更新した宣言 (`configs`) がこのディレクトリで
/// `manager` を決めているかを返す。子の設定や環境変数が上書きしていれば `false`。
/// 決めているのに mise が入れていなければ、起動できないので失敗にする。
pub(super) fn governs(
    output: &str,
    manager: &str,
    configs: &BTreeSet<PathBuf>,
) -> Result<bool, String> {
    let mut governs = false;
    for (tool, entries) in listed_managers(output, manager)? {
        for entry in entries {
            if !entry.config().is_some_and(|path| configs.contains(&path)) {
                continue;
            }
            if entry.installed == Some(false) {
                return Err(format!(
                    "mise has not installed {tool} {}",
                    entry.version.as_deref().unwrap_or("(unknown version)")
                ));
            }
            governs = true;
        }
    }
    Ok(governs)
}

/// `mise which <manager>` の出力から、起動する実行ファイルを決める。
///
/// Windows では `npm` のような拡張子のない名前が返ることがあるので、同じディレクトリから
/// PATHEXT の順で選び直す (`.cmd` のシムを直接起動する)。
pub(super) fn executable(
    output: &str,
    manager: &'static str,
    directory: &Path,
) -> Result<ResolvedManager, String> {
    let printed = output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| format!("mise which {manager} printed no path"))?;
    let path = Path::new(printed);
    let bin_dir = path
        .parent()
        .filter(|_| path.is_absolute())
        .ok_or_else(|| format!("mise which {manager} printed a relative path: {printed}"))?;
    let program = which::which_in(manager, Some(bin_dir), directory)
        .map_err(|_| format!("mise resolved {manager} to {printed}, which is not an executable"))?;
    Ok(ResolvedManager {
        manager,
        program,
        bin_dir: bin_dir.into(),
    })
}

/// 解決し直したマネージャーを、ジョブのディレクトリ (解決済みのパス) ごとに持つ。
#[derive(Clone, Default)]
pub(crate) struct ResolvedManagers(BTreeMap<PathBuf, ResolvedManager>);

impl ResolvedManagers {
    pub(super) fn insert(&mut self, directory: &Path, resolved: ResolvedManager) {
        self.0.insert(identity(directory), resolved);
    }

    /// `directory` の pnpm の lock を読む実行ファイル。解決し直していなければ起動時の PATH から探す。
    pub(crate) fn pnpm(&self, directory: &Path) -> PathBuf {
        self.0
            .get(&identity(directory))
            .filter(|resolved| resolved.manager == "pnpm")
            .map_or_else(
                || resolve_program("pnpm", directory),
                |resolved| resolved.program.clone(),
            )
    }
}

#[cfg(test)]
mod tests;
