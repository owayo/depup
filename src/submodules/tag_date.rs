//! GitHub 以外のタグの日時を、サブモジュールの refs やオブジェクトを変えずに調べる。

use super::{DateTime, Path, Target, Utc, git, git_output_in};

pub(super) async fn fetch(
    dir: &Path,
    url: &str,
    target: &Target,
    object: Option<&String>,
) -> Option<DateTime<Utc>> {
    let object = object?;
    let scratch = tempfile::tempdir().ok()?;
    let repo = scratch.path();
    let format = if target.commit.len() == 64 {
        "--object-format=sha256"
    } else {
        "--object-format=sha1"
    };
    git(repo, &["init", "--bare", "--template=", format])
        .await
        .ok()?;
    let args = [
        "fetch",
        "--no-tags",
        "--no-recurse-submodules",
        "--no-write-fetch-head",
        "--depth=1",
        "--filter=tree:0",
        "--",
        "origin",
        &format!("{}:refs/depup/candidate", target.reference),
    ];
    let output = git_output_in(dir, &args, Some((repo, url))).await.ok()?;
    if !output.status.success() {
        return None;
    }
    let info = git(repo, &[
        "for-each-ref",
        "--format=%(objecttype) %(objectname) %(committerdate:unix) %(taggerdate:unix) %(*objecttype) %(*objectname) %(*committerdate:unix)",
        "refs/depup/candidate",
    ]).await.ok()?;
    verified_date(&info, object, &target.commit)
}

// ls-remote の後でタグが移動した場合や、タグが直接コミットを指していない場合は見送る。
fn verified_date(info: &str, object: &str, commit: &str) -> Option<DateTime<Utc>> {
    let timestamp = |s: &str| DateTime::from_timestamp(s.parse().ok()?, 0);
    let fields: Vec<_> = info.split_ascii_whitespace().collect();
    match fields.as_slice() {
        ["commit", id, date] if *id == object && *id == commit => timestamp(date),
        ["tag", id, tagger, "commit", peeled, committer] if *id == object && *peeled == commit => {
            Some(timestamp(tagger)?.max(timestamp(committer)?))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_both_ids_and_requires_both_dates_for_annotated_tags() {
        let parse = |info| verified_date(info, "tag-id", "commit-id");
        let expected = DateTime::from_timestamp(200, 0);
        assert_eq!(parse("tag tag-id 100 commit commit-id 200"), expected);
        assert_eq!(parse("tag tag-id 200 commit commit-id 100"), expected);
        for invalid in [
            "tag other 100 commit commit-id 200",
            "tag tag-id 100 commit other 200",
            "tag tag-id 100 tag commit-id 200",
            "tag tag-id  commit commit-id 200",
            "tag tag-id 100 commit commit-id invalid",
            "commit commit-id 100",
        ] {
            assert_eq!(parse(invalid), None, "{invalid}");
        }
    }
}
