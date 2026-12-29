//! 版の一覧に公開日がないレジストリで、判定に必要な日付だけを取得する。

use super::{CandidateError, Orchestrator};
use crate::domain::{ChangeLevel, Dependency, Language, SkipReason, UpdateResult, VersionSpecKind};
use crate::registry::RegistryAdapter;
use crate::registry::versions::SharedVersions;
use crate::update::{UpdateJudge, VersionInfo, compare_dependency_versions};
use std::sync::Arc;

#[cfg(test)]
mod tests;

/// 1 依存で、age の判定のためにタグの公開日を取得する回数の上限。
/// 1 回につき選んだタグの GitHub Release を問い合わせる。
const MAX_TAG_DATE_LOOKUPS: usize = 5;

/// 公開日を必要とする判定の段階。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DateCheck {
    /// レジストリから版の一覧を取得した直後。
    Initial,
    /// OSV の先読み結果を使わず同じ候補を再判定する。タグの再照会は不要。
    Recheck,
    /// OSV で除外した版を取り除いて再判定する。
    AfterExclusion,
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

impl Orchestrator {
    pub(super) async fn resolve_release_dates(
        &self,
        dep: &Dependency,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        judge: &UpdateJudge,
        versions: SharedVersions,
        stage: DateCheck,
    ) -> Result<SharedVersions, CandidateError> {
        // Maven では毎回、残った版から選び直した候補の公開日を確かめる。
        let versions = self
            .resolve_java_release_dates(dep, adapter, judge, versions)
            .await
            .map_err(CandidateError::Failed)?;
        // Go は OSV で候補を除外した後も、次の候補の公開日が必要になる。
        match (dep.language, stage) {
            (Language::Swift | Language::Go, DateCheck::Initial)
            | (Language::Go, DateCheck::AfterExclusion)
                if judge.age_cutoff().is_some() =>
            {
                self.resolve_tag_release_dates(dep, adapter, judge, versions, stage)
                    .await
            }
            _ => Ok(versions),
        }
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
        stage: DateCheck,
    ) -> Result<SharedVersions, CandidateError> {
        let candidates = judge.release_date_candidates(dep, &versions);
        let mut lookups = 0;
        // 内側は更新先を探す。外側は更新幅による見送りかどうかを判定するためだけに使う。
        let within = candidates.within.into_iter().map(|i| (i, true));
        let beyond = candidates.beyond.into_iter().map(|i| (i, false));
        for (index, within_limit) in within.chain(beyond) {
            let info = &mut Arc::make_mut(&mut versions)[index];
            match self
                .check_tag_date(dep, adapter, judge, info, &mut lookups)
                .await?
            {
                TagCheck::Rejected => continue,
                TagCheck::OutOfLookups if within_limit => {
                    return Err(CandidateError::ReleaseDateUnchecked(info.version.clone()));
                }
                TagCheck::Admitted | TagCheck::OutOfLookups => return Ok(versions),
            }
        }
        // Go の初回判定で更新先がなく、現在版の日付次第で「最新」「公開直後」を
        // 区別できるときだけ確認する。OSV が更新先を退けた後の再選択では不要。
        if stage == DateCheck::Initial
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
    ) -> Result<TagCheck, CandidateError> {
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
                        .map_err(CandidateError::Failed)?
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
        let current = if dep.version_spec.kind == VersionSpecKind::Exact {
            Some(maven_current_index(dep, &versions).ok_or_else(|| {
                format!(
                    "current version {} is absent from Maven metadata",
                    dep.version()
                )
            })?)
        } else {
            None
        };

        // 各周回で新しい候補を1つ解決する。min_age を満たさない候補は
        // 次の周回で除外し、古い候補をフォールバック先として残す。
        for _ in 0..=versions.len() {
            let target = match judge.judge(dep, &versions) {
                UpdateResult::Update { new_version, .. } => {
                    let index = versions
                        .iter()
                        .position(|info| info.version == new_version)
                        .ok_or_else(|| {
                            format!("selected Maven version {new_version} is absent from metadata")
                        })?;
                    Some((index, false))
                }
                UpdateResult::Skip {
                    reason: SkipReason::AlreadyLatest,
                    ..
                } if self.args.verbose => current.map(|index| (index, false)),
                UpdateResult::Skip {
                    reason: SkipReason::ChangeLevelLimited(max),
                    ..
                } if judge.age_cutoff().is_some() => {
                    maven_beyond_limit(dep, judge, &versions, max).map(|index| (index, true))
                }
                _ => None,
            };
            let Some((index, checking_limit)) = target else {
                return Ok(versions);
            };
            let info = &versions[index];
            if info.released_at.is_some() || judge.exempts_age(dep, info) {
                return Ok(versions);
            }
            let selected = &info.version;
            let date = self
                .versions
                .release_date(adapter, &dep.name, selected)
                .await?
                .ok_or_else(|| format!("release date unavailable for {selected}"))?;
            let info = &mut Arc::make_mut(&mut versions)[index];
            info.released_at = Some(date);
            if checking_limit && judge.admits_age(dep, info) {
                return Ok(versions);
            }
        }
        Err("could not resolve Maven release dates".to_string())
    }
}

/// Maven は同じ版を複数の綴りで返す。完全一致を優先し、なければ最初の同値な版を使う。
fn maven_current_index(dep: &Dependency, versions: &[VersionInfo]) -> Option<usize> {
    versions
        .iter()
        .position(|info| info.version == dep.version())
        .or_else(|| {
            versions.iter().position(|info| {
                compare_dependency_versions(dep, &info.version, dep.version()).is_eq()
            })
        })
}

/// 更新幅を超えた版のうち、公開日をまだ確かめていない最新版を返す。
fn maven_beyond_limit(
    dep: &Dependency,
    judge: &UpdateJudge,
    versions: &[VersionInfo],
    max: ChangeLevel,
) -> Option<usize> {
    let mut selected: Option<&VersionInfo> = None;
    for info in judge.candidates_before_age(dep, versions) {
        if !compare_dependency_versions(dep, &info.version, dep.version()).is_gt()
            || ChangeLevel::from_versions(dep.version(), &info.version)
                .is_none_or(|level| level <= max)
        {
            continue;
        }
        // 制限外の新版が一つでも待機期間を満たせば、他の版の日時は見送り理由に影響しない。
        if info.released_at.is_some() {
            if judge.admits_age(dep, info) {
                return None;
            }
        } else if judge.exempts_age(dep, info) {
            return None;
        } else if selected.is_none_or(|old| {
            !compare_dependency_versions(dep, &info.version, &old.version).is_lt()
        }) {
            selected = Some(info);
        }
    }
    let selected = selected?;
    versions
        .iter()
        .position(|info| info.version == selected.version)
}
