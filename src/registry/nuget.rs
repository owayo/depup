use super::{HttpClient, RegistryAdapter, is_valid_registry_id_segment};
use crate::parser::nuget::{compare, normalized};
use crate::{domain::Language, error::RegistryError, update::VersionInfo};
use async_trait::async_trait;
use futures::stream::{self, StreamExt, TryStreamExt};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Cursor, Read};

const REGISTRATION: &str = "https://api.nuget.org/v3/registration5-gz-semver2";
const MAX_BYTES: usize = 64 * 1024 * 1024;

pub struct NuGetAdapter {
    client: HttpClient,
}

#[derive(Deserialize)]
struct Index {
    items: Vec<Page>,
}
#[derive(Deserialize)]
struct Page {
    #[serde(rename = "@id")]
    url: String,
    items: Option<Vec<Leaf>>,
}
#[derive(Deserialize)]
struct Leaf {
    #[serde(rename = "catalogEntry")]
    entry: Entry,
}
#[derive(Deserialize)]
struct Entry {
    id: String,
    version: String,
    listed: bool,
    deprecation: Option<serde::de::IgnoredAny>,
    published: Option<String>,
}

fn public_id(name: &str) -> Result<String, RegistryError> {
    if !is_valid_registry_id_segment(name) || name.len() > 100 {
        return Err(RegistryError::InvalidPackageName {
            name: name.into(),
            registry: "NuGet".into(),
            reason: "invalid NuGet package ID".into(),
        });
    }
    Ok(name.to_ascii_lowercase())
}

fn invalid(id: &str, err: impl ToString) -> RegistryError {
    RegistryError::InvalidResponse {
        package: id.into(),
        registry: "NuGet".into(),
        message: err.to_string(),
    }
}

fn append(
    versions: &mut Vec<VersionInfo>,
    id: &str,
    items: Vec<Leaf>,
) -> Result<(), RegistryError> {
    for Leaf { entry: e } in items {
        if !e.id.eq_ignore_ascii_case(id) {
            return Err(invalid(id, "unexpected package ID"));
        }
        if !e.listed || e.deprecation.is_some() {
            continue;
        }
        let version = e.version.split('+').next().unwrap_or_default();
        if normalized(version).is_none() {
            continue;
        }
        let published = e.published.and_then(|date| date.parse().ok());
        versions.push(VersionInfo::with_released_at(version, published));
    }
    Ok(())
}

#[async_trait]
impl RegistryAdapter for NuGetAdapter {
    fn language(&self) -> Language {
        Language::NuGet
    }
    fn registry_name(&self) -> &'static str {
        "NuGet"
    }
    async fn fetch_versions(&self, package: &str) -> Result<Vec<VersionInfo>, RegistryError> {
        let id = public_id(package)?;
        let base = format!("{REGISTRATION}/{id}");
        let index: Index = self
            .client
            .get_json(&format!("{base}/index.json"), package, self.registry_name())
            .await?;
        // 版の一覧は複数のマニフェストで共有するため、現在版にかかわらず全ページをそろえる。
        let prefix = format!("{base}/page/");
        let prefix = prefix.as_str();
        let pages = stream::iter(index.items)
            .map(|page| async move {
                if let Some(items) = page.items {
                    return Ok(items);
                }
                if !page.url.starts_with(prefix) {
                    return Err(invalid(package, "unexpected registration page"));
                }
                let full: Page = self
                    .client
                    .get_json(&page.url, package, self.registry_name())
                    .await?;
                full.items
                    .ok_or_else(|| invalid(package, "missing registration entries"))
            })
            .buffer_unordered(4)
            .try_collect::<Vec<_>>()
            .await?;
        let mut versions = Vec::new();
        for items in pages {
            append(&mut versions, &id, items)?;
        }
        versions.sort_by(|a, b| compare(&a.version, &b.version));
        Ok(versions)
    }
}

impl NuGetAdapter {
    pub fn new(client: HttpClient) -> Self {
        Self { client }
    }

    /// 正規化した配布 URL を同じパッケージ・版の取得と照合に使う。
    pub(crate) fn package_url(name: &str, version: &str) -> Result<String, RegistryError> {
        let id = public_id(name)?;
        let v = normalized(version).ok_or_else(|| invalid(name, "invalid NuGet version"))?;
        Ok(format!(
            "https://api.nuget.org/v3-flatcontainer/{id}/{v}/{id}.{v}.nupkg"
        ))
    }

    pub(crate) async fn download_package(
        &self,
        name: &str,
        url: &str,
    ) -> Result<Vec<u8>, RegistryError> {
        let mut response = self
            .client
            .get_with_context(url, name, self.registry_name())
            .await?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| invalid(name, e))? {
            check_package_size(name, bytes.len(), chunk.len())?;
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    pub(crate) fn package_hashes(
        name: &str,
        bytes: Vec<u8>,
    ) -> Result<PackageHashes, RegistryError> {
        let digest = hex(&Sha256::digest(&bytes));
        let zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|err| invalid(name, err))?;
        Ok(PackageHashes {
            zip,
            members: BTreeMap::from([(".".to_owned(), (0, digest))]),
        })
    }
}

fn check_package_size(name: &str, received: usize, incoming: usize) -> Result<(), RegistryError> {
    if received.saturating_add(incoming) > MAX_BYTES {
        return Err(invalid(name, "package exceeds 64 MiB"));
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(result, "{byte:02x}").unwrap();
    }
    result
}

/// アーカイブの生データは、この版に対する全要求を処理し終えたら手放す。
pub(crate) struct PackageHashes {
    zip: zip::ZipArchive<Cursor<Vec<u8>>>,
    members: BTreeMap<String, (u64, String)>,
}

impl PackageHashes {
    /// 読み取ったメンバーのサイズとハッシュだけを共有する。展開量は宣言ごとに数え直す。
    pub(crate) fn checksums(
        &mut self,
        name: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, String>, RegistryError> {
        self.hash_entries(paths, MAX_BYTES as u64)
            .map_err(|err| invalid(name, err))
    }

    fn hash_entries(
        &mut self,
        paths: &[String],
        mut remaining: u64,
    ) -> anyhow::Result<BTreeMap<String, String>> {
        let mut hashes = BTreeMap::new();
        for path in paths {
            let (size, digest) = match self.members.entry(path.clone()) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let value = hash_member(&mut self.zip, path, remaining)?;
                    entry.insert(value)
                }
            };
            anyhow::ensure!(*size <= remaining, "invalid or oversized member {path}");
            remaining -= *size;
            hashes.insert(path.clone(), digest.clone());
        }
        Ok(hashes)
    }
}

fn hash_member(
    zip: &mut zip::ZipArchive<Cursor<Vec<u8>>>,
    path: &str,
    remaining: u64,
) -> anyhow::Result<(u64, String)> {
    let entry = zip.by_name(path)?;
    anyhow::ensure!(
        entry.is_file() && entry.name()? == path && entry.size() <= remaining,
        "invalid or oversized member {path}"
    );
    let size = entry.size();
    let mut reader = entry.take(remaining + 1);
    let mut hasher = Sha256::new();
    let mut buf = [0; 16384];
    let mut total = 0;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    anyhow::ensure!(total == size, "size mismatch for {path}");
    Ok((size, hex(&hasher.finalize())))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registration_checks_id_visibility_and_dates() {
        let page:Page=serde_json::from_str(r#"{"@id":"inline","items":[
          {"catalogEntry":{"id":"Foo","listed":true,"version":"1.2.3.4","published":"2020-01-02T00:00:00Z"}},
          {"catalogEntry":{"id":"foo","listed":false,"version":"2.0.0"}},
          {"catalogEntry":{"id":"FOO","listed":true,"version":"1.3.0-beta"}}
        ]}"#).unwrap();
        let mut versions = Vec::new();
        append(&mut versions, "foo", page.items.unwrap()).unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].version, "1.2.3.4");
        assert!(versions[0].released_at.is_some());
        assert!(versions[1].released_at.is_none());
        assert!(public_id("../foo").is_err());
    }

    #[test]
    fn minor_update_excludes_listed_versions_with_deprecations() {
        use crate::domain::{ChangeLevel, UpdateResult};
        use crate::manifest::{ManifestParser, NuGetParser};
        use crate::update::{UpdateFilter, UpdateJudge};

        let items = serde_json::from_str(
            r#"[
                {"catalogEntry":{"id":"Foo","listed":true,"version":"4.1.0","deprecation":null}},
                {"catalogEntry":{"id":"Foo","listed":true,"version":"4.1.1","deprecation":{"reasons":["CriticalBugs"]}}},
                {"catalogEntry":{"id":"Foo","listed":true,"version":"4.2.0","deprecation":{}}},
                {"catalogEntry":{"id":"Foo","listed":true,"version":"5.0.0"}}
            ]"#,
        )
        .unwrap();
        let mut versions = Vec::new();
        append(&mut versions, "foo", items).unwrap();
        let deps = NuGetParser::default()
            .parse(r#"<Project><ItemGroup><PackageReference Include="Foo" Version="4.0.0"/></ItemGroup></Project>"#)
            .unwrap();
        let judge = UpdateJudge::new(UpdateFilter::new().with_max_change(ChangeLevel::Minor));
        assert!(matches!(judge.judge(&deps[0], &versions),
            UpdateResult::Update { new_version, .. } if new_version == "4.1.0"));
    }

    #[test]
    fn all_legacy_versions_leave_no_candidates() {
        let items = serde_json::from_str(
            r#"[
                {"catalogEntry":{"id":"Foo","listed":true,"version":"1.0.0","deprecation":{"reasons":["Legacy"]}}},
                {"catalogEntry":{"id":"Foo","listed":true,"version":"1.1.0","deprecation":{"reasons":["Legacy"]}}}
            ]"#,
        )
        .unwrap();
        let mut versions = Vec::new();
        append(&mut versions, "foo", items).unwrap();
        assert!(versions.is_empty());
    }

    #[test]
    fn hashes_selected_files_and_rejects_missing_entries() {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("lib/a.dll", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"abc").unwrap();
        zip.start_file("lib/b.dll", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"def").unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        let digest = hex(&Sha256::digest(&bytes));
        let mut package = NuGetAdapter::package_hashes("Foo", bytes).unwrap();
        let hashes = package
            .checksums("Foo", &[".".into(), "lib/a.dll".into()])
            .unwrap();
        assert_eq!(hashes["."], digest);
        assert_eq!(
            hashes["lib/a.dll"],
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(package.checksums("Foo", &["missing".into()]).is_err());
        let both = ["lib/a.dll".into(), "lib/b.dll".into()];
        // 共有前後とも、合計が上限を超えた要求だけが失敗する。
        assert!(package.hash_entries(&both, 5).is_err());
        assert_eq!(package.members.len(), 2);
        assert!(package.hash_entries(&both[1..], 3).is_ok());
        assert_eq!(package.members.len(), 3);
        assert!(package.hash_entries(&both, 5).is_err());
        assert!(package.hash_entries(&both, 6).is_ok());
        let limit = 64 * 1024 * 1024;
        assert!(check_package_size("Foo", limit - 1, 1).is_ok());
        assert!(check_package_size("Foo", limit, 1).is_err());
        assert!(NuGetAdapter::package_hashes("Foo", b"invalid".to_vec()).is_err());
    }
}
