use std::borrow::Cow;

fn find_json_string_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some(i),
            // エスケープされた引用符やバックスラッシュを区切りとして読まない。
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
    None
}

fn skip_json_ws(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    index
}

fn find_matching_json_object_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i = find_json_string_end(bytes, i)? + 1;
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// オブジェクト本文の直下にあるキー（引用符込み）と値の開始位置を返す。
/// オブジェクトと配列の両方を追跡し、文字列内の括弧は構造として扱わない。
fn direct_child_properties(
    content: &str,
    start: usize,
    end: usize,
) -> impl Iterator<Item = (&str, usize)> {
    let bytes = content.as_bytes();
    let end = end.min(bytes.len());
    let mut depth = 0usize;
    let mut i = start;

    // 呼び出し側が使うプロパティを順に返し、全キーを一時 Vec へ集めない。
    std::iter::from_fn(move || {
        while i < end {
            match bytes[i] {
                b'"' => {
                    let string_start = i;
                    let Some(string_end) = find_json_string_end(bytes, i).filter(|&pos| pos < end)
                    else {
                        i = end;
                        return None;
                    };
                    i = string_end + 1;
                    if depth == 0 {
                        let mut j = skip_json_ws(bytes, i);
                        if j < end && bytes[j] == b':' {
                            j = skip_json_ws(bytes, j + 1);
                            if j < end {
                                return Some((&content[string_start..=string_end], j));
                            }
                        }
                    }
                }
                b'{' | b'[' => {
                    depth += 1;
                    i += 1;
                }
                b'}' | b']' => {
                    depth = depth.saturating_sub(1);
                    i += 1;
                }
                _ => i += 1,
            }
        }
        None
    })
}

/// 親オブジェクトの直下から、条件に合うキーとオブジェクト本文の範囲を返す。
pub(super) fn child_object_sections(
    content: &str,
    (start, end): (usize, usize),
    select: impl Fn(&str) -> bool,
) -> impl Iterator<Item = (Cow<'_, str>, (usize, usize))> {
    let bytes = content.as_bytes();
    let mut cursor = start;
    std::iter::from_fn(move || {
        loop {
            let (raw_key, value_start) = direct_child_properties(content, cursor, end).next()?;
            cursor = value_start;
            if bytes[value_start] != b'{' {
                continue;
            }
            let Some(key) = decode_json_string(raw_key) else {
                continue;
            };
            if !select(&key) {
                continue;
            }
            let object_end = find_matching_json_object_end(bytes, value_start)?;
            if object_end > end {
                return None;
            }
            // 本文は閉じ括弧を探すときに走査済み。次の兄弟はその直後から探す。
            cursor = object_end + 1;
            return Some((key, (value_start + 1, object_end)));
        }
    })
}

pub(super) fn top_level_object_section_ranges(
    content: &str,
    section_names: &[&str],
) -> Vec<(usize, usize)> {
    let Some(range) = root_object_range(content) else {
        return Vec::new();
    };
    child_object_sections(content, range, |key| section_names.contains(&key))
        .map(|(_, body)| body)
        .collect()
}

pub(super) fn root_object_range(content: &str) -> Option<(usize, usize)> {
    let bytes = content.as_bytes();
    let start = skip_json_ws(bytes, 0);
    if bytes.get(start) != Some(&b'{') {
        return None;
    }
    Some((start + 1, find_matching_json_object_end(bytes, start)?))
}

type StringProperty<'a> = (std::ops::Range<usize>, Cow<'a, str>);

/// 検証済みの JSON から、デコードしたキーに一致する直下の文字列リテラルを探す。
/// キーが重複した場合は、一方の値が文字列以外でも書き換え位置を決めない。
pub(crate) fn unique_top_level_string_property<'a>(
    content: &'a str,
    property: &str,
) -> Result<Option<StringProperty<'a>>, ()> {
    let Some((start, end)) = root_object_range(content) else {
        return Ok(None);
    };
    let mut matches = direct_child_properties(content, start, end)
        .filter(|(key, _)| json_key_matches(key, property));
    let Some((_, start)) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(());
    }
    let bytes = content.as_bytes();
    if bytes[start] != b'"' {
        return Ok(None);
    }
    Ok(find_json_string_end(bytes, start).and_then(|end| {
        let range = start..end + 1;
        let value = decode_json_string(&content[range.clone()])?;
        Some((range, value))
    }))
}

pub(crate) fn replace_string_property_in_top_level_sections(
    content: &str,
    section_names: &[&str],
    property_name: &str,
    mut transform: impl FnMut(&str) -> Option<String>,
) -> (String, bool) {
    let ranges = top_level_object_section_ranges(content, section_names);
    replace_string_property_in_ranges(content, ranges, property_name, &mut transform)
}

/// JSON 文字列リテラル (引用符込み) をデコードする
fn decode_json_string(raw: &str) -> Option<Cow<'_, str>> {
    // 通常のキーと値は入力を借用し、エスケープの展開が要る場合だけ所有する。
    // どちらも serde_json に検証させ、不正なエスケープや制御文字は受理しない。
    #[derive(serde::Deserialize)]
    struct JsonString<'a>(#[serde(borrow)] Cow<'a, str>);

    serde_json::from_str::<JsonString<'_>>(raw)
        .ok()
        .map(|value| value.0)
}

/// 引用符を含むキーのうち、エスケープのない別名はデコードせずに除く。
/// 綴りが一致しても不正な制御文字などがないかは serde_json で検証する。
fn json_key_matches(raw: &str, name: &str) -> bool {
    let inner = &raw[1..raw.len() - 1];
    (inner == name || inner.contains('\\')) && decode_json_string(raw).as_deref() == Some(name)
}

/// 文字列を JSON 文字列リテラル (引用符込み) へエンコードする
fn encode_json_string(value: &str) -> Option<String> {
    serde_json::to_string(value).ok()
}

/// 対象のセクションを一度たどり、選んだキーの直下の文字列値だけを渡す。
fn visit_strings(
    content: &str,
    ranges: Vec<(usize, usize)>,
    select: impl Fn(&str) -> Option<usize>,
    mut visit: impl FnMut(usize, std::ops::Range<usize>, &str),
) {
    let bytes = content.as_bytes();
    for (start, end) in ranges {
        for (raw_key, value_start) in direct_child_properties(content, start, end) {
            if bytes[value_start] == b'"'
                && let Some(index) = select(raw_key)
                && let Some(value_end) = find_json_string_end(bytes, value_start)
                && value_end < end
                && let Some(old_value) = decode_json_string(&content[value_start..=value_end])
            {
                visit(index, value_start..value_end + 1, &old_value);
            }
        }
    }
}

pub(super) fn version_edits(
    content: &str,
    ranges: Vec<(usize, usize)>,
    updates: &[(&str, &str)],
    file: &str,
    transform: impl Fn(&str, &str) -> Option<String>,
) -> Option<Vec<super::VersionEdits>> {
    let mut indexes = std::collections::HashMap::with_capacity(updates.len());
    for (index, &(name, _)) in updates.iter().enumerate() {
        if indexes.insert(name, index).is_some() {
            return None;
        }
    }
    let mut edits = vec![Vec::new(); updates.len()];
    visit_strings(
        content,
        ranges,
        |raw| {
            let key = &raw[1..raw.len() - 1];
            if !key.contains('\\') && !indexes.contains_key(key) {
                return None;
            }
            indexes.get(decode_json_string(raw)?.as_ref()).copied()
        },
        |index, range, old| {
            if let Some(updated) = transform(old, updates[index].1)
                && let Some(encoded) = encode_json_string(&updated)
            {
                edits[index].push((range, encoded));
            }
        },
    );
    Some(
        edits
            .into_iter()
            .zip(updates)
            .map(|(edits, &(name, _))| {
                if edits.is_empty() {
                    Err(crate::error::ManifestError::InvalidVersionSpec {
                        path: file.into(),
                        spec: name.into(),
                        message: "package not found or version could not be updated".into(),
                    })
                } else {
                    Ok(edits)
                }
            })
            .collect(),
    )
}

pub(crate) fn replace_string_property_in_ranges(
    content: &str,
    ranges: Vec<(usize, usize)>,
    property_name: &str,
    transform: &mut impl FnMut(&str) -> Option<String>,
) -> (String, bool) {
    let mut replacements = Vec::new();
    visit_strings(
        content,
        ranges,
        |key| json_key_matches(key, property_name).then_some(0),
        |_, range, old| {
            if let Some(updated) = transform(old)
                && let Some(encoded) = encode_json_string(&updated)
            {
                replacements.push((range.start, range.end, encoded));
            }
        },
    );

    // 元の byte offset がずれないよう、ファイルの後方から値だけを差し替える。
    replacements.sort_by_key(|(start, _, _)| *start);
    let updated = !replacements.is_empty();
    let mut result = content.to_string();
    for (start, end, encoded) in replacements.into_iter().rev() {
        result.replace_range(start..end, &encoded);
    }
    (result, updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{
        ManifestParser, composer_json::ComposerJsonParser, package_json::PackageJsonParser,
    };

    #[test]
    fn test_escaped_section_names_are_updatable() {
        let cases: &[(&dyn ManifestParser, &str, &str)] = &[
            (
                &PackageJsonParser,
                r#"{"depend\u0065ncies":{"foo":"^1.0.0"}}"#,
                "foo",
            ),
            (
                &PackageJsonParser,
                r#"{"devDepend\u0065ncies":{"foo":"^1.0.0"}}"#,
                "foo",
            ),
            (
                &PackageJsonParser,
                r#"{"catal\u006fg":{"foo":"^1.0.0"}}"#,
                "foo",
            ),
            (
                &PackageJsonParser,
                r#"{"catal\u006fgs":{"default":{"foo":"^1.0.0"}}}"#,
                "foo",
            ),
            (
                &PackageJsonParser,
                r#"{"worksp\u0061ces":{"catal\u006fg":{"foo":"^1.0.0"}}}"#,
                "foo",
            ),
            (
                &PackageJsonParser,
                r#"{"worksp\u0061ces":{"catal\u006fgs":{"default":{"foo":"^1.0.0"}}}}"#,
                "foo",
            ),
            (
                &ComposerJsonParser,
                r#"{"requ\u0069re":{"vendor/foo":"^1.0.0"}}"#,
                "vendor/foo",
            ),
            (
                &ComposerJsonParser,
                r#"{"requ\u0069re-dev":{"vendor/foo":"^1.0.0"}}"#,
                "vendor/foo",
            ),
        ];
        for &(parser, content, package) in cases {
            let deps = parser.parse(content).unwrap();
            assert_eq!(deps.len(), 1, "{content}");
            let updated = parser.update_version(content, package, "2.0.0").unwrap();
            assert_eq!(updated, content.replace("^1.0.0", "^2.0.0"));
            assert_eq!(parser.parse(&updated).unwrap()[0].version(), "2.0.0");
        }
    }

    #[test]
    fn test_replacement_leaves_nested_non_dependency_values_untouched() {
        let cases: &[(&dyn ManifestParser, &str, &str)] = &[
            (
                &PackageJsonParser,
                r#"{"dependencies":{"foo":"^1.0.0","object":{"foo":"^0.1.0"},"array":[{"foo":"^0.2.0"}]}}"#,
                "foo",
            ),
            (
                &PackageJsonParser,
                r#"{"workspaces":{"catalogs":{"default":{"foo":"^1.0.0","object":{"foo":"^0.1.0"},"array":[{"foo":"^0.2.0"}]}}}}"#,
                "foo",
            ),
            (
                &ComposerJsonParser,
                r#"{"require":{"vendor/foo":"^1.0.0","object":{"vendor/foo":"^0.1.0"},"array":[{"vendor/foo":"^0.2.0"}]}}"#,
                "vendor/foo",
            ),
        ];
        for &(parser, content, package) in cases {
            assert_eq!(parser.parse(content).unwrap().len(), 1);
            let updated = parser.update_version(content, package, "2.0.0").unwrap();
            assert_eq!(updated, content.replace("^1.0.0", "^2.0.0"));

            // 直下に宣言がなければ、ネストした同名キーを更新成功と報告しない。
            let nested_only = content.replace(&format!(r#""{package}":"^1.0.0","#), "");
            assert!(parser.parse(&nested_only).unwrap().is_empty());
            assert!(
                parser
                    .update_version(&nested_only, package, "2.0.0")
                    .is_err()
            );
        }
    }

    #[test]
    fn test_escaped_json_update_preserves_crlf_and_key_spelling() {
        let content = "{\r\n\t\"requ\\u0069re\" : { \"vendor\\/foo\" : \"\\u005e1.0.0\" }\r\n}";
        let updated = ComposerJsonParser
            .update_version(content, "vendor/foo", "2.0.0")
            .unwrap();
        assert_eq!(updated, content.replace(r#""\u005e1.0.0""#, r#""^2.0.0""#));
        assert_eq!(
            ComposerJsonParser.parse(&updated).unwrap()[0].version(),
            "2.0.0"
        );
    }

    #[test]
    fn test_mixed_literals_preserve_transform_order_and_unselected_bytes() {
        let content = concat!(
            "{\r\n",
            r#" "dependencies": {"nested":[{"target":"ignored"}],"target":"\u005e1.0"},"#,
            "\r\n",
            r#" "devDepend\u0065ncies": {"tar\u0067et":"~1.0","other":"unchanged"},"#,
            "\r\n",
            r#" "optionalDependencies": {"target":null},"#,
            "\r\n",
            r#" "overrides": {"target":"^1.0"}"#,
            "\r\n}",
        );
        let mut visited = Vec::new();
        let (updated, changed) = replace_string_property_in_top_level_sections(
            content,
            &["dependencies", "devDependencies", "optionalDependencies"],
            "target",
            |old| {
                visited.push(old.to_string());
                Some(format!("{old}\n\"日本語\"\\"))
            },
        );

        assert!(changed);
        assert_eq!(visited, ["^1.0", "~1.0"]);
        assert_eq!(
            updated,
            content
                .replace(r#""\u005e1.0""#, r#""^1.0\n\"日本語\"\\""#)
                .replace(r#""~1.0""#, r#""~1.0\n\"日本語\"\\""#)
        );
        assert!(serde_json::from_str::<serde_json::Value>(&updated).is_ok());
    }

    #[test]
    fn escaped_keys_are_compared_by_value_even_when_the_raw_spelling_matches() {
        let content = r#"{"dependencies":{"\u0061":"letter","\\u0061":"literal","x\"}\\":"tail"},"devDependencies":{"\\u0061":"dev"}}"#;
        let (updated, changed) = replace_string_property_in_top_level_sections(
            content,
            &["dependencies", "devDependencies"],
            r"\u0061",
            |old| Some(format!("{old}-new")),
        );
        assert!(changed);
        assert_eq!(
            updated,
            content
                .replace("literal", "literal-new")
                .replace("\"dev\"", "\"dev-new\"")
        );
    }

    #[test]
    fn an_unescaped_control_character_cannot_match_a_property_name() {
        let content = "{\"dependencies\":{\"bad\nkey\":\"old\",\"bad\\nkey\":\"escaped\"}}";
        let (updated, changed) = replace_string_property_in_top_level_sections(
            content,
            &["dependencies"],
            "bad\nkey",
            |_| Some("new".to_owned()),
        );
        assert!(changed);
        assert_eq!(updated, content.replace("escaped", "new"));
    }

    #[test]
    fn test_surrogate_pairs_match_without_accepting_invalid_string_literals() {
        let content = r#"{"dependencies":{"\ud83d\ude00":"old","other":"old"}}"#;
        let (updated, changed) = replace_string_property_in_top_level_sections(
            content,
            &["dependencies"],
            "😀",
            |_| Some("new".to_string()),
        );
        assert!(changed);
        assert_eq!(updated, content.replacen("old", "new", 1));

        for invalid in [r#""\ud83d""#, r#""\ude00""#, r#""bad\q""#, "\"bad\nkey\""] {
            let content = format!(r#"{{"dependencies":{{{invalid}:"old","valid":{invalid}}}}}"#);
            let (updated, changed) = replace_string_property_in_top_level_sections(
                &content,
                &["dependencies"],
                "valid",
                |_| panic!("不正な JSON 文字列は更新しない"),
            );
            assert!(!changed);
            assert_eq!(updated, content);
        }
    }

    #[test]
    fn test_top_level_ranges_ignore_braces_and_escaped_quotes_in_strings() {
        let content = r#"{
  "description": "文字列内の { dependencies } と \"引用符\" は構造ではない",
  "dependencies": { "serde": "1.0" },
  "nested": { "dependencies": { "serde": "0.9" } }
}"#;

        let ranges = top_level_object_section_ranges(content, &["dependencies"]);

        assert_eq!(ranges.len(), 1);
        assert_eq!(&content[ranges[0].0..ranges[0].1], r#" "serde": "1.0" "#);
    }

    #[test]
    fn test_direct_child_ranges_only_return_selected_sections() {
        let content = r#"{
  "workspaces": {
    "catalog": { "react": "^19.0.0" },
    "ignored": { "react": "^18.0.0" }
  }
}"#;
        let parents = top_level_object_section_ranges(content, &["workspaces"]);

        let ranges: Vec<_> = child_object_sections(content, parents[0], |key| key == "catalog")
            .map(|(_, body)| body)
            .collect();

        assert_eq!(ranges.len(), 1);
        assert_eq!(
            &content[ranges[0].0..ranges[0].1],
            r#" "react": "^19.0.0" "#
        );
    }

    #[test]
    fn test_replace_property_updates_multiple_ranges_from_the_end() {
        let content = r#"{
  "dependencies": { "@scope/pkg": "^1.0.0" },
  "devDependencies": { "@scope/pkg": "~1.0.0" },
  "overrides": { "@scope/pkg": "1.0.0" }
}"#;

        let (updated, changed) = replace_string_property_in_top_level_sections(
            content,
            &["dependencies", "devDependencies"],
            "@scope/pkg",
            |old| Some(old.replace("1.0.0", "2.0.0")),
        );

        assert!(changed);
        assert!(updated.contains(r#""@scope/pkg": "^2.0.0""#));
        assert!(updated.contains(r#""@scope/pkg": "~2.0.0""#));
        assert!(updated.contains(r#""overrides": { "@scope/pkg": "1.0.0" }"#));
    }

    #[test]
    fn test_malformed_object_returns_no_range_without_panicking() {
        let content = r#"{ "dependencies": { "serde": "1.0" "#;

        let ranges = top_level_object_section_ranges(content, &["dependencies"]);

        assert!(ranges.is_empty());
    }

    #[test]
    fn test_multibyte_prefix_keeps_byte_offsets_aligned() {
        // 対象セクションより手前に多バイト文字があると、byte offset と char index を
        // 取り違えた実装では範囲が数バイトずれて文字境界違反で panic するか、
        // 別のキーを書き換えてしまう
        let content = r#"{
  "description": "日本語の説明テキスト — em dash と絵文字 🎉 を含む",
  "dependencies": { "serde": "1.0" }
}"#;

        let ranges = top_level_object_section_ranges(content, &["dependencies"]);
        assert_eq!(ranges.len(), 1);
        assert_eq!(&content[ranges[0].0..ranges[0].1], r#" "serde": "1.0" "#);

        let (updated, changed) = replace_string_property_in_top_level_sections(
            content,
            &["dependencies"],
            "serde",
            |_| Some("2.0".to_string()),
        );
        assert!(changed);
        assert!(updated.contains(r#""serde": "2.0""#));
        // 手前の多バイト文字列は無傷であること
        assert!(updated.contains("日本語の説明テキスト — em dash と絵文字 🎉 を含む"));
    }

    #[test]
    fn test_trailing_escaped_backslash_does_not_swallow_closing_quote() {
        // `"...\\"` は「エスケープされたバックスラッシュ + 閉じ引用符」であり、
        // エスケープ状態を持ち越すと閉じ引用符を食って以降の構造解析が崩れる
        let content = r#"{
  "description": "windows path C:\\",
  "dependencies": { "serde": "1.0" }
}"#;

        let ranges = top_level_object_section_ranges(content, &["dependencies"]);

        assert_eq!(ranges.len(), 1);
        assert_eq!(&content[ranges[0].0..ranges[0].1], r#" "serde": "1.0" "#);
    }

    #[test]
    fn test_empty_and_unclosed_input_are_handled() {
        assert!(top_level_object_section_ranges("", &["dependencies"]).is_empty());
        // 閉じない文字列リテラルで break しても panic しない
        assert!(top_level_object_section_ranges(r#"{ "depend"#, &["dependencies"]).is_empty());
        assert!(
            child_object_sections("", (0, 0), |_| true).next().is_none(),
            "空入力の親範囲でも panic しない"
        );
    }
}
