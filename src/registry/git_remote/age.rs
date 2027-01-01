//! Git の待機期間には、サブモジュールのタグで明示した場合を除き、
//! GitHub の Release 公開日時か署名の検証日時を必須とする。
//! 取得した日時だけを共有し、例外と境界は利用するプロジェクトごとに判定する。
use super::{GitRemote, GitRemoteSnapshot, is_allowed_git_url};
use crate::registry::{GitHubTagsAdapter, is_valid_registry_id_segment, owners};
use crate::update::{AgeExemption, AgeExemptions, Source};
use chrono::{DateTime, Utc};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{Mutex, OnceCell};

type Date = DateTime<Utc>;
type Entry = Arc<OnceCell<Option<Date>>>;
const NO_FALLBACK: Option<std::future::Ready<Option<Date>>> = None;
#[derive(Clone, Default)]
pub(super) struct Dates(Arc<Mutex<HashMap<Target, Entry>>>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GitAge {
    Eligible(Date),
    Exempt(AgeExemption),
    TooNew(Date),
    Unknown,
}

impl GitAge {
    fn from_date(date: Option<Date>, cutoff: Date) -> Self {
        match date {
            Some(date) if date <= cutoff => Self::Eligible(date),
            Some(date) => Self::TooNew(date),
            None => Self::Unknown,
        }
    }
}

#[derive(Hash, PartialEq, Eq, Clone)]
struct Target {
    url: String,
    sha: String,
    tag: Option<String>,
    // Git 日時を許可した結果は通常の判定や同一コミットへのタグの打ち直しに流用しない。
    fallback_object: Option<String>,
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

/// タグ依存の候補選択では参照先を解決済み。lock 監査では SHA との一致を別途確かめる。
struct GitObject<'a> {
    url: &'a str,
    sha: &'a str,
    tag: Option<&'a str>,
    tag_object: Option<&'a str>,
}

impl GitRemote {
    pub(crate) async fn tag_age(
        &self,
        github: &GitHubTagsAdapter,
        rules: &AgeExemptions,
        cutoff: Date,
        snapshot: &GitRemoteSnapshot,
        name: &str,
    ) -> GitAge {
        self.tag_age_with_fallback(github, rules, cutoff, snapshot, name, NO_FALLBACK)
            .await
    }

    /// GitHub は API で日時を取得する。他の取得元だけ、例外の照合後に Git を起動する。
    pub(crate) async fn tag_age_with_fallback(
        &self,
        github: &GitHubTagsAdapter,
        rules: &AgeExemptions,
        cutoff: Date,
        snapshot: &GitRemoteSnapshot,
        name: &str,
        fallback: Option<impl Future<Output = Option<Date>>>,
    ) -> GitAge {
        let target = GitObject {
            url: &snapshot.url,
            sha: snapshot.refs.tag_commit(name).unwrap_or_default(),
            tag: Some(name),
            tag_object: snapshot.refs.tags.get(name).map(String::as_str),
        };
        self.evaluate_age(github, rules, cutoff, target, fallback)
            .await
    }

    pub(crate) async fn age(
        &self,
        github: &GitHubTagsAdapter,
        rules: &AgeExemptions,
        cutoff: Date,
        url: &str,
        sha: &str,
        tag: Option<&str>,
    ) -> GitAge {
        let target = GitObject {
            url,
            sha,
            tag,
            tag_object: None,
        };
        self.evaluate_age(github, rules, cutoff, target, NO_FALLBACK)
            .await
    }

    async fn evaluate_age(
        &self,
        github: &GitHubTagsAdapter,
        rules: &AgeExemptions,
        cutoff: Date,
        input: GitObject<'_>,
        fallback: Option<impl Future<Output = Option<Date>>>,
    ) -> GitAge {
        let GitObject {
            url,
            sha,
            tag,
            tag_object,
        } = input;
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
        if fallback.is_some() && !tag_object.is_some_and(full_sha) {
            return GitAge::Unknown;
        }
        let Some(repo) = repo else {
            return match fallback {
                Some(fetch) => GitAge::from_date(fetch.await, cutoff),
                None => GitAge::Unknown,
            };
        };
        let target = Target {
            url: url.to_owned(),
            sha,
            tag: tag.map(str::to_owned),
            fallback_object: tag_object.filter(|_| fallback.is_some()).map(str::to_owned),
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
                let snapshot;
                let tag = if let Some(name) = tag {
                    let (commit, object) = match tag_object {
                        Some(object) => (input.sha, object),
                        None => {
                            snapshot = self.fetch_shared(url).await.ok()?;
                            (
                                snapshot.refs.tag_commit(name)?,
                                snapshot.refs.tags.get(name)?.as_str(),
                            )
                        }
                    };
                    if commit != target.sha || !full_sha(object) {
                        return None;
                    }
                    Some((name, object))
                } else {
                    None
                };
                github
                    .git_date(&repo, &target.sha, tag, fallback.is_some())
                    .await
            })
            .await;
        GitAge::from_date(*date, cutoff)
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
        let remote = GitRemote::new();
        let snapshot = remote.seed_refs(URL, &format!(
            "{SHA}\trefs/tags/v1.0.0\n{TAG}\trefs/tags/v1.1.0\n{SHA}\trefs/tags/v1.1.0^{{}}\n"
        )).await;
        let rules = AgeExemptions::default();
        let february = "2025-02-01T00:00:00Z".parse::<Date>().unwrap();
        let march = "2025-03-01T00:00:00Z".parse::<Date>().unwrap();
        // 軽量タグは公開日、注釈付きタグはタグオブジェクトの日時が最も新しい。
        assert_eq!(
            remote
                .tag_age(&api, &rules, february, &snapshot, "v1.0.0")
                .await,
            GitAge::TooNew(march)
        );
        assert_eq!(
            remote
                .tag_age(&api, &rules, february, &snapshot, "v1.1.0")
                .await,
            GitAge::Eligible(february)
        );
        // lock 監査は同じ日付でもプロジェクトの境界で再判定し、違う SHA は拒否する。
        assert_eq!(
            remote
                .age(&api, &rules, march, URL, SHA, Some("v1.0.0"))
                .await,
            GitAge::Eligible(march)
        );
        assert_eq!(
            remote
                .age(&api, &rules, march, URL, TAG, Some("v1.1.0"))
                .await,
            GitAge::Unknown
        );

        let date = |month| format!("2025-{month:02}-01T00:00:00Z").parse::<Date>().ok();
        assert_eq!(api.git_date("example/lib", SHA, None, false).await, None);
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v0.1.0", SHA)), false)
                .await,
            None
        );
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v0.1.0", TAG)), false)
                .await,
            None
        );
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v1.1.0", SHA)), false)
                .await,
            date(1)
        );
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v1.1.0", TAG)), false)
                .await,
            date(2)
        );
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v1.0.0", TAG)), false)
                .await,
            date(3)
        );
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v2.0.0", TAG)), false)
                .await,
            None
        );
        assert_eq!(
            api.git_date("example/lib", SHA, Some(("v1.0.0", &"c".repeat(40))), false)
                .await,
            None
        );
    }

    #[tokio::test]
    async fn submodule_fallback_only_accepts_missing_releases_and_isolates_cached_dates() {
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
                "/repos/example/lib/releases/tags/v2.0.0",
                OK,
                r#"{"published_at":"2025-03-01T00:00:00Z"}"#,
            ),
            (
                "/repos/example/lib/releases/tags/v3.0.0",
                OK,
                r#"{"published_at":null}"#,
            ),
            (
                "/repos/example/lib/releases/tags/v4.0.0",
                OK,
                r#"{"draft":true,"published_at":"2024-01-01T00:00:00Z"}"#,
            ),
            (
                "/repos/example/lib/releases/tags/v5.0.0",
                "403 Forbidden\r\n",
                "",
            ),
            (
                "/repos/example/lib/releases/tags/v6.0.0",
                OK,
                r#"{"published_at":"invalid"}"#,
            ),
        ]));
        let remote = GitRemote::new();
        let rules = AgeExemptions::default();
        let january: Date = "2025-01-01T00:00:00Z".parse().unwrap();
        let february: Date = "2025-02-01T00:00:00Z".parse().unwrap();
        let march: Date = "2025-03-01T00:00:00Z".parse().unwrap();
        let mut snapshot = GitRemoteSnapshot::new(URL, Default::default());
        for major in 1..=6 {
            snapshot
                .refs
                .tags
                .insert(format!("v{major}.0.0"), SHA.into());
        }
        // GitHub での認証失敗や不完全な応答を Git コマンドで補ってはならない。
        let fallback = || Some(async { panic!("unexpected Git fetch") });
        let check =
            |name| remote.tag_age_with_fallback(&api, &rules, january, &snapshot, name, fallback());
        assert_eq!(check("v1.0.0").await, GitAge::Eligible(january));
        assert_eq!(check("v2.0.0").await, GitAge::TooNew(march));
        for tag in ["v3.0.0", "v4.0.0", "v5.0.0", "v6.0.0"] {
            assert_eq!(check(tag).await, GitAge::Unknown, "{tag}");
        }
        assert_eq!(
            remote
                .tag_age(&api, &rules, january, &snapshot, "v1.0.0")
                .await,
            GitAge::Unknown
        );
        // 同じ名前、同じコミットでも、あとで注釈を付けたらその日時を確認し直す。
        snapshot.refs.tags.insert("v1.0.0".into(), TAG.into());
        snapshot.refs.tags.insert("v1.0.0^{}".into(), SHA.into());
        assert_eq!(
            remote
                .tag_age_with_fallback(&api, &rules, january, &snapshot, "v1.0.0", fallback())
                .await,
            GitAge::TooNew(february)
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
