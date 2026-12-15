//! Cargo の Git 依存。マニフェストの候補と install 後の実際の SHA を同じ規則で検査する。
use super::*;
use crate::domain::GitSource;
use crate::registry::{GitAge, GitRemoteRefs};

const TAG_DATE_LIMIT: usize = 20;

impl Orchestrator {
    pub(super) async fn audit_git_changes(
        &self,
        content: &str,
        baseline: &crate::manifest::GitBaseline,
        policy: &AgePolicy,
        cutoff: chrono::DateTime<chrono::Utc>,
        result: &mut LockAgeAuditResult,
    ) {
        use crate::cargo_rollback::audit::RemainingAge;
        use crate::domain::LockAgeExemption;
        let github = GitHubTagsAdapter::new(self.client.clone());
        let installed = crate::manifest::git_baseline(content);
        for (name, _, source) in installed.difference(baseline) {
            let Some(entry) = crate::manifest::parse_git_source(source)
                .filter(|e| matches!(e.commit.len(), 40 | 64))
            else {
                result
                    .problems
                    .push(format!("invalid Git source in Cargo.lock for {name}"));
                continue;
            };
            let tag = match &entry.reference {
                GitReference::Tag(name) => Some(name.as_str()),
                _ => None,
            };
            let age = self
                .git_remote
                .age(
                    &github,
                    &policy.exemptions,
                    cutoff,
                    &entry.url,
                    &entry.commit,
                    tag,
                )
                .await;
            let version = format!("git#{}", entry.commit);
            let failure = match age {
                GitAge::Eligible(_) => continue,
                GitAge::Exempt(age_exemption) => {
                    result.exemptions.push(LockAgeExemption {
                        name: name.clone(),
                        version,
                        age_exemption,
                    });
                    continue;
                }
                GitAge::TooNew(_) => RemainingAge::TooNew,
                GitAge::Unknown => RemainingAge::Unverified,
            };
            result.remaining.insert((name.clone(), version), failure);
        }
    }

    pub(super) async fn judge_git_dependency(
        &self,
        dep: &Dependency,
        judge: &UpdateJudge,
    ) -> UpdateResult {
        let Some(git) = dep.git_source.as_ref() else {
            return UpdateResult::skip(
                dep.clone(),
                SkipReason::ParseError("missing git source".into()),
            );
        };
        let github = GitHubTagsAdapter::new(self.client.clone());
        if let GitReference::Rev(rev) = &git.reference {
            let Some(cutoff) = judge.age_cutoff() else {
                return UpdateResult::skip_pinned(dep.clone());
            };
            // 固定した SHA を既定ブランチの先端に置き換えない。
            let sha = git
                .current_commit
                .as_deref()
                .filter(|sha| sha.starts_with(&rev.to_ascii_lowercase()))
                .unwrap_or(rev);
            let age = self
                .git_remote
                .age(&github, judge.age_exemptions(), cutoff, &git.url, sha, None)
                .await;
            return current(dep, SkipReason::Pinned, age);
        }
        let refs = match self.git_remote.fetch(&git.url).await {
            Ok(refs) => refs,
            Err(e) => return UpdateResult::skip_fetch_failed(dep.clone(), e.to_string()),
        };
        let latest = match &git.reference {
            GitReference::Tag(tag) => {
                return self
                    .judge_git_tag(dep, git, tag, judge, &refs, &github)
                    .await;
            }
            GitReference::Branch(branch) => refs.branch_commit(branch),
            GitReference::DefaultBranch => refs.head_commit(),
            GitReference::Rev(_) => unreachable!(),
        };
        let Some(latest) = latest else {
            return UpdateResult::skip_fetch_failed(
                dep.clone(),
                format!("{} not found on remote", git.reference),
            );
        };
        let update = compare_and_update_commit(dep, latest, git.current_commit.as_deref());
        let Some(cutoff) = judge.age_cutoff() else {
            return update;
        };
        let age = self
            .git_remote
            .age(
                &github,
                judge.age_exemptions(),
                cutoff,
                &git.url,
                latest,
                None,
            )
            .await;
        if update.is_skip() {
            return current(dep, SkipReason::AlreadyLatest, age);
        }
        candidate(dep, latest, age)
    }

    async fn judge_git_tag(
        &self,
        dep: &Dependency,
        git: &GitSource,
        tag: &str,
        judge: &UpdateJudge,
        refs: &GitRemoteRefs,
        github: &GitHubTagsAdapter,
    ) -> UpdateResult {
        let tags = refs.all_tag_names();
        let stable = stable_tags(&tags);
        let Some(latest) = stable.first() else {
            return UpdateResult::skip(dep.clone(), SkipReason::NoSuitableVersion);
        };
        if !compare_versions(latest, tag).is_gt() {
            if let Some(cutoff) = judge.age_cutoff() {
                let age = self
                    .git_remote
                    .age(
                        github,
                        judge.age_exemptions(),
                        cutoff,
                        &git.url,
                        refs.tag_commit(tag).unwrap_or_default(),
                        Some(tag),
                    )
                    .await;
                return current(dep, SkipReason::AlreadyLatest, age);
            }
            return UpdateResult::skip_already_latest(dep.clone());
        }
        // 最新タグが更新幅を超えるときは従来どおり据え置く。
        if let Some(max) = self.resolved_max_change()
            && crate::domain::ChangeLevel::from_versions(tag, latest)
                .is_some_and(|level| level > max)
        {
            return UpdateResult::skip(dep.clone(), SkipReason::ChangeLevelLimited(max));
        }
        let Some(cutoff) = judge.age_cutoff() else {
            return UpdateResult::update(dep.clone(), latest.as_str());
        };
        for (index, name) in stable
            .into_iter()
            .take_while(|s| compare_versions(s, tag).is_gt())
            .enumerate()
        {
            if index == TAG_DATE_LIMIT {
                return UpdateResult::skip(
                    dep.clone(),
                    SkipReason::ReleaseDateUnchecked(name.clone()),
                );
            }
            let age = self
                .git_remote
                .age(
                    github,
                    judge.age_exemptions(),
                    cutoff,
                    &git.url,
                    refs.tag_commit(name).unwrap_or_default(),
                    Some(name),
                )
                .await;
            if !matches!(age, GitAge::TooNew(_)) {
                return candidate(dep, name, age);
            }
        }
        UpdateResult::skip(dep.clone(), SkipReason::NoSuitableVersion)
    }
}

fn candidate(dep: &Dependency, version: &str, age: GitAge) -> UpdateResult {
    match age {
        GitAge::Eligible(date) => UpdateResult::update_with_date(dep.clone(), version, date),
        GitAge::Exempt(evidence) => {
            UpdateResult::update(dep.clone(), version).with_age_exemption(Some(evidence))
        }
        GitAge::TooNew(_) => UpdateResult::skip(dep.clone(), SkipReason::NoSuitableVersion),
        GitAge::Unknown => {
            UpdateResult::skip(dep.clone(), SkipReason::ReleaseDateUnknown(version.into()))
        }
    }
}

fn current(dep: &Dependency, reason: SkipReason, age: GitAge) -> UpdateResult {
    match age {
        GitAge::Eligible(date) => {
            UpdateResult::skip_with_optional_date(dep.clone(), reason, Some(date))
        }
        GitAge::Exempt(evidence) => {
            UpdateResult::skip(dep.clone(), reason).with_age_exemption(Some(evidence))
        }
        GitAge::TooNew(date) => UpdateResult::skip_with_optional_date(
            dep.clone(),
            SkipReason::CurrentVersionTooRecent,
            Some(date),
        ),
        GitAge::Unknown => UpdateResult::skip(
            dep.clone(),
            SkipReason::ReleaseDateUnknown(dep.version_spec.display_version()),
        ),
    }
}
