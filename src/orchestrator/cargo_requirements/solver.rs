//! Cargo の直接依存どうしの要求を同時に満たす、宣言の組を探す計算 (#236)。
//!
//! 通信も実行環境も使わない。Cargo は同じ source の同じ crate について、semver 互換の
//! 系列 ([`crate::cargo_rollback::series`]) ごとに 1 版しか lock に置けず、系列が違えば
//! 共存させる。各宣言の選択肢 (judge が許す更新先を新しい順に並べ、最後に今の要求) から、
//! 全 crate への要求をこの規則で同時に満たす組を、依存元を先に、新しい選択肢を優先して探す。

use crate::cargo_rollback::series::{SemverSeries, version_series};
use semver::{BuildMetadata, Op, Version, VersionReq};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// crate 1 つの要求を満たせるかを確かめるときに試す、系列への割り当ての数の上限
const SATISFIABILITY_BUDGET: usize = 10_000;

/// 公開版 1 つが、同じ単位の別の直接依存に課す要求
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Edge {
    /// 依存先の実パッケージ名 (小文字)
    pub package: String,
    /// 表示用の依存先の名前
    pub display: String,
    pub requirement: VersionReq,
}

/// 宣言の選択肢 1 つ
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Choice {
    /// マニフェストに書く要求
    pub requirement: VersionReq,
    /// 要求が完全一致で決める版。この版の公開版の依存が `edges`
    pub exact: Option<Version>,
    /// `exact` の公開版が、同じ単位の直接依存に課す要求
    pub edges: Vec<Edge>,
}

impl Choice {
    /// `requirement` を書く選択肢。完全一致の要求なら、その版の公開版の依存を `edges` に渡す
    pub fn new(requirement: VersionReq, edges: Vec<Edge>) -> Self {
        Self {
            exact: exact_version(&requirement),
            requirement,
            edges,
        }
    }
}

/// 直接依存の宣言 1 件
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Declaration {
    /// 実パッケージ名 (小文字)
    pub package: String,
    /// 表示用の実パッケージ名
    pub display: String,
    /// 表示用のマニフェストのパス
    pub manifest: String,
    /// 今の要求 (実行前のマニフェストの状態)
    pub current: Choice,
    /// 好ましい順の選択肢。先頭は judge の結果で、更新しない宣言は今の要求だけを持つ
    pub choices: Vec<Choice>,
}

/// 探索の結果
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// 先頭の選択肢の組が、新しい衝突を起こさない
    Consistent,
    /// 要求を満たす組 (宣言ごとの選択肢の番号)
    Solved(Vec<usize>),
    /// 新しい衝突があり、どの組でも満たせない
    Unsolvable,
    /// 確かめる手数の上限に達し、衝突か解かを決められない
    Unverified,
}

/// 同じ Cargo の解決単位の宣言と、要求を確かめる crate の版の全体
#[derive(Debug, Clone, Default)]
pub(crate) struct Problem {
    pub declarations: Vec<Declaration>,
    /// crate (小文字) ごとの、lock に置ける版 (yank 済みは lock にある版だけ)。
    /// 載っていない crate への要求は確かめない
    pub universes: BTreeMap<String, Vec<Version>>,
}

/// 割り当てた選択肢が crate 1 つに課す要求 1 件
#[derive(Clone, Copy)]
struct Demand<'a> {
    /// 要求を課す宣言の番号
    declaration: usize,
    choice: &'a Choice,
    /// 公開版の依存なら、その辺 (`None` は宣言自身の要求)
    edge: Option<&'a Edge>,
}

impl<'a> Demand<'a> {
    fn requirement(&self) -> &'a VersionReq {
        self.edge
            .map_or(&self.choice.requirement, |edge| &edge.requirement)
    }
}

/// 公開版の集合が変わらない間だけ、その crate の要求と各版の一致結果を共有する。
#[derive(Default)]
struct Constraints<'a> {
    versions: Option<&'a [Version]>,
    demands: Vec<Demand<'a>>,
    matches: HashMap<&'a VersionReq, Vec<bool>>,
    /// 探索全体で組を覚えると予算に比例して増えるため、直前の 1 組だけを残す。
    last: Option<(Vec<&'a VersionReq>, Option<bool>)>,
}

impl<'a> Constraints<'a> {
    fn satisfied(&mut self) -> Option<bool> {
        if let Some((requirements, result)) = &self.last
            && self
                .demands
                .iter()
                .map(Demand::requirement)
                .eq(requirements.iter().copied())
        {
            return *result;
        }
        let requirements: Vec<_> = self.demands.iter().map(Demand::requirement).collect();
        let result = self.holds(&requirements);
        self.last = Some((requirements, result));
        result
    }

    fn holds(&mut self, requirements: &[&'a VersionReq]) -> Option<bool> {
        match self.versions {
            Some(versions) => satisfiable(versions, requirements, &mut self.matches),
            None => Some(true),
        }
    }
}

/// 候補を広げたら公開版の集合も変わりうるので、問題を借用する間だけ使う (#405)。
pub(super) struct Solver<'a> {
    problem: &'a Problem,
    packages: BTreeMap<&'a str, Constraints<'a>>,
    /// 先頭の選択肢で新しく生じる衝突。初期判定の手数が尽きたら None。
    pub(super) conflicts: Option<BTreeSet<String>>,
}

impl Problem {
    pub(super) fn solver(&self) -> Solver<'_> {
        // 版が分からない crate の要求も、衝突の説明には使う。
        let mut packages = BTreeMap::<&str, Constraints<'_>>::new();
        for declaration in &self.declarations {
            packages.entry(&declaration.package).or_default();
        }
        for (name, versions) in &self.universes {
            packages.entry(name).or_default().versions = Some(versions);
        }
        let mut solver = Solver {
            problem: self,
            packages,
            conflicts: None,
        };
        // 元からの衝突も先頭の組の判定までは数える。64 件を超えたときの扱いを保つため。
        if let Some(existing) =
            solver.unsatisfied(self.declarations.iter().map(|d| Some(&d.current)))
            && let Some(mut first) =
                solver.unsatisfied(self.declarations.iter().map(|d| d.choices.first()))
        {
            first.retain(|package| !existing.contains(package));
            solver
                .packages
                .retain(|package, _| !existing.contains(*package));
            solver.conflicts = Some(first);
        }
        solver
    }

    /// 探索の順序。選択肢が 1 つの宣言 (固定の制約) を先に置き、残りは依存元から
    /// 依存先へ (公開版の依存の向きの位相順、同じ順位は crate 名の順) 並べる。
    /// 依存元の新しい版を優先し、依存先をそれに合わせて選び直す
    fn order(&self) -> Vec<usize> {
        let packages: BTreeSet<&str> = self
            .declarations
            .iter()
            .map(|declaration| declaration.package.as_str())
            .collect();
        let mut successors: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for declaration in &self.declarations {
            for edge in declaration
                .choices
                .iter()
                .chain([&declaration.current])
                .flat_map(|choice| &choice.edges)
            {
                if edge.package != declaration.package && packages.contains(edge.package.as_str()) {
                    successors
                        .entry(declaration.package.as_str())
                        .or_default()
                        .insert(edge.package.as_str());
                }
            }
        }
        let mut indegree: BTreeMap<&str, usize> =
            packages.iter().map(|package| (*package, 0)).collect();
        for targets in successors.values() {
            for target in targets {
                *indegree.get_mut(target).expect("辺の先は宣言した crate") += 1;
            }
        }
        let mut ready: BTreeSet<&str> = indegree
            .iter()
            .filter(|(_, degree)| **degree == 0)
            .map(|(package, _)| *package)
            .collect();
        let mut rank: BTreeMap<&str, usize> = BTreeMap::new();
        while let Some(package) = ready.pop_first() {
            rank.insert(package, rank.len());
            for target in successors.get(package).into_iter().flatten() {
                let degree = indegree.get_mut(target).expect("辺の先は宣言した crate");
                *degree -= 1;
                if *degree == 0 {
                    ready.insert(target);
                }
            }
        }
        // 循環した crate は名前の順に後ろへ置く
        for package in &packages {
            let next = rank.len();
            rank.entry(package).or_insert(next);
        }
        let mut order: Vec<usize> = (0..self.declarations.len()).collect();
        order.sort_by_key(|&index| {
            let declaration = &self.declarations[index];
            (
                declaration.choices.len() > 1,
                rank[declaration.package.as_str()],
                index,
            )
        });
        order
    }

    /// 要求 1 件の説明 (`gpui-base 0.10.0 requires gpui-pre =0.3.12` /
    /// `Cargo.toml declares gpui-pre =0.3.9`)
    fn statement(&self, demand: &Demand<'_>) -> String {
        let declaration = &self.declarations[demand.declaration];
        match demand.edge {
            None => format!(
                "{} declares {} {}",
                declaration.manifest, declaration.display, demand.choice.requirement
            ),
            Some(edge) => format!(
                "{} {} requires {} {}",
                declaration.display,
                demand.choice.exact.as_ref().map_or_else(
                    || demand.choice.requirement.to_string(),
                    ToString::to_string
                ),
                edge.display,
                edge.requirement
            ),
        }
    }
}

impl<'a> Solver<'a> {
    /// 探索の順が宣言順と異なる場合も、ビット位置と理由文は元の宣言順に保つ。
    /// 同じ宣言から同じ crate に複数の辺があるときは記載順に追加する。
    fn assign(&mut self, index: usize, choice: &'a Choice) {
        let declaration = &self.problem.declarations[index];
        for edge in std::iter::once(None).chain(choice.edges.iter().map(Some)) {
            let package = edge.map_or(&declaration.package, |edge| &edge.package);
            if let Some(state) = self.packages.get_mut(package.as_str()) {
                let position = state.demands.partition_point(|d| d.declaration <= index);
                state.demands.insert(
                    position,
                    Demand {
                        declaration: index,
                        choice,
                        edge,
                    },
                );
            }
        }
    }

    fn unsatisfied(
        &mut self,
        choices: impl Iterator<Item = Option<&'a Choice>>,
    ) -> Option<BTreeSet<String>> {
        for (index, choice) in choices.enumerate() {
            if let Some(choice) = choice {
                self.assign(index, choice);
            }
        }
        let mut conflicts = BTreeSet::new();
        for (&package, state) in &mut self.packages {
            if !state.satisfied()? {
                conflicts.insert(package.to_string());
            }
            state.demands.clear();
        }
        Some(conflicts)
    }

    /// 要求を満たす組を探す。予算は試す選択肢の数で数える。
    pub(super) fn solve(&mut self, mut budget: usize) -> Outcome {
        match &self.conflicts {
            None => return Outcome::Unverified,
            Some(conflicts) if conflicts.is_empty() => return Outcome::Consistent,
            Some(_) => {}
        }
        for state in self.packages.values_mut() {
            state.demands.clear();
        }
        let order = self.problem.order();
        let mut assignment = vec![0; order.len()];
        let mut unverified = false;
        if self.search(&order, &mut assignment, &mut budget, &mut unverified) {
            Outcome::Solved(assignment)
        } else if unverified {
            Outcome::Unverified
        } else {
            Outcome::Unsolvable
        }
    }

    /// 追加した要求だけを戻す。解が見つかった場合は説明に使うため残す。
    fn search(
        &mut self,
        order: &[usize],
        assignment: &mut [usize],
        budget: &mut usize,
        unverified: &mut bool,
    ) -> bool {
        let Some((&index, rest)) = order.split_first() else {
            return true;
        };
        let declaration = &self.problem.declarations[index];
        for (selected, choice) in declaration.choices.iter().enumerate() {
            if *budget == 0 {
                *unverified = true;
                break;
            }
            *budget -= 1;
            assignment[index] = selected;
            self.assign(index, choice);
            let touched: BTreeSet<&str> = std::iter::once(declaration.package.as_str())
                .chain(choice.edges.iter().map(|edge| edge.package.as_str()))
                .collect();
            let consistent = touched.iter().all(|&package| {
                let Some(state) = self.packages.get_mut(package) else {
                    return true;
                };
                state.satisfied().unwrap_or_else(|| {
                    *unverified = true;
                    false
                })
            });
            if consistent && self.search(rest, assignment, budget, unverified) {
                return true;
            }
            for package in touched {
                if let Some(state) = self.packages.get_mut(package) {
                    state.demands.retain(|d| d.declaration != index);
                }
            }
        }
        false
    }

    fn holds(&mut self, package: &str, requirements: &[&'a VersionReq]) -> Option<bool> {
        match self.packages.get_mut(package) {
            Some(state) => state.holds(requirements),
            None => Some(true),
        }
    }

    fn others(&self, package: &str, index: usize) -> Vec<Demand<'a>> {
        self.packages
            .get(package)
            .into_iter()
            .flat_map(|state| &state.demands)
            .filter(|demand| demand.declaration != index)
            .copied()
            .collect()
    }

    /// 解のほかの宣言と、宣言の先頭の選択肢を両立できない理由を返す。
    pub(super) fn explain(&mut self, index: usize) -> Vec<String> {
        let declaration = &self.problem.declarations[index];
        let Some(first) = declaration.choices.first() else {
            return Vec::new();
        };
        let mut statements = Vec::new();
        // 先頭の選択肢の要求と両立しない、ほかの宣言と公開版の依存の要求
        for demand in self.others(&declaration.package, index) {
            if self.holds(
                &declaration.package,
                &[&first.requirement, demand.requirement()],
            ) == Some(false)
            {
                statements.push(self.problem.statement(&demand));
            }
        }
        // 先頭の選択肢の公開版の依存のうち、ほかの要求と両立しないもの
        for edge in &first.edges {
            let demands = self.others(&edge.package, index);
            let mut requirements: Vec<_> = demands.iter().map(Demand::requirement).collect();
            requirements.push(&edge.requirement);
            if self.holds(&edge.package, &requirements) != Some(false) {
                continue;
            }
            statements.push(self.problem.statement(&Demand {
                declaration: index,
                choice: first,
                edge: Some(edge),
            }));
            for demand in &demands {
                if self.holds(&edge.package, &[&edge.requirement, demand.requirement()])
                    == Some(false)
                {
                    statements.push(self.problem.statement(demand));
                }
            }
        }
        if statements.is_empty() {
            statements.extend(
                self.others(&declaration.package, index)
                    .iter()
                    .map(|demand| self.problem.statement(demand)),
            );
        }
        let mut seen = BTreeSet::new();
        statements.retain(|statement| seen.insert(statement.clone()));
        statements
    }
}

/// 要求が 1 つの版に決まる (`=1.2.3`、prerelease も含む) ときの版
pub(crate) fn exact_version(requirement: &VersionReq) -> Option<Version> {
    let [comparator] = requirement.comparators.as_slice() else {
        return None;
    };
    if comparator.op != Op::Exact {
        return None;
    }
    Some(Version {
        major: comparator.major,
        minor: comparator.minor?,
        patch: comparator.patch?,
        pre: comparator.pre.clone(),
        build: BuildMetadata::EMPTY,
    })
}

/// 2 つの版が build metadata を除いて同じか (Cargo の要求は build metadata を見ない)
pub(crate) fn same_release(a: &Version, b: &Version) -> bool {
    (a.major, a.minor, a.patch, &a.pre) == (b.major, b.minor, b.patch, &b.pre)
}

/// `requirements` のすべてを、系列ごとに 1 版まで選んだ `versions` の版で満たせるか。
/// 確かめる手数の上限に達したら `None`
fn satisfiable<'a>(
    versions: &[Version],
    requirements: &[&'a VersionReq],
    matches: &mut HashMap<&'a VersionReq, Vec<bool>>,
) -> Option<bool> {
    const MAX_REQUIREMENTS: usize = u64::BITS as usize;
    if requirements.len() > MAX_REQUIREMENTS {
        return None;
    }
    let full = match requirements.len() {
        0 => return Some(true),
        MAX_REQUIREMENTS => u64::MAX,
        count => (1u64 << count) - 1,
    };
    // 系列ごとに、1 版で同時に満たせる要求の集合 (ほかの集合に含まれるものは除く)
    let mut by_series: BTreeMap<SemverSeries, BTreeSet<u64>> = BTreeMap::new();
    let mut masks = vec![0u64; versions.len()];
    for (bit, &requirement) in requirements.iter().enumerate() {
        let matched = matches.entry(requirement).or_insert_with(|| {
            versions
                .iter()
                .map(|version| requirement.matches(version))
                .collect()
        });
        for (mask, &hit) in masks.iter_mut().zip(matched.iter()) {
            if hit {
                *mask |= 1 << bit;
            }
        }
    }
    for (version, mask) in versions.iter().zip(masks) {
        if mask != 0 {
            by_series
                .entry(version_series(version))
                .or_default()
                .insert(mask);
        }
    }
    let groups: Vec<Vec<u64>> = by_series
        .into_values()
        .map(|masks| {
            masks
                .iter()
                .copied()
                .filter(|&mask| {
                    !masks
                        .iter()
                        .any(|&other| other != mask && other & mask == mask)
                })
                .collect()
        })
        .collect();
    if groups.iter().flatten().fold(0, |union, mask| union | mask) != full {
        return Some(false);
    }
    let mut used = vec![false; groups.len()];
    let mut budget = SATISFIABILITY_BUDGET;
    cover(&groups, &mut used, 0, full, &mut budget)
}

/// まだ満たしていない要求のうち最初のものを、未使用の系列の 1 版で満たして進む
fn cover(
    groups: &[Vec<u64>],
    used: &mut [bool],
    covered: u64,
    full: u64,
    budget: &mut usize,
) -> Option<bool> {
    if covered == full {
        return Some(true);
    }
    if *budget == 0 {
        return None;
    }
    *budget -= 1;
    let bit = (!covered & full).trailing_zeros();
    for (series, masks) in groups.iter().enumerate() {
        if used[series] {
            continue;
        }
        for &mask in masks.iter().filter(|mask| (*mask >> bit) & 1 == 1) {
            used[series] = true;
            let found = cover(groups, used, covered | mask, full, budget);
            used[series] = false;
            match found {
                Some(true) => return Some(true),
                None => return None,
                Some(false) => {}
            }
        }
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn satisfiable(versions: &[Version], requirements: &[&VersionReq]) -> Option<bool> {
        super::satisfiable(versions, requirements, &mut HashMap::new())
    }

    fn versions(list: &[&str]) -> Vec<Version> {
        list.iter()
            .map(|version| Version::parse(version).unwrap())
            .collect()
    }

    fn req(text: &str) -> VersionReq {
        VersionReq::parse(text).unwrap()
    }

    fn edge(package: &str, requirement: &str) -> Edge {
        Edge {
            package: package.into(),
            display: package.into(),
            requirement: req(requirement),
        }
    }

    /// `choices` は (要求, 公開版の依存)。先頭が judge の結果、最後が今の要求
    fn declaration(package: &str, choices: &[(&str, Vec<Edge>)]) -> Declaration {
        let choices: Vec<Choice> = choices
            .iter()
            .map(|(requirement, edges)| Choice::new(req(requirement), edges.clone()))
            .collect();
        Declaration {
            package: package.into(),
            display: package.into(),
            manifest: "Cargo.toml".into(),
            current: choices.last().unwrap().clone(),
            choices,
        }
    }

    /// Issue #236 の形: gpui-base の各版が gpui-pre の版を `=` で決める
    fn gpui_universes() -> BTreeMap<String, Vec<Version>> {
        BTreeMap::from([
            (
                "gpui-pre".to_string(),
                versions(&["0.3.9", "0.3.10", "0.3.11", "0.3.12", "0.3.13"]),
            ),
            (
                "gpui-base".to_string(),
                versions(&["0.8.0", "0.9.0", "0.10.0"]),
            ),
        ])
    }

    fn gpui_base_choices() -> Vec<(&'static str, Vec<Edge>)> {
        vec![
            ("=0.10.0", vec![edge("gpui-pre", "=0.3.12")]),
            ("=0.9.0", vec![edge("gpui-pre", "=0.3.11")]),
            ("=0.8.0", vec![edge("gpui-pre", "=0.3.9")]),
        ]
    }

    #[test]
    fn issue_236_lowers_the_dependency_to_the_version_the_dependent_requires() {
        let problem = Problem {
            declarations: vec![
                declaration(
                    "gpui-pre",
                    &[
                        ("=0.3.13", vec![]),
                        ("=0.3.12", vec![]),
                        ("=0.3.11", vec![]),
                        ("=0.3.9", vec![]),
                    ],
                ),
                declaration("gpui-base", &gpui_base_choices()),
            ],
            universes: gpui_universes(),
        };
        assert_eq!(
            problem.solver().conflicts,
            Some(BTreeSet::from(["gpui-pre".to_string()]))
        );
        let mut solver = problem.solver();
        let Outcome::Solved(solution) = solver.solve(1_000) else {
            panic!("解が見つからない");
        };
        // gpui-base は最新の 0.10.0 を保ち、gpui-pre はそれが要求する 0.3.12 に下げる
        assert_eq!(solution, vec![1, 0]);
        assert_eq!(
            solver.explain(0),
            ["gpui-base 0.10.0 requires gpui-pre =0.3.12"]
        );
    }

    /// `--only gpui-pre`: 更新しない gpui-base の完全一致の要求が効き、gpui-pre は据え置く
    #[test]
    fn a_held_dependent_keeps_its_dependency() {
        let problem = Problem {
            declarations: vec![
                declaration("gpui-pre", &[("=0.3.13", vec![]), ("=0.3.9", vec![])]),
                declaration("gpui-base", &[("=0.8.0", vec![edge("gpui-pre", "=0.3.9")])]),
            ],
            universes: gpui_universes(),
        };
        let mut solver = problem.solver();
        let Outcome::Solved(solution) = solver.solve(1_000) else {
            panic!("解が見つからない");
        };
        assert_eq!(solution, vec![1, 0]);
        assert_eq!(
            solver.explain(0),
            ["gpui-base 0.8.0 requires gpui-pre =0.3.9"]
        );
    }

    /// `--only gpui-base`: 更新しない gpui-pre に合わない gpui-base の更新は、合う版まで
    /// 下げるか据え置く。説明には依存元の要求と、相手の宣言の両方を出す
    #[test]
    fn a_dependent_is_held_when_its_dependency_cannot_move() {
        let problem = Problem {
            declarations: vec![
                declaration("gpui-pre", &[("=0.3.9", vec![])]),
                declaration("gpui-base", &gpui_base_choices()),
            ],
            universes: gpui_universes(),
        };
        let mut solver = problem.solver();
        let Outcome::Solved(solution) = solver.solve(1_000) else {
            panic!("解が見つからない");
        };
        assert_eq!(solution, vec![0, 2]);
        assert_eq!(
            solver.explain(1),
            [
                "gpui-base 0.10.0 requires gpui-pre =0.3.12",
                "Cargo.toml declares gpui-pre =0.3.9",
            ]
        );
    }

    /// 範囲の要求でも、依存元の上限を超える更新は衝突する (`^0.3.13` と `=0.3.12`)
    #[test]
    fn a_caret_update_past_an_exact_requirement_conflicts() {
        let problem = Problem {
            declarations: vec![
                declaration("gpui-pre", &[("^0.3.13", vec![]), ("^0.3.9", vec![])]),
                declaration(
                    "gpui-base",
                    &[("=0.10.0", vec![edge("gpui-pre", "=0.3.12")])],
                ),
            ],
            universes: gpui_universes(),
        };
        assert_eq!(problem.solver().solve(1_000), Outcome::Solved(vec![1, 0]));
    }

    /// 系列が違えば共存できるので、衝突にしない
    #[test]
    fn different_series_coexist() {
        let problem = Problem {
            declarations: vec![
                declaration("library", &[("=0.4.0", vec![]), ("=0.3.1", vec![])]),
                declaration("framework", &[("=1.0.0", vec![edge("library", "=0.3.1")])]),
            ],
            universes: BTreeMap::from([(
                "library".to_string(),
                versions(&["0.3.0", "0.3.1", "0.4.0"]),
            )]),
        };
        assert_eq!(problem.solver().conflicts, Some(BTreeSet::new()));
        assert_eq!(problem.solver().solve(1_000), Outcome::Consistent);
    }

    /// 依存元が 2 つあり、同じ系列の違う版を要求すれば、依存先をどう選んでも満たせない。
    /// 二者ずつの判定では見逃す形で、依存元の一方を下げて解く
    #[test]
    fn two_dependents_must_agree_on_one_version_per_series() {
        let problem = Problem {
            declarations: vec![
                declaration("shared", &[("0.3.0", vec![])]),
                declaration(
                    "left",
                    &[
                        ("=2.0.0", vec![edge("shared", "=0.3.2")]),
                        ("=1.0.0", vec![edge("shared", "=0.3.1")]),
                    ],
                ),
                declaration("right", &[("=1.0.0", vec![edge("shared", "=0.3.1")])]),
            ],
            universes: BTreeMap::from([(
                "shared".to_string(),
                versions(&["0.3.0", "0.3.1", "0.3.2"]),
            )]),
        };
        let mut solver = problem.solver();
        let Outcome::Solved(solution) = solver.solve(1_000) else {
            panic!("解が見つからない");
        };
        assert_eq!(solution, vec![0, 1, 0]);
        assert_eq!(
            solver.explain(1),
            [
                "left 2.0.0 requires shared =0.3.2",
                "right 1.0.0 requires shared =0.3.1",
            ]
        );
    }

    /// 依存元の次点が依存先の次点を要求する組は、1 件ずつ相手の今の案に合わせると消える。
    /// 依存元を仮に置くたびに依存先を選び直して見つける
    #[test]
    fn joint_next_best_pair_is_found() {
        let problem = Problem {
            declarations: vec![
                declaration(
                    "core",
                    &[("=0.3.3", vec![]), ("=0.3.2", vec![]), ("=0.3.1", vec![])],
                ),
                declaration(
                    "plugin",
                    &[
                        ("=3.0.0", vec![edge("core", "=0.3.9")]),
                        ("=2.0.0", vec![edge("core", "=0.3.2")]),
                        ("=1.0.0", vec![edge("core", "=0.3.1")]),
                    ],
                ),
            ],
            universes: BTreeMap::from([(
                "core".to_string(),
                versions(&["0.3.1", "0.3.2", "0.3.3", "0.3.9"]),
            )]),
        };
        // plugin 3.0.0 は core 0.3.9 を要求するが、core はそこまで上げられない (選択肢に無い)。
        // 次点の plugin 2.0.0 と、それが要求する core 0.3.2 の組を選ぶ
        assert_eq!(problem.solver().solve(1_000), Outcome::Solved(vec![1, 1]));
    }

    /// 実行前のマニフェストのままでも満たせない crate は、この実行の衝突として扱わない
    #[test]
    fn preexisting_conflicts_are_left_to_cargo() {
        let problem = Problem {
            declarations: vec![
                declaration("library", &[("=1.0.1", vec![]), ("=1.0.0", vec![])]),
                declaration("framework", &[("=1.0.0", vec![edge("library", "=1.0.2")])]),
            ],
            universes: BTreeMap::from([(
                "library".to_string(),
                versions(&["1.0.0", "1.0.1", "1.0.2"]),
            )]),
        };
        assert_eq!(problem.solver().conflicts, Some(BTreeSet::new()));
        assert_eq!(problem.solver().solve(1_000), Outcome::Consistent);
    }

    /// 解けない衝突で、試す手数が尽きたら解とも衝突とも決めない
    #[test]
    fn exhausted_search_is_unverified() {
        let problem = Problem {
            declarations: vec![
                declaration("gpui-pre", &[("=0.3.13", vec![]), ("=0.3.12", vec![])]),
                declaration(
                    "gpui-base",
                    &[("=0.10.0", vec![edge("gpui-pre", "=0.3.12")])],
                ),
            ],
            universes: gpui_universes(),
        };
        assert_eq!(problem.solver().solve(2), Outcome::Unverified);
        assert_eq!(problem.solver().solve(1_000), Outcome::Solved(vec![1, 0]));
    }

    /// 選択肢をどう組んでも満たせなければ、解けないと返す (今の要求を選択肢に持たない宣言。
    /// Tauri の系列に縛られた tauri crate のように、据え置けない宣言がある)
    #[test]
    fn unsolvable_without_a_hold_choice() {
        let problem = Problem {
            declarations: vec![
                Declaration {
                    current: Choice::new(req("=0.3.9"), vec![]),
                    ..declaration("gpui-pre", &[("=0.3.13", vec![])])
                },
                Declaration {
                    current: Choice::new(req("=0.8.0"), vec![edge("gpui-pre", "=0.3.9")]),
                    ..declaration(
                        "gpui-base",
                        &[("=0.10.0", vec![edge("gpui-pre", "=0.3.12")])],
                    )
                },
            ],
            universes: gpui_universes(),
        };
        assert_eq!(problem.solver().solve(1_000), Outcome::Unsolvable);
    }

    /// 依存元 2 つと依存先の 8 通りを枝刈りなしで試し、優先順・選択・説明を照合する。
    #[test]
    fn search_matches_exhaustive_choices_and_explanations() {
        let pins = ["=1.0.0", "=1.0.1", "=2.0.0"];
        for left in pins {
            for right in pins {
                for target in pins {
                    let dependent = |name, pin| {
                        declaration(
                            name,
                            &[
                                ("=2.0.0", vec![edge("core", pin)]),
                                ("=1.0.0", vec![edge("core", pins[0])]),
                            ],
                        )
                    };
                    // 宣言順と探索順が異なる。理由には宣言順で要求を並べる。
                    let problem = Problem {
                        declarations: vec![
                            declaration("core", &[(target, vec![]), (pins[0], vec![])]),
                            dependent("right", right),
                            dependent("left", left),
                        ],
                        universes: BTreeMap::from([(
                            "core".into(),
                            versions(&["1.0.0", "1.0.1", "2.0.0"]),
                        )]),
                    };
                    // 1.0.0 と 1.0.1 だけが同じ系列の別の版。
                    let compatible = |selected: &[&str]| {
                        !(selected.contains(&pins[0]) && selected.contains(&pins[1]))
                    };
                    let mut expected = None;
                    for mask in 0..8 {
                        let indices = [mask & 1, (mask >> 1) & 1, mask >> 2];
                        let chosen = [
                            [target, pins[0]][indices[0]],
                            [right, pins[0]][indices[1]],
                            [left, pins[0]][indices[2]],
                        ];
                        if compatible(&chosen) {
                            expected = Some((indices, chosen));
                            break;
                        }
                    }
                    let (indices, chosen) = expected.unwrap();
                    let mut solver = problem.solver();
                    if indices == [0, 0, 0] {
                        assert_eq!(solver.solve(0), Outcome::Consistent);
                        continue;
                    }
                    assert_eq!(solver.solve(0), Outcome::Unverified);
                    assert_eq!(solver.solve(100), Outcome::Solved(indices.to_vec()));
                    if indices[0] == 1 {
                        let mut reasons = Vec::new();
                        for (index, name) in [(1, "right"), (2, "left")] {
                            if !compatible(&[target, chosen[index]]) {
                                let version = ["2.0.0", "1.0.0"][indices[index]];
                                reasons.push(format!(
                                    "{name} {version} requires core {}",
                                    chosen[index]
                                ));
                            }
                        }
                        assert_eq!(solver.explain(0), reasons);
                    }
                }
            }
        }
    }

    #[test]
    fn sixty_four_demands_are_checked_but_one_more_is_unverified() {
        let mut problem = Problem {
            declarations: vec![
                declaration("core", &[("=1.0.1", vec![]), ("=1.0.0", vec![])]),
                declaration("app", &[("=2.0.0", vec![edge("core", "=1.0.0"); 63])]),
            ],
            universes: BTreeMap::from([("core".into(), versions(&["1.0.0", "1.0.1"]))]),
        };
        assert_eq!(problem.solver().solve(2), Outcome::Unverified);
        assert_eq!(problem.solver().solve(3), Outcome::Solved(vec![1, 0]));
        problem.declarations[1].choices[0]
            .edges
            .push(edge("core", "=1.0.0"));
        assert_eq!(problem.solver().solve(100), Outcome::Unverified);
    }

    #[test]
    fn expanding_the_problem_rechecks_new_versions_and_ignores_old_conflicts() {
        let mut problem = Problem {
            declarations: vec![
                declaration("core", &[("=1.0.1", vec![]), ("=1.0.0", vec![])]),
                declaration("old", &[("=1.0.0", vec![])]),
            ],
            universes: BTreeMap::from([
                ("core".into(), versions(&["1.0.0"])),
                ("old".into(), versions(&["2.0.0"])),
            ]),
        };
        assert_eq!(problem.solver().solve(10), Outcome::Solved(vec![1, 0]));
        problem
            .universes
            .get_mut("core")
            .unwrap()
            .push(Version::new(1, 0, 1));
        assert_eq!(problem.solver().solve(10), Outcome::Consistent);
    }

    #[test]
    fn satisfiable_uses_one_version_per_series() {
        let all = versions(&["0.3.11", "0.3.12", "0.4.0", "1.2.0", "1.5.0"]);
        // 同じ系列の 2 つの完全一致は満たせない
        assert_eq!(
            satisfiable(&all, &[&req("=0.3.11"), &req("=0.3.12")]),
            Some(false)
        );
        // 範囲と完全一致は、交わる版で満たす
        assert_eq!(
            satisfiable(&all, &[&req("^0.3.9"), &req("=0.3.12")]),
            Some(true)
        );
        // 系列が違えば 2 版を置ける
        assert_eq!(
            satisfiable(&all, &[&req("=0.3.12"), &req("=0.4.0")]),
            Some(true)
        );
        // 1.x の範囲が別々の版しか許さなければ満たせない
        assert_eq!(
            satisfiable(&all, &[&req(">=1.0, <1.3"), &req("^1.4")]),
            Some(false)
        );
        // 系列をまたぐ要求は、空いている系列の版で満たす
        assert_eq!(
            satisfiable(&all, &[&req(">=0.3.12, <0.5"), &req("=0.3.11")]),
            Some(true)
        );
        // どの版にも合わない要求
        assert_eq!(satisfiable(&all, &[&req("=2.0.0")]), Some(false));
        assert_eq!(satisfiable(&all, &[]), Some(true));
    }

    #[test]
    fn satisfiable_follows_cargo_prerelease_rules() {
        let all = versions(&["1.0.0-rc.1", "1.0.0"]);
        // prerelease は、同じ major.minor.patch の prerelease を書いた要求にだけ合う
        assert_eq!(satisfiable(&all, &[&req("=1.0.0-rc.1")]), Some(true));
        assert_eq!(
            satisfiable(&all, &[&req("^1.0.0"), &req("=1.0.0-rc.1")]),
            Some(false)
        );
        assert_eq!(
            satisfiable(&all, &[&req(">=1.0.0-rc.1"), &req("^1.0.0")]),
            Some(true)
        );
    }

    #[test]
    fn exact_version_reads_only_full_exact_requirements() {
        assert_eq!(exact_version(&req("=0.3.12")), Some(Version::new(0, 3, 12)));
        assert_eq!(
            exact_version(&req("=1.0.0-rc.1")),
            Some(Version::parse("1.0.0-rc.1").unwrap())
        );
        for range in ["0.3.12", "^0.3.12", "=0.3", "~0.3.12", ">=1, <2"] {
            assert_eq!(exact_version(&req(range)), None, "{range}");
        }
    }

    #[test]
    fn same_release_ignores_build_metadata() {
        let a = Version::parse("0.11.0+wasi-snapshot-preview1").unwrap();
        assert!(same_release(&a, &Version::new(0, 11, 0)));
        assert!(!same_release(&a, &Version::parse("0.11.0-rc.1").unwrap()));
    }
}
