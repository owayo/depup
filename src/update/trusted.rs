//! age の例外をレジストリ・パッケージ・任意の完全一致版で特定する。
use super::{AgeExemption, VersionInfo};
use crate::domain::Language;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    Npm,
    Pypi,
    #[serde(alias = "crates.io")]
    CratesIo,
    Go,
    Rubygems,
    Packagist,
    MavenCentral,
    GoogleMaven,
    GradlePlugins,
    Gradle,
    Swift,
    Mise,
    GithubActions,
    Github,
    Git,
}

impl Source {
    pub(crate) fn for_version(
        language: Language,
        package: &str,
        info: &VersionInfo,
    ) -> Option<Self> {
        Some(match language {
            Language::Node => Self::Npm,
            Language::Python => Self::Pypi,
            Language::Rust => Self::CratesIo,
            Language::Go => Self::Go,
            Language::Ruby => Self::Rubygems,
            Language::Php => Self::Packagist,
            Language::Java if package == crate::manifest::GRADLE_WRAPPER_PACKAGE => Self::Gradle,
            Language::Java => info.maven_source?,
            Language::Swift => Self::Swift,
            Language::NuGet => return None,
            Language::Mise => Self::Mise,
        })
    }

    pub(crate) fn canonical(self, name: &str) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Pypi => crate::manifest::normalize_python_package_name(name).into(),
            Self::Swift | Self::Github | Self::GithubActions | Self::Packagist => {
                name.to_ascii_lowercase().into()
            }
            _ => name.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedPackage {
    pub source: Source,
    pub package: String,
    pub version: Option<String>,
}

/// 利用者設定とプロジェクトの絞り込みで同じパッケージ記法を使う。
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum PackageSpec {
    Name(String),
    Version { name: String, version: String },
}

impl PackageSpec {
    pub(crate) fn resolve(self, source: Source) -> TrustedPackage {
        let (package, version) = match self {
            Self::Name(name) => (name, None),
            Self::Version { name, version } => (name, Some(version)),
        };
        TrustedPackage {
            source,
            package,
            version,
        }
    }
}

impl TrustedPackage {
    pub(crate) fn validate(&mut self) -> bool {
        let name = self.package.as_str();
        let valid = |s: &str| {
            !s.is_empty()
                && !s
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '*' | '?'))
        };
        if !valid(name) || self.version.as_deref().is_some_and(|v| !valid(v)) {
            return false;
        }
        match self.source {
            Source::Npm => {
                let segment = |s: &str| {
                    !matches!(s, "" | "." | "..")
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b))
                };
                let valid_name = match name.strip_prefix('@') {
                    Some(scoped) => scoped
                        .split_once('/')
                        .is_some_and(|(scope, package)| segment(scope) && segment(package)),
                    None => segment(name),
                };
                if !valid_name
                    || self
                        .version
                        .as_deref()
                        .is_some_and(|v| semver::Version::parse(v).is_err() || v.contains('+'))
                {
                    return false;
                }
            }
            Source::Pypi
                if !crate::registry::is_valid_pypi_package_name(name)
                    || self
                        .version
                        .as_deref()
                        .is_some_and(|v| v.parse::<pep440_rs::Version>().is_err()) =>
            {
                return false;
            }
            Source::Mise if !crate::registry::is_valid_tool_name(name) => return false,
            Source::Git if !crate::registry::valid_trusted_git_url(name) => return false,
            Source::Github | Source::Swift | Source::GithubActions
                if !name.split_once('/').is_some_and(|(owner, repo)| {
                    super::age_policy::valid_github_login(owner)
                        && crate::registry::is_valid_registry_id_segment(repo)
                }) =>
            {
                return false;
            }
            _ => {}
        }
        self.package = self.source.canonical(name).into_owned();
        true
    }

    pub(crate) fn matches(&self, source: Source, name: &str, version: &str) -> bool {
        self.source == source
            && self.package == source.canonical(name)
            && self.version.as_deref().is_none_or(|v| v == version)
    }

    pub(crate) fn evidence(&self) -> AgeExemption {
        let source = serde_json::to_value(self.source).expect("source is a string");
        AgeExemption {
            identity: format!("{}:{}", source.as_str().unwrap(), self.package),
            evidence: if self.version.is_some() {
                "explicit_version"
            } else {
                "explicit_package"
            }
            .into(),
        }
    }

    pub(crate) fn intersection(left: &[Self], right: &[Self]) -> Vec<Self> {
        let mut result = Vec::new();
        for a in left {
            for b in right {
                if a.source != b.source || a.package != b.package {
                    continue;
                }
                let narrower = match (&a.version, &b.version) {
                    (Some(x), Some(y)) if x != y => continue,
                    (None, _) => b,
                    _ => a,
                };
                if !result.contains(narrower) {
                    result.push(narrower.clone());
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::global_config::GlobalConfig;

    #[test]
    fn exact_rules_distinguish_sources_backends_names_and_versions() {
        let cases = [
            (Language::Node, "npm", "@team/pkg"),
            (Language::Rust, "crates-io", "pkg"),
            (Language::Go, "go", "example.org/pkg"),
            (Language::Ruby, "rubygems", "pkg"),
            (Language::Php, "packagist", "org/pkg"),
            (Language::Swift, "swift", "org/pkg"),
            (Language::Mise, "mise", "npm:@team/pkg"),
            (
                Language::Java,
                "gradle",
                crate::manifest::GRADLE_WRAPPER_PACKAGE,
            ),
            (Language::Java, "google-maven", "androidx.core:core"),
            (Language::Java, "gradle-plugins", "org.plugin:plugin"),
            (Language::Java, "maven-central", "org.lib:lib"),
        ];
        for (language, source, package) in cases {
            let config: GlobalConfig = toml::from_str(&format!(
                "[age_exempt.{source}]\npackages=[{{name='{package}',version='1.0.1'}}]"
            ))
            .unwrap();
            let rules = config.age_exempt;
            let info = |v: &str| {
                let mut info = VersionInfo::now(v);
                if language == Language::Java && source != "gradle" {
                    info.maven_source = Some(rules.packages[0].source);
                }
                info
            };
            let selected = info("1.0.1");
            let reason = rules.exemption(language, package, &selected).unwrap();
            assert_eq!(reason.identity, format!("{source}:{package}"));
            assert_eq!(reason.evidence, "explicit_version");
            assert!(rules.exemption(language, package, &info("1.0.2")).is_none());
            assert!(
                rules
                    .exemption(language, &format!("{package}-extra"), &selected)
                    .is_none()
            );
            if selected.maven_source.is_some() {
                assert!(
                    rules
                        .exemption(language, package, &VersionInfo::now("1.0.1"))
                        .is_none()
                );
            }
            if language == Language::Mise {
                assert!(rules.exemption(language, "@team/pkg", &selected).is_none());
                assert!(
                    rules
                        .exemption(Language::Node, "@team/pkg", &selected)
                        .is_none()
                );
            }
        }
    }

    #[test]
    fn no_wildcards_or_native_selector_injection() {
        for (source, name, version) in [
            ("npm", "@owner/*", "1.0.0"),
            ("npm", "name,other", "1.0.0"),
            ("npm", "x", "^1.0.0"),
            ("mise", "github:*", "1"),
            ("pypi", "../pkg", "1.0"),
            ("github-actions", "owner", "v4"),
        ] {
            let config: GlobalConfig = toml::from_str(&format!(
                "[age_exempt.{source}]\npackages=[{{name='{name}',version='{version}'}}]"
            ))
            .unwrap();
            assert!(config.age_exempt.is_empty());
        }
    }
}
