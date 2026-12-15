//! 現在の所有者は実行内で共有する。許可の判定はプロジェクトや版ごとに行う。
use super::{AgeExemption, AgeExemptions, Source, TrustedPackage};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;

type Entry = Arc<OnceCell<Option<Vec<String>>>>;
type Entries = BTreeMap<(Source, String), Entry>;

#[derive(Clone, Debug, Default)]
pub(crate) struct OwnerCache(Arc<Mutex<Entries>>);

// キャッシュの温まり方は設定の等価性に影響しない。
impl PartialEq for OwnerCache {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for OwnerCache {}

impl OwnerCache {
    fn entry(&self, source: Source, name: &str) -> Entry {
        self.0
            .lock()
            .unwrap()
            .entry((source, source.canonical(name).into_owned()))
            .or_default()
            .clone()
    }

    pub(crate) fn record(&self, source: Source, name: &str, owners: Option<Vec<String>>) {
        let _ = self.entry(source, name).set(owners);
    }

    pub(crate) async fn lookup<F: Future<Output = Option<Vec<String>>>>(
        &self,
        source: Source,
        name: &str,
        lookup: F,
    ) {
        self.entry(source, name).get_or_init(|| lookup).await;
    }

    fn get(&self, source: Source, name: &str) -> Option<Vec<String>> {
        self.0
            .lock()
            .unwrap()
            .get(&(source, source.canonical(name).into_owned()))?
            .get()?
            .clone()
    }
}

/// mise の短縮名やオプション付き backend から配布元を推測しない。
pub(crate) fn mise_source(key: &str) -> Option<(Source, &str)> {
    let (backend, name) = key.split_once(':')?;
    if name.is_empty() || name.contains('[') {
        return None;
    }
    let source = match backend {
        "cargo" => Source::CratesIo,
        "npm" => Source::Npm,
        "pipx" => Source::Pypi,
        "gem" => Source::Rubygems,
        "go" => Source::Go,
        "github" | "ubi" => Source::Mise,
        _ => return None,
    };
    Some((source, name))
}

fn canonical_owner(source: Source, owner: &str) -> Option<String> {
    use super::age_policy::valid_github_login;
    use crate::registry::is_valid_registry_id_segment as segment;
    let valid = match source {
        Source::Go | Source::Swift | Source::Github | Source::GithubActions | Source::Mise => {
            valid_github_login(owner)
        }
        Source::Pypi => segment(owner.strip_prefix("org:").unwrap_or(owner)),
        Source::CratesIo => {
            valid_github_login(owner)
                || owner
                    .strip_prefix("github:")
                    .and_then(|s| s.split_once(':'))
                    .is_some_and(|(org, team)| valid_github_login(org) && segment(team))
        }
        Source::Rubygems | Source::Packagist | Source::Npm => segment(owner),
        _ => false,
    };
    valid.then(|| match source {
        Source::Npm | Source::Rubygems | Source::Packagist => owner.to_owned(),
        _ => owner.to_ascii_lowercase(),
    })
}

impl AgeExemptions {
    pub(super) fn validate_owners(&mut self) {
        self.owners.retain(|&source, owners| {
            *owners = owners
                .iter()
                .filter_map(|owner| {
                    let valid = canonical_owner(source, owner);
                    if valid.is_none() {
                        eprintln!(
                            "Warning: invalid or unsupported owner for {source:?}: {owner:?}"
                        );
                    }
                    valid
                })
                .collect();
            !owners.is_empty()
        });
    }

    pub(crate) fn wants_owners(&self, source: Source, name: &str) -> bool {
        if self.owners.is_empty() || self.excluded_owner_keys.contains(name) {
            return false;
        }
        if self.limits.as_ref().is_some_and(|limits| {
            !limits
                .iter()
                .any(|p| p.source == source && p.package == source.canonical(name))
        }) {
            return false;
        }
        let (registry, package) = if source == Source::Mise {
            let Some(pair) = mise_source(name) else {
                return false;
            };
            pair
        } else {
            (source, name)
        };
        if registry == Source::Npm
            && self
                .npm_sources
                .iter()
                .any(|s| s.verdict(package) != crate::registry_sources::Verdict::Public)
        {
            return false;
        }
        if registry == Source::Pypi
            && self
                .excluded_pypi
                .contains(registry.canonical(package).as_ref())
        {
            return false;
        }
        self.owners.contains_key(&registry)
    }

    pub(crate) fn owner_evidence(&self, source: Source, name: &str) -> Option<AgeExemption> {
        if !self.wants_owners(source, name) {
            return None;
        }
        let (registry, key) = if source == Source::Mise {
            mise_source(name)?
        } else {
            (source, name)
        };
        let trusted = self.owners.get(&registry)?;
        let mut owners = self.verified.get(registry, key)?;
        if owners.is_empty() {
            return None;
        }
        for login in &mut owners {
            *login = canonical_owner(registry, login)?;
            if !trusted.contains(login) {
                return None;
            }
        }
        owners.sort();
        owners.dedup();
        let source = serde_json::to_value(registry).ok()?;
        Some(AgeExemption {
            identity: format!("{}:{}", source.as_str()?, owners.join(",")),
            evidence: "registry_owners".into(),
        })
    }

    pub(crate) fn package_or_owner(
        &self,
        source: Source,
        name: &str,
        version: &str,
    ) -> Option<AgeExemption> {
        if !self.in_scope(source, name, version) {
            return None;
        }
        self.explicit(source, name, version)
            .or_else(|| self.owner_evidence(source, name))
    }

    /// pnpm / Bun へは検証した公開 npm パッケージだけを渡し、プロジェクトの版制限も反映する。
    pub(crate) fn npm_packages(&self) -> Vec<TrustedPackage> {
        let mut result: Vec<_> = self
            .packages
            .iter()
            .filter(|p| p.source == Source::Npm)
            .cloned()
            .collect();
        if self.owners.contains_key(&Source::Npm) {
            let keys: Vec<_> = self
                .verified
                .0
                .lock()
                .unwrap()
                .keys()
                .filter(|(source, _)| *source == Source::Npm)
                .map(|(_, name)| name.clone())
                .collect();
            for package in keys {
                let mut rule = TrustedPackage {
                    source: Source::Npm,
                    package,
                    version: None,
                };
                if !rule.validate() || self.owner_evidence(Source::Npm, &rule.package).is_none() {
                    continue;
                }
                if let Some(limits) = &self.limits {
                    result.extend(TrustedPackage::intersection(&[rule], limits));
                } else {
                    result.push(rule);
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
    fn package_or_every_owner_can_grant_but_project_limits_apply_to_both() {
        let config: GlobalConfig = toml::from_str(
            r#"
[age_exempt.crates-io]
owners = ["alice", "github:team:tools"]
packages = ["widget", { name="other",version="1.0.0" }]
[age_exempt.pypi]
owners = ["bob"]
"#,
        )
        .unwrap();
        let mut rules = config.age_exempt;
        let source = Source::CratesIo;
        rules
            .verified
            .record(source, "widget", Some(vec!["bob".into()]));
        rules.verified.record(
            source,
            "tool",
            Some(vec!["github:team:tools".into(), "Alice".into()]),
        );
        rules
            .verified
            .record(source, "joint", Some(vec!["alice".into(), "bob".into()]));
        let v = "1.0.0";
        assert_eq!(
            rules
                .package_or_owner(source, "widget", v)
                .unwrap()
                .evidence,
            "explicit_package"
        );
        assert_eq!(
            rules.package_or_owner(source, "tool", v).unwrap().identity,
            "crates-io:alice,github:team:tools"
        );
        assert!(rules.package_or_owner(source, "joint", v).is_none());
        assert!(rules.package_or_owner(source, "other", v).is_some());
        assert!(rules.package_or_owner(source, "other", "1.1.0").is_none());
        assert!(rules.package_or_owner(Source::Pypi, "tool", v).is_none());
        rules.restrict(&[TrustedPackage {
            source,
            package: "tool".into(),
            version: Some(v.into()),
        }]);
        assert!(rules.package_or_owner(source, "tool", v).is_some());
        assert!(rules.package_or_owner(source, "tool", "1.1.0").is_none());
        assert!(rules.package_or_owner(source, "widget", v).is_none());
    }

    #[test]
    fn mise_requires_an_unambiguous_backend_and_matching_registry() {
        let config: GlobalConfig = toml::from_str(
            "[age_exempt.npm]\nowners=['alice']\n[age_exempt.mise]\nowners=['team']",
        )
        .unwrap();
        let rules = config.age_exempt;
        rules
            .verified
            .record(Source::Npm, "tool", Some(vec!["alice".into()]));
        rules
            .verified
            .record(Source::Mise, "team/tool", Some(vec!["team".into()]));
        for key in ["npm:tool", "github:team/tool"] {
            assert!(rules.owner_evidence(Source::Mise, key).is_some(), "{key}");
        }
        for key in [
            "tool",
            "pipx:tool",
            "npm:tool[registry=alternate]",
            "github:team/other",
            "aqua:team/tool",
        ] {
            assert!(rules.owner_evidence(Source::Mise, key).is_none(), "{key}");
        }
    }

    #[test]
    fn owner_selectors_retain_the_scoped_registry_and_project_version() {
        let config: GlobalConfig = toml::from_str("[age_exempt.npm]\nowners=['alice']").unwrap();
        let mut rules = config.age_exempt;
        let source = Source::Npm;
        rules
            .verified
            .record(source, "@team/lib", Some(vec!["alice".into()]));
        rules.verified.record(source, "other", Some(vec![]));
        let scope = TrustedPackage {
            source,
            package: "@team/lib".into(),
            version: Some("1.2.3".into()),
        };
        rules.restrict(std::slice::from_ref(&scope));
        assert_eq!(rules.npm_packages(), [scope]);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".npmrc"),
            "@team:registry=https://example.invalid/",
        )
        .unwrap();
        rules
            .npm_sources
            .push(Arc::new(crate::registry_sources::NodeSources::load(
                dir.path(),
                dir.path(),
            )));
        assert!(rules.npm_packages().is_empty());
    }
}
