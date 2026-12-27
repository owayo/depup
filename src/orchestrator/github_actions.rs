//! --github-actions で指定されたルートのワークフローとアクション定義だけを更新する。
//! targets.rs がファイルを列挙し、sites.rs が `uses` とコンテナイメージの位置を特定する。

mod inspect;
mod sites;
mod targets;
#[cfg(test)]
mod tests;

use crate::cli::CliArgs;
use crate::domain::{
    ActionResult, ChangeLevel, ReferenceOutcome, UpdateSummary, WorkflowResult, cutoff_from,
};
use crate::file_snapshot::{FileGuard, write_checked};
use crate::orchestrator::{OrchestratorError, OrchestratorResult};
use crate::registry::GitHubTagsAdapter;
use crate::registry::docker_hub::{DockerHub, Image};
use crate::update::UpdateFilter;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use futures::{StreamExt, stream};
use semver::Version;
use sites::{Reference, Site};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use targets::{Limits, Target};

fn is_sha(reference: &str) -> bool {
    reference.len() == 40 && reference.bytes().all(|c| c.is_ascii_hexdigit())
}

/// v4, v4.2, v4.2.1 と v なしを受理する。接尾辞付きタグは対象外。
fn version(tag: &str) -> Option<Version> {
    let numbers = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    if !numbers.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    match numbers.matches('.').count() {
        0 => Version::parse(&format!("{numbers}.0.0")),
        1 => Version::parse(&format!("{numbers}.0")),
        _ => Version::parse(numbers),
    }
    .ok()
}

struct Tag {
    name: String,
    version: Version,
    sha: String,
    eligible: Option<Result<bool, String>>,
}

struct ActionTags {
    candidates: Vec<Tag>,
    // 短いタグを更新候補から外した後も、現在版を調べるために参照先を残す。
    floating: HashMap<String, String>,
}

impl ActionTags {
    fn new(tags: Vec<(String, String)>) -> Self {
        let mut candidates: Vec<_> = tags
            .into_iter()
            .filter_map(|(name, sha)| {
                Some(Tag {
                    version: version(&name)?,
                    name,
                    sha,
                    eligible: None,
                })
            })
            .collect();
        // v4 が v4.3.0 と同じ SHA でも、v4 の古い公開日で v4.3.0 の age を
        // すり抜けてはいけない。下位のタグが存在する系列の別名だけを除外する。
        let mut majors = HashSet::new();
        let mut minors = HashSet::new();
        let mut floating = HashMap::new();
        for tag in &candidates {
            if tag.name.contains('.') {
                majors.insert(tag.version.major);
            }
            if tag.name.matches('.').count() == 2 {
                minors.insert((tag.version.major, tag.version.minor));
            } else {
                floating.insert(tag.name.clone(), tag.sha.clone());
            }
        }
        candidates.retain(|t| match t.name.matches('.').count() {
            0 => !majors.contains(&t.version.major),
            1 => !minors.contains(&(t.version.major, t.version.minor)),
            _ => true,
        });
        candidates.sort_by(|a, b| b.version.cmp(&a.version).then(a.name.cmp(&b.name)));
        Self {
            candidates,
            floating,
        }
    }

    fn current_tag_version(&self, reference: &str, max_change: ChangeLevel) -> Option<Version> {
        let prefix = version(reference)?;
        if max_change != ChangeLevel::Patch || reference.matches('.').count() == 2 {
            return Some(prefix);
        }
        let sha = self.floating.get(reference)?;
        let mut matching = self.candidates.iter().filter(|tag| {
            tag.sha.eq_ignore_ascii_case(sha)
                && tag.name.matches('.').count() == 2
                && tag.version.major == prefix.major
                && (!reference.contains('.') || tag.version.minor == prefix.minor)
        });
        let first = matching.next()?;
        // v4.3.1 と 4.3.1 は同じ版。別の版も指していれば、現在版を推測しない。
        matching
            .all(|tag| tag.version == first.version)
            .then(|| first.version.clone())
    }
}

impl Tag {
    async fn is_eligible(
        &mut self,
        github: &GitHubTagsAdapter,
        repo: &str,
        cutoff: Option<DateTime<Utc>>,
    ) -> Result<bool, String> {
        if let Some(result) = &self.eligible {
            return result.clone();
        }
        let result = github
            .action_eligible(repo, &self.name, &self.sha, cutoff)
            .await
            .map_err(|e| e.to_string());
        self.eligible = Some(result.clone());
        result
    }
}

type SharedTags = Arc<tokio::sync::Mutex<Option<Result<ActionTags, String>>>>;

struct Resolver<'a> {
    github: &'a GitHubTagsAdapter,
    hub: DockerHub<'a>,
    exemptions: &'a crate::update::AgeExemptions,
    cutoff: Option<DateTime<Utc>>,
    max_change: ChangeLevel,
    // 同じアクションが複数の行やファイルにあっても同じ一覧と判定を使う。
    repos: Mutex<HashMap<String, SharedTags>>,
    pins: std::collections::BTreeSet<inspect::Pin>,
}

fn skip(reason: &str) -> ReferenceOutcome {
    ReferenceOutcome::Skipped {
        reason: reason.into(),
    }
}

impl Resolver<'_> {
    async fn check_image(
        &mut self,
        site: &sites::ImageSite<'_>,
        filter: &UpdateFilter,
    ) -> Option<ActionResult> {
        let parsed = site
            .scalar
            .ok_or("unsupported YAML image scalar or alias")
            .and_then(|(value, _)| Image::parse(value).map(|image| (value, image)));
        let (action, outcome) = match parsed {
            Ok((value, image)) if filter.should_process_package(image.name) => (
                format!("{}:{}", image.name, image.tag),
                self.resolve_image(&image, value).await,
            ),
            // 式や不正な値をそのまま出力しない。行番号、キーと理由で場所を示す。
            Err(reason) if filter.only.is_empty() => (site.field.into(), skip(reason)),
            _ => return None,
        };
        Some(ActionResult {
            line: site.line,
            action,
            image_field: Some(site.field.into()),
            age_exemption: None,
            outcome,
        })
    }

    async fn resolve_image(&mut self, image: &Image<'_>, original: &str) -> ReferenceOutcome {
        let tag = match self.hub.lookup(image).await {
            Ok(tag) => tag,
            Err(error) => return ReferenceOutcome::Failed { error },
        };
        if image.digest == Some(tag.digest.as_str()) {
            return skip("already pinned");
        }
        // GitHub の同名リポジトリに対する age の例外は Docker Hub には適用しない。
        if let Some(cutoff) = self.cutoff {
            match tag.pushed_at() {
                None => return skip("Docker Hub tag push time is unknown"),
                Some(date) if date > cutoff => {
                    return skip("Docker Hub tag is too recent for the configured age");
                }
                _ => {}
            }
        }
        ReferenceOutcome::Updated {
            from: original.into(),
            to: format!("{}:{}@{}", image.name, image.tag, tag.digest),
            reference: image.tag.into(),
        }
    }

    fn exemption(&self, repo: &str, tag: &str) -> Option<crate::update::AgeExemption> {
        self.cutoff?;
        self.exemptions
            .package_or_owner(crate::update::Source::GithubActions, repo, tag)
    }

    async fn resolve(&self, site: &Site<'_>) -> Result<ReferenceOutcome, String> {
        let source = crate::update::Source::GithubActions;
        if self.cutoff.is_some() && self.exemptions.wants_owners(source, site.repo) {
            crate::registry::owners::github(
                self.exemptions,
                self.github,
                source,
                site.repo,
                site.repo,
            )
            .await;
        }
        let repo = site.repo.to_ascii_lowercase();
        let shared = self.repos.lock().unwrap().entry(repo).or_default().clone();
        let mut cached = shared.lock().await;
        if cached.is_none() {
            *cached = Some(
                self.github
                    .action_tags(site.repo)
                    .await
                    .map(ActionTags::new)
                    .map_err(|e| e.to_string()),
            );
        }
        let tags = cached.as_mut().unwrap().as_mut().map_err(|e| e.clone())?;
        let pinned = is_sha(site.reference);
        let current = if pinned {
            let mut matching = tags
                .candidates
                .iter()
                .filter(|t| t.sha.eq_ignore_ascii_case(site.reference));
            let annotation = site.annotation.filter(|tag| tag.matches('.').count() == 2);
            let annotated = annotation.and_then(|name| matching.clone().find(|t| t.name == name));
            if let Some(annotation) = annotation
                && annotated.is_none()
            {
                eprintln!(
                    "warning: {}@{} does not match the version comment {annotation}",
                    site.action, site.reference
                );
            }
            let hint = site.annotation.and_then(version);
            if let Some(first) = matching.next() {
                if matching
                    .clone()
                    .any(|t| t.version.major != first.version.major)
                    || hint
                        .as_ref()
                        .is_some_and(|v| v.major != first.version.major)
                {
                    return Ok(skip("ambiguous major version for pinned SHA"));
                }
                // 同じ SHA に複数のマイナー版があれば、完全なタグと一致するコメントで区別する。
                if let Some(tag) = annotated {
                    tag.version.clone()
                } else if self.max_change == ChangeLevel::Patch
                    && matching.any(|t| t.version.minor != first.version.minor)
                {
                    return Ok(skip("ambiguous minor version for pinned SHA"));
                } else {
                    first.version.clone()
                }
            } else {
                let verified = match tags.candidates.first() {
                    Some(head) => {
                        self.github
                            .reachable(site.repo, site.reference, &head.sha)
                            .await
                    }
                    None => false,
                };
                if !verified {
                    eprintln!(
                        "warning: cannot verify that {}@{} is reachable from a release tag",
                        site.action, site.reference
                    );
                }
                // v2 のような移動するタグは、前回のコミットを指していないことがある。
                let Some(hint) = hint else {
                    return Ok(skip("no version tag or comment for pinned SHA"));
                };
                hint
            }
        } else if let Some(current) = tags.current_tag_version(site.reference, self.max_change) {
            current
        } else {
            return Ok(skip("cannot identify a unique version for floating tag"));
        };
        for tag in &mut tags.candidates {
            if tag.version < current
                || (self.max_change < ChangeLevel::Major && tag.version.major != current.major)
                || (self.max_change == ChangeLevel::Patch && tag.version.minor != current.minor)
            {
                continue;
            }
            // 同じ版の v4.3.1 と 4.3.1 が別のコミットなら、浮動タグと一致する方だけを使う。
            if !pinned
                && self.max_change == ChangeLevel::Patch
                && tag.version == current
                && let Some(sha) = tags.floating.get(site.reference)
                && !tag.sha.eq_ignore_ascii_case(sha)
            {
                continue;
            }
            if pinned
                && tag.sha.eq_ignore_ascii_case(site.reference)
                && (site.annotation == Some(tag.name.as_str()) || site.is_inline())
            {
                return Ok(skip("already pinned"));
            }
            if pinned
                && tag.version == current
                && !tag.sha.eq_ignore_ascii_case(site.reference)
                && tag.name.matches('.').count() == 2
            {
                return Ok(skip("version tag points to a different commit"));
            }
            let cutoff = self.cutoff.filter(|_| {
                self.exemptions
                    .package_or_owner(crate::update::Source::GithubActions, site.repo, &tag.name)
                    .is_none()
            });
            if tag.is_eligible(self.github, site.repo, cutoff).await? {
                return Ok(ReferenceOutcome::Updated {
                    from: site.reference.into(),
                    to: tag.sha.clone(),
                    reference: tag.name.clone(),
                });
            }
        }
        Ok(skip("no stable tag meets the age and version constraints"))
    }
}

async fn update_file(
    target: &Target,
    filter: &UpdateFilter,
    dry_run: bool,
    resolver: &mut Resolver<'_>,
) -> Result<WorkflowResult> {
    let path = target.path.as_path();
    let guard = FileGuard::capture(path)?;
    let before = guard.read()?;
    let source = std::str::from_utf8(before.bytes.as_deref().context("file disappeared")?)?;
    let mut actions = Vec::new();
    let mut edits = Vec::new();
    let scan = sites::scan(source, target.kind)?;
    // 異なるリポジトリを並行して照会し、書き換えと結果の順序は入力にそろえる。
    let shared = &*resolver;
    let resolved = stream::iter(scan.sites.iter().map(|item| async move {
        match item {
            Reference::Uses(site) if filter.should_process_package(site.repo) => {
                Some(match scan.skip {
                    Some(reason) => skip(reason),
                    None => shared
                        .resolve(site)
                        .await
                        .unwrap_or_else(|error| ReferenceOutcome::Failed { error }),
                })
            }
            _ => None,
        }
    }))
    .buffered(4)
    .collect::<Vec<_>>()
    .await;
    for (item, outcome) in scan.sites.into_iter().zip(resolved) {
        let site = match item {
            Reference::Uses(site) => site,
            Reference::UnsupportedUses(line) => {
                actions.push(ActionResult {
                    line,
                    action: "uses".into(),
                    image_field: None,
                    age_exemption: None,
                    outcome: skip("unsupported YAML scalar or alias in uses"),
                });
                continue;
            }
            Reference::Image(site) => {
                let Some(result) = resolver.check_image(&site, filter).await else {
                    continue;
                };
                if let ReferenceOutcome::Updated { to, .. } = &result.outcome
                    && let Some((value, start)) = site.scalar
                {
                    edits.push((start..start + value.len(), to.clone()));
                }
                actions.push(result);
                continue;
            }
        };
        let Some(outcome) = outcome else { continue };
        let selected = match &outcome {
            ReferenceOutcome::Updated { to, .. } => to.as_str(),
            _ => site.reference,
        };
        if let Some(pin) = inspect::Pin::new(site.action, selected) {
            resolver.pins.insert(pin);
        }
        if let ReferenceOutcome::Updated { to, reference, .. } = &outcome {
            edits.push(site.edit(to, reference));
        }
        actions.push(ActionResult {
            line: site.line,
            action: site.action.into(),
            image_field: None,
            age_exemption: match &outcome {
                ReferenceOutcome::Updated { reference, .. } => {
                    resolver.exemption(site.repo, reference)
                }
                _ => None,
            },
            outcome,
        });
    }
    if !dry_run && !edits.is_empty() {
        let mut output = source.to_owned();
        for (range, replacement) in edits.into_iter().rev() {
            output.replace_range(range, &replacement);
        }
        if let Err(error) = write_checked(
            &guard,
            &before,
            output.as_bytes(),
            before.permissions.as_ref(),
        ) {
            for action in &mut actions {
                if matches!(action.outcome, ReferenceOutcome::Updated { .. }) {
                    action.age_exemption = None;
                    action.outcome = ReferenceOutcome::Failed {
                        error: error.to_string(),
                    };
                }
            }
        }
    }
    Ok(WorkflowResult {
        path: crate::user_path::for_display(path).into_owned(),
        actions,
    })
}

pub(super) async fn run(
    args: &CliArgs,
    filter: &UpdateFilter,
    now: DateTime<Utc>,
    github: &GitHubTagsAdapter,
    hub: DockerHub<'_>,
) -> OrchestratorResult {
    let mut resolver = Resolver {
        github,
        hub,
        exemptions: &filter.age_exempt,
        cutoff: filter.min_age.and_then(|age| cutoff_from(now, age)),
        // 通常の依存で major を許可していても、ワークフローの major 更新は明示指定時だけ。
        max_change: match (args.max_change, filter.max_change) {
            (Some(level), _) => level,
            (None, Some(ChangeLevel::Patch)) => ChangeLevel::Patch,
            _ => ChangeLevel::Minor,
        },
        repos: Mutex::default(),
        pins: Default::default(),
    };
    let mut results = Vec::new();
    let mut errors = Vec::new();
    // 列挙に失敗したら 1 つも書き換えない。一部だけを処理して成功にすると、固定漏れに気付けない。
    match targets::targets(&args.path, Limits::DEFAULT) {
        Err(e) => errors.push(OrchestratorError::ManifestDetectionError(format!(
            "{}: {e:#}",
            args.path.display()
        ))),
        Ok(targets) => {
            for target in targets {
                // 更新が無いファイルは結果に出ないので、何を調べたかを確かめられるようにする。
                if args.verbose {
                    eprintln!("Checking: {}", crate::user_path::display(&target.path));
                }
                match update_file(&target, filter, args.dry_run, &mut resolver).await {
                    Ok(result) => results.push(result),
                    Err(e) => errors.push(OrchestratorError::ManifestParseError {
                        path: crate::user_path::display(&target.path).to_string(),
                        message: e.to_string(),
                    }),
                }
            }
        }
    }
    let mut summary = UpdateSummary::new(args.dry_run);
    inspect::inspect(github, resolver.pins).await;
    summary.github_actions = Some(results);
    OrchestratorResult {
        summary,
        write_results: Vec::new(),
        errors,
    }
}
