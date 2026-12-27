//! OSV の比較に使う、公開 npm の直接依存の解決版。
use super::*;

/// `program` は pnpm の lock を読む実行ファイル (npm の lock は直接読むので使わない)。
pub(crate) async fn osv_lock_snapshot(
    directory: &Path,
    manager: &str,
    baseline: bool,
    program: &Path,
) -> Result<(Vec<u8>, BTreeSet<(String, String)>), String> {
    if manager == "pnpm" {
        if baseline {
            return pnpm_osv_baseline(directory, program).await;
        }
        let (bytes, snapshot) = refresh_snapshot(directory, program).await?;
        return Ok((bytes, osv_packages(&snapshot)?));
    }
    if manager != "npm" {
        return Err("unsupported OSV lockfile".into());
    }
    let path = directory.join(npm_lock_name(directory));
    let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
    let lock: Value = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    verify_npm_manifest_dependencies(directory, &lock)?;
    let snapshot = parse_npm_snapshot(&lock)?;
    if std::fs::read(path).map_err(|error| error.to_string())? != bytes {
        return Err("npm lock changed during OSV snapshot".into());
    }
    Ok((bytes, osv_packages(&snapshot)?))
}

async fn pnpm_osv_baseline(
    directory: &Path,
    program: &Path,
) -> Result<(Vec<u8>, BTreeSet<(String, String)>), String> {
    let (_, bytes, snapshot) = pnpm_baseline_graph(directory, program, false).await?;
    Ok((bytes, osv_packages(&snapshot)?))
}

/// install 直前だけ、同じ pnpm が読んだグラフから両方の基準を作る。
/// age は元の版、OSV は実効 registry を確かめた公開版だけを使う。
pub(crate) async fn pnpm_install_baselines(
    directory: &Path,
    program: &Path,
) -> (NodeBaseline, NodeBaseline) {
    if let Err(e) = std::fs::symlink_metadata(directory.join("pnpm-lock.yaml"))
        && e.kind() == std::io::ErrorKind::NotFound
    {
        let empty = NodeBaseline::Known(BTreeSet::new());
        return (empty.clone(), empty);
    }
    match pnpm_baseline_graph(directory, program, true).await {
        Ok((packages, _, snapshot)) => (
            NodeBaseline::Known(packages),
            osv_packages(&snapshot).map_or_else(NodeBaseline::Unknown, NodeBaseline::Known),
        ),
        Err(error) => (
            NodeBaseline::Unknown(error.clone()),
            NodeBaseline::Unknown(error),
        ),
    }
}

async fn pnpm_baseline_graph(
    directory: &Path,
    program: &Path,
    keep_age: bool,
) -> Result<(BTreeSet<(String, String)>, Vec<u8>, LockSnapshot), String> {
    // manifest の書き換え後の警告は、実行前の版の同一性を失わせない。
    let deadline = Instant::now() + NODE_AUDIT_BUDGET;
    let path = directory.join("pnpm-lock.yaml");
    let bytes = read_lock(&path, deadline).await?;
    let (value, _) = list_pnpm_lockfile(directory, program, deadline).await?;
    let mut snapshot = parse_pnpm_snapshot(&value)?;
    drop(value);
    let packages = if keep_age {
        snapshot.packages.clone()
    } else {
        BTreeSet::new()
    };
    verify_pnpm_registry_sources(directory, program, &mut snapshot, deadline).await?;
    if read_lock(&path, deadline).await? != bytes {
        return Err("pnpm lock changed during OSV baseline verification".into());
    }
    Ok((packages, bytes, snapshot))
}

pub(crate) fn osv_packages(snapshot: &LockSnapshot) -> Result<BTreeSet<(String, String)>, String> {
    if let Some(unknown) = snapshot
        .unverified
        .iter()
        .find(|item| item.kind == UnverifiedKind::Unconfirmed)
    {
        return Err(format!(
            "{} {} is unconfirmed for OSV: {}",
            unknown.name, unknown.version, unknown.reason
        ));
    }
    Ok(snapshot.packages.clone())
}

type SnapshotEntry = std::sync::Arc<tokio::sync::OnceCell<Result<LockSnapshot, String>>>;

/// 更新前の OSV 比較専用。書き込み後の監査には使い回さない。
#[derive(Default)]
pub(crate) struct BaselineCache {
    pnpm: std::sync::Mutex<BTreeMap<PathBuf, SnapshotEntry>>,
    npm: tokio::sync::Mutex<NpmBaselines>,
}

#[derive(Default)]
struct NpmBaselines {
    by_root: BTreeMap<PathBuf, NpmBaseline>,
    #[cfg(test)]
    parses: usize,
    #[cfg(test)]
    validations: usize,
}

struct NpmBaseline {
    inputs: NpmInputs,
    packages: Result<serde_json::Map<String, Value>, String>,
}

/// 同じルートでも shrinkwrap の有無で採用する lock が変わる。
/// 必須依存の検証に使ったルートの package.json もバイト列で照合する。
#[derive(PartialEq)]
struct NpmInputs {
    lock_name: &'static str,
    lock: Vec<u8>,
    manifest: Vec<u8>,
}

impl NpmInputs {
    fn read(root: &Path) -> Result<Self, String> {
        let lock_name = npm_lock_name(root);
        Ok(Self {
            lock_name,
            lock: std::fs::read(root.join(lock_name)).map_err(|error| error.to_string())?,
            manifest: std::fs::read(root.join("package.json"))
                .map_err(|error| error.to_string())?,
        })
    }
}

impl NpmBaselines {
    fn parse(&mut self, inputs: &NpmInputs) -> Result<serde_json::Map<String, Value>, String> {
        #[cfg(test)]
        {
            self.parses += 1;
        }
        let mut lock: Value =
            serde_json::from_slice(&inputs.lock).map_err(|error| error.to_string())?;
        parse_npm_snapshot(&lock)?;
        #[cfg(test)]
        {
            self.validations += 1;
        }
        verify_npm_dependencies(&inputs.manifest, &lock)?;
        let Value::Object(packages) = lock["packages"].take() else {
            return Err("invalid npm lock".into());
        };
        Ok(packages)
    }

    fn direct(
        &mut self,
        root: &Path,
        inputs: NpmInputs,
        manifest: &Path,
        issuer: &str,
    ) -> Result<BTreeMap<String, (String, String)>, String> {
        if self
            .by_root
            .get(root)
            .is_none_or(|entry| entry.inputs != inputs)
        {
            // 壊れた lock も同じ内容の間はメンバーごとに検証し直さない。
            let packages = self.parse(&inputs);
            self.by_root
                .insert(root.to_owned(), NpmBaseline { inputs, packages });
        }
        let entry = &self.by_root[root];
        let packages = entry.packages.as_ref().map_err(Clone::clone)?;
        let member;
        let bytes = if issuer.is_empty() {
            &entry.inputs.manifest
        } else {
            member = std::fs::read(manifest).map_err(|error| error.to_string())?;
            &member
        };
        let result = npm_direct_dependencies(bytes, issuer, packages)?;
        if !NpmInputs::read(root).is_ok_and(|after| after == entry.inputs) {
            self.by_root.remove(root);
            return Err("npm lock or package.json changed while reading OSV baseline".into());
        }
        Ok(result)
    }
}

impl BaselineCache {
    /// マップを触るのはルート別の待ち合わせ先を得る間だけ。pnpm の実行は別のルートを待たせない。
    pub(crate) fn entry(&self, directory: &Path) -> SnapshotEntry {
        self.pnpm
            .lock()
            .unwrap()
            .entry(directory.into())
            .or_default()
            .clone()
    }
}

pub(crate) async fn osv_direct_baselines(
    manifest: &Path,
    cache: &BaselineCache,
    directory: &Path,
) -> BTreeMap<String, (String, String)> {
    read_direct(manifest, cache, directory, || {
        resolve_program("pnpm", directory)
    })
    .await
    .unwrap_or_default()
}

async fn read_direct(
    manifest: &Path,
    cache: &BaselineCache,
    directory: &Path,
    pnpm: impl FnOnce() -> PathBuf,
) -> Result<BTreeMap<String, (String, String)>, String> {
    let parent = manifest.parent().ok_or("manifest has no directory")?;
    let manager = crate::package_manager::SystemPackageManager::new()
        .resolve_package_manager(crate::domain::Language::Node, directory)
        .map(|(_, manager)| manager);
    if manager == Some("pnpm") && directory.join("pnpm-lock.yaml").is_file() {
        // マニフェストを書き換える前の比較なので、起動時の PATH の pnpm で読む。
        let entry = cache.entry(directory);
        let snapshot = entry
            .get_or_init(|| async {
                refresh_snapshot(directory, &pnpm())
                    .await
                    .map(|(_, snapshot)| snapshot)
            })
            .await
            .as_ref()
            .map_err(Clone::clone)?;
        let importer = parent.canonicalize().map_err(|error| error.to_string())?;
        return Ok(snapshot
            .direct_edges
            .get(&importer)
            .into_iter()
            .flatten()
            .filter(|(_, pair)| {
                snapshot.packages.contains(*pair)
                    && !snapshot
                        .unverified
                        .iter()
                        .any(|unknown| (&unknown.name, &unknown.version) == (&pair.0, &pair.1))
            })
            .map(|(key, pair)| (key.clone(), pair.clone()))
            .collect());
    }
    if manager != Some("npm") {
        return Ok(BTreeMap::new());
    }
    let parent = parent.canonicalize().map_err(|error| error.to_string())?;
    let root = directory
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let issuer = parent
        .strip_prefix(&root)
        .map_err(|error| error.to_string())?
        .to_str()
        .ok_or("invalid importer path")?
        .replace('\\', "/");
    let mut baselines = cache.npm.lock().await;
    baselines.direct(&root, NpmInputs::read(&root)?, manifest, &issuer)
}

fn npm_direct_dependencies(
    manifest: &[u8],
    issuer: &str,
    packages: &serde_json::Map<String, Value>,
) -> Result<BTreeMap<String, (String, String)>, String> {
    let manifest: Value = serde_json::from_slice(crate::manifest::strip_utf8_bom_bytes(manifest))
        .map_err(|error| error.to_string())?;
    let mut result = BTreeMap::new();
    for section in ["dependencies", "devDependencies", "optionalDependencies"] {
        for (key, _) in manifest
            .get(section)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if let Some(record) = resolve_npm_dependency(issuer, key, packages) {
                let mut snapshot = LockSnapshot::default();
                collect_package(&mut snapshot, key, record);
                if snapshot.unverified.is_empty() && snapshot.packages.len() == 1 {
                    result.insert(key.clone(), snapshot.packages.into_iter().next().unwrap());
                }
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 同時に要求した8件のうち、同じルートの pnpm list は失敗した場合も一度だけ。
    #[cfg(unix)]
    #[tokio::test]
    async fn pnpm_baseline_requests_share_only_their_root() {
        let temp = tempfile::tempdir().unwrap();
        let pnpm = temp.path().join("pnpm");
        crate::test_support::exec::write_script(
            &pnpm,
            "#!/bin/sh\necho \"$1\" >> calls\nsleep 0.03\nexit 1\n",
            0o755,
        );
        for roots in [1, 8] {
            let cache = BaselineCache::default();
            let directories: Vec<_> = (0..roots)
                .map(|index| {
                    let dir = temp.path().join(format!("{roots}-{index}"));
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(dir.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
                    std::fs::write(dir.join("package.json"), "{}").unwrap();
                    dir
                })
                .collect();
            let start = std::time::Instant::now();
            let (cache, program) = (&cache, &pnpm);
            stream::iter(directories.iter().cycle().take(8))
                .for_each_concurrent(4, |dir| async move {
                    let result =
                        read_direct(&dir.join("package.json"), cache, dir, || program.clone())
                            .await;
                    assert!(result.unwrap_err().contains("pnpm list"));
                })
                .await;
            for dir in directories {
                assert_eq!(
                    std::fs::read_to_string(dir.join("calls")).unwrap(),
                    "list\n"
                );
            }
            eprintln!(
                "{roots} roots, 8 requests, {roots} pnpm list, elapsed={:?}",
                start.elapsed()
            );
        }
    }

    #[tokio::test]
    async fn missing_pnpm_lock_needs_no_list_for_either_baseline() {
        let temp = tempfile::tempdir().unwrap();
        let empty = NodeBaseline::Known(BTreeSet::new());
        assert_eq!(
            pnpm_install_baselines(temp.path(), &temp.path().join("absent")).await,
            (empty.clone(), empty)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn one_pnpm_list_supplies_age_and_osv_with_separate_source_checks() {
        let temp = tempfile::tempdir().unwrap();
        let program = temp.path().join("pnpm");
        let lock = temp.path().join("pnpm-lock.yaml");
        let calls = temp.path().join("calls");
        let example = BTreeSet::from([("example".to_owned(), "1.0.0".to_owned())]);
        for (registry, edit) in [
            ("https://registry.npmjs.org/", ""),
            ("https://packages.example.com/", ""),
            (
                "https://registry.npmjs.org/",
                "echo changed >> pnpm-lock.yaml",
            ),
        ] {
            std::fs::write(&lock, "lockfileVersion: '9.0'\n").unwrap();
            std::fs::write(&calls, "").unwrap();
            crate::test_support::exec::write_script(
                &program,
                &format!(
                    r#"#!/bin/sh
if [ "$1" = config ]; then
  {edit}
  printf '%s\n' '"{registry}"'
else
  echo list >> calls
  printf '%s\n' '[{{"dependencies":{{"example":{{"version":"1.0.0","resolved":"https://registry.npmjs.org/example/-/example-1.0.0.tgz"}}}}}}]'
  echo 'manifest differs from lockfile' >&2
fi
"#
                ),
                0o755,
            );
            let (age, osv) = pnpm_install_baselines(temp.path(), &program).await;
            assert_eq!(std::fs::read_to_string(&calls).unwrap(), "list\n");
            if !edit.is_empty() {
                assert!(matches!(age, NodeBaseline::Unknown(_)));
                assert!(matches!(osv, NodeBaseline::Unknown(_)));
            } else {
                assert_eq!(age, NodeBaseline::Known(example.clone()));
                let expected = if registry.contains("npmjs") {
                    example.clone()
                } else {
                    BTreeSet::new()
                };
                assert_eq!(osv, NodeBaseline::Known(expected));
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pnpm_osv_baseline_allows_stale_manifest_warnings_but_requires_public_identity() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("pnpm-lock.yaml"),
            "lockfileVersion: '9.0'\n",
        )
        .unwrap();
        let program = temp.path().join("pnpm");
        for (registry, permitted) in [
            ("\"https://registry.npmjs.org/\"", true),
            ("not-json", false),
        ] {
            crate::test_support::exec::write_script(
                &program,
                &format!(
                    r#"#!/bin/sh
if [ "$1" = config ]; then
  printf '%s\n' '{registry}'
else
  printf '%s\n' '[{{"dependencies":{{"example":{{"version":"1.0.0","resolved":"https://registry.npmjs.org/example/-/example-1.0.0.tgz"}}}}}}]'
  printf '%s\n' 'manifest differs from lockfile' >&2
fi
"#
                ),
                0o755,
            );
            let result = pnpm_osv_baseline(temp.path(), &program).await;
            assert_eq!(result.is_ok(), permitted, "{result:?}");
            if let Ok((_, packages)) = result {
                assert!(packages.contains(&("example".into(), "1.0.0".into())));
            }
        }
    }

    fn npm_alias(version: &str) -> Value {
        serde_json::json!({
            "name": "real",
            "version": version,
            "resolved": format!("https://registry.npmjs.org/real/-/real-{version}.tgz"),
        })
    }

    #[tokio::test]
    async fn npm_workspace_validates_once_and_resolves_each_importer() {
        for count in [1, 10, 50] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            std::fs::write(
                root.join("package.json"),
                r#"{"workspaces":["packages/*"]}"#,
            )
            .unwrap();
            let member = serde_json::json!({
                "dependencies":{"alias":"npm:real@^1", "local":"file:../local"}
            });
            let mut lock = serde_json::json!({"lockfileVersion":3,"packages":{
                "":{},
                "node_modules/alias":npm_alias("1.0.0"),
                "node_modules/local":{"link":true,"resolved":"packages/local"},
                "packages/local":{"name":"local","version":"1.0.0"}
            }});
            let mut config = String::new();
            for i in 0..count {
                let path = format!("packages/member-{i}");
                config.push_str(&format!("{path}\n"));
                std::fs::create_dir_all(root.join(&path)).unwrap();
                std::fs::write(root.join(&path).join("package.json"), member.to_string()).unwrap();
                lock["packages"][&path] = member.clone();
                if i % 2 == 0 {
                    lock["packages"][format!("{path}/node_modules/alias")] = npm_alias("1.1.0");
                }
            }
            std::fs::write(root.join(".depup"), config).unwrap();
            std::fs::write(root.join("package-lock.json"), lock.to_string()).unwrap();
            let config = crate::config::DepupConfig::from_dir(root).unwrap();
            assert_eq!(config.directories.len(), count);
            let cache = BaselineCache::default();
            let mut workspaces = crate::node_scope::NodeWorkspaces::default();
            for (i, dir) in config.directories.iter().enumerate() {
                let manifest = dir.join("package.json");
                let directory = workspaces.directory(&manifest);
                let result = osv_direct_baselines(&manifest, &cache, &directory).await;
                let version = if i % 2 == 0 { "1.1.0" } else { "1.0.0" };
                assert_eq!(result.len(), 1, "{result:?}");
                assert_eq!(result["alias"], ("real".into(), version.into()));
            }
            let npm = cache.npm.lock().await;
            assert_eq!((npm.parses, npm.validations), (1, 1), "{count} members");
        }
    }

    #[tokio::test]
    async fn npm_baseline_rechecks_changed_locks_and_root_requirements() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let manifest = root.join("package.json");
        let lock = root.join("package-lock.json");
        let shrinkwrap = root.join("npm-shrinkwrap.json");
        let original = r#"{"dependencies":{"alias":"npm:real@^1"}}"#;
        let json = |version| {
            serde_json::json!({"lockfileVersion":2,"packages":{
                "":{}, "node_modules/alias":npm_alias(version)
            }})
            .to_string()
        };
        let cache = BaselineCache::default();
        std::fs::write(&manifest, original).unwrap();
        std::fs::write(&lock, json("1.0.0")).unwrap();
        assert_eq!(
            osv_direct_baselines(&manifest, &cache, root).await["alias"].1,
            "1.0.0"
        );
        std::fs::write(&lock, json("1.1.0")).unwrap();
        assert_eq!(
            osv_direct_baselines(&manifest, &cache, root).await["alias"].1,
            "1.1.0"
        );
        std::fs::write(&shrinkwrap, "{").unwrap();
        for _ in 0..2 {
            assert!(
                osv_direct_baselines(&manifest, &cache, root)
                    .await
                    .is_empty()
            );
        }
        std::fs::write(&shrinkwrap, json("1.2.0")).unwrap();
        assert_eq!(
            osv_direct_baselines(&manifest, &cache, root).await["alias"].1,
            "1.2.0"
        );
        std::fs::write(
            &manifest,
            r#"{"dependencies":{"alias":"npm:real@^1","missing":"1"}}"#,
        )
        .unwrap();
        for _ in 0..2 {
            assert!(
                osv_direct_baselines(&manifest, &cache, root)
                    .await
                    .is_empty()
            );
        }
        std::fs::write(&manifest, original).unwrap();
        assert_eq!(
            osv_direct_baselines(&manifest, &cache, root).await["alias"].1,
            "1.2.0"
        );
        let npm = cache.npm.lock().await;
        assert_eq!((npm.parses, npm.validations), (6, 5));
    }

    #[test]
    fn npm_baseline_discards_changes_during_a_read_even_on_cache_hits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let manifest = root.join("package.json");
        let lock = root.join("package-lock.json");
        let content = serde_json::json!({"lockfileVersion":3,"packages":{
            "":{}, "node_modules/alias":npm_alias("1.0.0")
        }})
        .to_string();
        for change in ["lock", "manifest", "shrinkwrap"] {
            std::fs::write(&manifest, r#"{"dependencies":{"alias":"npm:real@^1"}}"#).unwrap();
            std::fs::write(&lock, &content).unwrap();
            let mut cache = NpmBaselines::default();
            let read = || NpmInputs::read(root).unwrap();
            assert_eq!(
                cache.direct(root, read(), &manifest, "").unwrap()["alias"].1,
                "1.0.0"
            );
            let before = read();
            match change {
                "lock" => std::fs::write(&lock, content.replace("1.0.0", "1.1.0")),
                "manifest" => std::fs::write(&manifest, "{}"),
                _ => std::fs::write(root.join("npm-shrinkwrap.json"), &content),
            }
            .unwrap();
            assert!(
                cache.direct(root, before, &manifest, "").is_err(),
                "{change}"
            );
            assert!(cache.by_root.is_empty());
        }
    }

    #[tokio::test]
    async fn npm_osv_baseline_tracks_aliases_and_excludes_private_sources() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = temp.path().join("package.json");
        std::fs::write(&manifest, r#"{"dependencies":{"alias":"npm:real@^1.0.0"}}"#).unwrap();
        let path = temp.path().join("package-lock.json");
        for (host, expected) in [
            ("registry.npmjs.org", true),
            ("packages.example.com", false),
        ] {
            let lock = serde_json::json!({"lockfileVersion":3,"packages":{
                "":{"dependencies":{"alias":"npm:real@^1.0.0"}},
                "node_modules/alias":{"name":"real","version":"1.4.0","resolved":format!("https://{host}/real/-/real-1.4.0.tgz")}
            }});
            std::fs::write(&path, serde_json::to_vec(&lock).unwrap()).unwrap();
            let baseline =
                osv_direct_baselines(&manifest, &BaselineCache::default(), temp.path()).await;
            if expected {
                assert_eq!(baseline["alias"], ("real".into(), "1.4.0".into()));
            } else {
                assert!(baseline.is_empty());
            }
        }
    }
}
