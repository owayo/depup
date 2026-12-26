//! YAML のイベントから、外部のアクションを指す `uses` とジョブ・サービスのイメージを拾う。
//! ワークフローではジョブとステップ（`parallel` 内も含む）の `uses` を見る。
//! アクション定義では composite action の `runs.steps[].uses` だけを見る。
//! YAML 全体を再出力せず、元の文字列の参照と版コメントだけを差し替える。

use super::{is_sha, version};
use crate::registry::is_valid_registry_id_segment;
use saphyr_parser::{Event, Marker, Parser, ScalarStyle, ScanError};
use std::ops::Range;

/// ファイルの種類。種類ごとに `uses` を拾う位置が違う。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// `.github/workflows/` のワークフロー
    Workflow,
    /// アクション定義 (`action.yml` / `action.yaml`)
    Action,
}

/// composite でないアクション定義の steps を書き換えない理由。
pub(super) const NOT_COMPOSITE: &str = "runs.using is not composite";

#[derive(Debug)]
pub(super) struct Scan<'a> {
    pub sites: Vec<Reference<'a>>,
    /// 外部の composite action では数値のタグ以外も警告対象にする。
    pub nested: Vec<(usize, String)>,
    /// 参照を書き換えない理由。`runs.steps` があるのに `runs.using` が composite でない
    /// アクション定義は GitHub が実行しないので、黙って固定せずに理由を報告する。
    pub skip: Option<&'static str>,
}

#[derive(Debug)]
pub(super) enum Reference<'a> {
    Uses(Site<'a>),
    Image(ImageSite<'a>),
    UnsupportedUses(usize),
}

#[derive(Debug)]
pub(super) struct ImageSite<'a> {
    pub line: usize,
    pub field: &'static str,
    /// 書き換え可能な単一行の値と、引用符を除いた先頭のバイト位置。
    pub scalar: Option<(&'a str, usize)>,
}

/// パーサの列は文字単位。デコード結果と元の字面が違う値や複数行の値は書き換えない。
fn scalar_range<'a>(
    line: &'a str,
    mark: Marker,
    value: &str,
    style: ScalarStyle,
) -> Option<(Range<usize>, &'a str)> {
    let col = line.char_indices().nth(mark.col())?.0;
    let quote = match style {
        ScalarStyle::Plain => "",
        ScalarStyle::SingleQuoted => "'",
        ScalarStyle::DoubleQuoted => "\"",
        _ => return None,
    };
    let rest = line[col..]
        .strip_prefix(quote)?
        .strip_prefix(value)?
        .strip_prefix(quote)?;
    let start = col + quote.len();
    Some((start..start + value.len(), rest))
}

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
    // フロー形式で後続のキーがある場合は版コメントを挿入できない。
    inline: bool,
}

impl<'a> Site<'a> {
    fn parse(
        line: &'a str,
        offset: usize,
        mark: Marker,
        value: &str,
        style: ScalarStyle,
    ) -> Option<Self> {
        let (range, rest) = scalar_range(line, mark, value, style)?;
        let end = range.end;
        let (action, reference) = line[range].split_once('@')?;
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
        let inline = suffix.starts_with(',');
        if !inline && !suffix.is_empty() && !suffix.starts_with('#') {
            return None;
        }
        let word = suffix
            .strip_prefix('#')
            .and_then(|s| s.split_whitespace().next());
        let annotation = word.filter(|v| {
            (v.starts_with(['v', 'V']) || v.contains('.'))
                && version(v).is_some()
                && (is_sha(reference) || *v == reference)
        });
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
            inline,
        })
    }

    pub fn is_inline(&self) -> bool {
        self.inline
    }

    pub fn edit(&self, sha: &str, tag: &str) -> (Range<usize>, String) {
        if self.inline {
            return (
                self.start..self.start + self.reference.len(),
                sha.to_owned(),
            );
        }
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
    Runs,
    Using,
    Steps,
    Step,
    Uses,
    Container,
    Services,
    Service,
    Image,
    Other,
}

impl Position {
    /// 親の位置とキーから、次の値の位置を決める。ジョブ名とサービス名は任意の文字列。
    fn value_for_key(self, kind: Kind, key: &str) -> Self {
        use Position::*;
        match (self, key) {
            (Root, "jobs") if kind == Kind::Workflow => Jobs,
            (Root, "runs") if kind == Kind::Action => Runs,
            (Jobs, _) => Job,
            (Job, "container") => Container,
            (Job, "services") => Services,
            (Services, _) => Service,
            (Container | Service, "image") => Image,
            (Job | Runs, "steps") => Steps,
            (Step, "parallel") if kind == Kind::Workflow => Steps,
            (Runs, "using") => Using,
            (Job | Step, "uses") => Uses,
            _ => Other,
        }
    }
}

enum Frame {
    Mapping(Position, Option<Position>),
    Sequence(Position),
}

pub(super) fn scan(source: &str, kind: Kind) -> Result<Scan<'_>, ScanError> {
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
    // `using` と `steps` はどちらが先でもよいので、走査を終えてから判定する。
    let mut composite = false;
    let mut nested = Vec::new();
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
                    *next = Some(match &event {
                        Event::Scalar(key, ..) => parent.value_for_key(kind, key),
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
            Event::Scalar(value, style, anchor, tag) if matches!(pos, Uses) => {
                if kind == Kind::Action {
                    nested.push((span.start.line(), value.to_string()));
                }
                if anchor == 0
                    && tag.is_none()
                    && let Some(&(start, line)) = lines.get(span.start.line() - 1)
                    && let Some(site) = Site::parse(line, start, span.start, &value, style)
                {
                    found.push(Reference::Uses(site));
                } else if let Some((action, reference)) = value.split_once('@')
                    && action.contains('/')
                    && action.split('/').all(is_valid_registry_id_segment)
                    && (is_sha(reference) || version(reference).is_some())
                {
                    found.push(Reference::UnsupportedUses(span.start.line()));
                }
            }
            Event::Alias(..) if matches!(pos, Uses) => {
                found.push(Reference::UnsupportedUses(span.start.line()))
            }
            Event::Scalar(..) | Event::Alias(..) if matches!(pos, Container | Service | Image) => {
                let mark = span.start;
                let scalar = if let Event::Scalar(value, style, 0, None) = event
                    && let Some(&(offset, line)) = lines.get(mark.line() - 1)
                    && let Some((range, _)) = scalar_range(line, mark, &value, style)
                {
                    Some((&line[range.clone()], offset + range.start))
                } else {
                    None
                };
                found.push(Reference::Image(ImageSite {
                    line: mark.line(),
                    field: if matches!(pos, Container) {
                        "container"
                    } else {
                        "image"
                    },
                    scalar,
                }));
            }
            // GitHub のランナーと同じく、大文字と小文字を区別しない。
            Event::Scalar(value, ..) if matches!(pos, Using) => {
                composite = value.eq_ignore_ascii_case("composite");
            }
            _ => {}
        }
    }
    let skip = (kind == Kind::Action && !composite && !found.is_empty()).then_some(NOT_COMPOSITE);
    if !composite {
        nested.clear();
    }
    Ok(Scan {
        sites: found,
        skip,
        nested,
    })
}
