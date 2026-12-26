//! 配布元が管理する現在の権限だけを読み、欠落や未知の役割は一覧全体を未確認とする。
use super::{
    CratesIoRateLimit, GitHubTagsAdapter, HttpClient, is_valid_registry_id_segment as segment,
};
use crate::update::{AgeExemptions, Source, TrustedPackage, owners::mise_source};
use serde_json::Value;

fn accounts(list: &Value, field: &str) -> Option<Vec<String>> {
    list.as_array()?
        .iter()
        .map(|item| Some(item[field].as_str()?.to_owned()))
        .collect()
}

pub(super) fn npm(name: &str, returned: &Value, maintainers: &Value) -> Option<Vec<String>> {
    if returned != name {
        return None;
    }
    accounts(maintainers, "name")
}

/// 公開できる Maintainer も全員照合する。所有者も所有組織もない一覧には例外を与えない。
fn publishing_accounts(
    roles: &Value,
    login_field: &str,
    [owner, maintainer]: [&str; 2],
    organization: Option<String>,
) -> Option<Vec<String>> {
    let mut has_owner = organization.is_some();
    let mut names: Vec<_> = organization.into_iter().collect();
    for entry in roles.as_array()? {
        let role = entry["role"].as_str()?;
        if role == owner {
            has_owner = true;
        } else if role != maintainer {
            return None;
        }
        let login = entry[login_field].as_str()?;
        if !segment(login) {
            return None;
        }
        names.push(login.to_owned());
    }
    has_owner.then_some(names)
}

pub(super) fn pypi(ownership: &Value) -> Option<Vec<String>> {
    let organization = match ownership.get("organization")? {
        Value::Null => None,
        Value::String(slug) if segment(slug) => Some(format!("org:{slug}")),
        _ => return None,
    };
    publishing_accounts(
        &ownership["roles"],
        "user",
        ["Owner", "Maintainer"],
        organization,
    )
}

fn crates(data: &Value) -> Option<Vec<String>> {
    data["users"]
        .as_array()?
        .iter()
        .map(|account| {
            let login = account["login"].as_str()?;
            match account["kind"].as_str()? {
                "user" if !login.contains(':') => Some(login.to_owned()),
                "team" if login.starts_with("github:") => Some(login.to_owned()),
                _ => None,
            }
        })
        .collect()
}

fn gems(data: &Value) -> Option<Vec<String>> {
    publishing_accounts(data, "handle", ["owner", "maintainer"], None)
}

pub(super) async fn crate_owners(
    client: &HttpClient,
    limit: &CratesIoRateLimit,
    endpoint: &str,
    name: &str,
) -> Option<Vec<String>> {
    let url = format!("{endpoint}/owners");
    let _permit = limit.acquire().await;
    let response = client
        .get_with_context_paced(&url, name, "crates.io", || limit.wait_for_interval())
        .await
        .ok()?;
    if response.status() != reqwest::StatusCode::OK || response.url().as_str() != url {
        return None;
    }
    crates(&response.json().await.ok()?)
}

async fn fetch(client: &HttpClient, url: String, name: &str) -> Option<Value> {
    let response = client.get_with_context(&url, name, "owners").await.ok()?;
    if response.status() != reqwest::StatusCode::OK || response.url().as_str() != url {
        return None;
    }
    response.json().await.ok()
}

pub(crate) async fn github(
    rules: &AgeExemptions,
    adapter: &GitHubTagsAdapter,
    source: Source,
    key: &str,
    repo: &str,
) {
    let Some((owner, _)) = repo.split_once('/') else {
        return;
    };
    if rules
        .owners
        .get(&source)
        .is_some_and(|trusted| trusted.contains(&owner.to_ascii_lowercase()))
    {
        rules
            .verified
            .lookup(source, key, adapter.current_owner(repo))
            .await;
    }
}

/// npm・PyPI・crates.io の通常の依存は各 adapter が取得する。mise の明示 backend は同じ情報源で検証する。
pub(crate) async fn prepare(
    rules: &AgeExemptions,
    client: &HttpClient,
    limit: &CratesIoRateLimit,
    source: Source,
    key: &str,
) {
    if !rules.wants_owners(source, key) {
        return;
    }
    let (registry, name) = if source == Source::Mise {
        let Some(pair) = mise_source(key) else { return };
        pair
    } else {
        (source, key)
    };
    let name = registry.canonical(name);
    let name = name.as_ref();
    if matches!(registry, Source::Go | Source::Swift | Source::Mise) {
        let repo = if registry == Source::Go {
            let Some(path) = name.strip_prefix("github.com/") else {
                return;
            };
            if !path.split('/').all(segment) {
                return;
            }
            path.split('/').take(2).collect::<Vec<_>>().join("/")
        } else {
            name.to_owned()
        };
        github(
            rules,
            &GitHubTagsAdapter::new(client.clone()),
            registry,
            name,
            &repo,
        )
        .await;
        return;
    }
    rules
        .verified
        .lookup(registry, name, async {
            match registry {
                Source::Rubygems if segment(name) => {
                    let data = fetch(
                        client,
                        format!("https://rubygems.org/api/v1/gems/{name}/owners.json"),
                        name,
                    )
                    .await?;
                    gems(&data)
                }
                Source::Packagist
                    if name
                        .split_once('/')
                        .is_some_and(|(a, b)| segment(a) && segment(b)) =>
                {
                    let data = fetch(
                        client,
                        format!("https://packagist.org/packages/{name}.json"),
                        name,
                    )
                    .await?;
                    if data["package"]["name"] != name {
                        return None;
                    }
                    accounts(&data["package"]["maintainers"], "name")
                }
                Source::CratesIo
                    if name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) =>
                {
                    crate_owners(
                        client,
                        limit,
                        &format!("https://crates.io/api/v1/crates/{name}"),
                        name,
                    )
                    .await
                }
                Source::Npm
                    if (TrustedPackage {
                        source: registry,
                        package: name.to_string(),
                        version: None,
                    })
                    .validate() =>
                {
                    let data =
                        fetch(client, format!("https://registry.npmjs.org/{name}"), name).await?;
                    npm(name, &data["name"], &data["maintainers"])
                }
                Source::Pypi if super::is_valid_pypi_package_name(name) => {
                    let data =
                        fetch(client, format!("https://pypi.org/pypi/{name}/json"), name).await?;
                    if registry.canonical(data["info"]["name"].as_str()?) != name {
                        return None;
                    }
                    pypi(&data["ownership"])
                }
                _ => None,
            }
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recent_releases_require_trust_in_owners_and_maintainers() {
        use crate::domain::Language;
        use crate::registry::{PypiRelease, PypiReleases};
        use crate::update::VersionInfo;

        let config: crate::global_config::GlobalConfig = toml::from_str(
            "[age_exempt.pypi]\nowners=['alice','bob']\n[age_exempt.rubygems]\nowners=['alice','bob']",
        )
        .unwrap();
        let mut rules = config.age_exempt;
        let cutoff = "2026-01-01T00:00:00Z".parse().unwrap();
        let published = "2026-01-02T00:00:00Z".parse().unwrap();
        let version = VersionInfo::new("1.0.0", published);
        for (name, maintainer, allowed) in [("mixed", "eve", false), ("trusted", "bob", true)] {
            let release = PypiRelease {
                files: [("sample.whl".into(), ("abc".into(), published))].into(),
                publisher: None,
            };
            rules.pypi.insert(
                name.into(),
                PypiReleases([(version.version.clone(), release)].into()).into(),
            );
            rules.verified.record(
                Source::Pypi,
                name,
                pypi(&json!({
                    "organization":null, "roles":[
                        {"role":"Owner","user":"Alice"},
                        {"role":"Maintainer","user":maintainer}
                    ]
                })),
            );
            rules.verified.record(
                Source::Rubygems,
                name,
                gems(&json!([
                    {"role":"owner","handle":"alice"},
                    {"role":"maintainer","handle":maintainer}
                ])),
            );
            for (language, source) in [(Language::Python, "pypi"), (Language::Ruby, "rubygems")] {
                assert_eq!(
                    rules.admits(language, name, &version, cutoff),
                    allowed,
                    "{source}/{name}"
                );
                if allowed {
                    assert_eq!(
                        rules.exemption(language, name, &version).unwrap().identity,
                        format!("{source}:alice,bob")
                    );
                }
            }
        }
    }

    #[test]
    fn pypi_requires_all_current_owners_and_keeps_organizations_separate() {
        let config: crate::global_config::GlobalConfig =
            toml::from_str("[age_exempt.pypi]\nowners=['Alice','org:team']").unwrap();
        let rules = config.age_exempt;
        let alice = json!({"role":"Owner","user":"ALICE"});
        let other = json!({"role":"Owner","user":"bob"});
        let maintainer = json!({"role":"Maintainer","user":"bob"});
        for (name, data, allowed) in [
            ("sole", json!({"organization":null,"roles":[alice]}), true),
            (
                "org-with-maintainer",
                json!({"organization":"team","roles":[alice,maintainer]}),
                false,
            ),
            (
                "joint",
                json!({"organization":null,"roles":[alice,other]}),
                false,
            ),
            ("org", json!({"organization":"team","roles":[alice]}), true),
            ("org-only", json!({"organization":"team","roles":[]}), true),
            ("someone", json!({"organization":"alice","roles":[]}), false),
            ("missing", json!({"roles":[alice]}), false),
            (
                "no-owner",
                json!({"organization":null,"roles":[{"role":"Maintainer","user":"alice"}]}),
                false,
            ),
            (
                "missing-user",
                json!({"organization":null,"roles":[alice,{"role":"Maintainer"}]}),
                false,
            ),
            (
                "partial",
                json!({"organization":null,"roles":[alice,{"role":"Owner"}]}),
                false,
            ),
            (
                "novel",
                json!({"organization":null,"roles":[alice,{"role":"Admin","user":"bob"}]}),
                false,
            ),
            (
                "malformed",
                json!({"organization":null,"roles":[{"role":"Owner","user":"org:team"}]}),
                false,
            ),
        ] {
            rules.verified.record(Source::Pypi, name, pypi(&data));
            assert_eq!(
                rules.owner_evidence(Source::Pypi, name).is_some(),
                allowed,
                "{name}"
            );
        }
        assert_eq!(
            rules.owner_evidence(Source::Pypi, "org").unwrap().identity,
            "pypi:alice,org:team"
        );
    }

    #[test]
    fn reject_incomplete_registry_lists_and_unverified_metadata() {
        assert!(crates(&json!({"users":[{"kind":"team","login":"alice"}]})).is_none());
        assert!(crates(&json!({"users":[{"kind":"user","login":"alice"},{}]})).is_none());
        assert!(npm("a", &json!("b"), &json!([{"name":"alice"}])).is_none());
        assert!(npm("a", &json!("a"), &json!([{"name":"alice"},{"email":"x"}])).is_none());
        assert_eq!(
            gems(&json!([{"handle":"alice","role":"owner"},{"handle":"bob","role":"maintainer"}]))
                .unwrap(),
            ["alice", "bob"]
        );
        assert!(gems(&json!([{"role":"maintainer","handle":"alice"}])).is_none());
        for invalid in [
            json!({"role":"maintainer"}),
            json!({"role":"maintainer","handle":""}),
            json!({"role":"other","handle":"bob"}),
        ] {
            assert!(gems(&json!([{"role":"owner","handle":"alice"},invalid])).is_none());
        }
        assert!(
            gems(&json!([{"handle":"alice","role":"owner"},{"role":"owner","handle":null}]))
                .is_none()
        );
        assert!(accounts(&json!([{"name":"alice"},{}]), "name").is_none());
    }

    #[tokio::test]
    async fn transferred_github_repo_does_not_keep_its_old_owners_grant() {
        let (api, server) = crate::test_support::http::serve_responses(vec![
            (
                "GET /repos/o/r ",
                "200 OK\r\n",
                r#"{"full_name":"new/r","owner":{"login":"new"}}"#,
            ),
            (
                "GET /repos/o/other ",
                "200 OK\r\n",
                r#"{"full_name":"O/other","owner":{"login":"O"}}"#,
            ),
        ]);
        let adapter = GitHubTagsAdapter::for_test(api);
        assert!(adapter.current_owner("o/r").await.is_none());
        assert_eq!(adapter.current_owner("o/other").await.unwrap(), ["O"]);
        server.join().unwrap();
    }
}
