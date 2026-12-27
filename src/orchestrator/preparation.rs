//! 設定と所属は入力順に確定し、外部コマンドと通信の待ち時間だけを重ねる。
use super::*;
use crate::pnpm_overrides::PnpmOverrides;
use crate::registry::PypiReleases;
use chrono::{DateTime, Utc};
use std::sync::Mutex;
use tokio::sync::{OnceCell, Semaphore};

#[cfg(test)]
mod tests;

/// 巨大な pnpm のグラフを同時に読み込むルート数を抑える。
const MANIFEST_LIMIT: usize = 4;
/// 従来のマニフェスト内の上限を、PyPI と所有者の照会全体で共有する。
pub(super) const REQUEST_LIMIT: usize = 6;

pub(super) struct Preparation {
    pub(super) requests: Semaphore,
    pypi: Mutex<BTreeMap<String, Arc<PypiPackage>>>,
    #[cfg(test)]
    pub(super) pypi_url: Option<String>,
}

impl Preparation {
    pub(super) fn new() -> Self {
        Self {
            requests: Semaphore::new(REQUEST_LIMIT),
            pypi: Default::default(),
            #[cfg(test)]
            pypi_url: None,
        }
    }
}

type VerifiedReleases = Arc<OnceCell<Arc<PypiReleases>>>;

/// 配布ファイルの一覧は名前ごとに共有する。証明が必要な範囲は cutoff ごとに異なる。
#[derive(Default)]
struct PypiPackage {
    metadata: OnceCell<Option<crate::registry::PypiMetadata>>,
    releases: Mutex<BTreeMap<Option<DateTime<Utc>>, VerifiedReleases>>,
}

pub(super) struct NodeChecks<'a, A> {
    workspaces: NodeWorkspaces,
    settings: BTreeMap<PathBuf, Arc<NodeSettings>>,
    auditor: &'a A,
}

impl<'a, A> NodeChecks<'a, A> {
    pub(super) fn new(workspaces: NodeWorkspaces, auditor: &'a A) -> Self {
        Self {
            workspaces,
            settings: BTreeMap::new(),
            auditor,
        }
    }

    fn scope(&mut self, path: &Path) -> Arc<NodeSettings> {
        let directory = self.workspaces.directory(path);
        self.settings
            .entry(directory.clone())
            .or_insert_with(|| {
                Arc::new(NodeSettings {
                    directory,
                    overrides: OnceCell::new(),
                })
            })
            .clone()
    }
}

pub(super) struct NodeSettings {
    pub(super) directory: PathBuf,
    overrides: OnceCell<Result<PnpmOverrides, String>>,
}

impl NodeSettings {
    pub(super) async fn overrides(
        &self,
        auditor: &impl node_preflight::ExistingLockAuditor,
    ) -> Result<&PnpmOverrides, &str> {
        self.overrides
            .get_or_init(|| auditor.overrides(&self.directory))
            .await
            .as_ref()
            .map_err(String::as_str)
    }
}

pub(super) struct CheckPlan<'a> {
    pub(super) manifest: ParsedManifest<'a>,
    pub(super) filter: UpdateFilter,
    pub(super) policy: AgePolicy,
    pub(super) notices: Vec<String>,
    pub(super) age_source: String,
    pub(super) node: Option<Arc<NodeSettings>>,
}

impl Orchestrator {
    pub(super) async fn prepare_manifests<'a>(
        &self,
        parsed: Vec<ParsedManifest<'a>>,
        progress: &Progress,
        mut node: NodeChecks<'_, impl node_preflight::ExistingLockAuditor>,
    ) -> Vec<Result<PreparedManifest<'a>, OrchestratorError>> {
        let mut ages = self.age_resolver();
        let auditor = node.auditor;
        // 別のマニフェストの範囲指定が先に同じ crate の版一覧を取る場合もある。
        // すべての完全一致の宣言を先に集め、同じアダプタで候補を取る (#396)。
        let exact = parsed
            .iter()
            .filter(|manifest| manifest.info.language == Language::Rust)
            .flat_map(|manifest| &manifest.dependencies)
            .filter(|dep| {
                !dep.is_git() && dep.version_spec.kind == crate::domain::VersionSpecKind::Exact
            })
            .map(|dep| dep.name.to_ascii_lowercase())
            .collect();
        let crates_io = Arc::new(
            self.crates_io_adapter()
                .for_direct_dependencies(exact, Arc::clone(&self.versions.published)),
        );
        let crates_io = &crates_io;
        let mut results: Vec<_> = stream::iter(parsed.into_iter().enumerate())
            .map(|(index, manifest)| {
                let info = manifest.info;
                let dir = info.path.parent().unwrap_or(&self.args.path);
                let plan = self
                    .manifest_filter_with_source(&mut ages, dir, info.language)
                    .map_err(|message| OrchestratorError::ManifestParseError {
                        path: info.path.display().to_string(),
                        message,
                    })
                    .map(|(filter, policy, notices, age_source)| {
                        let node = (info.language == Language::Node
                            && manifest
                                .dependencies
                                .iter()
                                .any(|dep| filter.package_filter_skip_reason(dep).is_none()))
                        .then(|| node.scope(&info.path));
                        CheckPlan {
                            manifest,
                            filter,
                            policy,
                            notices: ages.unseen_notices(notices),
                            age_source,
                            node,
                        }
                    });
                async move {
                    let mut messages = Vec::new();
                    let result = match plan {
                        Ok(plan) => {
                            self.prepare_manifest_check(plan, auditor, &mut messages, crates_io)
                                .await
                        }
                        Err(error) => Err(error),
                    };
                    (index, messages, result)
                }
            })
            .buffer_unordered(MANIFEST_LIMIT)
            .collect()
            .await;
        results.sort_unstable_by_key(|(index, _, _)| *index);
        results
            .into_iter()
            .map(|(_, messages, result)| {
                for message in messages {
                    progress.suspend(|| eprintln!("{message}"));
                }
                result
            })
            .collect()
    }

    pub(super) async fn pypi_metadata(
        &self,
        name: String,
        cutoff: DateTime<Utc>,
        verify: bool,
    ) -> (String, Arc<PypiReleases>, Option<String>) {
        let package = self
            .preparation
            .pypi
            .lock()
            .unwrap()
            .entry(name.clone())
            .or_default()
            .clone();
        let mut warning = None;
        let registry = "https://pypi.org";
        #[cfg(test)]
        let registry = self.preparation.pypi_url.as_deref().unwrap_or(registry);
        let metadata = package.metadata.get_or_init(|| async {
            let _permit = self.preparation.requests.acquire().await.unwrap();
            let response = crate::registry::PypiMetadata::fetch(
                &self.client,
                registry,
                &name,
                self.evaluated_at,
                self.global_config.as_ref().map(|config| &config.age_exempt.verified),
            ).await;
            if let Some((metadata, versions)) = response {
                self.versions.cache.lock().await.insert_if_absent((Language::Python, name.clone()), versions);
                Some(metadata)
            } else {
                warning = Some(format!("Warning: PyPI metadata unavailable for {name}. Keeping the normal age cutoff."));
                None
            }
        }).await;
        let Some(metadata) = metadata else {
            return (name, Arc::default(), warning);
        };
        let cutoff = verify.then_some(cutoff);
        let entry = package
            .releases
            .lock()
            .unwrap()
            .entry(cutoff)
            .or_default()
            .clone();
        let releases = entry
            .get_or_init(|| async {
                Arc::new(
                    metadata
                        .releases(&self.client, &self.preparation.requests, &name, cutoff)
                        .await,
                )
            })
            .await
            .clone();
        (name, releases, warning)
    }
}
