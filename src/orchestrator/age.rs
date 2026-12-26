//! 実行対象内の設定スコープと age の優先順位を解決する。

use crate::cli::CliArgs;
use crate::global_config::{DEFAULT_AGE, GlobalConfig};
use crate::manifest::{BunSettings, MiseSettings, PnpmSettings};
use crate::update::{AgeExemptions, AgePolicy};
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) struct ResolvedAge {
    pub policy: AgePolicy,
    project: Option<ProjectAge>,
    pub source: String,
    suppressed_exemptions: bool,
}

struct ProjectAge {
    duration: Duration,
    source: PathBuf,
}

/// 対象ディレクトリから実行ルートまでの明示設定を継承し、最も厳しい期間を採る。
/// 兄弟プロジェクトや実行ルートの外側の設定は混ぜない。
pub(super) fn resolve(
    args: &CliArgs,
    config: Option<&GlobalConfig>,
    dir: &Path,
    evaluated_at: DateTime<Utc>,
) -> ResolvedAge {
    let root = project_scope_root(&args.path);
    let dir = absolute(dir);
    let mut project = None;
    let ignored_mise_global = args
        .no_age
        .then(|| crate::manifest::native_age::global_config_path(crate::domain::Language::Mise))
        .flatten();
    if dir.starts_with(&root) {
        for scope in dir.ancestors().take_while(|scope| scope.starts_with(&root)) {
            for candidate in project_ages(scope, ignored_mise_global.as_deref()) {
                if project
                    .as_ref()
                    .is_none_or(|old: &ProjectAge| candidate.duration > old.duration)
                {
                    project = Some(candidate);
                }
            }
        }
    }
    let mut exemptions = config
        .map(|config| config.age_exempt.clone())
        .unwrap_or_default();
    if !exemptions.is_empty() && project.is_none() && !args.no_age {
        for scope in dir.ancestors().take_while(|scope| scope.starts_with(&root)) {
            match crate::config::age_limits(scope) {
                Ok(Some(limits)) => exemptions.restrict(&limits),
                Ok(None) => {}
                Err(error) => {
                    eprintln!("Warning: {error}. Age exemptions disabled.");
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
            evaluated_at,
            exemptions: if project.is_some() {
                AgeExemptions::default()
            } else {
                exemptions
            },
        },
        project,
        source,
        suppressed_exemptions,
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

/// 不正値を「設定なし」と区別する。特定の言語を選んだ場合もプロジェクト全体に効く。
pub(super) fn validate_scope(dir: &Path) -> Result<(), String> {
    PnpmSettings::checked_minimum_release_age_with_source(dir)?;
    for file in
        std::iter::once("bunfig.toml").chain(crate::manifest::MISE_CONFIG_FILENAMES.iter().copied())
    {
        let path = dir.join(file);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => {
                continue;
            }
            Err(error) => return Err(format!("cannot read {file}: {error}")),
        };
        let doc: toml::Value =
            toml::from_str(&text).map_err(|_| format!("invalid TOML in {file}"))?;
        let (section, key) = if file == "bunfig.toml" {
            ("install", "minimumReleaseAge")
        } else {
            ("settings", "minimum_release_age")
        };
        let Some(value) = doc.get(section).and_then(|v| v.get(key)) else {
            continue;
        };
        let age = if file == "bunfig.toml" {
            BunSettings::parse(&text).minimum_release_age
        } else if value.as_bool() == Some(false) {
            continue;
        } else {
            MiseSettings::parse(&text).minimum_release_age
        };
        if age.is_none() {
            return Err(format!("invalid {key} in {file}"));
        }
    }
    Ok(())
}

fn project_ages(dir: &Path, ignored_mise_global: Option<&Path>) -> Vec<ProjectAge> {
    let mut ages = Vec::new();
    // 設定ファイル自体が明示指定の根拠。lockfile の有無には依存しない。
    if let Some((duration, source)) = PnpmSettings::minimum_release_age_with_source(dir) {
        ages.push(ProjectAge {
            duration,
            source: dir.join(source),
        });
    }
    if let Some(duration) = BunSettings::from_dir(dir).minimum_release_age {
        ages.push(ProjectAge {
            duration,
            source: dir.join("bunfig.toml"),
        });
    }
    let mise = MiseSettings::from_dir_ignoring_age(dir, ignored_mise_global);
    if let Some(duration) = mise.minimum_release_age {
        ages.push(ProjectAge {
            duration,
            source: dir.join(mise.source.as_deref().unwrap_or("mise.toml")),
        });
    }
    ages
}

pub(super) fn project_scope_root(path: &Path) -> PathBuf {
    let root = absolute(path);
    for parent in root.ancestors() {
        let cargo = has_workspace_table(&parent.join("Cargo.toml"), &["workspace"]);
        let uv = has_workspace_table(&parent.join("pyproject.toml"), &["tool", "uv", "workspace"]);
        if parent.join("pnpm-workspace.yaml").is_file() || cargo || uv {
            return parent.to_path_buf();
        }
    }
    root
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
    use clap::Parser;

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
        assert_eq!(project_scope_root(&member), absolute(&root));
        assert_eq!(project_scope_root(&root), absolute(&root));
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
        assert!(validate_scope(root.path()).is_ok());
        for (file, text) in [
            (".npmrc", "minimum-release-age=30 days"),
            ("bunfig.toml", "install.minimumReleaseAge = '30 dayz'"),
            ("mise.toml", "settings.minimum_release_age = '30 dayz'"),
        ] {
            let path = root.path().join(file);
            std::fs::write(&path, text).unwrap();
            assert!(validate_scope(root.path()).unwrap_err().contains(file));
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
