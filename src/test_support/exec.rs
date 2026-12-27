//! テストで偽のコマンドを書く
use std::path::{Path, PathBuf};

/// 実行権限 `mode` を付けて `content` を書く。書いた直後のファイルを exec すると、並列に走る
/// ほかのテストの fork が、このプロセスの書き込み用の fd の写しを exec までの間持っていることが
/// あり、Linux は `ETXTBSY` (Text file busy, os error 26) で拒否する。子プロセスに書かせて、
/// このプロセスではファイルを書き込み用に開かない。
#[cfg(unix)]
pub(crate) fn write_script(path: &Path, content: &str, mode: u32) {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut writer = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod \"$2\" \"$1\"", "sh"])
        .arg(path)
        .arg(format!("{mode:o}"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    // 標準入力は書き終えたら閉じる (閉じないと cat が終わらない)。書き込みに失敗しても、子を待ってから報告する
    let sent = {
        let mut stdin = writer.stdin.take().unwrap();
        stdin.write_all(content.as_bytes())
    };
    let status = writer.wait().unwrap();
    assert!(status.success(), "cannot write {}", path.display());
    sent.unwrap();
}

#[cfg(windows)]
pub(crate) fn write_script(path: &Path, content: &str, _mode: u32) {
    // Windows では実行ビットの設定も fork をまたぐ書き込み fd の回避も不要。
    std::fs::write(path, content).unwrap();
}

/// `bin` に、このプラットフォームで `which` が実行ファイルと認める `name` を置いて、そのパスを返す。
/// Unix は実行権限を付けた `name`、Windows は `name.cmd`。起動はしない (探す側のテスト用)
pub(crate) fn launchable(bin: &Path, name: &str) -> PathBuf {
    std::fs::create_dir_all(bin).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = bin.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
    #[cfg(windows)]
    {
        let path = bin.join(format!("{name}.cmd"));
        std::fs::write(&path, "@echo off\r\n").unwrap();
        path
    }
}

/// `which` が返したパスが `expected` かを比べる。Windows の `which` は PATHEXT の綴り (`.CMD`) で
/// 拡張子を付けるので、大文字小文字を区別しない
pub(crate) fn same_program(actual: &Path, expected: &Path) -> bool {
    if cfg!(windows) {
        actual
            .as_os_str()
            .eq_ignore_ascii_case(expected.as_os_str())
    } else {
        actual == expected
    }
}
