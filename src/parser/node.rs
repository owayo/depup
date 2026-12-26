//! Node.js (npm/yarn/pnpm) のバージョン指定パーサ。
//!
//! 対応する形式:
//! - 固定: `1.2.3`
//! - キャレット: `^1.2.3`, `^1.2`, `^1`
//! - チルダ: `~1.2.3`, `~1.2`, `~1`
//! - 比較演算子: `>=1.2.3`, `>1.2.3`, `<=1.2.3`, `<1.2.3`
//! - ワイルドカード: `1.x`, `1.2.*`, `^1.x`, `~1.2.x`, `>=1.x`
//! - レンジ: `>=1.0.0 <2.0.0`, `1.2 <2.0.0`, `1.0.0 - 2.0.0`, `^1 || ^2`

use crate::domain::{
    Language, VersionSpec, VersionSpecKind, range_lower_bound_version, wildcard_prefix,
};
use crate::parser::VersionParser;
use regex::Regex;
use semver::Version;
use std::sync::LazyLock;

/// Node.js バージョン指定パーサ
pub struct NodeVersionParser;

/// 部分指定を完全な semver に正規化する。例: `2` -> `2.0.0`
fn normalize_version(version: &str) -> String {
    let version = version.strip_prefix('v').unwrap_or(version);

    // プレリリースやビルドメタデータは後ろに戻す
    let (base, suffix) = if let Some(idx) = version.find(['-', '+']) {
        (&version[..idx], Some(&version[idx..]))
    } else {
        (version, None)
    };

    let parts: Vec<&str> = base.split('.').collect();
    let normalized = match parts.len() {
        1 => format!("{}.0.0", parts[0]),
        2 => format!("{}.{}.0", parts[0], parts[1]),
        _ => base.to_string(),
    };

    match suffix {
        Some(s) => format!("{}{}", normalized, s),
        None => normalized,
    }
}

fn has_leading_zero_numeric_prerelease_identifier(version: &str) -> bool {
    // build metadata (`+...`) を先に切り落とす。semver 仕様上 build 識別子は
    // 先頭ゼロを許し (`1.2.3+00` は valid)、ハイフンも含みうるため、`-` を先に
    // 探すと `1.0.0+2024-01` の build 部を prerelease と誤認して有効な版を弾く
    // (parse 全体が None になり、その依存が無言で更新対象から消えていた)。
    let public = version.split('+').next().unwrap_or(version);
    let Some(prerelease_start) = public.find('-') else {
        return false;
    };
    let prerelease = &public[prerelease_start + 1..];

    prerelease.split('.').any(|identifier| {
        identifier.len() > 1
            && identifier.starts_with('0')
            && identifier.chars().all(|ch| ch.is_ascii_digit())
    })
}

fn normalize_valid_version(version: &str) -> Option<String> {
    let normalized = normalize_version(version);
    Version::parse(&normalized).ok()?;
    if has_leading_zero_numeric_prerelease_identifier(&normalized) {
        return None;
    }
    Some(normalized)
}

// Node.js のバージョン指定用正規表現
// ^2 や ~2.1 のような部分指定も受け付ける
// node-semver の prerelease (`-...`) と build metadata (`+...`) は同時に出現することがある
// (例: `1.2.3-rc.1+build123`)
const NODE_VERSION_PATTERN: &str = r"v?\d+(?:\.\d+){0,2}(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?";
// 数値から始まり、ワイルドカードの後ろはワイルドカードだけを許す。
// node-semver が後ろの数値を無視する `1.x.3` や、更新する桁のない `*` は対象外。
const X_RANGE_PATTERN: &str = r"v?[0-9]+(?:\.[0-9]+\.[xX*]|\.[xX*](?:\.[xX*])?)";
static RANGE_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(NODE_VERSION_PATTERN).unwrap());
// node-semver の hyphen range は両端が裸の version でなければならない
// (`HYPHENRANGE = ^\s*(XRANGEPLAIN)\s+-\s+(XRANGEPLAIN)\s*$`)。
// `^1.0 - 2.0` / `~1.0 - 2.0` / `>=1.0 - 2.0` のような演算子付き端点は node-semver 仕様上 invalid。
// 単に `" - "` で contains 判定すると過受理して壊れた制約を Range として書き換える可能性があるため、
// 両端を裸トークンに限定して全体一致を要求する。
static HYPHEN_RANGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    let endpoint = format!(r"({NODE_VERSION_PATTERN}|{X_RANGE_PATTERN})");
    Regex::new(&format!(r"^{endpoint}\s+-\s+{endpoint}$")).unwrap()
});
// 単独の指定と比較子の組で演算子・版の文法を共有する。
static SIMPLE_RANGE_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(>=|>|<=|<|=|\^|~>?)?\s*({NODE_VERSION_PATTERN}|{X_RANGE_PATTERN})$"
    ))
    .unwrap()
});

fn extract_first_version(raw: &str) -> String {
    RANGE_TOKEN_RE
        .find(raw)
        .and_then(|m| normalize_valid_version(m.as_str()))
        .unwrap_or_default()
}

fn normalize_endpoint(endpoint: &str) -> Option<String> {
    normalize_valid_version(wildcard_prefix(endpoint).unwrap_or(endpoint))
}

fn has_hyphen_range(raw: &str) -> bool {
    HYPHEN_RANGE_RE.captures(raw).is_some_and(|caps| {
        normalize_endpoint(&caps[1]).is_some() && normalize_endpoint(&caps[2]).is_some()
    })
}

fn normalize_comparator_tokens(raw: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut iter = raw.split_whitespace();

    while let Some(token) = iter.next() {
        if matches!(token, ">=" | ">" | "<=" | "<" | "=" | "^" | "~" | "~>") {
            let version = iter.next()?;
            tokens.push(format!("{token}{version}"));
        } else {
            tokens.push(token.to_string());
        }
    }

    Some(tokens)
}

fn comparator_set_is_valid(raw: &str) -> bool {
    let Some(tokens) = normalize_comparator_tokens(raw) else {
        return false;
    };

    !tokens.is_empty() && tokens.iter().all(|token| is_simple_range_token(token))
}

fn has_or_range(raw: &str) -> bool {
    raw.contains("||")
        && raw
            .split("||")
            .all(|part| comparator_set_is_valid(part.trim()))
}

fn has_compound_range(raw: &str) -> bool {
    has_or_range(raw) || has_hyphen_range(raw)
}

fn is_simple_range_token(token: &str) -> bool {
    SIMPLE_RANGE_TOKEN_RE
        .captures(token)
        .is_some_and(|caps| normalize_endpoint(&caps[2]).is_some())
}

fn has_multi_comparator(raw: &str) -> bool {
    let Some(tokens) = normalize_comparator_tokens(raw) else {
        return false;
    };
    if tokens.len() < 2 || !tokens.iter().all(|token| is_simple_range_token(token)) {
        return false;
    }
    // 比較演算子と裸の版の組、または ^ と ~ の比較子が複数並ぶ組を受け付ける。
    tokens.iter().any(|token| token.starts_with(['<', '>']))
        || tokens
            .iter()
            .filter(|token| token.starts_with(['^', '~']))
            .count()
            >= 2
}

impl VersionParser for NodeVersionParser {
    fn parse(&self, version_str: &str) -> Option<VersionSpec> {
        // node-semver の部分版の `=` (`=1.2`) は x-range なので、比較子の組の書き換えでも
        // 要素の数を保たせる (#165)
        parse_spec(version_str).map(|spec| {
            if spec.kind == VersionSpecKind::Range {
                spec.with_partial_equal_range()
            } else {
                spec
            }
        })
    }

    fn language(&self) -> Language {
        Language::Node
    }
}

fn parse_spec(version_str: &str) -> Option<VersionSpec> {
    let raw = version_str.trim();
    if let Some(caps) = SIMPLE_RANGE_TOKEN_RE.captures(raw) {
        let operator = caps.get(1).map_or("", |m| m.as_str());
        let endpoint = caps.get(2)?;
        let body = endpoint.as_str();
        let version = normalize_endpoint(body)?;
        let kind = match operator {
            // 厳密下限と上限だけの指定は、ワイルドカードを含んでも書き換えない。
            ">" => VersionSpecKind::Greater,
            "<" => VersionSpecKind::Less,
            "<=" => VersionSpecKind::LessOrEqual,
            _ if wildcard_prefix(body).is_some() => VersionSpecKind::Wildcard,
            ">=" => VersionSpecKind::GreaterOrEqual,
            "^" => VersionSpecKind::Caret,
            "~" | "~>" => VersionSpecKind::Tilde,
            _ if body.matches('.').count() < 2 => VersionSpecKind::Range,
            _ => VersionSpecKind::Exact,
        };
        let spec = VersionSpec::new(kind, raw, version);
        // 範囲とワイルドカードは元の指定全体から表記を復元する。
        return Some(
            if operator.is_empty()
                || matches!(kind, VersionSpecKind::Range | VersionSpecKind::Wildcard)
            {
                spec
            } else {
                spec.with_prefix(&raw[..endpoint.start()])
            },
        );
    }

    if !has_compound_range(raw) && !has_multi_comparator(raw) {
        return None;
    }
    // 上限を先に書いた `<3 >=1.x` も書き換える側の下限から比較する。
    let version = range_lower_bound_version(raw)
        .and_then(|v| normalize_endpoint(&v))
        .unwrap_or_else(|| extract_first_version(raw));
    Some(VersionSpec::new(VersionSpecKind::Range, raw, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(version: &str) -> Option<VersionSpec> {
        NodeVersionParser.parse(version)
    }

    #[test]
    fn only_numeric_positions_can_be_wildcards() {
        for raw in [
            ">=1.0.0-next.1 <2",
            "1.0.0-alpha.x - 2.x",
            ">=1.0.0+build.x.1 <2",
            ">=1.0.0 <2.0.0-next.1",
        ] {
            let spec = parse(raw).expect(raw);
            assert_eq!(spec.kind, VersionSpecKind::Range);
            assert_eq!(
                spec.try_format_updated("1.5.0").as_deref(),
                Some(raw.replacen(&spec.version, "1.5.0", 1).as_str()),
                "{raw}"
            );
        }
        for raw in [
            ">=*",
            ">=x.x",
            ">=01.x",
            ">=1.x.3",
            ">=1.2.x.x",
            ">=1.x.3 <2",
            ">=1.0.0-next.01 <2",
            "1.0.0+build.x - 2.0.0-next.01",
        ] {
            assert!(parse(raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn wildcard_comparisons_without_an_inclusive_lower_bound_are_read_only() {
        for (raw, kind) in [
            (">1.x", VersionSpecKind::Greater),
            ("< v1.X", VersionSpecKind::Less),
            ("<=1.2.*", VersionSpecKind::LessOrEqual),
        ] {
            let spec = parse(raw).expect(raw);
            assert_eq!(spec.kind, kind);
            assert!(spec.try_format_updated("2.3.4").is_none(), "{raw}");
        }
    }

    /// 回帰テスト (#165): 比較子の組の包含下限の部分版の `=` も x-range なので、書き換えで
    /// 要素の数を保つ。完全な版の `=` は完全版のまま
    #[test]
    fn partial_equal_lower_bound_in_a_comparator_set_keeps_its_width() {
        let spec = parse("=1.2 <1.5").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.format_updated("1.4.9"), "=1.4 <1.5");

        let full = parse("=1.2.0 <1.5").unwrap();
        assert_eq!(full.format_updated("1.4.9"), "=1.4.9 <1.5");
    }

    #[test]
    fn test_parse_exact() {
        let spec = parse("1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Exact);
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.raw, "1.2.3");
        assert!(spec.prefix.is_none());
        assert!(spec.is_pinned());
    }

    #[test]
    fn test_parse_exact_with_prerelease() {
        let spec = parse("1.2.3-beta.1").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Exact);
        assert_eq!(spec.version, "1.2.3-beta.1");
        assert!(spec.is_pinned());
    }

    #[test]
    fn test_parse_caret() {
        let spec = parse("^1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Caret);
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.prefix, Some("^".to_string()));
        assert!(!spec.is_pinned());
    }

    #[test]
    fn test_parse_caret_with_prerelease() {
        let spec = parse("^1.2.3-alpha").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Caret);
        assert_eq!(spec.version, "1.2.3-alpha");
    }

    #[test]
    fn test_parse_caret_major_only() {
        let spec = parse("^2").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Caret);
        assert_eq!(spec.version, "2.0.0");
        assert_eq!(spec.raw, "^2");
        assert_eq!(spec.prefix, Some("^".to_string()));
        assert!(!spec.is_pinned());
    }

    #[test]
    fn test_parse_caret_major_minor() {
        let spec = parse("^2.1").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Caret);
        assert_eq!(spec.version, "2.1.0");
        assert_eq!(spec.raw, "^2.1");
        assert_eq!(spec.prefix, Some("^".to_string()));
    }

    #[test]
    fn test_parse_tilde() {
        let spec = parse("~1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Tilde);
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.prefix, Some("~".to_string()));
        assert!(!spec.is_pinned());
    }

    #[test]
    fn test_parse_tilde_major_only() {
        let spec = parse("~2").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Tilde);
        assert_eq!(spec.version, "2.0.0");
        assert_eq!(spec.raw, "~2");
    }

    #[test]
    fn test_parse_tilde_major_minor() {
        let spec = parse("~2.1").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Tilde);
        assert_eq!(spec.version, "2.1.0");
        assert_eq!(spec.raw, "~2.1");
    }

    #[test]
    fn test_parse_greater_or_equal() {
        let spec = parse(">=1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::GreaterOrEqual);
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.prefix, Some(">=".to_string()));
        assert!(!spec.is_pinned());
    }

    #[test]
    fn test_parse_greater() {
        let spec = parse(">1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Greater);
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.prefix, Some(">".to_string()));
    }

    #[test]
    fn test_parse_less_or_equal() {
        let spec = parse("<=1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::LessOrEqual);
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.prefix, Some("<=".to_string()));
    }

    #[test]
    fn test_parse_less() {
        let spec = parse("<1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Less);
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.prefix, Some("<".to_string()));
    }

    #[test]
    fn test_parse_range() {
        let spec = parse(">=1.0.0 <2.0.0").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.raw, ">=1.0.0 <2.0.0");
        assert!(!spec.is_pinned());
    }

    #[test]
    fn test_parse_hyphen_range() {
        let spec = parse("1.0.0 - 2.0.0").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.raw, "1.0.0 - 2.0.0");
    }

    #[test]
    fn test_parse_or_range() {
        let spec = parse("^1.0.0 || ^2.0.0").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.version, "1.0.0");
    }

    #[test]
    fn test_parse_space_comparators_range() {
        let spec = parse(">=1.0.0 <2.0.0").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.version, "1.0.0");
    }

    #[test]
    fn test_parse_range_upper_bound_first_uses_lower_bound() {
        // 回帰: 上限が先に書かれた comparator set (`<1.5 >=1.2.2`) でも、
        // 比較基準 version は包含下限 `1.2.2` を採用する。以前は先頭トークン (=上限 1.5)
        // を基準にして judge が AlreadyLatest と誤判定し、有効な更新を取りこぼしていた。
        let a = parse("<1.5 >=1.2.2").unwrap();
        assert_eq!(a.kind, VersionSpecKind::Range);
        assert_eq!(a.version, "1.2.2");
        // 下限が先の従来ケースは回帰しないこと
        let b = parse(">=1.2.2 <1.5").unwrap();
        assert_eq!(b.version, "1.2.2");
    }

    #[test]
    fn test_parse_wildcard_star() {
        assert!(parse("*").is_none());
    }

    #[test]
    fn test_parse_wildcard_x() {
        let spec = parse("1.x").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Wildcard);
    }

    #[test]
    fn test_parse_wildcard_minor() {
        let spec = parse("1.2.*").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Wildcard);
    }

    #[test]
    fn test_parse_wildcard_full_tuple() {
        let spec = parse("1.x.x").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Wildcard);
        assert_eq!(spec.format_updated("2.3.4"), "2.x.x");
    }

    #[test]
    fn test_parse_fully_floating_multi_segment_wildcard() {
        assert!(parse("x.x").is_none());
    }

    #[test]
    fn test_parse_exact_with_equal() {
        let spec = parse("=1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Exact);
        assert_eq!(spec.prefix, Some("=".to_string()));
    }

    #[test]
    fn test_parse_equal_partial_as_range() {
        // node-semver では `=1.2` / `=1` も partial comparator であり、
        // `1.2.x` / `1.x` と同じレンジとして扱われる。
        let spec = parse("=1.2").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.version, "1.2.0");
        assert_eq!(spec.format_updated("2.3.4"), "=2.3");

        let major = parse("=1").unwrap();
        assert_eq!(major.kind, VersionSpecKind::Range);
        assert_eq!(major.version, "1.0.0");
        assert_eq!(major.format_updated("2.3.4"), "=2");
    }

    #[test]
    fn test_parse_equal_wildcard() {
        let major = parse("=1.x").unwrap();
        assert_eq!(major.kind, VersionSpecKind::Wildcard);
        assert_eq!(major.version, "1.0.0");
        assert_eq!(major.format_updated("2.3.4"), "=2.x");

        let minor = parse("= 1.2.*").unwrap();
        assert_eq!(minor.kind, VersionSpecKind::Wildcard);
        assert_eq!(minor.version, "1.2.0");
        assert_eq!(minor.format_updated("2.3.4"), "= 2.3.*");

        let prefixed = parse("=v1.x").unwrap();
        assert_eq!(prefixed.format_updated("2.3.4"), "=v2.x");
    }

    #[test]
    fn test_parse_equal_fully_floating_wildcard_is_none() {
        assert!(parse("=x").is_none());
        assert!(parse("=*").is_none());
    }

    #[test]
    fn test_parse_partial_bare_as_range() {
        let spec = parse("1.2").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.version, "1.2.0");
    }

    #[test]
    fn test_parse_tag_latest() {
        assert!(parse("latest").is_none());
    }

    #[test]
    fn test_parse_empty() {
        assert!(parse("").is_none());
    }

    #[test]
    fn test_parse_whitespace() {
        assert!(parse("   ").is_none());
    }

    #[test]
    fn test_parse_invalid() {
        assert!(parse("not-a-version").is_none());
    }

    #[test]
    fn test_parse_rejects_invalid_semver_identifiers() {
        // SemVer の prerelease/build 識別子は ASCII 英数字とハイフンのみ。
        // 空識別子や prerelease の数値識別子の先頭ゼロも invalid として弾く。
        assert!(parse("1.2.3-rc_1").is_none());
        assert!(parse("^1.2.3-alpha..1").is_none());
        assert!(parse("~1.2.3+build_1").is_none());
        assert!(parse(">=1.2.3-01").is_none());
        assert!(parse(">=1.2.3-alpha.01").is_none());
        assert!(parse("1.2.3 - 2.0.0-rc_1").is_none());
        assert!(parse(">= 1.2.3-alpha..1 < 2.0.0").is_none());
        assert!(parse("^1.0.0 || ^2.0.0-01").is_none());
    }

    #[test]
    fn test_format_updated_caret() {
        let spec = parse("^1.2.3").unwrap();
        assert_eq!(spec.format_updated("2.0.0"), "^2.0.0");
    }

    #[test]
    fn test_format_updated_tilde() {
        let spec = parse("~1.2.3").unwrap();
        assert_eq!(spec.format_updated("1.3.0"), "~1.3.0");
    }

    #[test]
    fn test_format_updated_gte() {
        let spec = parse(">=1.2.3").unwrap();
        assert_eq!(spec.format_updated("2.0.0"), ">=2.0.0");
    }

    #[test]
    fn test_format_updated_exact() {
        let spec = parse("1.2.3").unwrap();
        assert_eq!(spec.format_updated("2.0.0"), "2.0.0");
    }

    #[test]
    fn test_format_updated_caret_partial() {
        let spec = parse("^2").unwrap();
        assert_eq!(spec.format_updated("2.10.0"), "^2.10.0");
    }

    /// Tilde は元の指定のセグメント数を保つ。npm では `~2.1` も `~2.2.0` も
    /// 同じ minor 幅 (`<2.3.0` / `<2.3.0`) だが、著者が表明した粒度を勝手に
    /// 増やさない (Composer / RubyGems では 2 セグメントが major 幅なので、
    /// 同じ規則が許容幅の縮小を防ぐ実害のある修正になる)。
    #[test]
    fn test_format_updated_tilde_partial() {
        let spec = parse("~2.1").unwrap();
        assert_eq!(spec.format_updated("2.2.0"), "~2.2");
    }

    /// 回帰テスト: Node のパーサは比較用バージョンを 3 セグメントへ 0 埋め
    /// 正規化する (`~1` → `version = "1.0.0"`) ため、セグメント数を `version` から
    /// 数えると Node だけ保持が効かず `~1` → `~2.5.3` になっていた。
    /// これは major 幅 (`>=1.0.0 <2.0.0`) から minor 幅 (`>=2.5.3 <2.6.0`) への
    /// 実害のある縮小。セグメント数は生表記 (`raw`) から数える。
    #[test]
    fn test_format_updated_tilde_preserves_raw_segment_count() {
        for (input, new_version, expected) in [
            ("~1", "2.5.3", "~2"),
            ("~10.3", "13.0.6", "~13.0"),
            ("~1.2.3", "1.8.9", "~1.8.9"),
            // 更新先が短い場合は 0 埋めして幅を保つ
            ("~1.2.3", "2.0", "~2.0.0"),
        ] {
            let spec = parse(input).unwrap();
            assert_eq!(
                spec.format_updated(new_version),
                expected,
                "input={} new={}",
                input,
                new_version
            );
        }
    }

    /// プレリリース / ビルドメタデータ付きの更新先は切り詰めず完全版を使う。
    #[test]
    fn test_format_updated_tilde_partial_keeps_prerelease() {
        let spec = parse("~2.1").unwrap();
        assert_eq!(spec.format_updated("3.0.0-rc.1"), "~3.0.0-rc.1");
    }

    /// comparator set に埋め込まれた tilde もセグメント数を保つ。
    /// 単体の `~1` は Tilde 経路で保護されるのに、`<2.0.0` が付いて Range になった
    /// 途端に完全版へ展開されると許容幅が `<2.0.0` から `<1.10.0` へ黙って縮む
    #[test]
    fn test_format_updated_tilde_in_comparator_set_keeps_segment_count() {
        for (input, new_version, expected) in [
            ("~1 <2.0.0", "1.9.3", "~1 <2.0.0"),
            ("~1.2 <2.0.0", "1.9.3", "~1.9 <2.0.0"),
            ("~1.2.3 <2.0.0", "1.8.9", "~1.8.9 <2.0.0"),
        ] {
            let spec = parse(input).unwrap_or_else(|| panic!("{input}"));
            assert_eq!(spec.kind, VersionSpecKind::Range, "input={input}");
            assert_eq!(
                spec.format_updated(new_version),
                expected,
                "input={input} new={new_version}"
            );
        }
    }

    #[test]
    fn test_format_updated_wildcard_x() {
        let spec = parse("1.x").unwrap();
        assert_eq!(spec.format_updated("2.3.4"), "2.x");
    }

    #[test]
    fn test_format_updated_wildcard_minor() {
        let spec = parse("1.2.*").unwrap();
        assert_eq!(spec.format_updated("2.3.4"), "2.3.*");
    }

    #[test]
    fn test_format_updated_wildcard_v_prefix() {
        let spec = parse("v1.*").unwrap();
        assert_eq!(spec.format_updated("2.3.4"), "v2.*");
    }

    #[test]
    fn test_language() {
        assert_eq!(NodeVersionParser.language(), Language::Node);
    }

    /// v接頭辞付き完全バージョンが Exact として分類される
    #[test]
    fn test_parse_v_prefix_exact() {
        let spec = parse("v1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Exact);
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.raw, "v1.2.3");
    }

    /// v接頭辞付き部分指定が Range として分類される（npm の部分指定扱い）
    #[test]
    fn test_parse_v_prefix_partial() {
        let spec = parse("v1.2").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.version, "1.2.0");
        assert_eq!(spec.raw, "v1.2");
    }

    /// npm エイリアス形式 ("npm:@scope/pkg@^1.0") はパース対象外で None を返す
    #[test]
    fn test_parse_npm_alias() {
        assert!(parse("npm:@scope/pkg@^1.0").is_none());
    }

    /// プロトコル参照 (git://, file:, workspace:*) はパース対象外で None を返す
    #[test]
    fn test_parse_protocol_refs_skipped() {
        assert!(parse("git://github.com/user/repo.git").is_none());
        assert!(parse("file:../local-pkg").is_none());
        assert!(parse("workspace:*").is_none());
    }

    /// v接頭辞付き Exact バージョンの更新フォーマット（v は正規化時に除去される）
    #[test]
    fn test_format_updated_v_prefix_exact() {
        let spec = parse("v1.2.3").unwrap();
        // v接頭辞は normalize_version で除去されるため、更新後は v なしになる
        assert_eq!(spec.format_updated("2.0.0"), "2.0.0");
    }

    // --- エッジケース追加テスト ---

    #[test]
    fn test_parse_equal_with_space() {
        // = 接頭辞とスペース付き
        let spec = parse("= 1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Exact);
        assert_eq!(spec.version, "1.2.3");
        // 接頭辞は演算子の後ろの空白も含めて書かれたとおりに保つ (#166)
        assert_eq!(spec.prefix, Some("= ".to_string()));
        assert_eq!(spec.format_updated("1.2.4"), "= 1.2.4");
    }

    /// 回帰テスト (#166): 演算子の後ろの空白を落とさない。範囲の中の最新にいれば、
    /// 書き換え後の表記が元の表記と一致する (空白だけの違いを更新として報告しない)
    #[test]
    fn operators_keep_the_spaces_written_after_them() {
        for (raw, latest_in_range, expected_after_update, newer) in [
            ("~ 2.1", "2.1.3", "~ 2.2", "2.2.0"),
            ("~> 2.1", "2.1.3", "~> 2.2", "2.2.0"),
            ("^ 1.2.0", "1.2.0", "^ 2.0.0", "2.0.0"),
            (">= 1.0.0", "1.0.0", ">= 2.0.0", "2.0.0"),
            ("= 4", "4.4.3", "= 5", "5.0.1"),
        ] {
            let spec = parse(raw).unwrap();
            assert_eq!(spec.format_updated(latest_in_range), raw, "{raw}");
            assert_eq!(spec.format_updated(newer), expected_after_update, "{raw}");
        }
    }

    #[test]
    fn test_parse_caret_zero_zero_three() {
        // ^0.0.3 は >=0.0.3 <0.0.4 と同値（パッチ固定）
        let spec = parse("^0.0.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Caret);
        assert_eq!(spec.version, "0.0.3");
    }

    #[test]
    fn test_parse_caret_zero() {
        // ^0 は >=0.0.0 <1.0.0 と同値
        let spec = parse("^0").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Caret);
        assert_eq!(spec.version, "0.0.0");
    }

    #[test]
    fn test_parse_tilde_zero() {
        // ~0.0.3 は >=0.0.3 <0.1.0 と同値
        let spec = parse("~0.0.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Tilde);
        assert_eq!(spec.version, "0.0.3");
    }

    #[test]
    fn test_parse_exact_with_build_metadata() {
        // ビルドメタデータ付きバージョンは Exact として分類
        let spec = parse("1.0.0+build").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Exact);
        assert_eq!(spec.version, "1.0.0+build");
    }

    #[test]
    fn test_parse_caret_with_build_metadata() {
        let spec = parse("^1.0.0+build").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Caret);
        assert_eq!(spec.version, "1.0.0+build");
    }

    #[test]
    fn test_parse_caret_with_prerelease_and_build() {
        // node-semver では prerelease + build metadata の組み合わせも有効
        let spec = parse("^1.2.3-rc.1+build123").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Caret);
        assert_eq!(spec.version, "1.2.3-rc.1+build123");
    }

    #[test]
    fn test_parse_exact_with_prerelease_and_build() {
        // prerelease + build metadata 同時指定の固定バージョン
        let spec = parse("1.2.3-beta.1+build").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Exact);
        assert_eq!(spec.version, "1.2.3-beta.1+build");
    }

    #[test]
    fn test_parse_gte_with_prerelease_and_build() {
        let spec = parse(">=1.2.3-alpha.1+meta").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::GreaterOrEqual);
        assert_eq!(spec.version, "1.2.3-alpha.1+meta");
    }

    #[test]
    fn test_parse_tilde_with_prerelease_and_build() {
        let spec = parse("~1.2.3-rc.1+build").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Tilde);
        assert_eq!(spec.version, "1.2.3-rc.1+build");
    }

    #[test]
    fn test_parse_build_metadata_containing_hyphen_is_accepted() {
        // semver 仕様上 build metadata (`+...`) はハイフンを含んでよく、
        // 先頭ゼロの数値識別子も許される。prerelease の先頭ゼロ判定が build 部を
        // 先に見てしまうと、有効な版が丸ごと弾かれて依存が無言で消える
        for raw in ["1.0.0+2024-01", "^1.0.0+2024-01", "~1.0.0+build-01"] {
            let spec = parse(raw).unwrap_or_else(|| panic!("`{raw}` は valid semver"));
            assert!(
                spec.version.contains("+"),
                "`{raw}` の build metadata が保持されるべき: {}",
                spec.version
            );
        }

        // build metadata 単独の先頭ゼロ数値識別子も valid (`1.2.3+00`)
        let spec = parse("1.2.3+00").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Exact);
        assert_eq!(spec.version, "1.2.3+00");
    }

    #[test]
    fn test_parse_rejects_leading_zero_numeric_prerelease_with_build() {
        // prerelease 側の先頭ゼロ数値識別子は build metadata が付いても invalid
        assert!(parse("1.2.3-01").is_none());
        assert!(parse("1.2.3-01+2024-01").is_none());
        assert!(parse("^1.2.3-rc.01+build").is_none());
    }

    #[test]
    fn test_format_updated_caret_prerelease_and_build_to_stable() {
        // prerelease+build から安定版への更新が正しく書き出される
        let spec = parse("^1.2.3-rc.1+build123").unwrap();
        assert_eq!(spec.format_updated("1.2.3"), "^1.2.3");
    }

    #[test]
    fn test_parse_partial_major_only_as_range() {
        // 単一セグメント（例: "2"）は部分指定として Range に分類
        let spec = parse("2").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.version, "2.0.0");
    }

    #[test]
    fn test_parse_gte_with_space() {
        let spec = parse(">= 1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::GreaterOrEqual);
        assert_eq!(spec.version, "1.2.3");
    }

    #[test]
    fn test_parse_tag_next() {
        // dist-tag は更新対象外
        assert!(parse("next").is_none());
    }

    #[test]
    fn test_parse_tag_beta() {
        assert!(parse("beta").is_none());
    }

    #[test]
    fn test_parse_tag_canary() {
        assert!(parse("canary").is_none());
    }

    #[test]
    fn test_parse_equal_v_prefix() {
        // `=v1.2.3` のような `=` + `v` 接頭辞の組み合わせ
        let spec = parse("=v1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Exact);
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.prefix, Some("=".to_string()));
    }

    #[test]
    fn test_parse_gte_v_prefix() {
        // `>=v1.2.3` のような `>=` + `v` 接頭辞の組み合わせ
        let spec = parse(">=v1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::GreaterOrEqual);
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.prefix, Some(">=".to_string()));
    }

    #[test]
    fn test_parse_caret_v_prefix() {
        // `^v1.2.3` のような `^` + `v` 接頭辞の組み合わせ
        let spec = parse("^v1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Caret);
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.prefix, Some("^".to_string()));
    }

    #[test]
    fn test_parse_tilde_v_prefix() {
        // `~v1.2.3` のような `~` + `v` 接頭辞の組み合わせ
        let spec = parse("~v1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Tilde);
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.prefix, Some("~".to_string()));
    }

    #[test]
    fn test_parse_hyphen_range_partial_upper() {
        // npm の hyphen range で右辺が部分指定の場合
        // (`1.2.3 - 2.3` は `>=1.2.3 <2.4.0-0` と同値)
        let spec = parse("1.2.3 - 2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.version, "1.2.3");
    }

    #[test]
    fn test_parse_caret_wildcard() {
        // caret + x-range は Wildcard として認識する (以前は None で無言ドロップしていた)
        let spec = parse("^1.x").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Wildcard);
        assert_eq!(spec.raw, "^1.x");
    }

    #[test]
    fn test_parse_tilde_wildcard() {
        let spec = parse("~1.2.x").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Wildcard);
        assert_eq!(spec.raw, "~1.2.x");
    }

    #[test]
    fn test_parse_caret_wildcard_star() {
        let spec = parse("^1.2.*").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Wildcard);
        assert_eq!(spec.raw, "^1.2.*");
    }

    #[test]
    fn test_format_updated_caret_wildcard() {
        // caret + x-range は演算子とワイルドカードの形を保って更新する
        let spec = parse("^1.x").unwrap();
        assert_eq!(spec.format_updated("2.3.4"), "^2.x");
    }

    #[test]
    fn test_format_updated_tilde_wildcard_minor() {
        let spec = parse("~1.2.x").unwrap();
        assert_eq!(spec.format_updated("2.3.4"), "~2.3.x");
    }

    #[test]
    fn test_format_updated_caret_wildcard_star() {
        let spec = parse("^1.2.*").unwrap();
        assert_eq!(spec.format_updated("2.3.4"), "^2.3.*");
    }

    #[test]
    fn test_parse_caret_plain_still_caret() {
        // ワイルドカードを含まない `^1` は従来どおり Caret のまま (Wildcard にしない)
        let spec = parse("^1").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Caret);
    }

    #[test]
    fn test_parse_caret_fully_floating_wildcard_is_none() {
        // (回帰) `^x` は完全浮動指定なので version="" の Wildcard にせず None を返す
        // (phantom update 防止)
        assert!(parse("^x").is_none());
    }

    #[test]
    fn test_parse_tilde_fully_floating_wildcard_is_none() {
        // (回帰) `~*` も完全浮動指定として更新対象にしない
        assert!(parse("~*").is_none());
        assert!(parse("^x.x").is_none());
    }

    #[test]
    fn test_parse_compound_with_three_comparators() {
        // node-semver では `!=` comparator は無効なので更新対象にしない
        assert!(parse(">=1.0.0 <2.0.0 !=1.5.0").is_none());
    }

    #[test]
    fn test_parse_compound_extra_whitespace() {
        // 演算子の間に複数の空白が含まれた compound range も Range として認識する
        let spec = parse(">=1.0.0    <2.0.0").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.version, "1.0.0");
    }

    #[test]
    fn test_parse_compound_with_spaced_operators() {
        // node-semver の comparator set は演算子とバージョンの間に空白を置ける。
        let spec = parse(">= 1.0.0 < 2.0.0").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.version, "1.0.0");
    }

    #[test]
    fn test_parse_compound_with_bare_partial_lower_bound() {
        // npm の comparator set は bare partial と comparator を空白で結合できる
        // (`1.2 <2.0.0` は `>=1.2.0 <1.3.0 <2.0.0` 相当)。
        let spec = parse("1.2 <2.0.0").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.version, "1.2.0");
    }

    #[test]
    fn test_parse_compound_with_bare_exact_lower_bound() {
        let spec = parse("1.2.3 <2.0.0").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        assert_eq!(spec.version, "1.2.3");
    }

    #[test]
    fn test_parse_caret_zero_zero_partial() {
        // ^0.0 は >=0.0.0 <0.1.0 と同値
        let spec = parse("^0.0").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Caret);
        assert_eq!(spec.version, "0.0.0");
    }

    /// 回帰テスト: ワイルドカード文字 (`x`/`X`/`*`) の後ろに数値セグメントが続く形式は
    /// node-semver が最後の数値を無視するため、depup でもその桁を書き換えない。
    #[test]
    fn test_parse_wildcard_rejects_digit_after_wildcard() {
        assert!(parse("1.x.3").is_none());
        assert!(parse("1.*.3").is_none());
        assert!(parse("v1.X.3").is_none());
    }

    /// 回帰テスト: caret/tilde + ワイルドカードでも、ワイルドカード後の数値は弾く。
    /// `^x.0.0` は major が浮動するため、後続の 0 を元に候補を選ばない。
    #[test]
    fn test_parse_caret_tilde_wildcard_rejects_digit_after_wildcard() {
        assert!(parse("^x.0.0").is_none());
        assert!(parse("~x.1.0").is_none());
        assert!(parse("^1.x.5").is_none());
    }

    /// 回帰テスト: node-semver の hyphen range は両端が裸の version でなければならない。
    /// `^1.0 - 2.0` / `~1.0 - 2.0` / `>=1.0 - 2.0` のような演算子付き端点は node-semver 仕様上
    /// invalid。以前は `has_compound_range` が単純な `contains(" - ")` で判定していたため、
    /// 過受理して `^1.0 - 2.0` を Range として受理してしまい、`format_updated` でレジストリ
    /// 最新版を `^X.Y.Z - 2.0` のような壊れた制約として書き戻す可能性があった
    /// (npm install で構文エラーになる)。
    #[test]
    fn test_parse_rejects_operator_prefixed_hyphen_range() {
        assert!(parse("^1.0 - 2.0").is_none());
        assert!(parse("~1.0 - 2.0").is_none());
        assert!(parse(">=1.0 - 2.0").is_none());
        assert!(parse("<=1.0 - 2.0").is_none());
        assert!(parse("1.0 - ^2.0").is_none());
        assert!(parse("1.0 - ~2.0").is_none());
        assert!(parse("1.0 - >=2.0").is_none());
    }

    /// node-semver の HYPHENRANGE は両端が XRANGEPLAIN なので x-range 端点も valid。
    /// 数値限定で弾いていた頃は該当依存が Skip 行にも出ず無言で消えていた
    #[test]
    fn test_parse_hyphen_range_accepts_x_range_endpoints() {
        for raw in ["1.x - 2.x", "1.2.x - 2.3.x", "1.X - 2.X", "1.* - 2.*"] {
            let spec = parse(raw).unwrap_or_else(|| panic!("`{raw}` は node-semver 上 valid"));
            assert_eq!(spec.kind, VersionSpecKind::Range, "{raw}");
        }

        // 書き換えはワイルドカードの形を保ったまま下限だけ進める
        let spec = parse("1.2.x - 2.3.x").unwrap();
        assert_eq!(spec.format_updated("1.9.3"), "1.9.x - 2.3.x");
    }

    /// x-range 端点を許しても、depup が他経路で弾いている無効形は弾き続ける
    #[test]
    fn test_parse_hyphen_range_still_rejects_invalid_endpoints() {
        // ワイルドカードの後ろに数値セグメント
        assert!(parse("1.x.3 - 2.0.0").is_none());
        assert!(parse("1.0.0 - 2.x.3").is_none());
        // 完全浮動 (数値アンカーなし) は形を保てない
        assert!(parse("* - 2.0.0").is_none());
        assert!(parse("1.0.0 - *").is_none());
    }

    /// 制御テスト: 通常の hyphen range は引き続き Range として受理される
    #[test]
    fn test_parse_hyphen_range_basic_forms_still_work() {
        // 完全 semver 両端
        let spec = parse("1.0.0 - 2.0.0").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        // partial 両端
        let spec = parse("1.0 - 2.0").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        // 右辺 partial (test_parse_hyphen_range_partial_upper との重複だが明示)
        let spec = parse("1.2.3 - 2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        // v 接頭辞
        let spec = parse("v1.0.0 - v2.0.0").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
        // プレリリース付き
        let spec = parse("1.0.0-beta - 2.0.0-rc").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Range);
    }

    #[test]
    fn test_parse_legacy_tilde_greater_operator() {
        let spec = parse("~>1.2.3").unwrap();
        assert_eq!(spec.kind, VersionSpecKind::Tilde);
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.prefix.as_deref(), Some("~>"));
        assert_eq!(spec.format_updated("1.3.0"), "~>1.3.0");
    }
}
