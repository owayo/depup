//! Git サブモジュールの作業ツリーを、親リポジトリの gitlink を基準に更新する。

use crate::cli::CliArgs;
use crate::domain::{ChangeLevel, SubmoduleOutcome, SubmoduleResult, UpdateSummary};
use crate::orchestrator::{OrchestratorError, OrchestratorResult};
use crate::registry::{
    GitAge, GitHubTagsAdapter, GitRemote, GitRemoteRefs, GitRemoteSnapshot, parse_ls_remote_output,
};
use crate::update::{UpdateFilter, compare_semver_versions};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use futures::{StreamExt, stream};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;
use tokio::process::Command;

mod tag_date;

pub(crate) struct SubmoduleUpdater<'a> {
    pub(crate) filter: &'a UpdateFilter,
    pub(crate) cutoff: Option<DateTime<Utc>>,
    pub(crate) git: &'a GitRemote,
    pub(crate) github: &'a GitHubTagsAdapter,
    pub(crate) tag_age_fallback: bool,
}

impl SubmoduleUpdater<'_> {
    pub(crate) async fn run(&self, args: &CliArgs) -> OrchestratorResult {
        let mut summary = UpdateSummary::new(args.dry_run);
        let mut errors = Vec::new();
        let mut results = Vec::new();
        if let Err(error) = update_submodules(args, self, &mut results).await {
            errors.push(OrchestratorError::ManifestDetectionError(format!(
                "{}: {error:#}",
                args.path.display()
            )));
        }
        summary.submodules = Some(results);
        OrchestratorResult {
            summary,
            write_results: Vec::new(),
            errors,
        }
    }
}

// 各照会では Git の子プロセスを順に起動する。同時に待つサブモジュールを制限する。
const PROBE_CONCURRENCY: usize = 4;

async fn update_submodules(
    args: &CliArgs,
    policy: &SubmoduleUpdater<'_>,
    results: &mut Vec<SubmoduleResult>,
) -> Result<()> {
    let scope = args.path.canonicalize()?;
    let root = git_worktree_root(&scope).await?;
    ensure!(
        scope.starts_with(&root),
        "target is outside the Git worktree"
    );

    let config = root.join(".gitmodules");
    let mut paths = match config.symlink_metadata() {
        Ok(metadata) => {
            ensure!(metadata.is_file(), ".gitmodules must be a regular file");
            submodule_paths(&root).await?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => return Err(error.into()),
    };

    paths.retain(|path, _| root.join(path).starts_with(&scope));
    let filter = submodule_filter(policy.filter, &paths)?;
    let root = root.as_path();
    // 遅いリモートがあっても空いた枠から次へ進む。全照会が済んでからパス順に変更する。
    let probes = stream::iter(
        paths
            .into_iter()
            .filter(|(path, _)| filter.should_process_package(path)),
    )
    .map(|(path, key)| async move {
        let probe = prepare(root, &key, &path, args, policy).await;
        (path, (key, probe))
    })
    .buffer_unordered(PROBE_CONCURRENCY)
    .collect::<BTreeMap<_, _>>()
    .await;
    for (path, (key, probe)) in probes {
        let outcome = match probe {
            Ok(Check::Skipped(reason)) => skip(reason),
            Ok(Check::Ready(plan)) => apply(root, &key, &path, plan, args).await,
            Err(error) => Err(error),
        }
        .unwrap_or_else(|error| SubmoduleOutcome::Failed {
            error: format!("{error:#}"),
        });
        results.push(SubmoduleResult { path, outcome });
    }
    Ok(())
}

// --exclude の入力ミスで意図しない更新をしないよう、最初の checkout より前に全指定を確認する。
fn submodule_filter(
    filter: &UpdateFilter,
    paths: &BTreeMap<String, String>,
) -> Result<UpdateFilter> {
    let mut missing = Vec::new();
    let mut normalize = |flag: &str, values: &[String]| {
        values
            .iter()
            .map(|value| {
                // Unix では '\' 自体がファイル名に使えるため、登録済みの表記を優先する。
                if paths.contains_key(value) {
                    return value.clone();
                }
                let path = value.replace('\\', "/");
                let path = path.trim_start_matches("./").trim_end_matches('/');
                if !paths.contains_key(path) {
                    missing.push(format!("{flag} {value:?}"));
                }
                path.to_owned()
            })
            .collect()
    };
    let filter = filter
        .clone()
        .with_only(normalize("--only", &filter.only))
        .with_exclude(normalize("--exclude", &filter.exclude));
    ensure!(
        missing.is_empty(),
        "no matching submodule in the target directory for {}",
        missing.join(", ")
    );
    Ok(filter)
}

async fn submodule_paths(root: &Path) -> Result<BTreeMap<String, String>> {
    let args = [
        "config",
        "--file",
        ".gitmodules",
        "--null",
        "--get-regexp",
        r"^submodule\..+\.path$",
    ];
    let output = git_output(root, &args).await?;
    if output.status.code() == Some(1) && output.stderr.is_empty() {
        return Ok(BTreeMap::new());
    }
    let entries = git_stdout(output, &args)?;
    let mut paths = BTreeMap::new();
    for entry in entries.split_terminator('\0') {
        let (key, path) = entry
            .split_once('\n')
            .context("invalid .gitmodules path record")?;
        let key = key
            .strip_suffix(".path")
            .context("invalid .gitmodules path key")?;
        ensure!(
            !path.is_empty()
                && Path::new(path)
                    .components()
                    .all(|p| matches!(p, Component::Normal(_))),
            "invalid submodule path {path:?}"
        );
        ensure!(
            paths.insert(path.to_owned(), key.to_owned()).is_none(),
            "duplicate submodule path {path:?}"
        );
    }
    Ok(paths)
}

struct Target {
    reference: String,
    commit: String,
}

async fn branch_reference(root: &Path, key: &str) -> Result<String> {
    Ok(match submodule_setting(root, key, "branch").await? {
        Some(branch) if branch == "." => symbolic_head(root)
            .await?
            .context("submodule branch is '.', but the parent HEAD is detached")?,
        Some(branch) => format!("refs/heads/{branch}"),
        None => "HEAD".into(),
    })
}

async fn branch_target(dir: &Path, remote: &str, reference: String) -> Result<Target> {
    let refs = git(dir, &["ls-remote", "--exit-code", "--", remote, &reference])
        .await
        .with_context(|| format!("could not resolve {remote}/{reference}"))?;
    let commit = refs
        .lines()
        .find_map(|line| {
            let (commit, name) = line.split_once('\t')?;
            (name == reference).then_some(commit)
        })
        .context("Git did not return a commit ID for the requested ref")?;
    Ok(Target {
        reference,
        commit: commit.to_owned(),
    })
}

fn numbered_version(tag: &str) -> Option<&str> {
    let version = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    let mut parts = version.split('.');
    (parts.clone().count() == 3
        && parts.all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())))
    .then_some(version)
}

// Cargo の Git 依存と同じく、1 件の更新で日時を調べるタグ数に上限を設ける。
const TAG_DATE_LIMIT: usize = 20;

fn tag_targets(
    refs: &GitRemoteRefs,
    from: &str,
    max_change: Option<ChangeLevel>,
) -> Result<Vec<Target>, &'static str> {
    let numbered = refs
        .tags
        .keys()
        .filter_map(|tag| numbered_version(tag).map(|version| (tag, version)));
    // 2024.3.0 のようなタグがあれば、2024.3.1 も同じ系列の版番号として扱う。
    let year_versions = numbered.clone().any(|(_, version)| {
        version.find('.') == Some(4)
            && chrono::NaiveDate::parse_from_str(version, "%Y.%m.%d").is_err()
    });
    let mut tags: Vec<_> = numbered
        .filter(|(_, version)| year_versions || version.find('.') != Some(4))
        .filter_map(|(name, _)| Some((name.as_str(), refs.tag_commit(name)?)))
        .collect();
    if tags.is_empty() {
        return Err("no matching version tag on remote");
    }
    if let Some(limit) = max_change {
        // ローカルだけのタグは基準にしない。同じ版の v/V の違いは重複とみなす。
        let mut current = tags
            .iter()
            .filter(|(_, sha)| *sha == from)
            .map(|(tag, _)| *tag);
        let Some(base) = current.next() else {
            return Err("no remote version tag for the recorded commit to check --max-change");
        };
        if current.any(|tag| !compare_semver_versions(tag, base).is_eq()) {
            return Err(
                "ambiguous remote version tags for the recorded commit to check --max-change",
            );
        }
        tags.retain(|(tag, _)| {
            compare_semver_versions(tag, base).is_gt()
                && ChangeLevel::from_versions(base, tag).is_some_and(|change| change <= limit)
        });
        if tags.is_empty() {
            return Err("no newer version tag allowed by --max-change");
        }
    }
    // 同じ版の表記が複数あれば辞書順で先の名前を選ぶ。
    tags.sort_unstable_by(|(a, _), (b, _)| compare_semver_versions(b, a).then(a.cmp(b)));
    Ok(tags
        .into_iter()
        .take(TAG_DATE_LIMIT + 1)
        .map(|(tag, commit)| Target {
            reference: format!("refs/tags/{tag}"),
            commit: commit.to_owned(),
        })
        .collect())
}

enum Check<T> {
    Ready(T),
    Skipped(&'static str),
}

#[derive(PartialEq, Eq)]
struct Source {
    from: String,
    branch: Option<String>,
    remote: TrackingRemote,
}

struct Plan {
    source: Source,
    target: Target,
    has_target: bool,
}

// 照会時と変更直前に同じ判定で、親の gitlink と実際の checkout、追跡先を照合する。
async fn inspect(root: &Path, key: &str, path: &str, tags: bool) -> Result<Check<Source>> {
    let pathspec = format!(":(literal){path}");
    let Some(from) = index_commit(root, &pathspec, path).await? else {
        return Ok(Check::Skipped(
            "path is not a tracked submodule or has unresolved conflicts",
        ));
    };
    if submodule_setting(root, key, "update").await?.as_deref() == Some("none") {
        return Ok(Check::Skipped("submodule update is disabled in Git config"));
    }
    if has_staged_change(root, &pathspec).await? {
        return Ok(Check::Skipped("submodule pointer has staged changes"));
    }

    let dir = root.join(path);
    if !dir.join(".git").exists() {
        return Ok(Check::Skipped(
            "submodule is uninitialized; run git submodule update --init first",
        ));
    }
    let canonical = dir.canonicalize()?;
    ensure!(
        canonical == dir,
        "submodule path resolves to a different directory"
    );
    ensure!(
        git_worktree_root(&canonical).await? == canonical,
        "path is not the root of a submodule worktree"
    );
    let superproject = git(&dir, &["rev-parse", "--show-superproject-working-tree"]).await?;
    let superproject = superproject.trim_end_matches(['\n', '\r']);
    ensure!(
        !superproject.is_empty() && Path::new(superproject).canonicalize()? == root,
        "checkout does not belong to the parent repository"
    );
    if let Some(reason) = local_changes(&dir, &from).await? {
        return Ok(Check::Skipped(reason));
    }

    let branch = if tags {
        None
    } else {
        Some(branch_reference(root, key).await?)
    };
    let Some(remote) = tracking_remote(&dir, &from, branch.as_deref()).await? else {
        return Ok(Check::Skipped(
            "ambiguous tracking remote for detached HEAD with multiple remotes. Check out the intended branch at the recorded commit",
        ));
    };
    Ok(Check::Ready(Source {
        from,
        branch,
        remote,
    }))
}

async fn prepare(
    root: &Path,
    key: &str,
    path: &str,
    args: &CliArgs,
    policy: &SubmoduleUpdater<'_>,
) -> Result<Check<Plan>> {
    let source = match inspect(root, key, path, args.submodule_tags).await? {
        Check::Ready(source) => source,
        Check::Skipped(reason) => return Ok(Check::Skipped(reason)),
    };
    let dir = root.join(path);
    let remote = &source.remote.name;
    let (candidates, snapshot) = if let Some(reference) = &source.branch {
        (
            vec![branch_target(&dir, remote, reference.clone()).await?],
            None,
        )
    } else {
        // --refs は付けない。注釈付きタグの指すコミットは ^{} の行にある。
        let output = git(&dir, &["ls-remote", "--tags", "--", remote]).await?;
        let refs = parse_ls_remote_output(&output);
        match tag_targets(&refs, &source.from, args.max_change) {
            Ok(tags) => (tags, Some(GitRemoteSnapshot::new(&source.remote.url, refs))),
            Err(reason) => return Ok(Check::Skipped(reason)),
        }
    };
    let mut selected = None;
    for (index, candidate) in candidates.into_iter().enumerate() {
        ensure!(
            candidate.commit.len() == source.from.len() && is_object_id(&candidate.commit),
            "Git did not return a valid object ID for the requested ref"
        );
        if candidate.commit == source.from {
            return Ok(Check::Skipped(if index == 0 {
                "already at latest commit"
            } else {
                "newer tags are too recent for the configured age"
            }));
        }
        if let Some(cutoff) = policy.cutoff {
            if index == TAG_DATE_LIMIT {
                return Ok(Check::Skipped("age check stopped at the tag lookup limit"));
            }
            let rules = &policy.filter.age_exempt;
            let age = if let Some(snapshot) = &snapshot {
                let name = candidate
                    .reference
                    .strip_prefix("refs/tags/")
                    .context("invalid tag reference")?;
                let fallback = policy.tag_age_fallback.then(|| {
                    tag_date::fetch(
                        &dir,
                        &source.remote.url,
                        &candidate,
                        snapshot.refs.tags.get(name),
                    )
                });
                policy
                    .git
                    .tag_age_with_fallback(policy.github, rules, cutoff, snapshot, name, fallback)
                    .await
            } else {
                policy
                    .git
                    .age(
                        policy.github,
                        rules,
                        cutoff,
                        &source.remote.url,
                        &candidate.commit,
                        None,
                    )
                    .await
            };
            match age {
                GitAge::Eligible(_) | GitAge::Exempt(_) => {}
                GitAge::TooNew(_) => continue,
                GitAge::Unknown => {
                    return Ok(Check::Skipped(
                        "could not verify the age of the remote commit or tag",
                    ));
                }
            }
        }
        selected = Some(candidate);
        break;
    }
    let Some(target) = selected else {
        return Ok(Check::Skipped(
            "remote commit or tag is too recent for the configured age",
        ));
    };
    let object = format!("{}^{{commit}}", target.commit);
    let has_target = git_output(&dir, &["cat-file", "-e", &object])
        .await?
        .status
        .success();
    if args.dry_run && has_target && !fast_forward(&dir, &source.from, &target.commit).await? {
        return Ok(Check::Skipped(
            "remote commit is not a verified fast-forward",
        ));
    }
    Ok(Check::Ready(Plan {
        source,
        target,
        has_target,
    }))
}

async fn fast_forward(dir: &Path, from: &str, target: &str) -> Result<bool> {
    git_predicate(dir, &["merge-base", "--is-ancestor", from, target]).await
}

async fn source_change(
    root: &Path,
    key: &str,
    path: &str,
    expected: &Source,
) -> Result<Option<&'static str>> {
    if !root.join(".gitmodules").symlink_metadata()?.is_file()
        || config_value(root, &["--file", ".gitmodules"], &format!("{key}.path"))
            .await?
            .as_deref()
            != Some(path)
    {
        return Ok(Some("submodule path changed during update"));
    }
    let current = inspect(root, key, path, expected.branch.is_none()).await?;
    Ok(match current {
        Check::Skipped(reason) => Some(reason),
        Check::Ready(current) if current.from != expected.from => {
            Some("submodule pointer changed during update")
        }
        Check::Ready(current) if current != *expected => {
            Some("submodule tracking remote or branch changed during update")
        }
        Check::Ready(_) => None,
    })
}

async fn apply(
    root: &Path,
    key: &str,
    path: &str,
    plan: Plan,
    args: &CliArgs,
) -> Result<SubmoduleOutcome> {
    let Plan {
        source,
        target: Target { reference, commit },
        has_target,
    } = plan;
    let target = commit.as_str();
    let dir = root.join(path);
    let remote = &source.remote.name;
    if !args.dry_run {
        // 調査の間や先行する checkout のフックで、親の index や追跡先が変わり得る。
        if let Some(reason) = source_change(root, key, path, &source).await? {
            return skip(reason);
        }
        if !has_target {
            // 注釈付きタグでは、コミット ID を直接指定しても取得できないことがある。
            // タグの ref を取得しても、検証と checkout には照会時のコミット ID だけを使う。
            let fetch_ref = if args.submodule_tags {
                &reference
            } else {
                target
            };
            let fetch = [
                "fetch",
                "--no-tags",
                "--no-prune",
                "--no-recurse-submodules",
                "--no-write-fetch-head",
                "--refmap=",
                "--",
                remote,
                fetch_ref,
            ];
            check_git_status(&git_output(&dir, &fetch).await?, &fetch)?;
            if let Some(reason) = source_change(root, key, path, &source).await? {
                return skip(reason);
            }
        }
        if !fast_forward(&dir, &source.from, target).await? {
            return skip("remote commit is not a verified fast-forward");
        }
        let args = [
            "checkout",
            "--detach",
            "--no-overwrite-ignore",
            "--no-recurse-submodules",
            target,
            "--",
        ];
        let output = git_output(&dir, &args).await?;
        if let Err(error) = check_git_status(&output, &args) {
            if git(&dir, &["rev-parse", "--verify", "HEAD"])
                .await
                .is_ok_and(|head| head.trim_ascii_end() == target)
            {
                return Err(
                    error.context(format!("HEAD reached {target} despite a checkout error"))
                );
            }
            return Err(error);
        }
        // Git が成功して HEAD が進んでも、ファイルの置換や入れ子の更新が残る場合がある。
        verify_checkout(&dir, target).await.with_context(|| {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let mut message =
                format!("could not verify the working tree after checkout of {target}");
            if !stderr.trim().is_empty() {
                message.push_str(": ");
                message.push_str(stderr.trim());
            }
            message
        })?;
        // checkout が失敗したときは、それまでの追跡先を上書きしない。
        if source.remote.remember {
            let record = format!("{target} {remote}");
            git(&dir, &["config", "--local", TRACKING_REMOTE_KEY, &record])
                .await
                .with_context(|| {
                    format!(
                        "HEAD reached {target}, but could not save the submodule tracking remote"
                    )
                })?;
        }
    }
    Ok(SubmoduleOutcome::Updated {
        from: source.from,
        to: commit,
        reference,
    })
}

async fn verify_checkout(dir: &Path, target: &str) -> Result<()> {
    if let Some(reason) = local_changes(dir, target).await? {
        // 新しい .gitmodules の取得先には自動で接続しない。
        let hint = if dir.join(".gitmodules").is_file() {
            ". If a nested submodule is out of date, review .gitmodules and run git submodule update --init --recursive inside this submodule"
        } else {
            ""
        };
        bail!("{reason}{hint}");
    }
    Ok(())
}

async fn git_worktree_root(dir: &Path) -> Result<PathBuf> {
    let output = git(dir, &["rev-parse", "--show-toplevel"]).await?;
    Ok(Path::new(output.trim_end_matches(['\n', '\r'])).canonicalize()?)
}

async fn index_commit(root: &Path, pathspec: &str, path: &str) -> Result<Option<String>> {
    let output = git(
        root,
        &["ls-files", "--stage", "--full-name", "-z", "--", pathspec],
    )
    .await?;
    Ok(output.split_terminator('\0').find_map(|entry| {
        let (fields, file) = entry.split_once('\t')?;
        let (commit, stage) = fields.strip_prefix("160000 ")?.split_once(' ')?;
        (file == path && stage == "0" && is_object_id(commit)).then(|| commit.to_owned())
    }))
}

fn is_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

async fn has_staged_change(root: &Path, pathspec: &str) -> Result<bool> {
    Ok(!git_predicate(
        root,
        &[
            "diff",
            "--cached",
            "--quiet",
            "--no-ext-diff",
            "--ignore-submodules=none",
            "--",
            pathspec,
        ],
    )
    .await?)
}

async fn local_changes(dir: &Path, recorded_commit: &str) -> Result<Option<&'static str>> {
    let head = git(dir, &["rev-parse", "--verify", "HEAD"]).await?;
    if head.trim_ascii_end() != recorded_commit {
        return Ok(Some("checked-out commit differs from the recorded pointer"));
    }
    let status = git(
        dir,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )
    .await?;
    Ok((!status.is_empty()).then_some("working tree has local changes"))
}

async fn symbolic_head(dir: &Path) -> Result<Option<String>> {
    let args = ["symbolic-ref", "--quiet", "HEAD"];
    let output = git_output(dir, &args).await?;
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    Ok(Some(git_stdout(output, &args)?.trim_ascii_end().to_owned()))
}

// サブモジュールごとに直前の更新先と remote 名だけを保存し、URL は毎回 Git から取り直す。
const TRACKING_REMOTE_KEY: &str = "depup.submoduleRemote";

#[derive(PartialEq, Eq)]
struct TrackingRemote {
    name: String,
    url: String,
    remember: bool,
}

async fn branch_remote(dir: &Path, branch: &str) -> Result<Option<String>> {
    config_value(dir, &["--local"], &format!("branch.{branch}.remote")).await
}

async fn tracking_remote(
    dir: &Path,
    from: &str,
    reference: Option<&str>,
) -> Result<Option<TrackingRemote>> {
    let recorded = config_value(dir, &["--local"], TRACKING_REMOTE_KEY).await?;
    let multiple = git(dir, &["remote"]).await?.lines().nth(1).is_some();
    let remote = if let Some(branch) = symbolic_head(dir).await? {
        let branch = branch
            .strip_prefix("refs/heads/")
            .context("invalid submodule HEAD")?;
        branch_remote(dir, branch)
            .await?
            .unwrap_or_else(|| "origin".into())
    } else if let Some(record) = &recorded {
        // 別の checkout による gitlink の変更後に、古い追跡先を流用しない。
        let (_, name) = record
            .split_once(' ')
            .filter(|(commit, name)| *commit == from && !name.is_empty())
            .context("invalid or stale tracking remote in depup.submoduleRemote. Check out the intended branch at the recorded commit")?;
        name.to_owned()
    } else if multiple {
        // 明示されたブランチに対応する設定だけを使う。無関係のブランチからは推測しない。
        let Some(branch) = reference.and_then(|r| r.strip_prefix("refs/heads/")) else {
            return Ok(None);
        };
        let Some(remote) = branch_remote(dir, branch).await? else {
            return Ok(None);
        };
        remote
    } else {
        "origin".into()
    };
    let url = if remote == "." {
        ".".to_owned()
    } else {
        let output = git_output(dir, &["remote", "get-url", "--", &remote]).await?;
        ensure!(
            output.status.success(),
            "submodule tracking remote is not configured"
        );
        String::from_utf8(output.stdout)
            .unwrap_or_default()
            .trim_end_matches(['\r', '\n'])
            .to_owned()
    };
    // Git が実際に使う URL で例外を照合する。ローカルの相対パスはサブモジュールからの
    // 相対指定なので、日時を一時リポジトリで調べる前に絶対の file URL にする。
    let url = if !url.is_empty() && (Path::new(&url).is_absolute() || !url.contains(':')) {
        reqwest::Url::from_file_path(crate::user_path::strip_verbatim_prefix(dir.join(url)))
            .map(String::from)
            .unwrap_or_default()
    } else {
        url
    };
    // 既定の origin だけで使う場合はローカル設定も変えない。
    Ok(Some(TrackingRemote {
        remember: multiple || recorded.is_some() || remote != "origin",
        name: remote,
        url,
    }))
}

async fn submodule_setting(root: &Path, key: &str, setting: &str) -> Result<Option<String>> {
    let key = format!("{key}.{setting}");
    if let Some(value) = config_value(root, &["--local"], &key).await? {
        return Ok(Some(value));
    }
    config_value(root, &["--file", ".gitmodules"], &key).await
}

async fn config_value(dir: &Path, scope: &[&str], key: &str) -> Result<Option<String>> {
    let mut args = vec!["config"];
    args.extend_from_slice(scope);
    args.extend(["--null", "--get", key]);
    let output = git_output(dir, &args).await?;
    if output.status.code() == Some(1) && output.stderr.is_empty() {
        return Ok(None);
    }
    let value = git_stdout(output, &args)?;
    Ok(Some(value.trim_end_matches('\0').to_owned()))
}

fn skip(reason: &str) -> Result<SubmoduleOutcome> {
    Ok(SubmoduleOutcome::Skipped {
        reason: reason.into(),
    })
}

async fn git_predicate(dir: &Path, args: &[&str]) -> Result<bool> {
    let output = git_output(dir, args).await?;
    if output.status.code() == Some(1) {
        return Ok(false);
    }
    check_git_status(&output, args)?;
    Ok(true)
}

async fn git(dir: &Path, args: &[&str]) -> Result<String> {
    git_stdout(git_output(dir, args).await?, args)
}

fn git_stdout(output: Output, args: &[&str]) -> Result<String> {
    check_git_status(&output, args)?;
    String::from_utf8(output.stdout).context("Git output is not UTF-8")
}

fn check_git_status(output: &Output, args: &[&str]) -> Result<()> {
    if !output.status.success() {
        // リモートエラーは設定や接続先に含まれる資格情報を報告に載せない。
        let message = format!("git {} failed ({})", args[0], output.status);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if matches!(args[0], "ls-remote" | "fetch") || stderr.trim().is_empty() {
            bail!("{message}");
        }
        bail!("{message}: {}", stderr.trim());
    }
    Ok(())
}

async fn git_output(dir: &Path, args: &[&str]) -> Result<Output> {
    git_output_in(dir, args, None).await
}

// 日時確認の fetch だけ一時リポジトリに向ける。SSH コマンドの作業ディレクトリや
// サブモジュール側で設定した core.sshCommand は通常の fetch と同じものを使う。
async fn git_output_in(dir: &Path, args: &[&str], probe: Option<(&Path, &str)>) -> Result<Output> {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args([
            "--no-optional-locks",
            "--no-replace-objects",
            "-c",
            "protocol.ext.allow=never",
        ])
        // Git hook などから呼ばれても、親の index やオブジェクトを子のコマンドで使わない。
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_SHALLOW_FILE")
        .env_remove("GIT_GRAFT_FILE")
        .env_remove("GIT_PREFIX")
        .env_remove("GIT_CONFIG")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if let Some((repo, url)) = probe {
        command
            .env("GIT_DIR", repo)
            .env("DEPUP_PROBE_URL", url)
            .arg("--config-env=remote.origin.url=DEPUP_PROBE_URL");
    }
    command.args(args);
    if matches!(args[0], "fetch" | "ls-remote") {
        let override_ssh =
            Box::pin(git_output(dir, &["config", "--get", "core.sshCommand"])).await?;
        if let Some(ssh) = crate::registry::batch_ssh_command(
            std::env::var_os("GIT_SSH").as_deref(),
            std::env::var_os("GIT_SSH_COMMAND").as_deref(),
            override_ssh.status.success() && !override_ssh.stdout.trim_ascii().is_empty(),
        ) {
            command.env("GIT_SSH_COMMAND", ssh);
        } else if probe.is_some()
            && override_ssh.status.success()
            && std::env::var_os("GIT_SSH_COMMAND").is_none()
        {
            let ssh = String::from_utf8(override_ssh.stdout)?;
            command.env("GIT_SSH_COMMAND", ssh.trim_end_matches(['\r', '\n']));
        }
    }
    if !matches!(args[0], "checkout" | "fetch") {
        command.env("GIT_NO_LAZY_FETCH", "1");
    }
    let operation = command.output();
    let output = match args[0] {
        "ls-remote" => tokio::time::timeout(Duration::from_secs(30), operation).await?,
        "fetch" => tokio::time::timeout(Duration::from_secs(300), operation).await?,
        _ => operation.await,
    };
    output.with_context(|| format!("could not run git {}", args[0]))
}
