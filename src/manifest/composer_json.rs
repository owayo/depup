//! PHP プロジェクト向けの `composer.json` パーサ。
//!
//! 対応対象:
//! - `require`（本番依存）
//! - `require-dev`（開発依存）
//! - PHP プラットフォームパッケージ（`php`, `ext-*` など）の除外
//! - 更新時のバージョン制約保持

use crate::domain::{Dependency, Language};
use crate::error::ManifestError;
use crate::manifest::ManifestParser;
use crate::manifest::json_sections::replace_string_property_in_top_level_sections;
use crate::parser::get_parser;
use serde_json::{Map, Value};
use std::path::PathBuf;

/// `composer.json` 用パーサ
pub struct ComposerJsonParser;

impl ManifestParser for ComposerJsonParser {
    fn parse(&self, content: &str) -> Result<Vec<Dependency>, ManifestError> {
        let json: Value =
            serde_json::from_str(content).map_err(|e| ManifestError::JsonParseError {
                path: PathBuf::from("composer.json"),
                message: e.to_string(),
            })?;

        let mut dependencies = Vec::new();
        let parser = get_parser(Language::Php);

        // `require`（本番依存）を読む
        if let Some(deps) = json.get("require").and_then(|v| v.as_object()) {
            parse_dependency_object(deps, parser.as_ref(), false, &mut dependencies);
        }

        // `require-dev`（開発依存）を読む
        if let Some(deps) = json.get("require-dev").and_then(|v| v.as_object()) {
            parse_dependency_object(deps, parser.as_ref(), true, &mut dependencies);
        }

        Ok(dependencies)
    }

    fn language(&self) -> Language {
        Language::Php
    }

    fn version_edits(
        &self,
        content: &str,
        updates: &[(&str, &str)],
    ) -> Option<Vec<super::VersionEdits>> {
        let parser = get_parser(Language::Php);
        super::json_sections::version_edits(
            content,
            super::json_sections::top_level_object_section_ranges(content, &DEPENDENCY_SECTIONS),
            updates,
            "composer.json",
            |old, new| format_composer_update(parser.as_ref(), old, new),
        )
    }

    fn update_version(
        &self,
        content: &str,
        package: &str,
        new_version: &str,
    ) -> Result<String, ManifestError> {
        let parser = get_parser(Language::Php);

        // 元の整形を保つため、依存セクション内だけをテキスト置換で更新する
        let (result, updated) = replace_string_property_in_top_level_sections(
            content,
            &DEPENDENCY_SECTIONS,
            package,
            |old| format_composer_update(parser.as_ref(), old, new_version),
        );

        if !updated {
            return Err(ManifestError::InvalidVersionSpec {
                path: PathBuf::from("composer.json"),
                spec: package.to_string(),
                message: "package not found or version could not be updated".to_string(),
            });
        }

        Ok(result)
    }
}

const DEPENDENCY_SECTIONS: [&str; 2] = ["require", "require-dev"];

fn format_composer_update(
    parser: &dyn crate::parser::VersionParser,
    old: &str,
    new: &str,
) -> Option<String> {
    // 末尾の stability flag (@dev 等) は退避し、更新後の制約へ再付与する。
    let (constraint, stability) = split_stability_flag(old);
    let updated = parser.parse(constraint)?.try_format_updated(new)?;
    Some(format!("{updated}{stability}"))
}

/// パッケージ名がプラットフォームパッケージかどうかを返す
fn is_platform_package(name: &str) -> bool {
    // Composer のプラットフォームパッケージはベンダーレス名のみ。
    // `php-amqplib/php-amqplib` のようなベンダー付き名は通常のレジストリパッケージ
    if name.contains('/') {
        return false;
    }
    // composer の `PlatformRepository::PLATFORM_PACKAGE_REGEX` は `i` フラグ付きで、
    // `ArrayLoader::parseLinks` も require キーを `strtolower` してから解決する。
    // よって `"PHP": ">=8.1"` / `"Ext-Mbstring": "^8.0"` は完全に valid な platform 要求。
    // 大小を区別したままだと通常パッケージとして Packagist へ問い合わせ、
    // `vendor/package` 形式でないため InvalidPackageName になり exit code 2 で落ちていた。
    let name = name.to_ascii_lowercase();
    name == "php"
        || name == "hhvm"
        || name.starts_with("php-")
        || name.starts_with("ext-")
        || name.starts_with("lib-")
        || name == "composer"
        || name == "composer-plugin-api"
        || name == "composer-runtime-api"
}

/// 制約末尾の stability flag (`@dev` / `@alpha` / `@beta` / `@RC` / `@stable`) を
/// 制約本体とフラグに分離する。フラグがなければ第 2 要素は空文字列を返す
fn split_stability_flag(constraint: &str) -> (&str, &str) {
    if let Some(at_pos) = constraint.rfind('@') {
        let flag = &constraint[at_pos + 1..];
        if matches!(
            flag.to_ascii_lowercase().as_str(),
            "dev" | "alpha" | "beta" | "rc" | "stable"
        ) {
            return (&constraint[..at_pos], &constraint[at_pos..]);
        }
    }
    (constraint, "")
}

fn parse_dependency_object(
    deps: &Map<String, Value>,
    parser: &dyn crate::parser::VersionParser,
    is_dev: bool,
    output: &mut Vec<Dependency>,
) {
    for (name, version_value) in deps {
        // プラットフォームパッケージは更新対象から除外する
        if is_platform_package(name) {
            continue;
        }

        if let Some(version_str) = version_value.as_str()
            && let Some(spec) = parser.parse(version_str)
        {
            let dep = if is_dev {
                Dependency::development(name.clone(), spec, Language::Php)
            } else {
                Dependency::production(name.clone(), spec, Language::Php)
            };
            output.push(dep);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::VersionSpecKind;

    fn parse(content: &str) -> Result<Vec<Dependency>, ManifestError> {
        ComposerJsonParser.parse(content)
    }

    #[test]
    fn test_parse_simple_require() {
        let content = r#"{
            "require": {
                "monolog/monolog": "^3.0",
                "symfony/console": "~6.0"
            }
        }"#;

        let deps = parse(content).unwrap();
        assert_eq!(deps.len(), 2);

        let monolog = deps.iter().find(|d| d.name == "monolog/monolog").unwrap();
        assert_eq!(monolog.version_spec.kind, VersionSpecKind::Caret);
        assert_eq!(monolog.version_spec.version, "3.0");
        assert!(!monolog.is_dev);

        let console = deps.iter().find(|d| d.name == "symfony/console").unwrap();
        assert_eq!(console.version_spec.kind, VersionSpecKind::Tilde);
    }

    #[test]
    fn test_parse_require_dev() {
        let content = r#"{
            "require-dev": {
                "phpunit/phpunit": "^10.0",
                "phpstan/phpstan": "^1.0"
            }
        }"#;

        let deps = parse(content).unwrap();
        assert_eq!(deps.len(), 2);
        assert!(deps.iter().all(|d| d.is_dev));
    }

    #[test]
    fn test_parse_mixed_dependencies() {
        let content = r#"{
            "require": {
                "laravel/framework": "^10.0"
            },
            "require-dev": {
                "phpunit/phpunit": "^10.0"
            }
        }"#;

        let deps = parse(content).unwrap();
        assert_eq!(deps.len(), 2);

        let laravel = deps.iter().find(|d| d.name == "laravel/framework").unwrap();
        assert!(!laravel.is_dev);

        let phpunit = deps.iter().find(|d| d.name == "phpunit/phpunit").unwrap();
        assert!(phpunit.is_dev);
    }

    #[test]
    fn test_parse_exact_version() {
        let content = r#"{
            "require": {
                "vendor/package": "1.0.0"
            }
        }"#;

        let deps = parse(content).unwrap();
        let pkg = deps.first().unwrap();
        assert_eq!(pkg.version_spec.kind, VersionSpecKind::Exact);
        assert!(pkg.is_pinned());
    }

    #[test]
    fn test_parse_wildcard_version() {
        let content = r#"{
            "require": {
                "vendor/package": "1.2.*"
            }
        }"#;

        let deps = parse(content).unwrap();
        let pkg = deps.first().unwrap();
        assert_eq!(pkg.version_spec.kind, VersionSpecKind::Wildcard);
        assert!(!pkg.is_pinned());
    }

    #[test]
    fn test_parse_range_version() {
        let content = r#"{
            "require": {
                "vendor/package": ">=1.0 <2.0"
            }
        }"#;

        let deps = parse(content).unwrap();
        let pkg = deps.first().unwrap();
        assert_eq!(pkg.version_spec.kind, VersionSpecKind::Range);
    }

    #[test]
    fn test_skip_platform_packages() {
        let content = r#"{
            "require": {
                "php": ">=8.1",
                "hhvm": "^4.0",
                "ext-json": "*",
                "ext-mbstring": "*",
                "lib-curl": ">=7.0",
                "monolog/monolog": "^3.0"
            }
        }"#;

        let deps = parse(content).unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "monolog/monolog");
    }

    #[test]
    fn test_parse_php_vendor_packages_not_treated_as_platform() {
        // 回帰テスト: `php-*` で始まるベンダー付きパッケージ名は platform package ではなく
        // 通常のレジストリパッケージとして解析される (ベンダーレス名のみ除外)
        let content = r#"{
            "require": {
                "php": ">=8.1",
                "php-64bit": ">=8.1",
                "ext-json": "*",
                "php-amqplib/php-amqplib": "^3.0",
                "php-http/discovery": "^1.19"
            }
        }"#;

        let deps = parse(content).unwrap();
        assert_eq!(deps.len(), 2);
        assert!(deps.iter().any(|d| d.name == "php-amqplib/php-amqplib"));
        assert!(deps.iter().any(|d| d.name == "php-http/discovery"));
    }

    #[test]
    fn test_update_version_php_vendor_package() {
        // 回帰テスト: `php-*` ベンダーのパッケージも更新対象になる
        let content = r#"{
  "require": {
    "php-amqplib/php-amqplib": "^3.0"
  }
}"#;

        let result = ComposerJsonParser
            .update_version(content, "php-amqplib/php-amqplib", "3.7.0")
            .unwrap();
        assert!(result.contains(r#""php-amqplib/php-amqplib": "^3.7.0""#));
    }

    #[test]
    fn test_skip_composer_packages() {
        let content = r#"{
            "require": {
                "composer-plugin-api": "^2.0",
                "composer-runtime-api": "^2.0",
                "vendor/package": "^1.0"
            }
        }"#;

        let deps = parse(content).unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "vendor/package");
    }

    #[test]
    fn test_parse_empty_object() {
        let content = "{}";
        let deps = parse(content).unwrap();
        assert!(deps.is_empty());
    }

    #[test]
    fn test_parse_invalid_json() {
        let content = "not json";
        let result = parse(content);
        assert!(result.is_err());
    }

    #[test]
    fn test_update_version_caret() {
        let content = r#"{
  "require": {
    "monolog/monolog": "^3.0"
  }
}"#;

        let result = ComposerJsonParser
            .update_version(content, "monolog/monolog", "3.5.0")
            .unwrap();
        assert!(result.contains("^3.5.0"));
    }

    #[test]
    fn test_update_version_tilde() {
        let content = r#"{
  "require": {
    "symfony/console": "~6.0"
  }
}"#;

        let result = ComposerJsonParser
            .update_version(content, "symfony/console", "6.4.0")
            .unwrap();
        // Composer の `~6.0` は `>=6.0 <7.0`。セグメント数を保って `~6.4` にする
        // (`~6.4.0` にすると上限が `<6.5.0` へ縮まってしまう)
        assert!(result.contains("~6.4"));
        assert!(!result.contains("~6.4.0"));
    }

    #[test]
    fn test_update_version_exact() {
        let content = r#"{
  "require": {
    "vendor/package": "1.0.0"
  }
}"#;

        let result = ComposerJsonParser
            .update_version(content, "vendor/package", "2.0.0")
            .unwrap();
        assert!(result.contains("\"2.0.0\""));
    }

    #[test]
    fn test_update_version_ignores_replace_section() {
        let content = r#"{
  "require": {
    "vendor/package": "^1.0"
  },
  "replace": {
    "vendor/package": "1.0.0"
  }
}"#;

        let result = ComposerJsonParser
            .update_version(content, "vendor/package", "1.2.0")
            .unwrap();
        assert!(result.contains(r#""vendor/package": "^1.2.0""#));
        assert!(result.contains(r#""vendor/package": "1.0.0""#));
    }

    #[test]
    fn test_update_version_wildcard() {
        let content = r#"{
  "require": {
    "vendor/package": "1.2.*"
  }
}"#;

        let result = ComposerJsonParser
            .update_version(content, "vendor/package", "1.3.4")
            .unwrap();
        assert!(result.contains("\"1.3.*\""));
    }

    #[test]
    fn test_update_version_gte() {
        let content = r#"{
  "require": {
    "vendor/package": ">=1.0"
  }
}"#;

        let result = ComposerJsonParser
            .update_version(content, "vendor/package", "2.0")
            .unwrap();
        assert!(result.contains("\">=2.0\""));
    }

    #[test]
    fn test_update_version_range_keeps_upper_bound() {
        let content = r#"{
  "require": {
    "vendor/package": ">=1.0 <2.0"
  }
}"#;

        let result = ComposerJsonParser
            .update_version(content, "vendor/package", "1.9.3")
            .unwrap();
        assert!(result.contains("\">=1.9.3 <2.0\""));
    }

    #[test]
    fn test_update_version_or_constraint_returns_err() {
        let content = r#"{
  "require": {
    "vendor/package": "^1.0 || ^2.0"
  }
}"#;

        let result = ComposerJsonParser.update_version(content, "vendor/package", "2.5.0");
        assert!(result.is_err());
    }

    #[test]
    fn test_update_version_single_pipe_or_constraint_returns_err() {
        let content = r#"{
  "require": {
    "vendor/package": "^1.0 | ^2.0"
  }
}"#;

        let result = ComposerJsonParser.update_version(content, "vendor/package", "2.5.0");
        assert!(result.is_err());
    }

    #[test]
    fn test_update_version_compound_not_equal_constraint_returns_err() {
        let content = r#"{
  "require": {
    "vendor/package": ">=1.0 !=1.5.0 <2.0"
  }
}"#;

        let result = ComposerJsonParser.update_version(content, "vendor/package", "1.9.0");
        assert!(result.is_err());
    }

    #[test]
    fn test_update_version_preserves_stability_flag() {
        // 回帰テスト: `@dev` のような stability flag は更新後も保持される
        let content = r#"{
  "require": {
    "foo/bar": "^1.0@dev"
  }
}"#;

        let result = ComposerJsonParser
            .update_version(content, "foo/bar", "1.5.0")
            .unwrap();
        assert!(result.contains(r#""foo/bar": "^1.5.0@dev""#));
    }

    #[test]
    fn test_update_version_preserves_stability_flag_case() {
        // `@RC` のような大文字フラグも元の表記のまま保持される
        let content = r#"{
  "require": {
    "foo/bar": "~3.0@RC"
  }
}"#;

        let result = ComposerJsonParser
            .update_version(content, "foo/bar", "3.4.0")
            .unwrap();
        assert!(result.contains(r#""foo/bar": "~3.4@RC""#));
    }

    #[test]
    fn test_update_version_not_found() {
        let content = r#"{
  "require": {}
}"#;

        let result = ComposerJsonParser.update_version(content, "nonexistent", "1.0.0");
        assert!(result.is_err());
    }

    #[test]
    fn test_update_version_preserves_key_order() {
        let content = r#"{
  "require": {
    "symfony/console": "^6.0",
    "laravel/framework": "^10.0",
    "monolog/monolog": "^3.0"
  }
}"#;

        let result = ComposerJsonParser
            .update_version(content, "laravel/framework", "10.5.0")
            .unwrap();

        // 元のキー順が維持されることを確認する
        let symfony_pos = result.find("\"symfony/console\"").unwrap();
        let laravel_pos = result.find("\"laravel/framework\"").unwrap();
        let monolog_pos = result.find("\"monolog/monolog\"").unwrap();

        assert!(
            symfony_pos < laravel_pos,
            "symfony should come before laravel"
        );
        assert!(
            laravel_pos < monolog_pos,
            "laravel should come before monolog"
        );
    }

    #[test]
    fn test_update_version_preserves_formatting() {
        let content = r#"{"require": { "vendor/package" : "^1.0" }}"#;
        let result = ComposerJsonParser
            .update_version(content, "vendor/package", "2.0")
            .unwrap();
        assert!(result.contains("\"vendor/package\" : \"^2.0\""));
    }

    #[test]
    fn test_language() {
        assert_eq!(ComposerJsonParser.language(), Language::Php);
    }

    #[test]
    fn test_parse_or_constraint() {
        let content = r#"{
            "require": {
                "vendor/package": "^1.0 || ^2.0"
            }
        }"#;

        let deps = parse(content).unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].version_spec.kind, VersionSpecKind::Range);
    }

    #[test]
    fn test_parse_gte_version() {
        let content = r#"{
            "require": {
                "vendor/package": ">=1.0"
            }
        }"#;

        let deps = parse(content).unwrap();
        let pkg = deps.first().unwrap();
        assert_eq!(pkg.version_spec.kind, VersionSpecKind::GreaterOrEqual);
    }

    // --- Composer 4セグメントバージョンの統合テスト ---

    #[test]
    fn test_parse_four_segment_versions() {
        // composer/semver では `1.0.0.0` のような4セグメントも valid 扱い
        let content = r#"{
            "require": {
                "vendor/exact-four": "1.2.3.4",
                "vendor/caret-four": "^2.0.0.1",
                "vendor/tilde-four": "~3.4.5.6"
            }
        }"#;

        let deps = parse(content).unwrap();
        assert_eq!(deps.len(), 3);

        let exact = deps.iter().find(|d| d.name == "vendor/exact-four").unwrap();
        assert_eq!(exact.version_spec.kind, VersionSpecKind::Exact);
        assert_eq!(exact.version_spec.version, "1.2.3.4");

        let caret = deps.iter().find(|d| d.name == "vendor/caret-four").unwrap();
        assert_eq!(caret.version_spec.kind, VersionSpecKind::Caret);
        assert_eq!(caret.version_spec.version, "2.0.0.1");

        let tilde = deps.iter().find(|d| d.name == "vendor/tilde-four").unwrap();
        assert_eq!(tilde.version_spec.kind, VersionSpecKind::Tilde);
        assert_eq!(tilde.version_spec.version, "3.4.5.6");
    }

    #[test]
    fn test_update_version_four_segment_caret() {
        // 4セグメント caret の更新フォーマットを確認する
        let content = r#"{
  "require": {
    "vendor/package": "^1.0.0.0"
  }
}"#;

        let result = ComposerJsonParser
            .update_version(content, "vendor/package", "1.0.0.1")
            .unwrap();
        assert!(result.contains("^1.0.0.1"));
    }
}
