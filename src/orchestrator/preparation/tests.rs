use super::*;
use crate::node_lock::NodeLockAuditResult;
use crate::orchestrator::node_preflight::ExistingLockAuditor;
use async_trait::async_trait;
use clap::Parser;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

#[derive(Default)]
struct Requests {
    current: AtomicUsize,
    peak: AtomicUsize,
    starts: Mutex<Vec<(String, Instant)>>,
    finished: Mutex<Option<Instant>>,
}

impl Requests {
    async fn delay(&self, key: String) {
        self.starts.lock().unwrap().push((key, Instant::now()));
        let count = self.current.fetch_add(1, Ordering::Relaxed) + 1;
        self.peak.fetch_max(count, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(30)).await;
        self.current.fetch_sub(1, Ordering::Relaxed);
        *self.finished.lock().unwrap() = Some(Instant::now());
    }

    fn maximum(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }

    async fn serve(&self, listener: TcpListener, count: usize) {
        stream::iter(0..count).then(|_| listener.accept())
            .for_each_concurrent(None, |connection| async move {
                let (stream, _) = connection.unwrap();
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                reader.read_line(&mut request).await.unwrap();
                let path = request.split_whitespace().nth(1).unwrap();
                let mut header = String::new();
                loop {
                    header.clear();
                    assert!(reader.read_line(&mut header).await.unwrap() > 0);
                    if header == "\r\n" { break; }
                }
                self.delay(path.into()).await;
                let body = if path == "/example" {
                    r#"{"name":"example","dist-tags":{"latest":"2.0.0"},"versions":{"1.0.0":{},"2.0.0":{}}}"#.into()
                } else {
                    let name = path.strip_prefix("/pypi/").unwrap().strip_suffix("/json").unwrap();
                    format!(r#"{{"info":{{"name":"{name}"}},"releases":{{}}}}"#)
                };
                let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                reader.get_mut().write_all(response.as_bytes()).await.unwrap();
            }).await;
    }
}

/// pnpm config get overrides の遅延と、ルートごとの失敗を再現する。
#[async_trait]
impl ExistingLockAuditor for Requests {
    async fn supports_bun_age(&self, _: &Path) -> bool {
        unreachable!()
    }
    async fn overrides(&self, directory: &Path) -> Result<PnpmOverrides, String> {
        self.delay(directory.display().to_string()).await;
        if directory.ends_with("broken") {
            Err("invalid settings".into())
        } else {
            Ok(PnpmOverrides::default())
        }
    }
    async fn audit(&self, _: &Path, _: &AgePolicy, _: Option<&ProgressBar>) -> NodeLockAuditResult {
        unreachable!()
    }
}

#[tokio::test]
async fn independent_preparations_overlap_and_members_share_their_root() {
    for shared in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        if shared {
            std::fs::write(root.join("pnpm-workspace.yaml"), "packages: ['apps/*']\n").unwrap();
        }
        let manifests: Vec<_> = (0..8)
            .map(|index| {
                let dir = root.join("apps").join(if index == 1 {
                    "broken".into()
                } else {
                    index.to_string()
                });
                std::fs::create_dir_all(&dir).unwrap();
                let path = dir.join("package.json");
                std::fs::write(&path, r#"{"dependencies":{"example":"^1.0.0"}}"#).unwrap();
                ManifestInfo::new(path, Language::Node)
            })
            .collect();
        let mut args =
            CliArgs::parse_from(["depup", "--dry-run", "--quiet", "--no-age", "--no-osv"]);
        args.path = root.clone();
        let mut orchestrator = Orchestrator::new(args).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        orchestrator.npm =
            NpmAdapter::for_test_registry(format!("http://{}", listener.local_addr().unwrap()));
        let pnpm = Requests::default();
        let http = Requests::default();
        let mut progress = Progress::new(false);
        let start = Instant::now();
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                orchestrator.process_manifests_with_auditor(
                    &manifests,
                    &mut progress,
                    &pnpm,
                    &crate::cargo_scope::SystemCargoScopeResolver
                ),
                http.serve(listener, 1)
            )
        })
        .await
        .unwrap();
        let calls = pnpm.starts.lock().unwrap();
        let roots = if shared { 1 } else { 8 };
        assert_eq!(calls.len(), roots);
        assert_eq!(
            calls
                .iter()
                .map(|(path, _)| path)
                .collect::<BTreeSet<_>>()
                .len(),
            roots
        );
        if shared {
            assert_eq!(pnpm.maximum(), 1);
        } else {
            assert!((2..=MANIFEST_LIMIT).contains(&pnpm.maximum()));
        }
        let prepared = pnpm.finished.lock().unwrap().unwrap() - start;
        let first_version = http.starts.lock().unwrap()[0].1 - start;
        eprintln!(
            "roots={roots}, members=8, preparation={prepared:?}, first version={first_version:?}, peak={}, calls per root=1",
            pnpm.maximum()
        );
        if shared {
            assert!(result.errors.is_empty(), "{:?}", result.errors);
        } else {
            assert!(
                matches!(result.errors.as_slice(), [OrchestratorError::ManifestParseError { path, .. }] if path == &manifests[1].path.display().to_string()),
                "{:?}",
                result.errors
            );
        }
        let expected: Vec<_> = manifests
            .iter()
            .enumerate()
            .filter(|(i, _)| shared || *i != 1)
            .map(|(_, info)| &info.path)
            .collect();
        assert_eq!(result.summary.total_updates(), expected.len());
        assert_eq!(
            result
                .summary
                .by_language(Language::Node)
                .map(|m| &m.path)
                .collect::<Vec<_>>(),
            expected
        );
    }
}

#[tokio::test]
async fn pypi_uses_one_request_per_name_and_a_shared_limit() {
    let mut orchestrator = Orchestrator::new(CliArgs::parse_from(["depup", "--no-osv"])).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    orchestrator.preparation.pypi_url = Some(format!("http://{}", listener.local_addr().unwrap()));
    let http = Requests::default();
    let start = Instant::now();
    let queries = stream::iter(0..16)
        .map(|index| {
            orchestrator.pypi_metadata(
                format!("pkg{}", index % 8),
                orchestrator.evaluated_at,
                index >= 8,
            )
        })
        .buffer_unordered(16)
        .collect::<Vec<_>>();
    let (results, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(queries, http.serve(listener, 8))
    })
    .await
    .unwrap();
    assert!(results.iter().all(|(_, _, warning)| warning.is_none()));
    assert_eq!(
        http.starts
            .lock()
            .unwrap()
            .iter()
            .map(|(path, _)| path)
            .collect::<BTreeSet<_>>()
            .len(),
        8
    );
    assert!((2..=REQUEST_LIMIT).contains(&http.maximum()));
    eprintln!(
        "PyPI: 16 lookups, 8 GET, peak={}, elapsed={:?}",
        http.maximum(),
        start.elapsed()
    );
}
