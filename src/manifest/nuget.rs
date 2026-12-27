use super::ManifestParser;
use crate::{
    domain::{Dependency, Language, ManifestUpdateResult, UpdateResult, VersionSpecKind},
    error::{ManifestError, RegistryError},
    parser::{NuGetVersionParser, VersionParser},
    registry::{HttpClient, NuGetAdapter, is_valid_registry_id_segment},
};
use roxmltree::{Document, Node};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    path::PathBuf,
};

/// 取得元を確認できない場合も宣言を列挙し、依存ごとに理由を表示する。
pub(super) fn detect(dir: &std::path::Path, _warnings: &mut Vec<String>) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut projects: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|path| {
            (path.file_name().is_some_and(|n| {
                n.eq_ignore_ascii_case("packages.config")
                    || n.eq_ignore_ascii_case("Directory.Packages.props")
            }) || path.extension().is_some_and(|ext| {
                ["csproj", "fsproj", "vbproj", "vcxproj"]
                    .iter()
                    .any(|x| ext.eq_ignore_ascii_case(x))
            })) && path.is_file()
                && !path.is_symlink()
        })
        .collect();
    if projects.is_empty() {
        return projects;
    }
    projects.sort();
    projects
}

type Hashes = BTreeMap<String, String>;
#[derive(Default, Clone)]
pub struct NuGetParser {
    // 更新を選んだ後、書き込みの前に取得する。失敗しても版だけを更新しない。
    prepared: BTreeMap<(String, String), Result<Hashes, String>>,
}

struct Declaration {
    dep: Dependency,
    version: Range<usize>,
    hashes: BTreeMap<String, Range<usize>>,
    legacy: bool,
}

// XML を再出力しない。コメントや属性の順序、引用符、改行を含む元の書式を保つ。
fn field(node: Node<'_, '_>, name: &str) -> Result<Option<Range<usize>>, ManifestError> {
    let mut result = node.attribute_node(name).map(|value| value.range_value());
    for child in node
        .children()
        .filter(|c| c.is_element() && c.tag_name().name() == name)
    {
        if result.is_some()
            || child.attributes().len() != 0
            || child.children().count() != 1
            || !child.first_child().is_some_and(|c| c.is_text())
        {
            return Err(ManifestError::NuGet(format!(
                "ambiguous or non-literal {name}"
            )));
        }
        result = child.first_child().map(|c| c.range());
    }
    Ok(result)
}

fn checksum_ranges(
    xml: &str,
    range: Range<usize>,
) -> Result<BTreeMap<String, Range<usize>>, ManifestError> {
    let invalid = || {
        ManifestError::NuGet("expected a unique SHA-256 and package path per DepupSha256 line, including '.' for the archive".into())
    };
    let mut ranges = BTreeMap::new();
    let mut offset = range.start;
    for line in xml[range].split_inclusive('\n') {
        let s = line.trim_start();
        let start = offset + line.len() - s.len();
        offset += line.len();
        if s.is_empty() {
            continue;
        }
        let (hash, path) = s.split_once(char::is_whitespace).ok_or_else(invalid)?;
        let path = path.trim();
        if hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || path.is_empty()
            || (path != "."
                && (path.contains(['\\', '&', ':'])
                    || path.split('/').any(|p| matches!(p, "" | "." | ".."))))
            || ranges.insert(path.to_owned(), start..start + 64).is_some()
        {
            return Err(invalid());
        }
    }
    if !ranges.contains_key(".") {
        return Err(invalid());
    }
    Ok(ranges)
}

fn declarations(xml: &str) -> Result<Vec<Declaration>, ManifestError> {
    let doc = Document::parse(xml).map_err(|e| ManifestError::NuGet(e.to_string()))?;
    let root = doc.root_element();
    let mut result = Vec::new();
    let mut ids = BTreeSet::new();
    let mut excluded = BTreeSet::new();
    for node in root.descendants().filter(Node::is_element) {
        let tag = node.tag_name().name();
        let legacy = match (root.tag_name().name(), tag) {
            ("packages", "package") if node.parent() == Some(root) => true,
            ("Project", "PackageReference" | "PackageVersion")
                if node.parent_element().is_some_and(|p| {
                    p.tag_name().name() == "ItemGroup" && p.parent() == Some(root)
                }) =>
            {
                false
            }
            _ => continue,
        };
        // Update は別の ItemGroup の Include にも効く。宣言順や大文字小文字に
        // かかわらず、同じ ID の版をこのファイルでは書き換えない。
        if !legacy && let Some(updates) = node.attribute("Update") {
            excluded.extend(updates.split(';').map(|id| id.trim().to_ascii_lowercase()));
            continue;
        }
        let Some(id) = node.attribute(if legacy { "id" } else { "Include" }) else {
            continue;
        };
        if !is_valid_registry_id_segment(id) {
            continue;
        }
        if !ids.insert(id.to_ascii_lowercase()) {
            excluded.insert(id.to_ascii_lowercase());
        }
        if node.ancestors().any(|n| n.has_attribute("Condition"))
            || node.has_attribute("allowedVersions")
            || !matches!(field(node, "VersionOverride"), Ok(None))
        {
            continue;
        }
        let Ok(Some(raw)) = field(node, if legacy { "version" } else { "Version" }) else {
            continue;
        };
        let value = xml[raw.clone()].trim();
        let Some(mut spec) = NuGetVersionParser.parse(value) else {
            continue;
        };
        if legacy {
            spec.kind = VersionSpecKind::Exact;
        }
        let start = raw.start + xml[raw.clone()].len() - xml[raw].trim_start().len();
        let hashes = field(node, "DepupSha256")?
            .map(|range| checksum_ranges(xml, range))
            .transpose()?
            .unwrap_or_default();
        result.push(Declaration {
            dep: Dependency::production(id, spec, Language::NuGet),
            version: start..start + value.len(),
            legacy,
            hashes,
        });
    }
    result.retain(|d| !excluded.contains(&d.dep.name.to_ascii_lowercase()));
    Ok(result)
}

struct ChecksumRequest<'a> {
    manifest: &'a PathBuf,
    name: &'a str,
    version: &'a str,
    paths: Vec<String>,
}

impl NuGetParser {
    pub(crate) async fn prepare(
        client: &HttpClient,
        manifests: &[ManifestUpdateResult],
        skip: &BTreeSet<PathBuf>,
    ) -> BTreeMap<PathBuf, Self> {
        let adapter = NuGetAdapter::new(client.clone());
        Self::prepare_with(manifests, skip, async |name, url| {
            adapter.download_package(name, url).await
        })
        .await
    }

    async fn prepare_with(
        manifests: &[ManifestUpdateResult],
        skip: &BTreeSet<PathBuf>,
        mut download: impl AsyncFnMut(&str, &str) -> Result<Vec<u8>, RegistryError>,
    ) -> BTreeMap<PathBuf, Self> {
        let mut parsers = BTreeMap::new();
        let mut requests: BTreeMap<String, Vec<ChecksumRequest<'_>>> = BTreeMap::new();
        for m in manifests.iter().filter(|m| {
            m.language == Language::NuGet && m.has_judged_updates() && !skip.contains(&m.path)
        }) {
            let Ok(xml) = std::fs::read_to_string(&m.path) else {
                continue;
            };
            if !xml.contains("DepupSha256") {
                continue;
            }
            // 読めない場合も writer が再検査し、ハッシュなしでは書き込まない。
            let Ok(items) = declarations(super::split_utf8_bom(&xml).1) else {
                continue;
            };
            let mut parser = Self::default();
            for change in m.judged_updates() {
                let UpdateResult::Update {
                    dependency,
                    new_version,
                    ..
                } = change
                else {
                    continue;
                };
                let Some(item) = items
                    .iter()
                    .find(|d| d.dep.name == dependency.name && !d.hashes.is_empty())
                else {
                    continue;
                };
                match NuGetAdapter::package_url(&dependency.name, new_version) {
                    Ok(url) => requests.entry(url).or_default().push(ChecksumRequest {
                        manifest: &m.path,
                        name: &dependency.name,
                        version: new_version,
                        paths: item.hashes.keys().cloned().collect(),
                    }),
                    Err(error) => {
                        parser.prepared.insert(
                            (dependency.name.clone(), new_version.clone()),
                            Err(error.to_string()),
                        );
                    }
                }
            }
            parsers.insert(m.path.clone(), parser);
        }

        // 配布 URL ごとに 1 個ずつ処理し、複数の nupkg を同時にメモリに載せない。
        // 書き込み時の再照合には各宣言の元の表記と要求したファイルだけを残す。
        for (url, group) in requests {
            let id = group[0].name;
            let mut package = download(id, &url)
                .await
                .and_then(|bytes| NuGetAdapter::package_hashes(id, bytes));
            for request in group {
                let values = match &mut package {
                    Ok(package) => package
                        .checksums(request.name, &request.paths)
                        .map_err(|err| err.to_string()),
                    Err(error) => Err(error.to_string()),
                };
                parsers.get_mut(request.manifest).unwrap().prepared.insert(
                    (request.name.to_owned(), request.version.to_owned()),
                    values,
                );
            }
        }
        parsers
    }
}

impl ManifestParser for NuGetParser {
    fn language(&self) -> Language {
        Language::NuGet
    }
    fn parse(&self, xml: &str) -> Result<Vec<Dependency>, ManifestError> {
        Ok(declarations(xml)?
            .into_iter()
            .map(|item| item.dep)
            .collect())
    }
    fn update_version(
        &self,
        xml: &str,
        package: &str,
        new_version: &str,
    ) -> Result<String, ManifestError> {
        let Some(item) = declarations(xml)?
            .into_iter()
            .find(|d| d.dep.name.eq_ignore_ascii_case(package))
        else {
            return Ok(xml.to_owned());
        };
        if item.legacy {
            return Ok(xml.to_owned());
        }
        if crate::parser::nuget::normalized(new_version).is_none() {
            return Err(ManifestError::NuGet(
                "expected a literal target version".into(),
            ));
        }
        let mut result = xml.to_owned();
        let key = (item.dep.name.clone(), new_version.to_owned());
        if !item.hashes.is_empty() || self.prepared.contains_key(&key) {
            let invalid = || {
                ManifestError::NuGet(format!("no matching checksums for {package} {new_version}"))
            };
            let hashes = self
                .prepared
                .get(&key)
                .ok_or_else(invalid)?
                .as_ref()
                .map_err(|e| ManifestError::NuGet(e.clone()))?;
            if item.hashes.len() != hashes.len() {
                return Err(invalid());
            }
            // 各ハッシュは64桁なので版の位置は変わらない。
            for (path, range) in item.hashes {
                result.replace_range(range, hashes.get(&path).ok_or_else(invalid)?);
            }
        }
        let value = if xml[item.version.clone()].starts_with('[') {
            format!("[{new_version}]")
        } else {
            new_version.to_owned()
        };
        result.replace_range(item.version, &value);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn updates_only_literal_versions_and_preserves_xml() {
        let xml = r#"<Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003"><ItemGroup>
  <!-- <PackageReference Include="A" Version="1.2.3" /> -->
  <PackageReference Version = '1.2.3' Include="A" />
  <PackageVersion Include="B"><Version> [1.2.3] </Version></PackageVersion>
  <PackageReference Include="C" Version="$(DotNetVersion)" />
  <PackageVersion Include="D" Version="[1,2)" />
  <PackageReference Include="E" />
  <PackageReference Include="F" Version="1.0.*" />
  <PackageReference Include="G" Version="1.0.0" Condition="false" />
  <PackageReference Include="H" Version="2.0.0" />
  <PackageReference Include="h" Version="1.0.0" />
</ItemGroup></Project>"#;
        let parser = NuGetParser::default();
        assert_eq!(parser.parse(xml).unwrap().len(), 2);
        assert_eq!(
            parser.update_version(xml, "a", "1.3.0").unwrap(),
            xml.replace("'1.2.3'", "'1.3.0'")
        );
        assert_eq!(
            parser.update_version(xml, "B", "1.3.0").unwrap(),
            xml.replace("[1.2.3]", "[1.3.0]")
        );
        assert!(parser.parse("<Project>").is_err());
    }
    #[test]
    fn respects_legacy_pins() {
        let xml =
            r#"<packages><package id="Foo" version="1.2.0" targetFramework="net48"/></packages>"#;
        let parser = NuGetParser::default();
        assert!(parser.parse(xml).unwrap()[0].version_spec.kind.is_pinned());
        assert_eq!(parser.update_version(xml, "Foo", "1.2.3").unwrap(), xml);
    }
    #[test]
    fn ambiguous_versions_skip_only_the_affected_ids() {
        let xml = r#"<Project><ItemGroup>
  <PackageReference Include="A">
    <Version Condition="'$(TargetFramework)' == 'net472'">1.0.0</Version>
    <Version Condition="'$(TargetFramework)' == 'net8.0'">2.0.0</Version>
  </PackageReference>
  <PackageReference Include="B"><Version /></PackageReference>
  <PackageReference Include="C"><Version></Version></PackageReference>
  <PackageReference Include="D"><Version>1.0.0<!-- note --></Version></PackageReference>
  <PackageVersion Include="E" Version="1.0.0"><Version>2.0.0</Version></PackageVersion>
  <PackageReference Include="F" Version="1.0.0"><VersionOverride Condition="true">2.0.0</VersionOverride></PackageReference>
  <PackageReference Include="b" Version="1.0.0" />
  <PackageReference Include="Other" Version="3.0.0" />
</ItemGroup></Project>"#;
        let parser = NuGetParser::default();
        let deps = parser.parse(xml).unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "Other");
        for id in ["A", "B", "C", "D", "E", "F"] {
            assert_eq!(parser.update_version(xml, id, "4.0.0").unwrap(), xml);
        }
        assert_eq!(
            parser.update_version(xml, "Other", "4.0.0").unwrap(),
            xml.replace("3.0.0", "4.0.0")
        );
    }

    #[test]
    fn update_metadata_protects_matching_includes_across_item_groups() {
        let xml = r#"<Project><ItemGroup>
  <PackageReference Include="FSharp.Core" Version="6.0.0" />
  <PackageVersion Update="A; B" Version="1.0.0" />
</ItemGroup><ItemGroup>
  <PackageReference Update="fsharp.core" Version="8.0.100" />
  <PackageVersion Include="A" Version="1.0.0" />
  <PackageVersion Include="B" Version="1.0.0" />
  <PackageReference Include="Other" Version="3.0.0" />
</ItemGroup></Project>"#;
        let parser = NuGetParser::default();
        let deps = parser.parse(xml).unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "Other");
        for id in ["FSharp.Core", "A", "B"] {
            assert_eq!(parser.update_version(xml, id, "9.0.0").unwrap(), xml);
        }
    }

    #[test]
    fn checksum_update_is_all_or_nothing() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let xml = format!(
            r#"<Project><ItemGroup><PackageVersion Include="Foo" Version="1.2.0">
<DepupSha256>
  {a}  .
  {b}  bin/data.dll
</DepupSha256>
</PackageVersion></ItemGroup></Project>"#
        )
        .replace('\n', "\r\n");
        let mut parser = NuGetParser::default();
        assert!(parser.update_version(&xml, "Foo", "1.3.0").is_err());
        assert!(parser.parse(&xml.replace(&a, "bad")).is_err());
        let key = ("Foo".into(), "1.3.0".into());
        let mut hashes = BTreeMap::from([(".".into(), b.clone())]);
        parser.prepared.insert(key.clone(), Ok(hashes.clone()));
        assert!(parser.update_version(&xml, "Foo", "1.3.0").is_err());
        hashes.insert("bin/data.dll".into(), "c".repeat(64));
        parser.prepared.insert(key, Ok(hashes));
        assert_eq!(
            parser.update_version(&xml, "Foo", "1.3.0").unwrap(),
            xml.replace(&b, &"c".repeat(64))
                .replace(&a, &b)
                .replace("1.2.0", "1.3.0")
        );
    }

    fn checksum_project(
        path: PathBuf,
        id: &str,
        version: &str,
        member: &str,
    ) -> ManifestUpdateResult {
        let empty = "0".repeat(64);
        let xml = format!(
            r#"<Project><ItemGroup><PackageReference Include="{id}" Version="1.0.0">
<DepupSha256>
{empty} .
{empty} {member}
</DepupSha256>
</PackageReference></ItemGroup></Project>"#
        );
        std::fs::write(&path, &xml).unwrap();
        let mut result = ManifestUpdateResult::new(path, Language::NuGet);
        let dependency = NuGetParser::default().parse(&xml).unwrap().remove(0);
        result.add_result(UpdateResult::update(dependency, version));
        result
    }

    #[tokio::test]
    async fn share_one_archive_across_projects_but_recheck_each_declaration() {
        use crate::manifest::ManifestWriter;
        use sha2::{Digest, Sha256};
        use std::io::{Cursor, Write};

        let root = tempfile::tempdir().unwrap();
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let stored = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for member in ["lib/a", "lib/b"] {
            zip.start_file(member, stored).unwrap();
            zip.write_all(member.as_bytes()).unwrap();
        }
        zip.start_file("data", stored).unwrap();
        zip.write_all(&vec![0; 8 * 1024 * 1024]).unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        let expected_digest = |content: &[u8]| {
            use std::fmt::Write as _;
            let mut digest = String::new();
            for byte in Sha256::digest(content) {
                write!(digest, "{byte:02x}").unwrap();
            }
            digest
        };
        let archive_digest = expected_digest(&bytes);
        let mut manifests = Vec::new();
        for n in 0..20 {
            let (name, version) = if n % 2 == 0 {
                ("Foo", "2.0")
            } else {
                ("FOO", "2.0.0.0")
            };
            let member = if n % 3 == 0 { "lib/b" } else { "lib/a" };
            manifests.push(checksum_project(
                root.path().join(format!("{n}.csproj")),
                name,
                version,
                member,
            ));
        }
        let mut downloads = 0;
        let parsers = NuGetParser::prepare_with(&manifests, &BTreeSet::new(), async |_, url| {
            assert!(url.ends_with("/foo/2.0.0/foo.2.0.0.nupkg"));
            downloads += 1;
            Ok(bytes.clone())
        })
        .await;
        assert_eq!(downloads, 1);
        eprintln!(
            "{} projects, {downloads} download, {} bytes",
            manifests.len(),
            bytes.len()
        );
        for (n, manifest) in manifests.iter().enumerate() {
            let parser = &parsers[&manifest.path];
            let before = std::fs::read_to_string(&manifest.path).unwrap();
            let preview = ManifestWriter::new(true)
                .apply_updates(manifest, parser)
                .unwrap();
            assert!(preview.failed_updates.is_empty());
            assert_eq!(std::fs::read_to_string(&manifest.path).unwrap(), before);
            let member = if n % 3 == 0 { "lib/b" } else { "lib/a" };
            if n == 0 {
                // 別の要求で既にハッシュが分かっていても、準備後に変更された宣言には使わない。
                let changed = before.replace(member, "lib/a");
                std::fs::write(&manifest.path, &changed).unwrap();
                let failed = ManifestWriter::new(false)
                    .apply_updates(manifest, parser)
                    .unwrap();
                assert_eq!(failed.failed_updates.len(), 1);
                assert_eq!(std::fs::read_to_string(&manifest.path).unwrap(), changed);
                continue;
            }
            let write = ManifestWriter::new(false)
                .apply_updates(manifest, parser)
                .unwrap();
            assert_eq!(write.updates_applied, 1);
            let xml = std::fs::read_to_string(&manifest.path).unwrap();
            assert!(xml.contains(&format!("{archive_digest} .")));
            assert!(xml.contains(&format!("{} {member}", expected_digest(member.as_bytes()))));
        }
    }

    #[tokio::test]
    async fn missing_member_and_broken_archive_only_fail_their_own_requests() {
        use std::io::{Cursor, Write};
        let root = tempfile::tempdir().unwrap();
        let manifests = ["missing", "present", "broken", "skipped"].map(|member| {
            let version = match member {
                "broken" => "3.0",
                "skipped" => "4.0",
                _ => "2.0",
            };
            checksum_project(
                root.path().join(format!("{member}.csproj")),
                "Foo",
                version,
                member,
            )
        });
        let mut requests = Vec::new();
        let skip = BTreeSet::from([manifests[3].path.clone()]);
        let parsers = NuGetParser::prepare_with(&manifests, &skip, async |_, url| {
            requests.push(url.to_owned());
            if url.ends_with("foo.3.0.0.nupkg") {
                return Ok(b"invalid".to_vec());
            }
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            zip.start_file("present", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"content").unwrap();
            Ok(zip.finish().unwrap().into_inner())
        })
        .await;
        assert_eq!(requests.len(), 2);
        assert!(!parsers.contains_key(&manifests[3].path));
        for (i, manifest) in manifests[..3].iter().enumerate() {
            let parser = &parsers[&manifest.path];
            let xml = std::fs::read_to_string(&manifest.path).unwrap();
            let version = if i == 2 { "3.0" } else { "2.0" };
            assert_eq!(parser.update_version(&xml, "Foo", version).is_ok(), i == 1);
        }
    }
}
