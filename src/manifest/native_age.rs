//! PM 自身の明示的な cooldown を、depup の既定値で弱めない。

use crate::domain::{Language, checked_age};
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use std::path::{Path, PathBuf};
use std::time::Duration;

mod cargo;
mod node;
mod pip;

pub(crate) fn native_min_age(
    language: Language,
    dir: &Path,
    now: DateTime<Utc>,
    include_user_settings: bool,
) -> Result<Option<Duration>, String> {
    let env_key = match language {
        Language::Rust => return cargo::min_age(dir),
        Language::Node => return node::min_age(dir, now),
        Language::Python => "UV_EXCLUDE_NEWER",
        Language::Mise => "MISE_MINIMUM_RELEASE_AGE",
        _ => return Ok(None),
    };
    let mut values = Vec::new();
    let global = global_config_path(language);
    if let Some(path) = &global {
        // --no-age は共通の利用者設定を外すが、ツール別の明示制約は残す。
        values.extend(read_age_values_with_scope(
            language,
            path,
            include_user_settings,
        )?);
    }
    // native PM は実行ルートより上の設定も継承する。CLI 注入でその制約を弱めない。
    // グローバル設定が祖先の .config/mise/config.toml として再登場しても除外する。
    values.extend(read_scoped_values(
        language,
        dir,
        global.as_deref().filter(|_| !include_user_settings),
    )?);
    let custom_key = if language == Language::Python {
        "UV_CONFIG_FILE"
    } else {
        "MISE_CONFIG_FILE"
    };
    if let Some(path) = std::env::var_os(custom_key) {
        let path = PathBuf::from(path);
        let path = if path.is_absolute() {
            path
        } else {
            dir.join(path)
        };
        values.extend(read_age_values(language, &path)?);
    }
    if language == Language::Python {
        let system_dirs = uv_system_dirs();
        for system_dir in system_dirs {
            values.extend(read_age_values(language, &system_dir.join("uv/uv.toml"))?);
        }
    }
    if include_user_settings && let Ok(value) = std::env::var(env_key) {
        values.push(value);
    }
    let pip_age = if language == Language::Python {
        pip::min_age(dir, now)?
    } else {
        None
    };
    values.into_iter().try_fold(pip_age, |age, value| {
        parse_cutoff_age(&value, now)
            .map(|next| age.max(next))
            .map_err(|error| format!("{env_key}/native age setting: {error}"))
    })
}

fn read_env(key: &str) -> Result<Option<String>, String> {
    std::env::var_os(key)
        .map(|raw| raw.into_string().map_err(|_| format!("invalid {key}")))
        .transpose()
}

// 設定には認証情報が含まれうるため、解析エラーに入力行や値を含めない。
fn read_setting(path: &Path) -> Result<Option<String>, String> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
        Ok(_) => {}
    }
    let mut text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if text.starts_with('\u{feff}') {
        text.remove(0);
    }
    Ok(Some(text))
}

// オフセットを省いた日時は現地時刻。日だけを指定すると npm は UTC、pip は現地時刻。
fn absolute_age(value: &str, now: DateTime<Utc>, date_is_utc: bool) -> Option<Duration> {
    let cutoff = value.parse::<DateTime<Utc>>().ok().or_else(|| {
        let naive = if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
            let midnight = date.and_hms_opt(0, 0, 0)?;
            if date_is_utc {
                return Some(midnight.and_utc());
            }
            midnight
        } else {
            [
                "%Y-%m-%dT%H:%M:%S%.f",
                "%Y-%m-%dT%H:%M",
                "%Y-%m-%d %H:%M:%S%.f",
            ]
            .into_iter()
            .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())?
        };
        Some(
            Local
                .from_local_datetime(&naive)
                .earliest()?
                .with_timezone(&Utc),
        )
    })?;
    Some((now - cutoff).to_std().unwrap_or_default())
}

/// 別のインデックスやパス依存に PyPI 用の例外を注入しない。
pub(crate) fn restrict_pypi(dir: &Path, rules: &mut crate::update::AgeExemptions) {
    use crate::update::Source;
    if !rules.owners.contains_key(&Source::Pypi)
        && !rules
            .packages
            .iter()
            .chain(rules.limits.iter().flatten())
            .any(|p| p.source == Source::Pypi)
    {
        return;
    }
    let mut public = true;
    let pypi = |url: &str| url.trim_end_matches('/') == "https://pypi.org/simple";
    if [
        "UV_INDEX",
        "UV_EXTRA_INDEX_URL",
        "UV_FIND_LINKS",
        "UV_NO_INDEX",
        "UV_EXCLUDE_NEWER_PACKAGE",
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some())
        || ["UV_DEFAULT_INDEX", "UV_INDEX_URL"]
            .iter()
            .any(|key| std::env::var(key).is_ok_and(|url| !pypi(&url)))
    {
        public = false;
    }
    let mut paths: Vec<_> = dir
        .ancestors()
        .flat_map(|scope| [scope.join("pyproject.toml"), scope.join("uv.toml")])
        .collect();
    paths.extend(global_config_path(Language::Python));
    paths.extend(std::env::var_os("UV_CONFIG_FILE").map(|path| dir.join(path)));
    let system = uv_system_dirs();
    paths.extend(system.iter().map(|dir| dir.join("uv/uv.toml")));
    for path in paths {
        if !public {
            break;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                public = false;
                break;
            }
        };
        let Ok(doc) = toml::from_str::<toml::Value>(&text) else {
            public = false;
            break;
        };
        let table = if path.ends_with("pyproject.toml") {
            let Some(uv) = doc.get("tool").and_then(|t| t.get("uv")) else {
                continue;
            };
            uv
        } else {
            &doc
        };
        if ["extra-index-url", "find-links"]
            .iter()
            .any(|key| table.get(key).is_some())
            || table.get("no-index").and_then(toml::Value::as_bool) == Some(true)
            || table
                .get("index-url")
                .is_some_and(|v| !v.as_str().is_some_and(pypi))
            || table.get("index").is_some_and(|indexes| {
                indexes.as_array().is_none_or(|entries| {
                    entries.iter().any(|index| {
                        index.get("explicit").and_then(toml::Value::as_bool) != Some(true)
                            && !index
                                .get("url")
                                .and_then(toml::Value::as_str)
                                .is_some_and(pypi)
                    })
                })
            })
        {
            public = false;
            break;
        }
        for key in ["sources", "exclude-newer-package"] {
            if let Some(table) = table.get(key).and_then(toml::Value::as_table) {
                for name in table.keys() {
                    rules
                        .excluded_pypi
                        .insert(super::normalize_python_package_name(name));
                }
            }
        }
    }
    if !public {
        rules.owners.remove(&Source::Pypi);
    }
    let permitted = |p: &crate::update::TrustedPackage| {
        p.source != Source::Pypi || (public && !rules.excluded_pypi.contains(&p.package))
    };
    rules.packages.retain(permitted);
    if let Some(limits) = &mut rules.limits {
        limits.retain(permitted);
    }
}

#[cfg(windows)]
fn uv_system_dirs() -> Vec<PathBuf> {
    let base = std::env::var_os("PROGRAMDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let drive = std::env::var("SYSTEMDRIVE").unwrap_or_else(|_| "C:".into());
            PathBuf::from(format!(r"{drive}\ProgramData"))
        });
    vec![base]
}

#[cfg(not(windows))]
fn uv_system_dirs() -> Vec<PathBuf> {
    std::env::var_os("XDG_CONFIG_DIRS")
        .map(|dirs| std::env::split_paths(&dirs).collect())
        .unwrap_or_else(|| vec![PathBuf::from("/etc")])
}

pub(crate) fn global_config_path(language: Language) -> Option<PathBuf> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".config")));
    match language {
        Language::Mise => std::env::var_os("MISE_GLOBAL_CONFIG_FILE")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("MISE_CONFIG_DIR")
                    .map(|dir| PathBuf::from(dir).join("config.toml"))
            })
            .or_else(|| config_home.map(|home| home.join("mise/config.toml"))),
        #[cfg(windows)]
        Language::Python => std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(dirs::config_dir)
            .map(|dir| dir.join("uv/uv.toml")),
        #[cfg(not(windows))]
        Language::Python => config_home.map(|home| home.join("uv/uv.toml")),
        _ => None,
    }
}

pub(crate) fn same_config_path(left: &Path, right: &Path) -> bool {
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical(left) == canonical(right)
}

fn read_scoped_values(
    language: Language,
    dir: &Path,
    ignored_global: Option<&Path>,
) -> Result<Vec<String>, String> {
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut paths = Vec::new();
    let environments = std::env::var("MISE_ENV").unwrap_or_default();
    for scope in dir.ancestors() {
        if language == Language::Python {
            for name in ["uv.toml", "pyproject.toml"] {
                paths.push(scope.join(name));
            }
        } else {
            paths.extend(mise_config_layers(scope, &environments));
        }
    }
    paths.into_iter().try_fold(Vec::new(), |mut values, path| {
        let include_settings = ignored_global.is_none_or(|global| !same_config_path(&path, global));
        values.extend(read_age_values_with_scope(
            language,
            &path,
            include_settings,
        )?);
        Ok(values)
    })
}

pub(crate) fn mise_config_layers(scope: &Path, environments: &str) -> Vec<PathBuf> {
    let mut paths: Vec<_> = super::MISE_CONFIG_FILENAMES
        .iter()
        .chain(["mise.local.toml", ".mise.local.toml"].iter())
        .map(|name| scope.join(name))
        .collect();
    for environment in environments.split(',').filter(|env| {
        !env.is_empty()
            && env
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    }) {
        for name in super::MISE_CONFIG_FILENAMES {
            if let Some(stem) = name.strip_suffix(".toml") {
                paths.push(scope.join(format!("{stem}.{environment}.toml")));
                paths.push(scope.join(format!("{stem}.{environment}.local.toml")));
            }
        }
    }
    paths
}

fn read_age_values(language: Language, path: &Path) -> Result<Vec<String>, String> {
    read_age_values_with_scope(language, path, true)
}

fn read_age_values_with_scope(
    language: Language,
    path: &Path,
    include_settings_age: bool,
) -> Result<Vec<String>, String> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("cannot read native age settings: {error}")),
    };
    let document: toml::Value = toml::from_str(&content)
        .map_err(|error| format!("cannot parse native age settings: {error}"))?;
    let table = match language {
        Language::Python
            if path
                .file_name()
                .is_some_and(|name| name == "pyproject.toml") =>
        {
            document.get("tool").and_then(|tool| tool.get("uv"))
        }
        Language::Python => Some(&document),
        Language::Mise => document.get("settings"),
        _ => None,
    };
    let key = if language == Language::Mise {
        "minimum_release_age"
    } else {
        "exclude-newer"
    };
    let mut values = Vec::new();
    if include_settings_age
        && let Some(value) = table.and_then(|table| table.get(key))
        && value.as_bool() != Some(false)
    {
        values.push(
            value
                .as_str()
                .map(str::to_owned)
                .or_else(|| value.as_datetime().map(ToString::to_string))
                .ok_or_else(|| format!("invalid native age setting {key}"))?,
        );
    }
    if language == Language::Python {
        // native の個別制約も、グローバル cutoff の注入で取りこぼさない。
        let package_values = table
            .and_then(|table| table.get("exclude-newer-package"))
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|packages| packages.values());
        let index_values = table
            .and_then(|table| table.get("index"))
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|index| index.get("exclude-newer"));
        for value in package_values.chain(index_values) {
            if value.as_bool() == Some(false) {
                continue;
            }
            values.push(
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or("invalid native package/index age setting")?,
            );
        }
    }
    if language == Language::Mise {
        values.extend(
            super::MiseSettings::tool_minimum_release_ages(&content)
                .into_iter()
                .map(|tool| tool.raw),
        );
    }
    Ok(values)
}

/// RFC3339 / 日付 / 単位付き期間 / ISO8601 の固定長期間を受理する。
fn parse_cutoff_age(value: &str, now: DateTime<Utc>) -> Result<Option<Duration>, String> {
    let value = value.trim();
    if value == "false" || value.is_empty() {
        return Ok(None);
    }
    let cutoff = value.parse::<DateTime<Utc>>().ok().or_else(|| {
        NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .ok()?
            .and_hms_opt(0, 0, 0)
            .map(|date| {
                // uv の日付はローカル時刻。UTC 解釈の mise でも弱まらない早い方を使う。
                Local
                    .from_local_datetime(&date)
                    .earliest()
                    .map(|local| local.with_timezone(&Utc).min(date.and_utc()))
                    .unwrap_or_else(|| date.and_utc())
            })
    });
    if let Some(cutoff) = cutoff {
        return Ok(Some((now - cutoff).to_std().unwrap_or_default()));
    }
    if let Some(age) = super::mise_settings::parse_mise_duration(value) {
        return Ok(Some(age));
    }
    if let Some(value) = value.strip_prefix('P') {
        let mut time = false;
        let mut number = String::new();
        let mut seconds = 0u64;
        let mut seen = false;
        for c in value.chars() {
            if c == 'T' && number.is_empty() && !time {
                time = true;
                continue;
            }
            if c.is_ascii_digit() {
                number.push(c);
                continue;
            }
            let unit = match (time, c) {
                (false, 'W') => 604800,
                (false, 'D') => 86400,
                (true, 'H') => 3600,
                (true, 'M') => 60,
                (true, 'S') => 1,
                _ => return Err(format!("unsupported cutoff {value:?}")),
            };
            let amount = number
                .parse::<u64>()
                .map_err(|_| format!("invalid cutoff {value:?}"))?;
            seconds = amount
                .checked_mul(unit)
                .and_then(|amount| seconds.checked_add(amount))
                .ok_or("native age is too large")?;
            number.clear();
            seen = true;
        }
        if seen && number.is_empty() {
            return checked_age(seconds)
                .map(Some)
                .ok_or_else(|| "native age is too large".into());
        }
    }
    Err(format!(
        "unsupported cutoff {value:?}; refusing to override it"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_constraints_are_inherited_from_the_project() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let child = dir.join("member");
        std::fs::create_dir(&child).unwrap();
        std::fs::create_dir(dir.join(".cargo")).unwrap();
        std::fs::write(
            dir.join(".cargo/config.toml"),
            "[registry]\nglobal-min-publish-age = '30 days'\n",
        )
        .unwrap();
        std::fs::write(dir.join(".npmrc"), "min-release-age=21\n").unwrap();
        std::fs::write(dir.join(".yarnrc.yml"), "npmMinimalAgeGate: '14d'\n").unwrap();
        std::fs::write(dir.join("pip.conf"), "[install]\nuploaded-prior-to=P28D\n").unwrap();
        let now = "2026-10-04T00:00:00Z".parse().unwrap();
        // 利用者のホームや環境変数から独立した設定の組を渡す。
        let scopes = || child.ancestors().take(2);
        let days = |n: u64| Some(Duration::from_secs(n * 86400));
        assert_eq!(
            cargo::resolve(scopes().map(|d| d.join(".cargo")), None, None).unwrap(),
            days(30)
        );
        assert_eq!(node::resolve(scopes(), now).unwrap(), days(21));
        let files = || scopes().map(|d| d.join("pip.conf"));
        assert_eq!(pip::resolve(files(), None, now).unwrap(), days(28));
        assert_eq!(pip::resolve(files(), Some("P35D"), now).unwrap(), days(35));
        assert!(pip::resolve(files(), Some("bad"), now).is_err());
        std::fs::write(child.join(".npmrc"), "min-release-age=bad\n").unwrap();
        assert!(node::resolve(scopes(), now).is_err());
    }

    #[test]
    fn ignoring_global_age_keeps_project_settings_in_ancestor_scans() {
        let temp = tempfile::tempdir().unwrap();
        let global = temp.path().join(".config/mise/config.toml");
        let project = temp.path().join("project");
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(&global, "[settings]\nminimum_release_age = '30d'\n[tools]\npython = { version = '3.14.7', minimum_release_age = '7d' }\n").unwrap();
        std::fs::write(
            project.join("mise.local.toml"),
            "[settings]\nminimum_release_age = '14d'\n",
        )
        .unwrap();

        let inherited = read_scoped_values(Language::Mise, &project, None).unwrap();
        assert!(inherited.contains(&"30d".into()));
        assert!(inherited.contains(&"14d".into()));
        assert_eq!(
            read_scoped_values(Language::Mise, &project, Some(&global)).unwrap(),
            ["14d", "7d"]
        );
    }

    #[test]
    fn native_configuration_above_the_run_root_is_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(temp.path().join("uv.toml"), "exclude-newer = '30 days'\n").unwrap();
        std::fs::write(
            temp.path().join("mise.local.toml"),
            "[settings]\nminimum_release_age = '14d'\n",
        )
        .unwrap();
        assert!(
            read_scoped_values(Language::Python, &project, None)
                .unwrap()
                .contains(&"30 days".into())
        );
        assert!(
            read_scoped_values(Language::Mise, &project, None)
                .unwrap()
                .contains(&"14d".into())
        );
    }

    #[test]
    fn cutoff_formats_and_stricter_native_policies_are_preserved() {
        let now = "2026-10-04T00:00:00Z".parse().unwrap();
        for value in ["14d", "14 days", "P14D", "PT336H", "2026-09-20T00:00:00Z"] {
            assert_eq!(
                parse_cutoff_age(value, now).unwrap(),
                Some(Duration::from_secs(14 * 86400)),
                "{value}"
            );
        }
        assert!(
            parse_cutoff_age("2026-09-20", now).unwrap().unwrap()
                >= Duration::from_secs(14 * 86400)
        );
        assert_eq!(
            parse_cutoff_age("P1DT2H", now).unwrap(),
            Some(Duration::from_secs(26 * 3600))
        );
        assert!(parse_cutoff_age("unknown", now).is_err());
    }

    #[test]
    fn uv_and_mise_settings_use_their_own_tables() {
        let dir = tempfile::tempdir().unwrap();
        let uv = dir.path().join("pyproject.toml");
        std::fs::write(&uv, "[tool.uv]\nexclude-newer = '2026-09-20'\n").unwrap();
        assert_eq!(
            read_age_values(Language::Python, &uv).unwrap(),
            ["2026-09-20"]
        );
        std::fs::write(&uv, "[tool.uv]\nexclude-newer-package = { library = '30 days', other = false }\n[[tool.uv.index]]\nname = 'example'\nurl = 'https://packages.example.com/simple'\nexclude-newer = 'P14D'\n").unwrap();
        assert_eq!(
            read_age_values(Language::Python, &uv).unwrap(),
            ["30 days", "P14D"]
        );
        let mise = dir.path().join("config.toml");
        std::fs::write(&mise, "[settings]\nminimum_release_age = '14d'\n[tools]\nnode = { version = '22', minimum_release_age = '30d' }\n").unwrap();
        assert_eq!(
            read_age_values(Language::Mise, &mise).unwrap(),
            ["14d", "30d"]
        );
        std::fs::write(&mise, "[tools]\npython = [{ version = '3.12', minimum_release_age = '30d' }, { version = '3.13', minimum_release_age = '14d' }]\n").unwrap();
        assert_eq!(
            read_age_values(Language::Mise, &mise).unwrap(),
            ["30d", "14d"]
        );
        std::fs::write(&mise, "[settings]\nminimum_release_age = 14\n").unwrap();
        assert!(read_age_values(Language::Mise, &mise).is_err());
    }
}
