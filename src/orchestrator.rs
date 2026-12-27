//! 更新オーケストレータ - 更新ワークフロー全体の調整
//!
//! このモジュールは以下を提供する:
//! - ワークフロー調整: 検出 → パース → フェッチ → 判定 → 書き込み
//! - レート制限付き並列レジストリクエリ
//! - ドライランモード対応
//! - 言語・パッケージフィルタの適用
//! - 部分的な継続を伴うエラーハンドリング

use crate::cargo_rollback::audit::{LockAgeAudit, LockAgeAuditor};
#[cfg(test)]
use crate::cargo_rollback::audit::{pick_older_within_age, rollback_target};
use crate::cargo_rollback::scratch::CargoCommand;
use crate::cargo_scope::CargoAnchor;
use crate::cli::CliArgs;
use crate::domain::{
    Dependency, GitReference, Language, ManifestUpdateResult, SkipReason, UpdateResult,
    UpdateSummary,
};
use crate::global_config::GlobalConfig;

mod age;
mod cargo_requirements;
mod git;
mod github_actions;
pub mod lock_audit;
mod node_preflight;
mod osv_policy;
pub(crate) mod osv_report;
use crate::manifest::{
    GradleFile, ManifestInfo, ManifestParser, ManifestWriter, MiseSettings, PyprojectTomlParser,
    RegistryLockEntries, WriteResult, detect_manifests_with_warnings, find_cargo_lock_upward,
    has_gradle_wrapper_checksum, has_mise_config, parser_for, read_git_entries,
};
use crate::osv::{OsvCheck, OsvChecker};
use crate::progress::Progress;
use crate::registry::{
    CratesIoAdapter, CratesIoRateLimit, GitHubTagsAdapter, GitRemote, GoProxyAdapter, HttpClient,
    MavenCentralAdapter, MiseAdapter, NpmAdapter, PackagistAdapter, PyPIAdapter, RegistryAdapter,
    RubyGemsAdapter,
};
use crate::registry_sources::RegistrySources;
use crate::tauri_sync::{TAURI_CRATE, TAURI_NPM_PACKAGES, TauriVersionSync};
use crate::update::{
    AgePolicy, UpdateFilter, UpdateJudge, VersionInfo, compare_dependency_versions,
    compare_versions,
};
use futures::stream::{self, StreamExt};
use indicatif::ProgressBar;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// レジストリリクエストのデフォルト同時実行数
const DEFAULT_CONCURRENCY: usize = 10;

/// crates.io の版の一覧の同時取得数。sparse index は並列に取得してよい
/// (Cargo.lock の監査も 8 件まで並列に取る)。API を使う場合の 1 リクエスト/秒は、
/// アダプタ内の `CratesIoRateLimit` が実行全体で守る。
const CRATES_IO_CONCURRENCY: usize = 8;

/// バージョンチェックの並列度上限 (まとめて確かめる依存に対して。マニフェストをまたぐ)。
/// 依存数が少ない場合はそれに合わせて並列度を下げる (`dep_count.clamp(1, 16)`)。
///
/// 依存の確認の前半 (版の一覧と公開日の取得、git の依存) と、後半 (候補の判定と OSV の確認) の
/// 並列度を、それぞれこの数までにする ([`check_in_two_stages`])。版の一覧の取得はレジストリ別の
/// セマフォ (`DEFAULT_CONCURRENCY` / `CRATES_IO_CONCURRENCY`) が、OSV への要求は `OsvChecker` の
/// 枠が別に抑える。4 では 60 件のマニフェストの確認が OSV の往復を 15 段待っていた
/// (`benchmarks/version-check-concurrency/`)。
const MAX_VERSION_CHECK_CONCURRENCY: usize = 16;

/// 前半を終えて後半を待つ依存の数の上限。版の一覧を後半まで持つので、メモリの使用量を抑える。
/// 後半を待つ間に OSV の照会を始めるので、/v1/querybatch にまとまる照会の数もこれで決まる
/// (`benchmarks/osv-querybatch/`)。
const MAX_PREPARED_CHECKS: usize = 256;

/// まとめて確かめる依存の数から並列度を計算する。
/// 最小 1、最大 `MAX_VERSION_CHECK_CONCURRENCY`。
fn version_check_concurrency(dep_count: usize) -> usize {
    dep_count.clamp(1, MAX_VERSION_CHECK_CONCURRENCY)
}

/// 2 段に分けた確認の、前半の結果
enum Prepared<P, R> {
    /// 結果が決まった (後半は要らない)
    Done(R),
    /// 後半で結果を決める
    Pending(P),
}

/// `items` を前半 (`prepare`) と後半 (`finish`) に分けて、それぞれ最大 `concurrency` 件ずつ
/// 並列に確かめ、結果を入力順に返す。
///
/// 前半を終えた項目は、前半の枠を返してから後半の枠を待つ。後半が OSV の応答を待っていても前半は
/// 先へ進み、後半を待つ項目の照会は前半で始められる。前半を終えて後半を待つ項目は
/// [`MAX_PREPARED_CHECKS`] 件まで。どちらも終わった順に次へ進め、最後に入力順へ並べ直す
/// (遅い先頭の項目がほかの項目の開始を止めない)。
async fn check_in_two_stages<T, P, R, PrepareFn, PrepareFuture, FinishFn, FinishFuture>(
    items: Vec<T>,
    concurrency: usize,
    prepare: PrepareFn,
    finish: FinishFn,
) -> Vec<R>
where
    PrepareFn: Fn(T) -> PrepareFuture,
    PrepareFuture: Future<Output = Prepared<P, R>>,
    FinishFn: Fn(P) -> FinishFuture,
    FinishFuture: Future<Output = R>,
{
    let preparing = tokio::sync::Semaphore::new(concurrency);
    let finishing = tokio::sync::Semaphore::new(concurrency);
    let (preparing, finishing, prepare, finish) = (&preparing, &finishing, &prepare, &finish);
    let mut results: Vec<(usize, R)> = stream::iter(items.into_iter().enumerate())
        .map(|(index, item)| async move {
            let prepared = {
                let _slot = preparing.acquire().await.unwrap();
                prepare(item).await
            };
            let result = match prepared {
                Prepared::Done(result) => result,
                Prepared::Pending(pending) => {
                    let _slot = finishing.acquire().await.unwrap();
                    finish(pending).await
                }
            };
            (index, result)
        })
        .buffer_unordered(MAX_PREPARED_CHECKS)
        .collect()
        .await;
    results.sort_unstable_by_key(|&(index, _)| index);
    results.into_iter().map(|(_, result)| result).collect()
}

/// check の段で、依存を確かめる前にマニフェストの順に済ませた準備。
struct PreparedManifest<'a> {
    age_seconds: Option<u64>,
    age_source: String,
    info: &'a ManifestInfo,
    judge: UpdateJudge,
    adapter: Arc<dyn RegistryAdapter + Send + Sync>,
    dependencies: Vec<PendingDependency>,
}

/// 確かめる依存と、確かめる前に決まったこと。
struct PendingDependency {
    dependency: Dependency,
    /// 版を取得せずに skip する理由 (パッケージの指定 → マニフェスト → 取得元 → pnpm の overrides の順)
    skip: Option<SkipReason>,
    /// OSV の判定で比べる lock の版
    osv_baseline: Option<String>,
}

/// 同じ並びで確かめる依存の数の列 (マニフェストの順)。
///
/// Swift 以外のマニフェストは、続くものをまとめて 1 つの並びにする。Swift はマニフェストごとに
/// 並びを分け、前のマニフェストが終わってから始める。GitHub のタグの公開日の照会数の上限は、
/// この実行で解決済みの公開日を数えないので、同じリポジトリを参照するマニフェストを同時に
/// 確かめると、先に確かめたマニフェストのキャッシュを後のマニフェストが使えなくなる。
fn check_batches(manifests: &[(Language, usize)]) -> Vec<usize> {
    let mut batches = Vec::new();
    let mut pending = 0;
    for &(language, count) in manifests {
        if language == Language::Swift {
            batches.extend([pending, count]);
            pending = 0;
        } else {
            pending += count;
        }
    }
    batches.push(pending);
    batches.retain(|&count| count > 0);
    batches
}

pub use crate::cargo_rollback::audit::{
    LOCK_AGE_AUDIT_BUDGET, LockAgeAdjustment, LockAgeAuditResult, LockAgeStatus, PreferredVersions,
};
use crate::registry::versions::SharedVersions;
pub use crate::registry::versions::VersionCache;

/// パース済みマニフェスト (parse_phase → check_phase の受け渡し用)
struct ParsedManifest<'a> {
    info: &'a ManifestInfo,
    dependencies: Vec<Dependency>,
    skip_reason: Option<SkipReason>,
    excluded_owner_keys: BTreeSet<String>,
}

/// 更新ワークフローを調整するオーケストレータ
pub struct Orchestrator {
    /// 設定用CLI引数
    args: CliArgs,
    evaluated_at: chrono::DateTime<chrono::Utc>,
    /// レジストリリクエスト用HTTPクライアント
    client: HttpClient,
    node_baselines: crate::node_lock::BaselineCache,
    pypi_releases: tokio::sync::Mutex<BTreeMap<(String, bool), Arc<crate::registry::PypiReleases>>>,
    /// crates.io の 1 リクエスト/秒 間隔を実行全体で共有する状態。
    /// アダプタごとに持たせるとマニフェスト境界やフェーズ境界で間隔がリセットされる
    crates_io_rate_limit: Arc<CratesIoRateLimit>,
    /// ディレクトリ・フェーズ間で共有するバージョン取得状態
    versions: crate::registry::versions::VersionFetcher,
    /// URL 単位でキャッシュされる git ls-remote クライアント
    git_remote: GitRemote,
    /// OSV チェッカー (`args.osv` が true のときのみ初期化)
    osv_checker: Option<OsvChecker>,
    /// グローバル設定 (~/.config/depup/config.toml)
    global_config: Option<GlobalConfig>,
}

/// オーケストレータの実行結果
pub struct OrchestratorResult {
    /// 全結果を含む更新サマリ
    pub summary: UpdateSummary,
    /// 各マニフェストの書き込み結果
    pub write_results: Vec<WriteResult>,
    /// 処理中に発生したエラー
    pub errors: Vec<OrchestratorError>,
}

impl OrchestratorResult {
    pub(crate) fn pnpm_pin_baseline(
        &self,
        directory: &Path,
    ) -> Option<&crate::node_lock::PinBaseline> {
        self.package_manager_syncs()
            .filter_map(|sync| sync.pnpm_baseline.as_ref())
            .find(|baseline| baseline.directory == directory)
    }

    pub(crate) fn package_manager_syncs(
        &self,
    ) -> impl Iterator<Item = &crate::manifest::PackageManagerSync> {
        self.write_results
            .iter()
            .filter(|write| !write.package_manager_syncs.is_empty())
            .flat_map(|write| {
                let source = self
                    .summary
                    .manifests
                    .iter()
                    .find(|manifest| manifest.path == write.path);
                // install 失敗時は元の更新が取り消されるため、同期も適用済みとして報告しない。
                write.package_manager_syncs.iter().filter(move |sync| {
                    source
                        .and_then(|manifest| manifest.results.get(sync.source_index))
                        .is_some_and(|item| item.write_error().is_none())
                })
            })
    }
}

/// オーケストレーション中に発生しうるエラー
#[derive(Debug)]
pub enum OrchestratorError {
    /// HTTPクライアントの作成に失敗
    HttpClientError(String),
    /// マニフェストの検出に失敗
    ManifestDetectionError(String),
    /// マニフェストのパースに失敗
    ManifestParseError { path: String, message: String },
    /// レジストリからのバージョン取得に失敗
    RegistryError { package: String, message: String },
    /// マニフェストの書き込みに失敗
    WriteError { path: String, message: String },
    /// mise のツールは更新したが、対応する packageManager フィールドは更新していない。
    PackageManagerSyncWarning { path: PathBuf, reason: String },
    /// pnpm の最終的な解決結果が、表示した更新先へ到達しなかった。
    InstallResolutionError { directory: PathBuf, message: String },
    /// 書き込み前に停止した Node の解決単位。事後に同じ lock を再監査しない。
    NodePreflightError { directory: PathBuf, message: String },
    /// 判明していれば、Cargo マニフェストと確定した install・監査ルートを停止する。
    CargoPreflightError {
        manifest: PathBuf,
        root: Option<PathBuf>,
        message: String,
    },
    /// OSV 脆弱性チェックに失敗または脆弱性を検出
    OsvWarning { package: String, message: String },
    /// 脆弱な候補を除いた通知。実行を失敗させるエラーではない。
    OsvCandidateExcluded {
        package: String,
        version: String,
        advisories: Vec<String>,
    },
    OsvTradeoff {
        package: String,
        report: Box<crate::osv::RiskTradeoff>,
    },
}

impl OrchestratorError {
    pub fn is_warning(&self) -> bool {
        matches!(
            self,
            Self::OsvWarning { .. }
                | Self::OsvCandidateExcluded { .. }
                | Self::OsvTradeoff { .. }
                | Self::PackageManagerSyncWarning { .. }
        )
    }
}

impl std::fmt::Display for OrchestratorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OrchestratorError::HttpClientError(msg) => write!(f, "HTTP client error: {}", msg),
            OrchestratorError::ManifestDetectionError(msg) => {
                write!(f, "Manifest detection error: {}", msg)
            }
            OrchestratorError::ManifestParseError { path, message } => {
                write!(f, "Failed to parse {}: {}", path, message)
            }
            OrchestratorError::RegistryError { package, message } => {
                write!(f, "Failed to fetch {}: {}", package, message)
            }
            OrchestratorError::WriteError { path, message } => {
                write!(f, "Failed to write {}: {}", path, message)
            }
            OrchestratorError::PackageManagerSyncWarning { path, reason } => {
                write!(
                    f,
                    "Could not synchronize packageManager in {}: {reason}",
                    crate::user_path::display(path)
                )
            }
            OrchestratorError::InstallResolutionError { directory, message } => {
                write!(
                    f,
                    "pnpm resolution verification failed in {}: {}",
                    crate::user_path::display(directory),
                    message
                )
            }
            OrchestratorError::NodePreflightError { directory, message } => {
                write!(
                    f,
                    "Node lockfile preflight failed in {}: {}",
                    crate::user_path::display(directory),
                    message
                )
            }
            OrchestratorError::CargoPreflightError {
                manifest, message, ..
            } => {
                write!(
                    f,
                    "Cargo preflight stopped {}: {}",
                    crate::user_path::display(manifest),
                    message
                )
            }
            OrchestratorError::OsvWarning { package, message } => {
                write!(f, "OSV check for {}: {}", package, message)
            }
            OrchestratorError::OsvCandidateExcluded {
                package,
                version,
                advisories,
            } => {
                write!(
                    f,
                    "OSV check for {package}: {version} vulnerable, falling back ({})",
                    if advisories.is_empty() {
                        "no advisory IDs".into()
                    } else {
                        advisories.join(", ")
                    }
                )
            }
            OrchestratorError::OsvTradeoff { package, report } => {
                write!(f, "OSV check for {package}: {}", report.describe(package))
            }
        }
    }
}

impl std::error::Error for OrchestratorError {}

/// `notices` のうち、まだ出していない通知 (`shown` に記録して返す)。同じ通知は 1 回だけ返す。
fn unseen_notices(shown: &mut HashSet<String>, notices: Vec<String>) -> Vec<String> {
    notices
        .into_iter()
        .filter(|notice| shown.insert(notice.clone()))
        .collect()
}

/// マニフェストの検出で見つけた設定の問題を出す。スピナーを消した後に呼ぶ (#163)
fn print_detection_warnings(warnings: &[String]) {
    for warning in warnings {
        eprintln!("Warning: {warning}");
    }
}

impl Orchestrator {
    pub(crate) fn live_osv_details(&self) -> bool {
        self.args.verbose || self.args.quiet || self.args.json || self.args.diff
    }
    pub(crate) fn refresh_lock_requested(&self) -> bool {
        self.args.refresh_lock
    }

    pub(crate) async fn check_locked_version(
        &self,
        ecosystem: &str,
        name: &str,
        version: &str,
    ) -> Result<(), String> {
        let Some(checker) = &self.osv_checker else {
            return Ok(());
        };
        match checker.check(ecosystem, name, version).await? {
            OsvCheck::Safe => Ok(()),
            OsvCheck::Vulnerable(ids) => Err(format!(
                "{name}@{version} is vulnerable ({})",
                ids.join(", ")
            )),
        }
    }
    /// 指定されたCLI引数で新しいオーケストレータを作成する
    pub fn new(args: CliArgs) -> Result<Self, OrchestratorError> {
        let client =
            HttpClient::new().map_err(|e| OrchestratorError::HttpClientError(e.to_string()))?;

        let osv_checker = if args.osv || args.audit_lock {
            Some(OsvChecker::new().map_err(OrchestratorError::HttpClientError)?)
        } else {
            None
        };

        Ok(Self {
            args,
            evaluated_at: chrono::Utc::now(),
            client,
            node_baselines: Default::default(),
            pypi_releases: Default::default(),
            crates_io_rate_limit: Arc::new(CratesIoRateLimit::new()),
            versions: crate::registry::versions::VersionFetcher::new(
                DEFAULT_CONCURRENCY,
                CRATES_IO_CONCURRENCY,
            ),
            git_remote: GitRemote::new(),
            osv_checker,
            global_config: None,
        })
    }

    /// グローバル設定をセットする (CLI > プロジェクト設定 の解決に使う)
    pub fn with_global_config(mut self, mut config: Option<GlobalConfig>) -> Self {
        if let Some(config) = &mut config {
            config.age_exempt.verified = Default::default();
        }
        self.global_config = config;
        self
    }

    fn resolved_max_change(&self) -> Option<crate::domain::ChangeLevel> {
        crate::global_config::resolve_max_change(self.args.max_change, self.global_config.as_ref())
    }

    /// Rust プロジェクトの Cargo.lock を走査し、`--age` を満たさない crate を
    /// 期間を満たす版へ差し戻す。`policy` は共有 lock の全メンバーから解決済みの制約。
    ///
    /// 典型的な用途: `depup --age 2w --install` 実行時、`cargo update` が
    /// semver 解決で 2 週間以内にリリースされた版 (直接依存・推移依存とも) を
    /// 引き込んでしまう場合に、それらを age 境界以前の版へ戻す。
    ///
    /// まず 1 件ずつ `cargo update -p --precise <older_version>` で戻し、互いを `=` で
    /// 固定し合う一族 (wasm-bindgen など) のように 1 件ずつでは衝突して戻せないものは、
    /// パスの最後にまとめて解き直す。
    ///
    /// 1 つの依存を差し戻すと cargo が依存サブツリーを再解決し、別の依存が
    /// 新たに age 違反になる可能性があるため、最大 `MAX_ENFORCE_LOCK_AGE_PASSES` 回
    /// 反復する。変化がなくなった時点で終了する。
    ///
    /// `preferred` は judge がこの実行で選んだ版 (画面に出した更新先)。差し戻し先の
    /// 第一候補にするので、差し戻せれば表示と lock の版が一致し、OSV や
    /// `--max-change` の判定も守られる。
    ///
    /// 戻り値: 期間を満たさなかった組ごとの最終結果、監査を終えた時点の Cargo.lock で
    /// 公開日を確かめられなかった版の数、利用者に必ず知らせるべき問題 (まとめ解きの後に
    /// 元の Cargo.lock を戻せなかった等) と、監査した Cargo 操作が書いた lock の
    /// 前後のバイト列 (`AuditReceipt`)。結果は最終の Cargo.lock の状態から組み立て直す
    pub(crate) async fn enforce_lock_age_rust_tracked(
        &self,
        cargo: &CargoAnchor,
        policy: &AgePolicy,
        baseline: &RegistryLockEntries,
        git_baseline: &crate::manifest::GitBaseline,
        preferred: &PreferredVersions,
        bar: Option<&ProgressBar>,
    ) -> (
        LockAgeAuditResult,
        Option<crate::cargo_rollback::audit::AuditReceipt>,
    ) {
        let Some(cutoff) = policy.cutoff() else {
            return (LockAgeAuditResult::default(), None);
        };
        let adapter = self.crates_io_adapter();
        let audit = LockAgeAudit {
            project_dir: &cargo.cwd,
            cutoff,
            exemptions: &policy.exemptions,
            baseline,
            preferred,
            adapter: &adapter,
            cargo: &CargoCommand::new().program(&cargo.program),
            budget: LOCK_AGE_AUDIT_BUDGET,
        };
        let mut receipt = None;
        let mut result = LockAgeAuditor::new(&audit, &self.versions, self.args.verbose)
            .run_tracked(bar, &mut receipt)
            .await;
        if let Some(receipt) = &receipt {
            // crates.io の差し戻しが lock を変えることもある。監査済みの最終バイト列で照合する。
            let content = std::str::from_utf8(&receipt.after).expect("validated UTF-8 Cargo.lock");
            let pending =
                self.audit_git_changes(content, git_baseline, policy, cutoff, &mut result);
            if tokio::time::timeout(LOCK_AGE_AUDIT_BUDGET, pending)
                .await
                .is_err()
            {
                result
                    .problems
                    .push("Git dependency age verification timed out".into());
            }
        } else if result.problems.is_empty() {
            result
                .problems
                .push("cannot verify final Cargo.lock for Git dependencies".into());
        }
        (result, receipt)
    }

    /// 共有キャッシュを使って独立した lock 監査を実行する。
    #[cfg(test)]
    async fn audit_lock_age(
        &self,
        audit: &LockAgeAudit<'_>,
        bar: Option<&ProgressBar>,
    ) -> LockAgeAuditResult {
        LockAgeAuditor::new(audit, &self.versions, self.args.verbose)
            .run(bar)
            .await
    }

    /// 1 つの依存を処理する: 版の一覧をそろえ ([`Self::fetch_dependency`])、候補を判定する
    /// ([`Self::judge_fetched`])。
    #[cfg(test)]
    async fn process_one_dependency(
        &self,
        dep: Dependency,
        manifest: &Path,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        judge: &UpdateJudge,
        bar: Option<&ProgressBar>,
        osv_baseline: Option<String>,
    ) -> OnePassResult {
        match self
            .fetch_dependency(dep, manifest, adapter, judge, &[])
            .await
        {
            Prepared::Done(result) => result,
            Prepared::Pending(fetched) => {
                self.judge_fetched(fetched, adapter, judge, bar, osv_baseline)
                    .await
            }
        }
    }

    /// 依存の確認の前半: 早期スキップ判定 → git → fetch → 公開日の解決。
    ///
    /// 版の一覧を使わずに結果が決まれば `Done`、版の一覧がそろえば `Pending` を返す。
    async fn fetch_dependency(
        &self,
        dep: Dependency,
        manifest: &Path,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        judge: &UpdateJudge,
        detected: &[ManifestInfo],
    ) -> Prepared<FetchedVersions, OnePassResult> {
        // 早期スキップ判定
        if let Some(reason) = judge.should_skip(&dep)
            && !(dep.is_git() && reason == SkipReason::Pinned && judge.age_cutoff().is_some())
        {
            return Prepared::Done(OnePassResult::new(UpdateResult::skip(dep, reason)));
        }

        // git 依存は専用ロジック。`git ls-remote` の失敗も FetchFailed の Skip になるが、
        // レジストリの取得の失敗ではないので `fetch_error` は持たない
        if dep.is_git() {
            return Prepared::Done(OnePassResult::new(
                self.judge_git_dependency(&dep, judge).await,
            ));
        }

        let requires_python =
            match crate::manifest::read_mise_requires_python(manifest, &dep, detected) {
                Ok(requirement) => requirement,
                Err(message) => {
                    return Prepared::Done(OnePassResult::new(UpdateResult::skip(
                        dep,
                        SkipReason::ParseError(message),
                    )));
                }
            };

        // registry 経由のフェッチ
        let versions = match self.versions.fetch_for_dependency(adapter, &dep).await {
            Ok(versions) => versions,
            Err(error) => {
                let mut result = OnePassResult::fetch_failed(dep, error.to_string());
                if matches!(error, crate::error::RegistryError::MiseConfigUntrusted) {
                    result.fetch_error = Some(FetchFailure::MiseConfigUntrusted);
                }
                return Prepared::Done(result);
            }
        };
        // 一覧のキャッシュは共有しても、所有者の確認はこの宣言の候補と待機期間で決める。
        if dep.language == Language::Rust
            && judge.age_cutoff().is_some()
            && judge
                .age_exemptions()
                .wants_owners(crate::update::Source::CratesIo, &dep.name)
            && judge
                .release_date_candidates(&dep, &versions)
                .within
                .iter()
                .any(|&index| !judge.admits_age(&dep, &versions[index]))
        {
            crate::registry::owners::prepare(
                judge.age_exemptions(),
                &self.client,
                &self.crates_io_rate_limit,
                crate::update::Source::CratesIo,
                &dep.name,
            )
            .await;
        }
        let versions = match self
            .resolve_java_release_dates(&dep, adapter, judge, versions)
            .await
        {
            Ok(versions) => versions,
            Err(error) => return Prepared::Done(OnePassResult::fetch_failed(dep, error)),
        };
        let versions = match self
            .resolve_tag_release_dates(&dep, adapter, judge, versions, true)
            .await
        {
            Ok(versions) => versions,
            Err(TagDateError::Unchecked(version)) => {
                return Prepared::Done(OnePassResult::new(UpdateResult::skip(
                    dep,
                    SkipReason::ReleaseDateUnchecked(version),
                )));
            }
            Err(TagDateError::Failed(error)) => {
                return Prepared::Done(OnePassResult::fetch_failed(dep, error));
            }
        };
        Prepared::Pending(FetchedVersions {
            dep,
            versions,
            initial: None,
            requires_python,
        })
    }

    /// 後半の OSV の確認で最初に問い合わせる版を、前半を終えた時点で問い合わせ始める。
    ///
    /// 後半を待つ間に照会が進み、同時に待つ照会は /v1/querybatch にまとまる。最初の候補が
    /// lock の基準版より古ければ、`judge_with_osv` と同じく先に確かめる基準版を問い合わせる。
    /// 更新先と照会先は別に扱い、最初の判定は後半で一度だけ使う。
    fn prefetch_osv(
        &self,
        fetched: &mut FetchedVersions,
        judge: &UpdateJudge,
        osv_baseline: Option<&str>,
    ) {
        let FetchedVersions { dep, versions, .. } = fetched;
        let Some((checker, ecosystem)) = self.osv_for_package(dep.language, &dep.name) else {
            return;
        };
        let result = judge.judge(dep, versions);
        if let UpdateResult::Update { new_version, .. } = &result {
            let first = osv_baseline
                .filter(|baseline| compare_dependency_versions(dep, new_version, baseline).is_lt())
                .unwrap_or(new_version);
            checker.prefetch(ecosystem, &dep.name, first);
        }
        // 所有者の確認結果は、ほかの宣言の照会で後から補われることがある。
        if judge.age_cutoff().is_none() || judge.age_exemptions().owners.is_empty() {
            fetched.initial = Some(result);
        }
    }

    /// 依存の確認の後半: 候補の判定 → OSV チェック。
    ///
    /// `bar` が `Some` のとき、OSV チェック開始時に進捗メッセージを更新する。
    async fn judge_fetched(
        &self,
        fetched: FetchedVersions,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        judge: &UpdateJudge,
        bar: Option<&ProgressBar>,
        osv_baseline: Option<String>,
    ) -> OnePassResult {
        let FetchedVersions {
            dep,
            versions,
            initial,
            requires_python,
        } = fetched;
        // OSV チェック: judge で採用しようとした候補だけを問い合わせる。
        // 脆弱なら、その候補を除外して再 judge するループで安全な候補に
        // 自然にフォールバックする (1 依存あたり通常 1〜2 API call で済む)。
        // OSV の照会先を特定できない依存にはチェック済みの印を付けない。
        let mut osv_warnings = Vec::new();
        let result = match self.osv_for_package(dep.language, &dep.name) {
            Some((checker, ecosystem)) => {
                let mut context = OsvJudgeContext {
                    checker,
                    ecosystem,
                    bar,
                    warnings: &mut osv_warnings,
                    baseline: osv_baseline.as_deref(),
                };
                judge_with_osv(self, adapter, judge, &dep, versions, initial, &mut context).await
            }
            None => Ok(judge.judge_with_requires_python(&dep, &versions, requires_python.as_ref())),
        };
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                // OSV の判定の途中で失敗しても、それまでの警告は残す
                return OnePassResult::fetch_failed(dep, error).with_osv_warnings(osv_warnings);
            }
        };
        let result = match result {
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                released_at: Some(date),
                ..
            } if adapter.release_dates_deferred() && date.timestamp() == 0 => {
                UpdateResult::skip_already_latest(dep.clone())
            }
            other => other,
        };
        OnePassResult::new(result).with_osv_warnings(osv_warnings)
    }

    /// 更新ワークフローを実行する
    pub async fn run(&self) -> OrchestratorResult {
        self.run_with_progress(!self.args.quiet).await
    }

    /// プログレス表示オプション付きで更新ワークフローを実行する
    pub async fn run_with_progress(&self, show_progress: bool) -> OrchestratorResult {
        if self.args.submodules || self.args.github_actions {
            let scope = age::project_scope_root(&self.args.path);
            let dir = self
                .args
                .path
                .canonicalize()
                .unwrap_or_else(|_| self.args.path.clone());
            for parent in dir.ancestors().take_while(|p| p.starts_with(&scope)) {
                if let Err(message) = age::validate_scope(parent) {
                    return OrchestratorResult {
                        summary: UpdateSummary::new(self.args.dry_run),
                        errors: vec![OrchestratorError::ManifestParseError {
                            path: parent.display().to_string(),
                            message,
                        }],
                        write_results: Vec::new(),
                    };
                }
            }
            let (filter, notices) = self.build_filter_for(&self.args.path);
            if !self.args.quiet {
                for notice in notices {
                    eprintln!("{notice}");
                }
            }
            let github = GitHubTagsAdapter::new(self.client.clone());
            if self.args.submodules {
                return crate::submodules::run(
                    &self.args,
                    &filter,
                    self.evaluated_at,
                    &self.git_remote,
                    &github,
                )
                .await;
            }
            let hub = crate::registry::docker_hub::DockerHub::new(&self.client);
            return github_actions::run(&self.args, &filter, self.evaluated_at, &github, hub).await;
        }

        let mut progress = Progress::new(show_progress);

        // ステップ1: マニフェストファイルを検出
        progress.spinner("Detecting manifest files...");
        let detection = detect_manifests_with_warnings(&self.args.path);
        progress.finish_and_clear();
        print_detection_warnings(&detection.warnings);

        self.process_manifests(&detection.manifests, &mut progress)
            .await
    }

    /// 複数ディレクトリにまたがって更新ワークフローを実行する (モノレポモード)
    ///
    /// 各ディレクトリのマニフェストを検出し、バージョンキャッシュを共有して
    /// 統合された結果を生成する。
    pub async fn run_directories(&self, directories: &[PathBuf]) -> OrchestratorResult {
        let mut progress = Progress::new(!self.args.quiet);

        // ステップ1: 全ディレクトリのマニフェストファイルを検出。
        // `.depup` にルートとサブディレクトリが両方含まれる場合、ルート側の
        // workspace 自動検出とサブディレクトリ側の検出で同一マニフェストが
        // 重複するため、正規化パスで重複排除する。
        progress.spinner("Detecting manifest files...");
        let mut all_manifests: Vec<ManifestInfo> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for dir in directories {
            let detection = detect_manifests_with_warnings(dir);
            for manifest in detection.manifests {
                let key =
                    std::fs::canonicalize(&manifest.path).unwrap_or_else(|_| manifest.path.clone());
                if seen.insert(key) {
                    all_manifests.push(manifest);
                }
            }
            for warning in detection.warnings {
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
            }
        }
        progress.finish_and_clear();
        print_detection_warnings(&warnings);

        self.process_manifests(&all_manifests, &mut progress).await
    }

    /// 検出されたマニフェストを処理: パース、バージョン取得、更新判定、結果書き込み
    async fn process_manifests(
        &self,
        manifests: &[ManifestInfo],
        progress: &mut Progress,
    ) -> OrchestratorResult {
        self.process_manifests_with_auditor(
            manifests,
            progress,
            &node_preflight::PnpmLockAuditor,
            &crate::cargo_scope::SystemCargoScopeResolver,
        )
        .await
    }

    async fn process_manifests_with_auditor(
        &self,
        manifests: &[ManifestInfo],
        progress: &mut Progress,
        auditor: &impl node_preflight::ExistingLockAuditor,
        resolver: &impl crate::cargo_scope::CargoScopeResolver,
    ) -> OrchestratorResult {
        let mut summary = UpdateSummary::new(self.args.dry_run);
        let mut errors = Vec::new();

        if manifests.is_empty() {
            return OrchestratorResult {
                summary,
                write_results: Vec::new(),
                errors,
            };
        }

        // mise のバージョン解決は `mise` コマンドに委譲するため、未インストールなら
        // 依存ごとに同じ fetch エラーを並べる前にマニフェストごと外す。
        let manifests = self.filter_out_unusable_mise_manifests(manifests);
        let manifests = manifests.as_slice();

        let parsed = self.parse_phase(manifests, progress, &mut errors);
        let mut mise_projects = parsed
            .iter()
            .filter_map(|manifest| {
                let project = manifest.info.mise_project.as_deref()?;
                manifest
                    .dependencies
                    .iter()
                    .any(|dep| crate::manifest::mise_package_manager(&dep.name).is_some())
                    .then_some(project)
            })
            .peekable();
        // --mise でも、検出した子の package.json は同期対象になり得る。
        let mut pins = if mise_projects.peek().is_some() {
            crate::manifest::capture_package_manager_pins(
                mise_projects.chain(
                    manifests
                        .iter()
                        .filter(|info| info.language == Language::Node)
                        .filter_map(|info| info.path.parent()),
                ),
            )
        } else {
            Default::default()
        };
        self.check_phase(
            parsed,
            manifests,
            progress,
            &mut summary,
            &mut errors,
            auditor,
        )
        .await;
        // Cargo の解決単位 (cargo locate-project) は、直接依存どうしの要求の確認と、
        // install の前の確認で同じものを使う。判定は必要になったときに 1 回だけ走る
        let cargo_boundary = self.rust_lock_boundary();
        let cargo_membership = crate::cargo_scope::CargoMembership::new(
            manifests
                .iter()
                .filter(|info| info.language == Language::Rust)
                .map(|info| info.path.clone())
                .chain(
                    summary
                        .manifests
                        .iter()
                        .filter(|result| result.language == Language::Rust)
                        .map(|result| result.path.clone()),
                ),
            &cargo_boundary,
            resolver,
        );
        self.align_cargo_requirements(
            manifests,
            &cargo_membership,
            progress,
            &mut summary,
            &mut errors,
        )
        .await;
        let skip = if self.args.install && !self.args.dry_run {
            let scopes = node_preflight::ScopeContext {
                manifests,
                cargo: &cargo_membership,
            };
            progress.start(0, "Checking Node lockfiles before install");
            let bar = progress.bar();
            let blocked = node_preflight::preflight(
                &summary,
                &scopes,
                &errors,
                self.args.refresh_lock,
                |dir| self.resolved_age_policy_for_language(dir, Language::Node),
                auditor,
                bar.as_ref(),
            )
            .await;
            progress.finish_and_clear();
            node_preflight::block(&mut summary, &mut errors, &scopes, &blocked)
        } else {
            BTreeSet::new()
        };
        node_preflight::resolve_inherited_pins(&summary, &mut pins, &skip, &mut errors).await;
        let mut pnpm_baselines = if self.args.install && !self.args.dry_run {
            node_preflight::pin_baselines(&summary, manifests, &pins, &skip).await
        } else {
            BTreeMap::new()
        };
        let mut write_results = self
            .write_phase(&mut summary, progress, &mut errors, &skip, manifests, &pins)
            .await;
        for write in &mut write_results {
            for sync in &mut write.package_manager_syncs {
                if sync.to.starts_with("pnpm@") {
                    sync.pnpm_baseline = pnpm_baselines
                        .remove(&crate::node_scope::node_resolution_directory(&sync.path));
                }
            }
        }

        OrchestratorResult {
            summary,
            write_results,
            errors,
        }
    }

    /// 解析と書き戻しの両方に同じグループの指定を渡す。
    fn manifest_parser(&self, path: &Path, language: Language) -> Box<dyn ManifestParser> {
        if language == Language::Python
            && let Some(group) = &self.args.python_group
        {
            return Box::new(PyprojectTomlParser::for_group(group.clone()));
        }
        parser_for(path, language)
    }

    /// パース phase: 各マニフェストを読み、依存配列を作る。
    /// 言語フィルタに該当しないマニフェストはスキップ、読み込み/パースエラーは `errors` に追加して継続する。
    /// Rust プロジェクトでは Cargo.lock から git 依存の現在コミットも補完する。
    fn parse_phase<'a>(
        &self,
        manifests: &'a [ManifestInfo],
        progress: &mut Progress,
        errors: &mut Vec<OrchestratorError>,
    ) -> Vec<ParsedManifest<'a>> {
        progress.spinner("Parsing manifests...");
        let mut parsed = Vec::new();
        for info in manifests {
            if !self.should_process_language(info.language) {
                continue;
            }
            let parser = self.manifest_parser(&info.path, info.language);
            let parse_error = |message: String| OrchestratorError::ManifestParseError {
                path: info.path.display().to_string(),
                message,
            };
            let content = match std::fs::read_to_string(&info.path) {
                Ok(c) => c,
                Err(e) => {
                    errors.push(parse_error(e.to_string()));
                    continue;
                }
            };
            // 書き換え (`ManifestWriter`) と同じく、先頭の UTF-8 の BOM を除いた本文を parse する (#103)
            let (_, body) = crate::manifest::split_utf8_bom(&content);
            let mut dependencies = match parser.parse(body) {
                Ok(deps) => deps,
                Err(e) => {
                    errors.push(parse_error(e.to_string()));
                    continue;
                }
            };
            if info.language == Language::Rust {
                enrich_with_cargo_lock(&info.path, &self.rust_lock_boundary(), &mut dependencies);
            }
            let skip_reason = (info.language == Language::Java
                && GradleFile::of(&info.path) == GradleFile::Wrapper
                && has_gradle_wrapper_checksum(body))
            .then_some(SkipReason::GradleWrapperChecksum)
            .or_else(|| {
                (info.language == Language::NuGet
                    && info
                        .path
                        .file_name()
                        .is_some_and(|n| n.eq_ignore_ascii_case("packages.config")))
                .then_some(SkipReason::NuGetLegacy)
            });
            let excluded_owner_keys = if self
                .global_config
                .as_ref()
                .is_some_and(|c| !c.age_exempt.owners.is_empty())
            {
                match info.language {
                    Language::Ruby => crate::manifest::GemfileParser::other_sources(body),
                    Language::Mise => crate::manifest::MiseParser::custom_backends(body),
                    _ => BTreeSet::new(),
                }
            } else {
                BTreeSet::new()
            };
            parsed.push(ParsedManifest {
                info,
                excluded_owner_keys,
                dependencies,
                skip_reason,
            });
        }
        progress.finish_and_clear();
        parsed
    }

    /// チェック phase: 各依存のバージョンを並列取得し、`judge` で判定して `summary` に集約する。
    ///
    /// 準備 (設定の解釈と通知・pnpm の overrides の確認・adapter の用意) はマニフェストの順に済ませ、
    /// 依存はマニフェストをまたいで並列に確かめる (Swift は `check_batches`)。結果とエラーは
    /// マニフェストの順・依存の順に集める。
    async fn check_phase<'a>(
        &self,
        parsed: Vec<ParsedManifest<'a>>,
        detected: &[ManifestInfo],
        progress: &mut Progress,
        summary: &mut UpdateSummary,
        errors: &mut Vec<OrchestratorError>,
        auditor: &impl node_preflight::ExistingLockAuditor,
    ) {
        let total_deps: usize = parsed.iter().map(|p| p.dependencies.len()).sum();
        progress.start(total_deps as u64, "Checking dependencies");
        let progress_bar = progress.bar();

        let mut pnpm_settings = BTreeMap::new();
        // 出した通知。同じ通知をマニフェストごとに繰り返さない (#108)
        let mut shown_notices = HashSet::new();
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
        let mut prepared = Vec::with_capacity(parsed.len());
        for manifest in parsed {
            prepared.push(
                self.prepare_manifest_check(
                    manifest,
                    progress,
                    &mut pnpm_settings,
                    &mut shown_notices,
                    &crates_io,
                    auditor,
                )
                .await,
            );
        }

        let ready: Vec<_> = prepared
            .iter()
            .filter_map(|item| item.as_ref().ok())
            .collect();
        let sizes: Vec<_> = ready
            .iter()
            .map(|manifest| (manifest.info.language, manifest.dependencies.len()))
            .collect();
        let mut pending = ready.iter().flat_map(|manifest| {
            manifest
                .dependencies
                .iter()
                .map(move |dependency| (*manifest, dependency))
        });
        let mut outcomes = Vec::with_capacity(total_deps);
        for batch in check_batches(&sizes) {
            // 結果は入力順で返るため出力順は安定する。fetch_versions は内部でレジストリ別の
            // Semaphore を持つため、crates.io のレート制限などは従来どおり尊重される。
            // 各依存の開始/OSV 開始/完了で `ProgressBar` を直接更新するため、collect 前から
            // `pos` と `msg` が動く。
            let tasks: Vec<_> = pending.by_ref().take(batch).collect();
            let results = check_in_two_stages(
                tasks,
                version_check_concurrency(batch),
                |(manifest, pending)| {
                    let bar = progress_bar.clone();
                    async move {
                        let dep = pending.dependency.clone();
                        if let Some(ref b) = bar {
                            b.set_message(format!("Checking {}", dep.name));
                        }
                        let fetched = match pending.skip.clone() {
                            Some(reason) => {
                                Prepared::Done(OnePassResult::new(UpdateResult::skip(dep, reason)))
                            }
                            None => {
                                self.fetch_dependency(
                                    dep,
                                    &manifest.info.path,
                                    &*manifest.adapter,
                                    &manifest.judge,
                                    detected,
                                )
                                .await
                            }
                        };
                        match fetched {
                            Prepared::Done(result) => {
                                if let Some(ref b) = bar {
                                    b.inc(1);
                                }
                                Prepared::Done(result)
                            }
                            Prepared::Pending(mut fetched) => {
                                self.prefetch_osv(
                                    &mut fetched,
                                    &manifest.judge,
                                    pending.osv_baseline.as_deref(),
                                );
                                Prepared::Pending((manifest, pending, fetched))
                            }
                        }
                    }
                },
                |(manifest, pending, fetched)| {
                    let bar = progress_bar.clone();
                    async move {
                        let result = self
                            .judge_fetched(
                                fetched,
                                &*manifest.adapter,
                                &manifest.judge,
                                bar.as_ref(),
                                pending.osv_baseline.clone(),
                            )
                            .await;
                        if let Some(ref b) = bar {
                            b.inc(1);
                        }
                        result
                    }
                },
            )
            .await;
            outcomes.extend(results);
        }

        // errors / manifest_result を順序を保って集約 (progress は並列タスク側で更新済み)
        let mut outcomes = outcomes.into_iter();
        // summary と同じ順に保持し、Tauri の再判定でも同じ judge と lock の基準版を使う。
        let mut checked = Vec::with_capacity(ready.len());
        let mut reported = HashSet::new();
        for item in prepared {
            let manifest = match item {
                Ok(manifest) => manifest,
                Err(error) => {
                    errors.push(error);
                    continue;
                }
            };
            let mut manifest_result =
                ManifestUpdateResult::new(&manifest.info.path, manifest.info.language);
            manifest_result.age_seconds = manifest.age_seconds;
            manifest_result.age_source = Some(manifest.age_source.clone());
            let mut untrusted = false;
            for result in outcomes.by_ref().take(manifest.dependencies.len()) {
                match result.fetch_error {
                    Some(FetchFailure::MiseConfigUntrusted) => {
                        untrusted = true;
                        continue;
                    }
                    Some(FetchFailure::Message(message))
                        if reported.insert((result.name.clone(), message.clone())) =>
                    {
                        errors.push(OrchestratorError::RegistryError {
                            package: result.name,
                            message,
                        });
                    }
                    Some(FetchFailure::Message(_)) | None => {}
                }
                errors.extend(result.osv_warnings);
                manifest_result.add_result(result.outcome);
            }
            // ほかの取得エラーは残すが、未信頼の設定は一部のツールだけでも書き換えない。
            if untrusted {
                progress.suspend(|| eprintln!(
                    "⚠ skipping {}: mise configuration is not trusted. Review it before running `mise trust`.",
                    crate::user_path::display(&manifest.info.path)
                ));
            } else {
                summary.add_manifest(manifest_result);
                checked.push(manifest);
            }
        }
        progress.finish_and_clear();
        self.sync_tauri_if_needed(detected, &checked, progress, summary, errors)
            .await;
    }

    /// check の段で、1 つのマニフェストの依存を確かめる準備をする (マニフェストの順に呼ぶ)。
    ///
    /// 設定の通知と pnpm の overrides の確認はここで出す。設定を解釈できないなど依存を
    /// 確かめずに止める場合は、そのマニフェストの位置に出すエラーを返す。
    async fn prepare_manifest_check<'a>(
        &self,
        manifest: ParsedManifest<'a>,
        progress: &mut Progress,
        pnpm_settings: &mut BTreeMap<PathBuf, Result<crate::pnpm_overrides::PnpmOverrides, String>>,
        shown_notices: &mut HashSet<String>,
        crates_io: &Arc<CratesIoAdapter>,
        auditor: &impl node_preflight::ExistingLockAuditor,
    ) -> Result<PreparedManifest<'a>, OrchestratorError> {
        let ParsedManifest {
            info,
            dependencies,
            skip_reason,
            excluded_owner_keys,
        } = manifest;
        let osv_baselines = self.osv_baselines(info, &dependencies).await;
        let dir = info.path.parent().unwrap_or(&self.args.path);
        let (mut filter, policy, notices, age_source) = self
            .manifest_filter_with_source(dir, info.language)
            .map_err(|message| OrchestratorError::ManifestParseError {
                path: info.path.display().to_string(),
                message,
            })?;
        filter.age_exempt.excluded_owner_keys = excluded_owner_keys;
        if info.language == Language::Python
            && !filter.age_exempt.is_empty()
            && skip_reason.is_none()
            && let Some(cutoff) = policy.cutoff()
        {
            let names: BTreeSet<_> = dependencies
                .iter()
                .filter(|dep| filter.package_filter_skip_reason(dep).is_none())
                .map(|dep| crate::manifest::normalize_python_package_name(&dep.name))
                .collect();
            self.prepare_pypi(&mut filter.age_exempt, cutoff, names, false)
                .await;
        }
        // 設定を確かめてから通知する。止めたマニフェストについて、採らなかった設定を
        // 使うような通知を出さない (#167)
        for notice in unseen_notices(shown_notices, notices) {
            // 進捗バーの表示中は、バーと混ざらないように出す
            progress.suspend(|| eprintln!("{notice}"));
        }
        let overrides = if info.language == Language::Node
            && dependencies
                .iter()
                .any(|dependency| filter.package_filter_skip_reason(dependency).is_none())
        {
            let scope = crate::node_scope::node_resolution_directory(&info.path);
            if let std::collections::btree_map::Entry::Vacant(entry) =
                pnpm_settings.entry(scope.clone())
            {
                entry.insert(auditor.overrides(&scope).await);
            }
            match &pnpm_settings[&scope] {
                Ok(settings) => Some(settings),
                Err(message) => {
                    return Err(OrchestratorError::ManifestParseError {
                        path: info.path.display().to_string(),
                        message: format!("could not verify effective pnpm overrides: {message}"),
                    });
                }
            }
        } else {
            None
        };
        if filter.min_age.is_some()
            && !filter.age_exempt.github.is_empty()
            && !dependencies.is_empty()
            && !matches!(
                info.language,
                Language::Rust | Language::Go | Language::Swift | Language::Python
            )
        {
            progress
                .suspend(|| eprintln!("Notice: age_exempt.github does not cover this registry"));
        }
        // 私設のレジストリやリポジトリから取る依存は、公開レジストリの版で判定しない (#91)。
        let sources = RegistrySources::for_manifest(info, &self.args.path);
        let dependencies: Vec<_> = dependencies
            .into_iter()
            .map(|dependency| {
                let skip = filter
                    .package_filter_skip_reason(&dependency)
                    .or(skip_reason.clone())
                    .or(sources.skip_reason(&dependency.name))
                    .or_else(|| {
                        overrides
                            .and_then(|settings| settings.reason(&dependency))
                            .map(SkipReason::PnpmOverride)
                    });
                PendingDependency {
                    osv_baseline: osv_baselines.get(dependency.manifest_name()).cloned(),
                    skip,
                    dependency,
                }
            })
            .collect();
        if policy.cutoff().is_some() && !filter.age_exempt.owners.is_empty() {
            let source = match info.language {
                Language::Go => Some(crate::update::Source::Go),
                Language::Swift => Some(crate::update::Source::Swift),
                Language::Ruby => Some(crate::update::Source::Rubygems),
                Language::Php => Some(crate::update::Source::Packagist),
                Language::Mise => Some(crate::update::Source::Mise),
                _ => None,
            };
            if let Some(source) = source {
                stream::iter(
                    dependencies
                        .iter()
                        .filter(|dep| dep.skip.is_none() && dep.dependency.git_source.is_none()),
                )
                .for_each_concurrent(6, |dep| {
                    crate::registry::owners::prepare(
                        &filter.age_exempt,
                        &self.client,
                        &self.crates_io_rate_limit,
                        source,
                        &dep.dependency.name,
                    )
                })
                .await;
            }
        }
        let adapter: Arc<dyn RegistryAdapter + Send + Sync> = if info.language == Language::Mise {
            Arc::new(
                MiseAdapter::for_project(dir, policy.cutoff())
                    .with_exemptions(filter.age_exempt.clone()),
            )
        } else if info.language == Language::Rust {
            crates_io.clone()
        } else if info.language == Language::Java {
            self.versions
                .source_adapter(MavenCentralAdapter::for_manifest(
                    self.client.clone(),
                    &info.path,
                ))
        } else if info.language == Language::Swift {
            self.versions
                .source_adapter(GitHubTagsAdapter::new(self.client.clone()))
        } else {
            Arc::from(self.get_adapter(info.language))
        };
        let mut judge = UpdateJudge::with_time(filter, self.evaluated_at);
        if info.language == Language::Mise && self.args.max_change.is_none() {
            let project = info
                .mise_project
                .as_deref()
                .unwrap_or_else(|| crate::manifest::mise_project_directory(&info.path));
            let limits = crate::config::read_mise_change_limits(project).map_err(|message| {
                OrchestratorError::ManifestParseError {
                    path: info.path.display().to_string(),
                    message,
                }
            })?;
            judge = judge.with_mise_change_limits(limits);
        }
        Ok(PreparedManifest {
            age_seconds: policy.min_age.map(|age| age.as_secs()),
            age_source,
            info,
            judge,
            adapter,
            dependencies,
        })
    }

    /// Tauri プロジェクトが含まれていれば、npm / crate のバージョンを同期する。
    async fn sync_tauri_if_needed(
        &self,
        manifests: &[ManifestInfo],
        checked: &[PreparedManifest<'_>],
        progress: &mut Progress,
        summary: &mut UpdateSummary,
        errors: &mut Vec<OrchestratorError>,
    ) {
        let projects: BTreeSet<_> = manifests
            .iter()
            .filter_map(|manifest| tauri_project_directory(manifest, manifests))
            .collect();
        if projects.is_empty() {
            return;
        }
        progress.spinner("Synchronizing Tauri versions...");
        for project_dir in projects {
            self.synchronize_tauri_versions(summary, checked, errors, project_dir)
                .await;
        }
        progress.finish_and_clear();
    }

    /// 書き込み phase: 更新を適用 (`dry_run` ならプレビューのみ) し、書き込みエラーを集約する。
    ///
    /// 書き込めなかった更新は `summary` に記録する。以後の出力・install・lock の監査は、
    /// 書き込めた (dry-run では書き込める見込みの) 更新だけを更新として扱う
    async fn write_phase(
        &self,
        summary: &mut UpdateSummary,
        progress: &mut Progress,
        errors: &mut Vec<OrchestratorError>,
        skip: &BTreeSet<PathBuf>,
        manifests: &[ManifestInfo],
        pins: &crate::manifest::PackageManagerPins,
    ) -> Vec<WriteResult> {
        if !self.args.dry_run {
            progress.spinner("Writing updates...");
        }
        let nuget =
            crate::manifest::NuGetParser::prepare(&self.client, &summary.manifests, skip).await;
        let writer = ManifestWriter::new(self.args.dry_run);
        let write_results = writer.apply_scoped_updates(
            &summary.manifests,
            |path, language| match nuget.get(path) {
                Some(parser) => Box::new(parser.clone()),
                None => self.manifest_parser(path, language),
            },
            skip,
            manifests,
            pins,
            self.resolved_max_change(),
        );
        progress.finish_and_clear();

        for result in &write_results {
            for (path, reason) in &result.package_manager_warnings {
                errors.push(OrchestratorError::PackageManagerSyncWarning {
                    path: path.clone(),
                    reason: reason.clone(),
                });
            }
            for failure in &result.failed_updates {
                summary.record_write_error(&result.path, failure.index, failure.reason.clone());
            }
            for error in &result.errors {
                errors.push(OrchestratorError::WriteError {
                    path: result.path.display().to_string(),
                    message: error.clone(),
                });
            }
        }
        write_results
    }

    /// CLI引数からUpdateFilterを構築する
    #[cfg(test)]
    fn build_filter(&self) -> UpdateFilter {
        self.build_filter_for(&self.args.path).0
    }

    /// `dir` のマニフェストに使う `UpdateFilter` と、利用者に知らせる通知 (age の設定の優先
    /// 順位と、mise の excludes を depup が解釈しないこと)。check の段階はマニフェストごとに
    /// 呼ぶので、通知はここで出さずに返し、呼び出し側が同じ通知を 1 回だけ、進捗バーを避けて
    /// 出す。以前はここで出していたので、マニフェストの数だけ繰り返し、進捗バーと混ざって
    /// いた (#108)。
    fn build_filter_for(&self, dir: &Path) -> (UpdateFilter, Vec<String>) {
        let (filter, notices, _) = self.filter_with_source(dir);
        (filter, notices)
    }

    fn filter_with_source(&self, dir: &Path) -> (UpdateFilter, Vec<String>, String) {
        let mut filter = UpdateFilter::new();

        // 言語フィルタ
        let selected = self.args.selected_languages();
        if !selected.is_empty() {
            filter = filter.with_languages(selected);
        }

        // パッケージフィルタ
        if !self.args.exclude.is_empty() {
            filter = filter.with_exclude(self.args.exclude.clone());
        }
        if !self.args.only.is_empty() {
            filter = filter.with_only(self.args.only.clone());
        }

        // ピン留めバージョンを含める
        if self.args.include_pinned {
            filter = filter.with_include_pinned(true);
        }

        let resolved = age::resolve(
            &self.args,
            self.global_config.as_ref(),
            dir,
            self.evaluated_at,
        );
        let mut notices = resolved.notices();
        filter.min_age = resolved.policy.min_age;
        filter.age_exempt = resolved.policy.exemptions;
        // mise の除外設定は depup 側で解釈しないため、食い違いを通知する
        notices.extend(self.mise_age_excludes_warning());

        // 変更レベル上限
        if let Some(level) = self.resolved_max_change() {
            filter = filter.with_max_change(level);
        }

        (filter, notices, resolved.source)
    }

    /// `dir` の `language` のマニフェストを判定するフィルタ (age の設定を反映したもの)、
    /// その age の設定、利用者に知らせる通知。age の設定を解釈できなければ、その理由。
    /// check の段と、Cargo の要求に合わせて更新先を選び直すときで、同じ条件で判定する
    fn manifest_filter(
        &self,
        dir: &Path,
        language: Language,
    ) -> Result<(UpdateFilter, AgePolicy, Vec<String>), String> {
        self.manifest_filter_with_source(dir, language)
            .map(|(filter, policy, notices, _)| (filter, policy, notices))
    }

    fn manifest_filter_with_source(
        &self,
        dir: &Path,
        language: Language,
    ) -> Result<(UpdateFilter, AgePolicy, Vec<String>, String), String> {
        let (mut filter, notices, mut source) = self.filter_with_source(dir);
        let policy = self.resolved_age_policy_for_language(dir, language)?;
        if policy.min_age > filter.min_age {
            source = format!("{} package manager", language.display_name());
        }
        filter.min_age = policy.min_age;
        filter.age_exempt = policy.exemptions.clone();
        Ok((filter, policy, notices, source))
    }

    /// ディレクトリの明示設定と実行ルート内の祖先設定から age を解決する。
    pub fn resolved_age_policy_for(&self, dir: &Path) -> AgePolicy {
        age::resolve(
            &self.args,
            self.global_config.as_ref(),
            dir,
            self.evaluated_at,
        )
        .policy
    }

    /// PM 自身の明示設定を含め、より厳しい値を維持する。
    pub fn resolved_age_policy_for_language(
        &self,
        dir: &Path,
        language: Language,
    ) -> Result<AgePolicy, String> {
        let mut policy = self.resolved_age_policy_for(dir);
        let root = age::project_scope_root(&self.args.path);
        let scope_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        for scope in scope_dir
            .ancestors()
            .take_while(|scope| scope.starts_with(&root))
        {
            age::validate_scope(scope)?;
        }
        // mise の利用者設定は --no-age で上書きする。プロジェクトの明示制約は残す。
        let include_user_settings = language != Language::Mise || !self.args.no_age;
        if let Some(age) = crate::manifest::native_age::native_min_age(
            language,
            dir,
            self.evaluated_at,
            include_user_settings,
        )? {
            policy.min_age = policy.min_age.max(Some(age));
            policy.exemptions = crate::update::AgeExemptions::default();
        }
        if matches!(language, Language::Python | Language::Mise) && policy.min_age.is_some() {
            crate::manifest::native_age::restrict_pypi(&scope_dir, &mut policy.exemptions);
        }
        if matches!(language, Language::Node | Language::Mise)
            && (policy
                .exemptions
                .owners
                .contains_key(&crate::update::Source::Npm)
                || policy
                    .exemptions
                    .packages
                    .iter()
                    .any(|p| p.source == crate::update::Source::Npm))
        {
            let sources = crate::registry_sources::NodeSources::for_exemptions(dir, &root);
            policy.exemptions.packages.retain(|p| {
                p.source != crate::update::Source::Npm
                    || sources.verdict(&p.package) == crate::registry_sources::Verdict::Public
            });
            if policy
                .exemptions
                .owners
                .contains_key(&crate::update::Source::Npm)
            {
                policy.exemptions.npm_sources.push(Arc::new(sources));
            }
        }
        Ok(policy)
    }

    /// 直接依存の判定と、共有ライブラリの依存も含む uv の解決で同じ証拠を使う。
    pub(crate) async fn prepare_pypi(
        &self,
        rules: &mut crate::update::AgeExemptions,
        cutoff: chrono::DateTime<chrono::Utc>,
        mut names: BTreeSet<String>,
        install: bool,
    ) {
        use crate::update::Source;
        let verify = !rules.github.is_empty() && rules.limits.is_some();
        let configured = rules
            .packages
            .iter()
            .chain(
                rules
                    .limits
                    .iter()
                    .flatten()
                    .filter(|_| verify || rules.owners.contains_key(&Source::Pypi)),
            )
            .filter(|p| p.source == Source::Pypi)
            .map(|p| p.package.clone())
            .collect::<BTreeSet<_>>();
        names.retain(|name| configured.contains(name) || rules.wants_owners(Source::Pypi, name));
        if install {
            names.extend(configured);
        }
        let mut results = stream::iter(names)
            .map(|name| self.pypi_metadata(name, cutoff, verify))
            .buffer_unordered(6);
        while let Some((name, releases)) = results.next().await {
            rules.pypi.insert(name, releases);
        }
    }

    async fn pypi_metadata(
        &self,
        name: String,
        cutoff: chrono::DateTime<chrono::Utc>,
        verify: bool,
    ) -> (String, Arc<crate::registry::PypiReleases>) {
        let key = (name.clone(), verify);
        if let Some(releases) = self.pypi_releases.lock().await.get(&key).cloned() {
            return (name, releases);
        }
        let releases = crate::registry::PypiReleases::fetch(
            &self.client,
            &name,
            cutoff,
            self.evaluated_at,
            verify,
            self.global_config
                .as_ref()
                .map(|config| &config.age_exempt.verified),
        )
        .await;
        let releases = if let Some((releases, versions)) = releases {
            self.versions
                .cache
                .lock()
                .await
                .insert_if_absent((Language::Python, name.clone()), versions);
            releases
        } else {
            eprintln!(
                "Warning: PyPI metadata unavailable for {name}. Keeping the normal age cutoff."
            );
            Default::default()
        };
        let releases = Arc::new(releases);
        self.pypi_releases
            .lock()
            .await
            .insert(key, releases.clone());
        (name, releases)
    }

    /// member 内で起動した場合も、cargo が実際に更新する workspace lock を監査する。
    pub fn rust_lock_boundary(&self) -> PathBuf {
        age::cargo_workspace_root(&self.args.path)
    }

    /// 実行ルートの age (既存のライブラリ API)。
    pub fn resolved_min_age(&self) -> Option<Duration> {
        self.resolved_age_policy_for(&self.args.path).min_age
    }

    #[cfg(test)]
    fn resolved_age_exemptions(&self) -> crate::update::AgeExemptions {
        self.resolved_age_policy_for(&self.args.path).exemptions
    }

    /// `mise` コマンドが無い環境では mise マニフェストを処理対象から外す。
    ///
    /// mise のバージョン解決は `mise ls-remote` に委譲しているため、コマンドが
    /// 無ければ全ツールが同じ理由で fetch 失敗する。依存の数だけ同じエラーを
    /// 並べても情報量がないので、マニフェスト単位で外して警告を 1 回だけ出す。
    fn filter_out_unusable_mise_manifests(&self, manifests: &[ManifestInfo]) -> Vec<ManifestInfo> {
        use colored::Colorize as _;

        let mise_manifests = manifests
            .iter()
            .filter(|m| m.language == Language::Mise)
            .count();
        if mise_manifests == 0 || MiseAdapter::is_available() {
            return manifests.to_vec();
        }

        let msg = format!(
            "⚠ skipping {} mise manifest(s): `mise` command not found in PATH (see https://mise.jdx.dev)",
            mise_manifests
        );
        eprintln!("{}", msg.yellow());

        manifests
            .iter()
            .filter(|m| m.language != Language::Mise)
            .cloned()
            .collect()
    }

    /// mise の `minimum_release_age_excludes` は depup の許可設定に取り込まない。
    /// 設定されている場合に一度だけ注意を促す。
    ///
    /// age の例外は depup の利用者設定にあるものだけを適用する。
    fn mise_age_excludes_warning(&self) -> Option<String> {
        use colored::Colorize as _;
        if !has_mise_config(&self.args.path) {
            return None;
        }
        let mise = MiseSettings::from_dir(&self.args.path);
        if mise.minimum_release_age_excludes.is_empty() {
            return None;
        }
        let msg = format!(
            "⚠ mise's minimum_release_age_excludes ({}) is not applied by depup: configure age_exempt.mise separately",
            mise.minimum_release_age_excludes.join(", ")
        );
        Some(msg.yellow().to_string())
    }

    /// CLI引数に基づいて言語を処理すべきかチェックする
    fn should_process_language(&self, language: Language) -> bool {
        let selected = self.args.selected_languages();
        selected.is_empty() || selected.contains(&language)
    }

    /// crates.io のアダプタ。check フェーズと lock 監査で、同じレート制限状態を使う
    /// (別インスタンスにすると、直前の API リクエストから 1 秒経たずに次が飛ぶ)。
    ///
    /// 公開者で age を免除する設定 (グローバル設定の `age_exempt.github`) があれば、
    /// 公開者を返す API で版の一覧を取る。設定はグローバル設定だけにあるので、
    /// 実行全体で同じ取得方法になり、キャッシュした一覧を別のスコープで使っても
    /// 公開者の情報は欠けない。
    fn crates_io_adapter(&self) -> CratesIoAdapter {
        let publishers_required = self
            .global_config
            .as_ref()
            .is_some_and(|config| !config.age_exempt.github.is_empty());
        let adapter = CratesIoAdapter::with_rate_limit(
            self.client.clone(),
            self.crates_io_rate_limit.clone(),
        )
        .requiring_publishers(publishers_required);
        if let Some(config) = &self.global_config
            && !self.args.no_age
            && config
                .age_exempt
                .owners
                .contains_key(&crate::update::Source::CratesIo)
            && let Some(cutoff) = crate::domain::cutoff_from(
                self.evaluated_at,
                self.args
                    .age
                    .or_else(|| config.age_duration())
                    .unwrap_or(crate::global_config::DEFAULT_AGE),
            )
        {
            return adapter.with_owners(config.age_exempt.verified.clone(), cutoff);
        }
        adapter
    }

    /// 言語に対応するレジストリアダプタを取得する
    fn get_adapter(&self, language: Language) -> Box<dyn RegistryAdapter + Send + Sync> {
        match language {
            Language::Node => {
                let mut adapter = NpmAdapter::new(self.client.clone());
                if let Some(config) = &self.global_config {
                    adapter = adapter.with_owners(&config.age_exempt);
                }
                Box::new(adapter)
            }
            Language::Python => Box::new(PyPIAdapter::new(self.client.clone())),
            Language::Rust => Box::new(self.crates_io_adapter()),
            Language::Go => Box::new(GoProxyAdapter::new(self.client.clone())),
            Language::Ruby => Box::new(RubyGemsAdapter::new(self.client.clone())),
            Language::NuGet => Box::new(crate::registry::NuGetAdapter::new(self.client.clone())),
            Language::Php => Box::new(PackagistAdapter::new(self.client.clone())),
            Language::Java => Box::new(MavenCentralAdapter::new(self.client.clone())),
            Language::Swift => Box::new(GitHubTagsAdapter::new(self.client.clone())),
            // mise は HTTP レジストリではなく `mise ls-remote` の呼び出しで解決する
            Language::Mise => Box::new(MiseAdapter::new()),
        }
    }

    /// チェック・同期・監査で共有する取得状態を使う。
    async fn fetch_versions(
        &self,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        package: &str,
    ) -> Result<SharedVersions, crate::error::RegistryError> {
        self.versions.fetch(adapter, package).await
    }

    /// GitHub と Go Proxy のタグ一覧には公開日がない。age が有効なら、judge が選ぶ順に
    /// 候補の公開日を取得し、age を満たす版に当たったら止める。公開日を確認できない版は
    /// 日付のないまま残り、judge が候補から外す。GitHub への問い合わせは 1 依存
    /// [`MAX_TAG_DATE_LOOKUPS`] 回まで (未認証の GitHub API は 1 時間 60 回。この実行で
    /// 解決済みの版は数えない)。上限に達したら、まだ確かめていない版を返す。
    async fn resolve_tag_release_dates(
        &self,
        dep: &Dependency,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        judge: &UpdateJudge,
        mut versions: SharedVersions,
        check_current: bool,
    ) -> Result<SharedVersions, TagDateError> {
        if !matches!(dep.language, Language::Swift | Language::Go) || judge.age_cutoff().is_none() {
            return Ok(versions);
        }
        let candidates = judge.release_date_candidates(dep, &versions);
        let mut lookups = 0;
        for index in candidates.within {
            match self
                .check_tag_date(
                    dep,
                    adapter,
                    judge,
                    &mut Arc::make_mut(&mut versions)[index],
                    &mut lookups,
                )
                .await?
            {
                TagCheck::Admitted => return Ok(versions),
                TagCheck::Rejected => {}
                TagCheck::OutOfLookups => {
                    return Err(TagDateError::Unchecked(versions[index].version.clone()));
                }
            }
        }
        // `--max-change` の内側に期間を満たす版が無い。外側に期間を満たす版があれば、judge は
        // ほかの言語と同じく `--max-change` で止まったと報告する (どちらでも更新はしない)
        for index in candidates.beyond {
            match self
                .check_tag_date(
                    dep,
                    adapter,
                    judge,
                    &mut Arc::make_mut(&mut versions)[index],
                    &mut lookups,
                )
                .await?
            {
                TagCheck::Admitted | TagCheck::OutOfLookups => return Ok(versions),
                TagCheck::Rejected => {}
            }
        }
        // Go の初回判定で更新先がなく、現在版の日付次第で「最新」「公開直後」を
        // 区別できるときだけ確認する。OSV が更新先を退けた後の再選択では不要。
        if check_current
            && dep.language == Language::Go
            && let Some(current) = crate::update::current_version_info(dep, &versions)
            && current.released_at.is_none()
            && matches!(
                judge.judge(dep, &versions),
                UpdateResult::Skip {
                    reason: SkipReason::NoSuitableVersion,
                    ..
                }
            )
        {
            let index = versions
                .element_offset(current)
                .expect("current version borrowed from versions");
            self.check_tag_date(
                dep,
                adapter,
                judge,
                &mut Arc::make_mut(&mut versions)[index],
                &mut lookups,
            )
            .await?;
        }
        Ok(versions)
    }

    /// 候補 1 件の公開日を確かめる。この実行で解決していなければ問い合わせ、`lookups` を数える
    async fn check_tag_date(
        &self,
        dep: &Dependency,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        judge: &UpdateJudge,
        info: &mut VersionInfo,
        lookups: &mut usize,
    ) -> Result<TagCheck, TagDateError> {
        let version = &info.version;
        // 公開者の例外なら、公開日を取らずに judge がこの版を選ぶ
        if judge.admits_age(dep, info) {
            return Ok(TagCheck::Admitted);
        }
        if info.released_at.is_none() {
            info.released_at = match self
                .versions
                .cached_release_date(adapter, &dep.name, version)
                .await
            {
                Some(date) => date,
                None if dep.language == Language::Swift && *lookups == MAX_TAG_DATE_LOOKUPS => {
                    return Ok(TagCheck::OutOfLookups);
                }
                None => {
                    *lookups += 1;
                    self.versions
                        .release_date(adapter, &dep.name, version)
                        .await
                        .map_err(TagDateError::Failed)?
                }
            };
        }
        Ok(if judge.admits_age(dep, info) {
            TagCheck::Admitted
        } else {
            TagCheck::Rejected
        })
    }

    /// Maven のメタデータには版ごとの日時がない。judge が実際に選ぶ候補だけを解決し、
    /// POM の Last-Modified 日時で age フィルタを再評価する。
    async fn resolve_java_release_dates(
        &self,
        dep: &Dependency,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        judge: &UpdateJudge,
        versions: impl Into<SharedVersions>,
    ) -> Result<SharedVersions, String> {
        let mut versions = versions.into();
        if !adapter.release_dates_deferred() || versions.is_empty() {
            return Ok(versions);
        }
        if dep.version_spec.kind == crate::domain::VersionSpecKind::Exact
            && !versions.iter().any(|candidate| {
                compare_dependency_versions(dep, &candidate.version, dep.version())
                    == std::cmp::Ordering::Equal
            })
        {
            return Err(format!(
                "current version {} is absent from Maven metadata",
                dep.version()
            ));
        }

        // 各周回で新しい候補を1つ解決する。min_age を満たさない候補は
        // 次の周回で除外し、古い候補をフォールバック先として残す。
        let mut confirmed_limited = false;
        for _ in 0..=versions.len() {
            let (selected, checking_limit) = match judge.judge(dep, &versions) {
                UpdateResult::Update { new_version, .. } => (Some(new_version), false),
                UpdateResult::Skip {
                    reason: SkipReason::AlreadyLatest,
                    ..
                } if self.args.verbose
                    && dep.version_spec.kind == crate::domain::VersionSpecKind::Exact =>
                {
                    (
                        versions
                            .iter()
                            .find(|candidate| candidate.version == dep.version())
                            .or_else(|| {
                                versions.iter().find(|candidate| {
                                    compare_dependency_versions(
                                        dep,
                                        &candidate.version,
                                        dep.version(),
                                    ) == std::cmp::Ordering::Equal
                                })
                            })
                            .map(|candidate| candidate.version.clone()),
                        false,
                    )
                }
                UpdateResult::Skip {
                    reason: SkipReason::ChangeLevelLimited(max),
                    ..
                } if !confirmed_limited => {
                    let candidate = judge
                        .candidates_before_age(dep, &versions)
                        .into_iter()
                        .filter(|info| {
                            info.released_at.is_none()
                                && compare_dependency_versions(dep, &info.version, dep.version())
                                    == std::cmp::Ordering::Greater
                                && crate::domain::ChangeLevel::from_versions(
                                    dep.version(),
                                    &info.version,
                                )
                                .is_some_and(|level| level > max)
                        })
                        .max_by(|a, b| compare_dependency_versions(dep, &a.version, &b.version))
                        .map(|info| info.version.clone());
                    (candidate, true)
                }
                _ => (None, false),
            };
            let Some(selected) = selected else {
                return Ok(versions);
            };
            let Some(index) = versions.iter().position(|info| info.version == selected) else {
                return Err(format!(
                    "selected Maven version {selected} is absent from metadata"
                ));
            };
            let info = &versions[index];
            if info.released_at.is_some() || judge.exempts_age(dep, info) {
                return Ok(versions);
            }
            let date = self
                .versions
                .release_date(adapter, &dep.name, &selected)
                .await?
                .ok_or_else(|| format!("release date unavailable for {selected}"))?;
            let info = &mut Arc::make_mut(&mut versions)[index];
            info.released_at = Some(date);
            if checking_limit && judge.admits_age(dep, info) {
                confirmed_limited = true;
            }
        }
        Err("could not resolve Maven release dates".to_string())
    }

    /// 同期は全宣言の更新先が同じ系列に揃うことを確認してから反映する。
    async fn synchronize_tauri_versions(
        &self,
        summary: &mut UpdateSummary,
        checked: &[PreparedManifest<'_>],
        errors: &mut Vec<OrchestratorError>,
        project_dir: &Path,
    ) {
        let npm = collect_tauri_packages(summary, project_dir, Language::Node, |name| {
            TAURI_NPM_PACKAGES.contains(&name)
        });
        let crates = collect_tauri_packages(summary, project_dir, Language::Rust, |name| {
            name == TAURI_CRATE
        });
        // 片側しかなければ、同期のための問い合わせもしない (#175)。
        let (Some(&first_npm), Some(&first_crate)) = (npm.first(), crates.first()) else {
            return;
        };
        let original = |(mi, ri): (usize, usize)| &summary.manifests[mi].results[ri];
        let packages = npm.iter().chain(&crates).copied();
        if packages.clone().map(original).any(tauri_sync_protected) {
            return;
        }

        let effective = |site| {
            let result = original(site);
            effective_version(result, result.dependency().version())
        };
        let crate_version = effective(first_crate);
        if packages
            .clone()
            .all(|site| same_effective_major_minor(Some(effective(site)), Some(crate_version)))
        {
            return;
        }

        // レジストリの一覧と age は同期先の系列を決めるためだけに使う。
        // その系列の版を実際に選べるかは、宣言ごとの judge で改めて確かめる (#283)。
        let Some(npm_versions) = self
            .tauri_versions(&checked[first_npm.0], first_npm.1, errors)
            .await
        else {
            return;
        };
        let Some(crate_versions) = self
            .tauri_versions(&checked[first_crate.0], first_crate.1, errors)
            .await
        else {
            return;
        };
        let sync = TauriVersionSync::new(npm_versions, crate_versions);
        let mut adjustments = Vec::new();
        if let Some((npm_target, crate_target)) = sync.get_latest_common_version() {
            for (mi, ri) in packages.clone() {
                let result = original((mi, ri));
                let manifest = &checked[mi];
                let target = if manifest.info.language == Language::Rust {
                    &crate_target
                } else {
                    &npm_target
                };
                let additional_npm =
                    manifest.info.language == Language::Node && (mi, ri) != first_npm;
                let adjustment = match sync_action(result, target, additional_npm) {
                    SyncAction::Untouched => Some(result.clone()),
                    SyncAction::Stay => Some(held_for_tauri(result)),
                    SyncAction::Pick => self.judge_tauri_series(manifest, ri, target, errors).await,
                };
                let Some(adjustment) = adjustment else {
                    break;
                };
                // 通常の判定では、OSV が不通でも最初の候補を返すことがある。
                // 同期ではほかの宣言も動かすので、未検査の版を組に入れない。
                if self.osv_active()
                    && matches!(
                        adjustment,
                        UpdateResult::Update {
                            osv_checked: false,
                            osv_risk_tradeoff: None,
                            ..
                        }
                    )
                {
                    break;
                }
                adjustments.push(adjustment);
            }
        }

        // 共通系列がない場合も一部の宣言が届かない場合も、更新をまとめて取り消す。
        // もともと Skip だった宣言の理由は残す。
        if adjustments.len() != npm.len() + crates.len() {
            adjustments = packages.clone().map(original).map(held_for_tauri).collect();
        }
        for ((mi, ri), outcome) in packages.zip(adjustments) {
            let manifest = &mut summary.manifests[mi];
            manifest.results[ri] = outcome;
            manifest.modified = manifest.has_judged_updates();
        }
    }

    /// 通常の確認と同じキャッシュから取り出し、マニフェストごとの age を適用する。
    async fn tauri_versions(
        &self,
        manifest: &PreparedManifest<'_>,
        index: usize,
        errors: &mut Vec<OrchestratorError>,
    ) -> Option<Vec<VersionInfo>> {
        let dep = &manifest.dependencies[index].dependency;
        let versions = match self.fetch_versions(&*manifest.adapter, &dep.name).await {
            Ok(versions) => versions,
            Err(message) => {
                errors.push(OrchestratorError::RegistryError {
                    package: dep.name.clone(),
                    message: format!("Failed to fetch for Tauri sync: {message}"),
                });
                return None;
            }
        };
        Some(filter_versions_by_cutoff(
            Arc::unwrap_or_clone(versions),
            manifest.judge.age_cutoff(),
            dep.language,
            &dep.name,
            manifest.judge.age_exemptions(),
        ))
    }

    /// 同期先の系列に絞った候補を通常と同じ条件で判定する。公開日・例外の根拠・
    /// OSV の判定を含め、judge が返した更新だけを書き込みに使う。
    async fn judge_tauri_series(
        &self,
        manifest: &PreparedManifest<'_>,
        index: usize,
        target: &str,
        errors: &mut Vec<OrchestratorError>,
    ) -> Option<UpdateResult> {
        let pending = &manifest.dependencies[index];
        let dep = &pending.dependency;
        let mut versions = self.tauri_versions(manifest, index, errors).await?;
        let preferred = pick_sync_version(&versions, target)?;
        // cli に api と同じパッチがあればそれを上限とし、無ければ系列の最新まで許す。
        versions.retain(|v| {
            !v.is_prerelease()
                && crate::tauri_sync::versions_match(&v.version, target)
                && compare_dependency_versions(dep, &v.version, &preferred).is_le()
        });
        let result = self
            .judge_fetched(
                FetchedVersions {
                    dep: dep.clone(),
                    versions: Arc::new(versions),
                    initial: None,
                    requires_python: None,
                },
                &*manifest.adapter,
                &manifest.judge,
                None,
                pending.osv_baseline.clone(),
            )
            .await;
        errors.extend(result.osv_warnings);
        if let Some(FetchFailure::Message(message)) = result.fetch_error {
            errors.push(OrchestratorError::RegistryError {
                package: result.name,
                message,
            });
        }
        result.outcome.is_update().then_some(result.outcome)
    }
}

/// Cargo workspace 経由の検出では flag が付かないため、対応する Node manifest も照合する。
fn tauri_project_directory<'a>(
    manifest: &'a ManifestInfo,
    inventory: &[ManifestInfo],
) -> Option<&'a Path> {
    if manifest.language != Language::Rust {
        return None;
    }
    let project = manifest.path.parent()?.parent()?;
    (manifest.is_tauri_rust
        || (manifest.path.ends_with("src-tauri/Cargo.toml")
            && inventory.iter().any(|candidate| {
                candidate.language == Language::Node
                    && candidate.path == project.join("package.json")
            })))
    .then_some(project)
}

/// 1 依存で、age の判定のためにタグの公開日を取得する回数の上限。
/// 1 回につき選んだタグの GitHub Release を問い合わせる。
const MAX_TAG_DATE_LOOKUPS: usize = 5;

/// タグの公開日を揃えられなかった理由
enum TagDateError {
    /// 取得の上限に達し、この版とそれより古い候補の公開日を確かめていない
    Unchecked(String),
    /// 取得に失敗した (通信・レート制限・応答の誤り)
    Failed(String),
}

/// 候補 1 件の公開日を確かめた結果
enum TagCheck {
    /// 期間を満たす (または公開者の例外)。judge はこの版を選びうる
    Admitted,
    /// 期間内か、公開日が無い
    Rejected,
    /// 取得の上限に達し、確かめていない
    OutOfLookups,
}

/// 依存の確認の前半でそろえた、公開日を解決した版の一覧と、候補の判定に使う条件
struct FetchedVersions {
    dep: Dependency,
    versions: SharedVersions,
    /// 公開日を補った後に OSV の先読みで選んだ判定。再選択には使わない。
    initial: Option<UpdateResult>,
    /// mise の Python の `requires-python` (ほかの依存は `None`)
    requires_python: Option<pep440_rs::VersionSpecifiers>,
}

/// ツールごとの取得失敗と、マニフェスト全体を外す原因を区別する。
enum FetchFailure {
    Message(String),
    MiseConfigUntrusted,
}

/// バージョンチェック並列処理で 1 件の依存から得られた結果
/// (内部利用のみ)。
struct OnePassResult {
    name: String,
    outcome: UpdateResult,
    /// 版を取得できなかった原因。マニフェストごとに集約するときに報告する。
    fetch_error: Option<FetchFailure>,
    /// OSV チェックで除外・問題が生じた version のメッセージ
    osv_warnings: Vec<OrchestratorError>,
}

impl OnePassResult {
    /// 判定の結果 (版の取得の失敗も OSV の警告も無い)。名前は結果の依存の名前
    fn new(outcome: UpdateResult) -> Self {
        Self {
            name: outcome.package_name().to_string(),
            outcome,
            fetch_error: None,
            osv_warnings: Vec::new(),
        }
    }

    /// 版の取得に失敗した依存。Skip の理由と `fetch_error` に同じ原因を持つ (呼び出し側が
    /// `fetch_error` を RegistryError として記録する)。`SkipReason::FetchFailed` の Skip でも、
    /// git の依存のようにレジストリの取得ではないものは [`Self::new`] で作る
    fn fetch_failed(dependency: Dependency, error: String) -> Self {
        Self {
            name: dependency.name.clone(),
            outcome: UpdateResult::skip_fetch_failed(dependency, error.clone()),
            fetch_error: Some(FetchFailure::Message(error)),
            osv_warnings: Vec::new(),
        }
    }

    /// OSV の判定で積んだ警告を持たせる
    fn with_osv_warnings(mut self, warnings: Vec<OrchestratorError>) -> Self {
        self.osv_warnings = warnings;
        self
    }
}

/// `judge` の判定結果に対し、採用しようとした候補だけ OSV.dev に問い合わせ、
/// 脆弱性が見つかればその候補を除外して再 judge するループ。
///
/// 動作:
/// 1. 全 versions で judge → `UpdateResult::Update { new_version }` を取得
/// 2. その `new_version` を OSV に問い合わせ
///    - Safe → そのまま採用
///    - Vulnerable → versions から該当を除き、警告を残してループ再開
///    - API エラー → 元の候補を採用し、警告を残して終了 (チェック不能は安全側)
/// 3. 候補を OSV で除外した後の `Skip` は、残した基準版と age 待ちの版を診断する。
///    OSV による除外が無ければ、通常の Skip をそのまま返す。
///
/// 通常 1 依存あたり 1〜2 API call で済む。
/// 全 candidate を網羅的にチェックする旧実装と違い、`@angular/*` のように
/// 1000+ バージョンを持つパッケージでも実用的な速度で完了する。
struct OsvJudgeContext<'a> {
    checker: &'a OsvChecker,
    ecosystem: &'a str,
    bar: Option<&'a ProgressBar>,
    warnings: &'a mut Vec<OrchestratorError>,
    baseline: Option<&'a str>,
}

struct OsvFallback {
    outcome: UpdateResult,
    report: crate::osv::RiskTradeoff,
    skipped: Vec<String>,
}

impl OsvFallback {
    fn finish(self, bar: Option<&ProgressBar>, name: &str, live_details: bool) -> UpdateResult {
        let message = format!("  ⚠ {}", self.report.describe(name));
        osv_println(bar, &message, live_details);
        self.outcome
            .with_osv_skipped(self.skipped)
            .with_osv_risk_tradeoff(self.report)
    }
}

/// OSV で退けた候補の記録と、照会を続ける間に保留した交換の候補。
#[derive(Default)]
struct OsvFallbacks {
    /// 退けた版と理由 (新しい順。各要素は `"<version> (<理由>)"`)
    chain: Vec<String>,
    /// 新しい advisory を持ち込まずに、既存の問題を減らす候補
    improvement: Option<OsvFallback>,
    /// 重大度の低い advisory を持ち込む代わりに、より重い問題を解消する候補
    tradeoff: Option<OsvFallback>,
}

impl OsvFallbacks {
    /// 種類ごとに最初に見つかった交換の候補だけを、その時点で退けていた版と一緒に保留する。
    fn hold(&mut self, outcome: UpdateResult, report: crate::osv::RiskTradeoff) {
        let slot = if report.introduced.is_empty() {
            &mut self.improvement
        } else {
            &mut self.tradeoff
        };
        if slot.is_none() {
            *slot = Some(OsvFallback {
                outcome,
                report,
                skipped: self.chain.clone(),
            });
        }
    }

    /// 保留した候補があれば、新しい advisory を持ち込まないものを優先して採用する。
    fn finish_preferred(
        &mut self,
        bar: Option<&ProgressBar>,
        name: &str,
        live_details: bool,
    ) -> Option<UpdateResult> {
        self.improvement
            .take()
            .or_else(|| self.tradeoff.take())
            .map(|preferred| preferred.finish(bar, name, live_details))
    }
}

/// `target` と同じ版を候補から外し、1 件以上外せたかを返す。
///
/// Python の PEP 440 ローカルバージョン (`1.0+cu121` 等) は build metadata を
/// 無視する semver 比較では区別できず、安全な候補まで除外して NoSuitableVersion に
/// 落としてしまう。同じ版かどうかは言語別の `compare_dependency_versions` で判定する。
fn exclude_candidate(dep: &Dependency, allowed: &mut Vec<VersionInfo>, target: &str) -> bool {
    let before = allowed.len();
    allowed.retain(|version| {
        compare_dependency_versions(dep, &version.version, target) != std::cmp::Ordering::Equal
    });
    allowed.len() != before
}

/// OSV の判定で候補を外す理由。外せなかったときのエラーの文言と追加の警告を決める。
#[derive(Debug, Clone, Copy)]
enum OsvExclusion {
    /// 脆弱か、安全と確かめられなかった lock の基準版より古い
    BelowLockedBaseline,
    /// 交換の候補として保留し、既知の脆弱性が無い版を探し続ける
    Tradeoff,
    /// 既知の脆弱性があり、退けた
    Rejected,
}

impl OsvJudgeContext<'_> {
    /// この依存についての OSV の警告を積む。
    fn warn(&mut self, dep: &Dependency, message: String) {
        self.warnings.push(OrchestratorError::OsvWarning {
            package: dep.name.clone(),
            message,
        });
    }

    /// lock の基準版に既知の脆弱性が無いと確かめられるかを返す。
    ///
    /// 結果を `known` に覚え、1 回の判定の中では照会も警告も 1 回にする。
    /// 照会に失敗した場合は警告を積み、安全と確かめられなかったものとして扱う。
    async fn locked_baseline_is_safe(
        &mut self,
        dep: &Dependency,
        baseline: &str,
        known: &mut Option<bool>,
    ) -> bool {
        if let Some(safe) = *known {
            return safe;
        }
        let safe = match self
            .checker
            .check(self.ecosystem, &dep.name, baseline)
            .await
        {
            Ok(OsvCheck::Safe) => true,
            Ok(OsvCheck::Vulnerable(_)) => false,
            Err(error) => {
                self.warn(dep, format!("locked baseline OSV check failed: {error}"));
                false
            }
        };
        *known = Some(safe);
        safe
    }

    /// `target` を候補から外し、外せたら次の候補へ進む (`Continue`)。
    ///
    /// 比較の都合で外せなかった場合は、同じ候補を選び続けないよう判定を終える (`Break`)。
    /// 保留した交換の候補があればそれを採用し、無ければ `cause` ごとのエラーを返す。
    fn exclude_or_finish(
        &mut self,
        dep: &Dependency,
        allowed: &mut Vec<VersionInfo>,
        target: &str,
        cause: OsvExclusion,
        fallbacks: &mut OsvFallbacks,
        live_details: bool,
    ) -> ControlFlow<Result<UpdateResult, String>> {
        if exclude_candidate(dep, allowed, target) {
            return ControlFlow::Continue(());
        }
        let error = match cause {
            OsvExclusion::BelowLockedBaseline => {
                format!("could not exclude candidate {target} below locked baseline")
            }
            OsvExclusion::Tradeoff => {
                format!("could not exclude {target} while looking for an advisory-free candidate")
            }
            OsvExclusion::Rejected => {
                let line = format!(
                    "  ⚠ {}: could not exclude {} from candidates, stopping candidate selection",
                    dep.name, target
                );
                osv_println(self.bar, &line, live_details);
                self.warn(
                    dep,
                    format!("could not exclude {target} from candidates, stopping OSV check"),
                );
                format!("could not exclude OSV-rejected candidate {target}")
            }
        };
        ControlFlow::Break(
            fallbacks
                .finish_preferred(self.bar, &dep.name, live_details)
                .ok_or(error),
        )
    }

    /// OSV で更新先の候補をすべて退けたときの skip を作る。
    ///
    /// 通常の「最新」と区別できるよう、マニフェストの比較基準の版と、age だけで
    /// 除外した新しい版の脆弱性を診断に添える。診断用の照会では age や他の更新条件を
    /// 緩めて採用しない。
    async fn blocked_skip(
        &self,
        judge: &UpdateJudge,
        dep: &Dependency,
        allowed: &[VersionInfo],
        skipped_versions: Vec<String>,
        result: UpdateResult,
    ) -> UpdateResult {
        let mut diagnostic = crate::domain::OsvBlocked {
            skipped_versions,
            ..Default::default()
        };
        if let Some(current) = crate::update::current_version_info(dep, allowed) {
            diagnostic.current_version = Some(current.version.clone());
            match self
                .checker
                .check(self.ecosystem, &dep.name, &current.version)
                .await
            {
                Ok(OsvCheck::Vulnerable(ids)) => {
                    diagnostic.current_vulnerable = true;
                    diagnostic.current_advisories = ids;
                }
                Ok(OsvCheck::Safe) => {}
                Err(error) => diagnostic.current_check_error = Some(error),
            }
        } else {
            diagnostic.current_check_error = Some(
                "manifest baseline could not be matched to a published version; not queried".into(),
            );
        }
        // 通常の更新では選べなかった新しい版だけを、新しい順に最大5件確認する。
        // 大量のリリースを持つ依存でも、診断が更新処理を際限なく延ばさない。
        let waiting = judge.age_waiting_candidates(dep, allowed);
        for (info, eligible_at) in waiting.iter().take(5) {
            if let Some(b) = self.bar {
                b.set_message(format!(
                    "OSV: {} {} (waiting for --age)",
                    dep.name, info.version
                ));
            }
            match self
                .checker
                .check(self.ecosystem, &dep.name, &info.version)
                .await
            {
                Ok(OsvCheck::Safe) => {
                    diagnostic.safe_after_age = Some(crate::domain::AgeWaitingVersion {
                        version: info.version.clone(),
                        eligible_at: *eligible_at,
                    });
                    break;
                }
                Ok(OsvCheck::Vulnerable(_)) => {}
                Err(error) => {
                    diagnostic.waiting_check_error = Some(error);
                    break;
                }
            }
        }
        if diagnostic.safe_after_age.is_none()
            && diagnostic.waiting_check_error.is_none()
            && waiting.len() > 5
        {
            diagnostic.waiting_check_error =
                Some("OSV waiting-version lookup limit reached; older versions not checked".into());
        }
        let released_at = match result {
            UpdateResult::Skip { released_at, .. } => released_at,
            _ => None,
        };
        UpdateResult::skip_with_optional_date(
            dep.clone(),
            SkipReason::KnownVulnerabilities(diagnostic),
            released_at,
        )
    }
}

/// 同順位では元の並びを保つ。整列済みの一覧なら先頭か末尾を使い、順不同なら
/// 先に上位の候補を選んで、その分だけを並べる。
fn osv_fallback_versions<'a>(
    dep: &Dependency,
    versions: impl Iterator<Item = &'a str>,
) -> Vec<String> {
    let limit = crate::osv::MAX_BATCH_QUERIES;
    let mut seen = HashSet::new();
    let mut candidates: Vec<_> = versions.filter(|v| seen.insert(*v)).enumerate().collect();
    let order = |(i, a): &(usize, &str), (j, b): &(usize, &str)| {
        compare_dependency_versions(dep, b, a).then_with(|| i.cmp(j))
    };
    if candidates.is_sorted_by(|a, b| order(a, b).is_gt()) {
        candidates.reverse();
    } else if !candidates.is_sorted_by(|a, b| order(a, b).is_lt()) {
        if candidates.len() > limit {
            candidates.select_nth_unstable_by(limit, order);
            candidates.truncate(limit);
        }
        candidates.sort_unstable_by(order);
    }
    candidates
        .into_iter()
        .take(limit)
        .map(|(_, version)| version.to_owned())
        .collect()
}

async fn judge_with_osv(
    orchestrator: &Orchestrator,
    adapter: &(dyn RegistryAdapter + Send + Sync),
    judge: &UpdateJudge,
    dep: &Dependency,
    versions: impl Into<SharedVersions>,
    mut initial: Option<UpdateResult>,
    context: &mut OsvJudgeContext<'_>,
) -> Result<UpdateResult, String> {
    let bar = context.bar;
    let checker = context.checker;
    let ecosystem = context.ecosystem;
    let live_details = orchestrator.live_osv_details();
    let mut allowed = versions.into();
    let mut locked_baseline_safe: Option<bool> = None;
    let mut fallbacks = OsvFallbacks::default();
    let mut prepared = HashSet::new();
    loop {
        let result = if let Some(result) = initial.take() {
            result
        } else {
            allowed = orchestrator
                .resolve_java_release_dates(dep, adapter, judge, allowed)
                .await?;
            // Go は前半で最初の候補までしか公開日を調べない。
            // その版を除外したら、残った版から更新できる候補を探し直す。
            if dep.language == Language::Go && !fallbacks.chain.is_empty() {
                allowed = match orchestrator
                    .resolve_tag_release_dates(dep, adapter, judge, allowed, false)
                    .await
                {
                    Ok(versions) => versions,
                    Err(TagDateError::Failed(error)) => return Err(error),
                    Err(TagDateError::Unchecked(version)) => {
                        return Ok(UpdateResult::skip(
                            dep.clone(),
                            SkipReason::ReleaseDateUnchecked(version),
                        ));
                    }
                };
            }
            judge.judge(dep, &allowed)
        };

        let UpdateResult::Update {
            new_version: target,
            ..
        } = &result
        else {
            if let Some(outcome) = fallbacks.finish_preferred(bar, &dep.name, live_details) {
                return Ok(outcome);
            }
            if fallbacks.chain.is_empty() {
                return Ok(result);
            }
            // フォールバックを使い切ったことを、通常の「最新」と区別する。
            return Ok(context
                .blocked_skip(judge, dep, &allowed, fallbacks.chain, result)
                .await);
        };
        let target = target.clone();

        // lock より古い版を書いても、解決済みの脆弱な版がそのまま残り得る。
        // lock が安全と確認できる場合は、従来どおり manifest の下限を上げられる。
        if let Some(baseline) = context.baseline
            && compare_dependency_versions(dep, &target, baseline) == std::cmp::Ordering::Less
            && !context
                .locked_baseline_is_safe(dep, baseline, &mut locked_baseline_safe)
                .await
        {
            fallbacks.chain.push(format!(
                "{target} (below vulnerable or unconfirmed locked baseline {baseline})"
            ));
            if let ControlFlow::Break(end) = context.exclude_or_finish(
                dep,
                Arc::make_mut(&mut allowed),
                &target,
                OsvExclusion::BelowLockedBaseline,
                &mut fallbacks,
                live_details,
            ) {
                return end;
            }
            continue;
        }

        if let Some(b) = bar {
            b.set_message(format!("OSV: {} {}", dep.name, target));
        }

        if !fallbacks.chain.is_empty() && !prepared.contains(&target) {
            // 通常の判定が選べる版だけを問い合わせ、到着順で優先順位が変わらないようにする。
            let versions = osv_fallback_versions(
                dep,
                allowed
                    .iter()
                    .filter(|v| judge.judge(dep, std::slice::from_ref(*v)).is_update())
                    .map(|v| v.version.as_str()),
            );
            checker
                .prepare_fallbacks(ecosystem, &dep.name, &versions)
                .await;
            prepared.extend(versions);
            prepared.insert(target.clone());
        }
        let baseline: Vec<String> = context.baseline.into_iter().map(str::to_string).collect();
        match checker
            .assess_versions(
                ecosystem,
                &dep.name,
                &baseline,
                std::slice::from_ref(&target),
                orchestrator.osv_risk_tradeoff_enabled(),
            )
            .await
        {
            Ok(crate::osv::Assessment::Safe) => {
                if !fallbacks.chain.is_empty() {
                    let line = format!(
                        "  ↓ {}: skipped {} due to OSV → using {}",
                        dep.name,
                        fallbacks.chain.join(", "),
                        target
                    );
                    osv_println(bar, &line, live_details);
                    return Ok(result
                        .with_osv_skipped(fallbacks.chain)
                        .with_osv_checked(true));
                }
                // チェック完了・脆弱性なし
                return Ok(result.with_osv_checked(true));
            }
            Ok(crate::osv::Assessment::Tradeoff(report)) => {
                // 保留してから退けた版に数える。逆にすると、採用する版自身が退けた版の記録に入る。
                fallbacks.hold(result, report);
                fallbacks.chain.push(format!(
                    "{target} (known vulnerabilities; trade-off candidate)"
                ));
                if let ControlFlow::Break(end) = context.exclude_or_finish(
                    dep,
                    Arc::make_mut(&mut allowed),
                    &target,
                    OsvExclusion::Tradeoff,
                    &mut fallbacks,
                    live_details,
                ) {
                    return end;
                }
            }
            Ok(crate::osv::Assessment::Rejected {
                advisories,
                baseline_error,
                ..
            }) => {
                if let Some(error) = baseline_error {
                    context.warn(
                        dep,
                        format!(
                            "baseline OSV check failed; risk-reduction exception disabled: {error}"
                        ),
                    );
                }
                let ids: Vec<_> = advisories
                    .into_iter()
                    .map(|advisory| advisory.id)
                    .filter(|id| !id.is_empty())
                    .collect();
                let detail = if ids.is_empty() {
                    "no advisory IDs".to_string()
                } else {
                    ids.join(", ")
                };
                let line = format!("  ⚠ OSV: {} {} vulnerable ({})", dep.name, target, detail);
                osv_println(bar, &line, live_details);

                fallbacks.chain.push(format!("{} ({})", target, detail));
                context
                    .warnings
                    .push(OrchestratorError::OsvCandidateExcluded {
                        package: dep.name.clone(),
                        version: target.clone(),
                        advisories: ids,
                    });
                if let ControlFlow::Break(end) = context.exclude_or_finish(
                    dep,
                    Arc::make_mut(&mut allowed),
                    &target,
                    OsvExclusion::Rejected,
                    &mut fallbacks,
                    live_details,
                ) {
                    return end;
                }
                // 次の候補で判定し直す
            }
            Err(e) => {
                let line = format!("  ⚠ OSV check failed for {} {}: {}", dep.name, target, e);
                osv_println(bar, &line, live_details);
                context.warn(dep, format!("OSV check failed for {target}: {e}"));
                if let Some(outcome) = fallbacks.finish_preferred(bar, &dep.name, live_details) {
                    return Ok(outcome);
                }
                if fallbacks.chain.is_empty() {
                    return Ok(result);
                }
                // 除外した版より古い未検査の版へは進めない。照会失敗は警告に残す。
                return Ok(context
                    .blocked_skip(judge, dep, &allowed, fallbacks.chain, result)
                    .await);
            }
        }
    }
}

#[cfg(test)]
#[path = "orchestrator/osv_tests.rs"]
mod osv_tests;

/// 進捗バーを一時的に隠して診断を出す。非 TTY でも診断を保持する。
fn osv_println(bar: Option<&ProgressBar>, line: &str, enabled: bool) {
    if !enabled {
        return;
    }
    match bar {
        Some(b) => b.suspend(|| eprintln!("{line}")),
        None => eprintln!("{}", line),
    }
}

/// オーケストレータの設定
#[derive(Debug, Clone)]
pub struct OrchestratorConfig {
    /// 汎用レジストリの最大同時リクエスト数
    pub general_concurrency: usize,
    /// crates.io の最大同時リクエスト数
    pub crates_io_concurrency: usize,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            general_concurrency: DEFAULT_CONCURRENCY,
            crates_io_concurrency: CRATES_IO_CONCURRENCY,
        }
    }
}

/// Cargo.toml に対応する Cargo.lock を読み込み、git 依存の `current_commit` をセットする。
///
/// workspace メンバーの lock はワークスペースルートにのみ存在するため、
/// マニフェストのディレクトリから `boundary` まで上方向に探す。
fn enrich_with_cargo_lock(
    cargo_toml_path: &Path,
    boundary: &Path,
    dependencies: &mut [Dependency],
) {
    let Some(dir) = cargo_toml_path.parent() else {
        return;
    };
    let Some(lock_path) = find_cargo_lock_upward(dir, boundary) else {
        return;
    };
    let git_entries = read_git_entries(&lock_path);
    if git_entries.is_empty() {
        return;
    }
    for dep in dependencies.iter_mut() {
        if let Some(git) = dep.git_source.as_mut()
            && let Some(entries) = git_entries.get(&dep.name)
        {
            // 同じ crate、同じ URL でも branch / tag / rev ごとに別の SHA がありうる。
            let mut matching = entries
                .iter()
                .filter(|e| git_urls_match(&e.url, &git.url) && e.reference == git.reference);
            if let Some(entry) = matching.next()
                && matching.next().is_none()
            {
                git.current_commit = Some(entry.commit.clone());
            }
        }
    }
}

use crate::domain::git_urls_match;

/// Tauri バージョン同期が judge の結果を上書きしてはならないかどうか。
///
/// ユーザの明示的なフィルタ (--exclude / --only / 言語フィルタ / pinned /
/// --max-change) や判定不能 (fetch・parse 失敗) によるスキップを同期が
/// 上書きすると、指定を破ってマニフェストへ書き込んでしまう。
///
/// OSV フォールバックで脆弱な候補を退けた結果も保護する。同期先の選定は
/// レジストリの生のバージョン一覧から最新を選ぶため、保護しないと judge が
/// 除外したはずの脆弱版を選び直して書き戻し、OSV チェックを無効化したのと
/// 同じ結果になる。
fn tauri_sync_protected(result: &UpdateResult) -> bool {
    if result.dependency().is_git() {
        return true;
    }
    match result {
        UpdateResult::Update {
            osv_skipped,
            osv_risk_tradeoff,
            ..
        } => !osv_skipped.is_empty() || osv_risk_tradeoff.is_some(),
        UpdateResult::Skip { reason, .. } => !matches!(
            reason,
            SkipReason::AlreadyLatest | SkipReason::NoSuitableVersion
        ),
    }
}

/// 保留中の更新を織り込んだ実効バージョンを返す。
/// Update なら更新後のバージョン、それ以外 (AlreadyLatest 等の Skip) は現在版。
fn effective_version<'a>(result: &'a UpdateResult, current: &'a str) -> &'a str {
    match result {
        UpdateResult::Update { new_version, .. } => new_version.as_str(),
        _ => current,
    }
}

/// npm 側と crate 側の実効バージョンが同じメジャー.マイナーに揃っているか判定する。
/// どちらかが欠けている・メジャー.マイナーを抽出できない場合は false
/// (= 同期処理を継続する)。
fn same_effective_major_minor(npm_version: Option<&str>, crate_version: Option<&str>) -> bool {
    use crate::tauri_sync::extract_major_minor;

    if let (Some(npm_v), Some(crate_v)) = (npm_version, crate_version)
        && let (Some(npm_mm), Some(crate_mm)) =
            (extract_major_minor(npm_v), extract_major_minor(crate_v))
    {
        npm_mm == crate_mm
    } else {
        false
    }
}

/// summary と判定に使ったマニフェストで共通の (マニフェスト番号, 宣言番号) を集める。
fn collect_tauri_packages(
    summary: &UpdateSummary,
    project_dir: &Path,
    language: Language,
    is_match: impl Fn(&str) -> bool,
) -> Vec<(usize, usize)> {
    summary
        .manifests
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.language == language
                && match language {
                    Language::Node => m.path == project_dir.join("package.json"),
                    Language::Rust => m.path == project_dir.join("src-tauri/Cargo.toml"),
                    _ => false,
                }
        })
        .flat_map(|(mi, m)| {
            m.results
                .iter()
                .enumerate()
                .filter(|(_, r)| is_match(r.package_name()))
                .map(move |(ri, _)| (mi, ri))
        })
        .collect()
}

/// 同期先に揃えられないときは、更新を取り消し、元のスキップ理由は残す (#154)。
fn held_for_tauri(original: &UpdateResult) -> UpdateResult {
    if original.is_skip() {
        return original.clone();
    }
    let dep = original.dependency();
    let series = crate::tauri_sync::extract_major_minor(dep.version()).map_or_else(
        || dep.version().to_owned(),
        |(major, minor)| format!("{major}.{minor}"),
    );
    UpdateResult::skip(dep.clone(), SkipReason::TauriSync(series))
}

/// 同期先の系列に合わせるために必要な操作。
#[derive(Debug, PartialEq, Eq)]
enum SyncAction {
    /// すでに揃っている。通常の判定をそのまま使う。
    Untouched,
    /// 同期先が現在版と同じか、追加の npm パッケージが同じ系列にいる (#154)。
    Stay,
    /// 同期先の系列で判定し直す。
    Pick,
}

fn sync_action(original: &UpdateResult, target: &str, additional_npm: bool) -> SyncAction {
    use crate::tauri_sync::versions_match;
    let current = original.dependency().version();
    if versions_match(effective_version(original, current), target) {
        SyncAction::Untouched
    } else if current == target || (additional_npm && versions_match(current, target)) {
        SyncAction::Stay
    } else {
        SyncAction::Pick
    }
}

/// cutoff (現在時刻 - age) より新しいバージョンを候補から除外する
fn filter_versions_by_cutoff(
    versions: Vec<VersionInfo>,
    cutoff: Option<chrono::DateTime<chrono::Utc>>,
    language: Language,
    package: &str,
    exemptions: &crate::update::AgeExemptions,
) -> Vec<VersionInfo> {
    match cutoff {
        Some(c) => versions
            .into_iter()
            .filter(|v| exemptions.admits(language, package, v, c))
            .collect(),
        None => versions,
    }
}

/// 同期先バージョンをパッケージ自身のバージョン一覧から選ぶ。
///
/// target がそのまま存在すればそれを、無ければ同じ major.minor 系列の
/// 最新安定版を選ぶ (`@tauri-apps/api` と `@tauri-apps/cli` でパッチ
/// バージョン集合が異なるケースに対応)。
fn pick_sync_version(versions: &[VersionInfo], target: &str) -> Option<String> {
    use crate::tauri_sync::extract_major_minor;

    if versions.iter().any(|v| v.version == target) {
        return Some(target.to_string());
    }
    let target_mm = extract_major_minor(target)?;
    versions
        .iter()
        .filter(|v| !crate::update::is_prerelease_version(&v.version))
        .filter(|v| extract_major_minor(&v.version).is_some_and(|mm| mm == target_mm))
        .max_by(|a, b| compare_versions(&a.version, &b.version))
        .map(|v| v.version.clone())
}

/// リモート commit と現在 commit を比較し、差分があれば更新結果を作る
fn compare_and_update_commit(
    dep: &Dependency,
    latest_commit: &str,
    current_commit: Option<&str>,
) -> UpdateResult {
    match current_commit {
        Some(current) if current == latest_commit => UpdateResult::skip_already_latest(dep.clone()),
        _ => UpdateResult::update(dep.clone(), latest_commit.to_string()),
    }
}

/// タグが semver 形状 (`v1.2.3` / `1.2` / `1.2.3-rc.1+build`) かどうか。
///
/// 日付タグ (`2024.06.01` は形状上区別できないが `20240601-hotfix` 等) や
/// CI 用タグを「最新 semver タグ」候補から除外するための形状チェック。
/// 数値コアは 2〜3 セグメントのみ許容する (1 セグメントは日付 `20240601` と
/// 区別できないため除外)。
fn looks_like_semver_tag(tag: &str) -> bool {
    let body = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    let core_end = body.find(['-', '+']).unwrap_or(body.len());
    let core = &body[..core_end];
    let segments: Vec<&str> = core.split('.').collect();
    if !(2..=3).contains(&segments.len()) {
        return false;
    }
    segments
        .iter()
        .all(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
}

/// 指定されたタグ群から semver 互換タグを新しい順に返す。
/// プレリリースと semver 形状でないタグ (日付タグ等) は除外する。
fn stable_tags(mut tags: Vec<String>) -> Vec<String> {
    tags.retain(|t| looks_like_semver_tag(t) && !crate::update::is_prerelease_version(t));
    // 同順位なら all_tag_names の辞書順を保つ。
    tags.sort_by(|a, b| compare_versions(b, a));
    tags
}

#[cfg(test)]
mod git_helper_tests {
    use super::*;
    use crate::domain::{GitReference, GitSource, VersionSpec, VersionSpecKind};

    fn git_dep(name: &str, reference: GitReference) -> Dependency {
        let spec = VersionSpec::new(VersionSpecKind::Exact, "main", "main");
        let dep = Dependency::new(name, spec, false, Language::Rust);
        dep.with_git_source(GitSource::new("https://example.com/r.git", reference))
    }

    #[test]
    fn test_latest_semver_tag_basic() {
        let tags = vec![
            "v0.1.0".to_string(),
            "v1.2.3".to_string(),
            "v1.2.4".to_string(),
        ];
        assert_eq!(
            stable_tags(tags).into_iter().next(),
            Some("v1.2.4".to_string())
        );
    }

    #[test]
    fn test_latest_semver_tag_filters_prereleases() {
        let tags = vec![
            "v1.0.0".to_string(),
            "v1.1.0-beta.1".to_string(),
            "v1.0.5".to_string(),
        ];
        // プレリリースは除外、v1.0.5 が最新
        assert_eq!(
            stable_tags(tags).into_iter().next(),
            Some("v1.0.5".to_string())
        );
    }

    #[test]
    fn test_latest_semver_tag_empty() {
        assert!(stable_tags(Vec::new()).is_empty());
    }

    #[test]
    fn test_latest_semver_tag_all_prereleases() {
        let tags = vec!["v1.0.0-alpha".to_string(), "v1.0.0-beta".to_string()];
        assert_eq!(stable_tags(tags).into_iter().next(), None);
    }

    #[test]
    fn test_latest_semver_tag_ignores_date_and_ci_tags() {
        // 日付タグや CI 用タグが semver タグより「大きい」数値でも選ばれない
        let tags = vec![
            "v1.2.3".to_string(),
            "20240601-hotfix".to_string(),
            "20250101".to_string(),
            "release-2025".to_string(),
            "nightly".to_string(),
        ];
        assert_eq!(
            stable_tags(tags).into_iter().next(),
            Some("v1.2.3".to_string())
        );
    }

    #[test]
    fn test_looks_like_semver_tag() {
        assert!(looks_like_semver_tag("v1.2.3"));
        assert!(looks_like_semver_tag("1.2"));
        assert!(looks_like_semver_tag("V2.0.0"));
        assert!(looks_like_semver_tag("1.2.3-rc.1+build"));
        assert!(!looks_like_semver_tag("20240601"));
        assert!(!looks_like_semver_tag("20240601-hotfix"));
        assert!(!looks_like_semver_tag("1.2.3.4"));
        assert!(!looks_like_semver_tag("nightly"));
        assert!(!looks_like_semver_tag("v1"));
    }

    #[test]
    fn test_git_urls_match_ignores_git_suffix_and_slash() {
        assert!(git_urls_match(
            "https://github.com/a/b.git",
            "https://github.com/a/b"
        ));
        assert!(git_urls_match(
            "https://github.com/a/b/",
            "https://github.com/a/b"
        ));
        assert!(!git_urls_match(
            "https://github.com/a/b",
            "https://github.com/a/c"
        ));
    }

    #[test]
    fn test_tauri_sync_protected_reasons() {
        assert!(tauri_sync_protected(&UpdateResult::skip_already_latest(
            git_dep("tauri", GitReference::DefaultBranch)
        )));
        let dep = npm_dep("@tauri-apps/api", "1.0.0");

        // 明示的フィルタ・判定不能系は保護される
        for reason in [
            SkipReason::Excluded,
            SkipReason::NotInOnlyList,
            SkipReason::LanguageFiltered,
            SkipReason::Pinned,
            SkipReason::ChangeLevelLimited(crate::domain::ChangeLevel::Patch),
            SkipReason::FetchFailed("boom".to_string()),
            SkipReason::ParseError("bad".to_string()),
            SkipReason::CurrentVersionTooRecent,
        ] {
            assert!(
                tauri_sync_protected(&UpdateResult::skip(dep.clone(), reason.clone())),
                "{:?} は同期で上書きしないべき",
                reason
            );
        }

        // 同期による上書きを許すケース
        assert!(!tauri_sync_protected(&UpdateResult::skip(
            dep.clone(),
            SkipReason::AlreadyLatest
        )));
        assert!(!tauri_sync_protected(&UpdateResult::skip(
            dep.clone(),
            SkipReason::NoSuitableVersion
        )));
        assert!(!tauri_sync_protected(&UpdateResult::update(dep, "2.0.0")));
    }

    #[test]
    fn test_effective_version_pending_update_takes_precedence() {
        let dep = git_dep("tauri", GitReference::DefaultBranch);

        // Update は更新後バージョンを実効値とする
        assert_eq!(
            effective_version(&UpdateResult::update(dep.clone(), "2.1.0"), "2.0.0"),
            "2.1.0"
        );
        // Skip (AlreadyLatest 等) は現在版を実効値とする
        assert_eq!(
            effective_version(
                &UpdateResult::skip(dep.clone(), SkipReason::AlreadyLatest),
                "2.0.0"
            ),
            "2.0.0"
        );
        assert_eq!(
            effective_version(&UpdateResult::skip(dep, SkipReason::Pinned), "1.5.3"),
            "1.5.3"
        );
    }

    #[test]
    fn test_same_effective_major_minor_alignment() {
        // 同じ major.minor なら整合 (パッチ差は同期不要)
        assert!(same_effective_major_minor(Some("2.0.0"), Some("2.0.5")));
        // minor 違いは不整合
        assert!(!same_effective_major_minor(Some("2.0.0"), Some("2.1.0")));
        // major 違いは不整合
        assert!(!same_effective_major_minor(Some("1.9.0"), Some("2.9.0")));
        // 片側欠落・両側欠落は「整合とは判定しない」(同期継続側に倒す)
        assert!(!same_effective_major_minor(Some("2.0.0"), None));
        assert!(!same_effective_major_minor(None, Some("2.0.0")));
        assert!(!same_effective_major_minor(None, None));
        // メジャー.マイナーを抽出できない文字列も整合扱いしない
        assert!(!same_effective_major_minor(Some("latest"), Some("2.0.0")));
    }

    #[test]
    fn test_pick_sync_version_prefers_exact_then_same_minor() {
        use crate::update::VersionInfo;
        use chrono::Utc;

        let versions = vec![
            VersionInfo::new("2.9.0", Utc::now()),
            VersionInfo::new("2.9.6", Utc::now()),
            VersionInfo::new("2.10.0-beta.1", Utc::now()),
        ];

        // 完全一致があればそれを使う
        assert_eq!(
            pick_sync_version(&versions, "2.9.0"),
            Some("2.9.0".to_string())
        );
        // 無ければ同じ major.minor の最新安定版 (プレリリース除外)
        assert_eq!(
            pick_sync_version(&versions, "2.9.3"),
            Some("2.9.6".to_string())
        );
        // 系列ごと存在しなければ None (同期を見送る)
        assert_eq!(pick_sync_version(&versions, "3.0.0"), None);
    }

    fn npm_dep(name: &str, version: &str) -> Dependency {
        Dependency::new(
            name,
            VersionSpec::new(
                crate::domain::VersionSpecKind::Caret,
                format!("^{version}"),
                version,
            )
            .with_prefix("^"),
            false,
            Language::Node,
        )
    }

    /// Issue #154: 同期先が今の版と同じなら、judge が出した新しい major.minor への更新を取り消し、
    /// 据え置いた系列をスキップの理由に残す。元がスキップなら何もしない。
    #[test]
    fn tauri_sync_holds_updates_but_preserves_skips() {
        let api = npm_dep("@tauri-apps/api", "2.11.1");
        let original = UpdateResult::update(api.clone(), "2.12.0");
        assert_eq!(
            held_for_tauri(&original),
            UpdateResult::skip(api.clone(), SkipReason::TauriSync("2.11".into()))
        );
        let skipped = UpdateResult::skip_already_latest(api);
        assert_eq!(held_for_tauri(&skipped), skipped);
    }

    /// Issue #154: 先頭以外の npm パッケージは、もう同期先の major.minor にいれば触らず、
    /// judge の更新だけが系列を外れていれば今の版に留める。今の版より下げない。
    #[test]
    fn other_tauri_packages_are_never_moved_below_their_series() {
        let cli = npm_dep("@tauri-apps/cli", "2.11.5");
        let latest = UpdateResult::skip_already_latest(cli.clone());
        assert_eq!(sync_action(&latest, "2.11.1", true), SyncAction::Untouched);
        let ahead = UpdateResult::update(cli.clone(), "2.12.0");
        assert_eq!(sync_action(&ahead, "2.11.1", true), SyncAction::Stay);
        let older = npm_dep("@tauri-apps/cli", "2.10.3");
        assert_eq!(
            sync_action(&UpdateResult::skip_already_latest(older), "2.11.1", true),
            SyncAction::Pick
        );
    }

    #[test]
    fn test_compare_and_update_commit_new() {
        let dep = git_dep("foo", GitReference::Branch("main".to_string()));
        let result = compare_and_update_commit(&dep, "new_sha_0000000000000000", Some("old_sha"));
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "new_sha_0000000000000000");
        }
    }

    #[test]
    fn test_compare_and_update_commit_same() {
        let dep = git_dep("foo", GitReference::Branch("main".to_string()));
        let result = compare_and_update_commit(&dep, "abc", Some("abc"));
        assert!(result.is_skip());
    }

    #[test]
    fn test_compare_and_update_commit_no_current() {
        let dep = git_dep("foo", GitReference::DefaultBranch);
        // 現在 commit 不明でも更新として扱う (lock 未生成時に lock 生成を誘発)
        let result = compare_and_update_commit(&dep, "newsha", None);
        assert!(result.is_update());
    }
}

#[cfg(test)]
mod tests {
    // #263: 同じ名前でもグループごとに別の下限を使う。両系列の候補を固定する。
    async fn run_python_group(dir: &Path, group: &str, dry_run: bool) -> OrchestratorResult {
        let mut flags = vec![
            "--python-group",
            group,
            "--only",
            "httpx",
            "--max-change",
            "patch",
            "--no-age",
            "--no-osv",
            "--quiet",
        ];
        if dry_run {
            flags.push("--dry-run");
        }
        let orchestrator = Orchestrator::new(make_args_with_path(dir, &flags)).unwrap();
        let released_at = chrono::Utc::now() - chrono::Duration::days(90);
        orchestrator.versions.cache.lock().await.insert(
            (Language::Python, "httpx".into()),
            ["0.27.0", "0.27.2", "0.28.0", "0.28.1"]
                .map(|version| VersionInfo::new(version, released_at))
                .into(),
        );
        orchestrator.run().await
    }

    #[tokio::test]
    async fn python_group_limits_preview_write_and_rerun_to_the_same_declarations() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("pyproject.toml");
        let original = "[project.optional-dependencies]\nclient = ['httpx>=0.27.0']\n\
                        [dependency-groups]\ndev = ['httpx>=0.28.0']\n";
        for (group, from, to, is_dev) in [
            ("dependency-groups.dev", "0.28.0", "0.28.1", true),
            (
                "project.optional-dependencies.client",
                "0.27.0",
                "0.27.2",
                false,
            ),
        ] {
            fs::write(&path, original).unwrap();
            for dry_run in [true, false] {
                let result = run_python_group(dir.path(), group, dry_run).await;
                assert!(result.errors.is_empty(), "{:?}", result.errors);
                assert_eq!(result.summary.total_updates(), 1);
                assert!(matches!(
                    result.summary.manifests[0].results.as_slice(),
                    [UpdateResult::Update { dependency, new_version, .. }]
                        if dependency.version() == from && dependency.is_dev == is_dev && new_version == to
                ));
                assert_eq!(result.write_results[0].updates_applied, 1);
                assert_eq!(result.write_results[0].file_modified, !dry_run);
                let expected = if dry_run {
                    original.to_owned()
                } else {
                    original.replace(from, to)
                };
                assert_eq!(fs::read_to_string(&path).unwrap(), expected);
            }
            let rerun = run_python_group(dir.path(), group, false).await;
            assert!(rerun.errors.is_empty(), "{:?}", rerun.errors);
            assert_eq!(rerun.summary.total_updates(), 0);
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                original.replace(from, to)
            );
        }
    }

    #[tokio::test]
    async fn python_group_still_refuses_conflicting_declarations_within_the_group() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("pyproject.toml");
        let original = "[dependency-groups]\ndev = ['httpx>=0.28.0', 'HTTPX==0.27.0']\n";
        fs::write(&path, original).unwrap();
        for dry_run in [true, false] {
            let result = run_python_group(dir.path(), "dependency-groups.dev", dry_run).await;
            assert_eq!(result.summary.total_updates(), 0);
            assert_eq!(result.summary.total_failed(), 1);
            assert!(result.write_results[0].errors[0].contains("ambiguous dependency"));
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
        }
    }

    #[tokio::test]
    async fn monorepo_candidate_selection_respects_local_age() {
        let root = TempDir::new().unwrap();
        let app = root.path().join("app");
        fs::create_dir_all(&app).unwrap();
        for dir in [root.path(), app.as_path()] {
            fs::write(
                dir.join("package.json"),
                r#"{"dependencies":{"library":"^1.0.0"}}"#,
            )
            .unwrap();
        }
        fs::write(app.join(".npmrc"), "minimum-release-age=30d\n").unwrap();
        let orchestrator = Orchestrator::new(make_args_with_path(
            root.path(),
            &["--no-age", "--no-osv", "--dry-run", "--quiet"],
        ))
        .unwrap();
        let now = chrono::Utc::now();
        orchestrator.versions.cache.lock().await.insert(
            (Language::Node, "library".into()),
            vec![
                VersionInfo::new("1.0.0", now - chrono::Duration::days(60)),
                VersionInfo::new("2.0.0", now - chrono::Duration::days(3)),
            ],
        );
        let result = orchestrator
            .run_directories(&[root.path().into(), app.clone()])
            .await;
        assert!(result.errors.is_empty());
        let root_result = result
            .summary
            .manifests
            .iter()
            .find(|manifest| manifest.path == root.path().join("package.json"))
            .unwrap();
        let app_result = result
            .summary
            .manifests
            .iter()
            .find(|manifest| manifest.path == app.join("package.json"))
            .unwrap();
        assert_eq!(root_result.updates().count(), 1);
        assert_eq!(app_result.updates().count(), 0);
    }

    /// 依存を `(名前, 公開レジストリの版で判定しない理由)` で並べる (更新は理由なし)。
    fn source_outcomes(manifest: &ManifestUpdateResult) -> Vec<(String, Option<SkipReason>)> {
        manifest
            .results
            .iter()
            .map(|result| match result {
                UpdateResult::Update { dependency, .. } => (dependency.name.clone(), None),
                UpdateResult::Skip {
                    dependency, reason, ..
                } => (dependency.name.clone(), Some(reason.clone())),
            })
            .collect()
    }

    /// Issue #91: 私設のレジストリを指す設定がある依存は、公開レジストリに同じ名前の新しい版が
    /// あっても更新しない。npm alias は参照先の名前の scope で判定し、workspace のルートの
    /// `.npmrc` もメンバーに効く。
    #[tokio::test]
    async fn npm_dependencies_from_a_private_registry_are_not_updated() {
        let root = TempDir::new().unwrap();
        let app = root.path().join("packages/app");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("package.json"),
            r#"{"dependencies":{"@example/ui":"^1.0.0","alias":"npm:@example/core@^1.0.0","library":"^1.0.0"}}"#,
        )
        .unwrap();
        fs::write(
            root.path().join(".npmrc"),
            "@example:registry=https://npm.example.com/\n",
        )
        .unwrap();
        let orchestrator = Orchestrator::new(make_args_with_path(
            root.path(),
            &["--no-age", "--no-osv", "--dry-run", "--quiet"],
        ))
        .unwrap();
        let now = chrono::Utc::now();
        {
            // 公開 npm に同じ名前の新しい版がある (dependency confusion の形)
            let mut cache = orchestrator.versions.cache.lock().await;
            for name in ["@example/ui", "@example/core", "library"] {
                cache.insert(
                    (Language::Node, name.into()),
                    vec![
                        VersionInfo::new("1.0.0", now - chrono::Duration::days(60)),
                        VersionInfo::new("9.0.0", now - chrono::Duration::days(30)),
                    ],
                );
            }
        }
        let result = orchestrator
            .run_directories(std::slice::from_ref(&app))
            .await;
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let private = Some(SkipReason::NonPublicSource(
            ".npmrc: @example:registry".into(),
        ));
        let mut outcomes = source_outcomes(&result.summary.manifests[0]);
        outcomes.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            outcomes,
            [
                ("@example/core".to_string(), private.clone()),
                ("@example/ui".to_string(), private),
                ("library".to_string(), None),
            ]
        );
    }

    /// Issue #91: Packagist 以外のリポジトリが供給する依存は、Packagist の版で更新しない。
    #[tokio::test]
    async fn composer_dependencies_from_another_repository_are_not_updated() {
        let root = TempDir::new().unwrap();
        fs::write(
            root.path().join("composer.json"),
            r#"{"repositories":[{"type":"vcs","url":"https://git.example.com/acme/ui.git","only":["acme/*"]}],"require":{"acme/ui":"^1.0","monolog/monolog":"^1.0"}}"#,
        )
        .unwrap();
        let orchestrator = Orchestrator::new(make_args_with_path(
            root.path(),
            &["--no-age", "--no-osv", "--dry-run", "--quiet"],
        ))
        .unwrap();
        let now = chrono::Utc::now();
        {
            let mut cache = orchestrator.versions.cache.lock().await;
            for name in ["acme/ui", "monolog/monolog"] {
                cache.insert(
                    (Language::Php, name.into()),
                    vec![
                        VersionInfo::new("1.0.0", now - chrono::Duration::days(60)),
                        VersionInfo::new("9.0.0", now - chrono::Duration::days(30)),
                    ],
                );
            }
        }
        let result = orchestrator.run().await;
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let mut outcomes = source_outcomes(&result.summary.manifests[0]);
        outcomes.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            outcomes,
            [
                (
                    "acme/ui".to_string(),
                    Some(SkipReason::NonPublicSource(
                        "composer.json: repositories[0] (vcs)".into()
                    ))
                ),
                ("monolog/monolog".to_string(), None),
            ]
        );
    }

    #[tokio::test]
    async fn write_failures_are_recorded_in_summary() {
        // 回帰 (#21): 書き込めなかった更新 (ここでは曖昧として拒否した更新) は summary に
        // 記録し、更新の件数に入れない。dry-run でも書き込める見込みかどうかで数える
        let root = TempDir::new().unwrap();
        fs::write(
            root.path().join("package.json"),
            r#"{"dependencies":{"shared":"^1.0.0","library":"^1.0.0"},"devDependencies":{"shared":"~1.0.0"}}"#,
        )
        .unwrap();
        let orchestrator = Orchestrator::new(make_args_with_path(
            root.path(),
            &["--no-age", "--no-osv", "--dry-run", "--quiet"],
        ))
        .unwrap();
        let now = chrono::Utc::now();
        {
            let mut cache = orchestrator.versions.cache.lock().await;
            for name in ["shared", "library"] {
                cache.insert(
                    (Language::Node, name.into()),
                    vec![
                        VersionInfo::new("1.0.0", now - chrono::Duration::days(60)),
                        VersionInfo::new("1.5.0", now - chrono::Duration::days(30)),
                    ],
                );
            }
        }

        let result = orchestrator.run().await;

        let manifest = &result.summary.manifests[0];
        assert_eq!(manifest.judged_updates().count(), 3);
        let updated: Vec<_> = manifest.updates().map(|u| u.package_name()).collect();
        assert_eq!(updated, vec!["library"]);
        let failed: Vec<_> = manifest
            .failed_updates()
            .map(|u| (u.package_name(), u.dependency().is_dev))
            .collect();
        assert_eq!(failed, vec![("shared", false), ("shared", true)]);
        assert!(manifest.failed_updates().all(|u| {
            u.write_error()
                .unwrap()
                .contains("ambiguous dependency 'shared'")
        }));
        assert_eq!(result.summary.total_updates(), 1);
        assert_eq!(result.summary.total_failed(), 2);
        // エラーの行は依存ごとに 1 行
        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        assert_eq!(result.write_results[0].updates_failed(), 2);
    }

    /// 回帰テスト (#175): 同期する相手 (Tauri の npm パッケージか tauri crate) が無ければ、
    /// 同期のためにレジストリへ問い合わせない (問い合わせに失敗してエラーにしない)
    #[tokio::test]
    async fn tauri_sync_does_not_fetch_when_one_side_is_missing() {
        for rust_only in [true, false] {
            let root = TempDir::new().unwrap();
            fs::create_dir_all(root.path().join("src-tauri")).unwrap();
            let dependencies = if rust_only {
                "[dependencies]\ntauri = '2.0.0'\n"
            } else {
                "[dependencies]\n"
            };
            fs::write(
                root.path().join("src-tauri/Cargo.toml"),
                format!("[package]\nname = 'app'\nversion = '0.1.0'\n{dependencies}"),
            )
            .unwrap();
            if !rust_only {
                fs::write(
                    root.path().join("package.json"),
                    r#"{"dependencies":{"@tauri-apps/api":"^2.0.0"}}"#,
                )
                .unwrap();
            }
            let orchestrator = Orchestrator::new(make_args_with_path(
                root.path(),
                &["--no-age", "--no-osv", "--dry-run", "--quiet"],
            ))
            .unwrap();
            let now = chrono::Utc::now();
            let versions = vec![
                VersionInfo::new("2.0.0", now - chrono::Duration::days(60)),
                VersionInfo::new("2.1.0", now - chrono::Duration::days(30)),
            ];
            let (present, missing) = if rust_only {
                (
                    (Language::Rust, TAURI_CRATE.to_string()),
                    (Language::Node, TAURI_NPM_PACKAGES[0].to_string()),
                )
            } else {
                (
                    (Language::Node, TAURI_NPM_PACKAGES[0].to_string()),
                    (Language::Rust, TAURI_CRATE.to_string()),
                )
            };
            orchestrator
                .versions
                .cache
                .lock()
                .await
                .insert(present, versions);
            let result = orchestrator
                .run_directories(&[root.path().to_path_buf()])
                .await;
            assert!(
                result.errors.is_empty(),
                "rust_only={rust_only}: {:?}",
                result.errors
            );
            assert!(
                !orchestrator
                    .versions
                    .cache
                    .lock()
                    .await
                    .contains_key(&missing),
                "rust_only={rust_only}"
            );
        }
    }

    // #283: 実際のマニフェストを読み、同期を経た後の書き込みまで確かめる。
    async fn run_tauri_sync(
        dir: &Path,
        npm: &str,
        krate: &str,
        flags: &[&str],
        npm_versions: &[&str],
        crate_versions: &[&str],
        checker: Option<OsvChecker>,
    ) -> OrchestratorResult {
        fs::create_dir_all(dir.join("src-tauri")).unwrap();
        fs::write(dir.join("package.json"), npm).unwrap();
        fs::write(
            dir.join("src-tauri/Cargo.toml"),
            format!(
                "[package]\nname = 'app'\nversion = '0.1.0'\n[dependencies]\ntauri = '{krate}'\n"
            ),
        )
        .unwrap();
        let mut orchestrator = Orchestrator::new(make_args_with_path(dir, flags)).unwrap();
        orchestrator.osv_checker = checker;
        let released = chrono::Utc::now() - chrono::Duration::days(60);
        let versions = |items: &[&str]| {
            items
                .iter()
                .map(|v| VersionInfo::new(*v, released))
                .collect()
        };
        {
            let mut cache = orchestrator.versions.cache.lock().await;
            for name in TAURI_NPM_PACKAGES {
                cache.insert((Language::Node, (*name).into()), versions(npm_versions));
            }
            cache.insert(
                (Language::Rust, TAURI_CRATE.into()),
                versions(crate_versions),
            );
        }
        orchestrator.run().await
    }

    #[tokio::test]
    async fn tauri_sync_holds_pending_updates_when_there_is_no_common_series() {
        let npm = r#"{"dependencies":{"@tauri-apps/api":"^2.9.0"}}"#;
        for (api_version, crate_version, pending) in [
            ("2.10.0", "2.9.0", Language::Node),
            ("2.9.0", "2.10.0", Language::Rust),
        ] {
            let root = TempDir::new().unwrap();
            let result = run_tauri_sync(
                root.path(),
                npm,
                "2.9.0",
                &["--no-age", "--no-osv"],
                &[api_version],
                &[crate_version],
                None,
            )
            .await;
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(result.summary.manifests.len(), 2);
            for manifest in &result.summary.manifests {
                assert!(!manifest.modified, "{manifest:?}");
                let expected = if manifest.language == pending {
                    SkipReason::TauriSync("2.9".into())
                } else {
                    SkipReason::AlreadyLatest
                };
                let UpdateResult::Skip { reason, .. } = &manifest.results[0] else {
                    panic!("{manifest:?}");
                };
                assert_eq!(reason, &expected);
            }
            assert_eq!(
                fs::read_to_string(root.path().join("package.json")).unwrap(),
                npm
            );
            let cargo = fs::read_to_string(root.path().join("src-tauri/Cargo.toml")).unwrap();
            assert!(cargo.contains("tauri = '2.9.0'"));
        }
    }

    #[tokio::test]
    async fn tauri_sync_holds_the_group_when_a_range_or_max_change_blocks_the_series() {
        for (npm, krate, flags) in [
            (
                r#"{"dependencies":{"@tauri-apps/api":">=2.9.0 <2.11.0","@tauri-apps/cli":"^2.9.0"}}"#,
                "2.9.0",
                &["--no-age", "--no-osv"][..],
            ),
            (
                r#"{"dependencies":{"@tauri-apps/api":"^2.12.0","@tauri-apps/cli":"^2.12.0"}}"#,
                "2.11.2",
                &["--no-age", "--no-osv", "--max-change", "patch"][..],
            ),
            (
                r#"{"dependencies":{"@tauri-apps/api":"^2.9.0","@tauri-apps/cli":">=2.9.0 <2.11.0"}}"#,
                "2.9.0",
                &["--no-age", "--no-osv"][..],
            ),
        ] {
            let root = TempDir::new().unwrap();
            let result = run_tauri_sync(
                root.path(),
                npm,
                krate,
                flags,
                &["2.10.0", "2.12.1", "2.13.0"],
                &["2.11.3", "2.13.1"],
                None,
            )
            .await;
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(result.summary.manifests.len(), 2);
            for manifest in &result.summary.manifests {
                assert!(!manifest.modified, "{manifest:?}");
                for result in &manifest.results {
                    assert!(
                        matches!(result, UpdateResult::Skip {
                        reason: SkipReason::TauriSync(series), ..
                    } if result.dependency().version().starts_with(series)),
                        "{result:?}"
                    );
                }
            }
            assert_eq!(
                fs::read_to_string(root.path().join("package.json")).unwrap(),
                npm
            );
            let cargo = fs::read_to_string(root.path().join("src-tauri/Cargo.toml")).unwrap();
            assert!(cargo.contains(&format!("tauri = '{krate}'")));
        }
    }

    #[tokio::test]
    async fn tauri_sync_checks_the_replacement_with_osv_and_keeps_publication_dates() {
        for answer in [
            Ok(OsvCheck::Safe),
            Ok(OsvCheck::Vulnerable(vec!["TEST-ADVISORY".into()])),
            Err("unavailable".into()),
        ] {
            let safe = matches!(answer, Ok(OsvCheck::Safe));
            let root = TempDir::new().unwrap();
            let checker = OsvChecker::mock(&[
                ("2.9.0", Ok(OsvCheck::Safe)),
                ("2.12.0", answer),
                ("2.12.1", Ok(OsvCheck::Safe)),
                ("2.13.0", Ok(OsvCheck::Safe)),
            ]);
            let result = run_tauri_sync(
                root.path(),
                r#"{"dependencies":{"@tauri-apps/api":"^2.9.0"}}"#,
                "2.9.0",
                &["--osv", "--dry-run", "--quiet"],
                &["2.9.0", "2.12.0", "2.13.0"],
                &["2.9.0", "2.12.1"],
                Some(checker),
            )
            .await;
            assert_eq!(result.summary.manifests.len(), 2);
            assert_eq!(result.errors.is_empty(), safe, "{:?}", result.errors);
            for manifest in &result.summary.manifests {
                let result = &manifest.results[0];
                if safe {
                    assert!(
                        matches!(result, UpdateResult::Update {
                        new_version, released_at: Some(_), osv_checked: true, ..
                    } if new_version.starts_with("2.12.")),
                        "{result:?}"
                    );
                } else {
                    assert!(
                        matches!(
                            result,
                            UpdateResult::Skip {
                                reason: SkipReason::TauriSync(_),
                                ..
                            }
                        ),
                        "{result:?}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn tauri_sync_uses_a_checked_fallback_in_the_target_series_only() {
        for fallback in [Ok(OsvCheck::Safe), Err("unavailable".into())] {
            let safe = fallback.is_ok();
            let root = TempDir::new().unwrap();
            let checker = OsvChecker::mock(&[
                ("2.9.0", Ok(OsvCheck::Safe)),
                ("2.12.0", fallback),
                (
                    "2.12.1",
                    Ok(OsvCheck::Vulnerable(vec!["TEST-ADVISORY".into()])),
                ),
                ("2.12.2", Ok(OsvCheck::Safe)),
                ("2.13.0", Ok(OsvCheck::Safe)),
            ]);
            let result = run_tauri_sync(
                root.path(),
                r#"{"dependencies":{"@tauri-apps/api":"^2.9.0"}}"#,
                "2.9.0",
                &["--osv", "--dry-run", "--quiet"],
                &["2.9.0", "2.12.2"],
                &["2.9.0", "2.12.0", "2.12.1", "2.13.0"],
                Some(checker),
            )
            .await;
            assert_eq!(result.summary.manifests.len(), 2);
            for manifest in &result.summary.manifests {
                assert_eq!(manifest.has_updates(), safe, "{manifest:?}");
                if safe && manifest.language == Language::Rust {
                    assert!(matches!(&manifest.results[0], UpdateResult::Update {
                        new_version, released_at: Some(_), osv_checked: true, osv_skipped, ..
                    } if new_version == "2.12.0" && osv_skipped.len() == 1));
                }
            }
        }
    }

    #[tokio::test]
    async fn tauri_sync_is_scoped_to_each_project_age_policy() {
        let root = TempDir::new().unwrap();
        let app = root.path().join("app");
        let other = root.path().join("other");
        for dir in [&app, &other] {
            fs::create_dir_all(dir.join("src-tauri")).unwrap();
            fs::write(
                dir.join("package.json"),
                r#"{"dependencies":{"@tauri-apps/api":"^2.0.0","@tauri-apps/cli":"^2.0.0"}}"#,
            )
            .unwrap();
            fs::write(
                dir.join("src-tauri/Cargo.toml"),
                "[package]\nname = 'app'\nversion = '0.1.0'\n[dependencies]\ntauri = '2.0.0'\n",
            )
            .unwrap();
        }
        fs::write(other.join(".npmrc"), "minimum-release-age=30d\n").unwrap();
        let orchestrator = Orchestrator::new(make_args_with_path(
            root.path(),
            &["--no-age", "--no-osv", "--dry-run", "--quiet"],
        ))
        .unwrap();
        let now = chrono::Utc::now();
        let versions = vec![
            VersionInfo::new("2.0.1", now - chrono::Duration::days(60)),
            VersionInfo::new("2.2.0", now - chrono::Duration::days(3)),
        ];
        let mut npm_versions = versions.clone();
        npm_versions.push(VersionInfo::new("2.3.0", now - chrono::Duration::days(3)));
        {
            let mut cache = orchestrator.versions.cache.lock().await;
            for name in TAURI_NPM_PACKAGES {
                cache.insert((Language::Node, (*name).into()), npm_versions.clone());
            }
            cache.insert((Language::Rust, TAURI_CRATE.into()), versions);
        }
        let result = orchestrator
            .run_directories(&[app.clone(), other.clone()])
            .await;
        assert!(result.errors.is_empty());
        for manifest in &result.summary.manifests {
            let expected = if manifest.path.starts_with(&other) {
                "2.0.1"
            } else {
                "2.2.0"
            };
            for update in manifest.updates() {
                assert!(
                    matches!(update, UpdateResult::Update { new_version, .. } if new_version == expected),
                    "{update:?}"
                );
            }
            assert!(manifest.has_updates());
        }
    }

    /// Issue #103: UTF-8 の BOM で始まるマニフェストも、BOM を除いて parse する。以前は行ごとに
    /// 読む mise.toml のパーサが 1 行目の `\u{feff}[tools]` をセクションと見ず、ツールを
    /// 警告なしに検出しなかった。
    #[test]
    fn manifests_starting_with_a_utf8_bom_are_parsed_without_it() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("mise.toml");
        fs::write(&path, "\u{feff}[tools]\nshellcheck = \"0.10.0\"\n").unwrap();
        let orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &[])).unwrap();
        let manifests = [ManifestInfo::new(&path, Language::Mise)];
        let mut errors = Vec::new();
        let parsed = orchestrator.parse_phase(&manifests, &mut Progress::new(false), &mut errors);
        assert!(errors.is_empty(), "{}", errors.len());
        assert_eq!(
            parsed[0]
                .dependencies
                .iter()
                .map(|dependency| dependency.name.as_str())
                .collect::<Vec<_>>(),
            ["shellcheck"]
        );
    }

    /// Issue #108: age の設定の通知は、`build_filter_for` が出さずに返し、check の段階が同じ
    /// 通知を 1 回だけ出す。以前はマニフェストの数だけ出し、進捗バーと混ざっていた。
    #[test]
    fn filter_notices_are_returned_once_instead_of_printed_per_manifest() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\nminimumReleaseAge: 14400\n",
        )
        .unwrap();
        let orchestrator =
            Orchestrator::new(make_args_with_path(dir.path(), &["--age", "2w"])).unwrap();
        let (_, notices) = orchestrator.build_filter_for(dir.path());
        assert!(
            notices
                .iter()
                .any(|notice| notice.contains("Effective age: 1209600s from --age")),
            "{notices:?}"
        );
        // 2 つ目以降のマニフェストの同じ通知は出さない
        let mut shown = HashSet::new();
        assert_eq!(unseen_notices(&mut shown, notices.clone()), notices);
        let (_, again) = orchestrator.build_filter_for(dir.path());
        assert!(unseen_notices(&mut shown, again).is_empty());
        assert_eq!(
            unseen_notices(&mut shown, vec!["other".to_string()]),
            ["other"]
        );
    }

    /// Issue #126: age の通知に出す設定ファイルのパスは、正規化した Windows の `\\?\` を付けない。
    #[test]
    fn age_notices_show_paths_without_the_verbatim_prefix() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\nminimumReleaseAge: 14400\n",
        )
        .unwrap();
        let orchestrator =
            Orchestrator::new(make_args_with_path(dir.path(), &["--age", "2w"])).unwrap();
        let (_, notices) = orchestrator.build_filter_for(dir.path());
        let notice = notices
            .iter()
            .find(|notice| notice.contains("pnpm-workspace.yaml"))
            .unwrap();
        assert!(!notice.contains(r"\\?\"), "{notice}");
    }

    #[test]
    fn package_exemptions_are_withheld_from_alternate_registries_and_native_age_scopes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut args = CliArgs::parse_from(["depup"]);
        args.path = root.into();
        let config=toml::from_str("[age_exempt.npm]\npackages=['@team/pkg']\n[age_exempt.pypi]\npackages=['sample']\n[age_exempt.mise]\npackages=['pnpm']").unwrap();
        let runner = Orchestrator::new(args)
            .unwrap()
            .with_global_config(Some(config));
        let contains = |lang, source| {
            runner
                .resolved_age_policy_for_language(root, lang)
                .unwrap()
                .exemptions
                .packages
                .iter()
                .any(|p| p.source == source)
        };
        use crate::update::Source;
        std::fs::write(
            root.join(".npmrc"),
            "@team:registry=https://private.example.org/",
        )
        .unwrap();
        assert!(!contains(Language::Node, Source::Npm));
        for uv in [
            "index-url='https://private.example.org/simple'",
            "exclude-newer='1d'",
            "[sources]\nSample={path='src'}",
        ] {
            std::fs::write(root.join("uv.toml"), uv).unwrap();
            assert!(!contains(Language::Python, Source::Pypi));
        }
        std::fs::write(
            root.join("mise.toml"),
            "[settings]\nminimum_release_age='1d'",
        )
        .unwrap();
        assert!(!contains(Language::Mise, Source::Mise));
    }

    #[test]
    fn explicit_project_age_overrides_global_publisher_exemptions() {
        use crate::domain::{VersionSpec, VersionSpecKind};
        let dir = TempDir::new().unwrap();
        let config = GlobalConfig {
            age: Some("2w".into()),
            age_exempt: crate::update::AgeExemptions {
                github: vec!["example-dev".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &["--rust"]))
            .unwrap()
            .with_global_config(Some(config));
        let dependency = Dependency::new(
            "library",
            VersionSpec::new(VersionSpecKind::Caret, "^1.0.0", "1.0.0"),
            false,
            Language::Rust,
        );
        let mut young = VersionInfo::now("1.1.0");
        young.publisher = crate::update::PublisherEvidence::GithubUser {
            login: "example-dev".into(),
        };
        let versions = [
            VersionInfo::new("1.0.0", chrono::Utc::now() - chrono::Duration::days(30)),
            young,
        ];
        assert!(
            UpdateJudge::new(orchestrator.build_filter())
                .judge(&dependency, &versions)
                .is_update()
        );
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\nminimumReleaseAge: 14400\n",
        )
        .unwrap();
        assert!(
            UpdateJudge::new(orchestrator.build_filter())
                .judge(&dependency, &versions)
                .is_skip()
        );
        assert!(orchestrator.resolved_age_exemptions().is_empty());
        assert_eq!(
            orchestrator.resolved_min_age(),
            Some(Duration::from_secs(14 * 86400))
        );
    }

    #[test]
    fn rollback_can_select_a_young_verified_release() {
        let version_at = |version: &str, days: i64| {
            VersionInfo::new(version, chrono::Utc::now() - chrono::Duration::days(days))
        };
        let cutoff = chrono::Utc::now() - chrono::Duration::days(14);
        let exemptions = crate::update::AgeExemptions {
            github: vec!["example-dev".into()],
            ..Default::default()
        };
        let mut young = version_at("1.4.9", 1);
        young.publisher = crate::update::PublisherEvidence::GithubUser {
            login: "example-dev".into(),
        };
        let versions = vec![version_at("1.4.5", 30), young, version_at("1.5.0", 1)];
        assert_eq!(
            pick_older_within_age("sample", &versions, "1.5.0", cutoff, &exemptions).as_deref(),
            Some("1.4.9")
        );
        let preferred = ["1.4.9".into()];
        assert_eq!(
            rollback_target(
                "sample",
                &versions,
                "1.5.0",
                cutoff,
                Some(&preferred),
                None,
                &exemptions
            )
            .as_deref(),
            Some("1.4.9")
        );
        assert_eq!(
            pick_older_within_age("sample", &versions, "1.5.0", cutoff, &Default::default())
                .as_deref(),
            Some("1.4.5")
        );
        assert_eq!(
            filter_versions_by_cutoff(
                versions.clone(),
                Some(cutoff),
                Language::Rust,
                "library",
                &exemptions
            )
            .len(),
            2
        );
        assert_eq!(
            filter_versions_by_cutoff(
                versions,
                Some(cutoff),
                Language::Node,
                "library",
                &exemptions
            )
            .len(),
            1
        );
    }

    use super::*;
    use async_trait::async_trait;
    use clap::Parser;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    struct CountingAdapter {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl RegistryAdapter for CountingAdapter {
        fn language(&self) -> Language {
            Language::Node
        }

        fn registry_name(&self) -> &'static str {
            "counting"
        }

        async fn fetch_versions(
            &self,
            _package: &str,
        ) -> Result<Vec<VersionInfo>, crate::error::RegistryError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if _package == "missing" {
                return Err(crate::error::RegistryError::PackageNotFound {
                    package: _package.into(),
                    registry: "counting".into(),
                });
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            Ok(vec![VersionInfo::now("1.0.0")])
        }
    }

    #[tokio::test]
    async fn version_cache_coalesces_failures_only_for_the_matching_key() {
        let orchestrator = Orchestrator::new(make_args(&["depup"])).unwrap();
        let adapter = CountingAdapter {
            calls: AtomicUsize::new(0),
        };
        for _ in 0..3 {
            assert!(
                orchestrator
                    .fetch_versions(&adapter, "missing")
                    .await
                    .is_err()
            );
        }
        assert!(orchestrator.fetch_versions(&adapter, "other").await.is_ok());
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
    }

    struct DatedMavenAdapter {
        calls: AtomicUsize,
        now: chrono::DateTime<chrono::Utc>,
    }

    #[async_trait]
    impl RegistryAdapter for DatedMavenAdapter {
        fn language(&self) -> Language {
            Language::Java
        }

        fn registry_name(&self) -> &'static str {
            "Maven Central"
        }

        fn release_dates_deferred(&self) -> bool {
            true
        }

        async fn fetch_versions(
            &self,
            _package: &str,
        ) -> Result<Vec<VersionInfo>, crate::error::RegistryError> {
            Ok(Vec::new())
        }

        async fn fetch_release_date(
            &self,
            _package: &str,
            version: &str,
        ) -> Result<Option<chrono::DateTime<chrono::Utc>>, crate::error::RegistryError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let days = if matches!(version, "3.0.0" | "4.0.0") {
                1
            } else {
                30
            };
            Ok(Some(self.now - chrono::Duration::days(days)))
        }
    }

    #[tokio::test]
    async fn maven_dates_are_fetched_only_for_selected_candidates() {
        let dir = TempDir::new().unwrap();
        let orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &["--java"])).unwrap();
        let now = chrono::Utc::now();
        let adapter = DatedMavenAdapter {
            calls: AtomicUsize::new(0),
            now,
        };
        let judge = UpdateJudge::with_time(
            UpdateFilter::new()
                .with_include_pinned(true)
                .with_min_age(Duration::from_secs(14 * 86400)),
            now,
        );
        let dep = Dependency::new(
            "example:library",
            crate::domain::VersionSpec::new(
                crate::domain::VersionSpecKind::Exact,
                "1.0.0",
                "1.0.0",
            ),
            false,
            Language::Java,
        );
        let versions = ["1.0.0", "2.0.0", "3.0.0"]
            .map(VersionInfo::undated)
            .to_vec();
        let resolved = orchestrator
            .resolve_java_release_dates(&dep, &adapter, &judge, versions.clone())
            .await
            .unwrap();
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            resolved[1].released_at,
            Some(now - chrono::Duration::days(30))
        );
        assert_eq!(
            resolved[2].released_at,
            Some(now - chrono::Duration::days(1))
        );
        assert!(matches!(
            judge.judge(&dep, &resolved),
            UpdateResult::Update { new_version, .. } if new_version == "2.0.0"
        ));
        orchestrator
            .resolve_java_release_dates(&dep, &adapter, &judge, versions)
            .await
            .unwrap();
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);

        let missing = vec![VersionInfo::undated("2.0.0")];
        assert!(
            orchestrator
                .resolve_java_release_dates(&dep, &adapter, &judge, missing)
                .await
                .unwrap_err()
                .contains("absent from Maven metadata")
        );
    }

    async fn check_go_proxy(
        orchestrator: &Orchestrator,
        adapter: &GoProxyAdapter,
        age: bool,
    ) -> UpdateResult {
        let mut filter = UpdateFilter::new();
        if age {
            filter = filter.with_min_age(Duration::from_secs(7 * 86400));
        }
        let judge = UpdateJudge::with_time(filter, "2026-02-01T00:00:00Z".parse().unwrap());
        let dep = Dependency::production(
            "example.com/mod",
            crate::parser::get_parser(Language::Go)
                .parse("v1.0.0")
                .unwrap(),
            Language::Go,
        );
        orchestrator
            .process_one_dependency(
                dep,
                &orchestrator.args.path.join("go.mod"),
                adapter,
                &judge,
                None,
                None,
            )
            .await
            .outcome
    }

    #[tokio::test]
    async fn go_proxy_separates_incompatible_candidates_by_current_requirement() {
        let base = crate::test_support::http::serve_routes(vec![
            (
                "/example.com/mod/@v/list",
                "200 OK\r\n",
                "v1.0.0\nv1.1.0\nv2.0.0+incompatible\nv2.1.0+incompatible\n",
            ),
            (
                "/example.com/mod/@v/v1.1.0.mod",
                "200 OK\r\n",
                "module example.com/mod\ngo 1.23\n",
            ),
            (
                "/example.com/mod/@v/v2.1.0+incompatible.mod",
                "200 OK\r\n",
                "module example.com/mod\n",
            ),
        ]);
        let dir = TempDir::new().unwrap();
        let orchestrator =
            Orchestrator::new(make_args_with_path(dir.path(), &["--go", "--no-osv"])).unwrap();
        let adapter = GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base);
        let judge = UpdateJudge::new(UpdateFilter::new());
        for (current, expected) in [
            ("v1.0.0", "v1.1.0"),
            ("v2.0.0+incompatible", "v2.1.0+incompatible"),
            ("v1.0.0", "v1.1.0"),
        ] {
            let dep = Dependency::production(
                "example.com/mod",
                crate::parser::get_parser(Language::Go)
                    .parse(current)
                    .unwrap(),
                Language::Go,
            );
            let result = orchestrator
                .process_one_dependency(
                    dep,
                    &dir.path().join("go.mod"),
                    &adapter,
                    &judge,
                    None,
                    None,
                )
                .await
                .outcome;
            assert!(
                matches!(&result, UpdateResult::Update { new_version, .. } if new_version == expected),
                "{current}: {result:?}"
            );
        }
    }

    /// 現在版しかなくても公開日を確かめ、最新と公開直後を区別する。
    #[tokio::test]
    async fn go_proxy_checks_current_tag_when_there_is_no_update() {
        for (status, expected_date, expected_reason) in [
            (
                "200 OK\r\nLast-Modified: Thu, 01 Jan 2026 00:00:00 GMT\r\n",
                "2026-01-01T00:00:00Z",
                SkipReason::AlreadyLatest,
            ),
            (
                "200 OK\r\nLast-Modified: Thu, 29 Jan 2026 00:00:00 GMT\r\n",
                "2026-01-29T00:00:00Z",
                SkipReason::CurrentVersionTooRecent,
            ),
        ] {
            let (base, requests) = crate::test_support::http::serve_responses(vec![
                ("GET /example.com/mod/@v/list ", "200 OK\r\n", "v1.0.0\n"),
                (
                    "GET /example.com/mod/@v/v1.0.0.mod ",
                    status,
                    "module example.com/mod\n",
                ),
                (
                    "GET /example.com/mod/@v/v1.0.0.info ",
                    "200 OK\r\n",
                    r#"{"Version":"v1.0.0","Time":"2025-12-01T00:00:00Z"}"#,
                ),
            ]);
            let dir = TempDir::new().unwrap();
            let orchestrator =
                Orchestrator::new(make_args_with_path(dir.path(), &["--go", "--no-osv"])).unwrap();
            let adapter = GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base);
            let result = check_go_proxy(&orchestrator, &adapter, false).await;
            assert!(matches!(
                result,
                UpdateResult::Skip {
                    reason: SkipReason::AlreadyLatest,
                    released_at: None,
                    ..
                }
            ));
            let result = check_go_proxy(&orchestrator, &adapter, true).await;
            let UpdateResult::Skip {
                reason,
                released_at,
                ..
            } = result
            else {
                panic!("expected a skip, got {result:?}");
            };
            assert_eq!(reason, expected_reason);
            assert_eq!(released_at, Some(expected_date.parse().unwrap()));
            requests.join().unwrap();
        }
    }

    /// 新しいタグは proxy での公開が最近。その次は OSV で除外される。
    /// 一覧取得時に読んだ .mod は再取得せず、更新候補に届いたらそこで止める。
    #[tokio::test]
    async fn go_proxy_resolves_candidate_dates_through_osv_fallback() {
        let old = "200 OK\r\nLast-Modified: Thu, 01 Jan 2026 00:00:00 GMT\r\n";
        let recent = "200 OK\r\nLast-Modified: Thu, 29 Jan 2026 00:00:00 GMT\r\n";
        let (base, requests) = crate::test_support::http::serve_responses(vec![
            (
                "GET /example.com/mod/@v/list ",
                "200 OK\r\n",
                "v1.0.0\nv1.1.0\nv1.2.0\nv1.3.0\nv1.4.0\nv1.5.0-rc.1\n",
            ),
            (
                "GET /example.com/mod/@v/v1.4.0.mod ",
                recent,
                "module example.com/mod\n",
            ),
            (
                "GET /example.com/mod/@v/v1.4.0.info ",
                "200 OK\r\n",
                r#"{"Version":"v1.4.0","Time":"2025-12-01T00:00:00Z"}"#,
            ),
            (
                "GET /example.com/mod/@v/v1.3.0.info ",
                "200 OK\r\n",
                r#"{"Version":"v1.3.0","Time":"2025-12-01T00:00:00Z"}"#,
            ),
            (
                "GET /example.com/mod/@v/v1.3.0.mod ",
                old,
                "module example.com/mod\n",
            ),
            (
                "GET /example.com/mod/@v/v1.2.0.info ",
                "200 OK\r\n",
                r#"{"Version":"v1.2.0","Time":"2025-12-01T00:00:00Z"}"#,
            ),
            (
                "GET /example.com/mod/@v/v1.2.0.mod ",
                old,
                "module example.com/mod\n",
            ),
        ]);
        let dir = TempDir::new().unwrap();
        let mut orchestrator =
            Orchestrator::new(make_args_with_path(dir.path(), &["--go", "--no-osv"])).unwrap();
        let adapter = GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base);

        // --no-age では版の一覧と撤回情報だけで決まる。
        let result = check_go_proxy(&orchestrator, &adapter, false).await;
        assert!(
            matches!(&result, UpdateResult::Update { new_version, released_at: None, .. } if new_version == "v1.4.0"),
            "{result:?}"
        );

        orchestrator.osv_checker = Some(OsvChecker::mock(&[
            (
                "v1.3.0",
                Ok(OsvCheck::Vulnerable(vec!["TEST-ADVISORY".into()])),
            ),
            ("v1.2.0", Ok(OsvCheck::Safe)),
        ]));
        // 同じ実行での再確認では版の一覧も公開日もキャッシュから得る。
        for _ in 0..2 {
            let result = check_go_proxy(&orchestrator, &adapter, true).await;
            let UpdateResult::Update {
                new_version,
                released_at,
                osv_skipped,
                osv_checked,
                ..
            } = result
            else {
                panic!("expected a safe Go update, got {result:?}");
            };
            assert_eq!(new_version, "v1.2.0");
            assert_eq!(
                released_at,
                Some(
                    "2026-01-01T00:00:00Z"
                        .parse::<chrono::DateTime<chrono::Utc>>()
                        .unwrap()
                )
            );
            assert_eq!(osv_skipped, ["v1.3.0 (TEST-ADVISORY)"]);
            assert!(osv_checked);
        }
        requests.join().unwrap();
    }

    /// GitHub のレート制限向けの 5 回上限は Go に適用しない。
    #[tokio::test]
    async fn go_proxy_can_skip_five_undated_versions_and_use_the_sixth() {
        let base = crate::test_support::http::serve_routes(vec![
            (
                "/example.com/mod/@v/list",
                "200 OK\r\n",
                "v1.0.1\nv1.0.2\nv1.0.3\nv1.0.4\nv1.0.5\nv1.0.6\n",
            ),
            (
                "/example.com/mod/@v/v1.0.6.mod",
                "200 OK\r\n",
                "module example.com/mod\n",
            ),
            (
                "/example.com/mod/@v/v1.0.1.info",
                "200 OK\r\n",
                r#"{"Version":"v1.0.1","Time":"2025-12-01T00:00:00Z"}"#,
            ),
            (
                "/example.com/mod/@v/v1.0.1.mod",
                "200 OK\r\nLast-Modified: Thu, 01 Jan 2026 00:00:00 GMT\r\n",
                "module example.com/mod\n",
            ),
        ]);
        let dir = TempDir::new().unwrap();
        let orchestrator =
            Orchestrator::new(make_args_with_path(dir.path(), &["--go", "--no-osv"])).unwrap();
        let adapter = GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base);
        let result = check_go_proxy(&orchestrator, &adapter, true).await;
        assert!(
            matches!(&result, UpdateResult::Update { new_version, .. } if new_version == "v1.0.1"),
            "{result:?}"
        );
    }

    /// GitHub のタグの代わり。一覧には日付が無く、公開日は版ごとに返す
    /// (`None` は Release の公開日が無い版)。問い合わせた版を記録する。
    struct DatedTagsAdapter {
        dates: Vec<(&'static str, Option<i64>)>,
        now: chrono::DateTime<chrono::Utc>,
        lookups: std::sync::Mutex<Vec<String>>,
        fail: bool,
    }

    #[async_trait]
    impl RegistryAdapter for DatedTagsAdapter {
        fn language(&self) -> Language {
            Language::Swift
        }

        fn registry_name(&self) -> &'static str {
            "GitHub Tags"
        }

        async fn fetch_versions(
            &self,
            _package: &str,
        ) -> Result<Vec<VersionInfo>, crate::error::RegistryError> {
            Ok(self
                .dates
                .iter()
                .map(|(version, _)| VersionInfo::undated(*version))
                .collect())
        }

        async fn fetch_release_date(
            &self,
            _package: &str,
            version: &str,
        ) -> Result<Option<chrono::DateTime<chrono::Utc>>, crate::error::RegistryError> {
            self.lookups.lock().unwrap().push(version.to_string());
            if self.fail {
                return Err(crate::error::RegistryError::RateLimitExceeded {
                    registry: "GitHub Tags".into(),
                });
            }
            Ok(self
                .dates
                .iter()
                .find(|(candidate, _)| *candidate == version)
                .and_then(|(_, days)| *days)
                .map(|days| self.now - chrono::Duration::days(days)))
        }
    }

    /// `from: "1.0.0"` で宣言した GitHub の Swift の依存
    fn swift_dependency(name: &str) -> Dependency {
        Dependency::production(
            name,
            crate::domain::VersionSpec::new(
                crate::domain::VersionSpecKind::Caret,
                "1.0.0",
                "1.0.0",
            ),
            Language::Swift,
        )
    }

    /// Swift の公開日の取得の 1 組
    struct SwiftDateCase {
        /// 版と公開からの日数 (`None` は公開日の無い版)
        dates: Vec<(&'static str, Option<i64>)>,
        exempt: bool,
        age: bool,
        max_change: Option<crate::domain::ChangeLevel>,
        expected: &'static str,
        /// 問い合わせる版 (順)
        lookups: Vec<&'static str>,
    }

    impl SwiftDateCase {
        fn new(dates: &[(&'static str, Option<i64>)], expected: &'static str) -> Self {
            Self {
                dates: dates.to_vec(),
                exempt: false,
                age: true,
                max_change: None,
                expected,
                lookups: Vec::new(),
            }
        }

        fn lookups(mut self, lookups: &[&'static str]) -> Self {
            self.lookups = lookups.to_vec();
            self
        }
    }

    /// Issue #59: Swift の依存は、age が有効なら judge が選ぶ順に公開日を取得し、
    /// 期間を満たす版に当たったら止める。公開日の無い版は候補にしない。
    #[tokio::test]
    async fn swift_release_dates_are_fetched_newest_first_until_one_passes_age() {
        let unknown: Vec<(&str, Option<i64>)> = ["1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0"]
            .into_iter()
            .map(|version| (version, None))
            .collect();
        let cases = vec![
            // 最新は 3 日前なので、期間を満たす次の版で止まる (それより古い版は問い合わせない)
            SwiftDateCase::new(
                &[("1.0.0", Some(90)), ("1.1.0", Some(30)), ("1.2.0", Some(3))],
                "update 1.1.0",
            )
            .lookups(&["1.2.0", "1.1.0"]),
            // 最新の公開日が分からなくても、期間を満たす次の版へ進む
            SwiftDateCase::new(
                &[("1.0.0", Some(90)), ("1.1.0", Some(30)), ("1.2.0", None)],
                "update 1.1.0",
            )
            .lookups(&["1.2.0", "1.1.0"]),
            // どれも公開日が分からない
            SwiftDateCase::new(
                &[("1.0.0", Some(90)), ("1.1.0", None), ("1.2.0", None)],
                "release date unavailable for 1.2.0",
            )
            .lookups(&["1.2.0", "1.1.0"]),
            // どれも期間内
            SwiftDateCase::new(
                &[("1.0.0", Some(90)), ("1.1.0", Some(2)), ("1.2.0", Some(1))],
                "no suitable version",
            )
            .lookups(&["1.2.0", "1.1.0"]),
            // 公開者の例外と age の無効では、公開日を取りに行かない
            SwiftDateCase {
                exempt: true,
                ..SwiftDateCase::new(&[("1.0.0", Some(90)), ("1.2.0", Some(1))], "update 1.2.0")
            },
            SwiftDateCase {
                age: false,
                ..SwiftDateCase::new(&[("1.0.0", Some(90)), ("1.2.0", Some(1))], "update 1.2.0")
            },
            // 上限の 5 回目で期間を満たす版に当たる
            SwiftDateCase::new(
                &[
                    ("1.0.0", Some(90)),
                    ("1.1.0", Some(30)),
                    ("1.2.0", None),
                    ("1.3.0", None),
                    ("1.4.0", None),
                    ("1.5.0", None),
                ],
                "update 1.1.0",
            )
            .lookups(&["1.5.0", "1.4.0", "1.3.0", "1.2.0", "1.1.0"]),
            // ちょうど 5 件の候補をすべて確かめ、どれも公開日が分からない
            SwiftDateCase::new(
                &[&[("1.0.0", Some(90))][..], &unknown].concat(),
                "release date unavailable for 1.5.0",
            )
            .lookups(&["1.5.0", "1.4.0", "1.3.0", "1.2.0", "1.1.0"]),
            // 取得の上限に達したら、確かめていない版を示して止める
            SwiftDateCase::new(
                &[
                    ("1.0.0", Some(90)),
                    ("1.1.0", Some(30)),
                    ("1.2.0", None),
                    ("1.3.0", None),
                    ("1.4.0", None),
                    ("1.5.0", None),
                    ("1.6.0", None),
                ],
                "release date lookup limit reached; 1.1.0 and older not checked",
            )
            .lookups(&["1.6.0", "1.5.0", "1.4.0", "1.3.0", "1.2.0"]),
            // `--max-change` の内側が期間内なら、外側の版を現在版に近い順に確かめ、
            // 期間を満たす版があれば `--max-change` で止まったと報告する
            SwiftDateCase {
                max_change: Some(crate::domain::ChangeLevel::Patch),
                ..SwiftDateCase::new(
                    &[
                        ("1.0.0", Some(90)),
                        ("1.0.1", Some(2)),
                        ("1.1.0", Some(30)),
                        ("2.0.0", Some(1)),
                    ],
                    "limited by --max-change=patch",
                )
                .lookups(&["1.0.1", "1.1.0"])
            },
        ];
        let dir = TempDir::new().unwrap();
        let orchestrator =
            Orchestrator::new(make_args_with_path(dir.path(), &["--swift"])).unwrap();
        let now = chrono::Utc::now();
        for (index, case) in cases.into_iter().enumerate() {
            let adapter = DatedTagsAdapter {
                dates: case.dates.clone(),
                now,
                lookups: std::sync::Mutex::new(Vec::new()),
                fail: false,
            };
            let mut filter = UpdateFilter::new();
            if case.age {
                filter = filter.with_min_age(Duration::from_secs(14 * 86400));
            }
            if case.exempt {
                filter.age_exempt.github = vec!["owner".into()];
            }
            if let Some(level) = case.max_change {
                filter = filter.with_max_change(level);
            }
            let judge = UpdateJudge::with_time(filter, now);
            // 版と公開日のキャッシュは実行全体で共有されるので、組ごとに名前を変える
            let dep = swift_dependency(&format!("owner/library{index}"));
            let result = orchestrator
                .process_one_dependency(
                    dep,
                    &dir.path().join("Package.swift"),
                    &adapter,
                    &judge,
                    None,
                    None,
                )
                .await
                .outcome;
            let outcome = match &result {
                UpdateResult::Update { new_version, .. } => format!("update {new_version}"),
                UpdateResult::Skip { reason, .. } => reason.to_string(),
            };
            assert_eq!(outcome, case.expected, "{:?}", case.dates);
            assert_eq!(
                *adapter.lookups.lock().unwrap(),
                case.lookups,
                "{:?} {}",
                case.dates,
                case.expected
            );
            // 選んだ版の公開日を表示に使う
            if let UpdateResult::Update {
                released_at,
                new_version,
                ..
            } = &result
                && case.age
                && !case.exempt
            {
                let days = case
                    .dates
                    .iter()
                    .find(|(version, _)| version == new_version)
                    .and_then(|(_, days)| *days)
                    .unwrap();
                assert_eq!(*released_at, Some(now - chrono::Duration::days(days)));
            }
        }

        // この実行で既に分かった公開日は問い合わせの回数に数えない。上限より多くの版が
        // 解決済みでも、期間を満たす版まで進める
        let adapter = DatedTagsAdapter {
            dates: vec![
                ("1.0.0", Some(90)),
                ("1.1.0", Some(30)),
                ("1.2.0", None),
                ("1.3.0", None),
                ("1.4.0", None),
                ("1.5.0", None),
                ("1.6.0", None),
            ],
            now,
            lookups: std::sync::Mutex::new(Vec::new()),
            fail: false,
        };
        for version in ["1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0", "1.6.0"] {
            orchestrator
                .versions
                .release_date(&adapter, "owner/cached", version)
                .await
                .unwrap();
        }
        adapter.lookups.lock().unwrap().clear();
        let judge = UpdateJudge::with_time(
            UpdateFilter::new().with_min_age(Duration::from_secs(14 * 86400)),
            now,
        );
        let result = orchestrator
            .process_one_dependency(
                swift_dependency("owner/cached"),
                &dir.path().join("Package.swift"),
                &adapter,
                &judge,
                None,
                None,
            )
            .await;
        assert!(
            matches!(&result.outcome, UpdateResult::Update { new_version, .. } if new_version == "1.1.0"),
            "{:?}",
            result.outcome
        );
        assert!(adapter.lookups.lock().unwrap().is_empty());

        // 取得の失敗は公開日不明にせず、取得の失敗として報告する
        let adapter = DatedTagsAdapter {
            dates: vec![("1.0.0", Some(90)), ("1.1.0", Some(30))],
            now,
            lookups: std::sync::Mutex::new(Vec::new()),
            fail: true,
        };
        let judge = UpdateJudge::with_time(
            UpdateFilter::new().with_min_age(Duration::from_secs(14 * 86400)),
            now,
        );
        let result = orchestrator
            .process_one_dependency(
                swift_dependency("owner/failing"),
                &dir.path().join("Package.swift"),
                &adapter,
                &judge,
                None,
                None,
            )
            .await;
        assert!(result.fetch_error.is_some());
        assert!(matches!(
            result.outcome,
            UpdateResult::Skip {
                reason: SkipReason::FetchFailed(_),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn young_maven_major_does_not_trigger_max_change_warning() {
        let dir = TempDir::new().unwrap();
        let orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &["--java"])).unwrap();
        let now = chrono::Utc::now();
        let adapter = DatedMavenAdapter {
            calls: AtomicUsize::new(0),
            now,
        };
        let judge = UpdateJudge::with_time(
            UpdateFilter::new()
                .with_include_pinned(true)
                .with_min_age(Duration::from_secs(14 * 86400))
                .with_max_change(crate::domain::ChangeLevel::Minor),
            now,
        );
        let dep = Dependency::new(
            "example:library",
            crate::domain::VersionSpec::new(
                crate::domain::VersionSpecKind::Exact,
                "3.0.0",
                "3.0.0",
            ),
            false,
            Language::Java,
        );
        let versions = ["3.0.0", "4.0.0"].map(VersionInfo::undated).to_vec();
        let resolved = orchestrator
            .resolve_java_release_dates(&dep, &adapter, &judge, versions)
            .await
            .unwrap();
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
        assert!(matches!(
            judge.judge(&dep, &resolved),
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn current_maven_release_age_is_confirmed_only_in_verbose_output() {
        use crate::domain::{VersionSpec, VersionSpecKind};
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2024, 6, 1, 12, 0, 0).unwrap();
        let dir = TempDir::new().unwrap();
        let dep = Dependency::new(
            "example:library",
            VersionSpec::new(VersionSpecKind::Exact, "3.0.0", "3.0.0"),
            false,
            Language::Java,
        );
        let judge = UpdateJudge::with_time(
            UpdateFilter::new()
                .with_include_pinned(true)
                .with_min_age(Duration::from_secs(7 * 86400)),
            now,
        );
        for verbose in [false, true] {
            let args = if verbose {
                vec!["--java", "--include-pinned", "--verbose"]
            } else {
                vec!["--java", "--include-pinned"]
            };
            let orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &args)).unwrap();
            let adapter = DatedMavenAdapter {
                calls: AtomicUsize::new(0),
                now,
            };
            let versions = vec![
                VersionInfo::new("1.0.0", now - chrono::Duration::days(30)),
                VersionInfo::undated("3.0.0"),
            ];
            let resolved = orchestrator
                .resolve_java_release_dates(&dep, &adapter, &judge, versions)
                .await
                .unwrap();
            assert_eq!(adapter.calls.load(Ordering::SeqCst), usize::from(verbose));
            let expected = if verbose {
                SkipReason::CurrentVersionTooRecent
            } else {
                SkipReason::AlreadyLatest
            };
            let result = judge.judge(&dep, &resolved);
            assert!(
                matches!(&result, UpdateResult::Skip { reason, released_at, .. } if *reason == expected && *released_at == verbose.then_some(now - chrono::Duration::days(1))),
                "verbose={verbose}: {result:?}"
            );
            // Gradle の順序では、単一のリリースと断定できない別表記が同値になる場合がある。
            let alias = Dependency::new(
                "example:library",
                VersionSpec::new(VersionSpecKind::Exact, "3-0-0", "3-0-0"),
                false,
                Language::Java,
            );
            let resolved = orchestrator
                .resolve_java_release_dates(
                    &alias,
                    &adapter,
                    &judge,
                    vec![
                        VersionInfo::new("1.0.0", now - chrono::Duration::days(30)),
                        VersionInfo::undated("3.0.0"),
                    ],
                )
                .await
                .unwrap();
            assert_eq!(adapter.calls.load(Ordering::SeqCst), usize::from(verbose));
            assert!(matches!(
                judge.judge(&alias, &resolved),
                UpdateResult::Skip {
                    reason: SkipReason::AlreadyLatest,
                    released_at: None,
                    ..
                }
            ));
        }
    }

    #[tokio::test]
    async fn current_maven_release_date_prefers_exact_spelling_before_aliases() {
        use crate::domain::{VersionSpec, VersionSpecKind};
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2024, 6, 1, 12, 0, 0).unwrap();
        let old_date = now - chrono::Duration::days(30);
        let current_date = now - chrono::Duration::days(1);
        let dir = TempDir::new().unwrap();
        let judge = UpdateJudge::with_time(
            UpdateFilter::new()
                .with_include_pinned(true)
                .with_min_age(Duration::from_secs(7 * 86400)),
            now,
        );
        let dep = Dependency::new(
            "example:library",
            VersionSpec::new(VersionSpecKind::Exact, "3.0.0", "3.0.0"),
            false,
            Language::Java,
        );
        for (spellings, known_exact_date) in [
            (vec!["3-0-0", "3.0.0"], None),
            (vec!["3.0.0", "3-0-0"], None),
            (vec!["3-0-0"], None),
            (vec!["3.0.0"], None),
            (vec!["3-0-0", "3.0.0"], Some(old_date)),
            (vec!["3-0-0", "3.0.0"], Some(current_date)),
        ] {
            for verbose in [false, true] {
                let args = if verbose {
                    vec!["--java", "--include-pinned", "--verbose"]
                } else {
                    vec!["--java", "--include-pinned"]
                };
                let orchestrator =
                    Orchestrator::new(make_args_with_path(dir.path(), &args)).unwrap();
                let adapter = DatedMavenAdapter {
                    calls: AtomicUsize::new(0),
                    now,
                };
                let mut versions = vec![VersionInfo::new("1.0.0", old_date)];
                versions.extend(spellings.iter().map(|spelling| {
                    VersionInfo::with_released_at(
                        *spelling,
                        if *spelling == "3.0.0" {
                            known_exact_date
                        } else {
                            None
                        },
                    )
                }));
                let resolved = orchestrator
                    .resolve_java_release_dates(&dep, &adapter, &judge, versions)
                    .await
                    .unwrap();
                let expected_date = known_exact_date
                    .or_else(|| (verbose && spellings.contains(&"3.0.0")).then_some(current_date));
                let expected_reason = if expected_date == Some(current_date) {
                    SkipReason::CurrentVersionTooRecent
                } else {
                    SkipReason::AlreadyLatest
                };
                let result = judge.judge(&dep, &resolved);
                assert!(
                    matches!(&result, UpdateResult::Skip { reason, released_at, .. } if *reason == expected_reason && *released_at == expected_date),
                    "verbose={verbose}, spellings={spellings:?}: {result:?}"
                );
                assert_eq!(
                    adapter.calls.load(Ordering::SeqCst),
                    usize::from(verbose && known_exact_date.is_none()),
                    "verbose={verbose}, spellings={spellings:?}"
                );
                if spellings.contains(&"3.0.0") {
                    assert!(
                        resolved
                            .iter()
                            .filter(|info| info.version == "3-0-0")
                            .all(|info| info.released_at.is_none())
                    );
                }
            }
        }

        // exact 以外の指定では、verbose 表示だけを理由に現在版の公開日を取得しない。
        let orchestrator =
            Orchestrator::new(make_args_with_path(dir.path(), &["--java", "--verbose"])).unwrap();
        let adapter = DatedMavenAdapter {
            calls: AtomicUsize::new(0),
            now,
        };
        for (kind, raw) in [
            (VersionSpecKind::Caret, "^3.0.0"),
            (VersionSpecKind::Range, ">=3.0.0, <4.0.0"),
        ] {
            let dep = Dependency::new(
                "example:library",
                VersionSpec::new(kind, raw, "3.0.0"),
                false,
                Language::Java,
            );
            let resolved = orchestrator
                .resolve_java_release_dates(
                    &dep,
                    &adapter,
                    &judge,
                    vec![VersionInfo::undated("3-0-0"), VersionInfo::undated("3.0.0")],
                )
                .await
                .unwrap();
            assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
            assert!(matches!(
                judge.judge(&dep, &resolved),
                UpdateResult::Skip {
                    reason: SkipReason::AlreadyLatest,
                    released_at: None,
                    ..
                }
            ));
        }
    }

    #[tokio::test]
    async fn current_release_age_skip_returns_from_osv_without_a_query() {
        use crate::domain::{VersionSpec, VersionSpecKind};
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2024, 6, 1, 12, 0, 0).unwrap();
        let dir = TempDir::new().unwrap();
        let orchestrator = Orchestrator::new(make_args_with_path(dir.path(), &["--rust"])).unwrap();
        let dep = Dependency::new(
            "library",
            VersionSpec::new(VersionSpecKind::Caret, "^3.0.0", "3.0.0").with_prefix("^"),
            false,
            Language::Rust,
        );
        let judge = UpdateJudge::with_time(
            UpdateFilter::new().with_min_age(Duration::from_secs(7 * 86400)),
            now,
        );
        let current_date = now - chrono::Duration::days(2);
        let mut versions = vec![
            VersionInfo::new("2.0.0", now - chrono::Duration::days(30)),
            VersionInfo::new("3.0.0", current_date),
            VersionInfo::new("3.0.1", now - chrono::Duration::days(30)),
        ];
        assert!(
            matches!(judge.judge(&dep, &versions), UpdateResult::Update { new_version, .. } if new_version == "3.0.1")
        );
        // フォールバックのループでは、拒否した候補を外してから再判定する。
        versions.retain(|info| {
            compare_dependency_versions(&dep, &info.version, "3.0.1") != std::cmp::Ordering::Equal
        });
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Skip {
                reason: SkipReason::CurrentVersionTooRecent,
                ..
            }
        ));
        let adapter = DatedMavenAdapter {
            calls: AtomicUsize::new(0),
            now,
        };
        let checker = OsvChecker::new().unwrap();
        let mut warnings = Vec::new();
        let mut context = OsvJudgeContext {
            checker: &checker,
            baseline: None,
            ecosystem: "crates.io",
            bar: None,
            warnings: &mut warnings,
        };
        let result = judge_with_osv(
            &orchestrator,
            &adapter,
            &judge,
            &dep,
            versions,
            None,
            &mut context,
        )
        .await
        .unwrap();
        assert!(
            matches!(result, UpdateResult::Skip { reason: SkipReason::CurrentVersionTooRecent, released_at: Some(date), .. } if date == current_date)
        );
        assert!(warnings.is_empty());
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn osv_fallbacks_keep_the_first_hundred_distinct_versions_in_stable_order() {
        use crate::domain::{VersionSpec, VersionSpecKind};
        let dep = Dependency::production(
            "library",
            VersionSpec::new(VersionSpecKind::Caret, "^1.0.0", "1.0.0"),
            Language::Rust,
        );
        let mut versions: Vec<_> = (1..=120).map(|i| format!("1.0.{i}")).collect();
        let select = |v: &[String]| osv_fallback_versions(&dep, v.iter().map(String::as_str));
        let mut expected = versions[20..].to_vec();
        expected.reverse();
        assert_eq!(select(&versions), expected);
        versions.reverse();
        assert_eq!(select(&versions), expected);
        // 同順位の別ビルドが 100 件目の境に来たら、入力で先に出た方を選ぶ。
        versions.rotate_left(53);
        versions.insert(0, "1.0.21+z".into());
        versions.insert(1, "1.0.120".into());
        versions.insert(2, "1.0.21+a".into());
        expected[99] = "1.0.21+z".into();
        assert_eq!(select(&versions), expected);
    }

    fn make_args(args: &[&str]) -> CliArgs {
        CliArgs::parse_from(args)
    }

    fn make_args_with_path(path: &std::path::Path, extra_args: &[&str]) -> CliArgs {
        let path_str = path.to_str().unwrap();
        let mut args = vec!["depup", path_str];
        args.extend(extra_args);
        CliArgs::parse_from(&args)
    }

    #[test]
    fn test_orchestrator_config_default() {
        let config = OrchestratorConfig::default();
        assert_eq!(config.general_concurrency, 10);
        assert_eq!(config.crates_io_concurrency, 8);
    }

    #[test]
    fn crates_io_listing_keeps_publishers_only_when_age_exemptions_are_configured() {
        let dir = tempfile::TempDir::new().unwrap();
        let orchestrator =
            Orchestrator::new(CliArgs::parse_from(["depup", dir.path().to_str().unwrap()]))
                .unwrap();
        assert!(!orchestrator.crates_io_adapter().publishers_required());
        let orchestrator = orchestrator.with_global_config(Some(GlobalConfig::default()));
        assert!(!orchestrator.crates_io_adapter().publishers_required());
        let mut config = GlobalConfig::default();
        config.age_exempt.github = vec!["example-dev".into()];
        let orchestrator = orchestrator.with_global_config(Some(config));
        // 公開者で age を免除する設定は、check と lock 監査のどちらの一覧にも公開者を要する
        assert!(orchestrator.crates_io_adapter().publishers_required());
    }

    #[test]
    fn test_version_check_concurrency_scaling() {
        // 依存数に応じて並列度が 1〜16 の範囲で伸縮する
        assert_eq!(version_check_concurrency(0), 1); // 0 件でも最小 1
        assert_eq!(version_check_concurrency(1), 1);
        assert_eq!(version_check_concurrency(4), 4);
        assert_eq!(version_check_concurrency(10), 10);
        assert_eq!(version_check_concurrency(16), 16);
        assert_eq!(version_check_concurrency(17), 16); // 上限に張り付く
        assert_eq!(version_check_concurrency(100), 16);
        assert_eq!(version_check_concurrency(usize::MAX), 16);
    }

    #[test]
    fn test_build_filter_no_args() {
        let args = make_args(&["depup"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        // 言語フィルタなし
        assert!(filter.should_process_language(Language::Node));
        assert!(filter.should_process_language(Language::Python));
        assert!(filter.should_process_language(Language::Rust));
        assert!(filter.should_process_language(Language::Go));
    }

    #[test]
    fn test_build_filter_with_languages() {
        let args = make_args(&["depup", "--node", "--python"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        assert!(filter.should_process_language(Language::Node));
        assert!(filter.should_process_language(Language::Python));
        assert!(!filter.should_process_language(Language::Rust));
        assert!(!filter.should_process_language(Language::Go));
    }

    #[test]
    fn test_build_filter_with_exclude() {
        let args = make_args(&["depup", "--exclude", "lodash", "--exclude", "react"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        assert!(!filter.should_process_package("lodash"));
        assert!(!filter.should_process_package("react"));
        assert!(filter.should_process_package("express"));
    }

    #[test]
    fn test_build_filter_with_only() {
        let args = make_args(&["depup", "--only", "lodash"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        assert!(filter.should_process_package("lodash"));
        assert!(!filter.should_process_package("react"));
    }

    #[test]
    fn test_build_filter_with_include_pinned() {
        let args = make_args(&["depup", "--include-pinned"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        assert!(filter.include_pinned);
    }

    #[test]
    fn test_build_filter_with_age() {
        let args = make_args(&["depup", "--age", "2w"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        assert!(filter.min_age.is_some());
        assert_eq!(
            filter.min_age.unwrap(),
            std::time::Duration::from_secs(14 * 24 * 60 * 60)
        );
    }

    #[test]
    fn test_should_process_language_no_filter() {
        let args = make_args(&["depup"]);
        let orchestrator = Orchestrator::new(args).unwrap();

        assert!(orchestrator.should_process_language(Language::Node));
        assert!(orchestrator.should_process_language(Language::Python));
        assert!(orchestrator.should_process_language(Language::Rust));
        assert!(orchestrator.should_process_language(Language::Go));
        assert!(orchestrator.should_process_language(Language::Java));
    }

    #[test]
    fn test_should_process_language_with_filter() {
        let args = make_args(&["depup", "--node"]);
        let orchestrator = Orchestrator::new(args).unwrap();

        assert!(orchestrator.should_process_language(Language::Node));
        assert!(!orchestrator.should_process_language(Language::Python));
        assert!(!orchestrator.should_process_language(Language::Rust));
        assert!(!orchestrator.should_process_language(Language::Go));
        assert!(!orchestrator.should_process_language(Language::Java));

        // Javaのみのフィルタをテスト
        let args = make_args(&["depup", "--java"]);
        let orchestrator = Orchestrator::new(args).unwrap();

        assert!(orchestrator.should_process_language(Language::Java));
        assert!(!orchestrator.should_process_language(Language::Node));
        assert!(!orchestrator.should_process_language(Language::Python));
    }

    #[test]
    fn test_get_adapter_node() {
        let args = make_args(&["depup"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let adapter = orchestrator.get_adapter(Language::Node);
        assert_eq!(adapter.language(), Language::Node);
    }

    #[test]
    fn test_get_adapter_python() {
        let args = make_args(&["depup"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let adapter = orchestrator.get_adapter(Language::Python);
        assert_eq!(adapter.language(), Language::Python);
    }

    #[test]
    fn test_get_adapter_rust() {
        let args = make_args(&["depup"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let adapter = orchestrator.get_adapter(Language::Rust);
        assert_eq!(adapter.language(), Language::Rust);
    }

    #[test]
    fn test_get_adapter_go() {
        let args = make_args(&["depup"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let adapter = orchestrator.get_adapter(Language::Go);
        assert_eq!(adapter.language(), Language::Go);
    }

    #[test]
    fn test_get_adapter_java() {
        let args = make_args(&["depup"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let adapter = orchestrator.get_adapter(Language::Java);
        assert_eq!(adapter.language(), Language::Java);
    }

    #[test]
    fn test_orchestrator_error_display() {
        let err = OrchestratorError::HttpClientError("connection failed".to_string());
        assert!(err.to_string().contains("HTTP client error"));

        let err = OrchestratorError::ManifestDetectionError("not found".to_string());
        assert!(err.to_string().contains("Manifest detection error"));

        let err = OrchestratorError::ManifestParseError {
            path: "/path/to/file".to_string(),
            message: "invalid".to_string(),
        };
        assert!(err.to_string().contains("Failed to parse"));

        let err = OrchestratorError::RegistryError {
            package: "lodash".to_string(),
            message: "not found".to_string(),
        };
        assert!(err.to_string().contains("Failed to fetch lodash"));

        let err = OrchestratorError::WriteError {
            path: "/path/to/file".to_string(),
            message: "permission denied".to_string(),
        };
        assert!(err.to_string().contains("Failed to write"));
    }

    #[test]
    fn test_build_filter_with_pnpm_workspace_yaml() {
        let dir = TempDir::new().unwrap();

        // minimumReleaseAge を分単位で指定した pnpm-workspace.yaml を作成 (14400 = 10日)
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\nminimumReleaseAge: 14400\n",
        )
        .unwrap();

        let args = make_args_with_path(dir.path(), &[]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        // pnpm設定からmin_ageが設定されるべき (14400分 = 864000秒)
        assert!(filter.min_age.is_some());
        assert_eq!(
            filter.min_age.unwrap(),
            std::time::Duration::from_secs(14400 * 60)
        );
    }

    #[test]
    fn test_build_filter_keeps_stricter_cli_than_pnpm() {
        let dir = TempDir::new().unwrap();

        // minimumReleaseAge 付きの pnpm-workspace.yaml を作成 (10日 = 14400分)
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\nminimumReleaseAge: 14400\n",
        )
        .unwrap();

        // CLI の 2 週間をプロジェクトの 10 日に短縮しない。
        let args = make_args_with_path(dir.path(), &["--age", "2w"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        assert!(filter.min_age.is_some());
        assert_eq!(
            filter.min_age.unwrap(),
            std::time::Duration::from_secs(14 * 24 * 60 * 60)
        );
    }

    #[test]
    fn test_build_filter_bun_minimum_release_age() {
        let dir = TempDir::new().unwrap();
        // bunfig.toml に minimumReleaseAge (秒) を書く: 3日 = 259200 秒
        fs::write(
            dir.path().join("bunfig.toml"),
            "[install]\nminimumReleaseAge = 259200\n",
        )
        .unwrap();

        let args = make_args_with_path(dir.path(), &[]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        assert_eq!(
            filter.min_age.unwrap(),
            std::time::Duration::from_secs(7 * 24 * 60 * 60),
        );
    }

    #[test]
    fn test_build_filter_pnpm_and_bun_take_max() {
        let dir = TempDir::new().unwrap();
        // pnpm: 10日, bun: 3日 → max=10日
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\nminimumReleaseAge: 14400\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("bunfig.toml"),
            "[install]\nminimumReleaseAge = 259200\n",
        )
        .unwrap();

        let args = make_args_with_path(dir.path(), &[]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        assert_eq!(
            filter.min_age.unwrap(),
            std::time::Duration::from_secs(10 * 24 * 60 * 60),
            "両方ある場合はより厳しい (max) を採用"
        );
    }

    #[test]
    fn test_build_filter_with_npmrc() {
        let dir = TempDir::new().unwrap();

        // pnpmプロジェクトであることを示す pnpm-lock.yaml を作成
        fs::write(dir.path().join("pnpm-lock.yaml"), "").unwrap();

        // minimum-release-age 付きの .npmrc を作成
        fs::write(dir.path().join(".npmrc"), "minimum-release-age=10d\n").unwrap();

        let args = make_args_with_path(dir.path(), &[]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        // .npmrc からmin_ageが設定されるべき (10日)
        assert!(filter.min_age.is_some());
        assert_eq!(
            filter.min_age.unwrap(),
            std::time::Duration::from_secs(10 * 24 * 60 * 60)
        );
    }

    /// 回帰テスト (#167): `.npmrc` の minimum-release-age を解釈できないとき、Node 以外の
    /// 言語でも黙って捨てずにエラーにする (Node と同じ扱い)
    #[test]
    fn an_invalid_npmrc_age_is_an_error_for_every_language() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join(".npmrc"), "minimum-release-age=one week\n").unwrap();

        let args = make_args_with_path(dir.path(), &[]);
        let orchestrator = Orchestrator::new(args).unwrap();
        for language in [Language::Node, Language::Python, Language::Rust] {
            let result = orchestrator.resolved_age_policy_for_language(dir.path(), language);
            assert!(
                result
                    .as_ref()
                    .is_err_and(|message| message.contains(".npmrc")),
                "{language:?}: {:?}",
                result.map(|policy| policy.min_age)
            );
        }
    }

    #[test]
    fn test_build_filter_no_pnpm_no_age_falls_back_to_default() {
        let dir = TempDir::new().unwrap();

        // pnpm/bun 設定なし、CLI --age なし、global_config なし → 組み込みデフォルト (1w)
        let args = make_args_with_path(dir.path(), &[]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        assert_eq!(
            filter.min_age.unwrap(),
            crate::global_config::DEFAULT_AGE,
            "未指定時は組み込みデフォルト (1w) にフォールバック"
        );
    }

    #[test]
    fn test_build_filter_no_age_explicit_disables_when_no_project_settings() {
        let dir = TempDir::new().unwrap();

        // --no-age 指定、プロジェクト設定なし → age 制約なし
        let args = make_args_with_path(dir.path(), &["--no-age"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        assert!(
            filter.min_age.is_none(),
            "--no-age 指定 + プロジェクト設定なし → age 制約なし"
        );
    }

    #[test]
    fn test_build_filter_no_age_still_obeys_project_settings() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\nminimumReleaseAge: 14400\n",
        )
        .unwrap();

        // --no-age を指定してもプロジェクト設定が優先される
        let args = make_args_with_path(dir.path(), &["--no-age"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let filter = orchestrator.build_filter();

        assert_eq!(
            filter.min_age.unwrap(),
            std::time::Duration::from_secs(10 * 24 * 60 * 60)
        );
    }

    #[test]
    fn test_resolved_min_age_matches_build_filter_age() {
        // install フェーズ (resolved_min_age) と judge フェーズ (build_filter) の age が
        // 常に一致することを保証する。direct deps と install 後の transitive deps で
        // age ポリシーを揃えるための回帰防止テスト。
        let dir = TempDir::new().unwrap();
        let args = make_args_with_path(dir.path(), &["--age", "2w"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        assert_eq!(
            orchestrator.resolved_min_age(),
            orchestrator.build_filter().min_age
        );
    }

    #[test]
    fn test_resolved_min_age_falls_back_to_default_without_cli_age() {
        // CLI --age 未指定でも install フェーズには組み込みデフォルト (1w) が反映される。
        // 修正前は install フェーズが生の args.age=None を見ており、CLI 未指定時に
        // transitive 依存へ age が効かない不整合があった。
        let dir = TempDir::new().unwrap();
        let args = make_args_with_path(dir.path(), &[]);
        let orchestrator = Orchestrator::new(args).unwrap();
        assert_eq!(
            orchestrator.resolved_min_age(),
            Some(crate::global_config::DEFAULT_AGE)
        );
    }

    #[test]
    fn test_resolved_min_age_none_with_no_age_and_no_project_settings() {
        // --no-age 指定かつプロジェクト設定が無い場合は install フェーズも age なし。
        let dir = TempDir::new().unwrap();
        let args = make_args_with_path(dir.path(), &["--no-age"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        assert_eq!(orchestrator.resolved_min_age(), None);
    }

    #[test]
    fn test_resolved_min_age_obeys_project_settings() {
        // プロジェクト minimumReleaseAge は CLI 未指定でも install フェーズへ反映される。
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages: []\nminimumReleaseAge: 14400\n",
        )
        .unwrap();
        let args = make_args_with_path(dir.path(), &[]);
        let orchestrator = Orchestrator::new(args).unwrap();
        assert_eq!(
            orchestrator.resolved_min_age(),
            Some(std::time::Duration::from_secs(10 * 24 * 60 * 60))
        );
    }

    #[tokio::test]
    async fn test_version_cache_prevents_duplicate_fetches() {
        let args = make_args(&["depup"]);
        let orchestrator = Orchestrator::new(args).unwrap();

        // 既知のパッケージでキャッシュを事前に設定
        let cache_key = (Language::Node, "lodash".to_string());
        {
            let mut cache = orchestrator.versions.cache.lock().await;
            cache.insert(
                cache_key,
                vec![VersionInfo {
                    version: "4.17.21".to_string(),
                    released_at: Some(chrono::Utc::now()),
                    publisher: Default::default(),
                    maven_source: None,
                }],
            );
        }

        // 同じパッケージをフェッチ — ネットワークアクセスなしでキャッシュ結果を返すべき
        let adapter = orchestrator.get_adapter(Language::Node);
        let result = orchestrator.fetch_versions(&*adapter, "lodash").await;

        assert!(result.is_ok());
        let versions = result.unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].version, "4.17.21");
    }

    #[tokio::test]
    async fn test_version_cache_coalesces_concurrent_fetches() {
        let orchestrator = Orchestrator::new(make_args(&["depup"])).unwrap();
        let adapter = CountingAdapter {
            calls: AtomicUsize::new(0),
        };

        let (first, second, third) = tokio::join!(
            orchestrator.fetch_versions(&adapter, "shared-package"),
            orchestrator.fetch_versions(&adapter, "shared-package"),
            orchestrator.fetch_versions(&adapter, "shared-package")
        );

        let first = first.unwrap();
        let mut second = second.unwrap();
        let mut third = third.unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&first, &third));
        // 公開日の補完と OSV の除外は、この宣言だけに適用する。
        Arc::make_mut(&mut second)[0].released_at = None;
        Arc::make_mut(&mut third).clear();
        let cached = orchestrator
            .fetch_versions(&adapter, "shared-package")
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&first, &cached));
        assert!(cached[0].released_at.is_some());
        assert!(second[0].released_at.is_none());
        assert!(third.is_empty());
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
    }

    /// 依存をマニフェストをまたいで確かめても、結果はマニフェストの順に並び、それぞれ
    /// 自分の依存だけを持つ。準備で止めたマニフェストのエラーは、その位置に出す。
    #[tokio::test]
    async fn dependencies_checked_across_manifests_stay_with_their_manifest() {
        let dir = TempDir::new().unwrap();
        for (member, dependencies) in [
            ("a", "serde = \"1\"\nlog = \"0.4\"\n"),
            ("b", "regex = \"1\"\n"),
            ("c", "anyhow = \"1\"\n"),
        ] {
            fs::create_dir(dir.path().join(member)).unwrap();
            fs::write(
                dir.path().join(member).join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{member}\"\nversion = \"0.1.0\"\n\n[dependencies]\n{dependencies}"
                ),
            )
            .unwrap();
        }
        // b の age の設定を解釈できないので、b の依存は確かめずに止める
        fs::write(
            dir.path().join("b").join(".npmrc"),
            "minimum-release-age=one week\n",
        )
        .unwrap();
        // 除外した依存は版を取得せずに skip するので、ネットワークに触れない
        let args = make_args_with_path(
            dir.path(),
            &[
                "--dry-run",
                "--no-osv",
                "--exclude",
                "serde",
                "--exclude",
                "log",
                "--exclude",
                "regex",
                "--exclude",
                "anyhow",
            ],
        );
        let directories: Vec<_> = ["a", "b", "c"]
            .iter()
            .map(|member| dir.path().join(member))
            .collect();
        let result = Orchestrator::new(args)
            .unwrap()
            .run_directories(&directories)
            .await;

        let manifests: Vec<_> = result
            .summary
            .manifests
            .iter()
            .map(|manifest| {
                (
                    manifest
                        .path
                        .strip_prefix(dir.path())
                        .unwrap()
                        .to_path_buf(),
                    manifest
                        .results
                        .iter()
                        .map(|result| result.package_name().to_string())
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            manifests,
            [
                (
                    Path::new("a").join("Cargo.toml"),
                    vec!["log".to_string(), "serde".to_string()]
                ),
                (
                    Path::new("c").join("Cargo.toml"),
                    vec!["anyhow".to_string()]
                ),
            ]
        );
        assert!(
            matches!(
                &result.errors[..],
                [OrchestratorError::ManifestParseError { path, message }]
                    if Path::new(path).ends_with(Path::new("b").join("Cargo.toml"))
                        && message.contains(".npmrc")
            ),
            "{:?}",
            result.errors
        );
    }

    #[test]
    fn check_batches_keep_swift_manifests_apart() {
        assert_eq!(check_batches(&[]), Vec::<usize>::new());
        assert_eq!(
            check_batches(&[(Language::Rust, 3), (Language::Node, 2), (Language::Go, 0)]),
            [5]
        );
        // Swift のマニフェストは前後と並びを分け、Swift どうしも 1 つずつにする
        assert_eq!(
            check_batches(&[
                (Language::Rust, 3),
                (Language::Node, 2),
                (Language::Swift, 4),
                (Language::Swift, 1),
                (Language::Rust, 0),
                (Language::Go, 5),
                (Language::Swift, 0),
            ]),
            [5, 4, 1, 5]
        );
    }

    /// 同時に動いている数の最大値を数える
    #[derive(Default)]
    struct Gauge {
        active: AtomicUsize,
        peak: AtomicUsize,
    }

    impl Gauge {
        fn enter(&self) {
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
        }

        fn leave(&self) {
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// 2 段の確認は、前半・後半とも並列度の上限を守り、終わった順に進めても結果を入力順に返す。
    /// 前半で結果が決まった項目は後半へ進まない。
    #[tokio::test]
    async fn two_stage_checks_keep_input_order_within_the_concurrency_limit() {
        let (preparing, finishing) = (Gauge::default(), Gauge::default());
        let finished = std::sync::Mutex::new(Vec::new());
        let results = check_in_two_stages(
            (0..24_u64).collect(),
            4,
            |item| {
                let preparing = &preparing;
                async move {
                    preparing.enter();
                    // 後の項目ほど前半が早く終わる
                    tokio::time::sleep(Duration::from_millis(24 - item)).await;
                    preparing.leave();
                    if item % 3 == 0 {
                        Prepared::Done(format!("done {item}"))
                    } else {
                        Prepared::Pending(item)
                    }
                }
            },
            |item| {
                let (finishing, finished) = (&finishing, &finished);
                async move {
                    finishing.enter();
                    tokio::time::sleep(Duration::from_millis(item)).await;
                    finishing.leave();
                    finished.lock().unwrap().push(item);
                    format!("finished {item}")
                }
            },
        )
        .await;
        let expected: Vec<_> = (0..24)
            .map(|item| {
                if item % 3 == 0 {
                    format!("done {item}")
                } else {
                    format!("finished {item}")
                }
            })
            .collect();
        assert_eq!(results, expected);
        assert_eq!(preparing.peak.load(Ordering::SeqCst), 4);
        assert!(finishing.peak.load(Ordering::SeqCst) <= 4);
        let mut finished = finished.into_inner().unwrap();
        finished.sort_unstable();
        assert_eq!(
            finished,
            (0..24).filter(|item| item % 3 != 0).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn test_run_directories_with_root_included() {
        let dir = TempDir::new().unwrap();

        // ルートマニフェストを作成
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"root\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        // マニフェスト付きのサブディレクトリを作成
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(
            dir.path().join("sub").join("Cargo.toml"),
            "[package]\nname = \"sub\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        // DepupConfig::directories_with_root を使ってディレクトリリストを構築
        let config = crate::config::DepupConfig {
            directories: vec![dir.path().join("sub")],
        };
        let dirs = config.directories_with_root(dir.path());

        assert_eq!(dirs.len(), 2);

        // これらのディレクトリでオーケストレータを実行 (ドライラン、ネットワークなし)
        let args = make_args_with_path(dir.path(), &["--dry-run"]);
        let orchestrator = Orchestrator::new(args).unwrap();
        let result = orchestrator.run_directories(&dirs).await;

        // 両ディレクトリのマニフェストが検出されるべき
        // (依存関係がないので更新は0件だが、エラーもないはず)
        assert!(result.errors.is_empty());
    }
}

/// Cargo.lock の age 監査を、偽の crates.io (local-registry 形式) と実 cargo で確かめる。
///
/// 公開日は固定の基準日時からの相対で与えるので、crates.io の状態にも実行日にも依存しない。
/// cargo はテスト専用の CARGO_HOME とオフラインで起動する (利用者の設定とネットワークに触れない)
#[cfg(test)]
mod lock_age_tests;
