//! --github-actions が処理するファイルを列挙する。
//!
//! - `<root>/.github/workflows/*.yml`・`*.yaml` (ワークフロー)
//! - `<root>/action.yml`・`action.yaml` と、`<root>/.github/actions/` 以下の同じ名前のファイル (アクション定義)
//!
//! `uses: ./path` の参照先はたどらない。`./` は実行時の作業ディレクトリが基準で、対象のルートと
//! 一致するとは限らない。ほかの場所のアクション定義は、そのディレクトリを PATH に指定して処理する。
//! リンクはたどらない。対象の場所がリンクなら、見落としたまま成功にしないよう、書き換える前に全体を止める。

use super::sites::Kind;
use anyhow::{Context, Result, bail, ensure};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub path: PathBuf,
    pub kind: Kind,
}

/// アクション定義のファイル名。GitHub はどちらも読む。
const ACTION_FILES: [&str; 2] = ["action.yml", "action.yaml"];

/// `.github/actions/` の下で入らないディレクトリ。依存の置き場で、中の定義はこのリポジトリのものではない。
const SKIPPED_DIRS: [&str; 2] = ["node_modules", "vendor"];

/// `.github/actions/` の走査の上限。異常に深い・大きい木で止まらなくなることを防ぐ。
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub depth: usize,
    pub entries: usize,
}

impl Limits {
    pub const DEFAULT: Self = Self {
        depth: 32,
        entries: 100_000,
    };
}

pub(super) fn targets(root: &Path, limits: Limits) -> Result<Vec<Target>> {
    let mut found = Vec::new();
    if let Some(path) = root_action(root)? {
        found.push(Target {
            path,
            kind: Kind::Action,
        });
    }
    let github = root.join(".github");
    if is_directory(&github)? {
        let workflows = github.join("workflows");
        if is_directory(&workflows)? {
            found.extend(workflow_files(&workflows)?.into_iter().map(|path| Target {
                path,
                kind: Kind::Workflow,
            }));
        }
        let actions = github.join("actions");
        if is_directory(&actions)? {
            let mut walk = Walk {
                root: &actions,
                limits,
                entries: 0,
                found: Vec::new(),
            };
            walk.visit(&actions, 0)?;
            found.extend(walk.found.into_iter().map(|path| Target {
                path,
                kind: Kind::Action,
            }));
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

/// ディレクトリなら true、無ければ false。リンクやファイルはエラーにする。
fn is_directory(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) => {
            ensure!(
                meta.is_dir(),
                "{} must be a directory, not a link",
                path.display()
            );
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| path.display().to_string()),
    }
}

fn workflow_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in dir.read_dir().with_context(|| dir.display().to_string())? {
        let entry = entry?;
        let path = entry.path();
        if matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("yml" | "yaml")
        ) {
            ensure!(
                entry.file_type()?.is_file(),
                "{} must be a regular file",
                path.display()
            );
            paths.push(path);
        }
    }
    Ok(paths)
}

/// 対象のルート直下のアクション定義 (リポジトリ自身がアクションの場合)。
fn root_action(root: &Path) -> Result<Option<PathBuf>> {
    let mut definitions = Vec::new();
    for name in ACTION_FILES {
        let path = root.join(name);
        match path.symlink_metadata() {
            Ok(meta) => {
                ensure!(meta.is_file(), "{} must be a regular file", path.display());
                definitions.push(path);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| path.display().to_string()),
        }
    }
    single_definition(definitions)
}

/// GitHub は `action.yml` を優先するが、片方だけを固定すると管理している定義を取り違えるので、
/// 両方ある配置は直してもらう。
fn single_definition(mut definitions: Vec<PathBuf>) -> Result<Option<PathBuf>> {
    if let [first, second] = definitions.as_slice() {
        bail!(
            "{} and {} define the same action; keep one of them",
            first.display(),
            second.display()
        );
    }
    Ok(definitions.pop())
}

struct Walk<'a> {
    root: &'a Path,
    limits: Limits,
    entries: usize,
    found: Vec<PathBuf>,
}

impl Walk<'_> {
    fn visit(&mut self, dir: &Path, depth: usize) -> Result<()> {
        ensure!(
            depth <= self.limits.depth,
            "{} is nested more than {} directories deep",
            dir.display(),
            self.limits.depth
        );
        let mut entries = Vec::new();
        for entry in dir.read_dir().with_context(|| dir.display().to_string())? {
            let entry = entry.with_context(|| dir.display().to_string())?;
            self.entries += 1;
            ensure!(
                self.entries <= self.limits.entries,
                "{} holds more than {} entries",
                self.root.display(),
                self.limits.entries
            );
            entries.push(entry);
        }
        // 入れ子の Git 作業ツリー (サブモジュールや別の clone) は別のリポジトリの持ち物なので、
        // 中のファイルの種類を調べる前に丸ごと外す。
        if entries.iter().any(|entry| entry.file_name() == ".git") {
            return Ok(());
        }
        let mut definitions = Vec::new();
        let mut children = Vec::new();
        for entry in entries {
            let name = entry.file_name();
            let path = entry.path();
            let file_type = entry
                .file_type()
                .with_context(|| path.display().to_string())?;
            if ACTION_FILES.iter().any(|action| name == *action) {
                ensure!(
                    file_type.is_file(),
                    "{} must be a regular file",
                    path.display()
                );
                definitions.push(path);
            } else if SKIPPED_DIRS.iter().any(|skipped| name == *skipped) {
                // 名前で外す場所は、リンクでも中を見ない。
            } else if file_type.is_dir() {
                children.push(path);
            } else if file_type.is_symlink() && path.is_dir() {
                // リンクの先にあるアクション定義を見落としたまま、固定済みと報告しない。
                bail!("{} must be a directory, not a link", path.display());
            }
        }
        definitions.sort();
        self.found.extend(single_definition(definitions)?);
        children.sort();
        for child in children {
            self.visit(&child, depth + 1)?;
        }
        Ok(())
    }
}
