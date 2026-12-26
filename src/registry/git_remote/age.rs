//! Git の待機期間には GitHub の Release 公開日時か署名の検証日時を必須とする。
//! 取得した日時だけを共有し、例外と境界は利用するプロジェクトごとに判定する。
use super::{GitRemote, is_allowed_git_url};
use crate::registry::{GitHubTagsAdapter, is_valid_registry_id_segment, owners};
use crate::update::{AgeExemption, AgeExemptions, Source};
use chrono::{DateTime, Utc};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{Mutex, OnceCell};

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
        // Git 自体に記録された日時は作成者が指定できる。ほかのホストは明示例外だけ。
        let Some(repo) = repo else {
            return GitAge::Unknown;
        };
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
                github
                    .git_date(
                        &repo,
                        &target.sha,
                        tag.as_ref().map(|(name, obj)| (*name, obj.as_str())),
                    )
                    .await
            })
            .await;
        match *date {
            Some(date) if date <= cutoff => GitAge::Eligible(date),
            Some(date) => GitAge::TooNew(date),
            None => GitAge::Unknown,
        }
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
    async fn github_tags_require_a_release_and_check_the_target_and_latest_date() {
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
                "/repos/example/lib/releases/tags/v1.1.0",
                OK,
                r#"{"published_at":"2024-12-01T00:00:00Z"}"#,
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
        assert_eq!(api.git_date("example/lib", SHA, None).await, None);
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v0.1.0", SHA)))
                .await,
            None
        );
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v0.1.0", TAG)))
                .await,
            None
        );
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v1.1.0", SHA)))
                .await,
            date(1)
        );
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v1.1.0", TAG)))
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
    async fn github_untagged_commit_needs_verification_and_both_dates_to_pass() {
        let api = GitHubTagsAdapter::for_test(serve_routes(vec![
            (
                "/repos/example/lib/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                OK,
                r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","commit":{"committer":{"date":"2020-01-01T00:00:00Z"},"verification":{"verified":true,"verified_at":"2025-02-01T00:00:00Z"}}}"#,
            ),
            (
                "/repos/example/lib/commits/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                OK,
                r#"{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","commit":{"committer":{"date":"2025-02-01T00:00:00Z"},"verification":{"verified":true,"verified_at":"2020-01-01T00:00:00Z"}}}"#,
            ),
            (
                "/repos/example/lib/commits/ccccccc",
                OK,
                r#"{"sha":"cccccccccccccccccccccccccccccccccccccccc","commit":{"committer":{"date":"2020-01-01T00:00:00Z"},"verification":{"verified":false,"verified_at":"2020-01-01T00:00:00Z"}}}"#,
            ),
            (
                "/repos/example/lib/commits/ddddddd",
                OK,
                r#"{"sha":"dddddddddddddddddddddddddddddddddddddddd","commit":{"committer":{"date":"2020-01-01T00:00:00Z"},"verification":{"verified":true,"verified_at":null}}}"#,
            ),
            (
                "/repos/example/lib/commits/eeeeeee",
                OK,
                r#"{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","commit":{"committer":{"date":"2020-01-01T00:00:00Z"},"verification":{"verified":true,"verified_at":"invalid"}}}"#,
            ),
        ]));
        let remote = GitRemote::new();
        let rules = AgeExemptions::default();
        let date: Date = "2025-02-01T00:00:00Z".parse().unwrap();
        for sha in [SHA, TAG] {
            let cutoff = date - chrono::Duration::seconds(1);
            assert_eq!(
                remote.age(&api, &rules, cutoff, URL, sha, None).await,
                GitAge::TooNew(date)
            );
            assert_eq!(
                remote.age(&api, &rules, date, URL, sha, None).await,
                GitAge::Eligible(date)
            );
        }
        for sha in ["ccccccc", "ddddddd", "eeeeeee"] {
            assert_eq!(
                remote.age(&api, &rules, date, URL, sha, None).await,
                GitAge::Unknown
            );
        }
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
