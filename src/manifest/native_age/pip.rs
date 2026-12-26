use super::{absolute_age, read_env, read_setting};
use crate::domain::checked_age;
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) fn min_age(dir: &Path, now: DateTime<Utc>) -> Result<Option<Duration>, String> {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    resolve(
        config_files(&dir),
        read_env("PIP_UPLOADED_PRIOR_TO")?.as_deref(),
        now,
    )
}

pub(super) fn resolve(
    paths: impl IntoIterator<Item = PathBuf>,
    env: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<Duration>, String> {
    let mut age = None;
    for path in paths {
        if let Some(text) = read_setting(&path)? {
            age = age.max(config_age(&text, now)?);
        }
    }
    if let Some(value) = env {
        age = age.max(Some(
            parse(value, now).ok_or("invalid PIP_UPLOADED_PRIOR_TO")?,
        ));
    }
    Ok(age)
}

fn config_files(dir: &Path) -> Vec<PathBuf> {
    let custom = std::env::var_os("PIP_CONFIG_FILE");
    let null = if cfg!(windows) { "nul" } else { "/dev/null" };
    if custom.as_deref() == Some(null.as_ref()) {
        return Vec::new();
    }
    let mut paths: Vec<_> = dir.ancestors().map(|d| d.join("pip.conf")).collect();
    let file = if cfg!(windows) {
        paths.extend(dir.ancestors().map(|d| d.join("pip.ini")));
        if let Some(root) = std::env::var_os("PROGRAMDATA") {
            paths.push(PathBuf::from(root).join("pip/pip.ini"));
        }
        "pip.ini"
    } else {
        let system_dirs = std::env::var_os("XDG_CONFIG_DIRS")
            .map(|dirs| std::env::split_paths(&dirs).collect::<Vec<_>>())
            .unwrap_or_else(|| vec![PathBuf::from("/etc/xdg")]);
        paths.extend(system_dirs.iter().map(|d| d.join("pip/pip.conf")));
        paths.push(PathBuf::from("/etc/pip.conf"));
        if cfg!(target_os = "macos") {
            paths.push(PathBuf::from("/Library/Application Support/pip/pip.conf"));
        }
        "pip.conf"
    };
    if let Some(home) = dirs::home_dir() {
        paths.push(
            home.join(if cfg!(windows) { "pip" } else { ".pip" })
                .join(file),
        );
        if cfg!(target_os = "macos") {
            paths.push(home.join(".config/pip/pip.conf"));
        }
    }
    if let Some(config) = dirs::config_dir() {
        paths.push(config.join("pip").join(file));
    }
    if let Some(env) = std::env::var_os("VIRTUAL_ENV") {
        paths.push(PathBuf::from(env).join(file));
    }
    if let Some(path) = custom {
        paths.push(dir.join(path));
    }
    paths
}

fn config_age(text: &str, now: DateTime<Utc>) -> Result<Option<Duration>, String> {
    let mut active = false;
    let mut age = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            active = line.starts_with("[global]") || line.starts_with("[install]");
            continue;
        }
        if !active || line.is_empty() || line.starts_with([';', '#']) {
            continue;
        }
        let (key, value) = line.split_once(['=', ':']).unwrap_or((line, ""));
        if key
            .trim()
            .replace('_', "-")
            .eq_ignore_ascii_case("uploaded-prior-to")
        {
            age = age.max(Some(
                parse(value, now).ok_or("invalid uploaded-prior-to in pip configuration")?,
            ));
        }
    }
    Ok(age)
}

fn parse(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    let value = value.trim();
    if let Some(days) = value
        .strip_prefix('P')
        .and_then(|rest| rest.strip_suffix('D'))
    {
        return checked_age(days.parse::<u64>().ok()?.checked_mul(86400)?);
    }
    absolute_age(value, now, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pip_reads_install_and_global_constraints() {
        let now = "2026-10-04T00:00:00Z".parse().unwrap();
        let text = "[global]\nuploaded-prior-to = P7D\n[install]\nuploaded_prior_to: 2026-09-04T00:00:00Z\n[other]\nuploaded-prior-to = unknown";
        assert_eq!(
            config_age(text, now).unwrap(),
            Some(Duration::from_secs(30 * 86400))
        );
        assert_eq!(parse("P7D", now), Some(Duration::from_secs(7 * 86400)));
        assert!(parse("2026-09-04T00:00:00", now).is_some());
        for value in ["P7W", "P999999999999D", "", "false"] {
            assert!(config_age(&format!("[global]\nuploaded-prior-to = {value}"), now).is_err());
        }
    }
}
