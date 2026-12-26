use super::*;
use crate::domain::SkipReason;
use crate::output::{JsonFormatter, OutputFormatter, Verbosity};

const OLD: &str = "2020-01-01T12:00:00Z";
const NEW: &str = "2035-01-01T12:00:00Z";

struct Repo {
    _dir: tempfile::TempDir,
    url: String,
    head: String,
    old: String,
}

impl Repo {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str], date: &str| {
            let output = std::process::Command::new("git")
                .current_dir(dir.path())
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.org",
                    "-c",
                    "commit.gpgSign=false",
                    "-c",
                    "tag.gpgSign=false",
                ])
                .args(args)
                .env("GIT_COMMITTER_DATE", date)
                .env("GIT_AUTHOR_DATE", OLD)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?} {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-b", "main"], OLD);
        git(&["commit", "--allow-empty", "-m", "old"], OLD);
        let old = git(&["rev-parse", "HEAD"], OLD);
        git(&["tag", "v1.0.0"], OLD);
        git(&["tag", "-a", "v1.1.0", "-m", "old tag"], OLD);
        git(&["tag", "-a", "v1.2.0", "-m", "new tag on old commit"], NEW);
        git(&["commit", "--allow-empty", "-m", "young"], NEW);
        git(&["tag", "-a", "v1.3.0", "-m", "backdated", &old], OLD);
        let head = git(&["rev-parse", "HEAD"], NEW);
        let url = reqwest::Url::from_directory_path(dir.path())
            .unwrap()
            .to_string();
        Self {
            _dir: dir,
            url,
            head,
            old,
        }
    }
}

fn config(repo: &Repo, trusted: bool) -> Option<crate::global_config::GlobalConfig> {
    trusted
        .then(|| toml::from_str(&format!("[age_exempt.git]\npackages=['{}']", repo.url)).unwrap())
}

#[tokio::test]
async fn git_age_cannot_use_backdated_local_tags_or_commits_without_an_exemption() {
    let repo = Repo::new();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Cargo.toml");
    let input = format!(
        r#"[package]
name='app'
version='0.1.0'
[dependencies]
fixed={{git='{url}',rev='{sha}'}}
short={{git='{url}',rev='{short}'}}
older={{git='{url}',rev='{old}'}}
tagged={{git='{url}',tag='v1.0.0'}}
moving={{git='{url}',branch='main'}}
default={{git='{url}'}}
"#,
        url = repo.url,
        sha = repo.head,
        old = repo.old,
        short = &repo.head[..9]
    );
    std::fs::write(&path, &input).unwrap();
    for (no_age, trusted) in [(false, false), (true, false), (false, true)] {
        let mut args = args(root.path());
        args.install = false;
        args.dry_run = true;
        args.no_age = no_age;
        args.include_pinned = trusted;
        let orchestrator = Orchestrator::new(args)
            .unwrap()
            .with_global_config(config(&repo, trusted));
        let result = orchestrator.run().await;
        let items = &result.summary.manifests[0].results;
        let get = |name| {
            items
                .iter()
                .find(|item| item.package_name() == name)
                .unwrap()
        };
        let guarded = !trusted && !no_age;
        if guarded {
            for name in ["tagged", "fixed", "short", "older", "moving", "default"] {
                assert!(
                    matches!(
                        get(name),
                        UpdateResult::Skip {
                            reason: SkipReason::ReleaseDateUnknown(_),
                            ..
                        }
                    ),
                    "{items:?}"
                );
            }
        } else {
            assert!(
                matches!(get("tagged"),UpdateResult::Update {new_version,age_exemption,..}
                if new_version == "v1.3.0" && age_exemption.is_some()==trusted),
                "{items:?}"
            );
            for name in ["fixed", "short", "older"] {
                assert!(
                    matches!(get(name),UpdateResult::Skip{reason: SkipReason::Pinned,age_exemption,..}
                    if age_exemption.is_some()==trusted),
                    "{items:?}"
                );
            }
            for name in ["moving", "default"] {
                assert!(get(name).is_update());
            }
        }
        let mut buf = Vec::new();
        JsonFormatter::new(Verbosity::Normal)
            .format(&result, &mut buf)
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        if guarded {
            assert!(
                json["manifests"][0]["skips"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s["name"] == "fixed"
                        && s["reason"]
                            .as_str()
                            .unwrap()
                            .starts_with("release_date_unknown:"))
            );
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), input);
    }
}

#[tokio::test]
async fn git_age_audits_actual_new_sha_and_restores_manifest_and_lock() {
    let repo = Repo::new();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Cargo.toml");
    let lock = root.path().join("Cargo.lock");
    std::fs::create_dir(root.path().join("src")).unwrap();
    std::fs::write(root.path().join("src/lib.rs"), "").unwrap();
    let original = format!(
        "[package]\nname='app'\nversion='0.1.0'\n[dependencies]\nlib={{git='{}',tag='v1.0.0'}}\n",
        repo.url
    );
    let entry = |reference: &str, sha: &str| {
        format!(
            "version=4\n[[package]]\nname='transitive'\nversion='1.0.0'\nsource='git+{}?{}#{}'\n",
            repo.url, reference, sha
        )
    };
    let old = entry("branch=main", &repo.old);
    let new = entry("branch=main", &repo.head);
    let tag = entry("tag=v1.2.0", &repo.old);
    let unknown = entry("tag=gone", &repo.old);
    for (before, after, trusted, reject) in [
        (&old, &new, false, true),
        (&new, &new, false, false),
        (&old, &tag, false, true),
        (&old, &unknown, false, true),
        (&old, &new, true, false),
    ] {
        std::fs::write(&path, &original).unwrap();
        std::fs::write(&lock, before).unwrap();
        let args = args(root.path());
        // マニフェストの更新先だけを許可し、別の参照で入った推移依存は監査する。
        let config = config(&repo, trusted).unwrap_or_else(|| {
            toml::from_str(&format!(
                "[age_exempt.git]\npackages=[{{name='{}',version='v1.3.0'}}]",
                repo.url
            ))
            .unwrap()
        });
        let orchestrator = Orchestrator::new(args.clone())
            .unwrap()
            .with_global_config(Some(config));
        let mut result = orchestrator.run().await;
        assert_eq!(
            result.summary.total_updates(),
            1,
            "{:?}",
            result.summary.manifests
        );
        let plan = InstallPlan::new(&orchestrator, &result, &None, root.path());
        let outcome = run_with(
            &args,
            &orchestrator,
            &plan,
            &mut result,
            &SystemChecks(&orchestrator),
            |cmd| {
                std::fs::write(&lock, after).unwrap();
                InstallResult::success(
                    cmd.language,
                    cmd.argv.join(" "),
                    String::new(),
                    String::new(),
                )
            },
        )
        .await;
        assert!(!outcome.install_failed);
        assert_eq!(
            outcome.audit_failed, reject,
            "{after}, {:?}",
            result.summary.lock_age_failures
        );
        assert_eq!(
            std::fs::read_to_string(&lock).unwrap(),
            *(if reject { before } else { after })
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap() == original, reject);
        assert_eq!(!result.summary.lock_age_exemptions.is_empty(), trusted);
    }
}
