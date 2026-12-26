//! 外部アクションは固定した版の定義だけを読み、入れ子の参照を報告する。
use super::{GitHubTagsAdapter, is_sha, sites};
use crate::registry::is_valid_registry_id_segment;
use futures::{StreamExt, stream};
use std::collections::BTreeSet;

const MAX_FILES: usize = 32;
const MAX_DEPTH: usize = 3;

#[derive(PartialOrd, Ord, PartialEq, Eq)]
pub(super) struct Pin {
    action: String,
    sha: String,
}

impl Pin {
    pub(super) fn new(action: &str, sha: &str) -> Option<Self> {
        if !is_sha(sha)
            || !action.contains('/')
            || !action.split('/').all(is_valid_registry_id_segment)
        {
            return None;
        }
        let (owner, tail) = action.split_once('/')?;
        if tail.starts_with(".github/workflows/") || owner.is_empty() {
            return None;
        }
        Some(Self {
            action: action.into(),
            sha: sha.into(),
        })
    }
}

pub(super) async fn inspect(github: &GitHubTagsAdapter, mut level: BTreeSet<Pin>) {
    let mut seen = BTreeSet::new();
    for _ in 0..MAX_DEPTH {
        if level.is_empty() {
            return;
        }
        let available = MAX_FILES - seen.len();
        if level.len() > available {
            eprintln!("warning: composite action scan limited to {MAX_FILES} files");
        }
        let results = stream::iter(level.into_iter().take(available))
            .map(|pin| async move {
                let result = github.action_definition(&pin.action, &pin.sha).await;
                (pin, result)
            })
            .buffered(4)
            .collect::<Vec<_>>()
            .await;
        level = BTreeSet::new();
        for (pin, result) in results {
            let action = &pin.action;
            match result {
                Ok(Some(text)) => match sites::scan(&text, sites::Kind::Action) {
                    Ok(scan) => {
                        for (line, value) in scan.nested {
                            if value.starts_with("./") {
                                continue;
                            }
                            if let Some((name, reference)) = value.rsplit_once('@')
                                && let Some(child) = Pin::new(name, reference)
                            {
                                level.insert(child);
                            } else if !(value.starts_with("docker://")
                                && value.contains("@sha256:"))
                            {
                                eprintln!(
                                    "warning: {action}@{} line {line} has unpinned uses {value:?}",
                                    pin.sha
                                );
                            }
                        }
                    }
                    Err(_) => eprintln!("warning: could not parse action definition for {action}"),
                },
                Ok(None) => eprintln!(
                    "warning: no action definition found for {action}@{}",
                    pin.sha
                ),
                Err(_) => eprintln!(
                    "warning: could not verify action definition for {action}@{}",
                    pin.sha
                ),
            }
            seen.insert(pin);
        }
        level.retain(|pin| !seen.contains(pin));
    }
    if !level.is_empty() {
        eprintln!("warning: composite action scan reached depth {MAX_DEPTH}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn composite_only_exposes_step_uses_and_rejects_unsafe_paths() {
        let text = "runs:\n  using: composite\n  steps:\n    - uses: owner/repo@main\n    - run: 'uses: owner/repo@main'\n";
        let scan = sites::scan(text, sites::Kind::Action).unwrap();
        assert_eq!(scan.nested, vec![(4, "owner/repo@main".to_string())]);
        assert!(
            sites::scan(&text.replace("composite", "node24"), sites::Kind::Action)
                .unwrap()
                .nested
                .is_empty()
        );
        assert!(Pin::new("owner/repo/../x", &"a".repeat(40)).is_none());
        assert!(Pin::new("owner/repo/path", &"a".repeat(40)).is_some());
        assert!(Pin::new("owner/repo", "main").is_none());
    }
}
