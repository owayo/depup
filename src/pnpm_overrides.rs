//! pnpm の実効 override によって、直接依存の宣言に対する誤解を招く更新を防ぐ。
use crate::domain::Dependency;
use crate::parser::{NodeVersionParser, VersionParser};
use std::path::Path;

#[derive(Clone, Default)]
pub(crate) struct PnpmOverrides(Vec<(String, String)>);

impl PnpmOverrides {
    #[cfg(test)]
    pub(crate) fn for_selectors(selectors: &[&str]) -> Self {
        Self(
            selectors
                .iter()
                .map(|selector| ((*selector).into(), "effective pnpm overrides".into()))
                .collect(),
        )
    }

    pub(crate) fn reason(&self, dependency: &Dependency) -> Option<String> {
        self.0.iter().find_map(|(selector, source)| {
            // スコープ付きパッケージの最初の @ は、版の区切りではなく名前の一部。
            let suffix = selector
                .char_indices()
                .skip(1)
                .find(|(_, ch)| *ch == '@')
                .map(|(offset, _)| offset);
            let name = suffix.map_or(selector.as_str(), |offset| &selector[..offset]);
            if name.contains('>') {
                return None;
            }
            if let Some(offset) = suffix {
                let version = &selector[offset + 1..];
                // comparator set は空白でトークンを分ける。版トークンの後で空白なしに続く > は、
                // 子の名前が数字の場合も含め、pnpm の親子の区切りになる。
                let parent_separator = version.char_indices().any(|(index, ch)| {
                    ch == '>'
                        && index > 0
                        && !version[..index].ends_with(char::is_whitespace)
                        && &version[..index] != "~"
                });
                let valid_constraint = NodeVersionParser.parse(version).is_some();
                if version.contains('>') && (parent_separator || !valid_constraint) {
                    return None;
                }
            }
            (name == dependency.name || name == dependency.manifest_name()).then(|| {
                let control = if suffix.is_some() {
                    "potentially controlled"
                } else {
                    "controlled"
                };
                format!("{control} by {source} for {}", dependency.manifest_name())
            })
        })
    }

    pub(crate) async fn read(directory: &Path) -> Result<Self, String> {
        if !matches!(
            crate::package_manager::SystemPackageManager::new().resolve_scoped_package_manager(
                crate::domain::Language::Node,
                directory,
                &crate::package_manager::InstallScope::Refresh
            ),
            Some((_, "pnpm"))
        ) {
            return Ok(Self::default());
        }
        let program = which::which_in("pnpm", std::env::var_os("PATH"), directory)
            .unwrap_or_else(|_| "pnpm".into());
        Self::read_with(directory, &program).await
    }

    async fn read_with(directory: &Path, program: &Path) -> Result<Self, String> {
        let output = query(
            directory,
            program,
            &["config", "get", "overrides", "--json"],
        )
        .await?;
        let mut overrides = Self::default();
        // pnpm 10.11.0 は未設定でも --json に引用符なしの undefined を返す。
        let trimmed = output.trim_matches(|ch: char| ch.is_ascii_whitespace() || ch == '\x0b');
        if !matches!(trimmed, "" | "undefined") {
            let value: serde_json::Value = serde_json::from_str(&output)
                .map_err(|_| "pnpm overrides configuration is not valid JSON".to_string())?;
            overrides.add(&value, "effective pnpm overrides")?;
        }
        let package = match std::fs::read(directory.join("package.json")) {
            Ok(package) => package,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(overrides),
            Err(_) => return Err("could not read package.json for pnpm overrides".into()),
        };
        let package: serde_json::Value =
            serde_json::from_slice(crate::manifest::strip_utf8_bom_bytes(&package))
                .map_err(|_| "invalid package.json for pnpm overrides".to_string())?;
        // pnpm 10 までは、package.json の `pnpm.overrides` と `resolutions` (Yarn 互換。
        // `pnpm.overrides` と同じ書式で、両方にあれば `pnpm.overrides` が優先) を実効の override に
        // 合流させる。`pnpm config get overrides` はどちらも返さない。pnpm 11 以降は package.json の
        // これらを読まない (12.16.1 で `resolutions` が効かないことを確かめた)。以前は `resolutions`
        // を見ず、固定した直接依存も更新として報告していた (#158)
        let legacy = package.get("pnpm").and_then(|pnpm| pnpm.get("overrides"));
        let resolutions = package.get("resolutions");
        if legacy.is_some() || resolutions.is_some() {
            // 自動切り替えを抑えた照会では、PATH の版とプロジェクトの指定版は一致しない。
            let declared = package
                .get("packageManager")
                .and_then(|value| value.as_str())
                .and_then(|value| value.strip_prefix("pnpm@"));
            let local;
            let version = if let Some(pin) = declared {
                pin
            } else {
                local = query(directory, program, &["--version"]).await?;
                local.trim()
            };
            let version = semver::Version::parse(version)
                .map_err(|_| "could not determine pnpm version for legacy overrides".to_string())?;
            if version.major < 11 {
                if let Some(resolutions) = resolutions {
                    overrides.add(resolutions, "package.json resolutions")?;
                }
                if let Some(legacy) = legacy {
                    overrides.add(legacy, "package.json pnpm.overrides")?;
                }
            }
        }
        Ok(overrides)
    }

    fn add(&mut self, value: &serde_json::Value, source: &str) -> Result<(), String> {
        if value.is_null() {
            return Ok(());
        }
        let values = value
            .as_object()
            .ok_or_else(|| "pnpm overrides configuration must be an object".to_string())?;
        if values.values().any(|value| !value.is_string()) {
            return Err("pnpm overrides configuration contains an unsupported value".into());
        }
        self.0.extend(
            values
                .keys()
                .map(|selector| (selector.clone(), source.into())),
        );
        Ok(())
    }
}

async fn query(directory: &Path, program: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = std::process::Command::new(program);
    // 読み取りだけの照会で Corepack や pnpm 自身が指定版を取得し、lock を更新するのを防ぐ。
    // pnpm 10 までと 11 以降で設定名が異なる。install には引き継がない。
    command
        .current_dir(directory)
        .env("COREPACK_ENABLE_PROJECT_SPEC", "0")
        .env("COREPACK_ENABLE_NETWORK", "0")
        .env("COREPACK_ENABLE_AUTO_PIN", "0")
        .env("npm_config_manage_package_manager_versions", "false")
        .env("pnpm_config_pm_on_fail", "ignore")
        .args(args);
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        crate::process_probe::output(command),
    )
    .await
    .map_err(|_| "pnpm overrides configuration query timed out".to_string())?
    .map_err(|_| "pnpm overrides configuration query could not be started".to_string())?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err("pnpm overrides configuration could not be verified".into());
    }
    String::from_utf8(output.stdout).map_err(|_| "pnpm overrides configuration is not UTF-8".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Language, VersionSpec, VersionSpecKind};

    fn dependency(name: &str) -> Dependency {
        Dependency::new(
            name,
            VersionSpec::new(VersionSpecKind::Caret, "^1.0.0", "1.0.0"),
            false,
            Language::Node,
        )
    }

    #[test]
    fn pnpm_override_selectors_protect_direct_alias_and_scoped_dependencies() {
        for selector in [
            "example",
            "example@^1",
            "example@>v1.0.0",
            "example@>=v1.0.0",
            "@scope/example",
            "@scope/example@>=1",
        ] {
            let name = if selector.starts_with('@') {
                "@scope/example"
            } else {
                "example"
            };
            let overrides = PnpmOverrides(vec![(
                selector.into(),
                "pnpm-workspace.yaml overrides".into(),
            )]);
            assert!(overrides.reason(&dependency(name)).is_some(), "{selector}");
        }
        let alias = dependency("actual").with_manifest_name("alias");
        for selector in [
            "parent@1>v2",
            "parent@1>2fa",
            "parent@>=1>example",
            "parent>example",
        ] {
            assert!(
                PnpmOverrides::for_selectors(&[selector])
                    .reason(&dependency("parent"))
                    .is_none(),
                "{selector}"
            );
        }
        for selector in ["actual", "alias", "alias@^1"] {
            assert!(
                PnpmOverrides(vec![(selector.into(), "overrides".into())])
                    .reason(&alias)
                    .is_some()
            );
        }
        assert!(
            PnpmOverrides(vec![("parent>example".into(), "overrides".into())])
                .reason(&dependency("example"))
                .is_none()
        );
    }

    #[cfg(unix)]
    fn fake(directory: &Path, script: &str) -> std::path::PathBuf {
        let program = directory.join("fake-pnpm");
        crate::test_support::exec::write_script(&program, &format!("#!/bin/sh\n{script}\n"), 0o755);
        program
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_only_queries_never_bootstrap_the_declared_pnpm() {
        for (pin, legacy) in [
            (Some("pnpm@10.33.0+sha512.abcdef"), true),
            (Some("pnpm@12.1.0"), false),
            (None, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut package = serde_json::json!({"resolutions": {"example": "1.0.0"}});
            if let Some(pin) = pin {
                package["packageManager"] = pin.into();
            }
            std::fs::write(dir.path().join("package.json"), package.to_string()).unwrap();
            let program = fake(
                dir.path(),
                r#"
if [ "$npm_config_manage_package_manager_versions" != false ] ||
   [ "$pnpm_config_pm_on_fail" != ignore ] ||
   [ "$COREPACK_ENABLE_PROJECT_SPEC" != 0 ] ||
   [ "$COREPACK_ENABLE_NETWORK" != 0 ]; then
    touch pnpm-lock.yaml
fi
case "$1" in
  config) printf '{"other":"2.0.0"}' ;;
  --version) touch version-query; printf '10.0.0' ;;
  *) exit 1 ;;
esac"#,
            );
            let overrides = PnpmOverrides::read_with(dir.path(), &program)
                .await
                .unwrap();
            assert!(!dir.path().join("pnpm-lock.yaml").exists());
            assert_eq!(dir.path().join("version-query").exists(), pin.is_none());
            assert!(overrides.reason(&dependency("other")).is_some());
            assert_eq!(overrides.reason(&dependency("example")).is_some(), legacy);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pnpm_legacy_overrides_are_inactive_since_version_11() {
        for major in [10, 11, 12] {
            let unset = if major == 10 { "undefined" } else { "null" };
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(
                directory.path().join("package.json"),
                r#"{"pnpm":{"overrides":{"example":"1.0.0"}}}"#,
            )
            .unwrap();
            let program = fake(
                directory.path(),
                &format!(
                    "if [ \"$1\" = --version ]; then printf '{major}.0.0'; else printf '{unset}'; fi"
                ),
            );
            let overrides = PnpmOverrides::read_with(directory.path(), &program)
                .await
                .unwrap();
            assert_eq!(
                overrides.reason(&dependency("example")).is_some(),
                major < 11
            );
        }
    }

    /// Issue #158: pnpm 10 までは package.json の `resolutions` も override として効く
    /// (pnpm 10.30.1 は lock に `overrides` を書き、12.16.1 は読まないことを確かめた)
    #[cfg(unix)]
    #[tokio::test]
    async fn pnpm_resolutions_control_direct_dependencies_until_version_11() {
        for major in [10, 11, 12] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(
                directory.path().join("package.json"),
                r#"{"dependencies":{"example":"^1.0.0"},"resolutions":{"example":"1.0.0"}}"#,
            )
            .unwrap();
            let program = fake(
                directory.path(),
                &format!(
                    "if [ \"$1\" = --version ]; then printf '{major}.0.0'; else printf null; fi"
                ),
            );
            let overrides = PnpmOverrides::read_with(directory.path(), &program)
                .await
                .unwrap();
            let reason = overrides.reason(&dependency("example"));
            assert_eq!(reason.is_some(), major < 11, "{major}");
            if let Some(reason) = reason {
                assert!(reason.contains("package.json resolutions"), "{reason}");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pnpm_workspace_overrides_do_not_require_a_root_package_manifest() {
        let directory = tempfile::tempdir().unwrap();
        let program = fake(directory.path(), "printf '{\"example\":\"1.0.0\"}'");
        let overrides = PnpmOverrides::read_with(directory.path(), &program)
            .await
            .unwrap();
        assert!(overrides.reason(&dependency("example")).is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pnpm_effective_overrides_accept_empty_and_fail_closed_on_invalid_config() {
        for output in ["", " \\t\\r\\n", "null", "{}", " \\tundefined\\r\\n"] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("package.json"), "{}").unwrap();
            let program = fake(directory.path(), &format!("printf '{output}'"));
            let overrides = PnpmOverrides::read_with(directory.path(), &program)
                .await
                .unwrap_or_else(|error| panic!("{output:?}: {error}"));
            assert!(overrides.reason(&dependency("example")).is_none());
        }
        for script in [
            "exit 7",
            "printf invalid",
            "printf 'undefined\\nwarning'",
            "printf '\"undefined\"'",
            "printf '[]'",
            "printf undefined; printf secret >&2",
            "printf undefined; exit 7",
        ] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("package.json"), "{}").unwrap();
            let program = fake(directory.path(), script);
            let error = PnpmOverrides::read_with(directory.path(), &program)
                .await
                .err()
                .expect("unverified overrides must fail");
            assert!(!error.contains("secret"));
        }
    }
}
