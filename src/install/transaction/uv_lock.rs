//! 一時的な age を解決にだけ使い、uv 自身に通常設定の lock へ戻させる。
use super::*;
use crate::domain::LockAgeExemption;
use crate::orchestrator::Orchestrator;
use crate::update::{AgeExemption, AgePolicy};
use chrono::{DateTime, Utc};

#[derive(Clone)]
struct Exception {
    releases: std::sync::Arc<crate::registry::PypiReleases>,
    allowed: BTreeMap<String, AgeExemption>,
    cutoff: DateTime<Utc>,
    deadline: DateTime<Utc>,
}

#[derive(Clone)]
pub(super) struct Normalization {
    pub lock: PathBuf,
    members: BTreeSet<PathBuf>,
    pub policy: Option<AgePolicy>,
    exceptions: BTreeMap<String, Exception>,
    pub resolve: PreparedInstall,
    pub normalize: PreparedInstall,
}

impl Normalization {
    pub fn prepare(
        lock: PathBuf,
        command: &mut PreparedInstall,
        members: BTreeSet<PathBuf>,
    ) -> Option<Self> {
        let cutoff = command
            .argv
            .windows(2)
            .find(|pair| pair[0] == "--exclude-newer")?[1]
            .clone();
        let mut resolve = command.clone();
        resolve.argv = vec!["uv".into(), "lock".into(), "--exclude-newer".into(), cutoff];
        let mut normalize = command.clone();
        normalize.argv = vec!["uv".into(), "lock".into()];
        // 環境を変更するのは、通常設定でも使えると確かめた lock からだけ。
        command.argv = vec!["uv".into(), "sync".into(), "--locked".into()];
        Some(Self {
            lock: identity(&lock),
            members,
            policy: None,
            exceptions: Default::default(),
            resolve,
            normalize,
        })
    }

    /// 既存の公開 lock と uv が今回解決する推移依存から名前を集める。
    /// dry-run は候補の発見だけに使う。実際の許可には PyPI の照合と lock の再検証が必要。
    async fn discover(&self, cutoff: DateTime<Utc>) -> BTreeSet<String> {
        use crate::manifest::ManifestParser;
        let mut names = BTreeSet::new();
        for member in &self.members {
            if let Ok(content) = std::fs::read_to_string(member.join("pyproject.toml"))
                && let Ok(deps) = crate::manifest::PyprojectTomlParser.parse(&content)
            {
                names.extend(
                    deps.into_iter()
                        .map(|dep| crate::manifest::normalize_python_package_name(&dep.name)),
                );
            }
        }
        if let Some(lock) = std::fs::read_to_string(&self.lock)
            .ok()
            .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
            && let Some(packages) = lock.get("package").and_then(toml::Value::as_array)
        {
            for package in packages {
                if package
                    .get("source")
                    .and_then(|s| s.get("registry"))
                    .and_then(toml::Value::as_str)
                    .is_some_and(|url| url.trim_end_matches('/') == "https://pypi.org/simple")
                    && let Some(name) = package.get("name").and_then(toml::Value::as_str)
                {
                    // 古い lock の配布物がすべて期限内なら再照会しない。新しい版は dry-run から拾う。
                    let mut files = package
                        .get("sdist")
                        .into_iter()
                        .chain(
                            package
                                .get("wheels")
                                .and_then(toml::Value::as_array)
                                .into_iter()
                                .flatten(),
                        )
                        .peekable();
                    if files.peek().is_none()
                        || files.any(|f| {
                            f.get("upload-time")
                                .and_then(toml::Value::as_str)
                                .and_then(|s| s.parse::<DateTime<Utc>>().ok())
                                .is_none_or(|t| t > cutoff)
                        })
                    {
                        names.insert(crate::manifest::normalize_python_package_name(name));
                    }
                }
            }
        }
        let mut command = tokio::process::Command::new(&self.resolve.program);
        command
            .current_dir(&self.resolve.directory)
            .args([
                "sync",
                "--dry-run",
                "--no-build",
                "--no-install-local",
                "--no-python-downloads",
                "--no-progress",
                "--output-format",
                "json",
            ])
            .kill_on_drop(true);
        for (key, value) in &self.resolve.env {
            command.env(key, value);
        }
        if let Ok(Ok(output)) =
            tokio::time::timeout(std::time::Duration::from_secs(60), command.output()).await
            && output.status.success()
            && let Ok(plan) = serde_json::from_slice::<serde_json::Value>(&output.stdout)
            && plan["dry_run"] == true
            && let Some(changes) = plan["sync"]["changes"].as_array()
        {
            for change in changes {
                if matches!(
                    change["action"].as_str(),
                    Some("installed" | "updated" | "upgraded" | "downgraded" | "reinstalled")
                ) && let Some(name) = change["name"].as_str()
                    && crate::registry::is_valid_pypi_package_name(name)
                {
                    names.insert(crate::manifest::normalize_python_package_name(name));
                }
            }
        }
        names
    }

    /// uv のパッケージ別期限は名前にしか掛からない。許可外の若い版を除き、解決後も配布物を照合する。
    pub async fn configure(&mut self, orchestrator: &Orchestrator) -> Result<(), String> {
        let mut policy = self.policy.take();
        for member in &self.members {
            let next = orchestrator.resolved_age_policy_for_language(member, Language::Python)?;
            if let Some(policy) = &mut policy {
                policy.merge(&next);
            } else {
                policy = Some(next);
            }
        }
        let Some(mut policy) = policy else {
            return Ok(());
        };
        let Some(cutoff) = policy.cutoff() else {
            return Ok(());
        };
        let cutoff = cutoff.min(
            self.resolve.argv[3]
                .parse()
                .map_err(|_| "Invalid uv age cutoff")?,
        );
        self.resolve.argv[3] = cutoff.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let names = if policy
            .exemptions
            .owners
            .contains_key(&crate::update::Source::Pypi)
            && policy.exemptions.limits.is_none()
        {
            self.discover(cutoff).await
        } else {
            BTreeSet::new()
        };
        for warning in orchestrator
            .prepare_pypi(&mut policy.exemptions, cutoff, names, true)
            .await
        {
            eprintln!("{warning}");
        }
        for (name, releases) in &policy.exemptions.pypi {
            let mut allowed = BTreeMap::new();
            let mut latest = cutoff;
            for (version, release) in &releases.0 {
                if release.latest() <= cutoff {
                    continue;
                }
                let Some(reason) = releases.exemption(&policy.exemptions, name, version) else {
                    continue;
                };
                if let Err(error) = orchestrator
                    .check_locked_version("PyPI", name, version)
                    .await
                {
                    eprintln!("Warning: keeping the age cutoff for {name}@{version}. {error}");
                    continue;
                }
                latest = latest.max(release.latest());
                allowed.insert(version.clone(), reason);
            }
            if allowed.is_empty() {
                continue;
            }
            // uv はミリ秒単位。最初の wheel の後に届くほかの OS 用の wheel まで含める。
            let deadline = DateTime::from_timestamp_millis(latest.timestamp_millis() + 1)
                .ok_or("Invalid PyPI upload time")?;
            self.resolve.argv.extend([
                "--exclude-newer-package".into(),
                format!(
                    "{name}={}",
                    deadline.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                ),
            ]);
            let denied: Vec<_> = releases
                .0
                .iter()
                .filter(|(version, release)| {
                    !allowed.contains_key(*version)
                        && release
                            .files
                            .values()
                            .any(|(_, date)| *date > cutoff && *date <= deadline)
                })
                .map(|(v, _)| format!("!={v}"))
                .collect();
            if !denied.is_empty() {
                self.resolve.argv.extend([
                    "--upgrade-package".into(),
                    format!("{name}{}", denied.join(",")),
                ]);
            }
            self.exceptions.insert(
                name.clone(),
                Exception {
                    releases: releases.clone(),
                    allowed,
                    cutoff,
                    deadline,
                },
            );
        }
        Ok(())
    }

    pub fn verify(&self, lock: &mut toml::Value) -> Result<Vec<LockAgeExemption>, String> {
        if self.exceptions.is_empty() {
            return Ok(Vec::new());
        }
        let mut entries = Vec::new();
        for package in lock
            .get("package")
            .and_then(toml::Value::as_array)
            .ok_or("uv.lock has no packages")?
        {
            let name = package
                .get("name")
                .and_then(toml::Value::as_str)
                .ok_or("missing uv package name")?;
            let Some(exception) = self
                .exceptions
                .get(&crate::manifest::normalize_python_package_name(name))
            else {
                continue;
            };
            let version = package
                .get("version")
                .and_then(toml::Value::as_str)
                .ok_or("missing uv package version")?;
            let invalid =
                || format!("Cannot verify PyPI age exemption for {name}=={version} in uv.lock");
            if package
                .get("source")
                .and_then(|s| s.get("registry"))
                .and_then(toml::Value::as_str)
                .is_none_or(|url| url.trim_end_matches('/') != "https://pypi.org/simple")
            {
                return Err(invalid());
            }
            let release = exception.releases.0.get(version).ok_or_else(invalid)?;
            let mut seen = false;
            let mut young = false;
            for file in package.get("sdist").into_iter().chain(
                package
                    .get("wheels")
                    .and_then(toml::Value::as_array)
                    .into_iter()
                    .flatten(),
            ) {
                let url = file
                    .get("url")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(invalid)?;
                let (hash, date) = release.files.get(url).ok_or_else(invalid)?;
                if file
                    .get("hash")
                    .and_then(toml::Value::as_str)
                    .and_then(|h| h.strip_prefix("sha256:"))
                    != Some(hash)
                {
                    return Err(invalid());
                }
                seen = true;
                young |= *date > exception.cutoff;
            }
            if !seen {
                return Err(invalid());
            }
            if young {
                let age_exemption = exception.allowed.get(version).ok_or_else(invalid)?.clone();
                entries.push(LockAgeExemption {
                    name: name.into(),
                    version: version.into(),
                    age_exemption,
                });
            }
        }
        // ここで取り除くのはこの実行で注入した値だけ。通常の lock に残れば比較で止める。
        let options = lock
            .get_mut("options")
            .and_then(toml::Value::as_table_mut)
            .ok_or("Missing uv age options")?;
        let packages = options
            .get_mut("exclude-newer-package")
            .and_then(toml::Value::as_table_mut)
            .ok_or("Missing uv package cutoffs")?;
        for (name, exception) in &self.exceptions {
            if packages
                .remove(name)
                .and_then(|v| v.as_str()?.parse::<DateTime<Utc>>().ok())
                != Some(exception.deadline)
            {
                return Err(format!("Unexpected uv cutoff for {name}"));
            }
        }
        if packages.is_empty() {
            options.remove("exclude-newer-package");
        }
        if options.is_empty() {
            lock.as_table_mut().unwrap().remove("options");
        }
        Ok(entries)
    }

    /// age の表現以外は、取得元・artifact・依存グラフを含めて一致させる。
    pub fn snapshot(&self, files: &BTreeMap<PathBuf, FileRecord>) -> Result<toml::Value, String> {
        let bytes = files
            .get(&self.lock)
            .and_then(|record| record.expected.bytes.as_deref())
            .ok_or("uv lock normalization requires the managed uv.lock")?;
        let text = std::str::from_utf8(bytes).map_err(|_| "uv.lock is not UTF-8")?;
        let mut value: toml::Value =
            toml::from_str(text).map_err(|_| "Cannot parse uv.lock during normalization")?;
        if let Some(options) = value.get_mut("options").and_then(toml::Value::as_table_mut) {
            options.remove("exclude-newer");
            options.remove("exclude-newer-span");
            if options.is_empty() {
                value.as_table_mut().unwrap().remove("options");
            }
        }
        Ok(value)
    }
}

pub(super) fn describe_change(before: &toml::Value, after: &toml::Value) -> String {
    let packages = |lock: &toml::Value| {
        let mut indexed: BTreeMap<String, Vec<toml::Value>> = BTreeMap::new();
        for package in lock
            .get("package")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(name) = package.get("name").and_then(toml::Value::as_str) {
                let version = package
                    .get("version")
                    .and_then(toml::Value::as_str)
                    .unwrap_or_default();
                indexed
                    .entry(format!("{name} {version}"))
                    .or_default()
                    .push(package.clone());
            }
        }
        indexed
    };
    let before = packages(before);
    let after = packages(after);
    let changed: BTreeSet<_> = before
        .keys()
        .chain(after.keys())
        .filter(|key| before.get(*key) != after.get(*key))
        .collect();
    if changed.is_empty() {
        "lock settings or metadata changed".into()
    } else {
        let labels: Vec<_> = changed.iter().take(5).map(|name| name.as_str()).collect();
        format!(
            "{}{}",
            labels.join(", "),
            if changed.len() > 5 { ", ..." } else { "" }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_approved_artifacts_and_injected_deadline_are_accepted() {
        let mut command = PreparedInstall {
            language: Language::Python,
            directory: PathBuf::new(),
            package_manager: "uv",
            argv: vec![
                "uv".into(),
                "sync".into(),
                "--exclude-newer".into(),
                "2026-01-01T00:00:00Z".into(),
            ],
            program: "uv".into(),
            env: vec![("UV_MALWARE_CHECK".into(), "1".into())],
            path_prefix: None,
            resolution_cutoff: None,
        };
        let mut plan =
            Normalization::prepare("uv.lock".into(), &mut command, Default::default()).unwrap();
        for step in [&plan.resolve, &plan.normalize, &command] {
            assert_eq!(step.env[0].0, "UV_MALWARE_CHECK");
        }
        let release = crate::registry::PypiRelease {
            files: BTreeMap::from([
                (
                    "https://files.pythonhosted.org/packages/linux.whl".into(),
                    ("aaa".into(), "2026-01-02T00:00:01Z".parse().unwrap()),
                ),
                (
                    "https://files.pythonhosted.org/packages/windows.whl".into(),
                    ("bbb".into(), "2026-01-02T00:00:09Z".parse().unwrap()),
                ),
            ]),
            publisher: None,
        };
        assert_eq!(
            release.latest(),
            "2026-01-02T00:00:09Z".parse::<DateTime<Utc>>().unwrap()
        );
        let releases = crate::registry::PypiReleases(BTreeMap::from([
            ("1.0".into(), release.clone()),
            ("1.1".into(), release),
        ]));
        plan.exceptions.insert(
            "tool".into(),
            Exception {
                releases: std::sync::Arc::new(releases),
                allowed: BTreeMap::from([(
                    "1.1".into(),
                    AgeExemption {
                        identity: "pypi:tool".into(),
                        evidence: "explicit_version".into(),
                    },
                )]),
                cutoff: "2026-01-01T00:00:00Z".parse().unwrap(),
                deadline: "2026-01-02T00:00:09.001Z".parse().unwrap(),
            },
        );
        let lock = r#"
[options.exclude-newer-package]
tool="2026-01-02T00:00:09.001Z"
other=false
[[package]]
name="tool"
version="1.1"
source={registry="https://pypi.org/simple"}
wheels=[{url="https://files.pythonhosted.org/packages/windows.whl",hash="sha256:bbb"}]
"#;
        let mut value = toml::from_str(lock).unwrap();
        assert_eq!(plan.verify(&mut value).unwrap()[0].version, "1.1");
        let options = &value["options"]["exclude-newer-package"];
        assert_eq!(options["other"].as_bool(), Some(false));
        assert!(options.get("tool").is_none());
        for (from, to) in [
            ("1.1", "1.0"),
            ("bbb", "aaa"),
            ("windows", "macos"),
            ("pypi.org", "example.org"),
            ("09.001Z", "10.001Z"),
        ] {
            let mut value = toml::from_str(&lock.replace(from, to)).unwrap();
            assert!(plan.verify(&mut value).is_err(), "{from}");
        }
    }
}
