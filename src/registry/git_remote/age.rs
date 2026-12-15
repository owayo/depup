//! Git の日時はコミット・注釈付きタグ・GitHub Release の一番新しいもの。
//! 取得した日時だけを共有し、例外と境界は利用するプロジェクトごとに判定する。
use super::{GitRemote, LS_REMOTE_TIMEOUT, is_allowed_git_url, ls_remote_ssh_command};
use crate::registry::{GitHubTagsAdapter, is_valid_registry_id_segment, owners};
use crate::update::{AgeExemption, AgeExemptions, Source};
use chrono::{DateTime, Utc};
use std::{collections::HashMap, path::Path, sync::Arc};
use tokio::{
    process::Command,
    sync::{Mutex, OnceCell},
};

type Date = DateTime<Utc>;
type Entry = Arc<OnceCell<Option<Date>>>;
#[derive(Clone, Default)]
pub(super) struct Dates(Arc<Mutex<HashMap<Target, Entry>>>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GitAge {
    Eligible(Date),
    Exempt(AgeExemption),
    TooNew(Date),
    Unknown,
}

#[derive(Hash, PartialEq, Eq, Clone)]
struct Target {
    url: String,
    sha: String,
    tag: Option<String>,
}

/// URL を正規化して別のホストやパスの許可を流用しない。
fn github_repo(url: &str) -> Option<String> {
    let path = if let Some((_, rest)) = url.split_once("://") {
        let (authority, path) = rest.split_once('/')?;
        let parsed = reqwest::Url::parse(url).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        let github = matches!(
            (parsed.scheme(), host.as_str(), parsed.port()),
            ("https", "github.com", None)
                | ("ssh", "github.com", None | Some(22))
                | ("ssh", "ssh.github.com", Some(443))
        );
        if !github
            || authority.contains(['\\', ' ', '\t', '\n', '\r', '?', '#'])
            || parsed.path().strip_prefix('/')? != path
        {
            return None;
        }
        path
    } else {
        let (host, path) = url.split_once(':')?;
        if !host.eq_ignore_ascii_case("git@github.com") {
            return None;
        }
        path
    };
    let path = path.trim_end_matches('/');
    let repo = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = repo.split_once('/')?;
    (is_valid_registry_id_segment(owner) && is_valid_registry_id_segment(name))
        .then(|| repo.to_ascii_lowercase())
}

pub(crate) fn valid_trusted_git_url(url: &str) -> bool {
    if !is_allowed_git_url(url) || url.contains(['?', '#']) || github_repo(url).is_some() {
        return false;
    }
    if let Some(rest) = url.strip_prefix("git@") {
        return rest.split_once(':').is_some_and(|(host, path)| {
            !host.is_empty() && !host.contains('@') && !path.is_empty()
        });
    }
    reqwest::Url::parse(url).is_ok_and(|u| {
        u.password().is_none()
            && (u.username().is_empty() || u.scheme() == "ssh")
            && !matches!(u.path(), "" | "/")
    })
}

fn full_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|c| c.is_ascii_hexdigit())
}

impl GitRemote {
    pub(crate) async fn age(
        &self,
        github: &GitHubTagsAdapter,
        rules: &AgeExemptions,
        cutoff: Date,
        url: &str,
        sha: &str,
        tag: Option<&str>,
    ) -> GitAge {
        if !is_allowed_git_url(url)
            || !(7..=64).contains(&sha.len())
            || !sha.bytes().all(|c| c.is_ascii_hexdigit())
            || tag.is_some_and(|s| matches!(s, "" | "." | ".."))
        {
            return GitAge::Unknown;
        }
        let sha = sha.to_ascii_lowercase();
        let repo = github_repo(url);
        let (source, name) = match &repo {
            Some(repo) => (Source::Github, repo.as_str()),
            None => (Source::Git, url),
        };
        let version = tag.unwrap_or(&sha);
        if let Some(repo) = &repo
            && rules.in_scope(source, name, version)
            && rules.explicit(source, name, version).is_none()
            && rules.wants_owners(source, name)
        {
            owners::github(rules, github, source, name, repo).await;
        }
        if let Some(evidence) = rules.package_or_owner(source, name, version) {
            return GitAge::Exempt(evidence);
        }
        let target = Target {
            url: url.to_owned(),
            sha,
            tag: tag.map(str::to_owned),
        };
        let entry = self
            .dates
            .0
            .lock()
            .await
            .entry(target.clone())
            .or_default()
            .clone();
        let date = entry
            .get_or_init(|| async {
                let tag = if let Some(name) = tag {
                    let refs = self.fetch(url).await.ok()?;
                    if refs.tag_commit(name)? != target.sha {
                        return None;
                    }
                    let object = refs.tags.get(name)?;
                    if !full_sha(object) {
                        return None;
                    }
                    Some((name, object.clone()))
                } else {
                    None
                };
                if let Some(repo) = repo {
                    github
                        .git_date(
                            &repo,
                            &target.sha,
                            tag.as_ref().map(|(name, obj)| (*name, obj.as_str())),
                        )
                        .await
                } else {
                    let mut sha = target.sha;
                    if !full_sha(&sha) {
                        // fetch は短縮形を受け付けない。広告された参照だけから一意に復元する。
                        let refs = self.fetch(url).await.ok()?;
                        let mut matches = refs
                            .head
                            .iter()
                            .chain(refs.heads.values())
                            .chain(refs.tags.values())
                            .filter(|s| full_sha(s) && s.starts_with(&sha));
                        let first = matches.next()?;
                        if matches.any(|s| s != first) {
                            return None;
                        }
                        sha = first.clone();
                    }
                    let object = tag.as_ref().map_or(sha.as_str(), |(_, obj)| obj.as_str());
                    tokio::time::timeout(LS_REMOTE_TIMEOUT, fetch_date(url, &sha, object))
                        .await
                        .ok()?
                }
            })
            .await;
        match *date {
            Some(date) if date <= cutoff => GitAge::Eligible(date),
            Some(date) => GitAge::TooNew(date),
            None => GitAge::Unknown,
        }
    }
}

/// 作業ツリーにも利用者のオブジェクト DB にも書き込まない。
async fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut command = Command::new("git");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_SHALLOW_FILE",
        "GIT_QUARANTINE_PATH",
    ] {
        command.env_remove(key);
    }
    if let Some(ssh) = ls_remote_ssh_command().await {
        command.env("GIT_SSH_COMMAND", ssh);
    }
    let output = command
        .current_dir(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

async fn fetch_date(url: &str, sha: &str, object: &str) -> Option<Date> {
    let temp = tempfile::tempdir().ok()?;
    let dir = temp.path();
    let format = if sha.len() == 64 {
        "--object-format=sha256"
    } else {
        "--object-format=sha1"
    };
    git(dir, &["init", "--bare", "--quiet", "--template=", format]).await?;
    let refspec = format!("{object}:refs/tags/depup");
    git(
        dir,
        &[
            "fetch",
            "--quiet",
            "--depth=1",
            "--filter=tree:0",
            "--no-tags",
            "--no-recurse-submodules",
            "--",
            url,
            &refspec,
        ],
    )
    .await?;
    let data = git(dir, &["for-each-ref",
        "--format=%(objecttype) %(objectname) %(creatordate:unix) %(*objecttype) %(*objectname) %(*committerdate:unix)",
        "refs/tags/depup"]).await?;
    let fields = data.split_ascii_whitespace().collect::<Vec<_>>();
    let date = |s: &str| Date::from_timestamp(s.parse().ok()?, 0);
    match fields.as_slice() {
        ["commit", id, timestamp] if *id == sha && sha == object => date(timestamp),
        ["tag", id, tagged, "commit", target, committed] if *id == object && *target == sha => {
            Some(date(tagged)?.max(date(committed)?))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{global_config::GlobalConfig, test_support::http::serve_routes};

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TAG: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const OK: &str = "200 OK\r\n";
    const URL: &str = "https://github.com/Example/Lib.git";

    #[test]
    fn github_trust_requires_exact_repository_and_host() {
        for url in [
            URL,
            "git@github.com:example/lib.git",
            "ssh://git@github.com/example/lib",
            "ssh://git@ssh.github.com:443/example/lib.git",
        ] {
            assert_eq!(github_repo(url).as_deref(), Some("example/lib"));
        }
        for url in [
            "https://github.com@other.test/example/lib",
            "https://other.test?redirect=@github.com/example/lib",
            "https://other.test#@github.com/example/lib",
            "https://github.com/example/lib/x",
            "https://github.com/../lib",
            "ssh://git@github.com:1234/example/lib",
            "https://github.com.example.org/example/lib",
            "https://github.com/example/lib?x",
        ] {
            assert_eq!(github_repo(url), None);
        }
        assert!(!valid_trusted_git_url(
            "https://user:password@example.com/repo.git"
        ));
        assert!(valid_trusted_git_url(
            "ssh://git@example.com/org/project.git"
        ));
    }

    #[tokio::test]
    async fn github_dates_cover_release_annotation_and_commit_even_after_a_tag_moves() {
        let api = GitHubTagsAdapter::for_test(serve_routes(vec![
            (
                "/repos/example/lib/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                OK,
                r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","commit":{"committer":{"date":"2025-01-01T00:00:00Z"}}}"#,
            ),
            (
                "/repos/example/lib/git/tags/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                OK,
                r#"{"object":{"type":"commit","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"tagger":{"date":"2025-02-01T00:00:00Z"}}"#,
            ),
            (
                "/repos/example/lib/releases/tags/v1.0.0",
                OK,
                r#"{"published_at":"2025-03-01T00:00:00Z"}"#,
            ),
            (
                "/repos/example/lib/releases/tags/v2.0.0",
                OK,
                r#"{"published_at":null}"#,
            ),
            (
                "/repos/example/lib/git/tags/cccccccccccccccccccccccccccccccccccccccc",
                OK,
                r#"{"object":{"type":"commit","sha":"other"},"tagger":{"date":"2024-01-01T00:00:00Z"}}"#,
            ),
        ]));
        let date = |month| format!("2025-{month:02}-01T00:00:00Z").parse::<Date>().ok();
        assert_eq!(api.git_date("example/lib", SHA, None).await, date(1));
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v0.1.0", SHA)))
                .await,
            date(1)
        );
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v0.1.0", TAG)))
                .await,
            date(2)
        );
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v1.0.0", TAG)))
                .await,
            date(3)
        );
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v2.0.0", TAG)))
                .await,
            None
        );
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v1.0.0", &"c".repeat(40))))
                .await,
            None
        );
    }

    #[tokio::test]
    async fn github_repository_rules_are_separate_from_publishers_and_respect_project_limits() {
        let api = GitHubTagsAdapter::for_test(serve_routes(vec![
            (
                "/repos/example/lib",
                OK,
                r#"{"full_name":"Example/Lib","owner":{"login":"Example"}}"#,
            ),
            (
                "/repos/example/moved",
                OK,
                r#"{"full_name":"other/moved","owner":{"login":"other"}}"#,
            ),
        ]));
        let config: GlobalConfig = toml::from_str(
            r#"
            [age_exempt.github]
            publishers = ["older"]
            owners = ["example"]
            packages = [{name="Another/Lib",version="v1.0.0"}]
        "#,
        )
        .unwrap();
        let mut rules = config.age_exempt;
        assert_eq!(rules.github, ["older"]);
        let remote = GitRemote::new();
        let cutoff = Utc::now();
        let check = |url, tag| remote.age(&api, &rules, cutoff, url, SHA, tag);
        assert!(matches!(check(URL,None).await,GitAge::Exempt(e) if e.evidence=="registry_owners"));
        assert_eq!(
            check("https://github.com/example/moved", None).await,
            GitAge::Unknown
        );
        assert!(
            matches!(check("https://github.com/another/lib",Some("v1.0.0")).await,GitAge::Exempt(e) if e.evidence=="explicit_version")
        );
        assert_eq!(
            check("https://github.com/another/lib", None).await,
            GitAge::Unknown
        );
        rules.restrict(&[]);
        assert_eq!(
            remote.age(&api, &rules, cutoff, URL, SHA, None).await,
            GitAge::Unknown
        );
        let legacy: GlobalConfig = toml::from_str("[age_exempt]\ngithub=['example']").unwrap();
        assert_eq!(
            remote
                .age(&api, &legacy.age_exempt, cutoff, URL, SHA, None)
                .await,
            GitAge::Unknown
        );
    }
}
