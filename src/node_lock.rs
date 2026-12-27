//! Node lock の実際の解決版を、実行開始時に固定した age cutoff で検査する。
//!
//! pnpm は公式 CLI の lockfile-only graph、npm は shrinkwrap/package-lock v2/v3 を読む。
//! マニフェストの候補を選ぶフィルタと分け、既存版・推移依存も検査する。

use crate::package_manager::resolve_program;
use crate::registry::{HttpClient, NpmAdapter};
use crate::registry_sources::is_public_npm_registry;
use crate::update::AgePolicy;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::{StreamExt, stream};
use indicatif::ProgressBar;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;

const NODE_AUDIT_BUDGET: Duration = Duration::from_secs(180);
const PNPM_LIST_TIMEOUT: Duration = Duration::from_secs(60);
const PUBLICATION_CONCURRENCY: usize = 8;

mod osv_baseline;
mod targets;
pub(crate) use osv_baseline::{
    BaselineCache, osv_direct_baselines, osv_lock_snapshot, osv_packages, pnpm_install_baselines,
};
pub use targets::verify_pnpm_update_targets;
pub(crate) use targets::{DirectEdges, target_failures};

type PublicationDates = HashMap<String, DateTime<Utc>>;

#[derive(Debug, Clone)]
pub struct NodeAgeViolation {
    pub name: String,
    pub version: String,
    pub released_at: DateTime<Utc>,
    pub cutoff: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct NodeUnverifiedDependency {
    pub name: String,
    pub version: String,
    pub reason: String,
    pub kind: UnverifiedKind,
}

/// 確かめられなかった理由の種類。既定の `--install` が更新前へ戻すかどうかを分ける
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnverifiedKind {
    /// 公開 npm の版として確かめるはずが、公開日や実効 registry を確かめられなかった
    Unconfirmed,
    /// 公開 npm と確認できない取得元 (私設 registry、公開 npm の tarball でない取得元)。
    /// depup の監査の範囲外
    OutsideScope,
}

/// install 前の lock にあった公開 npm の版 `(名前, 版)`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeBaseline {
    /// lock が無ければ空
    Known(BTreeSet<(String, String)>),
    /// 読めなかった理由。既存の版と区別できない
    Unknown(String),
}

#[derive(Debug, Default)]
pub struct NodeLockAuditResult {
    pub exemptions: Vec<crate::domain::LockAgeExemption>,
    pub checked: usize,
    pub violations: Vec<NodeAgeViolation>,
    pub unverified: Vec<NodeUnverifiedDependency>,
    /// lock を読めない・検証できなかった (対応している形式なのに確かめられない)
    pub errors: Vec<String>,
    /// 監査に対応していない lock (yarn / bun / npm の形式 1)。失敗として報告するが、
    /// 既定の `--install` が更新前へ戻す理由にはしない
    pub unsupported: Vec<String>,
}

impl NodeLockAuditResult {
    pub fn has_failures(&self) -> bool {
        !self.violations.is_empty()
            || !self.unverified.is_empty()
            || !self.errors.is_empty()
            || !self.unsupported.is_empty()
    }

    /// verbose の有無に関わらず、残った版と確認できなかった理由を表示する。
    pub fn failure_messages(&self) -> Vec<String> {
        self.violations
            .iter()
            .map(|item| {
                format!(
                    "{} {} violates --age: published {}, cutoff {}",
                    item.name,
                    item.version,
                    item.released_at.to_rfc3339(),
                    item.cutoff.to_rfc3339()
                )
            })
            .chain(self.unverified.iter().map(|item| {
                format!(
                    "{} {} could not be checked against --age: {}",
                    item.name, item.version, item.reason
                )
            }))
            .chain(self.errors.iter().cloned())
            .chain(self.unsupported.iter().cloned())
            .collect()
    }
}

#[derive(Debug, Default)]
pub(crate) struct LockSnapshot {
    pub(crate) packages: BTreeSet<(String, String)>,
    unverified: BTreeSet<NodeUnverifiedDependency>,
    pub(crate) protected: BTreeSet<String>,
    pub(crate) direct: BTreeMap<PathBuf, BTreeMap<String, String>>,
    pub(crate) direct_edges: DirectEdges,
    sources: BTreeMap<(String, String), BTreeSet<String>>,
}

/// pnpm 本体の固定版を書き換える前に取得した、同じ解決範囲の lock とグラフ。
#[derive(Debug)]
pub(crate) struct PinBaseline {
    pub directory: PathBuf,
    pub snapshot: Result<Option<(Vec<u8>, LockSnapshot)>, String>,
}

impl PinBaseline {
    pub async fn read(directory: PathBuf) -> Self {
        let snapshot = match std::fs::symlink_metadata(directory.join("pnpm-lock.yaml")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
            // 固定版を書き換える前なので、起動時の PATH の pnpm (更新前の版) で読む。
            Ok(_) => refresh_snapshot(&directory, &resolve_program("pnpm", &directory))
                .await
                .map(Some),
        };
        Self {
            directory,
            snapshot,
        }
    }
}

/// グラフを読み、この lock の正確なバイト列をまだ表していることを検証する。
///
/// `program` は読み取りに使う pnpm。install と同じ実体を渡す (mise が入れ直した版など、#237)。
pub(crate) async fn refresh_snapshot(
    directory: &Path,
    program: &Path,
) -> Result<(Vec<u8>, LockSnapshot), String> {
    let deadline = Instant::now() + NODE_AUDIT_BUDGET;
    let path = directory.join("pnpm-lock.yaml");
    let bytes = read_lock(&path, deadline).await?;
    let mut snapshot = read_pnpm_graph(directory, program, deadline).await?;
    verify_pnpm_registry_sources(directory, program, &mut snapshot, deadline).await?;
    if read_lock(&path, deadline).await? != bytes {
        return Err("pnpm-lock.yaml changed while reading the refresh snapshot".into());
    }
    Ok((bytes, snapshot))
}

#[async_trait]
trait PublicationProvider: Sync {
    async fn fetch_dates(
        &self,
        package: &str,
        versions: &[String],
    ) -> Result<PublicationDates, String>;
}

#[async_trait]
impl PublicationProvider for NpmAdapter {
    async fn fetch_dates(
        &self,
        package: &str,
        versions: &[String],
    ) -> Result<PublicationDates, String> {
        self.lock_publication_dates(package, versions)
            .await
            .map_err(|error| error.to_string())
    }
}

/// age 無効時は lock を読まず、CLI も通信も起動しない。
///
/// `program` は pnpm の lock を読む実行ファイル (npm の lock は直接読むので使わない)。
pub async fn audit_node_lock(
    directory: &Path,
    package_manager: &str,
    program: &Path,
    policy: &AgePolicy,
    bar: Option<&ProgressBar>,
) -> NodeLockAuditResult {
    audit_node_lock_with_npm(directory, package_manager, program, policy, bar, None).await
}

pub(crate) async fn audit_node_lock_with_npm(
    directory: &Path,
    package_manager: &str,
    program: &Path,
    policy: &AgePolicy,
    bar: Option<&ProgressBar>,
    npm: Option<&NpmAdapter>,
) -> NodeLockAuditResult {
    let Some(cutoff) = policy.cutoff() else {
        return NodeLockAuditResult::default();
    };
    let deadline = Instant::now() + NODE_AUDIT_BUDGET;
    let lock_name = match package_manager {
        "pnpm" => "pnpm-lock.yaml",
        "npm" => npm_lock_name(directory),
        _ => {
            return NodeLockAuditResult {
                unsupported: vec![format!(
                    "{package_manager} lockfile could not be checked against --age: lockfile audit is not supported"
                )],
                ..Default::default()
            };
        }
    };
    if let Some(bar) = bar {
        bar.set_message(format!("Reading {lock_name}"));
    }
    let lock_path = directory.join(lock_name);
    let original = match read_lock(&lock_path, deadline).await {
        Ok(bytes) => bytes,
        Err(error) => return audit_error(error),
    };
    let snapshot = match package_manager {
        "pnpm" => {
            async {
                let mut snapshot = read_pnpm_graph(directory, program, deadline).await?;
                verify_pnpm_registry_sources(directory, program, &mut snapshot, deadline).await?;
                Ok::<_, String>(snapshot)
            }
            .await
        }
        _ => match serde_json::from_slice::<Value>(&original) {
            Err(error) => Err(format!("invalid {lock_name}: {error}")),
            // 古い形式は、検証不能ではなく未対応として扱う。
            Ok(value) if !npm_lock_format_supported(&value) => {
                return NodeLockAuditResult {
                    unsupported: vec![format!(
                        "{lock_name} could not be checked against --age: lockfileVersion {} is not supported (2 or 3 is required)",
                        value.get("lockfileVersion").unwrap_or(&Value::Null)
                    )],
                    ..Default::default()
                };
            }
            Ok(value) => parse_npm_snapshot(&value).and_then(|snapshot| {
                verify_npm_manifest_dependencies(directory, &value)?;
                Ok(snapshot)
            }),
        },
    };
    let snapshot = match snapshot {
        Ok(snapshot) => snapshot,
        Err(error) => return audit_error(error),
    };
    let adapter = match npm {
        Some(adapter) => adapter.clone(),
        None => match HttpClient::new() {
            Ok(client) => NpmAdapter::new(client),
            Err(error) => return audit_error(error.to_string()),
        },
    };
    // 所有者は今回の公開日の根拠となる応答で確かめ直す。以前の例外を引き継がない。
    let mut exemptions = policy.exemptions.clone();
    exemptions.verified = Default::default();
    let mut result = audit_snapshot(
        &exemptions,
        snapshot,
        cutoff,
        &adapter.with_owners(&exemptions),
        deadline,
        bar,
    )
    .await;
    match read_lock(&lock_path, deadline).await {
        Ok(bytes) if bytes == original => {}
        Ok(_) => result.errors.push(format!(
            "{lock_name} changed while --age was being checked; the final lockfile is unverified"
        )),
        Err(error) => result.errors.push(error),
    }
    result
}

/// install 前の lock にあった公開 npm の版を読む。既定の `--install` が、この実行で lock に
/// 入った版を既存の版と区別するために使う。
///
/// manifest は depup が書き換えた後なので、lock との照合はしない。pnpm の警告も、版の集合の
/// 取得を妨げない。lock が無ければ空、読めなければ `Unknown` (空とはみなさない)。
/// `program` は pnpm の lock を読む実行ファイル。
pub async fn read_baseline(
    directory: &Path,
    package_manager: &str,
    program: &Path,
) -> NodeBaseline {
    let deadline = Instant::now() + NODE_AUDIT_BUDGET;
    let lock_name = match package_manager {
        "pnpm" => "pnpm-lock.yaml",
        "npm" => npm_lock_name(directory),
        _ => {
            return NodeBaseline::Unknown(format!(
                "{package_manager} lockfiles are not checked against --age"
            ));
        }
    };
    let path = directory.join(lock_name);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return NodeBaseline::Known(BTreeSet::new());
        }
        Err(error) => return NodeBaseline::Unknown(format!("could not read {lock_name}: {error}")),
        Ok(_) => {}
    }
    let original = match read_lock(&path, deadline).await {
        Ok(bytes) => bytes,
        Err(error) => return NodeBaseline::Unknown(error),
    };
    let snapshot = match package_manager {
        "pnpm" => list_pnpm_lockfile(directory, program, deadline)
            .await
            .and_then(|(value, _)| parse_pnpm_snapshot(&value)),
        _ => serde_json::from_slice::<Value>(&original)
            .map_err(|error| format!("invalid {lock_name}: {error}"))
            .and_then(|value| parse_npm_snapshot(&value)),
    };
    match read_lock(&path, deadline).await {
        Ok(bytes) if bytes == original => {}
        Ok(_) => return NodeBaseline::Unknown(format!("{lock_name} changed while it was read")),
        Err(error) => return NodeBaseline::Unknown(error),
    }
    match snapshot {
        Ok(snapshot) => NodeBaseline::Known(snapshot.packages),
        Err(error) => NodeBaseline::Unknown(error),
    }
}

/// 対応するパッケージマネージャーについて、[`audit_node_lock`] が読む lockfile。
pub(crate) fn audited_lockfile(directory: &Path, package_manager: &str) -> Option<PathBuf> {
    match package_manager {
        "pnpm" => Some(directory.join("pnpm-lock.yaml")),
        "npm" => Some(directory.join(npm_lock_name(directory))),
        _ => None,
    }
}

fn npm_lock_name(directory: &Path) -> &'static str {
    match std::fs::symlink_metadata(directory.join("npm-shrinkwrap.json")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "package-lock.json",
        _ => "npm-shrinkwrap.json",
    }
}

/// list が integrity-only lock から合成する URL は取得元の証拠にならない。
/// 明示 tarball は graph の URL で検査し、合成 URL の取得元は実効 registry で検査する。
async fn verify_pnpm_registry_sources(
    directory: &Path,
    program: &Path,
    snapshot: &mut LockSnapshot,
    deadline: Instant,
) -> Result<(), String> {
    if snapshot.packages.is_empty() {
        return Ok(());
    }
    // まとめて取得できない版では従来のキー別照会で検証する。
    let listed = pnpm_registries(directory, program, deadline).await;
    let registry = |key: String| {
        let listed = listed.as_ref();
        async move {
            if let Some(values) = listed {
                return match values.get(&key) {
                    Some(Value::String(value)) => Ok(Some(value.clone())),
                    None | Some(Value::Null) => Ok(None),
                    _ => Err("unsupported registry configuration".to_string()),
                };
            }
            read_pnpm_registry(directory, program, &key, deadline).await
        }
    };
    let default = registry("registry".into())
        .await
        .and_then(|value| value.ok_or_else(|| "effective npm registry is unavailable".to_string()));
    let scopes: BTreeSet<String> = snapshot
        .packages
        .iter()
        .filter_map(|(name, _)| {
            name.strip_prefix('@')?
                .split_once('/')
                .map(|(scope, _)| format!("@{scope}:registry"))
        })
        .collect();
    let mut evidence = BTreeMap::new();
    for scope in scopes {
        let registry = registry(scope.clone())
            .await
            .and_then(|value| value.map(Ok).unwrap_or_else(|| default.clone()));
        evidence.insert(
            scope,
            registry.map(|registry| is_public_npm_registry(&registry)),
        );
    }
    let default = default.map(|registry| is_public_npm_registry(&registry));
    for (name, version) in std::mem::take(&mut snapshot.packages) {
        let source = name
            .strip_prefix('@')
            .and_then(|rest| rest.split_once('/'))
            .map(|(scope, _)| &evidence[&format!("@{scope}:registry")])
            .unwrap_or(&default);
        match source {
            Ok(true) => {
                snapshot.packages.insert((name, version));
            }
            Ok(false) => {
                if let Some(sources) = snapshot.sources.get(&(name.clone(), version.clone())) {
                    snapshot.protected.extend(sources.iter().cloned());
                }
                snapshot.unverified.insert(NodeUnverifiedDependency {
                    name,
                    version,
                    reason: "effective registry is not the public npm registry".into(),
                    kind: UnverifiedKind::OutsideScope,
                });
            }
            Err(error) => {
                if let Some(sources) = snapshot.sources.get(&(name.clone(), version.clone())) {
                    snapshot.protected.extend(sources.iter().cloned());
                }
                // レジストリが不明なため、公開パッケージの可能性がある。監査対象外にはしない。
                snapshot.unverified.insert(NodeUnverifiedDependency {
                    name,
                    version,
                    reason: error.clone(),
                    kind: UnverifiedKind::Unconfirmed,
                });
            }
        }
    }
    Ok(())
}

fn config_warnings_only(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr).lines().all(|line| {
        let line = line.trim();
        line.is_empty()
            || line.starts_with("npm warn Unknown project config ")
            || line.starts_with("npm warn Unknown env config ")
    })
}

async fn pnpm_registries(
    directory: &Path,
    program: &Path,
    deadline: Instant,
) -> Option<serde_json::Map<String, Value>> {
    let mut command = std::process::Command::new(program);
    command.current_dir(directory);
    command.args(["config", "list", "--json"]);
    let output = tokio::time::timeout_at(
        deadline.min(Instant::now() + Duration::from_secs(10)),
        crate::process_probe::output(command),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() || !config_warnings_only(&output.stderr) {
        return None;
    }
    // 設定の一覧には認証情報も含まれる。診断やキャッシュには渡さない。
    let mut entries: serde_json::Map<String, Value> =
        serde_json::from_slice(&output.stdout).ok()?;
    entries.retain(|key, _| key == "registry" || key.ends_with(":registry"));
    entries.contains_key("registry").then_some(entries)
}

async fn read_pnpm_registry(
    directory: &Path,
    program: &Path,
    key: &str,
    deadline: Instant,
) -> Result<Option<String>, String> {
    let mut command = std::process::Command::new(program);
    command
        .current_dir(directory)
        .args(["config", "get", key, "--json"]);
    let output = tokio::time::timeout_at(
        deadline.min(Instant::now() + Duration::from_secs(10)),
        crate::process_probe::output(command),
    )
    .await
    .map_err(|_| "effective registry verification timed out".to_string())?
    .map_err(|error| format!("effective registry verification failed: {error}"))?;
    if !output.status.success() || !config_warnings_only(&output.stderr) {
        return Err("effective registry configuration could not be verified".into());
    }
    parse_pnpm_registry_output(&output.stdout)
}

fn parse_pnpm_registry_output(output: &[u8]) -> Result<Option<String>, String> {
    let invalid = || "effective registry configuration was not valid JSON or a single absolute URL";
    let output = std::str::from_utf8(output)
        .map_err(|_| invalid().to_string())?
        .trim();
    // 未設定の出力は pnpm の版によって異なる。10.11.0 は undefined、11 は空、12 は JSON null。
    if matches!(output, "" | "undefined") {
        return Ok(None);
    }
    match serde_json::from_str::<Value>(output) {
        Ok(Value::Null) => Ok(None),
        Ok(Value::String(value)) => Ok(Some(value)),
        Ok(_) => Err("effective registry configuration had an unsupported value".into()),
        // pnpm 10 は --json でも既定の registry を引用符なしで出す。
        // URL parser が無視する改行・タブ・制御文字は、受理する前に拒否する。
        Err(_)
            if !output.chars().any(|c| c.is_whitespace() || c.is_control())
                && reqwest::Url::parse(output).is_ok() =>
        {
            Ok(Some(output.to_string()))
        }
        Err(_) => Err(invalid().into()),
    }
}

fn audit_error(error: String) -> NodeLockAuditResult {
    NodeLockAuditResult {
        errors: vec![error],
        ..Default::default()
    }
}

async fn read_lock(path: &Path, deadline: Instant) -> Result<Vec<u8>, String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    match tokio::time::timeout_at(deadline, tokio::fs::read(path)).await {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(error)) => Err(format!("could not read {name} for --age audit: {error}")),
        Err(_) => Err(format!(
            "{name} --age audit timed out; the lockfile is unverified"
        )),
    }
}

/// `pnpm list` の lockfile-only graph。成功時の stdout の JSON と stderr を返す
async fn list_pnpm_lockfile(
    directory: &Path,
    program: &Path,
    deadline: Instant,
) -> Result<(Value, Vec<u8>), String> {
    let mut command = std::process::Command::new(program);
    command.current_dir(directory);
    command.args(["list", "--depth", "Infinity", "--lockfile-only", "--json"]);
    if directory.join("pnpm-workspace.yaml").exists() {
        command.args(["--recursive", "--include-workspace-root"]);
    }
    let command_deadline = deadline.min(Instant::now() + PNPM_LIST_TIMEOUT);
    let output = tokio::time::timeout_at(command_deadline, crate::process_probe::output(command))
        .await
        .map_err(|_| "pnpm list --lockfile-only timed out; the lockfile is unverified".to_string())?
        .map_err(|error| format!("pnpm list --lockfile-only failed: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "pnpm list --lockfile-only failed ({}): {}",
            output.status,
            redact_command_output(&String::from_utf8_lossy(&output.stderr)).trim()
        ));
    }
    let value: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("invalid pnpm lockfile graph: {error}"))?;
    Ok((value, output.stderr))
}

async fn read_pnpm_graph(
    directory: &Path,
    program: &Path,
    deadline: Instant,
) -> Result<LockSnapshot, String> {
    let (value, stderr) = list_pnpm_lockfile(directory, program, deadline).await?;
    let mut snapshot = parse_pnpm_snapshot(&value)?;
    verify_pnpm_manifest_dependencies(directory, &value)?;
    for project in value.as_array().expect("validated project graph") {
        let path = project
            .get("path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| directory.to_path_buf());
        let path = path.canonicalize().map_err(|error| error.to_string())?;
        let mut direct = BTreeMap::new();
        let edges = snapshot.direct_edges.entry(path.clone()).or_default();
        for section in ["dependencies", "devDependencies", "optionalDependencies"] {
            for (name, package) in project
                .get(section)
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
            {
                {
                    let version = package
                        .get("version")
                        .and_then(Value::as_str)
                        .unwrap_or("<unknown>");
                    let real_name = package
                        .get("resolved")
                        .and_then(Value::as_str)
                        .and_then(|source| public_tarball_package(source, version))
                        .unwrap_or_else(|| name.clone());
                    let edge = (real_name.clone(), version.to_string());
                    edges
                        .entry(name.clone())
                        .and_modify(|old| {
                            if old != &edge {
                                *old = ("<ambiguous>".into(), "<ambiguous>".into());
                            }
                        })
                        .or_insert(edge);
                    direct
                        .entry(real_name)
                        .and_modify(|old: &mut String| {
                            if old != version {
                                *old = "<ambiguous>".into();
                            }
                        })
                        .or_insert_with(|| version.to_string());
                }
            }
        }
        snapshot.direct.insert(path, direct);
    }
    if !stderr.is_empty() {
        return Err(format!(
            "pnpm list --lockfile-only emitted a warning; the lockfile is unverified: {}",
            redact_command_output(&String::from_utf8_lossy(&stderr)).trim()
        ));
    }
    Ok(snapshot)
}

/// list は manifest と食い違う空 importer にも exit 0 を返すため、直接依存の欠落を検査する。
/// optionalDependencies は platform 等の理由で無いことがあるので必須とはしない。
fn verify_pnpm_manifest_dependencies(directory: &Path, value: &Value) -> Result<(), String> {
    let projects = value
        .as_array()
        .ok_or_else(|| "invalid pnpm project graph".to_string())?;
    let root = directory
        .canonicalize()
        .map_err(|error| format!("could not locate pnpm audit directory: {error}"))?;
    let mut saw_root = false;
    let root_manifest_missing = matches!(std::fs::symlink_metadata(root.join("package.json")), Err(error) if error.kind() == std::io::ErrorKind::NotFound);
    for project in projects {
        let project_path = match project.get("path").and_then(Value::as_str) {
            Some(path) => PathBuf::from(path),
            None if projects.len() == 1 => root.clone(),
            None => return Err(
                "pnpm workspace graph omitted a project path; completeness could not be checked"
                    .into(),
            ),
        };
        let project_path = project_path
            .canonicalize()
            .map_err(|error| format!("could not locate pnpm graph project: {error}"))?;
        if !project_path.starts_with(&root) {
            return Err("pnpm graph references a project outside the audited workspace".into());
        }
        saw_root |= project_path == root;
        if project_path == root && root_manifest_missing {
            continue;
        }
        let manifest = std::fs::read(project_path.join("package.json"))
            .map_err(|error| format!("could not read pnpm graph project package.json: {error}"))?;
        let manifest: Value =
            serde_json::from_slice(crate::manifest::strip_utf8_bom_bytes(&manifest))
                .map_err(|error| format!("invalid pnpm graph project package.json: {error}"))?;
        for section in ["dependencies", "devDependencies"] {
            let Some(required) = manifest.get(section) else {
                continue;
            };
            let required = required
                .as_object()
                .ok_or_else(|| format!("package.json has invalid {section}"))?;
            for name in required.keys() {
                if manifest
                    .get("optionalDependencies")
                    .and_then(Value::as_object)
                    .is_some_and(|optional| optional.contains_key(name))
                {
                    continue;
                }
                if !["dependencies", "devDependencies", "optionalDependencies"]
                    .iter()
                    .any(|section| {
                        project
                            .get(section)
                            .and_then(Value::as_object)
                            .is_some_and(|dependencies| dependencies.contains_key(name))
                    })
                {
                    return Err(format!(
                        "pnpm lockfile graph omitted required dependency {name}; the lockfile may be stale or unsupported"
                    ));
                }
            }
        }
    }
    if !saw_root && !root_manifest_missing {
        return Err(
            "pnpm graph omitted the workspace root; completeness could not be checked".into(),
        );
    }
    Ok(())
}

fn verify_npm_manifest_dependencies(directory: &Path, value: &Value) -> Result<(), String> {
    let manifest = std::fs::read(directory.join("package.json"))
        .map_err(|error| format!("could not read package.json for npm lockfile audit: {error}"))?;
    verify_npm_dependencies(&manifest, value)
}

fn verify_npm_dependencies(manifest: &[u8], value: &Value) -> Result<(), String> {
    let manifest: Value =
        serde_json::from_slice(crate::manifest::strip_utf8_bom_bytes(manifest))
            .map_err(|error| format!("invalid package.json for npm lockfile audit: {error}"))?;
    let packages = value
        .get("packages")
        .and_then(Value::as_object)
        .ok_or_else(|| "npm lockfile has no valid packages table".to_string())?;
    verify_npm_required_dependencies("", &manifest, packages, true)?;
    for (path, package) in packages {
        if !package.is_object() {
            return Err(format!(
                "npm lockfile has an invalid package record at {path}"
            ));
        }
        if package.get("link").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        verify_npm_required_dependencies(
            path,
            package,
            packages,
            !path.split('/').any(|part| part == "node_modules"),
        )?;
    }
    Ok(())
}

fn verify_npm_required_dependencies(
    issuer: &str,
    package: &Value,
    packages: &serde_json::Map<String, Value>,
    include_dev: bool,
) -> Result<(), String> {
    for section in ["dependencies", "devDependencies"] {
        if section == "devDependencies" && !include_dev {
            continue;
        }
        let Some(required) = package.get(section) else {
            continue;
        };
        let required = required
            .as_object()
            .ok_or_else(|| format!("npm lockfile package {issuer} has invalid {section}"))?;
        for name in required.keys() {
            if package
                .get("optionalDependencies")
                .and_then(Value::as_object)
                .is_some_and(|optional| optional.contains_key(name))
            {
                continue;
            }
            resolve_npm_dependency(issuer, name, packages).ok_or_else(|| {
                format!("npm lockfile omitted required dependency {name} of {issuer}; the lockfile may be stale")
            })?;
            // 範囲・override・alias の解決は npm に任せる。監査では取得元を集める際に、
            // lock 内の実際のパッケージの識別情報と版を確認する。
        }
    }
    Ok(())
}

/// Node の解決は最寄りの node_modules を先に探し、その後に祖先へ進む。
/// workspace のリンクは、同じ packages テーブル内の別の記録を指す。
fn resolve_npm_dependency<'a>(
    issuer: &str,
    name: &str,
    packages: &'a serde_json::Map<String, Value>,
) -> Option<&'a Value> {
    let mut current = issuer;
    loop {
        if current.rsplit('/').next() != Some("node_modules") {
            let candidate = if current.is_empty() {
                format!("node_modules/{name}")
            } else {
                format!("{current}/node_modules/{name}")
            };
            if let Some(mut dependency) = packages.get(&candidate) {
                let mut seen = BTreeSet::new();
                while dependency.get("link").and_then(Value::as_bool) == Some(true) {
                    let target = dependency.get("resolved").and_then(Value::as_str)?;
                    if !seen.insert(target) {
                        return None;
                    }
                    dependency = packages.get(target)?;
                }
                return Some(dependency);
            }
        }
        if current.is_empty() {
            return None;
        }
        current = current
            .rsplit_once('/')
            .map(|(parent, _)| parent)
            .unwrap_or("");
    }
}

fn redact_command_output(output: &str) -> String {
    static URLS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"[a-zA-Z][a-zA-Z0-9+.-]*://[^\s\"'<>]+"#).unwrap()
    });
    URLS.replace_all(output, |captures: &regex::Captures<'_>| {
        crate::registry::redact_url(&captures[0])
    })
    .into_owned()
}

fn parse_pnpm_snapshot(value: &Value) -> Result<LockSnapshot, String> {
    let projects = value
        .as_array()
        .filter(|projects| !projects.is_empty())
        .ok_or_else(|| "pnpm lockfile graph contains no project records".to_string())?;
    let mut snapshot = LockSnapshot::default();
    let mut pending: Vec<&Value> = projects.iter().collect();
    while let Some(parent) = pending.pop() {
        if !parent.is_object() {
            return Err("pnpm lockfile graph has an invalid project or dependency record".into());
        }
        for section in ["dependencies", "devDependencies", "optionalDependencies"] {
            let Some(dependencies) = parent.get(section) else {
                continue;
            };
            let dependencies = dependencies
                .as_object()
                .ok_or_else(|| format!("pnpm lockfile graph has invalid {section}"))?;
            for (alias, dependency) in dependencies {
                collect_package(&mut snapshot, alias, dependency);
                pending.push(dependency);
            }
        }
    }
    Ok(snapshot)
}

/// この監査が読む npm lockfile の形式（`packages` テーブルを持つ lockfileVersion 2 または3）。
fn npm_lock_format_supported(value: &Value) -> bool {
    matches!(
        value.get("lockfileVersion").and_then(Value::as_u64),
        Some(2 | 3)
    )
}

fn parse_npm_snapshot(value: &Value) -> Result<LockSnapshot, String> {
    if !npm_lock_format_supported(value) {
        return Err("npm lockfile --age audit requires lockfileVersion 2 or 3".into());
    }
    let packages = value
        .get("packages")
        .and_then(Value::as_object)
        .ok_or_else(|| "npm lockfile has no valid packages table".to_string())?;
    if !packages.get("").is_some_and(Value::is_object) {
        return Err("npm lockfile omitted its root package record".into());
    }
    let mut snapshot = LockSnapshot::default();
    for (path, package) in packages {
        let Some((_, alias)) = path.rsplit_once("node_modules/") else {
            continue;
        };
        if package.get("link").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if npm_bundle_has_audited_parent(path, package, packages) {
            continue;
        }
        collect_package(&mut snapshot, alias, package);
    }
    Ok(snapshot)
}

/// npm は同梱した依存の resolved を省く。入れ子の同梱も、監査対象の
/// tarball にたどり着く場合だけその公開日で検証する。
fn npm_bundle_has_audited_parent<'a>(
    mut path: &str,
    mut package: &'a Value,
    packages: &'a serde_json::Map<String, Value>,
) -> bool {
    while package.get("inBundle").and_then(Value::as_bool) == Some(true)
        && package.get("resolved").is_none()
    {
        let Some((parent, _)) = path.rsplit_once("/node_modules/") else {
            break;
        };
        let Some(record) = packages.get(parent) else {
            break;
        };
        if record.get("link").and_then(Value::as_bool) == Some(true) {
            break;
        }
        if let (Some(source), Some(version)) =
            (record["resolved"].as_str(), record["version"].as_str())
        {
            return (parent.starts_with("node_modules/") || parent.contains("/node_modules/"))
                && public_tarball_package(source, version).is_some();
        }
        path = parent;
        package = record;
    }
    false
}

fn collect_package(snapshot: &mut LockSnapshot, alias: &str, package: &Value) {
    let version = package
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("<unknown>");
    let resolved = package.get("resolved").and_then(Value::as_str);
    if resolved.is_some_and(is_non_registry_source)
        || is_non_registry_source(version)
        || resolved.is_some_and(is_github_commit_archive)
    {
        if ![version, resolved.unwrap_or("")].iter().any(|source| {
            ["link:", "workspace:", "file:"]
                .iter()
                .any(|prefix| source.starts_with(prefix))
        }) {
            snapshot
                .protected
                .insert(protected_identity(alias, package));
        }
        return;
    }
    if let Some(name) = resolved.and_then(|source| public_tarball_package(source, version)) {
        snapshot
            .sources
            .entry((name.clone(), version.to_string()))
            .or_default()
            .insert(protected_identity(alias, package));
        snapshot.packages.insert((name, version.to_string()));
    } else {
        snapshot
            .protected
            .insert(protected_identity(alias, package));
        snapshot.unverified.insert(NodeUnverifiedDependency {
            name: alias.to_string(),
            version: version.to_string(),
            reason: "release source is not a verified public npm registry tarball".into(),
            kind: UnverifiedKind::OutsideScope,
        });
    }
}

fn protected_identity(alias: &str, package: &Value) -> String {
    serde_json::json!([
        alias,
        package.get("version"),
        package.get("resolved"),
        package.get("id"),
        package.get("from"),
        package.get("path")
    ])
    .to_string()
}

fn is_non_registry_source(source: &str) -> bool {
    [
        "link:",
        "file:",
        "workspace:",
        "git+",
        "git:",
        "github:",
        "git@",
    ]
    .iter()
    .any(|prefix| source.starts_with(prefix))
}

/// pnpm は `github:` 依存を通常の版とコミット固定のアーカイブ URL で返す。
/// URL の正規化で余分なパスなどを見落とさないよう、元の文字列を照合する。
fn is_github_commit_archive(source: &str) -> bool {
    let Some((owner, rest)) = source
        .strip_prefix("https://codeload.github.com/")
        .and_then(|path| path.split_once('/'))
    else {
        return false;
    };
    let Some((repo, commit)) = rest.split_once("/tar.gz/") else {
        return false;
    };
    crate::update::age_policy::valid_github_login(owner)
        && crate::registry::is_valid_registry_id_segment(repo)
        && commit.len() == 40
        && commit.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 名前は alias/from ではなく、公開 npm の tarball URL と完全版の一致から決める。
fn public_tarball_package(source: &str, version: &str) -> Option<String> {
    semver::Version::parse(version).ok()?;
    let url = reqwest::Url::parse(source).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str() != Some("registry.npmjs.org")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let path = url
        .path()
        .replace("%2f", "/")
        .replace("%2F", "/")
        .replace("%40", "@")
        .replace("%2B", "+")
        .replace("%2b", "+");
    let (name, tarball) = path.strip_prefix('/')?.split_once("/-/")?;
    let basename = name.rsplit('/').next()?;
    let valid_segment = |segment: &str| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'~')
            })
    };
    let valid_name = match name.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, name)| valid_segment(scope) && valid_segment(name)),
        None => valid_segment(name),
    };
    (valid_name && tarball == format!("{basename}-{version}.tgz")).then(|| name.to_string())
}

async fn audit_snapshot(
    exemptions: &crate::update::AgeExemptions,
    snapshot: LockSnapshot,
    cutoff: DateTime<Utc>,
    provider: &impl PublicationProvider,
    deadline: Instant,
    bar: Option<&ProgressBar>,
) -> NodeLockAuditResult {
    let mut result = NodeLockAuditResult {
        unverified: snapshot.unverified.into_iter().collect(),
        ..Default::default()
    };
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, version) in snapshot.packages {
        groups.entry(name).or_default().push(version);
    }
    if let Some(bar) = bar {
        bar.set_length(groups.len() as u64);
        bar.set_position(0);
    }
    let mut requests = stream::iter(groups)
        .map(|(name, versions)| async move {
            if let Some(bar) = bar {
                bar.set_message(format!("Checking npm {name}"));
            }
            let dates = if Instant::now() >= deadline {
                Err("lockfile age audit timed out".into())
            } else {
                tokio::time::timeout_at(deadline, provider.fetch_dates(&name, &versions))
                    .await
                    .unwrap_or_else(|_| Err("lockfile age audit timed out".into()))
            };
            (name, versions, dates)
        })
        .buffer_unordered(PUBLICATION_CONCURRENCY);
    while let Some((name, versions, dates)) = requests.next().await {
        for version in versions {
            match &dates {
                Ok(dates) => match dates.get(&version) {
                    Some(&released_at) => {
                        result.checked += 1;
                        if released_at > cutoff {
                            if let Some(age_exemption) = exemptions.package_or_owner(
                                crate::update::Source::Npm,
                                &name,
                                &version,
                            ) {
                                result.exemptions.push(crate::domain::LockAgeExemption {
                                    name: name.clone(),
                                    version,
                                    age_exemption,
                                });
                                continue;
                            }
                            result.violations.push(NodeAgeViolation {
                                name: name.clone(),
                                version,
                                released_at,
                                cutoff,
                            });
                        }
                    }
                    None => result.unverified.push(NodeUnverifiedDependency {
                        name: name.clone(),
                        version,
                        reason: "release date unavailable".into(),
                        kind: UnverifiedKind::Unconfirmed,
                    }),
                },
                Err(error) => result.unverified.push(NodeUnverifiedDependency {
                    name: name.clone(),
                    version,
                    reason: error.clone(),
                    kind: UnverifiedKind::Unconfirmed,
                }),
            }
        }
        if let Some(bar) = bar {
            bar.inc(1);
        }
    }
    result
        .violations
        .sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
    result
        .exemptions
        .sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
    result.unverified.sort();
    result
}

#[cfg(test)]
mod tests;
