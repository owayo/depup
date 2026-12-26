//! Node の install と lock 監査が共有する解決単位と age ポリシー。

use crate::domain::{Language, ManifestUpdateResult};
use crate::manifest::detect_manifests;
use crate::update::AgePolicy;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(crate) struct NodeScope {
    pub directory: PathBuf,
    pub policy: Result<AgePolicy, String>,
    pub updated: Vec<PathBuf>,
}

/// ワークスペースの明示的な対象だけを共有 lock に結び付ける。
pub(crate) fn workspace_member<'a>(
    root: &Path,
    member: &Path,
    patterns: impl Iterator<Item = &'a str>,
) -> bool {
    let Ok(relative) = member.strip_prefix(root) else {
        return false;
    };
    let Some(parts) = relative
        .iter()
        .map(|part| part.to_str())
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let mut included = false;
    for pattern in patterns {
        let exclude = pattern.starts_with('!');
        let Ok(glob) =
            crate::manifest::pnpm_workspace::WorkspaceGlob::parse(pattern.trim_start_matches('!'))
        else {
            if exclude {
                return false;
            }
            continue;
        };
        if glob.matches(&parts, false) {
            if exclude {
                return false;
            }
            included = true;
        }
    }
    included
}

fn package_workspace(root: &Path, member: &Path) -> bool {
    let Ok(bytes) = std::fs::read(root.join("package.json")) else {
        return false;
    };
    let Ok(json) =
        serde_json::from_slice::<serde_json::Value>(crate::manifest::strip_utf8_bom_bytes(&bytes))
    else {
        return false;
    };
    let Some(workspaces) = json.get("workspaces") else {
        return false;
    };
    let patterns = workspaces.get("packages").unwrap_or(workspaces);
    patterns.as_array().is_some_and(|patterns| {
        workspace_member(root, member, patterns.iter().filter_map(|v| v.as_str()))
    })
}

#[cfg(test)]
#[test]
fn workspace_uses_the_root_manager_only_for_declared_members() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"workspaces":{"packages":["packages/*","!packages/out"]}}"#,
    )
    .unwrap();
    std::fs::write(root.join("yarn.lock"), "").unwrap();
    for name in ["one", "out"] {
        let member = root.join("packages").join(name);
        std::fs::create_dir_all(&member).unwrap();
        let path = member.join("package.json");
        std::fs::write(&path, "{}").unwrap();
        let dir = node_resolution_directory(&path);
        assert_eq!(&dir, if name == "out" { &member } else { &root });
    }
}

/// pnpm はマニフェスト検出と同じ範囲だけを扱う。
pub(crate) fn node_resolution_directory(manifest: &Path) -> PathBuf {
    let parent = manifest.parent().unwrap_or(Path::new("."));
    let parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let manifest = parent.join("package.json");
    for directory in parent.ancestors() {
        if directory == parent {
            if [
                "pnpm-lock.yaml",
                "package-lock.json",
                "npm-shrinkwrap.json",
                "yarn.lock",
                "bun.lock",
                "bun.lockb",
            ]
            .iter()
            .any(|filename| !matches!(std::fs::symlink_metadata(directory.join(filename)), Err(error) if error.kind() == std::io::ErrorKind::NotFound))
            {
                return directory.to_path_buf();
            }
        } else if (directory.join("pnpm-workspace.yaml").is_file()
            && detect_manifests(directory).iter().any(|candidate| {
                candidate.language == Language::Node
                    && std::fs::canonicalize(&candidate.path).is_ok_and(|path| path == manifest)
            }))
            || (!directory.join("pnpm-workspace.yaml").is_file()
                && package_workspace(directory, &parent))
        {
            return directory.to_path_buf();
        }
        // 子リポジトリや .depup の外にあるワークスペースへ書き込まない。
        if directory.join(".git").exists() || directory.join(".depup").is_file() {
            break;
        }
    }
    parent
}

/// 更新のない member も含め、共有 lock の最も厳しい policy を採る。
pub(crate) fn node_scopes(
    manifests: &[ManifestUpdateResult],
    policy_for: impl Fn(&Path) -> Result<AgePolicy, String>,
) -> Vec<NodeScope> {
    let mut groups: BTreeMap<PathBuf, (BTreeSet<PathBuf>, Vec<PathBuf>)> = BTreeMap::new();
    for manifest in manifests
        .iter()
        .filter(|manifest| manifest.language == Language::Node)
    {
        let (members, updated) = groups
            .entry(node_resolution_directory(&manifest.path))
            .or_default();
        members.insert(manifest.path.clone());
        if manifest.has_updates() {
            updated.push(manifest.path.clone());
        }
    }
    groups
        .into_iter()
        .map(|(directory, (mut members, updated))| {
            members.extend(
                detect_manifests(&directory)
                    .into_iter()
                    .filter(|manifest| manifest.language == Language::Node)
                    .map(|manifest| manifest.path),
            );
            let policy = (|| {
                let mut policy = policy_for(&directory)?;
                for member in members {
                    if let Some(parent) = member.parent() {
                        policy.merge(&policy_for(parent)?);
                    }
                }
                Ok(policy)
            })();
            NodeScope {
                directory,
                policy,
                updated,
            }
        })
        .collect()
}
