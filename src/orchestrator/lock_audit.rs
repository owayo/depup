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
        let (_, document) = crate::manifest::cargo_lock::CargoLockDocument::read(path)?;
        return Ok((
            document
                .registry_entries()
                .into_iter()
                .flat_map(|(name, versions)| {
                    versions
                        .into_iter()
                        .map(move |version| (name.clone(), version))
                })
                .collect(),
            Some(Graph::from_packages(&document.lock_packages())),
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
    // 先頭の照会が再試行中でも、ほかの照会を完了順に取り出す (#403)。
    const MAX_IN_FLIGHT: usize = 100;
    // 300 件の測定で、1 件ずつ補充すると小さな querybatch が増えた
    // (measure_lock_audit_batches)。この補充単位は OsvChecker の送信上限とは別に決める。
    const REFILL_SIZE: usize = 16;

    let mut waiting = versions
        .into_iter()
        .enumerate()
        .map(|(index, query)| async move {
            let (ecosystem, name, version) = &query;
            let result = checker.advisories(ecosystem, name, version).await;
            (index, query, result)
        });
    let mut in_flight = stream::FuturesUnordered::new();
    let mut outcomes = Vec::new();
    loop {
        // 残りがすべて入るなら、補充単位に満たなくてもすぐに始める。
        let room = MAX_IN_FLIGHT - in_flight.len();
        if room >= REFILL_SIZE || room >= waiting.len() {
            in_flight.extend(waiting.by_ref().take(room));
        }
        let Some((index, query, result)) = in_flight.next().await else {
            break;
        };
        // 空の応答は件数だけにし、所見とエラーだけを元の順に並べる。
        if let Ok(advisories) = &result {
            report.checked += 1;
            if advisories.is_empty() {
                continue;
            }
        }
        outcomes.push((index, query, result));
    }
    outcomes.sort_unstable_by_key(|&(index, _, _)| index);
    for (_, (ecosystem, package, version), result) in outcomes {
        match result {
            Err(message) => report
                .errors
                .push(format!("{ecosystem} {package}@{version}: {message}")),
            Ok(advisories) => {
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
    use std::time::Duration;

    fn clear_batch(queries: &[serde_json::Value]) -> String {
        serde_json::json!({"results": vec![serde_json::json!({}); queries.len()]}).to_string()
    }

    /// #403: 先頭の応答を返す条件は 101 件目の受信。経過時間で順序を判定しない。
    #[tokio::test]
    async fn slow_first_request_does_not_block_the_next_hundred() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname='example'\nversion='1.0.0'\n[dependencies]\npkg299='1.0.299'\n",
        )
        .unwrap();
        let mut lock = String::from("version=4\n");
        for n in 0..300 {
            lock.push_str(&format!(
                "[[package]]\nname='pkg{n:03}'\nversion='1.0.{n}'\nsource='registry+https://github.com/rust-lang/crates.io-index'\n"
            ));
        }
        lock.push_str("dependencies=['pkg000']\n");
        std::fs::write(dir.join("Cargo.lock"), lock).unwrap();

        let (release, wait) = std::sync::mpsc::channel();
        let wait = std::sync::Mutex::new(wait);
        let (checker, _) = OsvChecker::mock_server(Duration::ZERO, move |_, body| {
            let queries = body["queries"]
                .as_array()
                .map_or(std::slice::from_ref(body), Vec::as_slice);
            if queries
                .iter()
                .any(|query| query["package"]["name"] == "pkg100")
            {
                let _ = release.send(());
            }
            if queries.len() > 1 {
                return ("200 OK", clear_batch(queries));
            }
            match body["package"]["name"].as_str().unwrap() {
                "pkg000" => {
                    // タイムアウトは回帰時にテストを止めるためだけに使う。
                    if wait
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .is_err()
                    {
                        return ("409 Conflict", String::new());
                    }
                    (
                        "200 OK",
                        serde_json::json!({"vulns": [{
                            "id": "TEST-0", "modified": "2026-01-01T00:00:00Z",
                            "affected": [{"package": body["package"],
                                "ranges": [{"type": "SEMVER", "events": [{"fixed": "1.2.3"}]}]}]
                        }]})
                        .to_string(),
                    )
                }
                "pkg001" => ("200 OK", r#"{"vulns":[{"id":"MAL-1"}]}"#.into()),
                "pkg002" | "pkg003" => ("404 Not Found", String::new()),
                _ => ("200 OK", "{}".into()),
            }
        });
        let mut app = Orchestrator::new(CliArgs::parse_from([
            "depup",
            "--audit-lock",
            dir.to_str().unwrap(),
        ]))
        .unwrap();
        app.osv_checker = Some(checker);
        let report = app.audit_locks(&[dir.into()]).await;
        assert_eq!(report.checked, 298, "{:?}", report.errors);
        assert_eq!(report.findings.len(), 2);
        let first = &report.findings[0];
        assert_eq!(first.package, "pkg000");
        assert_eq!(first.reported_fixes["TEST-0"], ["1.2.3"]);
        assert_eq!(first.via, BTreeSet::from(["pkg299@1.0.299".into()]));
        assert_eq!(report.findings[1].package, "pkg001");
        assert!(report.findings[1].malware);
        assert_eq!(
            report.errors,
            [
                "crates.io pkg002@1.0.2: OSV returned status 404 Not Found",
                "crates.io pkg003@1.0.3: OSV returned status 404 Not Found",
            ]
        );
        assert!(report.failed());
    }

    /// ローカル OSV のバッチサイズと総時間を変更前後で見比べる手動測定。
    #[tokio::test]
    #[ignore = "manual measurement with --ignored --nocapture"]
    async fn measure_lock_audit_batches() {
        use std::sync::atomic::{AtomicBool, Ordering};

        for retry in [false, true] {
            let fail_once = AtomicBool::new(retry);
            let (checker, log) =
                OsvChecker::mock_server(Duration::from_millis(30), move |_, body| {
                    if let Some(queries) = body["queries"].as_array() {
                        return ("200 OK", clear_batch(queries));
                    }
                    if body["package"]["name"] == "pkg000"
                        && fail_once.swap(false, Ordering::SeqCst)
                    {
                        return ("503 Service Unavailable", String::new());
                    }
                    ("200 OK", "{}".into())
                });
            let queries = (0..300)
                .map(|n| ("npm", format!("pkg{n:03}"), format!("1.0.{n}")))
                .collect();
            let mut report = Report::default();
            let start = std::time::Instant::now();
            check(&checker, queries, &mut report).await;
            let elapsed = start.elapsed();
            assert_eq!(report.checked, 300);
            assert!(!report.failed(), "{:?}", report.errors);
            let log = log.lock().unwrap();
            let batches: Vec<_> = log
                .iter()
                .filter(|line| line.starts_with("/v1/querybatch "))
                .map(|line| line.split(',').count())
                .collect();
            let single = log.len() - batches.len();
            assert_eq!(
                single + batches.iter().sum::<usize>(),
                300 + usize::from(retry)
            );
            println!("retry={retry} singles={single} batches={batches:?} elapsed={elapsed:?}");
        }
    }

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
        let before = crate::manifest::cargo_lock::parse_count();
        let report = app.audit_locks(&[dir.into()]).await;
        assert_eq!(crate::manifest::cargo_lock::parse_count() - before, 1);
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
