//! 1 件ずつの `cargo update --precise` では戻せない crate を、まとめて解き直す。
//!
//! wasm-bindgen 一族のように互いを `=` で固定し合う crate 群では、
//! `cargo update -p X --precise V` が X の依存元を lock の版に据え置くため、一族の中に
//! 「頂点」(一族内に依存元を持たない crate) が 2 つ以上あると、どの順に 1 件ずつ
//! 戻しても残りの `=` 指定と衝突する。
//!
//! 利用者の Cargo.toml には触れず、workspace の写し ([`ScratchWorkspace`]) に固定用の
//! 別名依存 (`=目標`) を足し、対象を `-p` に並べて一度に解き直す。固定を外してから
//! `cargo update --workspace` で lock を元の manifest と同じ依存の形に整え、元の
//! Cargo.lock を置き換えたら、元の manifest がその lock をそのまま受け入れること
//! (`cargo update --workspace --locked`) を確かめる。受け入れられなければ、置き換える
//! 前の lock に戻す。

use super::graph::{LockGraph, PackageKey};
use super::lock_entries::lock_tables;
use super::scratch::{AgePin, CargoCommand, CargoError, ScratchWorkspace};
use super::series::same_series;
use crate::manifest::{
    RegistryLockEntries, is_crates_io_source, parse_lock_packages, parse_registry_entries,
    write_manifest,
};
use crate::update::compare_versions;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::time::{Duration, Instant};

/// install 時点の版へ戻す、監査済みの変更1件。
#[derive(Debug, Clone)]
pub(crate) struct RestoreCandidate {
    pub name: String,
    pub current: Option<String>,
    pub installed: String,
    /// 明示的な差し戻しの取消対象。依存範囲の補助とは違い、剪定を認めない。
    pub required: bool,
}

pub(crate) struct RestorationScope<'a> {
    pub members: &'a [RestoreCandidate],
    pub discarded: &'a [PackageKey],
    pub installed: &'a str,
    pub expected_lock: &'a str,
}

/// 復元範囲外のパッケージをすべて保持し、現在の lock を解き直す。
pub(crate) async fn restore_installed(
    root: &Path,
    scope: RestorationScope<'_>,
    cargo: &CargoCommand,
    deadline: Instant,
    per_command: Duration,
) -> Result<String, String> {
    let timeout =
        command_timeout(deadline, per_command).ok_or("restoration time budget ran out")?;
    let mut scratch = ScratchWorkspace::create(root, cargo, timeout).await?;
    if scratch.original_lock() != scope.expected_lock {
        return Err("Cargo.lock changed after planning the restoration".into());
    }
    let pins: Vec<_> = scope
        .members
        .iter()
        .map(|member| AgePin {
            name: member.name.clone(),
            requirement: format!("={}", member.installed),
        })
        .collect();
    let selected: HashSet<_> = scope
        .members
        .iter()
        .filter_map(|member| {
            member
                .current
                .as_ref()
                .map(|current| (member.name.clone(), current.clone()))
        })
        // 巻き戻しで追加された別系列も解き直す。残したままだと広い版要求が
        // その版を再利用し、一時固定を外したときに主対象の復元先が消えてしまう。
        .chain(scope.discarded.iter().cloned())
        .collect();
    // 現在の lock にある crates.io の ID だけを、取得元付きで一度ずつ指定する。
    // 同名・同版の私設レジストリ依存を選んだり、消えた版を指定したりしない。
    let specs: Vec<_> = parse_lock_packages(scratch.original_lock())
        .into_iter()
        .filter(|package| selected.contains(&(package.name.clone(), package.version.clone())))
        .filter_map(|package| {
            package
                .source
                .filter(|source| is_crates_io_source(source))
                .map(|source| format!("{source}#{}@{}", package.name, package.version))
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let resolved = re_resolve(
        &mut scratch,
        root,
        cargo,
        &specs,
        &pins,
        deadline,
        per_command,
    )
    .await
    .map_err(attempt_message)?;
    check_restoration(
        scratch.original_lock(),
        &resolved,
        scope.members,
        scope.discarded,
        scope.installed,
    )?;
    let committed = resolved.clone();
    commit_resolution(&mut scratch, root, cargo, resolved, deadline, per_command)
        .await
        .map_err(attempt_message)?;
    Ok(committed)
}

fn attempt_message(error: AttemptError) -> String {
    match error {
        AttemptError::Unresolved(message)
        | AttemptError::Abort(message)
        | AttemptError::OutOfTime(message)
        | AttemptError::Broken(message) => message,
    }
}

fn check_restoration(
    before: &str,
    after: &str,
    members: &[RestoreCandidate],
    discarded: &[PackageKey],
    installed: &str,
) -> Result<(), String> {
    let before_tables = lock_tables(before);
    let after_tables = lock_tables(after);
    // 一時依存の追加は crates.io の lock をすべて無効化しうる。その再解決では、
    // 選択外の依存元の辺も、同名・同取得元の別系列へ付け替わる。パッケージの
    // 集合とその他のフィールドは下で保持を確かめ、辺は多重度を含めて照合する。
    let unlocked = before_tables
        .keys()
        .filter(|id| id.2.as_deref().is_some_and(is_crates_io_source))
        .cloned()
        .collect();
    let ids = |content: &str| {
        parse_lock_packages(content)
            .into_iter()
            .map(|package| (package.name, package.version, package.source))
            .collect::<HashSet<_>>()
    };
    let before = ids(before);
    let after = ids(after);
    let installed_graph = LockGraph::from_lock_content(installed);
    let installed = ids(installed);
    for member in members {
        if !after.iter().any(|(name, version, source)| {
            name == &member.name
                && version == &member.installed
                && source.as_deref().is_some_and(is_crates_io_source)
        }) {
            // 元の依存範囲へ補助的に再導入した版でも、固定を外した Cargo は
            // 既存の別系列へ辺を付け替えて不要な版を除くことがある。
            // 復元された依存元から元の lock で到達でき、対象の系列も残って
            // いない場合だけ許す。主対象の欠落・同系列の別版への妥協は許さない。
            let supporting = members.iter().any(|other| {
                after.iter().any(|(name, version, source)| {
                    name == &other.name
                        && version == &other.installed
                        && source.as_deref().is_some_and(is_crates_io_source)
                }) && installed_graph
                    .reachable(&(other.name.clone(), other.installed.clone()))
                    .contains(&(member.name.clone(), member.installed.clone()))
            });
            if !member.required
                && supporting
                && !after.iter().any(|(name, version, source)| {
                    name == &member.name
                        && same_series(version, &member.installed)
                        && source.as_deref().is_some_and(is_crates_io_source)
                })
            {
                continue;
            }
            return Err(format!(
                "{} did not return to install-time version {}",
                member.name, member.installed
            ));
        }
        if let Some(current) = &member.current
            && *current != member.installed
            && after.iter().any(|(name, version, source)| {
                name == &member.name
                    && version == current
                    && source.as_deref().is_some_and(is_crates_io_source)
            })
        {
            return Err(format!(
                "{} {current} remained alongside its install-time version",
                member.name
            ));
        }
    }
    for (name, version, source) in &before {
        let selected = source.as_deref().is_some_and(is_crates_io_source)
            && (discarded.contains(&(name.clone(), version.clone()))
                || members.iter().any(|member| {
                    member.name == *name && member.current.as_ref() == Some(version)
                }));
        if !selected && !after.contains(&(name.clone(), version.clone(), source.clone())) {
            return Err(format!(
                "restoration would change an unrelated package {name} {version}"
            ));
        }
        if !selected {
            let key = (name.clone(), version.clone(), source.clone());
            let previous = &before_tables[&key];
            let restored = &after_tables[&key];
            if previous.fields != restored.fields {
                return Err(format!(
                    "restoration would change an unrelated package table {name} {version}"
                ));
            }
            if !previous.rewired(restored, &unlocked) {
                return Err(format!(
                    "restoration would change unrelated dependency edges of {name} {version}"
                ));
            }
        }
    }
    for (name, version, source) in after.difference(&before) {
        if !installed.contains(&(name.clone(), version.clone(), source.clone())) {
            return Err(
                "restoration introduced a version absent from the install-time lock".into(),
            );
        }
        if !source.as_deref().is_some_and(is_crates_io_source)
            || !members
                .iter()
                .any(|member| member.name == *name && member.installed == *version)
        {
            return Err(format!(
                "restoration would add an unrelated package {name} {version}"
            ));
        }
    }
    Ok(())
}

/// cargo を 1 回起動するごとに、最低限残っていてほしい時間。これより短いなら起動しない。
///
/// 解き直しは cargo を 3 回 (解き直し・固定の除去・元での検証) 続けて起動し、最後の
/// 検証まで届いて初めて採用できる。元の Cargo.lock を置き換える前にも、検証の分が
/// 残っているかを確かめる (置き換えてから時間切れになると、戻すだけの無駄になる)。
const MIN_COMMAND_SLICE: Duration = Duration::from_secs(5);

/// まとめて解き直す 1 件
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackCandidate {
    /// crates.io 上の crate 名
    pub name: String,
    /// Cargo.lock 上の現在の版 (期間を満たさない)
    pub current: String,
    /// 戻したい版 (期間を満たす)
    pub target: String,
    /// これより古くしない版 (install 前の lock にあった同じ系列の版)。範囲で固定するときの
    /// 下端に使い、解き直した結果がこれを割れば失敗にする
    pub minimum: Option<String>,
}

impl RollbackCandidate {
    fn key(&self) -> PackageKey {
        (self.name.clone(), self.current.clone())
    }

    /// 同名の crate が複数版 lock されていても対象を一意にする `name@version` 形式
    fn spec(&self) -> String {
        format!("{}@{}", self.name, self.current)
    }
}

/// まとめ解きの 1 件ごとの結果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TogetherOutcome {
    /// 期間を満たす版へ戻った (値は Cargo.lock に入った版)
    Resolved(String),
    /// 解き直した結果、この crate を必要とする依存が無くなり Cargo.lock から外れた
    Removed,
    /// Cargo.toml の版要求が目標の版を許さない (値はその要求)
    BlockedByManifest(String),
    /// まとめて解いても戻せなかった (値は理由)
    Failed(String),
    /// 時間予算が尽きて、まとめ解きを試せなかった・最後まで試せなかった (値は理由)
    NotAttempted(String),
}

/// まとめ解きの結果
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TogetherReport {
    /// 候補ごとの結果 (入力と同じ順)
    pub outcomes: Vec<(RollbackCandidate, TogetherOutcome)>,
    /// 利用者に必ず知らせるべき問題 (元の Cargo.lock を元に戻せなかった等)。
    /// 差し戻せなかったことより深刻なので、`--verbose` の有無に関係なく表示する
    pub problems: Vec<String>,
}

/// 1 回の試行の失敗
enum AttemptError {
    /// この組み合わせでは解けなかった (固定の仕方を変えれば解けうる)
    Unresolved(String),
    /// 続けても意味が無い失敗 (写しの操作に失敗した、作業中に元のファイルが書き換わった、
    /// 元の manifest が解き直した lock を受け入れない)
    Abort(String),
    /// 時間予算が尽きた。cargo の失敗ではないので、別の手を試さずに打ち切る
    OutOfTime(String),
    /// 続けても意味が無いうえ、元の Cargo.lock を元の内容へ戻せなかった
    Broken(String),
}

/// cargo を 1 回起動した結果の失敗
enum RunError {
    /// 時間予算が尽きていて起動しなかった、または上限の時間内に終わらなかった
    OutOfTime(String),
    /// cargo が失敗した (値は stderr などの説明)
    Failed(String),
}

/// `candidates` をまとめて解き直し、元の Cargo.lock (`root/Cargo.lock`) へ反映する。
///
/// lock の依存辺でつながる組 (連結成分) ごとに、大きい組から解く。辺の無い組どうしは
/// 互いの固定に縛られないので、まとめて試す利点が無く、解けない 1 件が一族を巻き添えに
/// するだけになる。組ごとに試す固定の仕方は [`pin_plans`] の順 (全員を `=目標` →
/// 頂点だけ `=` → 全員を系列内で目標以下)。
///
/// 反映した lock は元の manifest が受け入れることを確かめてから確定する。時間予算が
/// 尽きたら残りの組は `NotAttempted` にする。戻り値は `candidates` と同じ順に並ぶ。
// 公開済みの入口を維持する。監査内部では追跡付きの版を使う。
// astro-sight:allow-dead
pub async fn resolve_together(
    root: &Path,
    candidates: &[RollbackCandidate],
    cargo: &CargoCommand,
    deadline: Instant,
    per_command: Duration,
) -> TogetherReport {
    resolve_together_tracked(root, candidates, cargo, deadline, per_command)
        .await
        .0
}

/// 監査による変更を追跡するため、検証済みの反映の前後を正確に保存する。
pub(crate) struct ResolutionChange {
    pub before: String,
    pub after: String,
    pub selected: Vec<PackageKey>,
}

/// 最後の試行では、未解消分だけでなく先に戻せた目標も同時に保持する。
/// ここで解けなくても実際の lock は変えず、呼び出し元の選択的復元へ戻す。
pub(crate) async fn resolve_combination_tracked(
    root: &Path,
    candidates: &[RollbackCandidate],
    cargo: &CargoCommand,
    deadline: Instant,
    per_command: Duration,
) -> Result<ResolutionChange, CombinationError> {
    let timeout = command_timeout(deadline, per_command)
        .ok_or_else(|| CombinationError::Unresolved(BUDGET_EXHAUSTED.into()))?;
    let mut scratch = ScratchWorkspace::create(root, cargo, timeout)
        .await
        .map_err(CombinationError::Unresolved)?;
    for candidate in candidates {
        if !same_series(&candidate.current, &candidate.target)
            || blocking_requirement(&scratch, candidate).is_some()
        {
            return Err(CombinationError::Unresolved(
                "the complete age combination is blocked by a version requirement".into(),
            ));
        }
    }
    let before = scratch.original_lock().to_string();
    let selected: Vec<_> = candidates.iter().map(RollbackCandidate::key).collect();
    let mut failure = String::new();
    // 全候補を固定する。頂点だけの固定へ緩めると、先に成功した到達先や
    // judge が OSV を考慮して選んだ目標より新しい版を再び選びうる。
    for plan in pin_plans(candidates, &[]) {
        match attempt(
            &mut scratch,
            root,
            cargo,
            candidates,
            &plan,
            deadline,
            per_command,
        )
        .await
        {
            Ok(_) => {
                return Ok(ResolutionChange {
                    before,
                    after: scratch.original_lock().to_string(),
                    selected,
                });
            }
            Err(AttemptError::Unresolved(reason)) => failure = reason,
            Err(AttemptError::Broken(reason)) => return Err(CombinationError::Broken(reason)),
            Err(error) => return Err(CombinationError::Unresolved(attempt_message(error))),
        }
    }
    Err(CombinationError::Unresolved(failure))
}

pub(crate) enum CombinationError {
    Unresolved(String),
    Broken(String),
}

pub(crate) async fn resolve_together_tracked(
    root: &Path,
    candidates: &[RollbackCandidate],
    cargo: &CargoCommand,
    deadline: Instant,
    per_command: Duration,
) -> (TogetherReport, Vec<ResolutionChange>) {
    let mut outcomes: HashMap<PackageKey, TogetherOutcome> = HashMap::new();
    let mut problems: Vec<String> = Vec::new();
    let mut eligible: Vec<RollbackCandidate> = Vec::new();
    for candidate in candidates {
        let key = candidate.key();
        if outcomes.contains_key(&key) || eligible.iter().any(|seen| seen.key() == key) {
            continue;
        }
        // 系列をまたぐ目標は、別名依存で固定しても別系列の版が lock に増えるだけで、
        // 今の版は外れない
        if same_series(&candidate.target, &candidate.current) {
            eligible.push(candidate.clone());
        } else {
            outcomes.insert(
                candidate.key(),
                TogetherOutcome::Failed(format!(
                    "no version older than {} in the same semver series satisfies --age",
                    candidate.current
                )),
            );
        }
    }
    if eligible.is_empty() {
        return (finish(candidates, outcomes, problems), Vec::new());
    }

    let Some(timeout) = command_timeout(deadline, per_command) else {
        let outcome = TogetherOutcome::NotAttempted(BUDGET_EXHAUSTED.to_string());
        set_all(&mut outcomes, &eligible, &outcome);
        return (finish(candidates, outcomes, problems), Vec::new());
    };
    let mut scratch = match ScratchWorkspace::create(root, cargo, timeout).await {
        Ok(scratch) => scratch,
        Err(e) => {
            let outcome = TogetherOutcome::Failed(format!(
                "could not copy the workspace to re-resolve it: {e}"
            ));
            set_all(&mut outcomes, &eligible, &outcome);
            return (finish(candidates, outcomes, problems), Vec::new());
        }
    };

    // Cargo.toml 自身が今の版以上を要求していると、どう解いても目標の版には戻れない。
    // ここで外さないと、解けない 1 件がまとめ解き全体を失敗させる
    eligible.retain(
        |candidate| match blocking_requirement(&scratch, candidate) {
            Some(requirement) => {
                outcomes.insert(
                    candidate.key(),
                    TogetherOutcome::BlockedByManifest(requirement),
                );
                false
            }
            None => true,
        },
    );

    // lock の依存辺でつながる組ごとに、大きい組から解く (同じ大きさなら入力順)。
    // 時間予算が尽きたときに、戻す crate の多い一族を先に済ませておける
    let graph = LockGraph::from_lock_content(scratch.original_lock());
    let keys: Vec<PackageKey> = eligible.iter().map(RollbackCandidate::key).collect();
    let mut groups: Vec<Vec<RollbackCandidate>> = graph
        .components(&keys)
        .into_iter()
        .map(|component| {
            eligible
                .iter()
                .filter(|candidate| component.contains(&candidate.key()))
                .cloned()
                .collect()
        })
        .collect();
    groups.sort_by_key(|group| std::cmp::Reverse(group.len()));

    let mut queue: VecDeque<Vec<RollbackCandidate>> = groups.into();
    let mut changes = Vec::new();
    while let Some(group) = queue.pop_front() {
        // 前の組を反映した結果、既に今の版から動いた crate は、その結果で確定させる
        // (`-p name@今の版` が lock に無い版を指して cargo が失敗するのを避ける)
        let entries = parse_registry_entries(scratch.original_lock());
        let (group, moved): (Vec<RollbackCandidate>, Vec<RollbackCandidate>) =
            group.into_iter().partition(|candidate| {
                entries
                    .get(&candidate.name)
                    .is_some_and(|versions| versions.contains(&candidate.current))
            });
        for candidate in moved {
            let outcome = resolution_outcome(&candidate, &entries, false)
                .unwrap_or_else(TogetherOutcome::Failed);
            outcomes.insert(candidate.key(), outcome);
        }
        if group.is_empty() {
            continue;
        }
        // 前の組を反映した後は lock が変わっているので、グラフも取り直す
        let graph = LockGraph::from_lock_content(scratch.original_lock());
        let keys: Vec<PackageKey> = group.iter().map(RollbackCandidate::key).collect();
        let before = scratch.original_lock().to_string();

        let mut result = Err(AttemptError::Unresolved(String::new()));
        let mut first_reason: Option<String> = None;
        for plan in pin_plans(&group, &graph.tops(&keys)) {
            result = attempt(
                &mut scratch,
                root,
                cargo,
                &group,
                &plan,
                deadline,
                per_command,
            )
            .await;
            match &result {
                // 後の手でも解けなかったときは、最初 (全員を `=` で固定) の理由の方が
                // 利用者にとって読みやすい (どの `=` 指定が衝突したかが出る)
                Err(AttemptError::Unresolved(reason)) => {
                    first_reason.get_or_insert_with(|| reason.clone());
                }
                // 成功、または続けても意味が無い失敗 (時間切れを含む) なら次の手は試さない
                _ => break,
            }
        }
        if let (Err(AttemptError::Unresolved(reason)), Some(first)) = (&mut result, first_reason) {
            *reason = first;
        }

        match result {
            Ok(resolved) => {
                changes.push(ResolutionChange {
                    before,
                    after: scratch.original_lock().to_string(),
                    selected: keys,
                });
                outcomes.extend(resolved);
            }
            Err(AttemptError::Unresolved(reason)) => {
                set_all(&mut outcomes, &group, &TogetherOutcome::Failed(reason));
            }
            Err(AttemptError::OutOfTime(reason)) => {
                let outcome = TogetherOutcome::NotAttempted(reason);
                set_all(&mut outcomes, &group, &outcome);
                for rest in queue.drain(..) {
                    set_all(&mut outcomes, &rest, &outcome);
                }
                break;
            }
            Err(AttemptError::Abort(reason)) => {
                let outcome = TogetherOutcome::Failed(reason);
                set_all(&mut outcomes, &group, &outcome);
                for rest in queue.drain(..) {
                    set_all(&mut outcomes, &rest, &outcome);
                }
                break;
            }
            Err(AttemptError::Broken(reason)) => {
                problems.push(reason.clone());
                let outcome = TogetherOutcome::Failed(reason);
                set_all(&mut outcomes, &group, &outcome);
                for rest in queue.drain(..) {
                    set_all(&mut outcomes, &rest, &outcome);
                }
                break;
            }
        }
    }

    (finish(candidates, outcomes, problems), changes)
}

/// 時間切れで着手できなかったときの理由
const BUDGET_EXHAUSTED: &str = "audit time budget ran out before resolving together";

/// 1 回の解き直しでの固定の仕方
#[derive(Debug, Clone, PartialEq, Eq)]
struct PinPlan {
    /// 写しに足す別名依存
    pins: Vec<AgePin>,
    /// `=` で目標の版に固定した crate (解き直した後、目標の版ちょうどでなければならない)
    exact: Vec<PackageKey>,
}

/// 試す固定の仕方を順に返す。
///
/// 1. 全員を目標の版に `=` で固定する
/// 2. 一族の頂点だけを `=` で固定し、残りは頂点の `=` 指定に従わせる
///    (各 crate で独立に選んだ目標同士が噛み合わない場合に効く)
/// 3. 全員を「同じ系列で目標以下」の範囲で固定する (judge が一族の 1 つだけ古い版を
///    選んだ場合など、目標そのものが揃わない場合に効く)。目標より古い版が選ばれうるが、
///    解き直した lock は監査の次のパスで公開日を確かめ直すので、未確認のまま残らない
fn pin_plans(group: &[RollbackCandidate], tops: &[PackageKey]) -> Vec<PinPlan> {
    let mut plans = vec![PinPlan {
        pins: group.iter().map(exact_pin).collect(),
        exact: group.iter().map(RollbackCandidate::key).collect(),
    }];
    let top_members: Vec<&RollbackCandidate> = group
        .iter()
        .filter(|candidate| tops.contains(&candidate.key()))
        .collect();
    if !top_members.is_empty() && top_members.len() < group.len() {
        plans.push(PinPlan {
            pins: top_members
                .iter()
                .map(|candidate| exact_pin(candidate))
                .collect(),
            exact: top_members
                .iter()
                .map(|candidate| candidate.key())
                .collect(),
        });
    }
    plans.push(PinPlan {
        pins: group.iter().map(at_most_pin).collect(),
        exact: Vec::new(),
    });
    plans
}

/// 目標の版ちょうどに固定する
fn exact_pin(candidate: &RollbackCandidate) -> AgePin {
    AgePin {
        name: candidate.name.clone(),
        requirement: format!("={}", candidate.target),
    }
}

/// 同じ semver 系列の中で目標の版以下に固定する。下端は系列の最初の版か、install 前の
/// lock の版 (`minimum`) の新しい方。`0.0.x` は版ごとに別系列なので `=` にする
fn at_most_pin(candidate: &RollbackCandidate) -> AgePin {
    let floor = match (
        series_floor(&candidate.target),
        candidate.minimum.as_deref(),
    ) {
        (Some(series), Some(minimum))
            if compare_versions(minimum, &series) == Ordering::Greater =>
        {
            Some(minimum.to_string())
        }
        (series, _) => series,
    };
    let requirement = match floor {
        Some(floor) if compare_versions(&floor, &candidate.target) == Ordering::Less => {
            format!(">={floor}, <={}", candidate.target)
        }
        _ => format!("={}", candidate.target),
    };
    AgePin {
        name: candidate.name.clone(),
        requirement,
    }
}

/// semver 系列の最初の版 (`1.4.9` → `1.0.0`、`0.2.128` → `0.2.0`)。`0.0.x` は None
fn series_floor(version: &str) -> Option<String> {
    let version = semver::Version::parse(version).ok()?;
    if version.major > 0 {
        Some(format!("{}.0.0", version.major))
    } else if version.minor > 0 {
        Some(format!("0.{}.0", version.minor))
    } else {
        None
    }
}

/// `group` を `plan` どおりに固定して解き直し、元の Cargo.lock へ反映する
async fn attempt(
    scratch: &mut ScratchWorkspace,
    root: &Path,
    cargo: &CargoCommand,
    group: &[RollbackCandidate],
    plan: &PinPlan,
    deadline: Instant,
    per_command: Duration,
) -> Result<Vec<(PackageKey, TogetherOutcome)>, AttemptError> {
    let entries = parse_registry_entries(scratch.original_lock());
    let specs: Vec<_> = group
        .iter()
        .filter(|candidate| {
            entries
                .get(&candidate.name)
                .is_some_and(|versions| versions.contains(&candidate.current))
        })
        .map(RollbackCandidate::spec)
        .collect();
    let resolved_lock = re_resolve(
        scratch,
        root,
        cargo,
        &specs,
        &plan.pins,
        deadline,
        per_command,
    )
    .await?;
    let resolved =
        check_resolution(group, &plan.exact, &resolved_lock).map_err(AttemptError::Unresolved)?;
    commit_resolution(scratch, root, cargo, resolved_lock, deadline, per_command).await?;
    Ok(resolved)
}

async fn re_resolve(
    scratch: &mut ScratchWorkspace,
    root: &Path,
    cargo: &CargoCommand,
    specs: &[String],
    pins: &[AgePin],
    deadline: Instant,
    per_command: Duration,
) -> Result<String, AttemptError> {
    scratch
        .reset_lock()
        .map_err(|e| AttemptError::Abort(format!("could not reset the copied Cargo.lock: {e}")))?;
    scratch
        .set_pins(pins)
        .map_err(|e| AttemptError::Abort(format!("could not write the temporary pins: {e}")))?;

    let manifest = scratch.manifest_path().into_os_string();
    let mut update: Vec<OsString> =
        vec!["update".into(), "--manifest-path".into(), manifest.clone()];
    for spec in specs {
        update.push("-p".into());
        update.push(spec.into());
    }
    run_cargo(cargo, root, &update, deadline, per_command)
        .await
        .map_err(|e| match e {
            RunError::Failed(message) => AttemptError::Unresolved(message),
            RunError::OutOfTime(message) => AttemptError::OutOfTime(message),
        })?;

    // 固定を外して lock を元の manifest と同じ依存の形に整える。`--workspace` は
    // workspace の member だけを解き直すので、固定で決まった版はそのまま残る
    scratch
        .set_pins(&[])
        .map_err(|e| AttemptError::Abort(format!("could not remove the temporary pins: {e}")))?;
    let reconcile: Vec<OsString> = vec![
        "update".into(),
        "--workspace".into(),
        "--manifest-path".into(),
        manifest,
    ];
    run_cargo(cargo, root, &reconcile, deadline, per_command)
        .await
        .map_err(|e| match e {
            RunError::Failed(message) => {
                AttemptError::Unresolved(format!("could not drop the temporary pins: {message}"))
            }
            RunError::OutOfTime(message) => AttemptError::OutOfTime(message),
        })?;

    let resolved_lock = std::fs::read_to_string(scratch.lock_path()).map_err(|e| {
        AttemptError::Abort(format!("could not read the re-resolved Cargo.lock: {e}"))
    })?;
    Ok(resolved_lock)
}

async fn commit_resolution(
    scratch: &mut ScratchWorkspace,
    root: &Path,
    cargo: &CargoCommand,
    resolved_lock: String,
    deadline: Instant,
    per_command: Duration,
) -> Result<(), AttemptError> {
    // 作業中に利用者やエディタが元の Cargo.toml / Cargo.lock を書き換えていたら、
    // そちらを優先して手を引く
    if !scratch.originals_unchanged() {
        return Err(AttemptError::Abort(
            "Cargo.toml or Cargo.lock changed while depup was rolling back".to_string(),
        ));
    }
    // 置き換えた後に検証の時間が無いと、戻すだけの無駄になる (理由も取り違える)
    if command_timeout(deadline, per_command).is_none() {
        return Err(AttemptError::OutOfTime(BUDGET_EXHAUSTED.to_string()));
    }
    let lock_path = root.join("Cargo.lock");
    write_manifest(&lock_path, &resolved_lock)
        .map_err(|e| AttemptError::Abort(format!("could not write Cargo.lock: {e}")))?;

    // 元の manifest (`=` の固定を持たない) が、この lock をそのまま受け入れるか
    let verify: Vec<OsString> = vec!["update".into(), "--workspace".into(), "--locked".into()];
    if let Err(e) = run_cargo(cargo, root, &verify, deadline, per_command).await {
        let failure = match e {
            RunError::Failed(message) => AttemptError::Abort(format!(
                "Cargo.toml did not accept the re-resolved Cargo.lock: {message}"
            )),
            RunError::OutOfTime(message) => {
                AttemptError::OutOfTime(format!("checking the re-resolved Cargo.lock {message}"))
            }
        };
        // 置いた lock がそのまま残っているときだけ戻す (その間の他者の書き換えは消さない)。
        // 確認から書き戻しまでの間に他のプロセスが書いた変更までは守れない (cargo 自身の
        // コマンドも Cargo.lock を排他せずに書くので、同じ条件になる)
        let ours = std::fs::read_to_string(&lock_path).is_ok_and(|now| now == resolved_lock);
        if ours && let Err(restore) = write_manifest(&lock_path, scratch.original_lock()) {
            let reason = match failure {
                AttemptError::Abort(reason) | AttemptError::OutOfTime(reason) => reason,
                AttemptError::Unresolved(reason) | AttemptError::Broken(reason) => reason,
            };
            return Err(AttemptError::Broken(format!(
                "{reason}; restoring the previous {} also failed ({restore}); {}",
                crate::user_path::display(&lock_path),
                save_backup(scratch.original_lock())
            )));
        }
        return Err(failure);
    }
    scratch.accept_lock(resolved_lock);
    Ok(())
}

/// 元へ戻せなかった Cargo.lock もマニフェストと同じ保護されたディレクトリに退避する。
fn save_backup(content: &str) -> String {
    let state = crate::file_snapshot::FileState {
        bytes: Some(content.as_bytes().to_vec()),
        permissions: None,
    };
    match crate::file_snapshot::save_recovery_copy(&state) {
        Ok(path) => format!(
            "the previous content was saved to {} — copy it back to restore",
            crate::user_path::display(&path)
        ),
        Err(e) => format!("saving the previous content elsewhere also failed ({e})"),
    }
}

/// 解き直した lock で、各 crate が今の版から外れて同じ系列の古い版へ移ったかを確かめる。
/// `=` で固定した crate (`exact`) は目標の版ちょうどでなければならない
fn check_resolution(
    group: &[RollbackCandidate],
    exact: &[PackageKey],
    lock: &str,
) -> Result<Vec<(PackageKey, TogetherOutcome)>, String> {
    let entries = parse_registry_entries(lock);
    group
        .iter()
        .map(|candidate| {
            let outcome =
                resolution_outcome(candidate, &entries, exact.contains(&candidate.key()))?;
            Ok((candidate.key(), outcome))
        })
        .collect()
}

/// lock (`entries`) の上で、1 件が今の版から外れて同じ系列の古い版へ移ったかを判定する。
/// `exact` なら目標の版ちょうどでなければならない
fn resolution_outcome(
    candidate: &RollbackCandidate,
    entries: &RegistryLockEntries,
    exact: bool,
) -> Result<TogetherOutcome, String> {
    let versions = entries
        .get(&candidate.name)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if versions.contains(&candidate.current) {
        return Err(format!(
            "{} {} is still locked after re-resolving",
            candidate.name, candidate.current
        ));
    }
    let in_series: Vec<&String> = versions
        .iter()
        .filter(|version| same_series(version, &candidate.current))
        .collect();
    match in_series.as_slice() {
        [] => Ok(TogetherOutcome::Removed),
        [version] => {
            if compare_versions(version, &candidate.current) != Ordering::Less {
                return Err(format!(
                    "{} moved to {}, which is not older than {}",
                    candidate.name, version, candidate.current
                ));
            }
            if exact && compare_versions(version, &candidate.target) != Ordering::Equal {
                return Err(format!(
                    "{} resolved to {} instead of the pinned {}",
                    candidate.name, version, candidate.target
                ));
            }
            // install 前より古い版まで下げると、それまで使えていた API が消える
            if let Some(minimum) = &candidate.minimum
                && compare_versions(version, minimum) == Ordering::Less
            {
                return Err(format!(
                    "{} resolved to {}, older than {} locked before the install",
                    candidate.name, version, minimum
                ));
            }
            Ok(TogetherOutcome::Resolved((*version).clone()))
        }
        // Cargo は同じ系列の版を 1 つの lock に 2 つ置かないので、ここに来るのは lock が壊れているとき
        _ => Err(format!(
            "{} is locked at several versions of the same series",
            candidate.name
        )),
    }
}

/// workspace の member が Cargo.toml に書いた版要求のうち、今の版を許して目標の版を
/// 許さないもの (= Cargo.toml を変えない限り目標へ戻せない理由)
fn blocking_requirement(
    scratch: &ScratchWorkspace,
    candidate: &RollbackCandidate,
) -> Option<String> {
    let current = semver::Version::parse(&candidate.current).ok()?;
    let target = semver::Version::parse(&candidate.target).ok()?;
    scratch
        .direct_requirements(&candidate.name)
        .into_iter()
        .find(|requirement| {
            semver::VersionReq::parse(requirement)
                .is_ok_and(|req| req.matches(&current) && !req.matches(&target))
        })
}

/// 残り時間から cargo 1 回分の上限を決める。着手する余裕が無ければ None
fn command_timeout(deadline: Instant, per_command: Duration) -> Option<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    (remaining >= MIN_COMMAND_SLICE).then(|| remaining.min(per_command))
}

/// cargo を 1 回起動する。時間予算が尽きていれば起動せず、時間切れは cargo の失敗と
/// 区別して返す
async fn run_cargo(
    cargo: &CargoCommand,
    root: &Path,
    args: &[OsString],
    deadline: Instant,
    per_command: Duration,
) -> Result<String, RunError> {
    let Some(timeout) = command_timeout(deadline, per_command) else {
        return Err(RunError::OutOfTime(BUDGET_EXHAUSTED.to_string()));
    };
    let args: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
    cargo.run(root, &args, timeout).await.map_err(|e| match e {
        CargoError::TimedOut(_) => RunError::OutOfTime(e.to_string()),
        CargoError::Failed(message) => RunError::Failed(message),
    })
}

/// 組の全員に同じ結果を付ける
fn set_all(
    outcomes: &mut HashMap<PackageKey, TogetherOutcome>,
    group: &[RollbackCandidate],
    outcome: &TogetherOutcome,
) {
    for candidate in group {
        outcomes.insert(candidate.key(), outcome.clone());
    }
}

fn finish(
    candidates: &[RollbackCandidate],
    outcomes: HashMap<PackageKey, TogetherOutcome>,
    problems: Vec<String>,
) -> TogetherReport {
    TogetherReport {
        outcomes: in_input_order(candidates, outcomes),
        problems,
    }
}

fn in_input_order(
    candidates: &[RollbackCandidate],
    mut outcomes: HashMap<PackageKey, TogetherOutcome>,
) -> Vec<(RollbackCandidate, TogetherOutcome)> {
    let mut ordered = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        // 同じ組が重複して渡された場合は最初の 1 件だけに結果を付ける
        if let Some(outcome) = outcomes.remove(&candidate.key()) {
            ordered.push((candidate.clone(), outcome));
        }
    }
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_restore_saves_the_lock_in_a_private_recovery_directory() {
        let message = save_backup("original lock\n");
        let path = Path::new(
            message
                .strip_prefix("the previous content was saved to ")
                .and_then(|s| s.strip_suffix(" — copy it back to restore"))
                .unwrap(),
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "original lock\n");
        let directory = path.parent().unwrap();
        assert_ne!(directory, std::env::temp_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = directory.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
    }

    fn candidate(name: &str, current: &str, target: &str) -> RollbackCandidate {
        RollbackCandidate {
            name: name.to_string(),
            current: current.to_string(),
            target: target.to_string(),
            minimum: None,
        }
    }

    fn candidate_with_minimum(
        name: &str,
        current: &str,
        target: &str,
        minimum: &str,
    ) -> RollbackCandidate {
        RollbackCandidate {
            minimum: Some(minimum.to_string()),
            ..candidate(name, current, target)
        }
    }

    fn key(name: &str, version: &str) -> PackageKey {
        (name.to_string(), version.to_string())
    }

    fn lock(packages: &[(&str, &str)]) -> String {
        let mut content = String::from("version = 4\n");
        for (name, version) in packages {
            content.push_str(&format!(
                "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
            ));
        }
        content
    }

    #[test]
    fn restoration_checks_install_time_targets_and_preserves_unrelated_versions() {
        let members = [RestoreCandidate {
            name: "foo".into(),
            current: Some("1.1.0".into()),
            installed: "1.2.0".into(),
            required: true,
        }];
        let before = lock(&[("foo", "1.1.0"), ("solo", "1.0.0")]);
        let installed = lock(&[("foo", "1.2.0"), ("solo", "1.1.0")]);
        let good = lock(&[("foo", "1.2.0"), ("solo", "1.0.0")]);
        assert!(check_restoration(&before, &good, &members, &[], &installed).is_ok());
        let with_edge = before.replace(
            "name = \"solo\"\nversion = \"1.0.0\"",
            "name = \"solo\"\nversion = \"1.0.0\"\ndependencies = ['foo 1.1.0']",
        );
        assert!(
            check_restoration(&with_edge, &good, &members, &[], &installed)
                .unwrap_err()
                .contains("unrelated dependency edges")
        );
        let retargeted = good.replace(
            "name = \"solo\"\nversion = \"1.0.0\"",
            "name = \"solo\"\nversion = \"1.0.0\"\ndependencies = ['foo 1.2.0']",
        );
        assert!(check_restoration(&with_edge, &retargeted, &members, &[], &installed).is_ok());
        let external_table = format!("{before}checksum = 'external'\n");
        assert!(
            check_restoration(&external_table, &good, &members, &[], &installed)
                .unwrap_err()
                .contains("unrelated package table")
        );
        let extra_installed = lock(&[("foo", "1.2.0"), ("solo", "1.1.0"), ("extra", "1.0.0")]);
        let extra_added = lock(&[("foo", "1.2.0"), ("solo", "1.0.0"), ("extra", "1.0.0")]);
        assert!(
            check_restoration(&before, &extra_added, &members, &[], &extra_installed)
                .unwrap_err()
                .contains("add an unrelated")
        );
        let changed_solo = lock(&[("foo", "1.2.0"), ("solo", "1.1.0")]);
        assert!(
            check_restoration(&before, &changed_solo, &members, &[], &installed)
                .unwrap_err()
                .contains("unrelated")
        );
        let third = lock(&[("foo", "1.2.0"), ("solo", "1.0.0"), ("new", "1.3.0")]);
        assert!(
            check_restoration(&before, &third, &members, &[], &installed)
                .unwrap_err()
                .contains("absent from the install-time")
        );
        let incomplete = lock(&[("foo", "1.1.0"), ("foo", "1.2.0"), ("solo", "1.0.0")]);
        assert!(
            check_restoration(&before, &incomplete, &members, &[], &installed)
                .unwrap_err()
                .contains("remained alongside")
        );
    }

    #[tokio::test]
    async fn restoration_unlocks_discarded_series_before_removing_temporary_pins() {
        use crate::test_support::local_registry::{LocalRegistry, TestProject};

        let registry = LocalRegistry::new();
        registry.publish("shared", "0.14.0", &[]);
        registry.publish("shared", "0.15.0", &[]);
        for version in ["1.0.0", "1.1.0"] {
            registry.publish("holder", version, &[("shared", ">=0.14, <0.16")]);
            registry.publish("solo", version, &[]);
        }
        let manifest = "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n\
                        [dependencies]\nholder = '1'\nsolo = '1'\n";
        let project = TestProject::new(&registry, manifest);
        project.cargo_ok(&["generate-lockfile"]);
        let installed = project.read("Cargo.lock");
        project.cargo_ok(&["update", "-p", "holder", "--precise", "1.0.0"]);
        project.cargo_ok(&["update", "-p", "shared", "--precise", "0.14.0"]);
        project.cargo_ok(&["update", "-p", "solo", "--precise", "1.0.0"]);
        let before = project.read("Cargo.lock");
        let cargo = project.cargo_envs().into_iter().fold(
            CargoCommand::new().program(TestProject::cargo_program()),
            |cargo, (key, value)| cargo.env(key, value),
        );

        // holder は両系列を許す。shared 0.14 を解き直さないと、その版が残り、
        // 一時固定を外すときに shared 0.15 が不要として消える (#141)。
        let restored = restore_installed(
            project.path(),
            RestorationScope {
                members: &[
                    RestoreCandidate {
                        name: "holder".into(),
                        current: Some("1.0.0".into()),
                        installed: "1.1.0".into(),
                        required: true,
                    },
                    RestoreCandidate {
                        name: "shared".into(),
                        current: None,
                        installed: "0.15.0".into(),
                        required: true,
                    },
                ],
                // 同じ ID の重複や、すでに消えた版で復元を妨げない。
                discarded: &[
                    key("shared", "0.14.0"),
                    key("shared", "0.14.0"),
                    key("absent", "1.0.0"),
                ],
                installed: &installed,
                expected_lock: &before,
            },
            &cargo,
            Instant::now() + Duration::from_secs(120),
            Duration::from_secs(60),
        )
        .await
        .expect("巻き戻しで追加された別系列も解き直して復元すること");
        assert_eq!(project.read("Cargo.lock"), restored);
        assert_eq!(project.read("Cargo.toml"), manifest);
        assert_eq!(project.locked_versions("holder"), ["1.1.0"]);
        assert_eq!(project.locked_versions("shared"), ["0.15.0"]);
        // 独立した依存の差し戻しは保持する。
        assert_eq!(project.locked_versions("solo"), ["1.0.0"]);
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn restoration_accepts_cargos_cross_series_rewiring_and_keeps_independent_rollbacks() {
        use crate::test_support::local_registry::{LocalRegistry, TestProject};

        let registry = LocalRegistry::new();
        registry.publish("shared", "0.1.0", &[]);
        registry.publish("holder", "1.0.0", &[("shared", ">=0.1, <0.3")]);
        registry.publish("keep-old", "1.0.0", &[("shared", "=0.1.0")]);
        registry.publish("foo", "1.0.1", &[]);
        registry.publish("solo", "1.0.1", &[]);
        let manifest = "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2024'\n\
                        [dependencies]\nfoo = '1'\nsolo = '1'\nholder = '1'\nkeep-old = '1'\n";
        let project = TestProject::new(&registry, manifest);
        project.cargo_ok(&["generate-lockfile"]);
        registry.publish("shared", "0.2.0", &[]);
        registry.publish("keep-new", "1.0.0", &[("shared", "=0.2.0")]);
        let manifest = format!("{manifest}keep-new = '1'\n");
        project.write("Cargo.toml", &manifest);
        project.cargo_ok(&["update", "--workspace"]);
        let before = project.read("Cargo.lock");
        let holder = key("holder", "1.0.0");
        assert_eq!(
            LockGraph::from_lock_content(&before).dependencies(&holder),
            vec![key("shared", "0.1.0")]
        );

        registry.publish("foo", "1.0.2", &[]);
        registry.publish("solo", "1.0.2", &[]);
        project.cargo_ok(&["update"]);
        let installed = project.read("Cargo.lock");
        project.write("Cargo.lock", &before);
        project.cargo_ok(&["update", "--workspace", "--locked"]);
        let cargo = project.cargo_envs().into_iter().fold(
            CargoCommand::new().program(TestProject::cargo_program()),
            |cargo, (key, value)| cargo.env(key, value),
        );
        let restored = restore_installed(
            project.path(),
            RestorationScope {
                members: &[RestoreCandidate {
                    name: "foo".into(),
                    current: Some("1.0.1".into()),
                    installed: "1.0.2".into(),
                    required: true,
                }],
                discarded: &[],
                installed: &installed,
                expected_lock: &before,
            },
            &cargo,
            Instant::now() + Duration::from_secs(60),
            Duration::from_secs(20),
        )
        .await
        .expect("Cargo's own edge rewiring must not abort selective restoration");
        assert_eq!(project.read("Cargo.lock"), restored);
        assert_eq!(project.read("Cargo.toml"), manifest);
        assert_eq!(project.locked_versions("foo"), ["1.0.2"]);
        assert_eq!(project.locked_versions("solo"), ["1.0.1"]);
        assert_eq!(project.locked_versions("shared"), ["0.1.0", "0.2.0"]);
        assert_eq!(
            LockGraph::from_lock_content(&restored).dependencies(&holder),
            vec![key("shared", "0.2.0")]
        );
        project.cargo_ok(&["update", "--workspace", "--locked"]);
    }

    #[tokio::test]
    async fn restoration_can_prune_a_reintroduced_supporting_dependency() {
        use crate::test_support::local_registry::{LocalRegistry, TestProject};
        let registry = LocalRegistry::new();
        registry
            .publish("shared", "0.1.0", &[])
            .publish("shared", "0.2.0", &[])
            .publish("foo", "1.0.0", &[("shared", ">=0.1, <0.3")])
            .publish("foo", "1.1.0", &[("shared", ">=0.1, <0.3")])
            .publish("keep-old", "1.0.0", &[("shared", "=0.1.0")]);
        let manifest = "[package]\nname='example'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nfoo='1'\nkeep-old='1'\n";
        let project = TestProject::new(&registry, manifest);
        project.cargo_ok(&["generate-lockfile"]);
        let installed = project.read("Cargo.lock");
        project.cargo_ok(&["update", "-p", "foo", "--precise", "1.0.0"]);
        let before = project.read("Cargo.lock");
        let cargo = project.cargo_envs().into_iter().fold(
            CargoCommand::new().program(TestProject::cargo_program()),
            |cargo, (key, value)| cargo.env(key, value),
        );
        let mut members = [
            RestoreCandidate {
                name: "foo".into(),
                current: Some("1.0.0".into()),
                installed: "1.1.0".into(),
                required: true,
            },
            RestoreCandidate {
                name: "shared".into(),
                current: None,
                installed: "0.2.0".into(),
                required: false,
            },
        ];
        let result = restore_installed(
            project.path(),
            RestorationScope {
                members: &members,
                discarded: &[],
                installed: &installed,
                expected_lock: &before,
            },
            &cargo,
            Instant::now() + Duration::from_secs(60),
            Duration::from_secs(20),
        )
        .await
        .expect("a pruned supporting dependency must not abort restoration");
        assert_eq!(project.read("Cargo.lock"), result);
        assert_eq!(project.read("Cargo.toml"), manifest);
        assert_eq!(project.locked_versions("foo"), ["1.1.0"]);
        assert_eq!(project.locked_versions("shared"), ["0.1.0"]);
        project.cargo_ok(&["update", "--workspace", "--locked"]);
        // 到達可能でも、明示的な主対象の欠落へは同じ例外を広げない。
        members[1].required = true;
        assert!(
            check_restoration(&before, &result, &members, &[], &installed)
                .unwrap_err()
                .contains("shared did not return")
        );
    }

    #[test]
    fn restoration_preserves_edge_multiplicity_and_sources() {
        let members = [RestoreCandidate {
            name: "foo".into(),
            current: Some("1.1.0".into()),
            installed: "1.2.0".into(),
            required: true,
        }];
        let before = lock(&[("foo", "1.1.0"), ("shared", "0.1.0"), ("shared", "0.2.0")]);
        let after = before.replace("version = \"1.1.0\"", "version = \"1.2.0\"");
        let holder = |lock: &str, edges: &str| {
            format!(
                "{lock}\n[[package]]\nname = 'holder'\nversion = '1.0.0'\ndependencies = [{edges}]\n"
            )
        };
        let before = holder(&before, "'shared 0.1.0', 'shared 0.1.0'");
        let restored = holder(&after, "'shared 0.2.0', 'shared 0.2.0'");
        assert!(check_restoration(&before, &restored, &members, &[], &after).is_ok());
        let lost_edge = holder(&after, "'shared 0.2.0'");
        assert!(check_restoration(&before, &lost_edge, &members, &[], &after).is_err());

        for source in [
            "registry+https://example.invalid/index",
            "git+https://example.invalid/shared#1234567",
        ] {
            let external =
                format!("\n[[package]]\nname = 'shared'\nversion = '0.2.0'\nsource = '{source}'\n");
            let before = format!("{before}{external}");
            let reference_source = source.split('#').next().unwrap();
            let restored = format!(
                "{}{external}",
                holder(
                    &after,
                    &format!(
                        "'shared 0.2.0 ({reference_source})', 'shared 0.2.0 ({reference_source})'"
                    )
                )
            );
            assert!(check_restoration(&before, &restored, &members, &[], &after).is_err());
        }
    }

    /// 固定した crate が目標の版に、固定していない crate も今より古い同じ系列の版に移れば成功
    #[test]
    fn test_check_resolution_accepts_pinned_and_derived_versions() {
        let group = vec![
            candidate("fam-a", "1.0.2", "1.0.1"),
            candidate("fam-core", "1.0.2", "1.0.1"),
        ];
        let resolved = check_resolution(
            &group,
            &[key("fam-a", "1.0.2")],
            &lock(&[("fam-a", "1.0.1"), ("fam-core", "1.0.0")]),
        )
        .unwrap();
        assert_eq!(
            resolved,
            vec![
                (
                    ("fam-a".to_string(), "1.0.2".to_string()),
                    TogetherOutcome::Resolved("1.0.1".to_string())
                ),
                (
                    ("fam-core".to_string(), "1.0.2".to_string()),
                    TogetherOutcome::Resolved("1.0.0".to_string())
                ),
            ]
        );
    }

    /// 今の版が残っていれば失敗
    #[test]
    fn test_check_resolution_rejects_still_locked_version() {
        let group = vec![candidate("fam-a", "1.0.2", "1.0.1")];
        let err = check_resolution(&group, &[], &lock(&[("fam-a", "1.0.2")])).unwrap_err();
        assert!(err.contains("still locked"), "{err}");
    }

    /// 固定した crate が目標と違う版に落ちたら失敗 (固定が効いていない)
    #[test]
    fn test_check_resolution_rejects_pinned_crate_on_other_version() {
        let group = vec![candidate("fam-a", "1.0.2", "1.0.1")];
        let err = check_resolution(
            &group,
            &[key("fam-a", "1.0.2")],
            &lock(&[("fam-a", "1.0.0")]),
        )
        .unwrap_err();
        assert!(err.contains("instead of the pinned"), "{err}");
    }

    /// 同じ系列の版が lock から消えたら、依存が無くなって外れたものとして扱う
    #[test]
    fn test_check_resolution_reports_removed_crate() {
        let group = vec![candidate("tokio", "1.53.1", "1.53.0")];
        let resolved = check_resolution(&group, &[], &lock(&[("tokio", "0.2.25")])).unwrap();
        assert_eq!(resolved[0].1, TogetherOutcome::Removed);
    }

    /// 同名でも別系列の版 (`syn 1.x` と `syn 2.x`) は取り違えない
    #[test]
    fn test_check_resolution_matches_by_series() {
        let group = vec![candidate("syn", "2.0.90", "2.0.80")];
        let resolved = check_resolution(
            &group,
            &[key("syn", "2.0.90")],
            &lock(&[("syn", "1.0.109"), ("syn", "2.0.80")]),
        )
        .unwrap();
        assert_eq!(
            resolved[0].1,
            TogetherOutcome::Resolved("2.0.80".to_string())
        );
    }

    /// 今より新しい版へ動いたものは差し戻しではないので失敗
    #[test]
    fn test_check_resolution_rejects_newer_version() {
        let group = vec![candidate("fam-a", "1.0.2", "1.0.1")];
        let err = check_resolution(&group, &[], &lock(&[("fam-a", "1.0.3")])).unwrap_err();
        assert!(err.contains("not older than"), "{err}");
    }

    /// 結果は入力順に並び、重複した組には 1 回だけ結果を付ける
    #[test]
    fn test_in_input_order_keeps_order_and_drops_duplicates() {
        let a = candidate("a", "1.0.1", "1.0.0");
        let b = candidate("b", "1.0.1", "1.0.0");
        let mut outcomes = HashMap::new();
        outcomes.insert(b.key(), TogetherOutcome::Removed);
        outcomes.insert(a.key(), TogetherOutcome::Resolved("1.0.0".to_string()));

        let ordered = in_input_order(&[a.clone(), b.clone(), a.clone()], outcomes);

        assert_eq!(
            ordered,
            vec![
                (a, TogetherOutcome::Resolved("1.0.0".to_string())),
                (b, TogetherOutcome::Removed),
            ]
        );
    }

    /// 試す順: 全員を `=` → 頂点だけ `=` → 全員を目標以下の範囲
    #[test]
    fn test_pin_plans_order() {
        let group = vec![
            candidate("web-sys", "0.3.106", "0.3.105"),
            candidate("js-sys", "0.3.106", "0.3.105"),
            candidate("wasm-bindgen", "0.2.129", "0.2.128"),
        ];
        let plans = pin_plans(&group, &[key("web-sys", "0.3.106")]);

        assert_eq!(plans.len(), 3);
        assert_eq!(
            plans[0]
                .pins
                .iter()
                .map(|p| p.requirement.as_str())
                .collect::<Vec<_>>(),
            vec!["=0.3.105", "=0.3.105", "=0.2.128"]
        );
        assert_eq!(plans[0].exact.len(), 3);
        assert_eq!(plans[1].pins.len(), 1);
        assert_eq!(plans[1].pins[0].name, "web-sys");
        assert_eq!(plans[1].exact, vec![key("web-sys", "0.3.106")]);
        assert_eq!(
            plans[2]
                .pins
                .iter()
                .map(|p| p.requirement.as_str())
                .collect::<Vec<_>>(),
            vec![
                ">=0.3.0, <=0.3.105",
                ">=0.3.0, <=0.3.105",
                ">=0.2.0, <=0.2.128"
            ]
        );
        assert!(plans[2].exact.is_empty());
    }

    /// 頂点が全員 (互いに依存しない) なら「頂点だけ」の手は全員の手と同じなので省く
    #[test]
    fn test_pin_plans_skips_tops_plan_when_everyone_is_a_top() {
        let group = vec![
            candidate("a", "1.0.1", "1.0.0"),
            candidate("b", "1.0.1", "1.0.0"),
        ];
        let plans = pin_plans(&group, &[key("a", "1.0.1"), key("b", "1.0.1")]);
        assert_eq!(plans.len(), 2);
        assert!(plans[1].exact.is_empty());
    }

    /// 系列の下限: 1.x は `1.0.0`、0.x は `0.x.0`、0.0.x は範囲にできない
    #[test]
    fn test_series_floor_and_at_most_pin() {
        assert_eq!(series_floor("1.4.9").as_deref(), Some("1.0.0"));
        assert_eq!(series_floor("0.2.128").as_deref(), Some("0.2.0"));
        assert_eq!(series_floor("0.0.7"), None);
        assert_eq!(series_floor("not-a-version"), None);
        assert_eq!(
            at_most_pin(&candidate("tiny", "0.0.8", "0.0.7")).requirement,
            "=0.0.7"
        );
    }

    /// 範囲固定の下端は、install 前の lock の版が系列の最初の版より新しければそちら
    #[test]
    fn test_at_most_pin_uses_version_locked_before_install_as_floor() {
        assert_eq!(
            at_most_pin(&candidate_with_minimum(
                "tokio", "1.53.1", "1.52.0", "1.50.0"
            ))
            .requirement,
            ">=1.50.0, <=1.52.0"
        );
        // 下限と目標が同じなら範囲にならないので `=`
        assert_eq!(
            at_most_pin(&candidate_with_minimum(
                "tokio", "1.53.1", "1.50.0", "1.50.0"
            ))
            .requirement,
            "=1.50.0"
        );
        // 別系列の古い下限は使わない
        assert_eq!(
            at_most_pin(&candidate_with_minimum(
                "syn", "2.0.90", "2.0.80", "1.0.109"
            ))
            .requirement,
            ">=2.0.0, <=2.0.80"
        );
    }

    /// 解き直した結果が install 前の版より古くなったら失敗にする
    #[test]
    fn test_check_resolution_rejects_version_below_minimum() {
        let group = vec![candidate_with_minimum(
            "tokio", "1.53.1", "1.52.0", "1.50.0",
        )];
        let err = check_resolution(&group, &[], &lock(&[("tokio", "1.49.0")])).unwrap_err();
        assert!(err.contains("locked before the install"), "{err}");
        let resolved = check_resolution(&group, &[], &lock(&[("tokio", "1.50.0")])).unwrap();
        assert_eq!(
            resolved[0].1,
            TogetherOutcome::Resolved("1.50.0".to_string())
        );
    }

    /// 残り時間が cargo 1 回分に満たなければ着手しない
    #[test]
    fn test_command_timeout_requires_minimum_slice() {
        let now = Instant::now();
        assert_eq!(command_timeout(now, Duration::from_secs(120)), None);
        let later = now + Duration::from_secs(600);
        assert_eq!(
            command_timeout(later, Duration::from_secs(120)),
            Some(Duration::from_secs(120))
        );
    }
}
