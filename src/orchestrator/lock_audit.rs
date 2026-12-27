//! バージョンの候補を取得せず、公開レジストリから解決済みの版を調べる。
use super::*;
use crate::node_lock::{audited_lockfile, osv_lock_snapshot};
use crate::package_manager::{SystemPackageManager, resolve_program};
use crate::registry_sources::RegistrySources;
use futures::{StreamExt, stream};
use serde::Serialize;

#[derive(Default, Serialize)]
pub struct Report {
    pub checked: usize,
    pub findings: Vec<Finding>,
    pub errors: Vec<String>,
}

#[derive(Serialize)]
pub struct Finding {
    pub ecosystem: String,
    pub package: String,
    pub version: String,
    pub advisories: Vec<crate::osv::Advisory>,
    pub malware: bool,
    pub reported_fixes: BTreeMap<String, Vec<String>>,
    pub via: BTreeSet<String>,
}

impl Report {
    pub fn failed(&self) -> bool {
        !self.errors.is_empty() || self.findings.iter().any(|f| f.malware)
    }
}

type Packages = BTreeSet<(String, String)>;

type Graph = crate::cargo_rollback::graph::LockGraph;

fn direct_parents(
    graph: &Graph,
    key: (String, String),
    direct: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut pending = vec![key];
    let mut parents = BTreeSet::new();
    while let Some(node) = pending.pop() {
        if seen.insert(node.clone()) {
            if direct.contains(&node.0) {
                parents.insert(format!("{}@{}", node.0, node.1));
            } else {
                pending.extend(graph.dependents(&node));
            }
        }
    }
    parents
}

async fn locked(path: &Path) -> Result<(Packages, Option<Graph>), String> {
    if path
        .symlink_metadata()
        .map_err(|e| e.to_string())?
        .file_type()
        .is_symlink()
    {
        return Err("refusing to follow a lockfile symlink".into());
    }
    if path.ends_with("Cargo.lock") {
        let (text, entries) = crate::cargo_rollback::audit::read_audit_lock(path)?;
        return Ok((
            entries
                .into_iter()
                .flat_map(|(name, versions)| {
                    versions
                        .into_iter()
                        .map(move |version| (name.clone(), version))
                })
                .collect(),
            Some(Graph::from_lock_content(&text)),
        ));
    }
    let dir = path.parent().ok_or("lockfile has no directory")?;
    let manager = if path.ends_with("pnpm-lock.yaml") {
        "pnpm"
    } else {
        "npm"
    };
    osv_lock_snapshot(dir, manager, true, &resolve_program(manager, dir))
        .await
        .map(|(_, packages)| (packages, None))
}

fn lock_path(
    info: &ManifestInfo,
    boundary: &Path,
    workspaces: &mut NodeWorkspaces,
) -> Option<PathBuf> {
    match info.language {
        Language::Rust => find_cargo_lock_upward(info.path.parent()?, boundary),
        Language::Node => {
            let dir = workspaces.directory(&info.path);
            let (_, manager) =
                SystemPackageManager::new().resolve_package_manager(Language::Node, &dir)?;
            audited_lockfile(&dir,manager).filter(|p| !matches!(p.symlink_metadata(),Err(e) if e.kind()==std::io::ErrorKind::NotFound))
        }
        _ => None,
    }
}

type Query = (&'static str, String, String);

async fn check(checker: &OsvChecker, versions: BTreeSet<Query>, report: &mut Report) {
    // 待ち行列の上限を保ちつつ、通常の照会と同じバッチ化とキャッシュを使う。
    let mut results = stream::iter(versions)
        .map(|(ecosystem, name, version)| async move {
            let result = checker.advisories(ecosystem, &name, &version).await;
            (ecosystem, name, version, result)
        })
        .buffered(100);
    while let Some((ecosystem, package, version, result)) = results.next().await {
        match result {
            Err(message) => report
                .errors
                .push(format!("{ecosystem} {package}@{version}: {message}")),
            Ok(advisories) => {
                report.checked += 1;
                if advisories.is_empty() {
                    continue;
                }
                let malware = advisories.iter().any(|a| {
                    a.id.starts_with("MAL-")
                        || a.aliases.iter().any(|alias| alias.starts_with("MAL-"))
                });
                let reported_fixes = checker
                    .reported_fixes(ecosystem, &package, &version, &advisories)
                    .await;
                report.findings.push(Finding {
                    reported_fixes,
                    via: BTreeSet::new(),
                    ecosystem: ecosystem.into(),
                    package,
                    version,
                    advisories,
                    malware,
                });
            }
        }
    }
}

impl Orchestrator {
    pub async fn audit_locks(&self, directories: &[PathBuf]) -> Report {
        let mut report = Report::default();
        let Some(checker) = self.osv_checker.as_ref() else {
            report.errors.push("OSV is disabled".into());
            return report;
        };
        let mut manifests = vec![];
        let mut workspaces = NodeWorkspaces::default();
        for directory in directories {
            let detection = workspaces.detect(directory);
            report.errors.extend(detection.warnings);
            manifests.extend(
                detection
                    .manifests
                    .into_iter()
                    .filter(|info| matches!(info.language, Language::Node | Language::Rust)),
            );
        }
        let mut errors = vec![];
        let parsed = self.parse_phase(&manifests, &mut Progress::new(false), &mut errors);
        report
            .errors
            .extend(errors.into_iter().map(|e| e.to_string()));
        if parsed.is_empty() {
            report
                .errors
                .push("No supported Cargo or Node manifest found".into());
        }
        let mut queries = BTreeSet::new();
        let mut locks = BTreeMap::new();
        let mut direct: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
        let mut graphs = Vec::new();

        for manifest in parsed {
            let info = manifest.info;
            let source = RegistrySources::for_manifest(info, &self.args.path);
            if let Some(path) = lock_path(info, &self.rust_lock_boundary(), &mut workspaces) {
                if info.language == Language::Rust {
                    direct.entry(path.clone()).or_default().extend(
                        manifest
                            .dependencies
                            .iter()
                            .filter(|d| d.git_source.is_none())
                            .map(|d| d.name.clone()),
                    );
                }
                locks.entry(path).or_insert_with(Vec::new).push(source);
            } else {
                // lock が無い場合は実際の解決版ではなく、宣言に書かれた基準版を調べる。
                for dep in manifest.dependencies {
                    if dep.git_source.is_none()
                        && source.skip_reason(&dep.name).is_none()
                        && semver::Version::parse(dep.version()).is_ok()
                    {
                        queries.insert((
                            info.language.osv_ecosystem().unwrap(),
                            dep.name.clone(),
                            dep.version().to_owned(),
                        ));
                    }
                }
            }
        }

        for (path, sources) in locks {
            let ecosystem = if path.ends_with("Cargo.lock") {
                "crates.io"
            } else {
                "npm"
            };
            match locked(&path).await {
                Ok((entries, graph)) => {
                    if let Some(graph) = graph {
                        graphs.push((graph, direct.remove(&path).unwrap_or_default()));
                    }
                    for (name, version) in entries {
                        if sources.iter().all(|s| s.skip_reason(&name).is_none()) {
                            queries.insert((ecosystem, name, version));
                        }
                    }
                }
                Err(e) => report
                    .errors
                    .push(format!("{}: {e}", crate::user_path::display(&path))),
            }
        }
        check(checker, queries, &mut report).await;
        for finding in &mut report.findings {
            if finding.ecosystem == "crates.io" {
                for (graph, direct) in &graphs {
                    finding.via.extend(direct_parents(
                        graph,
                        (finding.package.clone(), finding.version.clone()),
                        direct,
                    ));
                }
            }
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    #[test]
    fn lock_graph_traces_a_transitive_version_back_to_a_direct_crate() {
        let graph = Graph::from_lock_content(
            "[[package]]\nname='outer'\nversion='1.0.0'\ndependencies=['inner']\n[[package]]\nname='inner'\nversion='2.0.0'\n",
        );
        assert_eq!(
            direct_parents(
                &graph,
                ("inner".into(), "2.0.0".into()),
                &BTreeSet::from(["outer".into()])
            ),
            BTreeSet::from(["outer@1.0.0".into()])
        );
    }

    #[tokio::test]
    async fn without_a_lock_only_public_direct_versions_are_queried() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        std::fs::write(
            dir.join("package.json"),
            r#"{"dependencies":{"public":"^1.2.3","@work/private":"2.0.0"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join(".npmrc"),
            "@work:registry=https://registry.example.com/\n",
        )
        .unwrap();
        let mut app = Orchestrator::new(CliArgs::parse_from([
            "depup",
            "--audit-lock",
            dir.to_str().unwrap(),
        ]))
        .unwrap();
        app.osv_checker = Some(OsvChecker::mock_advisories(&[("1.2.3", Ok(vec![]))]));
        let report = app.audit_locks(&[dir.into()]).await;
        assert_eq!(report.checked, 1);
        assert!(!report.failed(), "{:?}", report.errors);
        std::fs::write(dir.join("package-lock.json"), "{").unwrap();
        let report = app.audit_locks(&[dir.into()]).await;
        assert!(report.failed());
        assert_eq!(report.checked, 0);
    }

    #[tokio::test]
    async fn lock_audit_finds_malware_alias_without_querying_other_sources() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname='example'\nversion='1.0.0'\n",
        )
        .unwrap();
        let lock = "version=4\n[[package]]\nname='public'\nversion='1.2.3'\nsource='registry+https://github.com/rust-lang/crates.io-index'\n[[package]]\nname='private'\nversion='2.0.0'\nsource='registry+https://registry.example.com'\n";
        std::fs::write(dir.join("Cargo.lock"), lock).unwrap();
        let mut app = Orchestrator::new(CliArgs::parse_from([
            "depup",
            "--audit-lock",
            dir.to_str().unwrap(),
        ]))
        .unwrap();
        let advisory = crate::osv::Advisory {
            id: "GHSA-example".into(),
            aliases: vec!["MAL-2026-1".into()],
            severity: crate::osv::Severity::Unknown,
        };
        app.osv_checker = Some(OsvChecker::mock_advisories(&[(
            "1.2.3",
            Ok(vec![advisory]),
        )]));
        let report = app.audit_locks(&[dir.into()]).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.failed());
        assert_eq!(report.checked, 1);
        assert!(report.findings[0].malware);
        assert_eq!(
            std::fs::read_to_string(dir.join("Cargo.lock")).unwrap(),
            lock
        );
    }
}
