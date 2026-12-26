use super::{read_env, read_setting};
use crate::domain::checked_age;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) fn min_age(dir: &Path) -> Result<Option<Duration>, String> {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let home = std::env::var_os("CARGO_HOME")
        .map(|home| dir.join(home))
        .or_else(|| dirs::home_dir().map(|home| home.join(".cargo")));
    resolve(
        dir.ancestors()
            .map(|scope| scope.join(".cargo"))
            .chain(home),
        read_env("CARGO_REGISTRY_GLOBAL_MIN_PUBLISH_AGE")?,
        read_env("CARGO_REGISTRIES_CRATES_IO_MIN_PUBLISH_AGE")?,
    )
}

// Cargo はキーごとに環境変数、近い .cargo、CARGO_HOME の順に探す。
// 別の registry は Cargo.toml の解析時点で更新対象外。
pub(super) fn resolve(
    config_dirs: impl Iterator<Item = PathBuf>,
    mut global: Option<String>,
    mut crates_io: Option<String>,
) -> Result<Option<Duration>, String> {
    for dir in config_dirs {
        // 両方あれば従来の拡張子なしを優先する。
        let text = match read_setting(&dir.join("config"))? {
            Some(text) => text,
            None => match read_setting(&dir.join("config.toml"))? {
                Some(text) => text,
                None => continue,
            },
        };
        let config: toml::Value =
            toml::from_str(&text).map_err(|_| "invalid Cargo configuration")?;
        for (slot, section, key) in [
            (
                &mut global,
                config.get("registry"),
                "global-min-publish-age",
            ),
            (
                &mut crates_io,
                config.get("registries").and_then(|r| r.get("crates-io")),
                "min-publish-age",
            ),
        ] {
            if slot.is_none()
                && let Some(raw) = section.and_then(|table| table.get(key))
            {
                *slot = Some(
                    raw.as_str()
                        .ok_or_else(|| format!("invalid {key} in Cargo configuration"))?
                        .to_string(),
                );
            }
        }
    }
    let Some(value) = crates_io.or(global) else {
        return Ok(None);
    };
    parse(&value)
        .map(Some)
        .ok_or_else(|| "invalid min-publish-age in Cargo configuration or environment".into())
}

// Cargo の TimeSpan は単位を省略できるのは 0 のみ。月の長さも mise の 30 日とは異なる。
fn parse(value: &str) -> Option<Duration> {
    if value == "0" {
        return Some(Duration::ZERO);
    }
    let (number, unit) = value.split_at(value.find(|c: char| !c.is_ascii_digit())?);
    let scale = match unit.strip_prefix(' ').unwrap_or(unit) {
        "second" | "seconds" => 1,
        "minute" | "minutes" => 60,
        "hour" | "hours" => 3600,
        "day" | "days" => 86400,
        "week" | "weeks" => 604800,
        "month" | "months" => 2_629_746,
        _ => return None,
    };
    checked_age(number.parse::<u64>().ok()?.checked_mul(scale)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn cargo_time_span_units_and_limits() {
        assert_eq!(parse("1month"), Some(Duration::from_secs(2_629_746)));
        assert_eq!(parse("2 weeks"), Some(Duration::from_secs(14 * 86400)));
        for invalid in [
            "2",
            "1d",
            "2  days",
            "+2 days",
            "1 day ",
            "999999999999 months",
        ] {
            assert_eq!(parse(invalid), None);
        }
    }

    #[test]
    fn cargo_resolves_each_key_before_applying_the_registry_override() {
        let root = tempfile::tempdir().unwrap();
        let child = tempfile::tempdir().unwrap();
        let paths = || [child.path().to_owned(), root.path().to_owned()].into_iter();
        let days = |n: u64| Some(Duration::from_secs(n * 86400));
        fs::write(
            root.path().join("config.toml"),
            "[registry]\nglobal-min-publish-age = '7 days'\n\
             [registries.other]\nmin-publish-age = '60 days'",
        )
        .unwrap();
        fs::write(
            child.path().join("config.toml"),
            "[registry]\nglobal-min-publish-age = '14 days'",
        )
        .unwrap();
        assert_eq!(resolve(paths(), None, None).unwrap(), days(14));
        assert_eq!(
            resolve(paths(), Some("21 days".into()), None).unwrap(),
            days(21)
        );
        fs::write(
            root.path().join("config"),
            "[registries.crates-io]\nmin-publish-age = '30 days'",
        )
        .unwrap();
        assert_eq!(
            resolve(paths(), Some("21 days".into()), None).unwrap(),
            days(30)
        );
        assert_eq!(resolve(paths(), None, Some("0".into())).unwrap(), days(0));
        assert!(resolve(paths(), None, Some("99 dayz".into())).is_err());
        fs::write(
            child.path().join("config.toml"),
            "[registry]\nglobal-min-publish-age = -1",
        )
        .unwrap();
        assert!(resolve(paths(), None, None).is_err());
    }
}
