//! OSV で候補を照会し、除外した版を記録しながら同じ条件で次の候補を選ぶ。

use super::release_dates::DateCheck;
use super::{CandidateError, Orchestrator, OrchestratorError};
use crate::domain::{Dependency, SkipReason, UpdateResult};
use crate::osv::{Advisory, Assessment, OsvCheck, OsvChecker};
use crate::registry::RegistryAdapter;
use crate::registry::versions::SharedVersions;
use crate::update::{UpdateJudge, VersionInfo, compare_dependency_versions};
use indicatif::ProgressBar;
use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::Arc;

#[cfg(test)]
#[path = "osv_tests.rs"]
mod tests;

impl Orchestrator {
    /// 通常の判定と Cargo の再選択で、同じ条件で照会先を決める。
    pub(super) fn osv_context<'a>(
        &'a self,
        dep: &Dependency,
        bar: Option<&'a ProgressBar>,
        baseline: Option<&'a str>,
        warnings: &'a mut Vec<OrchestratorError>,
    ) -> Option<OsvJudgeContext<'a>> {
        let (checker, ecosystem) = self.osv_for_package(dep.language, &dep.name)?;
        Some(OsvJudgeContext {
            checker,
            ecosystem,
            bar,
            baseline,
            warnings,
        })
    }
}

pub(super) struct OsvJudgeContext<'a> {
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
    /// 再選択のためにまとめて問い合わせた版。
    prepared: HashSet<String>,
    /// 新しい advisory を持ち込まずに、既存の問題を減らす候補
    improvement: Option<OsvFallback>,
    /// 重大度の低い advisory を持ち込む代わりに、より重い問題を解消する候補
    tradeoff: Option<OsvFallback>,
}

impl OsvFallbacks {
    /// 先読みは通常の判定で選べる版に限る。選択順は応答の到着順に依存しない。
    async fn prepare(
        &mut self,
        context: &OsvJudgeContext<'_>,
        dep: &Dependency,
        judge: &UpdateJudge,
        allowed: &[VersionInfo],
        target: &str,
    ) {
        if self.chain.is_empty() || self.prepared.contains(target) {
            return;
        }
        let versions = osv_fallback_versions(
            dep,
            allowed
                .iter()
                .filter(|v| judge.judge(dep, std::slice::from_ref(*v)).is_update())
                .map(|v| v.version.as_str()),
        );
        context
            .checker
            .prepare_fallbacks(context.ecosystem, &dep.name, &versions)
            .await;
        self.prepared.extend(versions);
        self.prepared.insert(target.to_owned());
    }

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

    /// 除外した版を警告に加え、最終結果の履歴に残す文言を返す。
    fn record_rejection(
        &mut self,
        dep: &Dependency,
        target: &str,
        advisories: Vec<Advisory>,
        baseline_error: Option<String>,
        live_details: bool,
    ) -> String {
        if let Some(error) = baseline_error {
            self.warn(
                dep,
                format!("baseline OSV check failed; risk-reduction exception disabled: {error}"),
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
        osv_println(self.bar, &line, live_details);

        self.warnings.push(OrchestratorError::OsvCandidateExcluded {
            package: dep.name.clone(),
            version: target.to_owned(),
            advisories: ids,
        });
        format!("{target} ({detail})")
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

/// 最初の判定を一度だけ使う。候補を除外するたび、残った版の公開日と更新条件を確かめ直す。
pub(super) async fn judge_with_osv(
    orchestrator: &Orchestrator,
    adapter: &(dyn RegistryAdapter + Send + Sync),
    judge: &UpdateJudge,
    dep: &Dependency,
    versions: impl Into<SharedVersions>,
    mut initial: Option<UpdateResult>,
    context: &mut OsvJudgeContext<'_>,
) -> Result<UpdateResult, CandidateError> {
    let bar = context.bar;
    let checker = context.checker;
    let ecosystem = context.ecosystem;
    let live_details = orchestrator.live_osv_details();
    let mut allowed = versions.into();
    let mut locked_baseline_safe: Option<bool> = None;
    let mut fallbacks = OsvFallbacks::default();
    let baseline_versions: Vec<_> = context.baseline.into_iter().map(str::to_owned).collect();
    let last_result = loop {
        let result = if let Some(result) = initial.take() {
            result
        } else {
            let stage = if fallbacks.chain.is_empty() {
                DateCheck::Recheck
            } else {
                DateCheck::AfterExclusion
            };
            allowed = orchestrator
                .resolve_release_dates(dep, adapter, judge, allowed, stage)
                .await?;
            judge.judge(dep, &allowed)
        };

        let UpdateResult::Update {
            new_version: target,
            ..
        } = &result
        else {
            break result;
        };
        let target = target.clone();

        // lock より古い版を書いても、解決済みの脆弱な版がそのまま残り得る。
        // lock が安全と確認できる場合は、従来どおり manifest の下限を上げられる。
        let cause = if let Some(baseline) = context.baseline
            && compare_dependency_versions(dep, &target, baseline) == std::cmp::Ordering::Less
            && !context
                .locked_baseline_is_safe(dep, baseline, &mut locked_baseline_safe)
                .await
        {
            fallbacks.chain.push(format!(
                "{target} (below vulnerable or unconfirmed locked baseline {baseline})"
            ));
            OsvExclusion::BelowLockedBaseline
        } else {
            if let Some(b) = bar {
                b.set_message(format!("OSV: {} {}", dep.name, target));
            }
            fallbacks
                .prepare(context, dep, judge, &allowed, &target)
                .await;
            match checker
                .assess_versions(
                    ecosystem,
                    &dep.name,
                    &baseline_versions,
                    std::slice::from_ref(&target),
                    orchestrator.osv_risk_tradeoff_enabled(),
                )
                .await
            {
                Ok(Assessment::Safe) => {
                    let result = result.with_osv_checked(true);
                    if fallbacks.chain.is_empty() {
                        return Ok(result);
                    }
                    let line = format!(
                        "  ↓ {}: skipped {} due to OSV → using {}",
                        dep.name,
                        fallbacks.chain.join(", "),
                        target
                    );
                    osv_println(bar, &line, live_details);
                    return Ok(result.with_osv_skipped(fallbacks.chain));
                }
                Ok(Assessment::Tradeoff(report)) => {
                    // 保留してから退けた版に数える。逆にすると、採用する版自身が退けた版の記録に入る。
                    fallbacks.hold(result, report);
                    fallbacks.chain.push(format!(
                        "{target} (known vulnerabilities; trade-off candidate)"
                    ));
                    OsvExclusion::Tradeoff
                }
                Ok(Assessment::Rejected {
                    advisories,
                    baseline_error,
                    ..
                }) => {
                    let reason = context.record_rejection(
                        dep,
                        &target,
                        advisories,
                        baseline_error,
                        live_details,
                    );
                    fallbacks.chain.push(reason);
                    OsvExclusion::Rejected
                }
                Err(e) => {
                    let line = format!("  ⚠ OSV check failed for {} {}: {}", dep.name, target, e);
                    osv_println(bar, &line, live_details);
                    context.warn(dep, format!("OSV check failed for {target}: {e}"));
                    break result;
                }
            }
        };
        if let ControlFlow::Break(end) = context.exclude_or_finish(
            dep,
            Arc::make_mut(&mut allowed),
            &target,
            cause,
            &mut fallbacks,
            live_details,
        ) {
            return end.map_err(CandidateError::Failed);
        }
    };

    // 候補を使い切った場合も、OSV が応答しない場合も、保留した版を優先する。
    // 除外済みの版があれば、未確認の候補を採用せずに診断を付ける。
    if let Some(outcome) = fallbacks.finish_preferred(bar, &dep.name, live_details) {
        return Ok(outcome);
    }
    if fallbacks.chain.is_empty() {
        return Ok(last_result);
    }
    Ok(context
        .blocked_skip(judge, dep, &allowed, fallbacks.chain, last_result)
        .await)
}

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
