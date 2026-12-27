//! 同じ Cargo の解決単位 (workspace) の直接依存どうしが課す要求に合わせて、Rust の更新先を
//! 選び直す (#236)。
//!
//! judge は依存を 1 件ずつ判定するので、`gpui-base = "=0.10.0"` が `gpui-pre = "=0.3.12"` を
//! 要求していても、`gpui-pre` を最新の `0.3.13` へ上げてしまう。Cargo はこの組を解けず、
//! `--install` は単位ごと元へ戻していた。judge と Tauri の同期の後、書き込みの前に、
//! crates.io の sparse index にある公開版の依存で組を確かめ、衝突すれば依存元の新しい版を
//! 優先して、依存先の更新先を judge が許す古い版へ下げる (下げられなければ据え置く)。
//!
//! 公開版の依存 (辺) を確かめるのは、版が完全一致 (`=x.y.z`) で決まる宣言を依存元とする
//! ものだけ。範囲の要求では Cargo が実際に選ぶ版が決まらず、その版の依存も決まらない。辺には
//! 公開版の非 optional な normal / build の依存を使い、target 付きの依存も含める。dev 依存と
//! optional な依存、ほかの registry の依存は使わない。同じ crate を単位の複数の場所で宣言して
//! いれば、それらの要求も互換の系列ごとに 1 版の規則で同時に満たす。`[patch]` と `[replace]` で
//! 差し替えた crate は扱わない。推移依存どうしの衝突は Cargo の解決に任せる。

mod solver;

use super::{Orchestrator, OrchestratorError, OsvJudgeContext, judge_with_osv};
use crate::cargo_scope::{CargoMembership, CargoRoot};
use crate::domain::{
    CargoRequirementConflict, Dependency, Language, SkipReason, UpdateResult, UpdateSummary,
};
use crate::manifest::{CargoResolutionKeys, ManifestInfo, cargo_resolution_keys};
use crate::progress::Progress;
use crate::registry::{CratesIoAdapter, IndexDependencyKind, PublishedRelease};
use crate::update::{UpdateJudge, compare_dependency_versions};
use indicatif::ProgressBar;
use semver::{Op, Version, VersionReq};
use solver::{Choice, Declaration, Edge, Outcome, Problem, exact_version, same_release};
use std::cmp::Ordering;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 宣言 1 件について、judge に古い更新先を選ばせる回数の上限
const MAX_LOWERED_CHOICES: usize = 16;

/// 組の探索で試す選択肢の数の上限
const SEARCH_BUDGET: usize = 100_000;

/// crate (小文字) → sparse index に載った各版の依存。取得できなかったときは理由
type Releases = BTreeMap<String, Arc<Result<Vec<PublishedRelease>, String>>>;

/// 選び直した結果 (site の番号, 新しい結果, OSV の照会で積んだ警告)
type Change = (usize, UpdateResult, Vec<OrchestratorError>);

/// Cargo の解決単位 (workspace のルート) → その単位のマニフェストと、そこにある宣言 (site の番号)
type Units = BTreeMap<PathBuf, (BTreeSet<PathBuf>, Vec<usize>)>;

/// summary の Rust の結果 1 件 (crates.io の版を宣言した依存)
struct Site {
    /// summary.manifests の番号
    manifest: usize,
    /// その manifest の results の番号
    result: usize,
    /// 実パッケージ名 (小文字)
    package: String,
    dependency: Dependency,
    /// 今の要求
    current: VersionReq,
    /// judge の更新先と、そのとき書く要求 (更新しない宣言は `None`)
    candidate: Option<(String, VersionReq)>,
}

impl Site {
    fn requirements(&self) -> impl Iterator<Item = &VersionReq> {
        std::iter::once(&self.current).chain(self.candidate.as_ref().map(|(_, req)| req))
    }
}

/// 宣言の選択肢に対応する、結果への反映のしかた
enum Payload {
    /// judge の結果のまま
    Original,
    /// judge に選び直させた古い更新先 (OSV の照会で積んだ警告も持つ)
    Lowered {
        result: Box<UpdateResult>,
        warnings: Vec<OrchestratorError>,
    },
    /// 今の要求に据え置く
    Hold,
}

/// 解決単位 1 つで、どの宣言が解決に効くかを決める情報
struct Unit {
    /// マニフェストごとの依存キー
    keys: BTreeMap<PathBuf, CargoResolutionKeys>,
    /// 単位のどこかが `workspace = true` で継承した依存キー
    inherited: BTreeSet<String>,
    /// workspace のルートの `[patch]` / `[replace]` で差し替えた crate (小文字)
    patched: BTreeSet<String>,
    /// lock にある crates.io の crate (小文字) の版。yank 済みでも lock にあれば選ばれる
    locked: BTreeMap<String, BTreeSet<String>>,
}

impl Unit {
    /// `root` の workspace と、そのマニフェスト。読めないマニフェストがあれば `None`
    /// (どの宣言が効くかを決められない)
    fn read(root: &Path, manifests: &BTreeSet<PathBuf>) -> Option<Self> {
        let read_keys = |path: &Path| {
            std::fs::read_to_string(path)
                .ok()
                .and_then(|content| cargo_resolution_keys(&content))
        };
        let mut keys = BTreeMap::new();
        for path in manifests {
            keys.insert(path.clone(), read_keys(path)?);
        }
        let root_keys = read_keys(&root.join("Cargo.toml"))?;
        let inherited = keys
            .values()
            .chain([&root_keys])
            .flat_map(|keys| keys.inherited.iter().cloned())
            .collect();
        let locked = crate::manifest::read_registry_entries(&root.join("Cargo.lock"))
            .into_iter()
            .map(|(name, versions)| (name.to_ascii_lowercase(), versions.into_iter().collect()))
            .collect();
        Some(Self {
            keys,
            inherited,
            patched: root_keys.patched,
            locked,
        })
    }

    /// 宣言が解決に効くか。`[workspace.dependencies]` の宣言は、単位のどこかが継承したときだけ効く
    fn resolves(&self, manifest: &Path, key: &str) -> bool {
        self.keys.get(manifest).is_some_and(|keys| {
            keys.own.contains(key) || (keys.workspace.contains(key) && self.inherited.contains(key))
        })
    }
}

impl Orchestrator {
    /// judge と Tauri の同期の後、同じ Cargo の解決単位の直接依存どうしが課す要求に合わせて、
    /// Rust の更新先を選び直す。dry-run・通常実行・`--install` で同じ結果になる
    pub(super) async fn align_cargo_requirements(
        &self,
        manifests: &[ManifestInfo],
        membership: &CargoMembership<'_>,
        progress: &mut Progress,
        summary: &mut UpdateSummary,
        errors: &mut Vec<OrchestratorError>,
    ) {
        let sites = collect_sites(summary);
        if !sites.iter().any(|site| site.candidate.is_some()) {
            return;
        }
        let adapter = self.crates_io_adapter();
        let mut releases = Releases::new();
        let alignment = Alignment {
            orchestrator: self,
            manifests,
            summary,
            sites: &sites,
            adapter: &adapter,
            bar: None,
        };
        // 依存元になりうる宣言 (完全一致の要求) の公開版の依存を先に取る。直接依存どうしに辺が
        // 無く、同じ crate の宣言どうしも食い違いえなければ、Cargo の workspace の判定
        // (cargo locate-project) もせずに終える
        let dependents = sites
            .iter()
            .filter(|site| site.requirements().any(|req| exact_version(req).is_some()))
            .map(|site| site.package.clone());
        alignment.fetch_releases(dependents, &mut releases).await;
        if !alignment.linked(&releases) {
            return;
        }

        progress.spinner("Checking Cargo requirements...");
        let bar = progress.bar();
        let alignment = Alignment {
            bar: bar.as_ref(),
            ..alignment
        };
        let mut changes = Vec::new();
        for (root, (paths, members)) in alignment.units(membership) {
            if !members.is_empty() {
                changes.extend(
                    alignment
                        .align_unit(&mut releases, &root, &paths, &members)
                        .await,
                );
            }
        }
        progress.finish_and_clear();

        let mut touched = BTreeSet::new();
        for (site, result, warnings) in changes {
            let site = &sites[site];
            for warning in warnings {
                let message = warning.to_string();
                if !errors.iter().any(|error| error.to_string() == message) {
                    errors.push(warning);
                }
            }
            summary.manifests[site.manifest].results[site.result] = result;
            touched.insert(site.manifest);
        }
        for index in touched {
            let manifest = &mut summary.manifests[index];
            manifest.modified = manifest.results.iter().any(UpdateResult::is_update);
        }
    }
}

/// 実行 1 回の要求の確認で共有する入力
#[derive(Clone, Copy)]
struct Alignment<'a> {
    orchestrator: &'a Orchestrator,
    manifests: &'a [ManifestInfo],
    summary: &'a UpdateSummary,
    sites: &'a [Site],
    adapter: &'a CratesIoAdapter,
    /// 進捗の表示。OSV の照会の詳細を、表示と混ぜずに出す
    bar: Option<&'a ProgressBar>,
}

impl Alignment<'_> {
    /// 実行の直接依存のどれかが別の直接依存へ公開版の辺を持つか、上限のある要求とともに
    /// 複数の場所で宣言した crate を更新するか。どちらも無ければ、組は今と同じく解ける
    fn linked(&self, releases: &Releases) -> bool {
        let declared: BTreeSet<String> =
            self.sites.iter().map(|site| site.package.clone()).collect();
        let edged = self.sites.iter().any(|site| {
            site.requirements()
                .filter_map(exact_version)
                .any(|version| {
                    edges(releases, &site.package, &version, &declared)
                        .is_some_and(|edges| !edges.is_empty())
                })
        });
        let shared = shared_bounded(
            self.sites
                .iter()
                .map(|site| (site.package.as_str(), site.requirements().any(bounded))),
        );
        edged
            || self
                .sites
                .iter()
                .any(|site| site.candidate.is_some() && shared.contains(&site.package))
    }

    /// Cargo が決めた解決単位ごとの、マニフェスト (依存を宣言しないメンバーも含める。
    /// `workspace = true` の継承の判定に使う) と宣言。Cargo が単位を決められないマニフェストの
    /// 宣言は、どの宣言と一緒に解決されるか分からないので外す
    fn units(&self, membership: &CargoMembership<'_>) -> Units {
        let roots = membership.roots();
        let root_of = |path: &Path| match roots.get(membership.identity(path)) {
            Some(CargoRoot::Known(root)) => Some(root.clone()),
            _ => None,
        };
        let mut units = Units::new();
        for info in self
            .manifests
            .iter()
            .filter(|info| info.language == Language::Rust)
        {
            if let Some(root) = root_of(&info.path) {
                units.entry(root).or_default().0.insert(info.path.clone());
            }
        }
        for (index, site) in self.sites.iter().enumerate() {
            let path = &self.summary.manifests[site.manifest].path;
            if let Some(root) = root_of(path) {
                let (paths, members) = units.entry(root).or_default();
                paths.insert(path.clone());
                members.push(index);
            }
        }
        units
    }

    /// 解決単位 1 つの組を確かめ、選び直した結果を返す
    async fn align_unit(
        &self,
        releases: &mut Releases,
        root: &Path,
        paths: &BTreeSet<PathBuf>,
        members: &[usize],
    ) -> Vec<Change> {
        let Some(unit) = Unit::read(root, paths) else {
            return Vec::new();
        };
        let sites = self.sites;
        let path_of = |site: &Site| &self.summary.manifests[site.manifest].path;
        let effective: Vec<usize> = members
            .iter()
            .copied()
            .filter(|&index| {
                let site = &sites[index];
                unit.resolves(path_of(site), site.dependency.manifest_name())
                    && !unit.patched.contains(&site.package)
            })
            .collect();
        if !effective
            .iter()
            .any(|&index| sites[index].candidate.is_some())
        {
            return Vec::new();
        }
        let targets: BTreeSet<String> = effective
            .iter()
            .map(|&index| sites[index].package.clone())
            .collect();
        // 要求 1 つの選択肢。完全一致の要求には、その公開版が単位の直接依存に課す要求を付ける。
        // 公開版の依存を確かめられなければ `None`
        let choice = |releases: &Releases, site: &Site, requirement: &VersionReq| {
            let edges = match exact_version(requirement) {
                Some(version) => edges(releases, &site.package, &version, &targets)?,
                None => Vec::new(),
            };
            Some(Choice::new(requirement.clone(), edges))
        };

        // 今の要求と judge の結果。公開版の依存を確かめられない版は、辺の無い版として扱う
        // (確かめられないことを理由に更新先を下げない)
        let mut problem = Problem::default();
        let mut payloads: Vec<Vec<Payload>> = Vec::new();
        for &index in &effective {
            let site = &sites[index];
            let known = |requirement: &VersionReq| {
                choice(releases, site, requirement)
                    .unwrap_or_else(|| Choice::new(requirement.clone(), Vec::new()))
            };
            let current = known(&site.current);
            let first = site
                .candidate
                .as_ref()
                .map_or_else(|| current.clone(), |(_, requirement)| known(requirement));
            problem.declarations.push(Declaration {
                package: site.package.clone(),
                display: site.dependency.name.clone(),
                manifest: self.manifest_label(path_of(site)),
                current,
                choices: vec![first],
            });
            payloads.push(vec![Payload::Original]);
        }
        self.load_universes(releases, &unit, &mut problem).await;
        let Some(mut component) = problem
            .solver()
            .conflicts
            .filter(|conflicts| !conflicts.is_empty())
        else {
            return Vec::new();
        };

        // 衝突した crate から、依存元 (完全一致の要求で辺を持つ宣言) の選択肢を広げる。
        // 依存元の古い版が別の crate に要求を課せば、その crate も組に入れる
        let mut context = JudgeContext::default();
        let mut expanded = vec![false; effective.len()];
        loop {
            let mut grew = false;
            for position in 0..effective.len() {
                let site = &sites[effective[position]];
                let declaration = &problem.declarations[position];
                let touches = component.contains(&declaration.package)
                    || choices_of(declaration)
                        .flat_map(|choice| &choice.edges)
                        .any(|edge| component.contains(&edge.package));
                if expanded[position]
                    || site.candidate.is_none()
                    || !touches
                    || !is_dependent(declaration)
                {
                    continue;
                }
                expanded[position] = true;
                grew = true;
                for (requirement, result, warnings) in
                    self.lowered_choices(&mut context, site, &|_| true).await
                {
                    if let Some(choice) = choice(releases, site, &requirement) {
                        problem.declarations[position].choices.push(choice);
                        payloads[position].push(Payload::Lowered {
                            result: Box::new(result),
                            warnings,
                        });
                    }
                }
                self.push_hold(site, &mut problem, &mut payloads, position);
                let declaration = &problem.declarations[position];
                component.insert(declaration.package.clone());
                component.extend(
                    choices_of(declaration)
                        .flat_map(|choice| &choice.edges)
                        .map(|edge| edge.package.clone()),
                );
            }
            if !grew {
                break;
            }
        }
        // 依存先は、単位のほかの宣言が課しうる要求に合う版だけを選択肢にする (どの要求にも
        // 合わない古い版へ下げても、衝突は解けない)
        for position in 0..effective.len() {
            let site = &sites[effective[position]];
            if expanded[position]
                || site.candidate.is_none()
                || !component.contains(&problem.declarations[position].package)
            {
                continue;
            }
            let demanded = demanded_requirements(&problem, position);
            let keep = |version: &Version| {
                demanded
                    .iter()
                    .any(|requirement| requirement.matches(version))
            };
            for (requirement, result, warnings) in
                self.lowered_choices(&mut context, site, &keep).await
            {
                if let Some(choice) = choice(releases, site, &requirement) {
                    problem.declarations[position].choices.push(choice);
                    payloads[position].push(Payload::Lowered {
                        result: Box::new(result),
                        warnings,
                    });
                }
            }
            self.push_hold(site, &mut problem, &mut payloads, position);
        }
        self.load_universes(releases, &unit, &mut problem).await;

        let mut solver = problem.solver();
        let Outcome::Solved(solution) = solver.solve(SEARCH_BUDGET) else {
            return Vec::new();
        };
        let mut changes = Vec::new();
        for (position, &selected) in solution.iter().enumerate() {
            if selected == 0 {
                continue;
            }
            let site = &sites[effective[position]];
            let Some((candidate, _)) = &site.candidate else {
                continue;
            };
            let conflict = CargoRequirementConflict {
                candidate: candidate.clone(),
                requirements: solver.explain(position),
            };
            match std::mem::replace(&mut payloads[position][selected], Payload::Original) {
                Payload::Lowered { result, warnings } => changes.push((
                    effective[position],
                    (*result).with_cargo_requirement(conflict),
                    warnings,
                )),
                Payload::Hold => changes.push((
                    effective[position],
                    UpdateResult::skip(
                        site.dependency.clone(),
                        SkipReason::CargoRequirement(conflict),
                    ),
                    Vec::new(),
                )),
                Payload::Original => {}
            }
        }
        changes
    }

    /// 今の要求に据え置く選択肢を最後に足す。Tauri の tauri crate は、npm 側と揃えた
    /// major.minor から外れる据え置きをしない
    fn push_hold(
        &self,
        site: &Site,
        problem: &mut Problem,
        payloads: &mut [Vec<Payload>],
        position: usize,
    ) {
        if let Some(series) = self.tauri_series(site)
            && crate::tauri_sync::extract_major_minor(site.dependency.version()) != Some(series)
        {
            return;
        }
        let declaration = &mut problem.declarations[position];
        declaration.choices.push(declaration.current.clone());
        payloads[position].push(Payload::Hold);
    }

    /// Tauri のプロジェクトの tauri crate なら、同期で揃えた major.minor (judge の更新先の系列)
    fn tauri_series(&self, site: &Site) -> Option<(u32, u32)> {
        if site.dependency.name != crate::tauri_sync::TAURI_CRATE {
            return None;
        }
        let path = &self.summary.manifests[site.manifest].path;
        let info = self.manifests.iter().find(|info| &info.path == path)?;
        super::tauri_project_directory(info, self.manifests)?;
        let (candidate, _) = site.candidate.as_ref()?;
        crate::tauri_sync::extract_major_minor(candidate)
    }

    /// judge の更新先より古い版を、judge (OSV が有効なら照会も) が選ぶ順に、書く要求と一緒に
    /// 返す。`keep` に合わない版は、今の版より新しくても選ばせない
    async fn lowered_choices(
        &self,
        context: &mut JudgeContext,
        site: &Site,
        keep: &dyn Fn(&Version) -> bool,
    ) -> Vec<(VersionReq, UpdateResult, Vec<OrchestratorError>)> {
        let Some((candidate, _)) = &site.candidate else {
            return Vec::new();
        };
        let orchestrator = self.orchestrator;
        let dependency = &site.dependency;
        let tauri = self.tauri_series(site);
        let Ok(versions) = orchestrator
            .fetch_versions(self.adapter, &dependency.name)
            .await
        else {
            return Vec::new();
        };
        let baseline = context.osv_baseline(self, site).await.map(str::to_string);
        let Some(judge) = context.judge(self, site.manifest) else {
            return Vec::new();
        };
        let current = dependency.version();
        let mut bound = candidate.clone();
        let mut lowered = Vec::new();
        while lowered.len() < MAX_LOWERED_CHOICES {
            let allowed: Vec<_> = versions
                .iter()
                .filter(|info| {
                    compare_dependency_versions(dependency, &info.version, &bound) == Ordering::Less
                })
                .filter(|info| {
                    // 今の版以下は、judge が「最新」と判定するために残す
                    compare_dependency_versions(dependency, &info.version, current)
                        != Ordering::Greater
                        || Version::parse(&info.version).is_ok_and(|version| {
                            keep(&version)
                                && tauri.is_none_or(|(major, minor)| {
                                    (version.major, version.minor)
                                        == (u64::from(major), u64::from(minor))
                                })
                        })
                })
                .cloned()
                .collect();
            let mut warnings = Vec::new();
            let result = match (
                orchestrator.osv_checker.as_ref(),
                Language::Rust.osv_ecosystem(),
            ) {
                (Some(checker), Some(ecosystem)) => {
                    let mut osv = OsvJudgeContext {
                        checker,
                        ecosystem,
                        bar: self.bar,
                        warnings: &mut warnings,
                        baseline: baseline.as_deref(),
                    };
                    match judge_with_osv(
                        orchestrator,
                        self.adapter,
                        judge,
                        dependency,
                        allowed,
                        None,
                        &mut osv,
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => break,
                    }
                }
                _ => judge.judge(dependency, &allowed),
            };
            let UpdateResult::Update { new_version, .. } = &result else {
                break;
            };
            if compare_dependency_versions(dependency, new_version, &bound) != Ordering::Less {
                break;
            }
            bound = new_version.clone();
            let Some(requirement) = dependency
                .version_spec
                .try_format_updated(Language::Rust.manifest_version(new_version))
                .and_then(|raw| VersionReq::parse(&raw).ok())
            else {
                continue;
            };
            lowered.push((requirement, result, warnings));
        }
        lowered
    }

    /// 要求を確かめる crate の版の全体を読み込む。宣言の選択肢が辺で要求を課す crate と、
    /// 単位の複数の場所で、上限のある要求とともに宣言した crate
    async fn load_universes(&self, releases: &mut Releases, unit: &Unit, problem: &mut Problem) {
        let edged = problem
            .declarations
            .iter()
            .flat_map(choices_of)
            .flat_map(|choice| &choice.edges)
            .map(|edge| edge.package.clone());
        let shared = shared_bounded(problem.declarations.iter().map(|declaration| {
            (
                declaration.package.as_str(),
                choices_of(declaration).any(|choice| bounded(&choice.requirement)),
            )
        }));
        let wanted: BTreeSet<String> = edged
            .chain(shared)
            .filter(|package| !problem.universes.contains_key(package))
            .collect();
        self.fetch_releases(wanted.iter().cloned(), releases).await;
        for package in wanted {
            let Some(Ok(list)) = releases.get(&package).map(|result| result.as_ref()) else {
                continue;
            };
            let locked = unit.locked.get(&package);
            let versions = list
                .iter()
                .filter(|release| {
                    !release.yanked
                        || locked.is_some_and(|locked| locked.contains(&release.version))
                })
                .filter_map(|release| Version::parse(&release.version).ok())
                .collect();
            problem.universes.insert(package, versions);
        }
    }

    /// まだ取っていない crate の公開版の依存を並列に取る (実行全体のキャッシュを通す)
    async fn fetch_releases(
        &self,
        packages: impl IntoIterator<Item = String>,
        releases: &mut Releases,
    ) {
        let missing: BTreeSet<String> = packages
            .into_iter()
            .filter(|package| !releases.contains_key(package))
            .collect();
        let fetched = futures::future::join_all(missing.iter().map(|package| {
            self.orchestrator
                .versions
                .published_releases(self.adapter, package)
        }))
        .await;
        releases.extend(missing.into_iter().zip(fetched));
    }

    /// 説明に出すマニフェストのパス。実行のルートからの相対パスを `/` でつなぐ (OS によらず
    /// 同じ表記にする。workspace のメンバーのパスは `crates/a` のような区切りのまま組み立てる
    /// ので、そのまま表示すると Windows では区切りが混ざる)。ルートの外なら絶対パス
    fn manifest_label(&self, path: &Path) -> String {
        match path.strip_prefix(&self.orchestrator.args.path) {
            Ok(relative) if !relative.as_os_str().is_empty() => relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/"),
            _ => crate::user_path::display(path).to_string(),
        }
    }
}

/// マニフェストごとの judge と OSV の基準版 (lock の版)。必要になった分だけ作る
#[derive(Default)]
struct JudgeContext {
    judges: BTreeMap<usize, Option<UpdateJudge>>,
    baselines: BTreeMap<usize, BTreeMap<String, String>>,
}

impl JudgeContext {
    /// check の段と同じ条件 (フィルタ・age・基準時刻) の judge
    fn judge(&mut self, alignment: &Alignment<'_>, manifest: usize) -> Option<&UpdateJudge> {
        let orchestrator = alignment.orchestrator;
        self.judges
            .entry(manifest)
            .or_insert_with(|| {
                let path = &alignment.summary.manifests[manifest].path;
                let dir = path.parent().unwrap_or(&orchestrator.args.path);
                orchestrator
                    .manifest_filter(dir, Language::Rust)
                    .ok()
                    .map(|(filter, _, _)| UpdateJudge::with_time(filter, orchestrator.evaluated_at))
            })
            .as_ref()
    }

    /// check の段と同じ、lock にある版を基準にした OSV の照会の基準版
    async fn osv_baseline<'s>(
        &'s mut self,
        alignment: &Alignment<'_>,
        site: &Site,
    ) -> Option<&'s str> {
        let baselines = match self.baselines.entry(site.manifest) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let manifest = &alignment.summary.manifests[site.manifest];
                let baselines = match alignment
                    .manifests
                    .iter()
                    .find(|info| info.path == manifest.path)
                {
                    Some(info) => {
                        let dependencies: Vec<Dependency> = manifest
                            .results
                            .iter()
                            .map(|result| result.dependency().clone())
                            .collect();
                        alignment
                            .orchestrator
                            .osv_baselines(info, &dependencies)
                            .await
                    }
                    None => BTreeMap::new(),
                };
                entry.insert(baselines)
            }
        };
        baselines
            .get(site.dependency.manifest_name())
            .map(String::as_str)
    }
}

/// summary の Rust の結果から、crates.io の版を宣言した依存を集める
fn collect_sites(summary: &UpdateSummary) -> Vec<Site> {
    let mut sites = Vec::new();
    for (manifest_index, manifest) in summary.manifests.iter().enumerate() {
        if manifest.language != Language::Rust {
            continue;
        }
        for (result_index, result) in manifest.results.iter().enumerate() {
            let dependency = result.dependency();
            if dependency.is_git() {
                continue;
            }
            let Ok(current) = VersionReq::parse(&dependency.version_spec.raw) else {
                continue;
            };
            let candidate = match result {
                UpdateResult::Update {
                    new_version,
                    write_error: None,
                    cancellation: None,
                    ..
                } => {
                    // writer と同じ書式で、更新後に書く要求を作る
                    let Some(requirement) = dependency
                        .version_spec
                        .try_format_updated(Language::Rust.manifest_version(new_version))
                        .and_then(|raw| VersionReq::parse(&raw).ok())
                    else {
                        continue;
                    };
                    Some((new_version.clone(), requirement))
                }
                UpdateResult::Update { .. } => continue,
                UpdateResult::Skip { .. } => None,
            };
            sites.push(Site {
                manifest: manifest_index,
                result: result_index,
                package: dependency.name.to_ascii_lowercase(),
                dependency: dependency.clone(),
                current,
                candidate,
            });
        }
    }
    sites
}

/// `package` の `version` の公開版が、`targets` の crate に課す要求。index を取れない・
/// その版が index に無いときは `None` (依存が無いとは区別する)
fn edges(
    releases: &Releases,
    package: &str,
    version: &Version,
    targets: &BTreeSet<String>,
) -> Option<Vec<Edge>> {
    let Ok(list) = releases.get(package)?.as_ref() else {
        return None;
    };
    let release = list.iter().find(|release| {
        Version::parse(&release.version).is_ok_and(|published| same_release(&published, version))
    })?;
    Some(
        release
            .dependencies
            .iter()
            .filter(|dependency| {
                !dependency.optional
                    && dependency.kind != IndexDependencyKind::Dev
                    && dependency.same_registry
            })
            .filter_map(|dependency| {
                let target = dependency.package.to_ascii_lowercase();
                if target == package || !targets.contains(&target) {
                    return None;
                }
                // Cargo が読めない要求は、確かめずに外す
                let requirement = VersionReq::parse(&dependency.requirement).ok()?;
                Some(Edge {
                    package: target,
                    display: dependency.package.clone(),
                    requirement,
                })
            })
            .collect(),
    )
}

/// 宣言の選択肢と今の要求
fn choices_of(declaration: &Declaration) -> impl Iterator<Item = &Choice> {
    declaration
        .choices
        .iter()
        .chain(std::iter::once(&declaration.current))
}

/// 今の要求か judge の結果が、単位の別の直接依存へ辺を持つ宣言 (依存元)
fn is_dependent(declaration: &Declaration) -> bool {
    choices_of(declaration).any(|choice| !choice.edges.is_empty())
}

/// 宣言 `position` の crate に、ほかの宣言 (同じ crate の別の宣言と、依存元の全選択肢の辺) が
/// 課しうる要求
fn demanded_requirements(problem: &Problem, position: usize) -> Vec<VersionReq> {
    let package = &problem.declarations[position].package;
    let mut requirements = Vec::new();
    for (index, declaration) in problem.declarations.iter().enumerate() {
        if index == position {
            continue;
        }
        for choice in choices_of(declaration) {
            if &declaration.package == package {
                requirements.push(choice.requirement.clone());
            }
            requirements.extend(
                choice
                    .edges
                    .iter()
                    .filter(|edge| &edge.package == package)
                    .map(|edge| edge.requirement.clone()),
            );
        }
    }
    requirements
}

/// 要求が上限を書く比較 (`=`・`~`・`<`・`<=`・ワイルドカード) を含むか。`^` と `>`・`>=`
/// だけの要求は互換の系列の終わりまで許すので、同じ crate の宣言どうしで食い違わない
/// (どの宣言も、いちばん新しい宣言の版を許す)
fn bounded(requirement: &VersionReq) -> bool {
    requirement.comparators.iter().any(|comparator| {
        matches!(
            comparator.op,
            Op::Exact | Op::Tilde | Op::Less | Op::LessEq | Op::Wildcard
        )
    })
}

/// (crate, 上限のある要求を持つか) の並びから、2 か所以上で宣言し、どれかが上限のある要求を
/// 持つ crate を返す
fn shared_bounded<'a>(declarations: impl IntoIterator<Item = (&'a str, bool)>) -> BTreeSet<String> {
    let mut seen: BTreeMap<&str, (usize, bool)> = BTreeMap::new();
    for (package, bounded) in declarations {
        let (count, any_bounded) = seen.entry(package).or_default();
        *count += 1;
        *any_bounded |= bounded;
    }
    seen.into_iter()
        .filter(|(_, (count, bounded))| *count > 1 && *bounded)
        .map(|(package, _)| package.to_string())
        .collect()
}

#[cfg(test)]
mod tests;
