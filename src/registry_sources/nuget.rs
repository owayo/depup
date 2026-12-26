//! MSBuild が暗黙に読む設定と NuGet.Config を、公開レジストリへの照会前に検査する。

use super::Verdict;
use roxmltree::Document;
use std::path::Path;

fn public(value: &str) -> bool {
    value
        .trim()
        .trim_end_matches('/')
        .eq_ignore_ascii_case("https://api.nuget.org/v3/index.json")
}

fn config(doc: &Document<'_>) -> Verdict {
    let unknown = || Verdict::Unverified("NuGet.Config".into());
    let private = || Verdict::NonPublic("NuGet.Config".into());
    let root = doc.root_element();
    if !root.has_tag_name("configuration") {
        return unknown();
    }
    let mut keys = std::collections::BTreeMap::new();
    let mut cleared = false;
    for node in root
        .children()
        .filter(|n| n.has_tag_name("packageSources"))
        .flat_map(|n| n.children())
        .filter(|n| n.is_element())
    {
        match node.tag_name().name() {
            "clear" => {
                cleared = true;
                keys.clear();
            }
            "add" => {
                let (Some(key), Some(value)) = (node.attribute("key"), node.attribute("value"))
                else {
                    return unknown();
                };
                keys.insert(key.to_ascii_lowercase(), public(value));
            }
            "remove" => {
                let Some(key) = node.attribute("key") else {
                    return unknown();
                };
                keys.remove(&key.to_ascii_lowercase());
            }
            _ => return unknown(),
        }
    }
    if keys.values().any(|v| !v) {
        return private();
    }
    if !cleared || keys.is_empty() {
        return unknown();
    }
    for mapping in root
        .children()
        .filter(|n| n.has_tag_name("packageSourceMapping"))
    {
        for item in mapping.children().filter(|n| n.is_element()) {
            if item.has_tag_name("clear") {
                continue;
            }
            let Some(key) = item.attribute("key") else {
                return unknown();
            };
            if !item.has_tag_name("packageSource") || !keys.contains_key(&key.to_ascii_lowercase())
            {
                return private();
            }
        }
    }
    Verdict::Public
}

fn project(doc: &Document<'_>, file: &str) -> Verdict {
    for node in doc.descendants().filter(|n| n.is_element()) {
        match node.tag_name().name() {
            "RestoreConfigFile" => return Verdict::Unverified(file.into()),
            "RestoreSources" | "RestoreAdditionalProjectSources" => {
                if node.children().any(|n| n.is_element()) {
                    return Verdict::Unverified(file.into());
                }
                if node
                    .text()
                    .unwrap_or_default()
                    .split(';')
                    .filter(|s| !s.trim().is_empty())
                    .any(|s| !public(s))
                {
                    return Verdict::NonPublic(format!("{file}: {}", node.tag_name().name()));
                }
            }
            _ => {}
        }
    }
    Verdict::Public
}

fn inspect(path: &Path, nuget_config: bool) -> Verdict {
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    let unknown = || Verdict::Unverified(file.to_string());
    let Ok(text) = std::fs::read_to_string(path) else {
        return unknown();
    };
    let Ok(doc) = Document::parse(&text) else {
        return unknown();
    };
    if nuget_config {
        config(&doc)
    } else {
        project(&doc, &file)
    }
}

pub(super) fn sources(path: &Path, root: &Path) -> Verdict {
    let own = inspect(path, false);
    if own != Verdict::Public {
        return own;
    }
    let Some(parent) = path.parent() else {
        return Verdict::Unverified("NuGet project".into());
    };
    let dir = parent.canonicalize().unwrap_or_else(|_| parent.to_owned());
    let root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    let boundary = dir
        .ancestors()
        .find(|p| p.join(".git").exists())
        .unwrap_or(&root);
    let mut config_seen = false;
    for scope in dir.ancestors().take_while(|p| p.starts_with(boundary)) {
        let Ok(entries) = std::fs::read_dir(scope) else {
            return Verdict::Unverified("NuGet settings".into());
        };
        let mut local_config = None;
        for entry in entries {
            let Ok(entry) = entry else {
                return Verdict::Unverified("NuGet settings".into());
            };
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            match name.as_str() {
                "directory.build.props"
                | "directory.build.targets"
                | "directory.packages.props" => {
                    let verdict = inspect(&entry.path(), false);
                    if verdict != Verdict::Public {
                        return verdict;
                    }
                }
                "nuget.config" if !config_seen && local_config.replace(entry.path()).is_some() => {
                    return Verdict::Unverified("duplicate NuGet.Config".into());
                }
                _ => {}
            }
        }
        if let Some(file) = local_config {
            let verdict = inspect(&file, true);
            if verdict != Verdict::Public {
                return verdict;
            }
            // 公開フィードだけと確認できた設定には clear があるので、上位のフィードは継承しない。
            config_seen = true;
        }
    }
    Verdict::Public
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn implicit_props_and_source_mappings_are_checked() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join(".git")).unwrap();
        fs::create_dir(root.join("app")).unwrap();
        let app = root.join("app");
        let project = app.join("demo.csproj");
        fs::write(&project, "<Project/>").unwrap();
        let cfg = root.join("NuGet.Config");
        let clear = r#"<configuration><packageSources><clear/><add key="public" value="https://api.nuget.org/v3/index.json"/></packageSources></configuration>"#;
        fs::write(&cfg, clear).unwrap();
        assert_eq!(sources(&project, &app), Verdict::Public);
        for file in [
            "Directory.Build.props",
            "Directory.Build.targets",
            "Directory.Packages.props",
        ] {
            fs::write(root.join(file),"<Project><PropertyGroup><RestoreSources>https://example.com/private</RestoreSources></PropertyGroup></Project>").unwrap();
            assert!(matches!(sources(&project, &app), Verdict::NonPublic(_)));
            fs::remove_file(root.join(file)).unwrap();
        }
        fs::write(&cfg,clear.replace("</configuration>",r#"<packageSourceMapping><packageSource key="private"/></packageSourceMapping></configuration>"#)).unwrap();
        assert!(matches!(sources(&project, &app), Verdict::NonPublic(_)));
        fs::write(&cfg, "<configuration>").unwrap();
        assert!(matches!(sources(&project, &app), Verdict::Unverified(_)));
    }
}
