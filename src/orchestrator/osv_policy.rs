//! OSV の例外を、設定と確認できた現在版に結び付ける。
use super::*;
use crate::osv::{Assessment, RiskTradeoff};

impl Orchestrator {
    pub(crate) fn osv_active(&self) -> bool {
        self.osv_checker.is_some()
    }

    /// Gradle のプラグインマーカーだけでは、実装本体の Maven 座標を特定できない。
    pub(super) fn osv_for_package(
        &self,
        language: Language,
        name: &str,
    ) -> Option<(&OsvChecker, &'static str)> {
        if language == Language::Java && crate::manifest::plugin_id_from_marker(name).is_some() {
            return None;
        }
        Some((self.osv_checker.as_ref()?, language.osv_ecosystem()?))
    }

    pub(crate) fn osv_risk_tradeoff_enabled(&self) -> bool {
        !self.args.no_osv_risk_tradeoff
            && self
                .global_config
                .as_ref()
                .and_then(|config| config.osv_risk_tradeoff)
                .unwrap_or(true)
    }

    pub(crate) async fn assess_osv_change(
        &self,
        language: Language,
        name: &str,
        before: &[String],
        after: &[String],
    ) -> Result<Option<RiskTradeoff>, String> {
        let Some((checker, ecosystem)) = self.osv_for_package(language, name) else {
            return Ok(None);
        };
        match checker
            .assess_lock_versions(
                ecosystem,
                name,
                before,
                after,
                self.osv_risk_tradeoff_enabled(),
            )
            .await?
        {
            Assessment::Safe => Ok(None),
            Assessment::Tradeoff(report) => Ok(Some(report)),
            Assessment::Rejected {
                advisories,
                affected_versions,
                baseline_error,
            } => Err(format!(
                "{name}@{} is vulnerable ({}); previously locked affected versions: {}; newly locked affected versions: {};{}",
                affected_versions.join(", "),
                advisories
                    .iter()
                    .map(|record| record.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                affected_versions
                    .iter()
                    .filter(|version| before.contains(version))
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", "),
                affected_versions
                    .iter()
                    .filter(|version| !before.contains(version))
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", "),
                baseline_error.map_or_else(
                    || " risk-reduction conditions not met".into(),
                    |error| format!(" baseline OSV check failed: {error}")
                ),
            )),
        }
    }

    /// lock に複数の該当版があるときは推測せず、例外を使わない。
    pub(super) async fn osv_baselines(
        &self,
        manifest: &ManifestInfo,
        dependencies: &[Dependency],
    ) -> BTreeMap<String, String> {
        let directory = (manifest.language == Language::Node)
            .then(|| NodeWorkspaces::default().directory(&manifest.path));
        self.osv_baselines_in(manifest, dependencies, directory.as_deref())
            .await
    }

    pub(super) async fn osv_baselines_in(
        &self,
        manifest: &ManifestInfo,
        dependencies: &[Dependency],
        node_directory: Option<&Path>,
    ) -> BTreeMap<String, String> {
        let mut result = BTreeMap::new();
        if !self.osv_active() || !self.osv_risk_tradeoff_enabled() {
            return result;
        }
        match manifest.language {
            Language::Rust => {
                let packages = self.cargo_package_filter();
                let mut eligible = dependencies
                    .iter()
                    .filter_map(|dep| {
                        if dep.is_git() || packages.package_filter_skip_reason(dep).is_some() {
                            return None;
                        }
                        Some((dep, semver::VersionReq::parse(&dep.version_spec.raw).ok()?))
                    })
                    .peekable();
                if eligible.peek().is_none() {
                    return result;
                }
                let Some(lock) = self.cargo_lock_for_manifest(manifest) else {
                    return result;
                };
                let entries = lock.registry_entries();
                for (dep, requirement) in eligible {
                    let matching: Vec<_> = entries
                        .get(&dep.name)
                        .into_iter()
                        .flatten()
                        .filter(|version| {
                            semver::Version::parse(version)
                                .is_ok_and(|version| requirement.matches(&version))
                        })
                        .collect();
                    if let [version] = matching.as_slice() {
                        result.insert(dep.manifest_name().to_string(), (*version).clone());
                    }
                }
            }
            Language::Node => {
                let entries = crate::node_lock::osv_direct_baselines(
                    &manifest.path,
                    &self.node_baselines,
                    node_directory.expect("selected Node dependency has a resolution directory"),
                )
                .await;
                for dep in dependencies {
                    if let Some((name, version)) = entries.get(dep.manifest_name())
                        && name == &dep.name
                    {
                        result.insert(dep.manifest_name().to_string(), version.clone());
                    }
                }
            }
            _ => {}
        }
        // lock を読めなかった Rust / Node は、manifest の下限や古いピンへ代替しない。
        // Gradle の素の版や go.mod の版は、競合解決で上がる下限であり固定版ではない。
        if matches!(
            manifest.language,
            Language::Python | Language::Ruby | Language::Php
        ) {
            for dep in dependencies {
                if dep.version_spec.kind == crate::domain::VersionSpecKind::Exact
                    && !dep.version().is_empty()
                {
                    result.insert(
                        dep.manifest_name().to_string(),
                        dep.version_spec.display_version(),
                    );
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[tokio::test]
    async fn cargo_lock_parse_count_for_shared_workspace() {
        use crate::manifest::cargo_lock::parse_count;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let members: Vec<_> = (0..100)
            .map(|i| {
                let member = root.join(format!("member-{i}"));
                std::fs::create_dir(&member).unwrap();
                ManifestInfo::new(member.join("Cargo.toml"), Language::Rust)
            })
            .collect();
        std::fs::write(
            root.join("Cargo.lock"),
            "[[package]]\nname='public'\nversion='1.2.3'\nsource='sparse+https://index.crates.io/'\n\
             [[package]]\nname='tool'\nversion='1.0.0'\nsource='git+https://example.com/tool?tag=main#aaaaaaa'\n\
             [[package]]\nname='tool'\nversion='1.0.0'\nsource='git+https://example.com/tool?branch=main#bbbbbbb'\n",
        )
        .unwrap();
        for git in [false, true] {
            let mut manifest =
                "[package]\nname='app'\nversion='1.0.0'\n[dependencies]\npublic='1'\n".to_string();
            if git {
                manifest.push_str("tool={git='https://example.com/tool.git',branch='main'}\n");
            }
            for member in &members {
                std::fs::write(&member.path, &manifest).unwrap();
            }
            for osv in [false, true] {
                let app = Orchestrator::new(CliArgs::parse_from([
                    "depup",
                    if osv { "--osv" } else { "--no-osv" },
                    root.to_str().unwrap(),
                ]))
                .unwrap();
                for count in [1, 10, 100] {
                    let before = parse_count();
                    let mut errors = Vec::new();
                    let parsed =
                        app.parse_phase(&members[..count], &mut Progress::new(false), &mut errors);
                    assert!(errors.is_empty());
                    assert_eq!(parsed.len(), count);
                    assert_eq!(parse_count() - before, usize::from(git));
                    for member in parsed {
                        if git {
                            let source = member
                                .dependencies
                                .iter()
                                .find_map(|dep| dep.git_source.as_ref())
                                .unwrap();
                            assert_eq!(source.current_commit.as_deref(), Some("bbbbbbb"));
                        }
                        let baselines = app.osv_baselines(member.info, &member.dependencies).await;
                        assert_eq!(
                            baselines.get("public").map(String::as_str),
                            osv.then_some("1.2.3")
                        );
                    }
                    assert_eq!(
                        parse_count() - before,
                        usize::from(git || osv),
                        "members={count}, git={git}, osv={osv}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn cargo_lock_only_excluding_all_dependencies_skips_parsing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("Cargo.toml");
        std::fs::write(&path,
            "[package]\nname='app'\nversion='1.0.0'\n[dependencies]\npublic='1'\ntool={git='https://example.com/tool.git'}\n"
        ).unwrap();
        std::fs::write(root.join("Cargo.lock"), "version=4\n").unwrap();
        let app = Orchestrator::new(CliArgs::parse_from([
            "depup",
            "--osv",
            "--only",
            "absent",
            root.to_str().unwrap(),
        ]))
        .unwrap();
        let before = crate::manifest::cargo_lock::parse_count();
        let result = app
            .process_manifests(
                &[ManifestInfo::new(path, Language::Rust)],
                &mut Progress::new(false),
                NodeWorkspaces::default(),
            )
            .await;
        assert!(result.errors.is_empty());
        assert_eq!(result.summary.manifests[0].results.len(), 2);
        assert_eq!(crate::manifest::cargo_lock::parse_count(), before);
    }

    #[tokio::test]
    async fn final_lock_retains_existing_vulnerabilities_without_rejecting_safe_additions() {
        use crate::osv::{Advisory, OsvChecker, Severity};
        for allow_tradeoff in [true, false] {
            for severity in [Severity::High, Severity::Critical, Severity::Unknown] {
                let mut args = CliArgs::parse_from(["depup", "--osv"]);
                args.no_osv_risk_tradeoff = !allow_tradeoff;
                let mut orchestrator = Orchestrator::new(args).unwrap();
                orchestrator.osv_checker = Some(OsvChecker::mock_advisories(&[
                    (
                        "1.2.1",
                        Ok(vec![Advisory {
                            id: "EXISTING".into(),
                            aliases: vec![],
                            severity,
                        }]),
                    ),
                    ("1.2.2", Ok(vec![])),
                ]));
                let report = orchestrator
                    .assess_osv_change(
                        Language::Node,
                        "source-map-js",
                        &["1.2.1".into()],
                        &["1.2.1".into(), "1.2.2".into()],
                    )
                    .await
                    .unwrap()
                    .unwrap();
                assert!(report.fixed.is_empty() && report.introduced.is_empty());
                assert_eq!(report.retained.len(), 1);
                assert_eq!(report.retained_versions, ["1.2.1"]);
                let message = report.describe("source-map-js");
                assert!(message.contains("source-map-js@1.2.1"), "{message}");
                assert!(!message.contains("1.2.2"), "{message}");
                assert!(message.contains("--install --refresh-lock"));
                assert!(message.contains("updates kept"));
            }
        }
    }

    #[tokio::test]
    async fn final_lock_rejection_identifies_only_affected_versions_and_their_origin() {
        use crate::osv::{Advisory, OsvChecker, Severity};
        let mut orchestrator = Orchestrator::new(CliArgs::parse_from(["depup", "--osv"])).unwrap();
        orchestrator.osv_checker = Some(OsvChecker::mock_advisories(&[
            (
                "1.2.1",
                Ok(vec![Advisory {
                    id: "SAME".into(),
                    aliases: vec![],
                    severity: Severity::High,
                }]),
            ),
            (
                "1.2.2",
                Ok(vec![Advisory {
                    id: "SAME".into(),
                    aliases: vec![],
                    severity: Severity::High,
                }]),
            ),
            ("1.2.3", Ok(vec![])),
        ]));
        let message = orchestrator
            .assess_osv_change(
                Language::Node,
                "example",
                &["1.2.1".into()],
                &["1.2.1".into(), "1.2.2".into(), "1.2.3".into()],
            )
            .await
            .unwrap_err();
        assert!(
            message.contains("example@1.2.1, 1.2.2 is vulnerable"),
            "{message}"
        );
        assert!(
            message.contains("previously locked affected versions: 1.2.1"),
            "{message}"
        );
        assert!(
            message.contains("newly locked affected versions: 1.2.2"),
            "{message}"
        );
        assert!(!message.contains("1.2.3"), "{message}");
    }

    #[tokio::test]
    async fn java_and_go_declarations_do_not_provide_fixed_baselines() {
        use crate::domain::{VersionSpec, VersionSpecKind};
        let orchestrator = Orchestrator::new(CliArgs::parse_from(["depup", "--osv"])).unwrap();
        for language in [Language::Java, Language::Go] {
            let dep = Dependency::new(
                "example",
                VersionSpec::new(VersionSpecKind::Exact, "1.0.0", "1.0.0"),
                false,
                language,
            );
            let manifest = ManifestInfo::new(language.manifest_filename(), language);
            assert!(
                orchestrator
                    .osv_baselines(&manifest, &[dep])
                    .await
                    .is_empty()
            );
        }
    }

    #[test]
    fn osv_tradeoff_is_enabled_without_a_config_key_and_can_be_disabled() {
        let mut args = CliArgs::parse_from(["depup", "--no-osv"]);
        let orchestrator = Orchestrator::new(args.clone())
            .unwrap()
            .with_global_config(Some(toml::from_str("age = '1w'").unwrap()));
        assert!(orchestrator.osv_risk_tradeoff_enabled());
        let config: GlobalConfig = toml::from_str("osv_risk_tradeoff = false").unwrap();
        assert!(
            !Orchestrator::new(args.clone())
                .unwrap()
                .with_global_config(Some(config))
                .osv_risk_tradeoff_enabled()
        );
        args.no_osv_risk_tradeoff = true;
        assert!(!Orchestrator::new(args).unwrap().osv_risk_tradeoff_enabled());
        let config: GlobalConfig =
            toml::from_str(crate::global_config::DEFAULT_CONFIG_CONTENT).unwrap();
        assert_eq!(config.osv_risk_tradeoff, Some(true));
    }

    #[tokio::test]
    async fn cargo_osv_baseline_uses_locked_version_and_refuses_ambiguous_or_private_versions() {
        use crate::domain::{VersionSpec, VersionSpecKind};
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("Cargo.toml");
        std::fs::write(
            &path,
            "[package]\nname='app'\nversion='0.1.0'\n[dependencies]\nexample='1'\n",
        )
        .unwrap();
        let orchestrator = Orchestrator::new(CliArgs::parse_from([
            "depup",
            "--osv",
            temp.path().to_str().unwrap(),
        ]))
        .unwrap();
        let dep = Dependency::new(
            "example",
            VersionSpec::new(VersionSpecKind::Caret, "1", "1.0.0"),
            false,
            Language::Rust,
        );
        let manifest = ManifestInfo::new(&path, Language::Rust);
        assert!(
            orchestrator
                .osv_baselines(&manifest, std::slice::from_ref(&dep))
                .await
                .is_empty()
        );
        let entry = |version: &str, source: &str| {
            format!("[[package]]\nname='example'\nversion='{version}'\nsource='{source}'\n")
        };
        let public = "registry+https://github.com/rust-lang/crates.io-index";
        std::fs::write(
            temp.path().join("Cargo.lock"),
            format!("version=4\n{}", entry("1.4.0", public)),
        )
        .unwrap();
        assert_eq!(
            orchestrator
                .osv_baselines(&manifest, std::slice::from_ref(&dep))
                .await["example"],
            "1.4.0"
        );
        for content in [
            format!(
                "version=4\n{}{}",
                entry("1.4.0", public),
                entry("1.5.0", public)
            ),
            format!(
                "version=4\n{}",
                entry("1.4.0", "registry+https://packages.example.com/index")
            ),
        ] {
            std::fs::write(temp.path().join("Cargo.lock"), content).unwrap();
            assert!(
                orchestrator
                    .osv_baselines(&manifest, std::slice::from_ref(&dep))
                    .await
                    .is_empty()
            );
        }
    }
}
