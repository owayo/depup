//! PyPI がアップロード時に検証した Trusted Publishing の証明を配布ファイルに結び付ける。
//! 作者名・プロジェクトのリンク・パッケージ名と同名のアカウントは根拠にしない。
use super::HttpClient;
use crate::update::{AgeExemption, AgeExemptions, Source};
use base64::prelude::*;
use chrono::{DateTime, Utc};
use futures::{StreamExt, stream};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PypiReleases(pub BTreeMap<String, Release>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Release {
    pub files: BTreeMap<String, (String, DateTime<Utc>)>,
    pub publisher: Option<String>,
}

impl Release {
    pub fn latest(&self) -> DateTime<Utc> {
        self.files
            .values()
            .map(|(_, date)| *date)
            .max()
            .expect("non-empty release")
    }
}

#[derive(Deserialize)]
struct Metadata {
    #[serde(default)]
    ownership: Value,
    info: Package,
    releases: BTreeMap<String, Vec<File>>,
}
#[derive(Deserialize)]
struct Package {
    name: String,
}
#[derive(Deserialize)]
struct File {
    filename: String,
    url: String,
    digests: Digests,
    upload_time_iso_8601: DateTime<Utc>,
    yanked: bool,
}
#[derive(Deserialize)]
struct Digests {
    sha256: String,
}

async fn json<T: serde::de::DeserializeOwned>(
    client: &HttpClient,
    url: &str,
    name: &str,
) -> Option<T> {
    let response = client.get_with_context(url, name, "PyPI").await.ok()?;
    if response.url().as_str() != url {
        return None;
    }
    response.json().await.ok()
}

fn trusted_repository<'a>(provenance: &'a Value, filename: &str, hash: &str) -> Option<&'a str> {
    if provenance["version"] != 1 {
        return None;
    }
    provenance["attestation_bundles"]
        .as_array()?
        .iter()
        .find_map(|bundle| {
            let publisher = &bundle["publisher"];
            let repo = publisher["repository"].as_str()?;
            let (owner, project) = repo.split_once('/')?;
            if publisher["kind"] != "GitHub"
                || !crate::update::age_policy::valid_github_login(owner)
                || !super::is_valid_registry_id_segment(project)
            {
                return None;
            }
            bundle["attestations"]
                .as_array()?
                .iter()
                .find_map(|attestation| {
                    let material = &attestation["verification_material"];
                    let envelope = &attestation["envelope"];
                    if attestation["version"] != 1
                        || material["certificate"].as_str()?.is_empty()
                        || material["transparency_entries"].as_array()?.is_empty()
                        || envelope["signature"].as_str()?.is_empty()
                    {
                        return None;
                    }
                    let bytes = BASE64_STANDARD
                        .decode(envelope["statement"].as_str()?)
                        .ok()?;
                    let statement: Value = serde_json::from_slice(&bytes).ok()?;
                    let [subject] = statement["subject"].as_array()?.as_slice() else {
                        return None;
                    };
                    (statement["_type"] == "https://in-toto.io/Statement/v1"
                        && statement["predicateType"]
                            == "https://docs.pypi.org/attestations/publish/v1"
                        && subject["name"] == filename
                        && subject["digest"]["sha256"] == hash)
                        .then_some(repo)
                })
        })
}

async fn publisher(
    client: &HttpClient,
    name: &str,
    version: &str,
    files: &[File],
) -> Option<String> {
    let mut checks = stream::iter(files)
        .map(|file| async move {
            let url = format!(
                "https://pypi.org/integrity/{name}/{version}/{}/provenance",
                file.filename
            );
            let value: Value = json(client, &url, name).await?;
            trusted_repository(&value, &file.filename, &file.digests.sha256)
                .map(str::to_ascii_lowercase)
        })
        .buffer_unordered(6);
    let repository = checks.next().await??;
    while let Some(checked) = checks.next().await {
        if checked? != repository {
            return None;
        }
    }
    Some(repository)
}

impl PypiReleases {
    pub async fn fetch(
        client: &HttpClient,
        name: &str,
        cutoff: DateTime<Utc>,
        now: DateTime<Utc>,
        verify: bool,
        cache: Option<&crate::update::owners::OwnerCache>,
    ) -> Option<(Self, Vec<crate::update::VersionInfo>)> {
        if !super::is_valid_pypi_package_name(name) {
            return None;
        }
        let metadata: Metadata =
            json(client, &format!("https://pypi.org/pypi/{name}/json"), name).await?;
        if crate::manifest::normalize_python_package_name(&metadata.info.name) != name {
            return None;
        }
        if let Some(cache) = cache {
            cache.record(Source::Pypi, name, super::owners::pypi(&metadata.ownership));
        }
        let mut releases = BTreeMap::new();
        let mut versions = Vec::new();
        for (version, mut files) in metadata.releases {
            // PyPIAdapter と同じく yank 済みしかない版を除き、最初の upload を版の日付に使う。
            if files.iter().any(|file| !file.yanked) {
                versions.push(crate::update::VersionInfo::with_released_at(
                    &version,
                    files.iter().map(|f| f.upload_time_iso_8601).min(),
                ));
            }
            files.retain(|file| !file.yanked);
            if files.is_empty()
                || version.parse::<pep440_rs::Version>().is_err()
                || !version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-+!".contains(&b))
                || files.iter().any(|file| {
                    file.upload_time_iso_8601 > now
                        || !file
                            .url
                            .starts_with("https://files.pythonhosted.org/packages/")
                        || file.url.rsplit('/').next() != Some(&file.filename)
                        || !file
                            .filename
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-+!".contains(&b))
                        || file.digests.sha256.len() != 64
                        || !file.digests.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                })
            {
                continue;
            }
            let publisher = if verify && files.iter().any(|f| f.upload_time_iso_8601 > cutoff) {
                publisher(client, name, &version, &files).await
            } else {
                None
            };
            let files = files
                .into_iter()
                .map(|f| (f.url, (f.digests.sha256, f.upload_time_iso_8601)))
                .collect();
            releases.insert(version, Release { files, publisher });
        }
        versions.sort();
        Some((Self(releases), versions))
    }

    pub fn exemption(
        &self,
        rules: &AgeExemptions,
        name: &str,
        version: &str,
    ) -> Option<AgeExemption> {
        let release = self.0.get(version)?;
        if !rules.in_scope(Source::Pypi, name, version) {
            return None;
        }
        if let Some(reason) = rules.package_or_owner(Source::Pypi, name, version) {
            return Some(reason);
        }
        // github だけの既存設定では PyPI の対象を増やさない。プロジェクトが挙げた名前に限る。
        rules.limits.as_ref()?;
        let repository = release.publisher.as_deref()?;
        let (owner, _) = repository.split_once('/')?;
        rules
            .github
            .iter()
            .any(|login| login.eq_ignore_ascii_case(owner))
            .then(|| AgeExemption {
                identity: format!("github:{repository}"),
                evidence: "pypi_trusted_publishing".into(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{domain::Language, update::VersionInfo};
    use serde_json::json;

    #[test]
    fn requires_the_publication_statement_for_this_artifact() {
        let statement = json!({"_type":"https://in-toto.io/Statement/v1","predicateType":"https://docs.pypi.org/attestations/publish/v1","subject":[{"name":"sample.whl","digest":{"sha256":"abc"}}]});
        let encoded = BASE64_STANDARD.encode(statement.to_string());
        let mut provenance = json!({"version":1,"attestation_bundles":[{
            "publisher":{"kind":"GitHub","repository":"org/repo"},
            "attestations":[{"version":1,"verification_material":{"certificate":"cert","transparency_entries":[{}]},"envelope":{"statement":encoded,"signature":"sig"}}]
        }]});
        let repo = |v: &Value| trusted_repository(v, "sample.whl", "abc").map(str::to_owned);
        assert_eq!(repo(&provenance).as_deref(), Some("org/repo"));
        assert!(trusted_repository(&provenance, "other.whl", "abc").is_none());
        assert!(trusted_repository(&provenance, "sample.whl", "def").is_none());
        provenance["attestation_bundles"][0]["publisher"]["kind"] = json!("GitLab");
        assert!(repo(&provenance).is_none());
        assert!(
            repo(&json!({"author":"org","repository":"https://github.com/org/repo"})).is_none()
        );
    }

    #[test]
    fn direct_pypi_publisher_requires_local_scope_and_verified_repository() {
        let mut rules: AgeExemptions = toml::from_str("github=['team']").unwrap();
        let mut release = Release {
            files: BTreeMap::from([("sample.whl".into(), ("abc".into(), Utc::now()))]),
            publisher: Some("team/library".into()),
        };
        let version = VersionInfo::now("2.0.0");
        let insert = |rules: &mut AgeExemptions, r: &Release| {
            rules.pypi.insert(
                "a-b".into(),
                std::sync::Arc::new(PypiReleases(BTreeMap::from([("2.0.0".into(), r.clone())]))),
            );
        };
        let reason = |rules: &AgeExemptions| rules.exemption(Language::Python, "A__B", &version);
        insert(&mut rules, &release);
        assert!(reason(&rules).is_none());
        rules.restrict(&[crate::update::TrustedPackage {
            source: Source::Pypi,
            package: "a-b".into(),
            version: Some("2.0.0".into()),
        }]);
        assert_eq!(reason(&rules).unwrap().identity, "github:team/library");
        for owner in [None, Some("team-other/library".into())] {
            release.publisher = owner;
            insert(&mut rules, &release);
            assert!(reason(&rules).is_none());
        }
        rules.packages = rules.limits.clone().unwrap();
        assert_eq!(reason(&rules).unwrap().identity, "pypi:a-b");
        assert!(
            rules
                .exemption(Language::Python, "a-b", &VersionInfo::now("2.0.1"))
                .is_none()
        );
    }
}
