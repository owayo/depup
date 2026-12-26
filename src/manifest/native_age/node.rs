use super::{absolute_age, read_setting};
use crate::domain::{checked_age, checked_age_from_minutes};
use crate::manifest::pnpm_settings::npmrc_value;
use chrono::{DateTime, Utc};
use saphyr_parser::{Event, Parser};
use std::path::Path;
use std::time::Duration;

pub(super) fn min_age(dir: &Path, now: DateTime<Utc>) -> Result<Option<Duration>, String> {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    resolve(dir.ancestors(), now)
}

pub(super) fn resolve<'a>(
    scopes: impl Iterator<Item = &'a Path>,
    now: DateTime<Utc>,
) -> Result<Option<Duration>, String> {
    let mut age = None;
    for scope in scopes {
        if let Some(text) = read_setting(&scope.join(".npmrc"))? {
            age = age.max(npm_age(&text, now)?);
        }
        if let Some(text) = read_setting(&scope.join(".yarnrc.yml"))? {
            age = age.max(yarn_age(&text)?);
        }
    }
    Ok(age)
}

fn npm_age(text: &str, now: DateTime<Utc>) -> Result<Option<Duration>, String> {
    // npm は同じファイルに両方あれば、絶対日時の before を優先する。
    if let Some(value) = npmrc_value(text, "before") {
        return absolute_age(&value, now, true)
            .map(Some)
            .ok_or_else(|| "invalid before in .npmrc".into());
    }
    let Some(value) = npmrc_value(text, "min-release-age") else {
        return Ok(None);
    };
    let age = value
        .parse::<f64>()
        .ok()
        .and_then(|days| Duration::try_from_secs_f64(days * 86400.0).ok())
        .filter(|age| checked_age(age.as_secs()).is_some())
        .ok_or("invalid min-release-age in .npmrc")?;
    Ok(Some(age))
}

fn yarn_duration(value: &str) -> Option<Duration> {
    let value = value.trim();
    let split = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let n = value[..split].parse::<u64>().ok()?;
    match value[split..].trim() {
        "" | "m" => checked_age_from_minutes(n),
        "ms" => checked_age(n / 1000).map(|_| Duration::from_millis(n)),
        "s" | "h" | "d" | "w" => crate::manifest::mise_settings::parse_mise_duration(value),
        _ => None,
    }
}

// npmScopes 等の個別設定を含めて最も長い期間を使う。引用符付きのキーと
// フロー形式も YAML のキーとして照合し、コメントや文字列の中身は読まない。
fn yarn_age(text: &str) -> Result<Option<Duration>, String> {
    const INVALID: &str = "invalid npmMinimalAgeGate in .yarnrc.yml";
    let mut age = None;
    let mut containers = Vec::new();
    let mut expecting_gate = false;
    for event in Parser::new_from_str(text) {
        let (event, _) = event.map_err(|_| "invalid YAML in .yarnrc.yml")?;
        if expecting_gate {
            let Event::Scalar(value, _, _, None) = &event else {
                return Err(INVALID.into());
            };
            age = age.max(Some(yarn_duration(value).ok_or(INVALID)?));
            expecting_gate = false;
        }
        match event {
            Event::MappingEnd | Event::SequenceEnd => {
                containers.pop();
                continue;
            }
            Event::MappingStart(..)
            | Event::SequenceStart(..)
            | Event::Scalar(..)
            | Event::Alias(..) => {}
            _ => continue,
        }
        if let Some(Some(key)) = containers.last_mut() {
            expecting_gate =
                *key && matches!(&event, Event::Scalar(name, ..) if name == "npmMinimalAgeGate");
            *key = !*key;
        }
        match event {
            Event::MappingStart(..) => containers.push(Some(true)),
            Event::SequenceStart(..) => containers.push(None),
            _ => {}
        }
    }
    Ok(age)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_uses_days_and_prefers_before_in_the_same_file() {
        let now = "2026-10-04T00:00:00Z".parse().unwrap();
        let days = |n: u64| Some(Duration::from_secs(n * 86400));
        assert_eq!(npm_age("min-release-age=30 # days", now).unwrap(), days(30));
        assert_eq!(
            npm_age("min-release-age=30\nbefore=2026-09-20\n", now).unwrap(),
            days(14)
        );
        assert_eq!(
            npm_age("before=2026-09-04T09:00:00+09:00", now).unwrap(),
            days(30)
        );
        assert_eq!(
            npm_age("minimum-release-age=30\n[other]\nbefore=today", now).unwrap(),
            None
        );
        for value in [
            "before=never",
            "min-release-age=30d",
            "min-release-age=NaN",
            "min-release-age=-1",
        ] {
            assert!(npm_age(value, now).is_err());
        }
    }

    #[test]
    fn yarn_reads_quoted_keys_minutes_and_scopes() {
        let text = "nodeLinker: node-modules\n'npmMinimalAgeGate': 1440\nnpmScopes:\n  team: { npmMinimalAgeGate: \"2d\" }\n";
        assert_eq!(
            yarn_age(text).unwrap(),
            Some(Duration::from_secs(2 * 86400))
        );
        assert_eq!(
            yarn_age("npmMinimalAgeGate: 1440").unwrap(),
            Some(Duration::from_secs(86400))
        );
        assert_eq!(
            yarn_age("name: npmMinimalAgeGate\n# npmMinimalAgeGate: 30d").unwrap(),
            None
        );
        for value in ["[]", "999999999999w", "tomorrow", ""] {
            assert!(yarn_age(&format!("npmMinimalAgeGate: {value}")).is_err());
        }
    }
}
