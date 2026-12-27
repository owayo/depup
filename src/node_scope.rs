//! Node の install と lock 監査が共有する解決単位と age ポリシー。

use crate::domain::{Language, ManifestUpdateResult};
#[cfg(test)]
use crate::manifest::workspace_counts;
use crate::manifest::{ManifestDetection, detect_manifests_with_warnings, detect_node_manifests};
use crate::update::AgePolicy;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub(crate) struct NodeScope {
    pub directory: PathBuf,
    pub policy: Result<AgePolicy, String>,
    /// この実行で処理したマニフェストだけを入力順に持つ。
    pub manifests: Vec<PathBuf>,
    pub updated: Vec<PathBuf>,
}

/// 1 回の読み取り中でのみ共有する。書き込みや install 後の検証には新しく作る。
#[derive(Default)]
pub(crate) struct NodeWorkspaces {
    roots: HashMap<PathBuf, Workspace>,
    directories: HashMap<PathBuf, PathBuf>,
}

struct Workspace {
    manifests: Vec<PathBuf>,
    normalized: Option<HashSet<PathBuf>>,
}

impl Workspace {
    fn new(manifests: Vec<PathBuf>) -> Self {
        Self {
            manifests,
            normalized: None,
        }
    }

    fn contains(&mut self, manifest: &Path) -> bool {
        let members = self.normalized.get_or_insert_with(|| {
            #[cfg(test)]
            workspace_counts::record(|counts| {
                counts.canonicalize += self.manifests.len();
                counts.path_checks += self.manifests.len();
            });
            self.manifests
                .iter()
                .filter_map(|path| path.canonicalize().ok())
                .collect()
        });
        #[cfg(test)]
        workspace_counts::record(|counts| counts.path_checks += 1);
        members.contains(manifest)
    }
}

impl NodeWorkspaces {
    /// 最初の検出結果を所属確認にも使う。表示用のパスはそのまま残す。
    pub(crate) fn detect(&mut self, dir: &Path) -> ManifestDetection {
        let detection = detect_manifests_with_warnings(dir);
        if dir.join("pnpm-workspace.yaml").is_file() {
            #[cfg(test)]
            workspace_counts::record(|counts| counts.canonicalize += 1);
            if let Ok(root) = dir.canonicalize() {
                let manifests = detection
                    .manifests
                    .iter()
                    .filter(|info| info.language == Language::Node)
                    .filter_map(|info| info.path.strip_prefix(dir).ok())
                    .map(|relative| root.join(relative))
                    .collect();
                self.roots.insert(root, Workspace::new(manifests));
            }
        }
        detection
    }

    fn workspace(&mut self, root: &Path) -> &mut Workspace {
        self.roots
            .entry(root.to_path_buf())
            .or_insert_with(|| Workspace::new(detect_node_manifests(root)))
    }

    pub(crate) fn manifests(&mut self, root: &Path) -> &[PathBuf] {
        &self.workspace(root).manifests
    }

    pub(crate) fn directory(&mut self, manifest: &Path) -> PathBuf {
        if let Some(directory) = self.directories.get(manifest) {
            return directory.clone();
        }
        let directory = resolve_directory(self, manifest);
        self.directories
            .insert(manifest.to_owned(), directory.clone());
        directory
    }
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

#[cfg(test)]
#[test]
fn pnpm_workspace_is_expanded_once_per_phase_in_detection_order() {
    for count in [10, 100, 500] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            "packages: ['packages/*']\n",
        )
        .unwrap();
        let expected: Vec<_> = (0..count)
            .map(|index| root.join(format!("packages/pkg-{index:03}/package.json")))
            .collect();
        for path in expected.iter().rev() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, r#"{"dependencies":{"example":"^1.0.0"}}"#).unwrap();
        }
        workspace_counts::take();
        let mut workspaces = NodeWorkspaces::default();
        let detection = workspaces.detect(&root);
        let paths: Vec<_> = detection.manifests.into_iter().map(|m| m.path).collect();
        assert_eq!(paths, expected);
        for path in &paths {
            assert_eq!(workspaces.directory(path), root);
            assert_eq!(workspaces.directory(path), root);
        }
        let counts = workspace_counts::take();
        eprintln!("{count} members: {counts:?}");
        assert_eq!(counts.expansions, 1);
        assert_eq!(counts.read_dir, 1);
        assert!(counts.canonicalize <= 4 * count + 1);
        assert!(counts.path_checks <= 4 * count);
    }
}

#[cfg(test)]
#[test]
fn pnpm_resolution_respects_locks_boundaries_exclusions_and_changes_between_phases() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        "packages: ['packages/*', '!packages/out']\n",
    )
    .unwrap();
    let mut workspaces = NodeWorkspaces::default();
    for (name, marker) in [
        ("out", None),
        ("locked", Some("package-lock.json")),
        ("repo", Some(".git")),
        ("nested", Some(".depup")),
        ("in", None),
    ] {
        let member = root.join("packages").join(name);
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(member.join("package.json"), "{}").unwrap();
        if let Some(marker) = marker {
            std::fs::write(member.join(marker), "").unwrap();
        }
    }
    for name in ["out", "locked", "repo", "nested", "in"] {
        let member = root.join("packages").join(name);
        let resolved = workspaces.directory(&member.join("package.json"));
        assert_eq!(&resolved, if name == "in" { &root } else { &member });
    }
    let member = root.join("packages/in");
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        "packages: ['packages/out']\n",
    )
    .unwrap();
    let mut after_write = NodeWorkspaces::default();
    assert_eq!(after_write.directory(&member.join("package.json")), member);
    assert_eq!(
        after_write.directory(&root.join("packages/out/package.json")),
        root
    );
}

#[cfg(test)]
#[cfg(unix)]
#[test]
fn pnpm_workspace_excludes_links_outside_the_project() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().canonicalize().unwrap();
    let root = parent.join("workspace");
    std::fs::create_dir_all(root.join("packages")).unwrap();
    std::fs::write(
        root.join("pnpm-workspace.yaml"),
        "packages: ['packages/*']\n",
    )
    .unwrap();
    let outside = parent.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("package.json"), "{}").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("packages/link")).unwrap();
    let mut workspaces = NodeWorkspaces::default();
    assert!(workspaces.detect(&root).manifests.is_empty());
    assert!(NodeWorkspaces::default().manifests(&root).is_empty());
    assert_eq!(
        workspaces.directory(&root.join("packages/link/package.json")),
        outside
    );
}

#[cfg(test)]
pub(crate) fn node_resolution_directory(manifest: &Path) -> PathBuf {
    NodeWorkspaces::default().directory(manifest)
}

/// pnpm はマニフェスト検出と同じ範囲だけを扱う。
fn resolve_directory(workspaces: &mut NodeWorkspaces, manifest: &Path) -> PathBuf {
    let parent = manifest.parent().unwrap_or(Path::new("."));
    #[cfg(test)]
    workspace_counts::record(|counts| counts.canonicalize += 1);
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
        } else {
            let member = if directory.join("pnpm-workspace.yaml").is_file() {
                workspaces.workspace(directory).contains(&manifest)
            } else {
                package_workspace(directory, &parent)
            };
            if member {
                return directory.to_path_buf();
            }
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
    workspaces: &mut NodeWorkspaces,
    manifests: &[ManifestUpdateResult],
    policy_for: impl Fn(&Path) -> Result<AgePolicy, String>,
) -> Vec<NodeScope> {
    let mut groups: BTreeMap<PathBuf, (Vec<PathBuf>, Vec<PathBuf>)> = BTreeMap::new();
    for manifest in manifests
        .iter()
        .filter(|manifest| manifest.language == Language::Node)
    {
        let (members, updated) = groups
            .entry(workspaces.directory(&manifest.path))
            .or_default();
        members.push(manifest.path.clone());
        if manifest.has_updates() {
            updated.push(manifest.path.clone());
        }
    }
    groups
        .into_iter()
        .map(|(directory, (manifests, updated))| {
            let members: BTreeSet<_> = manifests
                .iter()
                .chain(workspaces.manifests(&directory))
                .collect();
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
                manifests,
                updated,
            }
        })
        .collect()
}
