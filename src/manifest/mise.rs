//! mise マニフェストの形式振り分け
//!
//! mise は 2 つの形式を読む:
//! - TOML 形式 (`mise.toml` / `.mise.toml` / `.config/mise/config.toml` …)
//! - asdf 互換の空白区切り形式 (`.tool-versions`)
//!
//! `ManifestParser` には内容しか渡らないため、Gradle が build.gradle と
//! version catalog (`*.versions.toml`) を内容で見分けているのと同じ方式で
//! 形式を判別してから各実装へ委譲する。

use super::ManifestParser;
use super::mise_toml::MiseTomlParser;
use super::tool_versions::{ToolVersionsParser, looks_like_tool_versions, split_tool_line};
use crate::domain::{Dependency, Language};
use crate::error::ManifestError;
use std::collections::BTreeSet;
use std::path::Path;

/// 設定ファイルが属するプロジェクト。複数の末尾に一致する名前は最長のものを使う。
pub(crate) fn mise_project_directory(config: &Path) -> &Path {
    let depth = super::MISE_CONFIG_FILENAMES
        .iter()
        .map(Path::new)
        .filter(|name| config.ends_with(name))
        .map(|name| name.components().count())
        .max()
        .unwrap_or(1);
    config.ancestors().nth(depth).unwrap_or(config)
}

/// latest や配列など、更新対象外の指定も宣言の数に含める。
pub(super) fn count_mise_tool_declarations(
    content: &str,
    matches_tool: impl Fn(&str) -> bool,
) -> Result<usize, toml::de::Error> {
    if looks_like_tool_versions(content) {
        return Ok(content
            .lines()
            .filter_map(split_tool_line)
            .filter(|(tool, _)| matches_tool(tool))
            .count());
    }
    let document: toml::Table = toml::from_str(content)?;
    Ok(document
        .get("tools")
        .and_then(toml::Value::as_table)
        .map_or(0, |tools| {
            tools.keys().filter(|tool| matches_tool(tool)).count()
        }))
}

pub(super) fn has_tool_declarations(
    project: &Path,
    minimum: usize,
    matches_tool: impl Fn(&str) -> bool,
) -> Result<bool, String> {
    let environments = std::env::var("MISE_ENV").unwrap_or_default();
    let mut paths: BTreeSet<_> = super::native_age::mise_config_layers(project, &environments)
        .into_iter()
        .collect();
    paths.insert(project.join(super::TOOL_VERSIONS_FILENAME));
    let mut count = 0;
    for path in paths {
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "cannot read {}: {error}",
                    crate::user_path::display(&path)
                ));
            }
        };
        count += count_mise_tool_declarations(super::split_utf8_bom(&content).1, &matches_tool)
            .map_err(|error| {
                format!("cannot parse {}: {error}", crate::user_path::display(&path))
            })?;
        if count >= minimum {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_python_tool(tool: &str) -> bool {
    matches!(tool.split('[').next(), Some("python" | "core:python"))
}

/// このインタープリターを継承する対象プロジェクトすべての制約を重ねる。
pub(crate) fn read_mise_requires_python(
    manifest: &Path,
    dep: &Dependency,
    detected: &[super::ManifestInfo],
) -> Result<Option<pep440_rs::VersionSpecifiers>, String> {
    if dep.language != Language::Mise || !is_python_tool(&dep.name) {
        return Ok(None);
    }
    let project = mise_project_directory(manifest);
    let own = read_python_requirement(&project.join("pyproject.toml"))?;
    let mut members = detected
        .iter()
        .filter(|info| info.language == Language::Python)
        .filter_map(|info| info.path.parent())
        .peekable();
    if members.peek().is_none() {
        return Ok(own);
    }
    let project = project.canonicalize().map_err(|error| error.to_string())?;
    let mut requirements: Vec<_> = own.into_iter().collect();
    for member in members {
        let member = member.canonicalize().map_err(|error| error.to_string())?;
        if inherits_python(&member, &project)? {
            let path = member.join("pyproject.toml");
            requirements.extend(
                read_python_requirement(&path)
                    .map_err(|error| format!("{}: {error}", crate::user_path::display(&path)))?,
            );
        }
    }
    Ok((!requirements.is_empty()).then(|| requirements.into_iter().flatten().collect()))
}

fn inherits_python(member: &Path, project: &Path) -> Result<bool, String> {
    if member == project || !member.starts_with(project) {
        return Ok(false);
    }
    // .depup に記載のない中間ディレクトリでも Python の宣言を上書きできる。
    for scope in member.ancestors().take_while(|dir| *dir != project) {
        if has_tool_declarations(scope, 1, is_python_tool)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn read_python_requirement(path: &Path) -> Result<Option<pep440_rs::VersionSpecifiers>, String> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read pyproject.toml: {error}")),
    };
    let (_, body) = super::split_utf8_bom(&content);
    let document: toml::Table = toml::from_str(body)
        .map_err(|_| "cannot read project.requires-python from invalid pyproject.toml")?;
    let Some(value) = document
        .get("project")
        .and_then(|project| project.get("requires-python"))
    else {
        return Ok(None);
    };
    let specifiers = value
        .as_str()
        .ok_or("project.requires-python must be a string")?
        .trim();
    // PEP 508 の版指定のリストは末尾にカンマを置ける。
    let specifiers = specifiers
        .strip_suffix(',')
        .filter(|rest| !rest.is_empty())
        .unwrap_or(specifiers);
    specifiers
        .parse()
        .map(Some)
        .map_err(|error| format!("invalid project.requires-python: {error}"))
}

/// mise 設定ファイルのパーサ (TOML 形式 / `.tool-versions` 形式を振り分ける)
pub struct MiseParser;

impl MiseParser {
    /// 同じ backend 名でも配布元・API を差し替えるオプションがある場合は所有者を推定しない。
    pub(crate) fn custom_backends(content: &str) -> BTreeSet<String> {
        if looks_like_tool_versions(content) {
            return BTreeSet::new();
        }
        let Ok(doc) = toml::from_str::<toml::Table>(content) else {
            return BTreeSet::new();
        };
        doc.get("tools")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flatten()
            .filter_map(|(name, tool)| {
                let custom = tool.as_table().is_some_and(|opts| {
                    opts.keys().any(|key| {
                        !matches!(key.as_str(), "version" | "prefix" | "os" | "exe" | "bin")
                    })
                });
                custom.then(|| name.trim().to_owned())
            })
            .collect()
    }

    /// 内容に応じた実体パーサを返す
    fn delegate(content: &str) -> Box<dyn ManifestParser> {
        if looks_like_tool_versions(content) {
            Box::new(ToolVersionsParser)
        } else {
            Box::new(MiseTomlParser)
        }
    }
}

impl ManifestParser for MiseParser {
    fn parse(&self, content: &str) -> Result<Vec<Dependency>, ManifestError> {
        Self::delegate(content).parse(content)
    }

    fn language(&self) -> Language {
        Language::Mise
    }

    fn update_version(
        &self,
        content: &str,
        package: &str,
        new_version: &str,
    ) -> Result<String, ManifestError> {
        Self::delegate(content).update_version(content, package, new_version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_requirement_uses_only_the_mise_project() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path();
        let member = parent.join("member");
        std::fs::create_dir(&member).unwrap();
        std::fs::write(
            parent.join("pyproject.toml"),
            "[project]\nrequires-python = '<3'",
        )
        .unwrap();
        let config = member.join(".config/mise/config.toml");
        let deps = MiseParser
            .parse("[tools]\n'core:python' = '3.14.10'\n")
            .unwrap();
        let python = &deps[0];
        assert_eq!(
            read_mise_requires_python(&config, python, &[]).unwrap(),
            None
        );
        let pyproject = member.join("pyproject.toml");
        std::fs::write(
            &pyproject,
            "\u{feff}project.requires-python = '==3.14.*,!=3.14.11,'",
        )
        .unwrap();
        let requirement = read_mise_requires_python(&config, python, &[])
            .unwrap()
            .unwrap();
        assert!(requirement.contains(&"3.14.10".parse().unwrap()));
        assert!(!requirement.contains(&"3.14.11".parse().unwrap()));
        for invalid in ["'not a version specifier'", "314"] {
            std::fs::write(&pyproject, format!("project.requires-python = {invalid}")).unwrap();
            assert!(read_mise_requires_python(&config, python, &[]).is_err());
            let node = MiseParser.parse("[tools]\nnode = '24'\n").unwrap();
            assert_eq!(
                read_mise_requires_python(&config, &node[0], &[]).unwrap(),
                None
            );
        }
    }

    #[test]
    fn python_requirements_intersect_only_inheriting_selected_projects() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path();
        let config = project.join("mise.toml");
        let python = MiseParser
            .parse("[tools]\npython = '3.14.10'")
            .unwrap()
            .remove(0);
        let mut detected = Vec::new();
        for (dir, requirement) in [
            ("", ">=3.14"),
            ("member", "==3.14.*"),
            ("other/nested", "!=3.14.11"),
            ("overridden/nested", "invalid"),
            ("unselected", "invalid"),
        ] {
            let dir = project.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("pyproject.toml");
            std::fs::write(&path, format!("project.requires-python = '{requirement}'")).unwrap();
            if !dir.ends_with("unselected") {
                detected.push(crate::manifest::ManifestInfo::new(path, Language::Python));
            }
        }
        std::fs::write(project.join("member/.tool-versions"), "node 22").unwrap();
        let shadow = project.join("overridden/.tool-versions");
        std::fs::write(&shadow, "python system").unwrap();
        let spec = read_mise_requires_python(&config, &python, &detected)
            .unwrap()
            .unwrap();
        for (version, allowed) in [("3.14.12", true), ("3.14.11", false), ("3.15.0", false)] {
            assert_eq!(spec.contains(&version.parse().unwrap()), allowed);
        }
        std::fs::remove_file(shadow).unwrap();
        assert!(read_mise_requires_python(&config, &python, &detected).is_err());
        std::fs::write(
            project.join("overridden/.mise.toml"),
            "[tools]\n'core:python' = ['system']",
        )
        .unwrap();
        assert_eq!(
            read_mise_requires_python(&config, &python, &detected).unwrap(),
            Some(spec)
        );
    }

    #[test]
    fn owner_check_excludes_alternate_mise_backends() {
        let keys = MiseParser::custom_backends(
            "[tools]\n'github:o/r'={ version='1.0',api_url='https://example.invalid/' }\n'npm:abc'='1.2.3'",
        );
        assert!(keys.contains("github:o/r"));
        assert!(!keys.contains("npm:abc"));
    }

    #[test]
    fn test_dispatches_to_toml_parser() {
        let deps = MiseParser.parse("[tools]\nnode = \"26.7.0\"\n").unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "node");
    }

    #[test]
    fn test_dispatches_to_tool_versions_parser() {
        let deps = MiseParser.parse("node 26.7.0\nruby 3.4.2\n").unwrap();
        assert_eq!(deps.len(), 2);
    }

    #[test]
    fn test_update_dispatches_by_format() {
        let toml_updated = MiseParser
            .update_version("[tools]\nnode = \"26.7.0\"\n", "node", "26.8.1")
            .unwrap();
        assert_eq!(toml_updated, "[tools]\nnode = \"26.8.1\"\n");

        let plain_updated = MiseParser
            .update_version("node 26.7.0\n", "node", "26.8.1")
            .unwrap();
        assert_eq!(plain_updated, "node 26.8.1\n");
    }

    /// 壊れた TOML を `.tool-versions` と誤認して黙って読み飛ばさない
    #[test]
    fn test_broken_toml_is_reported_as_toml_error() {
        let result = MiseParser.parse("[tools]\nnode = \"26.7.0\n");
        assert!(result.is_err());
    }

    #[test]
    fn test_language() {
        assert_eq!(MiseParser.language(), Language::Mise);
    }
}
