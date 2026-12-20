use crate::domain::{Language, VersionSpec, VersionSpecKind};
use crate::parser::VersionParser;
use semver::Prerelease;
use std::cmp::Ordering;

pub struct NuGetVersionParser;

// NuGet は Revision (第4成分) を比較し、ラベルの大小文字を区別しない。
fn key(s: &str) -> Option<([u32; 4], Prerelease)> {
    let (numbers, pre) = match s.split_once('-') {
        Some((_, "")) => return None,
        Some((numbers, label)) => (numbers, Prerelease::new(&label.to_ascii_lowercase()).ok()?),
        None => (s, Prerelease::EMPTY),
    };
    let mut parts = [0; 4];
    for (i, token) in numbers.split('.').enumerate() {
        if !token.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *parts.get_mut(i)? = token.parse().ok()?;
    }
    Some((parts, pre))
}

pub(crate) fn compare(a: &str, b: &str) -> Ordering {
    key(a).cmp(&key(b))
}

pub(crate) fn normalized(s: &str) -> Option<String> {
    let ([a, b, c, d], pre) = key(s)?;
    let mut result = format!("{a}.{b}.{c}");
    if d != 0 {
        result.push_str(&format!(".{d}"));
    }
    if !pre.is_empty() {
        result.push('-');
        result.push_str(pre.as_str());
    }
    Some(result)
}

impl VersionParser for NuGetVersionParser {
    fn language(&self) -> Language {
        Language::NuGet
    }
    fn parse(&self, raw: &str) -> Option<VersionSpec> {
        let raw = raw.trim();
        let exact = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']'));
        let value = exact.unwrap_or(raw);
        key(value)?;
        Some(if exact.is_some() {
            VersionSpec::new(VersionSpecKind::Exact, raw, value)
                .with_prefix("[")
                .with_suffix("]")
        } else {
            // 属性内の裸のバージョンは NuGet では下限。
            VersionSpec::new(VersionSpecKind::GreaterOrEqual, raw, value)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn uses_nuget_precedence() {
        assert!(compare("1.2.3.10", "1.2.3.9").is_gt());
        assert!(compare("1.2", "1.2.0.0").is_eq());
        assert!(compare("1.0.0-RC.10", "1.0.0-rc.2").is_gt());
        assert!(compare("1.0.0", "1.0.0-RC").is_gt());
        assert_eq!(normalized("01.2.0.0-Beta").as_deref(), Some("1.2.0-beta"));
        for invalid in [
            "*",
            "1.*",
            "$(Version)",
            "[1,2)",
            "1.2.3.4.5",
            "1.0/",
            "1..2",
            "",
        ] {
            assert!(NuGetVersionParser.parse(invalid).is_none());
        }
    }
}
