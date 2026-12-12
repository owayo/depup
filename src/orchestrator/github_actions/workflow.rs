//! YAML のイベントから jobs.<id>.uses と jobs.<id>.steps[].uses だけを拾う。
//! YAML 全体を再出力せず、元の文字列の参照と版コメントだけを差し替える。

use super::{is_sha, version};
use crate::registry::is_valid_registry_id_segment;
use saphyr_parser::{Event, Marker, Parser, ScalarStyle, ScanError};
use std::ops::Range;

#[derive(Debug)]
pub(super) struct Site<'a> {
    pub line: usize,
    pub action: &'a str,
    pub repo: &'a str,
    pub reference: &'a str,
    pub annotation: Option<&'a str>,
    start: usize,
    // 参照の直後から、閉じ引用符と既存の版コメントの "# " まで。
    separator: &'a str,
}

impl<'a> Site<'a> {
    fn parse(
        line: &'a str,
        offset: usize,
        mark: Marker,
        value: &str,
        style: ScalarStyle,
    ) -> Option<Self> {
        let col = line.char_indices().nth(mark.col())?.0;
        let quote = match style {
            ScalarStyle::Plain => "",
            ScalarStyle::SingleQuoted => "'",
            ScalarStyle::DoubleQuoted => "\"",
            _ => return None,
        };
        // エスケープ・複数行など字面とデコード結果が異なる値には触れない。
        let raw = line[col..].strip_prefix(quote)?;
        let rest = raw.strip_prefix(value)?.strip_prefix(quote)?;
        let (action, reference) = raw[..value.len()].split_once('@')?;
        let (owner, tail) = action.split_once('/')?;
        let repo_name = tail.split('/').next()?;
        if !is_valid_registry_id_segment(owner)
            || !tail.split('/').all(is_valid_registry_id_segment)
            || (!is_sha(reference) && version(reference).is_none())
        {
            return None;
        }
        let repo = &action[..owner.len() + 1 + repo_name.len()];
        // 行末の閉じ括弧だけならフロー形式も扱える。後続のフィールドをコメントにしない。
        let suffix = rest.trim_start_matches([' ', '\t', '}', ']']);
        if !suffix.is_empty() && !suffix.starts_with('#') {
            return None;
        }
        let word = suffix
            .strip_prefix('#')
            .and_then(|s| s.split_whitespace().next());
        let annotation =
            word.filter(|v| version(v).is_some() && (is_sha(reference) || *v == reference));
        let end = col + quote.len() + value.len();
        let separator_end = if let Some(v) = annotation {
            line.len() - suffix.len() + suffix.find(v)?
        } else {
            line[..line.len() - suffix.len()].trim_end().len()
        };
        Some(Self {
            line: mark.line(),
            action,
            repo,
            reference,
            annotation,
            start: offset + end - reference.len(),
            separator: line.get(end..separator_end)?,
        })
    }

    pub fn edit(&self, sha: &str, tag: &str) -> (Range<usize>, String) {
        let end = self.start
            + self.reference.len()
            + self.separator.len()
            + self.annotation.map_or(0, str::len);
        let prefix = if self.annotation.is_some() { "" } else { " # " };
        (
            self.start..end,
            format!("{sha}{}{prefix}{tag}", self.separator),
        )
    }
}

#[derive(Clone, Copy)]
enum Position {
    Root,
    Jobs,
    Job,
    Steps,
    Step,
    Uses,
    Other,
}

enum Frame {
    Mapping(Position, Option<Position>),
    Sequence(Position),
}

pub(super) fn sites(source: &str) -> Result<Vec<Site<'_>>, ScanError> {
    use Position::*;
    let yaml = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut offset = source.len() - yaml.len();
    let lines: Vec<_> = yaml
        .split_inclusive('\n')
        .map(|line| {
            let start = offset;
            offset += line.len();
            (start, line.trim_end_matches(['\r', '\n']))
        })
        .collect();
    let mut stack = Vec::new();
    let mut found = Vec::new();
    for item in Parser::new_from_str(yaml) {
        let (event, span) = item?;
        match event {
            Event::MappingEnd | Event::SequenceEnd => {
                stack.pop();
                continue;
            }
            Event::MappingStart(..)
            | Event::SequenceStart(..)
            | Event::Scalar(..)
            | Event::Alias(..) => {}
            _ => continue,
        }
        let pos = match stack.last_mut() {
            None => Root,
            Some(Frame::Sequence(child)) => *child,
            Some(Frame::Mapping(parent, next)) => match next.take() {
                Some(value) => value,
                None => {
                    *next = Some(match (*parent, &event) {
                        (Root, Event::Scalar(key, ..)) if key == "jobs" => Jobs,
                        (Jobs, Event::Scalar(..)) => Job,
                        (Job, Event::Scalar(key, ..)) if key == "steps" => Steps,
                        (Job | Step, Event::Scalar(key, ..)) if key == "uses" => Uses,
                        _ => Other,
                    });
                    Other
                }
            },
        };
        match event {
            Event::MappingStart(..) => stack.push(Frame::Mapping(pos, None)),
            Event::SequenceStart(..) => stack.push(Frame::Sequence(if matches!(pos, Steps) {
                Step
            } else {
                Other
            })),
            Event::Scalar(value, style, 0, None) if matches!(pos, Uses) => {
                if let Some(&(start, line)) = lines.get(span.start.line() - 1)
                    && let Some(site) = Site::parse(line, start, span.start, &value, style)
                {
                    found.push(site);
                }
            }
            _ => {}
        }
    }
    Ok(found)
}
