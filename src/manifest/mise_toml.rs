//! mise の設定ファイル (`mise.toml` / `.mise.toml` / `.config/mise/config.toml`) パーサ
//!
//! `[tools]` セクションだけを解析・更新する。`[settings]` / `[env]` / `[tasks]` /
//! `[alias]` に同名のキーがあっても書き換えない (parse が読む範囲と update が
//! 書き換える範囲を一致させ、誤書き換えを防ぐ)。
//!
//! 対応する記法:
//!
//! ```toml
//! [tools]
//! node = "26.7.0"                                   # 文字列
//! java = { version = "temurin-21", postinstall = "" } # インラインテーブル
//! "npm:prettier" = "3.9.6"                          # クォート付きキー
//! python = ["3.12", "3.13"]                         # 配列 (更新対象外)
//!
//! [tools.terraform]                                 # テーブル形式
//! version = "1.15.0"
//! ```
//!
//! 配列指定は「1 依存 = 1 バージョン = 1 書き換え」モデルに乗らず、どの要素を
//! 更新すべきか決められないため意図的に更新対象から外す (Poetry のマルチ制約
//! 配列と同じ安全側のスキップ)。

use super::ManifestParser;
use super::line_utils::{
    assignment_value_offset, parse_assignment_key_path, parse_toml_section_header,
    quoted_value_span, scan_toml_line_outside_strings, split_line_ending, split_toml_key_path,
    toml_inline_table_end, toml_inline_table_string_literal,
};
use crate::domain::{Dependency, Language};
use crate::error::ManifestError;
use crate::parser::{MiseVersionParser, VersionParser, format_mise_version};
use std::collections::HashMap;
use std::ops::Range;

/// ツール定義を置く TOML セクション名
const TOOLS_SECTION: &str = "tools";

/// inline table / テーブル形式で使うバージョンキー
const VERSION_KEY: &str = "version";

/// inline table / テーブル形式の前方一致キー。
///
/// mise 公式スキーマの `tool_options` は `version` / `path` / `prefix` / `ref` の
/// oneOf。`prefix` は文字列形式の `prefix:26` と同義なので同じ Prefix 指定として
/// 扱い、`path` / `ref` は文字列形式の `path:` / `ref:` と同じく更新対象外にする
/// (同義の 2 記法で挙動が割れないようにする)。
const PREFIX_KEY: &str = "prefix";

/// mise 設定ファイルのパーサ
pub struct MiseTomlParser;

/// TOML の値からバージョン文字列を取り出す。
///
/// - 文字列 → そのまま
/// - inline table / テーブル → `version` キー、無ければ `prefix` キー
/// - 配列やその他 → `None` (更新対象外)
///
/// `prefix` は文字列形式の `prefix:` セレクタへ寄せて返す。こうしておくと
/// `{ prefix = "26" }` と `"prefix:26"` が同じ `VersionSpecKind::Prefix` になり、
/// セグメント数の保持 (`26` → `27`) も 1 箇所の実装で済む。
/// `path` / `ref` しか持たないテーブルは `None` (文字列形式と同じくスキップ)。
fn extract_version_value(value: &toml::Value) -> Option<String> {
    match value {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Table(table) => {
            if let Some(version) = table.get(VERSION_KEY).and_then(|v| v.as_str()) {
                return Some(version.to_string());
            }
            let prefix = table.get(PREFIX_KEY).and_then(|v| v.as_str())?;
            Some(format!("prefix:{prefix}"))
        }
        _ => None,
    }
}

/// 値部分がマルチライン文字列リテラル (`"""..."""` / `'''...'''`) かどうか。
///
/// `node = """26.7.0"""` は TOML として valid だが、区切りが 3 文字あるため
/// 単一行文字列と同じ置換ロジックでは終端を誤認して壊れた TOML を書き戻す。
/// 更新対象から外し (parse 側でも同じ判定で除外する)、report/apply を一致させる。
fn is_multiline_string_value(value_part: &str) -> bool {
    let body = value_part.trim_start();
    body.starts_with("\"\"\"") || body.starts_with("'''")
}

#[cfg(test)]
thread_local! {
    static LINES_SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 見出しや代入を開始できる行と、その先頭のバイト位置。inline table なら終端も返す。
/// 配列・inline table・複数行文字列の途中にある行は別のツール宣言として読まない。
fn declaration_lines(content: &str) -> impl Iterator<Item = (usize, &str, Option<usize>)> {
    let mut offset = 0;
    let mut skip_until = 0;
    let mut depth = 0usize;
    let mut multiline: Option<&str> = None;
    content.split_inclusive('\n').filter_map(move |raw| {
        #[cfg(test)]
        LINES_SCANNED.set(LINES_SCANNED.get() + 1);
        let start = offset;
        offset += raw.len();
        if start < skip_until {
            return None;
        }
        let (line, _) = split_line_ending(raw);
        let continued = multiline.is_some() || depth > 0;
        // 表の先頭行で複数行文字列が始まる場合も、表全体の終端を先に確かめる。
        if !continued
            && line.contains('{')
            && let Some(open) = assignment_value_offset(line)
            && let Some(end) = toml_inline_table_end(content, start + open)
        {
            skip_until = end;
            return Some((start, line, Some(end)));
        }
        let syntax = match multiline {
            Some(delim) => line.split_once(delim)?.1,
            None => line,
        };
        multiline = scan_toml_line_outside_strings(syntax, |_, ch| match ch {
            '{' | '[' => depth += 1,
            '}' | ']' => depth = depth.saturating_sub(1),
            _ => {}
        });
        (!continued).then_some((start, line, None))
    })
}

/// 直下の version を優先し、無ければ prefix を使う。三重引用符は表全体が
/// 1 行で閉じる場合だけ、その内側を書き換えられる (#98, #172, #380)。
fn inline_version_span(
    content: &str,
    open: usize,
    end: usize,
    line_end: usize,
) -> Option<Range<usize>> {
    let (start, value_end) = toml_inline_table_string_literal(content, open, end, VERSION_KEY)
        .or_else(|| toml_inline_table_string_literal(content, open, end, PREFIX_KEY))?;
    let width = if is_multiline_string_value(&content[start..]) {
        if end > line_end {
            return None;
        }
        3
    } else {
        1
    };
    Some(start + width..value_end - width)
}

/// ツールごとに引用符の内側のバイト範囲を記録する。報告と書き込みで同じ表を使い、
/// 書き換えられない version も None として残して prefix への代替を防ぐ (#430)。
fn locate_tool_values(content: &str) -> HashMap<String, Option<Range<usize>>> {
    let mut values = HashMap::new();
    let mut section = Some(Vec::new());

    for (start, line, inline_end) in declaration_lines(content) {
        if let Some(header) = parse_toml_section_header(line) {
            section = split_toml_key_path(header);
            continue;
        }
        let Some((keys, offset)) = parse_assignment_key_path(line) else {
            continue;
        };
        let (name, field) = match (section.as_deref(), keys.as_slice()) {
            // tools.node = ... または [tools] の node = ...
            (Some([]), [root, name]) | (Some([root]), [name]) if root == TOOLS_SECTION => {
                (name, None)
            }
            // dotted key と [tools.node] の version = ...
            (Some([]), [root, name, key])
            | (Some([root]), [name, key])
            | (Some([root, name]), [key])
                if root == TOOLS_SECTION && key == VERSION_KEY =>
            {
                (name, Some(VERSION_KEY))
            }
            (Some([root, name]), [key]) if root == TOOLS_SECTION && key == PREFIX_KEY => {
                (name, Some(PREFIX_KEY))
            }
            _ => continue,
        };

        let value = &line[offset..];
        let span = if field.is_none()
            && let Some(end) = inline_end
        {
            inline_version_span(content, start + offset, end, start + line.len())
        } else if is_multiline_string_value(value) {
            None
        } else {
            quoted_value_span(line, offset).map(|(a, b)| start + a..start + b)
        };
        if field == Some(PREFIX_KEY) {
            values.entry(name.clone()).or_insert(span);
        } else {
            values.insert(name.clone(), span);
        }
    }
    values
}

impl ManifestParser for MiseTomlParser {
    fn parse(&self, content: &str) -> Result<Vec<Dependency>, ManifestError> {
        let parsed: toml::Value =
            toml::from_str(content).map_err(|e| ManifestError::TomlParseError {
                path: std::path::PathBuf::from(Language::Mise.manifest_filename()),
                message: e.to_string(),
            })?;

        let Some(tools) = parsed.get(TOOLS_SECTION).and_then(|v| v.as_table()) else {
            return Ok(Vec::new());
        };

        let locations = locate_tool_values(content);
        let parser = MiseVersionParser;
        let mut dependencies = Vec::new();
        for (name, value) in tools {
            let name = name.trim();
            if name.is_empty() || !matches!(locations.get(name), Some(Some(_))) {
                continue;
            }
            let Some(version_str) = extract_version_value(value) else {
                // 配列指定 (複数バージョン) や path / ref 指定のテーブルは更新対象外
                continue;
            };
            let Some(spec) = parser.parse(&version_str) else {
                // latest / lts / ref: / path: / sub-N: などバージョンでない指定
                continue;
            };
            dependencies.push(Dependency::production(name, spec, Language::Mise));
        }

        // TOML のテーブルは順序を保持しないため、表示順を安定させる
        dependencies.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(dependencies)
    }

    fn language(&self) -> Language {
        Language::Mise
    }

    fn update_version(
        &self,
        content: &str,
        package: &str,
        new_version: &str,
    ) -> Result<String, ManifestError> {
        let error = |message: String| ManifestError::InvalidVersionSpec {
            path: std::path::PathBuf::from(Language::Mise.manifest_filename()),
            spec: new_version.to_string(),
            message,
        };

        let span = locate_tool_values(content)
            .remove(package)
            .ok_or_else(|| error(format!("tool '{package}' not found in [tools] section")))?
            .ok_or_else(|| {
                error(format!(
                    "tool '{package}' version is not a single-line string in [tools] section"
                ))
            })?;
        let formatted = format_mise_version(&content[span.clone()], new_version);
        Ok(format!(
            "{}{formatted}{}",
            &content[..span.start],
            &content[span.end..]
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::VersionSpecKind;

    #[test]
    fn quoted_multiline_markers_do_not_hide_tools() {
        for description in [
            r#""Ain't got '''""#,
            r#"'see """ marker'"#,
            r##""escaped \"#'''""##,
        ] {
            for newline in ["\n", "\r\n"] {
                let content = format!(
                    "description = {description}{newline}[tools]{newline}node = '26.7.0'{newline}"
                );
                let deps = MiseTomlParser.parse(&content).unwrap();
                assert_eq!(deps.len(), 1, "{content}");
                assert_eq!(deps[0].name, "node");
                assert_eq!(
                    MiseTomlParser
                        .update_version(&content, "node", "27.0.0")
                        .unwrap(),
                    content.replace("26.7.0", "27.0.0")
                );
            }
        }
    }
    fn parse(content: &str) -> Vec<Dependency> {
        MiseTomlParser.parse(content).unwrap()
    }

    #[test]
    fn parse_scans_each_line_once_for_all_tools() {
        use std::fmt::Write;

        for count in [10, 100, 500] {
            let mut content = String::from("[tools]\n");
            for i in (0..count).rev() {
                writeln!(content, "tool{i:04} = \"1.0.{i}\"").unwrap();
            }
            let before = LINES_SCANNED.get();
            let deps = parse(&content);
            assert_eq!(LINES_SCANNED.get() - before, count + 1);
            assert_eq!(deps.len(), count);
            for (i, dep) in deps.iter().enumerate() {
                assert_eq!(dep.name, format!("tool{i:04}"));
                assert_eq!(dep.version(), format!("1.0.{i}"));
            }
        }
    }

    #[test]
    fn only_declared_tools_are_updated_across_mixed_forms() {
        let content = concat!(
            "# 使用ツール\r\n",
            "\"tools\" . 'npm:pkg.name' . \"version\" = '1.2.3' # keep\r\n",
            "tools.go = { postinstall = '''\r\n",
            "[tools.node]\r\n",
            "version = '9.9.9'\r\n",
            "''',\r\n",
            "    prefix = '1', \"version\" = '1.23.4',\r\n",
            "}\r\n",
            "[tools.node]\r\n",
            "prefix = '22'\r\n",
            "version = '22.1.0' # current\r\n",
            "[tools.python]\r\n",
            "version = '3.12.4'\r\n",
            "prefix = '3.12'",
        );
        let deps = parse(content);
        let expected = [
            ("go", "1.23.4"),
            ("node", "22.1.0"),
            ("npm:pkg.name", "1.2.3"),
            ("python", "3.12.4"),
        ];
        assert_eq!(deps.len(), expected.len());
        for (dep, (name, old)) in deps.iter().zip(expected) {
            assert_eq!(dep.name, name);
            assert_eq!(dep.version(), old);
            let updated = MiseTomlParser
                .update_version(content, name, "27.2.1")
                .unwrap();
            assert_eq!(updated, content.replace(old, "27.2.1"));
        }
    }

    #[test]
    fn a_quoted_dot_is_part_of_the_tool_name() {
        let content = concat!(
            "[tools]\n",
            "node.version = '22.1.0'\n",
            "extra = {\n",
            "  version = '2.3.4',\n",
            "  node = '9.9.9',\n",
            "}\n",
            "'node.version' = '1.2.3' # literal",
        );
        assert_eq!(parse(content).len(), 3);
        for (name, old) in [("node", "22.1.0"), ("node.version", "1.2.3")] {
            let updated = MiseTomlParser
                .update_version(content, name, "27.1.0")
                .unwrap();
            assert_eq!(updated, content.replace(old, "27.1.0"));
        }
    }

    #[test]
    fn unwritable_version_does_not_fall_back_to_prefix() {
        for content in [
            "[tools.node]\nprefix = '22'\nversion = '''22.1.0'''\n",
            "[tools]\nnode = {\n prefix = '22',\n version = '''22.1.0''',\n}\n",
        ] {
            assert!(parse(content).is_empty());
            assert!(
                MiseTomlParser
                    .update_version(content, "node", "23.0.0")
                    .is_err()
            );
        }
    }

    /// 回帰テスト (#172): 1 行の inline table でも、引用符付きの `version` のキーと、前の文字列が
    /// `version=` で終わるときの本物の `version` を、TOML として探して書き換える
    #[test]
    fn single_line_inline_tables_find_the_version_key_like_toml() {
        let content = "[tools]\nnode = { \"version\" = \"22.0.0\" }\ngo = { postinstall = \"echo version=\", version = \"1.22.0\" }\npython = { prefix = '3.12' }\n";
        let deps = parse(content);
        assert_eq!(deps.len(), 3, "{deps:?}");
        for (tool, old, new) in [
            ("node", "\"22.0.0\"", "22.5.0"),
            ("go", "\"1.22.0\"", "1.23.0"),
            ("python", "'3.12'", "3.13.1"),
        ] {
            let updated = MiseTomlParser
                .update_version(content, tool, new)
                .unwrap_or_else(|error| panic!("{tool}: {error}"));
            let quote = &old[..1];
            let expected_value = if tool == "python" { "3.13" } else { new };
            assert_eq!(
                updated,
                content.replace(old, &format!("{quote}{expected_value}{quote}")),
                "{tool}"
            );
        }
    }

    #[test]
    fn test_parse_simple_tools() {
        let content = r#"
[tools]
node = "26.7.0"
pnpm = "11.23.0"
"#;
        let deps = parse(content);
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "node");
        assert_eq!(deps[0].version(), "26.7.0");
        assert_eq!(deps[0].language, Language::Mise);
        assert_eq!(deps[1].name, "pnpm");
    }

    #[test]
    fn test_parse_inline_table() {
        let content = r#"
[tools]
java = { version = "temurin-21.0.5", postinstall = "echo hi" }
"#;
        let deps = parse(content);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].version(), "21.0.5");
        assert_eq!(deps[0].version_spec.prefix.as_deref(), Some("temurin-"));
    }

    #[test]
    fn test_parse_table_form() {
        let content = r#"
[tools.terraform]
version = "1.15.0"
"#;
        let deps = parse(content);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "terraform");
        assert_eq!(deps[0].version(), "1.15.0");
    }

    #[test]
    fn test_parse_quoted_backend_key() {
        let content = r#"
[tools]
"npm:prettier" = "3.9.6"
"cargo:ripgrep" = "14.1.1"
"#;
        let deps = parse(content);
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "cargo:ripgrep");
        assert_eq!(deps[1].name, "npm:prettier");
    }

    #[test]
    fn test_parse_skips_arrays_and_floating() {
        let content = r#"
[tools]
python = ["3.12", "3.13"]
gh = "latest"
erlang = "ref:master"
shfmt = "path:./shfmt"
node = "sub-2:lts"
terraform = "1.15.0"
"#;
        let deps = parse(content);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "terraform");
    }

    #[test]
    fn test_parse_partial_version_is_prefix() {
        let content = r#"
[tools]
node = "26"
python = "3.13"
"#;
        let deps = parse(content);
        assert_eq!(deps[0].version_spec.kind, VersionSpecKind::Prefix);
        assert_eq!(deps[1].version_spec.kind, VersionSpecKind::Prefix);
    }

    #[test]
    fn test_parse_without_tools_section() {
        let content = r#"
[settings]
minimum_release_age = "7d"
"#;
        assert!(parse(content).is_empty());
    }

    /// Issue #98: 複数行に分けた inline table のツールも書き換える。以前は値の 1 行目しか見ず、
    /// `version is not a single-line string` で失敗していた。
    #[test]
    fn multiline_inline_table_is_updated() {
        let content = "[tools]\nshellcheck = {\n  version = \"0.10.0\",\n  os = [\"linux\"],\n}\nnode = \"24\"\n";
        let tools = parse(content);
        assert!(tools.iter().any(|tool| tool.name == "shellcheck"));
        let updated = MiseTomlParser
            .update_version(content, "shellcheck", "0.11.0")
            .unwrap();
        assert_eq!(updated, content.replace("0.10.0", "0.11.0"));
        // 複数行の文字列 (postinstall のコマンドなど) を含んでいてもよい。後のツールも読める
        let content = "[tools]\npython = {\n  version = \"3.13\",\n  postinstall = \"\"\"\npip install -U pip # }\n\"\"\",\n}\nnode = \"24\"\n";
        let names: Vec<_> = parse(content).into_iter().map(|tool| tool.name).collect();
        assert_eq!(names, ["node", "python"]);
        let updated = MiseTomlParser
            .update_version(content, "python", "3.14")
            .unwrap();
        assert_eq!(updated, content.replace("\"3.13\"", "\"3.14\""));
    }

    /// 複数行の inline table でも、直下の `version` / `prefix` が単一行の文字列でなければ、
    /// 書き換えられないので報告もしない (report/apply の整合)。
    #[test]
    fn multiline_inline_table_without_a_writable_version_is_not_reported() {
        let content =
            "[tools]\nshellcheck = {\n  version = \"\"\"0.10.0\"\"\",\n}\nnode = \"24\"\n";
        let names: Vec<_> = parse(content).into_iter().map(|tool| tool.name).collect();
        assert_eq!(names, ["node"]);
        assert!(
            MiseTomlParser
                .update_version(content, "shellcheck", "0.11.0")
                .is_err()
        );
    }

    #[test]
    fn inline_table_triple_quotes_preserve_delimiters_and_other_options() {
        for quote in ["\"\"\"", "'''"] {
            let content = format!(
                "[tools]\r\nnode = {{ version = {quote}26.7.0{quote}, os = ['linux'] }} # keep\r\n"
            );
            assert_eq!(parse(&content)[0].version(), "26.7.0");
            let updated = MiseTomlParser
                .update_version(&content, "node", "26.8.1")
                .unwrap();
            assert_eq!(updated, content.replace("26.7.0", "26.8.1"));
            assert_eq!(parse(&updated)[0].version(), "26.8.1");
        }
    }

    #[test]
    fn test_update_simple() {
        let content = "[tools]\nnode = \"26.7.0\"\npnpm = \"11.23.0\"\n";
        let updated = MiseTomlParser
            .update_version(content, "node", "26.8.1")
            .unwrap();
        assert_eq!(updated, "[tools]\nnode = \"26.8.1\"\npnpm = \"11.23.0\"\n");
    }

    /// 回帰: dotted key (`node.version = "..."`) は toml クレートが inline table と
    /// 同じ構造へ畳むため parse が依存として surface する。書き換え側が対応して
    /// いないと「更新あり」と報告した後に書き込みが失敗する。
    #[test]
    fn test_update_dotted_key() {
        let content = "[tools]\nnode.version = \"26.7.0\"\n";
        let updated = MiseTomlParser
            .update_version(content, "node", "26.8.1")
            .unwrap();
        assert_eq!(updated, "[tools]\nnode.version = \"26.8.1\"\n");
    }

    #[test]
    fn test_update_quoted_dotted_key() {
        let content = "[tools]\n\"npm:prettier\".version = \"3.9.0\"\n";
        let updated = MiseTomlParser
            .update_version(content, "npm:prettier", "3.9.6")
            .unwrap();
        assert_eq!(updated, "[tools]\n\"npm:prettier\".version = \"3.9.6\"\n");
    }

    /// 回帰: `:` を含むツール名はテーブルヘッダでクォートが必須なので、
    /// 素朴な文字列比較 (`tools.npm:prettier`) ではセクションが一致しない
    #[test]
    fn test_update_quoted_table_section() {
        let content = "[tools.\"npm:prettier\"]\nversion = \"3.9.0\"\n";
        let updated = MiseTomlParser
            .update_version(content, "npm:prettier", "3.9.6")
            .unwrap();
        assert_eq!(updated, "[tools.\"npm:prettier\"]\nversion = \"3.9.6\"\n");
    }

    /// 回帰: inline table の別フィールドに `version = "..."` を含む文字列が
    /// あっても、そちらを書き換えない (正規表現の最初の一致を素朴に使うと
    /// コマンド文字列の中身を破壊していた)
    #[test]
    fn test_update_inline_table_ignores_version_inside_other_string() {
        let content = "[tools]\njava = { postinstall = 'echo version = \"do-not-touch\"', version = \"temurin-21.0.5\" }\n";
        let updated = MiseTomlParser
            .update_version(content, "java", "21.0.9")
            .unwrap();
        assert_eq!(
            updated,
            "[tools]\njava = { postinstall = 'echo version = \"do-not-touch\"', version = \"temurin-21.0.9\" }\n"
        );
    }

    /// parse が依存として surface した記法は、必ず update でも書き換えられること
    /// (report と apply が食い違わないことの網羅チェック)
    #[test]
    fn test_every_parsed_form_is_updatable() {
        let manifests = [
            "[tools]\nnode = \"26.7.0\"\n",
            "[tools]\nnode = '26.7.0'\n",
            "[tools]\nnode = \"26\"\n",
            "[tools]\nnode = \"prefix:26\"\n",
            "[tools]\nnode.version = \"26.7.0\"\n",
            "[tools]\nnode = { version = \"26.7.0\", postinstall = \"echo hi\" }\n",
            "[tools]\nnode = { prefix = \"26\" }\n",
            "[tools.node]\nversion = \"26.7.0\"\n",
            "[tools.node]\nprefix = \"26\"\n",
            "[tools]\n\"npm:prettier\" = \"3.9.0\"\n",
            "[tools]\n'npm:prettier' = \"3.9.0\"\n",
            "[tools.\"npm:prettier\"]\nversion = \"3.9.0\"\n",
            "[tools]\njava = \"temurin-21.0.5\"\n",
            // トップレベルの dotted key (`[tools]` ヘッダを書かない等価な TOML)
            "tools.node = \"26.7.0\"\n",
            "tools.\"npm:prettier\" = \"3.9.0\"\n",
            "tools.node.version = \"26.7.0\"\n",
            // タスクスクリプト内の擬似 `[tools]` に釣られず本物を書き換えられること
            "[tasks.a]\nrun = \"\"\"\n[tools]\nnode = \"0.0.1\"\n\"\"\"\n\n[tools]\nnode = \"26.7.0\"\n",
        ];

        for content in manifests {
            let deps = MiseTomlParser.parse(content).unwrap();
            assert!(!deps.is_empty(), "no dependency parsed from: {content}");
            for dep in deps {
                let result = MiseTomlParser.update_version(content, &dep.name, "99.0.0");
                assert!(
                    result.is_ok(),
                    "parsed {} but could not update it in: {content}",
                    dep.name
                );
                let updated = result.unwrap();
                assert_ne!(updated, content, "update was a no-op for: {content}");
            }
        }
    }

    #[test]
    fn test_update_preserves_single_quotes_and_comment() {
        let content = "[tools]\nnode = '26.7.0'  # LTS\n";
        let updated = MiseTomlParser
            .update_version(content, "node", "26.8.1")
            .unwrap();
        assert_eq!(updated, "[tools]\nnode = '26.8.1'  # LTS\n");
    }

    #[test]
    fn test_update_preserves_crlf() {
        let content = "[tools]\r\nnode = \"26.7.0\"\r\npnpm = \"11.23.0\"\r\n";
        let updated = MiseTomlParser
            .update_version(content, "node", "26.8.1")
            .unwrap();
        assert_eq!(
            updated,
            "[tools]\r\nnode = \"26.8.1\"\r\npnpm = \"11.23.0\"\r\n"
        );
    }

    /// judge が渡すのはベンダー接頭辞を落とした数値部 (`21.0.9`)。
    /// 書き戻し側でマニフェスト上の接頭辞を復元する必要がある。
    #[test]
    fn test_update_restores_vendor_prefix_from_manifest() {
        let content = "[tools]\njava = \"temurin-21.0.5\"\n";
        let updated = MiseTomlParser
            .update_version(content, "java", "21.0.9")
            .unwrap();
        assert_eq!(updated, "[tools]\njava = \"temurin-21.0.9\"\n");
    }

    /// 前方一致指定は書き戻しでもセグメント数を保つ (`26` を `27.1.0` で潰さない)
    #[test]
    fn test_update_keeps_prefix_segment_count() {
        let content = "[tools]\nnode = \"26\"\npython = \"3.13\"\n";
        let updated = MiseTomlParser
            .update_version(content, "node", "27.1.0")
            .unwrap();
        assert_eq!(updated, "[tools]\nnode = \"27\"\npython = \"3.13\"\n");

        let updated = MiseTomlParser
            .update_version(&updated, "python", "3.14.7")
            .unwrap();
        assert_eq!(updated, "[tools]\nnode = \"27\"\npython = \"3.14\"\n");
    }

    /// `prefix:` セレクタも書き戻しで保持する
    #[test]
    fn test_update_keeps_prefix_selector() {
        let content = "[tools]\ngo = \"prefix:1.19\"\n";
        let updated = MiseTomlParser
            .update_version(content, "go", "1.24.3")
            .unwrap();
        assert_eq!(updated, "[tools]\ngo = \"prefix:1.24\"\n");
    }

    #[test]
    fn test_update_inline_table_keeps_other_options() {
        let content =
            "[tools]\njava = { version = \"temurin-21.0.5\", postinstall = \"echo hi\" }\n";
        let updated = MiseTomlParser
            .update_version(content, "java", "temurin-21.0.9")
            .unwrap();
        assert_eq!(
            updated,
            "[tools]\njava = { version = \"temurin-21.0.9\", postinstall = \"echo hi\" }\n"
        );
    }

    #[test]
    fn test_update_table_form() {
        let content = "[tools.terraform]\nversion = \"1.15.0\"\n";
        let updated = MiseTomlParser
            .update_version(content, "terraform", "1.16.0")
            .unwrap();
        assert_eq!(updated, "[tools.terraform]\nversion = \"1.16.0\"\n");
    }

    #[test]
    fn test_update_quoted_key() {
        let content = "[tools]\n\"npm:prettier\" = \"3.9.6\"\n";
        let updated = MiseTomlParser
            .update_version(content, "npm:prettier", "3.9.7")
            .unwrap();
        assert_eq!(updated, "[tools]\n\"npm:prettier\" = \"3.9.7\"\n");
    }

    /// `[settings]` や `[env]` に同名キーがあっても書き換えない
    #[test]
    fn test_update_does_not_touch_other_sections() {
        let content = "[env]\nnode = \"do-not-touch\"\n\n[tools]\nnode = \"26.7.0\"\n";
        let updated = MiseTomlParser
            .update_version(content, "node", "26.8.1")
            .unwrap();
        assert_eq!(
            updated,
            "[env]\nnode = \"do-not-touch\"\n\n[tools]\nnode = \"26.8.1\"\n"
        );
    }

    /// キーの前方一致で別ツールを壊さない
    #[test]
    fn test_update_does_not_prefix_match_other_tools() {
        let content = "[tools]\nnode-build = \"5.0.0\"\nnode = \"26.7.0\"\n";
        let updated = MiseTomlParser
            .update_version(content, "node", "26.8.1")
            .unwrap();
        assert_eq!(
            updated,
            "[tools]\nnode-build = \"5.0.0\"\nnode = \"26.8.1\"\n"
        );
    }

    #[test]
    fn test_update_missing_tool_is_error() {
        let content = "[tools]\nnode = \"26.7.0\"\n";
        assert!(
            MiseTomlParser
                .update_version(content, "python", "3.13.0")
                .is_err()
        );
    }

    /// 配列指定は parse でスキップされるが、writer から呼ばれてもファイルを壊さない
    #[test]
    fn test_update_array_value_is_error() {
        let content = "[tools]\npython = [\"3.12\", \"3.13\"]\n";
        assert!(
            MiseTomlParser
                .update_version(content, "python", "3.14.0")
                .is_err()
        );
    }

    /// 回帰: `[tasks]` のマルチライン文字列に書かれたスクリプト内の `[tools]` /
    /// `node = "..."` を掴んでしまい、タスクを壊した上で本物の宣言 (更新対象) を
    /// `updated` ガードで取りこぼしていた
    #[test]
    fn test_update_ignores_tools_inside_task_multiline_string() {
        let content = concat!(
            "[tasks.bootstrap]\n",
            "run = \"\"\"\n",
            "cat > .mise.toml <<EOF\n",
            "[tools]\n",
            "node = \"0.0.1\"\n",
            "EOF\n",
            "\"\"\"\n",
            "\n",
            "[tools]\n",
            "node = \"26.7.0\"\n",
        );

        let deps = parse(content);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].version(), "26.7.0");

        let updated = MiseTomlParser
            .update_version(content, "node", "26.8.1")
            .unwrap();
        // タスクスクリプトは無傷で、本物の宣言だけが更新される
        assert_eq!(
            updated,
            content.replace("node = \"26.7.0\"", "node = \"26.8.1\"")
        );
        assert!(updated.contains("node = \"0.0.1\""));
    }

    /// リテラル文字列 (`'''`) のマルチライン形式も同じく素通しする
    #[test]
    fn test_update_ignores_tools_inside_literal_multiline_string() {
        let content = concat!(
            "[tasks.bootstrap]\n",
            "run = '''\n",
            "[tools]\n",
            "node = \"0.0.1\"\n",
            "'''\n",
            "\n",
            "[tools]\n",
            "node = \"26.7.0\"\n",
        );

        let updated = MiseTomlParser
            .update_version(content, "node", "26.8.1")
            .unwrap();
        assert_eq!(
            updated,
            content.replace("node = \"26.7.0\"", "node = \"26.8.1\"")
        );
        assert!(updated.contains("node = \"0.0.1\""));
    }

    /// コメント内の `"""` はマルチライン文字列の開始ではない
    /// (誤検出すると以降の `[tools]` 全体を素通ししてしまう)
    #[test]
    fn test_update_ignores_multiline_delimiter_inside_comment() {
        let content = "# 例: run = \"\"\"\n[tools]\nnode = \"26.7.0\"\n";

        let deps = parse(content);
        assert_eq!(deps.len(), 1);

        let updated = MiseTomlParser
            .update_version(content, "node", "26.8.1")
            .unwrap();
        assert_eq!(updated, "# 例: run = \"\"\"\n[tools]\nnode = \"26.8.1\"\n");
    }

    /// 回帰: `tools.node = "..."` は `[tools]` + `node = "..."` と等価な有効 TOML。
    /// parse が surface する以上、書き換えられなければ report/apply が矛盾する
    #[test]
    fn test_update_top_level_dotted_key() {
        let content = "tools.node = \"20.0.0\"\n";

        let deps = parse(content);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "node");

        let updated = MiseTomlParser
            .update_version(content, "node", "26.8.1")
            .unwrap();
        assert_eq!(updated, "tools.node = \"26.8.1\"\n");
    }

    #[test]
    fn test_update_top_level_dotted_quoted_key() {
        let content = "tools.\"npm:prettier\" = \"3.9.0\"\n";
        let updated = MiseTomlParser
            .update_version(content, "npm:prettier", "3.9.6")
            .unwrap();
        assert_eq!(updated, "tools.\"npm:prettier\" = \"3.9.6\"\n");
    }

    #[test]
    fn test_update_top_level_dotted_version_key() {
        let content = "tools.node.version = \"20.0.0\"\n";
        let updated = MiseTomlParser
            .update_version(content, "node", "26.8.1")
            .unwrap();
        assert_eq!(updated, "tools.node.version = \"26.8.1\"\n");
    }

    /// セクション配下の `tools.<name>` は別物 (`[settings] tools.node`) なので触らない
    #[test]
    fn test_update_dotted_key_outside_top_level_is_not_matched() {
        let content = "[settings]\ntools.node = \"do-not-touch\"\n";
        assert!(
            MiseTomlParser
                .update_version(content, "node", "26.8.1")
                .is_err()
        );
    }

    /// トップレベルの inline table (`tools = { node = "20" }`) は値の位置を
    /// 特定できないので依存として報告しない (報告すると書き込みが必ず失敗する)
    #[test]
    fn test_parse_skips_top_level_inline_tools_table() {
        let content = "tools = { node = \"20.0.0\" }\n";
        assert!(parse(content).is_empty());
        assert!(
            MiseTomlParser
                .update_version(content, "node", "26.8.1")
                .is_err()
        );
    }

    /// 回帰: `node = """26.7.0"""` は TOML として valid だが、単一行文字列と同じ
    /// 置換をすると `node = "26.8.1""26.7.0"""` になり TOML が壊れる。
    /// 報告も書き込みもしない (安全側のスキップ)
    #[test]
    fn test_multiline_string_value_is_skipped() {
        let content = "[tools]\nnode = \"\"\"26.7.0\"\"\"\n";
        assert!(parse(content).is_empty());
        assert!(
            MiseTomlParser
                .update_version(content, "node", "26.8.1")
                .is_err()
        );

        // 複数行にまたがる形も同様
        let content = "[tools]\nnode = \"\"\"\n26.7.0\n\"\"\"\n";
        assert!(parse(content).is_empty());
        assert!(
            MiseTomlParser
                .update_version(content, "node", "26.8.1")
                .is_err()
        );
    }

    /// mise 公式スキーマの `tool_options` は version / path / prefix / ref の oneOf。
    /// `{ prefix = "26" }` は文字列形式の `"prefix:26"` と同義なので Prefix として
    /// 更新し、セグメント数を保つ
    #[test]
    fn test_parse_and_update_inline_table_prefix_option() {
        let content = "[tools]\nnode = { prefix = \"26\" }\n";

        let deps = parse(content);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].version_spec.kind, VersionSpecKind::Prefix);
        assert_eq!(deps[0].version(), "26");

        let updated = MiseTomlParser
            .update_version(content, "node", "27.1.0")
            .unwrap();
        assert_eq!(updated, "[tools]\nnode = { prefix = \"27\" }\n");
    }

    /// テーブル形式の `prefix` オプションも同じ扱い
    #[test]
    fn test_parse_and_update_table_form_prefix_option() {
        let content = "[tools.node]\nprefix = \"26\"\n";

        let deps = parse(content);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].version_spec.kind, VersionSpecKind::Prefix);

        let updated = MiseTomlParser
            .update_version(content, "node", "27.1.0")
            .unwrap();
        assert_eq!(updated, "[tools.node]\nprefix = \"27\"\n");
    }

    /// `path` / `ref` は文字列形式の `path:` / `ref:` と同じく更新対象外
    #[test]
    fn test_parse_skips_table_option_path_and_ref() {
        let content = concat!(
            "[tools]\n",
            "go = { ref = \"master\" }\n",
            "java = { path = \"/opt/jdk\" }\n",
            "node = \"26.7.0\"\n",
        );
        let deps = parse(content);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "node");
    }

    /// `version` と `prefix` が同居する (スキーマ違反の) テーブルでは、
    /// parse と同じく `version` を優先して書き換える
    #[test]
    fn test_update_inline_table_prefers_version_over_prefix() {
        let content = "[tools]\nnode = { prefix = \"26\", version = \"26.7.0\" }\n";
        let updated = MiseTomlParser
            .update_version(content, "node", "26.8.1")
            .unwrap();
        assert_eq!(
            updated,
            "[tools]\nnode = { prefix = \"26\", version = \"26.8.1\" }\n"
        );
    }

    /// Issue #153: 引用符付きのキーに `]` を含むテーブルヘッダも、別のツールのセクションとして
    /// 読む。以前はヘッダと見ずに `[tools.node]` が続くものとして読み、node の `prefix` の代わりに
    /// ripgrep の `version` を書き換えていた。
    #[test]
    fn test_quoted_header_key_with_brackets_starts_another_tool() {
        let content = concat!(
            "[tools.node]\n",
            "prefix = \"22\"\n",
            "\n",
            "[tools.\"ubi:BurntSushi/ripgrep[exe=rg]\"]\n",
            "version = \"14.1.1\"\n",
        );
        let deps = parse(content);
        let names: Vec<_> = deps
            .iter()
            .map(|dependency| dependency.name.as_str())
            .collect();
        assert_eq!(names, ["node", "ubi:BurntSushi/ripgrep[exe=rg]"]);

        let updated = MiseTomlParser
            .update_version(content, "node", "26.13.1")
            .unwrap();
        assert_eq!(
            updated,
            content.replace("prefix = \"22\"", "prefix = \"26\"")
        );
        let updated = MiseTomlParser
            .update_version(content, "ubi:BurntSushi/ripgrep[exe=rg]", "14.2.0")
            .unwrap();
        assert_eq!(
            updated,
            content.replace("version = \"14.1.1\"", "version = \"14.2.0\"")
        );
    }

    #[test]
    fn test_language() {
        assert_eq!(MiseTomlParser.language(), Language::Mise);
    }
}
