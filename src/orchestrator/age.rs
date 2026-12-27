//! 実行対象内の設定スコープと age の優先順位を解決する。

use crate::cli::CliArgs;
use crate::global_config::{DEFAULT_AGE, GlobalConfig};
use crate::manifest::{BunSettings, MiseSettings, PnpmSettings};
use crate::update::{AgeExemptions, AgePolicy};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

pub(super) struct ResolvedAge {
    pub policy: AgePolicy,
    project: Option<ProjectAge>,
    pub source: String,
    suppressed_exemptions: bool,
    pub scope_dir: PathBuf,
    pub invalid: Option<(PathBuf, String)>,
}

#[derive(Clone)]
struct ProjectAge {
    duration: Duration,
    source: PathBuf,
}

/// check の読み取り中だけ共用する。書き込みや install をまたいで保持しない。
pub(super) struct Resolver<'a> {
    args: &'a CliArgs,
    config: Option<&'a GlobalConfig>,
    evaluated_at: DateTime<Utc>,
    pub root: PathBuf,
    start: PathBuf,
    ignored_mise_global: Option<PathBuf>,
    scopes: BTreeMap<PathBuf, Scope>,
    shown_notices: HashSet<String>,
}

impl<'a> Resolver<'a> {
    pub(super) fn new(
        args: &'a CliArgs,
        config: Option<&'a GlobalConfig>,
        evaluated_at: DateTime<Utc>,
    ) -> Self {
        let start = absolute(&args.path);
        Self {
            args,
            config,
            evaluated_at,
            root: project_scope_root(&start),
            start,
            ignored_mise_global: args
                .no_age
                .then(|| {
                    crate::manifest::native_age::global_config_path(crate::domain::Language::Mise)
                })
                .flatten(),
            scopes: BTreeMap::new(),
            shown_notices: HashSet::new(),
        }
    }

    /// 各階層の設定を個別に保存し、子から順に最長の期間を選ぶ。同じ期間なら子を優先。
    pub(super) fn resolve(&mut self, dir: &Path) -> ResolvedAge {
        #[cfg(test)]
        tests::RESOLUTIONS.set(tests::RESOLUTIONS.get() + 1);
        let args = self.args;
        let config = self.config;
        let dir = absolute(dir);
        let ancestors = || dir.ancestors().take_while(|p| p.starts_with(&self.root));
        let mut project = None;
        let mut invalid = None;
        for path in ancestors() {
            let scope = self
                .scopes
                .entry(path.to_owned())
                .or_insert_with(|| Scope::read(path, self.ignored_mise_global.as_deref()));
            if invalid.is_none()
                && let Some(error) = &scope.error
            {
                invalid = Some((path.to_owned(), error.clone()));
            }
            if let Some(candidate) = &scope.project
                && project
                    .as_ref()
                    .is_none_or(|old: &ProjectAge| candidate.duration > old.duration)
            {
                project = Some(candidate.clone());
            }
        }
        let mut exemptions = config
            .map(|config| config.age_exempt.clone())
            .unwrap_or_default();
        if !exemptions.is_empty() && project.is_none() && !args.no_age {
            for path in ancestors() {
                let limits = self.scopes[path].limits.get_or_init(|| {
                    crate::config::age_limits(path).inspect_err(|error| {
                        eprintln!("Warning: {error}. Age exemptions disabled.");
                    })
                });
                match limits {
                    Ok(Some(limits)) => exemptions.restrict(limits),
                    Ok(None) => {}
                    Err(_) => {
                        exemptions = AgeExemptions::default();
                        break;
                    }
                }
            }
        }
        let suppressed_exemptions = project.is_some() && !exemptions.is_empty();
        let (user, user_source) = if args.no_age {
            (None, "--no-age")
        } else if let Some(age) = args.age {
            (Some(age), "--age")
        } else if let Some(age) = config.and_then(GlobalConfig::age_duration) {
            (Some(age), "global")
        } else {
            (Some(DEFAULT_AGE), "default")
        };
        let mut min_age = user;
        let mut source = user_source.to_owned();
        if let Some(project) = &project
            && Some(project.duration) >= user
        {
            min_age = Some(project.duration);
            source = crate::user_path::display(&project.source).to_string();
        }
        ResolvedAge {
            policy: AgePolicy {
                min_age,
                evaluated_at: self.evaluated_at,
                exemptions: if project.is_some() {
                    AgeExemptions::default()
                } else {
                    exemptions
                },
            },
            project,
            source,
            suppressed_exemptions,
            scope_dir: dir,
            invalid,
        }
    }

    pub(super) fn notices(&mut self, resolved: &ResolvedAge) -> Vec<String> {
        use colored::Colorize as _;
        let mut notices = resolved.notices();
        // mise の除外設定の警告は実行ディレクトリの設定だけに対して出す。
        let start = self
            .scopes
            .entry(self.start.clone())
            .or_insert_with(|| Scope::read(&self.start, self.ignored_mise_global.as_deref()));
        if !start.mise_excludes.is_empty() {
            notices.push(format!(
                "⚠ mise's minimum_release_age_excludes ({}) is not applied by depup: configure age_exempt.mise separately",
                start.mise_excludes.join(", ")
            ).yellow().to_string());
        }
        notices
    }

    pub(super) fn unseen_notices(&mut self, notices: Vec<String>) -> Vec<String> {
        super::unseen_notices(&mut self.shown_notices, notices)
    }
}

impl ResolvedAge {
    /// 利用者に知らせる age の設定の通知 (色付きの 1 行ずつ)。出すのは呼び出し側で、
    /// 同じ通知を実行全体で 1 回だけ、進捗バーを避けて出す (#108)。
    pub(super) fn notices(&self) -> Vec<String> {
        use colored::Colorize as _;
        let mut notices = Vec::new();
        if let Some(project) = &self.project {
            let seconds = project.duration.as_secs();
            let duration = if seconds.is_multiple_of(86400) {
                let days = seconds / 86400;
                format!("{days} {}", if days == 1 { "day" } else { "days" })
            } else {
                format!("{seconds}s")
            };
            // 正規化したパスなので、Windows の `\\?\` を外して見せる (#126)
            let source = crate::user_path::for_display(&project.source);
            let source = source.display();
            let effective = self.policy.min_age.unwrap_or_default().as_secs();
            notices.push(format!("ℹ Project minimumReleaseAge: {duration} from {source}. Effective age: {effective}s from {}", self.source).cyan().to_string());
        }
        if self.suppressed_exemptions {
            notices.push(
                "Warning: project minimumReleaseAge takes precedence over age_exempt".to_string(),
            );
        }
        notices
    }
}

/// 値を返すだけの既存 API では、他の設定が不正でも読めた明示値を使う。
/// 検証が必要な経路では、同じ読み取りで見つけた最初のエラーを返す。
#[derive(Default)]
struct Scope {
    project: Option<ProjectAge>,
    error: Option<String>,
    mise_excludes: Vec<String>,
    limits: OnceLock<Result<Option<Vec<crate::update::TrustedPackage>>, String>>,
}

impl Scope {
    fn read(dir: &Path, ignored_mise_global: Option<&Path>) -> Self {
        #[cfg(test)]
        tests::SCOPES.set(tests::SCOPES.get() + 1);
        let mut scope = Self::default();
        match PnpmSettings::checked_minimum_release_age_with_source(dir) {
            Ok(Some((duration, file))) => scope.consider(duration, dir.join(file)),
            Ok(None) => {}
            Err(error) => scope.error = Some(error),
        }
        let mut found_mise_age = false;
        for file in std::iter::once("bunfig.toml")
            .chain(crate::manifest::MISE_CONFIG_FILENAMES.iter().copied())
        {
            let path = dir.join(file);
            let doc = match read_document(&path, file) {
                Ok(Some(doc)) => doc,
                Ok(None) => continue,
                Err(error) => {
                    scope.error.get_or_insert(error);
                    continue;
                }
            };
            if file == "bunfig.toml" {
                if let Some(duration) = BunSettings::from_document(&doc).minimum_release_age {
                    scope.consider(duration, path);
                } else if doc
                    .get("install")
                    .and_then(|v| v.get("minimumReleaseAge"))
                    .is_some()
                {
                    scope
                        .error
                        .get_or_insert_with(|| format!("invalid minimumReleaseAge in {file}"));
                }
                continue;
            }
            let mise = MiseSettings::from_document(&doc);
            if scope.mise_excludes.is_empty() {
                scope.mise_excludes = mise.minimum_release_age_excludes;
            }
            // mise は最初の明示値を採る。優先度の低いファイルも検証は省かない。
            if let Some(duration) = mise.minimum_release_age {
                if !found_mise_age
                    && ignored_mise_global.is_none_or(|global| {
                        !crate::manifest::native_age::same_config_path(&path, global)
                    })
                {
                    found_mise_age = true;
                    scope.consider(duration, path);
                }
            } else if doc
                .get("settings")
                .and_then(|v| v.get("minimum_release_age"))
                .is_some_and(|v| v.as_bool() != Some(false))
            {
                scope
                    .error
                    .get_or_insert_with(|| format!("invalid minimum_release_age in {file}"));
            }
        }
        scope
    }

    fn consider(&mut self, duration: Duration, source: PathBuf) {
        if self
            .project
            .as_ref()
            .is_none_or(|old| duration > old.duration)
        {
            self.project = Some(ProjectAge { duration, source });
        }
    }
}

fn read_document(path: &Path, file: &str) -> Result<Option<toml::Value>, String> {
    #[cfg(test)]
    tests::TOML_READS.set(tests::TOML_READS.get() + 1);
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => {
            return Ok(None);
        }
        Err(error) => return Err(format!("cannot read {file}: {error}")),
    };
    #[cfg(test)]
    tests::TOML_PARSES.set(tests::TOML_PARSES.get() + 1);
    toml::from_str(&text)
        .map(Some)
        .map_err(|_| format!("invalid TOML in {file}"))
}

fn project_scope_root(root: &Path) -> PathBuf {
    #[cfg(test)]
    tests::ROOT_SEARCHES.set(tests::ROOT_SEARCHES.get() + 1);
    for parent in root.ancestors() {
        let cargo = has_workspace_table(&parent.join("Cargo.toml"), &["workspace"]);
        let uv = has_workspace_table(&parent.join("pyproject.toml"), &["tool", "uv", "workspace"]);
        if parent.join("pnpm-workspace.yaml").is_file() || cargo || uv {
            return parent.to_path_buf();
        }
    }
    root.to_path_buf()
}

pub(super) fn cargo_workspace_root(path: &Path) -> PathBuf {
    let root = absolute(path);
    if has_workspace_table(&root.join("Cargo.toml"), &["workspace"]) {
        return root;
    }
    root.ancestors()
        .skip(1)
        .find(|parent| has_workspace_table(&parent.join("Cargo.toml"), &["workspace"]))
        .map(Path::to_path_buf)
        .unwrap_or(root)
}

fn has_workspace_table(path: &Path, keys: &[&str]) -> bool {
    let Ok(content) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(document) = toml::from_str::<toml::Value>(&content) else {
        return false;
    };
    keys.iter()
        .try_fold(&document, |value, key| value.get(*key))
        .is_some_and(toml::Value::is_table)
}

fn absolute(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(path)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Language;
    use crate::orchestrator::Orchestrator;
    use crate::output::{JsonFormatter, OutputFormatter, Verbosity};
    use clap::Parser;
    use std::cell::Cell;

    thread_local! {
        pub(super) static ROOT_SEARCHES: Cell<usize> = const { Cell::new(0) };
        pub(super) static RESOLUTIONS: Cell<usize> = const { Cell::new(0) };
        pub(super) static SCOPES: Cell<usize> = const { Cell::new(0) };
        pub(super) static TOML_READS: Cell<usize> = const { Cell::new(0) };
        pub(super) static TOML_PARSES: Cell<usize> = const { Cell::new(0) };
    }

    fn resolve(
        args: &CliArgs,
        config: Option<&GlobalConfig>,
        dir: &Path,
        now: DateTime<Utc>,
    ) -> ResolvedAge {
        Resolver::new(args, config, now).resolve(dir)
    }

    #[tokio::test]
    async fn age_reads_are_shared_by_a_hundred_members_only_during_check() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();
        std::fs::write(root.join("bunfig.toml"), "install.minimumReleaseAge = '8d'").unwrap();
        std::fs::write(
            root.join("mise.toml"),
            "settings.minimum_release_age = '9d'\nsettings.minimum_release_age_excludes = ['foo']",
        )
        .unwrap();
        let members: Vec<_> = (0..100)
            .map(|i| {
                let dir = root.join(format!("member-{i}"));
                std::fs::create_dir(&dir).unwrap();
                std::fs::write(dir.join("Gemfile"), "").unwrap();
                dir
            })
            .collect();
        std::fs::write(members[0].join(".npmrc"), "minimum-release-age=12d").unwrap();
        let mut args =
            CliArgs::parse_from(["depup", "--no-age", "--no-osv", "--dry-run", "--quiet"]);
        args.path = root.into();
        let runner = Orchestrator::new(args).unwrap();
        for count in [
            &ROOT_SEARCHES,
            &RESOLUTIONS,
            &SCOPES,
            &TOML_READS,
            &TOML_PARSES,
        ] {
            count.set(0);
        }
        let result = runner.run_directories(&members).await;
        // #390: 変更前は 100 件で基本設定の解決が 200 回、ルート探索が 300 回。
        assert_eq!(RESOLUTIONS.get(), 100);
        assert_eq!(ROOT_SEARCHES.get(), 1);
        assert_eq!(SCOPES.get(), 101);
        // プロジェクトの age 用 TOML だけを数える (workspace の検出や各 PM は別)。
        assert_eq!(
            TOML_READS.get(),
            101 * (1 + crate::manifest::MISE_CONFIG_FILENAMES.len())
        );
        assert_eq!(TOML_PARSES.get(), 2);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let mut output = Vec::new();
        JsonFormatter::new(Verbosity::Normal)
            .format(&result, &mut output)
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
        let manifests = json["manifests"].as_array().unwrap();
        assert_eq!(manifests.len(), 100);
        for (i, manifest) in manifests.iter().enumerate() {
            let (days, path) = if i == 0 {
                (12, members[0].join(".npmrc"))
            } else {
                (9, root.join("mise.toml"))
            };
            assert_eq!(manifest["age_seconds"], days * 86400);
            assert_eq!(
                manifest["age_source"],
                crate::user_path::display(&absolute(&path)).to_string()
            );
        }

        // install からの確認と次の実行は、同じ Orchestrator でも設定を読み直す。
        std::fs::write(root.join("mise.toml"), "settings.minimum_release_age = '?'").unwrap();
        assert!(
            runner
                .resolved_age_policy_for_language(&members[0], Language::Ruby)
                .unwrap_err()
                .contains("mise.toml")
        );
        let result = runner.run_directories(&members[..2]).await;
        assert_eq!(result.errors.len(), 2);
        assert!(result.summary.manifests.is_empty());
    }

    #[test]
    fn age_notices_keep_the_nearest_source_and_warn_once_for_mise() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let app = root.join("app");
        std::fs::create_dir(&app).unwrap();
        std::fs::write(
            root.join("mise.toml"),
            "settings.minimum_release_age='8d'\nsettings.minimum_release_age_excludes=['foo']",
        )
        .unwrap();
        std::fs::write(
            root.join(".mise.toml"),
            "settings.minimum_release_age='30d'",
        )
        .unwrap();
        std::fs::write(app.join(".npmrc"), "minimum-release-age=8d").unwrap();
        let mut args = CliArgs::parse_from(["depup"]);
        args.path = root.to_owned();
        let config = toml::from_str("[age_exempt.mise]\npackages=['foo']").unwrap();
        let runner = Orchestrator::new(args)
            .unwrap()
            .with_global_config(Some(config));
        let mut ages = runner.age_resolver();
        let (filter, policy, notices, source) = runner
            .manifest_filter_with_source(&mut ages, &app, Language::Ruby)
            .unwrap();
        assert_eq!(filter.min_age, Some(Duration::from_secs(8 * 86400)));
        assert!(source.ends_with(".npmrc"));
        assert!(policy.exemptions.is_empty());
        assert_eq!(notices.len(), 3);
        assert!(notices[1].contains("takes precedence over age_exempt"));
        assert!(notices[2].contains("minimum_release_age_excludes (foo)"));
        assert_eq!(ages.unseen_notices(notices).len(), 3);
        let (_, _, notices, source) = runner
            .manifest_filter_with_source(&mut ages, root, Language::Go)
            .unwrap();
        assert_eq!(
            source,
            crate::user_path::display(&absolute(&root.join("mise.toml"))).to_string()
        );
        assert_eq!(ages.unseen_notices(notices).len(), 1);

        // 優先順位が低くても不正値は見逃さない。
        std::fs::write(root.join(".mise.toml"), "settings.minimum_release_age=true").unwrap();
        assert!(
            runner
                .resolved_age_policy_for_language(&app, Language::Ruby)
                .unwrap_err()
                .contains(".mise.toml")
        );
    }

    #[test]
    fn running_inside_a_workspace_keeps_parent_policy_and_lock_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        let member = root.join("member");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = ['member']\n",
        )
        .unwrap();
        std::fs::write(root.join(".npmrc"), "minimum-release-age=30d\n").unwrap();
        let mut args = CliArgs::parse_from(["depup", "--no-age"]);
        args.path = member.clone();
        assert_eq!(project_scope_root(&absolute(&member)), absolute(&root));
        assert_eq!(project_scope_root(&absolute(&root)), absolute(&root));
        assert_eq!(cargo_workspace_root(&member), absolute(&root));
        assert_eq!(
            resolve(&args, None, &member, Utc::now()).policy.min_age,
            Some(Duration::from_secs(30 * 86400))
        );
    }

    #[test]
    fn project_limits_never_grant_trust_and_shared_locks_keep_only_common_versions() {
        use crate::update::Source;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let member = root.join("member");
        std::fs::create_dir(&member).unwrap();
        let mut args = CliArgs::parse_from(["depup"]);
        args.path = root.into();
        let config: GlobalConfig = toml::from_str(
            "[age_exempt.mise]\npackages=['pnpm']\n[age_exempt.npm]\npackages=['pnpm']",
        )
        .unwrap();
        let local = "[age_exempt.mise]\npackages=[{name='pnpm',version='10.0.0'}]\n[age_exempt.npm]\npackages=['other']";
        std::fs::write(member.join(".depup.toml"), local).unwrap();
        let now = Utc::now();
        let mut shared = resolve(&args, Some(&config), root, now).policy;
        assert!(
            shared
                .exemptions
                .explicit(Source::Npm, "pnpm", "10.0.0")
                .is_some()
        );
        shared.merge(&resolve(&args, Some(&config), &member, now).policy);
        assert_eq!(shared.exemptions.packages.len(), 1);
        assert!(
            shared
                .exemptions
                .explicit(Source::Mise, "pnpm", "10.0.0")
                .is_some()
        );
        assert!(
            shared
                .exemptions
                .explicit(Source::Mise, "pnpm", "10.0.1")
                .is_none()
        );
        assert!(
            resolve(&args, None, &member, now)
                .policy
                .exemptions
                .is_empty()
        );
        for local in [
            "[age_exempt]\ngithub=['other']",
            "[age_exempt.npm]\nowners=['other']\npackages=['pnpm']",
            "[age_exempt.npm]\npackages=[]",
            "[age_exempt.npm]\npackages=['*']",
        ] {
            std::fs::write(member.join(".depup.toml"), local).unwrap();
            assert!(
                resolve(&args, Some(&config), &member, now)
                    .policy
                    .exemptions
                    .is_empty()
            );
        }
        std::fs::write(member.join(".depup.toml"), local).unwrap();
        std::fs::write(root.join(".npmrc"), "minimum-release-age=4d\n").unwrap();
        assert!(
            resolve(&args, Some(&config), &member, now)
                .policy
                .exemptions
                .is_empty()
        );
    }

    #[test]
    fn scopes_inherit_strictest_setting_without_crossing_siblings_or_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let app = root.join("app");
        let sibling = root.join("other");
        std::fs::create_dir_all(app.join("nested")).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(temp.path().join(".npmrc"), "minimum-release-age=90d\n").unwrap();
        std::fs::write(app.join(".npmrc"), "minimum-release-age=30d\n").unwrap();
        let mut args = CliArgs::parse_from(["depup", "--no-age"]);
        args.path = root.clone();
        let config = GlobalConfig {
            age_exempt: AgeExemptions {
                github: vec!["example-dev".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let scoped = resolve(&args, Some(&config), &app.join("nested"), Utc::now()).policy;
        assert_eq!(scoped.min_age, Some(Duration::from_secs(30 * 86400)));
        assert!(scoped.exemptions.is_empty());
        assert_eq!(
            resolve(&args, Some(&config), &sibling, Utc::now())
                .policy
                .min_age,
            None
        );
        assert!(
            !resolve(&args, Some(&config), &sibling, Utc::now())
                .policy
                .exemptions
                .is_empty()
        );
        std::fs::write(
            root.join("bunfig.toml"),
            "[install]\nminimumReleaseAge = 3456000\n",
        )
        .unwrap();
        assert_eq!(
            resolve(&args, Some(&config), &app, Utc::now())
                .policy
                .min_age,
            Some(Duration::from_secs(40 * 86400))
        );
    }

    #[test]
    fn invalid_project_ages_are_distinct_from_missing_settings() {
        let root = tempfile::tempdir().unwrap();
        assert!(Scope::read(root.path(), None).error.is_none());
        for (file, text) in [
            (".npmrc", "minimum-release-age=30 days"),
            ("bunfig.toml", "install.minimumReleaseAge = '30 dayz'"),
            ("mise.toml", "settings.minimum_release_age = '30 dayz'"),
        ] {
            let path = root.path().join(file);
            std::fs::write(&path, text).unwrap();
            assert!(Scope::read(root.path(), None).error.unwrap().contains(file));
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn zero_project_age_cannot_disable_user_policy() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("bunfig.toml"),
            "[install]\nminimumReleaseAge = 0\n",
        )
        .unwrap();
        for (flags, days, source) in [
            (vec!["depup"], 7, "default"),
            (vec!["depup", "--age", "2w"], 14, "--age"),
            (vec!["depup", "--no-age"], 0, "bunfig.toml"),
        ] {
            let mut args = CliArgs::parse_from(flags);
            args.path = dir.path().into();
            let result = resolve(&args, None, dir.path(), Utc::now());
            assert_eq!(
                result.policy.min_age,
                Some(Duration::from_secs(days * 86400))
            );
            assert!(result.source.ends_with(source));
        }
        let config = toml::from_str("age='3w'").unwrap();
        let mut args = CliArgs::parse_from(["depup"]);
        args.path = dir.path().into();
        let resolved = resolve(&args, Some(&config), dir.path(), Utc::now());
        assert_eq!(resolved.source, "global");
        assert_eq!(
            resolved.policy.min_age,
            Some(Duration::from_secs(21 * 86400))
        );
    }

    #[test]
    fn explicit_pnpm_package_settings_do_not_require_a_lockfile() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"pnpm":{"minimumReleaseAge":43200}}"#,
        )
        .unwrap();
        let mut args = CliArgs::parse_from(["depup", "--age", "1d"]);
        args.path = dir.path().into();
        assert_eq!(
            resolve(&args, None, dir.path(), Utc::now()).policy.min_age,
            Some(Duration::from_secs(30 * 86400))
        );
    }
}
